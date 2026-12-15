//! Streaming sandbox exec over the tcp-proxy `/ws/exec` WebSocket bridge.
//!
//! Replaces the old blocking `sandboxExec` GraphQL mutation, which buffered
//! all output and died at the HTTP proxy's ~1 minute limit. The bridge
//! streams stdout/stderr live (tagged binary frames), accepts stdin, delivers
//! real signals, and — when the sandbox VM supports it — assigns a *durable
//! session* that survives disconnects and can be reattached to by name.
//!
//! Wire protocol (source of truth: mono `tcp-proxy/handlers/ssh_listener/ws_bridge_exec.go`):
//! - auth: a `shell`-scoped JWT travels as the last `Sec-WebSocket-Protocol`
//!   value alongside `railway-shell`
//! - client → server text frames: `init_exec` (first), `stdin_close`, `signal`
//! - server → client text frames: `durable_session`, `exit`
//! - binary frames carry a stream tag in the first byte; the rest is raw bytes

use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use reqwest_websocket::{CloseCode, Message, RequestBuilderExt, WebSocket};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::Configs;

/// Subprotocol the tcp-proxy bridge expects alongside the JWT.
const SHELL_SUBPROTOCOL: &str = "railway-shell";

/// Binary frame stream tags (first byte).
pub const STREAM_STDOUT: u8 = 0x01;
pub const STREAM_STDIN: u8 = 0x02;
pub const STREAM_STDERR: u8 = 0x03;

/// Exit code for a client-side `--timeout` expiry, per GNU timeout convention.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

/// The bridge requires a non-empty command even on reattach; the VM ignores it
/// when the durable session name resolves to a live session.
const REATTACH_PLACEHOLDER_COMMAND: &str = ":";

/// Options for a single exec run.
pub struct ExecOptions {
    /// Command to run; may be `None` only when reattaching to a session.
    pub command: Option<String>,
    /// Reattach to this durable session instead of starting fresh.
    pub session: Option<String>,
    /// On reattach, resume from the server's last-read cursor instead of
    /// replaying the full retained log.
    pub resume_from_last_read: bool,
    /// Client-side deadline; on expiry the command is TERMed.
    pub timeout: Option<Duration>,
    /// Return as soon as the server assigns a durable session, leaving the
    /// command running.
    pub detach: bool,
    /// When stdin is a TTY we never read it — EOF is sent immediately so
    /// commands that read stdin can finish. Piped stdin is forwarded.
    pub stdin_is_tty: bool,
}

/// How an exec run ended. `session_name` is the durable session (server-assigned
/// or the reattach target) when one is known — the reattach handle.
pub enum ExecOutcome {
    /// The command exited with this code. `fresh_session_suspected` flags the
    /// expired-reattach footgun: a `--session` run that instantly exits 0 with
    /// no output almost certainly hit an expired id (the bridge silently
    /// starts a fresh no-op session for unknown ids).
    Exited {
        code: i32,
        fresh_session_suspected: bool,
    },
    /// The client-side `--timeout` expired; the command was sent TERM.
    TimedOut { session_name: Option<String> },
    /// `--detach`: the durable session was assigned and the socket released
    /// with the command still running.
    Detached { session_name: String },
    /// The socket closed (or the user force-quit) before an exit frame.
    Disconnected { session_name: Option<String> },
}

/// Derive the `/ws/exec` endpoint for the current environment, honoring the
/// `RAILWAY_TCP_PROXY_WS_ENDPOINT` override (full endpoint URL, SDK parity).
pub fn ws_exec_endpoint() -> String {
    let override_endpoint = std::env::var("RAILWAY_TCP_PROXY_WS_ENDPOINT").ok();
    ws_exec_endpoint_from(Configs::get_ssh_relay().0, override_endpoint.as_deref())
}

fn ws_exec_endpoint_from(relay_host: &str, override_endpoint: Option<&str>) -> String {
    if let Some(endpoint) = override_endpoint {
        let trimmed = endpoint.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches('/').to_string();
        }
    }
    // The WS bridge listens on 2226 in every environment (unlike the SSH
    // relay port, which varies), so only the host comes from the relay config.
    format!("wss://{relay_host}:2226/ws/exec")
}

