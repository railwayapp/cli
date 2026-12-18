//! The state feed: the documents the dashboard and the card read, as static files under the
//! state directory that the router (Caddy) serves; and the task that keeps them current.
//!
//! | Document | File under `S/` | Mode |
//! |---|---|---|
//! | Public state | `router/site/_railway/state.json` | 0644 |
//! | Full state | `router/full/state.json` | 0600 |
//! | Public changes | `router/site/_railway/changes.json` | 0644 |
//! | Full changes | `router/full/changes.json` | 0600 |
//!
//! The hand-over. The refresher knows nothing of the plan: it renders from `S/feed.json`, the
//! record `publish` writes at every `up` (`{ doc, phase, facts, secrets, upPid?, routes?,
//! router? }`, where `doc` is `describe(plan)`), and from what Docker and the files beside it say.
//! Whoever brings the stack up (`/plan/up`) writes that record (`write_private`) and starts or
//! keeps a `Refresher`. `describe` and `publish` themselves are plan-shaped and are not here.
//!
//! The documents are typed ([`StateDoc`], [`PublicDoc`], in `feed/doc.rs`) and written through serde; readers read
//! them by key.
//!
//! `changesOf` / `refreshChanges` (the changes document made from git) are in `feed/changes.rs`; the guard's state
//! is taken as a `GuardFn` (read from the kernel's table by the caller); `describe`/`publish` are in publish.rs.
//!
//! Files this area reads (records, documents, logs, Docker's and git's output) are optional: one that is absent, cannot
//! be read or does not parse is read as none (`.ok()`), and what is said is what could be read.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regex::Regex;
use std::sync::LazyLock;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::base::clock::{iso, ms_of, now_ms};
use super::base::file::write_atomic_if_changed;
use super::base::file::{modified_ms, read_json};
use super::base::js::{len16, number_string, slice16};
use super::base::lock::LockAnyway;
use super::base::pattern::compile;
use super::docker::{Container, ContainerEvent, PS_FORMAT, container_rows, parse_container_event};
use super::names::{RELATED_FILE, UNHEALTHY_FILE};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const FEED_FILE: &str = "router/site/_railway/state.json";
pub const FULL_FEED_FILE: &str = "router/full/state.json";
pub const CHANGES_FILE: &str = "router/site/_railway/changes.json";
/// The kind of the state documents.
pub const STATE_KIND: &str = "railway.state";
/// The kind of the changes documents.
pub const CHANGES_KIND: &str = "railway.changes";

/// A changes document by its kind.
pub fn is_changes_kind(kind: Option<&str>) -> bool {
    kind == Some(CHANGES_KIND)
}
pub const FULL_CHANGES_FILE: &str = "router/full/changes.json";
pub const FULL_FEED_DIR: &str = "router/full";
pub use super::names::PRIVATE_FILE;
pub const PID_FILE: &str = "feed.pid";
pub const PROBES_FILE: &str = "probes.json";
pub const MACHINE_FILE: &str = "machine.json";
pub const EVENTS_FILE: &str = "events.ndjson";
pub const ROUTER_KEY: &str = "railway-router";
pub const STORAGE_KEY: &str = "railway-storage";
pub const AS_IS_HEADER: &str = "X-Railway-Headers";
pub const AS_IS_VALUE: &str = "app";

pub const SAID_FRESH_MS: i64 = 6000;
pub const CRASH_FRESH_MS: i64 = 30_000;
pub const LAST_LINES_COUNT: usize = 60;
pub const LAST_LINES_CHARS: usize = 400;
const DEV_FAILED: &str = "dev-server-failed";
const INTERVAL_MS: u64 = 2500;
const RENDER_GAP_MS: u64 = 250;
const GUARD_EVERY_MS: u64 = 5000;
const REST_AFTER_MS: u64 = 20_000;
const REST_EVERY_MS: u64 = 30_000;
pub const REST_TICK_MS: u64 = 10_000;
const PROBE_FRESH_MS: i64 = 60_000;
/// The front-page answers each running refresher last had, by state directory: an answer asked again and found the
/// same stands, though its file (written only when an answer changes) keeps the time it was first given.
static STANDING_ANSWERS: LazyLock<std::sync::Mutex<HashMap<PathBuf, BTreeMap<String, FrontPage>>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
pub const ROUTER_FILE_WAIT_MS: u64 = 20_000;

// ---- documents ---------------------------------------------------------------------------------

/// A value of a feed document.
pub(super) type Json = Value;
/// A feed document, or an object in one.
pub(super) type Obj = Map<String, Json>;

// ---- text and time helpers -------------------------------------------------------

/// `Date.parse` for the forms the feed meets: RFC 3339 / ISO 8601 date-times, and a bare date.
pub fn parse_date(text: &str) -> Option<i64> {
    if let Some(ms) = ms_of(text) {
        return Some(ms);
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|t| t.and_utc().timestamp_millis())
}

/// Any character but a line end (JavaScript's `.`), for the build log's patterns.
macro_rules! dot {
    () => {
        r"[^\n\r\u{2028}\u{2029}]"
    };
}

/// Writes one of the feed's documents, when it changed. Best effort, and said so here once: the documents say the
/// stack's state, the next turn writes them again, and one that could not be written must not stop the engine.
pub(super) fn write_doc(path: &Path, contents: impl AsRef<[u8]>, mode: u32) {
    let _ = write_atomic_if_changed(path, contents, mode);
}

// ---- containers and their events ----------------------------------------

type BoxFut<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// What the refresher asks of Docker. `DockerCli` runs the `docker` command line; tests stand a
/// fake in.
pub trait Docker: Send + Sync {
    /// Every container of the project (`docker ps -a`, labelled with it). Empty when Docker
    /// cannot be asked.
    /// The project's containers; `None` when they could not be listed (not known, which is not "none").
    fn ps<'a>(&'a self, project: &'a str) -> BoxFut<'a, Option<Vec<Container>>>;
    /// What the container's program printed in its CURRENT run only, both streams: since the container's start, and
    /// from a watcher's last restart on (devmode::classify::last_run_of). A service that stops answering after a
    /// restart is never said with an error its previous run printed (found live: a TypeScript error at a line that no
    /// longer existed, said after a reload).
    fn logs_of_this_run<'a>(&'a self, name: &'a str, lines: usize) -> BoxFut<'a, String>;
    /// Docker's events about the project's containers, as they happen; `None` when they cannot
    /// be had (the refresher then only looks on its timer).
    fn events(&self, project: &str) -> Option<mpsc::UnboundedReceiver<ContainerEvent>>;
    /// What the project's running containers have mounted (`readMounts`), `None` when it could
    /// not be asked.
    fn mounts<'a>(&'a self, project: &'a str, state_dir: &'a str) -> BoxFut<'a, Option<Mounts>>;
}

/// The `docker` command line.
pub struct DockerCli;

/// One `docker` call of the refresher, bounded by its kind (docker.rs `docker`: 20 s for a listing or an inspect), so
/// a `docker` that does not answer cannot stop the loop. `None`: it failed or was cut.
async fn docker_out(args: &[&str]) -> Option<String> {
    let out = super::docker::docker(args).await;
    (out.status == 0).then_some(out.stdout)
}

impl Docker for DockerCli {
    fn ps<'a>(&'a self, project: &'a str) -> BoxFut<'a, Option<Vec<Container>>> {
        Box::pin(async move {
            let filter = format!("label=com.docker.compose.project={project}");
            docker_out(&["ps", "-a", "--filter", &filter, "--format", PS_FORMAT])
                .await
                .map(|s| container_rows(&s))
        })
    }

    fn logs_of_this_run<'a>(&'a self, name: &'a str, lines: usize) -> BoxFut<'a, String> {
        Box::pin(async move {
            let started = docker_out(&["inspect", "-f", "{{.State.StartedAt}}", name])
                .await
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && !s.starts_with("0001-"));
            let n = lines.to_string();
            let mut args = vec!["logs", "--timestamps", "--tail", n.as_str()];
            if let Some(started) = started.as_deref() {
                args.extend(["--since", started]);
            }
            args.push(name);
            let out = super::docker::docker(&args).await;
            if out.error.is_some() {
                return String::new();
            }
            let stamped: Vec<String> = format!("{}{}", out.stdout, out.stderr)
                .lines()
                .map(str::to_string)
                .collect();
            let lines = super::docker::output_watch::last_run_of(&stamped, lines);
            super::docker::output_watch::this_run(&lines).join("\n")
        })
    }

    fn events(&self, project: &str) -> Option<mpsc::UnboundedReceiver<ContainerEvent>> {
        const WATCHED: [&str; 7] = [
            "create",
            "start",
            "die",
            "destroy",
            "health_status",
            "kill",
            "stop",
        ];
        let mut args: Vec<String> = vec![
            "events".into(),
            "--filter".into(),
            format!("label=com.docker.compose.project={project}"),
            "--filter".into(),
            "type=container".into(),
        ];
        for e in WATCHED {
            args.push("--filter".into());
            args.push(format!("event={e}"));
        }
        args.push("--format".into());
        args.push("{{json .}}".into());
        let mut child = super::docker::exec::stream("docker", &args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            // The child lives as long as this task: it ends when nobody listens any more.
            let _child = child;
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(event) = parse_container_event(&line)
                    && tx.send(event).is_err()
                {
                    return;
                }
            }
        });
        Some(rx)
    }

    fn mounts<'a>(&'a self, project: &'a str, state_dir: &'a str) -> BoxFut<'a, Option<Mounts>> {
        Box::pin(async move {
            let filter = format!("label=com.docker.compose.project={project}");
            let ids = docker_out(&["ps", "-q", "--filter", &filter]).await?;
            let list: Vec<&str> = ids.split('\n').filter(|s| !s.is_empty()).collect();
            let read_at = iso(now_ms());
            if list.is_empty() {
                return Some(Mounts {
                    read_at,
                    containers: Vec::new(),
                });
            }
            let mut args = vec![
                "inspect",
                "--format",
                r#"{{index .Config.Labels "com.docker.compose.service"}}|{{.Name}}|{{json .Mounts}}"#,
            ];
            args.extend(list);
            let inspected = docker_out(&args).await?;
            let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            let containers = mounts_of(&inspected, |p| mount_point_of(&mountinfo, p), state_dir);
            Some(Mounts {
                read_at,
                containers,
            })
        })
    }
}

// ---- the machine's facts (readMachine, mountsOf, mountPointOf) -------------------------

const PSEUDO_FS: [&str; 21] = [
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "devpts",
    "overlay",
    "cgroup",
    "cgroup2",
    "mqueue",
    "nsfs",
    "securityfs",
    "debugfs",
    "tracefs",
    "bpf",
    "fusectl",
    "configfs",
    "pstore",
    "autofs",
    "hugetlbfs",
    "ramfs",
    "squashfs",
];

/// The mount (other than `/`) that holds `path`, from `/proc/self/mountinfo`.
pub fn mount_point_of(mountinfo: &str, path: &str) -> Option<(String, String)> {
    static OCTAL: LazyLock<Regex> = LazyLock::new(|| compile(r"\\(\d{3})"));
    let mut best: Option<(String, String)> = None;
    for line in mountinfo.split('\n') {
        let mut halves = line.split(" - ");
        let left = halves.next().unwrap_or("");
        let right = halves.next();
        let Some(point) = left.split(' ').nth(4) else {
            continue;
        };
        let point = OCTAL
            .replace_all(point, |c: &regex::Captures| {
                u32::from_str_radix(&c[1], 8)
                    .ok()
                    .and_then(char::from_u32)
                    .map(String::from)
                    .unwrap_or_default()
            })
            .into_owned();
        let Some(filesystem) = right.and_then(|r| r.split(' ').next()) else {
            continue;
        };
        if point.is_empty()
            || filesystem.is_empty()
            || point == "/"
            || PSEUDO_FS.contains(&filesystem)
        {
            continue;
        }
        if path != point && !path.starts_with(&format!("{point}/")) {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| point.len() > b.len()) {
            best = Some((point, filesystem.to_string()));
        }
    }
    best
}

/// One mount of a running container, as the machine's record says it: a named volume, a directory, or a directory on
/// a filesystem of its own (`clone`, with where that filesystem is attached in the machine).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mount {
    pub service: String,
    pub container: String,
    pub mount_path: String,
    pub kind: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<String>,
}

/// The running containers' mounts, and when they were read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mounts {
    pub read_at: String,
    #[serde(default)]
    pub containers: Vec<Mount>,
}

/// The guard as last read, and when.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardSeen {
    pub read_at: String,
    pub state: String,
    #[serde(default)]
    pub attached: Vec<String>,
    #[serde(default)]
    pub detail: String,
}

/// The machine's facts kept beside the feed (`machine.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    pub mounts: Mounts,
    pub guard: GuardSeen,
}

/// One line of `docker inspect`'s `.Mounts`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspected {
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    destination: String,
}

