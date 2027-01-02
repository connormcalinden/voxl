//! Loopback counterparts of MachineConnectionTests.swift.

use super::*;
use crate::stream::{AfterDrawing, StreamCanvas};
use std::io;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use url::Url;

const HELLO: &str = r#"{"t":"hello","w":640,"h":480}"#;
const WATCH: Duration = Duration::from_millis(400);
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
enum Update {
    Event(Event),
    Begin(VideoStream),
    End(u64),
    Audio(Bytes),
    Video(u64, VideoPacket),
}

struct Recorder(UnboundedSender<Update>);

impl Sink for Recorder {
    fn event(&self, event: Event) {
        let _ = self.0.send(Update::Event(event));
    }
    fn stream_began(&self, stream: VideoStream) {
        let _ = self.0.send(Update::Begin(stream));
    }
    fn stream_ended(&self, stream: u64) {
        let _ = self.0.send(Update::End(stream));
    }
    fn video(&self, id: u64, packet: VideoPacket) {
        let _ = self.0.send(Update::Video(id, packet));
    }
    fn audio(&self, packet: Bytes) {
        let _ = self.0.send(Update::Audio(packet));
    }
}

struct Client {
    listener: TcpListener,
    connection: Connection,
    events: UnboundedReceiver<Update>,
}

impl Client {
    async fn new(video: bool, watchdog: Duration) -> io::Result<Self> {
        Self::with_tls(video, watchdog, None).await
    }

    async fn with_tls(video: bool, watchdog: Duration, pin: Option<String>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let scheme = if pin.is_some() { "https" } else { "http" };
        let addr = listener.local_addr()?;
        let machine = Machine {
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            url: Url::parse(&format!("{scheme}://{addr}")).expect("test URL"),
            os: None,
            certificate: pin,
        };
        let (send, events) = mpsc::unbounded_channel();
        let connection = Connection::new(
            &tokio::runtime::Handle::current(),
            machine,
            "synthetic".into(),
            watchdog,
            Arc::new(Recorder(send)),
        );
        connection.set_video(video);
        connection.send(Command::ReleaseAll); // Dropped before the socket is ready.
        connection.start();
        Ok(Self {
            listener,
            connection,
            events,
        })
    }

    async fn accept(&self) -> io::Result<Socket> {
        let (socket, _) = timeout(LIMIT, self.listener.accept()).await??;
        upgrade(Box::new(socket)).await
    }

    async fn stats(&self, status: &str) -> io::Result<()> {
        let (tcp, _) = timeout(LIMIT, self.listener.accept()).await??;
        let mut input = BufReader::new(tcp);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if timeout(LIMIT, input.read_line(&mut head)).await?? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        assert!(head.starts_with("GET /stats HTTP/1.1\r\n"));
        assert!(head.contains("\r\nAuthorization: Bearer synthetic\r\n"));
        let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
        input.get_mut().write_all(response.as_bytes()).await
    }

    async fn next(&mut self) -> Update {
        timeout(LIMIT, self.events.recv())
            .await
            .expect("event timeout")
            .expect("event")
    }

    async fn state(&mut self, state: ConnectionState) {
        assert_eq!(self.next().await, Update::Event(Event::State(state)));
    }

    async fn stream(&mut self) -> VideoStream {
        let Update::Begin(stream) = self.next().await else {
            panic!("expected stream")
        };
        stream
    }

    async fn hello(&mut self, socket: &mut Socket, text: &str) -> VideoStream {
        send(socket, Message::text(text)).await;
        assert!(matches!(self.next().await, Update::Event(Event::Hello(_))));
        self.stream().await
    }

    async fn connected(&mut self, video: bool) -> io::Result<(Socket, VideoStream)> {
        self.state(ConnectionState::Connecting).await;
        let mut socket = self.accept().await?;
        assert_eq!(
            read(&mut socket).await,
            Message::text(Command::Video(video).text())
        );
        let stream = self.hello(&mut socket, HELLO).await;
        self.state(ConnectionState::Connected).await;
        assert_eq!(read(&mut socket).await, Message::text("qt,1"));
        Ok((socket, stream))
    }

