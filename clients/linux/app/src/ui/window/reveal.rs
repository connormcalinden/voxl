//! Observe the pointer before the stream gets it. Never claim a click or a drag.
use super::*;
use std::{cell::Cell, time::Duration};
use voxl_client_core::bar::BarReveal;

pub(super) struct Bar {
    toolbar: adw::ToolbarView,
    menu: gtk::MenuButton,
    switcher: Option<gtk::MenuButton>,
    reveal: Cell<BarReveal>,
    depth: Cell<Option<f64>>,
    down: Cell<bool>,
    watching: Cell<bool>,
}

impl Bar {
    pub fn attach(
        win: &adw::ApplicationWindow,
        toolbar: &adw::ToolbarView,
        menu: &gtk::MenuButton,
        switcher: Option<&gtk::Widget>,
    ) -> Rc<Self> {
        let bar = Rc::new(Self {
            toolbar: toolbar.clone(),
            menu: menu.clone(),
            switcher: switcher.cloned().and_downcast(),
            reveal: Cell::default(),
            depth: Cell::default(),
            down: Cell::default(),
            watching: Cell::default(),
        });

        bar.restore_focus(win);
        let weak = Rc::downgrade(&bar);
        win.connect_fullscreened_notify(move |win| {
            if let Some(bar) = weak.upgrade() {
                let on = win.is_fullscreen();
                bar.reset();
                bar.toolbar.set_extend_content_to_top_edge(on);
                bar.toolbar.set_reveal_top_bars(!on);
                bar.toolbar.set_top_bar_style(if on {
                    adw::ToolbarStyle::Raised
                } else {
                    adw::ToolbarStyle::Flat
                });
            }
        });
        let weak = Rc::downgrade(&bar);
        win.connect_unmap(move |_| {
            if let Some(bar) = weak.upgrade() {
                bar.reset();
                bar.toolbar
                    .set_reveal_top_bars(!bar.toolbar.is_extend_content_to_top_edge());
            }
        });

        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&bar);
        let moved = move |motion: &gtk::EventControllerMotion, _: f64, y: f64| {
            if let Some(bar) = weak.upgrade() {
                let buttons = gdk::ModifierType::BUTTON1_MASK
                    | gdk::ModifierType::BUTTON2_MASK
                    | gdk::ModifierType::BUTTON3_MASK
                    | gdk::ModifierType::BUTTON4_MASK
                    | gdk::ModifierType::BUTTON5_MASK;
                bar.down
                    .set(motion.current_event_state().intersects(buttons));
                bar.depth.set(Some(y));
                bar.watch();
            }
        };
        motion.connect_enter(moved.clone());
        motion.connect_motion(moved);
        let weak = Rc::downgrade(&bar);
        motion.connect_leave(move |_| {
            if let Some(bar) = weak.upgrade() {
                bar.depth.set(None);
                bar.watch();
            }
        });
        win.add_controller(motion);

        let clicks = gtk::EventControllerLegacy::new();
        clicks.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&bar);
        clicks.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                gdk::EventType::ButtonPress | gdk::EventType::ButtonRelease
            ) && let Some(bar) = weak.upgrade()
            {
                bar.down
                    .set(event.event_type() == gdk::EventType::ButtonPress);
                bar.watch();
            }
            glib::Propagation::Proceed
        });
        win.add_controller(clicks);
        bar
    }

    // GTK normally returns focus to the menu button. In this window that
    // would leave typing disconnected from the desktop or the selected tile.
    fn restore_focus(self: &Rc<Self>, win: &adw::ApplicationWindow) {
        let previous = Rc::new(glib::WeakRef::<gtk::Widget>::new());
        let remembered = previous.clone();
        let toolbar = self.toolbar.downgrade();
        win.connect_focus_widget_notify(move |win| {
            if let Some(focus) = GtkWindowExt::focus(win)
                && let Some(content) = toolbar.upgrade().and_then(|bar| bar.content())
                && focus.is_ancestor(&content)
            {
                remembered.set(Some(&focus));
            }
        });
        let weak = Rc::downgrade(self);
        // Wait for GTK's own focus restoration and any action that opens
        // another menu, changes the tab or presents a dialog.
        let restore = move || {
            let weak = weak.clone();
            let previous = previous.clone();
            glib::idle_add_local_once(move || {
                let Some(bar) = weak.upgrade() else { return };
                let Some(win) = bar.toolbar.root().and_downcast::<adw::ApplicationWindow>() else {
                    return;
                };
                if !bar.has_menu()
                    && win.visible_dialog().is_none()
                    && let Some(target) = previous.upgrade()
                    && target.is_visible()
                    && target.root() == win.root()
                {
                    target.grab_focus();
                }
            });
        };
        for button in std::iter::once(&self.menu).chain(&self.switcher) {
            let restore = restore.clone();
            button.connect_active_notify(move |button| {
                if !button.is_active() {
                    restore();
                }
            });
        }
        // A dialog launched from a popover also returns focus to the
        // header, after the popover's own dismissal has already run.
        win.connect_visible_dialog_notify(move |win| {
            if win.visible_dialog().is_none() {
                restore();
            }
        });
    }

    fn has_menu(&self) -> bool {
        self.menu.is_active()
            || self
                .switcher
                .as_ref()
                .is_some_and(gtk::MenuButton::is_active)
    }

    fn reset(&self) {
        self.reveal.set(BarReveal::default());
        self.down.set(false);
        self.depth.set(None);
    }

    pub fn open_switcher(self: &Rc<Self>) {
        if self.toolbar.is_extend_content_to_top_edge() {
            let mut reveal = self.reveal.get();
            reveal.show();
            self.reveal.set(reveal);
            self.toolbar.set_reveal_top_bars(true);
            self.watch();
        }
        if let Some(button) = &self.switcher {
            button.popup();
        }
    }

    fn update(&self) -> bool {
        if !self.toolbar.is_extend_content_to_top_edge() {
            return false;
        }
        let mut reveal = self.reveal.get();
        let held = self.down.get() || self.has_menu();
        reveal.update(
            self.depth.get(),
            f64::from(self.toolbar.top_bar_height()),
            held,
            glib::monotonic_time() as f64 / 1e6,
        );
        if reveal.is_shown() != self.reveal.get().is_shown() {
            self.toolbar.set_reveal_top_bars(reveal.is_shown());
        }
        self.reveal.set(reveal);
        !reveal.is_settled()
    }

    fn watch(self: &Rc<Self>) {
        if !self.update() || self.watching.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(50), move || {
            let Some(bar) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if bar.update() {
                glib::ControlFlow::Continue
            } else {
                bar.watching.set(false);
                glib::ControlFlow::Break
            }
        });
    }
}
