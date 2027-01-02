//! One machine's connection. Mirrors VoxlKit/MachineConnection.swift, without the decoder:
//! video packets go to the sink, and the app's decoder acknowledges frames through the handle.

use crate::clipboard::ClipboardItem;
use crate::library::Machine;
use crate::pacer::PreviewPacer;
use crate::protocol::{
    CLIPBOARD_IMAGE, CLIPBOARD_PART, CLIPBOARD_PART_UP, Command, CursorImage, Hello, MICROPHONE,
    PART_BYTES, Ping, RichText, ServerMessage, VideoPacket,
};
pub use crate::quic::Transport;
use crate::stream::VideoStream;
use crate::{probe, quic, trust};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::http::{HeaderValue, header::AUTHORIZATION};
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, protocol::WebSocketConfig,
};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    /// It was connected and dropped, or the server restarted; trying again.
    Reconnecting,
    /// Nothing answers: asleep, off, or on another network.
    Unreachable,
    /// The machine answers, voxl doesn't.
    NotRunning,
    WrongPassword,
    /// A self-signed certificate (its SHA-256) that isn't the accepted one.
    UnknownCertificate(String),
    /// The secret store didn't give the password, and says why. Nothing was sent.
    PasswordUnavailable(String),
    /// voxl turned the request away and says why.
    Refused(String),
}

