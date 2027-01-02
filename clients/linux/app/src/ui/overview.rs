//! Every saved machine as a live tile. Mirrors Overview/*.swift.

#[cfg(test)]
mod tests;
mod tile;
mod tiles;

use crate::model::{AppModel, ModelChange};
use gtk::{gdk, gio, glib, prelude::*};
use std::{cell::RefCell, collections::HashSet, rc::Rc};
use tiles::Tiles;
use voxl_client_core::grid::Direction;

/// Laid over the main window's content; shows itself when `model.is_showing_all()`.
pub fn overlay(model: &Rc<AppModel>) -> gtk::Widget {
    let tiles: Tiles = glib::Object::new();
    tiles.track_pointer();
    tiles.update_property(&[gtk::accessible::Property::Label("All Machines")]);
    let viewport = gtk::Viewport::builder()
        .child(&tiles)
        .scroll_to_focus(true)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .css_classes(["voxl-overview"])
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&viewport)
        .build();
    // GtkRevealer skips the transition when gtk-enable-animations is off.
    let panel = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .transition_duration(150)
        .child(&scroll)
        .can_target(false)
        .can_focus(false)
        .build();

    let css = gtk::CssProvider::new();
    css.load_from_string(include_str!("overview/style.css"));
    let keys = keyboard(model, &tiles);
    // Escape and the window's Show All Machines command both return to the
    // machine that opened the grid, even if it has a window of its own.
    let actions = gio::SimpleActionGroup::new();
    let cancel = gio::SimpleAction::new("cancel", None);
    cancel.connect_activate(glib::clone!(
        #[weak]
        model,
        #[weak]
        tiles,
        move |_, _| {
            if model.is_showing_all() {
                tiles.cancel(&model);
            }
        }
    ));
    actions.add_action(&cancel);
    panel.connect_realize(glib::clone!(
        #[strong]
        css,
        #[strong]
        keys,
        move |panel| {
            gtk::style_context_add_provider_for_display(
                &panel.display(),
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            if let Some(window) = panel.root().and_downcast::<gtk::Window>() {
                window.insert_action_group("overview", Some(&actions));
                window.add_controller(keys.clone());
            }
        }
    ));
    let attached = keys.clone();
    panel.connect_unrealize(move |panel| {
        gtk::style_context_remove_provider_for_display(&panel.display(), &css);
        if let Some(window) = attached.widget() {
            window.insert_action_group("overview", gio::ActionGroup::NONE);
            window.remove_controller(&attached);
        }
    });

    tiles.connect_realize(glib::clone!(
        #[weak]
        model,
        move |tiles| {
            if let Some(surface) = tiles.toplevel() {
                let weak = tiles.downgrade();
                let model = Rc::downgrade(&model);
                surface.connect_state_notify(move |_| {
                    if let (Some(tiles), Some(model)) = (weak.upgrade(), model.upgrade()) {
                        tiles.preview(model.is_showing_all());
                    }
                });
            }
        }
    ));
    tiles.connect_map(glib::clone!(
        #[weak]
        model,
        move |tiles| {
            tiles.preview(model.is_showing_all());
        }
    ));
    tiles.connect_unmap(|tiles| tiles.preview(false));
    panel.connect_unmap(glib::clone!(
        #[weak]
        model,
        #[weak]
        tiles,
        move |panel| {
            model.set_showing_all(false);
            tiles.stop_zoom();
            panel.set_reveal_child(false);
            panel.set_can_target(false);
            tiles.clear();
        }
    ));
    // Closing the window leaves the overview open if there's nothing else to show.
    panel.connect_map(glib::clone!(
        #[weak]
        model,
        #[weak]
        tiles,
        move |panel| {
            if model.is_showing_all() && !panel.reveals_child() {
                show(&model, panel, &tiles);
            }
        }
    ));
    panel.connect_child_revealed_notify(glib::clone!(
        #[weak]
        tiles,
        move |panel| {
            if !panel.reveals_child() && !panel.is_child_revealed() {
                panel.set_can_target(false);
                tiles.clear();
            }
        }
    ));

    let listener = model.changed.connect(glib::clone!(
        #[weak]
        model,
        #[weak]
        panel,
        #[weak]
        tiles,
        move |change| {
            // Each newly mapped stream adds a capture controller to the window.
            // Stay ahead of it so the key that chose it cannot repeat into it.
            if *change == ModelChange::Library
                && let Some(window) = keys.widget()
            {
                window.remove_controller(&keys);
                window.add_controller(keys.clone());
            }
            match change {
                ModelChange::Overview => show(&model, &panel, &tiles),
                ModelChange::Library if model.is_showing_all() => tiles.refresh(&model, false),
                ModelChange::Session(id) if model.is_showing_all() => tiles.update(&model, *id),
                _ => {}
            }
        }
    ));
    panel.connect_destroy(glib::clone!(
        #[weak]
        model,
        move |_| model.changed.disconnect(listener)
    ));
    if model.is_showing_all() {
        show(model, &panel, &tiles);
    }
    panel.upcast()
}

