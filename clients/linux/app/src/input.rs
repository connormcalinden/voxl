//! Mouse, scrolling and keyboard for one machine. Mirrors the input side of StreamView.swift.

mod keyboard;
mod pointer;

use crate::session::{Session, SessionChange};
use gtk::{gdk, glib, prelude::*};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use voxl_client_core::input::HeldInput;

#[derive(Default)]
pub struct Input {
    session: OnceCell<Weak<Session>>,
    disabled: Cell<bool>,
    keyboard_released: Cell<bool>,
    held: RefCell<HeldInput>,
    pointer: pointer::Pointer,
    keyboard: keyboard::Keyboard,
    inhibited: glib::WeakRef<gdk::Toplevel>,
}

impl Input {
    pub fn attach(&self, session: &Rc<Session>) {
        let weak = Rc::downgrade(session);
        let _ = self.session.set(weak.clone());
        let widget = session.view.widget();
        pointer::Pointer::attach(session);
        self.keyboard.attach(session);
        let focus = weak.clone();
        widget.connect_has_focus_notify(move |_| {
            if let Some(s) = focus.upgrade() {
                s.input.update(&s);
            }
        });
        let map = weak.clone();
        widget.connect_map(move |_| {
            if let Some(s) = map.upgrade() {
                s.input.update(&s);
            }
        });
        let unmap = weak.clone();
        widget.connect_unmap(move |_| {
            if let Some(s) = unmap.upgrade() {
                s.clipboard.update_focus(&s);
                s.input.release_all();
            }
        });
        session.changed.connect(move |change| {
            if *change == SessionChange::Status
                && let Some(s) = weak.upgrade()
            {
                s.input.update(&s);
            }
        });
    }

    /// The overview disables all machines, including those in separate windows.
    pub fn set_enabled(&self, enabled: bool) {
        self.disabled.set(!enabled);
        if let Some(s) = self.session.get().and_then(Weak::upgrade) {
            self.update(&s);
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.disabled.get()
    }

    /// For win.keyboard (Ctrl+Alt+Escape). The mouse still works while released.
    pub fn toggle_keyboard(&self) {
        self.keyboard_released.set(!self.keyboard_released.get());
        if let Some(s) = self.session.get().and_then(Weak::upgrade) {
            if self.keyboard_enabled() && self.accepts(&s) {
                s.view.widget().grab_focus();
            }
            self.update(&s);
        }
    }

    pub fn keyboard_enabled(&self) -> bool {
        !self.keyboard_released.get()
    }

    fn accepts(&self, s: &Session) -> bool {
        self.is_enabled() && s.is_visible() && s.takes_input() && s.view.widget().is_mapped()
    }

    fn has_keyboard(&self, s: &Session) -> bool {
        self.accepts(s) && s.view.widget().has_focus() && self.keyboard_enabled()
    }

    fn update(&self, s: &Session) {
        s.view.set_interactive(self.accepts(s));
        s.clipboard.update_focus(s);
        let widget = s.view.widget();
        if !self.has_keyboard(s) {
            self.release_all();
            return;
        }
        // GDK uses zwp_keyboard_shortcuts_inhibit_manager_v1 on Wayland. Remember
        // the request even while the compositor is deciding whether to allow it.
        if self.inhibited.upgrade().is_none()
            && let Some(top) = widget
                .native()
                .and_then(|n| n.surface())
                .and_then(|surface| surface.dynamic_cast::<gdk::Toplevel>().ok())
        {
            self.inhibited.set(Some(&top));
            top.inhibit_system_shortcuts(None::<&gdk::Event>);
        }
    }

    pub fn release_all(&self) {
        self.pointer.clear();
        self.keyboard.reset();
        if let Some(command) = self.held.borrow_mut().release_all()
            && let Some(s) = self.session.get().and_then(Weak::upgrade)
        {
            s.send(command);
        }
        if let Some(top) = self.inhibited.upgrade() {
            self.inhibited.set(None);
            top.restore_system_shortcuts();
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.release_all();
    }
}
