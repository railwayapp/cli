//! Client for tcp-proxy's `/ws/files` bridge: `stat`, ranged `read`, and
//! `write`, `rm`, `rename` and `mkdir` of a sandbox's files. A port of the
//! TypeScript SDK's `core/files-ws-client.ts` and `sandbox/files.ts`.
//!
//! Wire protocol:
//! - auth: a `files:*`-scoped JWT as the last `Sec-WebSocket-Protocol` value,
//!   beside `railway-shell`;
//! - requests and replies are JSON text frames `{ type, id, data }`; a reply of
//!   `type: "error"` carries `data.message`;
//! - file content comes in binary frames with a 12-byte big-endian header
//!   (request id u16, frame type u16, sequence u32, payload length u32), then
//!   the payload; frame type [`FRAME_READ_END`] ends a read;
//! - a write is `write_start { path, mode, size }`, answered `write_ready`,
//!   then content frames ([`FRAME_WRITE_CHUNK`], the last one
//!   [`FRAME_WRITE_END`]), answered `ok`. Writes need a
//!   `files:read files:write` token.
//!
//! The bridge serves one request at a time per connection, so a
//! [`FilesConnection`] runs its operations one after another.

use std::time::Duration;

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use reqwest_websocket::{Message, WebSocket};
use serde::Deserialize;
use serde_json::{Value, json};

use super::sandbox_exec::connect_to;

const BINARY_HEADER_BYTES: usize = 12;
/// The last content frame of a read.
pub const FRAME_READ_END: u16 = 0x02;
/// A content frame of a write.
pub const FRAME_WRITE_CHUNK: u16 = 0x03;
/// The last content frame of a write.
pub const FRAME_WRITE_END: u16 = 0x04;
/// Content frame size the bridge expects (its read limit is 256 KB).
const WRITE_CHUNK_BYTES: usize = 64 * 1024;

/// Abandon an operation when the server is silent this long while a reply is
/// due (the bridge's own per-chunk idle timeout).
const INACTIVITY: Duration = Duration::from_secs(30);

/// Bytes asked for per read request. The server ends a session whose
/// keepalives stall behind one long read, so a file is read in segments.
const READ_SEGMENT_BYTES: u64 = 2 * 1024 * 1024;

/// A directory entry or `stat` result.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub is_dir: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum FilesError {
    /// The path does not exist.
    #[error("{0}")]
    NotFound(String),
    /// The server refused the operation.
    #[error("{0}")]
    Remote(String),
    /// The socket failed or went silent.
    #[error(transparent)]
    Transport(#[from] anyhow::Error),
}

/// The server reports a missing path with an `os.ErrNotExist`-style message.
fn is_not_found(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("file does not exist")
        || lower.contains("no such file")
        || lower.contains("not found")
}

fn remote_error(data: &Value) -> FilesError {
    let message = data
        .get("message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or("unknown error")
        .to_string();
    if is_not_found(&message) {
        FilesError::NotFound(message)
    } else {
        FilesError::Remote(message)
    }
}

/// Split a content frame into `(request id, frame type, payload)`.
pub fn decode_content_frame(frame: &[u8]) -> Option<(u16, u16, &[u8])> {
    if frame.len() < BINARY_HEADER_BYTES {
        return None;
    }
    let id = u16::from_be_bytes([frame[0], frame[1]]);
    let kind = u16::from_be_bytes([frame[2], frame[3]]);
    let len = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]) as usize;
    let available = frame.len() - BINARY_HEADER_BYTES;
    Some((
        id,
        kind,
        &frame[BINARY_HEADER_BYTES..BINARY_HEADER_BYTES + len.min(available)],
    ))
}

