//! A client of the engine's Unix socket: one HTTP/1.1 request, sent and read whole; and the `GET /v1` probe.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use serde_json::Value;

/// Node's own check of a request path (`INVALID_PATH_REGEX` in `_http_client.js`).
fn path_ok(path: &str) -> bool {
    path.chars().all(|c| ('\u{21}'..='\u{ff}').contains(&c))
}

/// Node's own check of a header value (`checkInvalidHeaderChar`).
fn header_ok(value: &str) -> bool {
    value.chars().all(|c| {
        c == '\t' || ('\u{20}'..='\u{7e}').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c)
    })
}

/// The largest answer read from the engine: far above any reply it gives (a `/run`'s output is cut at 512 KiB), so
/// only something wrong reaches it, and the reader's memory stays bounded.
#[cfg(not(test))]
pub const MOST_ANSWER: usize = 64 << 20;
#[cfg(test)]
pub const MOST_ANSWER: usize = 1 << 20;

/// Why a request to the engine's socket got no answer, said in Node's words (a relay line carries them).
#[derive(Debug, thiserror::Error)]
pub enum PostError {
    #[error("Request path contains unescaped characters")]
    BadPath,
    #[error("Invalid character in header content [\"{0}\"]")]
    BadHeader(&'static str),
    /// Nothing listens (`connect ENOENT <path>`, `connect ECONNREFUSED <path>`): the request never left.
    #[error("connect {code} {socket}")]
    Connect { code: String, socket: String },
    /// The request could not be written whole.
    #[error("{0}")]
    Write(std::io::Error),
    /// Written, then the connection ended before an answer came.
    #[error("socket hang up")]
    HangUp,
    #[error("Parse Error: Expected HTTP/")]
    NotHttp,
    #[error("Parse Error: Invalid status code")]
    BadStatus,
    /// The answer went past [`MOST_ANSWER`]: it was carried out, but is not passed on.
    #[error("the engine's answer is larger than {} MiB", MOST_ANSWER >> 20)]
    TooLarge,
}

impl PostError {
    fn connect(error: &std::io::Error, socket: &str) -> Self {
        let code = match error.raw_os_error() {
            Some(code) => format!("{:?}", nix::errno::Errno::from_raw(code)),
            None => error.to_string(),
        };
        PostError::Connect {
            code,
            socket: socket.to_string(),
        }
    }
}

/// One request on the engine's socket, HTTP/1.1: `method` on `path_and_query`, with `Idempotency-Key` when given (a
/// write asked again under the same key is answered from its first asking) and a JSON `body` when there is one.
/// Returns the status and the body as UTF-8 (invalid bytes replaced), or Node's words for why there is none. No time
/// limit: a run may take an hour.
pub async fn request_unix(
    socket: &str,
    method: &str,
    path_and_query: &str,
    idempotency_key: Option<&str>,
    body: Option<&str>,
) -> std::result::Result<(u16, String), PostError> {
    exchange(
        socket,
        method,
        path_and_query,
        idempotency_key.map(|key| ("idempotency-key", key)),
        body,
    )
    .await
}

/// Connects to the engine's socket, and keeps the connection only when the process serving it is this user's (or
/// root's, as a sandbox's engine is): a socket another user bound, where this user's engine was looked for, is not
/// sent requests that carry edits, plans with variable values or messages, and its answers are not believed. Refused
/// as Node says a connection it may not make: `connect EPERM <path>`.
pub async fn connect(socket: &str) -> std::result::Result<UnixStream, PostError> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|e| PostError::connect(&e, socket))?;
    let ours = nix::unistd::getuid().as_raw();
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == ours || peer.uid() == 0 => Ok(stream),
        _ => Err(PostError::Connect {
            code: "EPERM".into(),
            socket: socket.to_string(),
        }),
    }
}

