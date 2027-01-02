//! A machine's picture, or what's wrong with it. Mirrors Views/{MachineView,StateView}.swift.

mod state;
#[cfg(test)]
mod tests;

use crate::model::{AppModel, ModelChange};
use crate::session::Session;
use gtk::{glib, prelude::*};
use std::rc::Rc;

/// The main window's content: each tab keeps its picture and controls while hidden.
pub fn stack(model: &Rc<AppModel>) -> gtk::Widget {
    let stack = gtk::Stack::builder()
        .hexpand(true)
        .vexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    sync(&stack, model);
    let weak = stack.downgrade();
    let model = model.clone();
    let listener = model.changed.connect(glib::clone!(
        #[weak]
        model,
        move |change| {
            if *change == ModelChange::Library
                && let Some(stack) = weak.upgrade()
            {
                sync(&stack, &model);
            }
        }
    ));
    stack.connect_destroy(move |_| model.changed.disconnect(listener));
    stack.upcast()
}

fn sync(stack: &gtk::Stack, model: &Rc<AppModel>) {
    let tabs = model.tabs();
    let mut child = stack.first_child();
    while let Some(page) = child {
        child = page.next_sibling();
        if !tabs.iter().any(|s| s.view.widget().is_ancestor(&page)) {
            stack.remove(&page);
        }
    }
    for session in tabs {
        let name = session.id.to_string();
        if stack.child_by_name(&name).is_none() {
            stack.add_named(&machine(model, &session), Some(&name));
        }
    }
    if let Some(page) = model
        .selected()
        .and_then(|s| stack.child_by_name(&s.id.to_string()))
    {
        stack.set_visible_child(&page);
    } else {
        let page = empty(model);
        // The surrounding video frame is black even in the light theme.
        page.add_css_class("background");
        stack.add_child(&page);
        stack.set_visible_child(&page);
    }
}

fn empty(model: &Rc<AppModel>) -> adw::StatusPage {
    let expanded = model.expanded();
    if expanded.is_empty() {
        let add = gtk::Button::with_label("Add Machine…");
        add.add_css_class("suggested-action");
        add.set_halign(gtk::Align::Center);
        add.connect_clicked(glib::clone!(
            #[weak]
            model,
            move |button| super::editor::present(&model, button.upcast_ref(), None)
        ));
        return adw::StatusPage::builder()
            .icon_name("computer-symbolic")
            .title("No Machines Open")
            .description(if model.machines().is_empty() {
                "Add a computer running voxl to see its screen here."
            } else {
                "Choose a machine from the toolbar, or add another."
            })
            .child(&add)
            .build();
    }

    let actions = gtk::Box::new(gtk::Orientation::Vertical, 8);
    actions.set_halign(gtk::Align::Center);
    for session in expanded {
        let title = format!("Show “{}”", session.machine().name);
        let label = gtk::Label::builder()
            .label(&title)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .max_width_chars(40)
            .build();
        let show = gtk::Button::builder()
            .child(&label)
            .tooltip_text(&title)
            .build();
        show.update_property(&[gtk::accessible::Property::Label(&title)]);
        show.set_action_target_value(Some(&session.id.to_string().to_variant()));
        show.set_action_name(Some("app.show-machine"));
        actions.append(&show);
    }
    adw::StatusPage::builder()
        .icon_name("focus-windows-symbolic")
        .title("Open in Another Window")
        .description("Close a machine’s own window to have it here as a tab again.")
        .child(&actions)
        .build()
}

/// Each window owns a slot. If the new window updates first, move the entire page
/// out of the old slot, including the drop target and any password being typed.
pub fn machine(model: &Rc<AppModel>, session: &Rc<Session>) -> gtk::Widget {
    const PAGE: &str = "voxl-machine";
    let slot = gtk::Box::builder().hexpand(true).vexpand(true).build();
    // GTK can still be holding the unparented page after its slot is gone.
    let page = std::iter::successors(session.view.widget().parent(), WidgetExt::parent)
        .find(|w| w.has_css_class(PAGE))
        .unwrap_or_else(|| {
            let page = gtk::Overlay::builder()
                .css_classes([PAGE])
                .child(&crate::drop::host(session))
                .hexpand(true)
                .vexpand(true)
                .build();
            state::attach(&page, model, session);
            page.add_overlay(&crate::stats::overlay(session));
            page.add_overlay(&super::notices::overlay(model, session));
            page.upcast()
        });
    if let Some(old) = page.parent().and_downcast::<gtk::Box>() {
        old.remove(&page);
    }
    slot.append(&page);
    slot.upcast()
}
