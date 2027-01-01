//! cargo run -p voxl-client-core --example fake-server -- --help
//! stdout is JSON lines. First the URL and optional certificate pin, then events.
//! Redirect it to a file to assert on commands. Only use synthetic inputs here.

#[path = "fake-server/files.rs"]
mod files;
#[path = "fake-server/media.rs"]
mod media;
#[cfg(test)]
#[path = "fake-server/tests.rs"]
mod tests;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use serde_json::json;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tokio_rustls::TlsAcceptor;
use voxl_client_core::trust::fingerprint;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const HELP: &str = "fake-server [--tls] [--size 960x540] [--stripes 3] [--fps 30]
    [--offers] displays, a camera, frame rates, resizing and machines to wake
    [--fixture] play the Mac recordings (640x480, --stripes 1 or 2)
    [--drop-after MS] [--stall-after MS] [--resize-after MS WIDTHxHEIGHT]
    Times are relative to each connection. Set VOXL_TEST_PASSWORD for bearer auth.
    Only loopback. Requires ffmpeg with libx264 and libopus.";

struct Server {
    video: media::Video,
    resize: Option<(Duration, media::Video)>,
    audio: bytes::Bytes,
    fps: usize,
    drop_after: Option<Duration>,
    stall_after: Option<Duration>,
    bearer: Option<String>,
}

fn size(value: &str) -> Result<(u16, u16)> {
    let (w, h) = value.split_once('x').ok_or("expected WIDTHxHEIGHT")?;
    Ok((w.parse()?, h.parse()?))
}

fn options() -> Result<(Server, bool)> {
    let mut args = std::env::args().skip(1);
    let (mut tls, mut fixture, mut offers) = (false, false, false);
    let (mut dimensions, mut stripes, mut fps) = (None, None, 30);
    let (mut resize, mut drop_after, mut stall_after) = (None, None, None);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(HELP);
        match arg.as_str() {
            "--tls" => tls = true,
            "--fixture" => fixture = true,
            "--offers" => offers = true,
            "--size" => dimensions = Some(size(&value()?)?),
            "--stripes" => stripes = Some(value()?.parse()?),
            "--fps" => fps = value()?.parse()?,
            "--drop-after" => drop_after = Some(Duration::from_millis(value()?.parse()?)),
            "--stall-after" => stall_after = Some(Duration::from_millis(value()?.parse()?)),
            "--resize-after" => {
                resize = Some((Duration::from_millis(value()?.parse()?), size(&value()?)?))
            }
            "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            _ => return Err(HELP.into()),
        }
    }
    if !(1..=240).contains(&fps) {
        return Err("fps must be 1..240".into());
    }
    let dimensions = dimensions.unwrap_or(if fixture { (640, 480) } else { (960, 540) });
    let stripes = stripes.unwrap_or(if fixture { 2 } else { 3 });
    let mut video = media::video(dimensions, stripes, fps, fixture)?;
    if offers && let Some(hello) = video.hello.as_object_mut() {
        hello.extend([
            ("os".into(), json!("macos")),
            ("maxFrameRate".into(), json!(144)),
            ("resize".into(), json!({"scale": 1})),
            (
                "camera".into(),
                json!({"w": 1280, "h": 720, "fps": 30, "flexible": true}),
            ),
            (
                "displays".into(),
                json!({
                    "selected": 1,
                    "available": [{"id": 1, "name": "Studio Display"}, {"id": 2, "name": "HDMI"}],
                    "virtual": {"on": false},
                }),
            ),
        ]);
    }
    Ok((
        Server {
            video,
            resize: match resize {
                Some((at, size)) => Some((at, media::video(size, stripes, fps, false)?)),
                None => None,
            },
            audio: media::audio()?,
            fps,
            drop_after,
            stall_after,
            bearer: std::env::var("VOXL_TEST_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| format!("Bearer {s}")),
        },
        tls,
    ))
}