/// Open the bridge WebSocket. A fresh client is used on purpose: the
/// authorized GraphQL client carries a global request timeout that would kill
/// a long-lived upgraded connection, and auth here travels in the subprotocol,
/// not headers (same pattern as `subscription.rs`).
pub async fn connect(jwt: &str) -> Result<WebSocket> {
    connect_to(&ws_exec_endpoint(), jwt).await
}

/// Open a tcp-proxy bridge WebSocket (`/ws/exec` or `/ws/files`) at
/// `endpoint`, carrying `jwt` as the last subprotocol.
pub async fn connect_to(endpoint: &str, jwt: &str) -> Result<WebSocket> {
    let response = reqwest::Client::default()
        .get(endpoint)
        .timeout(Duration::from_secs(15))
        .upgrade()
        .protocols([SHELL_SUBPROTOCOL.to_string(), jwt.to_string()])
        .send()
        .await
        .with_context(|| format!("Failed to connect to {endpoint}"))?;
    response.error_for_status_ref()?;
    Ok(response.into_websocket().await?)
}

/// The `/ws/files` endpoint beside an `/ws/exec` one: the same host and port,
/// the last path segment swapped (the SDK's `deriveFilesWsEndpoint`).
pub fn files_endpoint_from(exec_endpoint: &str) -> String {
    match exec_endpoint.strip_suffix("/ws/exec") {
        Some(base) => format!("{base}/ws/files"),
        None => match url::Url::parse(exec_endpoint) {
            Ok(mut url) => {
                url.set_path("/ws/files");
                url.set_query(None);
                url.to_string()
            }
            Err(_) => format!("{}/ws/files", exec_endpoint.trim_end_matches('/')),
        },
    }
}

/// The last `cap` bytes written to it, and how many were dropped before them.
#[derive(Debug, Default)]
pub struct Tail {
    cap: usize,
    bytes: std::collections::VecDeque<u8>,
    dropped: u64,
}

