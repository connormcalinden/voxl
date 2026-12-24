//! HTTP + WebSocket front end. Serves the embedded web client and the media/input socket.

use crate::hub::{Client, Hub, Out};
use crate::input::InputEvent;
use crate::voice::Device;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(test)]
use tokio::sync::mpsc;

mod writer;

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
    /// The flags and names `/diagnostics` needs.
    pub diagnostics: Arc<crate::diagnostics::Info>,
    /// The desktop backend; file drop into apps (file_drop.rs) needs X11.
    #[cfg(target_os = "linux")]
    pub backend: crate::backend::Backend,
    pub audio: bool,
    pub epoch: Instant,
    pub files: Arc<crate::files::Files>,
    pub mic: Option<std::sync::mpsc::Sender<crate::mic::MicMsg>>,
    /// For reporting whether a Meet tab is using the forwarded microphone.
    pub mic_relay: Option<Arc<crate::extension::Relay>>,
    /// A browser relay or a native camera output.
    pub camera: Option<Arc<dyn crate::webcam::Camera>>,
    /// Resizing was enabled; hub.resize_max tracks the current display's capability.
    pub resize: bool,
    /// Viewers only watch: input, clipboard writes and the microphone are refused (--read-only).
    pub read_only: bool,
    pub recorder: Arc<crate::record::Recorder>,
    /// Video and audio beside the WebSocket (--quic).
    pub quic: Arc<crate::quic::Quic>,
    /// The web client's page, with its title filled in (`index_html`).
    pub index: Bytes,
    /// The page's icon and its content type (--favicon).
    pub favicon: Bytes,
    pub favicon_type: &'static str,
}

/// The web client's page, titled `title` (--title): the browser tab, and the name of
/// the app if a viewer installs it.
pub fn index_html(title: &str) -> Bytes {
    let mut escaped = String::with_capacity(title.len());
    for c in title.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    Bytes::from(
        include_str!("../web/index.html")
            .replace("{{viewer}}", env!("VOXL_VIEWER"))
            .replace("{{title}}", &escaped),
    )
}

/// The page's icon (--favicon): that file's bytes and content type, or voxl's own icon.
pub fn favicon(path: Option<&str>) -> Result<(Bytes, &'static str), String> {
    let Some(path) = path else {
        return Ok((
            Bytes::from_static(include_bytes!("../web/favicon.ico")),
            "image/x-icon",
        ));
    };
    let ctype = match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ico") => "image/x-icon",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => {
            return Err(format!(
                "--favicon {path}: expected an .ico, .png, .gif, .webp or .svg file"
            ))
        }
    };
    let bytes = std::fs::read(path).map_err(|e| format!("--favicon {path}: {e}"))?;
    Ok((Bytes::from(bytes), ctype))
}

