//! The settings the tray menu offers, and `settings-<port>.json`, where what was picked is
//! kept. A saved setting stands in for the flag of the same name. One file per port, so a
//! second voxl on this machine has its own.
//!
//! A setting can keep voxl from starting (a monitor that's gone, say), and the menu is gone
//! with it. So a change is on trial until voxl has run with it for a while: if voxl starts
//! again before that, it goes back to the settings from before.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

type Args = HashMap<String, String>;
type Values = BTreeMap<String, String>;

pub enum Kind {
    /// On or off, and what it is without the flag.
    Toggle(bool),
    /// One of these (value, label), and what it is without the flag. A number may also be
    /// another one, as given on the command line.
    Pick {
        default: &'static str,
        options: &'static [(&'static str, &'static str)],
        number: bool,
    },
    /// A monitor's name; there is no telling which exist.
    #[cfg(target_os = "linux")]
    Monitor,
}

pub struct Setting {
    pub flag: &'static str,
    pub label: &'static str,
    pub kind: Kind,
}

const fn toggle(flag: &'static str, label: &'static str, default: bool) -> Setting {
    let kind = Kind::Toggle(default);
    Setting { flag, label, kind }
}

const fn pick(
    flag: &'static str,
    label: &'static str,
    default: &'static str,
    number: bool,
    options: &'static [(&'static str, &'static str)],
) -> Setting {
    let kind = Kind::Pick {
        default,
        options,
        number,
    };
    Setting { flag, label, kind }
}

/// In the menu's order; `None` is a line between groups. Not here, on purpose: the address,
/// the port and the login. A slip there locks everybody out, or lets anybody in.
pub const MENU: &[Option<Setting>] = &[
    Some(pick(
        "framerate",
        "Frame rate",
        "60",
        true,
        &[
            ("30", "30 fps"),
            ("60", "60 fps"),
            ("120", "120 fps"),
            ("144", "144 fps"),
            ("165", "165 fps"),
            ("240", "240 fps"),
        ],
    )),
    Some(pick(
        "crf",
        "Picture quality",
        "24",
        true,
        &[
            ("14", "Best"),
            ("18", "High"),
            ("24", "Standard"),
            ("30", "Low, for slow connections"),
        ],
    )),
    Some(pick(
        "max-kbps",
        "Data limit",
        "30000",
        true,
        &[
            ("10000", "10 Mbit/s"),
            ("30000", "30 Mbit/s"),
            ("50000", "50 Mbit/s"),
            ("100000", "100 Mbit/s"),
            ("200000", "200 Mbit/s"),
        ],
    )),
    #[cfg(target_os = "linux")]
    Some(pick(
        "encoder",
        "Encode with",
        "auto",
        false,
        &[
            ("auto", "Graphics card, if it can"),
            ("x264", "Processor only"),
        ],
    )),
    #[cfg(not(target_os = "linux"))]
    Some(pick(
        "encoder",
        "Encode with",
        "x264",
        false,
        &[
            ("x264", "Processor (recommended)"),
            ("videotoolbox", "Media engine (experimental)"),
        ],
    )),
    #[cfg(target_os = "linux")]
    Some(Setting {
        flag: "display",
        label: "Monitor",
        kind: Kind::Monitor,
    }),
    Some(toggle("exact-text", "Perfectly sharp text", true)),
    None,
    Some(toggle("audio-enabled", "Send this computer's sound", true)),
    Some(pick(
        "enable-clipboard",
        "Shared clipboard",
        "true",
        false,
        &[
            ("true", "Both ways"),
            ("out", "Only from this computer"),
            ("in", "Only to this computer"),
            ("false", "Off"),
        ],
    )),
    #[cfg(not(target_os = "linux"))]
    Some(toggle(
        "rich-clipboard",
        "Copy formatting and pictures",
        true,
    )),
    Some(pick(
        "file-transfers",
        "File transfers",
        "upload,download",
        false,
        &[
            ("upload,download", "Both ways"),
            ("download", "Only from this computer"),
            ("upload", "Only to this computer"),
            ("none", "Off"),
        ],
    )),
    Some(toggle(
        "microphone-extension",
        "Viewer's microphone in Google Meet",
        false,
    )),
    Some(toggle(
        "camera-extension",
        "Viewer's camera in Google Meet",
        false,
    )),
    None,
    #[cfg(not(target_os = "linux"))]
    Some(pick(
        "virtual-display",
        "Extra display",
        "auto",
        false,
        &[
            ("auto", "When a viewer asks for it"),
            ("on", "For every viewer"),
            ("off", "Never"),
        ],
    )),
    Some(toggle("quic", "Faster direct connection (UDP)", true)),
    Some(toggle(VIEW_ONLY, "Viewers can only watch", false)),
];

