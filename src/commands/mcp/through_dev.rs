//! `railway mcp` with its upstream on the local dev engine instead of `mcp.railway.com`.
//!
//! Inside a machine there is no Railway login. When `railway mcp --engine-dir <DIR>` names a project directory, the
//! stdio proxy reads no config and no token: every JSON-RPC message from stdin goes to that
//! project's engine (`railway stack serve`) as `POST /v1/upward` with
//! `{ "route": "/mcp", "body": <the message>, "timeoutSec": <ANSWER_SECS> }`. The engine
//! sends it up the stream held by whoever is attached from outside, and answers with that
//! caller's `reply`, which is the JSON-RPC response; it is written to stdout as one line.
//!
//! Contract with the far side: route `/mcp`; `body` is the raw JSON-RPC message (object or
//! batch array); the reply is the JSON-RPC response (object, or array for a batch). A
//! notification needs no reply; whatever comes back for one is dropped.
//!
//! The engine's own refusals (503 `noClient`, 502 `gone`, 504 `timedOut`) and a socket that
//! is not there become JSON-RPC errors for each id, in plain words.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::commands::stack_engine::{Paths, PostError, record_text, request_unix};

/// The route the far side answers.
pub const ROUTE: &str = "/mcp";

/// How long the engine waits for the far side to answer one message. Tool calls (e.g. the
/// Railway agent) can legitimately run for minutes.
pub const ANSWER_SECS: u64 = 300;

/// Extra time the proxy gives the engine beyond its own wait before giving up on it.
const SLACK_SECS: u64 = 15;

/// JSON-RPC server-error code for "the way to Railway is not there".
pub const NOT_OPEN_CODE: i64 = -32001;
/// JSON-RPC server-error code for "asked, but no answer came back".
pub const NO_ANSWER_CODE: i64 = -32002;

pub const NOT_OPEN: &str = "Railway's tools are not reachable from this machine right now. The person who owns it opens it for an agent again from outside, from Railway; then try again.";
pub const GONE: &str = "The connection to Railway was lost while this request was in flight. It was sent again under the same request id (so it runs at most once) until the time allowed ran out, and no answer came back: whether it was carried out is not known; check before trying it again.";
pub const TIMED_OUT: &str = "Railway did not answer in time. Whether the request was carried out is not known; check before trying it again.";
pub const EMPTY: &str = "Railway sent back no answer to this request.";

type Out = mpsc::UnboundedSender<String>;

/// [`invocation`]: what main.rs asks.
pub fn this_invocation(cli: &clap::ArgMatches) -> Option<PathBuf> {
    invocation(cli)
}

/// The project directory when this invocation is `railway mcp` (or `railway mcp proxy`) and
/// `--engine-dir` names a directory; `None` for every other command (`mcp local`, `mcp install` included).
/// main.rs runs this path straight after parsing, before any update check, token refresh,
/// `Configs::new` or telemetry, so nothing here reads a login or calls Railway's API.
pub fn invocation(cli: &clap::ArgMatches) -> Option<PathBuf> {
    match cli.subcommand() {
        Some(("mcp", m)) if matches!(m.subcommand_name(), None | Some("proxy")) => m
            .get_one::<PathBuf>("engine_dir")
            .filter(|d| !d.as_os_str().is_empty())
            .cloned(),
        _ => None,
    }
}

/// The JSON-RPC ids of a message or a batch (requests have one; notifications do not).
fn ids_of(msg: &JsonValue) -> Vec<JsonValue> {
    match msg {
        JsonValue::Array(items) => items
            .iter()
            .filter_map(|m| m.get("id").cloned().filter(|id| !id.is_null()))
            .collect(),
        _ => msg
            .get("id")
            .cloned()
            .filter(|id| !id.is_null())
            .into_iter()
            .collect(),
    }
}

/// The `/up` body for one message: `{ route: "/mcp", body: <message>, timeoutSec }`.
pub fn up_body(msg: JsonValue, wait: Duration) -> JsonValue {
    let secs = if wait.subsec_nanos() == 0 {
        json!(wait.as_secs())
    } else {
        json!(wait.as_secs_f64())
    };
    json!({ "route": ROUTE, "body": msg, "timeoutSec": secs })
}

