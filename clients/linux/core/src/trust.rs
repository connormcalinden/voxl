//! Shared transport for sockets, probes and transfers. Mirrors VoxlKit/Trust.swift.

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use socket2::{SockRef, TcpKeepalive};
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::OnceCell;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unknown certificate: {0}")]
    UnknownCertificate(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}
pub type Stream = Box<dyn Transport>;

/// As printed by openssl x509 -fingerprint -sha256.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

// The workspace builds rustls with the ring provider only.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(ring::default_provider()))
        .clone()
}

// Loading the system store reads the disk. Share only the roots, never a TLS session.
async fn system_verifier() -> Option<Arc<WebPkiServerVerifier>> {
    static SYSTEM: OnceCell<Option<Arc<WebPkiServerVerifier>>> = OnceCell::const_new();
    SYSTEM
        .get_or_init(|| async {
            tokio::task::spawn_blocking(|| {
                let mut roots = RootCertStore::empty();
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
                    .build()
                    .ok()
            })
            .await
            .ok()
            .flatten()
        })
        .await
        .clone()
}

#[derive(Debug)]
struct Trust {
    system: Option<Arc<WebPkiServerVerifier>>,
    pinned: Option<String>,
    discovering: bool,
    unknown: OnceLock<String>,
}

impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let hash = fingerprint(leaf);
        if self.pinned.as_ref() == Some(&hash) {
            return Ok(ServerCertVerified::assertion());
        }
        let verdict = match &self.system {
            Some(system) => system.verify_server_cert(leaf, chain, name, ocsp, now),
            None => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
        };
        if verdict.is_err() {
            let _ = self.unknown.set(hash);
            if self.discovering {
                return Ok(ServerCertVerified::assertion());
            }
        }
        verdict
    }

    // Even a pinned certificate must prove possession of its private key.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A fresh connection. Only after this succeeds may the password be sent.
pub async fn connect(url: &Url, pinned: Option<&str>) -> Result<Stream, Error> {
    open(url, pinned, false).await.map(|(stream, _)| stream)
}

/// For password-free discovery only. Report a certificate that needs approval.
pub(crate) async fn discover(url: &Url) -> Result<(Stream, Option<String>), Error> {
    open(url, None, true).await
}

async fn open(
    url: &Url,
    pinned: Option<&str>,
    discovering: bool,
) -> Result<(Stream, Option<String>), Error> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid machine address");
    if !matches!(url.scheme(), "http" | "https")
        || (url.scheme() == "http" && pinned.is_some())
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid().into());
    }
    let host = url.host_str().ok_or_else(invalid)?.trim_matches(['[', ']']);
    let port = url.port_or_known_default().ok_or_else(invalid)?;
    let tcp = timeout(Duration::from_secs(8), TcpStream::connect((host, port)))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    // The form skips the plain HTTP warning for localhost. Check the actual peer too.
    if host == "localhost" && !tcp.peer_addr()?.ip().is_loopback() {
        return Err(invalid().into());
    }
    tcp.set_nodelay(true)?;
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(3))
        .with_retries(3);
    SockRef::from(&tcp).set_tcp_keepalive(&keepalive)?;
    if url.scheme() == "http" {
        return Ok((Box::new(tcp), None));
    }

    let name = ServerName::try_from(host.to_owned()).map_err(|_| invalid())?;
    let trust = Arc::new(Trust {
        system: system_verifier().await,
        pinned: pinned.map(str::to_owned),
        discovering,
        unknown: OnceLock::new(),
    });
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(trust.clone())
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    let result = TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await;
    let unknown = trust.unknown.get().cloned();
    match (result, unknown) {
        (Ok(stream), fingerprint) => Ok((Box::new(stream), fingerprint)),
        (Err(_), Some(hash)) => Err(Error::UnknownCertificate(hash)),
        (Err(error), None) => Err(error.into()),
    }
}

#[cfg(test)]
pub(crate) fn test_server() -> (tokio_rustls::TlsAcceptor, String) {
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("identity");
    let der = identity.cert.der().clone();
    let hash = fingerprint(&der);
    let key = rustls_pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![der], key.into())
        .expect("test server");
    (tokio_rustls::TlsAcceptor::from(Arc::new(config)), hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn openssl_format() {
        assert_eq!(
            fingerprint(b"abc"),
            "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD"
        );
    }

    #[test]
    fn a_valid_chain_still_works_after_a_pinned_server_moves_to_a_ca() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};

        let key = KeyPair::generate().expect("CA key");
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca.self_signed(&key).expect("CA");
        let leaf = CertificateParams::new(vec!["desktop.example".into()])
            .expect("parameters")
            .signed_by(&KeyPair::generate().expect("server key"), &ca, &key)
            .expect("server certificate");
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).expect("test root");
        let system = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
            .build()
            .expect("system verifier");
        let trust = Trust {
            system: Some(system),
            pinned: Some("old".into()),
            discovering: false,
            unknown: OnceLock::new(),
        };
        let check = |host: &'static str| {
            let name = ServerName::try_from(host).expect("test name");
            trust.verify_server_cert(leaf.der(), &[], &name, &[], UnixTime::now())
        };
        assert!(check("desktop.example").is_ok());
        assert!(trust.unknown.get().is_none());
        assert!(check("wrong.example").is_err());
        assert_eq!(trust.unknown.get(), Some(&fingerprint(leaf.der())));
    }

    #[tokio::test]
    async fn only_the_accepted_leaf_can_receive_a_password() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("https://{}", listener.local_addr()?)).expect("test URL");
        let (tls, hash) = test_server();
        let server = tokio::spawn(async move {
            for accept in [false, false, true, true] {
                let (tcp, _) = listener.accept().await?;
                assert_eq!(tls.accept(tcp).await.is_ok(), accept);
            }
            io::Result::Ok(())
        });
        for pin in [None, Some("old")] {
            assert!(
                matches!(connect(&url, pin).await, Err(Error::UnknownCertificate(h)) if h == hash)
            );
        }
        let (_stream, found) = discover(&url).await.expect("discovery");
        assert_eq!(found.as_ref(), Some(&hash));
        let _accepted = connect(&url, Some(&hash))
            .await
            .expect("matching certificate");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_pin_cannot_be_ignored_on_plain_http() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}", listener.local_addr()?)).expect("URL");
        assert!(connect(&url, Some("OLD")).await.is_err());
        Ok(())
    }
}
