use std::fmt::Write;
use std::thread;

use bevy::log::BoxedLayer;
use bevy::log::tracing::field::{Field, Visit};
use bevy::log::tracing::{Event, Level, Subscriber};
use bevy::log::tracing_subscriber::Layer;
use bevy::log::tracing_subscriber::layer::Context;
use bevy::prelude::App;

use super::Journal;
use crate::clock;

struct Tap(Journal);

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let written = if field.name() == "message" {
            write!(self.0, " {value:?}")
        } else {
            write!(self.0, " {}={value:?}", field.name())
        };
        if written.is_err() {
            self.0.push_str(" <unprintable>");
        }
    }
}

impl<S: Subscriber> Layer<S> for Tap {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        let current = thread::current();
        let thread = current.name().unwrap_or("unnamed");
        let mut message = Text(String::new());
        event.record(&mut message);
        let trimmed = message.0.trim();
        let line = format!(
            "{} {} [{thread}] {}:{}",
            clock::now().iso(),
            metadata.level(),
            metadata.target(),
            message.0
        );
        self.0.push(thread, line, *metadata.level(), metadata.target(), trimmed);
        if *metadata.level() == Level::ERROR && !metadata.target().starts_with("garden_diagnostics") {
            self.0.record_error(metadata.target(), trimmed.to_owned());
        }
    }
}

pub fn log_layer(app: &mut App) -> Option<BoxedLayer> {
    let journal = app.world().get_resource::<Journal>()?.clone();
    Some(Box::new(Tap(journal)))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, mpsc};

    use bevy::log::tracing::subscriber::with_default;
    use bevy::log::tracing_subscriber::Registry;
    use bevy::log::tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn synthetic_error_tracing_events_bridge_to_journal_errors() {
        let (file, _lines) = mpsc::channel();
        let journal = Journal {
            recent: Arc::default(),
            errors: Arc::default(),
            error_count: Arc::default(),
            file,
            path: PathBuf::from("synthetic.log"),
        };
        let layer = Tap(journal.clone());
        with_default(Registry::default().with(layer), || {
            bevy::log::warn!(target: "synthetic_crate", "ignored warning");
            bevy::log::error!(target: "synthetic_crate", "captured failure");
            bevy::log::error!(target: "synthetic_crate", "captured failure");
            bevy::log::error!(target: "garden_diagnostics::test", "self ignored");
        });
        let errors = journal.take_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "synthetic_crate");
        assert!(errors[0].1.contains("captured failure"));
    }
}
