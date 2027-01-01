//! Every saved machine as a live tile. Mirrors Overview/*.swift.

use crate::model::AppModel;
use gtk::prelude::*;
use std::rc::Rc;

/// Laid over the main window's content; shows itself when `model.is_showing_all()`.
pub fn overlay(_model: &Rc<AppModel>) -> gtk::Widget {
    gtk::Box::builder().visible(false).build().upcast()
}
