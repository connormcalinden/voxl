//! The title row's tabs. Mirrors Window/TabStrip.swift.

use crate::model::{AppModel, ModelChange};
use gtk::{gdk, gio, glib, prelude::*};
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use uuid::Uuid;

mod status;
mod track;
pub(super) use status::Status;
use track::Track;

pub fn bar(model: &Rc<AppModel>) -> gtk::Widget {
    let track: Track = glib::Object::builder()
        .property("homogeneous", true)
        .property("spacing", 3)
        .property("accessible-role", gtk::AccessibleRole::TabList)
        .build();
    let viewport = gtk::Viewport::builder().child(&track).build();
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .child(&viewport)
        .build();
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.append(&scroll);
    let add = icon_button("list-add-symbolic", "Add Machine");
    add.set_action_name(Some("win.add"));
    row.append(&add);
    // Leave part of the header to its window handle even with a full row of tabs.
    row.set_margin_end(32);
    row.set_valign(gtk::Align::Center);

    let strip = Rc::new(Strip {
        model: model.clone(),
        scroll,
        add,
        track,
        viewport,
        tabs: RefCell::default(),
    });
    strip.sync();
    let weak = Rc::downgrade(&strip);
    let changes = model.changed.connect(move |change| {
        let Some(strip) = weak.upgrade() else { return };
        match change {
            ModelChange::Library => strip.sync(),
            ModelChange::Session(id) => {
                if let Some(tab) = strip.tabs.borrow().get(id) {
                    tab.status(&strip.model);
                }
            }
            _ => {}
        }
    });
    let weak = Rc::downgrade(&strip);
    let mic = model.microphone.changed.connect(move |_| {
        if let Some(strip) = weak.upgrade() {
            let user = strip.model.microphone.sending_to();
            for (id, tab) in strip.tabs.borrow().iter() {
                tab.mic.set_visible(Some(*id) == user);
            }
        }
    });
    let weak = Rc::downgrade(&strip);
    let camera = model.camera.changed.connect(move |_| {
        if let Some(strip) = weak.upgrade() {
            let user = strip.model.camera.sending_to();
            for (id, tab) in strip.tabs.borrow().iter() {
                tab.camera.set_visible(Some(*id) == user);
            }
        }
    });
    row.connect_destroy(move |_| {
        strip.model.changed.disconnect(changes);
        strip.model.microphone.changed.disconnect(mic);
        strip.model.camera.changed.disconnect(camera);
    });
    row.upcast()
}

struct Strip {
    model: Rc<AppModel>,
    scroll: gtk::ScrolledWindow,
    add: gtk::Button,
    track: Track,
    viewport: gtk::Viewport,
    tabs: RefCell<HashMap<Uuid, Tab>>,
}

impl Strip {
    fn sync(&self) {
        let sessions = self.model.tabs();
        // Leave the expanding space between the switcher and window controls.
        self.scroll.set_visible(!sessions.is_empty());
        self.add.set_visible(!sessions.is_empty());
        let selected = self.model.selected().map(|s| s.id);
        let mut tabs = self.tabs.borrow_mut();
        tabs.retain(|id, tab| {
            if sessions.iter().any(|s| s.id == *id) {
                return true;
            }
            self.track.release();
            self.track.remove(&tab.root);
            false
        });
        let mut previous = None;
        for session in &sessions {
            let id = session.id;
            let tab = tabs.entry(id).or_insert_with(|| Tab::new(&self.model, id));
            if tab.root.parent().is_none() {
                self.track.insert_child_after(&tab.root, previous.as_ref());
            } else if tab.root.prev_sibling() != previous {
                self.track.reorder_child_after(&tab.root, previous.as_ref());
            }
            previous = Some(tab.root.clone().upcast());
            let name = session.machine().name;
            if tab.name.text() != name {
                tab.name.set_text(&name);
                tab.shown.set(None);
            }
            tab.mic
                .set_visible(self.model.microphone.sending_to() == Some(id));
            tab.camera
                .set_visible(self.model.camera.sending_to() == Some(id));
            tab.status(&self.model);
            // A lone tab has nowhere to move. Let the header handle drags and double clicks.
            tab.button.set_can_target(sessions.len() > 1);
            let active = selected == Some(id);
            if active {
                tab.button.set_state_flags(gtk::StateFlags::CHECKED, false);
                tab.name.remove_css_class("dim-label");
                self.viewport.scroll_to(&tab.root, None);
            } else {
                tab.button.unset_state_flags(gtk::StateFlags::CHECKED);
                tab.name.add_css_class("dim-label");
            }
            tab.button
                .update_state(&[gtk::accessible::State::Selected(Some(active))]);
        }
    }
}

struct Tab {
    id: Uuid,
    root: gtk::Box,
    button: gtk::Button,
    name: gtk::Label,
    mic: gtk::Image,
    camera: gtk::Image,
    dot: gtk::Label,
    shown: std::cell::Cell<Option<Status>>,
}

