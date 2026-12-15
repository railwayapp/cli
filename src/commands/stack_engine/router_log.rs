//! The router's access log, read as it is written, and the router's generation files.
//!
//! What differs, said plainly:
//! - The moments the core knows directly are read here from what the daemon publishes: a generation applied is seen
//!   by its number changing (asked every 50 ms), which is when the errors of the version before are dropped
//!   (`appliedAt`); the stack said up is an apply of this daemon's stack that ended well (`upSince`).
//! - `reloadedHeld` (a held request passed on a dev server's own reload is not stale) is the lifecycle's
//!   (lifecycle/hold.rs `reloaded_held`), read for each line by its service ([`RouterLog::observe_with`]).
//! - Each service's own generation (`readyAt`, the hold's per-service release) is the applied one.

use super::base::lock::LockAnyway;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use super::base::clock::{iso, now_ms};
use super::compose::{
    self, GENERATION_DIR, ROUTER_KEY, ROUTER_MARK_LOGGER, ROUTER_MARK_PATH, RouterLogEntry,
};
use super::state::Status;

/// One line of the log, as the core takes it: a request to `service` through its held site (`local`) or its public
/// one.
#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    pub service: String,
    pub local: bool,
    pub entry: RouterLogEntry,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Counts {
    local: u64,
    public_held: u64,
    public_unheld: u64,
    stale: u64,
    unheld_while_pending: u64,
    daemon_gone: u64,
    stale_samples: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    service: String,
    method: String,
    path: String,
    status: u16,
    count: u64,
    last_at: i64,
}

#[derive(Debug, Default)]
struct St {
    counts: Counts,
    errors: BTreeMap<String, Row>,
    applied: u64,
    applied_at: i64,
    /// Generations raised: (generation, when, the services it rebuilds; `None`: every one).
    raised: VecDeque<(u64, i64, Option<Vec<String>>)>,
    up_since: i64,
}

/// The core's half of the router's log for one daemon.
#[derive(Default)]
pub struct RouterLog {
    st: Mutex<St>,
    marks: Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    counter: AtomicU64,
}

impl RouterLog {
    /// A line of the router's log seen, with what `reloadedHeld` says of the line's service: the generation its dev
    /// server was seen to reload under a hold, and when.
    pub fn observe_with(&self, seen: &Observed, reloaded: Option<(u64, i64)>) {
        let entry = &seen.entry;
        // The hold's own refusal is not the service answering.
        if entry.refused == Some(true) {
            return;
        }
        let mut st = self.st.lock_anyway();
        let held = seen.local || entry.held == Some(true);
        if seen.local {
            st.counts.local += 1;
        } else if held {
            st.counts.public_held += 1;
        } else {
            st.counts.public_unheld += 1;
        }
        if entry.daemon_gone == Some(true) {
            st.counts.daemon_gone += 1;
        }
        // By design, not a fault: a browser was served the running version while a newer one was on its way.
        if !held && entry.pending.is_some() {
            st.counts.unheld_while_pending += 1;
        }
        if entry.status >= 500 && entry.answered >= st.applied_at {
            let key = format!(
                "{} {} {} {}",
                seen.service, entry.method, entry.path, entry.status
            );
            let row = st.errors.entry(key).or_insert_with(|| Row {
                service: seen.service.clone(),
                method: entry.method.clone(),
                path: entry.path.clone(),
                status: entry.status as u16,
                count: 0,
                last_at: 0,
            });
            row.count += 1;
            row.last_at = row.last_at.max(entry.answered);
            // Bounded: the routes with the most errors are the ones worth saying.
            if st.errors.len() > 200
                && let Some(least) = st
                    .errors
                    .iter()
                    .min_by_key(|(_, r)| r.count)
                    .map(|(k, _)| k.clone())
            {
                st.errors.remove(&least);
            }
        }
        // A stale read: a held request answered under a generation older than one raised, for its service, before it
        // arrived.
        if let (true, None | Some(false), Some(generation)) =
            (held, entry.daemon_gone, entry.generation)
        {
            let needed = st
                .raised
                .iter()
                .filter(|(_, at, services)| {
                    *at <= entry.arrived
                        && services.as_ref().is_none_or(|s| s.contains(&seen.service))
                })
                .map(|(g, _, _)| *g)
                .max()
                .unwrap_or(0);
            // Not stale: passed on the service's own reload of that generation, seen under a hold before it was
            // answered (a public site's label is the daemon's file, which is not written until the hold lifts).
            let passed_on_reload =
                reloaded.is_some_and(|(g, at)| g >= needed && at <= entry.answered);
            if (generation as u64) < needed && !passed_on_reload {
                st.counts.stale += 1;
                if st.counts.stale_samples.len() < 10 {
                    let sample = format!(
                        "{} {}{} answered by generation {}; generation {} was raised before it arrived",
                        entry.method, seen.service, entry.path, generation, needed
                    );
                    st.counts.stale_samples.push(sample);
                }
            }
        }
    }

