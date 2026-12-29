//! Reads one webhook request off the public port. Anyone can send one, unsigned, so nothing here is sized by what it
//! claims: the headers and the body are bounded, and every read has a deadline.
//!
//! The workbench's server (`kiln-workbench`, `server/serve.rs`) reads chunked bodies much the same way: a fix to the
//! framing here probably belongs there too.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::proxy::http::{Head, HeadError, body_length, read_head_idle, remaining};

/// The longest body taken.
pub(crate) const BODY_LIMIT: usize = 1024 * 1024;

/// The longest line of a chunked body's framing.
const CHUNK_LINE: u64 = 128;

/// Why a request is not taken: the status to answer, or `None` to close without a word.
pub(crate) type Refused = Option<u16>;

/// Reads the headers, asks `route` whether the request is wanted, and only then reads its body. Every read waits at
/// most `idle`, and none goes past `deadline`. Bytes after the request are never looked at.
pub(crate) fn read<T>(
    stream: &mut TcpStream,
    idle: Duration,
    deadline: Instant,
    route: impl FnOnce(&Head) -> Result<T, u16>,
) -> Result<(T, Head, Vec<u8>), Refused> {
    let mut buf = Vec::new();
    let head = read_head_idle(stream, &mut buf, idle, deadline).map_err(|e| match e {
        HeadError::Gone | HeadError::TooLarge => None,
        HeadError::Bad => Some(400),
    })?;
    // A line ended by LF alone is not HTTP, though the parser takes it: another reader might split it differently.
    if bare_lf(&buf[..head.len]) {
        return Err(None);
    }
    let wanted = route(&head)?;
    let chunked = chunked(&head)?;
    let length = if chunked { 0 } else { body_length(&head, BODY_LIMIT as u64, "").map_err(|(status, ..)| status)? };
    if head.values("expect").any(|v| v.eq_ignore_ascii_case(b"100-continue")) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").map_err(|_| None)?;
    }
    let mut reader = BufReader::new(buf[head.len..].chain(Timed { stream, idle, deadline }));
    let mut body = Vec::new();
    if chunked {
        read_chunks(&mut reader, &mut body)?;
    } else {
        read_exactly(&mut reader, length, &mut body)?;
    }
    Ok((wanted, head, body))
}

fn bare_lf(head: &[u8]) -> bool {
    head.iter().enumerate().any(|(i, b)| *b == b'\n' && (i == 0 || head[i - 1] != b'\r'))
}

/// Whether the body is chunked. Any other coding, a second one, or a `Content-Length` beside it is refused.
fn chunked(head: &Head) -> Result<bool, Refused> {
    let mut codings = head.values("transfer-encoding");
    let Some(coding) = codings.next() else {
        return Ok(false);
    };
    if !coding.eq_ignore_ascii_case(b"chunked") || codings.next().is_some() || head.values("content-length").next().is_some() {
        return Err(Some(400));
    }
    Ok(true)
}

/// A read that failed: a client that stalled gets no answer.
fn failed(e: io::Error) -> Refused {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => None,
        _ => Some(400),
    }
}

/// Appends the next `n` bytes to `body`; the caller has bounded `n`.
fn read_exactly(reader: &mut impl BufRead, n: u64, body: &mut Vec<u8>) -> Result<(), Refused> {
    let read = reader.take(n).read_to_end(body).map_err(failed)?;
    if read as u64 == n { Ok(()) } else { Err(Some(400)) }
}

fn read_chunks(reader: &mut impl BufRead, body: &mut Vec<u8>) -> Result<(), Refused> {
    loop {
        let line = read_line(reader)?;
        let size = line.split(';').next().unwrap_or_default().trim_end();
        // `from_str_radix` alone would take a sign.
        if !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Some(400));
        }
        let size = u64::from_str_radix(size, 16).map_err(|_| Some(400))?;
        if size == 0 {
            // Trailers, if any, say nothing we use.
            return Ok(());
        }
        if size > (BODY_LIMIT - body.len()) as u64 {
            return Err(Some(413));
        }
        read_exactly(reader, size, body)?;
        if !read_line(reader)?.is_empty() {
            return Err(Some(400));
        }
    }
}

/// One CRLF-ended line of a chunked body, without its ending.
fn read_line(reader: &mut impl BufRead) -> Result<String, Refused> {
    let mut line = String::new();
    reader.take(CHUNK_LINE).read_line(&mut line).map_err(failed)?;
    line.strip_suffix("\r\n").map(str::to_string).ok_or(Some(400))
}

/// A socket read that waits at most `idle` and never past `deadline`, however slowly the bytes come.
struct Timed<'a> {
    stream: &'a TcpStream,
    idle: Duration,
    deadline: Instant,
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = remaining(self.deadline).ok_or(io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(self.idle.min(left)))?;
        self.stream.read(buf)
    }
}
