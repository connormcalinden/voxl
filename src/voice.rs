//! Optional authenticated microphone and camera WebSockets. Only /ws may
//! start a share. Each device has one owner and its own short-lived ticket.
use crate::hub::{Client, Hub, Out};
use crate::mic::MicMsg;
use crate::server::AppState;
use crate::webcam;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(4);
/// Shared fallback with the same timestamp and payload as a dedicated socket.
pub(crate) const TIMED: u8 = 0x16;

#[derive(Default)]
pub(crate) struct Share(Mutex<Option<Grant>>);

struct Grant {
    owner: u64,
    key: String,
    claimed: bool,
    issued: Instant,
    clock: Clock,
}

#[derive(Clone, Copy)]
pub(crate) enum Device {
    Mic,
    Camera,
}

impl Device {
    fn share(self, hub: &Hub) -> &Share {
        match self {
            Self::Mic => &hub.voice,
            Self::Camera => &hub.webcam,
        }
    }

    fn enabled(self, s: &AppState) -> bool {
        !s.read_only
            && match self {
                Self::Mic => s.mic.is_some(),
                Self::Camera => s.camera.is_some(),
            }
    }

    /// Keep the ownership change ordered with the last frame on either
    /// socket. A retry must never steal a device back or reset the decoder.
    pub(crate) fn offer(self, s: &AppState, c: &Client, renew: bool) {
        if !self.enabled(s) {
            return;
        }
        let mut share = self.share(&s.hub).0.lock();
        let clock = if renew {
            let Some(old) = share.as_mut().filter(|g| g.owner == c.id) else {
                return;
            };
            std::mem::take(&mut old.clock)
        } else {
            match self {
                Self::Mic => {
                    let _ = s.mic.as_ref().unwrap().send(MicMsg::Start(c.id));
                }
                Self::Camera => s.camera.as_ref().unwrap().start(c.id),
            }
            Clock::default()
        };
        let kind = match self {
            Self::Mic => "voice",
            Self::Camera => "webcam",
        };
        let key = crate::login::random_password();
        let msg = serde_json::json!({"t":kind,"key":key});
        *share = Some(Grant {
            owner: c.id,
            key,
            claimed: false,
            issued: Instant::now(),
            clock,
        });
        c.send(Out::Text(msg.to_string()));
    }

    pub(crate) fn stop(self, s: &AppState, id: u64) {
        let mut share = self.share(&s.hub).0.lock();
        if share.as_ref().is_none_or(|g| g.owner != id) {
            return;
        }
        *share = None;
        match self {
            Self::Mic => {
                let _ = s.mic.as_ref().unwrap().send(MicMsg::Stop(id));
            }
            Self::Camera => s.camera.as_ref().unwrap().stop(id),
        }
    }

    fn claim(self, hub: &Hub, key: &str) -> Option<u64> {
        let mut share = self.share(hub).0.lock();
        let grant = share.as_mut()?;
        if grant.claimed || grant.key != key || grant.issued.elapsed() > WAIT {
            return None;
        }
        grant.claimed = true;
        Some(grant.owner)
    }

    /// None terminates an obsolete or invalid socket. Some(false) is a
    /// recoverable late packet that the sender should count in its stats.
    fn deliver(self, s: &AppState, id: u64, key: Option<&str>, frame: Bytes) -> Option<bool> {
        let sent = u32::from_be_bytes(frame.get(..4)?.try_into().ok()?);
        let data = frame.slice(4..);
        let mut share = self.share(&s.hub).0.lock();
        let grant = share.as_mut()?;
        if grant.owner != id || key.is_some_and(|k| k != grant.key) {
            return None;
        }
        let now = s.epoch.elapsed().as_millis() as u32;
        let key_bytes = match self {
            Self::Camera if webcam::parse_frame(&data)?.key => data.len(),
            _ => 0,
        };
        if !grant.clock.fresh(sent, now, key_bytes) {
            return Some(false);
        }
        match self {
            Self::Mic => {
                let packet = match data.first()? {
                    0x12 if (2..=1276).contains(&data.len()) => MicMsg::Opus(id, data.slice(1..)),
                    0x13 if data.len() == 1921 => MicMsg::Pcm(id, data.slice(1..)),
                    _ => return None,
                };
                s.mic.as_ref()?.send(packet).ok()?;
            }
            Self::Camera => {
                s.camera.as_ref()?.frame(id, data);
            }
        }
        Some(true)
    }
}

