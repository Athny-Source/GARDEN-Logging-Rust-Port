# Diagnostics

`crates/watchdog/garden_diagnostics` ports the watchdog, crash logger, log files, telemetry and bug reporting from Garden Engine.

## Native crashes

- `crash/native.rs:watch_native_crashes` uses `minidumper-child`. It starts a second copy of the game's own program that writes the minidump from outside, so `unsafe` stays out of this crate and no separate program under `apps/` is needed. It must be the first thing `boot::run` does: everything before it also runs in the copy. When the copy cannot open its connection it stops there, prints why and leaves the reason in `crashes/native-helper-failure.txt`; going on would start a second game, which the flag reader refuses with a message that hides the reason. The game removes that file before it starts the copy and reads it when it cannot connect. `minidumper-child` chooses the connection name. On Windows it is a socket file in the temporary folder, so a path over 107 bytes or a folder that cannot hold a socket file stops it; on Linux it is an abstract name with no file.
- `crash/native.rs:second_try` opens the same connection once more in the copy, so the reason says whether opening it or using it failed.
- `session.rs:start` keeps the reason in `facts.rs:Facts::native_failure`. A crash zip then holds it in `context.json`, the crash report's summary starts with it, and a bug report sends it even with the log box unticked.
- Not solved: native crashes are not caught on the Windows test PC. All 22 saved runs made after the copy began printing its reason say `os error 10013` (access to a socket refused), and the game then gets 10061 because nothing is listening. The socket calls the copy makes (create, bind, listen, non-blocking and the two base handle queries) all succeed from a script outside the game with a 78 byte path in the temporary folder, so reading and replaying do not show which call is refused or why.
- PowerShell probes on Windows, outside the game, made the same socket, bind, listen and non-blocking calls with the same 110 byte address. They succeed at a 78 byte path in the temporary folder. A folder that denies the account creating files gives 10013. A name taken by a file gives 10048, by a folder 10022, and a missing parent gives 10050. So 10013 is what a refused socket file looks like; that it is what happens in the game was not observed.
- `polling` reports its own waiting failures as Windows error numbers, never 10013, so after listening only its socket handle query could give that code.
- The text after the first error in `crashes/native-helper-failure.txt` on the test PC decides between the two: `fails again` with 10013 means the copy is refused the socket file, `opens on a second try` means it failed after listening. Only a build made after this record was added writes it: the saved playtest builds up to b56 predate it and their logs hold the first error alone.
- `minidumper-child` always puts the socket in the game's temporary folder and offers no way to choose another.
- A native crash is still noticed there: the session record stays behind, so the next start reports that the game did not close normally, with no dump.
- Garden Engine wrote the dump from inside the crashing game through an unhandled exception filter, with no second process and no socket. Doing the same here needs `unsafe`, which this crate may not hold: `minidump-writer` can dump the running process with safe calls, but `crash-handler` needs `unsafe` to hear the crash (`make_crash_event`).
- `tests/crash_helper.rs` runs the copy with a name that is too long and, on Windows, the game with a temporary folder too deep for a socket file.
- Minidumps hold raw memory, which can contain names and paths. They stay in `crashes/dumps/` and are never put in the zip that can be sent.

## Sending

- `ureq` posts the reports. The routes and field names are the ones Garden Engine's report service takes.
- `send.rs:server`: reports go to `https://api.gardenengine.org`, the report worker's own domain. `GARDEN_DIAGNOSTICS_EDGE_URL`, then `serverUrl` in `diagnostics-consent.json`, replace it. An override that is not a web address keeps everything on the PC.
- The report service holds the rate limits, so the game keeps no copy of their numbers. Per address and per install the worker takes 5 bug reports an hour, 20 crash reports a day and 20 telemetry events a day, and answers 429 with `retry-after`. `send.rs:limited` turns that into the wait the player is told. The worker forwards to Garden Engine's `diagnostics-ingest` edge function, which also holds its own limits, refuses the same report twice within ten minutes and bans abusers, but the worker answers all of those as a plain HTTP 502.
- `telemetry/mod.rs:batch`: the report service rejects a telemetry event without a `name`, so each one is named as it is sent. That also covers events kept by earlier builds, which would otherwise hold up the queue.
- `telemetry/spool.rs:flush`: a kept event that is not a JSON object is damaged. It is dropped with a warning, because naming it would stop the sending thread.
- `report/draft.rs:Draft::repro`: the Discord post shows `reproSteps`, not `actual`, so the description leads it. Discord shows only its first 1024 characters.
- `report/submit.rs:upload`: `discordHandle` is added after redaction, so it is not in the saved zip. A failed upload is not done, so the form keeps its text.
- `crash/mod.rs:first_run`: the install id is saved with an empty `updatedUtc`; only `Hub::choose` stamps it.
- `privacy/redact.rs:hide_ipv6`: colon runs are parsed as addresses; digit-free and `f32::`/`f64::` runs are Rust paths.
- `telemetry/spool.rs:flush`: HTTP 400 or 413 drops the event; other failures keep it. The worker answers the edge function's own 400 and 413 as 502, so those still hold up the queue until the service changes (below).
- `hub.rs:Hub::totals`: running counts per rule and repair; telemetry sends what is new each window. Stall counts come from the watch thread.
- `telemetry/mod.rs:Collector`: memory is sampled only with telemetry consent. Video memory is the allocator total, absent when unreported.
- A crash report is sent only when the player presses send, or when the saved choice allows crash reports and `askBeforeCrashUpload` is false. Telemetry is collected and sent only with the "Crash Reports & Telemetry" choice; turning it off deletes what was not sent.
- `crash/previous.rs:Report::send`: only an upload that arrived sets `sent`. A failed automatic upload sets `failed`, so the notice says why and still offers SEND REPORT.
- Garden Engine never wired its telemetry upload. Here it is sent, at most 20 times a day.

