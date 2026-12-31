mod histogram;
mod incidents;
pub(crate) mod latency;
pub(crate) mod performance;
pub(crate) mod ring;
mod spool;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bevy::log::warn;
use bevy::prelude::*;
use bevy::time::Real;
use bevy::time::common_conditions::on_real_timer;
use garden_core::{BugReportOpen, Npc};
use garden_state::{GameState, PlayMode};
use serde_json::{Value, json};
use sysinfo::{Pid, ProcessesToUpdate, System};

pub(crate) use histogram::Histogram;
pub(crate) use incidents::Tally;

use incidents::{ATTEMPTED, Reported, SUCCEEDED};

use crate::facts::Facts;
use crate::frame_rate;
use crate::hub::Hub;
use crate::input::InputRing;
use crate::privacy::Consent;
use crate::{clock, report, send};

const EVENT_NAME: &str = "session-window";
const RING_EVERY: Duration = Duration::from_secs(1);
const PERF_EVERY: Duration = Duration::from_secs(performance::SAMPLE_INTERVAL_SECS as u64);
const HITCH_DUMP_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Resource, Default)]
struct PerfMonitor {
    writer: Option<performance::PerformanceWriter>,
    was_playing: bool,
    frame: u64,
    last_frame_ms: f32,
    last_hitch_dump: Option<Duration>,
}

pub(crate) struct TelemetryPlugin;

impl Plugin for TelemetryPlugin {
    fn build(&self, app: &mut App) {
        let writer = app
            .world()
            .get_resource::<Hub>()
            .and_then(|hub| performance::PerformanceWriter::start(&hub.folders, hub.telemetry_enabled));
        app.insert_resource(PerfMonitor { writer, ..PerfMonitor::default() }).add_systems(
            Last,
            (
                record_frame,
                track_performance,
                sample_ring.run_if(on_real_timer(RING_EVERY)),
                flush_performance.run_if(on_real_timer(PERF_EVERY)),
            )
                .chain(),
        );
    }
}

fn record_frame(hub: Res<Hub>, time: Res<Time<Real>>) {
    if let Ok(mut frames) = hub.frames.lock() {
        frames.record(time.delta_secs() * 1000.0);
    }
}

fn track_performance(
    hub: Res<Hub>,
    time: Res<Time<Real>>,
    clock: Res<Time<Virtual>>,
    state: Option<Res<State<GameState>>>,
    mode: Option<Res<State<PlayMode>>>,
    report: Option<Res<BugReportOpen>>,
    mut monitor: ResMut<PerfMonitor>,
) {
    let ms = time.delta_secs() * 1000.0;
    monitor.frame += 1;
    monitor.last_frame_ms = ms;
    let fps = if ms > 0.0 { 1000.0 / ms } else { 0.0 };
    hub.publish_frame(monitor.frame, fps, ms);
    let playing = frame_rate::is_playing(&clock, state.as_deref(), mode.as_deref(), report.as_deref());
    if playing && monitor.was_playing && ms > 0.0 && hub.telemetry_enabled {
        let frames = hub.record_perf_frame(ms);
        if frames > performance::WARMUP_FRAMES && ms > performance::HITCH_THRESHOLD_MS {
            let now = time.elapsed();
            let ready = monitor
                .last_hitch_dump
                .is_none_or(|prev| now.saturating_sub(prev) >= HITCH_DUMP_COOLDOWN);
            if ready {
                monitor.last_hitch_dump = Some(now);
                hub.request_ring_dump(ring::DumpKind::Event);
            }
        }
    }
    monitor.was_playing = playing;
}

fn sample_ring(
    hub: Res<Hub>,
    monitor: Res<PerfMonitor>,
    input_ring: Option<Res<InputRing>>,
    npcs: Query<(), With<Npc>>,
) {
    if !hub.local_enabled && !hub.telemetry_enabled {
        return;
    }
    let npc_count = Some(npcs.iter().count());
    let last_input = input_ring.and_then(|ring| {
        ring.0.lock().unwrap_or_else(PoisonError::into_inner).entries().pop().map(|entry| entry.name)
    });
    hub.publish_scene(last_input, npc_count);
    if !hub.telemetry_enabled {
        return;
    }
    let facts = hub.facts();
    let frame_ms = monitor.last_frame_ms;
    let fps = if frame_ms > 0.0 { 1000.0 / frame_ms } else { 0.0 };
    hub.push_ring_sample(ring::Sample {
        utc: String::new(),
        fps,
        frame_ms,
        vram_mb: hub.gpu.allocated_mb(),
        ram_mb: hub.ram_mb(),
        position: facts.position,
        cell: facts.cell,
        npc_count: npc_count.and_then(|count| u32::try_from(count).ok()),
        ping_ms: hub.latency_latest().and_then(|latest| latest.ms),
    });
}