/// The engine's socket for `dir`: the computed path, else the one its `apply-server.json` names (a record that is
/// missing or unreadable names none).
fn engine_socket(dir: &Path) -> PathBuf {
    let paths = match Paths::for_project(dir) {
        Ok(paths) => paths,
        Err(_) => return crate::commands::stack_engine::state_dir(dir).join("engine.sock"),
    };
    if paths.socket.exists() {
        return paths.socket;
    }
    let recorded = record_text(&paths.state)
        .and_then(|raw| serde_json::from_str::<JsonValue>(&raw).ok())
        .and_then(|v| {
            v.get("socket")
                .and_then(JsonValue::as_str)
                .map(PathBuf::from)
        });
    recorded.unwrap_or(paths.socket)
}

pub async fn serve(dir: PathBuf) -> Result<()> {
    let socket = Arc::new(engine_socket(&dir).to_string_lossy().into_owned());
    serve_io(
        socket,
        tokio::io::stdin(),
        tokio::io::stdout(),
        Duration::from_secs(ANSWER_SECS),
    )
    .await
}

/// The proxy loop over any reader and writer (stdio in use, pipes under test).
async fn serve_io<R, W>(socket: Arc<String>, input: R, output: W, wait: Duration) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // One writer, so concurrent answers never interleave within a line.
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(line) = rx.recv().await {
            // Stdout closed: the harness is gone, and there is nobody to tell.
            let _ = output.write_all(line.as_bytes()).await;
            let _ = output.write_all(b"\n").await;
            let _ = output.flush().await;
        }
    });

    let mut lines = BufReader::new(input).lines();
    // In order until the handshake is done (initialize before initialized), then concurrent:
    // harnesses issue parallel tool calls.
    let mut handshake_done = false;
    let mut in_flight = tokio::task::JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: JsonValue = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("railway mcp: ignoring unparseable message: {e}");
                continue;
            }
        };
        if handshake_done {
            let (socket, tx) = (socket.clone(), tx.clone());
            in_flight.spawn(async move { handle(&socket, msg, wait, &tx).await });
        } else {
            let completes =
                msg.get("method").and_then(JsonValue::as_str) == Some("notifications/initialized");
            handle(&socket, msg, wait, &tx).await;
            handshake_done = completes;
        }
    }

    // stdin closed: the harness is gone. A bounded wait for answers still coming; what is not done by then is left.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while in_flight.join_next().await.is_some() {}
    })
    .await;
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
    Ok(())
}

/// How long one message is sent again when it got no answer: the door reconnecting (503 `noClient`, 1 to 15 s), or
/// the engine replacing itself (the socket refusing, or a connection cut after the request was written). Every send
/// carries the message's own request id ([`request_id`]): the engine keeps a reply by that id and joins a second
/// arrival to the first (http.rs's reply cache), and carries the id up the door unchanged (upward.rs), where the
/// door keeps the answer by it. So a message is carried out at most once however often it is sent.
#[cfg(not(test))]
const RESEND_WINDOW: Duration = Duration::from_secs(30);
#[cfg(test)]
const RESEND_WINDOW: Duration = Duration::from_millis(1500);
const RESEND_EVERY: Duration = Duration::from_millis(250);

/// A request id for one message, the same for every send of it, never reused: `mcp-<process nonce>-<n>`. Within the
/// engine's id rule (`^[A-Za-z0-9._:-]{1,120}$`). JSON-RPC's own ids repeat across sessions, so they are not used.
fn request_id() -> String {
    static NONCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "{:08x}{:04x}",
            rand::random::<u32>(),
            std::process::id() & 0xffff
        )
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "mcp-{}-{}",
        *NONCE,
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    )
}

/// One message sent up: `POST /v1/upward` under its key.
async fn send_up(
    socket: &str,
    id: &str,
    body: &str,
) -> std::result::Result<(u16, String), PostError> {
    request_unix(socket, "POST", "/v1/upward", Some(id), Some(body)).await
}