### What the report service would need to change

Not made: the service is live and changing it needs the owner's own yes. This is read from Garden Engine's `tools/diagnostics-edge/src/worker.ts` and `supabase/functions/diagnostics-ingest/index.ts`, not checked against what is deployed.

- `worker.ts` turns every upstream 4xx and 5xx into 502 `upstream_rejected`. It would pass 400, 403, 413 and 429 through with their own status, keep `retry-after` on a 429, and copy the upstream `error` code only when it is one of `rate_limited`, `duplicate_report`, `reporter_banned`, `invalid_schema`, `invalid_payload`, `invalid_json`, `payload_too_large`, `attachment_too_large`, `invalid_screenshot_base64` or `invalid_bundle_base64`. Everything else, 401 included, stays 502 so nothing about the backend shows. `test/worker.test.ts` needs a case for this.
- The game then needs one change. 400 and 413 already work (`send.rs:answered`, `telemetry/spool.rs:flush`). `send.rs:post` would read the `error` code: `duplicate_report` says the report was already sent, not that too many were sent; `reporter_banned` says reporting is off for this PC, and kept telemetry is dropped instead of retried.
- Garden Engine needs no change: `opencw/OpenCw.Ui/Diagnostics/BugReportClient.cs` sends only bug reports, only when `GARDEN_DIAGNOSTICS_EDGE_URL` is set, and saves the report on the PC for any failed status.
- The worker's own limits are held in memory (`rateLimit.ts:MemoryRateLimitStore`), so they reset when it restarts and are not shared between its instances. The edge function's limits are kept in its database, but it lets a report through when the limit check itself fails.

## Where things are

Beside `settings.json`: `logs/` (one dated log per run and `watchdog-*.json`), `crashes/`, `bug-reports/`, `telemetry/`, `diagnostics-consent.json`.

## Watchdog

