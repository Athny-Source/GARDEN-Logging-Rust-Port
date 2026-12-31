# Prompt: port the Flight Recorder's logging improvements into GardenBevy (Rust)

You are working in **GardenRustTech** (GardenBevy: Rust + Bevy 0.20.1, private GitHub repo `G-A-R-D-E-N/GardenRustTech`). Your job is to port the logging and diagnostics improvements of the Godot **G.A.R.D.E.N Flight Recorder** (https://github.com/Athny-Source/GARDEN-Flight-Recorder-Logging-System) into GardenBevy's existing Rust diagnostics — not to build a standalone program.

## Read first (before touching anything)

1. `AGENTS.md` — the contributor rules. They apply to you in full.
2. `CONTRIBUTING.md` — setup, checks, how work is sent.
3. `docs/ARCHITECTURE.md` — which crate owns which job.
4. `docs/code-notes/diagnostics.md` — the complete map of the existing Rust diagnostics: `crates/watchdog/garden_diagnostics` (crash capture, event log, logging ring, telemetry, bug-report screens, privacy/consent, GPU health, watchdog probes and repairs) and `crates/runtime/garden_debug` (hitch/stage/pass recorder, console). Also `apps/garden_app/src/logs.rs`.
5. The Flight Recorder's `README.md`, `docs/design.md` and `systems/diagnostics/*.gd` (read-only reference).

## The rules you must follow (from `AGENTS.md`)

- **No comments in code at all** — no `//`, `///`, `//!`, `/* */` in Rust. Anything worth explaining goes in `docs/code-notes/diagnostics.md`, under the file and function or type it is about.
- One task per change, one branch per task in its own worktree under the git-ignored `.worktrees/`. Branch from the newest `main` and merge `main` again before calling a PR ready.
- One concern per file; aim for 400 lines, **600 is the limit**. Split by job, never `utils`/`helpers`/`misc`.
- No stubs, `TODO`s, dead code or "just in case" fallbacks. Keep items private unless another module uses them.
- No `unwrap` or `expect` on anything from game files, disk or the user. Never swallow an error: log it and count it.
- Start each fix with a test that fails for it. Tests test behaviour a player or caller notices; invented test data is named `synthetic_*`. Extend an existing suite before adding a file.
- Game values come from records via `garden_radicle`. Never invent data or placeholder shapes. Never commit game files or anything converted from them.
- The main thread never reads files or blocks on I/O: the ring, JSON encoding and file writes stay on the writer thread (follow `garden_diagnostics/src/logging/{writer,mod}.rs` and `events/mod.rs`).
- A new dependency needs a job nothing in the workspace already does; prefer std / crates already in `Cargo.lock`.
- No decompiled names, addresses or offsets anywhere (clean-room rule).
- Commit as the contributor (`Athny <athny@users.noreply.github.com>` or the repo's configured identity). No `Co-Authored-By`, no AI attribution lines.
- All work reaches `main` through a PR whose body follows `.github/PULL_REQUEST_TEMPLATE.md` (tick each gate honestly; say what you verified and what you did not). After the PR exists, add a line to `changelog/<developer>/<area>/CHANGELOG.md` linking the PR; end it with `(not built)` when the change was never compiled.
- **Do not run `cargo build/check/clippy/test`** unless the owner tells you to build. The main PC never builds; builds go through the Linux server (`tools/remote-cargo.sh`) or a manual run of `.github/workflows/checks.yml`. Verify names and types by reading the sources (`cargo` registry sources for Bevy are under `~/.cargo/registry/src/` on a machine that has them). If you can parse-check a Rust file, `rustc --edition 2024 -Zunpretty=ast-tree <file> >/dev/null` is fine.
- `cargo test -p garden_app --test architecture` guards the dependency table and file sizes; never weaken it.

## Where the work goes

Extend the existing system — do not duplicate it:

- `crates/watchdog/garden_diagnostics/src/` — `logging/` (ring `Journal`, layer, writer), `events/` (structured event log), `crash/` (session record, previous-run detection, native helper), `telemetry/` (collector, spool, histogram, incidents), `screens/` (bug-report form, `capture.rs` screenshot), `privacy/` (consent, redaction), `facts.rs`, `session.rs`, `files.rs`, `frame_rate.rs`, `watchdog/` (probes, registry, memory, gpu).
- `crates/runtime/garden_debug/src/recorder/` — hitch/stage/pass timing.
- `apps/garden_app/src/logs.rs` and `boot.rs` — log setup and plugin assembly.
- Documentation: `docs/code-notes/diagnostics.md`.

Respect the privacy modes (Off / Crash Reports Only / Crash Reports & Telemetry) and the existing folder layout beside `settings.json` (`logs/`, `crashes/`, `bug-reports/`, `telemetry/`). Nothing new may be sent anywhere; new local files follow the same on-disk-only rules.

## What to port — priority order (detail in `IMPROVEMENTS.md`)

1. **Log-writer dedup with suppressed counts** — first occurrence written immediately; repeats of the same message inside a 5 s window suppressed; one summary line carrying `suppressed_count` when the window ends; hex ids and numbers normalised before comparison so changing form ids / frame numbers dedup together. The raw text log dedups today nothing while the structured EventLog already has per-category limits; leave that alone. This is the single biggest win for readability and disk.
2. **60-second telemetry ring** — one compact entry per second in RAM (fps, frame time, VRAM, RAM, player position, cell, nearby NPC count), capacity 60; dumped as JSON on a new engine error, a hitch over the threshold, a manual snapshot/F10 and on freeze; path attached to crash/report facts.
3. **`last_known_state.json`** — rewritten every 2 s on the writer thread, atomic write with `.prev` fallback (never delete the target first); fields: uptime, frame, fps, frame time, cell, position, last event, last input, npc count, clean_exit false; freeze writes `frozen: true` + dump path; clean shutdown writes `clean_exit: true`.
4. **`performance.jsonl` + end-of-session summary** — 5 s samples (avg/min fps, frame time avg/max, 1 % low, p99, hitches, VRAM/RAM, cell) and a summary (avg fps, 1 % low, min, p99/worst, 50/250/1000 ms hitch counts, memory peaks). Reuse `telemetry/histogram.rs` and `frame_rate.rs`.
5. **Saved snapshots** — auto JPG every 20 s (deferred on frames over 250 ms unless 4× overdue), event JPG on new error / hitch over 50 ms / NPC audit failure with cooldown 5 s doubling to 40 s and resetting after 60 s quiet, manual lossless PNG on F10 (env override key). Each picture pairs a state JSON. Reuse `screens/capture.rs`; encode off the main thread.
6. **Input breadcrumb ring** — last 32 key/button names (never text), attached to snapshot state and the last-breath state.
7. **Session retention** — at session start prune oldest `session_*` folders over 5 sessions or 256 MB total, never the current one and never files outside `session_*`; extend, do not replace, the existing event-log part retention.
8. **`schema_version` + `mods.json`** — every new JSON output carries `schema_version`; `mods.json` records the active plugin list and `plugins.txt` hash (reuse what `facts.rs` and `garden_engine_play` already read).
9. **Opt-in TCP latency probe** — off by default; background thread measuring TCP connect ms per configured target (15 s cadence, 1500 ms timeout, WARN over 200 ms with 60 s cooldown); `network.jsonl`; only with telemetry consent; target points at the co-op server.

Do **not** port what GardenBevy already has or does better: native crash minidumps/helper process, crash-loop advice, bug-report form/upload/redaction/consent, telemetry spool and incident dedup, watchdog probes/registry/leases/repairs/overlay/settings, GPU device-lost and renderer-failure handling, structured EventLog categories and levels, stage/GPU-pass timing, console `diag`/`debug`.

## Deliverables, in this order

1. **Proposal first, before coding** — a short document (chat answer is fine): for each of the 9 items, where it lands (existing or new file names), what it reuses, what new on-disk files/settings it adds, what tests it gets, and anything you propose to drop or change because GardenBevy already covers it. Stop here and present it if anything is ambiguous.
2. **Implementation** — one branch and PR per item (or per coherent group the owner approves), following every rule above. Merge the newest `main` into each branch before calling it ready. Do not wait for checks or reviews; carry on with the next item.
3. **Final presentation to the owner** — a compact table: item → PR number → files → tests → what was verified (parsed/source-checked/not built) → what was not verified → known limits. Update `docs/code-notes/diagnostics.md` as part of each PR, and keep the changelog lines linked to PR numbers.

## Style for the final write-up

Plain words, no marketing, no emoji; state facts and what is unverified. When you reference the original Godot files do it as `Flight Recorder systems/diagnostics/<file>.gd`; never paste GDScript into the Rust repository.