/// One message up through the engine; its answer (or a plain-words error) out.
async fn handle(socket: &str, msg: JsonValue, wait: Duration, out: &Out) {
    let ids = ids_of(&msg);
    let body = up_body(msg, wait).to_string();
    let id = request_id();
    let began = std::time::Instant::now();
    let sent = loop {
        let sent = tokio::time::timeout(
            wait + Duration::from_secs(SLACK_SECS),
            send_up(socket, &id, &body),
        )
        .await;
        // Sent again, under the same id, while nothing has answered it: nobody attached above (503 `noClient`: not
        // kept by the engine, so the next send is carried out), or no HTTP answer at all (refused, or cut after the
        // request was written: an engine replacing itself; a second arrival joins or reads the first's reply).
        let again = match &sent {
            Ok(Ok((503, raw))) => is_flag(&parse_reply(raw), "noClient"),
            // Too large is an answer (the call ran): sending it again would only bring the same.
            Ok(Err(PostError::TooLarge)) => false,
            Ok(Err(_)) => true,
            _ => false,
        };
        if !again || began.elapsed() >= RESEND_WINDOW {
            break sent;
        }
        tokio::time::sleep(RESEND_EVERY).await;
    };
    if ids.is_empty() {
        return; // a notification: nothing is written back, whatever happened
    }
    let (code, message) = match sent {
        Err(_) => (NO_ANSWER_CODE, TIMED_OUT.to_string()),
        Ok(Err(PostError::Connect { .. })) => (NOT_OPEN_CODE, NOT_OPEN.to_string()),
        // Written, then the engine went away before it answered: whether the call ran is not known.
        Ok(Err(error @ PostError::TooLarge)) => (
            NO_ANSWER_CODE,
            format!("Railway's answer could not be passed on: {error}."),
        ),
        Ok(Err(_)) => (NO_ANSWER_CODE, GONE.to_string()),
        Ok(Ok((status, raw))) => {
            let reply = parse_reply(&raw);
            match status {
                503 => (NOT_OPEN_CODE, NOT_OPEN.to_string()),
                502 if is_flag(&reply, "gone") => (NO_ANSWER_CODE, GONE.to_string()),
                504 if is_flag(&reply, "timedOut") => (NO_ANSWER_CODE, TIMED_OUT.to_string()),
                _ if is_jsonrpc(&reply) => {
                    // The writer ends only after every message's task: a send cannot fail while this one runs.
                    let _ = out.send(reply.to_string());
                    return;
                }
                200..=299 => (NO_ANSWER_CODE, EMPTY.to_string()),
                _ => (
                    NO_ANSWER_CODE,
                    match reply.get("error").and_then(JsonValue::as_str) {
                        Some(said) => format!("Railway could not answer (status {status}): {said}"),
                        None => format!("Railway could not answer (status {status})."),
                    },
                ),
            }
        }
    };
    for id in ids {
        let err = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        });
        // As above: the writer outlives this task.
        let _ = out.send(err.to_string());
    }
}

/// The engine's body: the caller's reply. A reply sent as a JSON string is read as JSON.
fn parse_reply(raw: &str) -> JsonValue {
    match serde_json::from_str::<JsonValue>(raw) {
        Ok(JsonValue::String(inner)) => serde_json::from_str(&inner).unwrap_or(JsonValue::Null),
        Ok(v) => v,
        Err(_) => JsonValue::Null,
    }
}

fn is_flag(reply: &JsonValue, flag: &str) -> bool {
    reply.get(flag).and_then(JsonValue::as_bool) == Some(true)
}

