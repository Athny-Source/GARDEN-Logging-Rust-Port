use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bevy::log::warn;
use garden_core::LogCategory;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::advice;
use super::panic::{CARD_MEMORY, LOST_CARD, PanicRecord, RENDERER};
use super::record::Record;
use crate::facts::Facts;
use crate::files::{self, Folders};
use crate::privacy::{Consent, Redactor};
use crate::{clock, events, report, send};

const LOG_TAIL_BYTES: u64 = 512 * 1024;
const KEPT_DUMPS: usize = 3;
const KEPT_FINDINGS: usize = 10;
const FINDING_CHARS: usize = 200;
const PANIC_EXIT_CODE: i32 = 101;
const UNKNOWN_EXIT_CODE: i32 = -1;
const CRASH_HISTORY: &str = "recent-crashes.json";

pub(crate) struct Report {
    pub(crate) summary: String,
    pub(crate) advice: Vec<String>,
    pub(crate) zip: PathBuf,
    pub(crate) sent: Option<String>,
    pub(crate) failed: Option<String>,
    body: Value,
}

impl Report {
    pub(crate) fn send(&self, consent: &Consent) -> Result<String, String> {
        let Some(server) = send::server(consent) else {
            return Err("No report server is set up, so the report is saved on this PC only.".to_owned());
        };
        let bytes = fs::read(&self.zip).map_err(|error| format!("The saved report could not be read: {error}"))?;
        let mut body = self.body.clone();
        body["installId"] = json!(consent.install_id);
        body["bundleBase64"] = json!(STANDARD.encode(bytes));
        match send::post(&server, send::CRASH_ROUTE, body.to_string().as_bytes()) {
            Ok(response) => Ok(match send::ticket(&response) {
                Some(ticket) => format!("Crash report sent ({ticket})."),
                None => "Crash report sent.".to_owned(),
            }),
            Err(error) => Err(format!("{error}; the report stays on this PC.")),
        }
    }
}

fn read<T: DeserializeOwned + Default>(path: &Path) -> T {
    let parsed = fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()));
    parsed.unwrap_or_else(|error| {
        warn!("{} is unreadable: {error}", path.display());
        T::default()
    })
}

fn findings(events: &Path) -> io::Result<Vec<String>> {
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut unreadable = 0_u32;
    for line in BufReader::new(fs::File::open(events)?).split(b'\n') {
        let Ok(entry) = serde_json::from_slice::<Value>(&line?) else {
            unreadable += 1;
            continue;
        };
        if entry["category"] != LogCategory::Watchdog.name() || entry["event"] != "fired" {
            continue;
        }
        let text = |name: &'static str| entry["fields"][name].as_str().unwrap_or_default().to_owned();
        let found = format!("{} {}", text("probe"), text("subject"));
        let told = report::clip(&format!("{found}: {}", text("detail")), FINDING_CHARS);
        kept.retain(|(earlier, _)| *earlier != found);
        kept.push((found, told));
        if kept.len() > KEPT_FINDINGS {
            kept.remove(0);
        }
    }
    if unreadable > 0 {
        warn!("{unreadable} unreadable lines in {}", events.display());
    }
    Ok(kept.into_iter().map(|(_, told)| told).collect())
}

const GRAPHICS_FAILURES: [(&str, &str); 3] = [
    (LOST_CARD, "The graphics card stopped responding last time."),
    (CARD_MEMORY, "The graphics card ran out of memory last time."),
    (RENDERER, "The graphics renderer failed last time."),
];

