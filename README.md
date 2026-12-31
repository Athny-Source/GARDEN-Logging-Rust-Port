# G.A.R.D.E.N Logging: Rust port for GardenBevy

The Godot **Flight Recorder & Logging System** ([Athny-Source/GARDEN-Flight-Recorder-Logging-System](https://github.com/Athny-Source/GARDEN-Flight-Recorder-Logging-System)) ported into **GardenBevy** (`G-A-R-D-E-N/GardenRustTech`, Rust + Bevy 0.20.1), whose diagnostics live in `crates/watchdog/garden_diagnostics` and `crates/runtime/garden_debug`.

## Status

All nine items are implemented against GardenRustTech `main` (`b4b1d9aa8`): **written and parse-checked, not compiled or tested** (GardenBevy's rule is that only the Linux build server builds). No branch, commit or PR was made on the Garden repository. See [PORT-STATUS.md](PORT-STATUS.md) for the per-item table, decisions and manual test checklist.

## Layout

| Path | Contents |
| --- | --- |
| `docs/PROMPT.md` | The original prompt for the implementing chat. |
| `docs/IMPROVEMENTS.md` | Per-item behaviour, data, placement and acceptance checks. |
| `port/rust/` | The 23 new and changed files at their exact GardenRustTech paths. |
| `port/garden-diagnostics-port.patch` | `git diff` against `b4b1d9aa8`; `git apply` it from the root of a GardenRustTech checkout. |
| `PORT-STATUS.md` | Status, decisions, verification and manual test checklist. |

To apply: `git checkout b4b1d9aa8 && git apply /path/to/garden-diagnostics-port.patch`, then run the checklist in `PORT-STATUS.md` on the build server.

## What the port adds to GardenBevy

GardenBevy's diagnostics were already ahead of the Flight Recorder on crash handling, report upload, privacy consent, watchdog probes/repairs, GPU health and the structured event log. The port fills the gaps that were the Flight Recorder's strengths:

| Item | GardenBevy before | After the port |
| --- | --- | --- |
| 1. Log dedup | Text log deduplicated nothing — one launch wrote ~7,000 lines of a single repeated warning | Dedup on the file copy only: 5 s window, hex/number normalisation, one summary line with `suppressed_count`; `log-dedup.json` + `GARDEN_LOG_DEDUP`; ERROR flushes immediately; the 400-line ring keeps every line |
| 2. 60 s telemetry ring | Only raw-line rings (Journal 400, console 500, playtest 4000) and 10 s GPU samples | 1 Hz × 60 entries (fps, frame ms, VRAM, RAM, position, cell, NPC count, ping) dumped to `logs/ring_dumps/` on new error, hitch > 50 ms, F10 and freeze |
| 3. Last-breath marker | `session-<pid>.json` presence token only | `logs/state/last_known_state.json` every 2 s + `.prev` fallback; `frozen` on stall, `cleanExit` on exit; unclean marker attached (redacted) to the next crash zip |
| 4. Performance log | Last 30 s `RecentFrames` only, no history | `logs/performance.jsonl` every 5 s + `logs/performance_summary.json` (avg, 1 % low, p99/worst, 50/250/1000 ms hitches, memory peaks, RAM/VRAM warning cooldowns) |
| 5. Saved snapshots | One capture when the bug report opens; 15 s picture only for black-frame detection | Auto snapshot with 10→20→40 s backoff, event snapshot on new error or hitch > 50 ms (5 s spacing), F10 manual PNG (overridable key), deferred over 250 ms frames, 2560 px cap, JPEG 85, packed per run with paired state JSON |
| 6. Input breadcrumbs | None | 32-entry keys/buttons-only ring, attached to snapshot state and the last-breath marker; never sees text |
| 7. Session retention | Undefined for logs/crashes/zips | Newest 5 snapshot run folders (256 MB each), `crashes/*.zip` capped at 256 MB oldest-first, newest 100 ring dumps; crash records and dumps untouched |
| 8. Schema + mods | Load order read "once, names only" | `schemaVersion: 1` on `Facts` and crash `Record`; `logs/mods.json` with plugin list and `plugins.txt` path/size/modified/lines |
| 9. Latency probe | None | Off unless `GARDEN_LATENCY_TARGETS` or `network.json` names targets; 15 s cadence, 200 ms WARN with cooldown, `logs/network.jsonl`, latest ping into ring, performance, state and snapshots |

Everything stays local and consent-gated: `Crash Reports Only` enables the local files, `Crash Reports & Telemetry` additionally enables the ring, performance files and latency probe, `Off` writes nothing new.

## Where it differs from the Godot original

- **No new dependencies, no `unsafe`, no code comments**; the code follows GardenBevy's `crates/watchdog/garden_diagnostics` layout and its writer-thread model.
- **No 4K SubViewport trick** (Bevy has none): the frame is captured once and downscaled on the writer thread; the main thread never encodes or writes.
- **No default network targets** — the Godot probe hits 1.1.1.1/8.8.8.8 by default; here it is opt-in.
- **Error signal is non-draining** (`Journal::error_count`), so the existing watchdog keeps exclusive use of `take_errors()`.
- **`mods.json` has no SHA-256**: the workspace has no hash crate and hand-rolled crypto is not acceptable; it records path, size, modified time and line count instead.
- **`schemaVersion`** is added to `Facts` and the crash `Record` (GardenBevy has no `system_info.json`).
- **Dedup tracked keys are capped** (256) so a noisy logger cannot grow memory.
- **Left out**: `memory_static_mb` and snapshot `audio`/`assets` context (no cheap real source on the main thread), mid-session consent hot-reload.

## Not ported (GardenBevy already does it better)

Native crash minidumps and crash-loop advice, bug-report form/upload/redaction/consent, telemetry spool, watchdog probe registry with leases/repairs/overlay/settings, GPU device-lost and renderer-failure handling, event-log categories/levels, per-stage and per-GPU-pass timing, console `diag`/`debug`.