impl ConnectionState {
    /// Trying again won't help until the user changes something.
    pub fn needs_user(&self) -> bool {
        matches!(
            self,
            Self::WrongPassword
                | Self::UnknownCertificate(_)
                | Self::PasswordUnavailable(_)
                | Self::Refused(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(ConnectionState),
    Hello(Hello),
    Cursor(CursorImage),
    ClipboardText(String),
    ClipboardImage(Bytes),
    ClipboardRich(RichText),
    /// This client has the machine's microphone, or lost it.
    Microphone(bool),
    Camera {
        on: bool,
        want: bool,
    },
    CameraKeyframe,
    MediaKey {
        camera: bool,
        key: String,
    },
    DisplayError(String),
    /// Twice a second; its pong is already sent.
    Ping(Ping),
}

/// Called on the connection's task, in the order things happened. Must not block.
pub trait Sink: Send + Sync + 'static {
    fn event(&self, event: Event);
    /// Video starts over from a keyframe. Comes before any packet of that stream.
    fn stream_began(&self, stream: VideoStream);
    /// Its video stopped or the connection is gone.
    fn stream_ended(&self, stream: u64);
    fn video(&self, stream: u64, packet: VideoPacket);
    /// An Opus packet. Sent for connected machines, also hidden ones.
    fn audio(&self, packet: Bytes);
    /// Asked on every socket, before requesting video.
    fn wants_exact(&self) -> bool {
        false
    }
    /// Exact pixels, or blocks of them to take back, in order with the video.
    fn exact(&self, _stream: u64, _message: ServerMessage) {}
}

/// A cheap handle; the connection ends with `stop` or when the last handle is dropped.
/// Every method may be called from any thread and returns at once.
#[derive(Clone)]
pub struct Connection {
    control: UnboundedSender<Control>,
    direct: watch::Sender<bool>,
    transport: Arc<Mutex<Transport>>,
    stop: watch::Sender<()>,
    open: Outbox,
}

enum Control {
    #[cfg(test)]
    LoseVideo {
        all: bool,
    },
    Start,
    Retry,
    Video(bool),
    Preview(bool),
    Presented(u64),
}

/// Each socket has its own queue. Nothing sent while offline can reach a later socket.
#[derive(Clone, Default)]
struct Outbox(Arc<Mutex<Option<Arc<Queue>>>>);

struct Queue {
    tx: mpsc::Sender<(Message, OwnedSemaphorePermit)>,
    bytes: Arc<Semaphore>,
    overflow: Arc<Notify>,
    /// The server takes clipboard images in parts.
    parts: AtomicBool,
    media: Arc<crate::uplink::Media>,
}

const QUEUE_BYTES: usize = 64 << 20;

impl Queue {
    fn send(&self, message: Message) {
        // Never block a decoder or silently lose a key release. Reconnect if the
        // peer can't keep up, even if the writer is stuck inside a send.
        let size = u32::try_from(message.len()).unwrap_or(u32::MAX);
        if let Ok(permit) = self.bytes.clone().try_acquire_many_owned(size)
            && self.tx.try_send((message, permit)).is_ok()
        {
            return;
        }
        self.overflow.notify_one();
    }
}

impl Outbox {
    fn command(&self, command: Command) {
        // Choose the socket before copying a potentially large clipboard.
        let queue = self.0.lock().clone();
        if let Some(queue) = queue {
            queue.send(Message::text(command.text()));
        }
    }

    fn binary(&self, tag: u8, data: Bytes) {
        let Some(queue) = self.0.lock().clone() else {
            return;
        };
        let mut frame = Vec::with_capacity(data.len() + 1);
        frame.push(tag);
        frame.extend_from_slice(&data);
        queue.send(Message::binary(frame));
    }

    /// In parts where the server takes them, so that input gets through in between.
    fn clipboard_image(&self, png: &[u8]) {
        let Some(queue) = self.0.lock().clone() else {
            return;
        };
        let size = if queue.parts.load(Ordering::Relaxed) {
            PART_BYTES
        } else {
            usize::MAX
        };
        let mut parts = png.chunks(size).peekable();
        while let Some(part) = parts.next() {
            let mut frame = Vec::with_capacity(part.len() + 1);
            frame.push(if parts.peek().is_some() {
                CLIPBOARD_PART_UP
            } else {
                CLIPBOARD_IMAGE
            });
            frame.extend_from_slice(part);
            queue.send(Message::binary(frame));
        }
    }
}

impl Connection {
    /// Nothing happens before `start`. `timeout` is for the hello and a stream's first picture
    /// (10 seconds in the app).
    pub fn new(
        rt: &tokio::runtime::Handle,
        machine: Machine,
        password: String,
        timeout: Duration,
        sink: Arc<dyn Sink>,
    ) -> Self {
        let (control, inbox) = mpsc::unbounded_channel();
        let open = Outbox::default();
        let (stop, stopped) = watch::channel(());
        let (direct, wanted) = watch::channel(true);
        let transport = Arc::default();
        let worker = Worker {
            wanted,
            transport: Arc::clone(&transport),
            frame: None,
            inbox,
            stopped,
            open: open.clone(),
            sink,
            timeout,
            state: ConnectionState::Disconnected,
            attempt: 0,
            video: false,
            overview: false,
            preview: None,
            rest: None,
            hello: None,
            stream: None,
            deadline: None,
            mac: machine.os.as_deref() == Some("macos"),
        };
        rt.spawn(worker.run(machine, password));
        Self {
            control,
            direct,
            transport,
            stop,
            open,
        }
    }

    /// On by default. Call before start to apply the saved choice, or while live.
    pub fn set_direct(&self, on: bool) {
        self.direct.send_replace(on);
    }

    pub fn transport(&self) -> Transport {
        *self.transport.lock()
    }

    pub fn start(&self) {
        let _ = self.control.send(Control::Start);
    }

    pub fn stop(&self) {
        let _ = self.stop.send(());
        *self.open.0.lock() = None;
    }

    /// Tries again now. A connection that works is left alone.
    pub fn retry_now(&self) {
        let _ = self.control.send(Control::Retry);
    }

    /// Only a machine on screen gets video.
    pub fn set_video(&self, on: bool) {
        let _ = self.control.send(Control::Video(on));
    }

    /// In the overview: a picture now and then, unless it's on screen anyway.
    pub fn set_preview(&self, on: bool) {
        let _ = self.control.send(Control::Preview(on));
    }

    /// A picture of this stream is on screen.
    pub fn presented(&self, stream: u64) {
        let _ = self.control.send(Control::Presented(stream));
    }

    /// Bind outgoing messages to this socket. A clipboard read or microphone
    /// capture can finish after automatic reconnection, before the UI hears of it.
    pub fn current_socket(&self) -> Option<Self> {
        let sender = self.open.0.lock().clone()?;
        Some(Self {
            control: self.control.clone(),
            direct: self.direct.clone(),
            transport: self.transport.clone(),
            stop: self.stop.clone(),
            open: Outbox(Arc::new(Mutex::new(Some(sender)))),
        })
    }

    /// In the order called; dropped while there's no connection.
    pub fn send(&self, command: Command) {
        self.open.command(command);
    }

    pub fn send_clipboard_image(&self, png: Bytes) {
        self.open.clipboard_image(&png);
    }

    /// 20 ms of sound: one mono Opus packet.
    pub fn send_microphone(&self, packet: Bytes) {
        self.open.binary(MICROPHONE, packet);
    }

    pub(crate) fn media(&self) -> Option<Arc<crate::uplink::Media>> {
        Some(self.open.0.lock().as_ref()?.media.clone())
    }

    /// A whole binary message, type byte included.
    pub fn send_binary(&self, message: Bytes) {
        if let Some(queue) = self.open.0.lock().clone() {
            queue.send(Message::binary(message));
        }
    }

    /// Bytes given to this connection that it hasn't passed on to the network yet.
    pub fn queued(&self) -> usize {
        self.open
            .0
            .lock()
            .as_ref()
            .map_or(0, |q| QUEUE_BYTES - q.bytes.available_permits())
    }
}

type Socket = WebSocketStream<trust::Stream>;

pub(crate) async fn connect(machine: &Machine, password: &str, path: &str) -> Option<Socket> {
    let mut url = machine.url.clone();
    let scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    let mut request = url.as_str().into_client_request().ok()?;
    if !password.is_empty() {
        if password.chars().any(char::is_control) {
            return None;
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {password}")).ok()?;
        bearer.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, bearer);
    }
    let stream = trust::connect(&machine.url, machine.certificate.as_deref())
        .await
        .ok()?;
    // Media sockets only ever receive "ready", short ACKs and control frames.
    let limit = if path == "/ws" { 64 << 20 } else { 256 };
    let config = WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit));
    let (socket, _) = client_async_with_config(request, stream, Some(config))
        .await
        .ok()?;
    Some(socket)
}

