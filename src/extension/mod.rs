//! Local, camera-only channel for the bundled Meet extension. Never expose this
//! listener on the desktop streaming port, even with authentication disabled.
mod install;
pub use install::install;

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
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use parking_lot::Mutex;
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
}

impl Relay {
    pub(crate) fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            feed: Mutex::default(),
            output: broadcast::channel(4).0,
        })
    }

    #[cfg(test)]
    pub(crate) fn owner(&self) -> Option<u64> {
        self.feed.lock().owner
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

pub async fn listen(hub: Arc<Hub>) -> io::Result<Arc<Relay>> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, install::pairing()?.as_bytes());
    let listener = tokio::net::TcpListener::bind(ADDRESS)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("cannot bind {ADDRESS}: {e}")))?;
    let relay = Relay::new(hub);
    let app = Router::new()
        .route("/camera", get(upgrade))
        .with_state((relay.clone(), Arc::new(key)));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            log::warn!("camera extension stopped: {e}");
        }
    });
    log::info!("Google Meet camera relay listening on {ADDRESS}");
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

async fn upgrade(
    State(channel): State<Channel>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !extension_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(128)
        .max_frame_size(128)
        .on_upgrade(move |socket| stream(socket, channel))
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

async fn stream(mut ws: WebSocket, (relay, key): Channel) {
    if !matches!(
        timeout(Duration::from_secs(5), pair(&mut ws, &key)).await,
        Ok(Some(()))
    ) {
        return;
    }
    let mut rx = relay.subscribe();
    loop {
        let message = tokio::select! {
            input = ws.recv() => match input {
                Some(Ok(Message::Text(t))) if t == "ping" => Message::Text("pong".into()),
                Some(Ok(Message::Text(t))) if t == "kf" => {
                    relay.keyframe(&mut relay.feed.lock());
                    continue
                }
                _ => break,
            },
            frame = rx.recv() => match frame {
                Ok(msg) => msg,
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
    relay.unsubscribe(rx);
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
}
