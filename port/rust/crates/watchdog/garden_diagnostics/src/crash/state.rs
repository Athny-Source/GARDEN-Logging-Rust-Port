use std::fs;
use std::io;
use std::path::Path;

use bevy::log::warn;
use serde::{Deserialize, Serialize};

use crate::{clock, files};

pub(crate) const SCHEMA_VERSION: u32 = 1;
pub(crate) const FILE_NAME: &str = "last_known_state.json";
pub(crate) const PREV_FILE_NAME: &str = "last_known_state.prev.json";

#[derive(Debug, Clone, Default)]
pub(crate) struct Values {
    pub(crate) uptime_s: f64,
    pub(crate) frame: u64,
    pub(crate) fps: f32,
    pub(crate) frame_ms: f32,
    pub(crate) state: String,
    pub(crate) cell: String,
    pub(crate) position: Option<[f64; 3]>,
    pub(crate) last_event: Option<String>,
    pub(crate) last_input: Option<String>,
    pub(crate) npc_count: Option<usize>,
    pub(crate) ping_ms: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Document {
    pub(crate) schema_version: u32,
    pub(crate) utc: String,
    pub(crate) pid: u32,
    pub(crate) version: String,
    pub(crate) commit: String,
    pub(crate) uptime_s: f64,
    pub(crate) frame: u64,
    pub(crate) fps: f32,
    pub(crate) frame_ms: f32,
    pub(crate) state: String,
    pub(crate) cell: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) position: Option<[f64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) npc_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ping_ms: Option<f32>,
    pub(crate) frozen: bool,
    pub(crate) clean_exit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) freeze_dump: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ring_dump: Option<String>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            utc: String::new(),
            pid: 0,
            version: String::new(),
            commit: String::new(),
            uptime_s: 0.0,
            frame: 0,
            fps: 0.0,
            frame_ms: 0.0,
            state: String::new(),
            cell: String::new(),
            position: None,
            last_event: None,
            last_input: None,
            npc_count: None,
            ping_ms: None,
            frozen: false,
            clean_exit: false,
            freeze_dump: None,
            ring_dump: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Marker {
    version: String,
    commit: String,
    pid: u32,
    pub(crate) values: Values,
    frozen: bool,
    clean_exit: bool,
    freeze_dump: Option<String>,
    ring_dump: Option<String>,
}

impl Marker {
    pub(crate) fn new(version: &str, commit: &str) -> Self {
        Self {
            version: version.to_owned(),
            commit: commit.to_owned(),
            pid: std::process::id(),
            values: Values::default(),
            frozen: false,
            clean_exit: false,
            freeze_dump: None,
            ring_dump: None,
        }
    }

    pub(crate) fn update(&mut self, values: Values) {
        self.values = values;
    }

    pub(crate) fn frozen(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    pub(crate) fn clean_exit(&mut self, clean_exit: bool) {
        self.clean_exit = clean_exit;
    }

    pub(crate) fn freeze_dump(&mut self, path: Option<String>) {
        self.freeze_dump = path;
    }

    pub(crate) fn ring_dump(&mut self, path: Option<String>) {
        self.ring_dump = path;
    }

    pub(crate) fn document(&self) -> Document {
        Document {
            schema_version: SCHEMA_VERSION,
            utc: clock::now().iso(),
            pid: self.pid,
            version: self.version.clone(),
            commit: self.commit.clone(),
            uptime_s: self.values.uptime_s,
            frame: self.values.frame,
            fps: self.values.fps,
            frame_ms: self.values.frame_ms,
            state: self.values.state.clone(),
            cell: self.values.cell.clone(),
            position: self.values.position,
            last_event: self.values.last_event.clone(),
            last_input: self.values.last_input.clone(),
            npc_count: self.values.npc_count,
            ping_ms: self.values.ping_ms,
            frozen: self.frozen,
            clean_exit: self.clean_exit,
            freeze_dump: self.freeze_dump.clone(),
            ring_dump: self.ring_dump.clone(),
        }
    }

    pub(crate) fn write(&mut self, dir: &Path, enabled: bool) {
        if !enabled {
            return;
        }
        let path = dir.join(FILE_NAME);
        let prev = dir.join(PREV_FILE_NAME);
        if let Err(error) = fs::copy(&path, &prev)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!("previous last known state could not be copied: {error}");
        }
        let document = self.document();
        if let Err(error) = files::write_json(&path, &document) {
            warn!("last known state could not be written: {error}");
        }
    }
}

