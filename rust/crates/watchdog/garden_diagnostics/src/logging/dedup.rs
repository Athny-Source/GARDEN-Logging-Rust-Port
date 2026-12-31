use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use bevy::log::tracing::Level;
use bevy::log::warn;
use serde::Deserialize;

pub(crate) const DEFAULT_WINDOW: Duration = Duration::from_secs(5);

const ENVIRONMENT: &str = "GARDEN_LOG_DEDUP";
const MAX_KEYS: usize = 256;
const SAMPLE_LIMIT: usize = 200;

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct FileChoice {
    window_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DedupConfig {
    pub(crate) window: Option<Duration>,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self { window: Some(DEFAULT_WINDOW) }
    }
}

impl DedupConfig {
    pub(crate) fn load(path: &Path) -> Self {
        let override_value = std::env::var(ENVIRONMENT).ok();
        Self::load_with_env(path, override_value.as_deref())
    }

    fn load_with_env(path: &Path, env_value: Option<&str>) -> Self {
        let mut config = read_file_config(path);
        if let Some(raw) = env_value
            && let Some(window) = parse_env(raw)
        {
            config.window = window;
        }
        config
    }
}

fn read_file_config(path: &Path) -> DedupConfig {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return DedupConfig::default(),
        Err(error) => {
            warn!("log dedup config in {} could not be read: {error}", path.display());
            return DedupConfig::default();
        }
    };
    let choice = match serde_json::from_slice::<FileChoice>(&bytes) {
        Ok(choice) => choice,
        Err(error) => {
            warn!("log dedup config in {} is not valid: {error}", path.display());
            return DedupConfig::default();
        }
    };
    match choice.window_seconds {
        Some(0) => DedupConfig { window: None },
        Some(seconds) => DedupConfig { window: Some(Duration::from_secs(seconds)) },
        None => DedupConfig::default(),
    }
}

fn parse_env(raw: &str) -> Option<Option<Duration>> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(None);
    }
    match trimmed.parse::<u64>() {
        Ok(seconds) if seconds > 0 => Some(Some(Duration::from_secs(seconds))),
        _ => {
            warn!("{ENVIRONMENT} must be 'off' or a positive integer of seconds, not {raw:?}");
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Write(Option<String>),
    Suppress,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    level: Level,
    target: String,
    normalised: String,
}

struct Entry {
    started: Duration,
    suppressed: u64,
    sample: String,
    sequence: u64,
}

pub(crate) struct Deduper {
    window: Option<Duration>,
    entries: HashMap<Key, Entry>,
    next_sequence: u64,
    max_keys: usize,
}

impl Deduper {
    pub(crate) fn new(config: DedupConfig) -> Self {
        Self { window: config.window, entries: HashMap::new(), next_sequence: 0, max_keys: MAX_KEYS }
    }

    pub(crate) fn decide(&mut self, level: Level, target: &str, message: &str, now: Duration) -> Decision {
        let Some(window) = self.window else {
            return Decision::Write(None);
        };
        let key = Key { level, target: target.to_owned(), normalised: normalise(message) };
        if let Some(entry) = self.entries.get_mut(&key) {
            if now.saturating_sub(entry.started) >= window {
                let summary = (entry.suppressed > 0)
                    .then(|| format_summary(level, target, &entry.sample, entry.suppressed, window));
                self.next_sequence += 1;
                entry.started = now;
                entry.suppressed = 0;
                entry.sample = clip_sample(message);
                entry.sequence = self.next_sequence;
                return Decision::Write(summary);
            }
            entry.suppressed += 1;
            return Decision::Suppress;
        }
        if self.entries.len() >= self.max_keys
            && let Some(oldest) =
                self.entries.iter().min_by_key(|(_, entry)| entry.sequence).map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
        self.next_sequence += 1;
        self.entries.insert(
            key,
            Entry { started: now, suppressed: 0, sample: clip_sample(message), sequence: self.next_sequence },
        );
        Decision::Write(None)
    }

    pub(crate) fn flush_expired(&mut self, now: Duration) -> Vec<String> {
        let Some(window) = self.window else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        self.entries.retain(|key, entry| {
            if now.saturating_sub(entry.started) >= window {
                if entry.suppressed > 0 {
                    expired.push((
                        entry.sequence,
                        format_summary(key.level, &key.target, &entry.sample, entry.suppressed, window),
                    ));
                }
                false
            } else {
                true
            }
        });
        expired.sort_by_key(|(sequence, _)| *sequence);
        expired.into_iter().map(|(_, line)| line).collect()
    }
}

pub(crate) fn normalise(message: &str) -> String {
    let bytes = message.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    let mut pending_space = false;

    while i < len {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            pending_space = !out.is_empty();
            i += 1;
            continue;
        }
        if !byte.is_ascii() {
            let Some(ch) = message[i..].chars().next() else {
                break;
            };
            if ch.is_whitespace() {
                pending_space = !out.is_empty();
            } else {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(ch);
            }
            i += ch.len_utf8();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }

        let token_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if token_start
            && byte == b'0'
            && i + 2 < len
            && matches!(bytes[i + 1], b'x' | b'X')
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let mut end = i + 2;
            while end < len && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if bytes[i + 2..end].iter().all(u8::is_ascii_hexdigit) {
                out.push('#');
                i = end;
                continue;
            }
        }

        if token_start && byte.is_ascii_hexdigit() {
            let mut end = i;
            while end < len && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            let run = &bytes[i..end];
            let all_hex = run.iter().all(u8::is_ascii_hexdigit);
            let has_digit = run.iter().any(u8::is_ascii_digit);
            let has_letter = run.iter().any(u8::is_ascii_alphabetic);
            if all_hex && has_letter && ((run.len() >= 6 && has_digit) || run.len() >= 12) {
                out.push('#');
                i = end;
                continue;
            }
        }

        if byte.is_ascii_digit() {
            let mut end = i + 1;
            while end < len && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end + 1 < len && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
                end += 2;
                while end < len && bytes[end].is_ascii_digit() {
                    end += 1;
                }
            }
            out.push('#');
            i = end;
            continue;
        }

        out.push(char::from(byte));
        i += 1;
    }

    out
}

