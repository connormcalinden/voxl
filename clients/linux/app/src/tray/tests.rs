use super::*;
use ksni::Tray as _;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn machine(name: &str, address: &str) -> Machine {
    Machine {
        id: Uuid::new_v4(),
        name: name.into(),
        url: address.parse().expect("test URL"),
        certificate: None,
        os: None,
    }
}

fn labels(icon: &Icon) -> Vec<String> {
    icon.menu()
        .into_iter()
        .map(|item| match item {
            MenuItem::Standard(item) => item.label,
            MenuItem::Separator => "-".into(),
            _ => panic!("unexpected submenu"),
        })
        .collect()
}

#[test]
fn every_machine_then_the_commands() {
    let (actions, events) = async_channel::unbounded();
    let first = machine("A_B", "http://localhost");
    let second = machine("A_B", "http://localhost");
    let mut icon = Icon {
        menu: Menu {
            machines: vec![
                (
                    first.clone(),
                    Some(Status::of(&ConnectionState::PasswordUnavailable(
                        "private".into(),
                    ))),
                ),
                (second.clone(), None),
            ],
            microphone: true,
            camera: false,
            overview: true,
        },
        actions,
        answers: mpsc::unbounded_channel().0,
        checks: HashMap::new(),
    };
    assert_eq!(
        labels(&icon),
        [
            "A__B — Password Unavailable",
            "A__B — Not Connected",
            "-",
            "Turn Off Microphone",
            "Add Machine…",
            "Show All Machines",
            "Open voxl",
            "Quit voxl",
        ]
    );
    for entry in icon.menu() {
        if let MenuItem::Standard(item) = entry {
            (item.activate)(&mut icon);
        }
    }
    for expected in [
        Action::Machine(first.id),
        Action::Machine(second.id),
        Action::StopMicrophone,
        Action::Add,
        Action::Overview,
        Action::Show,
        Action::Quit,
    ] {
        assert_eq!(events.try_recv().expect("click").0, expected);
    }
    icon.update(Menu {
        machines: Vec::new(),
        microphone: false,
        camera: false,
        overview: false,
    });
    assert!(matches!(&icon.menu()[1], MenuItem::Standard(item) if !item.enabled));
    assert_eq!(
        labels(&icon),
        [
            "Add Machine…",
            "Show All Machines",
            "Open voxl",
            "Quit voxl"
        ]
    );
}