/// The one setting a viewer could lock themselves out with.
pub const VIEW_ONLY: &str = "read-only";

pub fn all() -> impl Iterator<Item = &'static Setting> {
    MENU.iter().flatten()
}

pub fn find(flag: &str) -> Option<&'static Setting> {
    all().find(|s| s.flag == flag)
}

impl Setting {
    /// What it is with these flags, written as in `options`.
    pub fn current(&self, args: &Args) -> String {
        let mut given = args.get(self.flag);
        if self.flag == "max-kbps" {
            given = given.or(args.get("video-bitrate"));
        }
        match &self.kind {
            Kind::Toggle(default) => crate::truthy(given, *default).to_string(),
            Kind::Pick {
                default, number, ..
            } => match (self.flag, given) {
                (_, None) => default.to_string(),
                // "30-60"
                (_, Some(v)) if *number => v.rsplit('-').next().unwrap_or("").trim().to_string(),
                ("encoder", Some(v)) if v == "nvenc" => default.to_string(),
                ("file-transfers", Some(v)) => {
                    let has = |what| v.split(',').any(|t| t.trim() == what);
                    match (has("upload"), has("download")) {
                        (true, true) => "upload,download",
                        (true, false) => "upload",
                        (false, true) => "download",
                        (false, false) => "none",
                    }
                    .into()
                }
                (_, Some(v)) => v.clone(),
            },
            #[cfg(target_os = "linux")]
            Kind::Monitor => given.cloned().unwrap_or_default(),
        }
    }

