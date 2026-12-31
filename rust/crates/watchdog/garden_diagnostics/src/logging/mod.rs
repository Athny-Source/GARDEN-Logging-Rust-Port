pub(crate) mod dedup;
mod layer;
mod writer;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use bevy::log::tracing::Level;

pub use layer::log_layer;

const KEPT_LINES: usize = 400;
const MAX_QUEUED_ERRORS: usize = 64;
const MAX_SEEN_ERRORS: usize = 256;

#[derive(Debug, Default)]
struct Recent {
    lines: VecDeque<String>,
    threads: BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct RuntimeErrors {
    seen: HashSet<String>,
    queue: VecDeque<(String, String)>,
}

#[derive(Debug)]
pub(super) struct LogEntry {
    pub(super) line: String,
    pub(super) level: Level,
    pub(super) target: String,
    pub(super) message: String,
}

#[derive(Debug, Clone, bevy::prelude::Resource)]
pub(crate) struct Journal {
    recent: Arc<Mutex<Recent>>,
    errors: Arc<Mutex<RuntimeErrors>>,
    error_count: Arc<AtomicU64>,
    file: Sender<LogEntry>,
    path: PathBuf,
}

fn error_key(target: &str, message: &str) -> String {
    let mut end = message.len().min(200);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{target}: {}", &message[..end])
}

impl Journal {
    pub(crate) fn open(logs: &Path) -> std::io::Result<Self> {
        let (file, lines) = mpsc::channel();
        let path = writer::start(logs, lines)?;
        Ok(Self {
            recent: Arc::default(),
            errors: Arc::default(),
            error_count: Arc::default(),
            file,
            path,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn push(&self, thread: &str, line: String, level: Level, target: &str, message: &str) {
        if let Ok(mut recent) = self.recent.lock() {
            if recent.lines.len() == KEPT_LINES {
                recent.lines.pop_front();
            }
            recent.lines.push_back(line.clone());
            recent.threads.insert(thread.to_owned(), line.clone());
        }
        let entry = LogEntry { line, level, target: target.to_owned(), message: message.to_owned() };
        if self.file.send(entry).is_err() {
            eprintln!("the log file writer has stopped");
        }
    }

    pub(crate) fn try_push(&self, thread: &str, line: String) {
        if let Ok(mut recent) = self.recent.try_lock() {
            if recent.lines.len() == KEPT_LINES {
                recent.lines.pop_front();
            }
            recent.lines.push_back(line.clone());
            recent.threads.insert(thread.to_owned(), line.clone());
        }
        let entry = LogEntry { level: Level::ERROR, target: thread.to_owned(), message: line.clone(), line };
        let _ = self.file.send(entry);
    }

    pub(crate) fn record_error(&self, target: &str, message: String) {
        let Ok(mut errors) = self.errors.try_lock() else {
            return;
        };
        let key = error_key(target, &message);
        if errors.seen.contains(&key) {
            return;
        }
        if errors.seen.len() < MAX_SEEN_ERRORS {
            errors.seen.insert(key);
        } else {
            return;
        }
        if errors.queue.len() < MAX_QUEUED_ERRORS {
            errors.queue.push_back((target.to_owned(), message));
        }
        self.error_count.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn error_count(&self) -> u64 {
        self.error_count.load(Ordering::Relaxed)
    }

    pub(crate) fn take_errors(&self) -> Vec<(String, String)> {
        let Ok(mut errors) = self.errors.try_lock() else {
            return Vec::new();
        };
        errors.queue.drain(..).collect()
    }

    pub(crate) fn tail(&self, lines: usize) -> Vec<String> {
        let Ok(recent) = self.recent.try_lock() else {
            return Vec::new();
        };
        recent.lines.iter().skip(recent.lines.len().saturating_sub(lines)).cloned().collect()
    }

    pub(crate) fn threads(&self) -> BTreeMap<String, String> {
        self.recent.try_lock().map(|recent| recent.threads.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_runtime_errors_are_deduped_and_bounded() {
        let (file, _lines) = mpsc::channel();
        let journal = Journal {
            recent: Arc::default(),
            errors: Arc::default(),
            error_count: Arc::default(),
            file,
            path: PathBuf::from("synthetic.log"),
        };
        journal.record_error("synthetic_mod", "boom".to_owned());
        journal.record_error("synthetic_mod", "boom".to_owned());
        for index in 0..(MAX_QUEUED_ERRORS + 20) {
            journal.record_error("synthetic_mod", format!("err {index}"));
        }
        let drained = journal.take_errors();
        assert_eq!(drained.len(), MAX_QUEUED_ERRORS);
        assert_eq!(drained[0], ("synthetic_mod".to_owned(), "boom".to_owned()));
        assert!(journal.take_errors().is_empty());
    }
}