fn show(model: &Rc<AppModel>, panel: &gtk::Revealer, tiles: &Tiles) {
    let open = model.is_showing_all();
    // Keep the panel itself over the desktop until the last frame of the
    // transition, but never let a second click activate a tile while closing.
    if let Some(child) = panel.child() {
        child.set_can_target(open);
    }
    panel.set_can_target(open || tiles.is_mapped());
    panel.set_can_focus(open);
    tiles.stop_zoom();
    if !open {
        tiles.preview(false);
    }
    let zoom = tiles.zoom(model, panel, open);
    panel.set_transition_duration(if zoom { 0 } else { 150 });
    if open {
        panel.set_reveal_child(true);
        tiles.refresh(model, true);
        tiles.ask(model);
    } else {
        if !zoom {
            panel.set_reveal_child(false);
        }
        if !tiles.is_mapped() {
            panel.set_can_target(false);
            tiles.clear();
        }
        if let Some(session) = model.selected() {
            session.view.widget().grab_focus();
        }
    }
}

/// Watch Return, Space and Escape at the window, including before and after the overview.
/// A held key must neither choose a machine by accident nor repeat into the machine.
fn keyboard(model: &Rc<AppModel>, tiles: &Tiles) -> gtk::EventControllerLegacy {
    use gdk::Key;
    use glib::Propagation::{Proceed, Stop};

    let held = RefCell::new(HashSet::new());
    let consumed = RefCell::new(HashSet::new());
    let keys = gtk::EventControllerLegacy::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_event(glib::clone!(
        #[weak]
        model,
        #[weak]
        tiles,
        #[upgrade_or]
        Proceed,
        move |_, event| {
            if event
                .downcast_ref::<gdk::FocusEvent>()
                .is_some_and(|e| !e.is_in())
            {
                held.borrow_mut().clear();
                consumed.borrow_mut().clear();
            }
            let Some(event) = event.downcast_ref::<gdk::KeyEvent>() else {
                return Proceed;
            };
            let code = event.keycode();
            if event.event_type() == gdk::EventType::KeyRelease {
                held.borrow_mut().remove(&code);
                return consumed.borrow_mut().remove(&code).into();
            }
            if consumed.borrow().contains(&code) {
                return Stop;
            }
            // Let the action see the shortcut once, even when the keyboard
            // changes hands halfway through the press.
            let toggle = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
            if event.matches(Key::o, toggle) == gdk::KeyMatch::Exact {
                return if held.borrow_mut().insert(code) {
                    Proceed
                } else {
                    Stop
                };
            }
            let key = event.keyval();
            let closing = matches!(key, Key::Return | Key::KP_Enter | Key::space | Key::Escape);
            let repeat = closing && !held.borrow_mut().insert(code);
            if !model.is_showing_all()
                || tiles.focus_child().is_none()
                || event.modifier_state().intersects(
                    gdk::ModifierType::CONTROL_MASK
                        | gdk::ModifierType::ALT_MASK
                        | gdk::ModifierType::SUPER_MASK,
                )
            {
                return Proceed;
            }
            if closing {
                consumed.borrow_mut().insert(code);
                if !repeat {
                    if key == Key::Escape {
                        tiles.cancel(&model);
                    } else if let Some(button) = tiles.focus_child().and_downcast::<gtk::Button>() {
                        button.emit_clicked();
                    }
                }
                return Stop;
            }
            let direction = match key {
                Key::Left | Key::KP_Left | Key::ISO_Left_Tab => Direction::Left,
                Key::Right | Key::KP_Right | Key::Tab => Direction::Right,
                Key::Up | Key::KP_Up => Direction::Up,
                Key::Down | Key::KP_Down => Direction::Down,
                _ => return Proceed,
            };
            tiles.navigate(direction);
            Stop
        }
    ));
    keys
}
