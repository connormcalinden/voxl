//! Run the app test binary under ./test-desktop.sh with --ignored ui::machine_view.
use super::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use voxl_client_core::library::{Library, Machine, MachineStore};
use voxl_client_core::secrets::{SecretError, SecretStore};

struct Locked(Uuid);

impl SecretStore for Locked {
    fn password(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        if id == self.0 {
            // An invalid header gives WrongPassword before opening a socket.
            Ok(Some("\n".into()))
        } else {
            Err(SecretError("Locked".into()))
        }
    }

    fn set_password(&self, _: &str, _: Uuid) -> Result<(), SecretError> {
        Err(SecretError("Can't save <test> & retry".into()))
    }
}

fn until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn find<T: IsA<gtk::Widget>>(widget: &gtk::Widget) -> Option<T> {
    let mut child = widget.first_child();
    while let Some(w) = child {
        if let Some(found) = w.clone().downcast::<T>().ok().or_else(|| find::<T>(&w)) {
            return Some(found);
        }
        child = w.next_sibling();
    }
    None
}

#[test]
#[ignore = "run only under ./test-desktop.sh"]
fn tabs_password_and_window_moves() {
    let root = std::env::var("VOXL_TEST_ROOT").expect("requires ./test-desktop.sh");
    adw::init().unwrap();
    let store = MachineStore::new(std::path::Path::new(&root).join("machines"));
    let mut library = Library::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [a, b] {
        library.machines.push(Machine {
            id,
            name: if id == b {
                "Workshop".repeat(30)
            } else {
                "A & B".into()
            },
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
    }
    library.tabs = vec![a, b];
    library.selected = Some(a);
    store.save(&library).unwrap();
    let model = AppModel::new(store, Arc::new(Locked(a)));
    let pages = stack(&model);
    model.restore();
    let session = model.session(a).unwrap();
    let view = session.view.widget();
    let window = gtk::Window::builder()
        .child(&pages)
        .default_width(640)
        .default_height(400)
        .build();
    window.present();
    until(|| window.is_active() && find::<gtk::PasswordEntry>(&pages).is_some());
    let entry = find::<gtk::PasswordEntry>(&pages).unwrap();
    let page = entry
        .ancestor(adw::StatusPage::static_type())
        .and_downcast::<adw::StatusPage>()
        .unwrap();
    assert!(gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|w| w.is_ancestor(&entry)));
    entry.set_text("test");
    model.select(b);
    assert!(!view.is_mapped());
    model.select(a);
    assert!(view.is_mapped() && entry.is_mapped() && !entry.text().is_empty());
    entry.emit_activate();
    until(|| {
        page.description()
            .is_some_and(|s| s.contains("&lt;test&gt; &amp;"))
    });
    assert!(entry.is_sensitive());

    // The destination updates first. The old window must not take the view back.
    let own = machine(&model, &session);
    model.expand(a);
    let other = gtk::Window::builder().child(&own).build();
    other.present();
    until(|| view.is_mapped());
    assert!(view.is_ancestor(&own) && entry.is_ancestor(&own));
    model.put_back(a);
    other.destroy();
    model.select(a);
    assert!(entry.is_mapped() && view.is_ancestor(&pages));

    // The source updates first. It may already have released the whole page.
    model.expand(a);
    let own = machine(&model, &session);
    assert!(view.is_ancestor(&own));
    drop(own);
    model.put_back(a);
    assert!(view.is_ancestor(&pages));
    model.close(a);
    model.expand(b);
    let empty = find::<adw::StatusPage>(&pages).unwrap();
    assert_eq!(empty.title(), "Open in Another Window");
    assert!(empty.measure(gtk::Orientation::Horizontal, -1).0 <= 640);
    model.close(b);
    assert_eq!(
        find::<adw::StatusPage>(&pages).unwrap().title(),
        "No Machines Open"
    );
    window.destroy();
}
