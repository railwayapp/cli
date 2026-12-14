//! `railway stack relay`: the process a caller outside the sandbox runs through one exec to reach the engine's Unix
//! socket. JSON lines on stdin and stdout; the server reads them.
//!
//! The protocol, one JSON object per line:
//!
//! | Direction | Line |
//! |---|---|
//! | in  | `{ "id"?, "method", "path", "body"? }`: one request, sent as `method` on `path` (`Idempotency-Key: <id>` on a write, `body` as JSON when it is not a GET). A `route` beside them (the older spelling a caller may still send) is ignored; a line with no `method` and `path` is not a request. |
//! | out | `{ "id"?, "status", "reply", "session"?: false, "dir"? }`: its answer. `session: false` and the project's `dir` while the counted session is not running. |
//! | in  | `{ "up", "status", "reply" }`: a caller's answer to a request that went up; posted to `/v1/sandbox/upward/reply`, nothing written. |
//! | out | `{ "status": 400, "reply": { "error": "not a JSON line" } }` |
//! | out | `{ "id"?, "status": 503, "reply": { "error": "no workspace daemon is running in this sandbox" } }` |
//! | out | `{ "id"?, "status": 503, "reply": { "error": "the workspace daemon is not answering: <why>" } }` |
//!
//! Requests on one stream are answered concurrently; each line is written whole. When stdin ends the relay finishes
//! what it has and exits 0. A last line with no newline is not a request.
//!
//! Where the engine is: the newest `engine.json` (by `startedAt`) among `/work/*/.railway/local/` whose
//! `socket` file exists; or with `--dir`, that project's record only. The counted session runs when `alive.pid`'s
//! first line is a live pid that is not a zombie and its second line, when there is one, names this sandbox.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::base::paths::{Paths, SERVER_FILE};
use super::base::socket::{PostError, connect, request_unix};

/// Where the workspaces are in a sandbox (`/work/<slug>`).
pub const WORK_ROOT: &str = "/work";

pub const NO_DAEMON: &str = "no workspace daemon is running in this sandbox";
pub const NOT_ANSWERING: &str = "the workspace daemon is not answering: ";
pub const NOT_A_JSON_LINE: &str = "not a JSON line";
pub const NOT_A_REQUEST: &str = "a request line names method and path";

/// The most of a reply that is not JSON a line carries as its error.
const TEXT_REPLY_CHARS: usize = 400;

/// `railway stack relay --dir <project>`: that project's engine only. Runs on this process's stdin and stdout and
/// exits 0 when stdin ends.
pub async fn run(paths: Paths) -> Result<()> {
    run_with(Finder::Dir(paths.project)).await
}

/// `railway stack relay` with no `--dir`: the newest engine under `/work`. This is what the server gets when it runs
/// the bare command (it runs it through `bash -lc`, whose working directory is not a workspace).
pub async fn run_newest() -> Result<()> {
    run_with(Finder::Root(WORK_ROOT.to_string())).await
}

async fn run_with(finder: Finder) -> Result<()> {
    let out = Arc::new(Mutex::new(tokio::io::stdout()));
    relay(tokio::io::stdin(), out, finder, sandbox_here(), true).await;
    // A request still being answered when stdin ends is finished by `relay`; nothing else of this process is worth
    // waiting for (the runtime's blocking stdin read would hold it open).
    std::process::exit(0);
}

/// How the relay finds the engine's record.
#[derive(Debug, Clone)]
pub enum Finder {
    /// Every `<root>/<entry>/.railway/local/engine.json`; the project dir is `<root>/<entry>`.
    Root(String),
    /// This project (or the nearest one above it).
    Dir(PathBuf),
}

/// The engine a request goes to.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub socket: String,
    /// The project's directory, as the reply line names it.
    pub dir: String,
}

fn sandbox_here() -> String {
    std::env::var("RAILWAY_SANDBOX_ID").unwrap_or_default()
}

