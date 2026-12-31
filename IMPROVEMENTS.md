# Improvements to port: detail and acceptance

Reference implementation lives in the Flight Recorder repo under `systems/diagnostics/`:
`garden_diagnostics.gd`, `garden_engine_logger.gd`, `diagnostic_writer.gd`, `error_deduplicator.gd`, `telemetry_ring_buffer.gd`, `freeze_watchdog.gd`, `npc_auditor.gd`, `system_probe.gd`, `performance_tracker.gd`, `latency_probe.gd`. The Rust work stays inside GardenBevy's existing diagnostics; nothing from the GDScript is copied verbatim.

Consent rule for every item: local files are written only when diagnostics are enabled on the privacy screen; anything that leaves the machine (even an opt-in probe's samples) requires the telemetry consent. Crash-only mode may use the ring/state for crash context but must not collect telemetry samples.

| # | Item | Flight Recorder source | GardenBevy target | Reuses |
| --- | --- | --- | --- | --- |
| 1 | Log dedup | `error_deduplicator.gd` | `garden_diagnostics/src/logging/` (layer/writer/Journal), `apps/garden_app/src/logs.rs` | `Journal`, writer thread |
| 2 | Telemetry ring | `telemetry_ring_buffer.gd`, `garden_diagnostics.gd` ring sampling | `garden_diagnostics/src/telemetry/ring.rs` (new), events/crash attach | `frame_rate.rs`, `watchdog/memory.rs`, `gpu/memory.rs`, `facts.rs` |
| 3 | Last-breath state | `last_known_state.json` writer in `garden_diagnostics.gd` | `garden_diagnostics/src/crash/` (`record.rs` + new file) | `session.rs`, `files.rs`, writer thread |
| 4 | Performance history | `performance_tracker.gd` | `garden_diagnostics/src/telemetry/performance.rs` (new) | `telemetry/histogram.rs`, `frame_rate.rs` |
| 5 | Saved snapshots | snapshot logic in `garden_diagnostics.gd` | `garden_diagnostics/src/screens/capture.rs` reuse + new scheduler module | window capture, image encode |
| 6 | Input breadcrumbs | input ring in `garden_diagnostics.gd` | `garden_diagnostics/src/` new small resource fed by `garden_core`/UI input | `garden_core` messages |
| 7 | Retention | retention in `garden_diagnostics.gd` | `files.rs` / `session.rs` | existing event-log part retention |
| 8 | `schema_version`, `mods.json` | `system_info.json`, mods block | `facts.rs`, `garden_engine_play` load order | existing facts |
| 9 | Latency probe | `latency_probe.gd` | `garden_diagnostics/src/telemetry/` or new `network/mod.rs` | writer thread |

## 1. Log dedup with suppressed counts

- Key: (level, target/module, normalised message). Normalisation mirrors the Flight Recorder: runs of hex ids (`00000A:script:created:35654a97c1734278`-style and bare hex) collapse to one token, integer/float runs collapse to one token, whitespace collapsed. Two genuinely different messages must never collapse together: normalise only tokens that look like ids or numbers, keep words intact.
- First occurrence writes at once (ERROR always flushes; WARN/INFO follow the normal 32 KB / 2 s flush).
- Repeats inside the window (default 5 s) are counted, not written. When the window passes with repeats, write one summary line naming the original message and `suppressed_count`.
- The ring (`Journal`) still records every line (or records the count) — pick one and document it; the file copy is what dedups.
- Config: a default constant plus an override (env var and/or a small JSON beside `settings.json`, following `event-log.json`'s pattern). No new GUI needed unless trivial.
- Leave `events/` per-category rate limits untouched.
- Tests: repeated error with changing hex ids collapses to one line + summary; two different errors stay separate; the summary's count matches; window expiry resets; ERROR never delayed.

## 2. 60-second telemetry ring

- One entry per second (config `ring_interval`, 1.0 s) in a fixed-capacity (60) thread-safe ring: uptime s, frame, fps, frame time ms, VRAM MB, RAM MB, player position, cell name, nearby actor/NPC count.
- Sources: existing `frame_rate.rs` timings, `watchdog/memory.rs` and `gpu/memory.rs` samples, the loaded cell/player facts already published for reports. Where a value is not currently available cheaply, omit it rather than scanning the world every second — document which fields are present.
- Dumps: `logs/ring-<time>.json` written by the writer thread on (a) a new engine error finding, (b) a hitch over the existing long-frame threshold, (c) a manual snapshot, (d) a freeze. The dump path is attached to the crash context / report facts.
- Nothing sampled or written when diagnostics are Off; telemetry consent decides whether samples are additionally used by telemetry.
- Tests: ring wraps at capacity; ordering is chronological; a synthetic dump serialises all fields with `schema_version`.

## 3. `last_known_state.json`

- Rewritten every 2 s (config) on the writer thread, atomically: write temp, rename; on rename failure move the old file to `.prev`, place the new one, delete `.prev` on success or restore it on failure. Never delete the target before the rename.
- Fields: uptime_s, frame, fps, frame_time_ms, cell, position, last_event, last_input, npc_count, clean_exit: false.
- Freeze (watchdog stall record) rewrites it with `frozen: true` and the freeze dump path; clean shutdown writes `clean_exit: true`.
- Next start reads a `clean_exit: false` marker as part of crash detection and the report notes (the session-record mechanism already exists; this adds the state trail).
- Tests: synthetic writer keeps previous file on rename failure; `clean_exit` flips on shutdown; fields land in the JSON.

## 4. `performance.jsonl` and summary

- `logs/performance.jsonl`: one sample every 5 s (`perf_sample_interval`): avg/min fps over the interval, frame time avg/max, hitches, VRAM/RAM MB, cell, 1 % low, frame-time p99 ms.
- End of session: `performance_summary.json`: avg fps, 1 % low, min fps, frame-time p99 and worst, hitch counts for 50 / 250 / 1000 ms, memory peaks (RAM, VRAM), plus `schema_version`.
- Reuse `telemetry/histogram.rs` for 1 % low / p99 and `frame_rate.rs` for frames; exclude menus, loading and pause frames the way `RecentFrames` already does.
- Tests: synthetic frame sequence gives the expected 1 % low and hitch buckets; summary matches the samples.

## 5. Saved snapshots

- Auto: JPEG (quality 0.85) every 20 s of play, deferred on frames over 250 ms unless 4× overdue.
- Event: JPEG on a new engine error, a hitch over 50 ms, or an NPC/actor audit failure; cooldown 5 s doubling to 40 s and resetting after 60 s of quiet (synthetic scheduler test, no real time).
- Manual: lossless PNG on F10 (key name overridable by env var for automation).
- Each picture pairs a state JSON (same fields as the last-breath state plus the ring dump path and recent input).
- Files under `logs/snapshots/` (`auto_*`, `event_*`, `manual_*`); encoding and writes on the writer thread; reuse the existing window capture in `screens/capture.rs` (it is currently used for the bug-report screenshot and the 15 s black-frame check).
- Consent: local snapshots only; nothing uploaded.
- Tests: backoff schedule, deferral on slow frame, filename pairs; existing capture untouched.

## 6. Input breadcrumb ring

- Fixed 32-entry ring of key/button names only (never typed text). Fed from the game's input handling through a `garden_core` message or an existing input resource — keep it under a few lines per event and allocation-free on the hot path (fixed-size array/ring).
- Attached to the snapshot state JSON and the last-breath state as `recent_input`.
- Tests: ring wraps; text input is never stored.

## 7. Session retention

- At session start prune `session_*` folders under the diagnostics root to at most 5 sessions and 256 MB total, oldest first; never touch the current session or files outside `session_*`.
- Extend the existing event-log retention (10 session files, 4×64 MB parts) rather than replacing it; apply the same idea to `logs/` and crash zips if they have no bound today.
- Tests: synthetic folder set pruned oldest-first; current session and non-session files untouched.

## 8. `schema_version` and `mods.json`

- Every new JSON output (ring dump, state, summary, mods) carries `schema_version: 1`.
- `mods.json`: active plugin names in load order plus a hash of `plugins.txt`; source path and how it was obtained recorded (reuse what `facts.rs` / `garden_engine_play` already read; names only, no plugin contents).
- Tests: synthetic plugin list hashes stably; order preserved.

## 9. Opt-in TCP latency probe

- Off by default. When enabled (setting or env), a background thread opens a TCP connection to each configured target every 15 s with a 1500 ms timeout and records connect time in ms; WARN over 200 ms with a 60 s alert cooldown; failures WARN.
- Writes `logs/network.jsonl`; latest value appears in the ring, performance samples and snapshot state.
- Only runs with telemetry consent; targets are configurable (point at the co-op server), with the Flight Recorder's DNS examples only as sample configuration.
- No new async runtime dependency if a std thread with `TcpStream::connect_timeout` does the job.
- Tests: synthetic probe result formats and threshold warning logic with a fake clock.

## Not ported (already in GardenBevy, and richer)

Native crash minidump helper and crash-loop advice (`crash/native.rs`, `crash/advice.rs`); bug-report form, upload, redaction and consent screens (`report/`, `privacy/`, `screens/`); telemetry spool and incident de-dup (`telemetry/`); watchdog probe registry, leases, repairs and F7/F8 surfaces (`watchdog/`); GPU device-lost and renderer-failure handling (`gpu/`); structured EventLog categories/levels and game breadcrumbs (`events/`, `garden_core::EventLog`); per-stage and per-GPU-pass timing (`garden_debug/recorder/`); console `diag` / `debug`.