/// `docker inspect` lines (`service|name|<json of .Mounts>`) as the mounts of running containers.
pub fn mounts_of(
    lines: &str,
    mount_of: impl Fn(&str) -> Option<(String, String)>,
    state_dir: &str,
) -> Vec<Mount> {
    let mut mounts: Vec<Mount> = Vec::new();
    for line in lines.split('\n') {
        let mut parts = line.split('|');
        let service = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        if service.is_empty() || rest.is_empty() {
            continue;
        }
        let Ok(listed) = serde_json::from_str::<Vec<Json>>(&rest.join("|")) else {
            continue;
        };
        for m in listed
            .into_iter()
            .filter_map(|m| serde_json::from_value::<Inspected>(m).ok())
        {
            let (dest, source) = (m.destination.as_str(), m.source.as_str());
            if dest.is_empty() || source.is_empty() {
                continue;
            }
            if source == "/var/run/docker.sock"
                || (!state_dir.is_empty() && source.starts_with(state_dir))
            {
                continue;
            }
            let base = Mount {
                service: service.to_string(),
                container: name.strip_prefix('/').unwrap_or(name).to_string(),
                mount_path: dest.to_string(),
                ..Mount::default()
            };
            if m.r#type == "volume" {
                mounts.push(Mount {
                    kind: "volume".into(),
                    source: m.name.clone().unwrap_or_else(|| source.to_string()),
                    ..base
                });
                continue;
            }
            let on = mount_of(source);
            mounts.push(Mount {
                kind: if on.is_some() { "clone" } else { "directory" }.into(),
                source: source.to_string(),
                machine_mount_path: on.as_ref().map(|(point, _)| point.clone()),
                filesystem: on.map(|(_, fs)| fs).filter(|fs| !fs.is_empty()),
                ..base
            });
        }
    }
    mounts.sort_by_key(|m| format!("{}{}", m.container, m.mount_path));
    mounts
}

/// The guard's state as the machine says it: `on`, `open` or `none`, the networks attached, and a sentence.
#[derive(Debug, Clone, PartialEq)]
pub struct GuardState {
    pub state: String,
    pub attached: Vec<String>,
    pub detail: String,
}

pub type GuardFn = Arc<dyn Fn() -> Option<GuardState> + Send + Sync>;

/// How long the guard's read (a command, `nft`) is waited for before the turn goes on without it.
const GUARD_READ_BOUND: Duration = Duration::from_secs(5);

/// The guard's state, read on a blocking thread so a slow or hung command never holds a runtime worker, and waited
/// for at most [`GUARD_READ_BOUND`]: past it, or when it panicked, there is no new word this turn.
async fn read_guard_bounded(guard: Option<&GuardFn>) -> Option<GuardState> {
    let guard = guard?.clone();
    tokio::time::timeout(
        GUARD_READ_BOUND,
        tokio::task::spawn_blocking(move || guard()),
    )
    .await
    .ok()?
    .ok()?
}

/// The machine's facts kept beside the feed (`machine.json`), each with the time it was read. What could not be read
/// keeps its last reading. Nothing is written until both the mounts and the guard have been read once.
pub async fn read_machine(
    state_dir: &Path,
    slug: &str,
    mounts_now: bool,
    guard_now: bool,
    docker: &dyn Docker,
    guard: Option<&GuardFn>,
) -> Option<Machine> {
    #[derive(Deserialize)]
    struct Kept {
        mounts: Option<Mounts>,
        guard: Option<GuardSeen>,
    }
    let file = state_dir.join(MACHINE_FILE);
    let was: Option<Kept> = read_json(&file);
    let mut mounts = was.as_ref().and_then(|w| w.mounts.clone());
    let mut guard_seen = was.as_ref().and_then(|w| w.guard.clone());
    // A reading that says what the last one said keeps its time: the file changes only when the machine does.
    if (mounts_now || mounts.is_none())
        && let Some(mut read) = docker.mounts(slug, &state_dir.to_string_lossy()).await
    {
        if let Some(was) = mounts.as_ref().filter(|m| m.containers == read.containers) {
            read.read_at = was.read_at.clone();
        }
        mounts = Some(read);
    }
    if (guard_now || guard_seen.is_none())
        && let Some(said) = read_guard_bounded(guard).await
    {
        let mut read = GuardSeen {
            read_at: iso(now_ms()),
            state: said.state,
            attached: said.attached,
            detail: said.detail,
        };
        if let Some(was) = guard_seen.as_ref().filter(|g| {
            g.state == read.state && g.attached == read.attached && g.detail == read.detail
        }) {
            read.read_at = was.read_at.clone();
        }
        guard_seen = Some(read);
    }
    let (Some(mounts), Some(guard)) = (mounts, guard_seen) else {
        return None;
    };
    let machine = Machine { mounts, guard };
    if let Ok(text) = serde_json::to_string(&machine) {
        write_doc(&file, format!("{text}\n"), 0o600);
    }
    Some(machine)
}

// ---- up's events and the builder's log -> where each service is -------------------------

/// The last thing `up` said about a service in its current run (`ServiceProgress`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ServiceProgress {
    pub stage: String,
    pub error: Option<String>,
    pub command: Option<String>,
    pub lines: Option<Vec<String>>,
    pub timing: Option<Timing>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventsProgress {
    pub run: Option<String>,
    /// By service name, in the order first seen in this run.
    pub services: Vec<(String, ServiceProgress)>,
    pub ended: Option<bool>,
}

impl EventsProgress {
    pub fn get(&self, name: &str) -> Option<&ServiceProgress> {
        self.services
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p)
    }
}

const DEPLOY_ENDS: [&str; 5] = ["ready", "crashed", "unhealthy", "timeout", "failed"];

/// One span of a service's timing: when it started, and when it finished once it has.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Span {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

impl Span {
    fn starting(at: &str) -> Self {
        Span {
            started_at: Some(at.to_string()),
            finished_at: None,
        }
    }

    fn finished(&self) -> bool {
        self.finished_at.as_deref().is_some_and(|f| !f.is_empty())
    }
}

/// A service's timing: its build, its deploy (from "pre-deploy-start" or "starting" to the end of the start), and
/// within the deploy its pre-deploy step and its start, for a view that says Build, Pre-deploy and Deploy apart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Timing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<Span>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<Span>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_deploy: Option<Span>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Span>,
}

impl Timing {
    /// Every span, in the order a view lists them.
    fn spans_mut(&mut self) -> [&mut Option<Span>; 4] {
        [
            &mut self.build,
            &mut self.deploy,
            &mut self.pre_deploy,
            &mut self.start,
        ]
    }

    /// Whether it says a build or a deploy.
    pub fn says_anything(&self) -> bool {
        self.build.is_some() || self.deploy.is_some()
    }
}

/// One line of `up`'s events file, as the feed reads it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Event {
    stage: Option<String>,
    run: Option<String>,
    ts: Option<String>,
    service: Option<String>,
    ok: Option<bool>,
    last_lines: Vec<Json>,
    reason: Option<String>,
    command: Option<String>,
    unchanged: bool,
    skipped: bool,
    exit_code: Option<f64>,
}

/// One event's place in a service's timing.
fn timed(was: Option<&Timing>, event: &Event) -> Option<Timing> {
    let stage = event.stage.as_deref().unwrap_or("");
    let at = event.ts.as_deref().filter(|t| parse_date(t).is_some());
    let Some(at) = at else {
        return was.cloned();
    };
    let mut next = was.cloned().unwrap_or_default();
    if stage == "building" {
        next.build = Some(Span::starting(at));
    } else if (stage == "built" || stage == "build-failed") && !event.skipped {
        if let Some(build) = next.build.as_mut().filter(|b| !b.finished()) {
            build.finished_at = Some(at.to_string());
        }
    } else if (stage == "pre-deploy-start" || stage == "starting") && !event.unchanged {
        if next.deploy.as_ref().is_none_or(Span::finished) {
            next.deploy = Some(Span::starting(at));
        }
    } else if (DEPLOY_ENDS.contains(&stage)
        || (stage == "pre-deploy-end" && event.exit_code.is_some_and(|c| c != 0.0)))
        && let Some(deploy) = next.deploy.as_mut().filter(|d| !d.finished())
    {
        deploy.finished_at = Some(at.to_string());
    }
    own_spans(&mut next, stage, at, event);
    next.says_anything().then_some(next)
}

/// `preDeploy`: "pre-deploy-start" to "pre-deploy-end", whatever its exit. `start`: "starting" to ready, crashed,
/// unhealthy, timeout or failed. Neither starts on an event marked `unchanged`.
fn own_spans(next: &mut Timing, stage: &str, at: &str, event: &Event) {
    let open = |span: &Option<Span>| span.as_ref().is_some_and(|s| !s.finished());
    match stage {
        "pre-deploy-start" if !event.unchanged => next.pre_deploy = Some(Span::starting(at)),
        "pre-deploy-end" if open(&next.pre_deploy) => {
            if let Some(span) = next.pre_deploy.as_mut() {
                span.finished_at = Some(at.to_string());
            }
        }
        "starting" if !event.unchanged && !open(&next.start) => {
            next.start = Some(Span::starting(at))
        }
        _ if DEPLOY_ENDS.contains(&stage) && open(&next.start) => {
            if let Some(span) = next.start.as_mut() {
                span.finished_at = Some(at.to_string());
            }
        }
        _ => {}
    }
}

/// `tail`: the last 60 lines, each at most 400 characters (the last kept one ends `…`).
fn tail(lines: &[String]) -> Vec<String> {
    let start = lines.len().saturating_sub(LAST_LINES_COUNT);
    lines
        .iter()
        .skip(start)
        .map(|l| {
            if len16(l) > LAST_LINES_CHARS {
                format!("{}…", slice16(l, LAST_LINES_CHARS - 1))
            } else {
                l.clone()
            }
        })
        .collect()
}

/// The newest run in an events file, as the last event per service name.
pub fn events_progress(text: &str) -> EventsProgress {
    static ERRORISH: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?i)error|failed|not found|denied"));
    static STEP_NO: LazyLock<Regex> = LazyLock::new(|| compile(r"^#\d+ "));
    let mut run: Option<String> = None;
    let mut services: Vec<(String, ServiceProgress)> = Vec::new();
    let mut ended: Option<bool> = None;
    for line in text.split('\n') {
        if !line.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            continue;
        };
        let (Some(stage), Some(event_run)) = (event.stage.as_deref(), event.run.as_deref()) else {
            continue;
        };
        if stage == "edit-live" {
            continue;
        }
        if stage == "up-start" || run.as_deref() != Some(event_run) {
            run = Some(event_run.to_string());
            services.clear();
            ended = None;
        }
        if stage == "up-end" {
            ended = Some(event.ok == Some(true));
            if let Some(at) = event.ts.as_deref() {
                for (_, said) in services.iter_mut() {
                    if let Some(timing) = said.timing.as_mut() {
                        for span in timing.spans_mut().into_iter().flatten() {
                            if !span.finished() {
                                span.finished_at = Some(at.to_string());
                            }
                        }
                    }
                }
            }
        }
        let Some(service) = event.service.as_deref() else {
            continue;
        };
        let mut lines: Vec<String> = event
            .last_lines
            .iter()
            .filter_map(|e| e.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect();
        let kept = tail(&lines);
        let error = lines
            .iter()
            .rev()
            .find(|l| ERRORISH.is_match(l))
            .cloned()
            .or_else(|| lines.pop())
            .or_else(|| event.reason.clone());
        let was = services
            .iter()
            .find(|(n, _)| n == service)
            .and_then(|(_, p)| p.timing.clone());
        let timing = timed(was.as_ref(), &event);
        let progress = ServiceProgress {
            stage: stage.to_string(),
            error: error.map(|e| slice16(STEP_NO.replace(&e, "").trim(), 200).to_string()),
            command: event
                .command
                .as_deref()
                .map(|c| slice16(c, 120).to_string()),
            lines: (!kept.is_empty()).then_some(kept),
            timing,
            at: event.ts.clone(),
        };
        match services.iter_mut().find(|(n, _)| n == service) {
            Some(slot) => slot.1 = progress,
            None => services.push((service.to_string(), progress)),
        }
    }
    EventsProgress {
        run,
        services,
        ended,
    }
}

/// `stageName`.
fn stage_name(text: &str) -> String {
    static RAILPACK: LazyLock<Regex> = LazyLock::new(|| compile(r"^\[railpack\] "));
    static LABEL: LazyLock<Regex> = LazyLock::new(|| compile(r"^\[[^\]]*\] "));
    if text.starts_with("exporting to") {
        return "Exporting the image".into();
    }
    let t = RAILPACK.replace(text, "");
    let t = LABEL.replace(&t, "");
    slice16(t.trim(), 80).to_string()
}