/// Build a content frame.
pub fn encode_content_frame(id: u16, kind: u16, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(BINARY_HEADER_BYTES + payload.len());
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&kind.to_be_bytes());
    frame.extend_from_slice(&seq.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// One open `/ws/files` session.
pub struct FilesConnection {
    ws: WebSocket,
    next_id: u16,
}

impl FilesConnection {
    pub async fn connect(endpoint: &str, jwt: &str) -> Result<Self> {
        Ok(Self {
            ws: connect_to(endpoint, jwt).await?,
            next_id: 1,
        })
    }

    fn take_id(&mut self) -> u16 {
        // Binary frames echo the id as a u16; operations are sequential, so a
        // wrapped id is never in flight beside its predecessor.
        let id = self.next_id;
        self.next_id = if id == u16::MAX { 1 } else { id + 1 };
        id
    }

    async fn send(&mut self, kind: &str, id: u16, data: Value) -> Result<(), FilesError> {
        let frame = json!({ "type": kind, "id": id.to_string(), "data": data });
        self.ws
            .send(Message::Text(frame.to_string()))
            .await
            .context("files request failed")?;
        Ok(())
    }

    async fn next_message(&mut self) -> Result<Message, FilesError> {
        match tokio::time::timeout(INACTIVITY, self.ws.next()).await {
            Err(_) => Err(anyhow::anyhow!(
                "files operation timed out after {} s of inactivity",
                INACTIVITY.as_secs()
            )
            .into()),
            Ok(None) => Err(anyhow::anyhow!("files connection closed").into()),
            Ok(Some(Err(e))) => Err(anyhow::Error::from(e)
                .context("files connection failed")
                .into()),
            Ok(Some(Ok(Message::Close { code, reason }))) => Err(anyhow::anyhow!(
                "files connection closed (code {code:?}{})",
                if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {reason}")
                }
            )
            .into()),
            Ok(Some(Ok(message))) => Ok(message),
        }
    }

    /// A JSON request answered by one JSON reply.
    async fn call(&mut self, kind: &str, data: Value) -> Result<Value, FilesError> {
        let id = self.take_id();
        self.send(kind, id, data).await?;
        let want = id.to_string();
        loop {
            let Message::Text(text) = self.next_message().await? else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if frame.get("id").and_then(Value::as_str) != Some(want.as_str()) {
                continue;
            }
            let data = frame.get("data").cloned().unwrap_or(Value::Null);
            if frame.get("type").and_then(Value::as_str) == Some("error") {
                return Err(remote_error(&data));
            }
            return Ok(data);
        }
    }

    /// Stat a path (symlinks followed).
    pub async fn stat(&mut self, path: &str) -> Result<FileEntry, FilesError> {
        let data = self.call("stat", json!({ "path": path })).await?;
        serde_json::from_value(data)
            .context("unreadable stat reply")
            .map_err(FilesError::from)
    }

    /// Bytes `[offset, offset + length)` of a file; fewer at its end.
    pub async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FilesError> {
        let id = self.take_id();
        self.send(
            "read",
            id,
            json!({ "path": path, "offset": offset, "length": length }),
        )
        .await?;
        let want = id.to_string();
        let mut bytes = Vec::new();
        loop {
            match self.next_message().await? {
                Message::Binary(frame) => {
                    let Some((frame_id, kind, payload)) = decode_content_frame(&frame) else {
                        continue;
                    };
                    if frame_id != id {
                        continue;
                    }
                    bytes.extend_from_slice(payload);
                    if kind == FRAME_READ_END {
                        return Ok(bytes);
                    }
                }
                Message::Text(text) => {
                    // A read is answered only with content or an error.
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if frame.get("id").and_then(Value::as_str) == Some(want.as_str())
                        && frame.get("type").and_then(Value::as_str) == Some("error")
                    {
                        return Err(remote_error(frame.get("data").unwrap_or(&Value::Null)));
                    }
                }
                _ => {}
            }
        }
    }

    /// A whole file of known `size`, read in bounded segments.
    pub async fn read_all(&mut self, path: &str, size: u64) -> Result<Vec<u8>, FilesError> {
        let mut bytes = Vec::with_capacity(size as usize);
        loop {
            let got = self
                .read_range(path, bytes.len() as u64, READ_SEGMENT_BYTES)
                .await?;
            let short = (got.len() as u64) < READ_SEGMENT_BYTES;
            bytes.extend_from_slice(&got);
            if short {
                return Ok(bytes);
            }
        }
    }

    /// A request whose reply is a plain acknowledgement.
    async fn act(&mut self, kind: &str, data: Value) -> Result<(), FilesError> {
        self.call(kind, data).await.map(|_| ())
    }

    /// Create a directory and its missing parents.
    pub async fn mkdir(&mut self, path: &str) -> Result<(), FilesError> {
        self.act("mkdir", json!({ "path": path })).await
    }

    /// Remove a file (or an empty directory).
    pub async fn remove(&mut self, path: &str) -> Result<(), FilesError> {
        self.act("rm", json!({ "path": path })).await
    }

    /// Rename (move) a file.
    pub async fn rename(&mut self, from: &str, to: &str) -> Result<(), FilesError> {
        self.act("rename", json!({ "old": from, "new": to })).await
    }

    /// Write a whole file, creating or truncating it. A missing parent
    /// directory is created and the write tried once more, as the SDK does
    /// (a refused `write_start` has sent no content).
    pub async fn write(&mut self, path: &str, content: &[u8]) -> Result<(), FilesError> {
        match self.write_once(path, content).await {
            Err(WriteFailure::AtStart(FilesError::NotFound(_))) if parent_dir(path).is_some() => {
                self.mkdir(parent_dir(path).unwrap_or("/")).await?;
                self.write_once(path, content)
                    .await
                    .map_err(WriteFailure::into_error)
            }
            other => other.map_err(WriteFailure::into_error),
        }
    }

    async fn write_once(&mut self, path: &str, content: &[u8]) -> Result<(), WriteFailure> {
        let id = self.take_id();
        let want = id.to_string();
        self.send(
            "write_start",
            id,
            json!({ "path": path, "mode": 0, "size": content.len() }),
        )
        .await
        .map_err(WriteFailure::AtStart)?;
        // `write_ready`, or a refusal before any content went.
        loop {
            match self.reply_to(&want).await.map_err(WriteFailure::AtStart)? {
                (kind, _) if kind == "write_ready" => break,
                (kind, data) if kind == "error" => {
                    return Err(WriteFailure::AtStart(remote_error(&data)));
                }
                (kind, _) if kind == "ok" => {
                    return Err(WriteFailure::Streaming(FilesError::Remote(
                        "protocol error: ok before write_ready".into(),
                    )));
                }
                _ => {}
            }
        }
        let mut chunks: Vec<&[u8]> = content.chunks(WRITE_CHUNK_BYTES).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let last = chunks.len() - 1;
        for (seq, chunk) in chunks.into_iter().enumerate() {
            let kind = if seq == last {
                FRAME_WRITE_END
            } else {
                FRAME_WRITE_CHUNK
            };
            self.ws
                .send(Message::Binary(
                    encode_content_frame(id, kind, seq as u32, chunk).into(),
                ))
                .await
                .map_err(|e| {
                    WriteFailure::Streaming(
                        anyhow::Error::from(e).context("files write failed").into(),
                    )
                })?;
        }
        loop {
            match self
                .reply_to(&want)
                .await
                .map_err(WriteFailure::Streaming)?
            {
                (kind, _) if kind == "ok" => return Ok(()),
                (kind, data) if kind == "error" => {
                    return Err(WriteFailure::Streaming(remote_error(&data)));
                }
                _ => {}
            }
        }
    }

    /// The next JSON reply addressed to `id`: `(type, data)`.
    async fn reply_to(&mut self, id: &str) -> Result<(String, Value), FilesError> {
        loop {
            let Message::Text(text) = self.next_message().await? else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if frame.get("id").and_then(Value::as_str) != Some(id) {
                continue;
            }
            let kind = frame
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Ok((kind, frame.get("data").cloned().unwrap_or(Value::Null)));
        }
    }

    pub async fn close(self) {
        let _ = self
            .ws
            .close(reqwest_websocket::CloseCode::Normal, None)
            .await;
    }
}

