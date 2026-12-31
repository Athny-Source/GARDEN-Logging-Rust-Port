use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bevy::log::warn;
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::files::Folders;

pub(crate) const ENVIRONMENT: &str = "GARDEN_LATENCY_TARGETS";
pub(crate) const SCHEMA_VERSION: u32 = 1;
pub(crate) const MAX_TARGETS: usize = 8;
pub(crate) const MAX_TARGET_LEN: usize = 256;
pub(crate) const DEFAULT_INTERVAL_SECS: u64 = 15;
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 1500;
pub(crate) const DEFAULT_WARN_MS: u32 = 200;
pub(crate) const ALERT_COOLDOWN_SECS: u64 = 60;

const MIN_INTERVAL_SECS: u64 = 1;
const MIN_TIMEOUT_MS: u64 = 50;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProbeConfig {
    pub(crate) targets: Vec<String>,
    pub(crate) interval_seconds: u64,
    pub(crate) timeout_ms: u64,
    pub(crate) warn_ms: u32,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            interval_seconds: DEFAULT_INTERVAL_SECS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            warn_ms: DEFAULT_WARN_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetResult {
    pub(crate) target: String,
    pub(crate) ms: Option<u32>,
    pub(crate) ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProbeRound {
    pub(crate) schema_version: u32,
    pub(crate) utc: String,
    pub(crate) results: Vec<TargetResult>,
}

impl ProbeRound {
    pub(crate) fn new(utc: String, results: Vec<TargetResult>) -> Self {
        Self { schema_version: SCHEMA_VERSION, utc, results }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Latest {
    pub(crate) ms: Option<u32>,
    pub(crate) target: Option<String>,
    pub(crate) utc: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Stats {
    pub(crate) latest_ms: Option<u32>,
    pub(crate) avg_ms: Option<f32>,
    pub(crate) max_ms: Option<u32>,
    pub(crate) failures: u64,
    pub(crate) samples: u64,
}

#[derive(Debug, Default)]
struct ProbeState {
    latest: Latest,
    samples: u64,
    failures: u64,
    ok_samples: u64,
    ok_ms_sum: u64,
    max_ms: Option<u32>,
}

impl ProbeState {
    fn record(&mut self, utc: &str, result: &TargetResult) {
        self.samples += 1;
        if result.ok
            && let Some(ms) = result.ms
        {
            self.ok_samples += 1;
            self.ok_ms_sum = self.ok_ms_sum.saturating_add(u64::from(ms));
            self.max_ms = Some(self.max_ms.map_or(ms, |current| current.max(ms)));
            self.latest = Latest { ms: Some(ms), target: Some(result.target.clone()), utc: Some(utc.to_owned()) };
        } else {
            self.failures += 1;
        }
    }

    fn stats(&self) -> Stats {
        let avg_ms = (self.ok_samples > 0)
            .then(|| ((self.ok_ms_sum as f64 / self.ok_samples as f64 * 10.0).round() / 10.0) as f32);
        Stats { latest_ms: self.latest.ms, avg_ms, max_ms: self.max_ms, failures: self.failures, samples: self.samples }
    }
}

#[derive(Debug)]
struct AlertCooldown {
    warn_ms: u32,
    cooldown: Duration,
    last_alert: BTreeMap<String, Instant>,
}

impl AlertCooldown {
    fn new(warn_ms: u32, cooldown: Duration) -> Self {
        Self { warn_ms, cooldown, last_alert: BTreeMap::new() }
    }

    fn evaluate(&mut self, now: Instant, result: &TargetResult) -> Option<String> {
        let message = if !result.ok {
            format!("latency probe failed for {}", result.target)
        } else if let Some(ms) = result.ms
            && ms > self.warn_ms
        {
            format!("latency probe high for {}: {ms} ms > {} ms", result.target, self.warn_ms)
        } else {
            return None;
        };
        if self.last_alert.get(&result.target).is_some_and(|last| now.saturating_duration_since(*last) < self.cooldown) {
            return None;
        }
        self.last_alert.insert(result.target.clone(), now);
        Some(message)
    }
}

pub(crate) fn config_path(folders: &Folders) -> PathBuf {
    folders.event_choice.with_file_name("network.json")
}

fn validate_target(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty latency target".to_owned());
    }
    if trimmed.len() > MAX_TARGET_LEN {
        return Err(format!("latency target exceeds {MAX_TARGET_LEN} bytes"));
    }
    if trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!("{trimmed:?} contains whitespace or control characters"));
    }
    let Some((host, port)) = trimmed.rsplit_once(':') else {
        return Err(format!("{trimmed:?} must be formatted as host:port"));
    };
    if host.is_empty() {
        return Err(format!("{trimmed:?} is missing a host"));
    }
    match port.parse::<u16>() {
        Ok(0) => Err(format!("{trimmed:?} must use a non-zero port")),
        Ok(_) => Ok(trimmed.to_owned()),
        Err(_) => Err(format!("{trimmed:?} has an invalid port")),
    }
}

fn sanitize_targets(raw: impl IntoIterator<Item = String>) -> (Vec<String>, Vec<String>) {
    let mut valid = Vec::new();
    let mut problems = Vec::new();
    for entry in raw {
        if entry.trim().is_empty() {
            continue;
        }
        match validate_target(&entry) {
            Ok(target) if valid.contains(&target) => {}
            Ok(target) if valid.len() >= MAX_TARGETS => {
                problems.push(format!("ignoring latency target {target:?}: limit is {MAX_TARGETS}"));
            }
            Ok(target) => valid.push(target),
            Err(problem) => problems.push(problem),
        }
    }
    (valid, problems)
}

pub(crate) fn parse_config(json: Option<&str>, env_list: Option<&str>) -> (ProbeConfig, Vec<String>) {
    let mut problems = Vec::new();
    let mut config = match json {
        Some(text) => serde_json::from_str::<ProbeConfig>(text).unwrap_or_else(|error| {
            problems.push(format!("network.json could not be parsed: {error}"));
            ProbeConfig::default()
        }),
        None => ProbeConfig::default(),
    };
    let mut combined = config.targets;
    if let Some(list) = env_list {
        combined.extend(list.split(',').map(str::to_owned));
    }
    let (targets, target_problems) = sanitize_targets(combined);
    problems.extend(target_problems);
    config.targets = targets;
    config.interval_seconds = config.interval_seconds.max(MIN_INTERVAL_SECS);
    config.timeout_ms = config.timeout_ms.max(MIN_TIMEOUT_MS);
    (config, problems)
}

pub(crate) fn load_config(folders: &Folders) -> ProbeConfig {
    let path = config_path(folders);
    let json = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            warn!("{} could not be read: {error}", path.display());
            None
        }
    };
    let env_list = std::env::var(ENVIRONMENT).ok();
    let (config, problems) = parse_config(json.as_deref(), env_list.as_deref());
    for problem in problems {
        warn!("{problem}");
    }
    config
}