/// Where a BuildKit build is, from its `--progress plain` log.
pub fn build_progress(log: &str) -> Build {
    static RERUN: LazyLock<Regex> = LazyLock::new(|| compile(r"^\$ docker "));
    static ERR1: LazyLock<Regex> = LazyLock::new(|| compile(r"^ERROR[: ]"));
    static ERR2: LazyLock<Regex> = LazyLock::new(|| compile(r"^#\d+ ERROR[: ]"));
    static STEP_NO: LazyLock<Regex> = LazyLock::new(|| compile(r"^#\d+ "));
    static ERROR_WORD: LazyLock<Regex> = LazyLock::new(|| compile(r"^ERROR:? ?"));
    static STEP: LazyLock<Regex> = LazyLock::new(|| compile(concat!(r"^#(\d+) (", dot!(), "+)$")));
    static PREPARE1: LazyLock<Regex> =
        LazyLock::new(|| compile(concat!(r"^\$ ", dot!(), r#"*railpack"? prepare "#)));
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| compile(concat!(r"^ > (", dot!(), "+):$")));
    static EXPORTED: LazyLock<Regex> = LazyLock::new(|| {
        compile(concat!(
            "^(naming to ",
            dot!(),
            "* done|importing to docker",
            dot!(),
            "* done|writing image ",
            dot!(),
            "* done)"
        ))
    });
    static SKIP: LazyLock<Regex> =
        LazyLock::new(|| compile(r"^(DONE|CACHED|ERROR|CANCELED|\.\.\.)"));
    static QUIET: LazyLock<Regex> = LazyLock::new(|| {
        compile(
            r"^(resolve image config|docker-image://|load build definition|load \.dockerignore|load metadata|loading \.|transferring|building with|\[internal\])",
        )
    });

    let mut seen: Vec<String> = Vec::new();
    let mut named: HashMap<String, String> = HashMap::new();
    let mut stage: Option<String> = None;
    let mut failed_at: Option<String> = None;
    let mut exported = false;
    let mut error: Option<String> = None;
    for line in log.split('\n') {
        if RERUN.is_match(line) && !seen.is_empty() {
            seen.clear();
            named.clear();
            stage = None;
            failed_at = None;
            error = None;
            exported = false;
        }
        if ERR1.is_match(line) || ERR2.is_match(line) {
            let e = STEP_NO.replace(line, "");
            let e = ERROR_WORD.replace(&e, "");
            let e = slice16(e.trim(), 200);
            error = Some(if e.is_empty() {
                "build failed".into()
            } else {
                e.to_string()
            });
        }
        let Some(step) = STEP.captures(line) else {
            if PREPARE1.is_match(line) {
                stage = Some("Reading the source".into());
            }
            if let Some(q) = QUOTED.captures(line)
                && failed_at.is_none()
            {
                failed_at = Some(stage_name(&q[1]));
            }
            continue;
        };
        let id = step[1].to_string();
        let text = step[2].to_string();
        if EXPORTED.is_match(&text) {
            exported = true;
        }
        if ERR1.is_match(&text)
            && let Some(n) = named.get(&id)
        {
            failed_at = Some(n.clone());
        }
        if seen.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        if SKIP.is_match(&text) || QUIET.is_match(&text) {
            continue;
        }
        let s = stage_name(&text);
        named.insert(id, s.clone());
        stage = Some(s);
    }
    let steps = seen.len();
    if let Some(error) = error {
        return Build {
            state: "failed".into(),
            stage: failed_at.or(stage).filter(|s| !s.is_empty()),
            step: Some(steps),
            error: Some(error),
            last_lines: None,
        };
    }
    if exported {
        return Build {
            state: "built".into(),
            step: Some(steps),
            ..Build::default()
        };
    }
    Build {
        state: "building".into(),
        stage: stage.filter(|s| !s.is_empty()),
        step: Some(steps),
        ..Build::default()
    }
}

// ---- the runtime half ---------------------------------------------------------------------

/// The last stage `up` (or the refresher) reported for a service, and when.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub stage: String,
    pub at: String,
}

/// `fresh`: what `up` saw is true of the moment it saw it.
fn fresh(said: Option<&Said>, now: i64) -> Option<String> {
    let said = said?;
    let age = now - parse_date(&said.at)?;
    let bound = if said.stage == "crashed" {
        CRASH_FRESH_MS
    } else {
        SAID_FRESH_MS
    };
    (age >= -1000 && age <= bound).then(|| said.stage.clone())
}

/// A container that exited non-zero is `crashed` from that moment; one Docker then calls healthy, or destroys, no
/// longer is.
pub fn crash_stages(
    was: &HashMap<String, Said>,
    events: &[ContainerEvent],
) -> HashMap<String, Said> {
    let mut next = was.clone();
    for event in events {
        if event.service.is_empty() {
            continue;
        }
        if event.action == "die" && event.exit_code.unwrap_or(0) != 0 {
            next.insert(
                event.service.clone(),
                Said {
                    stage: "crashed".into(),
                    at: iso(event.at),
                },
            );
        } else if event.action == "health_status: healthy" || event.action == "destroy" {
            next.remove(&event.service);
        }
    }
    next
}

/// Static facts per service key: whether it runs on a schedule, is built from source, and is done once it exits 0.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Facts {
    pub cron: bool,
    pub builds: bool,
    pub runs_once: bool,
}

/// The record `publish` writes at every `up` (`S/feed.json`, 0600) and the refresher renders from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    /// The state document as described from the plan, before what runs is added.
    #[serde(default)]
    pub doc: StateDoc,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub facts: BTreeMap<String, Facts>,
    /// The values no document may carry.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// The process that runs this `up`, while it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_pid: Option<u64>,
    /// The public services' routes whose front pages are asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteRow>,
    /// The router's file id and port, when its file is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router: Option<RouterRow>,
}

impl Record {
    /// The record under `state_dir`, when there is one that reads.
    pub fn read(state_dir: &Path) -> Option<Self> {
        read_json(&state_dir.join(PRIVATE_FILE))
    }

    /// The stack's slug, as its document says it.
    pub fn slug(&self) -> Option<&str> {
        Some(self.doc.slug.as_str()).filter(|s| !s.is_empty())
    }
}

/// A public service's route: its key, the host and port the router answers it on, and the origins it may be framed by.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouteRow {
    pub key: String,
    pub host: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub framed: Vec<String>,
}

/// The router's file as written (its id) and the port the router listens on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouterRow {
    pub file: String,
    pub port: u16,
}

/// What `withRuntime` is given beside the document.
#[derive(Debug, Clone, Default)]
pub struct Runtime {
    pub builds: HashMap<String, Build>,
    pub pre_deploy: HashMap<String, String>,
    pub last_lines: HashMap<String, Vec<String>>,
    pub timings: HashMap<String, Timing>,
    pub http: HashMap<String, FrontPage>,
    pub stages: HashMap<String, Said>,
}

/// A service's state and what it says of it.
type Verdict = (&'static str, Option<String>);

fn said(state: &'static str, detail: &str) -> Verdict {
    (state, Some(detail.to_string()))
}

/// A service's runtime state: its state, what it says of it, its replicas and the build it shows.
struct RuntimeState {
    state: &'static str,
    detail: Option<String>,
    replicas: Replicas,
    build: Option<Build>,
}

fn service_state(
    service: &ServiceRow,
    facts: Option<&Facts>,
    mine: &[&Container],
    phase: &str,
    build: Option<&Build>,
    said_stage: Option<&str>,
) -> RuntimeState {
    let running: Vec<&Container> = mine
        .iter()
        .copied()
        .filter(|r| r.state == "running")
        .collect();
    let healthy = running.iter().filter(|r| r.health == "healthy").count();
    let mut replicas = Replicas {
        running: running.len() as u64,
        healthy: healthy as u64,
        ..service.replicas.clone()
    };
    let builds = facts.is_some_and(|f| f.builds);
    let shown = build
        .filter(|b| builds && (phase == "building" || (phase == "failed" && b.state == "failed")));
    let (state, detail) = build_verdict(phase, builds, build, shown.is_some(), mine)
        .or_else(|| facts.filter(|f| f.cron).map(|_| cron_verdict(mine, phase)))
        .or_else(|| not_running_verdict(facts, mine, &running, phase, builds, said_stage))
        .unwrap_or_else(|| {
            running_verdict(service, mine, &running, healthy, said_stage, &mut replicas)
        });
    RuntimeState {
        state,
        detail: detail.filter(|d| !d.is_empty()),
        replicas,
        build: shown.cloned(),
    }
}

/// A service with no container while its image builds, or whose build failed.
fn build_verdict(
    phase: &str,
    builds: bool,
    build: Option<&Build>,
    shown: bool,
    mine: &[&Container],
) -> Option<Verdict> {
    if !mine.is_empty() {
        return None;
    }
    if phase == "building" && builds {
        return Some(match build.map(|b| b.state.as_str()) {
            Some("built") => said("waiting", "image built"),
            Some("failed") => said("crashed", "build failed"),
            _ => ("building", build.and_then(|b| b.stage.clone())),
        });
    }
    (phase == "failed" && shown).then(|| said("crashed", "build failed"))
}

/// A cron service: scheduled between runs, its last run's end said.
fn cron_verdict(mine: &[&Container], phase: &str) -> Verdict {
    let Some(last) = mine.first() else {
        let state = if phase == "building" || phase == "starting" {
            "waiting"
        } else if phase == "up" {
            "scheduled"
        } else {
            "stopped"
        };
        return (state, None);
    };
    if last.state == "running" {
        return said("running", "running now");
    }
    if last.state == "exited" && last.exit_code != 0 {
        return (
            "crashed",
            Some(format!("last run exited {}", last.exit_code)),
        );
    }
    let detail = (last.state == "exited").then(|| "last run exited 0".to_string());
    ("scheduled", detail)
}

/// A service with no container, or none running.
fn not_running_verdict(
    facts: Option<&Facts>,
    mine: &[&Container],
    running: &[&Container],
    phase: &str,
    builds: bool,
    said_stage: Option<&str>,
) -> Option<Verdict> {
    if mine.is_empty() {
        if phase == "building" && builds {
            return Some(("building", None));
        }
        if phase == "building" || phase == "starting" {
            return Some(("waiting", None));
        }
        let detail = (phase == "failed").then(|| "not started".to_string());
        return Some(("stopped", detail));
    }
    if !running.is_empty() {
        return None;
    }
    if mine.iter().any(|r| r.state == "restarting") {
        return Some(said("crashed", "keeps restarting"));
    }
    let exited: Vec<&&Container> = mine
        .iter()
        .filter(|r| r.state == "exited" || r.state == "dead")
        .collect();
    if let Some(failed) = exited.iter().find(|r| r.exit_code != 0) {
        return Some(("crashed", Some(format!("exited {}", failed.exit_code))));
    }
    if exited.len() == mine.len() {
        let state = if facts.is_some_and(|f| f.runs_once) {
            "completed"
        } else {
            "stopped"
        };
        return Some(said(state, "exited 0"));
    }
    Some(if said_stage == Some("crashed") {
        said("crashed", "crashed on start")
    } else {
        ("starting", None)
    })
}

/// A service with containers running: crashed, unhealthy, starting, or healthy (`replicas.healthy` raised to the
/// running count once it has passed and has a healthcheck of its own).
fn running_verdict(
    service: &ServiceRow,
    mine: &[&Container],
    running: &[&Container],
    healthy: usize,
    said_stage: Option<&str>,
    replicas: &mut Replicas,
) -> Verdict {
    let wanted = service.replicas.wanted as f64;
    let wanted_text = number_string(wanted);
    if let Some(after) = said_stage.and_then(|s| s.strip_prefix(DEV_FAILED)) {
        // The stage is `<DEV_FAILED> <why>`: the one character after the prefix (whatever its width) is dropped.
        let mut why = after.chars();
        let rest = match why.next() {
            Some(_) => format!(": {}", why.as_str()),
            None => String::new(),
        };
        return (
            "crashed",
            Some(format!("its dev server failed on the last edit{rest}")),
        );
    }
    if running.iter().any(|r| r.health == "unhealthy") {
        let detail = if wanted > 1.0 {
            format!("{healthy}/{wanted_text} healthy")
        } else {
            "healthcheck failing".into()
        };
        return ("unhealthy", Some(detail));
    }
    let dead = mine.iter().any(|r| {
        r.state == "restarting" || ((r.state == "exited" || r.state == "dead") && r.exit_code != 0)
    });
    if dead {
        return (
            "crashed",
            Some(format!("{}/{wanted_text} running", running.len())),
        );
    }
    if said_stage == Some("crashed") && (healthy as f64) < wanted {
        return said("crashed", "crashed on start; restarting");
    }
    // The standing check's word: running, and no answer on its port yet since it started (standing.rs).
    if let Some(since) = running.iter().find_map(|r| {
        r.health
            .strip_prefix(FIRST_ANSWER)?
            .strip_prefix(':')?
            .parse::<i64>()
            .ok()
    }) {
        return (
            "starting",
            Some(format!(
                "started; waiting for its first answer, {} s so far",
                ((now_ms() - since) / 1000).max(0)
            )),
        );
    }
    let passed =
        matches!(said_stage, Some("healthy") | Some("ready")) && (running.len() as f64) >= wanted;
    if !passed
        && (running.iter().any(|r| r.health == "starting") || (running.len() as f64) < wanted)
    {
        let detail = (wanted > 1.0).then(|| format!("{healthy}/{wanted_text} ready"));
        return ("starting", detail);
    }
    let has_healthcheck = service
        .healthcheck
        .as_deref()
        .is_some_and(|h| !h.is_empty());
    if passed {
        let shown_healthy = if has_healthcheck {
            running.len()
        } else {
            healthy
        };
        replicas.healthy = healthy.max(shown_healthy) as u64;
    }
    let state = if has_healthcheck || running.iter().any(|r| r.health == "healthy") {
        "healthy"
    } else {
        "running"
    };
    (state, None)
}

/// `overallOf`.
pub fn overall_of(doc: &StateDoc) -> &'static str {
    let phase = doc.phase.as_str();
    let live: Vec<&str> = doc
        .services
        .iter()
        .map(|s| s.state.as_str())
        .filter(|s| *s != "off")
        .collect();
    let bucket_states: Vec<&str> = doc.buckets.iter().map(|b| b.state.as_str()).collect();
    if phase == "failed" || live.iter().any(|s| *s == "unhealthy" || *s == "crashed") {
        return "degraded";
    }
    if phase == "building" {
        return "building";
    }
    if phase == "starting" {
        return "starting";
    }
    let settled = |s: &&str| matches!(*s, "healthy" | "running" | "completed" | "scheduled");
    if !live.is_empty()
        && live.iter().all(|s| *s == "stopped")
        && bucket_states.iter().all(|s| *s == "stopped")
    {
        return "stopped";
    }
    if phase == "stopped" {
        return "stopped";
    }
    if live.contains(&"stopped") {
        return "degraded";
    }
    if live.iter().all(settled) && bucket_states.iter().all(|s| *s == "healthy") {
        "ready"
    } else {
        "starting"
    }
}

