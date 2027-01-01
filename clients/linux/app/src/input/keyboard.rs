use super::*;
use crate::ui::window::SHORTCUTS;
use gtk::{
    gdk::{Key, ModifierType as Mask},
    glib::translate::IntoGlib,
};
use std::collections::HashSet;
use voxl_client_core::{
    keys::{self, *},
    protocol::Command,
};

#[derive(Default)]
pub(super) struct Keyboard {
    compose: gtk::IMContextSimple,
    composing: Cell<bool>,
    // Keys handled locally don't go into HeldInput. Ignore their repeats and ups.
    local: RefCell<HashSet<u32>>,
}

impl Input {
    pub(super) fn sync_pointer_modifiers(&self, s: &Session, event: &gdk::Event) {
        if self.has_keyboard(s) {
            sync(
                &mut self.held.borrow_mut(),
                modifiers(event.modifier_state()),
                |c| s.send(c),
            );
        }
    }

    /// The modifiers down on the machine when an asynchronous paste is ready.
    pub fn held_modifiers(&self) -> Vec<u32> {
        let held = self.held.borrow();
        [
            CONTROL_L, CONTROL_R, SHIFT_L, SHIFT_R, ALT_L, ALT_R, ALT_GR, SUPER_L, SUPER_R,
        ]
        .into_iter()
        .filter_map(|sym| {
            held.keysym(slot(sym))
                .or_else(|| held.keysym(inferred(sym)))
        })
        .collect()
    }
}

impl Keyboard {
    pub(super) fn attach(&self, session: &Rc<Session>) {
        let weak = Rc::downgrade(session);
        let preedit = weak.clone();
        self.compose.connect_preedit_start(move |_| {
            if let Some(s) = preedit.upgrade() {
                s.input.keyboard.composing.set(true);
            }
        });
        let end = weak.clone();
        self.compose.connect_preedit_end(move |_| {
            if let Some(s) = end.upgrade() {
                s.input.keyboard.composing.set(false);
            }
        });
        let commit = weak.clone();
        self.compose.connect_commit(move |_, text| {
            let Some(s) = commit.upgrade() else { return };
            if s.input.has_keyboard(&s) {
                for keysym in text.chars().map(character) {
                    s.send(Command::Key { keysym, down: true });
                    s.send(Command::Key {
                        keysym,
                        down: false,
                    });
                }
            }
        });

        // Capture both halves before GTK's focus navigation and menu accelerators.
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        events.connect_event(move |_, event| {
            let Some(key) = event.downcast_ref::<gdk::KeyEvent>() else {
                return glib::Propagation::Proceed;
            };
            let Some(s) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !s.input.is_enabled() || !s.is_visible() || !s.view.widget().has_focus() {
                return glib::Propagation::Proceed;
            }
            let keyboard = &s.input.keyboard;
            if keyboard.local_key(&s, key) {
                return glib::Propagation::Stop;
            }
            if !s.input.keyboard_enabled() {
                return glib::Propagation::Proceed;
            }
            // Don't let Tab or Space move focus to the toolbar while the first
            // whole picture is on its way, or let early keys reach the machine.
            if s.input.accepts(&s) {
                keyboard.handle(&s, key);
            }
            glib::Propagation::Stop
        });
        // Application accelerators are capture controllers on the window. Run
        // first there, and follow the view when it moves to a window of its own.
        let controller = events.clone();
        session.view.widget().connect_map(move |view| {
            if let Some(root) = view.root() {
                root.add_controller(controller.clone());
            }
        });
        session.view.widget().connect_unmap(move |_| {
            if let Some(root) = events.widget() {
                root.remove_controller(&events);
            }
        });
    }

    pub(super) fn reset(&self) {
        self.compose.reset();
        self.composing.set(false);
        self.local.borrow_mut().clear();
    }

    // Handle the reserved shortcuts even while the keyboard is released. In
    // particular, holding Ctrl+Alt+Escape must only toggle capture once.
    fn local_key(&self, s: &Session, event: &gdk::KeyEvent) -> bool {
        let code = event.keycode();
        if event.event_type() == gdk::EventType::KeyRelease {
            return self.local.borrow_mut().remove(&code);
        }
        if self.local.borrow().contains(&code) {
            return true;
        }
        let mods = modifiers(event.modifier_state());
        if mods != AppShortcut::MODIFIERS || s.input.held.borrow().keysym(code).is_some() {
            return false;
        }
        let (sym, latin, alt_gr) = translated(s, event, mods);
        if !alt_gr && let Some(shortcut) = keys::app_shortcut(sym, latin, mods) {
            if let Some(name) = action(shortcut) {
                let _ = s.view.widget().activate_action(name, None);
            }
            // The action itself can reset all input, open a dialog or switch tabs.
            if s.input.accepts(s) && s.view.widget().has_focus() {
                self.local.borrow_mut().insert(code);
            }
            return true;
        }
        false
    }

