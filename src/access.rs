//! Which requests voxl answers. Browsers let any web page open a WebSocket to voxl or send
//! it requests, and a page whose own domain is made to resolve to voxl's address (DNS
//! rebinding) even counts as voxl's own page. So voxl only answers a `Host` that can't be
//! rebound (an IP address or localhost) or that `--allowed-hosts` names, and turns away
//! what a browser sends from another site's page (its `Origin`) unless `--allowed-origins`
//! names that site. Programs that aren't browsers send no `Origin` and get through.
//!
//! The QUIC connection (`/qt`) follows the same rules, but its page often isn't at the
//! address it connects to: one loaded through a reverse proxy goes to the LAN address. So
//! there the page's origin may also be one that voxl has just sent a key, over a WebSocket
//! which these rules let through.

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::IpAddr;
use std::sync::Arc;

pub struct Access {
    /// Host names: ".example.com" also covers its subdomains, "*" any host.
    hosts: Vec<String>,
    /// Origins (`scheme://host[:port]`), "*" any origin.
    origins: Vec<String>,
}

impl Access {
    /// From `--allowed-hosts` and `--allowed-origins`, both comma-separated.
    pub fn new(hosts: Option<&str>, origins: Option<&str>) -> Self {
        let list = |v: Option<&str>| -> Vec<String> {
            v.unwrap_or("")
                .split(',')
                .map(|s| s.trim().trim_end_matches('/').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        };
        Access {
            // A port given with a host name doesn't matter: the name is what's rebound.
            hosts: list(hosts).iter().map(|h| split_host(h).0).collect(),
            origins: list(origins).iter().map(|o| origin_key(o)).collect(),
        }
    }

    fn host_allowed(&self, name: &str) -> bool {
        name.parse::<IpAddr>().is_ok()
            || name == "localhost"
            || name.ends_with(".localhost")
            || self.hosts.iter().any(|h| {
                h == "*"
                    || h == name
                    || h.strip_prefix('.')
                        .is_some_and(|domain| name == domain || name.ends_with(h.as_str()))
            })
    }

    /// Why a WebTransport request to `/qt` is turned away, or `None` to accept it.
    /// `authority` is its `:authority` and `origin` its `Origin`. `offered` tells whether a
    /// page of that origin holds an unused key (`Keys::offered_to`). The key itself is
    /// still to be checked.
    pub fn refuse_quic(
        &self,
        authority: &str,
        origin: Option<&str>,
        offered: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        let why = self.refuse(Some(authority), origin)?;
        // A host name voxl doesn't serve stays refused, whoever asks.
        let known = self.host_allowed(&split_host(authority).0);
        (!known || !origin.is_some_and(offered)).then_some(why)
    }

    /// Why a request with these `Host` and `Origin` headers is turned away, or `None` to
    /// answer it.
    fn refuse(&self, host: Option<&str>, origin: Option<&str>) -> Option<String> {
        let (name, port) = host.map(split_host).unwrap_or_default();
        // Browsers always send a Host, so one without it comes from another kind of client.
        if host.is_some() && !self.host_allowed(&name) {
            return Some(format!(
                "voxl doesn't answer for the host {name:?}. To serve it under that name, start voxl with --allowed-hosts={name}"
            ));
        }
        let origin = origin?.trim();
        let lower = origin.to_ascii_lowercase();
        let key = origin_key(&lower);
        if self.origins.iter().any(|o| o == "*" || *o == key) {
            return None;
        }
        // voxl's own page: the origin the browser loaded it from is the host it asks for.
        let own = host.is_some()
            && split_origin(&lower).is_some_and(|(n, p, default)| {
                n == name && p.unwrap_or(default) == port.unwrap_or(default)
            });
        (!own).then(|| {
            format!(
                "voxl only takes requests from its own page, not from {origin}. To let that site connect, start voxl with --allowed-origins={origin}"
            )
        })
    }
}

/// Splits a `Host` value into its lowercase name (an IPv6 address without the brackets)
/// and its port. A port that isn't a number becomes 0, which matches no origin.
fn split_host(v: &str) -> (String, Option<u16>) {
    let v = v.trim();
    let (name, port) = match v.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, after)) => (ip, after.strip_prefix(':')),
            None => (rest, None),
        },
        None => match v.rsplit_once(':') {
            Some((n, p)) if !n.contains(':') => (n, Some(p)),
            _ => (v, None),
        },
    };
    (
        name.trim_end_matches('.').to_ascii_lowercase(),
        port.map(|p| p.parse().unwrap_or(0)),
    )
}

