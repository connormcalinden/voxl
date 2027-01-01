//! Camera and microphone. A local test has no uplink and lives only while
//! the devices page is on screen. A share belongs to the session instead.
use crate::{camera, model::AppModel, session::Session, settings};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

struct Device {
    camera: bool,
    model: Rc<AppModel>,
    session: Rc<Session>,
    group: adw::PreferencesGroup,
    chooser: adw::ComboRow,
    choices: RefCell<Vec<Option<String>>>,
    test: gtk::Button,
    share: gtk::Button,
    state: adw::ActionRow,
}

impl Device {
    fn new(
        page: &adw::PreferencesPage,
        model: &Rc<AppModel>,
        session: &Rc<Session>,
        camera: bool,
    ) -> Rc<Self> {
        let group = adw::PreferencesGroup::builder()
            .title(if camera { "Camera" } else { "Microphone" })
            .build();
        page.add(&group);
        let chooser = adw::ComboRow::builder()
            .title("Device")
            .use_markup(false)
            .build();
        group.add(&chooser);
        let this = Rc::new(Self {
            camera,
            model: model.clone(),
            session: session.clone(),
            group,
            chooser,
            choices: RefCell::default(),
            test: gtk::Button::builder()
                .label("Test on this computer")
                .valign(gtk::Align::Center)
                .build(),
            share: gtk::Button::builder()
                .label("Share")
                .valign(gtk::Align::Center)
                .build(),
            state: adw::ActionRow::builder().title("Off").build(),
        });
        let weak = Rc::downgrade(&this);
        this.chooser.connect_selected_notify(move |row| {
            let Some(d) = weak.upgrade() else { return };
            let Some(name) = d.choices.borrow().get(row.selected() as usize).cloned() else {
                return;
            };
            settings::change_session(|s| {
                if d.camera {
                    s.camera = name
                } else {
                    s.microphone = name
                }
            });
            d.restart();
        });
        let weak = Rc::downgrade(&this);
        this.test.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.test();
                d.refresh();
            }
        });
        let weak = Rc::downgrade(&this);
        this.share.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.toggle();
                d.refresh();
            }
        });
        this.state.add_suffix(&this.test);
        this.state.add_suffix(&this.share);
        this
    }

    fn fill(&self, devices: Vec<(String, String)>, preferred: Option<String>) {
        self.choices.borrow_mut().clear();
        let mut names = vec![None];
        let labels = gtk::StringList::new(&["System default"]);
        for (name, label) in devices {
            names.push(Some(name));
            labels.append(&label);
        }
        let index = names
            .iter()
            .position(|n| n == &preferred)
            .unwrap_or_else(|| {
                labels.append(if self.camera {
                    "Saved camera unavailable"
                } else {
                    "Saved microphone unavailable · using default"
                });
                names.push(preferred);
                names.len() - 1
            });
        self.chooser.set_model(Some(&labels));
        self.chooser.set_selected(index as u32);
        *self.choices.borrow_mut() = names;
    }
    fn toggle(&self) {
        if self.camera {
            self.model.camera.toggle(&self.session)
        } else {
            self.model.microphone.toggle(&self.session)
        }
    }
    fn test(&self) {
        if self.camera {
            self.model.camera.test(&self.session)
        } else {
            self.model.microphone.test(&self.session)
        }
    }
    fn testing(&self) -> bool {
        if self.camera {
            self.model.camera.testing(self.session.id)
        } else {
            self.model.microphone.testing(self.session.id)
        }
    }
    fn stop_test(&self) {
        if self.testing() {
            if self.camera {
                self.model.camera.stop()
            } else {
                self.model.microphone.stop()
            }
        }
    }
    fn restart(&self) {
        if self.testing() {
            self.stop_test();
            self.test()
        } else if self.sharing() {
            self.toggle();
            self.toggle()
        }
    }
    fn sharing(&self) -> bool {
        let owner = if self.camera {
            self.model.camera.user()
        } else {
            self.model.microphone.user()
        };
        owner == Some(self.session.id)
    }

    fn refresh(&self) -> bool {
        let (available, owner, on, used) = if self.camera {
            let c = &self.model.camera;
            (
                self.session.takes_camera(),
                c.user(),
                c.sending_to(),
                Some(c.used()),
            )
        } else {
            let m = &self.model.microphone;
            (
                self.session.takes_microphone(),
                m.user(),
                m.sending_to(),
                m.used(),
            )
        };
        self.group.set_visible(available);
        if !available {
            return false;
        }
        let testing = self.testing();
        let sharing = self.sharing();
        let status = if testing {
            "Local test only"
        } else if !sharing {
            "Off"
        } else if on.is_none() {
            "Starting…"
        } else {
            match used {
                Some(true) => "In use by an app",
                Some(false) => "Ready · no app using it",
                None => "Sharing",
            }
        };
        self.state.set_title(status);
        self.test.set_visible(owner.is_none());
        self.test.set_label(if testing {
            "Stop test"
        } else {
            "Test on this computer"
        });
        self.share.set_label(if sharing {
            if on.is_some() { "Stop" } else { "Cancel" }
        } else {
            "Share"
        });
        self.share.set_css_classes(&[if sharing {
            "destructive-action"
        } else {
            "suggested-action"
        }]);
        testing || sharing
    }
}