    fn handle(&self, s: &Session, event: &gdk::KeyEvent) {
        let down = event.event_type() == gdk::EventType::KeyPress;
        let code = event.keycode();
        let key = event.keyval();
        let mods = modifiers(event.modifier_state());
        let held = &s.input.held;
        if let Some(sym) = modifier(key.into_glib()) {
            let command = change_modifier(&mut held.borrow_mut(), sym, down);
            if let Some(command) = command {
                s.send(command);
            }
            return;
        }
        if !down {
            if let Some(command) = held.borrow_mut().release(code) {
                s.send(command);
            }
            return;
        }
        sync(&mut held.borrow_mut(), mods, |c| s.send(c));
        if let Some(keysym) = held.borrow().keysym(code) {
            s.send(Command::Key { keysym, down: true });
            return;
        }
        let (sym, latin, alt_gr) = translated(s, event, mods);
        if !alt_gr && is_paste(sym, latin, mods) {
            self.local.borrow_mut().insert(code);
            s.clipboard.paste(mods.shift);
            return;
        }

        // Let GTK resolve dead keys and Multi_key sequences against its compose
        // tables. Plain characters stay down until the physical key comes up.
        if (self.composing.get()
            || key == Key::Multi_key
            || matches!(key.into_glib(), 0xfe50..=0xfe6f | 0xfe80..=0xfe93))
            && self.compose.filter_keypress(event)
        {
            self.local.borrow_mut().insert(code);
            return;
        }
        let sym = if (0xff80..=0xffbd).contains(&sym) && s.os().as_deref() == Some("macos") {
            mac_keypad(key)
        } else {
            sym
        };
        if let Some(keysym) = keys::key(sym, latin, mods)
            && let Some(command) = held.borrow_mut().press(code, keysym)
        {
            s.send(command);
        }
    }
}

fn action(shortcut: AppShortcut) -> Option<&'static str> {
    SHORTCUTS.iter().find_map(|&(name, key)| {
        let sym = Key::from_name(key)?.into_glib();
        (keys::app_shortcut(sym, None, AppShortcut::MODIFIERS) == Some(shortcut)).then_some(name)
    })
}

fn modifiers(state: Mask) -> Modifiers {
    Modifiers {
        ctrl: state.contains(Mask::CONTROL_MASK),
        alt: state.contains(Mask::ALT_MASK),
        shift: state.contains(Mask::SHIFT_MASK),
        super_key: state.intersects(Mask::SUPER_MASK | Mask::META_MASK | Mask::HYPER_MASK),
    }
}

// GDK may give a legacy Cyrillic, Greek, etc. keysym. The servers all understand
// Unicode keysyms. Keep named keys, including the separate keypad keys, intact.
fn keyval(key: Key) -> u32 {
    let raw = key.into_glib();
    if (0xfe00..=0xffff).contains(&raw) {
        return raw;
    }
    key.to_unicode().map_or(raw, character)
}

// The Mac server recognises KP_Enter, but not the other keypad symbols.
// As in the Mac viewer, send the character or navigation key Num Lock chose.
fn mac_keypad(key: Key) -> u32 {
    match key {
        Key::KP_Tab => Key::Tab,
        Key::KP_Home => Key::Home,
        Key::KP_Left => Key::Left,
        Key::KP_Up => Key::Up,
        Key::KP_Right => Key::Right,
        Key::KP_Down => Key::Down,
        Key::KP_Page_Up => Key::Page_Up,
        Key::KP_Page_Down => Key::Page_Down,
        Key::KP_End => Key::End,
        Key::KP_Insert => Key::Insert,
        Key::KP_Delete => Key::Delete,
        Key::KP_F1 => Key::F1,
        Key::KP_F2 => Key::F2,
        Key::KP_F3 => Key::F3,
        Key::KP_F4 => Key::F4,
        _ => return key.to_unicode().map_or(key.into_glib(), character),
    }
    .into_glib()
}

fn translated(s: &Session, event: &gdk::KeyEvent, mods: Modifiers) -> (u32, Option<u32>, bool) {
    let sym = keyval(event.keyval());
    let alt_gr = s.input.held.borrow().keysym(slot(ALT_GR)).is_some() || event.level() >= 2;
    let latin = if !alt_gr && (mods.ctrl || mods.super_key) && sym > 0xff {
        latin_key(s, event.keycode(), mods.shift)
    } else {
        None
    };
    (sym, latin, alt_gr)
}

fn latin_key(s: &Session, code: u32, shift: bool) -> Option<u32> {
    if let Some(entries) = s.view.widget().display().map_keycode(code) {
        for (entry, key) in entries {
            if entry.level() == i32::from(shift)
                && let Some(c) = key.to_unicode().filter(char::is_ascii_graphic)
            {
                return Some(character(c));
            }
        }
    }
    qwerty(code, shift)
}

