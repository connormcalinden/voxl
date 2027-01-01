//! The widget with a machine's desktop. Mirrors Stream/StreamRenderer.swift and the drawing
//! side of StreamView.swift.

use super::{Discard, SharedFrames};
use gtk::prelude::*;
use std::sync::Arc;
use voxl_client_core::protocol::CursorImage;

#[derive(Clone)]
pub struct StreamView {
    widget: gtk::Widget,
}

impl StreamView {
    pub fn new() -> Self {
        let widget = gtk::Box::builder()
            .hexpand(true)
            .vexpand(true)
            .focusable(true)
            .build()
            .upcast();
        Self { widget }
    }
    /// The focusable widget that gets the mouse and keyboard.
    pub fn widget(&self) -> &gtk::Widget {
        &self.widget
    }
    pub fn frames(&self) -> SharedFrames {
        Arc::new(Discard::default())
    }
    /// Called with a stream's id once its first whole picture is on screen.
    pub fn connect_presented(&self, _f: impl Fn(u64) + 'static) {}
    pub fn set_desktop(&self, _width: u32, _height: u32) {}
    pub fn set_shown(&self, _on: bool) {}
    pub fn set_sharpening(&self, _on: bool) {}
    pub fn set_cursor(&self, _cursor: &CursorImage) {}
    /// Widget coordinates to desktop pixels, clamped to the desktop.
    pub fn desktop_point(&self, _x: f64, _y: f64) -> Option<(i32, i32)> {
        None
    }
    /// Desktop pixels per widget unit.
    pub fn desktop_per_view(&self) -> f64 {
        1.0
    }
    /// The latest picture, live, for the overview. Shares the textures; no copy.
    pub fn paintable(&self) -> Option<gtk::gdk::Paintable> {
        None
    }
}
