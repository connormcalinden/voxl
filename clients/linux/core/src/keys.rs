//! Mirrors VoxlProtocol/Keysym.swift. Linux keyvals are already X keysyms.

pub const SHIFT_L: u32 = 0xffe1;
pub const SHIFT_R: u32 = 0xffe2;
pub const CONTROL_L: u32 = 0xffe3;
pub const CONTROL_R: u32 = 0xffe4;
pub const ALT_L: u32 = 0xffe9;
pub const ALT_R: u32 = 0xffea;
pub const SUPER_L: u32 = 0xffeb;
pub const SUPER_R: u32 = 0xffec;
pub const ALT_GR: u32 = 0xfe03;

/// Ordinary modifiers keep their side and keysym on every OS. The Mac server
/// interprets Super as Command, Alt as Option, and Control as Control.
pub fn modifier(keyval: u32) -> Option<u32> {
    match keyval {
        SHIFT_L | SHIFT_R | CONTROL_L | CONTROL_R | ALT_L | ALT_R | SUPER_L | SUPER_R | ALT_GR => {
            Some(keyval)
        }
        0xffe7 => Some(SUPER_L), // Meta
        0xffe8 => Some(SUPER_R),
        _ => None,
    }
}

/// Only an explicit local paste substitutes Command for Control on a Mac.
pub fn paste_modifier(remote_os: Option<&str>) -> u32 {
    if remote_os == Some("macos") {
        SUPER_L
    } else {
        CONTROL_L
    }
}

pub fn character(c: char) -> u32 {
    match c as u32 {
        n @ (0x20..=0x7e | 0xa0..=0xff) => n,
        n => 0x0100_0000 | n,
    }
}

/// Shortcut modifiers only. Ignore locks and mouse button state. Count Meta
/// and Hyper as Super so an extra modifier never triggers an app shortcut.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppShortcut {
    /// One-based tab number.
    Tab(u8),
    PreviousTab,
    NextTab,
    AddMachine,
    Switcher,
    Overview,
    Files,
    Microphone,
    Camera,
    Settings,
    Sharpen,
    FullScreen,
    ToggleWindow,
    CloseTab,
    ToggleKeyboard,
    Quit,
}

impl AppShortcut {
    pub const MODIFIERS: Modifiers = Modifiers {
        ctrl: true,
        alt: true,
        shift: false,
        super_key: false,
    };

    /// Keyvals for the window's actions, also used while the machine owns the keyboard.
    pub const BINDINGS: &'static [(u32, Self)] = &[
        (b'1' as u32, Self::Tab(1)),
        (b'2' as u32, Self::Tab(2)),
        (b'3' as u32, Self::Tab(3)),
        (b'4' as u32, Self::Tab(4)),
        (b'5' as u32, Self::Tab(5)),
        (b'6' as u32, Self::Tab(6)),
        (b'7' as u32, Self::Tab(7)),
        (b'8' as u32, Self::Tab(8)),
        (b'9' as u32, Self::Tab(9)),
        (0xff51, Self::PreviousTab),
        (0xff53, Self::NextTab),
        (b't' as u32, Self::AddMachine),
        (b'k' as u32, Self::Switcher),
        (b'o' as u32, Self::Overview),
        (b'l' as u32, Self::Files),
        (b'm' as u32, Self::Microphone),
        (b'c' as u32, Self::Camera),
        (b's' as u32, Self::Settings),
        (b'u' as u32, Self::Sharpen),
        (b'f' as u32, Self::FullScreen),
        (0xff0d, Self::ToggleWindow),
        (b'w' as u32, Self::CloseTab),
        (0xff1b, Self::ToggleKeyboard),
        (b'q' as u32, Self::Quit),
    ];
}

/// The same physical key in a Latin layout, supplied by the caller when available.
/// Keep Latin layouts (including AZERTY), named keys and ordinary typing intact.
fn shortcut_key(keyval: u32, latin: Option<u32>) -> u32 {
    let non_latin = match keyval {
        // Legacy X keysyms for Kana, Arabic, Cyrillic, Greek, Hebrew, Thai and Hangul.
        0x04a1..=0x07ff | 0x0ce0..=0x0dff | 0x0ea1..=0x0eff => true,
        0x0100_0250..=0x0110_ffff => {
            char::from_u32(keyval & 0x00ff_ffff).is_some_and(char::is_alphanumeric)
        }
        _ => false,
    };
    if non_latin && let Some(latin @ 0x20..=0x7e) = latin {
        return latin;
    }
    keyval
}

fn lower(keyval: u32) -> u32 {
    if let Ok(b) = u8::try_from(keyval) {
        b.to_ascii_lowercase() as u32
    } else {
        keyval
    }
}

pub fn app_shortcut(keyval: u32, latin: Option<u32>, mods: Modifiers) -> Option<AppShortcut> {
    if mods != AppShortcut::MODIFIERS {
        return None;
    }
    let key = lower(shortcut_key(keyval, latin));
    AppShortcut::BINDINGS
        .iter()
        .find_map(|&(k, action)| (k == key).then_some(action))
}

pub fn is_paste(keyval: u32, latin: Option<u32>, mods: Modifiers) -> bool {
    mods.ctrl && !mods.alt && !mods.super_key && lower(shortcut_key(keyval, latin)) == b'v' as u32
}