async fn favicon_route(State(s): State<AppState>) -> Response {
    (
        [
            (header::CONTENT_TYPE, s.favicon_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        s.favicon,
    )
        .into_response()
}

async fn index(State(s): State<AppState>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        s.index,
    )
        .into_response()
}

macro_rules! asset {
    ($name:literal, $ctype:literal) => {
        get(|| async {
            (
                [
                    (header::CONTENT_TYPE, $ctype),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                include_bytes!(concat!("../web/", $name)).as_slice(),
            )
        })
    };
}

/// Scripts bundled from web/src by build.rs.
macro_rules! bundled {
    ($name:literal) => {
        get(|| async {
            (
                [
                    (header::CONTENT_TYPE, "text/javascript"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                include_bytes!(concat!(env!("OUT_DIR"), "/web/", $name)).as_slice(),
            )
        })
    };
}

pub fn router(state: AppState) -> Router {
    use crate::files;
    let file_routes = Router::new()
        .route("/files/list", get(files::list))
        .route("/files/download", get(files::download))
        .route("/files/upload", axum::routing::put(files::upload))
        .with_state(state.files.clone());
    use crate::record;
    let record_routes = Router::new()
        .route("/screenshot", get(record::screenshot))
        .route("/record", get(record::record))
        .route("/record/start", axum::routing::post(record::start))
        .route("/record/stop", axum::routing::post(record::stop))
        .with_state(state.recorder.clone());
    let wait_routes = Router::new()
        .route("/wait", get(crate::wait::wait))
        .with_state(state.hub.clone());
    let wake_routes = crate::wake::router(state.read_only);
    let app = Router::new();
    #[cfg(target_os = "linux")]
    let app = app
        .route(
            "/files/drop/start",
            axum::routing::post(crate::file_drop::start),
        )
        .route("/files/drop", axum::routing::post(crate::file_drop::finish));
    app.route("/", get(index))
        .route("/index.html", get(index))
        .route("/client.js", bundled!("client.js"))
        .route("/worker.js", bundled!("worker.js"))
        .route("/audio.js", bundled!("audio.js"))
        .route("/mic.js", bundled!("mic.js"))
        .route("/favicon.ico", get(favicon_route))
        .route("/inter.woff2", asset!("inter.woff2", "font/woff2"))
        .route("/healthz", get(health))
        .route("/stats", get(stats))
        .route("/diagnostics", get(crate::diagnostics::get))
        .route("/ws", get(ws_handler))
        .route("/voice", get(crate::voice::upgrade::<false>))
        .route("/camera", get(crate::voice::upgrade::<true>))
        .with_state(state)
        .merge(file_routes)
        .merge(record_routes)
        .merge(wait_routes)
        .merge(wake_routes)
}

async fn stats(State(s): State<AppState>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        stats_json(&s).to_string(),
    )
        .into_response()
}

pub(crate) fn stats_json(s: &AppState) -> serde_json::Value {
    let hub = &s.hub;
    let st = &hub.stats;
    let clients: Vec<_> = hub
        .clients
        .lock()
        .iter()
        .map(|c| {
            let (n, age) = c.backlog();
            let (queue, others) = {
                let path = c.path.lock();
                (path.own_queue(std::time::Instant::now()) as u64, path.standing() as u64)
            };
            let (transport, lost) = s.quic.transport(c.id);
            serde_json::json!({"id": c.id, "transport": transport, "lost": lost, "video": c.video.load(Ordering::Relaxed), "inflight": n, "oldest_ms": age,
                "min_rtt_ms": c.min_rtt_ms.load(Ordering::Relaxed), "queue_ms": queue, "others_queue_ms": others, "delivered_kbps": (c.delivered.lock().rate_bps / 1000.0) as u64})
        })
        .collect();
    serde_json::json!({
        "captured": st.captured.load(Ordering::Relaxed),
        "encoded": st.encoded.load(Ordering::Relaxed),
        "bytes": st.bytes.load(Ordering::Relaxed),
        "encode_us_total": st.encode_us.load(Ordering::Relaxed),
        "grab_us_total": st.grab_us.load(Ordering::Relaxed),
        "convert_us_total": st.convert_us.load(Ordering::Relaxed),
        "flow_blocked": st.flow_blocked.load(Ordering::Relaxed),
        "paintovers": st.paintovers.load(Ordering::Relaxed),
        "keyframes": st.keyframes.load(Ordering::Relaxed),
        "refines": st.refines.load(Ordering::Relaxed),
        "hardware_stripes": hub.hardware_stripes.load(Ordering::Relaxed),
        "frame_rate": hub.frame_rate.load(Ordering::Relaxed),
        "target_kbps": hub.target_kbps.load(Ordering::Relaxed),
        "damage_events": crate::capture::DAMAGE_EVENTS.load(Ordering::Relaxed),
        "damage_wait_us_total": st.damage_wait_us.load(Ordering::Relaxed),
        "send_lat_us_total": st.send_lat_us.load(Ordering::Relaxed),
        "clients": clients,
    })
}

// Large clipboard transfers must make observable progress even on a link
// too slow to deliver the entire PNG within a single heartbeat timeout.
const CLIP_PART: usize = 64 * 1024;
const MAX_MESSAGE: usize = 64 << 20;

// The desktop updater checks that a *new* process is responding after
// restarting the service. Keep the normal health response body unchanged.
async fn health() -> Response {
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let id = INSTANCE.get_or_init(crate::login::random_password);
    #[cfg(target_os = "macos")]
    let ready = unsafe {
        crate::mac::ffi::CGPreflightScreenCaptureAccess() && crate::mac::ffi::AXIsProcessTrusted()
    };
    #[cfg(not(target_os = "macos"))]
    let ready = true;
    (
        [
            (header::CACHE_CONTROL.as_str(), "no-store"),
            ("x-voxl-instance", id.as_str()),
            (
                "x-voxl-viewer",
                if ready { env!("VOXL_VIEWER") } else { "" },
            ),
        ],
        "ok",
    )
        .into_response()
}

// Share a lock with the updater for the lifetime of each session, including
// during the HTTP upgrade. It holds an exclusive lock on both executables
// through replacement and startup checks.
#[cfg(unix)]
fn session_guard() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(std::env::current_exe()?)?;
    // SAFETY: file owns the descriptor and remains open until the caller drops it.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    #[cfg(unix)]
    let guard = match session_guard() {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(e) => {
            log::warn!("session lock unavailable: {e}");
            None
        }
    };
    let origin = crate::access::origin(&headers).map(str::to_owned);
    ws.max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            #[cfg(unix)]
            let _guard = guard;
            handle_socket(socket, s, origin).await
        })
}

