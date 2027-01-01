//! Host names, IP addresses, URLs and voxl sign-in links. Mirrors ServerAddress.swift.

use std::net::Ipv6Addr;
use url::{Position, Url};

#[derive(Clone, PartialEq, Eq)]
pub struct ServerAddress {
    /// Base URLs to try, best first. Never includes credentials or a query.
    pub candidates: Vec<Url>,
    pub password: Option<String>,
    pub host: String,
}

impl ServerAddress {
    pub fn parse(input: &str) -> Option<Self> {
        let text = input.trim();
        if text.is_empty() || text.contains(char::is_whitespace) || text.contains('\\') {
            return None;
        }
        let (scheme, rest) = match text.split_once("://") {
            Some((scheme, rest)) => (Some(scheme), rest),
            None => (None, text),
        };
        let server = rest.split(['/', '?', '#']).next()?;
        if server.is_empty() {
            return None;
        }
        let bare_ip = text.parse::<Ipv6Addr>().ok();
        let url = match (scheme, bare_ip) {
            (Some(_), _) => Url::parse(text),
            (_, Some(ip)) => Url::parse(&format!("https://[{ip}]")),
            _ => Url::parse(&format!("https://{text}")),
        }
        .ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let authority = &url[Position::BeforeHost..Position::AfterHost];
        let host = authority.trim_matches(['[', ']']).to_owned();
        if host.is_empty() {
            return None;
        }
        // Like URLComponents, keep literal '+' characters in sign-in tokens.
        let query = url.query().unwrap_or_default().replace('+', "%2B");
        let password = url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "token")
            .and_then(|(_, value)| (!value.is_empty()).then(|| value.into_owned()));

        let base = |scheme, port| Url::parse(&format!("{scheme}://{authority}:{port}")).ok();
        // Url normalizes an explicit :443 away. For a bare host:443 still try HTTP there.
        let port = url.port().or_else(|| {
            if bare_ip.is_some() {
                return None;
            }
            server.rsplit_once(':')?.1.parse::<u16>().ok()
        });
        let candidates = if scheme.is_some() {
            vec![Url::parse(&url.origin().ascii_serialization()).ok()?]
        } else if let Some(port) = port {
            vec![base("https", port)?, base("http", port)?]
        } else {
            // voxl's own port, tailscale serve, standard HTTPS, then plain HTTP.
            vec![
                base("https", 6901)?,
                base("https", 6443)?,
                base("https", 443)?,
                base("http", 6901)?,
            ]
        };
        Some(Self {
            candidates,
            password,
            host,
        })
    }

    /// The first label of a host name, or the whole IP address.
    pub fn suggested_name(&self) -> &str {
        if self.host.contains(':') || self.host.chars().all(|c| c.is_numeric() || c == '.') {
            &self.host
        } else {
            self.host
                .split('.')
                .find(|s| !s.is_empty())
                .unwrap_or(&self.host)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(address: &ServerAddress) -> Vec<&str> {
        address.candidates.iter().map(Url::as_str).collect()
    }

    #[test]
    fn usual_ports_in_order() {
        let bare = ServerAddress::parse(" 192.168.1.20 ").unwrap();
        assert_eq!(
            urls(&bare),
            [
                "https://192.168.1.20:6901/",
                "https://192.168.1.20:6443/",
                "https://192.168.1.20/",
                "http://192.168.1.20:6901/"
            ]
        );
        assert!(bare.password.is_none());
        assert_eq!(bare.suggested_name(), "192.168.1.20");
    }

    #[test]
    fn explicit_port_tries_both_schemes() {
        let port = ServerAddress::parse("pi.local:7000").unwrap();
        assert_eq!(
            urls(&port),
            ["https://pi.local:7000/", "http://pi.local:7000/"]
        );
        assert_eq!(port.suggested_name(), "pi");
        assert_eq!(
            urls(&ServerAddress::parse("pi:443").unwrap()),
            ["https://pi/", "http://pi:443/"]
        );
    }

    #[test]
    fn sign_in_link_leaves_only_the_origin() {
        let link = ServerAddress::parse("http://localhost:6901/?token=s%26cret").unwrap();
        assert_eq!(urls(&link), ["http://localhost:6901/"]);
        assert!(link.password.as_deref() == Some("s&cret"));
        let link =
            ServerAddress::parse("HTTPS://user@example.com:443/a?x=1&token=a+b%2Bc#f").unwrap();
        assert_eq!(urls(&link), ["https://example.com/"]);
        assert!(link.password.as_deref() == Some("a+b+c"));
        assert!(
            ServerAddress::parse("https://example.com/?token=&token=x")
                .unwrap()
                .password
                .is_none()
        );
    }

    #[test]
    fn ipv6_with_and_without_brackets() {
        let v6 = ServerAddress::parse("fd7a:115c::1").unwrap();
        assert_eq!(urls(&v6)[0], "https://[fd7a:115c::1]:6901/");
        assert_eq!(v6.suggested_name(), "fd7a:115c::1");
        assert_eq!(
            urls(&ServerAddress::parse("[::1]:80").unwrap()),
            ["https://[::1]:80/", "http://[::1]/"]
        );
    }

    #[test]
    fn invalid_addresses() {
        for bad in [
            "",
            "   ",
            "ftp://x",
            "two words",
            "https://",
            "https:///path",
            "host:65536",
            "bad:port",
        ] {
            assert!(ServerAddress::parse(bad).is_none());
        }
    }
}
