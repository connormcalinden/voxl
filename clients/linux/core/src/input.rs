//! Mirrors VoxlProtocol/HeldInput.swift.

use crate::protocol::Command;
use std::collections::{HashMap, HashSet};

/// The keys and buttons this view holds on the machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldInput {
    /// XKB keycode to the keysym sent on press.
    keys: HashMap<u32, u32>,
    buttons: HashSet<u32>,
}

impl HeldInput {
    pub fn keysym(&self, code: u32) -> Option<u32> {
        self.keys.get(&code).copied()
    }

    pub fn press(&mut self, code: u32, keysym: u32) -> Option<Command> {
        self.keys
            .insert(code, keysym)
            .is_none()
            .then_some(Command::Key { keysym, down: true })
    }

    pub fn release(&mut self, code: u32) -> Option<Command> {
        self.keys.remove(&code).map(|keysym| Command::Key {
            keysym,
            down: false,
        })
    }

    pub fn button(&mut self, number: u32, down: bool) -> Option<Command> {
        if down {
            self.buttons.insert(number);
        } else if !self.buttons.remove(&number) {
            return None;
        }
        Some(Command::Button { number, down })
    }

    /// The server releases every viewer's input. Leave it alone if we're holding nothing.
    pub fn release_all(&mut self) -> Option<Command> {
        if self.keys.is_empty() && self.buttons.is_empty() {
            return None;
        }
        self.keys.clear();
        self.buttons.clear();
        Some(Command::ReleaseAll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Command::*;

    #[test]
    fn only_a_view_holding_something_lets_go() {
        let mut held = HeldInput::default();
        assert_eq!(held.release_all(), None);
        assert_eq!(
            held.press(38, 0x61),
            Some(Key {
                keysym: 0x61,
                down: true
            })
        );
        assert_eq!(held.release_all(), Some(ReleaseAll));
        assert_eq!(held.release_all(), None);
        assert_eq!(
            held.button(1, true),
            Some(Button {
                number: 1,
                down: true
            })
        );
        assert_eq!(held.release_all(), Some(ReleaseAll));
        assert_eq!(held.button(1, false), None);
    }

    #[test]
    fn nothing_left_to_release_after_keys_and_buttons_come_up() {
        let mut held = HeldInput::default();
        assert_eq!(
            held.press(38, 0x61),
            Some(Key {
                keysym: 0x61,
                down: true
            })
        );
        assert_eq!(held.press(38, 0x61), None);
        assert_eq!(
            held.release(38),
            Some(Key {
                keysym: 0x61,
                down: false
            })
        );
        assert_eq!(held.release(38), None);
        assert_eq!(held.release_all(), None);
        for down in [true, false] {
            assert_eq!(held.button(3, down), Some(Button { number: 3, down }));
        }
        assert_eq!(held.release_all(), None);
        held.press(38, 0x61);
        held.button(3, true);
        held.release(38);
        assert_eq!(held.release_all(), Some(ReleaseAll));
    }

    #[test]
    fn keycodes_with_the_same_keysym_are_independent() {
        let mut held = HeldInput::default();
        held.press(36, 0xff0d);
        held.press(104, 0xff0d);
        held.release(36);
        assert_eq!(held.keysym(36), None);
        assert_eq!(held.keysym(104), Some(0xff0d));
        assert_eq!(held.release_all(), Some(ReleaseAll));
        assert_eq!(held.release(104), None);
    }

    #[test]
    fn input_commands_on_the_wire() {
        assert_eq!(Ack(u32::MAX).text(), "a,4294967295");
        assert_eq!(Video(true).text(), "v,1");
        assert_eq!(Video(false).text(), "v,0");
        assert_eq!(Move { x: 10, y: 20 }.text(), "m,10,20");
        assert_eq!(
            Button {
                number: 3,
                down: true
            }
            .text(),
            "b,3,1"
        );
        // Rust omits the trailing .0 on integral scroll deltas.
        assert_eq!(
            Scroll {
                dx: 0.0,
                dy: -12.34
            }
            .text(),
            "sp,0,-12.3"
        );
        assert_eq!(
            Key {
                keysym: 65,
                down: false
            }
            .text(),
            "k,65,0"
        );
        assert_eq!(
            Clipboard("hello, 世界\n📝".into()).text(),
            "c,hello, 世界\n📝"
        );
        assert_eq!(Microphone(true).text(), "mi,1");
        assert_eq!(Microphone(false).text(), "mi,0");
        assert_eq!(Keyframe.text(), "kf");
        assert_eq!(ReleaseAll.text(), "r");
    }
}
