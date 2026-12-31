use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bevy::app::App;
use bevy::log::warn;

use crate::crash::{self, Record, state};
use crate::files::Folders;
use crate::hub::Hub;
use crate::logging::Journal;
use crate::privacy::{Consent, Tier};
use crate::telemetry::{Collector, latency, performance, ring};
use crate::watchdog::Watch;
use crate::{DiagnosticsPlugin, clock, mods, report, retention};

const TICK: Duration = Duration::from_secs(1);
const ASLEEP: Duration = Duration::from_secs(5);
const STATE_TICKS: u64 = 2;
const RECORD_TICKS: u64 = 5;
const SAMPLE_TICKS: u64 = 10;
const SNAPSHOT_TICKS: u64 = 600;

pub struct Session {
    hub: Hub,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
    failed: bool,
}

fn relative_log_path(logs: &Path, path: &Path) -> String {
    path.strip_prefix(logs).unwrap_or(path).to_string_lossy().into_owned()
}

pub fn start(settings: &Path, interactive: bool, native_failure: Option<&str>) -> Session {
    let folders = Folders::beside(settings);
    let consent = Consent::load(&folders.consent);
    let local_enabled = consent.as_ref().is_some_and(|consent| consent.tier != Tier::Off);
    let telemetry_enabled = consent.as_ref().is_some_and(Consent::allows_telemetry);
    let journal = Journal::open(&folders.logs)
        .map_err(|error| eprintln!("no log file in {}: {error}", folders.logs.display()))
        .ok();
    let mut hub = Hub::new(folders, journal, interactive);
    hub.set_consent(local_enabled, telemetry_enabled);
    if telemetry_enabled {
        let config = latency::load_config(&hub.folders);
        let probe = latency::LatencyProbe::start(&hub.folders, true, config).map(Arc::new);
        hub.set_latency(probe);
    }
    crash::install_panic_hook(hub.clone());
    if let Some(error) = native_failure {
        let reason = format!("native crashes will not be caught: {error}");
        eprintln!("{reason}");
        if let Ok(mut facts) = hub.facts.lock() {
            facts.native_failure = reason;
        }
    }
    let (stop, stopped) = mpsc::channel();
    let shared = hub.clone();
    let worker = thread::Builder::new()
        .name("diagnostics".into())
        .spawn(move || {
            let mut record = Record::new(shared.journal.as_ref().map(Journal::path));
            crash::collect_previous(&shared);
            crash::describe_machine(&shared);
            record.write(&shared);
            let state_dir = shared.folders.logs.join("state");
            let mut marker = state::Marker::new(report::VERSION, report::COMMIT);
            if shared.local_enabled {
                retention::prune(&shared.folders);
                marker.write(&state_dir, true);
            }
            let mut mods_written = false;
            let mut ring_seq = 0_u32;
            let mut last_errors = shared.journal.as_ref().map_or(0, Journal::error_count);
            let mut watch = Watch::default();
            let mut collector = Collector::new(&shared);
            let (mut ticks, mut last) = (0_u64, Instant::now());
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(TICK) {
                if last.elapsed() > ASLEEP {
                    shared.pulse.touch();
                }
                last = Instant::now();
                ticks += 1;
                if shared.local_enabled && !mods_written {
                    let facts = shared.facts();
                    if !facts.load_order.is_empty() {
                        mods::write(&shared.folders, &facts.load_order);
                        mods_written = true;
                    }
                }
                let changed = watch.check(&shared);
                let stalled = watch.stalled();
                if changed || ticks % RECORD_TICKS == 0 {
                    record.stalled = stalled.clone();
                    record.write(&shared);
                }
                let current_errors = shared.journal.as_ref().map_or(0, Journal::error_count);
                let new_error = current_errors > last_errors;
                last_errors = current_errors;
                if shared.telemetry_enabled {
                    let (dumps, entries) = shared.take_ring_dumps(new_error);
                    for kind in dumps {
                        ring_seq = ring_seq.saturating_add(1);
                        match ring::write_dump(&shared.folders, true, kind, ring_seq, &entries) {
                            Ok(Some(path)) => {
                                let rel = relative_log_path(&shared.folders.logs, &path);
                                marker.ring_dump(Some(rel.clone()));
                                shared.set_last_ring_dump(rel);
                            }
                            Ok(None) => {}
                            Err(error) => warn!("ring dump could not be written: {error}"),
                        }
                    }
                }
                if shared.local_enabled {
                    if changed && stalled.is_some() {
                        let freeze_dump = if shared.telemetry_enabled {
                            ring_seq = ring_seq.saturating_add(1);
                            let entries = shared.ring_snapshot();
                            match ring::write_dump(&shared.folders, true, ring::DumpKind::Freeze, ring_seq, &entries) {
                                Ok(Some(path)) => Some(relative_log_path(&shared.folders.logs, &path)),
                                Ok(None) => None,
                                Err(error) => {
                                    warn!("freeze ring dump could not be written: {error}");
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        marker.update(shared.state_values());
                        marker.frozen(true);
                        marker.clean_exit(false);
                        marker.freeze_dump(freeze_dump);
                        marker.write(&state_dir, true);
                    } else if ticks % STATE_TICKS == 0 {
                        marker.update(shared.state_values());
                        marker.frozen(stalled.is_some());
                        marker.clean_exit(false);
                        marker.write(&state_dir, true);
                    }
                }
                if ticks % SAMPLE_TICKS == 0 {
                    collector.sample(&shared);
                }
                if ticks % SNAPSHOT_TICKS == 0
                    && let Some(consent) = collector.snapshot(&shared)
                {
                    collector.upload(&shared, &consent);
                }
            }
            collector.snapshot(&shared);
            if shared.local_enabled {
                marker.update(shared.state_values());
                marker.frozen(false);
                marker.clean_exit(shared.is_clean_exit());
                marker.write(&state_dir, true);
            }
            if shared.telemetry_enabled {
                let ping = shared.latency_stats().and_then(|stats| {
                    (stats.samples > 0).then_some(performance::PingSummary {
                        latest_ms: stats.latest_ms,
                        avg_ms: stats.avg_ms,
                        max_ms: stats.max_ms,
                        failures: stats.failures,
                    })
                });
                let summary = shared.performance_summary(ping);
                if let Err(error) = performance::write_summary(&shared.folders, true, &summary) {
                    warn!("performance summary could not be written: {error}");
                }
            }
        })
        .map_err(|error| eprintln!("no watchdog: {error}"))
        .ok();
    bevy::log::debug!("diagnostics started {}", clock::now().iso());
    Session { hub, stop, worker, failed: false }
}

impl Session {
    pub fn attach(&self, app: &mut App) {
        if let Some(journal) = &self.hub.journal {
            app.insert_resource(journal.clone());
        }
    }

    pub fn plugin(&self) -> DiagnosticsPlugin {
        DiagnosticsPlugin { hub: self.hub.clone() }
    }

    pub fn drawing_with(&self, renderer: &str) {
        if let Ok(mut facts) = self.hub.facts.lock() {
            facts.renderer = renderer.to_owned();
        }
    }

    pub fn exited(&mut self, cleanly: bool) {
        self.failed = !cleanly && self.hub.interactive;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.failed || thread::panicking() {
            self.hub.mark_unclean();
        }
        if self.stop.send(()).is_err() {
            eprintln!("the watchdog had already stopped");
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("the watchdog thread failed");
        }
        if let Some(probe) = &self.hub.latency {
            probe.stop();
        }
        if !self.failed && !thread::panicking() {
            crash::close_record(&self.hub.folders);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::files;

    #[test]
    fn synthetic_native_failure_is_kept_for_reports() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));

        let session = super::start(&root.join("settings.json"), false, Some("synthetic helper refused"));
        let kept = session.hub.facts.lock().unwrap().native_failure.clone();
        drop(session);
        std::fs::remove_dir_all(&root).unwrap();

        assert!(kept.contains("synthetic helper refused"), "{kept}");
    }
}
