//! The daemon's HTTP side: listeners, the handlers the `/v1` door (v1.rs) calls, the reply cache keyed by
//! `Idempotency-Key`, the guard and the seal gate.
//!
//! Routes: `/v1` (v1.rs) on the socket; `GET /hold` on the router's port; anything else is 404.
//!
//! Behaviour (tests below): a key outside `^[A-Za-z0-9._:-]{1,120}$` is not kept; a kept reply is re-served
//! and never re-run; a repeat in flight joins the first; 404/423/501/503 are not kept;
//! a `W/began/<key>` without a reply answers 409 `interrupted`; at most 400 replies;
//! under a quiet seal replies go to memory and `<quiet>/replies` and reach `W/replies`
//! at `write_held`; `preparing`/`failed` answer 503 below `/ready`; `/edit` and `/run`
//! wait out a seal then answer 423.

use super::base::js;
use super::base::reply::Reply;
use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::{
    collections::HashMap,
    convert::Infallible,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Instant,
};

use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame},
    header::{CONTENT_TYPE, HeaderValue},
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

use crate::commands::sandbox_daemon::base::json::Json;
use tokio::sync::watch;

use super::{
    Ctx,
    base::paths::Paths,
    state,
    types::{Identity, KeptReply, LockState},
};

/// How many replies are kept.
pub const KEPT_REPLIES: usize = 400;

/// Statuses whose reply is not kept: nothing was done, for a reason that can change.
/// 501: a stub's answer must not outlive the stub.
pub const NOT_KEPT: [u16; 4] = [404, 423, 501, 503];

/// The words of a repeat whose first asking was cut by a restart (`handle`).
pub const INTERRUPTED: &str = "The dev engine restarted while this request was being carried out. Whether it was carried out is not known, and it has not been carried out again: read what it would have changed, then send it again as a new request if it is still wanted.";

impl Reply {
    fn kept(&self) -> KeptReply {
        KeptReply {
            status: self.status,
            reply: self.body.clone(),
        }
    }
}

impl From<KeptReply> for Reply {
    fn from(kept: KeptReply) -> Self {
        Self::new(kept.status, kept.reply)
    }
}

pub fn where_value(ctx: &Ctx) -> Value {
    serde_json::to_value(ctx.where_()).unwrap_or(Value::Null)
}

/// `safeId`: the id as a file name, or `None` when it is not one to keep.
pub fn safe_key(id: &str) -> Option<String> {
    let fits = (1..=120).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    fits.then(|| id.replace([':', '.'], "_"))
}

// ---------------------------------------------------------------------------------------
// The reply cache
// ---------------------------------------------------------------------------------------

enum Found {
    Done(Reply),
    Wait(watch::Receiver<Option<Reply>>),
    Run(watch::Sender<Option<Reply>>, watch::Receiver<Option<Reply>>),
}

#[derive(Default)]
struct Kept {
    /// Answered under a quiet seal: re-served from here, written at the unseal.
    held: HashMap<String, Reply>,
    /// Being answered: a repeat waits for the same answer.
    flying: HashMap<String, watch::Receiver<Option<Reply>>>,
}

/// `W/replies/<key>.json`, `W/began/<key>`, `<quiet>/replies/<key>.json`.
pub struct ReplyCache {
    dir: PathBuf,
    began: PathBuf,
    quiet: Option<PathBuf>,
    kept: Mutex<Kept>,
}

impl ReplyCache {
    pub fn new(paths: &Paths) -> Self {
        Self {
            dir: paths.work.join("replies"),
            began: paths.work.join("began"),
            quiet: paths.quiet.as_ref().map(|q| q.join("replies")),
            kept: Mutex::new(Kept::default()),
        }
    }

    fn read(dir: &Path, key: &str) -> Option<Reply> {
        crate::commands::sandbox_daemon::base::file::read_json::<KeptReply>(
            &dir.join(format!("{key}.json")),
        )
        .map(Reply::from)
    }

    /// Writes one reply atomically (temporary name, rename); prunes the main directory.
    fn keep(&self, dir: &Path, key: &str, reply: &Reply) {
        let written = super::base::file::write_private(
            &dir.join(format!("{key}.json")),
            serde_json::to_vec(&reply.kept()).unwrap_or_else(|_| b"{}".to_vec()),
        );
        // A reply that could not be kept is still answered; a repeat of it is then carried out again.
        if written.is_ok() && dir == self.dir {
            self.prune();
        }
    }

