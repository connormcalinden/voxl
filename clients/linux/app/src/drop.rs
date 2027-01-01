//! Files dropped on a machine's picture. Mirrors Files/DropHost.swift.

use crate::session::Session;
use gtk::{gdk, glib, prelude::*};
use std::rc::Rc;
use voxl_client_core::files::RemotePath;
use voxl_client_core::fit::DesktopFit;
use voxl_client_core::protocol::FileAccess;

fn accepts(access: Option<&FileAccess>, takes_input: bool, copy: bool, local_drag: bool) -> bool {
    // A drag from our own Files panel is already on the machine.
    takes_input && access.is_some_and(|a| a.upload) && copy && !local_drag
}

fn access(session: &Session, drop: &gdk::Drop) -> Option<FileAccess> {
    let access = session.file_access();
    if accepts(
        access.as_ref(),
        session.is_visible() && session.takes_input(),
        drop.actions().contains(gdk::DragAction::COPY),
        drop.drag().is_some(),
    ) {
        access
    } else {
        None
    }
}

/// Unlike a mouse drag, never clamp a drop in the black border onto the desktop.
fn point(desktop: (u32, u32), size: (i32, i32), x: f64, y: f64) -> Option<(i32, i32)> {
    let fit = DesktopFit::new(desktop.0, desktop.1, size.0.into(), size.1.into())?;
    ((fit.x..fit.x + fit.width).contains(&x) && (fit.y..fit.y + fit.height).contains(&y))
        .then(|| fit.desktop_point(x, y))
}

fn destination(session: &Session, access: &FileAccess, x: f64, y: f64) -> Option<(i32, i32)> {
    if !access.drops_into_apps {
        return None;
    }
    let widget = session.view.widget();
    point(session.desktop(), (widget.width(), widget.height()), x, y)
}

/// Wrap the picture so moving it between windows also moves the drop target.
pub fn host(session: &Rc<Session>) -> gtk::Widget {
    let host = gtk::Overlay::builder()
        .child(session.view.widget())
        .hexpand(true)
        .vexpand(true)
        .build();
    let border = gtk::DrawingArea::builder()
        .can_target(false)
        .visible(false)
        .build();
    border.set_draw_func(|_, cr, w, h| {
        cr.set_source_rgb(0.88, 0.88, 0.88);
        cr.set_line_width(2.);
        cr.rectangle(1., 1., f64::from(w) - 2., f64::from(h) - 2.);
        let _ = cr.stroke();
    });
    host.add_overlay(&border);

    // GDK deserializes both text/uri-list and the file-transfer portal into FileList.
    // Don't request the files until the user actually lets go.
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    target.connect_accept(glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        false,
        move |_, drop| {
            drop.formats().contains_type(gdk::FileList::static_type())
                && access(&session, drop).is_some()
        }
    ));
    let motion = glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        gdk::DragAction::empty(),
        move |target: &gtk::DropTarget, x, y| {
            let Some(access) = target.current_drop().and_then(|d| access(&session, &d)) else {
                session.transfers.set_hint(None);
                return gdk::DragAction::empty();
            };
            let hint = if destination(&session, &access, x, y).is_some() {
                "Drop into the app under the pointer".to_owned()
            } else {
                format!("Drop to save in “{}”", RemotePath::title(&access.folder))
            };
            session.transfers.set_hint(Some(hint));
            gdk::DragAction::COPY
        }
    );
    target.connect_enter(motion.clone());
    target.connect_motion(motion);
    target.connect_leave(glib::clone!(
        #[weak]
        session,
        move |_| session.transfers.set_hint(None)
    ));
    target.connect_drop(glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        false,
        move |target, value, x, y| {
            session.transfers.set_hint(None);
            let Some(access) = target.current_drop().and_then(|d| access(&session, &d)) else {
                return false;
            };
            let Ok(files) = value.get::<gdk::FileList>() else {
                return false;
            };
            let paths: Vec<_> = files
                .files()
                .into_iter()
                .filter_map(|file| file.path())
                .collect();
            if paths.is_empty() {
                return false;
            }
            session
                .transfers
                .upload(paths, destination(&session, &access, x, y));
            true
        }
    ));
    host.add_controller(target);

    host.connect_unmap(glib::clone!(
        #[weak]
        session,
        move |_| session.transfers.set_hint(None)
    ));
    let status = session.changed.connect(glib::clone!(
        #[weak]
        session,
        move |_| {
            if !session.is_visible()
                || !session.takes_input()
                || !session.file_access().is_some_and(|a| a.upload)
            {
                session.transfers.set_hint(None);
            }
        }
    ));
    let changed = session.transfers.changed.connect(glib::clone!(
        #[weak]
        session,
        #[weak]
        border,
        move |_| {
            border.set_visible(session.transfers.hint().is_some());
        }
    ));
    host.connect_destroy(glib::clone!(
        #[weak]
        session,
        move |_| {
            session.changed.disconnect(status);
            session.transfers.changed.disconnect(changed);
        }
    ));
    host.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_margins_are_not_part_of_the_desktop() {
        let pixel = |x, y| point((1000, 500), (500, 500), x, y);
        assert_eq!(pixel(250., 60.), None);
        assert_eq!(pixel(250., 250.), Some((500, 250)));
        assert_eq!(pixel(499.9, 374.9), Some((999, 499)));
        assert_eq!(pixel(250., 375.), None);
        assert_eq!(point((0, 0), (500, 500), 0., 0.), None);
    }

    #[test]
    fn only_external_copies_to_a_live_writable_machine() {
        let writable = FileAccess {
            upload: true,
            ..Default::default()
        };
        let read_only = FileAccess {
            download: true,
            ..Default::default()
        };
        assert!(accepts(Some(&writable), true, true, false));
        assert!(!accepts(Some(&read_only), true, true, false));
        assert!(!accepts(None, true, true, false));
        assert!(!accepts(Some(&writable), false, true, false));
        assert!(!accepts(Some(&writable), true, false, false));
        assert!(!accepts(Some(&writable), true, true, true));
    }
}