impl Tail {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.bytes.extend(data);
        let over = self.bytes.len().saturating_sub(self.cap);
        if over > 0 {
            self.bytes.drain(..over);
            self.dropped += over as u64;
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The kept bytes as text. When the start was cut, the text starts at the
    /// next whole character, so a split UTF-8 sequence never shows.
    pub fn text(&self) -> String {
        let bytes: Vec<u8> = self.bytes.iter().copied().collect();
        let start = if self.dropped > 0 {
            bytes
                .iter()
                .position(|b| (*b as i8) >= -0x40)
                .unwrap_or(bytes.len())
        } else {
            0
        };
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

/// One command run for a caller that is not a terminal: nothing is printed,
/// output is kept, and the call returns at a deadline with the command still
/// running in its durable session.
pub struct CaptureOptions {
    /// The command; `None` reattaches to `session`.
    pub command: Option<String>,
    /// The durable session to run under (fresh) or reattach to.
    pub session: Option<String>,
    /// On reattach, start from the server's last-read cursor.
    pub resume_from_last_read: bool,
    /// Return after this long with the command still running.
    pub wait: Duration,
    /// When the wait runs out, KILL the command's process group (the bridge
    /// signals the group of the process it started) instead of leaving it
    /// running. For short commands that must never outlive their call.
    ///
    /// The bridge drops a signal that comes before it has registered the
    /// command, so a signal is only ever sent here, well after the start.
    /// Stopping a long command is not done with signals at all: see the
    /// exec tool's stop.
    pub kill_at_wait: bool,
    /// A fresh command in a durable session: the wait does not end before the
    /// server confirms the session (or the command ends), at most
    /// [`START_WAIT`]. Letting go of the socket before that loses the command.
    pub hold_until_durable: bool,
    /// Bytes of merged output to keep (the end is kept).
    pub keep_bytes: usize,
}

/// How long to wait for the exit after a KILL at the wait's end.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long a held wait waits for the server to confirm a durable session.
const START_WAIT: Duration = Duration::from_secs(15);
/// When the wait ends, output already on its way is still taken (the
/// session counts what it sent as read): until it is quiet this long...
const DRAIN_QUIET: Duration = Duration::from_millis(250);
/// ...and at most this long.
const DRAIN_MAX: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The command exited with this code on its own.
    Exited(i32),
    /// The wait ended first; the command keeps running in its session (or,
    /// with `kill_at_wait`, was killed).
    Running,
    /// The socket closed (or failed) before an exit. With a durable session
    /// the command runs on.
    Closed,
}

pub struct Captured {
    pub end: CaptureEnd,
    /// The durable session: the server's name when it sent one, else the one
    /// asked for.
    pub session_name: Option<String>,
    /// The server confirmed a durable session for this run.
    pub durable: bool,
    /// stdout and stderr, merged in arrival order.
    pub output: Tail,
    /// stdout alone, for callers that parse it.
    pub stdout: Tail,
    /// stderr alone.
    pub stderr: Tail,
}

/// Run (or reattach to) one command without a terminal, until it exits or
/// the wait runs out.
pub async fn capture(ws: WebSocket, opts: CaptureOptions) -> Result<Captured> {
    let (mut tx, mut rx) = ws.split();
    let init = init_exec_payload(&ExecOptions {
        command: opts.command.clone(),
        session: opts.session.clone(),
        resume_from_last_read: opts.resume_from_last_read,
        timeout: None,
        detach: false,
        stdin_is_tty: true,
    });
    tx.send(Message::Text(init.to_string()))
        .await
        .context("Failed to start command")?;
    tx.send(Message::Text(stdin_close_payload())).await?;

    let mut captured = Captured {
        end: CaptureEnd::Closed,
        session_name: opts.session.clone(),
        durable: false,
        output: Tail::new(opts.keep_bytes),
        stdout: Tail::new(opts.keep_bytes),
        stderr: Tail::new(opts.keep_bytes.min(64 * 1024)),
    };

    let began = tokio::time::Instant::now();
    let wait_ends = began + opts.wait;
    let mut deadline = wait_ends;
    // Set once the KILL at the wait's end went out.
    let mut killed = false;
    // Set once the wait ended: the last output is being taken, until then.
    let mut draining: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            message = rx.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    if let Some(cap) = draining {
                        deadline = (tokio::time::Instant::now() + DRAIN_QUIET).min(cap);
                    }
                    if let Some((tag, payload)) = decode_binary_frame(&data) {
                        match tag {
                            STREAM_STDOUT => {
                                captured.output.push(payload);
                                captured.stdout.push(payload);
                            }
                            STREAM_STDERR => {
                                captured.output.push(payload);
                                captured.stderr.push(payload);
                            }
                            _ => {}
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<WsFrame>(&text) else {
                        continue;
                    };
                    match frame.kind.as_str() {
                        "durable_session" => {
                            if let Some(name) = frame.data["durable_session_name"].as_str() {
                                captured.session_name = Some(name.to_string());
                                captured.durable = true;
                                // A held wait that already ran out ends now.
                                if opts.hold_until_durable
                                    && draining.is_none()
                                    && tokio::time::Instant::now() >= wait_ends
                                {
                                    let now = tokio::time::Instant::now();
                                    draining = Some(now + DRAIN_MAX);
                                    deadline = now + DRAIN_QUIET;
                                }
                            }
                        }
                        "exit" => {
                            let code = frame.data["exit_code"].as_i64().map(|c| c as i32);
                            captured.end = if killed {
                                CaptureEnd::Running
                            } else {
                                CaptureEnd::Exited(code.unwrap_or(0))
                            };
                            return Ok(captured);
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close { .. })) | None => {
                    captured.end = if killed { CaptureEnd::Running } else { CaptureEnd::Closed };
                    return Ok(captured);
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    if killed {
                        captured.end = CaptureEnd::Running;
                        return Ok(captured);
                    }
                    // The command runs on in its session: say so, so the
                    // caller can hand out its handle.
                    if captured.durable {
                        captured.end = CaptureEnd::Closed;
                        return Ok(captured);
                    }
                    return Err(e).context("exec stream failed");
                }
            },
            _ = tokio::time::sleep_until(deadline) => {
                if opts.hold_until_durable && !captured.durable && !killed {
                    let limit = began + START_WAIT;
                    if tokio::time::Instant::now() < limit {
                        deadline = limit;
                        continue;
                    }
                }
                if opts.kill_at_wait && !killed {
                    killed = true;
                    let _ = tx.send(Message::Text(signal_payload("KILL"))).await;
                    deadline = tokio::time::Instant::now() + KILL_WAIT;
                    continue;
                }
                if draining.is_none() && !killed {
                    let now = tokio::time::Instant::now();
                    draining = Some(now + DRAIN_MAX);
                    deadline = now + DRAIN_QUIET;
                    continue;
                }
                // Dropping the socket releases the stream; a durable
                // session keeps the command running.
                captured.end = CaptureEnd::Running;
                return Ok(captured);
            }
        }
    }
}

/// A command that reads JSON lines on stdin and answers on stdout, driven one
/// line at a time (a request, its answer, the next request).
pub struct LineSession {
    tx: futures::stream::SplitSink<WebSocket, Message>,
    rx: futures::stream::SplitStream<WebSocket>,
    pending: Vec<u8>,
    stderr: Tail,
    exit: Option<i32>,
    closed: bool,
}

/// What came next from a [`LineSession`].
#[derive(Debug, PartialEq, Eq)]
pub enum LineEvent {
    Line(String),
    /// The command exited (with this code) before another line.
    Exited(i32),
    /// The socket closed before another line.
    Closed,
}

impl LineSession {
    /// Start `command` with stdin left open.
    pub async fn start(ws: WebSocket, command: &str) -> Result<Self> {
        let (mut tx, rx) = ws.split();
        let init = init_exec_payload(&ExecOptions {
            command: Some(command.to_string()),
            session: None,
            resume_from_last_read: false,
            timeout: None,
            detach: false,
            stdin_is_tty: false,
        });
        tx.send(Message::Text(init.to_string()))
            .await
            .context("Failed to start command")?;
        Ok(Self {
            tx,
            rx,
            pending: Vec::new(),
            stderr: Tail::new(8 * 1024),
            exit: None,
            closed: false,
        })
    }

