use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use bevy::log::warn;
use bevy::prelude::*;
use serde_json::Value;

use crate::crash::{Found, state};
use crate::facts::Facts;
use crate::files::Folders;
use crate::gpu::Gpu;
use crate::logging::Journal;
use crate::privacy::{Consent, Tier};
use crate::send;
use crate::telemetry::{Histogram, Tally, latency, performance, ring};
use crate::watchdog::{Part, Pulse, StepSizes};

#[derive(Debug, Clone)]
pub(crate) struct Privacy {
    pub(crate) consent: Consent,
    pub(crate) saved: bool,
}

#[derive(Debug, Default)]
struct Live {
    frame: u64,
    fps: f32,
    frame_ms: f32,
    last_input: Option<String>,
    npc_count: Option<usize>,
    ring: ring::Ring,
    pending_dumps: Vec<ring::DumpKind>,
    last_ring_dump: Option<String>,
}

#[derive(Clone, Resource)]
pub(crate) struct Hub {
    pub(crate) folders: Arc<Folders>,
    pub(crate) journal: Option<Journal>,
    pub(crate) facts: Arc<Mutex<Facts>>,
    pub(crate) pulse: Arc<Pulse>,
    pub(crate) frames: Arc<Mutex<Histogram>>,
    pub(crate) stalls: Arc<[AtomicUsize; 2]>,
    panics: Arc<Mutex<Vec<(String, String)>>>,
    tally: Arc<Mutex<Tally>>,
    pub(crate) gpu: Arc<Gpu>,
    pub(crate) step_sizes: Arc<StepSizes>,
    pub(crate) found: Found,
    pub(crate) privacy: Arc<Mutex<Option<Privacy>>>,
    pub(crate) interactive: bool,
    pub(crate) local_enabled: bool,
    pub(crate) telemetry_enabled: bool,
    started: Instant,
    clean_exit: Arc<AtomicBool>,
    ram_mb: Arc<AtomicU64>,
    live: Arc<Mutex<Live>>,
    performance: Arc<Mutex<performance::PerformanceTracker>>,
    pub(crate) latency: Option<Arc<latency::LatencyProbe>>,
}

impl Hub {
    pub(crate) fn new(folders: Folders, journal: Option<Journal>, interactive: bool) -> Self {
        Self {
            folders: Arc::new(folders),
            journal,
            facts: Arc::default(),
            pulse: Arc::new(Pulse::new()),
            frames: Arc::default(),
            stalls: Arc::default(),
            panics: Arc::default(),
            tally: Arc::default(),
            gpu: Arc::default(),
            step_sizes: Arc::default(),
            found: Arc::default(),
            privacy: Arc::default(),
            interactive,
            local_enabled: false,
            telemetry_enabled: false,
            started: Instant::now(),
            clean_exit: Arc::new(AtomicBool::new(true)),
            ram_mb: Arc::new(AtomicU64::new(0)),
            live: Arc::default(),
            performance: Arc::new(Mutex::new(performance::PerformanceTracker::new())),
            latency: None,
        }
    }

    pub(crate) fn set_consent(&mut self, local_enabled: bool, telemetry_enabled: bool) {
        self.local_enabled = local_enabled;
        self.telemetry_enabled = telemetry_enabled;
    }

    pub(crate) fn set_latency(&mut self, probe: Option<Arc<latency::LatencyProbe>>) {
        self.latency = probe;
    }

    pub(crate) fn mark_unclean(&self) {
        self.clean_exit.store(false, Ordering::Relaxed);
    }

    pub(crate) fn is_clean_exit(&self) -> bool {
        self.clean_exit.load(Ordering::Relaxed)
    }

    pub(crate) fn set_ram_mb(&self, mb: u64) {
        self.ram_mb.store(mb, Ordering::Relaxed);
    }

    pub(crate) fn ram_mb(&self) -> Option<u64> {
        let mb = self.ram_mb.load(Ordering::Relaxed);
        (mb > 0).then_some(mb)
    }

    pub(crate) fn latency_latest(&self) -> Option<latency::Latest> {
        self.latency.as_ref().map(|probe| probe.latest())
    }

    pub(crate) fn latency_stats(&self) -> Option<latency::Stats> {
        self.latency.as_ref().map(|probe| probe.stats())
    }