pub(super) fn collect(
    folders: &Folders,
    redactor: &Redactor,
    running: impl Fn(u32) -> bool,
) -> Result<Option<Report>, String> {
    let failed = |error: io::Error| error.to_string();
    let listed = |prefix, extension| files::files_named(&folders.crashes, prefix, extension).map_err(failed);
    let mut sessions: Vec<(PathBuf, Record)> = listed("session-", "json")?
        .into_iter()
        .map(|path| (path.clone(), read::<Record>(&path)))
        .filter(|(_, record)| !running(record.pid))
        .collect();
    sessions.sort_by(|a, b| a.1.updated_utc.cmp(&b.1.updated_utc));
    let panics: Vec<(PathBuf, PanicRecord)> = listed("panic-", "json")?
        .into_iter()
        .map(|path| (path.clone(), read::<PanicRecord>(&path)))
        .filter(|(_, record)| !running(record.pid))
        .collect();
    let dumps = listed("native-", "dmp")?;
    if sessions.is_empty() && panics.is_empty() && dumps.is_empty() {
        return Ok(None);
    }

    let session = sessions.last().map(|(_, record)| record);
    let graphics = GRAPHICS_FAILURES.iter().find_map(|(location, summary)| {
        let found = panics.iter().map(|(_, record)| record).find(|record| record.location == *location)?;
        Some((found, *summary))
    });
    let panic = graphics.map(|(record, _)| record).or(panics.last().map(|(_, record)| record));
    let stalled = session.and_then(|record| record.stalled.clone());
    let (fault, summary) = if !dumps.is_empty() {
        ("native", "The game crashed last time.")
    } else if let Some((_, summary)) = graphics {
        ("panic", summary)
    } else if session.is_some() && panic.is_some() {
        ("panic", "The game crashed last time.")
    } else if panic.is_some() {
        ("panic", "Part of the game failed last time.")
    } else if stalled.is_some() {
        ("froze", "The game froze and was closed last time.")
    } else {
        ("killed", "The game did not close normally last time.")
    };
    let facts: Facts = graphics
        .map(|(record, _)| &record.facts)
        .filter(|facts| !facts.renderer.is_empty())
        .or(session.map(|record| &record.facts))
        .or(panic.map(|record| &record.facts))
        .cloned()
        .unwrap_or_default();
    let commit =
        session.map(|record| &record.commit).or(panic.map(|record| &record.commit)).cloned().unwrap_or_default();
    let culprit = redactor.clean(panic.map_or("unknown", |record| record.location.as_str()));
    let stopped = session.is_some() || graphics.is_some() || !dumps.is_empty();
    let written = sessions.iter().map(|(path, _)| path).chain(panics.iter().map(|(path, _)| path)).chain(&dumps);
    let repeats = if stopped {
        let crashed = advice::last_written(written).map_err(failed)?;
        advice::repeated(&folders.crashes.join(CRASH_HISTORY), crashed)
    } else {
        None
    };
    let said = panics.iter().map(|(_, record)| (record.location.as_str(), record.message.as_str()));
    let advice = advice::crash_advice(said, repeats);
    let manifest = json!({
        "schemaVersion": 1,
        "faultClass": fault,
        "createdUtc": clock::now().iso(),
        "build": report::build(&commit),
        "minidumpsKeptOnThisPc": dumps.len(),
    });
    let records: Vec<&PanicRecord> = panics.iter().map(|(_, record)| record).collect();
    let text = |value: &Value| redactor.clean(&format!("{value:#}")).into_bytes();
    let mut entries = vec![
        ("manifest.json".to_owned(), text(&manifest)),
        ("context.json".to_owned(), text(&json!(session))),
        ("panics.json".to_owned(), text(&json!(records))),
    ];
    if let Some(last_state) = super::state::read(&folders.logs.join("state")).filter(|doc| !doc.clean_exit) {
        entries.push(("last_known_state.json".to_owned(), text(&json!(last_state))));
    }
    let log = session.map(|record| record.log_file.clone()).filter(|log| log.is_file());
    let pid = session.map(|record| record.pid).or(panic.map(|record| record.pid));
    let events = pid.and_then(|pid| {
        events::session_file(&folders.logs, pid).unwrap_or_else(|error| {
            warn!("the crashed session's event history could not be found: {error}");
            None
        })
    });
    let watched = events.as_deref().map_or_else(Vec::new, |path| {
        findings(path).unwrap_or_else(|error| {
            warn!("the crashed session's watchdog findings are unreadable: {error}");
            Vec::new()
        })
    });
    let panicked = panic.map_or_else(String::new, |record| format!("[{}] {}", record.thread, record.message));
    let repeated = repeats.map_or_else(String::new, |count| format!("stopped {count} times in ten minutes"));
    let mut notes = vec![facts.machine_notes(), repeated, stalled.unwrap_or_default(), panicked];
    notes.extend(watched);
    notes.retain(|note| !note.is_empty());
    let notes = redactor.clean(&notes.join("\n"));
    for (entry, path) in [("log.txt", log), ("events.jsonl", events)] {
        let Some(path) = path else {
            continue;
        };
        match files::tail(&path, LOG_TAIL_BYTES) {
            Ok(text) => entries.push((entry.to_owned(), redactor.clean(&text).into_bytes())),
            Err(error) => warn!("{} is unreadable: {error}", path.display()),
        }
    }
    let zip = folders.crashes.join(format!("crash-bundle-{}-{}.zip", clock::now().compact(), files::unique()));
    files::write_zip(&zip, &entries)?;

    let body = json!({
        "signature": report::clip(&format!("{fault}:{culprit}"), 200),
        "faultClass": fault,
        "exitCode": if fault == "panic" { PANIC_EXIT_CODE } else { UNKNOWN_EXIT_CODE },
        "culprit": report::clip(&culprit, 256),
        "worldspace": report::clip(&facts.worldspace, 256),
        "cell": report::clip(&facts.cell, 256),
        "quest": report::clip(&facts.quest, 256),
        "hardware": report::hardware(&facts),
        "build": report::build(&commit),
        "watchdogSummary": report::clip(&notes, 4000),
        "recommendSafeMode": repeats.is_some(),
    });

    for path in sessions.iter().map(|(path, _)| path).chain(panics.iter().map(|(path, _)| path)) {
        fs::remove_file(path).map_err(failed)?;
    }
    if !dumps.is_empty() {
        fs::create_dir_all(&folders.dumps).map_err(failed)?;
        for dump in &dumps {
            if let Some(name) = dump.file_name() {
                fs::rename(dump, folders.dumps.join(name)).map_err(failed)?;
            }
        }
        let kept = files::files_named(&folders.dumps, "native-", "dmp").map_err(failed)?;
        for old in kept.iter().take(kept.len().saturating_sub(KEPT_DUMPS)) {
            fs::remove_file(old).map_err(failed)?;
        }
    }
    Ok(Some(Report { summary: summary.to_owned(), advice, zip, sent: None, failed: None, body }))
}