    /// Write one line (a newline is added) to the command's stdin.
    pub async fn send_line(&mut self, line: &str) -> Result<()> {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        self.tx
            .send(Message::Binary(encode_stdin_frame(&bytes).into()))
            .await
            .context("Failed to write to the command")
    }

    /// The next whole stdout line, waiting at most `wait`.
    pub async fn next_line(&mut self, wait: Duration) -> Result<LineEvent> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=at).collect();
                let text = String::from_utf8_lossy(&line[..line.len() - 1]);
                return Ok(LineEvent::Line(text.trim_end_matches('\r').to_string()));
            }
            if let Some(code) = self.exit {
                return Ok(LineEvent::Exited(code));
            }
            if self.closed {
                return Ok(LineEvent::Closed);
            }
            let message = tokio::time::timeout_at(deadline, self.rx.next())
                .await
                .map_err(|_| anyhow::anyhow!("no answer within {} s", wait.as_secs()))?;
            match message {
                Some(Ok(Message::Binary(data))) => {
                    if let Some((tag, payload)) = decode_binary_frame(&data) {
                        match tag {
                            STREAM_STDOUT => self.pending.extend_from_slice(payload),
                            STREAM_STDERR => self.stderr.push(payload),
                            _ => {}
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Ok(frame) = serde_json::from_str::<WsFrame>(&text)
                        && frame.kind == "exit"
                    {
                        self.exit = Some(frame.data["exit_code"].as_i64().unwrap_or(0) as i32);
                    }
                }
                Some(Ok(Message::Close { .. })) | None | Some(Err(_)) => self.closed = true,
                Some(Ok(_)) => {}
            }
        }
    }

    /// End stdin and let the command finish; best effort, bounded by `wait`.
    pub async fn finish(mut self, wait: Duration) {
        let _ = self.tx.send(Message::Text(stdin_close_payload())).await;
        let deadline = tokio::time::Instant::now() + wait;
        while self.exit.is_none() && !self.closed {
            match tokio::time::timeout_at(deadline, self.next_line(wait)).await {
                Ok(Ok(LineEvent::Line(_))) => {}
                _ => break,
            }
        }
        let _ = self
            .tx
            .send(Message::Close {
                code: CloseCode::Normal,
                reason: String::new(),
            })
            .await;
    }

    /// What the command wrote to stderr so far (its end).
    pub fn stderr_text(&self) -> String {
        self.stderr.text()
    }
}

fn encode_stdin_frame(bytes: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(1 + bytes.len());
    frame.push(STREAM_STDIN);
    frame.extend_from_slice(bytes);
    frame
}

