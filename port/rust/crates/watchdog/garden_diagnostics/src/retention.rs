use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::log::warn;

use crate::files::{self, Folders};

const KEPT_SNAPSHOT_RUNS: usize = 5;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const KEPT_RING_DUMPS: usize = 100;
const RUN_PREFIX: &str = "run-";

struct SizedFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

pub(crate) fn prune(folders: &Folders) {
    prune_with_limits(folders, KEPT_SNAPSHOT_RUNS, MAX_BYTES, KEPT_RING_DUMPS);
}

fn prune_with_limits(folders: &Folders, kept_runs: usize, max_bytes: u64, kept_dumps: usize) {
    prune_snapshots(&folders.logs.join("snapshots"), kept_runs, max_bytes);
    prune_crash_zips(&folders.crashes, max_bytes);
    prune_ring_dumps(&folders.logs.join("ring_dumps"), kept_dumps);
}

fn prune_snapshots(root: &Path, kept_runs: usize, max_bytes: u64) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            warn!("could not read snapshot folder {}: {error}", root.display());
            return;
        }
    };
    let mut runs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!("could not inspect snapshot entry in {}: {error}", root.display());
                continue;
            }
        };
        let path = entry.path();
        let is_run = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(RUN_PREFIX));
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_run && is_dir {
            runs.push(path);
        }
    }
    runs.sort();
    let drop_count = runs.len().saturating_sub(kept_runs);
    for old in &runs[..drop_count] {
        if let Err(error) = fs::remove_dir_all(old) {
            warn!("could not remove old snapshot run {}: {error}", old.display());
        }
    }
    for kept in &runs[drop_count..] {
        let mut files = Vec::new();
        collect_files(kept, &mut files);
        trim_files_to_cap(files, max_bytes);
    }
}

fn prune_crash_zips(crashes: &Path, max_bytes: u64) {
    let paths = match files::files_named(crashes, "", "zip") {
        Ok(paths) => paths,
        Err(error) => {
            warn!("could not list crash archives in {}: {error}", crashes.display());
            return;
        }
    };
    let mut archives = Vec::new();
    for path in paths {
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => archives.push(SizedFile {
                path,
                size: meta.len(),
                modified: meta.modified().unwrap_or(UNIX_EPOCH),
            }),
            Ok(_) => {}
            Err(error) => warn!("could not inspect crash archive {}: {error}", path.display()),
        }
    }
    trim_files_to_cap(archives, max_bytes);
}

fn prune_ring_dumps(ring_dumps: &Path, kept_dumps: usize) {
    let dumps = match files::files_named(ring_dumps, "", "json") {
        Ok(dumps) => dumps,
        Err(error) => {
            warn!("could not list ring dumps in {}: {error}", ring_dumps.display());
            return;
        }
    };
    for path in dumps.iter().take(dumps.len().saturating_sub(kept_dumps)) {
        if let Err(error) = fs::remove_file(path) {
            warn!("could not remove old ring dump {}: {error}", path.display());
        }
    }
}

fn collect_files(dir: &Path, out: &mut Vec<SizedFile>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            warn!("could not read {}: {error}", dir.display());
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!("could not inspect entry in {}: {error}", dir.display());
                continue;
            }
        };
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                warn!("could not inspect {}: {error}", path.display());
                continue;
            }
        };
        if kind.is_dir() {
            collect_files(&path, out);
        } else if kind.is_file() {
            match entry.metadata() {
                Ok(meta) => out.push(SizedFile {
                    path,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(UNIX_EPOCH),
                }),
                Err(error) => warn!("could not stat {}: {error}", path.display()),
            }
        }
    }
}

