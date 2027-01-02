//! What the connection does, where the delay is, and "Copy for AI".

use crate::{model::AppModel, session::Session, stats};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::cell::RefCell;
use std::rc::Rc;
use voxl_client_core::report::{self, Sample, Viewer, ms};
use voxl_client_core::timing::Delay;

pub(super) fn page(model: &Rc<AppModel>, session: &Rc<Session>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Connection")
        .icon_name("network-transmit-receive-symbolic")
        .build();

    let metrics = card(&page);
    let samples = Rc::new(RefCell::new(Vec::<Sample>::new()));
    let status = field(&metrics, "Connection", 0);
    status.add_css_class("heading");
    let mut graphs = Vec::new();
    let mut graph_row = |name: &str, get: fn(&Sample) -> Option<f64>| {
        let row = graphs.len() as i32 + 1;
        cell(&metrics, name, 0, row);
        let graph = history(samples.clone(), get);
        metrics.attach(&graph, 1, row, 1, 1);
        graphs.push(graph);
        cell(&metrics, "—", 2, row)
    };
    let rtt = graph_row("Round trip", |s| s.rtt);
    let drawn = graph_row("Frames drawn", |s| Some(s.drawn as f64));
    let bitrate = graph_row("Video bitrate", |s| Some(s.mbps));
    let decoded = field(&metrics, "Decoded · limit", 4);
    let decoder = field(&metrics, "Decoder", 5);
    let route = field(&metrics, "Video over", 6);
    let jitter = field(&metrics, "RTT jitter · worst", 7);
    jitter.set_tooltip_text(Some("Mean change between successive round trips and the longest round trip in the last 30 seconds."));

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

    let video = card(&page);
    let resolution = field(&video, "Remote resolution", 0);
    let refresh = field(&video, "Screen refresh rate", 1);
    let encoder = field(&video, "Host encoder", 2);
    let codec = field(&video, "Codec · stripes", 3);
    let pipeline = field(&video, "Host pipeline · decode", 4);
    let queue = field(&video, "Decoder queue", 5);
    let skipped = field(&video, "Skipped stripe updates", 6);
    skipped.set_tooltip_text(Some("Updates discarded in the decoder or replaced before drawing. Several stripes can make up one frame."));
    let volume = field(&video, "Video received · peak", 7);
    volume.set_tooltip_text(Some("Video packets since connecting and the busiest one-second interval. Excludes audio, files and transport overhead."));
    let disconnects = field(&video, "Disconnects in this tab", 8);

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
        let live = session.state() == voxl_client_core::connection::ConnectionState::Connected;
        if live {
            status.set_label(&format!("{} · {}", s.state, s.uptime()));
        } else {
            status.set_label(&s.state);
        }
        disconnects.set_label(&s.disconnects.to_string());
        resolution.set_label(if s.resolution.is_empty() {
            "—"
        } else {
            &s.resolution
        });
        // Keep old readings in the report only, never on the live page.
        for (label, value) in [
            (&rtt, s.rtt()),
            (&drawn, format!("{} fps", s.drawn)),
            (&bitrate, s.bitrate()),
            (&decoded, format!("{} · {}", s.rate(), s.target_rate())),
            (&decoder, session.view.decoding().to_owned()),
            (&jitter, format!("{} · {}", ms(s.jitter), ms(s.worst_rtt))),
            (&refresh, s.refresh()),
            (
                &codec,
                format!("{} · {}", s.codec.as_deref().unwrap_or("—"), s.stripes),
            ),
            (&pipeline, format!("{} · {}", ms(s.pipeline), ms(s.decode))),
            (
                &queue,
                format!(
                    "{} {}",
                    s.queue,
                    if s.queue == 1 { "frame" } else { "frames" }
                ),
            ),
            (
                &skipped,
                format!(
                    "{} decoder · {} display",
                    s.skipped_decode(),
                    s.skipped_display
                ),
            ),
            (
                &volume,
                format!("{} · {:.2} Mbps", s.received(), s.peak_mbps),
            ),
            (&route, s.transport),
            (&encoder, s.encoder.unwrap_or_default()),
        ] {
            label.set_label(if live && !value.is_empty() {
                &value
            } else {
                "—"
            });
        }
        samples.replace(if live { s.history } else { Vec::new() });
        for graph in &graphs {
            graph.queue_draw();
        }
        for (i, (a, b)) in parts.iter().enumerate() {
            let p = s.delay.filter(|_| live).map(|d| d.parts()[i]);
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

fn field(grid: &gtk::Grid, name: &str, row: i32) -> gtk::Label {
    cell(grid, name, 0, row);
    let value = gtk::Label::builder()
        .xalign(1.)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    grid.attach(&value, 1, row, 2, 1);
    value
}

fn history(samples: Rc<RefCell<Vec<Sample>>>, get: fn(&Sample) -> Option<f64>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder()
        .content_width(130)
        .content_height(24)
        .tooltip_text("Last 30 seconds, scaled to the highest reading")
        .css_classes(["accent"])
        .build();
    area.set_draw_func(move |area, cr, width, height| {
        let samples = samples.borrow();
        let max = samples.iter().filter_map(get).fold(0.01_f64, f64::max);
        cr.set_source_color(&area.color());
        cr.set_line_width(2.);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        cr.set_line_join(gtk::cairo::LineJoin::Round);
        let mut previous = None;
        for (i, point) in samples.iter().rev().enumerate() {
            let Some(sample) = get(point) else {
                continue;
            };
            let x = 1. + (width - 2) as f64 * (1. - i as f64 / 29.);
            let y = 1. + (height - 2) as f64 * (1. - sample / max);
            // Pings can straddle second boundaries. Bridge a single empty
            // bucket, but leave longer interruptions visible.
            if previous.is_none_or(|last| i - last > 2) {
                cr.move_to(x, y);
            }
            cr.line_to(x, y);
            previous = Some(i);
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
