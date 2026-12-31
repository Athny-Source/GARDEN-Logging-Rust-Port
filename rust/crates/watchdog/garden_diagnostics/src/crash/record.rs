use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bevy::log::warn;
use serde::{Deserialize, Serialize};
use sysinfo::{Pid, ProcessesToUpdate, System};

use crate::facts::Facts;
use crate::files::{self, Folders};
use crate::hub::Hub;
use crate::{clock, report};

const SCHEMA_VERSION: u32 = 1;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Record {
    #[serde(default = "schema_version")]
    pub(crate) schema_version: u32,
    pub(crate) pid: u32,
    pub(crate) started_utc: String,
    pub(crate) updated_utc: String,
    pub(crate) version: String,
    pub(crate) commit: String,
    pub(crate) log_file: PathBuf,
    pub(crate) stalled: Option<String>,
    pub(crate) facts: Facts,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            pid: 0,
            started_utc: String::new(),
            updated_utc: String::new(),
            version: String::new(),
            commit: String::new(),
            log_file: PathBuf::new(),
            stalled: None,
            facts: Facts::default(),
        }
    }
}

fn path(folders: &Folders, pid: u32) -> PathBuf {
    folders.crashes.join(format!("session-{pid}.json"))
}

impl Record {
    pub(crate) fn new(log_file: Option<&Path>) -> Self {
        Self {
            pid: std::process::id(),
            started_utc: clock::now().iso(),
            version: report::VERSION.to_owned(),
            commit: report::COMMIT.to_owned(),
            log_file: log_file.map(Path::to_path_buf).unwrap_or_default(),
            ..Self::default()
        }
    }

    pub(crate) fn write(&mut self, hub: &Hub) {
        self.updated_utc = clock::now().iso();
        if let Ok(facts) = hub.facts.try_lock() {
            self.facts = facts.clone();
        }
        if let Err(error) = files::write_json(&path(&hub.folders, self.pid), self) {
            warn!("the session record could not be written: {error}");
        }
    }
}

pub(crate) fn close(folders: &Folders) {
    let path = path(folders, std::process::id());
    if let Err(error) = fs::remove_file(&path)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("could not remove {}: {error}", path.display());
    }
}

pub(crate) fn running(pid: u32) -> bool {
    let (other, own) = (Pid::from_u32(pid), Pid::from_u32(std::process::id()));
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[other, own]), true);
    let name = |pid: Pid| system.process(pid).map(|process| process.name().to_owned());
    name(other).is_some_and(|found| name(own) == Some(found))
}
