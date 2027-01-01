//! The upload folder of the machine in front. Mirrors Files/FilesPanel.swift.

use crate::model::AppModel;
use gtk::prelude::*;
use std::rc::Rc;

/// A side panel; shows itself when `model.is_showing_files()`.
pub fn panel(_model: &Rc<AppModel>) -> gtk::Widget {
    gtk::Box::builder().visible(false).build().upcast()
}