pub(super) fn page(model: &Rc<AppModel>, session: &Rc<Session>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Devices")
        .icon_name("camera-web-symbolic")
        .build();
    let camera = Device::new(&page, model, session, true);
    let resolution = adw::ComboRow::builder()
        .title("Resolution")
        .model(&gtk::StringList::new(&["480p", "720p", "1080p"]))
        .selected(match settings::session().camera_height {
            480 => 0,
            1080 => 2,
            _ => 1,
        })
        .build();
    let weak = Rc::downgrade(&camera);
    resolution.connect_selected_notify(move |row| {
        if let Some(camera) = weak.upgrade() {
            let height = match row.selected() {
                0 => 480,
                2 => 1080,
                _ => 720,
            };
            settings::change_session(|s| s.camera_height = height);
            camera.restart();
        }
    });
    camera.group.add(&resolution);
    camera.group.add(&camera.state);
    let picture = gtk::Picture::builder()
        .height_request(162)
        .can_shrink(true)
        .visible(false)
        .build();
    camera.group.add(&picture);
    let mic = Device::new(&page, model, session, false);
    mic.group.add(&mic.state);
    let meter = gtk::LevelBar::builder()
        .min_value(0.)
        .max_value(1.)
        .margin_top(8)
        .build();
    meter.update_property(&[gtk::accessible::Property::Label("Microphone level")]);
    mic.group.add(&meter);
    let missing = adw::PreferencesGroup::new();
    page.add(&missing);

    let timer = Rc::new(Cell::new(None::<glib::SourceId>));
    let (timeout, c, m, p) = (timer.clone(), camera.clone(), mic.clone(), picture.clone());
    page.connect_unmap(move |_| {
        if let Some(id) = timeout.take() {
            id.remove()
        }
        c.stop_test();
        m.stop_test();
        p.set_paintable(gdk::Paintable::NONE);
    });
    let refresh = Rc::new(move |c: &Device, m: &Device| {
        let session = &c.session;
        let a = session.takes_camera();
        let b = session.takes_microphone();
        missing.set_visible(!a || !b);
        missing.set_description(Some(match (a, b) {
            (true, false) => "This machine doesn’t accept a microphone.",
            (false, true) => "This machine doesn’t accept a camera.",
            _ if session.hello().is_some_and(|h| h.read_only) => {
                "Camera and microphone sharing are unavailable in a read-only session."
            }
            _ => "Camera and microphone sharing are unavailable on this machine.",
        }));
        resolution.set_visible(
            session
                .hello()
                .and_then(|h| h.camera)
                .is_some_and(|f| f.flexible),
        );
        let active = c.refresh();
        if active && let Some(image) = c.model.camera.preview(session.id) {
            let tex = gdk::MemoryTexture::new(
                image.width,
                image.height,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(image.pixels),
                image.width as usize * 4,
            );
            picture.set_paintable(Some(&tex));
        }
        if !active {
            picture.set_paintable(gdk::Paintable::NONE)
        }
        picture.set_visible(active && picture.paintable().is_some());
        let active = m.refresh();
        meter.set_visible(active);
        if active {
            meter.set_value(m.model.microphone.level().sqrt())
        }
    });
    page.connect_map(move |_| {
        refresh(&camera, &mic);
        let (c, m, update) = (camera.clone(), mic.clone(), refresh.clone());
        timer.set(Some(glib::timeout_add_local(
            Duration::from_millis(100),
            move || {
                update(&c, &m);
                glib::ControlFlow::Continue
            },
        )));
        let (c, m) = (Rc::downgrade(&camera), Rc::downgrade(&mic));
        glib::spawn_future_local(async move {
            let list = gtk::gio::spawn_blocking(camera::sources)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            if let (Some(c), Some(m)) = (c.upgrade(), m.upgrade()) {
                let saved = settings::session();
                c.fill(list.cameras, saved.camera);
                m.fill(list.microphones, saved.microphone);
            }
        });
    });
    page
}