async fn handle_socket(socket: WebSocket, s: AppState, origin: Option<String>) {
    use futures_util::StreamExt;
    let (sink, mut stream) = socket.split();
    let link = Arc::new(crate::quic::Link::default());
    let (send, chunks, outgoing) = writer::channel(link.clone());
    let client = {
        // New connections must not receive the old geometry during a display change.
        #[cfg(target_os = "macos")]
        let input = s.hub.input.lock();
        #[cfg(target_os = "macos")]
        if input.is_none() && s.hub.input_floor.load(Ordering::Relaxed) != 0 {
            return;
        }
        s.hub.subscribe(send)
    };
    s.quic.join(&client, &link, origin);
    log::info!("client {} connected", client.id);
    // A viewer arriving at a dimmed Mac sees its screen, as a local user would.
    #[cfg(target_os = "macos")]
    {
        crate::mac::wake_display();
        crate::mac::virtual_host::viewer_connected(client.id);
    }
    let hello = s.hub.hello();
    if let Some(c) = s.hub.cursor.lock().clone() {
        client.send(Out::Bin(c));
    }
    let writer = tokio::spawn(outgoing.run(sink, hello));
    let mut iv = tokio::time::interval(Duration::from_millis(500));
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rtts: std::collections::VecDeque<u32> = Default::default();
    let mut last_traffic = tokio::time::Instant::now();
    let mut image = Vec::new();
    loop {
        let incoming = tokio::select! {
            msg = stream.next() => msg,
            _ = iv.tick() => {
                // Release input and media on a half-open connection. Legacy clients
                // which never answer pings may legitimately be idle.
                let chunked = *chunks.borrow() != 0;
                let timeout = if chunked { 12 } else { 60 };
                if (chunked || !rtts.is_empty()) && last_traffic.elapsed() > Duration::from_secs(timeout) {
                    break;
                }
                let t = s.epoch.elapsed().as_micros() as u64;
                let rtt = rtts.back().copied().unwrap_or(0);
                let mic = s.mic_relay.as_ref().map(|r| r.microphone_in_use());
                client.send(Out::Text(serde_json::json!({
                    "t": "ping", "s": t, "rtt": rtt, "micUsed": mic, "encoder": s.hub.encoder(),
                    "quic": link.sent()
                }).to_string()));
                continue;
            }
        };
        let Some(Ok(msg)) = incoming else { break };
        // Pongs can be queued behind a large clipboard paste. Every
        // received message proves the other end is still making progress.
        last_traffic = tokio::time::Instant::now();
        if client.alive() {
            s.hub.wake();
        }
        match msg {
            // A viewer can opt into chunked downloads even in read-only mode.
            // It repeats the acknowledgement as each download part arrives.
            Message::Text(t) if t == "cc" => chunks.send_modify(|n| *n += 1),
            Message::Text(t) if t.starts_with('q') => quic_text(&s, client.id, &link, &t),
            Message::Text(t) => handle_text(&s, &client, t.as_str(), &mut rtts),
            // Every binary message from a viewer acts on the desktop (clipboard images,
            // microphone audio, camera frames), so a read-only viewer's are all dropped.
            Message::Binary(_) if s.read_only => {}
            // A whole image or its last part is 0x11. Intermediate parts
            // (0x15) stay local to this socket until the image is complete.
            Message::Binary(b) if matches!(b.first(), Some(0x11 | 0x15)) && b.len() > 1 => {
                if image.len() + b.len() > MAX_MESSAGE {
                    break;
                }
                image.extend_from_slice(&b[1..]);
                if b[0] == 0x11 {
                    let png = std::mem::take(&mut image);
                    clipboard_taken(&s.hub, client.id);
                    send_input(
                        &s.hub,
                        &client,
                        InputEvent::Clipboard(crate::desktop::ClipContent::Image(png)),
                    );
                }
            }
            Message::Binary(b) if b.first() == Some(&crate::voice::TIMED) => {
                crate::voice::fallback(&s, client.id, b.slice(1..));
            }
            // 0x12: microphone Opus packet, 0x13: microphone PCM (s16le mono 48 kHz).
            Message::Binary(b) if matches!(b.first(), Some(0x12 | 0x13)) && b.len() > 1 => {
                if let Some(tx) = &s.mic {
                    let data = b.slice(1..);
                    let _ = tx.send(if b[0] == 0x12 {
                        crate::mic::MicMsg::Opus(client.id, data)
                    } else {
                        crate::mic::MicMsg::Pcm(client.id, data)
                    });
                }
            }
            // 0x14: camera frame (flags, sequence number, H.264), see webcam.rs.
            Message::Binary(b) if b.first() == Some(&crate::webcam::MSG_FRAME) => {
                if let Some(cam) = &s.camera {
                    cam.frame(client.id, b);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    writer.abort();
    s.quic.leave(client.id);
    send_input(&s.hub, &client, InputEvent::ReleaseAll);
    Device::Mic.stop(&s, client.id);
    Device::Camera.stop(&s, client.id);
    s.hub.remove_client(client.id);
    #[cfg(target_os = "macos")]
    crate::mac::virtual_host::viewer_gone(client.id);
    log::info!("client {} disconnected", client.id);
}

fn num<T: std::str::FromStr>(it: &mut std::str::Split<'_, char>) -> Option<T> {
    it.next()?.trim().parse().ok()
}

/// Viewer `from` replaces what is on the desktop's clipboard. The others don't get the new
/// contents, but must not take what they last got for what is there.
fn clipboard_taken(hub: &Hub, from: u64) {
    for c in hub.clients.lock().iter().filter(|c| c.id != from) {
        c.send(Out::Text(r#"{"t":"clipTaken"}"#.into()));
    }
}

fn send_input(hub: &Hub, client: &Client, event: InputEvent) {
    let input = hub.input.lock();
    #[cfg(target_os = "macos")]
    if client.id < hub.input_floor.load(Ordering::Relaxed) {
        return;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = client;
    if let Some(tx) = input.as_ref() {
        hub.last_input
            .store(crate::hub::now_ms(), Ordering::Relaxed);
        let _ = tx.send(event);
    }
}

/// Commands a --read-only viewer may send: acks, video and audio on/off, its frame rate,
/// keyframe requests and ping replies. Everything else acts on the desktop (input, clipboard,
/// microphone, camera, resizing) and is dropped. The web client keeps the same list.
const READ_ONLY_COMMANDS: &[&str] = &["a", "g", "v", "au", "fr", "kf", "po", "px", "rc"];

/// What a viewer says about its QUIC connection. It only concerns how it gets the picture,
/// so read-only viewers may, too.
/// - qt,1: it can use one; qt,0: it's back on the WebSocket.
/// - qn,seq: this video message is missing.
/// - qf,highest seq,received,lost,recovered: datagrams since the last one.
fn quic_text(s: &AppState, client: u64, link: &crate::quic::Link, t: &str) {
    let (cmd, rest) = t.split_once(',').unwrap_or((t, ""));
    let mut it = rest.split(',');
    match cmd {
        "qt" => s.quic.ask(client, rest == "1"),
        "qn" => {
            if let Some(seq) = num(&mut it) {
                link.nack(seq);
            }
        }
        "qf" => {
            if let (Some(highest), Some(received), Some(lost), Some(recovered)) =
                (num(&mut it), num(&mut it), num(&mut it), num(&mut it))
            {
                link.feedback(highest, received, lost, recovered);
            }
        }
        _ => {}
    }
}

fn handle_text(s: &AppState, c: &Arc<Client>, t: &str, rtts: &mut std::collections::VecDeque<u32>) {
    let (cmd, rest) = t.split_once(',').unwrap_or((t, ""));
    // --read-only: accept only what watching needs, right where commands are applied,
    // so a client that ignores the hello flag cannot drive the desktop, whatever
    // commands are added later.
    if s.read_only && !READ_ONLY_COMMANDS.contains(&cmd) {
        return;
    }
    let input = |ev| send_input(&s.hub, c, ev);
    let mut it = rest.split(',');
    match cmd {
        #[cfg(target_os = "macos")]
        "ds" => {
            if let Ok(id) = rest.parse() {
                match crate::mac::request_display(&s.hub, id, c.id) {
                    Ok(true) => {}
                    result => {
                        if let Err(e) = result {
                            log::warn!("display switch: {e}");
                        }
                        s.hub.repeat_hello(c);
                    }
                }
            }
        }
        // vd,1,w,h,hidpi: stream an extra display of this size in points, made for this
        // viewer's window; vd,0: go back to the display from before.
        #[cfg(target_os = "macos")]
        "vd" => {
            use crate::mac::virtual_host;
            if let Some(command) = virtual_host::parse(rest) {
                virtual_host::command(&s.hub, c.id, command);
            }
        }
        "a" => {
            if let Some(id) = num::<u32>(&mut it) {
                c.on_received(id); // a page from before `g`
                c.on_ack(id);
                s.hub.wake();
            }
        }
        // g,id: a frame has arrived whole and goes to the decoder (its `a` follows).
        "g" => {
            if let Some(id) = num::<u32>(&mut it) {
                c.on_received(id);
                s.hub.wake();
            }
        }
        "m" => {
            if let (Some(x), Some(y)) = (num(&mut it), num(&mut it)) {
                input(InputEvent::Move { x, y });
            }
        }
        "b" => {
            if let (Some(button), Some(d)) = (num::<u8>(&mut it), num::<u8>(&mut it)) {
                input(InputEvent::Button {
                    button,
                    down: d == 1,
                });
            }
        }
        "s" => {
            if let (Some(dx), Some(dy)) = (num(&mut it), num(&mut it)) {
                input(InputEvent::Scroll { dx, dy });
            }
        }
        "sp" => {
            if let (Some(dx), Some(dy)) = (num::<f64>(&mut it), num::<f64>(&mut it)) {
                input(InputEvent::ScrollPx { dx, dy });
            }
        }
        "k" => {
            if let (Some(keysym), Some(d)) = (num::<u32>(&mut it), num::<u8>(&mut it)) {
                input(InputEvent::Key {
                    keysym,
                    down: d == 1,
                });
            }
        }
        "r" => input(InputEvent::ReleaseAll),
        "c" => {
            clipboard_taken(&s.hub, c.id);
            input(InputEvent::Clipboard(crate::desktop::ClipContent::Text(
                rest.to_string(),
            )));
        }
        "v" => {
            let on = rest == "1";
            c.video.store(on, Ordering::Relaxed);
            if on {
                c.inflight.lock().clear();
                c.started.store(false, Ordering::Relaxed);
                c.needs_keyframe.store(true, Ordering::Relaxed);
            }
            s.hub.wake();
        }
        // px,1: this viewer shows exact patches over the video.
        "px" => c.exact.store(rest == "1", Ordering::Relaxed),
        // rc: this viewer takes copied text with its formatting and pictures.
        "rc" => c.rich.store(true, Ordering::Relaxed),
        // fr,n: the most frames per second this viewer can use. The host never sends more
        // than --framerate, nor fewer than another viewer needs.
        "fr" => {
            if let Some(rate) = num::<u32>(&mut it) {
                c.frame_rate.store(rate, Ordering::Relaxed);
                s.hub.wake();
            }
        }
        "au" => {
            c.audio.store(rest == "1" && s.audio, Ordering::Relaxed);
            s.hub.notify_clients();
        }
        "mi" | "ca" => {
            let device = if cmd == "mi" {
                Device::Mic
            } else {
                Device::Camera
            };
            if rest == "1" {
                device.offer(s, c, false);
            } else {
                device.stop(s, c.id);
            }
        }
        "vr" => Device::Mic.offer(s, c, true),
        "cr" => Device::Camera.offer(s, c, true),
        // sz,w,h: the desktop size this client's window wants (dynamic resolution).
        // The latest request wins; the video thread clamps it and applies it.
        "sz" if s.resize => {
            #[cfg(target_os = "macos")]
            let input = s.hub.input.lock();
            #[cfg(target_os = "macos")]
            if input.is_none() || c.id < s.hub.input_floor.load(Ordering::Relaxed) {
                return;
            }
            if let (Some(w), Some(h), Some(max)) = (
                num::<u32>(&mut it),
                num::<u32>(&mut it),
                *s.hub.resize_max.lock(),
            ) {
                let want = crate::screen::fit(w, h, max);
                let current = (
                    s.hub.width.load(Ordering::Relaxed),
                    s.hub.height.load(Ordering::Relaxed),
                );
                *s.hub.resize_req.lock() = (want != current).then_some(want);
                s.hub.wake();
            }
        }
        "kf" => {
            c.started.store(false, Ordering::Relaxed);
            c.needs_keyframe.store(true, Ordering::Relaxed);
            s.hub.wake();
        }
        "po" => {
            if let Some(sent) = num::<u64>(&mut it) {
                let now = s.epoch.elapsed().as_micros() as u64;
                let rtt = (now.saturating_sub(sent) / 1000) as u32;
                rtts.push_back(rtt.max(1));
                if rtts.len() > 20 {
                    rtts.pop_front();
                }
                c.min_rtt_ms
                    .store(*rtts.iter().min().unwrap(), Ordering::Relaxed);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    mod quic;

    /// Every command the web client sends (web/src/protocol.ts), with arguments.
    const ALL: &[&str] = &[
        "a,1",
        "g,1",
        "px,1",
        "m,10,20",
        "b,1,1",
        "b,1,0",
        "s,0,1",
        "sp,0.0,12.0",
        "k,65,1",
        "k,65,0",
        "r",
        "c,text",
        "v,1",
        "au,1",
        "fr,60",
        "mi,1",
        "ca,1",
        "vr",
        "cr",
        "sz,640,480",
        "kf",
        "po,1",
        "ds,4294967295",
        "vd,1,1500,900,1",
        "vd,0",
    ];

    struct Fixture {
        state: AppState,
        camera: Arc<crate::extension::Relay>,
        input: std::sync::mpsc::Receiver<InputEvent>,
        mic: std::sync::mpsc::Receiver<crate::mic::MicMsg>,
    }

    fn fixture(read_only: bool) -> Fixture {
        let hub = Hub::new();
        hub.width.store(1280, Ordering::Relaxed);
        hub.height.store(800, Ordering::Relaxed);
        *hub.resize_max.lock() = Some((2560, 1600));
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        *hub.input.lock() = Some(input_tx);
        let (mic_tx, mic_rx) = std::sync::mpsc::channel();
        let camera = crate::extension::Relay::new(hub.clone());
        let s = AppState {
            hub: hub.clone(),
            diagnostics: Default::default(),
            #[cfg(target_os = "linux")]
            backend: crate::backend::Backend::X11 { display: None },
            audio: true,
            epoch: Instant::now(),
            files: Arc::new(crate::files::Files {
                #[cfg(target_os = "linux")]
                drops: Default::default(),
                root: std::env::temp_dir(),
                upload: false,
                download: false,
                default_dir: String::new(),
                max_upload_bytes: 0,
            }),
            mic: Some(mic_tx),
            mic_relay: None,
            camera: Some(camera.clone()),
            resize: true,
            read_only,
            recorder: crate::record::Recorder::new(hub.clone(), Duration::from_secs(1)),
            quic: crate::quic::Quic::new(
                hub.clone(),
                Arc::new(crate::access::Access::new(None, None)),
            ),
            index: Bytes::new(),
            favicon: Bytes::new(),
            favicon_type: "image/x-icon",
        };
        Fixture {
            state: s,
            camera,
            input: input_rx,
            mic: mic_rx,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn voice_requires_one_live_grant_and_stops_with_it() {
        use crate::mic::MicMsg;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite::Message as Wire};
        let Fixture { state, mic, .. } = fixture(false);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(tcp, router(state)).await.unwrap();
        });
        let grant = format!("ws://{addr}/voice");
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut ws, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
            ws.send(Wire::Text("mi,1".into())).await.unwrap();
            let key = loop {
                let msg = ws.next().await.unwrap().unwrap();
                let data: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                if data["t"] == "voice" {
                    break data["key"].as_str().unwrap().to_owned();
                }
            };
            let (mut audio, _) = connect_async(&grant).await.unwrap();
            audio.send(Wire::Text(key.clone().into())).await.unwrap();
            assert_eq!(
                audio.next().await.unwrap().unwrap().to_text().unwrap(),
                "ready"
            );
            assert!(matches!(mic.try_recv(), Ok(MicMsg::Start(_))));
            let (mut duplicate, _) = connect_async(&grant).await.unwrap();
            duplicate.send(Wire::Text(key.into())).await.unwrap();
            assert!(!matches!(duplicate.next().await, Some(Ok(Wire::Text(_)))));
            let sample = Wire::Binary(vec![0, 0, 0, 1, 0x12, 42].into());
            audio.send(sample.clone()).await.unwrap();
            assert_eq!(
                audio.next().await.unwrap().unwrap().to_text().unwrap(),
                "1,0"
            );
            assert!(matches!(mic.try_recv(),Ok(MicMsg::Opus(_,b)) if b[..]==[42]));
            ws.send(Wire::Text("mi,0".into())).await.unwrap();
            loop {
                if let Ok(MicMsg::Stop(_)) = mic.try_recv() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            audio.send(sample).await.unwrap();
            assert!(!matches!(audio.next().await, Some(Ok(Wire::Text(_)))));
            assert!(mic.try_recv().is_err());
        })
        .await
        .unwrap();
        server.abort();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn camera_grant_is_scoped_to_one_device_owner_and_share() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            connect_async, tungstenite::Message as Wire, MaybeTlsStream, WebSocketStream,
        };
        type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
        async fn grant(ws: &mut Socket, command: &str, kind: &str) -> Wire {
            ws.send(Wire::Text(command.to_owned().into()))
                .await
                .unwrap();
            loop {
                let msg = ws.next().await.unwrap().unwrap();
                let data: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                if data["t"] == kind {
                    return Wire::Text(data["key"].as_str().unwrap().to_owned().into());
                }
            }
        }
        async fn attach(url: &str, key: Wire, accepted: bool) -> Socket {
            let (mut socket, _) = connect_async(url).await.unwrap();
            socket.send(key).await.unwrap();
            let ready = matches!(socket.next().await, Some(Ok(Wire::Text(s))) if s == "ready");
            assert_eq!(ready, accepted);
            socket
        }
        let Fixture {
            state, camera, mic, ..
        } = fixture(false);
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(tcp, router(state)).await.unwrap();
        });
        let cam = format!("ws://{addr}/camera");
        let voice = format!("ws://{addr}/voice");
        let desktop = format!("ws://{addr}/ws");
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut ws, _) = connect_async(&desktop).await.unwrap();
            let first = grant(&mut ws, "ca,1", "webcam").await;
            let owner = camera.owner().unwrap();
            attach(&voice, first.clone(), false).await;
            let mut old = attach(&cam, first.clone(), true).await;
            attach(&cam, first, false).await;
            let frame = Wire::Binary(vec![0, 0, 0, 1, 0x14, 1, 0, 0, 0, 1, 42].into());
            old.send(frame.clone()).await.unwrap();
            assert_eq!(old.next().await.unwrap().unwrap().to_text().unwrap(), "1,0");
            // A timed camera frame on /ws must reach the extension, with
            // only the transport prefix removed. A late dedicated copy loses.
            let mut output = camera.watch_camera();
            let fallback = vec![0x16, 0, 0, 0, 2, 0x14, 1, 0, 0, 0, 2, 43];
            ws.send(Wire::Binary(fallback.clone().into()))
                .await
                .unwrap();
            assert_eq!(output.recv().await.unwrap().to_text().unwrap(), {
                use base64::{engine::general_purpose::STANDARD, Engine};
                STANDARD.encode(&fallback[5..])
            });
            let key = grant(&mut ws, "cr", "webcam").await;
            let mut renewed = attach(&cam, key, true).await;
            renewed.send(frame.clone()).await.unwrap();
            assert_eq!(
                renewed.next().await.unwrap().unwrap().to_text().unwrap(),
                "1,1"
            );
            assert!(output.try_recv().is_err());
            old.send(frame.clone()).await.unwrap();
            assert!(!matches!(old.next().await, Some(Ok(Wire::Text(_)))));
            assert_eq!(camera.owner(), Some(owner));
            let (mut other, _) = connect_async(&desktop).await.unwrap();
            let second = grant(&mut other, "ca,1", "webcam").await;
            let new_owner = camera.owner().unwrap();
            assert_ne!(owner, new_owner);
            // An obsolete retry or stop cannot revoke the new owner's grant.
            ws.send(Wire::Text("cr".into())).await.unwrap();
            ws.send(Wire::Text("ca,0".into())).await.unwrap();
            let _ = grant(&mut ws, "mi,1", "voice").await;
            assert_eq!(camera.owner(), Some(new_owner));
            let mut current = attach(&cam, second, true).await;
            renewed.send(frame.clone()).await.unwrap();
            assert!(!matches!(renewed.next().await, Some(Ok(Wire::Text(_)))));
            current.send(frame.clone()).await.unwrap();
            assert_eq!(
                current.next().await.unwrap().unwrap().to_text().unwrap(),
                "1,0"
            );
            other.close(None).await.unwrap();
            while camera.owner().is_some() {
                tokio::task::yield_now().await;
            }
            current.send(frame).await.unwrap();
            assert!(!matches!(current.next().await, Some(Ok(Wire::Text(_)))));
            assert_eq!(mic.try_iter().count(), 1);
        })
        .await
        .unwrap();
        server.abort();
    }

    #[test]
    fn renew_preserves_audio_order_and_cannot_start_or_revive_a_share() {
        use crate::mic::MicMsg;
        let Fixture { state, mic, .. } = fixture(false);
        let (tx, mut messages) = mpsc::unbounded_channel();
        let c = state.hub.add_client(tx);
        let command = |text| handle_text(&state, &c, text, &mut Default::default());
        command("vr");
        assert!(messages.try_recv().is_err());
        command("mi,1");
        command("vr");
        assert!(matches!(mic.try_recv(), Ok(MicMsg::Start(_))));
        assert!(messages.try_recv().is_ok());
        assert!(messages.try_recv().is_ok());
        let send = |stamp| {
            crate::voice::fallback(&state, c.id, Bytes::from(vec![0, 0, 0, stamp, 0x12, stamp]))
        };
        send(22);
        command("vr");
        send(21);
        assert!(matches!(mic.try_recv(),Ok(MicMsg::Opus(_,b)) if b[..]==[22]));
        assert!(mic.try_recv().is_err());
        command("mi,0");
        command("vr");
        send(23);
        assert!(matches!(mic.try_recv(), Ok(MicMsg::Stop(_))));
        assert!(mic.try_recv().is_err());
        assert!(messages.try_recv().is_ok());
        assert!(messages.try_recv().is_err());
    }

    /// Sends every command to a server that has input, a microphone, a camera
    /// and resizing wired up, and returns (input events, microphone messages, a
    /// resize was asked for, camera messages).
    fn drive(read_only: bool) -> (usize, usize, bool, usize) {
        let Fixture {
            state: s,
            camera,
            input: input_rx,
            mic: mic_rx,
        } = fixture(read_only);
        let hub = &s.hub;
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = hub.add_client(tx);
        let mut rtts = Default::default();
        for c in ALL {
            handle_text(&s, &client, c, &mut rtts);
        }
        let resized = hub.resize_req.lock().is_some();
        (
            input_rx.try_iter().count(),
            mic_rx.try_iter().count(),
            resized,
            camera.owner().is_some() as usize,
        )
    }

    // Use the actual socket reader, writer and disconnect cleanup. Advance
    // only the idle gaps, leaving the clock running for loopback I/O.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn slow_clipboard_then_stalled_viewer_releases_input_and_devices() {
        use crate::mic::MicMsg;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Wire;
        async fn gap(seconds: u64) {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::time::resume();
        }
        let Fixture {
            state,
            camera,
            input,
            mic,
        } = fixture(false);
        let hub = state.hub.clone();
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(tcp, router(state)).await.unwrap();
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();
        for command in ["cc", "po,1", "k,65,1", "b,1,1", "mi,1", "ca,1"] {
            ws.send(Wire::Text(command.into())).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while camera.owner().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let owner = camera.owner().unwrap();
        assert!(matches!(mic.try_recv(), Ok(MicMsg::Start(id)) if id == owner));
        assert!(matches!(
            input.try_recv(),
            Ok(InputEvent::Key { down: true, .. })
        ));
        assert!(matches!(
            input.try_recv(),
            Ok(InputEvent::Button { down: true, .. })
        ));

        // One transfer takes 14 seconds. Its two completed parts are the
        // only messages the host receives during this interval.
        gap(7).await;
        let mut first = vec![41; CLIP_PART + 1];
        first[0] = 0x15;
        ws.send(Wire::Binary(first.into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(input.try_recv().is_err());
        gap(7).await;
        ws.send(Wire::Binary(vec![0x11, 42].into())).await.unwrap();
        // Echo a multi-part download and verify the exact bytes and ordering.
        let mut png = vec![41; CLIP_PART + 1];
        png[0] = 0x04;
        png.push(42);
        hub.broadcast(|| Out::Bin(Bytes::copy_from_slice(&png)));
        let mut downloaded = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(Ok(msg)) = ws.next().await {
                if let Wire::Binary(part) = msg {
                    downloaded.extend_from_slice(&part[1..]);
                    if part[0] == 0x04 {
                        break;
                    }
                    assert_eq!(part[0], 0x05);
                    assert_eq!(part.len(), CLIP_PART + 1);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(downloaded, png[1..]);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(event) = input.try_recv() {
                    let InputEvent::Clipboard(crate::desktop::ClipContent::Image(data)) = event
                    else {
                        panic!("expected one image")
                    };
                    assert_eq!(data, downloaded);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(camera.owner(), Some(owner));
        gap(13).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while camera.owner().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(input.try_recv(), Ok(InputEvent::ReleaseAll)));
        assert!(matches!(mic.try_recv(), Ok(MicMsg::Stop(id)) if id == owner));
        assert!(hub.clients.lock().is_empty());
        server.abort();
    }

    /// The status and body of `GET path`, with this Authorization header.
    #[cfg(target_os = "linux")]
    async fn http_get(
        addr: std::net::SocketAddr,
        path: &str,
        authorization: &str,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{authorization}\r\n"
        );
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        tcp.read_to_string(&mut reply).await.unwrap();
        let status = reply.split(' ').nth(1).unwrap().parse().unwrap();
        let body = reply.split_once("\r\n\r\n").unwrap().1;
        (status, body.to_string())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn diagnostics_need_the_login_and_never_hold_the_password() {
        use crate::login::{check, Login};
        let password = crate::login::random_password();
        let args = [
            ("basic-auth-password", password.as_str()),
            ("framerate", "60"),
            ("title", "Private"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let Fixture { mut state, .. } = fixture(true);
        state.diagnostics = Arc::new(crate::diagnostics::Info::new(&args, Some(&password)));
        let login = Arc::new(Login::new(None, password.clone()));
        // As serve() puts them together.
        let app = router(state).layer(axum::middleware::from_fn_with_state(login, check));
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(tcp, app).await.unwrap();
        });
        for (path, header) in [
            ("/diagnostics", ""),
            ("/diagnostics?token=wrong", ""),
            ("/diagnostics", "Authorization: Bearer wrong\r\n"),
        ] {
            let (status, body) = http_get(addr, path, header).await;
            assert_eq!(status, 401, "{path} {header}");
            assert!(!body.contains("flags"));
        }
        let bearer = format!("Authorization: Bearer {password}\r\n");
        let (status, body) = http_get(addr, "/diagnostics", &bearer).await;
        assert_eq!(status, 200);
        assert!(!body.contains(&password) && !body.contains("Private"));
        let d: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(d["flags"]["framerate"], "60");
        assert!(d["flags"]["title"].is_string());
        assert_eq!(d["size"], serde_json::json!({"w": 1280, "h": 800}));
        assert_eq!(d["read_only"], true);
        assert_eq!(d["capture"], "x11");
        assert!(d["os_version"].is_string() && d["log"].is_array());
        // The same numbers as /stats.
        let (_, stats) = http_get(addr, "/stats", &bearer).await;
        let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
        assert_eq!(
            d["stats"].as_object().unwrap().keys().collect::<Vec<_>>(),
            stats.as_object().unwrap().keys().collect::<Vec<_>>()
        );
        server.abort();
    }

    #[test]
    fn a_paste_tells_only_the_other_viewers() {
        let Fixture { state, .. } = fixture(false);
        let viewer = || {
            let (tx, rx) = std::sync::mpsc::channel();
            let client = state.hub.subscribe(move |m| {
                if let Out::Text(t) = m {
                    let _ = tx.send(t);
                }
            });
            (client, rx)
        };
        let ((one, to_one), (_two, to_two)) = (viewer(), viewer());
        handle_text(&state, &one, "c,text", &mut Default::default());
        let taken = |t: String| t == r#"{"t":"clipTaken"}"#;
        assert!(to_two.try_iter().any(taken));
        assert!(!to_one.try_iter().any(taken));
    }

    #[test]
    fn read_only_viewers_cannot_act_on_the_desktop() {
        let (input, mic, resized, camera) = drive(true);
        assert_eq!(input, 0, "input events from a read-only viewer");
        assert_eq!(mic, 0, "microphone messages from a read-only viewer");
        assert_eq!(camera, 0, "camera messages from a read-only viewer");
        assert!(!resized, "a read-only viewer resized the desktop");
    }

    #[test]
    fn other_viewers_still_can() {
        // The same commands do reach the desktop without --read-only, so the test above
        // checks the guard rather than an unwired server.
        let (input, mic, resized, camera) = drive(false);
        assert!(input >= 9, "{input} input events");
        assert_eq!(mic, 1);
        assert_eq!(camera, 1);
        assert!(resized);
    }

    #[test]
    fn favicon_uses_file_extension_for_content_type() {
        let (bytes, content_type) = favicon(None).unwrap();
        assert_eq!(content_type, "image/x-icon");
        assert!(!bytes.is_empty());

        let dir = std::env::temp_dir().join(format!("voxl-favicon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("icon.PNG");
        std::fs::write(&png, b"\\x89PNG").unwrap();
        let (bytes, content_type) = favicon(Some(png.to_str().unwrap())).unwrap();
        assert_eq!(content_type, "image/png");
        assert_eq!(&bytes[..], b"\\x89PNG");
        assert!(favicon(Some(dir.join("icon.txt").to_str().unwrap())).is_err());
        assert!(favicon(Some(dir.join("missing.ico").to_str().unwrap())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn display_switch_drains_input_and_retires_old_connections() {
        let hub = Hub::new();
        let (sender, events) = std::sync::mpsc::channel();
        *hub.input.lock() = Some(sender);
        let (out, _messages) = mpsc::unbounded_channel();
        let old = hub.add_client(out);
        send_input(&hub, &old, InputEvent::Move { x: 1, y: 2 });
        let request = hub.pause_display_input(20, old.id).unwrap();
        assert!(
            hub.clients.lock().is_empty(),
            "old subscriptions were not retired"
        );
        assert!(matches!(
            events.try_recv(),
            Ok(InputEvent::Move { x: 1, y: 2 })
        ));
        let InputEvent::DisplayBarrier(done) = events.try_recv().unwrap() else {
            panic!("missing input barrier")
        };
        send_input(
            &hub,
            &old,
            InputEvent::Key {
                keysym: 65,
                down: true,
            },
        );
        assert!(
            events.try_recv().is_err(),
            "input entered while capture was changing"
        );
        done.send(()).unwrap();
        request.ready.recv().unwrap();
        *hub.input.lock() = Some(request.sender);
        send_input(&hub, &old, InputEvent::Move { x: 100, y: 200 });
        assert!(
            events.try_recv().is_err(),
            "an old connection used the new geometry"
        );
        assert!(hub.pause_display_input(30, old.id).is_none());
        let (out, _messages) = mpsc::unbounded_channel();
        let fresh = hub.add_client(out);
        send_input(&hub, &fresh, InputEvent::Move { x: 3, y: 4 });
        assert!(matches!(
            events.try_recv(),
            Ok(InputEvent::Move { x: 3, y: 4 })
        ));
    }
}
