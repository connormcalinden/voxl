//! A machine's picture, or what's wrong with it. Mirrors Views/{MachineView,StateView}.swift.

use crate::model::AppModel;
use gtk::prelude::*;
use std::rc::Rc;

/// The main window's content: the selected machine.
pub fn stack(_model: &Rc<AppModel>) -> gtk::Widget {
    gtk::Stack::builder().vexpand(true).build().upcast()
}

/// One machine, also for a window of its own.
pub fn machine(_model: &Rc<AppModel>, session: &Rc<crate::session::Session>) -> gtk::Widget {
    crate::drop::host(session)
}
