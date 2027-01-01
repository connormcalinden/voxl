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
        Ok(Self { listener, connection, events })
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
        timeout(LIMIT, self.events.recv()).await.expect("event timeout").expect("event")
    }

    async fn state(&mut self, state: ConnectionState) {
        assert_eq!(self.next().await, Update::Event(Event::State(state)));
    }

    async fn stream(&mut self) -> VideoStream {
        let Update::Begin(stream) = self.next().await else { panic!("expected stream") };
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
        assert_eq!(read(&mut socket).await, Message::text(Command::Video(video).text()));
        let stream = self.hello(&mut socket, HELLO).await;
        self.state(ConnectionState::Connected).await;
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
    timeout(LIMIT, socket.next()).await.expect("read timeout").expect("message").expect("read")
}

async fn send(socket: &mut Socket, message: Message) {
    timeout(LIMIT, socket.send(message)).await.expect("send timeout").expect("send");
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
    assert!(matches!(client.next().await, Update::Event(Event::ClipboardImage(b)) if b == &b"\x89PNG\r\n\x1a\n"[..]));
    assert_eq!(client.next().await, Update::Audio(Bytes::from_static(b"sound")));
    assert_eq!(client.next().await, Update::Event(Event::Microphone(false)));
    Ok(())
}