    pub(crate) fn publish_frame(&self, frame: u64, fps: f32, frame_ms: f32) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.frame = frame;
        live.fps = fps;
        live.frame_ms = frame_ms;
    }

    pub(crate) fn publish_scene(&self, last_input: Option<String>, npc_count: Option<usize>) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.last_input = last_input;
        live.npc_count = npc_count;
    }

    pub(crate) fn push_ring_sample(&self, sample: ring::Sample) {
        self.live.lock().unwrap_or_else(PoisonError::into_inner).ring.push(sample);
    }

    pub(crate) fn request_ring_dump(&self, kind: ring::DumpKind) {
        if !self.telemetry_enabled {
            return;
        }
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if !live.pending_dumps.contains(&kind) {
            live.pending_dumps.push(kind);
        }
    }

    pub(crate) fn take_ring_dumps(&self, extra_event: bool) -> (Vec<ring::DumpKind>, Vec<ring::Sample>) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let mut dumps = std::mem::take(&mut live.pending_dumps);
        if extra_event && !dumps.contains(&ring::DumpKind::Event) {
            dumps.push(ring::DumpKind::Event);
        }
        if dumps.is_empty() {
            return (dumps, Vec::new());
        }
        (dumps, live.ring.snapshot())
    }

    pub(crate) fn ring_snapshot(&self) -> Vec<ring::Sample> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner).ring.snapshot()
    }

    pub(crate) fn set_last_ring_dump(&self, path: String) {
        self.live.lock().unwrap_or_else(PoisonError::into_inner).last_ring_dump = Some(path);
    }

    pub(crate) fn last_ring_dump(&self) -> Option<String> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner).last_ring_dump.clone()
    }

    pub(crate) fn record_perf_frame(&self, frame_ms: f32) -> u64 {
        let mut tracker = self.performance.lock().unwrap_or_else(PoisonError::into_inner);
        tracker.record_frame(frame_ms);
        tracker.frames_tracked()
    }

    pub(crate) fn take_perf_window(&self, context: performance::WindowContext) -> Option<performance::PerfSample> {
        self.performance.lock().unwrap_or_else(PoisonError::into_inner).take_window(context)
    }

    pub(crate) fn performance_summary(&self, ping: Option<performance::PingSummary>) -> performance::Summary {
        self.performance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .summary(self.started.elapsed().as_secs_f64(), ping)
    }

    pub(crate) fn state_values(&self) -> state::Values {
        let facts = self.facts();
        let last_event = self.journal.as_ref().and_then(|journal| journal.tail(1).pop());
        let ping_ms = self.latency_latest().and_then(|latest| latest.ms).map(|ms| ms as f32);
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let frame = if live.frame > 0 { live.frame } else { self.pulse.read(Part::Main).0 };
        state::Values {
            uptime_s: self.started.elapsed().as_secs_f64(),
            frame,
            fps: live.fps,
            frame_ms: live.frame_ms,
            state: facts.game_state,
            cell: facts.cell,
            position: facts.position,
            last_event,
            last_input: live.last_input.clone(),
            npc_count: live.npc_count,
            ping_ms,
        }
    }

    pub(crate) fn push_panic(&self, subject: String, detail: String) {
        if let Ok(mut panics) = self.panics.try_lock()
            && panics.len() < 20
        {
            panics.push((subject, detail));
        }
    }

    pub(crate) fn take_panics(&self) -> Vec<(String, String)> {
        let Ok(mut panics) = self.panics.try_lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *panics)
    }

    pub(crate) fn facts(&self) -> Facts {
        match self.facts.try_lock() {
            Ok(facts) => facts.clone(),
            Err(std::sync::TryLockError::Poisoned(facts)) => facts.into_inner().clone(),
            Err(std::sync::TryLockError::WouldBlock) => Facts::default(),
        }
    }

    pub(crate) fn in_world(&self) -> bool {
        self.facts.lock().is_ok_and(|facts| facts.in_world())
    }

    pub(crate) fn recent(&self, lines: usize) -> Vec<String> {
        self.journal.as_ref().map(|journal| journal.tail(lines)).unwrap_or_default()
    }

    pub(crate) fn privacy(&self) -> Option<Privacy> {
        self.privacy.lock().ok()?.clone()
    }

    pub(crate) fn server(&self) -> Option<String> {
        send::server(&self.privacy()?.consent)
    }

    pub(crate) fn choose(&self, tier: Tier) {
        let Ok(mut slot) = self.privacy.lock() else { return };
        let Some(privacy) = slot.as_mut() else { return };
        privacy.consent.tier = tier;
        match privacy.consent.save(&self.folders.consent) {
            Ok(()) => privacy.saved = true,
            Err(error) => warn!("the privacy choice could not be saved: {error}"),
        }
    }

    pub(crate) fn tally(&self) -> MutexGuard<'_, Tally> {
        self.tally.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn totals(&self) -> Tally {
        let mut totals = self.tally().clone();
        for (rule, count) in ["main-thread-stall", "drawing-stall"].into_iter().zip(self.stalls.iter()) {
            totals.rules.insert(rule.to_owned(), Value::from(count.load(Ordering::Relaxed)));
        }
        totals
    }
}
