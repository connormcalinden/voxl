//! Run the test executable with test-desktop.sh and --ignored ui::overview.
use super::*;
use parking_lot::Mutex;
use std::{
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;
use voxl_client_core::{
    library::{Library, Machine, MachineStore},
    secrets::{SecretError, SecretStore},
};

#[derive(Default)]
struct Secrets(Mutex<Vec<Uuid>>);

impl SecretStore for Secrets {
    fn password(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        self.0.lock().push(id);
        // Stop here, before a network connection can be made.
        Err(SecretError("test".into()))
    }
    fn set_password(&self, _: &str, _: Uuid) -> Result<(), SecretError> {
        Ok(())
    }
}

#[track_caller]
fn until(condition: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < end, "timed out");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn input(args: &str) {
    assert!(
        Command::new("voxl-input")
            .args(args.split_whitespace())
            .status()
            .unwrap()
            .success()
    );
}

#[test]
#[ignore = "needs a private Wayland desktop and voxl-input"]
fn choose_and_cancel() {
    let dir = std::env::var("VOXL_TEST_ROOT").expect("run with test-desktop.sh");
    assert_eq!(std::env::var("HOME").as_deref(), Ok(dir.as_str()));
    adw::init().unwrap();
    let store = MachineStore::new(std::path::Path::new(&dir).join("overview"));
    let mut library = Library::default();
    for i in 0..60 {
        library.machines.push(Machine {
            id: Uuid::new_v4(),
            name: format!("Desktop {i}"),
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
    }
    let a = library.machines[2].id;
    let b = library.machines[1].id;
    let c = library.machines[0].id;
    library.tabs = vec![a, b];
    library.selected = Some(a);
    store.save(&library).unwrap();
    let secrets = Arc::new(Secrets::default());
    let model = AppModel::new(store, secrets.clone());
    model.restore();
    let desktop = model.selected().unwrap().view.widget().clone();
    let overlay = gtk::Overlay::builder().child(&desktop).build();
    let window = gtk::Window::builder()
        .child(&overlay)
        .default_width(640)
        .default_height(400)
        .build();
    // A new tab installs its capture controller as it maps. It must not see
    // repeats or even the release of the Return that opened it.
    let releases = Rc::new(RefCell::new(Vec::new()));
    let capture = gtk::EventControllerKey::new();
    capture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let seen = releases.clone();
    capture.connect_key_released(move |_, key, _, _| seen.borrow_mut().push(key));
    model.changed.connect(glib::clone!(
        #[weak]
        model,
        #[weak]
        window,
        #[weak]
        overlay,
        move |change| {
            if *change == ModelChange::Library
                && let Some(session) = model.session(c)
                && capture.widget().is_none()
            {
                overlay.set_child(Some(session.view.widget()));
                window.add_controller(capture.clone());
            }
        }
    ));
    let panel = super::overlay(&model).downcast::<gtk::Revealer>().unwrap();
    overlay.add_overlay(&panel);
    window.present();
    until(|| window.is_active() && secrets.0.lock().len() == 2);
    model.set_showing_all(true);
    until(|| panel.is_child_revealed());
    let scroll = panel.child().and_downcast::<gtk::ScrolledWindow>().unwrap();
    let viewport = scroll.child().and_downcast::<gtk::Viewport>().unwrap();
    let grid = viewport.child().and_downcast::<Tiles>().unwrap();
    until(|| grid.height() > scroll.height() && scroll.height() > 0);
    let first = grid.first_child().unwrap();
    let second = first.next_sibling().unwrap();
    let saved = second.next_sibling().unwrap();
    assert!(first.is_focus());
    // Nothing listens there, and asking it needs no password.
    until(|| saved.tooltip_text().as_deref() == Some("Desktop 0, voxl Not Running"));
    assert!(model.session(c).is_none());
    assert!(!secrets.0.lock().contains(&c));

    // An edited address keeps its ID but can't inherit the previous host's status.
    let mut edited = model.machine(c).unwrap();
    edited.url = "http://127.0.0.1:2".parse().unwrap();
    model.save(edited.clone(), None, |result| result.unwrap());
    until(|| model.machine(c).as_ref() == Some(&edited));
    assert_eq!(
        saved.tooltip_text().as_deref(),
        Some("Desktop 0, Not Connected")
    );
    grid.ask(&model);
    until(|| saved.tooltip_text().as_deref() == Some("Desktop 0, voxl Not Running"));

    model.expand(a);
    assert!(first.is_focus());
    assert!(first.tooltip_text().unwrap().starts_with("Desktop 2,"));
    model.put_back(a);
    model.select(a);
    input("key 106");
    until(|| second.is_focus());
    input("key 1");
    until(|| !model.is_showing_all());
    assert_eq!(model.selected().unwrap().id, a);
    assert!(desktop.is_focus());

    // Escape returns to a machine in a window of its own.
    model.expand(b);
    let own = gtk::Window::builder()
        .child(model.session(b).unwrap().view.widget())
        .build();
    own.present();
    until(|| own.is_active());
    window.present();
    model.set_showing_all(true);
    until(|| window.is_active());
    assert!(
        grid.first_child()
            .unwrap()
            .next_sibling()
            .unwrap()
            .is_focus()
    );
    input("key 1");
    until(|| !model.is_showing_all() && own.is_active());
    own.close();
    until(|| window.is_active());

    // Reopen while the fade is still running. Closing a tab keeps its tile.
    model.set_showing_all(true);
    model.close(b);
    assert!(grid.first_child().unwrap().is_focus());
    assert_eq!(
        grid.first_child()
            .unwrap()
            .next_sibling()
            .unwrap()
            .tooltip_text()
            .as_deref(),
        Some("Desktop 0, voxl Not Running")
    );
    input("key 108 key 108 key 108 key 108");
    until(|| scroll.vadjustment().value() > 0.0);
    input("key 1");
    until(|| !model.is_showing_all());
    gtk::Settings::default()
        .unwrap()
        .set_gtk_enable_animations(false);
    model.set_showing_all(true);
    until(|| panel.is_child_revealed());
    input("key 106 key 28");
    until(|| !model.is_showing_all() && secrets.0.lock().contains(&c));
    input("key 30");
    until(|| !releases.borrow().is_empty());
    assert_eq!(&*releases.borrow(), &[gdk::Key::a]);
    assert_eq!(model.selected().unwrap().id, c);
    assert_eq!(secrets.0.lock().len(), 3);
    model.set_showing_all(true);
    window.close();
    until(|| !model.is_showing_all());
}