/// Where a write failed: before any content went (safe to retry), or after.
enum WriteFailure {
    AtStart(FilesError),
    Streaming(FilesError),
}

impl WriteFailure {
    fn into_error(self) -> FilesError {
        match self {
            Self::AtStart(e) | Self::Streaming(e) => e,
        }
    }
}

/// POSIX dirname, or `None` for a root-level or relative path.
fn parent_dir(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(at) if at > 0 => Some(&trimmed[..at]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_frames_round_trip() {
        let frame = encode_content_frame(7, FRAME_READ_END, 3, b"hello");
        assert_eq!(frame.len(), 12 + 5);
        assert_eq!(
            decode_content_frame(&frame),
            Some((7, FRAME_READ_END, b"hello".as_slice()))
        );
        // A header naming more than arrived is cut to what is there.
        let mut short = encode_content_frame(1, 1, 0, b"abc");
        short.truncate(13);
        assert_eq!(decode_content_frame(&short), Some((1, 1, b"a".as_slice())));
        assert_eq!(decode_content_frame(&[0; 11]), None);
    }

    #[test]
    fn parents_are_found() {
        assert_eq!(parent_dir("/work/app/src/a.ts"), Some("/work/app/src"));
        assert_eq!(parent_dir("/a.ts"), None);
        assert_eq!(parent_dir("a.ts"), None);
    }

    #[test]
    fn missing_paths_are_recognised() {
        assert!(matches!(
            remote_error(&json!({ "message": "open /x: no such file or directory" })),
            FilesError::NotFound(_)
        ));
        assert!(matches!(
            remote_error(&json!({ "message": "permission denied" })),
            FilesError::Remote(_)
        ));
        assert!(matches!(remote_error(&json!({})), FilesError::Remote(m) if m == "unknown error"));
    }
}