impl Tab {
    fn new(model: &Rc<AppModel>, id: Uuid) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let name = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .width_chars(3)
            .build();
        let mic = gtk::Image::from_icon_name("audio-input-microphone-symbolic");
        mic.add_css_class("accent");
        mic.set_tooltip_text(Some("Microphone On"));
        let camera = gtk::Image::from_icon_name("camera-web-symbolic");
        camera.add_css_class("accent");
        camera.set_tooltip_text(Some("Camera On"));
        let title = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        title.set_halign(gtk::Align::Center);
        title.set_margin_start(28);
        title.set_margin_end(28);
        title.append(&camera);
        title.append(&mic);
        title.append(&name);
        let button = gtk::Button::builder()
            .has_frame(false)
            .focus_on_click(false)
            .accessible_role(gtk::AccessibleRole::Tab)
            .child(&title)
            .build();
        let overlay = gtk::Overlay::builder().hexpand(true).child(&button).build();
        root.append(&overlay);

        let dot = gtk::Label::new(Some("●"));
        let expand = icon_button("view-fullscreen-symbolic", "Open in Full Screen Window");
        let indicator = gtk::Stack::new();
        indicator.add_named(&dot, Some("status"));
        indicator.add_named(
            &gtk::Image::from_icon_name("view-fullscreen-symbolic"),
            Some("expand"),
        );
        expand.set_child(Some(&indicator));
        expand.set_halign(gtk::Align::Start);
        overlay.add_overlay(&expand);
        let close = icon_button("window-close-symbolic", "Close Tab");
        close.set_halign(gtk::Align::End);
        overlay.add_overlay(&close);
        let app = model.clone();
        expand.connect_clicked(move |_| app.expand(id));
        let app = model.clone();
        close.connect_clicked(move |button| close_tab(&app, id, button.upcast_ref()));
        let motion = gtk::EventControllerMotion::new();
        let hover = move |motion: &gtk::EventControllerMotion| {
            let active = motion
                .widget()
                .is_some_and(|w| !w.state_flags().contains(gtk::StateFlags::BACKDROP));
            let hovered = active && motion.contains_pointer();
            close.set_visible(hovered);
            expand.set_can_target(hovered);
            indicator.set_visible_child_name(if hovered { "expand" } else { "status" });
        };
        root.add_controller(motion.clone());
        hover(&motion);
        let update = hover.clone();
        motion.connect_contains_pointer_notify(move |m| update(m));
        root.connect_state_flags_changed(move |root, _| {
            root.set_has_tooltip(!root.state_flags().contains(gtk::StateFlags::BACKDROP));
            hover(&motion);
        });

        let app = model.clone();
        button.connect_clicked(move |_| select(&app, id));
        install_drag(&button, &root, model, id);
        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let app = model.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(widget) = gesture.widget() else {
                return;
            };
            match gesture.current_button() {
                gdk::BUTTON_PRIMARY if app.is_showing_all() && app.tabs().len() == 1 => {
                    app.set_showing_all(false);
                }
                gdk::BUTTON_MIDDLE => {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    close_tab(&app, id, &widget);
                }
                gdk::BUTTON_SECONDARY => {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    menu(&app, id, &widget, x as i32, y as i32);
                }
                _ => {}
            }
        });
        root.add_controller(click);
        let keys = gtk::EventControllerKey::new();
        let app = model.clone();
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            if (key == gdk::Key::Menu
                || (key == gdk::Key::F10 && modifiers.contains(gdk::ModifierType::SHIFT_MASK)))
                && let Some(root) = keys.widget()
            {
                menu(&app, id, &root, root.width() / 2, root.height());
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        root.add_controller(keys);
        Self {
            id,
            root,
            button,
            name,
            mic,
            camera,
            dot,
            shown: Default::default(),
        }
    }

    fn status(&self, model: &AppModel) {
        let status = Status::of(model.session(self.id).as_deref());
        if self.shown.replace(Some(status)) == Some(status) {
            return;
        }
        status.show(&self.dot);
        // A lone tab passes pointer events to the window handle. Keep its tooltip
        // on the root so it still works, but never over a different active window.
        self.root
            .set_tooltip_text(Some(&format!("{} — {}", self.name.text(), status.label)));
        self.root
            .set_has_tooltip(!self.root.state_flags().contains(gtk::StateFlags::BACKDROP));
        self.button.update_property(&[
            gtk::accessible::Property::Label(&self.name.text()),
            gtk::accessible::Property::Description(status.label),
        ]);
    }
}

pub(super) fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .has_frame(false)
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build()
}

fn select(model: &Rc<AppModel>, id: Uuid) {
    model.select(id);
    model.set_showing_all(false);
}

fn close_tab(model: &AppModel, id: Uuid, widget: &gtk::Widget) {
    // The last tab closes its window. Keep it in the library for the next launch.
    if model.tabs().len() == 1
        && let Some(window) = widget.root().and_downcast::<gtk::Window>()
    {
        window.close();
    } else {
        model.close(id);
    }
}

