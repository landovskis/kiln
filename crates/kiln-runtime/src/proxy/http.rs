//! The bits of HTTP/1.1 that both proxy endpoints and the daemon's webhook receiver (`daemon::receiver`, open to the
//! internet) share: reading a request header within limits, and answering a refusal.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

/// The most a request header may take.
pub(crate) const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;

/// A request header as read: the request line and every header field in order.
pub(crate) struct Head {
    pub method: String,
    /// The request target as sent: `host:port` for a CONNECT, `/path?query` for an origin-form request.
    pub target: String,
    pub headers: Vec<(String, Vec<u8>)>,
    /// Bytes of the header, including the blank line. What follows in the buffer is the start of the body.
    pub len: usize,
}

impl Head {
    /// Every value of the header `name` (compared without case), in order.
    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.headers.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_slice())
    }
}

pub(crate) enum HeadError {
    /// The client went away or stalled; nobody to answer.
    Gone,
    TooLarge,
    Bad,
}

/// Reads one request header into `buf`, all of it before `deadline`. Bytes read past the header stay in `buf`.
pub(crate) fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>, deadline: Instant) -> Result<Head, HeadError> {
    read_head_idle(stream, buf, Duration::MAX, deadline)
}

/// As [`read_head`], with no single read waiting longer than `idle`.
pub(crate) fn read_head_idle(stream: &mut TcpStream, buf: &mut Vec<u8>, idle: Duration, deadline: Instant) -> Result<Head, HeadError> {
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(buf) {
            Ok(httparse::Status::Complete(len)) => {
                if len > MAX_HEAD {
                    return Err(HeadError::TooLarge);
                }
                let (Some(method), Some(target)) = (req.method, req.path) else { return Err(HeadError::Bad) };
                let headers = req.headers.iter().map(|h| (h.name.to_string(), h.value.to_vec())).collect();
                return Ok(Head { method: method.to_string(), target: target.to_string(), headers, len });
            }
            Ok(httparse::Status::Partial) if buf.len() >= MAX_HEAD => return Err(HeadError::TooLarge),
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooLarge),
            Err(_) => return Err(HeadError::Bad),
        }
        let Some(left) = remaining(deadline) else { return Err(HeadError::Gone) };
        if stream.set_read_timeout(Some(idle.min(left))).is_err() {
            return Err(HeadError::Gone);
        }
        match stream.read(&mut chunk) {
            Ok(0) if buf.is_empty() => return Err(HeadError::Gone),
            Ok(0) => return Err(HeadError::Bad),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(HeadError::Gone),
        }
    }
}

/// The time left until `deadline`, or `None` once it has passed.
pub(crate) fn remaining(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

/// Answers a refusal: the reason as one line, then closes.
pub(crate) fn refuse(stream: TcpStream, code: u16, text: &str, reason: &str) {
    refuse_with(stream, code, text, reason, "")
}

/// As [`refuse`], with `extra` (whole `Name: value\r\n` lines) added to the header.
pub(crate) fn refuse_with(stream: TcpStream, code: u16, text: &str, reason: &str, extra: &str) {
    let reason: String = reason.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    answer(stream, code, text, extra, "text/plain; charset=utf-8", format!("{reason}\n").as_bytes())
}

/// Answers with `body` (none for a 204) and closes. Whatever the client still sends is read for a moment so that closing does not reset
/// the connection before the client has read the answer.
pub(crate) fn answer(mut stream: TcpStream, code: u16, text: &str, extra: &str, content_type: &str, body: &[u8]) {
    // A 204 carries neither a body nor its framing.
    let framing = if code == 204 { String::new() } else { format!("Content-Type: {content_type}\r\nContent-Length: {}\r\n", body.len()) };
    let mut response = format!("HTTP/1.1 {code} {text}\r\n{extra}Connection: close\r\n{framing}\r\n").into_bytes();
    response.extend_from_slice(body);
    if stream.write_all(&response).is_err() {
        return;
    }
    let _ = stream.shutdown(Shutdown::Write);
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut sink = [0u8; 4096];
    let mut drained = 0usize;
    while drained < 64 * 1024 {
        let Some(left) = remaining(deadline) else { break };
        if stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

/// A refusal's status code, status text and reason.
pub(crate) type Refusal = (u16, &'static str, &'static str);

/// The request body's length: only `Content-Length` frames a body, and a body-bearing method must have one, and it may be at most `max` bytes.
pub(crate) fn body_length(head: &Head, max: u64, too_large: &'static str) -> Result<u64, Refusal> {
    if head.values("transfer-encoding").next().is_some() {
        return Err((411, "Length Required", "a request body must be sent with Content-Length, not chunked"));
    }
    let mut length = None;
    for value in head.values("content-length") {
        let parsed = std::str::from_utf8(value)
            .ok()
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or((400, "Bad Request", "the Content-Length is malformed"))?;
        if length.is_some_and(|l| l != parsed) {
            return Err((400, "Bad Request", "the Content-Length is given twice, differently"));
        }
        length = Some(parsed);
    }
    match length {
        Some(l) if l > max => Err((413, "Content Too Large", too_large)),
        Some(l) => Ok(l),
        None if matches!(head.method.as_str(), "POST" | "PUT" | "PATCH") => Err((411, "Length Required", "a request body needs a Content-Length")),
        None => Ok(0),
    }
}

pub(crate) enum BodyError {
    /// The client went away or the socket failed; nobody to answer.
    Gone,
    /// The body was not all there by the deadline.
    Late,
}

/// The whole body of `length` bytes (which the caller has bounded): what came behind the header, then the rest from
/// the socket, all of it before `deadline`.
pub(crate) fn read_body(stream: &mut TcpStream, early: &[u8], length: u64, deadline: Instant) -> Result<Vec<u8>, BodyError> {
    let length = usize::try_from(length).map_err(|_| BodyError::Gone)?;
    let mut body = early[..early.len().min(length)].to_vec();
    let mut chunk = [0u8; 8192];
    while body.len() < length {
        let left = remaining(deadline).ok_or(BodyError::Late)?;
        stream.set_read_timeout(Some(left)).map_err(|_| BodyError::Gone)?;
        let want = chunk.len().min(length - body.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => return Err(BodyError::Gone),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Err(BodyError::Late),
            Err(_) => return Err(BodyError::Gone),
        }
    }
    Ok(body)
}
