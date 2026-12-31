use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use bevy::input::gamepad::{Gamepad, GamepadButton};
use bevy::input::keyboard::KeyboardFocusLost;
use bevy::prelude::*;
use bevy::window::WindowFocused;
use garden_state::{GameMenu, OpenMenus};
use serde::{Deserialize, Serialize};

use crate::clock;

const CAPACITY: usize = 32;
const MAX_PER_FRAME: usize = 6;
const MAX_HELD_TRACKED: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Key,
    Mouse,
    Pad,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub(crate) utc: String,
    pub(crate) kind: Kind,
    pub(crate) name: String,
    pub(crate) down: bool,
    pub(crate) held_ms: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct Ring {
    slots: [Option<Entry>; CAPACITY],
    next: usize,
    len: usize,
}

impl Default for Ring {
    fn default() -> Self {
        Self::new()
    }
}

impl Ring {
    pub(crate) fn new() -> Self {
        Self { slots: std::array::from_fn(|_| None), next: 0, len: 0 }
    }

    pub(crate) fn push(&mut self, entry: Entry) {
        self.slots[self.next] = Some(entry);
        self.next = (self.next + 1) % CAPACITY;
        if self.len < CAPACITY {
            self.len += 1;
        }
    }

    pub(crate) fn entries(&self) -> Vec<Entry> {
        let start = (self.next + CAPACITY - self.len) % CAPACITY;
        (0..self.len).filter_map(|offset| self.slots[(start + offset) % CAPACITY].clone()).collect()
    }

    pub(crate) fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.next = 0;
        self.len = 0;
    }
}

#[derive(Resource, Default)]
pub(crate) struct InputRing(pub(crate) Mutex<Ring>);

#[derive(Default)]
pub(crate) struct Held {
    pressed: HashMap<(Kind, String), Instant>,
    last_menus: Option<Vec<GameMenu>>,
}

struct Batch<'a> {
    ring: &'a mut Ring,
    held: &'a mut Held,
    utc: &'a str,
    now: Instant,
    added: usize,
}

impl Batch<'_> {
    fn push<T: Debug>(&mut self, kind: Kind, button: &T, down: bool) {
        let name = format!("{button:?}");
        let held_ms = if down {
            if self.held.pressed.len() < MAX_HELD_TRACKED {
                self.held.pressed.insert((kind, name.clone()), self.now);
            }
            0
        } else {
            self.held
                .pressed
                .remove(&(kind, name.clone()))
                .map(|since| u32::try_from(self.now.saturating_duration_since(since).as_millis()).unwrap_or(u32::MAX))
                .unwrap_or(0)
        };
        if self.added >= MAX_PER_FRAME {
            return;
        }
        self.ring.push(Entry { utc: self.utc.to_owned(), kind, name, down, held_ms });
        self.added += 1;
    }
}

fn menu_focus_changed(menus: Option<&OpenMenus>, last: &mut Option<Vec<GameMenu>>) -> bool {
    let Some(menus) = menus else {
        return false;
    };
    let current: Vec<GameMenu> = menus.iter().collect();
    let changed = last.as_ref().is_some_and(|previous| previous != &current);
    *last = Some(current);
    changed
}

