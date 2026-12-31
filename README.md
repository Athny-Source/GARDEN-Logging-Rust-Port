# G.A.R.D.E.N Logging: Rust port prompt for GardenBevy

A self-contained prompt and improvement spec for porting the strongest parts of the Godot **Flight Recorder & Logging System** ([Athny-Source/GARDEN-Flight-Recorder-Logging-System](https://github.com/Athny-Source/GARDEN-Flight-Recorder-Logging-System)) into **GardenBevy** (`G-A-R-D-E-N/GardenRustTech`, Rust + Bevy 0.20.1), where diagnostics already live in `crates/watchdog/garden_diagnostics` and `crates/runtime/garden_debug`.

## Port status

All nine items are implemented in this repo against GardenRustTech `main` (`b4b1d9aa8`), written and parse-checked only (not built), and no branch or PR was made on the Garden repository: see [PORT-STATUS.md](PORT-STATUS.md) for the per-item table, decisions and manual test checklist, `rust/` for the files at their repository paths, and `garden-diagnostics-port.patch` to apply them to a GardenRustTech checkout.

## How to use

1. Give `PROMPT.md` (plus `IMPROVEMENTS.md`) to the chat that will write the Rust.
2. That chat first returns a short proposal (where each piece lands, what it reuses, what it will not port) — approve it.
3. It implements each piece as its own branch and PR under the repository's own rules (no code comments, notes in `docs/code-notes/diagnostics.md`, tests first, changelog line, PR template), then reports what was verified and what was not.
4. Present the result (PR links + summary) to the project lead.

## Why these items

GardenBevy's diagnostics are already ahead of the Flight Recorder on crash handling, report upload, privacy consent, watchdog probes/repairs, GPU health and the structured event log. The gaps are the Flight Recorder's strengths:

| Flight Recorder feature | GardenBevy today | Proposed |
| --- | --- | --- |
| Log dedup at the writer (5 s window, `suppressed_count`, hex/number normalisation) | EventLog rate-limits per category, but the text log dedups nothing — a single launch wrote ~7,000 lines of one repeated warning | 1 |
| 60 s telemetry ring (1 Hz fps/frame time/VRAM/RAM/position/cell/NPC count), dumped on error/hitch/F10/freeze | Only raw-line rings (Journal 400, console 500, playtest 4000) and 10 s GPU samples | 2 |
| `last_known_state.json` every 2 s, atomic with `.prev` fallback, `clean_exit` flag | `session-<pid>.json` presence token only | 3 |
| `performance.jsonl` + end-of-session summary (1 % low, p99, 50/250/1000 ms hitch buckets, memory peaks) | Last 30 s `RecentFrames` for report text, hitch warnings, telemetry histograms — no history file | 4 |
| Auto JPG every 20 s, event JPG on error/hitch with backoff, manual lossless PNG, each with state JSON | One capture when the bug report opens; a 15 s picture only for black-frame detection | 5 |
| Input breadcrumb ring (keys/buttons only) attached to state dumps | None | 6 |
| Session retention (5 sessions / 256 MB, prune oldest, keep current) | Event log keeps 10 sessions × 4×64 MB parts; no stated retention for logs/crashes/zips | 7 |
| `schema_version` everywhere, `mods.json` with `plugins.txt` hash + list | Facts read the load order "once, names only" | 8 |
| Opt-in TCP latency probe + `network.jsonl` | No dedicated probe | 9 |

Not to port (GardenBevy already has a richer version): native crash minidumps and crash-loop advice, bug-report form/upload/redaction/consent, telemetry spool, watchdog probe registry with leases/repairs/overlay/settings, GPU device-lost and renderer-failure handling, event-log categories/levels, per-stage/per-GPU-pass timing, console `diag`/`debug`.

## Files

- `PROMPT.md` — the prompt to paste into the implementing chat.
- `IMPROVEMENTS.md` — per-item behaviour, data, placement and acceptance checks.