fn trim_files_to_cap(mut files: Vec<SizedFile>, max_bytes: u64) {
    let mut total: u64 = files.iter().map(|file| file.size).sum();
    if total <= max_bytes {
        return;
    }
    files.sort_by(|left, right| left.modified.cmp(&right.modified).then_with(|| left.path.cmp(&right.path)));
    for file in files {
        if total <= max_bytes {
            break;
        }
        match fs::remove_file(&file.path) {
            Ok(()) => total = total.saturating_sub(file.size),
            Err(error) => warn!("could not remove {}: {error}", file.path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{prune, prune_with_limits};
    use crate::files::{self, Folders};

    fn synthetic_folders(tag: &str) -> (PathBuf, Folders) {
        let root = std::env::temp_dir().join(format!("synthetic_retention_{tag}_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        (root, folders)
    }

    #[test]
    fn synthetic_snapshot_runs_keep_newest_five_and_leave_unrelated_untouched() {
        let (root, folders) = synthetic_folders("runs");
        let snapshots = folders.logs.join("snapshots");
        for index in 1..=7 {
            let run = snapshots.join(format!("run-2026010{index}-000000-{index}"));
            files::write_whole(&run.join("auto_001.jpg"), b"synthetic").expect("synthetic snapshot");
        }
        let unrelated = snapshots.join("keep_me");
        files::write_whole(&unrelated.join("note.txt"), b"synthetic").expect("synthetic note");
        let state = folders.logs.join("state").join("last_known_state.json");
        files::write_whole(&state, b"{}").expect("synthetic state");

        prune(&folders);

        for index in 1..=2 {
            assert!(!snapshots.join(format!("run-2026010{index}-000000-{index}")).exists());
        }
        for index in 3..=7 {
            assert!(snapshots.join(format!("run-2026010{index}-000000-{index}")).is_dir());
        }
        assert!(unrelated.join("note.txt").is_file());
        assert!(state.is_file());

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }

    #[test]
    fn synthetic_oversized_run_folder_trims_oldest_files_under_cap() {
        let (root, folders) = synthetic_folders("cap");
        let run = folders.logs.join("snapshots").join("run-20260101-000000-1");
        let payload = [b'x'; 400];
        for index in 1..=4 {
            files::write_whole(&run.join(format!("auto_{index:03}.jpg")), &payload).expect("synthetic image");
        }

        prune_with_limits(&folders, 5, 900, 100);

        assert!(!run.join("auto_001.jpg").exists());
        assert!(!run.join("auto_002.jpg").exists());
        assert!(run.join("auto_003.jpg").is_file());
        assert!(run.join("auto_004.jpg").is_file());

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }

    #[test]
    fn synthetic_crash_zips_capped_oldest_first_while_session_and_dumps_stay() {
        let (root, folders) = synthetic_folders("crashes");
        let payload = [b'z'; 300];
        for index in 1..=4 {
            files::write_whole(&folders.crashes.join(format!("crash-2026010{index}.zip")), &payload)
                .expect("synthetic crash zip");
        }
        let session = folders.crashes.join("session-4242.json");
        files::write_whole(&session, b"{}").expect("synthetic session");
        let dump = folders.dumps.join("synthetic.dmp");
        files::write_whole(&dump, &[b'd'; 1000]).expect("synthetic dump");

        prune_with_limits(&folders, 5, 700, 100);

        assert!(!folders.crashes.join("crash-20260101.zip").exists());
        assert!(!folders.crashes.join("crash-20260102.zip").exists());
        assert!(folders.crashes.join("crash-20260103.zip").is_file());
        assert!(folders.crashes.join("crash-20260104.zip").is_file());
        assert!(session.is_file());
        assert!(dump.is_file());

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }

    #[test]
    fn synthetic_ring_dumps_capped_to_one_hundred() {
        let (root, folders) = synthetic_folders("ring_dumps");
        let dumps = folders.logs.join("ring_dumps");
        for index in 1..=105 {
            files::write_whole(&dumps.join(format!("ring-{index:04}.json")), b"{}").expect("synthetic dump");
        }

        prune(&folders);

        for index in 1..=5 {
            assert!(!dumps.join(format!("ring-{index:04}.json")).exists());
        }
        for index in 6..=105 {
            assert!(dumps.join(format!("ring-{index:04}.json")).is_file());
        }

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }
}
