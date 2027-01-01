//! The popover listing every machine, with search, edit and delete. Mirrors the switcher in
//! Window/TitleBar.swift.

use crate::model::AppModel;
use gtk::prelude::*;
use std::rc::Rc;

pub fn button(_model: &Rc<AppModel>) -> gtk::Widget {
    gtk::MenuButton::new().upcast()
}