struct Arriving {
    frame: u32,
    parts: usize,
    seen: [bool; 256],
    count: usize,
}

struct Worker {
    wanted: watch::Receiver<bool>,
    transport: Arc<Mutex<Transport>>,
    frame: Option<Arriving>,
    inbox: UnboundedReceiver<Control>,
    stopped: watch::Receiver<()>,
    open: Outbox,
    sink: Arc<dyn Sink>,
    timeout: Duration,
    state: ConnectionState,
    attempt: u32,
    video: bool,
    overview: bool,
    preview: Option<PreviewPacer>,
    rest: Option<Instant>,
    hello: Option<Hello>,
    stream: Option<u64>,
    /// From the start of the handshake to hello, then until the current picture is shown.
    deadline: Option<Instant>,
    mac: bool,
}

enum Interrupt {
    Stop,
    Retry,
}

fn backoff(attempt: u32, video: bool) -> Duration {
    let cap = if video { 5_000 } else { 30_000 };
    Duration::from_millis((250 << attempt.saturating_sub(1).min(7)).min(cap))
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(when) => sleep_until(when).await,
        None => pending().await,
    }
}

impl Worker {
    fn set(&mut self, state: ConnectionState) {
        if self.state != state {
            self.state = state.clone();
            self.sink.event(Event::State(state));
        }
    }

    async fn run(mut self, machine: Machine, password: String) {
        loop {
            let input = tokio::select! {
                biased;
                _ = self.stopped.changed() => return,
                input = self.inbox.recv() => input,
            };
            match input {
                Some(Control::Start) => break,
                Some(Control::Video(on)) => self.video = on,
                Some(Control::Preview(on)) => self.overview = on,
                None => return,
                _ => {}
            }
        }

        loop {
            // Keep showing a diagnosis while testing whether it's still true.
            if self.attempt == 0 {
                self.set(ConnectionState::Connecting);
            } else if !matches!(
                self.state,
                ConnectionState::NotRunning | ConnectionState::Unreachable
            ) {
                self.set(ConnectionState::Reconnecting);
            }
            let result = self.session(&machine, &password).await;
            *self.transport.lock() = Transport::Websocket;
            *self.open.0.lock() = None;
            self.end_preview();
            self.end_stream();
            self.hello = None;
            // Closing the outbox can wake the writer before the stop branch wins.
            if !matches!(self.stopped.has_changed(), Ok(false)) {
                break;
            }
            let next = match result {
                Ok(()) => self.lost(&machine, &password).await,
                Err(interrupt) => Err(interrupt),
            };
            match next {
                Err(Interrupt::Stop) => break,
                Err(Interrupt::Retry) => self.attempt = 0,
                Ok(()) => {}
            }
        }
        self.set(ConnectionState::Disconnected);
    }