- `watchdog/watch.rs:limit` allows 20 seconds without a frame, or 120 while the game is starting or `Pending` is not empty. It only records; it never stops the game.
- It does not use `garden_debug`'s recorder because both crates are at the same level. Hitch warnings, with their tags, reach the incident record through the log.
- `watchdog/registry/mod.rs:PROBES` lists every probe with its name, interval, severity, repair and the plain rule for firing and clearing. The tables are split by domain and `by_kind` puts each entry at its `garden_core::ProbeKind`.
- `watchdog/tracker.rs:Tracker` holds a finding until its condition has lasted the probe's time. A lease (`EventLog::began`/`ended`) starts again on progress, a one-off (`raise`) stays for `keep` seconds. At most 512 are kept; what is pushed out is logged as dropped.
- Polled probes wait while the game is loading or not playing, so loading time never counts toward a finding.
- `watchdog/people.rs:people` raises `actor-duplicated` for one placed actor standing twice, and for a unique person standing twice from two placements. `watchdog/unique.rs:Uniques` reads the record's unique flag once per base, away from the main thread, and only when two actors share the base.
- A player's run names slow frame stages, not slow systems. `garden_debug/src/recorder/stage_timing.rs:Stages` reads the clock between the schedules of the main list (`First`, `PreUpdate`, `RunFixedMainLoop`, `Update`, `PostUpdate`, `Last` and any other in it), and a hitch line lists the stages that took 1 ms or more as `slow stages`. System names stay with automated and playtest runs: `garden_app/src/boot.rs:build` leaves per-system timing off otherwise. The engine makes a system's span when the system is first set up, so it cannot be switched on after a stall, and timing every system adds two clock reads and two span lookups per system per frame. Neither cost has been measured.
- Findings are published to `garden_core::Findings`, logged under `watchdog`, and listed on screen with F7, which is the same switch as the one on the watchdog page of F8. The list starts off.
- `watchdog/load.rs:Menus` is what covers the game on purpose, the bug report form included. `menu-stuck` and `black-frame` both stay quiet while any of it is up.
- `watchdog/choice.rs:Choice` holds the mode: off, watch only (default) or watch and repair. The player changes it on the F8 screen and it is kept in `watchdog.json` beside `settings.json`. `GARDEN_WATCHDOG` (`off`, `monitor` or `safe_auto_heal`) overrides it for one run and is not saved.
- The probes are always registered and gated on the mode. `watchdog/engine.rs:stand_down` runs while it is off: it drops the findings and the signals, so nothing from that time fires when watching starts again. `watchdog/render.rs:Shaders::follow` forgets the failures it has raised while off, so a shader that is still broken is raised when watching starts.
- `watchdog/settings.rs:Settings` is what the watchdog page of F8 changes, all kept in `watchdog.json`: the mode, the on screen list, one switch per area of `watchdog/registry/mod.rs:Domain`, and eight limits: input held by a script (15 s, 5 to 60), faded screen (12 s, 5 to 60), long frame (100 ms, 25 to 500), slow graphics card (80 ms a frame, 20 to 300), memory growth (every 2048 MB, 256 to 8192), video memory growth (every 1024 MB, 256 to 8192), sound voices (128, 32 to 512) and heals a minute (2, 0 to 30). The first seven have the defaults and ranges of Garden Engine. The limits have their own page under the watchdog page. Every other limit is fixed in `watchdog/registry`.
- `watchdog/tracker.rs:Tracker::configure` treats an area that is off like the whole watchdog being off: its findings are dropped and new ones refused. A lease or a one-off failure from that time is not raised when the area is switched on again. Shader failures are the exception, through `Shaders::follow`. The engine switch hides the stall findings only; `watchdog/watch.rs` still writes its stall records.
- The two memory growth samplers run off the main thread (the event log writer and the render world), so `watchdog/mod.rs:share_step_sizes` copies their step sizes into `hub.rs:Hub::step_sizes` when the choice changes. A changed step counts again from the first reading.
- `garden_quest/src/transmitters.rs:report_unbound` raises `radio-unbound` once a run for each scene radio that has no station frequency, the case Garden Engine reports as a quest with no radio station.
- `watchdog/memory.rs:Growth` samples process memory every 10 s. From 60 s after the loaded world is first up it raises `memory-growth` at each set step (2048 MB unless changed) over the first reading. It also writes a `memory breakdown` event to the event log on the first sample, every 60 s after that, and whenever private memory moves 1024 MB since the last one. The fields are private, write-combined, large, small, mapped and image megabytes, the write-combined and large block counts, and the twelve largest blocks as `megabytes:kind`. `garden_radicle::process_memory` walks the process with `VirtualQuery`, groups regions by allocation, and samples readable private pages through `ReadProcessMemory` to call them Empty, Text, Packed or Mixed. The walk exists only on 64-bit Windows; elsewhere it returns none and writes no breakdown. Garden Engine's `MemoryBreakdownLog` does the same on a background task.
- `watchdog/memory.rs:Baseline::passed`: the first reading is taken 60 s into the loaded world, and going back to the main menu drops it. Counting from the start of the program made loading the world itself look like a leak. `gpu/memory.rs:sample` uses the same rule.
- Healing only returns a fallen player to ground seen in the last 300 s within 500 m, or puts an actor back on the terrain. `watchdog/repair.rs:Budget` allows each rule the heals-a-minute limit of the settings, 2 unless changed; 0 stops healing.
- Garden Engine's watchdog (#5666) restarts no system, thread or scene, so neither does this. Its repairs act on the player's state: a void rescue, an orphaned camera, a finished loading overlay and a menu flag. Its mode was picked in a menu and remembered.
- Garden Engine's stuck-fade and hidden-world repairs are not ported: they reset engine state this game does not have in that form.
- Its lost-camera repair has nothing to heal. Nothing turns the player camera off, and the two writers of `garden_core::CameraShot`, the dialogue camera (`garden_quest/src/talk/camera/stage.rs`) and power armor boarding (`garden_power_armor/src/boarding/play.rs`), clear it when their own state ends.
- Its stuck modal menu repair has nothing to heal. Every flag in `garden_core::OpenMenus` and `FullScreenMenu` is set from its owner's state, so there is no second record of an open menu to fall out of step.
- Its finished-loading-overlay repair has nothing to heal. `garden_ui/src/loading_screen/gate.rs:Gate::step` closes the loading screen once loading has settled, and after 90 s at the latest.
- `watchdog/frame.rs:look` asks for a picture of the window every 15 s while playing, which costs one read back from the graphics card. Turning the watchdog off stops it.
- `gpu/memory.rs:sample` writes a `graphics memory` line every 10 s: allocator totals, buffer and texture counts and sizes, and the eight largest allocations. It also raises `video-memory-growth`. It runs even with the watchdog off. The counts need wgpu's `counters` feature; a backend with no allocator report writes zero totals and never raises.
- `watchdog/graphics.rs:pass_time` adds the outermost `render/*/elapsed_gpu` passes, so `gpu-slow` needs the render diagnostics that `garden_debug` turns on.
- `garden_script_host` `natives/logged.rs:waiting` leaves out `Wait`, `WaitMenuMode`, `WaitGameTime` and message `Show`, which wait on purpose.
- `watchdog/engine.rs:conclude`: a finding counts each time it fires, not on repeats while it is active. A fault that returns is logged as information with its count and warns only the first time. The two memory growth rules warn every time, because each new step means further growth; a step passed while the last growth finding is still active only raises its count.
- `watchdog/load.rs:hitch` writes every long frame to the event log, but raises `frame-hitch` only outside the main menu, loading, the character creator and movies.
- `garden_quest` `director.rs:publish_waiting` puts the scenes that wait on purpose in `garden_core::WaitingScenes`: a phase waiting on its conditions, a question to the player or a running timer (`scene/player.rs:ScenePlayer::waits_on_purpose`). `watchdog/narrative.rs:scenes` restarts the `scene-never-ended` time of those. A phase whose conditions cannot pass even with every answerable one true (`garden_play` `conditions/situation.rs:Situation::can_pass`) is not waiting, so a condition nothing answers still raises `scene-never-ended`. A row that is unanswered only for now counts as waiting again once it can be answered, unless the finding has already fired. Garden Engine also left out repeating, begin-on-quest-start and radio scenes; the scene records read here carry no flag for the first two, and nothing leaves out radio scenes by name.
- `watchdog/graphics.rs:sky` raises `sky-missing` when the player is outdoors (below `garden_core::UPSTAIRS`) and there is no `SkyState`. The detail counts the sky and weather loading errors. A later load that fails keeps the old sky and is not reported.
- `watchdog/clock.rs:slowed` raises `time-slowed` when the clock runs slower than `SlowedTime` asks. V.A.T.S. and a speed set while the console is open are left out. A speed a mod script sets through the console without opening it is reported. A speed low enough to count as stopped is `menu-stuck`'s. An effect that leaves `SlowedTime` itself low is not seen.
- `watchdog/memory.rs:Growth::check`: logs `working_set_mb` and `virtual_mb` (private bytes on Windows) about every 10 s, even with the watchdog off.
- Rules of the old watchdog with nothing to watch here: lighting tier drift (no tiers), physics job overflow (another physics engine), stuck loading screen (no overlay; `load-stalled` watches the work), orphaned temporary camera (none is kept; `player-no-camera` watches the result), modal menu mismatch (no second record of the open menu to compare), 3D suppression (nothing turns world drawing off; `black-frame` watches the result), script machine refusals (`script-error`, `script-unanswered`) and log line codes (each has its own probe).
- The old dialogue lock check reported a dialogue camera held for 45 s. Here `conversation-silent` and `player-input-locked` cover it.
- `watchdog/player.rs:Control::locked_without_reason`: a script taking movement away counts the same as scripted input, through `garden_core::ScriptControlsOff`. Without it no script lock could be seen.
- `watchdog/tracker.rs:Tracker::hold`: rules that wait for the game to move on (scenes, script waits, conversations, falling, locked controls, stuck actors) do not count time while the game clock is stopped. Loading, streaming and `menu-stuck` keep counting.

