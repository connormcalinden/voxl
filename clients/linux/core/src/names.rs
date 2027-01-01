//! Mirrors VoxlProtocol/FileNames.swift.

use icu_normalizer::ComposingNormalizer;
use icu_properties::{CodePointMapData, props::GeneralCategory};

pub(crate) fn is_format(c: char) -> bool {
    CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::Format
}

/// One visible component. Linux lets a colon be a colon.
pub struct LocalName;
impl LocalName {
    pub const LIMIT: usize = 200;

    pub fn clean(name: &str) -> String {
        let mut out = String::new();
        for c in name.chars() {
            match c {
                '/' | '\\' | '\u{2028}' | '\u{2029}' => out.push('_'),
                '\u{200c}' | '\u{200d}' => out.push(c), // Emoji and some scripts need joiners.
                c if c.is_control() => out.push('_'),
                c if is_format(c) => (), // Includes direction overrides that disguise extensions.
                c if c.is_whitespace() => {
                    if !out.ends_with("  ") {
                        out.push(' ');
                    }
                }
                c => out.push(c),
            }
        }
        let mut name = out.trim().to_owned();
        if name.starts_with('.') {
            name.replace_range(..1, "_");
        }
        if name.is_empty() {
            return "Untitled".into();
        }
        fit(&name, "", Self::LIMIT)
    }

    pub fn zip(folder: &str) -> String {
        fit(&Self::clean(folder), "", Self::LIMIT - 4) + ".zip"
    }

    pub fn numbered(name: &str, n: usize) -> String {
        fit(&Self::clean(name), &format!(" {n}"), Self::LIMIT)
    }
}

/// Keep a short extension and truncate only at a UTF-8 boundary.
fn fit(name: &str, suffix: &str, limit: usize) -> String {
    let split = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= 20)
        .unwrap_or(name.len());
    let (stem, ext) = name.split_at(split);
    let end = stem.floor_char_boundary(limit - ext.len() - suffix.len());
    format!("{}{suffix}{ext}", &stem[..end])
}

/// Also obey the server's clean_name, which rejects both kinds of slash.
pub struct RemoteName;
impl RemoteName {
    pub fn clean(name: &str, os: Option<&str>) -> String {
        let windows = os == Some("windows");
        let text: String = ComposingNormalizer::new_nfc()
            .normalize(name)
            .chars()
            .map(|c| {
                if c.is_control() || "/\\".contains(c) || (windows && ":<>\"|?*".contains(c)) {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let name = fit(text.trim(), "", LocalName::LIMIT);
        let name = if windows {
            name.trim_end_matches(['.', ' '])
        } else {
            &name
        };
        match name {
            "" | "." | ".." => "Untitled".into(),
            _ => name.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_plain_visible_component() {
        for (raw, expected) in [
            ("report.pdf", "report.pdf"),
            ("Zoë 日本語 👩‍👩‍👧.txt", "Zoë 日本語 👩‍👩‍👧.txt"),
            ("../../etc/passwd", "_._.._etc_passwd"),
            ("/etc/passwd", "_etc_passwd"),
            ("a:b", "a:b"),
            ("..", "_."),
            (".", "_"),
            ("", "Untitled"),
            ("  ", "Untitled"),
            (".zshrc", "_zshrc"),
            ("\u{200B}.zshrc", "_zshrc"),
            (" .zshrc", "_zshrc"),
            ("holiday\u{202E}gpj.app", "holidaygpj.app"),
            ("a\u{2066}b\u{FEFF}c", "abc"),
            ("a\nb\0c\u{1B}[31m\u{2028}d", "a_b_c_[31m_d"),
            (
                &format!("photo.jpg{}.app", "\u{3000}".repeat(80)),
                "photo.jpg  .app",
            ),
        ] {
            assert_eq!(LocalName::clean(raw), expected);
        }
    }

    #[test]
    fn byte_limit_includes_numbering_and_zip() {
        for unit in ["a", "é", "日", "👍"] {
            let name = LocalName::clean(&(unit.repeat(400) + ".tar.gz"));
            assert!((197..=200).contains(&name.len()) && name.ends_with(".gz"));
            let copy = LocalName::numbered(&name, 1000);
            assert!(copy.len() <= 200 && copy.ends_with(" 1000.gz"));
            let zip = LocalName::zip(&name);
            assert!(zip.len() <= 200 && zip.ends_with(".zip"));
        }
        assert_eq!(
            LocalName::clean(&format!("a.{}", "b".repeat(400))).len(),
            200
        );
        assert_eq!(LocalName::numbered("a.txt", 2), "a 2.txt");
        assert_eq!(LocalName::numbered("Makefile", 3), "Makefile 3");
        assert_eq!(LocalName::zip("../x"), "_._x.zip");
    }

    #[test]
    fn names_for_the_machine() {
        assert_eq!(RemoteName::clean("a\\b\nc:d", Some("linux")), "a_b_c:d");
        assert_eq!(RemoteName::clean("a:b?.txt. ", Some("windows")), "a_b_.txt");
        assert_eq!(RemoteName::clean("e\u{301}", None), "é");
        assert_eq!(RemoteName::clean("...", Some("windows")), "Untitled");
        assert_eq!(RemoteName::clean(".env", Some("linux")), ".env");
        let name = RemoteName::clean(&("日".repeat(80) + ".zip"), None);
        assert!(name.len() <= 200 && name.ends_with(".zip"));
    }
}
