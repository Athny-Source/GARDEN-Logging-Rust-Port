mod advice;
mod native;
mod panic;
mod previous;
mod record;
pub(crate) mod state;

use std::path::Path;
use std::sync::{Arc, Mutex};

use bevy::log::warn;
use sysinfo::System;

pub use advice::crash_advice;
pub use native::watch_native_crashes;
pub(crate) use panic::{
    install as install_panic_hook, lost_card as record_lost_card, renderer_failure as record_renderer_failure,
};
pub(crate) use previous::Report;
pub(crate) use record::{Record, close as close_record};

use crate::files;
use crate::hub::{Hub, Privacy};
use crate::privacy::{Consent, Redactor};

pub(crate) type Found = Arc<Mutex<Option<Report>>>;

struct Machine {
    os: String,
    cpu: String,
    cores: usize,
    ram_gb: u64,
}

fn machine() -> Machine {
    let mut system = System::new();
    system.refresh_memory();
    system.refresh_cpu_all();
    Machine {
        os: System::long_os_version().unwrap_or_default(),
        cpu: system.cpus().first().map(|cpu| cpu.brand().trim().to_owned()).unwrap_or_default(),
        cores: system.cpus().len(),
        ram_gb: (system.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0)).round() as u64,
    }
}

pub fn machine_summary() -> String {
    let Machine { os, cpu, cores, ram_gb } = machine();
    let commit = crate::report::COMMIT;
    format!("Commit: {commit}\nSystem: {os}\nCPU: {cpu} ({cores} logical cores)\nRAM: {ram_gb} GB\n")
}

pub(crate) fn describe_machine(hub: &Hub) {
    let Machine { os, cpu, ram_gb, .. } = machine();
    let Ok(mut facts) = hub.facts.lock() else {
        return;
    };
    facts.os = os;
    facts.cpu = cpu;
    facts.ram_gb = ram_gb;
}

fn first_run(path: &Path) -> Consent {
    let consent = Consent::default();
    if matches!(path.try_exists(), Ok(false))
        && let Err(error) = files::write_json(path, &consent)
    {
        warn!("the install id could not be saved: {error}");
    }
    consent
}

pub(crate) fn collect_previous(hub: &Hub) {
    let consent = Consent::load(&hub.folders.consent).unwrap_or_else(|| first_run(&hub.folders.consent));
    let saved = !consent.updated_utc.is_empty();
    if let Ok(mut privacy) = hub.privacy.lock() {
        *privacy = Some(Privacy { consent: consent.clone(), saved });
    }
    let found = Redactor::from_env()
        .and_then(|redactor| previous::collect(&hub.folders, &redactor, record::running))
        .map_err(|error| warn!("the last crash could not be collected: {error}"))
        .ok()
        .flatten();
    let Some(mut report) = found else { return };
    warn!("{} Report saved to {}", report.summary, report.zip.display());
    let (slot, unasked) = (hub.found.clone(), consent.sends_crashes_unasked());
    let spawned = std::thread::Builder::new().name("crash-report".into()).spawn(move || {
        if unasked && crate::send::server(&consent).is_some() {
            match report.send(&consent) {
                Ok(sent) => report.sent = Some(sent),
                Err(failed) => report.failed = Some(failed),
            }
        }
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(report);
        }
    });
    if let Err(error) = spawned {
        warn!("the crash report could not be prepared: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::collect_previous;
    use crate::files::{self, Folders};
    use crate::hub::Hub;
    use crate::privacy::{Consent, Tier};

    #[test]
    fn synthetic_the_install_id_is_kept_before_a_choice_is_made() {
        let root = std::env::temp_dir().join(format!("synthetic_first_run_{}", files::unique()));
        let run = || {
            let hub = Hub::new(Folders::beside(&root.join("synthetic_settings.json")), None, false);
            collect_previous(&hub);
            hub
        };
        let seen = |hub: &Hub| hub.privacy().unwrap();
        let (first, second) = (run(), run());
        assert_eq!(seen(&first).consent.install_id, seen(&second).consent.install_id);
        assert!(!seen(&second).saved);
        second.choose(Tier::Off);
        let third = run();
        assert!(seen(&third).saved);
        assert_eq!(seen(&third).consent.install_id, seen(&first).consent.install_id);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn synthetic_a_failed_automatic_upload_can_still_be_sent() {
        let root = std::env::temp_dir().join(format!("synthetic_upload_{}", files::unique()));
        let hub = Hub::new(Folders::beside(&root.join("synthetic_settings.json")), None, false);
        let consent = Consent {
            tier: Tier::CrashReports,
            ask_before_crash_upload: false,
            server_url: Some("http://127.0.0.1:1".into()),
            ..Consent::default()
        };
        files::write_json(&hub.folders.consent, &consent).unwrap();
        files::write_whole(&hub.folders.crashes.join("session-7.json"), br#"{"pid":7}"#).unwrap();
        collect_previous(&hub);
        let waited = Instant::now();
        while hub.found.lock().unwrap().is_none() && waited.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let report = hub.found.lock().unwrap().take().unwrap();
        assert!(report.sent.is_none());
        assert!(report.failed.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
