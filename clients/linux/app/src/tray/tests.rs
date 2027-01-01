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
    });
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
            .map(|line| line.chunks_exact(4).filter(|p| p[0] != 0).count())
            .collect();
        let screens: Vec<_> = widths
            .split(|&width| width == 0)
            .filter_map(|rows| rows.iter().max())
            .collect();
        assert_eq!(screens.len(), 3);
        assert!(screens[0] < screens[1] && screens[1] < screens[2]);
    }
}