## Playtest control

- `watchdog/control.rs:take` obeys `garden_core::WatchdogOrder` and answers each with a `WatchdogReport`, so the playtest bridge reaches the watchdog without the two add-ons knowing each other.
- `mode`, `overlay` and `area` are written to `watchdog.json`, like the F8 switches. A mode fixed by `GARDEN_WATCHDOG` is refused, and an order with an unknown mode or area changes nothing.
- `reset` runs `engine.rs:stand_down`: findings, leases, safe ground and the black picture count are dropped. The repair limit of two a minute per rule is not reset.
- `sample` judges one picture of the window. `black-frame` still needs two blank pictures in a row.
- `heal` (only in `safe_auto_heal`) hands standing, unrepaired findings that have a repair to `repair.rs:repair`, under the same limit.
## Frame rate in bug reports

- `frame_rate.rs:RecentFrames` keeps the frame times of the last 30 seconds of play. Menus, pauses, loading screens, save restores and the report screens are left out. A frame counts only when the one before it was also play, because a frame's time is measured from the start of the one before.
- `report/submit.rs:submit_to` puts one line with the average and the slowest frame at the head of `watchdogSummary`, a field the service already takes.

## Ring buffers

The recent lines kept for crash records, bug reports and watchdog evidence are ring buffers: `logging/mod.rs:Journal` keeps the newest 400 lines in a `VecDeque` while its writer thread writes the log file. The console keeps 500 output lines and 50 history entries in bounded `VecDeque`s (`crates/garden_debug/src/console/mod.rs`). The playtest log endpoint keeps the newest 4000 tracing lines in a ring in `crates/watchdog/garden_playtest/src/log.rs`. The structured event log is the larger stream; its bounded queue and disk parts are described below. Garden Engine's `DiagnosticsRingBuffer` serves the same job as these recent-line rings and `GardenDiagnostics.Buffer`. Stuck-actor, duplicate-spawn and frame-hitch detection are watchdog probes (`actor-stuck`, `actor-duplicated`, `frame-hitch`), not separate detectors.

## Event log

`events/mod.rs` writes `logs/events-<time>-<process>.jsonl`, one JSON object per line, from its own thread. The main thread only stamps the frame and game hour.