/// A JSON-RPC response, or a batch of them: passed to stdout as it is.
fn is_jsonrpc(reply: &JsonValue) -> bool {
    match reply {
        JsonValue::Object(o) => o.contains_key("jsonrpc"),
        JsonValue::Array(items) => !items.is_empty() && items.iter().all(is_jsonrpc),
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request, Response,
        body::{Bytes, Incoming},
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixListener;

    /// What the stand-in engine does with one `/up`: a status and a body, after a delay.
    type Script = Arc<dyn Fn(&JsonValue) -> (u16, JsonValue, u64) + Send + Sync>;

    struct Engine {
        socket: String,
        seen: Arc<StdMutex<Vec<(String, JsonValue)>>>,
        _dir: tempfile::TempDir,
    }

    /// A Unix-socket HTTP/1.1 server playing the engine's `/up`.
    async fn engine(script: Script) -> Engine {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("e.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (script, log) = (script.clone(), log.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let (script, log) = (script.clone(), log.clone());
                        async move {
                            let path = req.uri().path().to_string();
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let body: JsonValue = serde_json::from_slice(&raw).unwrap();
                            log.lock().unwrap().push((path, body.clone()));
                            let (status, reply, delay) = script(&body);
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(reply.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Engine {
            socket: socket.to_string_lossy().into_owned(),
            seen,
            _dir: dir,
        }
    }

    /// Feeds `input` lines through the proxy against `socket`; the stdout lines, parsed.
    async fn run(socket: &str, input: &[JsonValue]) -> Vec<JsonValue> {
        let text: String = input.iter().map(|m| format!("{m}\n")).collect();
        let (mut feed, reader) = tokio::io::duplex(1 << 16);
        let (writer, mut drain) = tokio::io::duplex(1 << 16);
        feed.write_all(text.as_bytes()).await.unwrap();
        drop(feed);
        serve_io(
            Arc::new(socket.to_string()),
            reader,
            writer,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut drain, &mut out)
            .await
            .unwrap();
        out.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The no-login path is chosen from the parsed command alone (`--engine-dir`, never the
    /// environment); main.rs returns into it before token refresh, `Configs::new` and telemetry.
    #[test]
    fn only_bare_mcp_and_mcp_proxy_take_the_no_login_path() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["railway"];
            argv.extend_from_slice(args);
            crate::build_args().try_get_matches_from(argv).unwrap()
        };
        let want = Some(PathBuf::from("/srv/app"));
        let dir = ["--engine-dir", "/srv/app"];
        assert_eq!(invocation(&parse(&["mcp", dir[0], dir[1]])), want);
        assert_eq!(invocation(&parse(&["mcp", dir[0], dir[1], "proxy"])), want);
        assert_eq!(invocation(&parse(&["mcp", dir[0], dir[1], "local"])), None);
        assert_eq!(
            invocation(&parse(&["mcp", dir[0], dir[1], "install"])),
            None
        );
        assert_eq!(invocation(&parse(&["status"])), None);
        assert_eq!(invocation(&parse(&["mcp"])), None);
        assert_eq!(invocation(&parse(&["mcp", "proxy"])), None);
        let empty =
            crate::build_args().try_get_matches_from(["railway", "mcp", "--engine-dir", ""]);
        assert!(
            empty.is_err(),
            "an empty directory is refused before anything runs"
        );
    }

    fn handshake() -> Vec<JsonValue> {
        vec![
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        ]
    }

    /// Answers a request with a JSON-RPC result echoing its id; a notification with 202 null.
    fn echo() -> Script {
        Arc::new(|up| {
            let msg = &up["body"];
            match msg.get("id") {
                Some(id) => (
                    200,
                    json!({"jsonrpc":"2.0","id":id,"result":{"ok":msg["method"]}}),
                    0,
                ),
                None => (202, JsonValue::Null, 0),
            }
        })
    }

    #[tokio::test]
    async fn a_request_is_answered_and_a_notification_is_not() {
        let e = engine(echo()).await;
        let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"x"}});
        let mut input = handshake();
        input.push(call.clone());
        let out = run(&e.socket, &input).await;
        assert_eq!(
            out,
            vec![
                json!({"jsonrpc":"2.0","id":0,"result":{"ok":"initialize"}}),
                json!({"jsonrpc":"2.0","id":7,"result":{"ok":"tools/call"}}),
            ]
        );
        let seen = e.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "the notification went up too");
        assert!(seen.iter().all(|(path, _)| path == "/v1/upward"));
        assert_eq!(
            seen[2].1,
            json!({"route":"/mcp","body":call,"timeoutSec":2})
        );
        assert_eq!(
            seen[1].1["body"]["method"],
            json!("notifications/initialized")
        );
    }

    async fn error_for(status: u16, reply: JsonValue) -> JsonValue {
        let e = engine(Arc::new(move |_| (status, reply.clone(), 0))).await;
        let out = run(
            &e.socket,
            &[
                json!({"jsonrpc":"2.0","id":"a","method":"tools/list"}),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            ],
        )
        .await;
        assert_eq!(out.len(), 1, "the notification gets nothing even on error");
        assert_eq!(out[0]["id"], json!("a"));
        out[0]["error"].clone()
    }

    #[tokio::test]
    async fn a_jsonrpc_error_from_the_far_side_passes_through() {
        let rpc = json!({"jsonrpc":"2.0","id":"a","error":{"code":-32601,"message":"no"}});
        let err = error_for(400, rpc.clone()).await;
        assert_eq!(err, rpc["error"]);
    }

    #[tokio::test]
    async fn a_missing_socket_is_the_door_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let out = run(
            &socket.to_string_lossy(),
            &[json!({"jsonrpc":"2.0","id":1,"method":"initialize"})],
        )
        .await;
        assert_eq!(
            out,
            vec![json!({"jsonrpc":"2.0","id":1,"error":{"code":NOT_OPEN_CODE,"message":NOT_OPEN}})]
        );
        for text in [NOT_OPEN, GONE, TIMED_OUT, EMPTY] {
            let lower = text.to_lowercase();
            assert!(!lower.contains("daemon"));
        }
    }

    #[tokio::test]
    async fn a_batch_gets_one_line_back() {
        let e = engine(Arc::new(|up| {
            let replies: Vec<JsonValue> = up["body"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| json!({"jsonrpc":"2.0","id":m["id"],"result":{}}))
                .collect();
            (200, JsonValue::Array(replies), 0)
        }))
        .await;
        let batch = json!([
            {"jsonrpc":"2.0","id":1,"method":"a"},
            {"jsonrpc":"2.0","id":2,"method":"b"}
        ]);
        let out = run(&e.socket, &[batch]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_array().unwrap().len(), 2);
    }

    /// A stand-in engine on a raw socket: each connection's request is read, its `Idempotency-Key` kept; `answer(n)`
    /// says what the n-th connection (from 0) gets: `None` hangs up after reading, `Some(body)` answers 200 with it.
    async fn raw_engine(
        socket: &Path,
        answer: fn(usize) -> Option<JsonValue>,
    ) -> Arc<StdMutex<Vec<String>>> {
        let listener = UnixListener::bind(socket).unwrap();
        let ids = Arc::new(StdMutex::new(Vec::new()));
        let seen = ids.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let got = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                    .await
                    .unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..got]).to_string();
                let id = head
                    .lines()
                    .find_map(|l| l.strip_prefix("idempotency-key: ").map(str::to_string))
                    .unwrap_or_default();
                seen.lock().unwrap().push(id);
                if let Some(body) = answer(n) {
                    let text = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
                drop(stream);
                n += 1;
            }
        });
        ids
    }

    // A reply is kept by request id and never carried out twice: a request
    // cut after it left is sent again UNDER THE SAME ID, and the answer is written once.
    #[tokio::test]
    async fn a_request_cut_after_it_left_is_sent_again_with_the_same_id_and_answered_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("cut.sock");
        let ids = raw_engine(&socket, |n| {
            (n > 0).then(|| json!({"jsonrpc":"2.0","id":1,"result":{"ok":true}}))
        })
        .await;
        let call =
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"files-edit"}});
        let out = run(&socket.to_string_lossy(), &[call]).await;
        assert_eq!(
            out,
            vec![json!({"jsonrpc":"2.0","id":1,"result":{"ok":true}})]
        );
        let ids = ids.lock().unwrap().clone();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert!(
            ids[0].starts_with("mcp-") && ids[0] == ids[1],
            "the same id both times: {ids:?}"
        );
    }

    // The window ends: a request that never got an answer is said once, as not known.
    #[tokio::test]
    async fn a_request_never_answered_is_said_once_as_not_known() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("gone.sock");
        let ids = raw_engine(&socket, |_| None).await;
        let out = run(
            &socket.to_string_lossy(),
            &[json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}})],
        )
        .await;
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0]["error"]["message"], json!(GONE), "{out:?}");
        let ids = ids.lock().unwrap().clone();
        assert!(
            ids.len() >= 2 && ids.iter().all(|i| *i == ids[0]),
            "sent again, always under one id: {ids:?}"
        );
    }
}