impl Finder {
    pub fn find(&self) -> Option<Found> {
        match self {
            Finder::Root(root) => {
                let mut names: Vec<String> = std::fs::read_dir(root)
                    .ok()?
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                let mut best: Option<(String, Found)> = None;
                for name in names {
                    let dir = format!("{root}/{name}");
                    let Some((started, socket)) = read_record(Path::new(&dir)) else {
                        continue;
                    };
                    if best.as_ref().is_none_or(|(b, _)| started > *b) {
                        best = Some((started, Found { socket, dir }));
                    }
                }
                best.map(|(_, f)| f)
            }
            Finder::Dir(dir) => {
                // The nearest directory up with a record.
                let mut at = std::path::absolute(dir).ok()?;
                loop {
                    if super::base::paths::state_dir(&at)
                        .join(SERVER_FILE)
                        .exists()
                    {
                        let (_, socket) = read_record(&at)?;
                        return Some(Found {
                            socket,
                            dir: at.to_string_lossy().into_owned(),
                        });
                    }
                    if !at.pop() {
                        return None;
                    }
                }
            }
        }
    }
}

/// `(startedAt, socket)` of a project's record, when it names a socket that exists.
fn read_record(project: &Path) -> Option<(String, String)> {
    let text =
        std::fs::read_to_string(super::base::paths::state_dir(project).join(SERVER_FILE)).ok()?;
    let record: Value = serde_json::from_str(&text).ok()?;
    let socket = record.get("socket")?.as_str()?.to_string();
    if !Path::new(&socket).exists() {
        return None;
    }
    let started = match record.get("startedAt") {
        Some(Value::String(at)) => at.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    Some((started, socket))
}

/// Whether the project's counted session runs: `alive.pid`'s first line is a live pid that is not a zombie, and its
/// second line, when there is one, names this sandbox (`here`; nothing is compared outside a sandbox).
pub fn session_runs(project_dir: &str, here: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(
        super::base::paths::state_dir(Path::new(project_dir)).join("alive.pid"),
    ) else {
        return false;
    };
    let mut lines = text.split('\n');
    let pid_text = lines.next().unwrap_or("").trim();
    let sandbox = lines.next().map(str::trim).unwrap_or("");
    let Ok(pid) = pid_text.parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    if !sandbox.is_empty() && !here.is_empty() && sandbox != here {
        return false;
    }
    pid_runs(pid)
}

/// Whether a process exists (a permission refusal says it does) and is not a zombie.
pub fn pid_runs(pid: i32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    match kill(Pid::from_raw(pid), None) {
        Ok(()) | Err(Errno::EPERM) => {}
        Err(_) => return false,
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(close) = stat.rfind(')') {
            return stat.get(close + 2..close + 3) != Some("Z");
        }
        return true;
    }
    let state = super::base::launch::std_command("ps", &[], &[])
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    !state.starts_with('Z')
}

/// The relay itself, on any input and output. Returns when the input has ended and every request read has been
/// answered. `attach`: hold `/attach` open while the stream lasts, so the engine counts a client and can send a
/// request up the stream (`{ up, route, body }` out).
pub async fn relay<R, W>(input: R, out: Arc<Mutex<W>>, finder: Finder, here: String, attach: bool)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(input);
    let mut tasks = JoinSet::new();
    let finder = Arc::new(finder);
    let here = Arc::new(here);
    let attach = attach.then(|| tokio::spawn(hold_attach(finder.clone(), out.clone())));
    loop {
        let mut raw = Vec::new();
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // A last line with no newline is never read as a request.
        if raw.last() != Some(&b'\n') {
            break;
        }
        raw.pop();
        let line = String::from_utf8_lossy(&raw).into_owned();
        if line.trim().is_empty() {
            continue;
        }
        let out = out.clone();
        let finder = finder.clone();
        let here = here.clone();
        tasks.spawn(async move {
            if let Some(text) = answer_line(&line, &finder, &here).await {
                let mut out = out.lock().await;
                // The output is the caller's end of the exec: when it is gone there is nobody left to answer.
                let _ = out.write_all(text.as_bytes()).await;
                let _ = out.flush().await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
    if let Some(attach) = attach {
        attach.abort();
    }
}

/// `GET /v1/sandbox/attach` held open on the daemon's socket; each
/// line it streams is a request going up to the client, written out as it is. When the engine
/// goes (replaced, not up yet) it is asked again every 500 ms, until the relay ends.
async fn hold_attach<W>(finder: Arc<Finder>, out: Arc<Mutex<W>>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    loop {
        if let Some(found) = finder.find() {
            // An engine that is not there, or went away, is asked again below: the error says nothing more.
            let _ = attach_once(&found.socket, &out).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The attach request. Off a sandbox the engine has no `/v1/sandbox/*` and answers it 404: nothing goes up there.
const ATTACH: &[u8] =
    b"GET /v1/sandbox/attach HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";

/// One attach, held until its stream ends or the engine refuses it.
async fn attach_once<W>(socket: &str, out: &Arc<Mutex<W>>) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    // The same check as every request's: a socket served by another user's process is not attached to.
    let mut stream = connect(socket).await.map_err(std::io::Error::other)?;
    stream.write_all(ATTACH).await?;
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let mut chunked = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await? == 0 {
            return Ok(());
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    if status != "200" {
        return Ok(());
    }
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let bytes = if chunked {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).await? == 0 {
                return Ok(());
            }
            let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or(""), 16)
                .unwrap_or(0);
            if size == 0 {
                return Ok(());
            }
            let mut chunk = vec![0u8; size + 2];
            reader.read_exact(&mut chunk).await?;
            chunk.truncate(size);
            chunk
        } else {
            let mut chunk = vec![0u8; 8192];
            let n = reader.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            chunk.truncate(n);
            chunk
        };
        pending.extend_from_slice(&bytes);
        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=at).collect();
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let mut out = out.lock().await;
            out.write_all(&line).await?;
            out.flush().await?;
        }
    }
}

/// One input line to the output line it gets (with its newline), or `None` for an `up` answer.
pub async fn answer_line(line: &str, finder: &Finder, here: &str) -> Option<String> {
    let Ok(asked) = serde_json::from_str::<Value>(line) else {
        return Some(
            Line {
                id: None,
                status: 400,
                reply: error_reply(NOT_A_JSON_LINE),
                session: None,
                dir: None,
            }
            .text(),
        );
    };
    let asked = match asked {
        Value::Object(asked) => asked,
        _ => Map::new(),
    };
    // A caller's answer to a request that went up: handed to the engine, and nothing is written.
    if let Some(Value::String(_)) = asked.get("up") {
        if let Some(found) = finder.find() {
            let body: Map<String, Value> = ["up", "status", "reply"]
                .iter()
                .filter_map(|key| Some((key.to_string(), asked.get(*key)?.clone())))
                .collect();
            // Nothing is written back for an answer going up, so a failure to hand it over has nobody to tell; the
            // engine's own wait for it ends in its 502 or 504.
            let body = Value::Object(body).to_string();
            let _ = request_unix(
                &found.socket,
                "POST",
                "/v1/sandbox/upward/reply",
                None,
                Some(&body),
            )
            .await;
        }
        return None;
    }
    let line_of = |status: u16, reply: Value, found: Option<&Found>| {
        // In a sandbox only: the server always runs in one.
        let idle = found.filter(|found| !here.is_empty() && !session_runs(&found.dir, here));
        Line {
            id: asked.get("id"),
            status,
            reply,
            session: idle.map(|_| false),
            dir: idle.map(|found| found.dir.as_str()),
        }
        .text()
    };
    let Some(request) = Request::of(&asked) else {
        return Some(line_of(400, error_reply(NOT_A_REQUEST), None));
    };
    let Some(found) = finder.find() else {
        return Some(line_of(503, error_reply(NO_DAEMON), None));
    };
    let (status, reply) = match request.send(&found.socket).await {
        Ok((status, text)) => (status, reply_of(&text)),
        Err(why) => (503, error_reply(&format!("{NOT_ANSWERING}{why}"))),
    };
    Some(line_of(status, reply, Some(&found)))
}

/// One output line, its keys in this order whatever order a JSON object keeps.
#[derive(Serialize)]
struct Line<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    status: u16,
    reply: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dir: Option<&'a str>,
}

impl Line<'_> {
    /// The line with its newline. Writing a `Value`, a number, a bool and a string to JSON cannot fail.
    fn text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default() + "\n"
    }
}

