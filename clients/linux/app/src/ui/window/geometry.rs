//! Give the compositor an initial size. After that the user or a tile owns it.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Deserialize, Serialize)]
struct Size {
    width: i32,
    height: i32,
    maximized: bool,
}

fn initial((w, h): (u32, u32)) -> (i32, i32) {
    let aspect = if w == 0 || h == 0 {
        1.6
    } else {
        f64::from(w) / f64::from(h)
    };
    let width = (800.0 * aspect).round().clamp(640.0, 1200.0);
    (
        width as i32,
        (width / aspect).round().clamp(350.0, 800.0) as i32 + 50,
    )
}

pub(super) fn restore(win: &adw::ApplicationWindow, own: Option<&Rc<Session>>) -> bool {
    if let Some(session) = own {
        let (w, h) = initial(session.desktop());
        win.set_default_size(w, h);
        return false;
    }
    let saved = fs::read(settings::directory().join("window.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<Size>(&data).ok())
        .filter(|s| (640..=32768).contains(&s.width) && (400..=32768).contains(&s.height));
    if let Some(size) = saved {
        win.set_default_size(size.width, size.height);
        if size.maximized {
            win.maximize();
        }
        false
    } else {
        let (w, h) = initial((16, 10));
        win.set_default_size(w, h);
        true
    }
}

/// Only the first hello can refine the initial guess, and only if neither
/// the user nor the compositor chose a different size in the meantime.
pub(super) fn fit(win: &adw::ApplicationWindow, desktop: (u32, u32)) {
    if win.default_size() != initial((16, 10))
        || win.is_fullscreen()
        || win.is_maximized()
        || toplevel(win).is_some_and(|s| s.state().contains(gdk::ToplevelState::TILED))
    {
        return;
    }
    let (w, h) = initial(desktop);
    win.set_default_size(w, h);
}

pub(super) fn save(win: &adw::ApplicationWindow) {
    let (width, height) = win.default_size();
    let size = Size {
        width,
        height,
        maximized: win.is_maximized(),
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
    use super::initial;

    #[test]
    fn fits_the_desktop_and_leaves_room_for_the_header() {
        assert_eq!(initial((1920, 1080)), (1200, 725));
        assert_eq!(initial((1024, 1024)), (800, 850));
        assert_eq!(initial((0, 12)), initial((16, 10)));
        assert_eq!(initial((1, u32::MAX)), (640, 850));
    }
}