    /// A mark through the log (`observe({ mark })`): wakes whoever waits for it.
    pub fn marked(&self, token: &str) {
        if let Some(waiting) = self.marks.lock_anyway().remove(token) {
            let _ = waiting.send(());
        }
    }

    /// The watcher raised a generation (`onGeneration`'s `raised`), with the services it rebuilds.
    pub fn raised(&self, generation: u64, services: Option<Vec<String>>) {
        let mut st = self.st.lock_anyway();
        st.raised.push_back((generation, now_ms(), services));
        if st.raised.len() > 500 {
            st.raised.pop_front();
        }
    }

    /// A newer generation went live: what the router saw of the version before is not this version's.
    pub fn applied(&self, generation: u64) {
        let mut st = self.st.lock_anyway();
        if generation > st.applied {
            st.errors.clear();
            st.applied_at = now_ms();
            st.applied = generation;
        }
    }

    /// The stack was said up (`upSince`).
    pub fn stack_up(&self) {
        self.st.lock_anyway().up_since = now_ms();
    }

    /// `/state.router`.
    pub fn counts(&self) -> Value {
        let st = self.st.lock_anyway();
        let c = &st.counts;
        let mut out = serde_json::Map::new();
        out.insert("local".into(), json!(c.local));
        out.insert("publicHeld".into(), json!(c.public_held));
        out.insert("publicUnheld".into(), json!(c.public_unheld));
        out.insert("stale".into(), json!(c.stale));
        out.insert("unheldWhilePending".into(), json!(c.unheld_while_pending));
        if c.daemon_gone != 0 {
            out.insert("daemonGone".into(), json!(c.daemon_gone));
        }
        if !c.stale_samples.is_empty() {
            out.insert("staleSamples".into(), json!(c.stale_samples));
        }
        out.insert(
            "errors".into(),
            json!(st.errors.values().map(|r| r.count).sum::<u64>()),
        );
        Value::Object(out)
    }

    /// `seen`, after the log is drained. `passed_at`: the last passing check's time; `down`: the workload is down now
    /// (no `readyAt` then).
    pub fn seen(&self, passed_at: Option<i64>, down: bool) -> Value {
        let st = self.st.lock_anyway();
        let ready = if down { 0 } else { st.up_since };
        let mut rows: Vec<&Row> = st.errors.values().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.count));
        let errors: Vec<Value> = rows
            .into_iter()
            .take(20)
            .map(|r| {
                let mut row = serde_json::Map::new();
                row.insert("service".into(), json!(r.service));
                row.insert("method".into(), json!(r.method));
                row.insert("path".into(), json!(r.path));
                row.insert("status".into(), json!(r.status));
                row.insert("count".into(), json!(r.count));
                row.insert("lastAt".into(), json!(iso(r.last_at)));
                if passed_at.is_some_and(|p| p > 0 && r.last_at <= p) {
                    row.insert("beforeLastPass".into(), json!(true));
                }
                if ready > 0 && r.last_at <= ready {
                    row.insert("beforeReady".into(), json!(true));
                }
                Value::Object(row)
            })
            .collect();
        let mut out = serde_json::Map::new();
        out.insert("generation".into(), json!(st.applied));
        if ready > 0 {
            out.insert("readyAt".into(), json!(iso(ready)));
        }
        out.insert("errors".into(), Value::Array(errors));
        Value::Object(out)
    }

    /// `drained`: a request to the router's last site, whose log line says that everything the router answered
    /// before it has been read; a second at most.
    pub async fn drained(&self, router_port: u32) {
        use tokio::io::AsyncWriteExt;
        // Nothing listens on the router's port (no router running): there is no log to drain, and nothing waits.
        let Ok(Ok(mut socket)) = tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", router_port as u16)),
        )
        .await
        else {
            return;
        };
        let token = format!(
            "{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::SeqCst) + 1
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.marks.lock_anyway().insert(token.clone(), tx);
        let request = format!(
            "GET {ROUTER_MARK_PATH}{token} HTTP/1.1\r\nHost: railway-mark.invalid\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(request.as_bytes()).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), rx).await;
        self.marks.lock_anyway().remove(&token);
    }
}

