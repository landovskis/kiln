//! The bits of HTTP/1.1 both proxy endpoints share: reading a request header within limits, and answering a refusal.

use std::io::{Read, Write};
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
        if stream.set_read_timeout(Some(left)).is_err() {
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

/// As [`refuse`], with `extra` (whole `Name: value\r\n` lines) added to the header. Whatever the client still sends is
/// read for a moment so that closing does not reset the connection before the client has read the answer.
pub(crate) fn refuse_with(mut stream: TcpStream, code: u16, text: &str, reason: &str, extra: &str) {
    let reason: String = reason.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let body = format!("{reason}\n");
    let response = format!(
        "HTTP/1.1 {code} {text}\r\n{extra}Connection: close\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(response.as_bytes()).is_err() {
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