fn clip_sample(message: &str) -> String {
    let cleaned = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.len() <= SAMPLE_LIMIT {
        return cleaned;
    }
    let mut end = SAMPLE_LIMIT;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &cleaned[..end])
}

fn format_summary(level: Level, target: &str, sample: &str, count: u64, window: Duration) -> String {
    let times = if count == 1 { "time" } else { "times" };
    let seconds = window.as_secs();
    format!("{level} {target}: {sample} (repeated {count} {times} in the last {seconds}s, suppressed_count={count})")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use bevy::log::tracing::Level;

    use super::{DEFAULT_WINDOW, Decision, DedupConfig, Deduper, MAX_KEYS, normalise};
    use crate::files;

    #[test]
    fn synthetic_volatile_numbers_and_hex_dedup_to_one_line() {
        assert_eq!(normalise("Form 0x1a2b3c failed at frame 42 (dt=16.75ms)"), "Form # failed at frame # (dt=#ms)");
        assert_eq!(normalise("00000A:script:created:35654a97c1734278"), "#:script:created:#");
        assert_eq!(normalise("facade mesh 123456.78  missing"), "facade mesh # missing");

        let mut deduper = Deduper::new(DedupConfig::default());
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "Form 0x1a2b3c failed at 12.5ms", Duration::from_secs(0)),
            Decision::Write(None)
        );
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "Form 0x9f8e7d failed at 99.1ms", Duration::from_secs(1)),
            Decision::Suppress
        );
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "Form 0x000001 failed at 3.0ms", Duration::from_secs(4)),
            Decision::Suppress
        );
    }

    #[test]
    fn synthetic_different_messages_and_levels_stay_separate() {
        let mut deduper = Deduper::new(DedupConfig::default());
        assert_eq!(
            deduper.decide(Level::WARN, "synthetic_a", "texture missing foo.dds", Duration::from_secs(0)),
            Decision::Write(None)
        );
        assert_eq!(
            deduper.decide(Level::WARN, "synthetic_a", "mesh missing bar.nif", Duration::from_secs(1)),
            Decision::Write(None)
        );
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_a", "texture missing foo.dds", Duration::from_secs(1)),
            Decision::Write(None)
        );
        assert_eq!(
            deduper.decide(Level::WARN, "synthetic_b", "texture missing foo.dds", Duration::from_secs(1)),
            Decision::Write(None)
        );
    }

    #[test]
    fn synthetic_window_expiry_emits_summary_with_suppressed_count() {
        let mut deduper = Deduper::new(DedupConfig { window: Some(Duration::from_secs(5)) });
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "bad ref 0x10", Duration::from_secs(10)),
            Decision::Write(None)
        );
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "bad ref 0x11", Duration::from_secs(11)),
            Decision::Suppress
        );
        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "bad ref 0x12", Duration::from_secs(12)),
            Decision::Suppress
        );
        let after = deduper.decide(Level::ERROR, "synthetic_mod", "bad ref 0x13", Duration::from_secs(15));
        let Decision::Write(Some(summary)) = after else {
            panic!("expected summary after window expiry, got {after:?}");
        };
        assert!(summary.contains("ERROR"), "{summary}");
        assert!(summary.contains("bad ref 0x10"), "{summary}");
        assert!(summary.contains("suppressed_count=2"), "{summary}");
        assert!(summary.contains("last 5s"), "{summary}");

        assert_eq!(
            deduper.decide(Level::ERROR, "synthetic_mod", "bad ref 0x14", Duration::from_secs(16)),
            Decision::Suppress
        );
        let flushed = deduper.flush_expired(Duration::from_secs(21));
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].contains("suppressed_count=1"), "{}", flushed[0]);
    }

    #[test]
    fn synthetic_tracked_keys_stay_bounded_and_drop_oldest() {
        let mut deduper = Deduper::new(DedupConfig::default());
        for index in 0..(MAX_KEYS + 40) {
            let message = format!("synthetic_kind_{}", (b'a' + (index % 26) as u8) as char);
            let target = format!("synthetic_target_{index}");
            assert_eq!(
                deduper.decide(Level::WARN, &target, &message, Duration::from_secs(0)),
                Decision::Write(None)
            );
        }
        assert_eq!(deduper.entries.len(), MAX_KEYS);
        assert_eq!(
            deduper.decide(Level::WARN, "synthetic_target_0", "synthetic_kind_a", Duration::from_secs(1)),
            Decision::Write(None)
        );
        let newest = format!("synthetic_target_{}", MAX_KEYS + 39);
        let newest_msg = format!("synthetic_kind_{}", (b'a' + ((MAX_KEYS + 39) % 26) as u8) as char);
        assert_eq!(
            deduper.decide(Level::WARN, &newest, &newest_msg, Duration::from_secs(1)),
            Decision::Suppress
        );
    }

    #[test]
    fn synthetic_config_parses_file_and_applies_env_override() {
        let dir = std::env::temp_dir().join(format!("synthetic_dedup_cfg_{}", files::unique()));
        fs::create_dir_all(&dir).expect("synthetic dir");
        let path = dir.join("log-dedup.json");

        assert_eq!(DedupConfig::load_with_env(&path, None).window, Some(DEFAULT_WINDOW));

        fs::write(&path, r#"{"windowSeconds": 12}"#).expect("synthetic config");
        assert_eq!(DedupConfig::load_with_env(&path, None).window, Some(Duration::from_secs(12)));
        assert_eq!(DedupConfig::load_with_env(&path, Some("off")).window, None);
        assert_eq!(DedupConfig::load_with_env(&path, Some("OFF")).window, None);
        assert_eq!(DedupConfig::load_with_env(&path, Some("3")).window, Some(Duration::from_secs(3)));
        assert_eq!(DedupConfig::load_with_env(&path, Some("0")).window, Some(Duration::from_secs(12)));
        assert_eq!(DedupConfig::load_with_env(&path, Some("synthetic_bad")).window, Some(Duration::from_secs(12)));

        fs::write(&path, r#"{"windowSeconds": 0}"#).expect("synthetic disabled config");
        assert_eq!(DedupConfig::load_with_env(&path, None).window, None);

        fs::write(&path, b"{not json").expect("synthetic invalid config");
        assert_eq!(DedupConfig::load_with_env(&path, None).window, Some(DEFAULT_WINDOW));

        let mut disabled = Deduper::new(DedupConfig { window: None });
        assert_eq!(
            disabled.decide(Level::ERROR, "synthetic_mod", "same", Duration::from_secs(0)),
            Decision::Write(None)
        );
        assert_eq!(
            disabled.decide(Level::ERROR, "synthetic_mod", "same", Duration::from_secs(0)),
            Decision::Write(None)
        );

        fs::remove_dir_all(&dir).expect("synthetic cleanup");
    }
}