    /// `prune`: at most `KEPT_REPLIES` files; the oldest by modification time go.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut aged: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(|e| e.ok())
            .map(|e| {
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (at, e.path())
            })
            .collect();
        if aged.len() <= KEPT_REPLIES {
            return;
        }
        aged.sort();
        let excess = aged.len() - KEPT_REPLIES;
        for (_, path) in aged.into_iter().take(excess) {
            // One that could not be removed is tried again at the next prune.
            let _ = std::fs::remove_file(path);
        }
    }

    /// `writeHeldReplies`: at the unseal, what was answered under the quiet seal (by this
    /// daemon or one before it) is written to `W/replies`. Lifecycle calls it.
    pub fn write_held(&self) {
        let mut kept = self.kept.lock_anyway();
        if let Some(quiet) = &self.quiet
            && let Ok(entries) = std::fs::read_dir(quiet)
        {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(key) = name.strip_suffix(".json") else {
                    continue;
                };
                if !kept.held.contains_key(key)
                    && let Some(reply) = Self::read(quiet, key)
                {
                    kept.held.insert(key.to_string(), reply);
                }
            }
        }
        for (key, reply) in kept.held.drain() {
            self.keep(&self.dir, &key, &reply);
        }
    }

    /// `WorkspaceCore.handle` for a request with a safe key. `changes`: the route is
    /// `/edit`, or `/run` with no `name` and no `once` (the began marker applies).
    /// `work` runs in its own task: a caller that goes away does not cancel it.
    pub async fn handle<Fut>(
        ctx: &Arc<Ctx>,
        key: String,
        route: &str,
        changes: bool,
        work: Fut,
    ) -> Reply
    where
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let cache = &ctx.replies;
        let began = cache.began.join(&key);
        let found = {
            let mut kept = cache.kept.lock_anyway();
            if let Some(reply) = kept.held.get(&key) {
                Found::Done(reply.clone())
            } else if let Some(reply) = Self::read(&cache.dir, &key)
                .or_else(|| cache.quiet.as_deref().and_then(|q| Self::read(q, &key)))
            {
                Found::Done(reply)
            } else if let Some(rx) = kept.flying.get(&key) {
                Found::Wait(rx.clone())
            } else if changes && began.exists() {
                Found::Done(Reply::with_where(
                    where_value(ctx),
                    409,
                    json!({ "interrupted": true, "error": INTERRUPTED }),
                ))
            } else {
                if changes {
                    // Without the marker a restart in the middle reruns the change on a repeat instead of saying 409:
                    // the change is still carried out now.
                    let _ = std::fs::create_dir_all(&cache.began)
                        .and_then(|_| std::fs::write(&began, route));
                }
                let (tx, rx) = watch::channel(None);
                kept.flying.insert(key.clone(), rx.clone());
                Found::Run(tx, rx)
            }
        };
        let mut rx = match found {
            Found::Done(reply) => return reply,
            Found::Wait(rx) => rx,
            Found::Run(tx, rx) => {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let reply = work.await;
                    let quiet = ctx.quiet_now();
                    let cache = &ctx.replies;
                    {
                        let mut kept = cache.kept.lock_anyway();
                        if !NOT_KEPT.contains(&reply.status) {
                            if quiet {
                                kept.held.insert(key.clone(), reply.clone());
                                if let Some(q) = &cache.quiet {
                                    cache.keep(q, &key, &reply);
                                }
                            } else {
                                cache.keep(&cache.dir, &key, &reply);
                            }
                        }
                        if changes {
                            // The reply is kept by now, and a kept reply is served before the marker is read.
                            let _ = std::fs::remove_file(cache.began.join(&key));
                        }
                        kept.flying.remove(&key);
                    }
                    // Every waiter may be gone (their callers too): the reply is kept all the same.
                    let _ = tx.send(Some(reply));
                });
                rx
            }
        };
        match rx.wait_for(Option::is_some).await {
            Ok(reply) => reply.clone().unwrap_or_else(|| lost(ctx)),
            Err(_) => lost(ctx),
        }
    }
}

fn lost(ctx: &Ctx) -> Reply {
    Reply::with_where(
        where_value(ctx),
        500,
        json!({ "error": "the daemon lost this request's answer while it was being carried out" }),
    )
}

// ---------------------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------------------

/// The body of a request to `route` as it was written, for the route whose answer follows that order: a start
/// document's `/plan/up` (both doors' spelling of it) is planned in the order the caller wrote it, which serde_json's
/// maps may not keep. `None` for any other route, and for a body that is not JSON.
pub fn written_order(route: &str, body: &[u8]) -> Option<Json> {
    if route != crate::commands::sandbox_daemon::up::PLAN_UP_ROUTE || body.is_empty() {
        return None;
    }
    Json::parse(&String::from_utf8_lossy(body)).ok()
}

/// `handle`: through the reply cache when the id is one to keep.
pub async fn handle(ctx: &Arc<Ctx>, route: String, body: Value, id: Option<String>) -> Reply {
    handle_in_order(ctx, route, body, None, id).await
}

/// [`handle`] of a body also read in its written order (`order`: the same body, its objects as the caller wrote
/// them), for the route whose answer follows that order: a start document's `/plan/up`.
pub async fn handle_in_order(
    ctx: &Arc<Ctx>,
    route: String,
    body: Value,
    order: Option<Json>,
    id: Option<String>,
) -> Reply {
    // A log is of the moment it was read, and a /fork-ready asked again says what the sandbox is now: neither is kept.
    let kept = route != "/logs" && route != "/fork-ready";
    let Some(key) = id.as_deref().and_then(safe_key).filter(|_| kept) else {
        return answer(ctx.clone(), route, body, order, id).await;
    };
    let changes = route == "/edit"
        || (route == "/run" && !js::truthy(body.get("name")) && !js::truthy(body.get("once")));
    let work = answer(ctx.clone(), route.clone(), body, order, id);
    ReplyCache::handle(ctx, key, &route, changes, work).await
}

fn or_500(ctx: &Ctx, result: Result<Reply>) -> Reply {
    result.unwrap_or_else(|error| {
        Reply::with_where(
            where_value(ctx),
            500,
            json!({ "error": format!("{error:#}") }),
        )
    })
}

/// `answer`: `/alive`, `/host`, then the counted, guarded routes.
async fn answer(
    ctx: Arc<Ctx>,
    route: String,
    body: Value,
    order: Option<Json>,
    id: Option<String>,
) -> Reply {
    match route.as_str() {
        "/alive" => return or_500(&ctx, super::routes::alive(&ctx, body, id).await),
        "/host" => return or_500(&ctx, super::routes::host(&ctx, body, id).await),
        _ => {}
    }
    let counts = route != "/up/reply";
    if counts {
        if let Ok(mut at) = ctx.last_work.lock() {
            *at = Instant::now();
        }
        ctx.answering_now.fetch_add(1, Ordering::SeqCst);
    }
    let reply = or_500(&ctx, route_to(&ctx, &route, body, order, id).await);
    if counts {
        ctx.answering_now.fetch_sub(1, Ordering::SeqCst);
        if let Ok(mut at) = ctx.last_work.lock() {
            *at = Instant::now();
        }
    }
    reply
}