// An XKB keycode on evdev is the Linux code plus eight. A machine may only
// have a non-Latin layout installed, with no Latin group to ask GDK for.
fn qwerty(code: u32, shift: bool) -> Option<u32> {
    for (start, plain, shifted) in [
        (10, "1234567890-=", "!@#$%^&*()_+"),
        (24, "qwertyuiop[]", "QWERTYUIOP{}"),
        (38, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (51, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ] {
        let row = if shift { shifted } else { plain };
        if let Some(&sym) = row.as_bytes().get(code.wrapping_sub(start) as usize) {
            return Some(u32::from(sym));
        }
    }
    None
}

// Use one slot per side, outside the XKB keycode range.
fn slot(sym: u32) -> u32 {
    0x8000_0000 | sym
}

// A modifier inferred from the flags has no known side. Either release
// can end it, but a stray right up must never end a real left press.
fn inferred(left: u32) -> u32 {
    0x4000_0000 | left
}

fn change_modifier(held: &mut HeldInput, sym: u32, down: bool) -> Option<Command> {
    if down {
        let guessed = held.release(inferred(sym)).is_some();
        held.press(slot(sym), sym).filter(|_| !guessed)
    } else {
        let left = match sym {
            SHIFT_R | CONTROL_R | ALT_R | SUPER_R => sym - 1,
            _ => sym,
        };
        held.release(slot(sym))
            .or_else(|| held.release(inferred(left)))
    }
}

fn sync(held: &mut HeldInput, mods: Modifiers, mut send: impl FnMut(Command)) {
    for (left, down) in [
        (SHIFT_L, mods.shift),
        (CONTROL_L, mods.ctrl),
        (ALT_L, mods.alt),
        (SUPER_L, mods.super_key),
    ] {
        let right = left + 1;
        if !down {
            for code in [slot(left), slot(right), inferred(left)] {
                if let Some(command) = held.release(code) {
                    send(command);
                }
            }
        } else if held.keysym(slot(left)).is_none()
            && held.keysym(slot(right)).is_none()
            && held.keysym(inferred(left)).is_none()
            && let Some(command) = held.press(inferred(left), left)
        {
            send(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_actions_match_the_windows_accelerators() {
        for &(_, shortcut) in AppShortcut::BINDINGS {
            assert!(action(shortcut).is_some(), "{shortcut:?}");
        }
        assert_eq!(action(AppShortcut::Tab(4)), Some("win.tab-4"));
        assert_eq!(action(AppShortcut::Quit), Some("app.quit"));
    }

    #[test]
    fn legacy_letters_are_unicode_but_named_keys_stay_named() {
        assert_eq!(keyval(Key::Cyrillic_ef), character('ф'));
        assert_eq!(keyval(Key::EuroSign), character('€'));
        assert_eq!(keyval(Key::KP_6), 0xffb6);
        assert_eq!(keyval(Key::ISO_Left_Tab), 0xfe20);
        assert_eq!(keyval(Key::BackSpace), 0xff08);
    }

    #[test]
    fn keypad_works_with_the_mac_servers_named_keys() {
        assert_eq!(mac_keypad(Key::KP_6), character('6'));
        assert_eq!(mac_keypad(Key::KP_Right), Key::Right.into_glib());
        assert_eq!(mac_keypad(Key::KP_Decimal), character('.'));
        assert_eq!(mac_keypad(Key::KP_Delete), Key::Delete.into_glib());
        assert_eq!(mac_keypad(Key::KP_Add), character('+'));
    }

    #[test]
    fn shortcuts_in_a_single_non_latin_group() {
        let ctrl = modifiers(Mask::CONTROL_MASK | Mask::LOCK_MASK);
        let c = keyval(Key::Cyrillic_es);
        assert_eq!(keys::key(c, qwerty(54, false), ctrl), Some(character('c')));
        assert!(is_paste(keyval(Key::Cyrillic_em), qwerty(55, true), ctrl));
        assert_eq!(qwerty(24, true), Some(character('Q')));
        assert_eq!(qwerty(50, false), None);
        assert_eq!(qwerty(1, false), None);
    }

    #[test]
    fn stray_right_release_does_not_cancel_a_left_press() {
        let mut held = HeldInput::default();
        for left in [SHIFT_L, CONTROL_L, ALT_L, SUPER_L] {
            assert!(change_modifier(&mut held, left, true).is_some());
            assert_eq!(change_modifier(&mut held, left + 1, false), None);
            assert_eq!(
                change_modifier(&mut held, left, false),
                Some(Command::Key {
                    keysym: left,
                    down: false
                })
            );
        }
        assert_eq!(held.release_all(), None);
    }

    #[test]
    fn a_key_held_across_a_tab_change_can_be_released_from_either_side() {
        let mut held = HeldInput::default();
        let mut sent = vec![];
        let mods = modifiers(Mask::CONTROL_MASK | Mask::SHIFT_MASK);
        change_modifier(&mut held, SHIFT_R, true);
        sync(&mut held, mods, |c| sent.push(c));
        sync(&mut held, mods, |c| sent.push(c));
        assert_eq!(
            sent,
            [Command::Key {
                keysym: CONTROL_L,
                down: true
            }]
        );
        assert_eq!(
            change_modifier(&mut held, CONTROL_R, false),
            Some(Command::Key {
                keysym: CONTROL_L,
                down: false
            })
        );
        sync(&mut held, Modifiers::default(), |c| sent.push(c));
        assert_eq!(
            sent[1],
            Command::Key {
                keysym: SHIFT_R,
                down: false
            }
        );
        assert_eq!(held.release_all(), None);
    }
}
