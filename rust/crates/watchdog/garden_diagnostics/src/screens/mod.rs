mod actions;
mod capture;
mod input;
mod snapshot;
mod view;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use bevy::input::InputSystems;
use bevy::log::warn;
use bevy::prelude::*;
use bevy::time::Real;
use bevy::ui::UiSystems;
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};
use garden_core::{BugReportOpen, Finding, Findings, MoviePlaying, PrivacyScreenAsked};
use garden_state::{GameMenu, GameState, OpenMenus, PlayMode};
use serde_json::json;

use crate::crash::{Report, state as crash_state};
use crate::frame_rate;
use crate::hub::Hub;
use crate::input::InputRing;
use crate::logging::Journal;
use crate::privacy::Tier;
use crate::report::{self, Draft, Field};
use crate::telemetry::{performance, ring};
use crate::watchdog::{Domain, Limit};
use capture::Shot;

const CAPTURE_FRAMES: u32 = 60;
const FINDINGS_SENT: usize = 12;

#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiagnosticsInput;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
enum Row {
    Category,
    Text(Field),
    Screenshot,
    Log,
    Findings,
    Position,
    Save,
    Reports,
    AskBeforeCrash,
    Watchdog,
    Mode,
    Overlay,
    Area(Domain),
    Limits,
    Limit(Limit),
    Back,
    Send,
    Close,
    SendCrash,
    Choose(Tier),
}

#[derive(Default)]
enum Page {
    #[default]
    Closed,
    Capturing(u32),
    Form,
    Watchdog,
    Limits,
    Privacy,
    Status(String),
    Notice(Arc<Report>),
    Consent,
}

type Outcome = Arc<Mutex<Option<(bool, String)>>>;

#[derive(Resource, Default)]
struct Screen {
    page: Page,
    focus: usize,
    draft: Draft,
    problem: Option<&'static str>,
    outcome: Outcome,
    consent_shown: bool,
    findings: Vec<String>,
}

impl Screen {
    fn modal(&self) -> bool {
        !matches!(self.page, Page::Closed | Page::Capturing(_))
    }

    fn open(&mut self, page: Page) {
        self.page = page;
        self.focus = 0;
        self.problem = None;
    }

    fn dismiss(&mut self, hub: &Hub) {
        if matches!(self.page, Page::Consent) {
            hub.choose(Tier::Off);
        }
        self.open(Page::Closed);
    }

    fn rows(&self, hub: &Hub) -> Vec<Row> {
        match &self.page {
            Page::Closed | Page::Capturing(_) => Vec::new(),
            Page::Form => vec![
                Row::Text(Field::Title),
                Row::Text(Field::Happened),
                Row::Text(Field::Steps),
                Row::Text(Field::Discord),
                Row::Category,
                Row::Screenshot,
                Row::Log,
                Row::Findings,
                Row::Position,
                Row::Save,
                Row::Reports,
                Row::AskBeforeCrash,
                Row::Watchdog,
                Row::Send,
                Row::Close,
            ],
            Page::Watchdog => [Row::Mode, Row::Overlay]
                .into_iter()
                .chain(Domain::ALL.map(Row::Area))
                .chain([Row::Limits, Row::Back])
                .collect(),
            Page::Limits => Limit::ALL.map(Row::Limit).into_iter().chain([Row::Back]).collect(),
            Page::Privacy => vec![Row::Reports, Row::AskBeforeCrash, Row::Close],
            Page::Status(_) => vec![Row::Close],
            Page::Notice(report) if report.sent.is_none() && hub.server().is_some() => {
                vec![Row::SendCrash, Row::Close]
            }
            Page::Notice(_) => vec![Row::Close],
            Page::Consent => {
                vec![Row::Choose(Tier::Off), Row::Choose(Tier::CrashReports), Row::Choose(Tier::CrashAndTelemetry)]
            }
        }
    }
}

#[derive(Resource)]
struct SnapshotState {
    schedule: snapshot::Schedule,
    run_dir: Arc<PathBuf>,
    last_errors: u64,
    was_playing: bool,
}

pub(crate) struct ScreensPlugin;

