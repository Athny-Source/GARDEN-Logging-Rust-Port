use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bevy::log::warn;
use bevy::prelude::*;
use bevy::render::view::screenshot::{Screenshot, ScreenshotCaptured};
use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crash::state;
use crate::files::{self, Folders};
use crate::{clock, input};

pub(crate) const JPEG_QUALITY: u8 = 85;
pub(crate) const MAX_EDGE: u32 = 2560;
pub(crate) const SNAPSHOT_KEY_ENV: &str = "GARDEN_SNAPSHOT_KEY";

const AUTO_BASE: Duration = Duration::from_secs(10);
const AUTO_CAP: Duration = Duration::from_secs(40);
const QUIET_RESET: Duration = Duration::from_secs(60);
const EVENT_COOLDOWN: Duration = Duration::from_secs(5);
const HITCH_MS: f32 = 50.0;
const DEFER_MS: f32 = 250.0;
const OVERDUE_FACTOR: u32 = 4;
const QUEUE_LIMIT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Auto,
    Event,
    Manual,
}

impl Trigger {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Event => "event",
            Self::Manual => "manual",
        }
    }

    pub(crate) fn lossless(self) -> bool {
        matches!(self, Self::Manual)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Schedule {
    auto_interval: Duration,
    last_auto: Duration,
    last_event: Option<Duration>,
    event_deferred_since: Option<Duration>,
    quiet_since: Option<Duration>,
    hitch_since_auto: bool,
    frame_ms: f32,
}

impl Default for Schedule {
    fn default() -> Self {
        Self::new()
    }
}

impl Schedule {
    pub(crate) fn new() -> Self {
        Self {
            auto_interval: AUTO_BASE,
            last_auto: Duration::ZERO,
            last_event: None,
            event_deferred_since: None,
            quiet_since: None,
            hitch_since_auto: false,
            frame_ms: 0.0,
        }
    }

    pub(crate) fn observe_frame(&mut self, now: Duration, frame_ms: f32) {
        self.frame_ms = frame_ms;
        if frame_ms < HITCH_MS {
            let quiet_start = *self.quiet_since.get_or_insert(now);
            if now.saturating_sub(quiet_start) >= QUIET_RESET {
                self.auto_interval = AUTO_BASE;
            }
            return;
        }
        self.quiet_since = None;
        if frame_ms > HITCH_MS {
            self.hitch_since_auto = true;
        }
    }

    pub(crate) fn due(&mut self, now: Duration, kind: Trigger) -> bool {
        match kind {
            Trigger::Manual => true,
            Trigger::Auto => self.auto_due(now),
            Trigger::Event => self.event_due(now),
        }
    }

    fn auto_due(&mut self, now: Duration) -> bool {
        let elapsed = now.saturating_sub(self.last_auto);
        if elapsed < self.auto_interval
            || (self.frame_ms > DEFER_MS && elapsed < self.auto_interval * OVERDUE_FACTOR)
        {
            return false;
        }
        self.last_auto = now;
        if self.frame_ms > HITCH_MS || self.hitch_since_auto {
            self.auto_interval = (self.auto_interval * 2).min(AUTO_CAP);
        }
        self.hitch_since_auto = false;
        true
    }

    fn event_due(&mut self, now: Duration) -> bool {
        let overdue = EVENT_COOLDOWN * OVERDUE_FACTOR;
        match self.last_event {
            Some(previous) => {
                let elapsed = now.saturating_sub(previous);
                if elapsed < EVENT_COOLDOWN || (self.frame_ms > DEFER_MS && elapsed < overdue) {
                    return false;
                }
            }
            None if self.frame_ms > DEFER_MS => {
                let since = *self.event_deferred_since.get_or_insert(now);
                if now.saturating_sub(since) < overdue {
                    return false;
                }
            }
            None => {}
        }
        self.event_deferred_since = None;
        self.last_event = Some(now);
        true
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Context {
    pub(crate) reason: Option<String>,
    pub(crate) recent_input: Vec<input::Entry>,
    pub(crate) network: Option<Value>,
    pub(crate) audio: Option<Value>,
    pub(crate) assets: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Sidecar {
    #[serde(flatten)]
    pub(crate) state: state::Document,
    pub(crate) trigger: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image_size: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recent_input: Vec<input::Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) network: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) audio: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) assets: Option<Value>,
}

struct Job {
    image: Option<Image>,
    image_error: Option<String>,
    trigger: Trigger,
    image_path: PathBuf,
    state_path: PathBuf,
    state: state::Document,
    context: Context,
}

#[derive(Resource)]
pub(crate) struct Writer {
    sender: Arc<Mutex<Option<SyncSender<Job>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Writer {
    pub(crate) fn start(max_edge: u32, jpeg_quality: u8) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE_LIMIT);
        let worker = thread::Builder::new().name("snapshot-writer".into()).spawn(move || {
            while let Ok(job) = rx.recv() {
                process_job(job, max_edge, jpeg_quality);
            }
        })?;
        Ok(Self { sender: Arc::new(Mutex::new(Some(tx))), worker: Mutex::new(Some(worker)) })
    }

    fn enqueue(&self, job: Job) {
        enqueue_shared(&self.sender, job);
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.sender.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(worker) = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take()
            && worker.join().is_err()
        {
            warn!("the snapshot writer thread failed");
        }
    }
}

