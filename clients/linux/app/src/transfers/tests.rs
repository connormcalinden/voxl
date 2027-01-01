use super::*;
use std::time::Instant;
use tokio::runtime::{Builder, Runtime};

pub(super) fn runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime")
}

fn main_thread(f: impl Future<Output = ()>) {
    let context = glib::MainContext::new();
    context
        .with_thread_default(|| context.block_on(f))
        .expect("own context");
}

async fn until(ready: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < end, "timed out");
        glib::timeout_future(Duration::from_millis(5)).await;
    }
}

fn hold(t: &Rc<Transfers>, rt: &Runtime, direction: Direction, title: &str) -> oneshot::Sender<()> {
    let (finish, wait) = oneshot::channel();
    t.start(
        rt.handle(),
        direction,
        title.to_owned(),
        |running| async move {
            let _ = running.send(TransferMeter::new(Some(5)));
            let _ = wait.await;
            Phase::Done("Saved".into(), None)
        },
    );
    finish
}

#[test]
fn one_in_each_direction_and_cancel_advances_only_that_queue() {
    main_thread(async {
        let rt = runtime();
        let t = Transfers::new();
        let first = hold(&t, &rt, Direction::Upload, "a");
        let second = hold(&t, &rt, Direction::Upload, "b");
        let last = hold(&t, &rt, Direction::Download, "c");
        let running = || {
            t.jobs
                .borrow()
                .iter()
                .filter(|j| matches!(j.notice.phase, Phase::Running(_)))
                .count()
        };
        until(|| running() == 2).await;
        let upload = t.current(None).expect("upload");
        assert_eq!(upload.title, "a and 1 more");
        assert_eq!(
            t.current(Some(Direction::Download))
                .expect("download")
                .title,
            "c"
        );
        t.cancel(upload.id);
        until(|| first.is_closed() && running() == 2).await;
        assert_eq!(t.current(None).expect("next").title, "b");
        assert!(!second.is_closed() && !last.is_closed());
        t.stop(Some("Disconnected"));
        until(|| second.is_closed() && last.is_closed()).await;
        assert!(
            t.jobs
                .borrow()
                .iter()
                .all(|job| matches!(&job.notice.phase, Phase::Failed(s) if s == "Disconnected"))
        );
    });
}

#[test]
fn stop_cancels_waiters_without_starting_them() {
    main_thread(async {
        let rt = runtime();
        let t = Transfers::new();
        let first = hold(&t, &rt, Direction::Upload, "a");
        let (sent, started) = async_channel::bounded(1);
        let waiting = t.start(
            rt.handle(),
            Direction::Upload,
            "b".into(),
            move |_| async move {
                let _ = sent.try_send(());
                Phase::Done("Saved".into(), None)
            },
        );
        until(|| matches!(t.current(None).map(|n| n.phase), Some(Phase::Running(_)))).await;
        t.stop(None);
        assert!(matches!(waiting.await, Ok(Phase::Failed(_))));
        until(|| first.is_closed()).await;
        assert!(started.is_empty());
        assert!(t.current(None).is_none());
    });
}

#[test]
#[ignore = "run only under ./test-desktop.sh"]
fn notices_leave_the_picture_clickable() {
    use crate::{mic::MicrophoneChange, model::AppModel, ui::notices};
    use gtk::{gdk, gio, prelude::*};
    use std::sync::Arc;
    use voxl_client_core::{library::MachineStore, secrets::MemorySecrets};
    let root = std::env::var_os("VOXL_TEST_ROOT").expect("private desktop");
    adw::init().expect("private display");
    glib::MainContext::default().block_on(async {
        let mime = "text/uri-list";
        let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(
            b"file:///tmp/a%20b\r\nfile:///tmp/folder/\r\n",
        ));
        let value = gdk::content_deserialize_future(
            &stream,
            mime,
            gdk::FileList::static_type(),
            glib::Priority::DEFAULT,
        )
        .await
        .expect("URI list");
        let files = value.get::<gdk::FileList>().expect("files").files();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path().as_deref(), Some(Path::new("/tmp/a b")));

        let rt = runtime();
        let model = AppModel::new(
            MachineStore::new(root.into()),
            Arc::new(MemorySecrets::default()),
        );
        let session = crate::session::Session::new(server(&rt).0);
        let t = session.transfers.clone();
        let layer = notices::overlay(&model, &session);
        let notice = layer.last_child().expect("transfer notice");
        let mic = layer.first_child().expect("microphone notice");
        session.view.set_desktop(1200, 800);
        let picture = session.view.widget();
        let page = gtk::Overlay::builder()
            .child(&crate::drop::host(&session))
            .build();
        page.add_overlay(&layer);
        let window = gtk::Window::builder()
            .child(&page)
            .default_width(600)
            .default_height(400)
            .build();
        let cancel = hold(&t, &rt, Direction::Download, "Saving “example.txt”");
        window.present();
        until(|| {
            notice.is_mapped()
                && notice.width() > 0
                && matches!(t.current(None).map(|n| n.phase), Some(Phase::Running(_)))
        })
        .await;
        model.microphone.changed.emit(&MicrophoneChange::On);
        assert!(mic.get_visible());
        model
            .microphone
            .changed
            .emit(&MicrophoneChange::Off(Some("disconnected".into())));
        let message = mic
            .last_child()
            .and_downcast::<gtk::Label>()
            .expect("microphone loss");
        assert_eq!(message.label(), "Microphone off: disconnected");
        t.set_hint(Some("Drop to save in “Home”".into()));
        assert!(!notice.can_target());
        t.set_hint(None);
        model.set_showing_files(true);
        assert!(!notice.get_visible());
        model.set_showing_files(false);
        assert!(notice.get_visible());
        assert_eq!(
            page.pick(200., 200., gtk::PickFlags::DEFAULT),
            Some(picture.clone())
        );
        let close = notice
            .last_child()
            .and_downcast::<gtk::Button>()
            .expect("cancel");
        until(|| close.width() > 0).await;
        let pos = close.compute_bounds(&page).expect("cancel position");
        let picked = page
            .pick(
                (pos.x() + pos.width() / 2.).into(),
                (pos.y() + pos.height() / 2.).into(),
                gtk::PickFlags::DEFAULT,
            )
            .expect("button");
        assert!(picked == close || picked.is_ancestor(&close));
        close.emit_clicked();
        until(|| cancel.is_closed()).await;
        assert!(!notice.get_visible());
        window.destroy();
    });
}

