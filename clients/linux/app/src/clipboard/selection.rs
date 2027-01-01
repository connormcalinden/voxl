//! The regular GDK clipboard, never the primary selection.

use bytes::Bytes;
use gtk::{gdk, gio, glib, prelude::*};
use std::cell::Cell;
use std::rc::Rc;
use voxl_client_core::clipboard::{ClipboardItem as Item, RemoteClipboardGate};
use voxl_client_core::protocol::RichText;

const PNG: &str = "image/png";
const TEXT: &[&str] = &["text/plain;charset=utf-8", "text/plain"];

pub(super) struct Selection {
    clipboard: gdk::Clipboard,
    changes: Rc<Cell<u64>>,
    handler: Option<glib::SignalHandlerId>,
}

impl Selection {
    pub fn new(clipboard: gdk::Clipboard) -> Self {
        let changes = Rc::new(Cell::new(0));
        let count = changes.clone();
        let handler = clipboard.connect_changed(move |_| count.set(count.get() + 1));
        Self {
            clipboard,
            changes,
            handler: Some(handler),
        }
    }

    pub fn count(&self) -> u64 {
        self.changes.get()
    }

    /// False if it isn’t on the clipboard now.
    pub fn write(&self, item: &Item, gate: &mut RemoteClipboardGate) -> bool {
        let provider = match item {
            Item::Text(text) => {
                // GLib strings stop at the first NUL.
                if text.contains('\0') {
                    return false;
                }
                gdk::ContentProvider::for_value(&text.to_value())
            }
            Item::Png(png) => {
                gdk::ContentProvider::for_bytes(PNG, &glib::Bytes::from_owned(png.clone()))
            }
        };
        self.publish(&provider, item, gate)
    }

    /// Every format of one copy, for each app to take the best it knows.
    pub fn write_rich(&self, rich: RichText, gate: &mut RemoteClipboardGate) {
        let mut formats = Vec::new();
        // GLib strings stop at the first NUL.
        let text = !rich.text.is_empty() && !rich.text.contains('\0');
        if !rich.html.is_empty() {
            let html = glib::Bytes::from_owned(rich.html.into_bytes());
            formats.push(gdk::ContentProvider::for_bytes("text/html", &html));
        }
        if text {
            formats.push(gdk::ContentProvider::for_value(&rich.text.to_value()));
        }
        let png = Item::Png(rich.png.clone());
        if png.is_valid() {
            let bytes = glib::Bytes::from_owned(rich.png);
            formats.push(gdk::ContentProvider::for_bytes(PNG, &bytes));
        }
        if formats.is_empty() {
            return;
        }
        let item = if text { Item::Text(rich.text) } else { png };
        self.publish(&gdk::ContentProvider::new_union(&formats), &item, gate);
    }

    fn publish(
        &self,
        provider: &gdk::ContentProvider,
        item: &Item,
        gate: &mut RemoteClipboardGate,
    ) -> bool {
        // set_content emits changed synchronously. Record our write at the *new*
        // count, and only if we're still the owner after the signal handlers ran.
        if self.clipboard.set_content(Some(provider)).is_ok()
            && self.clipboard.content().as_ref() == Some(provider)
        {
            gate.note_written(item, self.count());
            return true;
        }
        false
    }

    pub fn read(&self) -> impl Future<Output = Option<Item>> + use<> {
        let clipboard = self.clipboard.clone();
        let changes = self.changes.clone();
        let count = self.count();
        async move {
            if changes.get() != count {
                return None;
            }
            let formats = clipboard.formats();
            let text = if TEXT.iter().any(|mime| formats.contain_mime_type(mime)) {
                let mut bytes = read_bytes(&clipboard, TEXT).await?;
                if bytes.last() == Some(&0) {
                    bytes.pop();
                }
                String::from_utf8(bytes).ok()?
            } else if formats.contains_type(String::static_type()) {
                clipboard
                    .read_text_future()
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .into()
            } else {
                String::new()
            };
            if !text.is_empty() {
                return (!text.contains('\0')).then_some(Item::Text(text));
            }

            // A file manager can also offer a thumbnail. Never paste that.
            if changes.get() != count
                || formats.contain_mime_type("text/uri-list")
                || formats.contains_type(gdk::FileList::static_type())
            {
                return None;
            }
            let png = if formats.contain_mime_type(PNG) {
                Bytes::from(read_bytes(&clipboard, &[PNG]).await?)
            } else {
                let texture = clipboard.read_texture_future().await.ok()??;
                let png = gio::spawn_blocking(move || texture.save_to_png_bytes())
                    .await
                    .ok()?;
                Bytes::from_owner(png)
            };
            Some(Item::Png(png))
        }
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.clipboard.disconnect(handler);
        }
    }
}

/// Stop as soon as the offer exceeds the wire limit, even if the owner keeps writing.
async fn read_bytes(clipboard: &gdk::Clipboard, types: &[&str]) -> Option<Vec<u8>> {
    let priority = glib::Priority::DEFAULT;
    let (stream, _) = clipboard.read_future(types, priority).await.ok()?;
    let mut bytes = Vec::new();
    loop {
        let chunk = stream.read_bytes_future(64 * 1024, priority).await.ok()?;
        if chunk.is_empty() {
            return Some(bytes);
        }
        if bytes.len() + chunk.len() > Item::MAX_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
}
