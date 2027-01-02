//! What the connection does, where the delay is, and "Copy for AI".

use crate::{model::AppModel, session::Session, stats};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::cell::RefCell;
use std::rc::Rc;
use voxl_client_core::report::{self, Viewer, ms};
use voxl_client_core::timing::Delay;

pub(super) fn page(model: &Rc<AppModel>, session: &Rc<Session>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Connection")
        .icon_name("network-transmit-receive-symbolic")
        .build();

    let metrics = card(&page);
    let state = cell(&metrics, "State", 0, 0);
    state.add_css_class("heading");
    let status = cell(&metrics, "", 2, 0);
    status.add_css_class("heading");
    cell(&metrics, "Round trip", 0, 1);
    let rtt = cell(&metrics, "", 2, 1);
    let samples = Rc::new(RefCell::new(Vec::new()));
    let graph = history(samples.clone());
    metrics.attach(&graph, 1, 1, 1, 1);
    let fields = [
        "Frame rate",
        "Bitrate",
        "Resolution",
        "Decode",
        "Host pipeline",
        "Skipped updates",
        "Encoder",
        "Video over",
    ];
    let mut values = Vec::new();
    for (i, name) in fields.into_iter().enumerate() {
        let row = i as i32 + 2;
        cell(&metrics, name, 0, row);
        let value = gtk::Label::builder()
            .xalign(1.)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        metrics.attach(&value, 1, row, 2, 1);
        values.push(value);
    }

    let delay = card(&page);
    for (column, title) in ["Delay", "Typical", "95% under"].into_iter().enumerate() {
        cell(&delay, title, column as i32, 0).add_css_class("heading");
    }
    let mut parts = Vec::new();
    for (i, name) in Delay::LABELS.into_iter().enumerate() {
        let row = i as i32 + 1;
        let title = cell(&delay, name, 0, row);
        let a = cell(&delay, "—", 1, row);
        let b = cell(&delay, "—", 2, row);
        if name == "Total" {
            for label in [&title, &a, &b] {
                label.add_css_class("heading");
            }
        }
        parts.push((a, b));
    }
    delay.set_tooltip_text(Some(
        "Over the last 10 seconds. The monitor’s own delay isn’t included.",
    ));
    let copy = adw::PreferencesGroup::new();
    let row = adw::ActionRow::builder()
        .title("Session details for an AI chat")
        .build();
    let button = gtk::Button::builder()
        .label("Copy for AI")
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&button);
    row.set_activatable_widget(Some(&button));
    copy.add(&row);
    page.add(&copy);
    connect_copy(model, session, &button, &row);
    let weak = Rc::downgrade(session);
    stats::while_mapped(&page, move || {
        let Some(session) = weak.upgrade() else {
            return;
        };
        let s = stats::snapshot(&session);
        status.set_label(&s.state);
        // Only the report keeps figures from before a disconnect.
        let live = session.state() == voxl_client_core::connection::ConnectionState::Connected;
        rtt.set_label(&if live { s.rtt() } else { "—".into() });
        for (i, (label, value)) in values
            .iter()
            .zip([
                s.rate(),
                s.bitrate(),
                s.resolution,
                ms(s.decode),
                ms(s.pipeline),
                s.dropped.to_string(),
                s.encoder.unwrap_or_default(),
                s.transport,
            ])
            .enumerate()
        {
            label.set_label(
                if value.is_empty() || (!live && fields[i] != "Resolution") {
                    "—"
                } else {
                    &value
                },
            );
        }
        samples.replace(if live { s.history } else { Vec::new() });
        graph.queue_draw();
        for (i, (a, b)) in parts.iter().enumerate() {
            let p = s.delay.map(|d| d.parts()[i]);
            a.set_label(&ms(p.map(|p| p.p50)));
            b.set_label(&ms(p.map(|p| p.p95)));
        }
    });
    page
}

fn card(page: &adw::PreferencesPage) -> gtk::Grid {
    let group = adw::PreferencesGroup::new();
    let frame = gtk::Box::builder().css_classes(["card"]).build();
    let grid = gtk::Grid::builder()
        .row_spacing(8)
        .column_spacing(14)
        .margin_top(14)
        .margin_bottom(14)
        .margin_start(16)
        .margin_end(16)
        .hexpand(true)
        .build();
    frame.append(&grid);
    group.add(&frame);
    page.add(&group);
    grid
}

fn cell(grid: &gtk::Grid, text: &str, col: i32, row: i32) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(if col == 0 { 0. } else { 1. })
        .hexpand(col == 0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    grid.attach(&label, col, row, 1, 1);
    label
}