/// The request itself: its line, `Host`, the one header given, the body's two headers when there is a body.
async fn exchange(
    socket: &str,
    method: &str,
    path: &str,
    header: Option<(&'static str, &str)>,
    body: Option<&str>,
) -> std::result::Result<(u16, String), PostError> {
    if !path_ok(path) {
        return Err(PostError::BadPath);
    }
    if !method.bytes().all(|b| b.is_ascii_uppercase()) || method.is_empty() {
        return Err(PostError::BadPath);
    }
    if let Some((name, _)) = header.filter(|(_, value)| !header_ok(value)) {
        return Err(PostError::BadHeader(name));
    }
    let mut stream = connect(socket).await?;
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if let Some(body) = body {
        head.push_str(&format!(
            "content-type: application/json\r\ncontent-length: {}\r\n",
            body.len()
        ));
    }
    if let Some((name, value)) = header {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Host: localhost\r\nConnection: close\r\n\r\n");
    let mut request = head.into_bytes();
    if let Some(body) = body {
        request.extend_from_slice(body.as_bytes());
    }
    stream.write_all(&request).await.map_err(PostError::Write)?;
    let mut raw = Vec::new();
    (&mut stream)
        .take(MOST_ANSWER as u64 + 1)
        .read_to_end(&mut raw)
        .await
        .map_err(|_| PostError::HangUp)?;
    if raw.len() > MOST_ANSWER {
        return Err(PostError::TooLarge);
    }
    parse_response(&raw)
}

/// An HTTP/1.1 response read to its end: status and body (content-length, chunked, or to EOF).
fn parse_response(raw: &[u8]) -> std::result::Result<(u16, String), PostError> {
    if raw.is_empty() {
        return Err(PostError::HangUp);
    }
    let (head, rest) = split_once(raw, b"\r\n\r\n").ok_or(PostError::NotHttp)?;
    let head = String::from_utf8_lossy(head);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    if !status_line.starts_with("HTTP/") {
        return Err(PostError::NotHttp);
    }
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or(PostError::BadStatus)?;
    let mut chunked = false;
    let mut length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        } else if name == "content-length" {
            length = value.parse().ok();
        }
    }
    let body: Vec<u8> = if chunked {
        dechunk(rest)
    } else if let Some(n) = length {
        rest.get(..n).unwrap_or(rest).to_vec()
    } else {
        rest.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// `hay` before the first `needle` and after it, or `None` when it has none.
fn split_once<'a>(hay: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = hay.windows(needle.len()).position(|w| w == needle)?;
    let (before, from) = hay.split_at_checked(at)?;
    Some((before, from.strip_prefix(needle)?))
}

fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some((size_line, after)) = split_once(rest, b"\r\n") {
        let size_text = String::from_utf8_lossy(size_line);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let (chunk, after) = after.split_at_checked(size).unwrap_or((after, &[]));
        body.extend_from_slice(chunk);
        rest = after.strip_prefix(b"\r\n").unwrap_or(after);
    }
    body
}

/// What answers `GET /v1` on a socket: the daemon's own
/// words, `Other` for something that answers but not as a daemon, `Nothing` when nothing
/// answers within `timeout`. A record is believed only on `Identity` naming its pid.
#[derive(Debug, Clone, PartialEq)]
pub enum Answers {
    Identity(Value),
    Other,
    Nothing,
}

pub async fn daemon_answers(socket: &str, timeout: Duration) -> Answers {
    match tokio::time::timeout(timeout, request_unix(socket, "GET", "/v1", None, None)).await {
        Ok(Ok((status, text))) => match serde_json::from_str::<Value>(&text) {
            Ok(said)
                if status == 200
                    && said.get("pid").is_some_and(Value::is_number)
                    && said.get("stamp").is_some_and(Value::is_string) =>
            {
                Answers::Identity(said)
            }
            _ => Answers::Other,
        },
        _ => Answers::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An answer is not read to its end whatever its size.
    #[tokio::test]
    async fn an_answer_over_the_cap_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("big.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = [0u8; 1024];
            let _ = stream.read(&mut head).await;
            let body = vec![b'x'; MOST_ANSWER + 1];
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        });
        let answer = request_unix(&socket.to_string_lossy(), "GET", "/v1", None, None).await;
        assert!(matches!(answer, Err(PostError::TooLarge)), "{answer:?}");
    }
}