pub(crate) fn fallback(s: &AppState, id: u64, data: Bytes) {
    let device = match data.get(4) {
        Some(0x12 | 0x13) => Device::Mic,
        Some(&webcam::MSG_FRAME) => Device::Camera,
        _ => return,
    };
    device.deliver(s, id, None, data);
}

pub(crate) async fn upgrade<const CAMERA: bool>(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
) -> Response {
    let device = if CAMERA { Device::Camera } else { Device::Mic };
    if !device.enabled(&s) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(if CAMERA {
        webcam::MAX_MESSAGE + 4
    } else {
        2048
    })
    .on_upgrade(move |socket| receive(socket, s, device))
}

async fn receive(mut ws: WebSocket, s: AppState, device: Device) {
    let Ok(Some(Ok(Message::Text(key)))) = timeout(WAIT, ws.recv()).await else {
        return;
    };
    let Some(owner) = device.claim(&s.hub, key.as_str()) else {
        return;
    };
    if ws.send(Message::Text("ready".into())).await.is_err() {
        return;
    }
    let mut ack = 0;
    let mut dropped = 0u32;
    let mut ping_pending = false;
    loop {
        let bytes = match timeout(WAIT, ws.recv()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => bytes,
            Ok(Some(Ok(Message::Pong(_)))) if ping_pending => {
                ping_pending = false;
                continue;
            }
            // A camera intentionally sends nothing while no app is watching.
            // Keep only the current owner's responsive socket warm.
            Err(_) if matches!(device, Device::Camera) && !ping_pending => {
                if !device
                    .share(&s.hub)
                    .0
                    .lock()
                    .as_ref()
                    .is_some_and(|g| g.owner == owner && g.key == key.as_str())
                {
                    break;
                }
                if !matches!(
                    timeout(WAIT, ws.send(Message::Ping(Bytes::new()))).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
                ping_pending = true;
                continue;
            }
            _ => break,
        };
        let Some(header) = bytes.get(..4) else { break };
        let sent = u32::from_be_bytes(header.try_into().unwrap());
        match device.deliver(&s, owner, Some(key.as_str()), bytes) {
            None => break,
            Some(false) => dropped = dropped.saturating_add(1),
            Some(true) => {}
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

// Keep the timing baseline across retries and both delivery paths. A frame
// stuck behind a clipboard transfer must not overtake fresh dedicated data.
#[derive(Default)]
struct Clock {
    baseline: Option<i32>,
    latest: Option<u32>,
    shifted: Option<DelayWindow>,
    previous_floor: i32,
    key_until: Option<u32>,
}

// Measure changes relative to the current baseline, so neither the host
// epoch nor a wrap of the viewer's millisecond clock affects the minimum.
#[derive(Debug)]
struct DelayWindow {
    started: u32,
    first: i32,
    minimum: i32,
    early: i32,
    late: i32,
    samples: u32,
}

impl Clock {
    fn extra_delay(&mut self, now: u32, offset: i32) -> i32 {
        let best = self.baseline.get_or_insert(offset);
        let extra = offset.wrapping_sub(*best);
        if extra <= 0 {
            *best = offset;
            self.previous_floor = 0;
            self.shifted = None;
            return 0;
        }

        // A new route raises the floor for many consecutive packets. Use
        // the minimum over a full window, including shifts below the late
        // cutoff. Spikes and large keyframes alone cannot raise the floor.
        // Restart if the queue is draining faster than the sender's clock.
        let new_window = || DelayWindow {
            started: now,
            first: extra,
            minimum: extra,
            early: extra,
            late: i32::MAX,
            samples: 0,
        };
        let window = self.shifted.get_or_insert_with(new_window);
        if window.first - extra > 60 {
            *window = new_window();
        }
        window.minimum = window.minimum.min(extra);
        window.samples += 1;
        // Compare the quietest packets at both ends of the window. A
        // filling FIFO and a slowly draining backlog can both look stable
        // packet-to-packet. Never fold that trend into the path delay.
        let elapsed = now.wrapping_sub(window.started);
        if elapsed < 250 {
            window.early = window.early.min(extra);
        } else if elapsed >= 500 {
            window.late = window.late.min(extra);
        }
        if elapsed < 750 || window.samples < 3 {
            return extra;
        }
        let floor = window.minimum;
        let steady = window.early.abs_diff(window.late) <= 6;
        self.shifted = None;
        // Even a few ms per second can add up to seconds of latency.
        // Confirm small increases against the preceding window. A real
        // step can settle immediately, a gradual rise must level off.
        let rise = floor - self.previous_floor;
        self.previous_floor = floor;
        if !steady || (1..=25).contains(&rise) {
            return extra;
        }
        self.previous_floor = 0;
        *best = best.wrapping_add(floor);
        extra - floor
    }

    fn fresh(&mut self, sent: u32, now: u32, key_bytes: usize) -> bool {
        if let Some(last) = self.latest {
            let gap = sent.wrapping_sub(last) as i32;
            if gap < 0 {
                return false;
            }
            // A lost frame can pause deltas until the viewer's next
            // keyframe (500 ms). Keep sampling across that recovery.
            if gap > 1000 {
                self.shifted = None;
                self.key_until = None;
            }
        }
        self.latest = Some(sent);
        // Observe the path before applying any per-frame grace. Otherwise
        // repeated keyframes prevent the new delay from ever qualifying.
        let extra = self.extra_delay(now, now.wrapping_sub(sent) as i32);
        if extra > 180 {
            // A large camera keyframe can take longer to upload than a voice
            // packet. Allow its transfer at 2 Mbps, capped at 800 ms. Frames
            // queued directly behind it get a shrinking allowance. Never move
            // the normal timing baseline or waive the ordering check above.
            if key_bytes > 0 {
                let transfer = (key_bytes / 250).min(800) as i32;
                if extra <= 180 + transfer {
                    self.key_until = Some(sent.wrapping_add(extra as u32));
                    return true;
                }
            } else if self.key_until.is_some_and(|end| {
                let remaining = end.wrapping_sub(sent) as i32;
                remaining > 0 && extra <= remaining + 180
            }) {
                return true;
            }
            return false;
        }
        self.key_until = None;
        true
    }
}

#[test]
fn stalled_voice_discards_late_speech_and_recovers_across_wrap() {
    let mut clock = Clock::default();
    assert!(clock.fresh(u32::MAX - 19, 500, 0));
    assert!(clock.fresh(0, 530, 0));
    assert!(!clock.fresh(20, 1500, 0));
    assert!(clock.fresh(1000, 1520, 0));
    assert!(!clock.fresh(980, 1521, 0));
}

#[test]
fn sustained_path_change_recovers_but_a_backlog_is_not_replayed() {
    let mut clock = Clock::default();
    assert!(clock.fresh(0, 50, 0));
    for n in 1..=80 {
        // A two-second old queue draining faster than capture.
        assert!(!clock.fresh(n * 20, 2100 + n * 10, 0));
    }
    assert!(clock.fresh(2860, 2910, 0));
    for n in 1..=38 {
        assert!(!clock.fresh(2860 + n * 20, 3210 + n * 20, 0));
    }
    assert!(clock.fresh(3640, 3990, 0));
    assert!(clock.fresh(3660, 4010, 0));
    assert!(clock.fresh(3680, 4040, 0)); // jitter stays acceptable
    assert!(clock.fresh(4040, 4090, 0)); // faster path is usable immediately
}

#[test]
fn slow_keyframes_and_their_immediate_dependents_keep_order() {
    let mut camera = Clock::default();
    let mut mic = Clock::default();
    assert!(camera.fresh(0, 20, 0));
    assert!(mic.fresh(0, 20, 0));
    // A 120 KiB refresh at 4 Mbps takes roughly 246 ms to transmit.
    assert!(camera.fresh(100, 366, 120 * 1024));
    assert!(!mic.fresh(100, 366, 0));
    assert!(!camera.fresh(99, 367, 120 * 1024));
    assert!(camera.fresh(140, 375, 0));
    assert!(camera.fresh(180, 390, 0));
    assert!(camera.fresh(300, 400, 0));
    // The keyframe didn't shift the baseline or excuse unrelated stalls.
    assert!(!camera.fresh(340, 570, 0));
    assert!(!camera.fresh(400, 670, 1024));
    assert!(!camera.fresh(500, 1700, webcam::MAX_MESSAGE));
}

#[test]
fn camera_grace_expires_even_if_the_queue_never_drains() {
    let mut c = Clock::default();
    assert!(c.fresh(u32::MAX - 120, 0, 0));
    assert!(c.fresh(u32::MAX - 40, 380, 120 * 1024));
    assert!(c.fresh(0, 421, 0));
    assert!(!c.fresh(300, 721, 0));
}

#[test]
fn camera_relearns_delay_even_while_repeatedly_requesting_keyframes() {
    for shift in [200, 250, 350, 500] {
        for size in [30 * 1024, 120 * 1024] {
            let mut c = Clock::default();
            assert!(c.fresh(0, 5, 0));
            // Every 500 ms a new keyframe, then a short burst of deltas
            // before the viewer hears of a drop and pauses the encoder.
            for cycle in 0..8 {
                for frame in 0..=5 {
                    let t = 100 + cycle * 500 + frame * 33;
                    let accepted = c.fresh(t, t + 5 + shift, if frame == 0 { size } else { 0 });
                    if cycle >= 2 {
                        assert!(accepted, "delay {shift}, key {size}, frame {frame}");
                    }
                }
            }
            assert_eq!(c.baseline, Some(5 + shift as i32));
            assert!(!c.fresh(2000, 4050 + shift, size));
        }
    }
}

#[test]
fn lasting_moderate_delay_restores_the_full_jitter_budget() {
    for (shift, spike) in [(100, 100), (150, 60), (170, 30)] {
        let mut c = Clock::default();
        assert!(c.fresh(0, 5, 0));
        let mut arrival = 0;
        for i in 1..=3000 {
            let t = i * 20;
            arrival = arrival.max(t + 5 + shift + if i % 10 == 0 { spike } else { 0 });
            let accepted = c.fresh(t, arrival, 0);
            if t >= 2000 {
                assert!(accepted, "shift {shift}, spike {spike}, time {t}");
                assert_eq!(c.baseline, Some(5 + shift as i32));
            }
        }
        assert!(c.fresh(61000, 61005, 0));
        assert_eq!(c.baseline, Some(5));
    }
}

#[test]
fn idle_gaps_and_isolated_late_packets_do_not_rebase_the_clock() {
    let mut c = Clock::default();
    assert!(c.fresh(0, 5, 0));
    for t in [10, 900, 2000, 2800, 4000] {
        assert!(!c.fresh(t, t + 305, 0));
    }
    assert_eq!(c.baseline, Some(5));
}

#[test]
fn even_a_five_ms_per_second_ramp_cannot_walk_the_baseline_up() {
    let mut c = Clock::default();
    assert!(c.fresh(0, 0, 0));
    for i in 1..=12000 {
        let sent = 20 * i;
        let delay = i / 10;
        assert_eq!(c.fresh(sent, sent + delay, 0), delay <= 180);
    }
}

#[test]
fn slow_queue_growth_and_drain_never_become_a_route_change() {
    for (start, spacing) in [(0, 21), (0, 22), (1200, 19)] {
        let mut c = Clock::default();
        let epoch = u32::MAX - 500;
        assert!(c.fresh(epoch, 0, 0));
        for i in 1..=1000 {
            let sent = 20 * i;
            let arrival = start + spacing * i;
            let accepted = c.fresh(epoch.wrapping_add(sent), arrival, 0);
            assert_eq!(
                accepted,
                arrival - sent <= 180,
                "packet {i}, spacing {spacing}"
            );
        }
        assert!(c.fresh(epoch.wrapping_add(23000), 23000, 0));
    }
}
