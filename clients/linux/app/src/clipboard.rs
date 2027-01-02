//! Text and PNG images between this desktop and the machine in front. Mirrors the clipboard
//! side of StreamView.swift; the policy is core's `clipboard`.

mod selection;

use crate::session::Session;
use gtk::{glib, prelude::*};
use selection::Selection;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};
use voxl_client_core::clipboard::{ClipboardItem as Item, RemoteClipboardGate};
use voxl_client_core::keys::*;
use voxl_client_core::protocol::{Command, RichText};

#[derive(Default)]
pub struct ClipboardBridge {
    session: OnceCell<Weak<Session>>,
    selection: OnceCell<Selection>,
    gate: RefCell<RemoteClipboardGate>,
    /// The copy that came last was written, at this count: its formatting may still come.
    applied: Cell<Option<u64>>,
    pastes: Pastes,
}

impl ClipboardBridge {
    pub fn attach(&self, session: &Rc<Session>) {
        let widget = session.view.widget();
        let _ = self.session.set(Rc::downgrade(session));
        let _ = self.selection.set(Selection::new(widget.clipboard()));
    }

    /// Called by Input on focus, visibility, keyboard and overview changes.
    pub fn update_focus(&self, s: &Session) -> bool {
        let Some(selection) = self.selection.get() else {
            return false;
        };
        let widget = s.view.widget();
        let enabled = s.input.is_enabled()
            && s.input.keyboard_enabled()
            && widget.is_mapped()
            && widget.is_sensitive();
        let ready = enabled && s.is_visible() && s.takes_input();
        let focused = ready && widget.has_focus();
        if !focused {
            self.applied.set(None);
            self.pastes.cancel();
        }
        // Switching apps leaves the view as the focus of its window. Covering it
        // can also pause video, which shouldn't cancel an in-flight remote copy.
        // Wayland stops reporting selection changes when our client loses
        // keyboard focus. Its last change count cannot protect another app's copy.
        let grace = !widget.display().is::<gdk_wayland::WaylandDisplay>()
            && enabled
            && !focused
            && widget.is_focus()
            && widget
                .root()
                .and_downcast::<gtk::Window>()
                .is_some_and(|window| (ready || window.is_suspended()) && left_app_from(&window));
        self.gate
            .borrow_mut()
            .set_focused(focused, grace, selection.count(), Instant::now());
        focused
    }

    pub fn receive_text(&self, text: String) {
        self.receive(Item::Text(text));
    }

    pub fn receive_image(&self, png: bytes::Bytes) {
        self.receive(Item::Png(png));
    }

    /// The plain text of it came just before.
    pub fn receive_rich(&self, rich: RichText) {
        if let Some(session) = self.session.get().and_then(Weak::upgrade)
            && self.update_focus(&session)
            && let Some(selection) = self.selection.get()
            && self.applied.take() == Some(selection.count())
        {
            selection.write_rich(rich, &mut self.gate.borrow_mut());
        }
    }

    fn receive(&self, item: Item) {
        let Some(session) = self.session.get().and_then(Weak::upgrade) else {
            return;
        };
        let Some(selection) = self.selection.get() else {
            return;
        };
        self.applied.set(None);
        let focused = self.update_focus(&session);
        let mut gate = self.gate.borrow_mut();
        if gate.should_apply(&item, focused, false, selection.count(), Instant::now())
            && selection.write(&item, &mut gate)
            && focused
        {
            self.applied.set(Some(selection.count()));
        }
    }

    /// Only an explicit paste into the focused machine may read this computer's clipboard.
    pub fn paste(&self, shift: bool) {
        let Some(weak) = self.session.get().cloned() else {
            return;
        };
        let Some(session) = weak.upgrade() else {
            return;
        };
        let Some(selection) = self.selection.get() else {
            return;
        };
        if !self.update_focus(&session) {
            return;
        }
        let Some(connection) = session.connection() else {
            return;
        };
        let count = selection.count();
        self.pastes.push(selection.read(), move |item| {
            let Some(s) = weak.upgrade() else { return };
            if !s.clipboard.update_focus(&s)
                || s.clipboard
                    .selection
                    .get()
                    .is_none_or(|current| current.count() != count)
            {
                return;
            }
            let Some(item) = item.filter(Item::is_valid) else {
                // Never press paste with stale contents on the machine.
                s.view.widget().error_bell();
                return;
            };
            s.clipboard.gate.borrow_mut().note_sent(&item, count);
            match item {
                Item::Text(text) => connection.send(Command::Clipboard(text)),
                Item::Png(png) => connection.send_clipboard_image(png),
            }
            let held = s.input.held_modifiers();
            paste_keys(&held, s.os().as_deref(), shift, |key| connection.send(key));
        });
    }

    pub fn reset(&self) {
        self.pastes.cancel();
        self.applied.set(None);
        self.gate.borrow_mut().reset();
    }
}

fn left_app_from(window: &gtk::Window) -> bool {
    // GTK remembers the last active application window even while we're away.
    // A quick switch to a different machine and then away must close this one's grace.
    if let Some(last) = window.application().and_then(|app| app.active_window())
        && last != *window
    {
        return false;
    }
    !gtk::Window::list_toplevels().iter().any(|w| {
        w.downcast_ref::<gtk::Window>()
            .is_some_and(|w| w.is_active())
    })
}

// Start each read immediately, but wait for the previous paste before sending.
// Losing focus drops the whole chain, including reads that haven't finished yet.
#[derive(Default)]
struct Pastes(RefCell<Option<Pending>>);

struct Pending(glib::JoinHandle<()>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Pastes {
    fn push(
        &self,
        read: impl Future<Output = Option<Item>> + 'static,
        send: impl FnOnce(Option<Item>) + 'static,
    ) {
        let previous = self.0.take();
        let task = glib::spawn_future_local(async move {
            let item = glib::future_with_timeout(Duration::from_secs(10), read)
                .await
                .ok()
                .flatten();
            if let Some(mut previous) = previous {
                let _ = (&mut previous.0).await;
            }
            send(item);
        });
        self.0.replace(Some(Pending(task)));
    }

    fn cancel(&self) {
        self.0.take();
    }
}

/// Modifiers may have changed while GDK fetched the selection. Temporarily release
/// conflicting ones and undo only our own changes, keeping left and right distinct.
fn paste_keys(held: &[u32], os: Option<&str>, shift: bool, mut send: impl FnMut(Command)) {
    let modifier = paste_modifier(os);
    let mut wanted = vec![modifier];
    if shift {
        wanted.push(SHIFT_L);
    }
    let mut changes = Vec::new();
    for &sym in held {
        if !wanted.iter().any(|&left| sym == left || sym == left + 1) {
            changes.push((sym, false));
        }
    }
    for sym in wanted {
        if !held.contains(&sym) && !held.contains(&(sym + 1)) {
            changes.push((sym, true));
        }
    }
    for &(keysym, down) in &changes {
        send(Command::Key { keysym, down });
    }
    let keysym = character(if shift { 'V' } else { 'v' });
    send(Command::Key { keysym, down: true });
    send(Command::Key {
        keysym,
        down: false,
    });
    for (keysym, down) in changes.into_iter().rev() {
        send(Command::Key {
            keysym,
            down: !down,
        });
    }
}

#[cfg(test)]
mod tests;
