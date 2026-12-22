//! Local camera and microphone channels for the bundled Meet extension. Never expose this
//! listener on the desktop streaming port, even with authentication disabled.
mod install;
#[cfg(any(target_os = "macos", test))]
mod mac_clock;
pub use install::install;
#[cfg(target_os = "macos")]
pub(crate) use mac_clock::check_mic_clock;

use crate::hub::{Hub, Out};
use crate::webcam::{parse_frame, Camera};
use axum::{
    extract::{
        ws::{Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    serve::ListenerExt,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use ring::hmac;
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::broadcast;
use tokio::time::timeout;

const ADDRESS: &str = "127.0.0.1:16902";

#[derive(Default)]
struct Feed {
    owner: Option<u64>,
    next: Option<u32>,
    asked: Option<Instant>,
    window: Option<Instant>,
    frames: u32,
}

pub struct Relay {
    hub: Arc<Hub>,
    feed: Mutex<Feed>,
    output: broadcast::Sender<Message>,
    audio: broadcast::Sender<Message>,
    /// Wakes `mic-out` when `audio.receiver_count()` transitions from 0.
    audio_wait: Arc<(Mutex<()>, Condvar)>,
}

const PERIOD: Duration = Duration::from_millis(20);

fn sleep_tick(due: &mut Instant) {
    *due += PERIOD;
    std::thread::sleep(due.saturating_duration_since(Instant::now()));
    if due.elapsed() > PERIOD {
        *due = Instant::now();
    }
}

impl Relay {
    pub(crate) fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            feed: Mutex::default(),
            output: broadcast::channel(4).0,
            audio: broadcast::channel(5).0,
            audio_wait: Arc::new((Mutex::new(()), Condvar::new())),
        })
    }

    fn subscribe_audio(&self) -> broadcast::Receiver<Message> {
        let _guard = self.audio_wait.0.lock();
        let rx = self.audio.subscribe();
        self.audio_wait.1.notify_all();
        rx
    }

    /// Reuse the native microphone decoder, ownership rules and jitter queue.
    /// Send 20 ms of mono 48 kHz signed PCM at a time, including silence on mute.
    pub fn microphone(&self) -> std::sync::mpsc::Sender<crate::mic::MicMsg> {
        let audio = self.audio.clone();
        let audio_wait = self.audio_wait.clone();
        crate::mic::start(
            move |queue| {
                let mut frame = [0i16; crate::mic::FRAME];
                let mut bytes = [0u8; crate::mic::FRAME * 2];
                let mut due = Instant::now();
                #[cfg(target_os = "macos")]
                let mut clock = None;
                // Nobody listened until now, whether or not this thread got to park:
                // a listener may be there before its first pass.
                let mut idle = true;
                loop {
                    if audio.receiver_count() == 0 {
                        #[cfg(target_os = "macos")]
                        {
                            clock = None;
                        }
                        let (lock, cv) = &*audio_wait;
                        let mut g = lock.lock();
                        while audio.receiver_count() == 0 {
                            cv.wait(&mut g);
                        }
                        drop(g);
                        idle = true;
                        continue;
                    }
                    if std::mem::take(&mut idle) {
                        crate::mic::clear(&queue);
                        due = Instant::now();
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if queue.lock().needs_precise_timer(true, Instant::now()) {
                            clock
                                .get_or_insert_with(mac_clock::Clock::new)
                                .tick(&mut due);
                        } else {
                            clock = None;
                            if crate::mic::Queue::wait_for_audio(&queue, due + PERIOD) {
                                // Recheck demand and start the precise timer immediately.
                                due = Instant::now();
                                continue;
                            }
                            sleep_tick(&mut due);
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    sleep_tick(&mut due);
                    crate::mic::next_frame(&queue, &mut frame);
                    if audio.receiver_count() == 0 {
                        continue;
                    }
                    for (chunk, sample) in bytes.chunks_exact_mut(2).zip(frame) {
                        chunk.copy_from_slice(&sample.to_le_bytes());
                    }
                    let _ = audio.send(Message::Text(STANDARD.encode(bytes).into()));
                }
            },
            self.hub.clone(),
        )
    }

    pub(crate) fn microphone_in_use(&self) -> bool {
        self.audio.receiver_count() != 0
    }

    #[cfg(test)]
    pub(crate) fn owner(&self) -> Option<u64> {
        self.feed.lock().owner
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn watch_camera(&self) -> broadcast::Receiver<Message> {
        self.subscribe()
    }

    fn tell(&self, id: u64, msg: String) {
        if let Some(c) = self.hub.clients.lock().iter().find(|c| c.id == id) {
            c.send(Out::Text(msg));
        }
    }

    fn demand(&self, feed: &Feed) {
        if let Some(id) = feed.owner {
            let want = self.output.receiver_count() != 0;
            self.tell(id, format!(r#"{{"t":"cam","on":true,"want":{want}}}"#));
        }
    }

    fn keyframe(&self, feed: &mut Feed) {
        if let Some(id) = feed.owner {
            if feed
                .asked
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
            {
                self.tell(id, r#"{"t":"camkf"}"#.into());
                feed.asked = Some(Instant::now());
            }
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<Message> {
        let mut feed = self.feed.lock();
        let rx = self.output.subscribe();
        if self.output.receiver_count() == 1 {
            feed.next = None;
            self.demand(&feed);
        } else {
            self.keyframe(&mut feed);
        }
        rx
    }

    fn unsubscribe(&self, rx: broadcast::Receiver<Message>) {
        let feed = self.feed.lock();
        drop(rx);
        if self.output.receiver_count() == 0 {
            self.demand(&feed);
        }
    }
}

fn reset() -> Message {
    Message::Text("reset".into())
}

impl Camera for Relay {
    fn start(&self, client: u64) {
        let mut feed = self.feed.lock();
        if let Some(id) = feed.owner.filter(|id| *id != client) {
            self.tell(id, r#"{"t":"cam","on":false}"#.into());
        }
        *feed = Feed {
            owner: Some(client),
            ..Feed::default()
        };
        let _ = self.output.send(reset());
        self.demand(&feed);
    }

    fn stop(&self, client: u64) {
        let mut feed = self.feed.lock();
        if feed.owner == Some(client) {
            *feed = Feed::default();
            let _ = self.output.send(reset());
        }
    }

    fn frame(&self, client: u64, msg: Bytes) {
        let mut feed = self.feed.lock();
        if feed.owner != Some(client) || self.output.receiver_count() == 0 {
            return;
        }
        let Some(frame) = parse_frame(&msg) else {
            return;
        };
        if feed
            .window
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            feed.window = Some(Instant::now());
            feed.frames = 0;
        }
        if feed.frames >= 2 * crate::webcam::FPS {
            return;
        }
        feed.frames += 1;
        if !frame.key && feed.next != Some(frame.seq) {
            feed.next = None;
            self.keyframe(&mut feed);
            return;
        }
        feed.next = Some(frame.seq.wrapping_add(1));
        // Chrome extension ports transport JSON. Encode once for all Meet tabs.
        let _ = self.output.send(Message::Text(STANDARD.encode(msg).into()));
    }
}

type Channel = (Arc<Relay>, Arc<hmac::Key>);

pub async fn listen(hub: Arc<Hub>, video: bool, audio: bool) -> io::Result<Arc<Relay>> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, install::pairing()?.as_bytes());
    let listener = tokio::net::TcpListener::bind(ADDRESS)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("cannot bind {ADDRESS}: {e}")))?;
    // Don't let TCP hold a new 20 ms frame for an earlier frame's ACK.
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    let relay = Relay::new(hub);
    let mut app = Router::new();
    if video {
        app = app.route("/camera", get(upgrade::<false>));
    }
    if audio {
        app = app.route("/microphone", get(upgrade::<true>));
    }
    let app = app.with_state((relay.clone(), Arc::new(key)));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            log::warn!("camera extension stopped: {e}");
        }
    });
    log::info!("Google Meet relay listening on {ADDRESS}");
    Ok(relay)
}

fn extension_origin(headers: &HeaderMap) -> bool {
    headers.get("host").is_some_and(|h| h == ADDRESS)
        && headers
            .get("origin")
            .and_then(|o| o.to_str().ok())
            .and_then(|o| o.strip_prefix("chrome-extension://"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
}

async fn upgrade<const AUDIO: bool>(
    State(channel): State<Channel>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !extension_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(128)
        .max_frame_size(128)
        .on_upgrade(move |socket| stream(socket, channel, AUDIO))
}

// Both ends prove possession of the per-install secret. The worker also
// authenticates the server in case another app has taken the loopback port.
async fn pair(ws: &mut WebSocket, key: &hmac::Key) -> Option<()> {
    let Message::Text(client) = ws.recv().await?.ok()? else {
        return None;
    };
    if client.len() != 32 || !client.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let server = crate::login::random_password();
    let challenge = format!("{client}:{server}");
    let tag = hmac::sign(key, format!("server:{challenge}").as_bytes());
    ws.send(Message::Text(
        format!("{server}:{}", STANDARD.encode(tag)).into(),
    ))
    .await
    .ok()?;
    let Message::Text(proof) = ws.recv().await?.ok()? else {
        return None;
    };
    let tag = STANDARD.decode(proof.as_bytes()).ok()?;
    hmac::verify(key, format!("client:{challenge}").as_bytes(), &tag).ok()
}

async fn stream(mut ws: WebSocket, (relay, key): Channel, audio: bool) {
    if !matches!(
        timeout(Duration::from_secs(5), pair(&mut ws, &key)).await,
        Ok(Some(()))
    ) {
        return;
    }
    let mut rx = if audio {
        relay.subscribe_audio()
    } else {
        relay.subscribe()
    };
    loop {
        let message = tokio::select! {
            input = ws.recv() => match input {
                Some(Ok(Message::Text(t))) if t == "ping" => Message::Text("pong".into()),
                Some(Ok(Message::Text(t))) if !audio && t == "kf" => {
                    relay.keyframe(&mut relay.feed.lock());
                    continue
                }
                _ => break,
            },
            frame = rx.recv() => match frame {
                Ok(msg) => msg,
                Err(broadcast::error::RecvError::Lagged(_)) if audio => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    relay.keyframe(&mut relay.feed.lock());
                    reset()
                }
                Err(_) => break,
            }
        };
        if !matches!(
            timeout(Duration::from_secs(2), ws.send(message)).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
    if !audio {
        relay.unsubscribe(rx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_extension_origins_on_the_local_address() {
        let mut h = HeaderMap::new();
        h.insert("host", ADDRESS.parse().unwrap());
        for bad in ["https://meet.google.com", "null", "chrome-extension://a"] {
            h.insert("origin", bad.parse().unwrap());
            assert!(!extension_origin(&h));
        }
        h.insert(
            "origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        assert!(extension_origin(&h));
        h.insert("host", "example.org".parse().unwrap());
        assert!(!extension_origin(&h));
    }

    #[test]
    fn takeover_stops_the_old_sender_and_gaps_require_a_keyframe() {
        let relay = Relay::new(Hub::new());
        relay.start(1);
        let mut rx = relay.subscribe();
        let send = |id, key, seq| relay.frame(id, Bytes::from(vec![0x14, key, 0, 0, 0, seq, 1]));
        send(1, 0, 0);
        assert!(rx.try_recv().is_err());
        send(1, 1, 1);
        assert_ne!(rx.try_recv().unwrap(), reset());
        send(1, 0, 3);
        send(1, 0, 2);
        assert!(rx.try_recv().is_err());
        relay.start(2);
        assert_eq!(rx.try_recv().unwrap(), reset());
        relay.stop(1);
        send(1, 1, 4);
        assert!(rx.try_recv().is_err());
        send(2, 1, 0);
        assert_ne!(rx.try_recv().unwrap(), reset());
        relay.stop(2);
        assert_eq!(rx.try_recv().unwrap(), reset());
        relay.unsubscribe(rx);
        assert_eq!(relay.output.receiver_count(), 0);
    }

    #[test]
    fn microphone_writer_parks_when_idle_and_wakes_on_subscriber() {
        let relay = Relay::new(Hub::new());
        let mic = relay.microphone();
        // Briefly let mic-out park with zero subscribers.
        std::thread::sleep(Duration::from_millis(40));
        assert!(!relay.microphone_in_use());

        // Fill the jitter queue while mic-out is parked (no Meet listener).
        mic.send(crate::mic::MicMsg::Start(1)).unwrap();
        let stale_pcm: Vec<u8> = [1234i16; crate::mic::FRAME]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        for _ in 0..8 {
            mic.send(crate::mic::MicMsg::Pcm(1, Bytes::from(stale_pcm.clone())))
                .unwrap();
        }
        // Long enough for the decoder to queue it all on a busy machine.
        std::thread::sleep(Duration::from_millis(200));

        // Subscribing wakes mic-out and clears the stale pre-subscription backlog so
        // the first frame emitted is silence rather than 120 ms old audio.
        let mut rx = relay.subscribe_audio();
        assert!(relay.microphone_in_use());
        let start = Instant::now();
        let mut first = None;
        while start.elapsed() < Duration::from_millis(300) {
            if let Ok(Message::Text(txt)) = rx.try_recv() {
                first = Some(txt);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = first.expect("mic-out did not wake on subscriber");
        let decoded = STANDARD.decode(first.as_bytes()).unwrap();
        assert_eq!(decoded.len(), crate::mic::FRAME * 2);
        assert!(
            decoded.iter().all(|&b| b == 0),
            "stale audio from before subscription leaked after wake"
        );
        drop(rx);
        assert!(!relay.microphone_in_use());
    }
}