#[tokio::test]
async fn only_opening_the_menu_checks_saved_machines_without_tabs() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local server");
    let url = format!("http://{}", listener.local_addr().expect("server address"));
    let (answers, mut results) = mpsc::unbounded_channel();
    let mut icon = Icon {
        menu: Menu {
            machines: vec![
                (
                    machine("open", &url),
                    Some(Status::of(&ConnectionState::Connected)),
                ),
                (machine("saved", &url), None),
            ],
            microphone: false,
            camera: false,
            overview: true,
        },
        actions: async_channel::unbounded().0,
        answers,
        checks: HashMap::new(),
    };
    assert_eq!(
        labels(&icon)[..2],
        ["open — Connected", "saved — Not Connected"]
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
    icon.menu_about_to_show();
    assert_eq!(icon.checks.len(), 1);
    let (stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
        .await
        .expect("health request")
        .expect("connection");
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.expect("request");
    assert_eq!(line, "GET /healthz HTTP/1.1\r\n");
    loop {
        line.clear();
        stream.read_line(&mut line).await.expect("header");
        if line == "\r\n" {
            break;
        }
        let header = line.to_ascii_lowercase();
        assert!(header.starts_with("host:") || header.starts_with("connection: close"));
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .await
        .expect("reply");
    let answer = tokio::time::timeout(Duration::from_secs(3), results.recv())
        .await
        .expect("answer in time")
        .expect("answer");
    icon.answered(answer);
    assert_eq!(labels(&icon)[1], "saved — Available");

    // A late reply from the first opening must not affect the next one.
    icon.menu_about_to_show();
    icon.answered(answer);
    assert_eq!(labels(&icon)[1], "saved — Not Connected");
    let mut menu = icon.menu.clone();
    menu.machines[1].1 = Some(Status::of(&ConnectionState::Connecting));
    icon.update(menu);
    assert!(icon.checks.is_empty());
    assert_eq!(labels(&icon)[1], "saved — Connecting…");
}

#[test]
fn three_screens_even_at_panel_size() {
    for icon in image::screens() {
        let size = icon.width as usize;
        assert_eq!(icon.data.len(), size * size * 4);
        let widths: Vec<_> = icon
            .data
            .chunks_exact(4 * size)
            .map(|line| line.as_chunks::<4>().0.iter().filter(|p| p[0] != 0).count())
            .collect();
        let screens: Vec<_> = widths
            .split(|&width| width == 0)
            .filter_map(|rows| rows.iter().max())
            .collect();
        assert_eq!(screens.len(), 3);
        assert!(screens[0] < screens[1] && screens[1] < screens[2]);
    }
}

// Run just this test under ./test-desktop.sh. It owns the panel name, repeatedly.
#[test]
#[ignore = "requires the private test-desktop.sh session"]
fn panel_restart() {
    use crate::settings;
    use std::cell::Cell;
    use voxl_client_core::{
        library::{Library, MachineStore},
        secrets::MemorySecrets,
    };

    let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
    assert!(!root.is_empty());
    assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").expect("runtime"),
        format!("{root}/run")
    );
    assert_eq!(
        settings::directory(),
        std::path::Path::new(&root).join("config/voxl-client")
    );
    adw::init().expect("private display");
    let app = adw::Application::builder()
        .application_id(crate::APP_ID)
        .build();
    app.register(gio::Cancellable::NONE)
        .expect("test application");
    let bus = app.dbus_connection().expect("private session bus");

    let hidden = adw::ApplicationWindow::builder().application(&app).build();
    let show = gio::SimpleAction::new("show", None);
    let reopened = Rc::new(Cell::new(false));
    let requested = reopened.clone();
    show.connect_activate(move |_, _| requested.set(true));
    app.add_action(&show);

    let selected = Rc::new(Cell::new(None));
    let picked = selected.clone();
    let action = gio::SimpleAction::new("show-machine", Some(glib::VariantTy::STRING));
    action.connect_activate(move |_, value| {
        picked.set(
            value
                .and_then(|v| v.str())
                .and_then(|s| s.parse::<Uuid>().ok()),
        );
    });
    app.add_action(&action);
    let server = std::net::TcpListener::bind("127.0.0.1:0").expect("local server");
    let address = server.local_addr().expect("server address");
    let saved = machine("Saved", &format!("http://{address}"));
    let mut library = Library::default();
    library.machines.push(saved.clone());
    let store = MachineStore::new(settings::directory());
    store.save(&library).expect("test library");
    let model = AppModel::new(store, Arc::new(MemorySecrets::default()));
    let overview = gio::SimpleAction::new("overview", None);
    app.add_action(&overview);
    let tray = Tray::new(&app, &model);
    assert!(!tray.is_shown());

    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    let node = gio::DBusNodeInfo::for_xml(
        r#"<node>
        <interface name="org.kde.StatusNotifierWatcher">
            <method name="RegisterStatusNotifierItem"><arg type="s" direction="in"/></method>
            <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
        </interface></node>"#,
    )
    .expect("watcher XML");
    let (send, registrations) = async_channel::unbounded();
    let _watcher = bus
        .register_object(
            "/StatusNotifierWatcher",
            &node.lookup_interface(WATCHER).expect("watcher"),
        )
        .method_call(move |_, _, _, _, _, args, reply| {
            let _ = send.try_send(args.child_get::<String>(0));
            reply.return_value(None);
        })
        .property(|_, _, _, _, _| true.to_variant())
        .build()
        .expect("register watcher");
    let start = || {
        gio::bus_own_name_on_connection(
            &bus,
            WATCHER,
            gio::BusNameOwnerFlags::DO_NOT_QUEUE,
            |_, _| {},
            |_, _| {},
        )
    };
    let wait = |shown| {
        let tray = &tray;
        async move {
            while tray.is_shown() != shown {
                glib::timeout_future(Duration::from_millis(5)).await;
            }
        }
    };
    glib::MainContext::default()
        .block_on(glib::future_with_timeout(Duration::from_secs(10), async {
            let panel = start();
            let original = registrations.recv().await.expect("first registration");
            wait(true).await;
            gio::bus_unown_name(panel);
            wait(false).await;
            let replacement = start();
            let item = registrations.recv().await.expect("new registration");
            wait(true).await;
            assert_ne!(item, original);

            let call = |method: &str, args: glib::Variant| {
                bus.call_future(
                    Some(&item),
                    "/MenuBar",
                    "com.canonical.dbusmenu",
                    method,
                    Some(&args),
                    None,
                    gio::DBusCallFlags::NONE,
                    2000,
                )
            };
            let label = || async {
                call("GetProperty", (1i32, "label").to_variant())
                    .await
                    .expect("read label")
                    .child_get::<glib::Variant>(0)
            };
            assert_eq!(label().await.str(), Some("Saved — Not Connected"));
            // One saved machine, separator, Add, then Show All Machines.
            overview.set_enabled(false);
            loop {
                let value = call("GetProperty", (4i32, "enabled").to_variant())
                    .await
                    .expect("overview state")
                    .child_get::<glib::Variant>(0);
                if value.get::<bool>() == Some(false) {
                    break;
                }
                glib::timeout_future(Duration::from_millis(5)).await;
            }
            overview.set_enabled(true);
            drop(server); // A closed loopback port gives an immediate refusal.
            call("AboutToShow", (0i32,).to_variant())
                .await
                .expect("open menu");
            while label().await.str() != Some("Saved — voxl Not Running") {
                glib::timeout_future(Duration::from_millis(5)).await;
            }
            // A real D-Bus click goes through ksni and back to the main thread.
            call(
                "Event",
                (1i32, "clicked", 0i32.to_variant(), 0u32).to_variant(),
            )
            .await
            .expect("menu click");
            while selected.get().is_none() {
                glib::timeout_future(Duration::from_millis(5)).await;
            }
            assert_eq!(selected.get(), Some(saved.id));
            settings::set_tray(false);
            tray.apply();
            assert!(!tray.is_shown());
            assert!(reopened.replace(false));
            settings::set_tray(true);
            tray.apply();
            wait(true).await;
            gio::bus_unown_name(replacement);
            wait(false).await;
            while !reopened.get() {
                glib::timeout_future(Duration::from_millis(25)).await;
            }
            hidden.destroy();
        }))
        .expect("tray did not follow the panel");
}
