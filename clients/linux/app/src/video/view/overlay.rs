//! The same snapshot and rectangle as the video, including in overview tiles.
//! GDK keeps the pixels alive. A new patch only replaces the bands it touched.

use gtk::{gdk, glib, graphene, prelude::*};
use std::sync::Arc;
use voxl_client_core::exact::{BAND_HEIGHT, Layer};

#[derive(Default)]
pub(super) struct Overlay {
    layer: Option<Arc<Layer>>,
    textures: Vec<Option<gdk::MemoryTexture>>,
}

impl Overlay {
    pub(super) fn draw(
        &mut self,
        snapshot: &gtk::Snapshot,
        rect: &graphene::Rect,
        width: u32,
        height: u32,
        layer: Option<Arc<Layer>>,
    ) {
        let Some(next) = layer else {
            self.layer = None;
            self.textures.clear();
            return;
        };
        if !self
            .layer
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &next))
        {
            self.textures.resize(next.bands().len(), None);
            for (i, band) in next.bands().iter().enumerate() {
                let Some(data) = band else {
                    self.textures[i] = None;
                    continue;
                };
                if self
                    .layer
                    .as_ref()
                    .and_then(|l| l.bands().get(i))
                    .and_then(Option::as_ref)
                    .is_some_and(|old| Arc::ptr_eq(old, data))
                {
                    continue;
                }
                let stride = width as usize * 4;
                self.textures[i] = Some(gdk::MemoryTexture::new(
                    width as i32,
                    (data.len() / stride) as i32,
                    gdk::MemoryFormat::R8g8b8a8Premultiplied,
                    &glib::Bytes::from_owned(data.clone()),
                    stride,
                ));
            }
            self.layer = Some(next);
        }
        let y = |row| rect.y() + rect.height() * row as f32 / height as f32;
        for (i, texture) in self.textures.iter().enumerate() {
            if let Some(texture) = texture {
                let top = i * BAND_HEIGHT;
                snapshot.append_texture(
                    texture,
                    &graphene::Rect::new(
                        rect.x(),
                        y(top),
                        rect.width(),
                        y(top + texture.height() as usize) - y(top),
                    ),
                );
            }
        }
    }
}
