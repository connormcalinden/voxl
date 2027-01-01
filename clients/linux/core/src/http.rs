//! Mirrors VoxlKit/HTTPExchange.swift and VoxlProtocol/HTTPReply.swift.

use crate::files::{FileRequest, MachineAccess};
use crate::local::PartialFile;
use crate::upload::{TransferProblem, UploadFile};
use bytes::{Buf, BytesMut};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Instant, sleep_until, timeout};

/// Clones share progress, including across simultaneous uploads.
#[derive(Clone, Debug, Default)]
pub struct TransferMeter(Arc<Mutex<(u64, Option<u64>)>>);

impl TransferMeter {
    pub fn new(total: Option<u64>) -> Self {
        Self(Arc::new(Mutex::new((0, total))))
    }
    pub fn done(&self) -> u64 {
        self.0.lock().0
    }
    pub fn total(&self) -> Option<u64> {
        self.0.lock().1
    }
    pub fn fraction(&self) -> Option<f64> {
        let (done, total) = *self.0.lock();
        total.map(|n| {
            if n == 0 {
                1.0
            } else {
                (done as f64 / n as f64).min(1.0)
            }
        })
    }
}

type Result<T> = std::result::Result<T, TransferProblem>;
const PIECE: usize = 256 << 10;
const MAX_LINE: usize = 32 << 10;

impl TransferMeter {
    fn add(&self, n: usize) {
        let mut state = self.0.lock();
        state.0 = state.0.saturating_add(n as u64);
    }
    fn expect(&self, total: Option<u64>) {
        self.0.lock().1 = total;
    }
}

#[derive(Default, Clone, Copy)]
enum Body {
    #[default]
    Head,
    Counted(u64),
    UntilClosed,
    ChunkSize,
    Chunk(u64),
    ChunkEnd,
    Trailer,
    Complete,
}

/// Incremental HTTP/1.x framing. A closed socket can't certify a whole download.
#[derive(Default)]
pub struct HttpReply {
    pub status: Option<u16>,
    pub length: Option<u64>,
    body: Body,
    until_closed: bool,
    pending: BytesMut,
    scanned: usize,
    metadata: usize,
}

impl HttpReply {
    pub fn is_complete(&self) -> bool {
        matches!(self.body, Body::Complete)
    }
    pub fn has_known_end(&self) -> bool {
        !self.until_closed
    }

    pub fn close(&mut self) -> bool {
        if self.until_closed {
            self.body = Body::Complete;
        }
        self.is_complete()
    }

    fn through(&mut self, delimiter: &[u8]) -> Result<Option<BytesMut>> {
        let start = self.scanned.saturating_sub(delimiter.len() - 1);
        let end = self.pending[start..]
            .windows(delimiter.len())
            .position(|w| w == delimiter);
        let Some(end) = end.map(|i| start + i) else {
            if self.pending.len() > MAX_LINE + delimiter.len() - 1 {
                return Err(TransferProblem::malformed());
            }
            self.scanned = self.pending.len();
            return Ok(None);
        };
        if end > MAX_LINE {
            return Err(TransferProblem::malformed());
        }
        self.scanned = 0;
        let line = self.pending.split_to(end);
        self.pending.advance(delimiter.len());
        Ok(Some(line))
    }

    fn head(&mut self, text: &str) -> Result<()> {
        let bad = TransferProblem::malformed;
        let mut lines = text.split("\r\n");
        let mut first = lines.next().ok_or_else(bad)?.split_ascii_whitespace();
        if !matches!(first.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
            return Err(bad());
        }
        let digits = first.next().ok_or_else(bad)?;
        let code = digits.parse::<u16>().map_err(|_| bad())?;
        if digits.len() != 3 || code < 100 {
            return Err(bad());
        }
        if code == 101 {
            return Err(bad());
        }
        if code < 200 {
            return Ok(());
        }

        let mut chunked = false;
        for line in lines {
            let (key, value) = line.split_once(':').ok_or_else(bad)?;
            if key.is_empty() || key.bytes().any(|b| b <= b' ' || b >= 127) {
                return Err(bad());
            }
            let value = value.trim_matches([' ', '\t']);
            match key.to_ascii_lowercase().as_str() {
                "content-length" => {
                    if !value.bytes().all(|c| c.is_ascii_digit()) {
                        return Err(bad());
                    }
                    let n = value.parse::<i64>().map_err(|_| bad())? as u64;
                    if self.length.replace(n).is_some_and(|old| old != n) {
                        return Err(bad());
                    }
                }
                "transfer-encoding" => {
                    if chunked || !value.eq_ignore_ascii_case("chunked") {
                        return Err(bad());
                    }
                    chunked = true;
                }
                "content-encoding" if !value.eq_ignore_ascii_case("identity") => return Err(bad()),
                _ => {}
            }
        }
        if chunked && self.length.is_some() {
            return Err(bad());
        }
        self.status = Some(code);
        self.body = match self.length {
            _ if matches!(code, 204 | 304) => Body::Complete,
            Some(0) => Body::Complete,
            Some(n) => Body::Counted(n),
            None if chunked => Body::ChunkSize,
            None => {
                self.until_closed = true;
                Body::UntilClosed
            }
        };
        Ok(())
    }