fn flush_performance(hub: Res<Hub>, monitor: Res<PerfMonitor>) {
    if !hub.telemetry_enabled {
        return;
    }
    let Some(writer) = &monitor.writer else {
        return;
    };
    let context = performance::WindowContext {
        utc: String::new(),
        memory_static_mb: None,
        ram_mb: hub.ram_mb(),
        vram_mb: hub.gpu.allocated_mb(),
        cell: hub.facts().cell,
        ping_ms: hub.latency_latest().and_then(|latest| latest.ms),
    };
    if let Some(sample) = hub.take_perf_window(context) {
        writer.record(sample);
    }
}

fn batch(mut event: Value, install: &str, session: &str, facts: &Facts) -> Value {
    event["name"] = json!(EVENT_NAME);
    json!({
        "installId": install,
        "sessionId": session,
        "schemaVersion": 1,
        "hardware": report::hardware(facts),
        "build": report::build(report::COMMIT),
        "events": [event],
    })
}

#[derive(Default)]
struct Span(Option<(u64, u64)>);

impl Span {
    fn add(&mut self, mb: u64) {
        let (baseline, peak) = self.0.unwrap_or((mb, mb));
        self.0 = Some((baseline, peak.max(mb)));
    }

    fn baseline(&self) -> Option<u64> {
        self.0.map(|(baseline, _)| baseline)
    }

    fn peak(&self) -> Option<u64> {
        self.0.map(|(_, peak)| peak)
    }
}

pub(crate) struct Collector {
    session_id: String,
    started_utc: String,
    system: System,
    ram_mb: Span,
    vram_mb: Span,
    reported: Reported,
    repairs: Reported,
    sending: Arc<Mutex<()>>,
}

impl Collector {
    pub(crate) fn new(hub: &Hub) -> Self {
        let mut collector = Self {
            session_id: format!("{:012x}", fastrand::u64(..) & 0xffff_ffff_ffff),
            started_utc: clock::now().iso(),
            system: System::new(),
            ram_mb: Span::default(),
            vram_mb: Span::default(),
            reported: Reported::default(),
            repairs: Reported::default(),
            sending: Arc::default(),
        };
        if let Some(consent) = collector.apply(hub) {
            collector.upload(hub, &consent);
        }
        collector
    }

    fn apply(&mut self, hub: &Hub) -> Option<Consent> {
        let consent = Consent::load(&hub.folders.consent).filter(Consent::allows_telemetry);
        if let Ok(mut frames) = hub.frames.lock() {
            frames.set_collecting(consent.is_some());
        }
        if consent.is_none() {
            let totals = hub.totals();
            self.reported.take_new(totals.rules);
            self.repairs.take_new(totals.repairs);
            self.ram_mb = Span::default();
            self.vram_mb = Span::default();
            if let Err(error) = spool::clear(&hub.folders.telemetry) {
                warn!("unsent telemetry could not be removed: {error}");
            }
        }
        consent
    }

    pub(crate) fn upload(&self, hub: &Hub, consent: &Consent) {
        let Some(server) = send::server(consent) else {
            return;
        };
        let facts = hub.facts();
        let (folder, install, session) =
            (hub.folders.telemetry.clone(), consent.install_id.clone(), self.session_id.clone());
        let sending = Arc::clone(&self.sending);
        let spawned = std::thread::Builder::new().name("telemetry".into()).spawn(move || {
            let Ok(_only_sender) = sending.try_lock() else {
                return;
            };
            let sent = spool::flush(&folder, |event| {
                let body = batch(event, &install, &session, &facts);
                send::post(&server, send::TELEMETRY_ROUTE, body.to_string().as_bytes()).map(|_| ())
            });
            if let Err(error) = sent {
                warn!("telemetry was not sent: {error}");
            }
        });
        if let Err(error) = spawned {
            warn!("telemetry was not sent: {error}");
        }
    }

    pub(crate) fn sample(&mut self, hub: &Hub) {
        if self.apply(hub).is_none() {
            return;
        }
        if let Some(mb) = hub.gpu.allocated_mb() {
            self.vram_mb.add(mb);
        }
        let own = Pid::from_u32(std::process::id());
        self.system.refresh_processes(ProcessesToUpdate::Some(&[own]), true);
        let Some(used) = self.system.process(own).map(|process| process.memory() / (1024 * 1024)) else {
            return;
        };
        self.ram_mb.add(used);
        hub.set_ram_mb(used);
    }

