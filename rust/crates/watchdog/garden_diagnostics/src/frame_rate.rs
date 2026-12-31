use std::collections::VecDeque;

use bevy::prelude::*;
use bevy::time::Real;
use garden_core::BugReportOpen;
use garden_state::{GameState, PlayMode};

const WINDOW_MS: f32 = 30_000.0;

#[derive(Resource, Debug, Default)]
pub(crate) struct RecentFrames {
    times_ms: VecDeque<f32>,
    total_ms: f32,
    was_playing: bool,
}

impl RecentFrames {
    fn push(&mut self, ms: f32) {
        self.times_ms.push_back(ms);
        self.total_ms += ms;
        while self.total_ms > WINDOW_MS && self.times_ms.len() > 1 {
            self.total_ms -= self.times_ms.pop_front().unwrap_or_default();
        }
    }

    pub(crate) fn describe(&self) -> String {
        if self.times_ms.is_empty() {
            return String::new();
        }
        let total: f64 = self.times_ms.iter().map(|&ms| f64::from(ms)).sum();
        let average = self.times_ms.len() as f64 * 1000.0 / total;
        let slowest = self.times_ms.iter().copied().fold(0.0, f32::max);
        let seconds = total / 1000.0;
        format!("Frame rate over the last {seconds:.0} s of play: {average:.0} average, slowest frame {slowest:.0} ms")
    }
}

pub(crate) fn is_playing(
    clock: &Time<Virtual>,
    state: Option<&State<GameState>>,
    mode: Option<&State<PlayMode>>,
    report: Option<&BugReportOpen>,
) -> bool {
    state.is_some_and(|state| *state.get() == GameState::Playing)
        && !mode.is_some_and(|mode| matches!(mode.get(), PlayMode::Loading | PlayMode::Restoring))
        && !report.is_some_and(|report| report.0)
        && !clock.is_paused()
}

pub(crate) fn record(
    time: Res<Time<Real>>,
    clock: Res<Time<Virtual>>,
    state: Option<Res<State<GameState>>>,
    mode: Option<Res<State<PlayMode>>>,
    report: Option<Res<BugReportOpen>>,
    mut frames: ResMut<RecentFrames>,
) {
    let playing = is_playing(&clock, state.as_deref(), mode.as_deref(), report.as_deref());
    let ms = time.delta_secs() * 1000.0;
    if playing && frames.was_playing && ms > 0.0 {
        frames.push(ms);
    }
    frames.was_playing = playing;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bevy::ecs::system::RunSystemOnce;

    use super::*;

    #[test]
    fn synthetic_only_the_last_half_minute_is_described() {
        let mut frames = RecentFrames::default();
        assert_eq!(frames.describe(), "");
        frames.push(900.0);
        for _ in 0..3000 {
            frames.push(10.0);
        }
        assert_eq!(frames.describe(), "Frame rate over the last 30 s of play: 100 average, slowest frame 10 ms");
    }

    #[test]
    fn synthetic_only_frames_of_play_are_counted() {
        let mut world = World::new();
        let mut time = Time::<Real>::default();
        time.advance_by(Duration::from_millis(20));
        world.insert_resource(time);
        world.insert_resource(Time::<Virtual>::default());
        world.insert_resource(State::new(GameState::MainMenu));
        world.init_resource::<RecentFrames>();
        let record_twice = |world: &mut World| {
            for _ in 0..2 {
                world.run_system_once(record).unwrap();
            }
        };
        record_twice(&mut world);
        world.insert_resource(State::new(GameState::Playing));
        world.insert_resource(State::new(PlayMode::Loading));
        record_twice(&mut world);
        world.insert_resource(State::new(PlayMode::Active));
        world.insert_resource(BugReportOpen(true));
        record_twice(&mut world);
        world.insert_resource(BugReportOpen(false));
        world.resource_mut::<Time<Virtual>>().pause();
        record_twice(&mut world);
        world.resource_mut::<Time<Virtual>>().unpause();
        world.run_system_once(record).unwrap();
        assert_eq!(world.resource::<RecentFrames>().describe(), "");

        world.run_system_once(record).unwrap();
        assert!(world.resource::<RecentFrames>().describe().contains("50 average, slowest frame 20 ms"));
    }
}
