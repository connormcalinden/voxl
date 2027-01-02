//! Run the test binary under test-desktop.sh with --ignored ui::window.
use super::*;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use voxl_client_core::{
    library::{Library, Machine},
    secrets::{SecretError, SecretStore},
};

struct Locked;

impl SecretStore for Locked {
    fn password(&self, _: Uuid) -> Result<Option<String>, SecretError> {
        // No connections in this test.
        Err(SecretError("Locked".into()))
    }
    fn set_password(&self, _: &str, _: Uuid) -> Result<(), SecretError> {
        unreachable!()
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires a private desktop and D-Bus session"]
fn selection_visibility_and_window_moves() {
    let root = std::env::var("VOXL_TEST_ROOT").expect("run under test-desktop.sh");
    assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
    adw::init().expect("private display");
    let app = adw::Application::builder()
        .application_id(crate::APP_ID)
        .build();
    app.register(gio::Cancellable::NONE).expect("private bus");
    let store = MachineStore::new(settings::directory());
    let mut library = Library::default();
    for name in ["One", "Two"] {
        let id = Uuid::new_v4();
        library.tabs.push(id);
        library.machines.push(Machine {
            id,
            name: name.into(),
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
    }
    library.selected = Some(library.tabs[0]);
    store.save(&library).expect("test machines");
    let model = AppModel::new(store, Arc::new(Locked));
    settings::set_reopen_tabs(true);
    let windows = Windows::open(&app, model.clone());
    let main = &windows.main.win;
    let tabs = model.tabs();
    let (one, two) = (&tabs[0], &tabs[1]);
    wait_for("main window", || main.is_active() && one.is_visible());
    // GDK can lose the monitor object before it sends the leave signal.
    main.surface()
        .expect("mapped surface")
        .emit_by_name::<()>("leave-monitor", &[&None::<gdk::Monitor>]);
    assert!(!two.is_visible());
    assert_eq!(main.default_size(), (1200, 748));
    wait_for("initial layout", || windows.main.row.width() > 1000);
    let start = Instant::now();
    wait_for("size allocated", || start.elapsed().as_millis() > 250);
    main.set_default_size(960, 610);
    wait_for("resized", || main.width() == 960);
    main.fullscreen();
    wait_for("main full screen", || main.is_fullscreen());
    assert!(!windows.main.row.has_css_class("voxl-frame"));
    wait_for("hidden edge reaches the desktop", || {
        main.pick(400.0, 0.0, gtk::PickFlags::DEFAULT)
            .is_some_and(|hit| hit.is_ancestor(&windows.main.row))
    });
    main.unfullscreen();
    wait_for("restored size", || {
        !main.is_fullscreen() && main.width() == 960
    });
    assert!(windows.main.row.has_css_class("voxl-frame"));
    geometry::save(&windows.main);
    geometry::flush();
    let restored = adw::ApplicationWindow::new(&app);
    geometry::restore(&restored, false);
    assert_eq!(restored.default_size(), (960, 610));
    restored.destroy();
    assert!(!main.is_action_enabled("tab-3"));
    assert!(!main.is_action_enabled("microphone"));
    for (action, _) in SHORTCUTS {
        assert!(!app.accels_for_action(action).is_empty(), "{action}");
    }
    WidgetExt::activate_action(main, "win.tab-2", None).unwrap();
    assert_eq!(main.title().as_deref(), Some("Two"));
    assert!(!one.is_visible() && two.is_visible());
    app.activate_action("overview", None);
    assert!(model.is_showing_all());
    assert!(!main.is_action_enabled("expand"));
    assert!(!two.is_visible());
    let tile = GtkWindowExt::focus(main).expect("focused tile");
    WidgetExt::activate_action(main, "win.switcher", None).unwrap();
    wait_for("switcher", || {
        GtkWindowExt::focus(main)
            .is_some_and(|w| w.is_mapped() && w.ancestor(gtk::SearchEntry::static_type()).is_some())
    });
    GtkWindowExt::focus(main)
        .and_then(|w| w.ancestor(gtk::Popover::static_type()))
        .and_downcast::<gtk::Popover>()
        .expect("switcher menu")
        .popdown();
    wait_for("return to grid", || {
        tile.is_focus() && model.is_showing_all()
    });
    GtkWindowExt::set_focus(main, gtk::Widget::NONE);
    WidgetExt::activate_action(main, "win.about", None).unwrap();
    wait_for("about", || main.visible_dialog().is_some());
    main.visible_dialog().unwrap().force_close();
    wait_for("dialog returns to grid", || {
        main.visible_dialog().is_none() && tile.is_focus() && model.is_showing_all()
    });
    WidgetExt::activate_action(main, "win.updates", None).unwrap();
    wait_for("update dialog", || main.visible_dialog().is_some());
    let updates = main
        .visible_dialog()
        .unwrap()
        .downcast::<adw::AlertDialog>()
        .unwrap();
    wait_for("update status", || !updates.body().starts_with("Reading"));
    let controls = updates.extra_child().unwrap();
    // An installed test binary uses a fake helper inside the private desktop.
    if std::env::current_exe().unwrap().parent()
        == Some(std::path::Path::new(&root).join(".local/bin").as_path())
    {
        let toggle = controls
            .last_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        let apply = controls
            .first_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert!(updates.body().contains("updates are off"));
        toggle.emit_clicked();
        wait_for("enabled", || updates.body().contains("every three hours"));
        toggle.emit_clicked();
        wait_for("disabled", || updates.body().contains("updates are off"));
        apply.emit_clicked();
        wait_for("upgrade", || updates.body().contains("Quit and reopen"));
    } else {
        assert!(updates.body().contains("CachyOS package"));
        assert!(!controls.is_visible());
    }
    updates.force_close();
    wait_for("updates dismissed", || {
        main.visible_dialog().is_none() && tile.is_focus()
    });
    app.activate_action("show-machine", Some(&two.id.to_string().to_variant()));
    assert!(two.is_visible());
    WidgetExt::activate_action(main, "win.expand", None).unwrap();
    let own = windows.own.borrow()[&two.id].clone();
    wait_for("full screen", || {
        own.win.is_fullscreen() && two.is_visible()
    });
    assert!(two.view.widget().is_ancestor(&own.win));
    assert!(!own.win.is_action_enabled("switcher"));
    assert!(own.win.is_action_enabled("tab-1"));
    assert!(!own.win.is_action_enabled("tab-2"));
    assert_eq!(own.tab_menu.n_items(), 1);
    WidgetExt::activate_action(&own.win, "win.overview", None).unwrap();
    wait_for("grid from own window", || {
        main.is_active() && model.is_showing_all()
    });
    assert!(!one.input.is_enabled() && !two.input.is_enabled());
    WidgetExt::activate_action(main, "win.overview", None).unwrap();
    wait_for("toggle to origin", || {
        own.win.is_active() && !model.is_showing_all()
    });
    WidgetExt::activate_action(&own.win, "win.overview", None).unwrap();
    wait_for("grid again", || main.is_active() && model.is_showing_all());
    own.present();
    wait_for("focus ends grid", || {
        own.win.is_active() && !model.is_showing_all()
    });
    assert!(one.input.is_enabled() && two.input.is_enabled());
    own.win.close();
    wait_for("preserved selection", || {
        main.is_active() && one.is_visible()
    });
    assert!(Rc::ptr_eq(&model.selected().unwrap(), one));
    assert!(!two.is_visible());
    assert!(two.view.widget().is_ancestor(main));

    model.expand(two.id);
    let own = windows.own.borrow()[&two.id].clone();
    wait_for("expanded again", || own.win.is_active());
    WidgetExt::activate_action(&own.win, "win.expand", None).unwrap();
    wait_for("return to tab", || main.is_active() && two.is_visible());
    assert!(windows.own.borrow().is_empty());
    assert!(Rc::ptr_eq(&model.selected().unwrap(), two));
    assert!(two.view.widget().is_ancestor(main));
    main.set_visible(false);
    assert!(!one.is_visible() && !two.is_visible());
    for name in ["next-tab", "previous-tab", "expand", "edit", "close-tab"] {
        assert!(!main.is_action_enabled(name), "{name}");
    }
    assert!(main.is_action_enabled("tab-1") && main.is_action_enabled("overview"));
    activate(&app);
    wait_for("second launch", || two.is_visible());
    assert!(Rc::ptr_eq(&model.selected().unwrap(), two));
    // Removing the only visible window must not strand the app without a tray.
    model.expand(two.id);
    wait_for("own window", || {
        windows.own.borrow()[&two.id].win.is_active()
    });
    app.activate_action("add", None);
    wait_for("editor", || main.visible_dialog().is_some());
    assert!(!app.is_action_enabled("overview"));
    assert!(
        !windows.own.borrow()[&two.id]
            .win
            .is_action_enabled("overview")
    );
    app.activate_action("add", None);
    main.visible_dialog().unwrap().force_close();
    wait_for("editor dismissed", || main.visible_dialog().is_none());
    assert!(app.is_action_enabled("overview"));
    main.close();
    assert!(!main.is_visible() && !one.is_visible());
    model.close(two.id);
    wait_for("remaining tab", || main.is_active() && one.is_visible());
    // Closing the last tab leaves every machine to choose from, with nothing open.
    let id = one.id;
    WidgetExt::activate_action(main, "win.close-tab", None).unwrap();
    wait_for("home", || main.is_visible() && model.is_showing_all());
    assert!(model.tab_order().is_empty() && model.selected().is_none());
    let _ = WidgetExt::activate_action(main, "overview.cancel", None);
    main.set_visible(false);
    app.activate_action("show", None);
    wait_for("home again", || {
        main.is_active() && model.is_showing_all() && GtkWindowExt::focus(main).is_some()
    });
    app.activate_action("show-machine", Some(&id.to_string().to_variant()));
    wait_for("opened from home", || {
        !model.is_showing_all()
            && model
                .selected()
                .is_some_and(|s| s.id == id && s.is_visible())
    });
    // Two hosts (or one reconfigured display) can use the same names with
    // different IDs. An unchanged label must still get the new action target.
    let current = model.selected().unwrap();
    for first in [11, 22] {
        use voxl_client_core::protocol::{Display, Displays, Hello};
        current.display.hello(&Hello {
            displays: Some(Displays {
                selected: first,
                available: [first, 33]
                    .map(|id| Display {
                        id,
                        name: "Monitor".into(),
                    })
                    .to_vec(),
                matching: None,
            }),
            ..Hello::default()
        });
        windows.main.refresh_displays(Some(&current));
        let target =
            windows
                .main
                .display_menu
                .item_attribute_value(0, gio::MENU_ATTRIBUTE_TARGET, None);
        assert_eq!(
            target.and_then(|v| v.get::<String>()),
            Some(first.to_string())
        );
    }
    // Neither the settings pages nor the notices should keep a closed tab alive.
    WidgetExt::activate_action(main, "win.settings", None).unwrap();
    wait_for("settings", || main.visible_dialog().is_some());
    let dialog = main.visible_dialog().unwrap().downgrade();
    main.visible_dialog().unwrap().force_close();
    wait_for("settings released", || dialog.upgrade().is_none());
    let closed = Rc::downgrade(&current);
    drop(current);
    model.close(id);
    wait_for("session released", || closed.upgrade().is_none());
    model.select(id);
    windows.shutdown();
    // The next launch connects to nothing by itself.
    let next = AppModel::new(MachineStore::new(settings::directory()), Arc::new(Locked));
    assert_eq!(next.tab_order(), [id]);
    next.start();
    assert!(next.tab_order().is_empty() && next.selected().is_none() && next.is_showing_all());
    let home = Window::new(&app, &next, None);
    home.present();
    wait_for("first tile focused on launch", || {
        home.win.is_active()
            && GtkWindowExt::focus(&home.win).is_some_and(|w| w.has_css_class("voxl-tile"))
    });
    home.win.destroy();
}