async fn access(State(server): State<Arc<Server>>, req: Request, next: Next) -> Response {
    if req.headers().contains_key("origin") {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(token) = &server.bearer
        && !req
            .headers()
            .get("authorization")
            .is_some_and(|v| v.as_bytes() == token.as_bytes())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

async fn connect(ws: WebSocketUpgrade, State(server): State<Arc<Server>>) -> Response {
    ws.on_upgrade(move |socket| async move {
        println!("{}", json!({"event":"connected"}));
        let _ = stream(socket, &server).await;
        println!("{}", json!({"event":"disconnected"}));
    })
}

async fn stream(mut socket: WebSocket, server: &Server) -> Result<()> {
    let mut video = &server.video;
    let start = Instant::now();
    let mut clock = interval(Duration::from_secs_f64(1.0 / server.fps as f64));
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut audio = interval(Duration::from_millis(20));
    audio.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ping = interval(Duration::from_secs(1));
    let (mut visible, mut audible, mut resized) = (true, true, false);
    let (mut frame, mut index) = (0u32, 0usize);
    let mut control = false;
    let mut sent = VecDeque::new();
    socket.send(Message::text(video.hello.to_string())).await?;
    socket.send(Message::Binary(media::cursor())).await?;
    socket
        .send(Message::text(
            json!({"t":"clip","d":"voxl test"}).to_string(),
        ))
        .await?;
    loop {
        let elapsed = start.elapsed();
        if server.drop_after.is_some_and(|at| elapsed >= at) {
            break;
        }
        let stalled = server.stall_after.is_some_and(|at| elapsed >= at);
        if !resized
            && !stalled
            && let Some((at, next)) = &server.resize
            && elapsed >= *at
        {
            video = next;
            socket.send(Message::text(video.hello.to_string())).await?;
            index = 0;
            resized = true;
        }
        tokio::select! {
            _ = ping.tick(), if !stalled => {
                socket.send(Message::text(json!({"t":"ping","s":start.elapsed().as_micros(),"rtt":4+frame%7,"encoder":"x264"}).to_string())).await?;
            }
            _ = audio.tick(), if audible && !stalled => {
                socket.send(Message::Binary(server.audio.clone())).await?;
            }
            _ = clock.tick() => {
                if !visible || stalled { continue; }
                frame = frame.wrapping_add(1);
                sent.push_back((frame,Instant::now()));
                if sent.len() > 2048 { sent.pop_front(); }
                for part in &video.frames[index] {
                    let mut bytes = part.clone();
                    bytes[2..6].copy_from_slice(&frame.to_be_bytes());
                    socket.send(Message::Binary(bytes.into())).await?;
                }
                index = (index + 1) % video.frames.len();
            }
            message = socket.recv() => match message.transpose()? {
                None | Some(Message::Close(_)) => break,
                Some(Message::Text(text)) => {
                    let (cmd,args) = text.split_once(',').unwrap_or((&text,""));
                    let mut event = match cmd {
                        "c" => json!({"cmd":"c","bytes":args.len()}),
                        "a"|"po"|"fr"|"v"|"au"|"mi"|"kf"|"r"|"m"|"b"|"sp"|"s"|"k"|"sz"|"vd"|"ds"|"ca"|"px"|"rc"|"cc" =>
                            json!({"cmd":cmd,"args":args}),
                        _ => json!({"cmd":"unknown"}),
                    };
                    match cmd {
                        "a" => if let Ok(id) = args.parse::<u32>()
                            && let Some(pos) = sent.iter().position(|(n,_)| *n == id) {
                            event["ack_us"] = json!(sent[pos].1.elapsed().as_micros());
                            sent.drain(..=pos);
                        },
                        // Like the Xvfb test window: selecting Copy changes the remote clipboard.
                        "k" if matches!(args, "65507,1" | "65508,1") => control = true,
                        "r" => control = false,
                        "k" if matches!(args, "65507,0" | "65508,0") => control = false,
                        "k" if control && args == "99,1" => socket.send(Message::text(
                            json!({"t":"clip","d":"voxl copy"}).to_string())).await?,
                        "v" => { visible = args == "1"; index = 0; }
                        "au" => audible = args == "1",
                        "kf" => index = 0,
                        "mi" => socket.send(Message::text(json!({"t":"mic","on":args=="1"}).to_string())).await?,
                        _ => {}
                    }
                    println!("{event}");
                }
                Some(Message::Binary(data)) => println!("{}",json!({"binary":data.first(),"bytes":data.len().saturating_sub(1)})),
                _ => {}
            }
        }
    }
    Ok(())
}

struct Tls(TcpListener, TlsAcceptor);

impl axum::serve::Listener for Tls {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (tcp, addr) = axum::serve::Listener::accept(&mut self.0).await;
            let _ = tcp.set_nodelay(true);
            if let Ok(Ok(stream)) = timeout(Duration::from_secs(2), self.1.accept(tcp)).await {
                return (stream, addr);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (server, tls) = options()?;
    let server = Arc::new(server);
    let files = tempfile::tempdir()?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = async move {
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    };
    let app = Router::new()
        .route("/ws", get(connect))
        .merge(files::routes(files.path())?)
        .route(
            "/diagnostics",
            get(|| async {
                axum::Json(json!({
                    "version": "fake-server", "encoder": "x264",
                    "log": ["connected from 192.168.2.23", "token=private-test-token"]
                }))
            }),
        )
        .route(
            "/peers",
            get(|| async {
                axum::Json(json!({
                    "peers": [
                        {"name": "Desk PC", "mac": "3c:22:fb:01:9a:7e", "url": "http://127.0.0.1:9/", "awake": false},
                        {"name": "Mac mini", "mac": "3c:22:fb:01:9a:7f", "url": null},
                    ],
                    "self": {"name": "Test", "macs": [{"name": "eth0", "mac": "3c:22:fb:01:9a:70", "wired": true}], "warnings": []},
                }))
            }),
        )
        .layer(from_fn_with_state(server.clone(), access))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(server);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    if tls {
        let cert =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()])?;
        let der = cert.cert.der().clone();
        let pin = fingerprint(&der);
        let key = rustls_pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        #[allow(deprecated)] // Like core::trust, built only with the ring provider.
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![der], key.into())?;
        println!(
            "{}",
            json!({"url":format!("https://{addr}"),"certificate":pin})
        );
        axum::serve(Tls(listener, TlsAcceptor::from(Arc::new(config))), app)
            .with_graceful_shutdown(stop)
            .await?;
    } else {
        println!("{}", json!({"url":format!("http://{addr}")}));
        // As in the real server, send the last stripe without waiting for a TCP ack.
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        axum::serve(listener, app)
            .with_graceful_shutdown(stop)
            .await?;
    }
    Ok(())
}
