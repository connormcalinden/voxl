//! One WebTransport session per QUIC connection. h3's client builder doesn't advertise
//! WebTransport, so send the SETTINGS and extended CONNECT ourselves, using h3's codecs.
use crate::protocol::QuicOffer;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use h3::proto::{
    coding::{BufExt, Encode},
    frame::{Frame, SettingId, Settings},
};
use h3::qpack::{HeaderField, decode_stateless, encode_stateless};
use quinn::{Connection, Endpoint, RecvStream, SendStream, crypto::rustls::QuicClientConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme, crypto::ring};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::time::{sleep, timeout};
use x509_parser::{parse_x509_certificate, time::ASN1Time};

#[derive(Debug)]
struct Pins(Vec<[u8; 32]>);

impl ServerCertVerifier for Pins {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let hash: [u8; 32] = Sha256::digest(leaf).into();
        if !self.0.contains(&hash) {
            return Err(CertificateError::UnknownIssuer.into());
        }
        let (_, cert) = parse_x509_certificate(leaf).map_err(|_| CertificateError::BadEncoding)?;
        let now = ASN1Time::from_timestamp(now.as_secs() as i64)
            .map_err(|_| CertificateError::BadEncoding)?;
        let valid = cert.validity();
        if !valid.is_valid_at(now)
            || valid.not_after.timestamp() - valid.not_before.timestamp() > 14 * 86400
        {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(CertificateError::BadSignature.into())
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            sig,
            &provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

fn config(offer: &QuicOffer) -> Option<quinn::ClientConfig> {
    let pins: Vec<_> = offer
        .hashes
        .iter()
        .take(8)
        .filter_map(|s| STANDARD.decode(s).ok()?.try_into().ok())
        .collect();
    if pins.is_empty()
        || offer.port == 0
        || offer.key.len() != 32
        || !offer.key.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pins(pins)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).ok()?));
    let mut t = quinn::TransportConfig::default();
    t.datagram_receive_buffer_size(Some(3 << 20))
        .max_concurrent_bidi_streams(0u32.into())
        .max_concurrent_uni_streams(16u32.into())
        .receive_window((1u32 << 20).into())
        .stream_receive_window((64u32 << 10).into())
        .keep_alive_interval(Some(Duration::from_secs(5)));
    cfg.transport_config(Arc::new(t));
    Some(cfg)
}

/// QUIC variable-length integer. Also used for stream types and session ids.
async fn number(stream: &mut RecvStream) -> Option<u64> {
    let mut b = [0; 8];
    stream.read_exact(&mut b[..1]).await.ok()?;
    let n = 1 << (b[0] >> 6);
    stream.read_exact(&mut b[1..n]).await.ok()?;
    (&b[..n]).get_var().ok()
}

async fn headers(stream: &mut RecvStream) -> Option<()> {
    if number(stream).await? != 1 {
        return None;
    }
    let size = number(stream).await?;
    if size > 8192 {
        return None;
    }
    let mut block = vec![0; size as usize];
    stream.read_exact(&mut block).await.ok()?;
    let response = decode_stateless(&mut &block[..], 8192).ok()?;
    let mut status = response
        .fields
        .iter()
        .filter(|h| h.name.as_ref() == b":status");
    (status.next()?.value.as_ref() == b"200" && status.next().is_none()).then_some(())
}

pub(super) struct Link {
    conn: Connection,
    // The CONNECT request is the first bidirectional stream, so session id and
    // quarter stream id are both zero. The HTTP streams stay open until we leave.
    _control: SendStream,
    _request: SendStream,
    response: RecvStream,
    streams: FuturesUnordered<BoxFuture<'static, Option<Incoming>>>,
    critical: Vec<RecvStream>,
}

enum Incoming {
    Critical(RecvStream),
    Resent(Bytes),
}

impl Drop for Link {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"")
    }
}

async fn dial(addr: SocketAddr, cfg: quinn::ClientConfig) -> Option<Link> {
    let bind = if addr.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let endpoint = Endpoint::client((bind, 0).into()).ok()?;
    let conn = endpoint
        .connect_with(cfg, addr, &addr.ip().to_string())
        .ok()?
        .await
        .ok()?;
    conn.max_datagram_size()?;
    let mut control = conn.open_uni().await.ok()?;
    let mut settings = Settings::default();
    for id in [
        SettingId::H3_DATAGRAM,
        SettingId::ENABLE_CONNECT_PROTOCOL,
        SettingId::ENABLE_WEBTRANSPORT,
        SettingId::WEBTRANSPORT_MAX_SESSIONS,
    ] {
        settings.insert(id, 1).ok()?;
    }
    let mut buf = vec![0]; // HTTP/3 control stream
    Frame::<Bytes>::Settings(settings).encode(&mut buf);
    control.write_all(&buf).await.ok()?;
    let mut block = Vec::new();
    encode_stateless(
        &mut block,
        [
            HeaderField::new(":method", "CONNECT"),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", addr.to_string()),
            HeaderField::new(":path", "/qt"),
            HeaderField::new(":protocol", "webtransport"),
        ],
    )
    .ok()?;
    buf.clear();
    let block = Bytes::from(block);
    Frame::<Bytes>::Headers(block.clone()).encode(&mut buf);
    buf.extend_from_slice(&block);
    let (mut request, mut response) = conn.open_bi().await.ok()?;
    request.write_all(&buf).await.ok()?;
    headers(&mut response).await?;
    Some(Link {
        conn,
        _control: control,
        _request: request,
        response,
        streams: Default::default(),
        critical: Vec::new(),
    })
}

