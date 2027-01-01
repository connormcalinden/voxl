//! The machine menu in Window/{TitleBar,MainWindow}.swift, with type-to-search.

use super::{
    editor,
    tabs::{Status, icon_button},
};
use crate::model::{AppModel, ModelChange};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use uuid::Uuid;
use voxl_client_core::library::Machine;

mod platform;

/// The window's Switch Machine action can call MenuButton::popup just like a click.
pub fn button(model: &Rc<AppModel>) -> gtk::Widget {
    let current = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let dot = gtk::Label::new(Some("●"));
    let name = gtk::Label::builder()
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .max_width_chars(17)
        .build();
    current.append(&dot);
    current.append(&name);

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search machines")
        .build();
    let list = gtk::ListBox::builder()
        .css_classes(["navigation-sidebar"])
        .activate_on_single_click(true)
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    let viewport = gtk::Viewport::builder().child(&list).build();
    let scroll = gtk::ScrolledWindow::builder()
        .child(&viewport)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(360)
        .propagate_natural_height(true)
        .build();
    let empty = gtk::Label::builder()
        .css_classes(["dim-label"])
        .margin_top(18)
        .margin_bottom(18)
        .build();
    let add = gtk::Button::builder()
        .has_frame(false)
        .child(
            &adw::ButtonContent::builder()
                .icon_name("list-add-symbolic")
                .label("Add Machine…")
                .build(),
        )
        .build();
    let panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .width_request(336)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    panel.append(&search);
    panel.append(&scroll);
    panel.append(&empty);
    panel.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    panel.append(&add);
    let popover = gtk::Popover::builder().child(&panel).build();
    let button = gtk::MenuButton::builder()
        .child(&current)
        .always_show_arrow(true)
        .tooltip_text("Switch Machine (Ctrl+Alt+K)")
        .popover(&popover)
        .build();
    let switcher = Rc::new(Switcher {
        model: model.clone(),
        button: button.downgrade(),
        dot,
        name,
        search,
        list,
        scroll,
        viewport,
        empty,
        rows: RefCell::default(),
    });
    switcher.sync();
    let weak = Rc::downgrade(&switcher);
    let changes = model.changed.connect(move |change| {
        let Some(s) = weak.upgrade() else { return };
        match change {
            ModelChange::Library => s.sync(),
            ModelChange::Session(id) => {
                if let Some(row) = s.rows.borrow().iter().find(|r| r.machine.id == *id) {
                    let status = Status::of(s.model.session(*id).as_deref());
                    if row.update(status) && s.model.selected().is_some_and(|m| m.id == *id) {
                        status.show(&s.dot);
                    }
                }
            }
            _ => {}
        }
    });
    let weak = Rc::downgrade(&switcher);
    popover.connect_map(move |_| {
        if let Some(s) = weak.upgrade() {
            s.search.set_text("");
            s.filter(s.model.selected().map(|m| m.id));
            s.search.grab_focus();
        }
    });
    let weak = Rc::downgrade(&switcher);
    switcher.search.connect_changed(move |_| {
        if let Some(s) = weak.upgrade() {
            s.filter(None);
        }
    });
    let weak = Rc::downgrade(&switcher);
    switcher.search.connect_activate(move |_| {
        if let Some(s) = weak.upgrade()
            && let Some(row) = s.list.selected_row()
        {
            s.choose(&row);
        }
    });
    let weak = Rc::downgrade(&switcher);
    switcher.list.connect_row_activated(move |_, row| {
        if let Some(s) = weak.upgrade() {
            s.choose(row);
        }
    });
    let weak = Rc::downgrade(&switcher);
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(s) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        match key {
            gdk::Key::Up | gdk::Key::KP_Up => s.step(-1),
            gdk::Key::Down | gdk::Key::KP_Down => s.step(1),
            gdk::Key::Escape => {
                s.dismiss();
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    switcher.search.add_controller(keys);

    let weak = Rc::downgrade(&switcher);
    add.connect_clicked(move |_| {
        if let Some(s) = weak.upgrade()
            && let Some(parent) = s.dismiss()
        {
            editor::present(&s.model, &parent, None);
        }
    });
    button.connect_destroy(move |_| switcher.model.changed.disconnect(changes));
    button.upcast()
}

struct Switcher {
    model: Rc<AppModel>,
    button: glib::WeakRef<gtk::MenuButton>,
    dot: gtk::Label,
    name: gtk::Label,
    search: gtk::SearchEntry,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    viewport: gtk::Viewport,
    empty: gtk::Label,
    rows: RefCell<Vec<Row>>,
}

impl Switcher {
    fn sync(self: &Rc<Self>) {
        let selected = self.model.selected();
        let current = selected.as_ref().map(|s| s.id);
        self.dot.set_visible(current.is_some());
        if let Some(session) = selected {
            self.name.set_text(&session.machine().name);
            Status::of(Some(&session)).show(&self.dot);
        } else if self.model.expanded().is_empty() {
            self.name.set_text("No Machine");
        } else {
            self.name.set_text("Choose Machine");
        }
        let machines = self.model.machines();
        let mut rows = self.rows.borrow_mut();
        let rebuild = !rows.iter().map(|r| &r.machine).eq(&machines);
        if rebuild {
            self.list.remove_all();
            rows.clear();
            for machine in machines {
                let row = Row::new(self, machine);
                self.list.append(&row.widget);
                rows.push(row);
            }
        }
        for row in rows.iter() {
            row.check.set_visible(Some(row.machine.id) == current);
            row.update(Status::of(self.model.session(row.machine.id).as_deref()));
        }
        drop(rows);
        if rebuild {
            self.filter(current);
        }
    }

    fn filter(&self, prefer: Option<Uuid>) {
        let query = folded(self.search.text().trim());
        let rows = self.rows.borrow();
        let mut selected = None;
        for row in rows.iter() {
            let matches = row.index.contains(query.as_str());
            row.widget.set_visible(matches);
            if matches && (selected.is_none() || Some(row.machine.id) == prefer) {
                selected = Some(&row.widget);
            }
        }
        self.scroll.set_visible(selected.is_some());
        self.empty.set_visible(selected.is_none());
        self.empty.set_text(if rows.is_empty() {
            "No Saved Machines"
        } else {
            "No Matching Machines"
        });
        self.list.select_row(selected);
        self.scroll.vadjustment().set_value(0.0);
        if let Some(row) = selected {
            self.viewport.scroll_to(row, None);
        }
    }

    fn step(&self, by: isize) {
        let rows = self.rows.borrow();
        let visible: Vec<_> = rows.iter().filter(|row| row.widget.is_visible()).collect();
        let selected = self.list.selected_row();
        if visible.is_empty() {
            return;
        }
        let index = visible
            .iter()
            .position(|r| Some(&r.widget) == selected.as_ref())
            .map_or(0, |i| {
                (i as isize + by).rem_euclid(visible.len() as isize) as usize
            });
        let row = &visible[index].widget;
        self.list.select_row(Some(row));
        self.viewport.scroll_to(row, None);
    }

    fn dismiss(&self) -> Option<gtk::Widget> {
        let button = self.button.upgrade()?;
        button.popdown();
        Some(button.upcast())
    }

    fn choose(&self, row: &gtk::ListBoxRow) {
        let Some(id) = self
            .rows
            .borrow()
            .get(row.index() as usize)
            .map(|r| r.machine.id)
        else {
            return;
        };
        if let Some(button) = self.dismiss() {
            // The window action also knows how to present an expanded machine.
            let _ = button.activate_action("app.show-machine", Some(&id.to_string().to_variant()));
        }
    }
}

struct Row {
    machine: Machine,
    index: String,
    widget: gtk::ListBoxRow,
    check: gtk::Image,
    dot: gtk::Label,
    subtitle: gtk::Label,
    status: Cell<Option<Status>>,
}

impl Row {
    fn new(switcher: &Rc<Switcher>, machine: Machine) -> Self {
        let id = machine.id;
        let index = folded(&format!(
            "{} {} {}",
            machine.name,
            machine.url.host_str().unwrap_or_default(),
            machine.os.as_deref().unwrap_or_default()
        ));
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        line.set_margin_top(4);
        line.set_margin_bottom(4);
        line.append(&platform::icon(machine.os.as_deref()));
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        let name = gtk::Label::builder()
            .max_width_chars(22)
            .label(&machine.name)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .xalign(0.0)
            .build();
        let dot = gtk::Label::new(Some("●"));
        let detail = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        detail.add_css_class("caption");
        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dim-label");
        detail.append(&dot);
        detail.append(&subtitle);
        text.append(&name);
        text.append(&detail);
        line.append(&text);
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_tooltip_text(Some("Current Machine"));
        line.append(&check);
        let edit = icon_button("document-edit-symbolic", "Edit Machine…");
        let weak = Rc::downgrade(switcher);
        edit.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade()
                && let Some(parent) = s.dismiss()
                && let Some(machine) = s.model.machine(id)
            {
                editor::present(&s.model, &parent, Some(machine));
            }
        });
        let remove = icon_button("edit-delete-symbolic", "Remove Machine…");
        let weak = Rc::downgrade(switcher);
        remove.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade()
                && let Some(parent) = s.dismiss()
                && let Some(machine) = s.model.machine(id)
            {
                confirm_removal(&s.model, &parent, machine);
            }
        });
        line.append(&edit);
        line.append(&remove);
        let widget = gtk::ListBoxRow::builder().child(&line).build();
        Self {
            machine,
            index,
            widget,
            check,
            dot,
            subtitle,
            status: Cell::default(),
        }
    }

    fn update(&self, status: Status) -> bool {
        if self.status.replace(Some(status)) == Some(status) {
            return false;
        }
        status.show(&self.dot);
        self.subtitle.set_text(status.label);
        true
    }
}

fn folded(text: &str) -> String {
    glib::casefold(glib::normalize(text, glib::NormalizeMode::AllCompose)).into()
}

fn confirm_removal(model: &Rc<AppModel>, parent: &gtk::Widget, machine: Machine) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Remove “{}”?", machine.name)),
        Some("Its address and password will be deleted from this computer."),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let model = model.clone();
    let weak = parent.downgrade();
    dialog.connect_response(Some("remove"), move |_, _| {
        let parent = weak.clone();
        let title = format!("“{}” Wasn’t Removed", machine.name);
        model.remove(machine.id, move |result| {
            if let Err(error) = result
                && let Some(parent) = parent.upgrade()
            {
                let alert = adw::AlertDialog::new(Some(&title), Some(&error.to_string()));
                alert.add_response("ok", "OK");
                alert.present(Some(&parent));
            }
        });
    });
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::folded;

    #[test]
    fn search_ignores_case_and_equivalent_unicode_spellings() {
        assert!(folded("BÜRO – Straße").contains(&folded("Bu\u{308}ro – STRASSE")));
    }
}