#[allow(clippy::too_many_arguments, reason = "records keys, mouse, pad and focus transitions together")]
pub(crate) fn record(
    keys: Res<ButtonInput<KeyCode>>,
    mouse: Res<ButtonInput<MouseButton>>,
    pad: Option<Res<ButtonInput<GamepadButton>>>,
    pads: Query<&Gamepad>,
    mut focus: Option<MessageReader<WindowFocused>>,
    mut keys_lost: Option<MessageReader<KeyboardFocusLost>>,
    menus: Option<Res<OpenMenus>>,
    mut held: Local<Held>,
    mut ring: ResMut<InputRing>,
) {
    let blurred = focus.as_mut().is_some_and(|events| events.read().any(|event| !event.focused));
    let dropped = keys_lost.as_mut().is_some_and(|events| events.read().count() > 0);
    let menu_changed = menu_focus_changed(menus.as_deref(), &mut held.last_menus);
    let mut guard = ring.0.lock().unwrap_or_else(PoisonError::into_inner);
    if blurred || dropped || menu_changed {
        guard.clear();
        held.pressed.clear();
        return;
    }
    let has_pad_resource = pad.as_ref().is_some_and(|input| {
        input.get_just_pressed().next().is_some() || input.get_just_released().next().is_some()
    });
    let has_pad_entity = pads.iter().any(|gamepad| {
        gamepad.get_just_pressed().next().is_some() || gamepad.get_just_released().next().is_some()
    });
    let has_activity = keys.get_just_pressed().next().is_some()
        || keys.get_just_released().next().is_some()
        || mouse.get_just_pressed().next().is_some()
        || mouse.get_just_released().next().is_some()
        || has_pad_resource
        || has_pad_entity;
    if !has_activity {
        return;
    }
    let utc = clock::now().iso();
    let mut batch = Batch { ring: &mut guard, held: &mut held, utc: &utc, now: Instant::now(), added: 0 };
    for key in keys.get_just_pressed() {
        batch.push(Kind::Key, key, true);
    }
    for key in keys.get_just_released() {
        batch.push(Kind::Key, key, false);
    }
    for button in mouse.get_just_pressed() {
        batch.push(Kind::Mouse, button, true);
    }
    for button in mouse.get_just_released() {
        batch.push(Kind::Mouse, button, false);
    }
    if let Some(pad) = pad {
        for button in pad.get_just_pressed() {
            batch.push(Kind::Pad, button, true);
        }
        for button in pad.get_just_released() {
            batch.push(Kind::Pad, button, false);
        }
    }
    for gamepad in &pads {
        for button in gamepad.get_just_pressed() {
            batch.push(Kind::Pad, button, true);
        }
        for button in gamepad.get_just_released() {
            batch.push(Kind::Pad, button, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_entry(index: usize) -> Entry {
        Entry {
            utc: format!("2026-12-31T00:00:{:02}Z", index % 60),
            kind: Kind::Key,
            name: format!("Key{index}"),
            down: true,
            held_ms: 0,
        }
    }

    #[test]
    fn synthetic_ring_wraps_at_capacity() {
        let mut ring = Ring::new();
        for index in 0..40 {
            ring.push(synthetic_entry(index));
        }
        let kept = ring.entries();
        assert_eq!(kept.len(), CAPACITY);
        assert_eq!(kept[0].name, "Key8");
        assert_eq!(kept[CAPACITY - 1].name, "Key39");
    }

    #[test]
    fn synthetic_entry_serialises_camel_case_and_kind_strings() {
        for (kind, expected) in [(Kind::Key, "key"), (Kind::Mouse, "mouse"), (Kind::Pad, "pad")] {
            let entry = Entry {
                utc: "2026-12-31T00:00:00Z".into(),
                kind,
                name: "KeyW".into(),
                down: false,
                held_ms: 123,
            };
            let value = serde_json::to_value(&entry).unwrap();
            assert_eq!(value["kind"], expected);
            assert_eq!(value["name"], "KeyW");
            assert_eq!(value["down"], false);
            assert_eq!(value["heldMs"], 123);
            assert!(value.get("held_ms").is_none());
        }
    }

    #[test]
    fn synthetic_clear_empties_ring() {
        let mut ring = Ring::new();
        ring.push(synthetic_entry(1));
        ring.push(synthetic_entry(2));
        ring.clear();
        assert!(ring.entries().is_empty());
    }

    #[test]
    fn synthetic_record_caps_per_frame_and_resets_on_focus_loss() {
        let mut app = App::new();
        app.init_resource::<ButtonInput<KeyCode>>()
            .init_resource::<ButtonInput<MouseButton>>()
            .init_resource::<ButtonInput<GamepadButton>>()
            .init_resource::<InputRing>()
            .add_message::<WindowFocused>()
            .add_systems(Update, record);
        {
            let mut keys = app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
            for code in [
                KeyCode::KeyA,
                KeyCode::KeyB,
                KeyCode::KeyC,
                KeyCode::KeyD,
                KeyCode::KeyE,
                KeyCode::KeyF,
                KeyCode::KeyG,
                KeyCode::KeyH,
            ] {
                keys.press(code);
            }
        }
        app.update();
        let count = app.world().resource::<InputRing>().0.lock().unwrap().entries().len();
        assert_eq!(count, MAX_PER_FRAME);

        app.world_mut().write_message(WindowFocused { window: Entity::PLACEHOLDER, focused: false });
        app.update();
        assert!(app.world().resource::<InputRing>().0.lock().unwrap().entries().is_empty());
    }
}