- Sources call `garden_core::EventLog::record`. A closed category never builds its entry, so it allocates nothing.
- Every category is at `info` at start except `script_call`, which is `off`. `GARDEN_EVENT_LOG=quest=detail,script_call=info` sets levels at start, and `event-log.json` beside `settings.json` is read again whenever it changes: `{"all":"warn","categories":{"quest":"detail"},"perSecond":800}`.
- Each category may write 400 lines a second. What is over that is counted and written as a `dropped` line.
- Ten session files are kept. One session keeps its newest four 64 MB parts and the current one.
- `garden_core::EventLog` also carries the watchdog signals. They are not gated by the levels.

- What the player does is logged too: `use_refused` with the reason a press of Use did nothing, `console_command` with its line and whether it worked, `setting_changed` for the mod settings screen, and `unperformed` once when an actor gets a package whose procedure the game cannot carry out yet, with an empty procedure when no step of the package could be chosen. Use with nothing aimed at, a mine whose data is still loading, and page rows and renames on the mod screen are not logged.
- `garden_app/src/logs.rs:during_start` keeps the messages from before `LogPlugin` in the log file. Command-line errors and `session.rs`'s own messages stay in the console.
- `facts.rs:sample` reads the load order once, names only.
- `garden_engine_play/src/launch.rs:record_exit`: an exit of "none yet" means the game still runs or the launcher closed first.
- `garden_engine_play/src/log_report.rs:build_log_report`: the whole copy is redacted.
- `crash/previous.rs:findings` adds the crashed run's last findings to the crash summary.
- `events/file.rs:session_file` finds a run's event file by its process number. A crash zip gets its last 512 KB, and so does a bug report's saved zip when the player leaves the log ticked, as Garden Engine put its recent events trail into bundles. Only the crash zip is uploaded.
- Animation events are in their own `animation` category. `garden_script_host/src/worker/animation.rs:Worker::raise` writes `dispatched` when a script waits for or listens to the event. Events nobody asked for (most clip events, footsteps among them) are only counted. `missing` is an event the graph refused or a clip the model lacks, `no_op` a call on a reference with no graph, or a refused `PlayIdle` (`garden_actor/src/idle.rs:refuse`).
- The old quest animation gate is `script-wait-stalled`: its detail names the event and the reference a `PlayAnimationAndWait` or `WaitForAnimationEvent` waits on (`natives/logged.rs:waiting`). A fault inside a handler is a `script-error`.
- `natives/animation/stage.rs:Animations::overdue` names, in `registrations_unheard`, an event a script registered for that the reference has not raised through a whole 30 s summary since the registration or the load. Garden Engine had no rule for this, so it can still arrive later. Registrations made in the last 30 to 60 s before the game closes are not named.
- `garden_script_host/src/script/silent.rs:Silent` counts what would otherwise leave no trace and writes it with the 30 s script count, never one line per happening: `unheard_events` (animation), `events_without_a_script`, `events_for_parked_scripts`, `aliases_without_a_script` (quest init and reset on an alias with no script or registration; a loaded save sends neither), `calls_that_did_nothing` (script calls that changed nothing), `calls_without_a_function` (totals since the start, when they grow) and `handlers_never_sent` (when their number changes). Warnings about missing data where the call still does part of its work are not counted.
- `garden_script_host/src/dropped_orders.rs:report` writes `orders_that_did_nothing` from the counters of orders the main thread had to drop, as growth since the last line. `sound.unplaced` also counts scene sounds. When the game closes it writes them once more and `host.rs:ScriptHost::summarise_before_quit` asks the script thread for its last summary, waiting at most 250 ms.
- `garden_actor/src/cast.rs:kept_out` writes `not_spawned` for each placed actor of a loading cell that does not stand in it. `disabled_by_script` means the reference was changed this game and is disabled, so an actor that started disabled and was only moved by a script is counted there too. `removed_by_script` comes from `garden_state/src/world/removed.rs:WorldEdits::report_removed`, which the exterior and interior loads call before the edits drop the reference. Nothing is queued: an actor exists as soon as its cell does and its body loads behind it (`actor_failed` when that fails).
- `garden_core::EventLog::used` writes `used` with its action. `garden_inventory/src/use_log.rs:record` writes `activate` for every `ReferenceUsed`; the things Use does without one (disarming a mine, drinking, vehicles, power armor, radios, workbenches, beds, companion orders, grabbing, dropped items, quick loot) log their own. A refused use writes `use_refused` for the same target as well, so an `activate` without one went through. `activate` also covers some uses the player did not press. When a script's `Activate` with the player reaches `natives/reference_use/apply.rs:carry_out` it writes `activate_by_script` for the same target (doors and other objects go another way and write neither), and the co-op host's `session.rs:pump` writes `activate_by_guest`.
- `garden_world/src/doors` writes `door_opened`, `door_closed`, and `door_blocked` when a script or a walking person asks for a door that is locked, cannot move or is not loaded.

## Crash detection

`crash/record.rs` keeps `session-<pid>.json` while the game runs and removes it on a clean exit. One left behind by a process that is gone means the game crashed, froze or was killed. Records of running processes are left alone, so two copies of the game do not report each other.

