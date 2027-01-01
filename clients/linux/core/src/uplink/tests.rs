use super::*;
use crate::connection::{Event, Sink};
use crate::protocol::{CAMERA, MICROPHONE, VideoPacket};
use crate::stream::VideoStream;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::handshake::server::{Request, Response},
};

struct Desktop;
impl Sink for Desktop {
    fn event(&self, _: Event) {}
    fn stream_began(&self, _: VideoStream) {}
    fn stream_ended(&self, _: u64) {}
    fn video(&self, _: u64, _: VideoPacket) {}
    fn audio(&self, _: Bytes) {}
}

async fn accept(listener: &TcpListener, path: &str) -> WebSocketStream<TcpStream> {
    let (tcp, _) = listener.accept().await.unwrap();
    accept_hdr_async(tcp, |req: &Request, res: Response| {
        assert_eq!(req.uri(), path);
        assert!(req.headers()["authorization"] == "Bearer synthetic");
        Ok(res)
    })
    .await
    .unwrap()
}

async fn read(ws: &mut WebSocketStream<TcpStream>) -> Message {
    ws.next().await.unwrap().unwrap()
}

#[tokio::test]
async fn media_falls_back_without_replaying_a_ticket_or_restarting_the_share() {
    timeout(Duration::from_secs(6), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let machine = Machine {
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            url: format!("http://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap(),
            os: None,
            certificate: None,
        };
        let desktop = Connection::new(
            &Handle::current(),
            machine.clone(),
            "synthetic".into(),
            Duration::from_secs(10),
            Arc::new(Desktop),
        );
        desktop.start();
        let mut main = accept(&listener, "/ws").await;
        assert_eq!(read(&mut main).await, Message::text("v,0"));
        let packet = Bytes::from_static(&[MICROPHONE, 42]);
        let mut legacy = Uplink::new(desktop.clone(), false, false).unwrap();
        legacy.send(packet.clone(), Instant::now());
        assert_eq!(read(&mut main).await, Message::binary(packet.clone()));
        drop(legacy);
        for camera in [false, true] {
            let mut link = Uplink::new(desktop.clone(), camera, true).unwrap();
            let payload = if camera {
                Bytes::from_static(&[CAMERA, 1, 0, 0, 0, 0, 4])
            } else {
                packet.clone()
            };
            link.enable(true);
            assert_eq!(
                read(&mut main).await,
                Message::text(if camera { "ca,1" } else { "mi,1" })
            );
            link.send(payload.clone(), Instant::now());
            let fallback = read(&mut main).await.into_data();
            assert_eq!(fallback[0], TIMED_MEDIA);
            assert_eq!(&fallback[5..], payload.as_ref());
            link.attach(machine.clone(), "synthetic".into(), "ticket".into());
            let mut media = accept(&listener, if camera { "/camera" } else { "/voice" }).await;
            assert_eq!(read(&mut media).await, Message::text("ticket"));
            media.send(Message::text("ready")).await.unwrap();
            while !link.route.as_ref().is_some_and(|r| r.ready) {
                tokio::task::yield_now().await;
                link.poll(Instant::now());
            }
            assert_eq!(link.take_key_request(), camera);
            link.send(payload.clone(), Instant::now());
            let frame = read(&mut media).await.into_data();
            assert_eq!(&frame[4..], payload.as_ref());
            let sent = u32::from_be_bytes(frame[..4].try_into().unwrap());
            media
                .send(Message::text(format!("{sent},1")))
                .await
                .unwrap();
            while link.route.as_ref().unwrap().due.is_some() {
                tokio::task::yield_now().await;
                link.poll(Instant::now());
            }
            assert!(link.quality() < 1.);
            drop(media);
            while link.route.is_some() {
                tokio::task::yield_now().await;
                link.poll(Instant::now());
            }
            link.poll(Instant::now() + Duration::from_secs(1));
            assert_eq!(
                read(&mut main).await,
                Message::text(if camera { "cr" } else { "vr" })
            );
            link.send(payload.clone(), Instant::now());
            assert_eq!(&read(&mut main).await.into_data()[5..], payload.as_ref());
        }
        desktop.stop();
    })
    .await
    .unwrap();
}
