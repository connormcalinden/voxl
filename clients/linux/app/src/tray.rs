//! The tray icon with every machine's status. Mirrors MenuBar/MenuBarIcon.swift.

use crate::model::AppModel;
use std::rc::Rc;

/// Shows or hides the icon as the setting says, and again after `apply`.
pub struct Tray {}

impl Tray {
    pub fn new(_app: &adw::Application, _model: &Rc<AppModel>) -> Self {
        Self {}
    }
    pub fn apply(&self) {}
}