    /// Return just the body bytes in this piece, without chunk sizes or trailers.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        if self.is_complete() {
            return Ok(out);
        }
        self.pending.extend_from_slice(bytes);
        while !self.pending.is_empty() {
            match self.body {
                Body::Head => {
                    let Some(raw) = self.through(b"\r\n\r\n")? else {
                        break;
                    };
                    self.metadata += raw.len() + 4;
                    if self.metadata > 64 << 10 {
                        return Err(TransferProblem::malformed());
                    }
                    self.head(&String::from_utf8_lossy(&raw))?;
                }
                Body::Complete => break,
                Body::UntilClosed => out.extend_from_slice(&self.pending.split()),
                Body::Counted(left) | Body::Chunk(left) => {
                    let take = left.min(self.pending.len() as u64);
                    out.extend_from_slice(&self.pending.split_to(take as usize));
                    self.body = match (self.body, left - take) {
                        (Body::Counted(_), 0) => Body::Complete,
                        (Body::Counted(_), n) => Body::Counted(n),
                        (_, 0) => Body::ChunkEnd,
                        (_, n) => Body::Chunk(n),
                    };
                }
                Body::ChunkSize | Body::ChunkEnd | Body::Trailer => {
                    let Some(line) = self.through(b"\r\n")? else {
                        break;
                    };
                    match self.body {
                        Body::ChunkSize => {
                            let digits = line
                                .as_ref()
                                .split(|&b| b == b';')
                                .next()
                                .unwrap_or_default()
                                .trim_ascii();
                            if digits.len() > 15 || !digits.iter().all(u8::is_ascii_hexdigit) {
                                return Err(TransferProblem::malformed());
                            }
                            let n = u64::from_str_radix(&String::from_utf8_lossy(digits), 16)
                                .map_err(|_| TransferProblem::malformed())?;
                            self.body = if n == 0 {
                                Body::Trailer
                            } else {
                                Body::Chunk(n)
                            };
                        }
                        Body::ChunkEnd if !line.is_empty() => {
                            return Err(TransferProblem::malformed());
                        }
                        Body::ChunkEnd => self.body = Body::ChunkSize,
                        Body::Trailer if line.is_empty() => self.body = Body::Complete,
                        Body::Trailer => {
                            self.metadata += line.len() + 2;
                            if self.metadata > 64 << 10 {
                                return Err(TransferProblem::malformed());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(out)
    }
}

/// A fresh connection per request. Neither side outlives this future.
pub(crate) struct Exchange<'a> {
    pub access: &'a MachineAccess,
    pub patience: Duration,
    pub request: FileRequest,
}

pub(crate) enum Transfer<'a> {
    Message,
    Upload(UploadFile, &'a TransferMeter),
    Download(&'a mut PartialFile, &'a TransferMeter, &'a mut bool),
}

impl Exchange<'_> {
    pub async fn run(self, transfer: Transfer<'_>) -> Result<Vec<u8>> {
        let head = self.access.head(&self.request)?;
        let stream = timeout(Duration::from_secs(8), self.access.connect())
            .await
            .map_err(|_| TransferProblem::LostConnection)??;
        let (reader, writer) = tokio::io::split(stream);
        let last = Mutex::new(Instant::now());
        let (upload, download, limit) = match transfer {
            Transfer::Message => (None, None, 8 << 20),
            Transfer::Upload(file, meter) => (Some((file, meter)), None, 64 << 10),
            Transfer::Download(part, meter, started) => {
                (None, Some((part, meter, started)), 64 << 10)
            }
        };
        let receive = receive(reader, download, limit, &last, self.access);
        let send = send(writer, &head, &self.request.body, upload, &last);
        tokio::pin!(receive);
        let watch = async {
            loop {
                let progress = *last.lock();
                let Some(deadline) = progress.checked_add(self.patience) else {
                    return std::future::pending::<()>().await;
                };
                if Instant::now() >= deadline {
                    break;
                }
                sleep_until(deadline).await;
            }
        };
        // A refusal can arrive before the machine takes the whole upload, even
        // after a failed write. Give it a moment to say why.
        let exchange = async {
            tokio::select! {
                biased;
                result = send => match result {
                    Ok(()) => receive.await,
                    Err(TransferProblem::LostConnection) => match timeout(Duration::from_secs(2), receive).await {
                        Ok(Err(e)) => Err(e),
                        _ => Err(TransferProblem::LostConnection),
                    },
                    Err(e) => Err(e),
                },
                result = &mut receive => match result {
                    Err(e) => Err(e),
                    Ok(_) => Err(TransferProblem::LostConnection),
                },
            }
        };
        tokio::select! {
            result = exchange => result,
            _ = watch => Err(TransferProblem::LostConnection),
        }
    }
}

async fn send(
    mut writer: impl AsyncWrite + Unpin,
    head: &[u8],
    body: &[u8],
    upload: Option<(UploadFile, &TransferMeter)>,
    last: &Mutex<Instant>,
) -> Result<()> {
    async fn write(
        writer: &mut (impl AsyncWrite + Unpin),
        mut bytes: &[u8],
        last: &Mutex<Instant>,
    ) -> Result<()> {
        while !bytes.is_empty() {
            let n = writer
                .write(bytes)
                .await
                .map_err(|_| TransferProblem::LostConnection)?;
            if n == 0 {
                return Err(TransferProblem::LostConnection);
            }
            *last.lock() = Instant::now();
            bytes = &bytes[n..];
        }
        Ok(())
    }
    write(&mut writer, head, last).await?;
    write(&mut writer, body, last).await?;
    if let Some((mut file, meter)) = upload {
        let mut buf = vec![0; PIECE];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            write(&mut writer, &buf[..n], last).await?;
            meter.add(n);
        }
    }
    writer
        .flush()
        .await
        .map_err(|_| TransferProblem::LostConnection)
}

async fn receive(
    mut reader: impl AsyncRead + Unpin,
    mut download: Option<(&mut PartialFile, &TransferMeter, &mut bool)>,
    limit: usize,
    last: &Mutex<Instant>,
    access: &MachineAccess,
) -> Result<Vec<u8>> {
    let mut reply = HttpReply::default();
    let mut buf = vec![0; PIECE];
    let mut body = Vec::new();
    while !reply.is_complete() {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|_| TransferProblem::LostConnection)?;
        if n == 0 {
            if !reply.close() {
                return Err(TransferProblem::LostConnection);
            }
            break;
        }
        let data = reply.receive(&buf[..n])?;
        // A trickle of headers, chunk extensions or trailers isn't progress.
        if let Some((file, meter, started)) = &mut download
            && reply.status == Some(200)
        {
            if !reply.has_known_end() {
                return Err(TransferProblem::malformed());
            }
            if !**started && (!data.is_empty() || reply.is_complete()) {
                meter.expect(reply.length);
                if let Some(size) = reply.length {
                    file.reserve(size)?;
                }
                **started = true;
            }
            if !data.is_empty() {
                *last.lock() = Instant::now();
                file.write(&data).await?;
                meter.add(data.len());
            }
        } else {
            if body.len() + data.len() > limit {
                return Err(TransferProblem::malformed());
            }
            body.extend_from_slice(&data);
        }
    }
    match reply.status {
        Some(200) => Ok(body),
        Some(status) => Err(access.refusal(status, &body)),
        None => Err(TransferProblem::LostConnection),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, step: usize) -> Result<(HttpReply, Vec<u8>)> {
        let mut reply = HttpReply::default();
        let mut data = Vec::new();
        for part in text.as_bytes().chunks(step) {
            data.extend(reply.receive(part)?);
        }
        reply.close();
        Ok((reply, data))
    }

    #[test]
    fn framing_survives_fragmentation() -> Result<()> {
        for step in [1, 2, 7, 1000] {
            let (r, body) = read(
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhelloEXTRA",
                step,
            )?;
            assert!(
                r.is_complete() && r.status == Some(200) && r.length == Some(5) && body == b"hello"
            );
            let (r, body) = read(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nA;x=y\r\n, 90123456\r\n0\r\nTrailer: 1\r\n\r\n",
                step,
            )?;
            assert!(r.is_complete() && r.has_known_end() && body == b"hello, 90123456");
            let (r, body) = read("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", step)?;
            assert!(r.is_complete() && body.is_empty());
        }
        Ok(())
    }

    #[test]
    fn partial_or_unknown_end() -> Result<()> {
        for text in [
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nhello",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n",
            "HTTP/1.1 200 OK\r\nContent-",
        ] {
            assert!(!read(text, 3)?.0.is_complete());
        }
        let (r, _) = read("HTTP/1.1 200 OK\r\n\r\nhello", 3)?;
        assert!(r.is_complete() && !r.has_known_end());
        Ok(())
    }

    #[test]
    fn ambiguous_answers_are_refused() {
        for text in [
            "SSH-2.0-OpenSSH\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n-5\r\nhello",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX\r\n",
            &"a".repeat(40_000),
            &format!("HTTP/1.1 200 OK\r\nHeader: {}\r\n\r\n", "a".repeat(40_000)),
        ] {
            for step in [1, 5000, 100_000] {
                assert!(read(text, step).is_err());
            }
        }
    }

    #[test]
    fn framing_without_a_body_has_a_total_limit() {
        for text in [
            "HTTP/1.1 100 Continue\r\n\r\n".repeat(5000),
            format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n{}",
                "Trailer: x\r\n".repeat(10000)
            ),
            "HTTP/1.1 101 Switching Protocols\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
                .into(),
        ] {
            assert!(read(&text, 127).is_err());
        }
    }
}