fn install_drag(button: &gtk::Button, root: &gtk::Box, model: &Rc<AppModel>, id: Uuid) {
    let drag = gtk::GestureDrag::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    // Measure in surface coordinates. The button itself moves as it trades places.
    let start = Rc::new(std::cell::Cell::new(None));
    let origin = start.clone();
    let app = model.clone();
    drag.connect_drag_begin(move |drag, _, _| {
        drag.set_state(gtk::EventSequenceState::Claimed);
        select(&app, id);
        let x = drag.current_event().and_then(|e| e.position()).map(|p| p.0);
        let index = app.tabs().iter().position(|s| s.id == id);
        origin.set(x.zip(index).map(|(x, index)| (x, index, false)));
    });
    let app = model.clone();
    let weak = root.downgrade();
    drag.connect_drag_update(move |drag, _, _| {
        let Some((x, from, moved)) = start.get() else {
            return;
        };
        let Some((now, _)) = drag.current_event().and_then(|e| e.position()) else {
            return;
        };
        if !moved && (now - x).abs() <= 3.0 {
            return;
        }
        start.set(Some((x, from, true)));
        let Some(tab) = weak.upgrade() else { return };
        let Some(track) = tab.parent().and_downcast::<Track>() else {
            return;
        };
        let tabs = app.tabs();
        let Some(current) = tabs.iter().position(|s| s.id == id) else {
            return;
        };
        let mut step = f64::from(tab.width() + track.spacing());
        if tab.direction() == gtk::TextDirection::Rtl {
            step = -step;
        }
        let (to, offset) = destination(from, now - x, step, tabs.len());
        track.follow(
            tab.upcast_ref(),
            to as isize - current as isize,
            step,
            offset,
        );
        if to != current {
            app.move_tab(id, to);
        }
    });
    let weak = root.downgrade();
    let finish = move || {
        if let Some(track) = weak
            .upgrade()
            .and_then(|w| w.parent())
            .and_downcast::<Track>()
        {
            track.release();
        }
    };
    let cancel = finish.clone();
    drag.connect_cancel(move |_, _| cancel());
    drag.connect_drag_end(move |_, _, _| finish());
    button.add_controller(drag);
}

fn destination(from: usize, distance: f64, step: f64, count: usize) -> (usize, f64) {
    let position = (from as f64 + distance / step).clamp(0., (count - 1) as f64);
    let slot = position.round();
    (slot as usize, (position - slot) * step)
}

fn menu(model: &Rc<AppModel>, id: Uuid, root: &gtk::Widget, x: i32, y: i32) {
    let items = gio::Menu::new();
    let actions = gio::SimpleActionGroup::new();
    for (name, title) in [
        ("expand", "Open in Full Screen Window"),
        ("edit", "Edit Machine…"),
        ("retry", "Reconnect"),
        ("close", "Close Tab"),
        ("others", "Close Other Tabs"),
    ] {
        items.append(Some(title), Some(&format!("tab.{name}")));
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(name != "others" || model.tabs().len() > 1);
        let app = model.clone();
        let weak = root.downgrade();
        action.connect_activate(move |_, _| {
            let Some(root) = weak.upgrade() else { return };
            match name {
                "expand" => app.expand(id),
                "edit" => {
                    if let Some(machine) = app.machine(id) {
                        super::editor::present(&app, &root, Some(machine));
                    }
                }
                "retry" => {
                    if let Some(session) = app.session(id) {
                        session.retry();
                    }
                }
                "close" => close_tab(&app, id, &root),
                "others" => {
                    select(&app, id);
                    for other in app.tabs().iter().filter(|s| s.id != id) {
                        app.close(other.id);
                    }
                }
                _ => {}
            }
        });
        actions.add_action(&action);
    }
    let popover = gtk::PopoverMenu::from_model(Some(&items));
    popover.insert_action_group("tab", Some(&actions));
    popover.set_has_arrow(false);
    popover.set_parent(root);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
    // GTK dismisses the menu before it dispatches the chosen action.
    popover.connect_closed(|p| {
        let menu = p.clone();
        glib::idle_add_local_once(move || menu.unparent());
    });
    popover.popup();
}

#[cfg(test)]
mod tests {
    use super::destination;

    #[test]
    fn reorder_crosses_neighbour_midpoints_and_stops_at_the_ends() {
        assert_eq!(destination(2, 49.0, 100., 5).0, 2);
        assert_eq!(destination(2, -51.0, 100., 5).0, 1);
        assert_eq!(destination(2, 150.0, 100., 5), (4, -50.));
        assert_eq!(destination(1, -900.0, 100., 5), (0, 0.));
        assert_eq!(destination(2, 900.0, 100., 5), (4, 0.));
        assert_eq!(destination(2, 75., -100., 5), (1, -25.));
    }
}