/// One request line: its id (the `Idempotency-Key` of a write), its method and path, and its body.
struct Request {
    id: Option<String>,
    body: Option<Value>,
    method: String,
    path: String,
}

impl Request {
    fn of(asked: &Map<String, Value>) -> Option<Self> {
        let text = |key: &str| asked.get(key).and_then(Value::as_str).map(str::to_string);
        let id = match asked.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(Value::Number(id)) => Some(id.to_string()),
            _ => None,
        };
        let (method, path) = text("method").zip(text("path"))?;
        let body = asked.get("body").filter(|body| !body.is_null()).cloned();
        Some(Self {
            id,
            body,
            method,
            path,
        })
    }

    /// Sent as `method` on `path`, the id as the `Idempotency-Key` of a write and the body as JSON when it is not a
    /// GET.
    async fn send(&self, socket: &str) -> std::result::Result<(u16, String), PostError> {
        let body = self
            .body
            .as_ref()
            .map_or_else(|| "{}".to_string(), Value::to_string);
        let get = self.method == "GET";
        let key = self.id.as_deref().filter(|_| !get);
        request_unix(
            socket,
            &self.method,
            &self.path,
            key,
            (!get).then_some(body.as_str()),
        )
        .await
    }
}

/// The engine's reply as JSON: `null` when empty, and its first characters as the error when it is not JSON.
fn reply_of(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text)
        .unwrap_or_else(|_| error_reply(&text.chars().take(TEXT_REPLY_CHARS).collect::<String>()))
}

