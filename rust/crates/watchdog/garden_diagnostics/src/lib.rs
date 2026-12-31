mod crash;
mod events;
mod facts;
mod files;
mod frame_rate;
mod gpu;
mod hub;
mod input;
mod logging;
mod mods;
mod privacy;
mod report;
mod retention;
mod screens;
mod send;
mod session;
mod telemetry;
mod watchdog;

use bevy::prelude::*;
use garden_core::utc as clock;

pub use crash::{crash_advice, machine_summary, watch_native_crashes};
pub use logging::log_layer;
pub use screens::DiagnosticsInput;
pub use session::{Session, start};
pub use watchdog::{RuntimeHealthSnapshot, RuntimeIncident};

pub fn build_identity() -> serde_json::Value {
    report::build(report::COMMIT)
}

pub fn hide_personal_details(text: &str) -> Result<String, String> {
    Ok(privacy::Redactor::from_env()?.clean(text))
}

pub struct DiagnosticsPlugin {
    hub: hub::Hub,
}

impl Plugin for DiagnosticsPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(self.hub.clone())
            .init_resource::<input::InputRing>()
            .add_systems(Update, input::record)
            .add_plugins((
                facts::FactsPlugin,
                events::EventsPlugin,
                watchdog::WatchdogPlugin,
                gpu::GpuPlugin,
                telemetry::TelemetryPlugin,
                screens::ScreensPlugin,
            ));
    }
}