    /// Whether it can be set to that. The file may have been edited by hand.
    pub fn takes(&self, value: &str) -> bool {
        match &self.kind {
            Kind::Toggle(_) => matches!(value, "true" | "false"),
            Kind::Pick {
                options, number, ..
            } => {
                options.iter().any(|(v, _)| *v == value)
                    || *number && value.parse::<u32>().is_ok_and(|n| n > 0)
            }
            #[cfg(target_os = "linux")]
            Kind::Monitor => {
                !value.is_empty()
                    && value.len() < 32
                    && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            }
        }
    }
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Saved {
    settings: Values,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial: Option<Trial>,
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Trial {
    /// voxl has started with the change, and nothing yet says that went well.
    started: bool,
    before: Values,
}

/// Settings from before a change voxl didn't run with.
pub struct Reverted;

pub struct Store {
    path: PathBuf,
    /// The flags voxl was started with.
    given: Args,
    saved: Saved,
}

impl Store {
    /// `$XDG_CONFIG_HOME/voxl` or `~/.config/voxl`.
    pub fn path(port: &str) -> Option<PathBuf> {
        let peers = crate::wake::peers::path().ok()?;
        let port: u16 = port.parse().ok()?;
        Some(peers.with_file_name(format!("settings-{port}.json")))
    }

    /// Reads the file, without noting a start. One that makes no sense counts as empty.
    pub fn open(path: PathBuf, given: Args) -> Self {
        let mut saved: Saved = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                log::warn!("ignoring the tray's settings in {}: {e}", path.display());
                Saved::default()
            }),
            Err(_) => Saved::default(),
        };
        let known = |v: &mut Values| v.retain(|k, v| find(k).is_some_and(|s| s.takes(v)));
        known(&mut saved.settings);
        if let Some(t) = saved.trial.as_mut() {
            known(&mut t.before);
        }
        Store { path, given, saved }
    }

    /// voxl starts with these settings. If it last did so with a change and didn't last,
    /// that change is undone.
    pub fn starting(&mut self) -> Option<Reverted> {
        let trial = self.saved.trial.as_mut()?;
        let reverted = if trial.started {
            self.saved.settings = std::mem::take(&mut trial.before);
            self.saved.trial = None;
            Some(Reverted)
        } else {
            trial.started = true;
            None
        };
        self.save();
        reverted
    }

    /// voxl runs well with the latest change.
    pub fn confirm(&mut self) {
        // A change made since has its own trial to come.
        if self.saved.trial.as_ref().is_some_and(|t| t.started) {
            self.saved.trial = None;
            self.save();
        }
    }

    /// voxl was told to stop, which says nothing about the latest change.
    pub fn stopping(&mut self) {
        if let Some(t) = self.saved.trial.as_mut().filter(|t| t.started) {
            t.started = false;
            self.save();
        }
    }

    /// The flags with the settings in their place.
    pub fn args(&self) -> Args {
        let mut args = self.given.clone();
        for (k, v) in &self.saved.settings {
            args.insert(k.clone(), v.clone());
        }
        args
    }

    /// How many settings differ from what voxl was started with.
    pub fn changes(&self) -> usize {
        self.saved.settings.len()
    }

    /// Saves a choice. False if there is nothing to change or it couldn't be saved.
    pub fn set(&mut self, flag: &str, value: &str) -> bool {
        let Some(setting) = find(flag).filter(|s| s.takes(value)) else {
            return false;
        };
        if setting.current(&self.args()) == value {
            return false;
        }
        let mut settings = self.saved.settings.clone();
        if setting.current(&self.given) == value {
            settings.remove(flag);
        } else {
            settings.insert(flag.into(), value.into());
        }
        self.replace(settings)
    }

    /// Back to what voxl was started with.
    pub fn reset(&mut self) -> bool {
        self.changes() > 0 && self.replace(Values::new())
    }

    fn replace(&mut self, settings: Values) -> bool {
        let old = std::mem::replace(&mut self.saved.settings, settings);
        // With a change still on trial, "before" stays what last worked.
        let before = match self.saved.trial.take() {
            Some(t) => t.before,
            None => old.clone(),
        };
        self.saved.trial = Some(Trial {
            started: false,
            before,
        });
        self.save()
    }

    fn save(&self) -> bool {
        let done = write(&self.path, &self.saved);
        if let Err(e) = &done {
            log::warn!(
                "can't save the tray's settings in {}: {e}",
                self.path.display()
            );
        }
        done.is_ok()
    }
}

