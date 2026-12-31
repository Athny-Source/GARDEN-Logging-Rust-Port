use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bevy::log::warn;
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::files::{self, Folders};

pub(crate) const SCHEMA_VERSION: u32 = 1;
pub(crate) const SAMPLE_INTERVAL_SECS: f32 = 5.0;
pub(crate) const HITCH_THRESHOLD_MS: f32 = 50.0;
pub(crate) const WARMUP_FRAMES: u64 = 5;
pub(crate) const MEMORY_WARN_RAM_MB: u64 = 8192;
pub(crate) const MEMORY_WARN_VRAM_MB: u64 = 0;
pub(crate) const MEMORY_ALERT_COOLDOWN_SECS: u64 = 60;

const BUCKET_MS: f32 = 0.5;
const BUCKET_COUNT: usize = 500;
const OVERFLOW_BUCKET: usize = BUCKET_COUNT;
const CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
struct FrameHistogram {
    bins: [u32; BUCKET_COUNT + 1],
}

impl Default for FrameHistogram {
    fn default() -> Self {
        Self { bins: [0; BUCKET_COUNT + 1] }
    }
}

impl FrameHistogram {
    fn record(&mut self, frame_ms: f32) {
        let index = ((frame_ms / BUCKET_MS) as usize).min(OVERFLOW_BUCKET);
        self.bins[index] = self.bins[index].saturating_add(1);
    }

    fn clear(&mut self) {
        self.bins.fill(0);
    }

    fn percentile_ms(&self, frames: u64, worst_ms: f32, share: f64) -> f32 {
        if frames == 0 {
            return 0.0;
        }
        let target = share * frames as f64;
        let mut cumulative: u64 = 0;
        for (index, &count) in self.bins.iter().enumerate() {
            cumulative += u64::from(count);
            if cumulative as f64 >= target {
                if index >= OVERFLOW_BUCKET {
                    return worst_ms;
                }
                return (index + 1) as f32 * BUCKET_MS;
            }
        }
        worst_ms
    }
}

#[derive(Debug, Default)]
struct FrameSpan {
    frames: u64,
    total_ms: f64,
    max_ms: f32,
    hitches_50: u64,
    hitches_250: u64,
    hitches_1000: u64,
    histogram: FrameHistogram,
}

impl FrameSpan {
    fn record(&mut self, frame_ms: f32) {
        self.frames += 1;
        self.total_ms += f64::from(frame_ms);
        self.max_ms = self.max_ms.max(frame_ms);
        if frame_ms > 50.0 {
            self.hitches_50 += 1;
        }
        if frame_ms > 250.0 {
            self.hitches_250 += 1;
        }
        if frame_ms > 1000.0 {
            self.hitches_1000 += 1;
        }
        self.histogram.record(frame_ms);
    }

    fn reset(&mut self) {
        self.frames = 0;
        self.total_ms = 0.0;
        self.max_ms = 0.0;
        self.hitches_50 = 0;
        self.hitches_250 = 0;
        self.hitches_1000 = 0;
        self.histogram.clear();
    }

