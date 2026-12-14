//! Optional second authenticated WebSocket. Only the existing desktop session
//! may grant microphone ownership. Its one-use ticket never appears in a URL.
use crate::hub::{Client, Out};
use crate::mic::MicMsg;
use crate::server::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use std::time::{Duration, Instant};
use tokio::time::timeout;

pub(crate) struct Ticket {
    key: String,
    claimed: bool,
    issued: Instant,
}

pub(crate) fn offer(client: &Client) {
    let key = crate::login::random_password();
    let msg = serde_json::json!({"t":"voice","key":key});
    *client.voice.lock() = Some(Ticket {
        key,
        claimed: false,
        issued: Instant::now(),
    });
    client.send(Out::Text(msg.to_string()));
}

pub(crate) async fn upgrade(ws: WebSocketUpgrade, State(s): State<AppState>) -> Response {
    if s.read_only || s.mic.is_none() {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(2048)
        .on_upgrade(move |socket| receive(socket, s))
}

async fn receive(mut ws: WebSocket, s: AppState) {
    let wait = Duration::from_secs(4);
    let Ok(Some(Ok(Message::Text(key)))) = timeout(wait, ws.recv()).await else {
        return;
    };
    let Some(client) = s
        .hub
        .clients
        .lock()
        .iter()
        .find(|c| {
            let mut grant = c.voice.lock();
            let Some(ticket) = grant.as_mut() else {
                return false;
            };
            if ticket.claimed || ticket.key != key.as_str() || ticket.issued.elapsed() > wait {
                return false;
            }
            ticket.claimed = true;
            true
        })
        .cloned()
    else {
        return;
    };
    if ws.send(Message::Text("ready".into())).await.is_err() {
        return;
    }
    let Some(tx) = s.mic else { return };
    let mut clock = Clock::default();
    let mut ack = 0;
    let mut dropped = 0u32;
    while let Ok(Some(Ok(msg))) = timeout(wait, ws.recv()).await {
        let Message::Binary(bytes) = msg else { break };
        // Sender's monotonic milliseconds, then the normal microphone packet.
        if bytes.len() < 6 {
            break;
        }
        let sent = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        let packet = match bytes[4] {
            0x12 if bytes.len() <= 1280 => MicMsg::Opus(client.id, bytes.slice(5..)),
            0x13 if bytes.len() == 1925 => MicMsg::Pcm(client.id, bytes.slice(5..)),
            _ => break,
        };
        {
            // Serialize the last packet with Stop, including a rapid mute/unmute.
            let grant = client.voice.lock();
            if grant.as_ref().is_none_or(|t| t.key != key.as_str()) {
                break;
            }
            if clock.fresh(sent, s.epoch.elapsed().as_millis() as u32) {
                if tx.send(packet).is_err() {
                    break;
                }
            } else {
                dropped = dropped.saturating_add(1);
            }
        }
        if ack == 0 {
            let reply = Message::Text(format!("{sent},{dropped}").into());
            if !matches!(
                timeout(Duration::from_millis(500), ws.send(reply)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        ack = (ack + 1) % 5;
    }
}

// Compare elapsed times rather than requiring matching wall clocks. Keep
// a rolling baseline so small clock drift doesn't penalize long calls.
#[derive(Default)]
struct Clock {
    baseline: Option<i32>,
    since: u32,
}
impl Clock {
    fn fresh(&mut self, sent: u32, now: u32) -> bool {
        let offset = now.wrapping_sub(sent) as i32;
        let best = self.baseline.get_or_insert(offset);
        let extra = offset.wrapping_sub(*best);
        if extra < 0 || (now.wrapping_sub(self.since) > 30_000 && extra < 50) {
            *best = offset;
            self.since = now;
        }
        extra <= 180
    }
}

#[test]
fn stalled_voice_discards_late_speech_and_recovers_across_wrap() {
    let mut clock = Clock::default();
    assert!(clock.fresh(u32::MAX - 19, 500));
    assert!(clock.fresh(0, 530));
    assert!(!clock.fresh(20, 1500));
    assert!(clock.fresh(1000, 1520));
}