/// Written beside it and then put in place, so nothing ever reads half a file.
fn write(path: &Path, saved: &Saved) -> std::io::Result<()> {
    let mut data = serde_json::to_vec_pretty(saved)?;
    data.push(b'\n');
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut make = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(make.recursive(true), 0o700);
    make.create(dir)?;
    let own = path.with_extension(format!("{}.tmp", std::process::id()));
    let done = crate::tls::write_private(&own, &data).and_then(|()| std::fs::rename(&own, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&own);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("voxl-tray-{name}-{}", std::process::id()));
            Dir(dir)
        }
        fn open(&self, given: &[(&str, &str)]) -> Store {
            Store::open(self.0.join("settings-1.json"), args(given))
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn args(given: &[(&str, &str)]) -> Args {
        given
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn every_setting_is_a_flag_and_takes_its_own_values() {
        for s in all() {
            assert!(crate::help::lists(s.flag), "--{} isn't in the help", s.flag);
            if let Kind::Pick {
                default, options, ..
            } = &s.kind
            {
                assert!(options.iter().any(|(v, _)| v == default), "{}", s.flag);
                assert!(options.iter().all(|(v, _)| s.takes(v)), "{}", s.flag);
            }
        }
        for flag in [
            "addr",
            "port",
            "basic-auth-password",
            "enable-basic-auth",
            "tls",
        ] {
            assert!(find(flag).is_none());
        }
    }

    #[test]
    fn reads_flags_as_the_server_does() {
        let a = args(&[
            ("framerate", "30-75"),
            ("video-bitrate", "8000"),
            ("encoder", "nvenc"),
            ("file-transfers", "download, upload"),
            ("read-only", "yes"),
        ]);
        let current = |flag| find(flag).unwrap().current(&a);
        assert_eq!(current("framerate"), "75");
        assert_eq!(current("max-kbps"), "8000");
        #[cfg(target_os = "linux")]
        assert_eq!(current("encoder"), "auto");
        assert_eq!(current("file-transfers"), "upload,download");
        assert_eq!(current("read-only"), "true");
        assert_eq!(current("quic"), "true");
        assert_eq!(current("crf"), "24");
    }

    #[test]
    fn a_choice_is_kept_and_stands_in_for_the_flag() {
        let dir = Dir::new("kept");
        let given = [("framerate", "144"), ("port", "1")];
        let mut s = dir.open(&given);
        assert!(!s.set("framerate", "144"), "nothing to change");
        assert!(!s.set("port", "2") && !s.set("quic", "maybe") && !s.set("crf", "0"));
        assert!(s.set("framerate", "60") && s.set("quic", "false"));
        let s = dir.open(&given);
        assert_eq!(
            (&*s.args()["framerate"], &*s.args()["quic"]),
            ("60", "false")
        );
        assert_eq!((s.args()["port"].as_str(), s.changes()), ("1", 2));
        // Back to the flag's own value: no change any more.
        let mut s = s;
        assert!(s.set("framerate", "144"));
        assert_eq!(s.changes(), 1);
        assert!(s.reset() && !s.reset());
        assert_eq!(dir.open(&given).args(), args(&given));
    }

    #[test]
    fn a_change_voxl_does_not_run_with_is_undone() {
        let dir = Dir::new("undone");
        let mut s = dir.open(&[]);
        assert!(s.starting().is_none() && s.set("crf", "18"));
        let mut s = dir.open(&[]);
        assert!(s.starting().is_none());
        s.confirm();
        // Two changes at once, and then it doesn't last.
        assert!(s.set("crf", "30") && s.set("framerate", "240"));
        assert!(dir.open(&[]).starting().is_none());
        let mut s = dir.open(&[]);
        assert_eq!(s.args()["crf"], "30");
        assert!(s.starting().is_some());
        assert_eq!(s.args(), args(&[("crf", "18")]));
        assert!(dir.open(&[]).starting().is_none());
    }

    #[test]
    fn an_orderly_stop_is_no_failure() {
        let dir = Dir::new("stop");
        let mut s = dir.open(&[]);
        assert!(s.set("crf", "18") && s.starting().is_none());
        s.stopping();
        let mut s = dir.open(&[]);
        assert!(s.starting().is_none());
        assert_eq!(s.args()["crf"], "18");
        // A change made while the last one is on trial isn't confirmed with it.
        assert!(s.set("crf", "14"));
        s.confirm();
        assert!(s.saved.trial.is_some());
    }

    #[test]
    fn a_damaged_or_edited_file_does_no_harm() {
        let dir = Dir::new("edited");
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("settings-1.json");
        std::fs::write(&file, "{").unwrap();
        assert_eq!(dir.open(&[]).changes(), 0);
        let text =
            r#"{"settings":{"crf":"21","addr":"0.0.0.0","enable-basic-auth":"false","quic":"x"}}"#;
        std::fs::write(&file, text).unwrap();
        assert_eq!(dir.open(&[]).args(), args(&[("crf", "21")]));
    }
}