/// Which logger is which route: `railway_local_<key>` and `railway_public_<key>` for each routed service.
pub fn loggers(routes: &[String]) -> HashMap<String, (String, bool)> {
    let mut out = HashMap::new();
    for upstream in routes {
        out.insert(
            compose::router_log_name("local", upstream),
            (upstream.clone(), true),
        );
        out.insert(
            compose::router_log_name("public", upstream),
            (upstream.clone(), false),
        );
    }
    out
}

/// One line of the router's output, as the core takes it. `Err(token)`: a mark.
pub fn read_line(
    line: &str,
    loggers: &HashMap<String, (String, bool)>,
) -> Option<Result<Observed, String>> {
    let entry = compose::parse_router_log(line)?;
    if entry.logger == ROUTER_MARK_LOGGER {
        return entry
            .path
            .strip_prefix(ROUTER_MARK_PATH)
            .map(|token| Err(token.to_string()));
    }
    let (service, local) = loggers.get(&entry.logger)?.clone();
    Some(Ok(Observed {
        service,
        local,
        entry,
    }))
}

/// `publish`: the router's generation files. Each routed service's file says the generation THAT service is at
/// (`Math.max(applied, services[upstream])`: ahead of `applied` while the rest of a generation is still starting);
/// `routes` pairs each upstream with it (`state::live_of`).
pub fn publish(
    state_dir: &std::path::Path,
    applied: u64,
    pending: Option<u64>,
    routes: &[(String, u64)],
) {
    let dir = state_dir.join(GENERATION_DIR);
    // Each file is written beside itself and renamed over its name, so a link planted there is replaced, never
    // followed. Best effort, as before: the next publish writes them again. 0644: the router's container reads them.
    let write = |name: &str, text: String| {
        let _ = super::base::file::write_atomic_if_changed(&dir.join(name), text, 0o644);
    };
    write("applied", applied.to_string());
    for (upstream, at) in routes {
        write(
            &compose::service_generation_file(upstream),
            applied.max(*at).to_string(),
        );
    }
    match pending {
        Some(pending) => write("pending", pending.to_string()),
        None => {
            // Absent already is as good as removed.
            let _ = std::fs::remove_file(dir.join("pending"));
        }
    }
}

/// What was last written to each daemon's generation files: (applied, pending, each routed service's generation).
type Published = (u64, Option<u64>, Vec<(String, u64)>);