fn enqueue_shared(sender: &Mutex<Option<SyncSender<Job>>>, job: Job) {
    let guard = sender.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(tx) = guard.as_ref() else {
        return;
    };
    if let Err(error) = tx.try_send(job) {
        match error {
            TrySendError::Full(_) => warn!("snapshot dropped because the writer queue is full"),
            TrySendError::Disconnected(_) => warn!("snapshot dropped because the writer stopped"),
        }
    }
}

pub(crate) fn run_dir(folders: &Folders) -> PathBuf {
    folders.logs.join("snapshots").join(format!("run-{}-{}", clock::now().compact(), std::process::id()))
}

pub(crate) fn pair_paths(run_dir: &Path, trigger: Trigger, hhmmss: &str) -> (PathBuf, PathBuf) {
    let stem = format!("{}_{hhmmss}", trigger.tag());
    let ext = if trigger.lossless() { "png" } else { "jpg" };
    (run_dir.join(format!("{stem}.{ext}")), run_dir.join(format!("{stem}.json")))
}

fn hhmmss_now() -> String {
    let compact = clock::now().compact();
    compact.rsplit('-').next().unwrap_or(&compact).to_owned()
}

fn downscale(image: DynamicImage, max_edge: u32) -> DynamicImage {
    if max_edge == 0 {
        return image;
    }
    let (width, height) = (image.width(), image.height());
    let longest = width.max(height);
    if longest <= max_edge {
        return image;
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let new_w = ((f64::from(width) * scale).round() as u32).max(1);
    let new_h = ((f64::from(height) * scale).round() as u32).max(1);
    image.resize_exact(new_w, new_h, FilterType::Triangle)
}

pub(crate) fn encode(
    image: DynamicImage,
    lossless: bool,
    jpeg_quality: u8,
    max_edge: u32,
) -> Result<(Vec<u8>, [u32; 2]), String> {
    let scaled = downscale(image, max_edge);
    let rgb = scaled.to_rgb8();
    let size = [rgb.width(), rgb.height()];
    let mut bytes = Vec::new();
    if lossless {
        rgb.write_with_encoder(PngEncoder::new(Cursor::new(&mut bytes)))
            .map_err(|error| error.to_string())?;
    } else {
        rgb.write_with_encoder(JpegEncoder::new_with_quality(Cursor::new(&mut bytes), jpeg_quality))
            .map_err(|error| error.to_string())?;
    }
    Ok((bytes, size))
}

fn process_job(job: Job, max_edge: u32, jpeg_quality: u8) {
    let mut sidecar = Sidecar {
        state: job.state,
        trigger: job.trigger.tag().to_owned(),
        reason: job.context.reason,
        image: None,
        image_size: None,
        image_error: job.image_error,
        recent_input: job.context.recent_input,
        network: job.context.network,
        audio: job.context.audio,
        assets: job.context.assets,
    };
    if let Some(captured) = job.image {
        let written = captured
            .try_into_dynamic()
            .map_err(|error| error.to_string())
            .and_then(|dynamic| encode(dynamic, job.trigger.lossless(), jpeg_quality, max_edge))
            .and_then(|(bytes, size)| {
                files::write_whole(&job.image_path, &bytes).map_err(|error| error.to_string())?;
                Ok(size)
            });
        match written {
            Ok(size) => {
                sidecar.image = job.image_path.file_name().and_then(|name| name.to_str()).map(str::to_owned);
                sidecar.image_size = Some(size);
            }
            Err(error) => {
                warn!("snapshot image {} failed: {error}", job.image_path.display());
                sidecar.image_error = Some(error);
            }
        }
    } else if sidecar.image_error.is_none() {
        sidecar.image_error = Some("headless display: no viewport image".to_owned());
    }
    if let Err(error) = files::write_json(&job.state_path, &sidecar) {
        warn!("snapshot state {} could not be written: {error}", job.state_path.display());
    }
}

pub(crate) fn capture(
    commands: &mut Commands,
    writer: &Writer,
    enabled: bool,
    trigger: Trigger,
    run_dir: Arc<PathBuf>,
    state: state::Document,
    context: Context,
) {
    if !enabled {
        return;
    }
    let (image_path, state_path) = pair_paths(&run_dir, trigger, &hhmmss_now());
    let sender = writer.sender.clone();
    let mut pending = Some((image_path, state_path, state, context));
    commands.spawn(Screenshot::primary_window()).observe(move |captured: On<ScreenshotCaptured>| {
        let Some((image_path, state_path, state, context)) = pending.take() else {
            return;
        };
        enqueue_shared(
            &sender,
            Job {
                image: Some(captured.image.clone()),
                image_error: None,
                trigger,
                image_path,
                state_path,
                state,
                context,
            },
        );
    });
}

pub(crate) fn capture_headless(
    writer: &Writer,
    enabled: bool,
    trigger: Trigger,
    run_dir: &Path,
    state: state::Document,
    context: Context,
    image_error: &str,
) {
    if !enabled {
        return;
    }
    let (image_path, state_path) = pair_paths(run_dir, trigger, &hhmmss_now());
    writer.enqueue(Job {
        image: None,
        image_error: Some(image_error.to_owned()),
        trigger,
        image_path,
        state_path,
        state,
        context,
    });
}

const FUNCTION_KEYS: [KeyCode; 12] = [
    KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F4, KeyCode::F5, KeyCode::F6,
    KeyCode::F7, KeyCode::F8, KeyCode::F9, KeyCode::F10, KeyCode::F11, KeyCode::F12,
];

const LETTER_KEYS: [KeyCode; 26] = [
    KeyCode::KeyA, KeyCode::KeyB, KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyF,
    KeyCode::KeyG, KeyCode::KeyH, KeyCode::KeyI, KeyCode::KeyJ, KeyCode::KeyK, KeyCode::KeyL,
    KeyCode::KeyM, KeyCode::KeyN, KeyCode::KeyO, KeyCode::KeyP, KeyCode::KeyQ, KeyCode::KeyR,
    KeyCode::KeyS, KeyCode::KeyT, KeyCode::KeyU, KeyCode::KeyV, KeyCode::KeyW, KeyCode::KeyX,
    KeyCode::KeyY, KeyCode::KeyZ,
];

fn parse_key(name: &str) -> Option<KeyCode> {
    let key = name.trim().to_ascii_uppercase();
    if let Some(rest) = key.strip_prefix('F')
        && let Ok(number) = rest.parse::<usize>()
        && (1..=FUNCTION_KEYS.len()).contains(&number)
    {
        return Some(FUNCTION_KEYS[number - 1]);
    }
    if key.len() == 1 {
        let byte = key.as_bytes()[0];
        if byte.is_ascii_uppercase() {
            return Some(LETTER_KEYS[usize::from(byte - b'A')]);
        }
    }
    match key.as_str() {
        "PRINTSCREEN" => Some(KeyCode::PrintScreen),
        "SCROLLLOCK" => Some(KeyCode::ScrollLock),
        "PAUSE" => Some(KeyCode::Pause),
        "INSERT" => Some(KeyCode::Insert),
        "HOME" => Some(KeyCode::Home),
        "END" => Some(KeyCode::End),
        _ => None,
    }
}

pub(crate) fn snapshot_key() -> KeyCode {
    let Ok(raw) = std::env::var(SNAPSHOT_KEY_ENV) else {
        return KeyCode::F10;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return KeyCode::F10;
    }
    match parse_key(trimmed) {
        Some(code) => code,
        None => {
            warn!("unknown {SNAPSHOT_KEY_ENV} value {trimmed:?}, using F10");
            KeyCode::F10
        }
    }
}

#[derive(Resource)]
pub(crate) struct SnapshotKey(pub(crate) KeyCode);

impl Default for SnapshotKey {
    fn default() -> Self {
        Self(snapshot_key())
    }
}

#[derive(Resource, Default)]
pub(crate) struct ManualRequest {
    pub(crate) pending: bool,
}

pub(crate) fn key(
    keys: Res<ButtonInput<KeyCode>>,
    bound: Res<SnapshotKey>,
    mut request: ResMut<ManualRequest>,
) {
    if keys.just_pressed(bound.0) {
        request.pending = true;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use image::{ImageFormat, Rgb, RgbImage};

    use super::*;

    #[test]
    fn synthetic_schedule_backoff_quiet_reset_events_and_deferral() {
        let mut schedule = Schedule::new();
        let s = Duration::from_secs;

        schedule.observe_frame(s(5), 60.0);
        assert!(!schedule.due(s(5), Trigger::Auto));
        schedule.observe_frame(s(10), 60.0);
        assert!(schedule.due(s(10), Trigger::Auto));

        schedule.observe_frame(s(20), 60.0);
        assert!(!schedule.due(s(20), Trigger::Auto));
        schedule.observe_frame(s(30), 60.0);
        assert!(schedule.due(s(30), Trigger::Auto));

        schedule.observe_frame(s(69), 60.0);
        assert!(!schedule.due(s(69), Trigger::Auto));
        schedule.observe_frame(s(70), 60.0);
        assert!(schedule.due(s(70), Trigger::Auto));

        schedule.observe_frame(s(71), 16.0);
        schedule.observe_frame(s(131), 16.0);
        assert!(schedule.due(s(131), Trigger::Auto));
        assert!(!schedule.due(s(140), Trigger::Auto));
        assert!(schedule.due(s(141), Trigger::Auto));

        schedule.observe_frame(s(151), 300.0);
        assert!(!schedule.due(s(151), Trigger::Auto));
        assert!(!schedule.due(s(180), Trigger::Auto));
        assert!(schedule.due(s(181), Trigger::Auto));

        schedule.observe_frame(s(200), 16.0);
        assert!(schedule.due(s(200), Trigger::Event));
        assert!(!schedule.due(s(204), Trigger::Event));
        assert!(schedule.due(s(205), Trigger::Event));
        schedule.observe_frame(s(211), 300.0);
        assert!(!schedule.due(s(211), Trigger::Event));
        assert!(schedule.due(s(225), Trigger::Event));

        assert!(schedule.due(s(225), Trigger::Manual));
    }

    #[test]
    fn synthetic_pair_paths_and_key_names_map_as_expected() {
        assert_eq!(parse_key("F10"), Some(KeyCode::F10));
        assert_eq!(parse_key("f9"), Some(KeyCode::F9));
        assert_eq!(parse_key(" p "), Some(KeyCode::KeyP));
        assert_eq!(parse_key("PrintScreen"), Some(KeyCode::PrintScreen));
        assert_eq!(parse_key("NotAKey"), None);

        let dir = Path::new("logs/snapshots/run-20261231-010203-7");
        assert_eq!(pair_paths(dir, Trigger::Auto, "010203"), (dir.join("auto_010203.jpg"), dir.join("auto_010203.json")));
        assert_eq!(pair_paths(dir, Trigger::Event, "010204"), (dir.join("event_010204.jpg"), dir.join("event_010204.json")));
        assert_eq!(pair_paths(dir, Trigger::Manual, "010205"), (dir.join("manual_010205.png"), dir.join("manual_010205.json")));
    }

    #[test]
    fn synthetic_jpeg_encode_downscales_to_capped_edge_and_decodes() {
        let source = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([40, 120, 200])));
        let (bytes, size) = encode(source, false, JPEG_QUALITY, 2).unwrap();
        assert_eq!(size, [2, 2]);
        let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
    }

    #[test]
    fn synthetic_headless_writer_writes_paired_state_json_with_error() {
        let root = std::env::temp_dir().join(format!("synthetic_snapshot_{}", files::unique()));
        let dir = root.join("run-synthetic-1");
        let mut marker = state::Marker::new("0.1.0", "synthetic-commit");
        marker.values.frame = 42;
        let writer = Writer::start(MAX_EDGE, JPEG_QUALITY).unwrap();
        capture_headless(
            &writer,
            true,
            Trigger::Manual,
            &dir,
            marker.document(),
            Context { reason: Some("synthetic".into()), ..Context::default() },
            "headless display: no viewport image",
        );
        drop(writer);

        let files: Vec<PathBuf> = fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().path()).collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].extension().and_then(|ext| ext.to_str()), Some("json"));
        let parsed: Sidecar = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(parsed.state.schema_version, 1);
        assert_eq!(parsed.state.frame, 42);
        assert_eq!(parsed.trigger, "manual");
        assert_eq!(parsed.image_error.as_deref(), Some("headless display: no viewport image"));
        assert!(parsed.image.is_none());
        assert!(parsed.network.is_none());
        fs::remove_dir_all(&root).unwrap();
    }
}
