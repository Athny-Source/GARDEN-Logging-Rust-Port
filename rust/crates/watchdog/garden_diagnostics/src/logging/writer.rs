use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use bevy::log::tracing::Level;

use super::LogEntry;
use super::dedup::{Decision, DedupConfig, Deduper};
use crate::{clock, files};

const PREFIX: &str = "gardenbevy-";
const KEPT_FILES: usize = 10;
const PART_BYTES: usize = 5 * 1024 * 1024;
const IDLE_FLUSH: Duration = Duration::from_secs(1);

pub(super) fn start(logs: &Path, lines: Receiver<LogEntry>) -> io::Result<PathBuf> {
    fs::create_dir_all(logs)?;
    let old = files::files_named(logs, PREFIX, "log")?;
    for path in old.iter().take(old.len().saturating_sub(KEPT_FILES - 1)) {
        if let Err(error) = fs::remove_file(path) {
            eprintln!("could not remove the old log {}: {error}", path.display());
        }
    }
    let name = format!("{PREFIX}{}-{}", clock::now().compact(), std::process::id());
    let first = logs.join(format!("{name}.log"));
    let file = File::create(&first)?;
    let logs = logs.to_path_buf();
    thread::Builder::new().name("log-file".into()).spawn(move || {
        if let Err(error) = write(&logs, &name, file, &lines) {
            eprintln!("the log file stopped: {error}");
        }
    })?;
    Ok(first)
}

fn write_line(out: &mut BufWriter<File>, size: &mut usize, line: &str) -> io::Result<()> {
    writeln!(out, "{line}")?;
    *size += line.len() + 1;
    Ok(())
}

fn rotate(logs: &Path, name: &str, out: BufWriter<File>, part: usize) -> io::Result<BufWriter<File>> {
    drop(out);
    let newest = logs.join(format!("{name}.log"));
    fs::rename(&newest, logs.join(format!("{name}-part{part}.log")))?;
    Ok(BufWriter::new(File::create(newest)?))
}

fn write(logs: &Path, name: &str, file: File, lines: &Receiver<LogEntry>) -> io::Result<()> {
    let config = logs
        .parent()
        .map(|root| DedupConfig::load(&root.join("log-dedup.json")))
        .unwrap_or_default();
    let mut deduper = Deduper::new(config);
    let start = Instant::now();
    let mut out = BufWriter::new(file);
    let (mut size, mut part) = (0_usize, 1_usize);
    loop {
        match lines.recv_timeout(IDLE_FLUSH) {
            Ok(first) => {
                for entry in std::iter::once(first).chain(lines.try_iter()) {
                    let now = start.elapsed();
                    match deduper.decide(entry.level, &entry.target, &entry.message, now) {
                        Decision::Write(summary) => {
                            if let Some(summary) = summary {
                                write_line(&mut out, &mut size, &summary)?;
                            }
                            write_line(&mut out, &mut size, &entry.line)?;
                            if entry.level == Level::ERROR {
                                out.flush()?;
                            }
                        }
                        Decision::Suppress => {}
                    }
                }
                for summary in deduper.flush_expired(start.elapsed()) {
                    write_line(&mut out, &mut size, &summary)?;
                }
                out.flush()?;
                if size >= PART_BYTES {
                    part += 1;
                    size = 0;
                    out = rotate(logs, name, out, part)?;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let expired = deduper.flush_expired(start.elapsed());
                if !expired.is_empty() {
                    for summary in expired {
                        write_line(&mut out, &mut size, &summary)?;
                    }
                    out.flush()?;
                    if size >= PART_BYTES {
                        part += 1;
                        size = 0;
                        out = rotate(logs, name, out, part)?;
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                for summary in deduper.flush_expired(start.elapsed()) {
                    write_line(&mut out, &mut size, &summary)?;
                }
                out.flush()?;
                return Ok(());
            }
        }
    }
}