/// The document with its runtime half replaced by what Docker reports now.
pub fn with_runtime(
    doc: &StateDoc,
    facts: &BTreeMap<String, Facts>,
    containers: &[Container],
    phase: &str,
    now: i64,
    rt: &Runtime,
) -> StateDoc {
    let services: Vec<ServiceRow> = doc
        .services
        .iter()
        .map(|service| {
            if service.state == "off" {
                return service.clone();
            }
            let key = service.key.as_str();
            let mine: Vec<&Container> = containers.iter().filter(|r| r.service == key).collect();
            let said = fresh(rt.stages.get(key), now);
            let state = service_state(
                service,
                facts.get(key),
                &mine,
                phase,
                rt.builds.get(key),
                said.as_deref(),
            );
            let st = state.state;
            let migrating =
                rt.pre_deploy.contains_key(key) && phase == "starting" && st == "waiting";
            let down = st == "crashed"
                || st == "unhealthy"
                || (phase == "failed"
                    && !matches!(st, "healthy" | "running" | "completed" | "scheduled"));
            let public = service.public_url.as_deref().is_some_and(|u| !u.is_empty());
            let has_build = state.build.is_some();
            let mut out = ServiceRow {
                state: st.to_string(),
                detail: state.detail,
                replicas: state.replicas,
                build: state.build,
                last_lines: None,
                timing: None,
                http: None,
                ..service.clone()
            };
            if migrating {
                out.state = "starting".into();
                out.detail = Some("running pre-deploy".into());
            }
            out.last_lines = rt
                .last_lines
                .get(key)
                .filter(|l| !l.is_empty() && down && !has_build)
                .cloned();
            out.timing = rt.timings.get(key).filter(|t| t.says_anything()).cloned();
            out.http = (public && out.replicas.running > 0)
                .then(|| rt.http.get(key).cloned())
                .flatten();
            out
        })
        .collect();
    let storage = containers.iter().find(|r| r.service == STORAGE_KEY);
    let bucket_state = match storage {
        Some(s) if s.state == "running" => {
            if s.health == "starting" {
                "starting"
            } else {
                "healthy"
            }
        }
        Some(_) if phase == "building" || phase == "starting" => "starting",
        _ => "stopped",
    };
    let mut next = doc.clone();
    next.updated_at = iso(now);
    next.phase = phase.to_string();
    next.services = services;
    for bucket in next.buckets.iter_mut() {
        bucket.state = bucket_state.into();
    }
    next.overall = overall_of(&next).into();
    next
}

// ---- secrets, and what anyone may read ---------------------------------------------------

const IDENTIFIER_FIELDS: &[&str] = &[
    "kind",
    "updatedAt",
    "project",
    "instance",
    "slug",
    "environment",
    "phase",
    "overall",
    "upStartedAt",
    "canvasUrl",
    "off",
    "only",
    "without",
    "name",
    "key",
    "engine",
    "source",
    "image",
    "cron",
    "state",
    "healthcheck",
    "publicUrl",
    "privateDomain",
    "dependsOn",
    "mountPath",
    "hostPath",
    "machineMountPath",
    "filesystem",
    "refs",
    "bucket",
    "group",
    "subject",
    "to",
    "at",
    "services",
    "startedAt",
    "finishedAt",
    "savedAt",
    "from",
    "service",
    "sourceVolumeInstanceId",
    "frameBlockedBy",
    "frameAncestors",
    "frameAncestorsOriginal",
    "readAt",
    "container",
    "attached",
    "how",
    "data",
];
const FREE_TEXT_FIELDS: [&str; 7] = [
    "detail", "error", "stage", "message", "what", "address", "patch",
];

fn identifier(field: &str) -> bool {
    IDENTIFIER_FIELDS.contains(&field) && !FREE_TEXT_FIELDS.contains(&field)
}

/// `blank`: every secret in free text replaced with `•••`. Names and identifiers are left. A walk over the document
/// as it is written (a `Value`), so a field the document gains later is blanked too without anyone listing it.
fn blank(value: &Json, secrets: &[String], field: Option<&str>, in_refs: bool) -> Json {
    match value {
        Json::String(s) => {
            if in_refs || field.is_some_and(identifier) {
                return value.clone();
            }
            let mut text = s.clone();
            for secret in secrets {
                if !secret.is_empty() {
                    text = text.replace(secret.as_str(), "•••");
                }
            }
            Json::String(text)
        }
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|i| blank(i, secrets, field, in_refs))
                .collect(),
        ),
        Json::Object(o) => Json::Object(
            o.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        blank(v, secrets, Some(k), in_refs || k == "refs"),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `doc` as text (two-space JSON and a newline), secrets blanked.
fn serialized(doc: &impl Serialize, secrets: &[String]) -> String {
    let value = serde_json::to_value(doc).unwrap_or_default();
    let text =
        serde_json::to_string_pretty(&blank(&value, secrets, None, false)).unwrap_or_default();
    format!("{text}\n")
}

/// `serialize`: the state document as text (two-space JSON and a newline), secrets blanked.
pub fn serialize(doc: &StateDoc, secrets: &[String]) -> String {
    serialized(doc, secrets)
}

static PUBLIC_DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(image built|build failed|running now|last run exited \d+|keeps restarting|exited \d+|not started|crashed on start(; restarting)?|running pre-deploy|healthcheck failing|\d+/\d+ (healthy|ready|running))$",
    )
});
static CREDENTIALS: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)^([a-z][a-z0-9+.-]*://)[^/@\s]*@"));

/// The fields of the records another program writes that the public copy carries: a clone's place, the template a
/// machine began from, and the last check's counts (its results without the caller's words).
const PUBLIC_CLONE: &[&str] = &["label", "parent", "parentLabel", "base", "depth"];
const PUBLIC_TEMPLATE: &[&str] = &["name", "savedAt", "from", "volumes"];
const PUBLIC_TEMPLATE_VOLUME: &[&str] = &["service", "mountPath", "sourceVolumeInstanceId"];
const PUBLIC_CHECKS: &[&str] = &["at", "passed", "failed", "results"];

/// Where free text may carry a person's value: a URL's password; the value of an assignment, a header or an option
/// whose name says it holds a credential; a bearer or basic token.
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"(?i)([a-z][a-z0-9+.-]*://[^\s:/@"']*):([^\s@/"']+)@"#));
static CREDENTIAL_ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?i)([a-z0-9_.-]*(?:secret|token|password|passwd|pwd|api[_-]?key|access[_-]?key|private[_-]?key|credential)[a-z0-9_.-]*)(\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s,;&"']+)"#,
    )
});
static CREDENTIAL_OPTION: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?i)(--?[a-z0-9-]*(?:secret|token|password|passwd|api-?key|access-?key|private-?key|credential)[a-z0-9-]*)(\s+)("[^"]*"|'[^']*'|[^\s"']+)"#,
    )
});
static AUTH_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)\b(bearer|basic)\s+[a-z0-9._~+/=-]+"));

/// One free-text field of the public document as anyone may read it: a URL's password, a credential's value and an
/// auth token masked (`•••`). Secrets the engine knows are blanked besides, by [`serialize`]; this catches a value
/// nobody said was secret.
pub fn mask_free_text(text: &str) -> String {
    let text = URL_PASSWORD.replace_all(text, "${1}:•••@");
    let text = AUTH_SCHEME.replace_all(&text, "${1} •••");
    let text = CREDENTIAL_ASSIGNED.replace_all(&text, "${1}${2}•••");
    CREDENTIAL_OPTION
        .replace_all(&text, "${1}${2}•••")
        .into_owned()
}

/// The state document as anyone may read it: exactly the fields its readers read (the server's machine tools, the MCP
/// app's views, the dashboard without a token), so a field the full document gains later is private until a
/// reader needs it. Free text a reader shows (a clone's `error`, an outage's `why`, a service's `source`, `image` and
/// front page's `error`) is masked, and blanked of secrets by [`serialize_public`]; a service's `detail` only from a
/// fixed vocabulary; its build by state alone; its references, check results and lines never with names, values or
/// words.
pub fn public_feed(doc: &StateDoc) -> PublicDoc {
    let outages = |outages: &Option<Outages>| {
        outages.as_ref().map(|rows| {
            rows.iter()
                .map(|(name, row)| {
                    let public = Outage {
                        since: row.since.clone(),
                        until: row.until.clone(),
                        ms: row.ms.clone(),
                        why: mask_free_text(&row.why),
                        lines: None,
                        generation: None,
                    };
                    (name.clone(), public)
                })
                .collect()
        })
    };
    PublicDoc {
        version: doc.version,
        kind: doc.kind.clone(),
        updated_at: doc.updated_at.clone(),
        project: doc.project.clone(),
        instance: doc.instance.clone(),
        slug: doc.slug.clone(),
        environment: doc.environment.clone(),
        phase: doc.phase.clone(),
        overall: doc.overall.clone(),
        up_started_at: doc.up_started_at.clone(),
        slice: doc.slice.as_ref().map(|slice| DocSlice {
            without: None,
            ..slice.clone()
        }),
        services: doc.services.iter().map(public_service).collect(),
        buckets: doc.buckets.clone(),
        checks: doc.checks.as_ref().map(public_checks),
        changes: doc.changes.clone(),
        related: doc.related.as_ref().map(|rows| {
            rows.iter()
                .map(|row| RelatedRow {
                    error: row.error.as_deref().map(mask_free_text),
                    ..row.clone()
                })
                .collect()
        }),
        clone_of: doc
            .clone_of
            .as_ref()
            .map(|clone| doc::only_keys(clone, PUBLIC_CLONE)),
        template: doc.template.as_ref().map(|template| {
            let mut kept = doc::only_keys(template, PUBLIC_TEMPLATE);
            if let Some(volumes) = kept.get_mut("volumes").and_then(Json::as_array_mut) {
                for volume in volumes.iter_mut() {
                    *volume = doc::only_keys(volume, PUBLIC_TEMPLATE_VOLUME);
                }
            }
            kept
        }),
        unhealthy: outages(&doc.unhealthy),
        recovered: outages(&doc.recovered),
        paused: outages(&doc.paused),
        redacted: true,
    }
}

/// The last check as the public copy says it: its counts and time, each result's group, outcome, subject and what it
/// reached, never the words of what was checked.
fn public_checks(checks: &Json) -> Json {
    let mut kept = doc::only_keys(checks, PUBLIC_CHECKS);
    if let Some(results) = kept.get_mut("results").and_then(Json::as_array_mut) {
        for result in results.iter_mut() {
            let field = |k: &str| result.get(k).cloned().unwrap_or_default();
            let mut row = Obj::new();
            row.insert("group".into(), field("group"));
            row.insert("ok".into(), field("ok"));
            row.insert("subject".into(), field("subject"));
            row.insert("what".into(), Json::from(""));
            row.insert("target".into(), Json::from(""));
            row.insert("detail".into(), Json::from(""));
            row.insert("to".into(), field("to"));
            if result.is_object() {
                *result = Json::Object(row);
            }
        }
    }
    kept
}

/// One service of the public copy: its address without credentials, its detail only when it is one of the fixed
/// words, its build by state, its source, image and front page's error masked, its references by target, no lines.
fn public_service(service: &ServiceRow) -> ServiceRow {
    ServiceRow {
        source: mask_free_text(&service.source),
        image: service.image.as_deref().map(mask_free_text),
        detail: service.detail.clone().filter(|d| PUBLIC_DETAIL.is_match(d)),
        address: service
            .address
            .as_deref()
            .map(|a| CREDENTIALS.replace(a, "$1").into_owned()),
        build: service.build.as_ref().map(|b| Build {
            state: b.state.clone(),
            ..Build::default()
        }),
        last_lines: None,
        http: service.http.as_ref().map(|http| FrontPage {
            error: http.error.as_deref().map(mask_free_text),
            ..http.clone()
        }),
        refs: service
            .refs
            .iter()
            .map(|r| Ref {
                variable: String::new(),
                target: r.target.clone(),
                output: String::new(),
            })
            .collect(),
        extra: Map::new(),
        ..service.clone()
    }
}

/// The public copy as text, secrets blanked; a service's `source` (a name field the blanking leaves alone, as it may
/// hold a start command) is blanked of secrets too.
pub fn serialize_public(doc: &StateDoc, secrets: &[String]) -> String {
    let mut public = public_feed(doc);
    for service in public.services.iter_mut() {
        let mut source = service.source.clone();
        for secret in secrets.iter().filter(|s| !s.is_empty()) {
            source = source.replace(secret.as_str(), "•••");
        }
        service.source = source;
    }
    serialized(&public, secrets)
}

/// How much changed and in which services. No path, no diff, no commit subject.
pub fn public_changes(doc: &changes::ChangesDoc) -> changes::ChangesDoc {
    changes::ChangesDoc {
        kind: CHANGES_KIND.into(),
        reason: None,
        base: doc.base.as_ref().map(|base| changes::Base {
            subject: String::new(),
            branch: base.branch.clone().filter(|b| !b.is_empty()),
            committed_at: base.committed_at.clone().filter(|c| !c.is_empty()),
            ..base.clone()
        }),
        head: doc.head.as_ref().map(|head| changes::Head {
            subject: String::new(),
            ..head.clone()
        }),
        files: Vec::new(),
        work: doc.work.as_ref().map(changes::Work::counts),
        redacted: Some(true),
        ..doc.clone()
    }
}