- `crash/advice.rs:repeated` keeps the times of recent stops in `crashes/recent-crashes.json`. A stop is timed by the last write of the files it left, not by when the next run read them. Three within ten minutes is Garden Engine's crash loop: the start-up notice says so and the upload sets `recommendSafeMode`.
- A panic left by a run that then closed normally is not counted as a stop.
- `crash/advice.rs:crash_advice` gives advice only where the record names a cause: a lost graphics card, a renderer out of video memory, or a panic message about memory.
- A lost graphics card outweighs any other panic, then a renderer out of video memory, then any other renderer failure; otherwise the newest panic speaks. The launcher's last-run panel reads it (`garden_engine_play/src/checks/last_run.rs:read`), so a player whose game stops at start still sees it. The launcher cannot count repeated stops: the game records them on its next start.
- `apps/garden_app/src/boot.rs:run`: a game that cannot finish loading counts as a failed session, so the next start offers a crash report.
- Not brought over from Garden Engine's advice: its Safe Mode was an argument the launcher passed and the game never read, and this game keeps no pipeline cache file and no converted asset archive.

## Lost graphics card

The first one seen (RTX 3060, Vulkan, build 4392df04, about five minutes in, turning on the front porch) came with no long stall before it: the last hitches were about 50 ms. The log held nothing about graphics memory or buffers, so its cause is not known. The panics that followed (wgpu mapping a new buffer, a poisoned lock in Bevy's light clustering) came after the loss and are its result.

- `gpu/steps.rs` keeps the render steps of the last three frames.
- `gpu/lost.rs:listen` replaces Bevy's own device-lost callback. Bevy acts on a loss at the next extract, by which time wgpu has often panicked. Ours writes the log lines and the crash record at once.
- `gpu/guard.rs:add` wraps the render app's extract and update schedule. Once the card is lost nothing more is drawn, and a panic from the dead card is caught. With a working card a panic goes through as before. The panic hook still records the caught ones, and `crash/previous.rs:collect` names the lost card over them.
- `gpu/closing.rs:close` saves into a new slot, so no earlier save is touched, under the same rules as a manual save. It then ends the process without teardown, which leaves the session record behind, so the next start offers the report. The message box is shown only when the game is not automated, and closes by itself after a minute.
- Not proven: none of this has been compiled or run, and a lost card has not been forced to see the guard, the save and the message box work.

## Vulkan renderer failures

With `--renderer vulkan` the game runs Bevy's renderer on Vulkan and, beside it, `engine_render_vk::EmbeddedVulkanPlugin` with its own device, whose picture Bevy shows. `apps/garden_vulkan` draws through `engine_render_vk/src/plugin/present.rs` and has no diagnostics at all.

`garden_core/src/renderer_health.rs` is what the renderer tells diagnostics: the `RendererFailed` message and the `renderer.picture_frames` stat. `engine_render_vk/src/embedded` writes both.

An `error!` logged in `Last` comes after the watchdog's own `Update` pass. `watchdog/mod.rs:record_closing_errors` runs that pass once more on the closing frame, so such a line, the renderer's `Vulkan renderer failed` among them, also becomes a `runtime-error` finding in the event log and the next start's report lists it in its notes. A target that already has an active `runtime-error` writes nothing new, and automated runs keep no report. The log file in that report held such lines before this.

- `RendererFailed` is written once, when the renderer gives up, in the same frame as `AppExit::error`, at the latest in `Last` before `OnAppExitSystems`, where it is read. The embedded renderer's `draw` runs there.
- `renderer.picture_frames` is set every frame to the number of pictures copied into Bevy's image, 0 before the first one. It must go on rising behind menus, or the watchdog reports a renderer that stopped on purpose.
- `gpu/renderer.rs:failed` records the failure in the event log and writes a `panic-*.json` record. It runs in `OnAppExitSystems` because the game exits in that frame and there is no later one. Its graphics memory figures come from Bevy's device; the renderer's own device reports none here.
- It does not mark the card lost (`gpu/state.rs:Gpu::lose`): that would start `gpu/closing.rs:close`, and the renderer already ends the game itself.
- `crash/previous.rs:GRAPHICS_FAILURES` picks the summary of the next start's report: lost card first, then out of memory, then any other renderer failure. The facts in that report are the ones taken when it failed, for a lost card too. If another thread held the facts just then, the record's are empty and the session record's are used.
- `watchdog/graphics.rs:picture` raises `picture-stopped` when the count stays the same for 5 s of play. It waits while loading, outside play and while the window is minimized. A frozen main thread or render app is the stall records' job.
- A black picture is left to `black-frame` (`watchdog/frame.rs:look`), which reads the window with the Vulkan picture in it. It averages an 8 by 8 grid of points, so a HUD element on one of those points hides a black world. Whether any does has not been checked.
- The card name and driver in reports come from Bevy's adapter. The embedded renderer picks the card with the same id. `facts.rs:Facts::machine_notes` adds which renderer ran to the report text, not to the `hardware` fields, because the report service's fields are not in this repository.
- None of this has been compiled or run, and no renderer failure has been forced.

## Build

`build.rs` records the commit.

## Telemetry de-duplication

- `telemetry/incidents.rs:Reported::take_new` turns the running stall totals into what is new since the last window, so one freeze is reported once and not again in every later window. Garden Engine does the same job by holding back a repeated incident until its cooldown passes.
- `telemetry/mod.rs:Collector::apply` marks incidents as told while telemetry is off, so turning it on never sends older ones.
- `telemetry/spool.rs:flush` removes an event as soon as the service has it, before the daily count is saved. `Collector::upload` lets one upload run at a time.
- Two copies of the game running at once share the spool and can still send the same event twice.

## Screenshot preview

- `screens/capture.rs:preview` goes through `report/submit.rs:picture`, the same conversion the attached PNG uses, so the player sees the colours that are sent. A picture over 4 MB is attached smaller than it was captured.
- `screens/view.rs:draw` also redraws when `Shot` changes: a capture can arrive after the form has opened.

## Opening the report from the pause menu

- `garden_core::BugReportOpen` is how `garden_ui` and this crate talk. The pause menu sets it and stays hidden while it is set, so the screenshot shows the game and not the menu. F8 sets it too.
- `screens/mod.rs:advance` takes the capture one frame after the flag is set, when the menu is already hidden, and clears the flag once the screen is closed. The game stays paused if it was.

## An open box and the input behind it

- `screens/input.rs:read`: an open box clears the new presses of keys, mouse and pad buttons but leaves them held. Releasing a held key (`reset_all`) made its next OS repeat a new press, so an Enter that closed the first-run box then started New Game on the menu behind it. Pad sticks are zeroed for the same readers.
- `garden_ui`'s main menu ignores the mouse while `BugReportOpen` is set, which every box here sets.
- Not done: the settings and load rows still follow the mouse behind a box, and readers of raw `KeyboardInput` still see the keys.
- Ctrl+V pastes into the chosen text field. `report/draft.rs:Draft::paste_text` puts pasted lines on one line, since the fields hold one, and keeps the field's length limit.

## What the report adds

- `report/draft.rs:notes` puts the watchdog findings, when the player leaves them ticked, ahead of the newest log lines in the one free text field. The log gives up room first. Each finding is cut to `FINDING_MOST` units, so one long detail such as a shader error cannot push the whole log out.
- `report/mod.rs:clip` counts UTF-16 units, because the report service measures its length limits that way.

## Privacy settings

- `garden_ui` shows a "Privacy and Reports" row on the Gameplay settings tab, not a tab of its own. It sends `garden_core::PrivacyScreenAsked`, and `screens/mod.rs:advance` opens the choices over the settings menu.

## What the event senders do not cover

The systems that send events and findings leave these gaps. None has been compiled or run.

- `garden_script_host` logs a script call when Radicle starts a function, so a call it refuses before that shows only as a script error. A quest stage script counts as never run only when the machine refuses its fragment.
- `garden_quest` counts an objective as marked once a target alias is filled. The rejected dialogue list on a conversation covers greetings and hellos that name the speaker, and a rejected list shows 64 lines, then how many more there were.
- `garden_actor` raises a missing model for a body or worn part whose mesh cannot be loaded. A single head part that cannot be built stays an asset warning, because it has no mesh path there.
- `garden_render` knows an unhandled material only by the end of Radicle's warning text.
- A missing model, texture or sound finding is never cleared, because the failed read is cached for the session.
- `spawning` logs the result of loading the spawn tables, not each roll.

## Console

- `garden_debug/src/console/diag.rs` is Garden Engine's `diag` and `debug` commands. `diag` lists running quests with their stage and empty reference aliases, playing scenes, the last four scene events (`trail`) and the watchdog's active findings. The old count of queued quest fragments is not shown, because the script host does not publish it.
- `debug on` writes every event log category at its most detailed level, and `debug off` puts back the levels it found.

## Old watchdog rules watched by other probes

- Stalled actor building, terrain detail and grass queues: `load-stalled` watches every area in `Pending`.
- Animation event handler faults: `script-error`.
- A fade or hidden world held too long: `screen-stuck-black`.
- Sky and environment set up wrongly: `sky-missing` watches for an outdoor player with no sky. The rest checked settings of the old engine; `black-frame` and `shader-failed` watch what would be seen.

## Local recording, dedup and snapshots

- `session.rs:start` and `hub.rs:Hub`: start-time consent is read once via `Consent::load(&folders.consent)` before spawning the worker. `Hub::local_enabled` (`tier != Tier::Off`) gates retention pruning, `logs/mods.json`, `logs/state/last_known_state.json`, and saved snapshots. `Hub::telemetry_enabled` (`allows_telemetry()`) gates the 60 s telemetry ring and ring dumps, `logs/performance.jsonl` / `logs/performance_summary.json`, and the TCP latency probe. With `Tier::Off` (or no saved consent file), none of these new files are written. Consent changes mid-session take effect on the next run.
- `logging/dedup.rs:Deduper`, `logging/writer.rs:write`, `logging/mod.rs:Journal`, `logging/layer.rs:Tap`: deduplication runs only in the `log-file` writer thread using `log-dedup.json` beside `settings.json` (overridden by `GARDEN_LOG_DEDUP`). The 400-line in-memory `Journal` ring keeps every line unchanged so crash and bug-report context stays complete. `writer::write` waits on `recv_timeout(1 s)` so expired windows emit their summaries when idle and on shutdown; any `ERROR` line forces an immediate `out.flush()`.
- `logging/mod.rs:Journal::error_count`: a non-draining `AtomicU64` counter incremented whenever `record_error` accepts a new unique non-`garden_diagnostics` `ERROR`. `watchdog/engine.rs` keeps draining `take_errors()` alone, while the session worker (for `DumpKind::Event` ring dumps) and `screens/mod.rs:drive_snapshots` (for `Trigger::Event` snapshots) each track their own last seen count.
- `retention.rs:prune`: runs once at `diagnostics` worker start when `local_enabled`, keeping the newest 5 `logs/snapshots/run-*` folders (each trimmed to 256 MB), capping `crashes/*.zip` at 256 MB, and keeping the newest 100 `logs/ring_dumps/*.json`.
- `mods.rs:write`, `facts.rs:Facts`, `crash/record.rs:Record`: `logs/mods.json` is written once from the `diagnostics` worker after `facts.load_order` first populates when `local_enabled`, pairing plugin names with `plugins.txt` metadata from `garden_radicle::mods::plugin_list_path`. Both `Facts` and `Record` carry `schemaVersion` defaulting to 1.
- `crash/state.rs:Marker`, `session.rs:start`, `crash/previous.rs:collect`: `logs/state/last_known_state.json` (with `last_known_state.prev.json` backup) is written on worker start, every 2 s (`STATE_TICKS`), immediately with `frozen: true` and any freeze ring dump path when `Watch::check` enters a stall, and on worker exit with `cleanExit: true` (kept `false` when `Session::exited(false)` ran or the thread is unwinding). `crash/previous.rs:collect` attaches an unclean `last_known_state.json` (redacted) to the next start's crash zip.
- `telemetry/ring.rs:Ring`, `telemetry/mod.rs:sample_ring`, `session.rs:start`: `sample_ring` runs in `Last` on a 1 s real timer, publishing `last_input` and `npc_count` (`Query<(), With<Npc>>`) to `Hub` and pushing a `ring::Sample` when `telemetry_enabled` (fps, frame_ms, `hub.gpu.allocated_mb()`, cached `ram_mb` published by `Collector::sample` every 10 s, position, cell, npc_count, latency `ping_ms`). All `logs/ring_dumps/*.json` writes happen on the `diagnostics` worker on new runtime errors, playing frame hitches over 50 ms (5 s cooldown), manual F10 snapshots, and watchdog freezes.
- `telemetry/performance.rs:PerformanceTracker`, `telemetry/mod.rs:track_performance`, `telemetry/mod.rs:flush_performance`: `track_performance` runs in `Last`, reusing `frame_rate::is_playing` and publishing live frame/fps/frame_ms to `Hub`. `flush_performance` runs on a 5 s real timer (`SAMPLE_INTERVAL_SECS`) and sends `PerfSample` to the `performance-log` thread (`logs/performance.jsonl`, with RAM/VRAM alert cooldowns). On worker shutdown when `telemetry_enabled`, `performance::write_summary` writes `logs/performance_summary.json` with `PingSummary` when latency samples exist. `memory_static_mb` is left `None`.
- `telemetry/latency.rs:LatencyProbe`, `session.rs:start`: started in `session::start` when `telemetry_enabled` using `network.json` beside `settings.json` and `GARDEN_LATENCY_TARGETS`; does not start when no targets are configured, appends rounds to `logs/network.jsonl`, supplies `ping_ms` to ring, performance, state and snapshots, and stops in `Session::drop`.
- `input.rs:InputRing`, `input.rs:record`, `lib.rs:DiagnosticsPlugin`: registered in `Update`, which runs after `PreUpdate`'s `DiagnosticsInput` so modal diagnostics screens clear keys before `record` runs and typed text is never recorded.
- `screens/snapshot.rs`, `screens/mod.rs:ScreensPlugin`, `screens/mod.rs:drive_snapshots`: registers `SnapshotKey` (F10 or `GARDEN_SNAPSHOT_KEY`), `ManualRequest`, and `snapshot::key` in `Update`; when `local_enabled`, starts `snapshot::Writer` (`MAX_EDGE` 2560, `JPEG_QUALITY` 85) writing into `logs/snapshots/run-<stamp>-<pid>/`. `drive_snapshots` runs in `Last`, feeds `Schedule::observe_frame` during play (`frame_rate::is_playing`), and captures manual (PNG + `DumpKind::Manual`), event (new runtime error or playing hitch > 50 ms), and auto snapshots, falling back to `capture_headless` when no `PrimaryWindow` exists. Snapshot `Context` includes `recent_input` and latest `network` ping; `audio` and `assets` are left `None`.
- Not done: mid-session consent hot-reloading for the new artefacts, `memory_static_mb`, snapshot `audio`/`assets` context, and compiling/running the test suite (parse-checked only on this machine).
