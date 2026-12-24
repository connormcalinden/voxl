//! The certificate of the WebTransport endpoint. A browser accepts one it can't check
//! (`serverCertificateHashes`) if it has an ECDSA P-256 key, is valid for two weeks at most,
//! and matches the hash the page gives. The page gets that hash over its WebSocket. So the
//! certificate names nothing that matters, lives in memory only and is replaced in time.

use quinn::rustls;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: Duration = Duration::from_secs(24 * 3600);
/// Browsers take 14 days at most.
const VALID: Duration = Duration::from_secs(13 * 24 * 3600);
/// Valid from before it was made: the viewer's clock may be behind.
const EARLY: Duration = DAY;
/// Replaced after this long, so that a viewer's clock may be days ahead, too.
const RENEW: Duration = Duration::from_secs(6 * 24 * 3600);

pub struct Certificate {
    pub tls: Arc<rustls::ServerConfig>,
    /// SHA-256 of the certificate.
    pub hash: [u8; 32],
    made: SystemTime,
}

impl Certificate {
    pub fn new(now: SystemTime) -> Result<Self, String> {
        let since = now
            .checked_sub(EARLY)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .ok_or("the clock isn't set")?;
        let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])
            .map_err(|e| format!("certificate: {e}"))?;
        params.not_before = rcgen::date_time_ymd(1970, 1, 1) + since;
        params.not_after = params.not_before + VALID;
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| format!("certificate key: {e}"))?;
        let cert = params
            .self_signed(&key)
            .map_err(|e| format!("certificate: {e}"))?;
        let der = cert.der().clone();
        let mut hash = [0; 32];
        hash.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, &der).as_ref());
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .and_then(|b| {
                b.with_no_client_auth()
                    .with_single_cert(vec![der], key.into())
            })
            .map_err(|e| format!("certificate: {e}"))?;
        tls.alpn_protocols = vec![b"h3".to_vec()];
        Ok(Certificate {
            tls: Arc::new(tls),
            hash,
            made: now,
        })
    }

    /// Due for a new one. By the wall clock, as a browser sees it: this machine may have
    /// slept for days, or its clock been set.
    pub fn old(&self, now: SystemTime) -> bool {
        now.duration_since(self.made)
            .map_or(true, |age| age > RENEW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_replaced_long_before_it_ends() {
        let now = SystemTime::now();
        let c = Certificate::new(now).unwrap();
        assert!(!c.old(now) && !c.old(now + DAY * 5));
        assert!(c.old(now + DAY * 7));
        assert!(c.old(now - DAY), "the clock was set back");
        assert!(RENEW + EARLY + DAY * 4 < VALID && VALID < DAY * 14);
        assert_ne!(Certificate::new(now).unwrap().hash, c.hash);
        assert!(Certificate::new(UNIX_EPOCH).is_err());
    }
}
