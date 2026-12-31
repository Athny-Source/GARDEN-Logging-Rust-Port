use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bevy::log::warn;
use garden_radicle::mods::plugin_list_path;
use serde::Serialize;

use crate::files::{self, Folders};

const SCHEMA_VERSION: u32 = 1;
const FILE_NAME: &str = "mods.json";
const SOURCE_PLUGINS_TXT: &str = "plugins_txt";
const SOURCE_UNAVAILABLE: &str = "unavailable";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginList {
    pub(crate) path: Option<PathBuf>,
    pub(crate) source: &'static str,
    pub(crate) size: Option<u64>,
    pub(crate) modified: Option<u64>,
    pub(crate) lines: Option<usize>,
}

impl PluginList {
    fn unavailable() -> Self {
        Self { path: None, source: SOURCE_UNAVAILABLE, size: None, modified: None, lines: None }
    }

    fn inspect(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::unavailable();
        };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::unavailable(),
            Err(error) => {
                warn!("could not read plugin list {}: {error}", path.display());
                return Self::unavailable();
            }
        };
        let modified = fs::metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs());
        let lines = String::from_utf8_lossy(&bytes).lines().count();
        Self {
            path: Some(path.to_path_buf()),
            source: SOURCE_PLUGINS_TXT,
            size: Some(bytes.len() as u64),
            modified,
            lines: Some(lines),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Mods {
    pub(crate) schema_version: u32,
    pub(crate) count: usize,
    pub(crate) plugins: Vec<String>,
    pub(crate) plugin_list: PluginList,
}

impl Mods {
    fn collect(plugins: &[String], list: Option<&Path>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            count: plugins.len(),
            plugins: plugins.to_vec(),
            plugin_list: PluginList::inspect(list),
        }
    }
}

pub(crate) fn write(folders: &Folders, plugins: &[String]) {
    let list = plugin_list_path();
    write_with_list(folders, plugins, list.as_deref());
}

fn write_with_list(folders: &Folders, plugins: &[String], list: Option<&Path>) {
    let mods = Mods::collect(plugins, list);
    let path = folders.logs.join(FILE_NAME);
    if let Err(error) = files::write_json(&path, &mods) {
        warn!("could not write {}: {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::Value;

    use super::{FILE_NAME, Mods, SOURCE_PLUGINS_TXT, SOURCE_UNAVAILABLE, write_with_list};
    use crate::files::{self, Folders};

    #[test]
    fn synthetic_mods_serialises_camel_case_with_schema_version_and_missing_list() {
        let root = std::env::temp_dir().join(format!("synthetic_mods_missing_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let plugins = ["Fallout4.esm".to_owned(), "SyntheticMod.esp".to_owned()];

        write_with_list(&folders, &plugins, Some(&root.join("missing_plugins.txt")));

        let text = fs::read_to_string(folders.logs.join(FILE_NAME)).expect("synthetic mods json");
        let parsed: Value = serde_json::from_str(&text).expect("synthetic json");
        assert_eq!(parsed["schemaVersion"], 1);
        assert_eq!(parsed["count"], 2);
        assert_eq!(parsed["plugins"][0], "Fallout4.esm");
        assert_eq!(parsed["plugins"][1], "SyntheticMod.esp");
        assert!(parsed["pluginList"]["path"].is_null());
        assert_eq!(parsed["pluginList"]["source"], SOURCE_UNAVAILABLE);
        assert!(parsed["pluginList"]["size"].is_null());
        assert!(parsed["pluginList"]["lines"].is_null());

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }

    #[test]
    fn synthetic_plugin_list_size_and_lines_are_stable_for_bytes() {
        let root = std::env::temp_dir().join(format!("synthetic_mods_list_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let list_path = root.join("plugins.txt");
        let content = b"# synthetic header\n*Fallout4.esm\n*SyntheticMod.esp\n";
        files::write_whole(&list_path, content).expect("synthetic plugins.txt");
        let plugins = ["Fallout4.esm".to_owned(), "SyntheticMod.esp".to_owned()];

        let first = Mods::collect(&plugins, Some(&list_path));
        let second = Mods::collect(&plugins, Some(&list_path));
        assert_eq!(first, second);
        assert_eq!(first.plugin_list.source, SOURCE_PLUGINS_TXT);
        assert_eq!(first.plugin_list.size, Some(content.len() as u64));
        assert_eq!(first.plugin_list.lines, Some(3));
        assert!(first.plugin_list.modified.is_some());

        write_with_list(&folders, &plugins, Some(&list_path));
        let text = fs::read_to_string(folders.logs.join(FILE_NAME)).expect("synthetic mods json");
        let parsed: Value = serde_json::from_str(&text).expect("synthetic json");
        assert_eq!(parsed["schemaVersion"], 1);
        assert_eq!(parsed["pluginList"]["size"], content.len() as u64);
        assert_eq!(parsed["pluginList"]["lines"], 3);
        assert_eq!(parsed["pluginList"]["source"], SOURCE_PLUGINS_TXT);

        fs::remove_dir_all(&root).expect("synthetic cleanup");
    }
}
