use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as Wire;
use voxl_client_core::protocol::ServerMessage;

#[tokio::test]
async fn replay_resize_stall_and_drop() -> Result<()> {
    let server = Server {
        video: media::video((640, 480), 2, 30, true)?,
        resize: Some((
            Duration::from_millis(150),
            media::video((640, 480), 1, 30, true)?,
        )),
        audio: bytes::Bytes::from_static(&[2, 0xf8, 0xff, 0xfe]),
        fps: 30,
        drop_after: Some(Duration::from_millis(650)),
        stall_after: Some(Duration::from_millis(350)),
        bearer: None,
    };
    let app = Router::new()
        .route("/ws", get(connect))
        .with_state(Arc::new(server));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move { axum::serve(listener, app).await });
    let tcp = TcpStream::connect(addr).await?;
    let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/ws"), tcp).await?;
    let mut layouts = Vec::new();
    let mut seen = Vec::new();
    let mut last = Instant::now();
    while let Some(Ok(msg)) = timeout(Duration::from_secs(2), ws.next()).await? {
        last = Instant::now();
        let msg = match msg {
            Wire::Binary(bytes) => ServerMessage::parse_binary(bytes),
            Wire::Text(text) => ServerMessage::parse_text(&text),
            _ => continue,
        };
        match msg.ok_or("invalid server message")? {
            ServerMessage::Hello(h) => layouts.push(h.stripes.len()),
            ServerMessage::Video(p) => {
                if p.keyframe {
                    seen.push((layouts.len(), p.stripe));
                }
                if p.stripe + 1 == p.parts {
                    ws.send(Wire::text(format!("a,{}", p.frame))).await?;
                }
            }
            _ => {}
        }
    }
    task.abort();
    assert_eq!(layouts, [2, 1]);
    assert!(seen.contains(&(1, 0)) && seen.contains(&(1, 1)) && seen.contains(&(2, 0)));
    assert!(last.elapsed() >= Duration::from_millis(200));
    Ok(())
}