/// A changes document under `state_dir`, when one reads.
fn read_changes(path: &Path) -> Option<changes::ChangesDoc> {
    read_json(path)
}

/// The full changes document where only a holder of the token reads it, its summary in the site. A document an older
/// writer left in the site with diffs is moved out.
pub fn write_changes(state_dir: &Path) {
    let full = read_changes(&state_dir.join(FULL_CHANGES_FILE)).or_else(|| {
        read_changes(&state_dir.join(CHANGES_FILE)).filter(|s| s.redacted != Some(true))
    });
    let Some(full) = full.filter(|f| is_changes_kind(Some(&f.kind))) else {
        return;
    };
    changes::write_changes_doc(state_dir, &full);
}

fn changes_summary(state_dir: &Path) -> Option<ChangesSummary> {
    let file = state_dir.join(FULL_CHANGES_FILE);
    let mtime = modified_ms(&file)?;
    let doc = read_changes(&file)?;
    if !is_changes_kind(Some(&doc.kind)) {
        return None;
    }
    Some(ChangesSummary {
        updated_at: doc.generated_at.clone().unwrap_or_else(|| iso(mtime)),
        available: doc.available,
        files: doc.total_files,
        additions: doc.additions,
        deletions: doc.deletions,
        services: doc.services.iter().map(|s| s.name.clone()).collect(),
        work: doc.work.as_ref().map(changes::Work::counts),
    })
}

// ---- clones ------------------------------------------------------------------------------

static RELATED_URL: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^https://[a-z0-9.-]{1,200}$"));

/// The clones of this workspace as last handed to this machine. `root` is the project's directory; the record is beside
/// it.
pub fn related_of(root: &Path) -> Option<Vec<RelatedRow>> {
    /// The related machines' record in the state directory (`S/related.json`), as its writer keeps it.
    #[derive(Deserialize)]
    struct Kept {
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        rows: Option<Vec<Json>>,
    }
    /// One row as written; a row that does not read is left out.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        label: String,
        #[serde(default)]
        id: Option<String>,
        state: String,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        url: Option<Json>,
        #[serde(default)]
        parent_label: Option<String>,
        at: String,
    }
    const STATES: [&str; 6] = ["cloning", "starting", "ready", "failed", "refused", "gone"];
    let file = super::base::paths::state_dir(root).join(RELATED_FILE);
    let kept: Kept = read_json(&file)?;
    if !super::names::is_kind(kept.kind.as_deref(), "related") {
        return None;
    }
    let rows = kept.rows?;
    let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
    Some(
        rows.into_iter()
            .filter_map(|row| serde_json::from_value::<Row>(row).ok())
            .filter(|r| {
                !r.label.is_empty()
                    && STATES.contains(&r.state.as_str())
                    && parse_date(&r.at).is_some()
            })
            .take(64)
            .map(|r| RelatedRow {
                label: slice16(&r.label, 64).to_string(),
                id: nonempty(r.id).map(|id| slice16(&id, 64).to_string()),
                state: r.state,
                error: nonempty(r.error).map(|e| slice16(&e, 300).to_string()),
                url: r
                    .url
                    .and_then(|u| u.as_str().map(str::to_string))
                    .filter(|u| RELATED_URL.is_match(u)),
                parent_label: nonempty(r.parent_label)
                    .map_or_else(|| "base".into(), |p| slice16(&p, 64).to_string()),
                at: r.at,
            })
            .collect(),
    )
}

/// The clones as the record says them now, in place of what the document carried. A clone's document never lists them.
pub fn with_related(doc: &StateDoc, root: &Path) -> StateDoc {
    let mut out = doc.clone();
    out.related = None;
    if doc.clone_of.as_ref().is_some_and(|clone| !clone.is_null()) {
        return out;
    }
    out.related = related_of(root).filter(|rows| !rows.is_empty());
    out
}

// ---- reading what the refresher is given --------------------------------------------------

/// Each service's progress from `up`'s events, the daemon's dev record and the builder's logs.
pub fn read_progress(state_dir: &Path, saved: &Record, phase: &str, now: i64) -> Runtime {
    const FAILURE_STAGES: [&str; 5] = [
        "crashed",
        "unhealthy",
        "timeout",
        "failed",
        "pre-deploy-end",
    ];
    let mut rt = Runtime::default();
    let doc = &saved.doc;
    let facts = &saved.facts;
    let since = doc
        .up_started_at
        .as_deref()
        .and_then(parse_date)
        .unwrap_or(0);
    let events_file = state_dir.join(EVENTS_FILE);
    let events = match modified_ms(&events_file) {
        Some(m) if m + 1000 >= since => {
            events_progress(&std::fs::read_to_string(&events_file).unwrap_or_default())
        }
        _ => EventsProgress::default(),
    };
    let dev_failed = super::stack::dev_state::read_dev_state(state_dir)
        .failed
        .unwrap_or_default();
    for service in &doc.services {
        let name = service.name.as_str();
        let key = service.key.clone();
        let said = events.get(name);
        if let Some(broke) = dev_failed.get(name) {
            let (stage, lines) = dev_failure(&broke.lines);
            rt.stages.insert(
                key.clone(),
                Said {
                    stage,
                    at: iso(now),
                },
            );
            if !lines.is_empty() {
                let start = lines.len().saturating_sub(12);
                rt.last_lines
                    .insert(key.clone(), lines.iter().skip(start).cloned().collect());
            }
            continue;
        }
        if phase == "starting" && said.is_some_and(|p| p.stage == "pre-deploy-start") {
            rt.pre_deploy.insert(
                key.clone(),
                said.and_then(|p| p.command.clone()).unwrap_or_default(),
            );
        }
        if let Some(p) = said {
            if let Some(lines) = p
                .lines
                .as_ref()
                .filter(|_| FAILURE_STAGES.contains(&p.stage.as_str()))
            {
                rt.last_lines.insert(key.clone(), lines.clone());
            }
            if let Some(t) = &p.timing {
                rt.timings.insert(key.clone(), t.clone());
            }
            if let Some(at) = p.at.as_ref().filter(|_| !p.stage.is_empty()) {
                rt.stages.insert(
                    key.clone(),
                    Said {
                        stage: p.stage.clone(),
                        at: at.clone(),
                    },
                );
            }
        }
        if phase != "building" && phase != "failed" {
            continue;
        }
        if !facts.get(&key).is_some_and(|f| f.builds) {
            continue;
        }
        let log = state_dir.join("build").join(format!("{key}.log"));
        let from_log = match modified_ms(&log) {
            Some(m) if m + 1000 >= since => std::fs::read_to_string(&log)
                .ok()
                .map(|t| build_progress(&t)),
            _ => None,
        };
        if let Some(b) = build_of(said, from_log) {
            rt.builds.insert(key, b);
        }
    }
    rt
}

/// A dev server's failure on an edit, as the daemon's dev record has it: the stage said (`DEV_FAILED`, with the line
/// that says why) and the lines it printed.
fn dev_failure(lines: &[String]) -> (String, Vec<String>) {
    static DEV_ERROR: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?i)(?-u:\b)(error|exception|cannot|failed)(?-u:\b)"));
    let lines = lines.to_vec();
    let why = lines
        .iter()
        .skip(1)
        .find(|l| DEV_ERROR.is_match(l))
        .or(lines.first())
        .map(|l| slice16(l.trim(), 200))
        .unwrap_or_default();
    let stage = if why.is_empty() {
        DEV_FAILED.to_string()
    } else {
        format!("{DEV_FAILED} {why}")
    };
    (stage, lines)
}

/// A service's build as the documents say it: built, failed (with its error and lines) or building (with its stage and
/// how many steps it has taken).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lines: Option<Vec<String>>,
}

/// A service's build, from `up`'s word on it and the builder's log: built, failed (with its error and lines) or
/// building; the log's own reading when `up` has said nothing.
fn build_of(said: Option<&ServiceProgress>, from_log: Option<Build>) -> Option<Build> {
    let log_stage = from_log
        .as_ref()
        .and_then(|l| l.stage.clone())
        .filter(|s| !s.is_empty());
    let log_step = from_log.as_ref().and_then(|l| l.step).filter(|s| *s > 0);
    let state = match said.map(|p| p.stage.as_str()) {
        None => return from_log,
        Some("built") => "built",
        Some("build-failed") => "failed",
        Some("building") => "building",
        Some(_) => return None,
    };
    let mut build = Build {
        state: state.into(),
        stage: log_stage.filter(|_| state != "built"),
        step: log_step,
        ..Build::default()
    };
    if let Some(p) = said.filter(|_| state == "failed") {
        build.error = p
            .error
            .clone()
            .or_else(|| from_log.as_ref().and_then(|l| l.error.clone()))
            .or_else(|| Some("build failed".into()));
        build.last_lines = p.lines.clone();
    }
    Some(build)
}

/// A service this `up` left alone keeps the times of the `up` that built and started it, read back from the document
/// being replaced.
fn kept_timings(state_dir: &Path, now: &HashMap<String, Timing>) -> HashMap<String, Timing> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(default)]
        key: String,
        #[serde(default)]
        timing: Option<Timing>,
    }
    #[derive(Deserialize)]
    struct Before {
        #[serde(default)]
        services: Vec<Row>,
    }
    let mut out = now.clone();
    let Some(before) = read_json::<Before>(&state_dir.join(FEED_FILE)) else {
        return out;
    };
    for row in before.services {
        let was = row.timing.as_ref();
        let next = now.get(&row.key);
        let pick = |span: fn(&Timing) -> &Option<Span>| {
            next.and_then(|n| span(n).clone())
                .or_else(|| was.and_then(|w| span(w).clone()))
        };
        // Spans go with the deploy they belong to: this `up`'s when it started one, else the kept.
        let deploy_now = next.is_some_and(|n| n.deploy.is_some());
        let from = if deploy_now { next } else { was };
        let merged = Timing {
            build: pick(|t| &t.build),
            deploy: pick(|t| &t.deploy),
            pre_deploy: from.and_then(|t| t.pre_deploy.clone()),
            start: from.and_then(|t| t.start.clone()),
        };
        if merged != Timing::default() {
            out.insert(row.key, merged);
        }
    }
    out
}

/// `alive`: `kill(pid, 0)` succeeds.
fn alive(pid: i32) -> bool {
    pid > 0 && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

/// `parseInt(text, 10)` for the pid files.
fn parse_int(text: &str) -> Option<i32> {
    let t = text.trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// What to say of each public service's front page.
fn heard_of(state_dir: &Path, saved: &Record, now: i64) -> HashMap<String, FrontPage> {
    let mut heard = HashMap::new();
    let routes = &saved.routes;
    if routes.is_empty() {
        return heard;
    }
    let known = read_probes(state_dir);
    let standing = STANDING_ANSWERS
        .lock_anyway()
        .get(state_dir)
        .cloned()
        .unwrap_or_default();
    let mut asking: Option<bool> = None;
    for route in routes {
        let key = route.key.as_str();
        let last = known.get(key);
        let fresh = last
            .and_then(|l| l.at.as_deref())
            .and_then(parse_date)
            .is_some_and(|at| now - at <= PROBE_FRESH_MS);
        // An answer this engine's refresher holds as standing (asked again since, and the same) is not old: it is asked
        // again whenever what answers changes, and only a changed answer is written.
        let standing = last.is_some_and(|l| standing.get(key).is_some_and(|s| same_page(s, l)));
        if fresh || standing {
            heard.insert(key.to_string(), last.cloned().unwrap_or_default());
        } else if *asking.get_or_insert_with(|| {
            std::fs::read_to_string(state_dir.join(PID_FILE))
                .ok()
                .and_then(|t| parse_int(&t))
                .is_some_and(alive)
        }) {
            heard.insert(key.to_string(), FrontPage::pending());
        }
    }
    heard
}

/// Nothing is written while the daemon's lock says `sealing` or `sealed`.
pub fn quiet_under_seal(state_dir: &Path) -> bool {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        lock: Option<String>,
    }
    let lock: Option<Lock> = read_json(&state_dir.join("workspace").join("lock.json"));
    matches!(
        lock.and_then(|l| l.lock).as_deref(),
        Some("sealing") | Some("sealed")
    )
}

/// `render`: both state documents (and the changes documents) from the record and what runs.
pub fn render(
    saved: &Record,
    containers: &[Container],
    phase: &str,
    state_dir: &Path,
    seen_stages: &HashMap<String, Said>,
    seen_lines: &HashMap<String, Vec<String>>,
    now: i64,
) {
    let mut progress = read_progress(state_dir, saved, phase, now);
    for (key, said) in seen_stages {
        let newer = match progress.stages.get(key) {
            None => true,
            Some(was) => match (parse_date(&said.at), parse_date(&was.at)) {
                (Some(a), Some(b)) => a >= b,
                _ => false,
            },
        };
        if newer {
            progress.stages.insert(key.clone(), said.clone());
        }
    }
    let mut lines = seen_lines.clone();
    lines.extend(progress.last_lines.clone());
    let rt = Runtime {
        builds: progress.builds,
        pre_deploy: progress.pre_deploy,
        last_lines: lines,
        timings: kept_timings(state_dir, &progress.timings),
        http: heard_of(state_dir, saved, now),
        stages: progress.stages,
    };
    let doc = with_runtime(&saved.doc, &saved.facts, containers, phase, now, &rt);
    write_changes(state_dir);
    let changes = changes_summary(state_dir);
    let machine: Option<Machine> = read_json(&state_dir.join(MACHINE_FILE));
    let root = state_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("/"));
    let mut whole = with_related(&doc, root);
    // Services gone bad since they were live (`S/unhealthy.json`: since, why, lines, as /state says them) and the last
    // outage of each that answers again (standing.rs `S/recovered.json`). The public document keeps `since` and `why`
    // and leaves the lines out, as it leaves every service's lines out.
    let outages = |file: &str| -> Option<Outages> { read_json(&state_dir.join(file)) };
    whole.unhealthy = outages(UNHEALTHY_FILE);
    whole.recovered = outages(super::standing::RECOVERED_FILE);
    // The engine's own last pause of the stack (standing.rs `S/paused.json`): what it is, not an outage.
    whole.paused = outages(super::standing::PAUSED_FILE);
    whole.changes = changes;
    whole.machine = machine;
    let secrets = &saved.secrets;
    write_feed_doc(
        &state_dir.join(FULL_FEED_FILE),
        serialize(&whole, secrets),
        0o600,
    );
    write_feed_doc(
        &state_dir.join(FEED_FILE),
        serialize_public(&whole, secrets),
        0o644,
    );
}