pub(crate) struct LatencyProbe {
    shared: Arc<Mutex<ProbeState>>,
    stop: Mutex<Option<Sender<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LatencyProbe {
    pub(crate) fn start(folders: &Folders, enabled: bool, mut config: ProbeConfig) -> Option<Self> {
        if !enabled {
            return None;
        }
        let (targets, problems) = sanitize_targets(config.targets);
        for problem in problems {
            warn!("{problem}");
        }
        config.targets = targets;
        config.interval_seconds = config.interval_seconds.max(MIN_INTERVAL_SECS);
        config.timeout_ms = config.timeout_ms.max(MIN_TIMEOUT_MS);
        if config.targets.is_empty() {
            warn!("latency probe not started: no targets configured");
            return None;
        }
        let shared = Arc::new(Mutex::new(ProbeState::default()));
        let worker_state = Arc::clone(&shared);
        let log_path = folders.logs.join("network.jsonl");
        let (stop, stopped) = mpsc::channel();
        let worker = thread::Builder::new().name("latency-probe".into()).spawn(move || {
            probe_loop(&log_path, &config, &worker_state, &stopped);
        });
        match worker {
            Ok(worker) => Some(Self { shared, stop: Mutex::new(Some(stop)), worker: Mutex::new(Some(worker)) }),
            Err(error) => {
                warn!("latency probe thread could not start: {error}");
                None
            }
        }
    }

    pub(crate) fn latest(&self) -> Latest {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).latest.clone()
    }

    pub(crate) fn stats(&self) -> Stats {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).stats()
    }

    pub(crate) fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take()
            && worker.join().is_err()
        {
            warn!("latency probe thread panicked");
        }
    }
}

impl Drop for LatencyProbe {
    fn drop(&mut self) {
        self.stop();
    }
}

fn should_stop(stopped: &Receiver<()>) -> bool {
    matches!(stopped.try_recv(), Ok(()) | Err(TryRecvError::Disconnected))
}

fn probe_target(target: &str, timeout: Duration) -> TargetResult {
    let started = Instant::now();
    let resolved = target.to_socket_addrs().ok().and_then(|mut addrs| addrs.next());
    let ok = resolved.is_some_and(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok());
    let elapsed_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    TargetResult { target: target.to_owned(), ms: ok.then_some(elapsed_ms), ok }
}

fn append_round(path: &Path, round: &ProbeRound) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", serde_json::to_string(round)?)?;
    file.flush()
}