// A loopback machine. One download stalls after its first bytes.
pub(super) fn server(rt: &Runtime) -> (Machine, async_channel::Receiver<String>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    let socket = rt
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("loopback");
    let addr = socket.local_addr().expect("address");
    let (send, incoming) = async_channel::unbounded();
    rt.spawn(async move {
        while let Ok((socket, _)) = socket.accept().await {
            let send = send.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(socket);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if stream.read_line(&mut head).await? == 0 {
                        return Ok::<_, std::io::Error>(());
                    }
                }
                let size = head
                    .lines()
                    .find_map(|s| s.strip_prefix("Content-Length: "))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let mut data = vec![0; size];
                stream.read_exact(&mut data).await?;
                let target = head.split_whitespace().nth(1).expect("path");
                let _ = send.try_send(target.to_owned());
                let body = match target {
                    "/files/drop/start" => {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&data).expect("point"),
                            serde_json::json!({"x":3,"y":4})
                        );
                        r#"{"batch":"b1"}"#
                    }
                    "/files/drop" => {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&data).expect("handoff"),
                            serde_json::json!({"batch":"b1","receipts":["r1"]})
                        );
                        r#"{"dropped":true}"#
                    }
                    "/files/upload?name=a.txt" => {
                        assert!(head.contains("X-Voxl-Drop-Batch: b1\r\n"));
                        r#"{"path":"Inbox/a.txt","dropReceipt":"r1"}"#
                    }
                    "/files/list?path=Inbox" => {
                        r#"{"entries":[{"name":"a.txt","dir":false,"size":5,"mtime":1}]}"#
                    }
                    "/files/download?path=Inbox%2Fa.txt" => "hello",
                    "/files/download?path=slow" => {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
                            .await?;
                        stream.read_to_end(&mut Vec::new()).await?;
                        return Ok(());
                    }
                    _ => {
                        assert!(!head.contains("X-Voxl-Drop-Batch:"));
                        r#"{"path":"Inbox/sub/a.txt"}"#
                    }
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
            });
        }
    });
    (
        Machine {
            id: Uuid::new_v4(),
            name: "Test".into(),
            url: format!("http://{addr}").parse().expect("URL"),
            certificate: None,
            os: None,
        },
        incoming,
    )
}

struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("voxl-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).expect("temporary directory");
        Self(path)
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn drops_handoff_files_only_then_download_to_a_free_name() {
    use voxl_client_core::protocol::ServerMessage;
    main_thread(async {
        let rt = runtime();
        let (machine, requests) = server(&rt);
        let t = Transfers::new();
        t.connect(rt.handle(), machine, String::new());
        let Some(ServerMessage::Hello(hello)) = ServerMessage::parse_text(
            r#"{"t":"hello","w":100,"h":50,"os":"linux","files":{"upload":true,"download":true,"dir":"Inbox","drop":true}}"#,
        ) else {
            panic!("hello")
        };
        t.connected(&hello);
        let folder = Folder::new();
        let sub = folder.0.join("sub");
        std::fs::create_dir(&sub).expect("folder");
        let path = sub.join("a.txt");
        std::fs::write(&path, b"local").expect("file");
        let (send, completed) = async_channel::unbounded();
        t.changed.connect(move |event| {
            if *event == TransfersChange::Done {
                let _ = send.try_send(());
            }
        });
        let other = hold(&t, &rt, Direction::Upload, "earlier");
        t.upload(vec![path.clone()], Some((3, 4)));
        // Reservation happens on release even with a transfer ahead of it.
        until(|| !requests.is_empty()).await;
        assert_eq!(requests.try_recv().expect("start"), "/files/drop/start");
        assert!(requests.is_empty());
        other.send(()).expect("release earlier upload");
        until(|| completed.len() == 2).await;
        assert!(
            matches!(t.current(None).map(|n| n.phase), Some(Phase::Done(s, None)) if s == "Dropped “a.txt” into the app. Also saved in “Inbox”.")
        );
        assert_eq!(
            requests.try_recv().expect("upload"),
            "/files/upload?name=a.txt"
        );
        assert_eq!(requests.try_recv().expect("finish"), "/files/drop");
        t.upload(vec![sub.clone()], Some((3, 4)));
        until(|| completed.len() == 3).await;
        assert!(
            matches!(t.current(None).map(|n| n.phase), Some(Phase::Done(s, None)) if s == "Saved “a.txt” in “Inbox”.")
        );
        let targets = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            targets
                .iter()
                .any(|p| p == "/files/upload?name=a.txt&sub=sub")
        );
        assert!(!targets.iter().any(|p| p == "/files/drop"));
        let mut listing = t.list("Inbox").await.expect("listing");
        let file = listing.files.pop().expect("file");
        let to = Destination::new(&sub, &file.name, Conflict::KeepBoth);
        let saved = t
            .download(file, "Inbox".into(), to)
            .await
            .expect("download");
        assert_eq!(saved, sub.join("a 2.txt"));
        assert!(std::fs::read(path).is_ok_and(|b| b == b"local"));
        assert!(std::fs::read(saved).is_ok_and(|b| b == b"hello"));
    });
}

#[test]
fn cancelling_or_closing_deletes_partial_downloads() {
    main_thread(async {
        let rt = runtime();
        let (machine, _requests) = server(&rt);
        let folder = Folder::new();
        let t = Transfers::new();
        t.connect(rt.handle(), machine, String::new());
        for stop in [false, true] {
            let file = RemoteFile {
                name: "slow".into(),
                is_folder: false,
                size: 10,
                modified: 1.,
            };
            let to = Destination::new(&folder.0, "saved", Conflict::Stop);
            let transfers = t.clone();
            let download = glib::spawn_future_local(async move {
                transfers.download(file, String::new(), to).await
            });
            until(|| matches!(t.current(None).map(|n| n.phase), Some(Phase::Running(m)) if m.done() == 3)).await;
            assert!(!folder.0.join("saved").exists());
            if stop {
                t.stop(None);
            } else {
                t.cancel(t.current(None).expect("job").id);
            }
            assert!(download.await.expect("task").is_err());
            assert!(t.current(None).is_none());
            assert!(
                std::fs::read_dir(&folder.0)
                    .expect("folder")
                    .next()
                    .is_none()
            );
        }
    });
}

#[test]
fn a_late_drop_cannot_reach_a_replacement_connection() {
    main_thread(async {
        let rt = runtime();
        let (machine, requests) = server(&rt);
        let t = Transfers::new();
        t.connect(rt.handle(), machine.clone(), String::new());
        let current = t.still_connected().expect("connection");
        assert!(current());
        let upload = t.prepare_drop(Some((3, 4))).expect("accept");
        until(|| !requests.is_empty()).await;
        assert_eq!(requests.try_recv().expect("point"), "/files/drop/start");
        t.connect(rt.handle(), machine, String::new());
        assert!(!current());
        assert!(!upload(vec!["a.txt".into()]));
        assert!(t.current(None).is_none());
    });
}

#[test]
fn retry_restores_new_requests_only_after_hello() {
    use voxl_client_core::protocol::ServerMessage;
    main_thread(async {
        let rt = runtime();
        let (machine, _) = server(&rt);
        let t = Transfers::new();
        let Some(ServerMessage::Hello(hello)) = ServerMessage::parse_text(
            r#"{"t":"hello","w":100,"h":50,"files":{"upload":true,"download":true,"dir":"Inbox"}}"#,
        ) else {
            panic!("hello")
        };
        t.connect(rt.handle(), machine, String::new());
        let old = t.still_connected().expect("before refusal");
        let drop = t.prepare_drop(None).expect("pending drop");
        t.stop(Some("Refused"));
        assert!(!old());
        assert!(t.prepare_drop(None).is_none());
        t.connected(&hello);
        assert!(!drop(vec!["stale".into()]));
        assert!(t.prepare_drop(None).is_some());
        assert!(!old());
        t.stop(Some("Refused"));
        t.stop(None);
        t.connected(&hello);
        assert!(t.still_connected().is_none());
    });
}