impl Plugin for ScreensPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Screen>()
            .init_resource::<Shot>()
            .init_resource::<snapshot::SnapshotKey>()
            .init_resource::<snapshot::ManualRequest>()
            .add_message::<PrivacyScreenAsked>()
            .configure_sets(PreUpdate, DiagnosticsInput.after(InputSystems).before(UiSystems::Focus))
            .add_systems(PreUpdate, input::read.in_set(DiagnosticsInput))
            .add_systems(Update, (advance, hold_game, view::draw, snapshot::key).chain())
            .add_systems(Last, drive_snapshots);
        if let Some(hub) = app.world().get_resource::<Hub>()
            && hub.local_enabled
        {
            let run_dir = Arc::new(snapshot::run_dir(&hub.folders));
            let last_errors = hub.journal.as_ref().map_or(0, Journal::error_count);
            match snapshot::Writer::start(snapshot::MAX_EDGE, snapshot::JPEG_QUALITY) {
                Ok(writer) => {
                    app.insert_resource(writer).insert_resource(SnapshotState {
                        schedule: snapshot::Schedule::new(),
                        run_dir,
                        last_errors,
                        was_playing: false,
                    });
                }
                Err(error) => warn!("the snapshot writer could not start: {error}"),
            }
        }
    }
}

fn snapshot_context(hub: &Hub, input_ring: Option<&InputRing>, reason: Option<String>) -> snapshot::Context {
    let recent_input = input_ring
        .map(|ring| ring.0.lock().unwrap_or_else(PoisonError::into_inner).entries())
        .unwrap_or_default();
    let network = hub.latency_latest().filter(|latest| latest.ms.is_some()).map(|latest| {
        json!({
            "ms": latest.ms,
            "target": latest.target,
            "utc": latest.utc,
        })
    });
    snapshot::Context { reason, recent_input, network, audio: None, assets: None }
}

fn snapshot_document(hub: &Hub) -> crash_state::Document {
    let mut marker = crash_state::Marker::new(report::VERSION, report::COMMIT);
    marker.update(hub.state_values());
    marker.ring_dump(hub.last_ring_dump());
    marker.document()
}

#[allow(clippy::too_many_arguments, reason = "dispatches windowed or headless snapshot capture")]
fn take_snapshot(
    commands: &mut Commands,
    writer: &snapshot::Writer,
    headless: bool,
    trigger: snapshot::Trigger,
    run_dir: &Arc<PathBuf>,
    hub: &Hub,
    input_ring: Option<&InputRing>,
    reason: Option<String>,
) {
    let doc = snapshot_document(hub);
    let context = snapshot_context(hub, input_ring, reason);
    if headless {
        snapshot::capture_headless(
            writer,
            true,
            trigger,
            run_dir,
            doc,
            context,
            "headless display: no viewport image",
        );
    } else {
        snapshot::capture(commands, writer, true, trigger, Arc::clone(run_dir), doc, context);
    }
}

#[allow(clippy::too_many_arguments, reason = "evaluates manual, event and auto snapshot triggers")]
fn drive_snapshots(
    mut commands: Commands,
    hub: Res<Hub>,
    time: Res<Time<Real>>,
    clock: Res<Time<Virtual>>,
    state: Option<Res<State<GameState>>>,
    mode: Option<Res<State<PlayMode>>>,
    report: Option<Res<BugReportOpen>>,
    input_ring: Option<Res<InputRing>>,
    windows: Query<(), With<PrimaryWindow>>,
    writer: Option<Res<snapshot::Writer>>,
    mut manual: ResMut<snapshot::ManualRequest>,
    snapshots: Option<ResMut<SnapshotState>>,
) {
    let manual_requested = std::mem::take(&mut manual.pending);
    if !hub.local_enabled {
        return;
    }
    let Some(writer) = writer else {
        return;
    };
    let Some(mut snapshots) = snapshots else {
        return;
    };
    let playing = frame_rate::is_playing(&clock, state.as_deref(), mode.as_deref(), report.as_deref());
    let stable_play = playing && snapshots.was_playing;
    snapshots.was_playing = playing;
    let now = time.elapsed();
    let ms = time.delta_secs() * 1000.0;
    if stable_play {
        snapshots.schedule.observe_frame(now, ms);
    }
    let current_errors = hub.journal.as_ref().map_or(0, Journal::error_count);
    let new_error = current_errors > snapshots.last_errors;
    snapshots.last_errors = current_errors;
    let headless = windows.is_empty();

    if manual_requested && playing {
        hub.request_ring_dump(ring::DumpKind::Manual);
        take_snapshot(
            &mut commands,
            &writer,
            headless,
            snapshot::Trigger::Manual,
            &snapshots.run_dir,
            &hub,
            input_ring.as_deref(),
            Some("manual".to_owned()),
        );
        return;
    }
    let hitch = stable_play && ms > performance::HITCH_THRESHOLD_MS;
    if (new_error || hitch) && playing && snapshots.schedule.due(now, snapshot::Trigger::Event) {
        let reason = if new_error {
            Some("runtime error".to_owned())
        } else {
            Some(format!("frame hitch ({ms:.0} ms)"))
        };
        take_snapshot(
            &mut commands,
            &writer,
            headless,
            snapshot::Trigger::Event,
            &snapshots.run_dir,
            &hub,
            input_ring.as_deref(),
            reason,
        );
        return;
    }
    if stable_play && snapshots.schedule.due(now, snapshot::Trigger::Auto) {
        take_snapshot(
            &mut commands,
            &writer,
            headless,
            snapshot::Trigger::Auto,
            &snapshots.run_dir,
            &hub,
            input_ring.as_deref(),
            None,
        );
    }
}