    /// Keep processing visibility and stop/retry requests during a handshake,
    /// diagnosis or back-off. Interrupting drops the outstanding future.
    async fn wait<T>(&mut self, future: impl Future<Output = T>) -> Result<T, Interrupt> {
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                _ = self.stopped.changed() => return Err(Interrupt::Stop),
                input = self.inbox.recv() => self.control(input)?,
                result = &mut future => return Ok(result),
            }
        }
    }

    async fn lost(&mut self, machine: &Machine, password: &str) -> Result<(), Interrupt> {
        if self.state == ConnectionState::Connected {
            self.set(ConnectionState::Reconnecting);
        }
        self.attempt = self.attempt.saturating_add(1);
        if let Some(reason) = self.wait(probe::diagnose(machine, password)).await? {
            self.set(reason);
            if self.state.needs_user() {
                return self.wait(pending()).await;
            }
        }

        // A new WebSocket wakes a Mac's display. Check again after the delay in
        // case the tab was hidden while waiting. A preview never brings it forward.
        if self.video || !self.mac {
            self.wait(sleep(backoff(self.attempt, self.video))).await?;
        }
        if self.mac && !self.video {
            if self.state == ConnectionState::Connecting {
                self.set(ConnectionState::Reconnecting);
            }
            return self.wait(pending()).await;
        }
        Ok(())
    }

    async fn session(&mut self, machine: &Machine, password: &str) -> Result<(), Interrupt> {
        self.deadline = Instant::now().checked_add(self.timeout);
        let handshake = timeout(self.timeout, connect(machine, password, "/ws"));
        let Ok(Some(socket)) = self.wait(handshake).await? else {
            return Ok(());
        };

        let (mut writer, mut reader) = socket.split();
        let (tx, mut commands) = mpsc::channel(8192);
        let overflow = Arc::new(Notify::new());
        let queue = Arc::new(Queue {
            tx,
            bytes: Arc::new(Semaphore::new(QUEUE_BYTES)),
            overflow: overflow.clone(),
            parts: AtomicBool::default(),
            media: Arc::default(),
        });
        if self.sink.wants_exact() {
            queue.send(Message::text(Command::Exact(true).text()));
        }
        queue.send(Message::text(Command::Video(self.video).text()));
        {
            let mut open = self.open.0.lock();
            if !matches!(self.stopped.has_changed(), Ok(false)) {
                return Err(Interrupt::Stop);
            }
            *open = Some(queue);
        }
        // Poll writes independently so a large clipboard image can't stall
        // the reader, the watchdog or a request to stop.
        let write = async move {
            while let Some((message, _permit)) = commands.recv().await {
                let sent = timeout(Duration::from_secs(10), writer.send(message)).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
            }
        };
        tokio::pin!(write);
        let overflowed = overflow.notified();
        tokio::pin!(overflowed);
        // The clipboard message that is coming in parts, without a type byte.
        let mut clipboard = Vec::new();
        let mut direct = quic::Session::new(*self.wanted.borrow_and_update());
        loop {
            if !matches!(self.stopped.has_changed(), Ok(false)) {
                return Err(Interrupt::Stop);
            }
            if self.deadline.is_some_and(|at| Instant::now() >= at) {
                return Ok(());
            }
            tokio::select! {
                _ = self.stopped.changed() => return Err(Interrupt::Stop),
                _ = &mut overflowed => return Ok(()),
                input = self.inbox.recv() => match input {
                    #[cfg(test)]
                    Some(Control::LoseVideo { all }) => direct.lose_video(all),
                    input => self.control(input)?,
                },
                _ = &mut write => return Ok(()),
                _ = until(self.deadline) => return Ok(()),
                _ = until(self.rest) => {
                    self.rest = None;
                    self.start_preview();
                }
                changed = self.wanted.changed() => {
                    if changed.is_err() { return Err(Interrupt::Stop); }
                    direct.allow(*self.wanted.borrow_and_update());
                }
                _ = direct.next() => {}
                next = reader.next() => {
                    let parsed = match next {
                        Some(Ok(Message::Text(text))) => ServerMessage::parse_text(&text),
                        Some(Ok(Message::Binary(data))) => match data.first() {
                            Some(&CLIPBOARD_PART) => {
                                if data.len() != PART_BYTES + 1
                                    || clipboard.len() + data.len() > ClipboardItem::MAX_BYTES
                                {
                                    return Ok(());
                                }
                                clipboard.extend_from_slice(&data[1..]);
                                self.open.command(Command::ClipboardParts);
                                None
                            }
                            Some(&kind @ (4 | 8)) if !clipboard.is_empty() => {
                                if !(2..=PART_BYTES + 1).contains(&data.len())
                                    || clipboard.len() + data.len() > ClipboardItem::MAX_BYTES + 1
                                {
                                    return Ok(());
                                }
                                let mut whole = Vec::with_capacity(clipboard.len() + data.len());
                                whole.push(kind);
                                whole.append(&mut clipboard);
                                whole.extend_from_slice(&data[1..]);
                                ServerMessage::parse_binary(whole.into())
                            }
                            _ => ServerMessage::parse_binary(data),
                        },
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(()),
                        _ => continue, // tungstenite handles WebSocket ping/pong.
                    };
                    if !matches!(self.stopped.has_changed(), Ok(false)) {
                        return Err(Interrupt::Stop);
                    }
                    match parsed {
                        Some(ServerMessage::QuicOffer(offer)) => {
                            direct.offer(machine.url.host_str().unwrap_or_default(), offer);
                        }
                        Some(ServerMessage::QuicEpoch(seq)) => direct.epoch(seq),
                        Some(message) => {
                            match &message {
                                ServerMessage::Hello(_) => direct.hello(),
                                ServerMessage::Ping(ping) => direct.ping(ping),
                                ServerMessage::Video(_) => direct.websocket(),
                                _ => {}
                            }
                            if !self.receive(message) { return Ok(()); }
                        }
                        None => {}
                    }
                }
            }
            *self.transport.lock() = direct.transport();
            for output in direct.drain() {
                match output {
                    quic::Output::Media(data) => {
                        if let Some(message @ (ServerMessage::Audio(_) | ServerMessage::Video(_))) =
                            ServerMessage::parse_binary(data)
                        {
                            self.receive(message);
                        }
                    }
                    quic::Output::Send(text) => {
                        if let Some(q) = self.open.0.lock().clone() {
                            q.send(Message::text(text));
                        }
                    }
                }
            }
        }
    }

    fn control(&mut self, input: Option<Control>) -> Result<(), Interrupt> {
        use ConnectionState::*;
        match input {
            None => return Err(Interrupt::Stop),
            Some(Control::Retry) if self.state != Connected || self.deadline.is_some() => {
                return Err(Interrupt::Retry);
            }
            Some(Control::Presented(id)) if self.stream == Some(id) && self.deadline.is_some() => {
                self.deadline = None;
                self.attempt = 0;
            }
            Some(Control::Video(on)) if on != self.video => {
                self.video = on;
                self.end_preview();
                if self.hello.is_some() {
                    if on {
                        self.start_stream();
                    } else {
                        self.end_stream();
                    }
                }
                self.open.command(Command::Video(on));
                self.start_preview();
                if on && matches!(self.state, Unreachable | NotRunning | Reconnecting) {
                    return Err(Interrupt::Retry);
                }
            }
            Some(Control::Preview(on)) if on != self.overview => {
                self.overview = on;
                if on {
                    self.start_preview();
                } else {
                    if self.preview.is_some() {
                        self.open.command(Command::Video(false));
                    }
                    self.end_preview();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// False when the server asks us to close this socket.
    fn receive(&mut self, message: ServerMessage) -> bool {
        match message {
            ServerMessage::Hello(hello) => {
                if let Some(os) = &hello.os {
                    self.mac = os == "macos";
                }
                if hello.clipboard_parts
                    && let Some(queue) = &*self.open.0.lock()
                    && !queue.parts.swap(true, Ordering::Relaxed)
                {
                    // Hosts that send parts know this one too.
                    queue.send(Message::text(Command::ClipboardRich.text()));
                    queue.send(Message::text(Command::ClipboardParts.text()));
                }
                self.hello = Some(hello.clone());
                self.sink.event(Event::Hello(hello));
                self.end_preview();
                self.start_stream();
                self.set(ConnectionState::Connected);
                self.start_preview();
            }
            ServerMessage::Ping(ping) => {
                self.open.command(Command::Pong(ping.stamp.clone()));
                self.sink.event(Event::Ping(ping));
            }
            ServerMessage::Video(packet) => {
                if let Some(id) = self.stream
                    && (self.video || self.preview.is_some())
                    && let Some(hello) = &self.hello
                    && packet.parts <= hello.stripes.len()
                    && hello
                        .stripes
                        .get(packet.stripe)
                        .is_some_and(|s| s.y == packet.y)
                {
                    let (frame, parts) = (packet.frame, packet.parts);
                    // Parts are contiguous. A duplicate stripe does not complete a frame.
                    if self.frame.as_ref().is_none_or(|f| f.frame != frame) {
                        self.frame = Some(Arriving {
                            frame,
                            parts,
                            seen: [false; 256],
                            count: 0,
                        });
                    }
                    if let Some(f) = &mut self.frame
                        && f.parts == parts
                        && !f.seen[packet.stripe]
                    {
                        f.seen[packet.stripe] = true;
                        f.count += 1;
                        if f.count == parts {
                            self.open.command(Command::Received(frame));
                        }
                    }
                    self.sink.video(id, packet);
                    if self
                        .preview
                        .as_mut()
                        .is_some_and(|p| p.received(frame, parts, Instant::now()))
                    {
                        self.end_preview();
                        self.open.command(Command::Video(false));
                        self.rest = Some(Instant::now() + PreviewPacer::REST);
                    }
                }
            }
            ServerMessage::Cursor(image) => self.sink.event(Event::Cursor(image)),
            ServerMessage::Audio(packet) => self.sink.audio(packet),
            ServerMessage::Clipboard(text) => self.sink.event(Event::ClipboardText(text)),
            ServerMessage::ClipboardImage(png) => self.sink.event(Event::ClipboardImage(png)),
            ServerMessage::ClipboardRich(rich) => self.sink.event(Event::ClipboardRich(rich)),
            ServerMessage::Microphone(on) => self.sink.event(Event::Microphone(on)),
            ServerMessage::Camera { on, want } => self.sink.event(Event::Camera { on, want }),
            ServerMessage::CameraKeyframe => self.sink.event(Event::CameraKeyframe),
            ServerMessage::MediaKey { camera, key } => {
                self.sink.event(Event::MediaKey { camera, key })
            }
            ServerMessage::DisplayError(why) => self.sink.event(Event::DisplayError(why)),
            message @ (ServerMessage::Patch(_) | ServerMessage::ClearPatches(_)) => {
                if let Some(id) = self.stream {
                    self.sink.exact(id, message);
                }
            }
            ServerMessage::QuicOffer(_) | ServerMessage::QuicEpoch(_) => {}
            ServerMessage::Close => return false,
        }
        true
    }

    fn start_stream(&mut self) {
        let Some(hello) = &self.hello else { return };
        // A resize replaces the stream, but it isn't a first picture. Give a
        // fresh timeout only after the handshake or an actual presentation.
        if self.video && (self.stream.is_none() || self.deadline.is_none()) {
            self.deadline = Instant::now().checked_add(self.timeout);
        }
        self.frame = None;
        let stream = VideoStream::new(hello);
        self.stream = Some(stream.id);
        self.sink.stream_began(stream);
        if !self.video {
            self.deadline = None;
            self.attempt = 0;
        }
    }

    fn end_stream(&mut self) {
        self.deadline = None;
        if let Some(id) = self.stream.take() {
            self.sink.stream_ended(id);
        }
    }

    fn start_preview(&mut self) {
        if self.overview && !self.video && self.hello.is_some() && self.preview.is_none() {
            self.preview = Some(PreviewPacer::default());
            self.start_stream();
            self.open.command(Command::Video(true));
        }
    }

    // Don't end the stream. Its last picture may still be on the way to the display.
    fn end_preview(&mut self) {
        self.rest = None;
        self.preview = None;
    }
}

#[test]
fn asynchronous_senders_do_not_follow_a_reconnect() {
    let (control, _) = mpsc::unbounded_channel();
    let queue = || {
        let (tx, rx) = mpsc::channel(4);
        let (bytes, overflow) = (Arc::new(Semaphore::new(1024)), Arc::default());
        (
            Arc::new(Queue {
                tx,
                bytes,
                overflow,
                parts: AtomicBool::default(),
                media: Arc::default(),
            }),
            rx,
        )
    };
    let connection = Connection {
        control,
        direct: watch::channel(true).0,
        transport: Arc::default(),
        stop: watch::channel(()).0,
        open: Outbox::default(),
    };
    assert!(connection.current_socket().is_none());
    let (first, mut old) = queue();
    *connection.open.0.lock() = Some(first);
    let bound = connection.current_socket().unwrap();
    bound.send(Command::Microphone(true));
    assert_eq!(old.try_recv().unwrap().0, Message::text("mi,1"));
    drop(old);
    let (second, mut new) = queue();
    *connection.open.0.lock() = Some(second);
    bound.send_microphone(Bytes::from_static(b"late"));
    bound.send_clipboard_image(Bytes::from_static(b"late"));
    connection.send(Command::Video(true));
    assert_eq!(new.try_recv().unwrap().0, Message::text("v,1"));
}

#[cfg(test)]
mod tests;