/// Key to send for a key event that the app didn't take. A dead key or
/// composed character can instead arrive as committed text via `character`.
pub fn key(keyval: u32, latin: Option<u32>, mods: Modifiers) -> Option<u32> {
    match keyval {
        0 | 0x00ff_ffff => None, // NoSymbol, VoidSymbol
        0xff8d => Some(0xff0d),  // keypad Enter
        _ if mods.ctrl || mods.super_key => Some(shortcut_key(keyval, latin)),
        _ => Some(keyval),
    }
    .map(|k| modifier(k).unwrap_or(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: Modifiers = AppShortcut::MODIFIERS;
    const CTRL: Modifiers = Modifiers { alt: false, ..APP };

    #[test]
    fn characters_and_named_keys() {
        for (c, expected) in [
            ('a', 0x61),
            ('A', 0x41),
            ('ß', 0xdf),
            ('ф', 0x0100_0444),
            ('📝', 0x0101_f4dd),
            (' ', 0x20),
            ('~', 0x7e),
            ('\u{7f}', 0x0100_007f),
            ('\u{a0}', 0xa0),
            ('ÿ', 0xff),
            ('Ā', 0x0100_0100),
        ] {
            assert_eq!(character(c), expected);
        }
        let plain = Modifiers::default();
        assert_eq!(key(0xff0d, None, plain), Some(0xff0d));
        assert_eq!(key(0xff52, None, plain), Some(0xff52));
        assert_eq!(key(0, None, plain), None);
        assert_eq!(key(0x00ff_ffff, None, plain), None);
    }

    #[test]
    fn shortcuts_use_the_latin_letter_on_non_latin_layouts() {
        for c in [character('с'), 0x06d3] {
            assert_eq!(key(c, Some(0x63), CTRL), Some(0x63));
            assert_eq!(key(c, Some(0x63), Modifiers::default()), Some(c));
            assert_eq!(key(c, None, CTRL), Some(c));
        }
        assert_eq!(key(0x71, Some(0x61), CTRL), Some(0x71));
        assert_eq!(
            app_shortcut(0x06d4, Some(0x74), APP),
            Some(AppShortcut::AddMachine)
        );
        assert_eq!(
            app_shortcut(character('ц'), Some(0x57), APP),
            Some(AppShortcut::CloseTab)
        );
        // Persian number row. The same key in a Latin group selects tab 3.
        assert_eq!(
            app_shortcut(character('۳'), Some(character('3')), APP),
            Some(AppShortcut::Tab(3))
        );
        assert_eq!(app_shortcut(character('۳'), None, APP), None);
        assert_eq!(app_shortcut(0x61, Some(0x71), APP), None);
        assert_eq!(app_shortcut(0xff52, Some(0x74), APP), None);
    }

    #[test]
    fn control_and_super_stay_distinct_except_for_explicit_mac_paste() {
        for sym in [
            SHIFT_L, SHIFT_R, CONTROL_L, CONTROL_R, ALT_L, ALT_R, SUPER_L, SUPER_R, ALT_GR,
        ] {
            assert_eq!(modifier(sym), Some(sym));
            assert_eq!(key(sym, None, CTRL), Some(sym));
        }
        assert_eq!(modifier(0x61), None);
        assert_eq!(paste_modifier(Some("macos")), SUPER_L);
        for os in [Some("linux"), Some("windows"), None] {
            assert_eq!(paste_modifier(os), CONTROL_L);
        }
        assert!(is_paste(0x76, None, CTRL));
        assert!(is_paste(
            0x56,
            None,
            Modifiers {
                shift: true,
                ..CTRL
            }
        ));
        assert!(is_paste(character('м'), Some(0x76), CTRL));
        assert!(!is_paste(0x76, None, APP));
        assert!(!is_paste(
            0x76,
            None,
            Modifiers {
                super_key: true,
                ..CTRL
            }
        ));
    }

    #[test]
    fn only_reserved_ctrl_alt_combinations_stay_here() {
        use AppShortcut::*;
        for n in 1..=9 {
            assert_eq!(app_shortcut(0x30 + n, None, APP), Some(Tab(n as u8)));
        }
        for (k, action) in "tkolmcsufwq".chars().zip([
            AddMachine, Switcher, Overview, Files, Microphone, Camera, Settings, Sharpen,
            FullScreen, CloseTab, Quit,
        ]) {
            assert_eq!(app_shortcut(character(k), None, APP), Some(action));
        }
        assert_eq!(app_shortcut(0xff51, None, APP), Some(PreviousTab));
        assert_eq!(app_shortcut(0xff53, None, APP), Some(NextTab));
        assert_eq!(app_shortcut(0xff0d, None, APP), Some(ToggleWindow));
        assert_eq!(app_shortcut(0xff1b, None, APP), Some(ToggleKeyboard));
        for k in [0x30, 0x76, 0xff09, SUPER_L, 0xffbe] {
            assert_eq!(app_shortcut(k, None, APP), None);
        }
        for mods in [
            CTRL,
            Modifiers { ctrl: false, ..APP },
            Modifiers { shift: true, ..APP },
            Modifiers {
                super_key: true,
                ..APP
            },
        ] {
            assert_eq!(app_shortcut(0x77, None, mods), None);
            assert_eq!(app_shortcut(0xff09, None, mods), None);
        }
    }
}
