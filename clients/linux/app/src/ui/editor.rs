//! Adding and changing a machine. Mirrors Views/MachineEditor.swift; the steps are core's `form`.

use crate::model::AppModel;
use std::rc::Rc;
use voxl_client_core::library::Machine;

/// `None` adds a new one.
pub fn present(_model: &Rc<AppModel>, _parent: &gtk::Widget, _machine: Option<Machine>) {}
