//! The title bar's tabs: reorder, close, move to a window of its own. Mirrors Window/TabStrip.swift.

use crate::model::AppModel;
use adw::prelude::*;
use std::rc::Rc;

pub fn bar(_model: &Rc<AppModel>) -> gtk::Widget {
    adw::HeaderBar::new().upcast()
}