    pub(crate) fn snapshot(&mut self, hub: &Hub) -> Option<Consent> {
        let consent = self.apply(hub)?;
        let frames = hub.frames.lock().ok().and_then(|mut frames| frames.take())?;
        let totals = hub.totals();
        let incidents = self.reported.take_new(totals.rules);
        let repairs = self.repairs.take_new(totals.repairs);
        let repaired = |name: &str| repairs.get(name).and_then(Value::as_u64).unwrap_or(0);
        let (ram, vram) = (std::mem::take(&mut self.ram_mb), std::mem::take(&mut self.vram_mb));
        let now = clock::now().iso();
        let event = json!({
            "schemaVersion": 1,
            "sessionId": self.session_id,
            "installId": consent.install_id,
            "engineBuild": format!("{} {}", report::VERSION, report::COMMIT),
            "windowStartUtc": std::mem::replace(&mut self.started_utc, now.clone()),
            "windowEndUtc": now,
            "frameTimes": frames,
            "ramBaselineMb": ram.baseline(),
            "ramPeakMb": ram.peak(),
            "vramBaselineMb": vram.baseline(),
            "vramPeakMb": vram.peak(),
            "watchdogIncidentCount": incidents.values().filter_map(Value::as_u64).sum::<u64>(),
            "watchdogHealAttemptedCount": repaired(ATTEMPTED),
            "watchdogHealSucceededCount": repaired(SUCCEEDED),
            "incidentsByRule": incidents,
        });
        if let Err(error) = spool::push(&hub.folders.telemetry, &event) {
            warn!("telemetry could not be kept: {error}");
        }
        Some(consent)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::{Value, json};

    use super::{Collector, batch};
    use crate::facts::Facts;
    use crate::files::{self, Folders};
    use crate::gpu::Totals;
    use crate::hub::Hub;
    use crate::privacy::{Consent, Tier};

    fn taken_window(collector: &mut Collector, hub: &Hub) -> Value {
        hub.frames.lock().unwrap().record(10.0);
        collector.snapshot(hub).unwrap();
        let kept = files::files_named(&hub.folders.telemetry, "telemetry-", "json").unwrap();
        let event = serde_json::from_slice(&std::fs::read(&kept[0]).unwrap()).unwrap();
        std::fs::remove_file(&kept[0]).unwrap();
        event
    }

    #[test]
    fn synthetic_window_holds_its_own_findings_repairs_and_memory() {
        let root = std::env::temp_dir().join(format!("synthetic_telemetry_{}", files::unique()));
        let hub = Hub::new(Folders::beside(&root.join("settings.json")), None, false);
        let server_url = Some("synthetic".to_owned());
        let mut consent = Consent { tier: Tier::CrashAndTelemetry, server_url, ..Consent::default() };
        consent.save(&hub.folders.consent).unwrap();
        let mut collector = Collector::new(&hub);
        hub.tally().found("synthetic-rule");
        hub.tally().found("synthetic-rule");
        hub.tally().repair_tried(true);
        hub.tally().repair_tried(false);
        hub.stalls[0].fetch_add(1, Ordering::Relaxed);
        hub.gpu.measured(Totals { allocated_mb: 4096, ..Totals::default() });
        collector.sample(&hub);
        hub.gpu.measured(Totals { allocated_mb: 5000, ..Totals::default() });
        collector.sample(&hub);

        let first = taken_window(&mut collector, &hub);
        assert_eq!(first["incidentsByRule"], json!({ "synthetic-rule": 2, "main-thread-stall": 1 }));
        assert_eq!(first["watchdogIncidentCount"], 3);
        assert_eq!(first["watchdogHealAttemptedCount"], 2);
        assert_eq!(first["watchdogHealSucceededCount"], 1);
        assert_eq!((first["vramBaselineMb"].as_u64(), first["vramPeakMb"].as_u64()), (Some(4096), Some(5000)));
        assert!(first["ramPeakMb"].as_u64().is_some_and(|mb| mb > 0));

        let second = taken_window(&mut collector, &hub);
        assert_eq!(second["watchdogIncidentCount"], 0);
        assert_eq!(second["watchdogHealAttemptedCount"], 0);
        assert!(second["ramBaselineMb"].is_null() && second["ramPeakMb"].is_null());
        assert!(second["vramBaselineMb"].is_null() && second["vramPeakMb"].is_null());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_telemetry_batch_names_every_event() {
        let body = batch(json!({ "synthetic": 1 }), "synthetic-id", "synthetic-session", &Facts::default());
        assert!(body["events"][0]["name"].as_str().is_some_and(|name| !name.is_empty()));
        assert_eq!(body["events"][0]["synthetic"], 1);
    }
}
