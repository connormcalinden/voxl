//! Files dropped on a machine's picture. Mirrors Files/DropHost.swift.

mod portal;

use crate::session::Session;
use gtk::{gdk, glib, prelude::*};
use std::rc::Rc;
use voxl_client_core::files::RemotePath;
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

/// Use the picture's own physical-pixel fit, including fractional scaling.
fn destination(session: &Session, access: &FileAccess, x: f64, y: f64) -> Option<(i32, i32)> {
    if !access.drops_into_apps || !session.view.widget().contains(x, y) {
        return None;
    }
    session.view.desktop_point(x, y)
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

    let formats = gdk::ContentFormats::for_type(gdk::FileList::static_type())
        .union_deserialize_mime_types()
        .union(&gdk::ContentFormats::new(portal::TYPES));
    let target = gtk::DropTargetAsync::new(Some(formats.clone()), gdk::DragAction::COPY);
    target.connect_accept(glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        false,
        move |_, drop| formats.match_(&drop.formats()) && access(&session, drop).is_some()
    ));
    let motion = glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        gdk::DragAction::empty(),
        move |_: &gtk::DropTargetAsync, drop: &gdk::Drop, x, y| {
            let Some(access) = access(&session, drop) else {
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
    target.connect_drag_enter(motion.clone());
    target.connect_drag_motion(motion);
    target.connect_drag_leave(glib::clone!(
        #[weak]
        session,
        move |_, _| session.transfers.set_hint(None)
    ));
    target.connect_drop(glib::clone!(
        #[weak]
        session,
        #[upgrade_or]
        false,
        move |_, drop, x, y| {
            session.transfers.set_hint(None);
            // GTK has already accepted this drag. If access changed during
            // hover, finish the drop as failed so the source can release it.
            let Some((access, upload)) = access(&session, drop).and_then(|access| {
                let at = destination(&session, &access, x, y);
                Some((access, session.transfers.prepare_drop(at)?))
            }) else {
                drop.finish(gdk::DragAction::empty());
                return true;
            };
            let drop = drop.clone();
            let session = Rc::downgrade(&session);
            glib::spawn_future_local(async move {
                let paths =
                    glib::future_with_timeout(std::time::Duration::from_secs(15), paths(&drop))
                        .await
                        .ok()
                        .flatten();
                let allowed = session.upgrade().and_then(|s| s.file_access()) == Some(access);
                drop.finish(if allowed && paths.is_some_and(upload) {
                    gdk::DragAction::COPY
                } else {
                    gdk::DragAction::empty()
                });
            });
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

/// Don't request the data until the user lets go. Prefer GDK for both URI
/// lists and portal transfers whenever it has a decoder for the offer.
async fn paths(drop: &gdk::Drop) -> Option<Vec<std::path::PathBuf>> {
    let kind = gdk::FileList::static_type();
    let files = if drop.formats().union_deserialize_types().contains_type(kind) {
        let value = drop
            .read_value_future(kind, glib::Priority::DEFAULT)
            .await
            .ok()?;
        value.get::<gdk::FileList>().ok()?
    } else {
        portal::files(drop).await?
    };
    let paths: Vec<_> = files
        .files()
        .into_iter()
        .filter_map(|file| file.path())
        .collect();
    (!paths.is_empty()).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "run only under ./test-desktop.sh"]
    fn black_margins_are_not_part_of_the_desktop() {
        use voxl_client_core::library::Machine;
        assert!(std::env::var_os("VOXL_TEST_ROOT").is_some());
        gtk::test_synced(|| {
            let session = Session::new(Machine {
                id: uuid::Uuid::new_v4(),
                name: "Test".into(),
                url: "http://127.0.0.1:1".parse().expect("address"),
                certificate: None,
                os: None,
            });
            let access = FileAccess {
                drops_into_apps: true,
                ..Default::default()
            };
            session.view.set_desktop(1000, 500);
            let window = gtk::Window::builder()
                .decorated(false)
                .child(session.view.widget())
                .default_width(500)
                .default_height(500)
                .build();
            window.present();
            glib::MainContext::default()
                .block_on(glib::future_with_timeout(
                    std::time::Duration::from_secs(5),
                    async {
                        while session.view.widget().width() == 0 {
                            glib::timeout_future(std::time::Duration::from_millis(5)).await;
                        }
                    },
                ))
                .expect("picture allocated");
            let pixel = |x, y| destination(&session, &access, x, y);
            assert_eq!(pixel(250., 60.), None);
            assert_eq!(pixel(250., 250.), Some((500, 250)));
            assert_eq!(pixel(499.9, 374.9), Some((999, 499)));
            assert_eq!(pixel(250., 375.), None);
            window.destroy();
        });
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