/// Splits an origin into its host name, its port and its scheme's default port; `None`
/// for one that isn't http(s), such as the "null" of a sandboxed frame.
fn split_origin(v: &str) -> Option<(String, Option<u16>, u16)> {
    let (scheme, rest) = v.split_once("://")?;
    let default = match scheme {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        _ => return None,
    };
    let (name, port) = split_host(rest);
    Some((name, port, default))
}

/// An origin with its port written out, so `https://a.example` and `https://a.example:443`
/// compare equal; anything else as it is.
pub(crate) fn origin_key(v: &str) -> String {
    let v = v.trim().to_ascii_lowercase();
    match (v.split_once("://"), split_origin(&v)) {
        (Some((scheme, _)), Some((name, port, default))) => {
            format!("{scheme}://{name}:{}", port.unwrap_or(default))
        }
        _ => v,
    }
}

fn value(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    // A value that isn't text can't name an allowed host or origin.
    headers.get(name).map(|v| v.to_str().unwrap_or(""))
}

/// The `Origin` of a request [`check`] let through: the WebSocket's goes with the key for
/// its QUIC connection.
pub fn origin(headers: &HeaderMap) -> Option<&str> {
    value(headers, header::ORIGIN)
}

/// The log target of refused requests. Anyone who reaches the port can cause them and choose
/// their text, so `logring` leaves them out of what a bug report gets.
pub const REFUSED: &str = "voxl::refused";

/// Logs a refused request, at most one every few seconds and not much of it: a stranger must
/// not be able to fill the log.
fn log_refusal(method: &axum::http::Method, path: &str, why: &str) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(5);
    static LAST: parking_lot::Mutex<(Option<std::time::Instant>, u32)> =
        parking_lot::Mutex::new((None, 0));
    let others = {
        let mut last = LAST.lock();
        if last.0.is_some_and(|t| t.elapsed() < EVERY) {
            last.1 = last.1.saturating_add(1);
            return;
        }
        last.0 = Some(std::time::Instant::now());
        std::mem::take(&mut last.1)
    };
    let short = |s: &str, most| s.chars().take(most).collect::<String>();
    let (path, why) = (short(path, 100), short(why, 300));
    log::warn!(target: REFUSED, "refused {method} {path}: {why} ({others} more since the last one)");
}

