//! GDK doesn't always register the portal deserializer outside a sandbox.
//! A portal-only source still sends a transfer key, never a list of paths.

use gtk::{gdk, gio, glib, prelude::*};
use std::collections::HashMap;
use std::path::Path;

pub(super) const TYPES: &[&str] = &[
    "application/vnd.portal.filetransfer",
    "application/vnd.portal.files",
];

pub(super) async fn files(drop: &gdk::Drop) -> Option<gdk::FileList> {
    let (stream, _) = drop
        .read_future(TYPES, glib::Priority::DEFAULT)
        .await
        .ok()?;
    let (bytes, len, error) = stream
        .read_all_future([0; 4096], glib::Priority::DEFAULT)
        .await
        .ok()?;
    if error.is_some() || len == bytes.len() {
        return None;
    }
    let key = std::str::from_utf8(&bytes[..len])
        .ok()?
        .trim_end_matches('\0');
    if key.is_empty() || key.chars().any(char::is_control) {
        return None;
    }

    let bus = gio::bus_get_future(gio::BusType::Session).await.ok()?;
    let options = HashMap::<String, glib::Variant>::new();
    let reply = bus
        .call_future(
            Some("org.freedesktop.portal.Documents"),
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.FileTransfer",
            "RetrieveFiles",
            Some(&(key, options).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
        )
        .await
        .ok()?;
    let (paths,) = reply.get::<(Vec<String>,)>()?;
    if paths.is_empty() || !paths.iter().all(|p| Path::new(p).is_absolute()) {
        return None;
    }
    let files = paths.iter().map(gio::File::for_path).collect::<Vec<_>>();
    Some(gdk::FileList::from_array(&files))
}
