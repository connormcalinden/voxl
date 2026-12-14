//! Install only into the user's Voxl directory. Browser profiles stay untouched.
use crate::{login::random_password, tls::write_private};
use std::env;
use std::fs;
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

const ASSETS: &[(&str, &str)] = &[
    (
        "camera.js",
        include_str!("../../web/camera-extension/camera.js"),
    ),
    (
        "bridge.js",
        include_str!("../../web/camera-extension/bridge.js"),
    ),
    (
        "worker.js",
        include_str!("../../web/camera-extension/worker.js"),
    ),
    (
        "manifest.json",
        include_str!("../../web/camera-extension/manifest.json"),
    ),
];

fn directory() -> io::Result<PathBuf> {
    let absolute = |var| {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    let root = absolute("LOCALAPPDATA");
    #[cfg(target_os = "macos")]
    let root = absolute("HOME").map(|p| p.join("Library/Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let root = absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|p| p.join(".config")));
    Ok(root
        .ok_or_else(|| Error::other("no user configuration directory"))?
        .join("voxl")
        .join("camera-extension"))
}

fn prepare(dir: &Path) -> io::Result<String> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(Error::other("expected a camera-extension directory"));
    }
    let path = dir.join("pairing.json");
    let key = random_password();
    match write_private(&path, format!("\"{key}\"").as_bytes()) {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            if path.symlink_metadata()?.is_file() {
                let value = fs::read_to_string(&path)?;
                if let Ok(key) = serde_json::from_str::<String>(&value) {
                    if key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Ok(key);
                    }
                }
            }
            Err(Error::other(format!(
                "invalid camera pairing file {}",
                path.display()
            )))
        }
        Err(e) => Err(e),
    }
}

pub(super) fn pairing() -> io::Result<String> {
    prepare(&directory()?)
}

fn unpack(dir: &Path) -> io::Result<()> {
    prepare(dir)?;
    for (name, data) in ASSETS {
        let tmp = dir.join(format!(".{}.tmp", random_password()));
        write_private(&tmp, data.as_bytes())?;
        if let Err(e) = fs::rename(&tmp, dir.join(name)) {
            let _ = fs::remove_file(tmp);
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn browser(name: &str) -> Option<Command> {
    let app = match name {
        "brave" => "Brave Browser",
        "edge" => "Microsoft Edge",
        _ => "Google Chrome",
    };
    let home = env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"));
    [Some(PathBuf::from("/Applications")), home]
        .into_iter()
        .flatten()
        .map(|p| p.join(format!("{app}.app")))
        .find(|p| p.is_dir())
        .map(|p| {
            let mut cmd = Command::new("open");
            cmd.arg("-a").arg(p);
            cmd
        })
}

#[cfg(windows)]
fn browser(name: &str) -> Option<Command> {
    let exe = match name {
        "brave" => r"BraveSoftware\Brave-Browser\Application\brave.exe",
        "edge" => r"Microsoft\Edge\Application\msedge.exe",
        _ => r"Google\Chrome\Application\chrome.exe",
    };
    ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|p| PathBuf::from(p).join(exe))
        .find(|p| p.is_file())
        .map(Command::new)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn browser(name: &str) -> Option<Command> {
    let names: &[&str] = match name {
        "brave" => &[
            "brave-browser",
            "brave",
            "brave-browser-stable",
            "brave-bin",
        ],
        "edge" => &["microsoft-edge", "microsoft-edge-stable"],
        _ => &[
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "chromium-browser",
        ],
    };
    let path = env::var_os("PATH")?;
    names.iter().find_map(|n| {
        env::split_paths(&path)
            .map(|p| p.join(n))
            .find(|p| p.is_file())
            .map(Command::new)
    })
}

pub fn install(choice: &str) -> io::Result<()> {
    let browsers = ["chrome", "brave", "edge"];
    if !matches!(choice, "true" | "files") && !browsers.contains(&choice) {
        return Err(Error::other("choose chrome, brave, edge or files"));
    }
    let dir = directory()?;
    unpack(&dir)?;
    println!("Voxl Camera folder\n{}", dir.display());
    let selected = browsers
        .into_iter()
        .filter(|n| choice == "true" || choice == *n)
        .find_map(|name| browser(name).map(|cmd| (name, cmd)));
    let scheme = selected.as_ref().map(|s| s.0).unwrap_or(match choice {
        "edge" | "brave" => choice,
        _ => "chrome",
    });
    let url = format!("{scheme}://extensions/");
    println!("Open {url} and turn on Developer mode. Choose Load unpacked and select the folder above.\nIf already installed, click Reload. Refresh Google Meet.\nStart Voxl as this user with --camera-extension --microphone-extension.");
    if choice != "files" {
        if let Some((_, mut cmd)) = selected {
            if let Err(e) = cmd.arg(url).spawn() {
                eprintln!("Open the extensions page manually ({e}).");
            }
        }
        let manager = if cfg!(windows) {
            "explorer.exe"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        if let Err(e) = Command::new(manager).arg(&dir).spawn() {
            eprintln!("Open the folder manually ({e}).");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reinstall_refreshes_scripts_and_preserves_pairing() {
        let dir = env::temp_dir().join(random_password());
        unpack(&dir).unwrap();
        let key = prepare(&dir).unwrap();
        fs::write(dir.join("camera.js"), "old").unwrap();
        unpack(&dir).unwrap();
        assert_eq!(key, prepare(&dir).unwrap());
        for (file, data) in ASSETS {
            assert_eq!(fs::read_to_string(dir.join(file)).unwrap(), *data);
        }
        fs::write(dir.join("pairing.json"), "broken").unwrap();
        assert!(prepare(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