/// A feed document written only when it says something new: one that differs from the file only in `updatedAt` (the
/// time of the render) is not written, so a quiet stack leaves its files, and every watcher of the project, alone.
fn write_feed_doc(path: &Path, text: String, mode: u32) {
    if same_but_updated_at(std::fs::read_to_string(path).ok().as_deref(), &text) {
        return;
    }
    write_doc(path, text, mode);
}

/// Whether `was` and `now` are the same JSON document but for their top-level `updatedAt`. Pure.
pub fn same_but_updated_at(was: Option<&str>, now: &str) -> bool {
    let timeless = |text: &str| -> Option<Json> {
        let mut doc: Json = serde_json::from_str(text).ok()?;
        doc.as_object_mut()?.remove("updatedAt");
        Some(doc)
    };
    match (was.and_then(timeless), timeless(now)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Writes the record the refresher renders from (`publish`'s write): `S/feed.json`, 0600.
pub fn write_private(state_dir: &Path, saved: &Record) -> std::io::Result<()> {
    let text = serde_json::to_string(saved).map_err(std::io::Error::other)?;
    write_atomic_if_changed(&state_dir.join(PRIVATE_FILE), format!("{text}\n"), 0o600).map(drop)
}

// ---- the front pages ----------------------------------------------------------------------

/// Whether a page may be framed by another site, as a browser decides from its headers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frameable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_blocked_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_ancestors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_frame_options: Option<String>,
}

/// What a public service's front page answered through the router (`S/probes.json`, and each service's `http` in
/// the documents): reached or not, the status and how long, whether it may be framed, and when it was asked. A view
/// reads a `pending` one while nobody has asked yet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontPage {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub frame: FrameFacts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rewritten: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_ancestors_original: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_frame_options_original: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_busting: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

impl FrontPage {
    fn pending() -> Self {
        FrontPage {
            state: "pending".into(),
            ..FrontPage::default()
        }
    }

    fn unreachable(error: String, at: String) -> Self {
        FrontPage {
            state: "unreachable".into(),
            error: Some(error),
            at: Some(at),
            ..FrontPage::default()
        }
    }

    /// Whether it says anything of frames.
    fn says_frameable(&self) -> bool {
        self.frame.frameable.is_some()
    }
}

/// The front pages as last asked, by service key (`S/probes.json`); a file or row that does not read is none.
fn read_probes(state_dir: &Path) -> BTreeMap<String, FrontPage> {
    let Some(rows) = read_json::<BTreeMap<String, Json>>(&state_dir.join(PROBES_FILE)) else {
        return BTreeMap::new();
    };
    rows.into_iter()
        .filter_map(|(key, row)| Some((key, serde_json::from_value(row).ok()?)))
        .collect()
}

/// Whether a page on another site may frame this response, as a browser decides.
pub fn frame_facts(csp: &[String], x_frame_options: Option<&str>) -> FrameFacts {
    let mut lists: Vec<Vec<String>> = Vec::new();
    for policy in csp.iter().flat_map(|v| v.split(',')) {
        for directive in policy.split(';') {
            let mut words = directive.split_whitespace();
            let name = words.next();
            if name.is_some_and(|n| n.eq_ignore_ascii_case("frame-ancestors")) {
                lists.push(
                    words
                        .take(16)
                        .map(|s| slice16(s, 120).to_string())
                        .collect(),
                );
                break;
            }
        }
    }
    if !lists.is_empty() {
        let open = |sources: &Vec<String>| {
            sources.iter().any(|s| {
                s == "*" || s.eq_ignore_ascii_case("http:") || s.eq_ignore_ascii_case("https:")
            })
        };
        if lists.iter().all(open) {
            return FrameFacts {
                frameable: Some(true),
                ..FrameFacts::default()
            };
        }
        let mut ancestors: Vec<String> = Vec::new();
        for s in lists.into_iter().flatten() {
            if !ancestors.contains(&s) {
                ancestors.push(s);
            }
        }
        if ancestors.is_empty() {
            ancestors.push("'none'".into());
        }
        return FrameFacts {
            frameable: Some(false),
            frame_blocked_by: Some("content-security-policy".into()),
            frame_ancestors: Some(ancestors),
            x_frame_options: None,
        };
    }
    let forbids = x_frame_options.and_then(|x| {
        x.split(',')
            .map(|v| v.trim().to_uppercase())
            .filter(|v| !v.is_empty())
            .find(|v| v == "DENY" || v == "SAMEORIGIN")
    });
    match forbids {
        Some(f) => FrameFacts {
            frameable: Some(false),
            frame_blocked_by: Some("x-frame-options".into()),
            frame_ancestors: None,
            x_frame_options: Some(f),
        },
        None => FrameFacts {
            frameable: Some(true),
            ..FrameFacts::default()
        },
    }
}

/// A page's own inline script compares itself with `top` and sends `top` elsewhere.
pub fn looks_frame_busting(html: &str) -> bool {
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?is)<script(?-u:\b)[^>]*>(.*?)</script>"));
    static COMPARES: LazyLock<Regex> = LazyLock::new(|| {
        compile(
            r"(?-u:\b)(top|parent)\s*!==?\s*(self|window)(?-u:\b)|(?-u:\b)(self|window)\s*!==?\s*(top|parent)(?-u:\b)|(?-u:\b)(top|parent)\.location\s*!==?\s*(self\.|window\.|document\.)?location",
        )
    });
    static LEAVES: LazyLock<Regex> = LazyLock::new(|| {
        compile(
            r"(?-u:\b)(top|parent)\.location(\.href)?\s*=[^=]|(?-u:\b)(top|parent)\.location\.(replace|assign)\(",
        )
    });
    SCRIPT.captures_iter(html).any(|c| {
        let script = c.get(1).map(|m| m.as_str()).unwrap_or("");
        COMPARES.is_match(script) && LEAVES.is_match(script)
    })
}

/// `framedAnswer`.
pub fn framed_answer(served: &FrontPage, own: Option<&FrontPage>, origins: &[String]) -> FrontPage {
    let own_forbids = own.is_some_and(|o| o.frame.frameable == Some(false));
    if served.state != "answered" || !served.says_frameable() || !own_forbids {
        return served.clone();
    }
    let ancestors = served.frame.frame_ancestors.clone().unwrap_or_default();
    let allowed = served.frame.frameable == Some(true)
        || (served.frame.frame_blocked_by.as_deref() == Some("content-security-policy")
            && !ancestors.is_empty()
            && ancestors.iter().all(|s| origins.contains(s)));
    if !allowed {
        return served.clone();
    }
    let own = own.cloned().unwrap_or_default();
    let mut rest = served.clone();
    rest.frame.frame_blocked_by = None;
    rest.frame.x_frame_options = None;
    rest.frame.frameable = Some(true);
    rest.frame_rewritten = Some(true);
    rest.frame_ancestors_original = own.frame.frame_ancestors;
    rest.x_frame_options_original = own.frame.x_frame_options.filter(|x| !x.is_empty());
    rest
}

/// An app that stops answering has not changed its mind about frames.
pub fn remember_frame(answer: &FrontPage, last: Option<&FrontPage>) -> FrontPage {
    let Some(last) = last.filter(|l| l.says_frameable()) else {
        return answer.clone();
    };
    if answer.says_frameable() {
        return answer.clone();
    }
    let mut out = answer.clone();
    out.frame = last.frame.clone();
    out.frame_rewritten = last.frame_rewritten.filter(|r| *r);
    out.frame_ancestors_original = last.frame_ancestors_original.clone();
    out.x_frame_options_original = last
        .x_frame_options_original
        .clone()
        .filter(|x| !x.is_empty());
    out
}

/// `probeTurn`.
pub fn probe_turn(
    wanted: Option<&str>,
    serving: Option<&str>,
    probed_under: Option<&str>,
    waited_ms: u64,
    moved: bool,
    unknown: bool,
) -> (bool, bool) {
    let in_step = wanted.is_none() || serving == wanted || waited_ms >= ROUTER_FILE_WAIT_MS;
    if !in_step {
        return (false, true);
    }
    let ask = moved || unknown || (wanted.is_some() && probed_under != wanted);
    (ask, false)
}

/// Whether two sets of front-page answers say the same, their times (`at`, `ms`) aside. Pure.
pub fn same_answers(
    known: &BTreeMap<String, FrontPage>,
    now: &BTreeMap<String, FrontPage>,
) -> bool {
    known.len() == now.len()
        && known
            .iter()
            .all(|(key, page)| now.get(key).is_some_and(|n| same_page(n, page)))
}

/// Two answers from one front page that say the same, whenever and however fast each came.
fn same_page(a: &FrontPage, b: &FrontPage) -> bool {
    let timeless = |page: &FrontPage| FrontPage {
        at: None,
        ms: None,
        ..page.clone()
    };
    timeless(a) == timeless(b)
}

/// The head of a response, and as much of its body as was asked for.
struct Answered {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answered {
    fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        let first = values.first()?;
        if name.eq_ignore_ascii_case("location") || name.eq_ignore_ascii_case("content-type") {
            return Some(first.to_string());
        }
        Some(values.join(", "))
    }
}

/// One GET on `address:port` with the given headers: the head, and up to `body_limit` bytes of
/// the body when `read_body` says it is wanted.
async fn http_get(
    address: &str,
    port: u16,
    path: &str,
    headers: &[(&str, &str)],
    read_body: impl Fn(u16, &[(String, String)]) -> bool,
    body_limit: usize,
) -> Result<Answered, std::io::Error> {
    let mut stream = tokio::net::TcpStream::connect((address, port)).await?;
    let mut head = format!("GET {path} HTTP/1.1\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let end = loop {
        let got = stream.read(&mut buf).await?;
        if got == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "socket hang up",
            ));
        }
        raw.extend_from_slice(buf.get(..got).unwrap_or_default());
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if raw.len() > 256 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Parse Error: Header overflow",
            ));
        }
    };
    let text = String::from_utf8_lossy(raw.get(..end).unwrap_or_default()).into_owned();
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Parse Error: Invalid status code",
            )
        })?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    let mut body = Vec::new();
    if read_body(status, &headers) {
        body.extend_from_slice(raw.get(end + 4..).unwrap_or_default());
        while body.len() < body_limit {
            let got = stream.read(&mut buf).await.unwrap_or(0);
            if got == 0 {
                break;
            }
            body.extend_from_slice(buf.get(..got).unwrap_or_default());
        }
    }
    Ok(Answered {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// One public service's front page through the router, as a browser arrives. Same-host redirects followed (three at
/// most); only headers read, but for a page `scan`ned for frame busting.
pub async fn ask_front_page(
    host: &str,
    port: u16,
    as_is: bool,
    scan: bool,
    timeout_ms: u64,
) -> FrontPage {
    let began = Instant::now();
    let at = iso(now_ms());
    let mut path = "/".to_string();
    let mut hops = 0;
    loop {
        let left = timeout_ms
            .saturating_sub(began.elapsed().as_millis() as u64)
            .max(500);
        let mut headers: Vec<(&str, &str)> = vec![
            ("host", host),
            ("accept", "text/html,*/*;q=0.8"),
            ("user-agent", super::compose::PUBLIC_UNHELD_FEED),
        ];
        if as_is {
            headers.push((AS_IS_HEADER, AS_IS_VALUE));
        }
        let wants_page = |status: u16, hs: &[(String, String)]| {
            scan && (200..300).contains(&status)
                && hs.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("content-type")
                        && v.to_ascii_lowercase().contains("html")
                })
        };
        let asked = tokio::time::timeout(
            Duration::from_millis(left),
            http_get("127.0.0.1", port, &path, &headers, wants_page, 64 * 1024),
        )
        .await;
        let answered = match asked {
            Err(_) => {
                let secs = number_string((timeout_ms as f64 / 1000.0).round());
                return FrontPage::unreachable(format!("no answer in {secs}s"), at);
            }
            Ok(Err(e)) => {
                let error = if e.kind() == std::io::ErrorKind::ConnectionRefused {
                    "connection refused".to_string()
                } else {
                    slice16(&e.to_string(), 80).to_string()
                };
                return FrontPage::unreachable(error, at);
            }
            Ok(Ok(a)) => a,
        };
        let status = answered.status;
        if (300..400).contains(&status)
            && hops < 3
            && let Some(location) = answered.header("location")
        {
            let base = url::Url::parse(&format!("http://{host}{path}")).ok();
            let next = base.and_then(|b| b.join(&location).ok());
            let bare = host
                .rsplit_once(':')
                .map(|(h, p)| {
                    if p.chars().all(|c| c.is_ascii_digit()) {
                        h
                    } else {
                        host
                    }
                })
                .unwrap_or(host);
            if let Some(next) = next.filter(|u| u.host_str() == Some(bare)) {
                path = format!(
                    "{}{}",
                    next.path(),
                    next.query().map(|q| format!("?{q}")).unwrap_or_default()
                );
                hops += 1;
                continue;
            }
        }
        let mut answer = FrontPage {
            state: "answered".into(),
            status: Some(status),
            ms: Some((began.elapsed().as_secs_f64() * 1000.0).round() as u64),
            at: Some(at),
            ..FrontPage::default()
        };
        if status < 500 {
            let csp: Vec<String> = answered
                .header("content-security-policy")
                .into_iter()
                .collect();
            answer.frame = frame_facts(&csp, answered.header("x-frame-options").as_deref());
        }
        let page = wants_page(status, &answered.headers);
        if page && looks_frame_busting(&answered.body) {
            answer.frame_busting = Some(true);
        }
        return answer;
    }
}