fn error_reply(text: &str) -> Value {
    json!({ "error": text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixListener;

    /// A fake engine: `/echo` answers `{"route","id","body":<the raw body>}` (`id` the `Idempotency-Key`), `/text` 500
    /// with text, `/empty` 200 with no body, anything else 404 `{ error: "no route <url>" }`.
    async fn fake(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        let url = request.uri().to_string();
        let id = request
            .headers()
            .get("idempotency-key")
            .map(|v| v.to_str().unwrap_or("").to_string());
        let raw = request.into_body().collect().await.unwrap().to_bytes();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (status, body) = match url.as_str() {
            "/echo" => (
                200,
                json!({ "route": url, "id": id, "body": raw }).to_string(),
            ),
            "/text" => (500, "not json at all".to_string()),
            "/empty" => (200, String::new()),
            "/up/reply" => (200, format!("{{\"taken\":false,\"got\":{raw}}}")),
            _ => (
                404,
                json!({ "error": format!("no route {url}") }).to_string(),
            ),
        };
        Ok(Response::builder()
            .status(status)
            .body(Full::new(Bytes::from(body)))
            .unwrap())
    }

    async fn start_fake(socket: &Path) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), hyper::service::service_fn(fake))
                        .await;
                });
            }
        })
    }

    /// A daemon that streams one request up `GET /v1/sandbox/attach` (chunked, then held), answers any other POST
    /// with `{"ok":true}`, and anything else 404 with no body.
    async fn start_attaching(socket: &Path) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let method = head.split_whitespace().next().unwrap_or("").to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    let length: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body = vec![0u8; length];
                    let _ = stream.read_exact(&mut body).await;
                    if (method.as_str(), path.as_str()) == ("GET", "/v1/sandbox/attach") {
                        let up = "{\"up\":\"u9\",\"route\":\"/hello\",\"body\":{\"n\":1}}\n";
                        let text = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{up}\r\n",
                            up.len()
                        );
                        let _ = stream.write_all(text.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    if method != "POST" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await;
                        return;
                    }
                    let reply = r#"{"ok":true}"#;
                    let text = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = stream.write_all(text.as_bytes()).await;
                });
            }
        })
    }

    // A request the engine sends up `/attach` (chunked, then held open) is written out as its own line, beside the
    // answers to the requests read in.
    #[tokio::test]
    async fn a_request_sent_up_attach_is_written_out() {
        let tmp = short_dir();
        let root = tmp.path().join("work");
        let socket = tmp.path().join("d.sock");
        let _server = start_attaching(&socket).await;
        write_record(&root, "proj", &socket, "2026-12-08T00:00:00.000Z");
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (mut tx, rx) = tokio::io::duplex(4096);
        let relaying = tokio::spawn(relay(
            rx,
            out.clone(),
            Finder::Root(root.to_string_lossy().into_owned()),
            String::new(),
            true,
        ));
        tx.write_all(b"{\"id\":\"one\",\"method\":\"POST\",\"path\":\"/v1/thing\"}\n")
            .await
            .unwrap();
        // The input is held open until the line sent up has been written: the relay stops attaching when it ends.
        let up = r#"{"up":"u9","route":"/hello","body":{"n":1}}"#;
        let mut written = false;
        for _ in 0..400 {
            if String::from_utf8_lossy(&out.lock().await).contains(up) {
                written = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        drop(tx);
        relaying.await.unwrap();
        let text = String::from_utf8(out.lock().await.clone()).unwrap();
        assert!(written, "{text}");
        assert!(
            text.lines()
                .any(|l| l.starts_with(r#"{"id":"one","status":200,"#)),
            "{text}"
        );
    }

    fn write_record(root: &Path, project: &str, socket: &Path, started: &str) {
        let state = super::super::base::paths::state_dir(&root.join(project));
        std::fs::create_dir_all(root.join(project)).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let record = json!({ "pid": 1, "socket": socket.to_string_lossy(), "startedAt": started });
        std::fs::write(
            state.join(super::super::base::paths::SERVER_FILE),
            record.to_string(),
        )
        .unwrap();
    }

    /// A short directory: a Unix socket's path may be about 100 bytes at most.
    fn short_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("rl")
            .tempdir_in("/tmp")
            .unwrap()
    }

    // A line in both spellings (the server still sends `route` beside `method` and `path`) is carried by `method` and
    // `path`, the id as its `Idempotency-Key`; the `route` is not asked. A line with only `route` is not a request.
    #[tokio::test]
    async fn a_line_in_both_spellings_is_carried_by_method_and_path() {
        let tmp = short_dir();
        let root = tmp.path().join("work");
        let socket = tmp.path().join("d.sock");
        let _server = start_fake(&socket).await;
        write_record(&root, "proj", &socket, "2026-12-08T00:00:00.000Z");
        let finder = Finder::Root(root.to_string_lossy().into_owned());
        let line = r#"{"id":"v","method":"POST","path":"/echo","route":"/text","body":{"n":1}}"#;
        let answered: Value =
            serde_json::from_str(&answer_line(line, &finder, "").await.unwrap()).unwrap();
        assert_eq!(answered["status"], 200, "{answered}");
        assert_eq!(answered["reply"]["route"], "/echo");
        assert_eq!(answered["reply"]["id"], "v");
        assert_eq!(answered["reply"]["body"], r#"{"n":1}"#);
        let line = r#"{"id":"w","route":"/echo"}"#;
        let answered: Value =
            serde_json::from_str(&answer_line(line, &finder, "").await.unwrap()).unwrap();
        assert_eq!(answered["status"], 400, "{answered}");
    }

    #[tokio::test]
    async fn the_newest_record_with_a_socket_is_the_daemon() {
        let tmp = short_dir();
        let root = tmp.path().join("work");
        let live = tmp.path().join("a.sock");
        let _server = start_fake(&live).await;
        write_record(&root, "old", &live, "2026-01-01T00:00:00.000Z");
        write_record(&root, "new", &live, "2026-06-01T00:00:00.000Z");
        // Newer still, but its socket file is not there: not a candidate.
        write_record(
            &root,
            "ghost",
            &tmp.path().join("gone.sock"),
            "2027-01-01T00:00:00.000Z",
        );
        let finder = Finder::Root(root.to_string_lossy().into_owned());
        let found = finder.find().unwrap();
        assert_eq!(found.dir, format!("{}/new", root.to_string_lossy()));
        // --dir picks its own project, from a directory inside it.
        std::fs::create_dir_all(root.join("old/apps/api")).unwrap();
        let found = Finder::Dir(root.join("old/apps/api")).find().unwrap();
        assert_eq!(found.dir, root.join("old").to_string_lossy());
    }

    #[tokio::test]
    async fn session_false_is_left_out_while_the_counted_session_runs() {
        let tmp = short_dir();
        let root = tmp.path().join("work");
        let socket = tmp.path().join("d.sock");
        let _server = start_fake(&socket).await;
        write_record(&root, "proj", &socket, "2026-12-08T00:00:00.000Z");
        let state = super::super::base::paths::state_dir(&root.join("proj"));
        // The session's file: pid, then the sandbox.
        std::fs::write(
            state.join("alive.pid"),
            format!("{}\nsbx-1\n", std::process::id()),
        )
        .unwrap();
        let finder = Finder::Root(root.to_string_lossy().into_owned());
        let line = answer_line(
            r#"{"id":"k","method":"POST","path":"/empty"}"#,
            &finder,
            "sbx-1",
        )
        .await
        .unwrap();
        assert_eq!(line, "{\"id\":\"k\",\"status\":200,\"reply\":null}\n");
        // A file a copied disk carries (it names another sandbox) says nothing runs here.
        let line = answer_line(
            r#"{"id":"k","method":"POST","path":"/empty"}"#,
            &finder,
            "sbx-2",
        )
        .await
        .unwrap();
        assert!(line.contains("\"session\":false"));
    }
}