// The configured host can be anywhere. Extra candidates from the server
// are only for its LAN and VPN interfaces (src/quic/addresses.rs).
fn alternative(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.is_private() || matches!(v.octets(), [100, 64..=127, _, _]),
        IpAddr::V6(v) => v.is_unique_local(),
    }
}

impl Link {
    async fn introduce(&mut self, key: &str) -> Option<()> {
        let (mut tx, mut rx) = self.conn.open_bi().await.ok()?;
        tx.write_all(&[0x40, 0x41, 0]).await.ok()?; // WebTransport bidi, session 0
        tx.write_all(key.as_bytes()).await.ok()?;
        tx.finish().ok()?;
        (rx.read_to_end(2).await.ok()? == b"ok").then_some(())
    }

    pub(super) async fn open(host: String, offer: QuicOffer) -> Option<Self> {
        let cfg = config(&offer)?;
        let attempts = FuturesUnordered::new();
        let mut addresses = Vec::new();
        if let Ok(Ok(resolved)) = timeout(
            Duration::from_millis(750),
            tokio::net::lookup_host((host.trim_matches(['[', ']']), offer.port)),
        )
        .await
        {
            addresses.extend(resolved.take(4));
        }
        for s in offer.addrs.iter().take(6) {
            if let Ok(ip) = s.trim_matches(['[', ']']).parse::<IpAddr>() {
                let addr = SocketAddr::new(ip, offer.port);
                if alternative(ip) && !addresses.contains(&addr) {
                    addresses.push(addr)
                }
            }
        }
        for (i, addr) in addresses.into_iter().enumerate() {
            let cfg = cfg.clone();
            attempts.push(async move {
                if i > 0 {
                    sleep(Duration::from_millis(100 + i as u64 * 20)).await;
                }
                dial(addr, cfg).await
            });
        }
        // Race handshakes, but show the one-use key to only one at a time.
        let mut attempts = attempts;
        while let Some(result) = attempts.next().await {
            if let Some(mut link) = result
                && let Ok(Some(())) =
                    timeout(Duration::from_secs(1), link.introduce(&offer.key)).await
            {
                return Some(link);
            }
        }
        None
    }

    pub(super) async fn next(&mut self) -> Option<(Bytes, bool)> {
        let mut byte = [0];
        loop {
            tokio::select! {
                _ = self.response.read(&mut byte) => return None,
                d = self.conn.read_datagram() => {
                    let mut d = d.ok()?;
                    if d.get_var().ok() == Some(0) && d.len() <= 1200 {
                        return Some((d, false));
                    }
                }
                s = self.conn.accept_uni(), if self.streams.len() < 8 => {
                    let read = incoming(s.ok()?);
                    self.streams.push(Box::pin(async move {
                        timeout(Duration::from_secs(3), read).await.ok()?
                    }));
                }
                Some(result) = self.streams.next(), if !self.streams.is_empty() => {
                    match result {
                        Some(Incoming::Resent(d)) => return Some((d, true)),
                        Some(Incoming::Critical(s)) if self.critical.len() < 3 => self.critical.push(s),
                        _ => ()
                    }
                }
            }
            // A stream flood or malformed datagrams must not starve the WebSocket.
            tokio::task::yield_now().await;
        }
    }
}

async fn incoming(mut s: RecvStream) -> Option<Incoming> {
    match number(&mut s).await? {
        // HTTP/3 control and the two QPACK streams must remain open.
        0 | 2 | 3 => Some(Incoming::Critical(s)),
        0x54 if number(&mut s).await? == 0 => {
            // The host resends at most three datagrams this way.
            Some(Incoming::Resent(Bytes::from(
                s.read_to_end(64 << 10).await.ok()?,
            )))
        }
        _ => None,
    }
}

#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    ring::default_provider()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, date_time_ymd};

    #[test]
    fn alternative_routes_are_limited_to_the_hosts_private_networks() {
        for ip in [
            "192.168.1.1",
            "10.0.0.2",
            "100.64.0.1",
            "100.127.0.1",
            "fd00::1",
        ] {
            assert!(alternative(ip.parse().unwrap()));
        }
        for ip in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "169.254.1.1",
            "100.128.0.1",
            "192.0.2.1",
            "::ffff:192.0.2.1",
            "2001:db8::1",
            "fe80::1",
            "255.255.255.255",
        ] {
            assert!(!alternative(ip.parse().unwrap()));
        }
    }

    #[test]
    fn only_the_offered_short_lived_leaf_is_trusted() {
        let now = UnixTime::since_unix_epoch(Duration::from_secs(1_767_312_000)); // 2026-01-02
        let name = ServerName::try_from("unrelated.example").unwrap();
        let key = KeyPair::generate().unwrap();
        for (start, end, ok) in [(1, 15, true), (1, 16, false), (3, 4, false)] {
            let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
            params.not_before = date_time_ymd(2026, 1, start);
            params.not_after = date_time_ymd(2026, 1, end);
            let cert = params.self_signed(&key).unwrap();
            let der = cert.der();
            let hash = Sha256::digest(der).into();
            let verify = |pins: Pins| pins.verify_server_cert(der, &[], &name, &[], now).is_ok();
            assert!(!verify(Pins(vec![[0; 32]])));
            assert_eq!(verify(Pins(vec![[0; 32], hash])), ok);
        }
    }
}