fn summary(finding: &Finding) -> String {
    let state = if finding.active { "active" } else { "over" };
    format!(
        "{} {} {}: {} (seen {} times, {state})",
        finding.severity.name(),
        finding.name,
        finding.subject,
        finding.detail,
        finding.count
    )
}

#[allow(clippy::too_many_arguments, reason = "a Bevy system takes what it reads")]
fn advance(
    mut commands: Commands,
    hub: Res<Hub>,
    mut shot: ResMut<Shot>,
    state: Option<Res<State<GameState>>>,
    movie: Option<Res<MoviePlaying>>,
    menus: Res<OpenMenus>,
    findings: Option<Res<Findings>>,
    mut privacy_asked: MessageReader<PrivacyScreenAsked>,
    mut bug_report: ResMut<BugReportOpen>,
    mut screen: ResMut<Screen>,
) {
    let asked = privacy_asked.read().count() > 0;
    if matches!(screen.page, Page::Closed) && bug_report.0 {
        shot.0 = None;
        if bug_report.is_changed() {
            screen.page = Page::Capturing(0);
        } else {
            bug_report.0 = false;
        }
        return;
    }
    if let Page::Capturing(frames) = screen.page {
        if frames == 0 {
            capture::take(&mut commands);
        }
        if shot.0.is_some() || frames >= CAPTURE_FRAMES {
            if screen.draft.discord.is_empty()
                && let Some(privacy) = hub.privacy()
            {
                screen.draft.discord = privacy.consent.discord_handle;
            }
            let found = findings.iter().flat_map(|findings| findings.all());
            screen.findings = found.take(FINDINGS_SENT).map(summary).collect();
            screen.open(Page::Form);
        } else {
            screen.page = Page::Capturing(frames + 1);
        }
        return;
    }
    let finished = screen.outcome.try_lock().ok().and_then(|mut outcome| outcome.take());
    if let Some((done, message)) = finished {
        if done {
            screen.draft = Draft::default();
        }
        screen.open(Page::Status(message));
        return;
    }
    let covered = movie.is_some_and(|movie| movie.0) || menus.is_open(GameMenu::Console);
    if !hub.interactive || !matches!(screen.page, Page::Closed) || covered {
        return;
    }
    if asked {
        screen.open(Page::Privacy);
        bug_report.0 = true;
        return;
    }
    if let Some(report) = hub.found.try_lock().ok().and_then(|mut found| found.take()) {
        screen.open(Page::Notice(Arc::new(report)));
        bug_report.0 = true;
        return;
    }
    let in_menu = state.is_some_and(|state| *state.get() == GameState::MainMenu);
    if in_menu && !screen.consent_shown && hub.privacy().is_some_and(|privacy| !privacy.saved) {
        screen.consent_shown = true;
        screen.open(Page::Consent);
        bug_report.0 = true;
    }
}

