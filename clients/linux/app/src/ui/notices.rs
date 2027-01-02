//! Short notices over a machine's picture. Mirrors Files/TransferNotice.swift and MachineView.swift.

use crate::camera::CameraChange;
use crate::display::DisplayChange;
use crate::mic::MicrophoneChange;
use crate::model::{AppModel, ModelChange};
use crate::session::Session;
use crate::transfers::{Direction, Notice, Phase, Transfers};
use gtk::{Align, gio, glib, pango, prelude::*};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use voxl_client_core::files::TransferMeter;

// The buttons must take clicks. All the space around them belongs to the picture.
mod imp {
    use gtk::{glib, subclass::prelude::*};

    #[derive(Default)]
    pub struct Notices;

    #[glib::object_subclass]
    impl ObjectSubclass for Notices {
        const NAME: &'static str = "VoxlNotices";
        type Type = super::Notices;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for Notices {}
    impl BoxImpl for Notices {}
    impl WidgetImpl for Notices {
        fn contains(&self, _: f64, _: f64) -> bool {
            false
        }
    }
}

glib::wrapper! {
    pub struct Notices(ObjectSubclass<imp::Notices>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

pub fn overlay(model: &Rc<AppModel>, session: &Rc<Session>) -> gtk::Widget {
    let layer: Notices = glib::Object::new();
    layer.set_orientation(gtk::Orientation::Vertical);
    let mic = capsule(Align::Start);
    mic.set_can_target(false);
    devices(&mic, model);
    layer.append(&mic);
    let sharpen = capsule(Align::Start);
    sharpen.set_can_target(false);
    layer.append(&sharpen);
    // The microphone owns this spot for the duration of its notice.
    let row = sharpen.downgrade();
    mic.connect_visible_notify(move |mic| {
        if mic.is_visible()
            && let Some(row) = row.upgrade()
        {
            row.set_visible(false);
        }
    });
    let (mic, row) = (mic.downgrade(), sharpen.downgrade());
    session.view.on_sharpening_change(&sharpen, move |on| {
        let Some(row) = row.upgrade() else { return };
        if mic.upgrade().is_some_and(|mic| mic.is_visible()) {
            return;
        }
        clear(&row);
        let icon = gtk::Image::from_icon_name("video-display-symbolic");
        row.append(&icon);
        let state = if on { "on" } else { "off" };
        row.append(&label(&format!("Upscale sharpening {state}"), 1));
        row.set_visible(true);
        // A subsequent toggle replaces this icon and owns its own timer.
        let icon = icon.downgrade();
        glib::timeout_add_local_once(Duration::from_secs(2), move || {
            if let Some(row) = icon.upgrade().and_then(|i| i.parent()) {
                row.set_visible(false);
            }
        });
    });
    let problem = capsule(Align::Start);
    problem.set_can_target(false);
    display(&problem, session);
    layer.append(&problem);
    let back = capsule(Align::Start);
    resume(&back, model, session);
    layer.append(&back);
    let bottom = capsule(Align::End);
    layer.append(&bottom);
    watch(&bottom, &session.transfers, Some(model));
    layer.upcast()
}

fn capsule(align: Align) -> gtk::Box {
    gtk::Box::builder()
        .spacing(10)
        .visible(false)
        .vexpand(true)
        .valign(align)
        .halign(Align::Center)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .css_classes(["osd", "toolbar"])
        .build()
}

/// A compact download notice for the Files panel. Hides itself when idle.
pub fn downloads(transfers: &Rc<Transfers>) -> gtk::Widget {
    let row = gtk::Box::builder()
        .spacing(8)
        .margin_start(12)
        .margin_end(12)
        .margin_top(8)
        .build();
    watch(&row, transfers, None);
    row.upcast()
}

fn watch(row: &gtk::Box, transfers: &Rc<Transfers>, model: Option<&Rc<AppModel>>) {
    let compact = model.is_none();
    let model = model.map(Rc::downgrade);
    let refresh = glib::clone!(
        #[weak]
        row,
        #[weak]
        transfers,
        #[strong]
        model,
        move || {
            clear(&row);
            if !compact && let Some(hint) = transfers.hint() {
                row.set_can_target(false);
                row.append(&label(&hint, 2));
                row.set_visible(true);
                return;
            }
            row.set_can_target(true);
            let direction = if compact {
                Some(Direction::Download)
            } else {
                model
                    .as_ref()
                    .and_then(|m| m.upgrade())
                    .filter(|m| m.is_showing_files())
                    .map(|_| Direction::Upload)
            };
            let job = transfers.current(direction);
            row.set_visible(job.is_some());
            if let Some(job) = job {
                transfer(&row, &transfers, job, compact);
            }
        }
    );
    refresh();
    if let Some(model) = model.and_then(|m| m.upgrade()) {
        let update = refresh.clone();
        let listener = model.changed.connect(move |change| {
            if *change == ModelChange::Files {
                update();
            }
        });
        row.connect_destroy(glib::clone!(
            #[weak]
            model,
            move |_| model.changed.disconnect(listener)
        ));
    }
    let listener = transfers.changed.connect(move |_| refresh());
    row.connect_destroy(glib::clone!(
        #[weak]
        transfers,
        move |_| transfers.changed.disconnect(listener)
    ));
}

fn clear(row: &gtk::Box) {
    while let Some(child) = row.first_child() {
        row.remove(&child);
    }
}

fn label(message: &str, lines: i32) -> gtk::Label {
    gtk::Label::builder()
        .label(message)
        .xalign(0.)
        .hexpand(true)
        .max_width_chars(52)
        .lines(lines)
        .wrap(lines > 1)
        .wrap_mode(pango::WrapMode::WordChar)
        .ellipsize(if lines == 1 {
            pango::EllipsizeMode::Middle
        } else {
            pango::EllipsizeMode::End
        })
        .build()
}

fn transfer(row: &gtk::Box, transfers: &Rc<Transfers>, job: Notice, compact: bool) {
    // Keep the side panel at its usual width as progress and messages change.
    // The label expands into the spare space and wraps there.
    let label = |text: &str, lines| {
        let label = label(text, lines);
        if compact {
            label.set_max_width_chars(24);
        }
        label.set_tooltip_text(Some(text));
        label
    };
    let active = job.phase.active();
    let icon = match job.phase {
        Phase::Done(..) | Phase::Staged(_) => "object-select-symbolic",
        Phase::Failed(_) => "dialog-warning-symbolic",
        _ if job.direction == Direction::Upload => "go-up-symbolic",
        _ => "go-down-symbolic",
    };
    row.append(&gtk::Image::from_icon_name(icon));
    match job.phase {
        Phase::Waiting | Phase::Running(_) => {
            let title = label(&job.title, 1);
            if let Phase::Running(meter) = job.phase {
                if compact {
                    let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    details.append(&title);
                    let status = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    progress(&status, meter, true);
                    details.append(&status);
                    row.append(&details);
                } else {
                    row.append(&title);
                    progress(row, meter, false);
                }
            } else {
                row.append(&title);
                row.append(&gtk::Spinner::builder().spinning(true).build());
            }
        }
        Phase::Staged(_) => row.append(&label("Ready to copy.", 1)),
        Phase::Done(message, file) => {
            row.append(&label(&message, 3));
            if let Some(path) = file {
                let show = gtk::Button::builder()
                    .icon_name("folder-open-symbolic")
                    .focus_on_click(false)
                    .tooltip_text("Show in Folder")
                    .css_classes(["flat"])
                    .build();
                show.connect_clicked(move |button| {
                    let window = button.root().and_downcast::<gtk::Window>();
                    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
                    launcher.open_containing_folder(
                        window.as_ref(),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                });
                row.append(&show);
            }
        }
        Phase::Failed(message) => row.append(&label(&message, 4)),
    }
    let close = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text(if active { "Cancel" } else { "Dismiss" })
        .focus_on_click(false)
        .css_classes(["flat", "circular"])
        .build();
    close.connect_clicked(glib::clone!(
        #[weak]
        transfers,
        move |_| transfers.cancel(job.id)
    ));
    row.append(&close);
}

/// Sample the shared meter four times a second, however fast the bytes arrive.
fn progress(row: &gtk::Box, meter: TransferMeter, compact: bool) {
    let bar = gtk::ProgressBar::builder()
        .width_request(110)
        .hexpand(compact)
        .valign(Align::Center)
        .build();
    let spinner = gtk::Spinner::new();
    let text = gtk::Label::builder()
        .css_classes(["dim-label", "numeric"])
        .build();
    row.append(&bar);
    row.append(&spinner);
    row.append(&text);
    let tick = glib::clone!(
        #[weak]
        bar,
        #[weak]
        spinner,
        #[weak]
        text,
        #[upgrade_or]
        glib::ControlFlow::Break,
        move || {
            let known = meter.fraction().zip(meter.total());
            bar.set_visible(known.is_some());
            spinner.set_visible(known.is_none());
            spinner.set_spinning(known.is_none());
            if let Some((fraction, total)) = known {
                bar.set_fraction(fraction);
                let percent = (fraction * 100.) as u32;
                text.set_label(&if compact {
                    format!("{percent}%")
                } else {
                    format!("{percent}% of {}", glib::format_size(total))
                });
            } else {
                text.set_label(&glib::format_size(meter.done()));
            }
            glib::ControlFlow::Continue
        }
    );
    let _ = tick();
    glib::timeout_add_local(Duration::from_millis(250), tick);
}

/// The microphone and the camera share one spot; the later news stays.
fn devices(row: &gtk::Box, model: &Rc<AppModel>) {
    let generation = Rc::new(Cell::new(0_u64));
    let show = glib::clone!(
        #[weak]
        row,
        move |name: &str, icons: [&str; 2], on: bool, reason: Option<&str>| {
            let message = match (on, reason) {
                (true, _) => format!("{name} on"),
                (_, Some(reason)) => format!("{name} off: {reason}"),
                _ => format!("{name} off"),
            };
            let seconds = if reason.is_some() { 5 } else { 2 };
            say(
                &row,
                &generation,
                icons[usize::from(!on)],
                &message,
                seconds,
            );
        }
    );
    let camera = show.clone();
    let mic = model.microphone.changed.connect(move |change| {
        let (on, reason) = match change {
            MicrophoneChange::On => (true, None),
            MicrophoneChange::Off(reason) => (false, reason.as_deref()),
            MicrophoneChange::Problem(_) | MicrophoneChange::PendingChanged => return,
        };
        let icons = [
            "audio-input-microphone-symbolic",
            "microphone-sensitivity-muted-symbolic",
        ];
        show("Microphone", icons, on, reason);
    });
    let camera = model.camera.changed.connect(move |change| {
        let (on, reason) = match change {
            CameraChange::On => (true, None),
            CameraChange::Off(reason) => (false, reason.as_deref()),
            CameraChange::Problem(_) | CameraChange::Updated => return,
        };
        let icons = ["camera-web-symbolic", "camera-disabled-symbolic"];
        camera("Camera", icons, on, reason);
    });
    row.connect_destroy(glib::clone!(
        #[weak]
        model,
        move |_| {
            model.microphone.changed.disconnect(mic);
            model.camera.changed.disconnect(camera);
        }
    ));
}

/// The camera and microphone go off with the connection, and only the user turns them on.
fn resume(row: &gtk::Box, model: &Rc<AppModel>, session: &Rc<Session>) {
    let text = label("", 2);
    row.append(&text);
    let on = gtk::Button::with_label("Resume");
    on.add_css_class("suggested-action");
    let off = gtk::Button::with_label("Keep Off");
    row.append(&on);
    row.append(&off);
    let id = session.id;
    let update = glib::clone!(
        #[weak]
        row,
        #[weak]
        text,
        #[weak]
        model,
        #[weak]
        session,
        move || {
            let camera = session.takes_camera() && model.camera.was_sharing(id);
            let mic = session.takes_microphone() && model.microphone.was_sharing(id);
            let what = match (camera, mic) {
                (true, true) => "Camera and microphone",
                (true, false) => "Camera",
                _ => "Microphone",
            };
            text.set_label(&format!("Reconnected. {what} off."));
            row.set_visible((camera || mic) && session.is_live());
        }
    );
    on.connect_clicked(glib::clone!(
        #[weak]
        model,
        #[weak]
        session,
        #[strong]
        update,
        move |_| {
            if session.takes_camera() {
                model.camera.resume(&session);
            }
            if session.takes_microphone() {
                model.microphone.resume(&session);
            }
            update();
            session.view.widget().grab_focus();
        }
    ));
    off.connect_clicked(glib::clone!(
        #[weak]
        model,
        #[weak]
        session,
        #[strong]
        update,
        move |_| {
            model.camera.keep_off(id);
            model.microphone.keep_off(id);
            update();
            session.view.widget().grab_focus();
        }
    ));
    let (a, b) = (update.clone(), update.clone());
    let changes = model.changed.connect(move |change| {
        if *change == ModelChange::Session(id) {
            update();
        }
    });
    let camera = model.camera.changed.connect(move |_| a());
    let mic = model.microphone.changed.connect(move |_| b());
    row.connect_destroy(glib::clone!(
        #[weak]
        model,
        move |_| {
            model.changed.disconnect(changes);
            model.camera.changed.disconnect(camera);
            model.microphone.changed.disconnect(mic);
        }
    ));
}

/// What went wrong with this machine's displays.
fn display(row: &gtk::Box, session: &Rc<Session>) {
    let generation = Rc::new(Cell::new(0_u64));
    let listener = session.display.changed.connect(glib::clone!(
        #[weak]
        row,
        move |change| {
            if let DisplayChange::Problem(why) = change {
                say(&row, &generation, "video-display-symbolic", why, 6);
            }
        }
    ));
    let session = Rc::downgrade(session);
    row.connect_destroy(move |_| {
        if let Some(session) = session.upgrade() {
            session.display.changed.disconnect(listener);
        }
    });
}

fn say(row: &gtk::Box, generation: &Rc<Cell<u64>>, icon: &str, message: &str, seconds: u64) {
    clear(row);
    row.append(&gtk::Image::from_icon_name(icon));
    row.append(&label(message, 3));
    row.set_visible(true);
    let id = generation.get() + 1;
    generation.set(id);
    glib::timeout_add_local_once(
        Duration::from_secs(seconds),
        glib::clone!(
            #[weak]
            row,
            #[strong]
            generation,
            move || {
                if generation.get() == id {
                    row.set_visible(false);
                }
            }
        ),
    );
}