    async fn quiet(&mut self) {
        assert!(timeout(WATCH * 2, self.events.recv()).await.is_err());
    }

    async fn reconnect(&mut self, id: u64) -> io::Result<()> {
        assert_eq!(self.next().await, Update::End(id));
        self.state(ConnectionState::Reconnecting).await;
        self.stats("200 OK").await?;
        let mut socket = self.accept().await?;
        assert!(self.hello(&mut socket, HELLO).await.id > id);
        self.state(ConnectionState::Connected).await;
        self.connection.stop();
        Ok(())
    }
}

async fn upgrade(stream: trust::Stream) -> io::Result<Socket> {
    let handshake = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(request.uri(), "/ws");
        assert!(request.headers()[AUTHORIZATION] == "Bearer synthetic");
        Ok(response)
    });
    timeout(LIMIT, handshake).await?.map_err(io::Error::other)
}

async fn read(socket: &mut Socket) -> Message {
    timeout(LIMIT, socket.next())
        .await
        .expect("read timeout")
        .expect("message")
        .expect("read")
}

async fn send(socket: &mut Socket, message: Message) {
    timeout(LIMIT, socket.send(message))
        .await
        .expect("send timeout")
        .expect("send");
}

#[test]
fn delays_double_and_are_capped_by_visibility() {
    assert_eq!(backoff(1, true), Duration::from_millis(250));
    assert_eq!(backoff(5, true), Duration::from_secs(4));
    assert_eq!(backoff(6, true), Duration::from_secs(5));
    assert_eq!(backoff(7, false), Duration::from_secs(16));
    assert_eq!(backoff(u32::MAX, false), Duration::from_secs(30));
}

#[tokio::test]
async fn silent_server_is_tried_again() -> io::Result<()> {
    let client = Client::new(true, WATCH).await?;
    let _silent = client.accept().await?;
    client.stats("200 OK").await?;
    let _second = client.accept().await?;
    client.connection.stop();
    Ok(())
}

#[tokio::test]
async fn visible_stream_without_a_picture_is_tried_again() -> io::Result<()> {
    let mut client = Client::new(true, WATCH).await?;
    let (_socket, first) = client.connected(true).await?;
    client.reconnect(first.id).await
}

#[tokio::test]
async fn hidden_tab_waits_for_a_picture_only_once_shown() -> io::Result<()> {
    let mut client = Client::new(false, WATCH).await?;
    let (mut socket, first) = client.connected(false).await?;
    client.quiet().await;
    client.connection.set_video(true);
    let shown = client.stream().await;
    assert!(shown.id > first.id);
    assert_eq!(read(&mut socket).await, Message::text("v,1"));
    client.reconnect(shown.id).await
}

#[tokio::test]
async fn a_picture_ends_the_wait_only_for_its_stream() -> io::Result<()> {
    let mut client = Client::new(true, WATCH).await?;
    let (mut socket, first) = client.connected(true).await?;
    client.connection.presented(first.id);
    client.quiet().await;
    let second = client.hello(&mut socket, HELLO).await;
    assert!(second.id > first.id);
    client.connection.presented(first.id);
    client.reconnect(second.id).await
}

#[tokio::test]
async fn retry_replaces_a_stalled_stream_and_leaves_a_working_one_alone() -> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    let (_socket, first) = client.connected(true).await?;
    client.connection.retry_now();
    assert_eq!(client.next().await, Update::End(first.id));
    let (_second, second) = client.connected(true).await?;
    client.connection.presented(second.id);
    client.connection.retry_now();
    client.quiet().await;
    Ok(())
}