/// Asked as a browser would, and where the router relaxes the frame headers, once more for the app's own.
pub async fn ask_route(host: &str, port: u16, framed: &[String]) -> FrontPage {
    if framed.is_empty() {
        return ask_front_page(host, port, false, false, 4000).await;
    }
    let (served, own) = tokio::join!(
        ask_front_page(host, port, false, true, 4000),
        ask_front_page(host, port, true, false, 4000)
    );
    framed_answer(&served, Some(&own), framed)
}

// ---- the refresher -------------------------------------------------------------------------

/// `wakes`: a change to a file of this name is something to publish for. Never the refresher's
/// own outputs, or every document would ask for the next.
pub fn wakes(name: &str) -> bool {
    static TMP: LazyLock<Regex> = LazyLock::new(|| compile(r"\.tmp-\d+(\.\d+)?$"));
    if name.is_empty() || TMP.is_match(name) {
        return false;
    }
    name == EVENTS_FILE || name == PRIVATE_FILE || name == "changes.json" || name.ends_with(".log")
}

pub fn rest_tick(quiet_for_ms: u64, working: bool) -> u64 {
    if working || quiet_for_ms < REST_AFTER_MS {
        INTERVAL_MS
    } else {
        REST_TICK_MS
    }
}

pub fn ask_every(busy_ms: u64, quiet_for_ms: u64, working: bool) -> u64 {
    if working || quiet_for_ms < REST_AFTER_MS {
        busy_ms
    } else {
        REST_EVERY_MS
    }
}

pub fn refresher_is_done(idle_looks: u32, router_runs: bool) -> bool {
    idle_looks >= 2 && !router_runs
}

fn of_project(containers: &[Container]) -> usize {
    containers
        .iter()
        .filter(|c| c.service != ROUTER_KEY)
        .count()
}

/// An `up` that was interrupted never reports how it ended.
pub fn effective_phase(saved: &Record, containers: &[Container]) -> String {
    let phase = saved.phase.clone();
    if phase == "building" || phase == "starting" {
        let up_alive = saved
            .up_pid
            .and_then(|p| i32::try_from(p).ok())
            .is_some_and(alive);
        if !up_alive {
            return if of_project(containers) > 0 {
                "up".into()
            } else {
                "failed".into()
            };
        }
    }
    phase
}

/// The status refresher, as a task of the daemon. It writes `feed.pid` as `<pid>\n<stamp>\n` with the daemon's pid; a
/// later refresher of the same state directory (this daemon's or another's) takes over by writing its own, and this one
/// leaves.
pub struct Refresher {
    pub state_dir: PathBuf,
    pub slug: String,
    pub docker: Arc<dyn Docker>,
    pub guard: Option<GuardFn>,
}

impl Refresher {
    /// Takes over the state directory's feed and runs until the stack is gone, another refresher
    /// takes over, the record names another stack, or `stop`.
    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        let stamp = format!(
            "railway-cli-{}-{:016x}",
            env!("CARGO_PKG_VERSION"),
            rand::random::<u64>()
        );
        let pid_text = format!("{}\n{stamp}\n", std::process::id());
        // Not written: at its first turn this refresher leaves if another's record is there, and goes on if none is.
        let _ = write_atomic_if_changed(&self.state_dir.join(PID_FILE), &pid_text, 0o600);
        tokio::spawn(self.run(pid_text, stop))
    }

    async fn run(self, pid_text: String, stop: CancellationToken) {
        let state_dir = self.state_dir.clone();
        let wake = Arc::new(Notify::new());
        let dirty = Arc::new(AtomicBool::new(false));
        let _watcher = watch_for_wakes(&state_dir, wake.clone(), dirty.clone());
        // What an earlier refresher, engine or a cloned disk left is not this stack's word now: made again from this
        // refresher's own listings.
        // Absent already is as good as removed.
        let _ = std::fs::remove_file(state_dir.join(UNHEALTHY_FILE));
        let mut turns = Turns::new(self.docker.events(&self.slug));
        loop {
            if !turns.wait(&stop, &wake, &dirty).await {
                return;
            }
            if quiet_under_seal(&state_dir) {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                dirty.store(true, Ordering::SeqCst);
                continue;
            }
            dirty.store(false, Ordering::SeqCst);
            turns.last = Some(Instant::now());
            let Some(saved) = Record::read(&state_dir) else {
                return;
            };
            if saved.slug() != Some(self.slug.as_str()) {
                return;
            }
            if let Ok(text) = std::fs::read_to_string(state_dir.join(PID_FILE))
                && text != pid_text
            {
                return;
            }
            let happened: Vec<ContainerEvent> = std::mem::take(&mut turns.queue);
            self.read_crashes(&mut turns, &happened).await;
            if !happened.is_empty() {
                turns.last_event_at = Instant::now();
            }
            let phase_saved = saved.phase.as_str();
            let working = phase_saved == "building" || phase_saved == "starting";
            let quiet = turns.last_event_at.elapsed().as_millis() as u64;
            turns.tick = rest_tick(quiet, working);
            self.look_at_machine(&mut turns, &happened, quiet, working)
                .await;
            if !happened.is_empty()
                || turns.rows.is_none()
                || ms_since(turns.asked_docker) >= ask_every(INTERVAL_MS, quiet, working)
            {
                self.list(&mut turns).await;
            }
            // Nothing read yet: nothing to say of the stack until a listing is.
            let Some(mut rows_now) = turns.rows.clone() else {
                continue;
            };
            let not_answering = with_standing_word(&state_dir, &mut rows_now);
            let now_phase = effective_phase(&saved, &rows_now);
            let idle =
                of_project(&rows_now) == 0 && now_phase != "building" && now_phase != "starting";
            // Counted only on a listing read now: listings that fail never make a stack stopped.
            if turns.unread_since.is_none() {
                turns.empty = if idle { turns.empty + 1 } else { 0 };
                self.track_unhealthy(&mut turns, &saved, &rows_now, &not_answering)
                    .await;
            }
            let served = rows_now
                .iter()
                .any(|r| r.service == ROUTER_KEY && r.state == "running");
            self.ask_front_pages(&mut turns, &saved, &rows_now, &happened, &dirty)
                .await;

            let phase = if turns.empty >= 2 && now_phase != "failed" {
                "stopped".to_string()
            } else {
                now_phase
            };
            let saved = with_unread(&saved, turns.unread_since, now_ms());
            render(
                &saved,
                &rows_now,
                &phase,
                &state_dir,
                &turns.crashed,
                &turns.crash_lines,
                now_ms(),
            );
            if refresher_is_done(turns.empty, served) {
                return;
            }
        }
    }

    /// The crash stages Docker's events say, and the lines of each run that died non-zero: the run that died only
    /// (found live: a container that exited after a fix was said with the break's error its earlier run printed), the
    /// lines that say why.
    async fn read_crashes(&self, turns: &mut Turns, happened: &[ContainerEvent]) {
        turns.crashed = crash_stages(&turns.crashed, happened);
        for event in happened {
            if event.action != "die"
                || event.exit_code.unwrap_or(0) == 0
                || event.service.is_empty()
                || event.name.is_empty()
            {
                continue;
            }
            let text = self.docker.logs_of_this_run(&event.name, 60).await;
            let mut lines: Vec<String> = Vec::new();
            for l in text.split('\n').map(|l| l.trim_end().to_string()) {
                if !l.is_empty() && !lines.contains(&l) {
                    lines.push(l);
                }
            }
            let lines = super::devmode::classify::keep_why(&lines, 12);
            if !lines.is_empty() {
                turns.crash_lines.insert(event.service.clone(), lines);
            }
        }
        let crashed = &turns.crashed;
        turns.crash_lines.retain(|k, _| crashed.contains_key(k));
    }

    /// The machine's record (mounts and guard), when a container started, died or went, or the guard is due.
    async fn look_at_machine(
        &self,
        turns: &mut Turns,
        happened: &[ContainerEvent],
        quiet: u64,
        working: bool,
    ) {
        let moved = turns.first_look
            || happened
                .iter()
                .any(|e| matches!(e.action.as_str(), "start" | "destroy" | "die"));
        let guard_due = ms_since(turns.guard_read_at) >= ask_every(GUARD_EVERY_MS, quiet, working);
        if !(moved || guard_due) {
            return;
        }
        read_machine(
            &self.state_dir,
            &self.slug,
            moved,
            guard_due,
            self.docker.as_ref(),
            self.guard.as_ref(),
        )
        .await;
        if guard_due {
            turns.guard_read_at = Some(Instant::now());
        }
        turns.first_look = false;
    }

    /// Lists the containers. A listing that fails is not known, never "no containers": the last listing read is kept.
    async fn list(&self, turns: &mut Turns) {
        turns.asked_docker = Some(Instant::now());
        match self.docker.ps(&self.slug).await {
            Some(listed) => {
                turns.rows = Some(listed);
                turns.unread_since = None;
            }
            None => {
                turns.unread_since.get_or_insert_with(now_ms);
            }
        }
    }

    /// Services gone bad, read from this listing (never from one that failed), kept in `S/unhealthy.json`. While the
    /// engine itself holds the stack, and for the grace after (standing.rs `engine_quiet`), what Docker says of its
    /// containers (stopped, restarting, a healthcheck not yet passed) is the engine's own doing: nothing new is said
    /// unhealthy of it, nothing cleared (found live: db said unhealthy after a clone's pause).
    async fn track_unhealthy(
        &self,
        turns: &mut Turns,
        saved: &Record,
        rows_now: &[Container],
        not_answering: &std::collections::BTreeMap<String, (i64, String)>,
    ) {
        let state_dir = &self.state_dir;
        let unhealthy = &mut turns.unhealthy;
        let mut bad = if super::standing::engine_quiet(state_dir) {
            bad_now(rows_now)
                .into_iter()
                .filter(|(key, _)| unhealthy.contains_key(key))
                .collect()
        } else {
            bad_now(rows_now)
        };
        for (key, (_, why)) in not_answering {
            if let Some(entry) = bad.get_mut(key) {
                entry.0 = why.clone();
            }
        }
        let before = unhealthy.clone();
        // An outage an edit's sync saw end (it answered healthy after its reload) is over: a later one is new.
        unhealthy.retain(|key, (since, _, _)| {
            super::standing::confirmed_at(state_dir, key).is_none_or(|at| at < *since)
        });
        let lagging = healthcheck_lag_only(
            &bad,
            not_answering,
            |key| super::standing::confirmed_at(state_dir, key),
            now_ms(),
        );
        for key in lagging {
            bad.remove(&key);
        }
        unhealthy.retain(|key, _| bad.contains_key(key));
        for (key, (why, name)) in &bad {
            let same = unhealthy.get(key).is_some_and(|(_, was, _)| was == why);
            if same {
                continue;
            }
            let since = unhealthy
                .get(key)
                .map(|(at, _, _)| *at)
                .or_else(|| not_answering.get(key).map(|(at, _)| *at))
                .unwrap_or_else(now_ms);
            let lines = match turns.crash_lines.get(key) {
                Some(lines) => lines.clone(),
                None => {
                    let text = self.docker.logs_of_this_run(name, 60).await;
                    let all: Vec<String> = text
                        .lines()
                        .map(str::to_string)
                        .filter(|l| !l.is_empty())
                        .collect();
                    super::devmode::classify::keep_why(&all, 12)
                }
            };
            unhealthy.insert(key.clone(), (since, why.clone(), lines));
        }
        let live_now = live_generation(state_dir);
        if restamp_unhealthy(
            *unhealthy != before,
            !unhealthy.is_empty(),
            live_now,
            turns.stamped,
        ) {
            turns.stamped = live_now;
            write_unhealthy(state_dir, saved, unhealthy, live_now);
        }
    }

    /// The front pages of the public routes whose services run, asked as a browser would, when due and in step with
    /// the router's file; the answers kept in `S/probes.json`.
    async fn ask_front_pages(
        &self,
        turns: &mut Turns,
        saved: &Record,
        rows_now: &[Container],
        happened: &[ContainerEvent],
        dirty: &AtomicBool,
    ) {
        let state_dir = &self.state_dir;
        let running: Vec<&str> = rows_now
            .iter()
            .filter(|r| r.state == "running")
            .map(|r| r.service.as_str())
            .collect();
        let routes: Vec<&RouteRow> = saved
            .routes
            .iter()
            .filter(|r| running.contains(&r.key.as_str()))
            .collect();
        let known = read_probes(state_dir);
        let wanted_file = saved.router.as_ref().map(|r| r.file.clone());
        let unknown = routes
            .iter()
            .any(|r| !known.get(&r.key).is_some_and(FrontPage::says_frameable));
        // Asked again when what answers may have changed (a container of a route started, stopped or changed health,
        // or the router's file changed), or while a route's answer is not known; never on a timer alone, which on a
        // quiet stack only had the app render its front page again.
        let moved = turns.asked.is_none()
            || happened
                .iter()
                .any(|e| routes.iter().any(|r| r.key == e.service));
        let due = moved || unknown || (wanted_file.is_some() && turns.probed_under != wanted_file);
        let router_port = saved.router.as_ref().map(|r| r.port);
        let serving = match (routes.is_empty(), due, router_port) {
            (false, true, Some(port)) => {
                super::stack::router_serving(u32::from(port), super::stack::ROUTER_ASK_TIMEOUT)
                    .await
            }
            _ => None,
        };
        if wanted_file != turns.waiting_for {
            turns.waiting_for = wanted_file.clone();
            turns.waiting_since = Instant::now();
        }
        let (ask, again) = probe_turn(
            wanted_file.as_deref(),
            serving.as_deref(),
            turns.probed_under.as_deref(),
            turns.waiting_since.elapsed().as_millis() as u64,
            moved,
            unknown,
        );
        if !routes.is_empty() && due && again {
            dirty.store(true, Ordering::SeqCst);
        }
        if !routes.is_empty() && due && ask {
            turns.asked = Some(Instant::now());
            turns.probed_under = wanted_file.clone();
            let mut answers: BTreeMap<String, FrontPage> = BTreeMap::new();
            for route in &routes {
                let key = route.key.as_str();
                let answer = ask_route(&route.host, route.port, &route.framed).await;
                answers.insert(key.to_string(), remember_frame(&answer, known.get(key)));
            }
            let now_file = Record::read(state_dir)
                .and_then(|r| r.router)
                .map(|r| r.file);
            if now_file != wanted_file {
                turns.probed_under = None;
                dirty.store(true, Ordering::SeqCst);
            } else {
                // Written when an answer changed, not when only its time did: a quiet stack writes nothing.
                if !same_answers(&known, &answers)
                    && let Ok(text) = serde_json::to_string(&answers)
                {
                    write_doc(&state_dir.join(PROBES_FILE), format!("{text}\n"), 0o600);
                }
                STANDING_ANSWERS
                    .lock_anyway()
                    .insert(state_dir.clone(), answers);
            }
        } else if routes.is_empty() && !known.is_empty() {
            write_doc(&state_dir.join(PROBES_FILE), "{}\n", 0o600);
        }
    }
}

