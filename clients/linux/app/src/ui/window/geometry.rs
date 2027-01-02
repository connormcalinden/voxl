//! Request a new size only when the desktop or monitor changes. The compositor
//! owns interactive resizing, tiling, placement and full screen.
use super::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

const DEFAULT: (i32, i32) = (1200, 748);
const MARGIN: i32 = 8;

#[derive(Deserialize, Serialize)]
struct Size {
    width: i32,
    height: i32,
    maximized: bool,
    #[serde(default)]
    fitted: Option<Fit>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct Fit {
    desktop: (u32, u32),
    screen: (i32, i32),
    width: i32,
    chosen: i32,
}

impl Fit {
    fn preferred_width(self, current: i32, screen: (i32, i32)) -> i32 {
        // KWin can override a size request while changing the output scale.
        // Only treat a new width on the same display geometry as a user resize.
        if self.width == current || self.screen != screen {
            self.chosen
        } else {
            current
        }
    }
}

pub(super) struct MonitorWatch(gdk::Monitor, Option<glib::SignalHandlerId>);

impl MonitorWatch {
    pub(super) fn new(monitor: gdk::Monitor, update: impl Fn() + 'static) -> Self {
        let handler = monitor.connect_geometry_notify(move |_| update());
        Self(monitor, Some(handler))
    }
}

impl Drop for MonitorWatch {
    fn drop(&mut self) {
        if let Some(handler) = self.1.take() {
            self.0.disconnect(handler);
        }
    }
}

pub(super) fn style(win: &adw::ApplicationWindow) {
    let css = gtk::CssProvider::new();
    css.load_from_string(&format!(
        ".voxl-frame {{ background: black; padding: 0 {MARGIN}px {MARGIN}px; }}
         .voxl-frame > .voxl-content {{ border-radius: 11px; }}"
    ));
    gtk::style_context_add_provider_for_display(
        &WidgetExt::display(win),
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    win.connect_destroy(move |win| {
        gtk::style_context_remove_provider_for_display(&WidgetExt::display(win), &css);
    });
}

fn read(path: &Path) -> Option<Size> {
    // This tiny file is read before the first window can be shown. A pipe
    // or an unexpectedly large file must not hold up startup.
    const LIMIT: u64 = 4096;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > LIMIT {
        return None;
    }
    serde_json::from_reader::<_, Size>(std::io::BufReader::new(file.take(LIMIT)))
        .ok()
        .filter(|s| (640..=32768).contains(&s.width) && (400..=32768).contains(&s.height))
}

pub(super) fn restore(win: &adw::ApplicationWindow, own: bool) -> Option<Fit> {
    let saved = if own {
        None
    } else {
        read(&settings::directory().join("window.json"))
    };
    if let Some(size) = saved {
        win.set_default_size(size.width, size.height);
        if size.maximized {
            win.maximize();
        }
        size.fitted
            .filter(|fit| (640..=32768).contains(&fit.chosen))
    } else {
        win.set_default_size(DEFAULT.0, DEFAULT.1);
        None
    }
}

fn size(chosen: i32, (w, h): (u32, u32), screen: (i32, i32), header: i32) -> (i32, i32) {
    let aspect = f64::from(w) / f64::from(h);
    let width = chosen.min(screen.0).max(640);
    let rest = header + MARGIN;
    let available = (screen.1.max(400) - rest).max(1);
    let height = (f64::from(width - 2 * MARGIN) / aspect).round();
    if height > f64::from(available) {
        let narrower = (f64::from(available) * aspect).round() as i32 + 2 * MARGIN;
        (narrower.max(640), screen.1.max(400))
    } else {
        (width, (height as i32 + rest).max(400))
    }
}

impl Window {
    pub(super) fn fit(&self, model: &AppModel) {
        let win = &self.win;
        if !win.is_mapped()
            || win.is_fullscreen()
            || win.is_maximized()
            || model.is_showing_all()
            || model.is_showing_files()
            || toplevel(win).is_some_and(|s| {
                s.state().intersects(
                    gdk::ToplevelState::TILED
                        | gdk::ToplevelState::MINIMIZED
                        | gdk::ToplevelState::SUSPENDED,
                )
            })
        {
            return;
        }
        let Some(session) = self.session(model).filter(|s| s.is_live()) else {
            return;
        };
        // A resize made by another client brings a new desktop to everyone.
        // Fitting this window to that size would send a resize straight back.
        if session.display.follows_window() {
            return;
        }
        let desktop = session.desktop();
        let Some(monitor) = win
            .surface()
            .and_then(|s| s.display().monitor_at_surface(&s))
        else {
            return;
        };
        let area = monitor.geometry();
        let screen = (area.width(), area.height());
        let previous = self.fitted.get();
        if desktop.0 == 0
            || desktop.1 == 0
            || self.header.height() <= 0
            || previous.is_some_and(|fit| fit.desktop == desktop && fit.screen == screen)
        {
            return;
        }
        // A tall machine can force a narrower window. Keep the user's width
        // unless they resized it themselves since the last fit.
        let current = win.default_size().0;
        let chosen = previous.map_or(current, |fit| fit.preferred_width(current, screen));
        let (width, height) = size(chosen, desktop, screen, self.header.height());
        self.fitted.set(Some(Fit {
            desktop,
            screen,
            width,
            chosen,
        }));
        win.set_default_size(width, height);
    }
}

static PENDING: Mutex<Option<Size>> = Mutex::new(None);

pub(super) fn save(window: &Window) {
    let win = &window.win;
    let (width, height) = win.default_size();
    let size = Size {
        width,
        height,
        maximized: win.is_maximized(),
        fitted: window.fitted.get(),
    };
    if PENDING.lock().replace(size).is_none() {
        gio::spawn_blocking(flush);
    }
}

// A close to tray needn't wait for the disk. At shutdown wait for the
// current write and commit the latest size even if its worker hasn't run.
pub(super) fn flush() {
    static DISK: Mutex<()> = Mutex::new(());
    let _disk = DISK.lock();
    let Some(size) = PENDING.lock().take() else {
        return;
    };
    let dir = settings::directory();
    let write = || -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(&dir)?;
        glib::file_set_contents_full(
            dir.join("window.json"),
            &serde_json::to_vec(&size)?,
            glib::FileSetContentsFlags::CONSISTENT,
            0o600,
        )?;
        Ok(())
    };
    if let Err(error) = write() {
        log::warn!("Couldn’t save the window size: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unbounded_or_special_geometry_files() -> std::io::Result<()> {
        let directory = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&directory)?;
        let file = directory.join("window.json");
        let valid = r#"{"width":900,"height":600,"maximized":false}"#;
        fs::write(&file, valid)?;
        assert_eq!(read(&file).unwrap().width, 900);
        fs::write(&file, format!("{valid:5000}"))?;
        assert!(read(&file).is_none());
        fs::remove_file(&file)?;
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&file)
                .status()?
                .success()
        );
        assert!(read(&file).is_none());
        fs::remove_file(&file)?;
        fs::remove_dir(directory)
    }

    #[test]
    fn scale_changes_do_not_turn_a_constrained_width_into_a_user_resize() {
        let fit = Fit {
            desktop: (480, 640),
            screen: (1067, 667),
            width: 640,
            chosen: 1200,
        };
        assert_eq!(fit.preferred_width(726, (1600, 1000)), 1200);
        assert_eq!(fit.preferred_width(640, fit.screen), 1200);
        assert_eq!(fit.preferred_width(750, fit.screen), 750);
    }

    #[test]
    fn fit_accounts_for_both_margins_and_the_actual_title_row() {
        let screen = (1600, 1000);
        assert_eq!(size(1200, (1920, 1080), screen, 46), (1200, 720));
        assert_eq!(size(1200, (480, 640), screen, 46), (726, 1000));
        assert_eq!(size(960, (1024, 1024), screen, 56), (952, 1000));
        assert_eq!(size(1200, (1, u32::MAX), screen, 46), (640, 1000));
        assert_eq!(size(1200, (u32::MAX, 1), (800, 600), 46), (800, 400));
    }
}