fn history(samples: Rc<RefCell<Vec<f64>>>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder()
        .content_width(96)
        .content_height(28)
        .tooltip_text("Last 30 seconds of round-trip time")
        .css_classes(["accent"])
        .build();
    area.set_draw_func(move |area, cr, width, height| {
        let samples = samples.borrow();
        let max = samples.iter().copied().fold(50_f64, f64::max);
        cr.set_source_color(&area.color());
        cr.set_line_width(2.);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        cr.set_line_join(gtk::cairo::LineJoin::Round);
        for (i, &sample) in samples.iter().rev().enumerate() {
            let x = 1. + (width - 2) as f64 * (1. - i as f64 / 29.);
            let y = 1. + (height - 2) as f64 * (1. - sample / max);
            if i == 0 {
                cr.move_to(x, y);
            }
            cr.line_to(x, y);
        }
        let _ = cr.stroke();
    });
    area
}

fn connect_copy(
    model: &Rc<AppModel>,
    session: &Rc<Session>,
    button: &gtk::Button,
    row: &adw::ActionRow,
) {
    let (weak, row, rt) = (
        Rc::downgrade(session),
        row.downgrade(),
        model.runtime().clone(),
    );
    button.connect_clicked(move |button| {
        let (Some(session), Some(row)) = (weak.upgrade(), row.upgrade()) else {
            return;
        };
        if !button.is_sensitive() {
            return;
        }
        button.set_sensitive(false);
        row.set_title("Collecting…");
        let mut viewer = viewer(&session);
        let snapshot = stats::snapshot(&session);
        let machine = session.machine();
        let password = session.password();
        let task = rt.spawn(async move {
            viewer.os = format!(
                "{} ({})",
                glib::os_info("PRETTY_NAME").as_deref().unwrap_or("Linux"),
                std::env::consts::ARCH
            );
            viewer.names = vec![
                glib::host_name().to_string(),
                glib::user_name().to_string_lossy().into_owned(),
                glib::real_name().to_string_lossy().into_owned(),
            ];
            if let Some(short) = viewer.names[0]
                .split_once('.')
                .map(|(name, _)| name.to_owned())
            {
                viewer.names.push(short);
            }
            report::collect(viewer, snapshot, machine, password).await
        });
        let (row, button) = (row.downgrade(), button.downgrade());
        glib::spawn_future_local(async move {
            let result = task.await.ok().flatten();
            let (Some(row), Some(button)) = (row.upgrade(), button.upgrade()) else {
                return;
            };
            button.set_sensitive(true);
            if !row.is_mapped() {
                row.set_title("Session details for an AI chat");
                return;
            }
            match result {
                Some(report) => {
                    button.clipboard().set_text(&report.text);
                    row.set_title(if report.whole {
                        "Copied"
                    } else {
                        "Copied, without the host’s part"
                    });
                }
                None => row.set_title("Couldn’t collect the diagnostics"),
            }
        });
    });
}

fn viewer(session: &Session) -> Viewer {
    let widget = session.view.widget();
    let display = widget.display();
    let surface = widget.native().and_then(|n| n.surface());
    let window = surface
        .map(|surface| {
            let mut size = format!(
                "{} × {} at {}x",
                surface.width(),
                surface.height(),
                surface.scale()
            );
            if let Some(monitor) = display.monitor_at_surface(&surface) {
                let rect = monitor.geometry();
                size.push_str(&format!(", screen {} × {}", rect.width(), rect.height()));
            }
            size
        })
        .unwrap_or_else(|| "unknown".into());
    Viewer {
        at: glib::DateTime::now_utc()
            .and_then(|d| d.format_iso8601())
            .map(|s| s.to_string())
            .unwrap_or_default(),
        desktop: format!(
            "{} ({})",
            std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            display.type_().name()
        ),
        gpu: renderer(&display).unwrap_or_else(|| "unknown".into()),
        window,
        decoder: session.view.decoding().into(),
        ..Viewer::default()
    }
}

/// Query GTK's GL driver in a temporary context and restore the previous one.
fn renderer(display: &gdk::Display) -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};
    #[link(name = "EGL")]
    unsafe extern "C" {
        fn eglGetProcAddress(name: *const c_char) -> *const c_void;
    }
    type GetString = unsafe extern "C" fn(u32) -> *const c_char;
    let previous = gdk::GLContext::current();
    let context = display.create_gl_context().ok()?;
    context.realize().ok()?;
    context.make_current();
    // SAFETY: GL_RENDERER is a NUL-terminated string owned by the current
    // context. Copy it while the context is current, and check both pointers.
    let result = unsafe {
        let proc = eglGetProcAddress(c"glGetString".as_ptr());
        if proc.is_null() || gdk::GLContext::current().as_ref() != Some(&context) {
            None
        } else {
            let get = std::mem::transmute::<*const c_void, GetString>(proc);
            let s = get(glow::RENDERER);
            (!s.is_null()).then(|| CStr::from_ptr(s).to_string_lossy().into_owned())
        }
    };
    if let Some(previous) = previous {
        previous.make_current();
    } else {
        gdk::GLContext::clear_current();
    }
    result
}