/// What the refresher carries from one turn to the next.
struct Turns {
    events: Option<mpsc::UnboundedReceiver<ContainerEvent>>,
    queue: Vec<ContainerEvent>,
    /// Listings in a row that found nothing of the project running.
    empty: u32,
    asked: Option<Instant>,
    probed_under: Option<String>,
    waiting_for: Option<String>,
    waiting_since: Instant,
    last: Option<Instant>,
    crashed: HashMap<String, Said>,
    crash_lines: HashMap<String, Vec<String>>,
    guard_read_at: Option<Instant>,
    first_look: bool,
    /// The last listing that was read.
    rows: Option<Vec<Container>>,
    unread_since: Option<i64>,
    /// Services gone bad since: key -> (since ms, why, lines).
    unhealthy: HashMap<String, (i64, String, Vec<String>)>,
    /// The live generation the rows were last stamped with: a newer one stamps them again (they stay said while the
    /// service is bad, whatever generations go live meanwhile).
    stamped: Option<u64>,
    asked_docker: Option<Instant>,
    last_event_at: Instant,
    tick: u64,
}

impl Turns {
    fn new(events: Option<mpsc::UnboundedReceiver<ContainerEvent>>) -> Self {
        Self {
            events,
            queue: Vec::new(),
            empty: 0,
            asked: None,
            probed_under: None,
            waiting_for: None,
            waiting_since: Instant::now(),
            last: None,
            crashed: HashMap::new(),
            crash_lines: HashMap::new(),
            guard_read_at: None,
            first_look: true,
            rows: None,
            unread_since: None,
            unhealthy: HashMap::new(),
            stamped: None,
            asked_docker: None,
            last_event_at: Instant::now(),
            tick: INTERVAL_MS,
        }
    }

    /// Waits for the next turn: the gap after the last render, then (unless something is already waiting) a wake, a
    /// word of the standing check, the tick, or one of Docker's events, which is queued with any others already
    /// sent. `false` when stopped.
    async fn wait(&mut self, stop: &CancellationToken, wake: &Notify, dirty: &AtomicBool) -> bool {
        // The standing check's word is listened for from now: one said during the gap is not missed.
        let changed = super::standing::CHANGED.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let since = ms_since(self.last);
        if since < RENDER_GAP_MS {
            tokio::select! {
                _ = stop.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_millis(RENDER_GAP_MS - since)) => {}
            }
        }
        // The gap only spaces turns: a turn still waits for a reason (never a turn every gap on a quiet stack).
        if !dirty.load(Ordering::SeqCst) {
            let tick = self.tick.saturating_sub(ms_since(self.last).min(self.tick));
            let got = tokio::select! {
                _ = stop.cancelled() => return false,
                _ = wake.notified() => None,
                // The standing check changed its word (standing.rs): read again now.
                _ = &mut changed => None,
                _ = tokio::time::sleep(Duration::from_millis(tick)) => None,
                got = next_event(&mut self.events) => Some(got),
            };
            match got {
                Some(Some(e)) => self.queue.push(e),
                Some(None) => self.events = None,
                None => {}
            }
        }
        if let Some(rx) = self.events.as_mut() {
            while let Ok(e) = rx.try_recv() {
                self.queue.push(e);
            }
        }
        true
    }
}

/// Milliseconds since `t`, or forever when it never was.
fn ms_since(t: Option<Instant>) -> u64 {
    t.map(|t| t.elapsed().as_millis() as u64)
        .unwrap_or(u64::MAX)
}

/// The standing check's word on the rows: a running service whose port no longer answers is unhealthy, as Docker would
/// say of one that fails its healthcheck; one not answered once since its start (within its start bound) is starting,
/// not unhealthy. Returns the services not answering.
fn with_standing_word(
    state_dir: &Path,
    rows: &mut [Container],
) -> std::collections::BTreeMap<String, (i64, String)> {
    let not_answering = super::standing::down_of(state_dir);
    let first_answer = super::standing::starting_of(state_dir);
    for row in rows.iter_mut() {
        if row.state == "running" && not_answering.contains_key(&row.service) {
            row.health = "unhealthy".into();
        } else if let Some((since, _)) = first_answer
            .get(&row.service)
            .filter(|_| row.state == "running")
        {
            row.health = format!("{FIRST_ANSWER}:{since}");
        }
    }
    not_answering
}

/// Writes `S/unhealthy.json` from the rows said (by service name, stamped with the live generation), or removes it
/// when none is.
fn write_unhealthy(
    state_dir: &Path,
    saved: &Record,
    unhealthy: &HashMap<String, (i64, String, Vec<String>)>,
    generation: Option<u64>,
) {
    let file = state_dir.join(UNHEALTHY_FILE);
    if unhealthy.is_empty() {
        // Absent already is as good as removed.
        let _ = std::fs::remove_file(&file);
        return;
    }
    let names: HashMap<String, String> = saved
        .doc
        .services
        .iter()
        .map(|s| (s.key.clone(), s.name.clone()))
        .collect();
    /// One service gone bad, as `S/unhealthy.json` (and /state) says it.
    #[derive(Serialize)]
    struct Row<'a> {
        since: String,
        why: &'a str,
        lines: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    }
    let said: BTreeMap<&str, Row> = unhealthy
        .iter()
        .map(|(key, (since, why, lines))| {
            let row = Row {
                since: iso(*since),
                why,
                lines,
                generation,
            };
            (names.get(key).map(String::as_str).unwrap_or(key), row)
        })
        .collect();
    if let Ok(text) = serde_json::to_string(&said) {
        write_doc(&file, format!("{text}\n"), 0o600);
    }
}

/// A running container whose service has not answered once on its port since its start (standing.rs).
pub const FIRST_ANSWER: &str = "first answer pending";

/// Whether `S/unhealthy.json` is written again: its rows changed, or some are said and the live generation moved
/// since they were stamped. /state shows only rows of the generation live now, so a row stamped with an older one
/// read as healthy (found live: a broken api said "running" through 50 generations).
pub fn restamp_unhealthy(
    changed: bool,
    any: bool,
    live: Option<u64>,
    stamped: Option<u64>,
) -> bool {
    changed || (any && live != stamped)
}

/// For how long a sync's own healthy answer outweighs Docker's healthcheck, which lags a reload by its interval.
pub const CONFIRMED_TRUSTED_MS: i64 = 30_000;

/// What is wrong now with the containers listed, by service key: why, and the container to read lines from. The
/// router and a pre-deploy step are not services that go bad. Pure.
pub fn bad_now(rows: &[Container]) -> std::collections::BTreeMap<String, (String, String)> {
    let mut bad = std::collections::BTreeMap::new();
    for row in rows {
        if row.service.is_empty()
            || row.service == ROUTER_KEY
            || super::plan::predeploy_step(&row.service).is_some()
            || bad.contains_key(&row.service)
        {
            continue;
        }
        let why = if row.state == "restarting" {
            "restarting".to_string()
        } else if row.state == "exited" && row.exit_code != 0 {
            format!("exited {}", row.exit_code)
        } else if row.state == "running" && row.health == "unhealthy" {
            "fails its healthcheck".to_string()
        } else {
            continue;
        };
        bad.insert(row.service.clone(), (why, row.name.clone()));
    }
    bad
}

/// Services said bad only because Docker's healthcheck still fails (`fails its healthcheck`), while an edit's sync saw
/// them answer healthy less than [`CONFIRMED_TRUSTED_MS`] ago: Docker's word lags a reload by its interval. Never one
/// that exited or restarts (a real death is said at once), never one the standing check finds not answering, never past
/// the bound.
pub fn healthcheck_lag_only<V>(
    bad: &std::collections::BTreeMap<String, (String, String)>,
    not_answering: &std::collections::BTreeMap<String, V>,
    confirmed_at: impl Fn(&str) -> Option<i64>,
    now: i64,
) -> Vec<String> {
    bad.iter()
        .filter(|(key, (why, _))| {
            why == "fails its healthcheck"
                && !not_answering.contains_key(*key)
                && confirmed_at(key).is_some_and(|at| now - at < CONFIRMED_TRUSTED_MS)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// The live generation, as the workspace's applied record says it (`S/workspace/applied.json`).
fn live_generation(state_dir: &Path) -> Option<u64> {
    read_json::<Obj>(&state_dir.join("workspace").join("applied.json"))
        .and_then(|o| o.get("applied").and_then(Json::as_f64))
        .map(|n| n as u64)
}

/// How long the containers may go unlisted before the feed says so (`unread`).
pub const UNREAD_SAID_MS: i64 = 30_000;

/// The record to render, with `doc.unread` (`{ since, why }`) when the containers have not been listed for
/// [`UNREAD_SAID_MS`]: the feed then says the state could not be read, as its own thing; what it shows of each service
/// is as last read, never "stopped" for want of a listing.
pub fn with_unread(saved: &Record, unread_since: Option<i64>, now: i64) -> Record {
    let mut saved = saved.clone();
    let Some(since) = unread_since.filter(|since| now - since >= UNREAD_SAID_MS) else {
        return saved;
    };
    saved.doc.unread = Some(Unread {
        since: iso(since),
        why: "Docker's list of the containers could not be read: each service is shown as it was last read".into(),
    });
    saved
}

/// The next of Docker's events, or never when there are none to have.
async fn next_event(
    events: &mut Option<mpsc::UnboundedReceiver<ContainerEvent>>,
) -> Option<ContainerEvent> {
    match events {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Watches the state directory, `build/` and the full documents' directory for what others
/// write (`wakes`).
fn watch_for_wakes(
    state_dir: &Path,
    wake: Arc<Notify>,
    dirty: Arc<AtomicBool>,
) -> Option<notify::RecommendedWatcher> {
    use notify::{RecursiveMode, Watcher};
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        // Reading a document (this refresher's own read of `changes.json` among them) is not a write.
        if super::devmode::watch::only_read(&event.kind) {
            return;
        }
        let woke = event
            .paths
            .iter()
            .any(|p| p.file_name().is_some_and(|n| wakes(&n.to_string_lossy())));
        if woke {
            dirty.store(true, Ordering::SeqCst);
            wake.notify_one();
        }
    })
    .ok()?;
    for dir in [
        state_dir.to_path_buf(),
        state_dir.join("build"),
        state_dir.join(FULL_FEED_DIR),
    ] {
        // A directory not made yet is not watched: the refresher's tick reads what is written there anyway.
        let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
    }
    Some(watcher)
}

#[cfg(test)]
#[path = "feed/tests.rs"]
pub(crate) mod tests;

#[path = "feed/changes.rs"]
pub mod changes;

#[path = "feed/doc.rs"]
pub mod doc;
pub use doc::{
    Bucket, ChangesSummary, DocSlice, Outage, Outages, PublicDoc, Ref, RelatedRow, Replicas,
    ServiceRow, StateDoc, Unread, Volume, Warning,
};
