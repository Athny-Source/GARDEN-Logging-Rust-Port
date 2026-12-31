# Port status: Garden Diagnostics port into GardenBevy

Implemented against `G-A-R-D-E-N/GardenRustTech` `main` at commit `b4b1d9aa8` (2026-12-31), read-only: no branch, PR or push was made to the Garden repository. All work is in this repo:

- `port/rust/` — the 23 new and changed files at their exact repository paths.
- `port/garden-diagnostics-port.patch` — `git diff` against `b4b1d9aa8`; applies with `git apply` from the root of a GardenRustTech checkout at that commit.
- Notes for the repo's own `docs/code-notes/diagnostics.md` are included in the patch and in `port/rust/docs/code-notes/diagnostics.md`.

Status: **written and parse-checked, not compiled or tested.** GardenBevy's rules forbid building on this machine (`AGENTS.md` §7: only the Linux build server builds). Every file passes `rustc --edition 2024 -Zunpretty=ast-tree` (syntax/AST only); no `cargo check`, clippy or test run has happened. Nothing was committed to GardenRustTech and no changelog line was added (that file requires a PR link).

## Items

| # | Item | Files | State |
| --- | --- | --- | --- |
| 1 | Log dedup on the file copy | `logging/dedup.rs` (new), `logging/{mod,layer,writer}.rs` | Done. 5 s window, normalised hex/number runs, `suppressed_count` summary; `log-dedup.json` + `GARDEN_LOG_DEDUP`; ERROR flushes immediately; 400-line ring unchanged |
| 2 | 60 s telemetry ring + dumps | `telemetry/ring.rs` (new), `telemetry/mod.rs`, `session.rs`, `hub.rs` | Done. 1 Hz, 60 entries; dumped to `logs/ring_dumps/` on error, hitch > 50 ms, F10, freeze |
| 3 | Last-breath marker | `crash/state.rs` (new), `session.rs`, `crash/previous.rs`, `hub.rs` | Done. `logs/state/last_known_state.json` + `.prev` every 2 s; `frozen` on stall, `cleanExit` on exit; unclean marker attached (redacted) to the next crash zip |
| 4 | Performance log + summary | `telemetry/performance.rs` (new), `telemetry/mod.rs`, `session.rs` | Done. 5 s JSONL (`logs/performance.jsonl`), end-of-session `logs/performance_summary.json` (1 % low, p99, 50/250/1000 ms hitches, memory peaks), RAM/VRAM warning cooldowns |
| 5 | Saved snapshots | `screens/snapshot.rs` (new), `screens/mod.rs` | Done. Auto with 10→20→40 s backoff, event on new error or hitch > 50 ms (5 s spacing), F10 manual PNG, deferred over 250 ms frames, `snapshot_max_edge` 2560, JPEG quality 85; `logs/snapshots/run-<stamp>-<pid>/` with paired state JSON |
| 6 | Input breadcrumb ring | `input.rs` (new), `lib.rs` | Done. 32-entry ring, keys/buttons only, Debug names, runs after diagnostics modal input clearing so no typed text is seen |
| 7 | Session retention | `retention.rs` (new), `session.rs` | Done. Newest 5 snapshot run folders (256 MB each), `crashes/*.zip` under 256 MB, newest 100 ring dumps; crash session records and dumps never touched |
| 8 | `schemaVersion` + `mods.json` | `mods.rs` (new), `facts.rs`, `crash/record.rs` | Done. `schemaVersion: 1` on `Facts` and crash `Record`; `logs/mods.json` with plugin list + `plugins.txt` path/size/modified/lines (no sha dependency exists in the workspace, so no hash) |
| 9 | Opt-in TCP latency probe | `telemetry/latency.rs` (new), `session.rs` | Done. Off unless `GARDEN_LATENCY_TARGETS` or `network.json` names targets; 15 s cadence, 1500 ms timeout, 200 ms WARN with 60 s cooldown; `logs/network.jsonl`; latest ping feeds ring, perf, state and snapshots |

## Decisions

- Consent gates (`session.rs:start`): diagnostics tier other than `Off` gates everything local; `CrashAndTelemetry` gates ring sampling, performance files and the latency probe. With `Off` nothing new is written.
- Error signal: new non-draining `Journal::error_count()` counter (`AtomicU64`), so the watchdog keeps exclusive use of `take_errors()`.
- Retention: GardenBevy has no `session_*` folders; the 5-runs/256 MB rule applies to the new per-run snapshot folders, crash zips and ring dumps instead.
- No new crates; no `unsafe`; no code comments.
- `memory_static_mb`, snapshot `audio` and `assets` context are left out (no cheap real source exists on the main thread).
- Consent changes mid-session apply on the next run, not hot.

## Verified / not verified

- Verified: all 23 files parse (`rustc --edition 2024 -Zunpretty=ast-tree`), no comments, no `unsafe`, no non-test `unwrap`/`expect`, every file under 600 lines.
- Not verified: typecheck, clippy, unit tests (the new modules carry `synthetic_*` tests), and any runtime behaviour. Not built.

## Manual test checklist (on the Linux build server)

1. `cargo clippy -p garden_diagnostics --all-targets` and `cargo test -p garden_diagnostics`, then `cargo test -p garden_app --test architecture`.
2. Start with consent `Off`: confirm no new files under `logs/` (`state/`, `ring_dumps/`, `snapshots/`, `performance.jsonl`, `mods.json`).
3. Choose Crash Reports Only: confirm `logs/state/last_known_state.json`, `logs/mods.json` and the prune run; no ring/perf/latency files.
4. Choose Crash Reports & Telemetry: confirm ring dumps on a forced error/hitch/F10/freeze, `performance.jsonl` lines every 5 s, `network.jsonl` only with a target set.
5. Spawn one repeated warning: log file shows one line + summary with `suppressed_count`, ring still has every occurrence.
6. F10 (and `GARDEN_SNAPSHOT_KEY` override): `manual_*.png` + `.json` pair under `logs/snapshots/run-*/`, state JSON has `recentInput` and `schemaVersion: 1`.
7. Force a stall: `frozen: true` + `freeze_*.json` written; clean exit writes `cleanExit: true`; kill the process and confirm the next crash zip includes the redacted unclean marker.
8. Confirm the 4K window snapshot is capped at 2560 px on the long edge.