#[cfg(test)]
mod tests {
    use super::collect;
    use crate::files::{self, Folders};
    use crate::privacy::Redactor;

    #[test]
    fn synthetic_unclosed_session_is_reported_once() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        files::write_whole(
            &folders.crashes.join("session-7.json"),
            br#"{"pid":7,"stalled":"synthetic main thread stopped"}"#,
        )
        .unwrap();
        let redactor = Redactor::new(None, None, None).unwrap();

        assert!(collect(&folders, &redactor, |_| true).unwrap().is_none());
        let report = collect(&folders, &redactor, |_| false).unwrap().unwrap();
        assert_eq!(report.body["faultClass"], "froze");
        assert!(report.zip.is_file());
        assert!(collect(&folders, &redactor, |_| false).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_report_summary_holds_the_crashed_sessions_findings() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let session = br#"{"pid":7,"facts":{"nativeFailure":"synthetic helper refused"}}"#;
        files::write_whole(&folders.crashes.join("session-7.json"), session).unwrap();
        let line = |category: &str, subject: &str, detail: &str| {
            let fields = serde_json::json!({ "probe": "synthetic-rule", "subject": subject, "detail": detail });
            serde_json::json!({ "category": category, "event": "fired", "fields": fields }).to_string()
        };
        let events = [
            line("watchdog", "synthetic_a", "first"),
            line("quest", "synthetic_quest", "not a finding"),
            line("watchdog", "synthetic_a", "again"),
            "{\"category\":\"watch".to_owned(),
        ];
        files::write_whole(&folders.logs.join("events-1-7.jsonl"), events.join("\n").as_bytes()).unwrap();
        let redactor = Redactor::new(None, None, None).unwrap();

        let report = collect(&folders, &redactor, |_| false).unwrap().unwrap();
        assert_eq!(report.body["watchdogSummary"], "synthetic helper refused\nsynthetic-rule synthetic_a: again");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_lost_card_is_named_over_the_panics_it_caused() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        for (name, record) in [
            ("session-7.json", r#"{"pid":7}"#),
            ("panic-1-7-card.json", r#"{"pid":7,"location":"graphics card","message":"synthetic card lost"}"#),
            ("panic-2-7-00.json", r#"{"pid":7,"location":"synthetic.rs:1","message":"synthetic buffer failure"}"#),
        ] {
            files::write_whole(&folders.crashes.join(name), record.as_bytes()).unwrap();
        }
        let redactor = Redactor::new(None, None, None).unwrap();

        let report = collect(&folders, &redactor, |_| false).unwrap().unwrap();
        assert_eq!(report.summary, "The graphics card stopped responding last time.");
        assert_eq!(report.body["culprit"], "graphics card");
        assert_eq!(report.advice, ["Update the graphics driver and turn off overlays or overclocking."]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_a_third_stop_in_a_row_advises_taking_out_mods() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let redactor = Redactor::new(None, None, None).unwrap();
        let stop = || {
            files::write_whole(&folders.crashes.join("session-7.json"), br#"{"pid":7}"#).unwrap();
            collect(&folders, &redactor, |_| false).unwrap().unwrap()
        };

        for report in [stop(), stop()] {
            assert!(report.advice.is_empty());
            assert_eq!(report.body["recommendSafeMode"], false);
        }
        let third = stop();
        assert!(third.advice[0].starts_with("The game has stopped 3 times in 10 minutes."));
        assert_eq!(third.body["recommendSafeMode"], true);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_a_memory_panic_advises_closing_programs() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        let record = r#"{"pid":7,"location":"synthetic.rs:1","message":"synthetic ERROR_OUT_OF_DEVICE_MEMORY"}"#;
        files::write_whole(&folders.crashes.join("panic-1-7-00.json"), record.as_bytes()).unwrap();
        let redactor = Redactor::new(None, None, None).unwrap();

        let report = collect(&folders, &redactor, |_| false).unwrap().unwrap();
        assert_eq!(report.advice, ["The game ran out of memory. Close other programs before you play."]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synthetic_a_renderer_out_of_memory_keeps_the_sessions_facts_when_its_own_are_empty() {
        let root = std::env::temp_dir().join(format!("synthetic_diagnostics_{}", files::unique()));
        let folders = Folders::beside(&root.join("settings.json"));
        for (name, record) in [
            ("session-7.json", r#"{"pid":7,"facts":{"renderer":"synthetic renderer"}}"#),
            ("panic-1-7-renderer.json", r#"{"pid":7,"location":"graphics memory","message":"synthetic refusal"}"#),
        ] {
            files::write_whole(&folders.crashes.join(name), record.as_bytes()).unwrap();
        }
        let redactor = Redactor::new(None, None, None).unwrap();

        let report = collect(&folders, &redactor, |_| false).unwrap().unwrap();
        assert_eq!(report.summary, "The graphics card ran out of memory last time.");
        assert_eq!(report.advice, ["Lower the graphics settings or close other programs that use the graphics card."]);
        assert_eq!(report.body["watchdogSummary"], "Renderer: synthetic renderer\n[] synthetic refusal");
        std::fs::remove_dir_all(root).unwrap();
    }
}