#[tokio::test]
async fn incomplete_first_draw_keeps_the_watchdog_armed() -> io::Result<()> {
    let hello = r#"{"t":"hello","w":640,"h":480,"stripes":[[0,240],[240,240]]}"#;
    for stripes in [0, 1] {
        let mut client = Client::new(true, WATCH).await?;
        let (mut socket, _) = client.connected(true).await?;
        for complete in [true, false] {
            let stream = client.hello(&mut socket, hello).await;
            let id = stream.id;
            let mut canvas = StreamCanvas::new();
            canvas.begin(stream);
            for i in 0..2 {
                canvas.add(i, i, id);
            }
            for n in [stripes].into_iter().chain(complete.then_some(2)) {
                if canvas.drew(id, n, true) == AfterDrawing::Presented {
                    client.connection.presented(id);
                }
            }
            if complete {
                client.quiet().await;
            } else {
                client.reconnect(id).await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn hiding_and_stopping_end_the_current_stream() -> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    let (mut socket, first) = client.connected(true).await?;
    client.connection.set_video(false);
    assert_eq!(client.next().await, Update::End(first.id));
    assert_eq!(read(&mut socket).await, Message::text("v,0"));
    client.connection.set_video(true);
    let second = client.stream().await;
    client.connection.stop();
    assert_eq!(client.next().await, Update::End(second.id));
    client.state(ConnectionState::Disconnected).await;
    Ok(())
}

#[tokio::test]
async fn remote_clipboard_and_audio_arrive_in_order_even_while_hidden() -> io::Result<()> {
    let mut client = Client::new(false, WATCH).await?;
    let (mut socket, _) = client.connected(false).await?;
    send(&mut socket, Message::text(r#"{"t":"clip","d":"test"}"#)).await;
    send(&mut socket, Message::binary(&b"\x04\x89PNG\r\n\x1a\n"[..])).await;
    send(&mut socket, Message::binary(&b"\x02sound"[..])).await;
    send(&mut socket, Message::text(r#"{"t":"mic","on":false}"#)).await;
    assert!(matches!(client.next().await, Update::Event(Event::ClipboardText(t)) if t == "test"));
    assert!(
        matches!(client.next().await, Update::Event(Event::ClipboardImage(b)) if b == b"\x89PNG\r\n\x1a\n"[..])
    );
    assert_eq!(
        client.next().await,
        Update::Audio(Bytes::from_static(b"sound"))
    );
    assert_eq!(client.next().await, Update::Event(Event::Microphone(false)));
    Ok(())
}

#[tokio::test]
async fn clipboard_parts_end_only_with_a_bounded_final_chunk() -> io::Result<()> {
    let mut client = Client::new(false, LIMIT).await?;
    let (mut socket, stream) = client.connected(false).await?;
    for valid in [true, false] {
        let mut part = vec![0; PART_BYTES + 1];
        part[0] = CLIPBOARD_PART;
        send(&mut socket, Message::binary(part)).await;
        assert_eq!(read(&mut socket).await, Message::text("cc"));
        let mut last = vec![0; if valid { 2 } else { PART_BYTES + 2 }];
        last[0] = 4;
        send(&mut socket, Message::binary(last)).await;
        if valid {
            assert!(
                matches!(client.next().await, Update::Event(Event::ClipboardImage(b)) if b.len() == PART_BYTES + 1)
            );
        } else {
            assert_eq!(client.next().await, Update::End(stream.id));
        }
    }
    Ok(())
}

#[tokio::test]
async fn pinned_websocket_sends_commands_from_other_threads_in_order() -> io::Result<()> {
    let (tls, hash) = trust::test_server();
    let mut client = Client::with_tls(true, LIMIT, Some(hash)).await?;
    client.state(ConnectionState::Connecting).await;
    let (tcp, _) = timeout(LIMIT, client.listener.accept()).await??;
    let mut socket = upgrade(Box::new(timeout(LIMIT, tls.accept(tcp)).await??)).await?;
    assert_eq!(read(&mut socket).await, Message::text("v,1"));
    let stream = client.hello(&mut socket, HELLO).await;
    client.state(ConnectionState::Connected).await;
    assert_eq!(read(&mut socket).await, Message::text("qt,1"));
    client.connection.presented(stream.id);
    client.connection.send(Command::Keyframe);
    let handle = client.connection.clone();
    std::thread::spawn(move || {
        handle.send(Command::Ack(42));
        handle.send_clipboard_image(Bytes::from_static(b"png"));
        handle.send_microphone(Bytes::from_static(b"opus"));
    })
    .join()
    .expect("producer");
    client.connection.send(Command::ReleaseAll);
    assert_eq!(read(&mut socket).await, Message::text("kf"));
    assert_eq!(read(&mut socket).await, Message::text("a,42"));
    assert!(read(&mut socket).await == Message::binary(&b"\x11png"[..]));
    assert_eq!(read(&mut socket).await, Message::binary(&b"\x12opus"[..]));
    assert_eq!(read(&mut socket).await, Message::text("r"));
    send(
        &mut socket,
        Message::text(r#"{"t":"ping","s":18446744073709551615}"#),
    )
    .await;
    assert_eq!(
        read(&mut socket).await,
        Message::text("po,18446744073709551615")
    );
    send(&mut socket, Message::Ping(Bytes::from_static(b"hi"))).await;
    assert_eq!(
        read(&mut socket).await,
        Message::Pong(Bytes::from_static(b"hi"))
    );
    Ok(())
}

#[tokio::test]
async fn a_preview_does_not_wake_a_disconnected_mac() -> io::Result<()> {
    let mut client = Client::new(false, WATCH).await?;
    let (mut socket, _) = client.connected(false).await?;
    let mac = r#"{"t":"hello","w":640,"h":480,"os":"macos"}"#;
    let stream = client.hello(&mut socket, mac).await;
    send(&mut socket, Message::text(r#"{"t":"close"}"#)).await;
    assert_eq!(client.next().await, Update::End(stream.id));
    client.state(ConnectionState::Reconnecting).await;
    client.stats("200 OK").await?;
    client.connection.set_preview(true);
    assert!(timeout(WATCH * 2, client.listener.accept()).await.is_err());
    client.connection.set_video(true);
    let (_socket, second) = client.connected(true).await?;
    assert!(second.id > stream.id);
    Ok(())
}

#[tokio::test]
async fn wrong_password_stops_retries_until_requested() -> io::Result<()> {
    let mut client = Client::new(false, WATCH).await?;
    let (socket, first) = client.connected(false).await?;
    drop(socket);
    assert_eq!(client.next().await, Update::End(first.id));
    client.state(ConnectionState::Reconnecting).await;
    client.stats("401 Unauthorized").await?;
    client.state(ConnectionState::WrongPassword).await;
    client.connection.set_video(true);
    client.quiet().await;
    client.connection.retry_now();
    let (_socket, second) = client.connected(true).await?;
    assert!(second.id > first.id);
    Ok(())
}

#[tokio::test]
async fn previews_rest_and_resume_without_a_picture_watchdog() -> io::Result<()> {
    let mut client = Client::new(false, WATCH).await?;
    let (mut socket, _) = client.connected(false).await?;
    client.connection.set_preview(true);
    let stream = client.stream().await;
    assert_eq!(read(&mut socket).await, Message::text("v,1"));
    client.quiet().await;
    for frame in 0..5u8 {
        if frame == 4 {
            sleep(Duration::from_millis(220)).await;
        }
        let mut data = vec![0; VideoPacket::HEADER + 1];
        data[0] = 1;
        data[5] = frame;
        data[12] = 1;
        data[16] = 7;
        send(&mut socket, Message::binary(data)).await;
        assert!(matches!(client.next().await, Update::Video(id, p)
            if id == stream.id && p.frame == u32::from(frame) && p.payload[..] == [7]));
        assert_eq!(read(&mut socket).await, Message::text(format!("g,{frame}")));
    }
    assert_eq!(read(&mut socket).await, Message::text("v,0"));
    let resumed = client.stream().await;
    assert!(resumed.id > stream.id);
    assert_eq!(read(&mut socket).await, Message::text("v,1"));
    client.connection.set_preview(false);
    assert_eq!(read(&mut socket).await, Message::text("v,0"));
    Ok(())
}

#[tokio::test]
async fn last_handle_dropped_during_handshake_cancels_the_wait() -> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    client.state(ConnectionState::Connecting).await;
    let (_pending, _) = timeout(LIMIT, client.listener.accept()).await??;
    drop(client.connection);
    let end = timeout(WATCH, client.events.recv()).await?;
    assert_eq!(
        end,
        Some(Update::Event(Event::State(ConnectionState::Disconnected)))
    );
    assert!(timeout(WATCH, client.events.recv()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn stopping_closes_the_outbox_immediately() -> io::Result<()> {
    let mut client = Client::new(false, LIMIT).await?;
    let (_socket, stream) = client.connected(false).await?;
    client.connection.stop();
    assert!(client.connection.open.0.lock().is_none());
    assert_eq!(client.next().await, Update::End(stream.id));
    client.state(ConnectionState::Disconnected).await;
    Ok(())
}

#[tokio::test]
async fn repeated_hellos_cannot_postpone_the_first_picture_forever() -> io::Result<()> {
    let mut client = Client::new(true, WATCH).await?;
    let (mut socket, _) = client.connected(true).await?;
    let start = Instant::now();
    loop {
        sleep(WATCH / 4).await;
        if socket.send(Message::text(HELLO)).await.is_err() {
            break;
        }
        if matches!(client.next().await, Update::End(_)) {
            break;
        }
        client.stream().await;
        assert!(start.elapsed() < WATCH * 2);
    }
    client.stats("200 OK").await?;
    Ok(())
}

#[tokio::test]
async fn stalled_writer_cannot_accumulate_commands_forever() -> io::Result<()> {
    let mut client = Client::new(false, LIMIT).await?;
    let (_socket, stream) = client.connected(false).await?;
    for _ in 0..10_000 {
        client.connection.send(Command::Keyframe);
    }
    assert_eq!(
        timeout(WATCH, client.events.recv()).await?,
        Some(Update::End(stream.id))
    );
    Ok(())
}

#[tokio::test]
async fn stop_during_tls_prevents_an_upgrade_or_diagnosis() -> io::Result<()> {
    let (tls, hash) = trust::test_server();
    let mut client = Client::with_tls(true, LIMIT, Some(hash)).await?;
    client.state(ConnectionState::Connecting).await;
    let (tcp, _) = timeout(LIMIT, client.listener.accept()).await??;
    client.connection.stop();
    client.state(ConnectionState::Disconnected).await;
    assert!(timeout(WATCH, tls.accept(tcp)).await?.is_err());
    assert!(timeout(WATCH, client.listener.accept()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn changed_tls_on_reconnect_refuses_socket_and_diagnosis() -> io::Result<()> {
    let (tls, hash) = trust::test_server();
    let mut client = Client::with_tls(true, LIMIT, Some(hash)).await?;
    client.state(ConnectionState::Connecting).await;
    let (tcp, _) = timeout(LIMIT, client.listener.accept()).await??;
    let mut socket = upgrade(Box::new(timeout(LIMIT, tls.accept(tcp)).await??)).await?;
    let first = client.hello(&mut socket, HELLO).await;
    client.state(ConnectionState::Connected).await;
    client.connection.retry_now();
    assert_eq!(client.next().await, Update::End(first.id));
    client.state(ConnectionState::Connecting).await;
    let (changed, pin) = trust::test_server();
    for _ in 0..2 {
        let (tcp, _) = timeout(LIMIT, client.listener.accept()).await??;
        assert!(timeout(LIMIT, changed.accept(tcp)).await?.is_err());
    }
    client.state(ConnectionState::UnknownCertificate(pin)).await;
    drop(client.connection);
    assert_eq!(
        timeout(WATCH, client.events.recv()).await?,
        Some(Update::Event(Event::State(ConnectionState::Disconnected)))
    );
    assert!(timeout(WATCH, client.events.recv()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn rejects_video_outside_the_current_layout() -> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    let (mut socket, _) = client.connected(true).await?;
    for (stripe, parts, y) in [(1, 1, 0), (0, 2, 0), (0, 1, 1)] {
        let mut data = vec![0; VideoPacket::HEADER + 1];
        data[0] = 1;
        data[10] = stripe;
        data[12] = parts;
        data[15] = y;
        send(&mut socket, Message::binary(data)).await;
    }
    send(&mut socket, Message::text(r#"{"t":"mic","on":false}"#)).await;
    assert_eq!(client.next().await, Update::Event(Event::Microphone(false)));
    Ok(())
}

#[tokio::test]
async fn the_previous_queue_cannot_send_on_the_new_socket() -> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    let (_old, first) = client.connected(true).await?;
    let queue = client.connection.open.0.lock().clone().expect("connected");
    client.connection.retry_now();
    assert_eq!(client.next().await, Update::End(first.id));
    let (mut socket, second) = client.connected(true).await?;
    client.connection.presented(first.id);
    queue.send(Message::text("r"));
    client.connection.send(Command::Keyframe);
    assert_eq!(read(&mut socket).await, Message::text("kf"));
    client.connection.presented(second.id);
    Ok(())
}

/// Run against the loopback-only voxl on a private Xvfb, with --stripes=2.
/// Drop a video datagram here, inside the viewer, never on a real interface.
#[tokio::test]
#[ignore = "needs VOXL_QUIC_URL on a private Xvfb"]
async fn real_direct() {
    let url = Url::parse(&std::env::var("VOXL_QUIC_URL").expect("private server")).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(!matches!(url.port(), None | Some(6901 | 16902)));
    let machine = Machine {
        id: uuid::Uuid::new_v4(),
        name: "test".into(),
        url,
        os: None,
        certificate: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = Connection::new(
        &tokio::runtime::Handle::current(),
        machine,
        String::new(),
        LIMIT,
        Arc::new(Recorder(tx)),
    );
    c.set_video(true);
    c.start();
    let mut began = None;
    for phase in 0..5 {
        match phase {
            // First lose one data shard, then simulate a broken UDP link.
            1 | 4 => {
                c.control
                    .send(Control::LoseVideo { all: phase == 4 })
                    .unwrap();
                sleep(Duration::from_millis(100)).await;
                c.send(Command::Keyframe);
            }
            2 => c.set_direct(false),
            3 => c.set_direct(true),
            _ => (),
        }
        timeout(Duration::from_secs(6), async {
            let mut parts = 0;
            let mut current = None;
            loop {
                match rx.recv().await.expect("still connected") {
                    Update::Begin(s) => assert!(began.replace(s.id).is_none()),
                    Update::End(_) => panic!("connection interrupted"),
                    Update::Video(id, p) => {
                        assert_eq!(Some(id), began);
                        c.presented(id);
                        if current != Some(p.frame) {
                            current = Some(p.frame);
                            parts = 0;
                        }
                        parts += 1;
                        if parts == p.parts {
                            c.send(Command::Ack(p.frame));
                            if p.keyframe
                                && matches!(phase, 2 | 4)
                                    == matches!(c.transport(), Transport::Websocket)
                            {
                                break;
                            }
                        }
                    }
                    _ => (),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no complete keyframe in phase {phase}"));
        sleep(Duration::from_millis(250)).await;
        eprintln!("phase {phase} {:?}", c.transport());
        if phase == 1 {
            assert!(
                matches!(c.transport(), Transport::Quic { recovered, loss_pct } if recovered > 0 && loss_pct > 0.)
            )
        }
    }
    c.stop();
}

#[tokio::test]
async fn acknowledges_each_whole_frame_once_and_keeps_the_socket_after_a_bad_offer()
-> io::Result<()> {
    let mut client = Client::new(true, LIMIT).await?;
    let (mut socket, _) = client.connected(true).await?;
    let hello = r#"{"t":"hello","w":640,"h":480,"stripes":[[0,240],[240,240]]}"#;
    let stream = client.hello(&mut socket, hello).await;
    send(
        &mut socket,
        Message::text(r#"{"t":"quic","port":0,"key":"","hashes":[],"addrs":[]}"#),
    )
    .await;
    assert_eq!(read(&mut socket).await, Message::text("qt,0"));
    for stripe in [0, 0, 1, 1] {
        let mut d = [0; 17];
        d[0] = 1;
        d[5] = 42;
        d[10] = stripe;
        d[11] = 2;
        d[12] = 2;
        d[15] = 240 * stripe;
        send(&mut socket, Message::binary(d.to_vec())).await;
        assert!(matches!(client.next().await,Update::Video(id,_) if id==stream.id));
        if stripe == 0 {
            client.connection.send(Command::ReleaseAll);
            assert_eq!(read(&mut socket).await, Message::text("r"));
        }
    }
    client.connection.send(Command::ReleaseAll);
    assert_eq!(read(&mut socket).await, Message::text("g,42"));
    assert_eq!(read(&mut socket).await, Message::text("r"));
    Ok(())
}