fn probe_loop(log_path: &Path, config: &ProbeConfig, shared: &Mutex<ProbeState>, stopped: &Receiver<()>) {
    let interval = Duration::from_secs(config.interval_seconds);
    let timeout = Duration::from_millis(config.timeout_ms);
    let mut alerts = AlertCooldown::new(config.warn_ms, Duration::from_secs(ALERT_COOLDOWN_SECS));
    loop {
        let mut results = Vec::with_capacity(config.targets.len());
        let utc = clock::now().iso();
        for target in &config.targets {
            if should_stop(stopped) {
                return;
            }
            let result = probe_target(target, timeout);
            if let Some(warning) = alerts.evaluate(Instant::now(), &result) {
                warn!("{warning}");
            }
            shared.lock().unwrap_or_else(PoisonError::into_inner).record(&utc, &result);
            results.push(result);
        }
        if !results.is_empty()
            && let Err(error) = append_round(log_path, &ProbeRound::new(utc, results))
        {
            warn!("network latency log failed: {error}");
        }
        match stopped.recv_timeout(interval) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::*;
    use crate::files::{self, Folders};

    #[test]
    fn synthetic_config_defaults_to_no_targets_and_merges_json_and_env() {
        let (empty, problems) = parse_config(None, None);
        assert!(empty.targets.is_empty() && problems.is_empty());
        assert_eq!(
            (empty.interval_seconds, empty.timeout_ms, empty.warn_ms),
            (DEFAULT_INTERVAL_SECS, DEFAULT_TIMEOUT_MS, DEFAULT_WARN_MS)
        );

        let json = r#"{"targets":["1.1.1.1:53","bad-target"],"intervalSeconds":20,"timeoutMs":1200,"warnMs":150}"#;
        let (config, problems) = parse_config(Some(json), Some("1.1.1.1:53,8.8.8.8:53,game.example:27015"));
        assert_eq!(config.targets, vec!["1.1.1.1:53", "8.8.8.8:53", "game.example:27015"]);
        assert_eq!((config.interval_seconds, config.timeout_ms, config.warn_ms, problems.len()), (20, 1200, 150, 1));
    }

    #[test]
    fn synthetic_config_bounds_target_count_and_length() {
        let many: Vec<String> = (1..=12).map(|index| format!("10.0.0.{index}:53")).collect();
        let (config, problems) = parse_config(None, Some(&many.join(",")));
        assert_eq!((config.targets.len(), problems.len()), (MAX_TARGETS, 4));

        let too_long = format!("{}:53", "a".repeat(300));
        let (config, problems) = parse_config(None, Some(&too_long));
        assert!(config.targets.is_empty() && problems.len() == 1);
    }

    #[test]
    fn synthetic_alert_cooldown_tracks_thresholds_and_failures_per_target() {
        let mut cooldown = AlertCooldown::new(200, Duration::from_secs(60));
        let start = Instant::now();
        let ok_fast = TargetResult { target: "1.1.1.1:53".to_owned(), ms: Some(25), ok: true };
        let ok_slow = TargetResult { target: "1.1.1.1:53".to_owned(), ms: Some(250), ok: true };
        let failed = TargetResult { target: "8.8.8.8:53".to_owned(), ms: None, ok: false };

        assert!(cooldown.evaluate(start, &ok_fast).is_none());
        assert!(cooldown.evaluate(start, &ok_slow).is_some());
        assert!(cooldown.evaluate(start + Duration::from_secs(30), &ok_slow).is_none());
        assert!(cooldown.evaluate(start + Duration::from_secs(30), &failed).is_some());
        assert!(cooldown.evaluate(start + Duration::from_secs(45), &failed).is_none());
        assert!(cooldown.evaluate(start + Duration::from_secs(60), &ok_slow).is_some());
        assert!(cooldown.evaluate(start + Duration::from_secs(90), &failed).is_some());
    }

    #[test]
    fn synthetic_round_jsonl_shape_and_disabled_start() {
        let root = std::env::temp_dir().join(format!("synthetic_latency_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let config = ProbeConfig { targets: vec!["1.1.1.1:53".to_owned()], ..ProbeConfig::default() };
        assert!(LatencyProbe::start(&folders, false, config).is_none());
        assert!(LatencyProbe::start(&folders, true, ProbeConfig::default()).is_none());

        let round = ProbeRound::new(
            "2026-12-31T00:00:15Z".to_owned(),
            vec![
                TargetResult { target: "1.1.1.1:53".to_owned(), ms: Some(12), ok: true },
                TargetResult { target: "127.0.0.1:1".to_owned(), ms: None, ok: false },
            ],
        );
        let path = folders.logs.join("network.jsonl");
        append_round(&path, &round).unwrap();

        let line: Value = serde_json::from_str(std::fs::read_to_string(&path).unwrap().trim()).unwrap();
        assert_eq!(line["schema_version"], 1);
        assert_eq!(line["utc"], "2026-12-31T00:00:15Z");
        let results = line["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["target"], "1.1.1.1:53");
        assert_eq!(results[0]["ms"], 12);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["ok"], false);
        assert!(results[1]["ms"].is_null());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
