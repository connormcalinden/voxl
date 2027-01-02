use crate::{model::AppModel, session::Session, ui::tabs::Status};
use gtk::prelude::*;
use std::rc::{Rc, Weak};
use uuid::Uuid;
use voxl_client_core::connection::ConnectionState;

pub(super) const CAPTION: i32 = 42;

pub(super) struct Tile {
    pub id: Option<Uuid>,
    pub button: gtk::Button,
    pub aspect: f64,
    pub(super) session: Weak<Session>,
    pub(super) picture: gtk::Picture,
    name: gtk::Label,
    dot: gtk::Label,
    status: gtk::Label,
    /// In place of a picture, for a machine without a tab.
    closed: gtk::Image,
}

impl Tile {
    pub fn new(id: Option<Uuid>, model: &Rc<AppModel>) -> Self {
        let picture = gtk::Picture::builder().can_shrink(true).build();
        let card = gtk::Overlay::builder()
            .css_classes(["voxl-preview"])
            .overflow(gtk::Overflow::Hidden)
            .vexpand(true)
            .build();
        let closed = gtk::Image::builder()
            .icon_name("computer-symbolic")
            .pixel_size(48)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        if id.is_some() {
            card.add_overlay(&picture);
            card.add_overlay(&closed);
        } else {
            let plus = gtk::Image::from_icon_name("list-add-symbolic");
            plus.set_pixel_size(36);
            card.add_overlay(&plus);
        }

        let name = label();
        let status = label();
        status.add_css_class("voxl-status");
        let dot = gtk::Label::new(Some("●"));
        dot.set_visible(id.is_some());
        let title = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        title.set_halign(gtk::Align::Center);
        title.append(&dot);
        title.append(&name);
        let caption = gtk::Box::new(gtk::Orientation::Vertical, 0);
        caption.set_height_request(CAPTION);
        title.set_margin_top(8);
        caption.append(&title);
        caption.append(&status);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&card);
        content.append(&caption);
        let button = gtk::Button::builder()
            .css_classes(["voxl-tile"])
            .child(&content)
            .build();
        if id.is_none() {
            name.set_label("Add Machine");
            button.update_property(&[gtk::accessible::Property::Label("Add Machine")]);
        }
        let weak = Rc::downgrade(model);
        button.connect_clicked(move |button| {
            let Some(model) = weak.upgrade().filter(|m| m.is_showing_all()) else {
                return;
            };
            if let Some(id) = id {
                if button
                    .activate_action("app.show-machine", Some(&id.to_string().to_variant()))
                    .is_err()
                {
                    model.select(id);
                }
            } else if button.activate_action("app.add", None).is_err() {
                crate::ui::editor::present(&model, button.upcast_ref(), None);
            }
            model.set_showing_all(false);
        });

        Self {
            id,
            button,
            aspect: 1.6,
            session: Weak::new(),
            picture,
            name,
            dot,
            status,
            closed,
        }
    }

    pub fn show(&mut self, name: &str, session: Option<&Rc<Session>>, expanded: bool) {
        let weak = session.map(Rc::downgrade).unwrap_or_default();
        if !self.session.ptr_eq(&weak) {
            self.preview(false);
            self.session = weak;
        }
        if let Some((w, h)) = session
            .map(|s| s.desktop())
            .filter(|&(w, h)| w != 0 && h != 0)
        {
            self.aspect = f64::from(w) / f64::from(h);
        }
        self.closed.set_visible(session.is_none());
        let connected = session.is_some_and(|s| s.state() == ConnectionState::Connected);
        let status = Status::of(session.map(Rc::as_ref));
        status.show(&self.dot);
        let text = if connected && expanded {
            "In Its Own Window"
        } else {
            status.label
        };
        self.name.set_label(name);
        self.status.set_label(text);
        let label = format!("{name}, {text}");
        self.button
            .update_property(&[gtk::accessible::Property::Label(&label)]);
        self.button.set_tooltip_text(Some(&label));

        let paintable = session.and_then(|s| {
            s.view.set_preview_target(&self.picture);
            s.view.paintable()
        });
        self.picture.set_paintable(paintable.as_ref());
        self.picture.set_opacity(if connected { 1.0 } else { 0.35 });
    }

    /// For a machine without a tab: whether it can be opened now.
    pub fn answered(&self, status: Option<Status>) {
        if self.session.upgrade().is_some() {
            return;
        }
        let status = status.unwrap_or_else(|| Status::of(None));
        status.show(&self.dot);
        let text = status.label;
        self.status.set_label(text);
        let label = format!("{}, {text}", self.name.label());
        self.button
            .update_property(&[gtk::accessible::Property::Label(&label)]);
        self.button.set_tooltip_text(Some(&label));
    }

    pub fn preview(&self, on: bool) {
        if let Some(session) = self.session.upgrade() {
            session.set_previewed(on);
        }
    }
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.preview(false);
        self.button.unparent();
    }
}

fn label() -> gtk::Label {
    gtk::Label::builder()
        .single_line_mode(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}
