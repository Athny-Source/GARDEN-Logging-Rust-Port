use std::collections::BTreeMap;
use std::time::Duration;

use bevy::prelude::*;
use bevy::render::renderer::RenderAdapterInfo;
use bevy::time::common_conditions::on_real_timer;
use garden_core::{CellRoot, Game, Pending, PlayerStatus, StartConfig, Stats, UserSettings, cell_at};
use garden_state::{GameState, QuestObjective};
use serde::{Deserialize, Serialize};

use crate::frame_rate::{self, RecentFrames};
use crate::hub::Hub;

const SAMPLE_EVERY: Duration = Duration::from_secs(1);
const SCHEMA_VERSION: u32 = 1;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Facts {
    #[serde(default = "schema_version")]
    pub(crate) schema_version: u32,
    pub(crate) position: Option<[f64; 3]>,
    pub(crate) worldspace: String,
    pub(crate) cell: String,
    pub(crate) quest: String,
    pub(crate) game_state: String,
    pub(crate) settings: Option<UserSettings>,
    pub(crate) renderer: String,
    pub(crate) gpu: String,
    pub(crate) driver: String,
    pub(crate) os: String,
    pub(crate) cpu: String,
    pub(crate) ram_gb: u64,
    pub(crate) pending: BTreeMap<String, usize>,
    pub(crate) stats: BTreeMap<String, f64>,
    pub(crate) load_order: Vec<String>,
    pub(crate) native_failure: String,
    pub(crate) frame_rate: String,
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            position: None,
            worldspace: String::new(),
            cell: String::new(),
            quest: String::new(),
            game_state: String::new(),
            settings: None,
            renderer: String::new(),
            gpu: String::new(),
            driver: String::new(),
            os: String::new(),
            cpu: String::new(),
            ram_gb: 0,
            pending: BTreeMap::new(),
            stats: BTreeMap::new(),
            load_order: Vec::new(),
            native_failure: String::new(),
            frame_rate: String::new(),
        }
    }
}

impl Facts {
    pub(crate) fn in_world(&self) -> bool {
        self.position.is_some() && self.game_state != "MainMenu"
    }

    pub(crate) fn describe_card(&mut self, adapter: &RenderAdapterInfo) {
        self.gpu = adapter.name.clone();
        self.driver = format!("{} {}", adapter.driver, adapter.driver_info).trim().to_owned();
    }

    pub(crate) fn machine_notes(&self) -> String {
        let renderer = (!self.renderer.is_empty()).then(|| format!("Renderer: {}", self.renderer));
        let notes: Vec<String> =
            renderer.into_iter().chain([self.native_failure.clone()]).filter(|note| !note.is_empty()).collect();
        notes.join("\n")
    }
}

pub(crate) struct FactsPlugin;

impl Plugin for FactsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<RecentFrames>()
            .add_systems(Last, (frame_rate::record, sample.run_if(on_real_timer(SAMPLE_EVERY))).chain());
    }
}

#[allow(clippy::too_many_arguments, reason = "one snapshot of what every area reports")]
fn sample(
    hub: Res<Hub>,
    player: Option<Res<PlayerStatus>>,
    start: Option<Res<StartConfig>>,
    quest: Option<Res<QuestObjective>>,
    state: Option<Res<State<GameState>>>,
    settings: Option<Res<UserSettings>>,
    adapter: Option<Res<RenderAdapterInfo>>,
    pending: Option<Res<Pending>>,
    stats: Option<Res<Stats>>,
    game: Option<Res<Game>>,
    cells: Query<&CellRoot>,
    frames: Res<RecentFrames>,
) {
    let Ok(mut facts) = hub.facts.lock() else {
        return;
    };
    if let Some(player) = player.filter(|player| player.spawned) {
        let feet = player.feet;
        let grid = cell_at(feet);
        facts.position = Some(feet.to_array());
        facts.cell = match cells.iter().find(|cell| cell.grid == grid) {
            Some(cell) => format!("{},{} {:?}", grid.0, grid.1, cell.key),
            None => format!("{},{}", grid.0, grid.1),
        };
    }
    facts.frame_rate = frames.describe();
    facts.worldspace = start.map(|start| start.worldspace.clone()).unwrap_or_default();
    facts.quest = quest.map(|quest| quest.title.clone()).unwrap_or_default();
    facts.game_state = state.map(|state| format!("{:?}", state.get())).unwrap_or_default();
    facts.settings = settings.map(|settings| UserSettings::clone(&settings));
    if let Some(adapter) = adapter {
        facts.describe_card(&adapter);
    }
    if let Some(pending) = pending {
        facts.pending = pending.0.iter().map(|(area, count)| ((*area).to_owned(), *count)).collect();
    }
    if let Some(stats) = stats {
        facts.stats = stats.0.iter().map(|(name, value)| ((*name).to_owned(), *value)).collect();
    }
    if facts.load_order.is_empty()
        && let Some(game) = game
    {
        facts.load_order = game.plugins().to_vec();
    }
}