/// Middleware for every route: answers 403 instead of running the handler for a request
/// [`Access`] turns away.
pub async fn check(State(access): State<Arc<Access>>, req: Request, next: Next) -> Response {
    let host =
        value(req.headers(), header::HOST).or_else(|| req.uri().authority().map(|a| a.as_str()));
    if let Some(why) = access.refuse(host, origin(req.headers())) {
        log_refusal(req.method(), req.uri().path(), &why);
        return (StatusCode::FORBIDDEN, why).into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served(a: &Access, host: &str, origin: Option<&str>) -> bool {
        a.refuse(Some(host), origin).is_none()
    }

    #[test]
    fn unlisted_host_names_are_refused() {
        let a = Access::new(None, None);
        // A host name voxl wasn't told to serve.
        assert!(!served(&a, "other.example:6901", None));
        assert!(!served(
            &a,
            "other.example:6901",
            Some("http://other.example:6901")
        ));
        // Names that can't be rebound.
        for host in [
            "127.0.0.1:6901",
            "[::1]:6901",
            "10.0.0.5",
            "localhost:6901",
            "voxl.localhost",
        ] {
            assert!(served(&a, host, None), "{host}");
        }
    }

    #[test]
    fn other_sites_pages_are_refused() {
        let a = Access::new(None, None);
        assert!(!served(
            &a,
            "127.0.0.1:6901",
            Some("https://another-site.example")
        ));
        assert!(!served(&a, "127.0.0.1:6901", Some("null")));
        // Another app on the same machine is another site.
        assert!(!served(&a, "localhost:6901", Some("http://localhost:3000")));
        // voxl's own page, and programs that send no Origin.
        assert!(served(&a, "127.0.0.1:6901", Some("http://127.0.0.1:6901")));
        assert!(served(&a, "[::1]:6901", Some("http://[::1]:6901")));
        assert!(served(&a, "127.0.0.1:6901", None));
    }

    #[test]
    fn allowed_hosts_and_origins_are_served() {
        // Behind a proxy that keeps the viewer's host name (TLS ends at the proxy).
        let a = Access::new(
            Some(".preview.example.com,pc.local:6901"),
            Some("https://app.example.com/"),
        );
        assert!(served(
            &a,
            "abc.preview.example.com",
            Some("https://abc.preview.example.com")
        ));
        assert!(served(
            &a,
            "abc.preview.example.com:443",
            Some("https://abc.preview.example.com")
        ));
        assert!(served(&a, "preview.example.com", None));
        assert!(served(&a, "pc.local:6901", Some("http://pc.local:6901")));
        assert!(!served(&a, "notpreview.example.com", None));
        // A page on the allowed site may connect; others still can't.
        assert!(served(
            &a,
            "127.0.0.1:6901",
            Some("https://app.example.com")
        ));
        assert!(!served(
            &a,
            "127.0.0.1:6901",
            Some("https://another-site.example")
        ));
        // The proxied page's origin has to match the host it asked for.
        assert!(!served(
            &a,
            "abc.preview.example.com",
            Some("https://xyz.preview.example.com")
        ));

        // An allowed origin matches with or without its scheme's default port.
        let ports = Access::new(None, Some("https://app.example.com:443,http://pc.example"));
        assert!(served(
            &ports,
            "127.0.0.1:6901",
            Some("https://app.example.com")
        ));
        assert!(served(
            &ports,
            "127.0.0.1:6901",
            Some("http://pc.example:80")
        ));
        assert!(!served(
            &ports,
            "127.0.0.1:6901",
            Some("https://app.example.com:8443")
        ));
        assert!(!served(
            &ports,
            "127.0.0.1:6901",
            Some("http://app.example.com")
        ));

        let any = Access::new(Some("*"), Some("*"));
        assert!(served(
            &any,
            "other.example",
            Some("https://another-site.example")
        ));
    }

    /// Whether `/qt` at `authority` takes a page of `origin`, when a key was sent to a page
    /// of `keyed` whose WebSocket went to `ws_host`.
    fn quic(a: &Access, ws_host: &str, keyed: &str, authority: &str, origin: &str) -> bool {
        // The key is only sent on a WebSocket that was let through.
        let sent = served(a, ws_host, Some(keyed));
        let offered = |o: &str| sent && origin_key(o) == origin_key(keyed);
        a.refuse_quic(authority, Some(origin), offered).is_none()
    }

    #[test]
    fn a_page_behind_a_proxy_reaches_the_lan_address() {
        let site = "https://voxl.example.com";
        let other = "https://another-site.example";
        // The proxy keeps the host name, or sends its own and the site is an allowed origin.
        let keeps = Access::new(Some("voxl.example.com"), None);
        let rewrites = Access::new(None, Some(site));
        for (a, ws_host) in [(&keeps, "voxl.example.com"), (&rewrites, "127.0.0.1:6901")] {
            for lan in ["192.168.1.5:6901", "100.100.1.2:6901", "[fd00::5]:6901"] {
                assert!(quic(a, ws_host, site, lan, site), "{lan}");
                // The same origin written differently.
                assert!(quic(a, ws_host, site, lan, "https://VOXL.example.com:443"));
                // Another site, also while voxl's own page holds a key, and another port
                // or scheme of the same one.
                for no in [
                    other,
                    "null",
                    "",
                    "https://voxl.example.com:8443",
                    "http://voxl.example.com",
                    "https://voxl.example.com.evil.example",
                ] {
                    assert!(!quic(a, ws_host, site, lan, no), "{lan} {no:?}");
                }
                // Another site's WebSocket was refused, so it has no key to go by.
                assert!(!quic(a, ws_host, other, lan, other));
            }
        }
        // Without a key the proxied page's name isn't enough, unless it is allowed anyway.
        let none = |a: &Access| a.refuse_quic("192.168.1.5:6901", Some(site), |_| false);
        assert!(none(&keeps).is_some());
        assert!(none(&rewrites).is_none());
    }

    #[test]
    fn quic_keeps_the_host_and_origin_rules() {
        let a = Access::new(None, None);
        // voxl's own page, at another of its addresses and through a tunnel.
        let own = "https://192.168.1.5:6901";
        assert!(quic(&a, "192.168.1.5:6901", own, "192.168.1.5:6901", own));
        assert!(quic(&a, "192.168.1.5:6901", own, "10.8.0.2:6901", own));
        let tunnel = "http://localhost:9000";
        assert!(quic(&a, "localhost:9000", tunnel, "10.8.0.2:6901", tunnel));
        // A name voxl doesn't serve is refused even with a key.
        assert!(!quic(&a, "192.168.1.5:6901", own, "evil.example:6901", own));
        assert!(!quic(&a, "192.168.1.5:6901", own, "", own));
        // Programs send no Origin; their key is checked next.
        assert!(a.refuse_quic("192.168.1.5:6901", None, |_| false).is_none());
        // Everything allowed.
        let any = Access::new(Some("*"), Some("*"));
        assert!(any
            .refuse_quic("x.example", Some("https://y.example"), |_| false)
            .is_none());
    }
}
