//! Short notices over a machine's picture: transfers and the microphone. Mirrors
//! Files/TransferNotice.swift.

use crate::{model::AppModel, session::Session};
use gtk::prelude::*;
use std::rc::Rc;

pub fn overlay(_model: &Rc<AppModel>, _session: &Rc<Session>) -> gtk::Widget {
    gtk::Box::builder().visible(false).build().upcast()
}