/// The 503 of a forked disk that is not ready, or a failed one.
pub fn guard_reply(ctx: &Ctx, lock: LockState) -> Reply {
    let step = ctx.step.lock().ok().and_then(|s| s.clone());
    let undefined = || "undefined".to_string();
    let error = if lock == LockState::Failed {
        format!(
            "this sandbox failed to become ready at step {} ({}): {}. It can only be destroyed.",
            step.as_ref()
                .map(|s| s.n.to_string())
                .unwrap_or_else(undefined),
            step.as_ref()
                .map(|s| s.what.clone())
                .unwrap_or_else(undefined),
            step.as_ref()
                .and_then(|s| s.reason.clone())
                .unwrap_or_else(undefined),
        )
    } else {
        format!(
            "not ready: step {} ({})",
            step.as_ref().map(|s| s.n).unwrap_or(0),
            step.as_ref()
                .map(|s| s.what.clone())
                .unwrap_or_else(|| "starting".into()),
        )
    };
    let mut fields = json!({ "error": error });
    if let (Value::Object(map), Ok(Value::Object(state))) = (
        &mut fields,
        serde_json::to_value(state::fields(&ctx.status)),
    ) {
        for (key, value) in state {
            map.insert(key, value);
        }
    }
    Reply::with_where(where_value(ctx), 503, fields)
}

/// `/edit` and `/run` (and `/plan/up`): wait out a seal, bounded; then 423 unless open.
pub async fn seal_gate(ctx: &Ctx) -> Option<Reply> {
    if matches!(ctx.lock_now(), LockState::Sealing | LockState::Sealed) {
        let mut rx = ctx.lock.subscribe();
        // Lifted, timed out or the lock gone: the lock as it is now decides below.
        let _ = tokio::time::timeout(
            ctx.sealed_wait,
            rx.wait_for(|l| matches!(l, LockState::Open | LockState::Closing)),
        )
        .await;
    }
    let lock = ctx.lock_now();
    if lock == LockState::Open {
        return None;
    }
    let error = if lock == LockState::Closing {
        "this sandbox is being destroyed: nothing can be edited or run in it any more"
    } else {
        "sealed for fork/save: nothing can be edited or run until it is lifted"
    };
    Some(Reply::with_where(
        where_value(ctx),
        423,
        json!({ "ok": false, "error": error, "lock": lock.as_str() }),
    ))
}