static PUBLISHED: LazyLock<Mutex<HashMap<PathBuf, Published>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The router's generation files, written NOW from what the daemon knows now.
///
/// One lock around reading and writing, for every caller (the hold, the watcher, the apply, the backstop poller):
/// whoever writes last read the state last, so the files never go back to an older word. Nothing is written when
/// nothing changed.
pub fn publish_now(status: &Status) {
    let mut published = PUBLISHED.lock_anyway();
    let lifecycle = status.host.lifecycle();
    let applied = lifecycle
        .as_ref()
        .map(|core| core.applied())
        .unwrap_or(0)
        .max(status.dev.applied.load(Ordering::SeqCst));
    let generation = lifecycle
        .as_ref()
        .map(|core| core.generation())
        .unwrap_or(0)
        .max(status.dev.generation.load(Ordering::SeqCst));
    let routes: Vec<(String, u64)> = routes_of(status)
        .map(|r| r.0)
        .unwrap_or_default()
        .into_iter()
        .map(|upstream| {
            let at = super::state::live_of(status, &upstream);
            (upstream, at)
        })
        .collect();
    let pending = (generation > applied).then_some(generation);
    let now = (applied, pending, routes);
    if published.get(&status.paths.state) != Some(&now) {
        publish(&status.paths.state, now.0, now.1, &now.2);
        published.insert(status.paths.state.clone(), now);
    }
}

static LOGS: LazyLock<Mutex<HashMap<PathBuf, Arc<RouterLog>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The router's log of this daemon.
pub fn of(status: &Status) -> Arc<RouterLog> {
    LOGS.lock_anyway()
        .entry(status.paths.state.clone())
        .or_default()
        .clone()
}

/// The routed services of the plan in use, and its router's port and Compose project.
fn routes_of(status: &Status) -> Option<(Vec<String>, u32, String)> {
    // Never planned again here: every held request publishes.
    let plan = status.applied_plan.plan_cached()?;
    let mut routes: Vec<String> = plan
        .router
        .routes
        .iter()
        .map(|r| r.upstream.clone())
        .collect();
    routes.sort();
    routes.dedup();
    Some((routes, u32::from(plan.router.port), plan.slug.clone()))
}

/// `seen` for `/wait` and `/run`: the log drained through the router, then the rows.
pub async fn seen_now(status: &Status) -> Option<Value> {
    let (_, port, _) = routes_of(status)?;
    let log = of(status);
    log.drained(port).await;
    let passed_at = status.checks.verified.verified().and_then(|v| {
        v.get("at")
            .and_then(Value::as_str)
            .and_then(super::base::clock::ms_of)
    });
    let down = status.host.lifecycle().is_some_and(|core| core.st().down);
    Some(log.seen(passed_at, down))
}

/// Starts the follower (the router's container, followed as it is written; asked again a second after its output
/// ends) and the publisher of the router's generation files. Needs a tokio runtime.
pub fn start(status: &Arc<Status>) {
    let weak = Arc::downgrade(status);
    tokio::spawn(async move {
        loop {
            let Some(status) = weak.upgrade() else { return };
            let Some((routes, _, slug)) = routes_of(&status) else {
                drop(status);
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let log = of(&status);
            let loggers = loggers(&routes);
            let container = format!("{slug}-{ROUTER_KEY}-1");
            drop(status);
            let spawned = super::docker::exec::stream(
                "docker",
                &["logs", "--follow", "--since", "0s", &container],
            )
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();
            if let Ok(mut child) = spawned {
                let (out, err) = (child.stdout.take(), child.stderr.take());
                let read = |pipe: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
                            log: Arc<RouterLog>,
                            loggers: HashMap<String, (String, bool)>,
                            _weak: std::sync::Weak<Status>| async move {
                    let Some(pipe) = pipe else { return };
                    let mut lines = BufReader::new(pipe).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        match read_line(&line, &loggers) {
                            Some(Ok(seen)) => log.observe_with(&seen, None),
                            Some(Err(token)) => log.marked(&token),
                            None => {}
                        }
                    }
                };
                let out: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> =
                    out.map(|o| Box::new(o) as _);
                let err: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> =
                    err.map(|e| Box::new(e) as _);
                futures_util::future::join(
                    read(out, log.clone(), loggers.clone(), weak.clone()),
                    read(err, log, loggers, weak.clone()),
                )
                .await;
                let _ = child.wait().await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    let weak = Arc::downgrade(status);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let Some(status) = weak.upgrade() else { return };
            of(&status).applied(status.dev.applied.load(Ordering::SeqCst));
            publish_now(&status);
        }
    });
}

#[cfg(test)]
mod tests;