fn hold_game(
    screen: Res<Screen>,
    state: Option<Res<State<GameState>>>,
    mut time: ResMut<Time<Virtual>>,
    mut cursors: Query<&mut CursorOptions, With<PrimaryWindow>>,
    mut held: Local<bool>,
) {
    if screen.modal() {
        *held = true;
        if !time.is_paused() {
            time.pause();
        }
        for mut cursor in &mut cursors {
            if cursor.grab_mode != CursorGrabMode::None || !cursor.visible {
                cursor.grab_mode = CursorGrabMode::None;
                cursor.visible = true;
            }
        }
    } else if *held {
        *held = false;
        if state.is_none_or(|state| *state.get() == GameState::Playing) {
            time.unpause();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::files::{self, Folders};
    use crate::hub::Privacy;
    use crate::privacy::Consent;

    #[test]
    fn synthetic_a_popup_waits_for_the_console_and_holds_the_screen_like_the_report_form() {
        let hub = Hub::new(Folders::beside(Path::new("synthetic_settings.json")), None, true);
        *hub.privacy.lock().unwrap() = Some(Privacy { consent: Consent::default(), saved: false });
        let mut menus = OpenMenus::default();
        menus.set(GameMenu::Console, true);
        let mut app = App::new();
        app.insert_resource(hub)
            .insert_resource(State::new(GameState::MainMenu))
            .insert_resource(menus)
            .init_resource::<Screen>()
            .init_resource::<Shot>()
            .init_resource::<BugReportOpen>()
            .add_message::<PrivacyScreenAsked>()
            .add_systems(Update, advance);
        app.update();
        assert!(!app.world().resource::<Screen>().modal());
        app.world_mut().resource_mut::<OpenMenus>().set(GameMenu::Console, false);
        app.update();
        assert!(app.world().resource::<Screen>().modal());
        assert!(app.world().resource::<BugReportOpen>().0);
        app.world_mut().resource_mut::<Screen>().open(Page::Closed);
        app.update();
        assert!(!app.world().resource::<BugReportOpen>().0);
    }

    #[test]
    fn synthetic_the_settings_menu_opens_the_privacy_choices_and_holds_the_screen() {
        let hub = Hub::new(Folders::beside(Path::new("synthetic_settings.json")), None, true);
        let mut app = App::new();
        app.insert_resource(hub.clone())
            .init_resource::<OpenMenus>()
            .init_resource::<Screen>()
            .init_resource::<Shot>()
            .init_resource::<BugReportOpen>()
            .add_message::<PrivacyScreenAsked>()
            .add_systems(Update, advance);
        app.world_mut().write_message(PrivacyScreenAsked);
        app.update();
        let screen = app.world().resource::<Screen>();
        assert_eq!(screen.rows(&hub), [Row::Reports, Row::AskBeforeCrash, Row::Close]);
        assert!(app.world().resource::<BugReportOpen>().0);
    }

    #[test]
    fn synthetic_closing_the_first_question_saves_off() {
        let root = std::env::temp_dir().join(format!("synthetic_dismiss_{}", files::unique()));
        let hub = Hub::new(Folders::beside(&root.join("synthetic_settings.json")), None, true);
        *hub.privacy.lock().unwrap() = Some(Privacy { consent: Consent::default(), saved: false });
        let mut screen = Screen { page: Page::Consent, ..Screen::default() };
        screen.dismiss(&hub);
        assert!(!screen.modal());
        assert!(hub.privacy().unwrap().saved);
        let kept = Consent::load(&hub.folders.consent).unwrap();
        assert_eq!(kept.tier, Tier::Off);
        assert!(!kept.updated_utc.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn synthetic_the_typed_report_is_cleared_only_once_it_is_done() {
        let mut app = App::new();
        app.insert_resource(Hub::new(Folders::beside(Path::new("synthetic_settings.json")), None, false))
            .init_resource::<OpenMenus>()
            .init_resource::<Screen>()
            .init_resource::<Shot>()
            .init_resource::<BugReportOpen>()
            .add_message::<PrivacyScreenAsked>()
            .add_systems(Update, advance);
        app.world_mut().resource_mut::<Screen>().draft.title = "synthetic title".into();
        for (done, left) in [(false, "synthetic title"), (true, "")] {
            let outcome = app.world().resource::<Screen>().outcome.clone();
            *outcome.lock().unwrap() = Some((done, "synthetic outcome".into()));
            app.update();
            assert_eq!(app.world().resource::<Screen>().draft.title, left);
        }
    }
}
