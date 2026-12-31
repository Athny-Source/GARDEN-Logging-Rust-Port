use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clock;
use crate::files::{self, Folders};

pub(crate) const CAPACITY: usize = 60;
pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Sample {
    pub(crate) utc: String,
    pub(crate) fps: f32,
    pub(crate) frame_ms: f32,
    pub(crate) vram_mb: Option<u64>,
    pub(crate) ram_mb: Option<u64>,
    pub(crate) position: Option<[f64; 3]>,
    pub(crate) cell: String,
    pub(crate) npc_count: Option<u32>,
    pub(crate) ping_ms: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DumpKind {
    Event,
    Manual,
    Freeze,
}

impl DumpKind {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Self::Event | Self::Manual => "dump",
            Self::Freeze => "freeze",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RingDump {
    pub(crate) schema_version: u32,
    pub(crate) kind: DumpKind,
    pub(crate) utc: String,
    pub(crate) entries: Vec<Sample>,
}

impl RingDump {
    pub(crate) fn new(kind: DumpKind, utc: String, entries: Vec<Sample>) -> Self {
        Self { schema_version: SCHEMA_VERSION, kind, utc, entries }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Ring {
    capacity: usize,
    entries: VecDeque<Sample>,
}

impl Default for Ring {
    fn default() -> Self {
        Self::new()
    }
}

impl Ring {
    pub(crate) fn new() -> Self {
        Self::with_capacity(CAPACITY)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self { capacity, entries: VecDeque::with_capacity(capacity) }
    }

    pub(crate) fn push(&mut self, mut sample: Sample) {
        if sample.utc.is_empty() {
            sample.utc = clock::now().iso();
        }
        if self.entries.len() == self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(sample);
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<&Sample> {
        self.entries.iter().collect()
    }

    pub(crate) fn snapshot(&self) -> Vec<Sample> {
        self.entries.iter().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

fn dump_filename(kind: DumpKind, seq: u32, compact_stamp: &str) -> String {
    let hhmmss = compact_stamp.split_once('-').map_or(compact_stamp, |(_, time)| time);
    format!("{}_{seq:04}_{hhmmss}.json", kind.prefix())
}

pub(crate) fn write_dump(
    folders: &Folders,
    enabled: bool,
    kind: DumpKind,
    seq: u32,
    entries: &[Sample],
) -> io::Result<Option<PathBuf>> {
    if !enabled {
        return Ok(None);
    }
    let stamp = clock::now();
    let path = folders.logs.join("ring_dumps").join(dump_filename(kind, seq, &stamp.compact()));
    let dump = RingDump::new(kind, stamp.iso(), entries.to_vec());
    files::write_json(&path, &dump)?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{CAPACITY, DumpKind, Ring, Sample, dump_filename, write_dump};
    use crate::files::{self, Folders};

    fn synthetic_sample(second: u32) -> Sample {
        let minute = second / 60;
        let rem = second % 60;
        Sample {
            utc: format!("2026-12-31T00:{minute:02}:{rem:02}Z"),
            fps: 60.0 - (second % 10) as f32,
            frame_ms: 16.5 + (second % 5) as f32,
            vram_mb: Some(2048 + u64::from(second)),
            ram_mb: Some(4096 + u64::from(second)),
            position: Some([f64::from(second), 1.5, -2.5]),
            cell: format!("synthetic_cell_{second}"),
            npc_count: Some(second % 7),
            ping_ms: Some(15 + second % 20),
        }
    }

    #[test]
    fn synthetic_ring_wraps_at_sixty_in_chronological_order() {
        let mut ring = Ring::new();
        assert!(ring.is_empty());
        for second in 0..75_u32 {
            ring.push(synthetic_sample(second));
        }
        assert_eq!(ring.len(), CAPACITY);
        assert!(!ring.is_empty());
        let entries = ring.entries();
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(entries[0].cell, "synthetic_cell_15");
        assert_eq!(entries[CAPACITY - 1].cell, "synthetic_cell_74");
        for pair in entries.windows(2) {
            assert!(pair[0].utc < pair[1].utc);
        }
    }

    #[test]
    fn synthetic_dump_kind_maps_to_filename_prefix() {
        assert_eq!(dump_filename(DumpKind::Event, 1, "20261231-143105"), "dump_0001_143105.json");
        assert_eq!(dump_filename(DumpKind::Manual, 12, "20261231-143105"), "dump_0012_143105.json");
        assert_eq!(dump_filename(DumpKind::Freeze, 3, "20261231-143110"), "freeze_0003_143110.json");
    }

    #[test]
    fn synthetic_dump_writes_schema_kind_and_camel_case_entries() {
        let root = std::env::temp_dir().join(format!("synthetic_ring_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let mut ring = Ring::new();
        ring.push(synthetic_sample(1));
        ring.push(synthetic_sample(2));

        let skipped = write_dump(&folders, false, DumpKind::Event, 1, &ring.snapshot()).unwrap();
        assert!(skipped.is_none());
        assert!(!folders.logs.exists());

        let path = write_dump(&folders, true, DumpKind::Freeze, 7, &ring.snapshot()).unwrap().unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("freeze_0007_") && name.ends_with(".json"), "{name}");

        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["kind"], "freeze");
        assert!(doc["utc"].as_str().is_some_and(|utc| utc.ends_with('Z')));
        let entries = doc["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].get("schema_version").is_none());
        assert_eq!(entries[0]["frameMs"], 17.5);
        assert_eq!(entries[0]["vramMb"], 2049);
        assert_eq!(entries[0]["ramMb"], 4097);
        assert_eq!(entries[0]["npcCount"], 1);
        assert_eq!(entries[0]["pingMs"], 16);
        assert_eq!(entries[1]["cell"], "synthetic_cell_2");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