/// `route`, in the routes' order. An unknown route behind the guard is 503, not 404.
async fn route_to(
    ctx: &Arc<Ctx>,
    route: &str,
    body: Value,
    order: Option<Json>,
    id: Option<String>,
) -> Result<Reply> {
    match route {
        // The upward path is a relay, not an operation on this workspace: no lock state stops it.
        "/up" => return Ok(super::upward::up_route(&ctx.upward, &body, id.as_deref()).await),
        "/up/reply" => return Ok(super::upward::up_reply_route(&ctx.upward, &body)),
        "/state" => {
            return super::stack::applied::READING_STATE
                .scope(true, state::state(&ctx.status, body))
                .await;
        }
        "/fork-ready" => return super::routes::fork_ready(ctx, body, id).await,
        // A read of Docker, answered at every lock, outside the barrier; nothing is run or recorded for it.
        "/logs" => return super::hosted::logs(&ctx.status, body).await,
        _ => {}
    }
    let lock = ctx.lock_now();
    if lock.refuses() {
        return Ok(guard_reply(ctx, lock));
    }
    match route {
        "/down" => return super::routes::down(ctx, body, id).await,
        "/services-up" => return super::routes::services_up(ctx, body, id).await,
        _ => {}
    }
    if route == "/wait" || route == "/run" {
        // `awaitingUp: true`, or `bringUpFailed` with its reason (lifecycle.rs).
        if let Some(refused) = super::hooks::awaiting_reply(ctx) {
            return Ok(refused);
        }
    }
    match route {
        "/forks" => super::routes::forks(ctx, body, id).await,
        "/take-check" => super::routes::take_check(ctx, body, id).await,
        "/seal" => super::routes::seal(ctx, body, id).await,
        "/unseal" => super::routes::unseal(ctx, body, id).await,
        // The lock gate first: the daemon always has dev mode, so a workspace not open is 423 there.
        "/dev" if lock != LockState::Open => Ok(Reply::with_where(
            where_value(ctx),
            423,
            json!({ "ok": false, "error": format!("the workspace is {lock}: a dev command is set when it is open"), "lock": lock }),
        )),
        "/dev" => super::hosts::dev(ctx, body, id).await,
        "/edit" | "/run" | "/plan/up" => {
            if let Some(refused) = seal_gate(ctx).await {
                return Ok(refused);
            }
            let is_run = route == "/run";
            ctx.in_flight.fetch_add(1, Ordering::SeqCst);
            if is_run {
                ctx.runs_in_flight.fetch_add(1, Ordering::SeqCst);
            }
            let reply = match route {
                "/edit" => super::hosts::edit(ctx, body, id).await,
                "/run" => run_or_check(ctx, body, id).await,
                _ => super::hosts::plan_up(ctx, body, order, id).await,
            };
            ctx.in_flight.fetch_sub(1, Ordering::SeqCst);
            if is_run {
                ctx.runs_in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            ctx.settled.notify_waiters();
            reply
        }
        "/read" => super::hosts::read(ctx, body, id).await,
        super::railway_file::RAILWAY_FILE_ROUTE => {
            super::railway_file::route(&ctx.paths, where_value(ctx), body, id).await
        }
        "/propose" => super::propose::propose_route(&ctx.paths, where_value(ctx), body, id).await,
        "/list" => super::hosts::list(ctx, body, id).await,
        "/search" => super::hosts::search(ctx, body, id).await,
        "/git" => super::hosts::git(ctx, body, id).await,
        "/wait" => super::hosts::wait(ctx, body, id).await,
        _ => Ok(Reply::new(
            404,
            json!({ "error": format!("no route {route}") }),
        )),
    }
}

/// `/run`, a check included: run.rs answers both (`WorkspaceCore.run`), so a check meets the same refusals
/// (a failed build, a program that exited) before the host's check (`RunHost::check`) is asked.
async fn run_or_check(ctx: &Arc<Ctx>, body: Value, id: Option<String>) -> Result<Reply> {
    let is_check = body.get("check").and_then(Value::as_bool) == Some(true);
    let handle = id.clone();
    let mut reply = super::hosts::run(ctx, body, id).await?;
    // Kept only when a check ran (its answer has `check`): a refusal before it is not a check's result.
    if is_check && reply.body.get("check").is_some() {
        super::checks::kept::keep(&ctx.paths.work, handle.as_deref(), &mut reply.body);
    }
    Ok(reply)
}

// ---------------------------------------------------------------------------------------
// The HTTP layer
// ---------------------------------------------------------------------------------------

pub(super) type Resp = Response<UnsyncBoxBody<Bytes, Infallible>>;

pub(super) fn json_response(status: u16, body: &Value) -> Resp {
    let mut response = Response::new(
        Full::new(Bytes::from(serde_json::to_vec(body).unwrap_or_default())).boxed_unsync(),
    );
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn empty(status: StatusCode) -> Resp {
    let mut response = Response::new(Full::new(Bytes::new()).boxed_unsync());
    *response.status_mut() = status;
    response
}

/// `/attach` (`answerHttp`): a relay saying it is here, held open as `application/x-ndjson`; the
/// lines of requests going up are written on it. The relay is gone when the stream is dropped.
pub(super) fn attach(ctx: &Arc<Ctx>) -> Resp {
    let attached = ctx.upward.attach();
    let lines = futures_util::stream::unfold(attached, |mut attached| async move {
        let line = attached.rx.recv().await?;
        Some((
            Ok::<_, Infallible>(Frame::data(Bytes::from(line))),
            attached,
        ))
    });
    let mut response = Response::new(StreamBody::new(lines).boxed_unsync());
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    response
}

/// The largest request body read: a plan with its variables, or an edit with a file's content, is far smaller. Without
/// a limit any caller could have the engine hold gigabytes in memory.
pub const MAX_BODY: usize = 32 << 20;

/// How many requests the `/v1` door has taken since the engine started, and how many of them it answered 404 "no
/// route". The older door is gone; `legacy` is said as nothing taken, for a reader that still prints it.
#[derive(Default)]
pub struct Doors {
    v1: std::sync::atomic::AtomicU64,
    v1_no_route: std::sync::atomic::AtomicU64,
}

impl Doors {
    /// `{ v1: { total, noRoute }, legacy: { total: 0, routes: {} } }`, as `GET /v1` says them.
    pub fn said(&self) -> Value {
        json!({
            "v1": { "total": self.v1.load(Ordering::Relaxed), "noRoute": self.v1_no_route.load(Ordering::Relaxed) },
            "legacy": { "total": 0, "routes": {} },
        })
    }

    pub(super) fn v1_taken(&self) {
        self.v1.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn v1_no_route(&self) {
        self.v1_no_route.fetch_add(1, Ordering::Relaxed);
    }
}

/// Who this engine is (`GET /v1`): its pid, its code's stamp, its sandbox and when it started.
pub(super) fn identity(ctx: &Ctx) -> Value {
    let identity = Identity {
        pid: ctx.pid,
        stamp: ctx.stamp.clone(),
        sandbox: ctx
            .sandbox
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default(),
        started_at: ctx.started_at.clone(),
    };
    serde_json::to_value(identity).unwrap_or_default()
}

/// One request on the socket (or the test TCP port): `/v1` to v1.rs; anything else is 404 with no body.
pub async fn respond<B>(ctx: Arc<Ctx>, request: Request<B>) -> Resp
where
    B: Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let path = request.uri().path();
    if path == "/v1" || path.starts_with("/v1/") {
        ctx.doors.v1_taken();
        return super::v1::respond(ctx, request).await;
    }
    empty(StatusCode::NOT_FOUND)
}

/// `GET /hold` on the router's port; everything else 404.
pub async fn respond_hold<B>(ctx: Arc<Ctx>, request: Request<B>) -> Resp
where
    B: Body,
{
    if request.method() != Method::GET || request.uri().path() != "/hold" {
        return empty(StatusCode::NOT_FOUND);
    }
    let query = request.uri().query().unwrap_or("").to_string();
    // `X-Railway-Wait: 0`.
    let no_wait = request
        .headers()
        .get("x-railway-wait")
        .and_then(|v| v.to_str().ok())
        == Some("0");
    let said = super::routes::hold_http(&ctx, &query, no_wait).await;
    let mut response = Response::new(Full::new(Bytes::from(said.body)).boxed_unsync());
    *response.status_mut() = StatusCode::from_u16(said.status).unwrap_or(StatusCode::OK);
    for (name, value) in said.headers {
        if let (Ok(name), Ok(value)) = (
            hyper::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// Binds the socket, removing a stale file that nothing answers on; mode 0600. Its directory is made private first
/// (`private_dir`): a socket in a directory another user can write could be bound by them first, or swapped.
pub fn bind_unix(path: &Path) -> Result<tokio::net::UnixListener> {
    if let Some(dir) = path.parent() {
        super::base::paths::private_dir(dir)?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            anyhow::bail!(
                "another daemon answers on {}: one daemon per workspace",
                path.display()
            );
        }
        // A file that could not be removed makes the bind below fail, with its own words.
        let _ = std::fs::remove_file(path);
    }
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("could not listen on {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("could not set the mode of {}", path.display()))?;
    Ok(listener)
}

/// Which listener a connection came in on: what it may ask.
#[derive(Clone, Copy)]
enum Door {
    /// The engine's socket: every route.
    Socket,
    /// `--port`, the loopback TCP port: every route, but nothing a web page sent.
    Loopback,
    /// The router's hold port: `GET /hold` only.
    Hold,
}

/// A request a web page could have sent to the loopback port: a browser marks a cross-site request with `Origin`,
/// and a name other than the loopback's in `Host` is DNS rebinding. Such a request could run commands on the host
/// (`/run`), so it is refused.
fn from_a_browser<B>(request: &Request<B>) -> bool {
    if request.headers().contains_key(hyper::header::ORIGIN) {
        return true;
    }
    let Some(host) = request.headers().get(hyper::header::HOST) else {
        return false;
    };
    let host = host.to_str().unwrap_or("").to_ascii_lowercase();
    let name = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => host
            .rsplit_once(':')
            .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
            .map_or(host.as_str(), |(name, _)| name),
    };
    !matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// One request on the loopback TCP port: [`respond`], unless a web page could have sent it (403).
pub async fn respond_loopback<B>(ctx: Arc<Ctx>, request: Request<B>) -> Resp
where
    B: Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if from_a_browser(&request) {
        return json_response(
            403,
            &json!({ "error": "the engine's port answers no request a web page sends (Origin, or a Host that is not the loopback)" }),
        );
    }
    respond(ctx, request).await
}

async fn serve_stream<S>(ctx: Arc<Ctx>, stream: S, door: Door)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |request| {
        let ctx = ctx.clone();
        async move {
            Ok::<_, Infallible>(match door {
                Door::Socket => respond(ctx, request).await,
                Door::Loopback => respond_loopback(ctx, request).await,
                Door::Hold => respond_hold(ctx, request).await,
            })
        }
    });
    let mut connection = hyper::server::conn::http1::Builder::new();
    connection
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEADER_WAIT);
    // A connection's own end (the caller hung up, a malformed request, headers too slow) concerns that caller only.
    let _ = connection
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

/// How long a connection may take to send a request's headers before it is closed: a caller that opens connections
/// and sends nothing (or a byte at a time) would otherwise hold them for ever.
#[cfg(not(test))]
const HEADER_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const HEADER_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// How many connections one listener serves at once; the next waits to be accepted until one ends. Far above what
/// the relays, the tools and the router's holds use together.
const MOST_CONNECTIONS: usize = 512;

/// How long a listener waits after a failed accept before it accepts again.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Serves a listener's connections, at most [`MOST_CONNECTIONS`] at once.
macro_rules! serve_listener {
    ($ctx:expr, $listener:expr, $door:expr) => {{
        let open = Arc::new(tokio::sync::Semaphore::new(MOST_CONNECTIONS));
        loop {
            // The semaphore is never closed: a permit always comes, once a connection ends.
            let Ok(permit) = open.clone().acquire_owned().await else {
                return;
            };
            match $listener.accept().await {
                Ok((stream, _)) => {
                    let ctx = $ctx.clone();
                    tokio::spawn(async move {
                        serve_stream(ctx, stream, $door).await;
                        drop(permit);
                    });
                }
                // Out of file descriptors (or another passing failure): accept fails at once until one is freed, so
                // the loop waits a moment instead of spinning a core.
                Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
            }
        }
    }};
}

pub async fn serve_unix(ctx: Arc<Ctx>, listener: tokio::net::UnixListener) {
    serve_listener!(ctx, listener, Door::Socket)
}

pub async fn serve_tcp(ctx: Arc<Ctx>, listener: tokio::net::TcpListener) {
    serve_listener!(ctx, listener, Door::Loopback)
}

pub async fn serve_hold(ctx: Arc<Ctx>, listener: tokio::net::TcpListener) {
    serve_listener!(ctx, listener, Door::Hold)
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicU32, time::Duration};

    use super::super::{testing, types::ReadyStep};
    use super::*;

    /// `route` asked of the handlers the `/v1` door calls, under the idempotency key `id`, with `body` as JSON (`{}`
    /// when it does not parse).
    async fn post(ctx: &Arc<Ctx>, route: &str, id: Option<&str>, body: &str) -> (u16, Value, ()) {
        let body = serde_json::from_str::<Value>(body).unwrap_or_else(|_| json!({}));
        let reply = handle(ctx, route.to_string(), body, id.map(str::to_string)).await;
        (reply.status, reply.body, ())
    }

    #[test]
    fn safe_key_is_the_reference_rule() {
        assert_eq!(safe_key("abc-1.2:3_x").as_deref(), Some("abc-1_2_3_x"));
        assert_eq!(safe_key(""), None);
        assert_eq!(
            safe_key(&"a".repeat(120)).as_deref(),
            Some(&*"a".repeat(120))
        );
        assert_eq!(safe_key(&"a".repeat(121)), None);
        assert_eq!(safe_key("a/b"), None);
        assert_eq!(safe_key("a b"), None);
        assert_eq!(safe_key("é"), None);
    }

    // A relay holds /attach; a
    // request posted to /up is written on it as one line; /up/reply settles it.
    #[tokio::test]
    async fn attach_carries_what_goes_up_and_up_reply_answers_it() {
        let (_dir, ctx) = testing::ctx();
        let response = attach(&ctx);
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/x-ndjson");
        let mut stream = response.into_body();
        let asking = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                post(
                    &ctx,
                    "/up",
                    Some("h1"),
                    r#"{"route":"/hello","body":{"n":1}}"#,
                )
                .await
            })
        };
        // One JSON line, as the server reads it: `up` (the id), `route`, `body`.
        let line = stream.frame().await.unwrap().unwrap().into_data().unwrap();
        let line: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(
            line,
            json!({ "up": "h1", "route": "/hello", "body": { "n": 1 } })
        );
        let (status, taken, _) = post(
            &ctx,
            "/up/reply",
            None,
            r#"{"up":"h1","status":200,"reply":{"ok":true}}"#,
        )
        .await;
        assert_eq!((status, taken["taken"].clone()), (200, json!(true)));
        let (status, reply, _) = asking.await.unwrap();
        assert_eq!((status, reply["ok"].clone()), (200, json!(true)));
        drop(stream);
        let (status, reply, _) = post(&ctx, "/up", None, r#"{"route":"/x"}"#).await;
        assert_eq!((status, reply["noClient"].clone()), (503, json!(true)));
    }

    // A caller that gives up cancels nothing it asked for: the request is carried out to its end after the caller's
    // connection is gone (found live: an up asked during a down in flight was dropped with its caller).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_caller_that_gives_up_cancels_nothing() {
        let (_dir, ctx) = testing::ctx();
        let root = &ctx.paths.project;
        let (started, go, mark) = (
            root.join("started"),
            root.join("go"),
            root.join("carried-out"),
        );
        let command = format!(
            "touch {}; while [ ! -e {} ]; do sleep 0.05; done; touch {}",
            started.display(),
            go.display(),
            mark.display()
        );
        let request = Request::builder()
            .method("POST")
            .uri("/v1/runs")
            .body(Full::new(Bytes::from(
                json!({ "command": command }).to_string(),
            )))
            .unwrap();
        let caller = tokio::spawn(respond(ctx.clone(), request));
        let appears = |path: std::path::PathBuf| async move {
            for _ in 0..400 {
                if path.exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            false
        };
        assert!(appears(started).await, "the run began");
        // The caller gives up while the run is still going: its answer is dropped.
        caller.abort();
        std::fs::write(&go, "").unwrap();
        assert!(appears(mark).await, "the run was carried out to its end");
    }

    // Without this check on the loopback port (`--port`), any web page could send a no-preflight POST (or rebind a
    // name to 127.0.0.1) and run commands on the host through /run.
    #[tokio::test]
    async fn the_loopback_port_answers_no_request_a_web_page_sent() {
        let (_dir, ctx) = testing::ctx();
        let asked = |headers: &[(&str, &str)]| {
            let mut builder = Request::builder().method("GET").uri("/v1");
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            builder.body(Full::new(Bytes::new())).unwrap()
        };
        let status = |request| {
            let ctx = ctx.clone();
            async move { respond_loopback(ctx, request).await.status().as_u16() }
        };
        assert_eq!(
            status(asked(&[("origin", "https://example.com")])).await,
            403
        );
        assert_eq!(
            status(asked(&[("host", "rebound.example.com:4000")])).await,
            403
        );
        assert_eq!(status(asked(&[("host", "127.0.0.1:4000")])).await, 200);
        assert_eq!(status(asked(&[("host", "localhost")])).await, 200);
        assert_eq!(status(asked(&[])).await, 200);
    }

    // A body read whole whatever its size would let any caller exhaust the engine's memory.
    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_unread() {
        let (_dir, ctx) = testing::ctx();
        let request = Request::builder()
            .method("POST")
            .uri("/v1/runs")
            .header("idempotency-key", "big1")
            .body(Full::new(Bytes::from(" ".repeat(MAX_BODY + 1))))
            .unwrap();
        assert_eq!(respond(ctx.clone(), request).await.status(), 413);
        assert!(!ctx.paths.work.join("replies/big1.json").exists());
    }

    // A connection that never finishes its headers, held open for ever, would let a caller pin the engine's file
    // descriptors and tasks one slow connection at a time.
    #[tokio::test]
    async fn a_connection_that_does_not_finish_its_headers_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_dir, ctx) = testing::ctx();
        let sock_dir = tempfile::Builder::new()
            .prefix("rl")
            .tempdir_in("/tmp")
            .unwrap();
        let path = sock_dir.path().join("d.sock");
        let server = tokio::spawn(serve_unix(ctx, bind_unix(&path).unwrap()));
        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        stream.write_all(b"GET /v1 HTTP/1.1\r\n").await.unwrap();
        let mut rest = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "the engine closed the connection");
        server.abort();
    }

    #[tokio::test]
    async fn unknown_route_is_404_and_not_kept() {
        let (_dir, ctx) = testing::ctx();
        // 404 is what the server reads as "the engine is older than this tool".
        let (status, _, _) = post(&ctx, "/nope", Some("n1"), "not json").await;
        assert_eq!(status, 404);
        assert!(
            !ctx.paths.work.join("replies/n1.json").exists(),
            "404 is not kept"
        );
    }

    #[tokio::test]
    async fn the_guard_refuses_below_ready_while_preparing_or_failed() {
        let (_dir, ctx) = testing::ctx();
        ctx.lock.send_replace(LockState::Preparing);
        let (status, body, _) = post(&ctx, "/read", Some("g1"), r#"{"files":[]}"#).await;
        // 503 is what the server says as "not ready"; the error names the step.
        assert_eq!(status, 503);
        assert!(body["error"].as_str().unwrap().contains("step 0"));
        assert_eq!(body["lock"], json!("preparing"));
        assert!(body["where"].is_object());
        assert!(
            !ctx.paths.work.join("replies/g1.json").exists(),
            "503 is not kept"
        );
        // An unknown route behind the guard is 503 too.
        let (status, _, _) = post(&ctx, "/nope", None, "").await;
        assert_eq!(status, 503);
        // /state is served in any lock state.
        let (status, body, _) = post(&ctx, "/state", None, "").await;
        assert_eq!((status, body["lock"].clone()), (200, json!("preparing")));

        ctx.lock.send_replace(LockState::Failed);
        *ctx.step.lock().unwrap() = Some(ReadyStep {
            n: 4,
            what: "git status".into(),
            reason: Some("HEAD does not resolve".into()),
            damaged: None,
            since: None,
            tries: None,
            said: None,
        });
        let (status, body, _) = post(&ctx, "/run", None, r#"{"command":"ls"}"#).await;
        assert_eq!(status, 503);
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("step 4") && error.contains("HEAD does not resolve"),
            "{error}"
        );
    }

    // The server says "being made ready, and for how long" on a 503 whose error matches /^not ready: step \d/.
    // Pinned as it matches it.
    #[tokio::test]
    async fn not_ready_is_said_in_the_words_the_client_matches() {
        let (_dir, ctx) = testing::ctx();
        ctx.lock.send_replace(LockState::Preparing);
        let (_, body, _) = post(&ctx, "/read", None, r#"{"files":[]}"#).await;
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .starts_with("not ready: step 0"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn edit_and_run_wait_out_a_seal_then_423_and_closing_is_at_once() {
        let (_dir, ctx) = testing::ctx();
        // Build a context with a short seal wait.
        let ctx = Arc::new(Ctx {
            sealed_wait: Duration::from_secs(1),
            ..Arc::try_unwrap(ctx).ok().expect("sole owner")
        });
        ctx.lock.send_replace(LockState::Sealed);
        let (status, body, _) = post(&ctx, "/edit", Some("e1"), r#"{"operations":[]}"#).await;
        assert_eq!(status, 423);
        assert_eq!(body["lock"], json!("sealed"));
        assert_eq!(body["ok"], json!(false));
        assert!(
            !ctx.paths.work.join("replies/e1.json").exists(),
            "423 is not kept"
        );
        assert!(
            !ctx.paths.work.join("began/e1").exists(),
            "the marker goes with the answer"
        );

        ctx.lock.send_replace(LockState::Closing);
        let (status, _, _) = post(&ctx, "/run", None, r#"{"command":"ls"}"#).await;
        assert_eq!(status, 423);

        // A seal lifted inside the wait lets the request through: lifted once the gate is waiting on the lock.
        ctx.lock.send_replace(LockState::Sealed);
        let lifter = ctx.clone();
        tokio::spawn(async move {
            while lifter.lock.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            lifter.lock.send_replace(LockState::Open);
        });
        let (status, _, _) = post(&ctx, "/edit", None, r#"{"operations":[]}"#).await;
        assert_eq!(status, 200, "the seal lifted inside the wait");
    }

    fn counted(
        count: &Arc<AtomicU32>,
        status: u16,
        delay_ms: u64,
    ) -> impl Future<Output = Reply> + Send + 'static {
        let count = count.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let n = count.fetch_add(1, Ordering::SeqCst) + 1;
            Reply::ok(json!({ "n": n, "status": status })).with_status(status)
        }
    }

    impl Reply {
        fn with_status(mut self, status: u16) -> Self {
            self.status = status;
            self
        }
    }

    #[tokio::test]
    async fn a_kept_reply_is_served_again_and_a_repeat_in_flight_joins_the_first() {
        let (_dir, ctx) = testing::ctx();
        let count = Arc::new(AtomicU32::new(0));
        let first = ReplyCache::handle(&ctx, "k1".into(), "/run", false, counted(&count, 200, 80));
        let second = ReplyCache::handle(&ctx, "k1".into(), "/run", false, counted(&count, 200, 0));
        let (a, b) = tokio::join!(first, second);
        assert_eq!(a, b);
        assert_eq!(count.load(Ordering::SeqCst), 1, "carried out once");
        let file = ctx.paths.work.join("replies/k1.json");
        let kept: KeptReply =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(kept.status, 200);
        assert_eq!(kept.reply, json!({ "n": 1, "status": 200 }));
        // Asked again later: from the disk, not carried out.
        let again =
            ReplyCache::handle(&ctx, "k1".into(), "/edit", true, counted(&count, 200, 0)).await;
        assert_eq!(again, a, "kept by id, not per route");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn not_kept_statuses_run_again() {
        let (_dir, ctx) = testing::ctx();
        let count = Arc::new(AtomicU32::new(0));
        for status in NOT_KEPT {
            let key = format!("s{status}");
            ReplyCache::handle(&ctx, key.clone(), "/run", false, counted(&count, status, 0)).await;
            ReplyCache::handle(&ctx, key, "/run", false, counted(&count, status, 0)).await;
        }
        assert_eq!(count.load(Ordering::SeqCst), 8);
        let count = Arc::new(AtomicU32::new(0));
        ReplyCache::handle(&ctx, "s500".into(), "/run", false, counted(&count, 500, 0)).await;
        ReplyCache::handle(&ctx, "s500".into(), "/run", false, counted(&count, 500, 0)).await;
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "a 500 may have done something: kept"
        );
    }

    #[tokio::test]
    async fn a_began_marker_without_a_reply_is_409_and_not_carried_out() {
        let (_dir, ctx) = testing::ctx();
        let count = Arc::new(AtomicU32::new(0));
        std::fs::create_dir_all(ctx.paths.work.join("began")).unwrap();
        std::fs::write(ctx.paths.work.join("began/b1"), "/edit").unwrap();
        let reply =
            ReplyCache::handle(&ctx, "b1".into(), "/edit", true, counted(&count, 200, 0)).await;
        assert_eq!(reply.status, 409);
        assert_eq!(reply.body["interrupted"], json!(true));
        assert_eq!(reply.body["error"], json!(INTERRUPTED));
        assert!(reply.body["where"].is_object());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        // A route that is not a change ignores the marker.
        let reply =
            ReplyCache::handle(&ctx, "b1".into(), "/read", false, counted(&count, 200, 0)).await;
        assert_eq!(reply.status, 200);
        // The marker is written while a change is carried out and removed after.
        let ctx2 = ctx.clone();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let flying = tokio::spawn(async move {
            ReplyCache::handle(&ctx2, "b2".into(), "/edit", true, async move {
                let _ = finished.await;
                Reply::ok(json!({}))
            })
            .await
        });
        while !ctx.paths.work.join("began/b2").exists() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            std::fs::read_to_string(ctx.paths.work.join("began/b2")).unwrap(),
            "/edit"
        );
        finish.send(()).unwrap();
        flying.await.unwrap();
        assert!(!ctx.paths.work.join("began/b2").exists());
    }

    #[tokio::test]
    async fn the_route_decides_whether_the_marker_applies() {
        let (_dir, ctx) = testing::ctx();
        std::fs::create_dir_all(ctx.paths.work.join("began")).unwrap();
        for key in ["r1", "r2", "r3"] {
            std::fs::write(ctx.paths.work.join("began").join(key), "/run").unwrap();
        }
        let (status, _, _) = post(&ctx, "/run", Some("r1"), r#"{"command":"ls"}"#).await;
        assert_eq!(status, 409, "a run with no name and no once");
        let (status, _, _) = post(&ctx, "/run", Some("r2"), r#"{"command":"ls","name":"x"}"#).await;
        assert_ne!(status, 409, "a named run is not a change");
        let (status, _, _) = post(&ctx, "/run", Some("r3"), r#"{"command":"ls","once":"m"}"#).await;
        assert_ne!(status, 409, "a once run is not a change");
    }

    #[tokio::test]
    async fn under_a_quiet_seal_replies_stay_off_the_disk_until_the_unseal() {
        let (_dir, ctx) = testing::ctx();
        let count = Arc::new(AtomicU32::new(0));
        ctx.lock.send_replace(LockState::Sealed);
        let first =
            ReplyCache::handle(&ctx, "q1".into(), "/state", false, counted(&count, 200, 0)).await;
        let quiet = ctx.paths.quiet.clone().unwrap().join("replies/q1.json");
        assert!(quiet.exists());
        assert!(!ctx.paths.work.join("replies/q1.json").exists());
        let again =
            ReplyCache::handle(&ctx, "q1".into(), "/state", false, counted(&count, 200, 0)).await;
        assert_eq!((again, count.load(Ordering::SeqCst)), (first.clone(), 1));
        ctx.lock.send_replace(LockState::Open);
        ctx.replies.write_held();
        assert!(ctx.paths.work.join("replies/q1.json").exists());
        let again =
            ReplyCache::handle(&ctx, "q1".into(), "/state", false, counted(&count, 200, 0)).await;
        assert_eq!((again, count.load(Ordering::SeqCst)), (first, 1));
    }

    // ---- the listeners (once listener.rs) ----

    use crate::commands::sandbox_daemon::lifecycle;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    // The socket path is unlinked whatever it was, then listened on, then
    // chmod 0600. A copied disk's socket file is what that unlink is for.
    #[tokio::test]
    async fn a_copied_disks_socket_file_is_replaced_and_the_new_one_is_0600() {
        let tmp = tempfile::Builder::new()
            .prefix("rl")
            .tempdir_in("/tmp")
            .unwrap();
        let path = tmp.path().join("d.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        // A child forked by a parallel test may hold the listening fd until its exec closes it.
        for _ in 0..200 {
            if std::os::unix::net::UnixStream::connect(&path).is_err() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let listener = bind_unix(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        let client = tokio::net::UnixStream::connect(&path);
        let (accepted, connected) = tokio::join!(listener.accept(), client);
        assert!(accepted.is_ok() && connected.is_ok());
        // A socket something answers on is another daemon's: left alone.
        assert!(bind_unix(&path).is_err());
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    // A socket in a directory another user may write can be bound by them first (the engine then
    // refuses to start, and clients talk to theirs) or swapped. The engine's own socket directory is private, and a
    // socket is never bound in a directory others may write.
    #[tokio::test]
    async fn the_socket_lives_in_a_directory_only_its_user_may_enter() {
        let tmp = tempfile::Builder::new()
            .prefix("rl")
            .tempdir_in("/tmp")
            .unwrap();
        let open = tmp.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(bind_unix(&open.join("d.sock")).is_err());
        assert!(!open.join("d.sock").exists());

        let socket = crate::commands::sandbox_daemon::base::paths::socket_path(tmp.path(), 4242);
        let dir = socket.parent().unwrap();
        assert_ne!(
            dir,
            std::env::temp_dir().as_path(),
            "not the shared temp directory"
        );
        let _listener = bind_unix(&socket).unwrap();
        assert_eq!(mode(dir), 0o700);
        std::fs::remove_file(&socket).unwrap();
    }

    #[test]
    fn the_hold_port_is_kept_in_its_file() {
        let (_tmp, ctx) = testing::ctx();
        let port = lifecycle::bind_hold(&ctx.paths.state, None).unwrap().port;
        assert!(port > 1023);
        let file = ctx.paths.state.join("hold-port");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{port}\n"));
        assert_eq!(mode(&file), 0o600);
        // A fork's file is reused as it is.
        std::fs::write(&file, "40123\n").unwrap();
        assert_eq!(
            lifecycle::bind_hold(&ctx.paths.state, None).unwrap().port,
            40123
        );
    }
}
