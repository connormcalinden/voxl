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
        let held = self.down.get()
            || self.menu.is_active()
            || self
                .switcher
                .as_ref()
                .is_some_and(gtk::MenuButton::is_active);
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