    fn p99_ms(&self) -> f32 {
        self.histogram.percentile_ms(self.frames, self.max_ms, 0.99)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WindowContext {
    pub(crate) utc: String,
    pub(crate) memory_static_mb: Option<u64>,
    pub(crate) ram_mb: Option<u64>,
    pub(crate) vram_mb: Option<u64>,
    pub(crate) cell: String,
    pub(crate) ping_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PerfSample {
    pub(crate) schema_version: u32,
    pub(crate) utc: String,
    pub(crate) avg_fps: f32,
    pub(crate) min_fps: f32,
    pub(crate) frame_time_avg_ms: f32,
    pub(crate) frame_time_max_ms: f32,
    pub(crate) fps_1pct_low: f32,
    pub(crate) frame_time_p99_ms: f32,
    pub(crate) hitches_50: u64,
    pub(crate) hitches_250: u64,
    pub(crate) hitches_1000: u64,
    pub(crate) memory_static_mb: Option<u64>,
    pub(crate) ram_mb: Option<u64>,
    pub(crate) vram_mb: Option<u64>,
    pub(crate) peak_ram_mb: u64,
    pub(crate) peak_vram_mb: u64,
    pub(crate) cell: String,
    pub(crate) ping_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PingSummary {
    pub(crate) latest_ms: Option<u32>,
    pub(crate) avg_ms: Option<f32>,
    pub(crate) max_ms: Option<u32>,
    pub(crate) failures: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Summary {
    pub(crate) schema_version: u32,
    pub(crate) session_seconds: f32,
    pub(crate) avg_fps: f32,
    pub(crate) fps_1pct_low: f32,
    pub(crate) min_fps: f32,
    pub(crate) frame_time_p99_ms: f32,
    pub(crate) frame_time_worst_ms: f32,
    pub(crate) hitches_50: u64,
    pub(crate) hitches_250: u64,
    pub(crate) hitches_1000: u64,
    pub(crate) frame_hitch_events: u64,
    pub(crate) peak_ram_mb: u64,
    pub(crate) peak_vram_mb: u64,
    pub(crate) ping_ms: Option<PingSummary>,
}

#[derive(Debug, Default)]
pub(crate) struct PerformanceTracker {
    session: FrameSpan,
    window: FrameSpan,
    frame_hitch_events: u64,
    peak_ram_mb: u64,
    peak_vram_mb: u64,
}

fn round1(value: f64) -> f32 {
    ((value * 10.0).round() / 10.0) as f32
}

fn round2(value: f64) -> f32 {
    ((value * 100.0).round() / 100.0) as f32
}

fn fps_from_ms(ms: f32) -> f32 {
    if ms <= 0.0 { 0.0 } else { round1(1000.0 / f64::from(ms).max(1e-3)) }
}

impl PerformanceTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_frame(&mut self, frame_ms: f32) {
        if !frame_ms.is_finite() || frame_ms <= 0.0 {
            return;
        }
        self.session.record(frame_ms);
        self.window.record(frame_ms);
        if self.session.frames > WARMUP_FRAMES && frame_ms > HITCH_THRESHOLD_MS {
            self.frame_hitch_events += 1;
        }
    }

    pub(crate) fn update_peaks(&mut self, ram_mb: Option<u64>, vram_mb: Option<u64>) {
        if let Some(ram) = ram_mb {
            self.peak_ram_mb = self.peak_ram_mb.max(ram);
        }
        if let Some(vram) = vram_mb {
            self.peak_vram_mb = self.peak_vram_mb.max(vram);
        }
    }

    #[cfg(test)]
    pub(crate) fn window_ready(&self) -> bool {
        self.window.frames > 0 && self.window.total_ms >= f64::from(SAMPLE_INTERVAL_SECS) * 1000.0
    }

    #[cfg(test)]
    pub(crate) fn take_window_if_ready(&mut self, context: WindowContext) -> Option<PerfSample> {
        self.window_ready().then(|| self.take_window(context)).flatten()
    }

    pub(crate) fn take_window(&mut self, context: WindowContext) -> Option<PerfSample> {
        if self.window.frames == 0 {
            return None;
        }
        self.update_peaks(context.ram_mb, context.vram_mb);
        let interval_s = (self.window.total_ms / 1000.0).max(1e-6);
        let p99_ms = self.window.p99_ms();
        let utc = if context.utc.is_empty() { clock::now().iso() } else { context.utc };
        let sample = PerfSample {
            schema_version: SCHEMA_VERSION,
            utc,
            avg_fps: round1(self.window.frames as f64 / interval_s),
            min_fps: fps_from_ms(self.window.max_ms),
            frame_time_avg_ms: round2(self.window.total_ms / self.window.frames as f64),
            frame_time_max_ms: round2(f64::from(self.window.max_ms)),
            fps_1pct_low: fps_from_ms(p99_ms),
            frame_time_p99_ms: round2(f64::from(p99_ms)),
            hitches_50: self.window.hitches_50,
            hitches_250: self.window.hitches_250,
            hitches_1000: self.window.hitches_1000,
            memory_static_mb: context.memory_static_mb,
            ram_mb: context.ram_mb,
            vram_mb: context.vram_mb,
            peak_ram_mb: self.peak_ram_mb,
            peak_vram_mb: self.peak_vram_mb,
            cell: context.cell,
            ping_ms: context.ping_ms,
        };
        self.window.reset();
        Some(sample)
    }

    pub(crate) fn frames_tracked(&self) -> u64 {
        self.session.frames
    }

    pub(crate) fn summary(&self, session_seconds: f64, ping_ms: Option<PingSummary>) -> Summary {
        let (avg_fps, fps_1pct_low, min_fps, frame_time_p99_ms, frame_time_worst_ms) = if self.session.frames == 0 {
            (0.0, 0.0, 0.0, 0.0, 0.0)
        } else {
            let total_s = (self.session.total_ms / 1000.0).max(1e-6);
            let p99_ms = self.session.p99_ms();
            (
                round1(self.session.frames as f64 / total_s),
                fps_from_ms(p99_ms),
                fps_from_ms(self.session.max_ms),
                round2(f64::from(p99_ms)),
                round2(f64::from(self.session.max_ms)),
            )
        };
        Summary {
            schema_version: SCHEMA_VERSION,
            session_seconds: round1(session_seconds.max(0.0)),
            avg_fps,
            fps_1pct_low,
            min_fps,
            frame_time_p99_ms,
            frame_time_worst_ms,
            hitches_50: self.session.hitches_50,
            hitches_250: self.session.hitches_250,
            hitches_1000: self.session.hitches_1000,
            frame_hitch_events: self.frame_hitch_events,
            peak_ram_mb: self.peak_ram_mb,
            peak_vram_mb: self.peak_vram_mb,
            ping_ms,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MemoryThresholds {
    ram_mb: u64,
    vram_mb: u64,
    cooldown: Duration,
}

impl Default for MemoryThresholds {
    fn default() -> Self {
        Self {
            ram_mb: MEMORY_WARN_RAM_MB,
            vram_mb: MEMORY_WARN_VRAM_MB,
            cooldown: Duration::from_secs(MEMORY_ALERT_COOLDOWN_SECS),
        }
    }
}

#[derive(Debug)]
struct MemoryAlerts {
    thresholds: MemoryThresholds,
    last_ram: Option<Instant>,
    last_vram: Option<Instant>,
}

fn check_limit(
    label: &str,
    limit: u64,
    value: Option<u64>,
    last: &mut Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> Option<String> {
    let used = value.filter(|&mb| limit > 0 && mb >= limit)?;
    if last.is_some_and(|prev| now.saturating_duration_since(prev) < cooldown) {
        return None;
    }
    *last = Some(now);
    Some(format!("memory high: {label} {used} MB >= {limit} MB threshold"))
}

impl MemoryAlerts {
    fn new(thresholds: MemoryThresholds) -> Self {
        Self { thresholds, last_ram: None, last_vram: None }
    }

    fn check(&mut self, now: Instant, ram_mb: Option<u64>, vram_mb: Option<u64>) -> Vec<String> {
        let mut warnings = Vec::new();
        let cooldown = self.thresholds.cooldown;
        if let Some(msg) = check_limit("RAM", self.thresholds.ram_mb, ram_mb, &mut self.last_ram, now, cooldown) {
            warnings.push(msg);
        }
        if let Some(msg) = check_limit("VRAM", self.thresholds.vram_mb, vram_mb, &mut self.last_vram, now, cooldown) {
            warnings.push(msg);
        }
        warnings
    }
}

pub(crate) fn write_summary(folders: &Folders, enabled: bool, summary: &Summary) -> io::Result<Option<PathBuf>> {
    if !enabled {
        return Ok(None);
    }
    let path = folders.logs.join("performance_summary.json");
    files::write_json(&path, summary)?;
    Ok(Some(path))
}

pub(crate) struct PerformanceWriter {
    sender: Mutex<Option<SyncSender<PerfSample>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl PerformanceWriter {
    pub(crate) fn start(folders: &Folders, enabled: bool) -> Option<Self> {
        if !enabled {
            return None;
        }
        let path = folders.logs.join("performance.jsonl");
        let (sender, samples) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let worker = thread::Builder::new().name("performance-log".into()).spawn(move || {
            if let Err(error) = write_loop(&path, &samples, MemoryThresholds::default()) {
                warn!("performance log writer stopped: {error}");
            }
        });
        match worker {
            Ok(worker) => Some(Self { sender: Mutex::new(Some(sender)), worker: Mutex::new(Some(worker)) }),
            Err(error) => {
                warn!("performance log writer could not start: {error}");
                None
            }
        }
    }

    pub(crate) fn record(&self, sample: PerfSample) {
        let guard = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(sender) = guard.as_ref() else {
            return;
        };
        match sender.try_send(sample) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => warn!("performance log queue full; dropped sample"),
            Err(TrySendError::Disconnected(_)) => warn!("performance log writer stopped"),
        }
    }
}

impl Drop for PerformanceWriter {
    fn drop(&mut self) {
        if let Ok(sender) = self.sender.get_mut() {
            drop(sender.take());
        }
        if let Ok(worker) = self.worker.get_mut()
            && let Some(worker) = worker.take()
            && worker.join().is_err()
        {
            warn!("performance log writer thread panicked");
        }
    }
}

fn write_loop(path: &Path, samples: &Receiver<PerfSample>, thresholds: MemoryThresholds) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut out = BufWriter::new(file);
    let mut alerts = MemoryAlerts::new(thresholds);
    while let Ok(sample) = samples.recv() {
        let line = serde_json::to_string(&sample)?;
        writeln!(out, "{line}")?;
        out.flush()?;
        for message in alerts.check(Instant::now(), sample.ram_mb, sample.vram_mb) {
            warn!("{message}");
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::*;
    use crate::files::{self, Folders};

    #[test]
    fn synthetic_frames_produce_expected_one_percent_low_and_hitch_buckets() {
        let mut tracker = PerformanceTracker::new();
        tracker.record_frame(75.0);
        for _ in 0..96 {
            tracker.record_frame(10.0);
        }
        tracker.record_frame(60.0);
        tracker.record_frame(300.0);
        tracker.record_frame(1200.0);

        let sample = tracker
            .take_window(WindowContext {
                utc: "2026-12-31T00:00:05Z".to_owned(),
                memory_static_mb: Some(1024),
                ram_mb: Some(2048),
                vram_mb: Some(3072),
                cell: "synthetic_cell".to_owned(),
                ping_ms: Some(24),
            })
            .unwrap();
        assert_eq!((sample.schema_version, sample.hitches_50, sample.hitches_250, sample.hitches_1000), (1, 4, 2, 1));
        assert_eq!((sample.frame_time_p99_ms, sample.fps_1pct_low), (1200.0, 0.8));
        assert_eq!((sample.peak_ram_mb, sample.peak_vram_mb), (2048, 3072));

        let ping = PingSummary { latest_ms: Some(24), avg_ms: Some(22.5), max_ms: Some(30), failures: 1 };
        let summary = tracker.summary(12.5, Some(ping));
        assert_eq!((summary.hitches_50, summary.hitches_250, summary.hitches_1000), (4, 2, 1));
        assert_eq!(summary.frame_hitch_events, 3);
        assert_eq!(summary.frame_time_worst_ms, 1200.0);
    }

    #[test]
    fn synthetic_window_rolls_over_at_five_seconds_and_resets_interval() {
        let mut tracker = PerformanceTracker::new();
        for _ in 0..249 {
            tracker.record_frame(20.0);
        }
        assert!(!tracker.window_ready());
        assert!(tracker.take_window_if_ready(WindowContext::default()).is_none());

        tracker.record_frame(20.0);
        let first = tracker
            .take_window_if_ready(WindowContext {
                utc: "2026-12-31T00:00:05Z".to_owned(),
                ..WindowContext::default()
            })
            .unwrap();
        assert_eq!((first.avg_fps, first.frame_time_avg_ms, first.frame_time_p99_ms), (50.0, 20.0, 20.5));
        assert!(!tracker.window_ready());

        tracker.record_frame(100.0);
        let second = tracker
            .take_window(WindowContext { utc: "2026-12-31T00:00:10Z".to_owned(), ..WindowContext::default() })
            .unwrap();
        assert_eq!((second.hitches_50, second.frame_time_max_ms, tracker.frames_tracked()), (1, 100.0, 251));
    }

    #[test]
    fn synthetic_memory_alerts_respect_per_kind_cooldown() {
        let mut alerts = MemoryAlerts::new(MemoryThresholds {
            ram_mb: 8192,
            vram_mb: 6144,
            cooldown: Duration::from_secs(60),
        });
        let start = Instant::now();
        assert!(alerts.check(start, Some(4096), Some(4096)).is_empty());
        assert_eq!(alerts.check(start, Some(9000), Some(4096)).len(), 1);
        assert!(alerts.check(start + Duration::from_secs(30), Some(9500), Some(4096)).is_empty());
        assert_eq!(alerts.check(start + Duration::from_secs(30), Some(9500), Some(7000)).len(), 1);
        assert_eq!(alerts.check(start + Duration::from_secs(61), Some(9500), Some(7000)).len(), 1);
        assert_eq!(alerts.check(start + Duration::from_secs(91), Some(9500), Some(7000)).len(), 1);
    }

    #[test]
    fn synthetic_writer_appends_jsonl_and_writes_summary() {
        let root = std::env::temp_dir().join(format!("synthetic_perf_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        assert!(PerformanceWriter::start(&folders, false).is_none());

        let mut tracker = PerformanceTracker::new();
        for _ in 0..10 {
            tracker.record_frame(16.0);
        }
        let sample = tracker
            .take_window(WindowContext {
                utc: "2026-12-31T00:00:05Z".to_owned(),
                ram_mb: Some(1500),
                vram_mb: Some(2500),
                cell: "synthetic_cell".to_owned(),
                ..WindowContext::default()
            })
            .unwrap();

        let writer = PerformanceWriter::start(&folders, true).unwrap();
        writer.record(sample.clone());
        writer.record(sample);
        drop(writer);

        let lines = std::fs::read_to_string(folders.logs.join("performance.jsonl")).unwrap();
        let parsed: Vec<Value> = lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["schema_version"], 1);
        assert_eq!(parsed[0]["cell"], "synthetic_cell");
        assert_eq!(parsed[0]["peak_vram_mb"], 2500);

        let summary = tracker.summary(5.0, None);
        assert!(write_summary(&folders, false, &summary).unwrap().is_none());
        let path = write_summary(&folders, true, &summary).unwrap().unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["session_seconds"], 5.0);
        assert_eq!(doc["peak_ram_mb"], 1500);
        assert_eq!(doc["peak_vram_mb"], 2500);
        assert!(doc["ping_ms"].is_null());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