pub(crate) fn read(dir: &Path) -> Option<Document> {
    for name in [FILE_NAME, PREV_FILE_NAME] {
        let path = dir.join(name);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn!("{} could not be read: {error}", path.display());
                continue;
            }
        };
        match serde_json::from_slice::<Document>(&bytes) {
            Ok(document) => return Some(document),
            Err(error) => warn!("{} is not valid JSON: {error}", path.display()),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_writes_marker_and_keeps_prev_on_second_write() {
        let root = std::env::temp_dir().join(format!("synthetic_state_{}", files::unique()));
        let mut marker = Marker::new("0.1.0", "synthetic-commit");
        marker.update(Values {
            uptime_s: 12.5,
            frame: 100,
            fps: 60.0,
            frame_ms: 16.67,
            state: "Playing".into(),
            cell: "0,0".into(),
            position: Some([1.0, 2.0, 3.0]),
            last_event: Some("cell_loaded".into()),
            last_input: Some("KeyW".into()),
            npc_count: Some(4),
            ping_ms: None,
        });
        marker.write(&root, true);

        let first_path = root.join(FILE_NAME);
        let prev_path = root.join(PREV_FILE_NAME);
        assert!(first_path.is_file());
        assert!(!prev_path.exists());

        let first: serde_json::Value = serde_json::from_slice(&fs::read(&first_path).unwrap()).unwrap();
        assert_eq!(first["schemaVersion"], 1);
        assert_eq!(first["uptimeS"], 12.5);
        assert_eq!(first["frame"], 100);
        assert_eq!(first["cleanExit"], false);
        assert_eq!(first["frozen"], false);
        assert_eq!(first["lastEvent"], "cell_loaded");
        assert_eq!(first["lastInput"], "KeyW");
        assert_eq!(first["npcCount"], 4);
        assert!(first.get("pingMs").is_none());
        assert!(first.get("freezeDump").is_none());
        assert!(first.get("ringDump").is_none());

        marker.values.frame = 200;
        marker.frozen(true);
        marker.clean_exit(true);
        marker.freeze_dump(Some("ring_dumps/freeze.json".into()));
        marker.ring_dump(Some("ring_dumps/dump.json".into()));
        marker.write(&root, true);

        assert!(prev_path.is_file());
        let prev: Document = serde_json::from_slice(&fs::read(&prev_path).unwrap()).unwrap();
        let current: Document = serde_json::from_slice(&fs::read(&first_path).unwrap()).unwrap();
        assert_eq!(prev.frame, 100);
        assert!(!prev.clean_exit);
        assert_eq!(current.frame, 200);
        assert!(current.frozen);
        assert!(current.clean_exit);
        assert_eq!(current.freeze_dump.as_deref(), Some("ring_dumps/freeze.json"));
        assert_eq!(current.ring_dump.as_deref(), Some("ring_dumps/dump.json"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn synthetic_disabled_marker_writes_nothing_and_prev_survives_missing_primary() {
        let root = std::env::temp_dir().join(format!("synthetic_state_prev_{}", files::unique()));
        let mut marker = Marker::new("0.1.0", "synthetic-commit");
        marker.write(&root, false);
        assert!(!root.exists());

        marker.values.frame = 10;
        marker.write(&root, true);
        marker.values.frame = 20;
        marker.write(&root, true);
        fs::remove_file(root.join(FILE_NAME)).unwrap();

        let fallback = read(&root).unwrap();
        assert_eq!(fallback.frame, 10);
        fs::remove_dir_all(&root).unwrap();
    }
}
