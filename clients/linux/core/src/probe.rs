//! Finding a server and explaining why it didn't answer. Mirrors VoxlKit/ServerProbe.swift.

use crate::address::ServerAddress;
use crate::connection::ConnectionState;
use crate::http::HttpReply;
use crate::library::Machine;
use crate::trust;
use futures_util::future::join_all;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use url::{Position, Url};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub url: Url,
    /// Set for a self-signed certificate. Show it before sending a password.
    pub certificate: Option<String>,
}

/// Plain HTTP leaving this computer.
pub fn is_unprotected(url: &Url) -> bool {
    url.scheme() == "http" && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Tries the candidates together, preferring the first one that answers.
pub async fn find(address: &ServerAddress) -> Option<Found> {
    let attempts = address.candidates.iter().map(|url| async move {
        let reply = get(url, Request::Discover).await.ok()?;
        reply.healthy().then(|| Found {
            url: url.clone(),
            certificate: reply.certificate,
        })
    });
    join_all(attempts).await.into_iter().flatten().next()
}

/// None when voxl answers. Only asks for the public health check.
pub async fn problem(machine: &Machine) -> Option<ConnectionState> {
    let request = Request::Health(machine.certificate.as_deref());
    match get(&machine.url, request).await {
        Ok(reply) if reply.healthy() => None,
        result => Some(failure(result)),
    }
}

/// For the tray. No password, no WebSocket that might wake a display.
pub async fn healthz(machine: &Machine) -> bool {
    problem(machine).await.is_none()
}

/// A failed socket is diagnosed with a page that needs the password too.
pub(crate) async fn diagnose(machine: &Machine, password: &str) -> Option<ConnectionState> {
    if password.chars().any(char::is_control) {
        return Some(ConnectionState::WrongPassword);
    }
    let request = Request::Stats(machine.certificate.as_deref(), password);
    match get(&machine.url, request).await {
        Ok(reply) if reply.status == 200 => None,
        Ok(reply) if reply.status == 401 => Some(ConnectionState::WrongPassword),
        Ok(reply)
            if reply.status == 403 && !password.is_empty() && reply.body.contains(password) =>
        {
            Some(ConnectionState::Refused(
                "The machine refused the connection.".into(),
            ))
        }
        result => Some(failure(result)),
    }
}

fn failure(result: Result<Reply, trust::Error>) -> ConnectionState {
    use ConnectionState::*;
    match result {
        Err(trust::Error::UnknownCertificate(hash)) => UnknownCertificate(hash),
        Err(trust::Error::Io(e)) if e.kind() == io::ErrorKind::ConnectionRefused => NotRunning,
        Err(_) => Unreachable,
        Ok(reply) if reply.status == 403 => Refused(
            reply
                .body
                .replace(|c: char| c.is_control() || crate::names::is_format(c), " "),
        ),
        Ok(_) => NotRunning,
    }
}

struct Reply {
    status: u16,
    body: String,
    certificate: Option<String>,
}

impl Reply {
    fn healthy(&self) -> bool {
        self.status == 200 && self.body.trim() == "ok"
    }
}

enum Request<'a> {
    Discover,
    Health(Option<&'a str>),
    Stats(Option<&'a str>, &'a str),
}

async fn get(url: &Url, request: Request<'_>) -> Result<Reply, trust::Error> {
    timeout(Duration::from_secs(5), async {
        let (mut stream, certificate) = match request {
            Request::Discover => trust::discover(url).await?,
            Request::Health(pin) | Request::Stats(pin, _) => {
                (trust::connect(url, pin).await?, None)
            }
        };
        let host = &url[Position::BeforeHost..Position::AfterPort];
        let (path, password) = match request {
            Request::Stats(_, password) => ("stats", password),
            _ => ("healthz", ""),
        };
        let mut head = format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        if !password.is_empty() {
            head.push_str(&format!("Authorization: Bearer {password}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        let (status, body) = read_reply(stream).await?;
        Ok(Reply {
            status,
            body,
            certificate,
        })
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

// One request only, never follow redirects. Bound headers, chunk framing and body
// together, and keep only the first 1000 bytes of a refusal or health response.
async fn read_reply(stream: trust::Stream) -> io::Result<(u16, String)> {
    let mut reply = HttpReply::default();
    let mut input = stream.take(64 << 10);
    let mut buffer = [0; 4096];
    let mut body = Vec::new();
    while !reply.is_complete() && body.len() < 1000 {
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            if !reply.close() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            break;
        }
        let data = reply
            .receive(&buffer[..n])
            .map_err(|_| io::ErrorKind::InvalidData)?;
        body.extend_from_slice(&data[..data.len().min(1000 - body.len())]);
    }
    let status = reply.status.ok_or(io::ErrorKind::InvalidData)?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    fn machine(listener: &TcpListener, scheme: &str) -> Machine {
        let addr = listener.local_addr().expect("local address");
        Machine {
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            url: Url::parse(&format!("{scheme}://{addr}")).expect("test URL"),
            certificate: None,
            os: None,
        }
    }

    async fn respond(stream: trust::Stream, response: &str) -> io::Result<String> {
        let mut input = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if input.read_line(&mut head).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        input.get_mut().write_all(response.as_bytes()).await?;
        input.get_mut().shutdown().await?;
        Ok(head)
    }

    async fn server(response: &str) -> io::Result<(Machine, JoinHandle<io::Result<String>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let machine = machine(&listener, "http");
        let response = format!("HTTP/1.1 {response}");
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await?;
            respond(Box::new(tcp), &response).await
        });
        Ok((machine, task))
    }

    fn assert_public(request: &str) {
        let request = request.to_lowercase();
        assert!(request.starts_with("get /healthz http/1.1\r\n"));
        for header in ["authorization", "cookie", "upgrade", "sec-websocket-key"] {
            assert!(!request.contains(&format!("\r\n{header}:")));
        }
    }

    #[tokio::test]
    async fn asks_only_for_the_public_health_check() -> io::Result<()> {
        let (machine, request) = server("200 OK\r\nContent-Length: 3\r\n\r\nok\n").await?;
        assert!(healthz(&machine).await);
        assert_public(&request.await??);
        // The listener has closed.
        assert_eq!(problem(&machine).await, Some(ConnectionState::NotRunning));
        Ok(())
    }

    #[tokio::test]
    async fn explains_refusals_and_non_voxl_servers() -> io::Result<()> {
        use ConnectionState::*;
        for (response, expected) in [
            ("200 OK\r\n\r\n<html>", NotRunning),
            ("502 Bad Gateway\r\n\r\n", NotRunning),
            (
                "403 Forbidden\r\n\r\nnot this host",
                Refused("not this host".into()),
            ),
            ("401 Unauthorized\r\n\r\n", NotRunning),
        ] {
            let (machine, _) = server(response).await?;
            assert_eq!(problem(&machine).await, Some(expected));
        }
        let (machine, request) = server("401 Unauthorized\r\n\r\n").await?;
        assert_eq!(diagnose(&machine, "synthetic").await, Some(WrongPassword));
        let request = request.await??;
        assert!(request.starts_with("GET /stats HTTP/1.1\r\n"));
        assert!(request.contains("\r\nAuthorization: Bearer synthetic\r\n"));
        Ok(())
    }

    #[tokio::test]
    async fn no_redirects_or_injected_headers() -> io::Result<()> {
        let other = TcpListener::bind("127.0.0.1:0").await?;
        let response = format!(
            "302 Found\r\nLocation: http://{}/healthz\r\n\r\n",
            other.local_addr()?
        );
        let (machine, _) = server(&response).await?;
        assert_eq!(problem(&machine).await, Some(ConnectionState::NotRunning));
        assert_eq!(
            diagnose(&machine, "a\r\nX: b").await,
            Some(ConnectionState::WrongPassword)
        );
        assert!(
            timeout(Duration::from_millis(20), other.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn discovery_prefers_the_first_good_candidate_and_reports_its_pin() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let secure = machine(&listener, "https");
        let (tls, hash) = trust::test_server();
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await?;
            let stream = tls.accept(tcp).await?;
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            let request = respond(Box::new(stream), response).await?;
            let (tcp, _) = listener.accept().await?;
            assert!(tls.accept(tcp).await.is_err());
            io::Result::Ok(request)
        });
        let chunked = "200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        let (plain, request) = server(chunked).await?;
        let address = ServerAddress {
            host: "127.0.0.1".into(),
            candidates: vec![secure.url.clone(), plain.url],
            password: Some("synthetic".into()),
        };
        let found = find(&address).await.expect("server");
        assert_eq!(found.url, secure.url);
        assert_eq!(found.certificate.as_ref(), Some(&hash));
        assert_eq!(
            problem(&secure).await,
            Some(ConnectionState::UnknownCertificate(hash))
        );
        assert_public(&task.await??);
        assert_public(&request.await??);
        Ok(())
    }

    #[tokio::test]
    async fn refusal_does_not_repeat_a_password() -> io::Result<()> {
        let (machine, _) = server("403 Forbidden\r\n\r\nBearer synthetic").await?;
        let problem = diagnose(&machine, "synthetic").await;
        assert!(!format!("{problem:?}").contains("synthetic"));
        Ok(())
    }
}