/// Split a tagged binary frame into `(stream_tag, payload)`. Frames without a
/// payload carry nothing actionable and decode to `None`.
fn decode_binary_frame(data: &[u8]) -> Option<(u8, &[u8])> {
    if data.len() <= 1 {
        return None;
    }
    Some((data[0], &data[1..]))
}

fn init_exec_payload(opts: &ExecOptions) -> serde_json::Value {
    let mut data = json!({
        "command": opts
            .command
            .as_deref()
            .unwrap_or(REATTACH_PLACEHOLDER_COMMAND),
    });
    if let Some(session) = &opts.session {
        data["durable_session_name"] = json!(session);
        if opts.resume_from_last_read {
            data["resume_from_last_read"] = json!(true);
        }
    }
    json!({ "type": "init_exec", "data": data })
}

fn stdin_close_payload() -> String {
    json!({ "type": "stdin_close" }).to_string()
}

fn signal_payload(signal: &str) -> String {
    json!({ "type": "signal", "data": { "signal": signal } }).to_string()
}

/// A parsed server text frame; unknown types and malformed JSON are ignored,
/// matching the bridge's lenient contract.
#[derive(serde::Deserialize)]
struct WsFrame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: serde_json::Value,
}

/// Send `init_exec` and pump the session to completion: server frames fan out
/// to stdout/stderr, piped stdin fans in, Ctrl+C maps to a real INT (twice
/// force-quits), and the optional deadline TERMs the command.
pub async fn run(ws: WebSocket, opts: ExecOptions) -> Result<ExecOutcome> {
    let (mut tx, mut rx) = ws.split();

    tx.send(Message::Text(init_exec_payload(&opts).to_string()))
        .await
        .context("Failed to start command")?;

    let is_reattach = opts.session.is_some();
    let mut session_name = opts.session.clone();
    let mut wrote_output = false;
    let mut interrupted = false;

    // Piped stdin is forwarded; TTY stdin is never read — EOF it up front.
    let mut stdin = if opts.stdin_is_tty {
        tx.send(Message::Text(stdin_close_payload())).await?;
        None
    } else {
        Some(tokio::io::stdin())
    };
    let mut stdin_buf = [0u8; 8192];

    let deadline = opts.timeout.map(|t| tokio::time::Instant::now() + t);

    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();

    loop {
        tokio::select! {
            message = rx.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    if let Some((tag, payload)) = decode_binary_frame(&data) {
                        wrote_output = true;
                        match tag {
                            STREAM_STDOUT => {
                                stdout.write_all(payload).await?;
                                stdout.flush().await?;
                            }
                            STREAM_STDERR => {
                                stderr.write_all(payload).await?;
                                stderr.flush().await?;
                            }
                            _ => {}
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<WsFrame>(&text) else {
                        continue;
                    };
                    match frame.kind.as_str() {
                        "durable_session" => {
                            if let Some(name) = frame.data["durable_session_name"].as_str() {
                                session_name = Some(name.to_string());
                                if opts.detach {
                                    // Dropping the socket releases the stream
                                    // without ending the command.
                                    return Ok(ExecOutcome::Detached {
                                        session_name: name.to_string(),
                                    });
                                }
                            }
                        }
                        "exit" => {
                            let code = frame.data["exit_code"].as_i64().unwrap_or(0) as i32;
                            return Ok(ExecOutcome::Exited {
                                code,
                                fresh_session_suspected: is_reattach
                                    && code == 0
                                    && !wrote_output,
                            });
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close { code, reason })) => {
                    if !wrote_output && !interrupted {
                        bail!(
                            "connection closed before the command produced output \
                             (code {code:?}{})",
                            if reason.is_empty() {
                                String::new()
                            } else {
                                format!(": {reason}")
                            }
                        );
                    }
                    return Ok(ExecOutcome::Disconnected { session_name });
                }
                Some(Ok(_)) => {} // ping/pong handled by the transport
                Some(Err(e)) => return Err(e).context("exec stream failed"),
                None => return Ok(ExecOutcome::Disconnected { session_name }),
            },

            // Forward piped stdin; EOF half-closes so readers can finish.
            read = async { stdin.as_mut().expect("guarded by arm condition").read(&mut stdin_buf).await },
                if stdin.is_some() =>
            {
                match read {
                    Ok(0) | Err(_) => {
                        tx.send(Message::Text(stdin_close_payload())).await?;
                        stdin = None;
                    }
                    Ok(n) => {
                        tx.send(Message::Binary(encode_stdin_frame(&stdin_buf[..n]).into()))
                            .await?;
                    }
                }
            }

            // First Ctrl+C interrupts the remote command; second force-quits
            // the stream (with durable sessions the command keeps running).
            _ = tokio::signal::ctrl_c() => {
                if interrupted {
                    let _ = tx
                        .send(Message::Close {
                            code: CloseCode::Normal,
                            reason: "client interrupt".into(),
                        })
                        .await;
                    return Ok(ExecOutcome::Disconnected { session_name });
                }
                interrupted = true;
                let _ = tx.send(Message::Text(signal_payload("INT"))).await;
            }

            // Client-side deadline: TERM the command, then let go.
            _ = async { tokio::time::sleep_until(deadline.expect("guarded by arm condition")).await },
                if deadline.is_some() =>
            {
                let _ = tx.send(Message::Text(signal_payload("TERM"))).await;
                let _ = tx
                    .send(Message::Close {
                        code: CloseCode::Normal,
                        reason: "timeout".into(),
                    })
                    .await;
                return Ok(ExecOutcome::TimedOut { session_name });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(command: Option<&str>, session: Option<&str>, resume: bool) -> ExecOptions {
        ExecOptions {
            command: command.map(String::from),
            session: session.map(String::from),
            resume_from_last_read: resume,
            timeout: None,
            detach: false,
            stdin_is_tty: true,
        }
    }

    #[test]
    fn stdin_frame_prepends_tag() {
        assert_eq!(encode_stdin_frame(b"hi"), vec![STREAM_STDIN, b'h', b'i']);
        assert_eq!(encode_stdin_frame(b""), vec![STREAM_STDIN]);
    }

    #[test]
    fn binary_frame_decodes_tag_and_payload() {
        assert_eq!(
            decode_binary_frame(&[STREAM_STDOUT, b'a', b'b']),
            Some((STREAM_STDOUT, b"ab".as_slice()))
        );
        assert_eq!(
            decode_binary_frame(&[STREAM_STDERR, b'x']),
            Some((STREAM_STDERR, b"x".as_slice()))
        );
        // Tag-only and empty frames carry no payload.
        assert_eq!(decode_binary_frame(&[STREAM_STDOUT]), None);
        assert_eq!(decode_binary_frame(&[]), None);
    }

    #[test]
    fn init_payload_fresh_command() {
        let payload = init_exec_payload(&opts(Some("echo hi"), None, false));
        assert_eq!(
            payload,
            serde_json::json!({
                "type": "init_exec",
                "data": { "command": "echo hi" }
            })
        );
    }

    #[test]
    fn init_payload_reattach_uses_placeholder() {
        let payload = init_exec_payload(&opts(None, Some("sess-1"), false));
        assert_eq!(payload["data"]["command"], ":");
        assert_eq!(payload["data"]["durable_session_name"], "sess-1");
        assert!(payload["data"].get("resume_from_last_read").is_none());
    }

    #[test]
    fn init_payload_resume_from_last_read() {
        let payload = init_exec_payload(&opts(None, Some("sess-1"), true));
        assert_eq!(payload["data"]["resume_from_last_read"], true);
    }

    #[test]
    fn endpoint_derives_from_relay_host() {
        assert_eq!(
            ws_exec_endpoint_from("ssh.railway.com", None),
            "wss://ssh.railway.com:2226/ws/exec"
        );
        assert_eq!(
            ws_exec_endpoint_from("ssh.railway-develop.com", None),
            "wss://ssh.railway-develop.com:2226/ws/exec"
        );
    }

    #[test]
    fn endpoint_override_wins_and_is_trimmed() {
        assert_eq!(
            ws_exec_endpoint_from("ssh.railway.com", Some("wss://localhost:2226/ws/exec/")),
            "wss://localhost:2226/ws/exec"
        );
        // Blank overrides fall through to derivation.
        assert_eq!(
            ws_exec_endpoint_from("ssh.railway.com", Some("  ")),
            "wss://ssh.railway.com:2226/ws/exec"
        );
    }
}
