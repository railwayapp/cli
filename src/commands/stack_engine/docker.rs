//! Every call to the `docker` command line. No Engine API.
//!
//! Compose, the listing by Compose label, the container events, the restart supervisor, freeze and thaw, the removal
//! of a project's containers, logs, a job run after its schedule's run, and the waves of an apply.
//!
//! `OutputWatch` (the dev loop's reload detection) are in `docker/output_watch.rs`.
//!
//! Every command is asked without blocking the runtime (`tokio::process`). Each function that asks Docker takes a
//! [`DockerRun`], so a test gives its own.

use super::base::lock::LockAnyway;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use exec::Exec as _;
use futures_util::future::BoxFuture;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Notify,
    task::JoinHandle,
};

use super::base::clock::now_ms;
use indexmap::IndexMap;

/// The label that carries a service's configured restart policy: `no`, `always`, `on-failure` or `on-failure:<n>`.
pub const RESTART_LABEL: &str = "dev.railway.local.restart";

/// One container of a Compose project, as the listing gives it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub id: String,
    pub service: String,
    pub name: String,
    pub state: String,
    pub health: String,
    pub exit_code: i64,
    /// Project directory the container was started from.
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
}

/// What one `docker` command came to. `status` is 127 when it could not be started.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOut {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    /// Set when the command could not be run or was killed at its bound.
    pub error: Option<String>,
}

/// One `docker` command, awaited: what every function here asks Docker with (a test gives its own).
pub type DockerRun = Arc<dyn Fn(Vec<String>) -> DockerAnswer + Send + Sync>;

/// One `docker` command's answer, still to be awaited.
pub type DockerAnswer = BoxFuture<'static, RunOut>;

static REAL_DOCKER: LazyLock<DockerRun> = LazyLock::new(|| over(Arc::new(exec::RealExec)));

/// The real `docker` (one, so [`is_real_docker`] can tell it from a test's).
pub fn real_docker() -> DockerRun {
    REAL_DOCKER.clone()
}

/// The docker argument-list view of any [`exec::Exec`]: what a caller that only asks `docker` takes.
pub fn over(exec: Arc<dyn exec::Exec>) -> DockerRun {
    Arc::new(move |args: Vec<String>| {
        let exec = exec.clone();
        Box::pin(async move { exec.run(exec::Cmd::docker(args)).await })
    })
}

/// Whether `run` is the real `docker` (not a test's scripted one).
pub fn is_real_docker(run: &DockerRun) -> bool {
    Arc::ptr_eq(run, &REAL_DOCKER)
}

// The bound of each kind of `docker` call run to its end. Generous: each is the longest a call of its kind takes on
// a loaded machine, not its usual time. A call cut at its bound is a failure its caller sees ([`timed_out`]).

/// A listing: `ps`, `ls`, `images`.
pub const DOCKER_LIST: Duration = Duration::from_secs(20);
/// A read of one or more objects: `inspect`, `port`, `info`, `version`, `top`, `diff`, `stats --no-stream`,
/// `history`, `compose config`.
pub const DOCKER_INSPECT: Duration = Duration::from_secs(20);
/// A container's output so far: `logs` without `--follow`.
pub const DOCKER_LOGS: Duration = Duration::from_secs(20);
/// A `docker exec` whose caller set no bound of its own.
pub const DOCKER_EXEC: Duration = Duration::from_secs(60);
/// A change to a container, a network or a volume (`start`, `stop`, `rm`, `tag`, …); also a kind not named here.
pub const DOCKER_CHANGE: Duration = Duration::from_secs(120);
/// An image build (`build`, `buildx`, `builder`): a first Railpack or Dockerfile build of a large app on a loaded
/// machine can take most of an hour.
pub const DOCKER_BUILD: Duration = Duration::from_secs(60 * 60);
/// An image moved over the network (`pull`, `push`, `save`, `load`, `import`, `export`): a first pull of a large
/// image over a slow link.
pub const DOCKER_PULL: Duration = Duration::from_secs(60 * 60);
/// A container run to its end, or brought up with what it needs (`compose up`/`run`/`create`, `run`, `start -a`,
/// `wait`, `commit`): may pull and build first.
pub const DOCKER_RUN: Duration = Duration::from_secs(60 * 60);

tokio::task_local! {
    /// A bound a caller set for the `docker` calls it makes through a [`DockerRun`] ([`within`]).
    static CALLER_BOUND: Duration;
}

/// `fut`, its `docker` calls through the real runner bounded at `limit` rather than by their kind: for a call whose
/// caller knows it runs longer than its kind's bound (an install run by `docker exec`). A test's runner ignores it.
pub async fn within<F: std::future::Future>(limit: Duration, fut: F) -> F::Output {
    CALLER_BOUND.scope(limit, fut).await
}

/// The bound of a `docker` call made now: its caller's ([`within`]), else its kind's ([`docker_limit`]).
pub fn bound_of<S: AsRef<str>>(args: &[S]) -> Option<Duration> {
    CALLER_BOUND
        .try_with(|bound| *bound)
        .ok()
        .or_else(|| docker_limit(args))
}

/// The bound of one `docker` call, chosen from its subcommand (pure). `None`: a call that streams for as long as it
/// is followed (`events`, `logs -f`, `attach`, `stats` without `--no-stream`), ended by its caller, never by a bound.
pub fn docker_limit<S: AsRef<str>>(args: &[S]) -> Option<Duration> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let has = |flags: &[&str]| args.iter().any(|a| flags.contains(a));
    // The words that are not options, in order (the values of the options that take one skipped).
    let words = |from: usize, valued: &[&str]| -> Vec<&str> {
        let mut out = Vec::new();
        let mut skip = false;
        for arg in args.iter().skip(from) {
            if skip {
                skip = false;
            } else if arg.starts_with('-') {
                skip = valued.contains(arg);
            } else {
                out.push(*arg);
            }
        }
        out
    };
    const GLOBAL: &[&str] = &[
        "--context",
        "-c",
        "-H",
        "--host",
        "--config",
        "-l",
        "--log-level",
    ];
    const COMPOSE: &[&str] = &[
        "-p",
        "--project-name",
        "-f",
        "--file",
        "--profile",
        "--project-directory",
        "--env-file",
        "--ansi",
        "--progress",
        "--parallel",
    ];
    let top = words(0, GLOBAL);
    let Some(&first) = top.first() else {
        return Some(DOCKER_CHANGE);
    };
    let kind = match first {
        "compose" => {
            let at = args.iter().position(|a| *a == "compose").unwrap_or(0) + 1;
            let sub = words(at, COMPOSE);
            // Compose's own `-f` is its file: a follow is only an option after the subcommand.
            let follows = sub.first().is_some_and(|verb| {
                args.iter()
                    .skip(at)
                    .skip_while(|a| **a != *verb)
                    .any(|a| *a == "-f" || *a == "--follow")
            });
            return match sub.first().copied() {
                Some("up" | "run" | "create") => Some(DOCKER_RUN),
                Some("build") => Some(DOCKER_BUILD),
                Some("pull" | "push") => Some(DOCKER_PULL),
                Some("logs") if follows => None,
                Some("events" | "attach" | "watch") => None,
                Some("ps" | "ls" | "images") => Some(DOCKER_LIST),
                Some("logs") => Some(DOCKER_LOGS),
                Some("config" | "port" | "top" | "version") => Some(DOCKER_INSPECT),
                Some("exec") => Some(DOCKER_EXEC),
                _ => Some(DOCKER_CHANGE),
            };
        }
        // `docker image inspect`, `docker container start`: the verb is the next word.
        "image" | "container" => top.get(1).copied().unwrap_or(""),
        other => other,
    };
    match kind {
        "events" | "attach" => None,
        "logs" if has(&["-f", "--follow"]) => None,
        "stats" if !has(&["--no-stream"]) => None,
        "ps" | "ls" | "images" => Some(DOCKER_LIST),
        "logs" => Some(DOCKER_LOGS),
        "inspect" | "port" | "info" | "version" | "top" | "diff" | "stats" | "history" => {
            Some(DOCKER_INSPECT)
        }
        "exec" => Some(DOCKER_EXEC),
        "start" if has(&["-a", "--attach"]) => Some(DOCKER_RUN),
        "build" | "buildx" | "builder" => Some(DOCKER_BUILD),
        "pull" | "push" | "save" | "load" | "import" | "export" => Some(DOCKER_PULL),
        "run" | "wait" | "commit" => Some(DOCKER_RUN),
        _ => Some(DOCKER_CHANGE),
    }
}

/// One `docker` command through the seam ([`exec::RealExec`]), not blocking the runtime, bounded by its kind
/// ([`docker_limit`]) or by the bound its caller set ([`within`]). Never fails: a command that cannot be started has
/// status 127; one killed at its bound says so as [`timed_out`] does.
pub async fn docker<S: AsRef<OsStr>>(args: &[S]) -> RunOut {
    let words: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect();
    exec::RealExec.run(exec::Cmd::docker(words)).await
}

/// What a `docker` command killed at its bound comes to.
pub fn timed_out() -> RunOut {
    RunOut {
        status: -1,
        error: Some("docker did not answer in time".into()),
        ..Default::default()
    }
}

/// One command with a bound: killed at `limit` (the error then reads as [`timed_out`]).
pub async fn docker_bounded(args: Vec<String>, limit: Duration) -> RunOut {
    within(limit, exec::RealExec.run(exec::Cmd::docker(args))).await
}

/// A bounded `docker` command, injectable.
pub type BoundedRun =
    Arc<dyn Fn(Vec<String>, Duration) -> BoxFuture<'static, RunOut> + Send + Sync>;

pub fn real_bounded() -> BoundedRun {
    Arc::new(|args, limit| Box::pin(docker_bounded(args, limit)))
}

/// How the engine asks Docker: `program` is argv[0] of a command followed in a container (`docker`; a test gives a
/// script of its own), `run` and `bounded` the awaited commands above.
#[derive(Clone)]
pub struct Docker {
    pub program: String,
    pub run: DockerRun,
    pub bounded: BoundedRun,
}

impl Default for Docker {
    fn default() -> Self {
        Self {
            program: "docker".into(),
            run: real_docker(),
            bounded: real_bounded(),
        }
    }
}

use super::base::args::strings;

// ---------------------------------------------------------------------------------------------------------------
// The listing.
// ---------------------------------------------------------------------------------------------------------------

macro_rules! ps_format {
    () => {
        r#"{"ID":{{json .ID}},"Names":{{json .Names}},"State":{{json .State}},"Status":{{json .Status}},"Labels":{{json .Labels}}}"#
    };
}
macro_rules! look_ps {
    () => {
        concat!("docker ps -a --format '", ps_format!(), "' 2>/dev/null")
    };
}
/// The mounts and the guard, as the `containers` look reads them: each directory mounted under a `--volume-root`
/// (`__mp|<dir>`), and while networks are blocked (`--block-network`) the guard's table (`__guard|1|<rejects>|<attached,>`;
/// `__guard|0|0|` when nothing is blocked, with no `nft` run).
fn look_mounted(volume_roots: &[std::path::PathBuf], blocking: bool) -> String {
    let containers = r##"ids=$(docker ps -q 2>/dev/null); [ -n "$ids" ] && docker inspect --format '__ct|{{index .Config.Labels "com.docker.compose.project"}}|{{index .Config.Labels "com.docker.compose.service"}}|{{range .Mounts}}{{.Type}}>{{.Source}}>{{.Destination}};{{end}}' $ids 2>/dev/null; "##;
    let mut out = containers.to_string();
    for root in volume_roots {
        let quoted = root.to_string_lossy().replace('\'', r"'\''");
        out.push_str(&format!(
            r#"for d in '{quoted}'/*; do mountpoint -q "$d" 2>/dev/null && echo "__mp|$d"; done; "#
        ));
    }
    if blocking {
        out.push_str(&format!(
            r#"g() {{ nft list table inet {} 2>/dev/null; }}; echo "__guard|1|$(g | grep -c reject)|$(g | grep -o 'attached: [^"]*' | cut -c11- | sort -u | tr '\n' ',')"; "#,
            super::stack::guard::GUARD_TABLE
        ));
    } else {
        out.push_str(r#"echo "__guard|0|0|"; "#);
    }
    out.push_str("echo __mounted_done");
    out
}

/// The listing's format: the five fields `container_rows` reads, each as JSON (not `{{json .}}`, whose `Size` makes
/// the engine measure every container's writable layer).
pub const PS_FORMAT: &str = ps_format!();

/// The looks a caller may ask for by name (`/state { look }`, `/run { look }`): the command is the daemon's own.
pub const LOOKS: &[&str] = &["containers"];

/// The command of the look named `name`, made from what the engine was started with.
pub fn look(name: &str) -> Option<String> {
    (name == "containers").then(|| {
        let settings = super::base::settings::get();
        format!(
            "{}; echo __ps_done; {}",
            look_ps!(),
            look_mounted(&settings.volume_roots, !settings.block_networks.is_empty())
        )
    })
}

fn ps_args(project: &str) -> Vec<String> {
    strings([
        "ps".to_string(),
        "-a".into(),
        "--filter".into(),
        format!("label=com.docker.compose.project={project}"),
        "--format".into(),
        PS_FORMAT.into(),
    ])
}

#[derive(Deserialize)]
struct PsRow {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Names")]
    names: String,
    #[serde(rename = "State")]
    state: String,
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "Labels")]
    labels: String,
}

static HEALTH_IN_STATUS: LazyLock<Regex> =
    LazyLock::new(|| super::base::pattern::compile(r"\((healthy|unhealthy|health: starting)\)"));
static EXITED_IN_STATUS: LazyLock<Regex> =
    LazyLock::new(|| super::base::pattern::compile(r"Exited \((\d+)\)"));

/// The rows of one listing in `PS_FORMAT`. Pure.
pub fn container_rows(stdout: &str) -> Vec<Container> {
    let mut rows = Vec::new();
    for line in stdout.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<PsRow>(line) else {
            continue;
        };
        let label = |name: &str| -> String {
            let prefix = format!("{name}=");
            row.labels
                .split(',')
                .find(|entry| entry.starts_with(&prefix))
                .map(|entry| entry[prefix.len()..].to_string())
                .unwrap_or_default()
        };
        let health = HEALTH_IN_STATUS
            .captures(&row.status)
            .map(|c| c[1].replace("health: ", ""))
            .unwrap_or_default();
        let exit_code = EXITED_IN_STATUS
            .captures(&row.status)
            .and_then(|c| c[1].parse().ok())
            .unwrap_or(0);
        let hash = label("com.docker.compose.config-hash");
        rows.push(Container {
            service: label("com.docker.compose.service"),
            root: label("dev.railway.local.root"),
            id: row.id.clone(),
            name: row.names.clone(),
            state: row.state.clone(),
            health,
            exit_code,
            config_hash: (!hash.is_empty()).then_some(hash),
        });
    }
    rows
}

/// What is said where a listing of the containers failed and its answer is not known.
pub const NOT_LISTED: &str = "Docker's container list could not be read";

/// The containers of a Compose project, read by label (so it works before the file is written). A listing that
/// failed is `None`: not known, never "no containers", so each caller says what not knowing means there.
pub async fn containers_listed(run: &DockerRun, project: &str) -> Option<Vec<Container>> {
    let out = run(ps_args(project)).await;
    (out.status == 0).then(|| container_rows(&out.stdout))
}

/// [`containers_listed`], asked once more a second later when it fails (a busy Docker): `None` only when both failed.
pub async fn containers_listed_again(run: &DockerRun, project: &str) -> Option<Vec<Container>> {
    if let Some(rows) = containers_listed(run, project).await {
        return Some(rows);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    containers_listed(run, project).await
}

// ---------------------------------------------------------------------------------------------------------------
// A Compose project.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone)]
pub struct Compose {
    pub project: String,
    pub file: String,
    run: DockerRun,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Removed {
    pub ok: bool,
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Compose {
    pub fn with_run(project: impl Into<String>, file: impl Into<String>, run: DockerRun) -> Self {
        Self {
            project: project.into(),
            file: file.into(),
            run,
        }
    }

    /// `compose -p <project> -f <file> --profile cron`.
    pub fn base(&self) -> Vec<String> {
        strings([
            "compose",
            "-p",
            self.project.as_str(),
            "-f",
            self.file.as_str(),
            "--profile",
            "cron",
        ])
    }

    pub fn args(&self, args: &[&str]) -> Vec<String> {
        let mut all = self.base();
        all.extend(args.iter().map(|a| a.to_string()));
        all
    }

    /// A Compose command, its two streams apart.
    pub async fn run(&self, args: &[&str]) -> RunOut {
        (self.run)(self.args(args)).await
    }

    /// A Compose command, its output as one text (stdout then stderr, which is how interleaved chunks come to it for
    /// a command that writes to one stream at a time).
    pub async fn start(&self, args: &[String]) -> (i32, String) {
        let mut all = self.base();
        all.extend(args.iter().cloned());
        let out = (self.run)(all).await;
        (out.status, format!("{}{}", out.stdout, out.stderr))
    }

    /// The project's containers; `None`: the listing failed (not known).
    pub async fn ps(&self) -> Option<Vec<Container>> {
        containers_listed(&self.run, &self.project).await
    }

    /// Stops and removes every container of the project except the service `keep`: what a seal's stop does to the
    /// workload. Which services there are is asked of Docker, not taken from a plan. A listing that fails is not
    /// "nothing left": the stop is not ok, and says why.
    pub async fn remove_all_but(&self, keep: &str) -> Removed {
        let not_listed = || Removed {
            ok: false,
            removed: vec![],
            container: None,
            detail: Some(NOT_LISTED.into()),
        };
        let workload = || async {
            self.ps().await.map(|rows| {
                rows.into_iter()
                    .filter(|row| row.service != keep)
                    .collect::<Vec<_>>()
            })
        };
        let Some(before) = workload().await else {
            return not_listed();
        };
        if before.is_empty() {
            return Removed {
                ok: true,
                removed: vec![],
                container: None,
                detail: None,
            };
        }
        let mut args = vec!["rm".to_string(), "--stop".into(), "--force".into()];
        args.extend(unique_strings(before.iter().map(|row| row.service.clone())));
        let (_, output) = self.start(&args).await;
        let Some(stragglers) = workload().await else {
            return not_listed();
        };
        if !stragglers.is_empty() {
            let ids: Vec<String> = stragglers.iter().map(|row| row.id.clone()).collect();
            (self.run)([vec!["stop".to_string()], ids.clone()].concat()).await;
            (self.run)([vec!["rm".to_string()], ids].concat()).await;
        }
        let left = if stragglers.is_empty() {
            Vec::new()
        } else {
            match workload().await {
                Some(left) => left,
                None => return not_listed(),
            }
        };
        if left.is_empty() {
            return Removed {
                ok: true,
                removed: before.into_iter().map(|row| row.name).collect(),
                container: None,
                detail: None,
            };
        }
        Removed {
            ok: false,
            removed: before
                .iter()
                .filter(|row| !left.iter().any(|still| still.id == row.id))
                .map(|row| row.name.clone())
                .collect(),
            container: Some(left[0].name.clone()),
            detail: Some(
                output
                    .trim()
                    .split('\n')
                    .next_back()
                    .unwrap_or("")
                    .to_string(),
            ),
        }
    }
}

fn unique_strings(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// The waves of an apply: data, then pre-deploy steps, then everything else, each as
// `up -d --no-deps --quiet-pull --scale k=n …`.
// ---------------------------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------------------------
// The seal's freeze, and the thaw.
// ---------------------------------------------------------------------------------------------------------------

/// Run inside a store's container before it is frozen.
pub const DURABLE: &str = concat!(
    r#"if command -v psql >/dev/null 2>&1; then PGPASSWORD="${POSTGRES_PASSWORD:-${PGPASSWORD:-}}" psql -U "${POSTGRES_USER:-${PGUSER:-postgres}}" -d "${POSTGRES_DB:-${PGDATABASE:-postgres}}" -qAtc CHECKPOINT >/dev/null && echo "postgres: CHECKPOINT";"#,
    " ",
    r#"elif command -v redis-cli >/dev/null 2>&1; then REDISCLI_AUTH="${REDIS_PASSWORD:-${REDISCLI_AUTH:-}}" redis-cli SAVE | grep -q OK && echo "redis: SAVE";"#,
    " ",
    r#"elif command -v versitygw >/dev/null 2>&1; then sync && echo "versitygw (files only): sync";"#,
    " ",
    r#"else echo "no way known to make this store durable without stopping it"; exit 3; fi"#,
);

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreezeMs {
    pub list: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_apps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub durable: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_stores: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Frozen {
    pub ok: bool,
    pub frozen: Vec<String>,
    pub durable: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_durable: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<FreezeMs>,
}

fn last_line(text: &str) -> String {
    text.trim()
        .split('\n')
        .next_back()
        .unwrap_or("")
        .to_string()
}

/// Freezes the project's running containers but `keep`'s: the apps first, then each store made durable while it
/// still runs, then the stores. A store that cannot be made durable, or an app with a volume, freezes nothing.
pub async fn freeze_workload(
    run: &DockerRun,
    project: &str,
    keep: &str,
    is_store: impl Fn(&str) -> bool,
    has_volume: impl Fn(&str) -> bool,
) -> Frozen {
    let mut ms = FreezeMs::default();
    let mut at = Instant::now();
    let mut lap = || {
        let took = at.elapsed().as_millis() as u64;
        at = Instant::now();
        took
    };
    let Some(listed) = containers_listed(run, project).await else {
        return Frozen {
            ok: false,
            detail: Some(NOT_LISTED.into()),
            ms: Some(ms),
            ..Default::default()
        };
    };
    let running: Vec<Container> = listed
        .into_iter()
        .filter(|row| row.service != keep && row.state == "running")
        .collect();
    ms.list = lap();
    let apps: Vec<&Container> = running
        .iter()
        .filter(|row| !is_store(&row.service))
        .collect();
    let stores: Vec<&Container> = running
        .iter()
        .filter(|row| is_store(&row.service))
        .collect();
    let mut durable = Vec::new();
    let mut not_durable = Vec::new();
    for service in unique_strings(apps.iter().map(|row| row.service.clone())) {
        if has_volume(&service) {
            not_durable.push(format!("{service} keeps files in a volume and is not a store of a known kind: nothing makes its files durable while it runs"));
        }
    }
    if !not_durable.is_empty() {
        return Frozen {
            ok: false,
            durable,
            not_durable: Some(not_durable),
            ms: Some(ms),
            ..Default::default()
        };
    }
    let paused = if apps.is_empty() {
        RunOut::default()
    } else {
        run([
            vec!["pause".to_string()],
            apps.iter().map(|r| r.id.clone()).collect(),
        ]
        .concat())
        .await
    };
    ms.pause_apps = Some(lap());
    let made = futures_util::future::join_all(
        stores
            .iter()
            .map(|store| run(strings(["exec", store.id.as_str(), "sh", "-c", DURABLE]))),
    )
    .await;
    ms.durable = Some(lap());
    for (index, ran) in made.iter().enumerate() {
        let said = {
            let text = if ran.stdout.trim().is_empty() {
                ran.stderr.trim()
            } else {
                ran.stdout.trim()
            };
            text.split('\n').next_back().unwrap_or("").to_string()
        };
        if ran.status == 0 && !said.is_empty() {
            durable.push(format!("{}: {said}", stores[index].service));
        } else {
            let why = if said.is_empty() {
                format!("exit {}", ran.status)
            } else {
                said
            };
            not_durable.push(format!(
                "{} could not be made durable ({why})",
                stores[index].service
            ));
        }
    }
    if !not_durable.is_empty() {
        return Frozen {
            ok: false,
            durable,
            not_durable: Some(not_durable),
            ms: Some(ms),
            ..Default::default()
        };
    }
    let paused_stores = if stores.is_empty() {
        RunOut::default()
    } else {
        run([
            vec!["pause".to_string()],
            stores.iter().map(|r| r.id.clone()).collect(),
        ]
        .concat())
        .await
    };
    ms.pause_stores = Some(lap());
    if paused.status == 0 && paused_stores.status == 0 {
        return Frozen {
            ok: true,
            frozen: running.iter().map(|row| row.name.clone()).collect(),
            durable,
            ms: Some(ms),
            ..Default::default()
        };
    }
    let detail = if paused_stores.stderr.trim().is_empty() {
        last_line(&paused.stderr)
    } else {
        last_line(&paused_stores.stderr)
    };
    let Some(after) = containers_listed(run, project).await else {
        return Frozen {
            ok: false,
            durable,
            detail: Some(format!("{detail}; then {NOT_LISTED}")),
            ms: Some(ms),
            ..Default::default()
        };
    };
    let after: Vec<Container> = after
        .into_iter()
        .filter(|row| row.service != keep)
        .collect();
    match after
        .iter()
        .find(|row| row.state == "running" || row.state == "restarting")
    {
        Some(left) => Frozen {
            ok: false,
            durable,
            container: Some(left.name.clone()),
            detail: Some(detail),
            ms: Some(ms),
            ..Default::default()
        },
        None => Frozen {
            ok: true,
            frozen: after
                .iter()
                .filter(|row| row.state == "paused")
                .map(|row| row.name.clone())
                .collect(),
            durable,
            ms: Some(ms),
            ..Default::default()
        },
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Thawed {
    pub ok: bool,
    pub thawed: Vec<String>,
    pub missing: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Thaws every frozen container of the project; `missing` names the ones not running afterwards.
pub async fn thaw_workload(run: &DockerRun, project: &str, keep: &str) -> Thawed {
    let not_listed = || Thawed {
        ok: false,
        detail: Some(NOT_LISTED.into()),
        ..Default::default()
    };
    let Some(listed) = containers_listed(run, project).await else {
        return not_listed();
    };
    let paused: Vec<Container> = listed
        .into_iter()
        .filter(|row| row.service != keep && row.state == "paused")
        .collect();
    let ran = if paused.is_empty() {
        RunOut::default()
    } else {
        run([
            vec!["unpause".to_string()],
            paused.iter().map(|r| r.id.clone()).collect(),
        ]
        .concat())
        .await
    };
    let Some(after) = containers_listed(run, project).await else {
        return Thawed {
            thawed: paused.into_iter().map(|row| row.name).collect(),
            ..not_listed()
        };
    };
    let after: Vec<Container> = after
        .into_iter()
        .filter(|row| row.service != keep)
        .collect();
    let stuck: Vec<&Container> = after.iter().filter(|row| row.state == "paused").collect();
    let missing = after
        .iter()
        .filter(|row| {
            row.state != "running"
                && row.state != "paused"
                && !(row.state == "exited" && row.exit_code == 0)
                && row.state != "created"
        })
        .map(|row| row.name.clone())
        .collect();
    let detail = stuck.first().map(|row| {
        let why = if ran.stderr.is_empty() {
            String::new()
        } else {
            format!(" ({})", last_line(&ran.stderr))
        };
        format!("{} is still frozen{why}", row.name)
    });
    Thawed {
        ok: stuck.is_empty(),
        thawed: paused.into_iter().map(|row| row.name).collect(),
        missing,
        detail,
    }
}

/// How long a container's own check may take: its healthcheck read, and the check itself.
pub const OWN_CHECK_INSPECT: Duration = Duration::from_secs(10);
pub const OWN_CHECK_RUN: Duration = Duration::from_secs(30);

/// Runs a container's own health check now, as Docker would at its next tick: `Some(true)` passed, `Some(false)`
/// failed, `None` not known (its healthcheck could not be read, or a step did not answer in its bound). Each step is
/// bounded, and a failed inspect is not known, not a failed check.
pub async fn own_check(run: &DockerRun, name: &str) -> Option<bool> {
    let found = tokio::time::timeout(
        OWN_CHECK_INSPECT,
        run(strings([
            "inspect",
            name,
            "--format",
            "{{json .Config.Healthcheck.Test}}",
        ])),
    )
    .await
    .ok()?;
    if found.status != 0 {
        return None;
    }
    let Ok(serde_json::Value::Array(test)) =
        serde_json::from_str::<serde_json::Value>(found.stdout.trim())
    else {
        return Some(false);
    };
    if test.len() < 2 {
        return Some(false);
    }
    let text = |v: &serde_json::Value| {
        v.as_str()
            .map(String::from)
            .unwrap_or_else(|| v.to_string())
    };
    let argv: Vec<String> = match test[0].as_str() {
        Some("CMD-SHELL") => vec!["sh".into(), "-c".into(), text(&test[1])],
        Some("CMD") => test[1..].iter().map(text).collect(),
        _ => return Some(false),
    };
    let mut args = vec!["exec".to_string(), name.to_string()];
    args.extend(argv);
    let ran = tokio::time::timeout(OWN_CHECK_RUN, run(args)).await.ok()?;
    Some(ran.status == 0)
}

/// [`own_check`] passed (not known is not passed).
pub async fn own_check_passes(run: &DockerRun, name: &str) -> bool {
    own_check(run, name).await == Some(true)
}

pub type CheckFn = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct HealthBack {
    pub ok: bool,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<Vec<String>>,
}

/// After a thaw: waits until every workload container's health check passes, running each one's own check at once
/// rather than waiting for Docker's tick.
pub async fn health_back(
    run: &DockerRun,
    project: &str,
    keep: &str,
    timeout_ms: u64,
    every_ms: u64,
    check: CheckFn,
) -> HealthBack {
    let started = Instant::now();
    let mut passed: Vec<String> = Vec::new();
    loop {
        // A listing that failed is not known: nothing is judged this turn; the bound still holds.
        let Some(rows) = containers_listed(run, project).await else {
            let ms = started.elapsed().as_millis() as u64;
            if ms >= timeout_ms {
                return HealthBack {
                    ok: false,
                    ms,
                    lines: Some(vec![format!(
                        "{NOT_LISTED} {} s after the thaw",
                        (ms as f64 / 1000.0).round() as i64
                    )]),
                    checked: None,
                };
            }
            tokio::time::sleep(Duration::from_millis(every_ms)).await;
            continue;
        };
        let rows: Vec<Container> = rows.into_iter().filter(|row| row.service != keep).collect();
        if let Some(gone) = rows.iter().find(|row| {
            row.state != "running"
                && !(row.state == "exited" && row.exit_code == 0)
                && row.state != "created"
        }) {
            return HealthBack {
                ok: false,
                ms: started.elapsed().as_millis() as u64,
                lines: Some(vec![format!(
                    "{} is {} after the thaw",
                    gone.name, gone.state
                )]),
                checked: None,
            };
        }
        let waiting: Vec<&Container> = rows
            .iter()
            .filter(|row| {
                row.state == "running"
                    && !row.health.is_empty()
                    && row.health != "healthy"
                    && !passed.contains(&row.name)
            })
            .collect();
        let asked = Instant::now();
        let results =
            futures_util::future::join_all(waiting.iter().map(|row| check(row.name.clone()))).await;
        for (row, ok) in waiting.iter().zip(results) {
            if ok && !passed.contains(&row.name) {
                passed.push(row.name.clone());
            }
        }
        let still: Vec<&&Container> = waiting
            .iter()
            .filter(|row| !passed.contains(&row.name))
            .collect();
        let ms = started.elapsed().as_millis() as u64;
        if still.is_empty() {
            return HealthBack {
                ok: true,
                ms,
                lines: None,
                checked: (!passed.is_empty()).then_some(passed),
            };
        }
        if ms >= timeout_ms {
            let names = still
                .iter()
                .map(|row| format!("{} ({})", row.name, row.health))
                .collect::<Vec<_>>()
                .join(", ");
            return HealthBack {
                ok: false,
                ms,
                lines: Some(vec![format!(
                    "not healthy {} s after the thaw: {names}",
                    (ms as f64 / 1000.0).round() as i64
                )]),
                checked: None,
            };
        }
        let wait = (every_ms as f64).max(4.0 * asked.elapsed().as_millis() as f64);
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Small questions.
// ---------------------------------------------------------------------------------------------------------------

pub async fn restart_count(run: &DockerRun, name: &str) -> u64 {
    run(strings(["inspect", name, "--format", "{{.RestartCount}}"]))
        .await
        .stdout
        .trim()
        .parse()
        .unwrap_or(0)
}

/// A container's last `lines` lines, both streams, trailing space trimmed.
pub async fn container_logs(run: &DockerRun, name: &str, lines: usize) -> String {
    let out = run(strings([
        "logs".to_string(),
        "--tail".into(),
        lines.to_string(),
        name.into(),
    ]))
    .await;
    format!("{}{}", out.stdout, out.stderr)
        .trim_end()
        .to_string()
}

/// A container's last lines as Docker stamped them (both streams, not in order).
pub async fn stamped_logs(run: &DockerRun, name: &str, lines: usize) -> Vec<String> {
    let out = run(strings([
        "logs".to_string(),
        "--timestamps".into(),
        "--tail".into(),
        lines.to_string(),
        name.into(),
    ]))
    .await;
    format!("{}\n{}", out.stdout, out.stderr)
        .split('\n')
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// A service as `/logs` names it: the plan's name when the plan knows it, and its compose key.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogsService {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub key: String,
}

/// One container's state and last lines, for `/logs`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogsContainer {
    pub container: String,
    pub state: String,
    pub lines: Vec<String>,
}

/// What `/logs` found (`LogsFound`): the service asked for with each of its containers, or none of that name and
/// the services that have one. `build_log` is the daemon's, read beside.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogsFound {
    pub service: Option<LogsService>,
    pub containers: Vec<LogsContainer>,
    pub build_log: Option<Vec<String>>,
    pub services: Vec<String>,
}

static LOG_STAMP: LazyLock<Regex> =
    LazyLock::new(|| super::base::pattern::compile(r"^(\d{4}-\d{2}-\d{2}T\S+) "));

/// One service's containers (and its pre-deploy step's) with each one's state and
/// last lines. The service is asked for by its name or its compose key (exactly, then ignoring case), and found by
/// the project's and the service's Compose labels; a key the plan does not know (the engine's router, the bucket store)
/// is found by its containers. Lines are put in Docker's own order by its timestamps, which are then removed; a
/// line Docker did not stamp keeps its place after the stamped ones. Only `docker ps` and `docker logs` are run.
/// `Err` when Docker does not answer the listing.
pub async fn service_logs(
    run: &DockerRun,
    project: &str,
    known: &[(String, String)],
    service: &str,
    lines: usize,
    since: Option<&str>,
) -> Result<LogsFound, String> {
    let listed = run(ps_args(project)).await;
    if listed.status != 0 {
        let said = listed
            .stderr
            .trim()
            .split('\n')
            .next_back()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("docker ps ended with {}", listed.status));
        return Err(format!(
            "Docker did not list this project's containers: {said}"
        ));
    }
    let rows = container_rows(&listed.stdout);
    let lower = service.to_lowercase();
    let planned = known
        .iter()
        .find(|(name, key)| key == service || name == service)
        .or_else(|| {
            known
                .iter()
                .find(|(name, key)| key.to_lowercase() == lower || name.to_lowercase() == lower)
        });
    let key = planned
        .map(|(_, key)| key.clone())
        .unwrap_or_else(|| service.to_string());
    let owner = |s: &str| super::plan::predeploy_owner(s).to_string();
    let name_of = |s: &str| {
        known
            .iter()
            .find(|(_, k)| k == s)
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| s.to_string())
    };
    let mut services: Vec<String> = rows
        .iter()
        .map(|row| name_of(&owner(&row.service)))
        .collect();
    services.sort();
    services.dedup();
    let mut mine: Vec<&Container> = rows
        .iter()
        .filter(|row| row.service == key || owner(&row.service) == key)
        .collect();
    mine.sort_by(|a, b| {
        (a.service != owner(&a.service))
            .cmp(&(b.service != owner(&b.service)))
            .then_with(|| a.name.cmp(&b.name))
    });
    if mine.is_empty() {
        return Ok(LogsFound {
            service: planned.map(|(name, _)| LogsService {
                name: Some(name.clone()),
                key: key.clone(),
            }),
            services,
            ..Default::default()
        });
    }
    let reads = mine.iter().map(|row| {
        let mut args = strings(["logs", "--timestamps", "--tail"]);
        args.push(lines.to_string());
        if let Some(since) = since {
            args.push("--since".into());
            args.push(since.to_string());
        }
        args.push(row.id.clone());
        let run = run.clone();
        async move { run(args).await }
    });
    let logged = futures_util::future::join_all(reads).await;
    let containers = mine
        .iter()
        .zip(logged)
        .map(|(row, out)| {
            let text = format!("{}\n{}", out.stdout, out.stderr);
            let mut ordered: Vec<(String, usize, String)> = text
                .split('\n')
                .filter(|l| !l.is_empty())
                .enumerate()
                .map(|(index, line)| {
                    (
                        LOG_STAMP
                            .captures(line)
                            .map(|c| c[1].to_string())
                            .unwrap_or_else(|| "~".into()),
                        index,
                        line.to_string(),
                    )
                })
                .collect();
            ordered.sort();
            let cut = ordered.len().saturating_sub(lines);
            let lines = ordered[cut..]
                .iter()
                .map(|(_, _, line)| LOG_STAMP.replace(line, "").trim_end().to_string())
                .collect();
            let state = if row.state == "exited" {
                format!("exited {}", row.exit_code)
            } else {
                row.state.clone()
            };
            LogsContainer {
                container: row.name.clone(),
                state,
                lines,
            }
        })
        .collect();
    Ok(LogsFound {
        service: Some(LogsService {
            name: planned.map(|(name, _)| name.clone()),
            key,
        }),
        containers,
        build_log: None,
        services,
    })
}

/// Each container's address on its first network, by the id it was asked by (whole or short).
pub async fn container_addresses(run: &DockerRun, ids: &[String]) -> IndexMap<String, String> {
    let mut found = IndexMap::new();
    if ids.is_empty() {
        return found;
    }
    let mut args = strings([
        "inspect",
        "--format",
        "{{.Id}} {{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
    ]);
    args.extend(ids.iter().cloned());
    let ran = run(args).await;
    for line in ran.stdout.split('\n') {
        let mut parts = line.split_whitespace();
        let (Some(id), Some(address)) = (parts.next(), parts.next()) else {
            continue;
        };
        for asked in ids {
            if !asked.is_empty() && (id == asked || id.starts_with(asked.as_str())) {
                found.insert(asked.clone(), address.to_string());
            }
        }
    }
    found
}

/// The address of each container on the project's network, by name. A stopped one is left out.
pub async fn addresses_by_name(run: &DockerRun, names: &[String]) -> IndexMap<String, String> {
    let mut found = IndexMap::new();
    if names.is_empty() {
        return found;
    }
    let mut args = strings([
        "inspect",
        "--format",
        "{{.Name}} {{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
    ]);
    args.extend(names.iter().cloned());
    for line in run(args).await.stdout.split('\n') {
        let mut parts = line.split_whitespace();
        if let (Some(name), Some(address)) = (parts.next(), parts.next()) {
            found.insert(
                name.trim_start_matches('/').to_string(),
                address.to_string(),
            );
        }
    }
    found
}

/// The project's container ids (every state), sorted. Errors when Docker does not answer.
pub async fn workload_ids(run: &DockerRun, project: &str) -> Result<Vec<String>, String> {
    let listed = run(strings([
        "ps".to_string(),
        "-aq".into(),
        "--filter".into(),
        format!("label=com.docker.compose.project={project}"),
    ]))
    .await;
    if listed.status != 0 {
        return Err("Docker did not answer".into());
    }
    let mut ids: Vec<String> = listed
        .stdout
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    ids.sort();
    Ok(ids)
}

/// Whether a container of the project started or ended at or after `since_ms`, or is not well now. `None`: nothing
/// changed. Docker not answering is a change.
pub async fn workload_changed_since(
    run: &DockerRun,
    project: &str,
    since_ms: i64,
    recorded: Option<&[String]>,
    probed: Option<&[String]>,
) -> Option<String> {
    let Ok(ids) = workload_ids(run, project).await else {
        return Some("Docker did not answer".into());
    };
    if ids.is_empty() {
        return Some("no workload container exists".into());
    }
    if let Some(recorded) = recorded {
        if let Some(gone) = recorded.iter().find(|id| !ids.contains(*id)) {
            return Some(format!(
                "a container that was there when the check passed is gone ({})",
                gone.chars().take(12).collect::<String>()
            ));
        }
        if let Some(added) = ids.iter().find(|id| !recorded.contains(*id)) {
            return Some(format!(
                "a container has been made since the check passed ({})",
                added.chars().take(12).collect::<String>()
            ));
        }
    }
    let mut args = strings([
        "inspect",
        "--format",
        "{{.Name}}|{{.State.Status}}|{{.State.StartedAt}}|{{.State.FinishedAt}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}|{{.State.ExitCode}}|{{if .State.Health}}{{.State.Health.FailingStreak}}{{end}}",
    ]);
    args.extend(ids);
    let read = run(args).await;
    if read.status != 0 {
        return Some("Docker did not answer".into());
    }
    let clock = |t: &str| t.get(11..19).unwrap_or("").to_string();
    for line in read.stdout.split('\n').filter(|l| !l.is_empty()) {
        let parts: Vec<&str> = line.trim().split('|').collect();
        let part = |i: usize, default: &'static str| parts.get(i).copied().unwrap_or(default);
        let (name, status, started, finished, health, exit_code, streak) = (
            part(0, ""),
            part(1, ""),
            part(2, ""),
            part(3, ""),
            part(4, ""),
            part(5, "0"),
            part(6, ""),
        );
        let label = name.trim_start_matches('/');
        if status == "restarting" || status == "dead" || status == "paused" {
            return Some(format!("{label} is {status}"));
        }
        let behind = health == "unhealthy"
            && streak == "0"
            && probed.is_some_and(|p| p.iter().any(|n| n == label));
        if status == "running" && !health.is_empty() && health != "healthy" && !behind {
            return Some(format!("{label} is {health} now"));
        }
        if status == "exited" && exit_code != "0" {
            return Some(format!("{label} is down (it ended with {exit_code})"));
        }
        if super::base::clock::ms_of(started).is_some_and(|t| t >= since_ms) {
            return Some(format!("{label} started at {}", clock(started)));
        }
        if super::base::clock::ms_of(finished).is_some_and(|t| t >= since_ms) {
            return Some(format!("{label} ended at {}", clock(finished)));
        }
    }
    None
}

/// Of `names`, the containers Docker does not call healthy now. Docker not answering leaves every name behind.
pub async fn health_behind(run: &DockerRun, names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let mut args = strings([
        "inspect",
        "--format",
        "{{.Name}}|{{.State.Status}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}",
    ]);
    args.extend(names.iter().cloned());
    let read = run(args).await;
    if read.status != 0 {
        return names.to_vec();
    }
    read.stdout
        .split('\n')
        .filter(|l| !l.is_empty())
        .filter_map(|line| {
            let parts: Vec<&str> = line.trim().split('|').collect();
            let status = parts.get(1).copied().unwrap_or("");
            let health = parts.get(2).copied().unwrap_or("");
            (status == "running" && !health.is_empty() && health != "healthy").then(|| {
                parts
                    .first()
                    .copied()
                    .unwrap_or("")
                    .trim_start_matches('/')
                    .to_string()
            })
        })
        .collect()
}

/// A `docker` call that could not be started or was cut at its bound: its answer is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAnswered(pub String);

impl std::fmt::Display for NotAnswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Docker did not answer: {}", self.0)
    }
}

impl std::error::Error for NotAnswered {}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningFor {
    pub name: String,
    pub running: bool,
    pub for_ms: i64,
}

/// Whether each container runs, and for how long it has. A container Docker does not know is not running. `Err`
/// when Docker could not be asked or did not answer in its bound: not known, which is not "not running".
pub async fn running_for(
    run: &DockerRun,
    names: &[String],
) -> Result<Vec<RunningFor>, NotAnswered> {
    let mut args = strings([
        "inspect",
        "--format",
        "{{.Name}} {{.State.Running}} {{.State.StartedAt}}",
    ]);
    args.extend(names.iter().cloned());
    let found = run(args).await;
    if let Some(why) = found.error {
        return Err(NotAnswered(why));
    }
    let now = super::base::clock::now_ms();
    let mut rows: HashMap<String, (bool, i64)> = HashMap::new();
    for line in found.stdout.split('\n') {
        let parts: Vec<&str> = line.trim().split(' ').collect();
        let Some(name) = parts.first().filter(|n| !n.is_empty()) else {
            continue;
        };
        let started = parts
            .get(2)
            .and_then(|t| super::base::clock::ms_of(t))
            .unwrap_or(now);
        rows.insert(
            name.trim_start_matches('/').to_string(),
            (parts.get(1) == Some(&"true"), now - started),
        );
    }
    Ok(names
        .iter()
        .map(|name| {
            let (running, for_ms) = rows.get(name).copied().unwrap_or((false, 0));
            RunningFor {
                name: name.clone(),
                running,
                for_ms,
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------------------------
// Log lines.
// ---------------------------------------------------------------------------------------------------------------

static STAMP: LazyLock<Regex> = LazyLock::new(|| {
    super::base::pattern::compile(
        r"^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]+))?Z ",
    )
});

/// The time Docker wrote before a log line, in epoch ms; `None` for a line without one.
pub fn log_line_time(line: &str) -> Option<i64> {
    let stamp = STAMP.captures(line)?;
    let at = chrono::NaiveDateTime::parse_from_str(&stamp[1], "%Y-%m-%dT%H:%M:%S").ok()?;
    let fraction: f64 = format!("0.{}", stamp.get(2).map_or("0", |m| m.as_str()))
        .parse()
        .unwrap_or(0.0);
    Some(at.and_utc().timestamp_millis() + (fraction * 1000.0).floor() as i64)
}

static REQUEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    super::base::pattern::compile(
        r"\b(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\b\s+\S+.*\b[1-5][0-9][0-9]\b",
    )
});

/// Whether a line of output is a request's (an access log line). Pure.
pub fn request_line(text: &str) -> bool {
    REQUEST_LINE.is_match(text)
}

/// A line without Docker's timestamp and without colour codes.
pub fn line_text(line: &str) -> String {
    static LEAD: LazyLock<Regex> =
        LazyLock::new(|| super::base::pattern::compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T\S+Z "));
    static COLOUR: LazyLock<Regex> =
        LazyLock::new(|| super::base::pattern::compile("\u{1b}\\[[0-9;]*[A-Za-z]"));
    let text = LEAD.replace(line, "");
    COLOUR.replace_all(&text, "").trim().to_string()
}

/// A line as compared between a start and a reload: no stamp, every run of digits one sign.
pub fn line_shape(line: &str) -> String {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| super::base::pattern::compile("[0-9]+"));
    DIGITS.replace_all(&line_text(line), "#").into_owned()
}

/// The first thing a container printed when it last started, in `line_shape`; `None` when nothing or a request.
pub async fn startup_line(run: &DockerRun, name: &str) -> Option<String> {
    let started = run(strings([
        "inspect",
        "--format",
        "{{.State.StartedAt}}",
        name,
    ]))
    .await
    .stdout
    .trim()
    .to_string();
    let at = super::base::clock::ms_of(&started)?;
    let logged = run(strings([
        "logs".to_string(),
        "--timestamps".into(),
        "--since".into(),
        format!("{:.3}", at as f64 / 1000.0),
        "--until".into(),
        format!("{:.3}", (at + 20_000) as f64 / 1000.0),
        name.into(),
    ]))
    .await;
    let joined = format!("{}\n{}", logged.stdout, logged.stderr);
    let mut lines: Vec<&str> = joined
        .split('\n')
        .filter(|l| log_line_time(l).is_some())
        .collect();
    lines.sort();
    let first = lines.into_iter().find(|l| !line_text(l).is_empty())?;
    (!request_line(&line_text(first))).then(|| line_shape(first))
}

/// The stamp Docker wrote before a container's last log line, as written.
pub async fn last_log_stamp(run: &DockerRun, name: &str) -> Option<String> {
    static LEAD: LazyLock<Regex> =
        LazyLock::new(|| super::base::pattern::compile(r"^([0-9]{4}-[0-9]{2}-[0-9]{2}T\S+Z) "));
    let logged = run(strings(["logs", "--timestamps", "--tail", "1", name])).await;
    let joined = format!("{}\n{}", logged.stdout, logged.stderr);
    let mut stamps: Vec<String> = joined
        .split('\n')
        .filter_map(|l| LEAD.captures(l).map(|c| c[1].to_string()))
        .collect();
    stamps.sort();
    stamps.pop()
}

/// What each container wrote since `since_ms`, stamps removed, at most `count` lines each. Not yet safe to print.
pub async fn lines_since(
    run: &DockerRun,
    names: &[String],
    since_ms: i64,
    count: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for name in names {
        let logged = run(strings([
            "logs".to_string(),
            "--timestamps".into(),
            "--since".into(),
            format!("{:.3}", since_ms as f64 / 1000.0),
            "--tail".into(),
            count.to_string(),
            name.clone(),
        ]))
        .await;
        for line in format!("{}\n{}", logged.stdout, logged.stderr).split('\n') {
            if log_line_time(line).is_some_and(|at| at >= since_ms) {
                let rest = line.split_once(' ').map_or("", |(_, r)| r);
                lines.push(rest.trim_end().to_string());
            }
        }
    }
    lines.into_iter().filter(|l| !l.is_empty()).collect()
}

/// A follower of a container's output; dropping it or `stop()` ends it.
pub struct LogFollower {
    task: JoinHandle<()>,
}

impl LogFollower {
    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for LogFollower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn pump_lines(
    mut child: tokio::process::Child,
    on_line: Arc<Mutex<dyn FnMut(String) + Send>>,
) {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = |stream: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| {
        let on_line = on_line.clone();
        async move {
            let Some(stream) = stream else { return };
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut f) = on_line.lock() {
                    f(line);
                }
            }
        }
    };
    let out = read(stdout.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>));
    let err = read(stderr.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>));
    tokio::join!(out, err);
    let _ = child.wait().await;
}

pub mod exec;
pub mod output_watch;
pub use output_watch::OutputWatch;

/// The output watches, by the project's slug and the `docker` it asks (its runner's address).
type Watches = HashMap<(String, usize), Arc<OutputWatch>>;
static WATCHES: LazyLock<Mutex<Watches>> = LazyLock::new(Default::default);

/// The daemon's one [`OutputWatch`] for a Compose project over a `docker`: kept across
/// syncs, so a follower started for one edit serves the next, until its stack stops ([`forget_output_watches`]).
pub fn output_watch_for(slug: &str, run: &DockerRun) -> Arc<OutputWatch> {
    let key = (slug.to_string(), Arc::as_ptr(run) as *const () as usize);
    let mut watches = WATCHES.lock_anyway();
    watches
        .entry(key)
        .or_insert_with(|| OutputWatch::over(run.clone()))
        .clone()
}

/// The output watches of the Compose project `slug` let go (its stack stopped).
pub fn forget_output_watches(slug: &str) {
    WATCHES.lock_anyway().retain(|(have, _), _| have != slug);
}

/// A follower over a scripted `docker` (a test's: it has no stream to follow): `docker logs --timestamps --since
/// <since> <name>` asked every 100 ms, each line not passed on before passed on, as Docker's `--since` would hold
/// them (stamped at or after `since`). Never ends by itself.
pub fn follow_by_asking(
    run: DockerRun,
    name: &str,
    since: &str,
    mut on_line: impl FnMut(String) + Send + 'static,
) -> LogFollower {
    let since_ms = since
        .parse::<f64>()
        .map(|s| (s * 1000.0) as i64)
        .ok()
        .or_else(|| super::base::clock::ms_of(since))
        .unwrap_or(0);
    let args = strings(["logs", "--timestamps", "--since", since, name]);
    let task = tokio::spawn(async move {
        let mut passed = 0usize;
        loop {
            let logged = run(args.clone()).await;
            let lines: Vec<String> = format!("{}\n{}", logged.stdout, logged.stderr)
                .split('\n')
                .filter(|l| log_line_time(l).is_some_and(|at| at >= since_ms))
                .map(str::to_string)
                .collect();
            for line in lines.iter().skip(passed) {
                on_line(line.clone());
            }
            passed = passed.max(lines.len());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    LogFollower { task }
}

/// `docker logs --timestamps --since <since> --follow <name>`, a line at a time (both streams); `on_end` when it
/// ends by itself.
pub fn follow_logs_since(
    name: &str,
    since: &str,
    on_line: impl FnMut(String) + Send + 'static,
    on_end: impl FnOnce() + Send + 'static,
) -> LogFollower {
    let args = strings(["logs", "--timestamps", "--since", since, "--follow", name]);
    let on_line: Arc<Mutex<dyn FnMut(String) + Send>> = Arc::new(Mutex::new(on_line));
    let task = tokio::spawn(async move {
        let child = exec::stream("docker", &args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        if let Ok(child) = child {
            pump_lines(child, on_line).await;
        }
        on_end();
    });
    LogFollower { task }
}

// ---------------------------------------------------------------------------------------------------------------
// Container events.
// ---------------------------------------------------------------------------------------------------------------

/// `docker events`, tied to this process: the shell holds this process's end of a pipe as its stdin; when it closes
/// (by `close()` or because this process died), `cat` ends and the watcher is killed.
/// Spelled so because of what was found live: `( cat …; kill … ) <&0 … &` reads the caller's pipe only where `sh`
/// is bash. Where `sh` is dash (Debian, the machines), an asynchronous list's standard input is /dev/null
/// before its own redirections, so `<&0` is /dev/null: `cat` ends at once and kills `docker events` as soon as it
/// starts, and no event is ever heard. The pipe is kept on fd 3 before anything is put in the background.
pub const EVENTS_TETHER: &str = r#"exec 3<&0; docker "$@" & child=$!; ( cat <&3 >/dev/null; kill "$child" 2>/dev/null ) >/dev/null 2>&1 & wait "$child""#;
/// The tether with `<&0` on the background list, for the test that shows why [`EVENTS_TETHER`] keeps the pipe on
/// fd 3.
#[cfg(test)]
const STDIN_EVENTS_TETHER: &str = r#"docker "$@" & child=$!; ( cat >/dev/null; kill "$child" 2>/dev/null ) <&0 >/dev/null 2>&1 & wait "$child""#;

const WATCHED_EVENTS: [&str; 7] = [
    "create",
    "start",
    "die",
    "destroy",
    "health_status",
    "kill",
    "stop",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerEvent {
    /// start, die, create, destroy, kill, stop, or `health_status: healthy` / `health_status: unhealthy`.
    pub action: String,
    pub service: String,
    pub name: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// ms since the epoch, Docker's clock.
    pub at: i64,
}

/// One line of `docker events --format '{{json .}}'`, as Docker writes it: the action, the actor's id and its
/// attributes (all strings), the time in nanoseconds (and seconds).
#[derive(Deserialize)]
struct RawEvent {
    #[serde(rename = "Action", default)]
    action: String,
    #[serde(rename = "Actor", default)]
    actor: RawActor,
    #[serde(rename = "timeNano", default)]
    time_nano: i64,
    #[serde(default)]
    time: i64,
}

#[derive(Default, Deserialize)]
struct RawActor {
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(rename = "Attributes", default)]
    attributes: HashMap<String, String>,
}

/// One line of `docker events --format '{{json .}}'` as a container event; `None` for anything else.
pub fn parse_container_event(line: &str) -> Option<ContainerEvent> {
    if !line.starts_with('{') {
        return None;
    }
    let raw: RawEvent = serde_json::from_str(line).ok()?;
    if raw.action.is_empty() || raw.action.starts_with("exec_") {
        return None;
    }
    let attribute = |name: &str| raw.actor.attributes.get(name).cloned().unwrap_or_default();
    // Milliseconds, rounded from the nanoseconds; the whole seconds where an event carries only those.
    let at = if raw.time_nano != 0 {
        (raw.time_nano + 500_000) / 1_000_000
    } else {
        raw.time * 1000
    };
    Some(ContainerEvent {
        service: attribute("com.docker.compose.service"),
        name: attribute("name"),
        id: raw.actor.id.chars().take(12).collect(),
        exit_code: raw
            .actor
            .attributes
            .get("exitCode")
            .and_then(|code| code.trim().parse().ok()),
        action: raw.action,
        at,
    })
}

/// Where container events come from: Docker's own stream, or a test's.
pub trait EventSource: Send + Sync {
    /// Resolves at the next event (at once when one came since the last wait), or after `ms`.
    fn wait(&self, ms: u64) -> BoxFuture<'_, ()>;
    /// The events since the last call, oldest first.
    fn drain(&self) -> Vec<ContainerEvent>;
    fn close(&self);
    /// Whether Docker's events are being had; without them a follower lists
    /// every turn and reads restart counts.
    fn live(&self) -> bool {
        true
    }
    /// How many times the stream has been opened; a source that is never reopened says 1.
    fn opened(&self) -> u64 {
        1
    }
    /// How many events it has heard in all (drained or not); a source that does not count says 0.
    fn heard(&self) -> u64 {
        0
    }
}

#[derive(Default)]
struct EventsState {
    queue: Vec<ContainerEvent>,
    pending: bool,
    live: bool,
    stdin: Option<tokio::process::ChildStdin>,
    /// Closed by its owner: a lasting stream is not opened again.
    closed: bool,
    /// How many times the stream has been opened (a lasting stream counts each reopening).
    opened: u64,
    /// How many events were heard in all.
    heard: u64,
}

/// The container events of one Compose project, as they happen (`docker events`).
pub struct ContainerEvents {
    state: Arc<Mutex<EventsState>>,
    notify: Arc<Notify>,
}

/// How long a lasting stream waits before it opens `docker events` again: the first time, and at most.
const REOPEN_FIRST_MS: u64 = 500;
const REOPEN_MOST_MS: u64 = 5000;

impl ContainerEvents {
    /// Starts watching. Needs a tokio runtime. If the stream cannot be had, `wait` is a plain sleep.
    pub fn new(project: &str) -> Self {
        let events = Self::idle();
        let (state, notify) = (events.state.clone(), events.notify.clone());
        let args = events_args(project);
        tokio::spawn(async move {
            let _ = stream_once(&args, &state, &notify, None).await;
        });
        events
    }

    /// Watching that outlives any one `docker events`: when the stream ends (Docker not answering yet at a
    /// machine's boot, or restarted under it), it is opened again until closed. The engine on the hosted path is
    /// started before Docker is, and its restart supervisor must hear every death from then on.
    pub fn lasting(project: &str) -> Self {
        Self::lasting_with(project, REOPEN_FIRST_MS, REOPEN_MOST_MS, None)
    }

    /// [`Self::lasting`], with its pauses and (for a test's stand-in `docker`) the `PATH` the stream runs with.
    fn lasting_with(project: &str, first_ms: u64, most_ms: u64, path: Option<String>) -> Self {
        let events = Self::idle();
        let (state, notify) = (events.state.clone(), events.notify.clone());
        let args = events_args(project);
        tokio::spawn(async move {
            let mut pause = first_ms;
            loop {
                if state.lock().map(|s| s.closed).unwrap_or(true) {
                    break;
                }
                // A stream that ran a while and ended is reopened at once; one that could not be had, after a pause
                // that grows to `most_ms`.
                let heard = stream_once(&args, &state, &notify, path.as_deref()).await;
                if state.lock().map(|s| s.closed).unwrap_or(true) {
                    break;
                }
                pause = if heard {
                    first_ms
                } else {
                    (pause * 2).min(most_ms)
                };
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
        });
        events
    }

    fn idle() -> Self {
        Self {
            state: Arc::new(Mutex::new(EventsState::default())),
            notify: Arc::new(Notify::new()),
        }
    }
}

fn events_args(project: &str) -> Vec<String> {
    let mut args = vec![
        "-c".to_string(),
        EVENTS_TETHER.into(),
        "sh".into(),
        "events".into(),
        "--filter".into(),
        format!("label=com.docker.compose.project={project}"),
        "--filter".into(),
        "type=container".into(),
    ];
    for event in WATCHED_EVENTS {
        args.push("--filter".into());
        args.push(format!("event={event}"));
    }
    args.push("--format".into());
    args.push("{{json .}}".into());
    args
}

/// One `docker events`, read to its end. `true` when it gave a line (it ran), `false` when it could not be had.
async fn stream_once(
    args: &[String],
    state: &Arc<Mutex<EventsState>>,
    notify: &Arc<Notify>,
    path: Option<&str>,
) -> bool {
    // The shell's input is the tether (EVENTS_TETHER): it is not killed with its handle, it ends when the tether
    // closes.
    let mut command = exec::stream("sh", args);
    command.kill_on_drop(false);
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let spawned = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return false;
    };
    let stdout = child.stdout.take();
    if let Ok(mut s) = state.lock() {
        if s.closed {
            return false;
        }
        s.live = true;
        s.opened += 1;
        s.stdin = child.stdin.take();
    }
    wake(state, notify);
    let mut heard = false;
    if let Some(stdout) = stdout {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            heard = true;
            if let Some(event) = parse_container_event(&line)
                && let Ok(mut s) = state.lock()
            {
                s.queue.push(event);
                s.heard += 1;
            }
            wake(state, notify);
        }
    }
    let _ = child.wait().await;
    if let Ok(mut s) = state.lock() {
        s.live = false;
        s.stdin = None;
    }
    wake(state, notify);
    heard
}

fn wake(state: &Mutex<EventsState>, notify: &Notify) {
    if let Ok(mut s) = state.lock() {
        s.pending = true;
    }
    notify.notify_waiters();
}

impl EventSource for ContainerEvents {
    /// Whether Docker's events are being had.
    fn live(&self) -> bool {
        self.state.lock().map(|s| s.live).unwrap_or(false)
    }

    /// How many times `docker events` has been opened.
    fn opened(&self) -> u64 {
        self.state.lock().map(|s| s.opened).unwrap_or(0)
    }

    fn heard(&self) -> u64 {
        self.state.lock().map(|s| s.heard).unwrap_or(0)
    }

    fn wait(&self, ms: u64) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Ok(mut s) = self.state.lock()
                && s.pending
            {
                s.pending = false;
                return;
            }
            tokio::select! {
                _ = notified => {
                    if let Ok(mut s) = self.state.lock() {
                        s.pending = false;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
            }
        })
    }

    fn drain(&self) -> Vec<ContainerEvent> {
        self.state
            .lock()
            .map(|mut s| std::mem::take(&mut s.queue))
            .unwrap_or_default()
    }

    fn close(&self) {
        // Closing the tether is what ends `docker events`.
        if let Ok(mut s) = self.state.lock() {
            s.stdin = None;
            s.live = false;
            s.closed = true;
        }
        self.notify.notify_waiters();
    }
}

impl Drop for ContainerEvents {
    fn drop(&mut self) {
        EventSource::close(self);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Restart supervision: each service's own policy, applied by the daemon instead of by Docker, so nothing restarts
// while the workspace is not open.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartDecision {
    pub restart: bool,
    pub after_ms: u64,
    pub why: String,
}

static ON_FAILURE: LazyLock<Regex> =
    LazyLock::new(|| super::base::pattern::compile(r"^on-failure(?::(\d+))?$"));

/// Whether a container that just exited is started again, and after how long, as Docker does it. Pure.
pub fn restart_decision(policy: &str, code: i64, asked: bool, restarts: u32) -> RestartDecision {
    let after_ms = 60_000u64.min(100 * 2u64.pow(restarts.min(10)));
    let no = |why: String| RestartDecision {
        restart: false,
        after_ms: 0,
        why,
    };
    if asked {
        return no("it was stopped on purpose".into());
    }
    if policy == "always" {
        return RestartDecision {
            restart: true,
            after_ms,
            why: "its policy is always".into(),
        };
    }
    let Some(limited) = ON_FAILURE.captures(policy) else {
        return no(if policy == "no" {
            "its policy is never".into()
        } else {
            format!("its policy ({policy}) is not one the engine restarts for")
        });
    };
    if code == 0 {
        return no("it exited 0".into());
    }
    let limit = limited.get(1).and_then(|m| m.as_str().parse::<u64>().ok());
    if limit.is_some_and(|limit| restarts as u64 >= limit) {
        return no(format!(
            "it has been restarted {restarts} time{}, its limit",
            if restarts == 1 { "" } else { "s" }
        ));
    }
    RestartDecision {
        restart: true,
        after_ms,
        why: format!("it exited {code} and its policy is on-failure"),
    }
}

/// An apply's own wait, on the workspace path: a container of the wave that exits on start is started again by its
/// labelled policy, while the wave may still be tried.
pub struct WaveRetries {
    due: HashMap<String, i64>,
    asking: HashSet<String>,
    started: HashSet<String>,
    run: DockerRun,
}

impl WaveRetries {
    pub fn new(run: DockerRun) -> Self {
        Self {
            due: HashMap::new(),
            asking: HashSet::new(),
            started: HashSet::new(),
            run,
        }
    }

    /// A new container of the wave exited non-zero: `crashed` such exits so far, of `limit` allowed. True when it
    /// will be started again.
    pub async fn died(&mut self, id: &str, code: i64, crashed: u32, limit: u32, now: i64) -> bool {
        self.started.remove(id);
        if crashed >= limit {
            return false;
        }
        self.asking.insert(id.to_string());
        let labelled = (self.run)(strings([
            "inspect".to_string(),
            "--format".into(),
            format!("{{{{index .Config.Labels \"{RESTART_LABEL}\"}}}}"),
            id.into(),
        ]))
        .await;
        let policy = if labelled.status == 0 {
            labelled.stdout.trim().to_string()
        } else {
            String::new()
        };
        let decision = restart_decision(&policy, code, false, crashed.saturating_sub(1));
        if decision.restart {
            self.due
                .insert(id.to_string(), now + decision.after_ms as i64);
        }
        self.asking.remove(id);
        decision.restart
    }

    pub fn has(&self, id: &str) -> bool {
        self.due.contains_key(id) || self.asking.contains(id) || self.started.contains(id)
    }

    pub fn exited(&mut self, id: &str) {
        self.started.remove(id);
    }

    /// Starts each container whose time has come; returns those started.
    pub async fn run(&mut self, now: i64) -> Vec<String> {
        let ready: Vec<String> = self
            .due
            .iter()
            .filter(|(_, at)| now >= **at)
            .map(|(id, _)| id.clone())
            .collect();
        let mut started = Vec::new();
        for id in ready {
            self.due.remove(&id);
            if (self.run)(strings(["start", id.as_str()])).await.status != 0 {
                continue;
            }
            self.started.insert(id.clone());
            started.push(id);
        }
        started
    }

    /// Milliseconds until the next restart is due; `None` (Infinity) when none is.
    pub fn next(&self, now: i64) -> Option<i64> {
        self.due.values().map(|at| at - now).min()
    }
}

/// Whether the supervisor may start a container now.
#[derive(Debug, Clone, PartialEq)]
pub enum Allowed {
    Yes,
    /// The workspace is not open (sealed, preparing or closing).
    NotOpen,
    /// The workspace is open and an apply is in hand.
    ApplyInHand,
    /// Another reason, such as the guard not verified.
    Because(String),
}

pub type MayStart = Arc<dyn Fn() -> BoxFuture<'static, Result<Allowed, String>> + Send + Sync>;

pub const NOT_OPEN: &str = "the workspace is not open (sealed, preparing or closing)";

/// Said when the workspace is open but an apply is in hand. [`NOT_OPEN`] would be untrue of an open workspace (api's replicas, recreated by the apply of a broken build and dead before that apply
/// ended, were said held because "the workspace is not open"). Held the same way: never owed (the apply in hand starts
/// or replaces the containers itself).
pub const APPLY_IN_HAND: &str =
    "an apply was in hand when it died (the apply starts or replaces the containers itself)";

/// A refusal the lock or the apply in hand answers for, not one the supervisor owes a start after.
fn finished_by_others(refused: &str) -> bool {
    refused == NOT_OPEN || refused == APPLY_IN_HAND
}

/// `/state.restarts.<service>`: how a service's restart policy stands. `gaveUp`: its restarts ran out and it was left
/// down.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartsSaid {
    pub restarts: u32,
    pub limit: Option<u32>,
    pub gave_up: bool,
    pub why: String,
    pub at: String,
    /// What the container printed before the death that was heard, the lines that say why
    /// (devmode::classify::keep_why over its last 60). Absent when no death was heard (a restart at a look).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SupervisorLog {
    pub at: i64,
    pub container: String,
    /// `restarted` or `left`.
    pub did: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotStarted {
    pub at: i64,
    pub container: String,
    pub why: String,
}

#[derive(Default)]
struct SupervisorState {
    restarts: HashMap<String, u32>,
    /// `/state.restarts`: by service, how its restarts stand, the newest decision last.
    said: BTreeMap<String, RestartsSaid>,
    started_at: HashMap<String, i64>,
    asked: HashMap<String, i64>,
    log: Vec<SupervisorLog>,
    held: Vec<NotStarted>,
    owed: IndexMap<String, String>,
    held_ids: IndexMap<String, String>,
    last_change: Option<(i64, String)>,
    closed: bool,
    timers: Vec<JoinHandle<()>>,
    retry_task: Option<JoinHandle<()>>,
}

struct SupervisorShared {
    project: String,
    allowed: MayStart,
    run: DockerRun,
    events: Arc<dyn EventSource>,
    held_file: Option<PathBuf>,
    owner: String,
    retry_ms: u64,
    state: Mutex<SupervisorState>,
}

/// Where the restart counts are kept beside the held record (`restarts.json`: container id -> restarts), so a
/// supervisor made again (another project's apply, the engine started again) goes on counting where it was.
fn counts_file(held_file: &Option<PathBuf>) -> Option<PathBuf> {
    held_file
        .as_ref()
        .map(|f| f.with_file_name("restarts.json"))
}

/// Applies each container's labelled restart policy for one Compose project, only while `allowed` says so. Every
/// question to Docker is awaited off the caller's path.
#[derive(Clone)]
pub struct RestartSupervisor {
    shared: Arc<SupervisorShared>,
    loop_task: Arc<Mutex<Option<JoinHandle<()>>>>,
}

pub struct SupervisorOptions {
    pub run: DockerRun,
    pub events: Arc<dyn EventSource>,
    /// `W/not-started.json`: what the guard held, for the daemon after this one.
    pub held_file: Option<PathBuf>,
    /// The machine id that owns `held_file`'s record.
    pub owner: String,
    pub retry_ms: u64,
}

impl RestartSupervisor {
    /// What its stream of Docker's events has heard, for a reader that lists the project only when something
    /// happened: `(project, times opened, events heard)`, or `None` while the stream is not being had (then nothing
    /// is known to be unchanged).
    pub fn events_mark(&self) -> Option<(String, u64, u64)> {
        let events = &self.shared.events;
        events
            .live()
            .then(|| (self.shared.project.clone(), events.opened(), events.heard()))
    }

    /// Starts supervising with Docker's own events and `docker`.
    pub fn start(
        project: &str,
        allowed: MayStart,
        held_file: Option<PathBuf>,
        owner: &str,
    ) -> Self {
        Self::with(
            project,
            allowed,
            SupervisorOptions {
                run: real_docker(),
                events: Arc::new(ContainerEvents::lasting(project)),
                held_file,
                owner: owner.to_string(),
                retry_ms: 30_000,
            },
        )
    }

    /// A supervisor of `project` that hears nothing and runs nothing, for a test that says what it decided.
    #[cfg(test)]
    pub fn quiet(project: &str) -> Self {
        struct Quiet;
        impl EventSource for Quiet {
            fn wait(&self, ms: u64) -> BoxFuture<'_, ()> {
                Box::pin(tokio::time::sleep(Duration::from_millis(ms.min(50))))
            }
            fn drain(&self) -> Vec<ContainerEvent> {
                Vec::new()
            }
            fn close(&self) {}
        }
        let run: DockerRun = Arc::new(|_args: Vec<String>| {
            Box::pin(async {
                RunOut {
                    status: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                    error: None,
                }
            }) as BoxFuture<'static, RunOut>
        });
        Self::with(
            project,
            Arc::new(|| Box::pin(async { Ok(Allowed::Yes) })),
            SupervisorOptions {
                run,
                events: Arc::new(Quiet),
                held_file: None,
                owner: String::new(),
                retry_ms: 600_000,
            },
        )
    }

    /// What `died` records of a container (its Compose name) at its policy's limit, for a test.
    #[cfg(test)]
    pub fn gave_up(&self, container: &str, policy: &str, count: u32, why: &str) {
        let service = self.shared.service_of(container);
        self.shared.said_of(&service, policy, count, true, why);
    }

    pub fn with(project: &str, allowed: MayStart, options: SupervisorOptions) -> Self {
        let shared = Arc::new(SupervisorShared {
            project: project.to_string(),
            allowed,
            run: options.run,
            events: options.events,
            held_file: options.held_file,
            owner: options.owner,
            retry_ms: options.retry_ms,
            state: Mutex::new(SupervisorState::default()),
        });
        // The counts a supervisor before this one kept (they are the containers', not this supervisor's).
        if let Some(kept) = counts_file(&shared.held_file)
            .and_then(|f| super::base::file::read_json::<HashMap<String, u32>>(&f))
        {
            shared.lock().restarts = kept;
        }
        let looped = shared.clone();
        let task = tokio::spawn(async move { supervise(looped).await });
        Self {
            shared,
            loop_task: Arc::new(Mutex::new(Some(task))),
        }
    }

    /// What it did, newest last.
    #[cfg(test)]
    pub fn log(&self) -> Vec<SupervisorLog> {
        self.shared.lock().log.clone()
    }

    /// The containers a policy would have started that were not, because starting was not allowed: newest last, at
    /// most fifty.
    pub fn not_started(&self) -> Vec<NotStarted> {
        self.shared.lock().held.clone()
    }

    /// `/state.restarts`: by service, how its restart policy stands; empty when nothing was
    /// restarted or given up.
    pub fn restarts_said(&self) -> BTreeMap<String, RestartsSaid> {
        self.shared.lock().said.clone()
    }

    /// The last death, start or removal seen, if at or after `since_ms`.
    pub fn changed_since(&self, since_ms: i64) -> Option<String> {
        self.shared
            .lock()
            .last_change
            .as_ref()
            .filter(|(at, _)| *at >= since_ms)
            .map(|(_, what)| what.clone())
    }

    /// Asks again for what the guard held: started when it may be.
    pub async fn retry(&self) -> Vec<String> {
        retry(&self.shared).await
    }

    /// At the daemon's start: a service that should be running and is not is started by its policy, if allowed.
    pub async fn reconcile(&self) -> Vec<String> {
        let shared = &self.shared;
        let ask = || {
            (shared.run)(strings([
                "ps".to_string(),
                "-a".into(),
                "--filter".into(),
                format!("label=com.docker.compose.project={}", shared.project),
                "--filter".into(),
                "status=exited".into(),
                "--format".into(),
                format!(
                    "{{{{.ID}}}}|{{{{.Names}}}}|{{{{.Label \"{RESTART_LABEL}\"}}}}|{{{{.Status}}}}"
                ),
            ]))
        };
        // A listing that fails is not known: asked once more a second later; still failing, nothing is concluded
        // from it (nothing is started, and the next look asks again).
        let mut listed = ask().await;
        if listed.status != 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            listed = ask().await;
            if listed.status != 0 {
                return Vec::new();
            }
        }
        let kept = shared.kept();
        let mut due: Vec<(String, String)> = Vec::new();
        let mut policies: HashMap<String, String> = HashMap::new();
        for line in listed.stdout.split('\n').filter(|l| !l.is_empty()) {
            let parts: Vec<&str> = line.split('|').collect();
            let part = |i: usize| parts.get(i).copied().unwrap_or("");
            let (id, name, policy, status) = (part(0), part(1), part(2), part(3));
            let code: i64 = EXITED_IN_STATUS
                .captures(status)
                .and_then(|c| c[1].parse().ok())
                .unwrap_or(0);
            // An on-failure container that used its restarts is left as the supervisor left it (a look after the
            // stream opened again must not start it once more).
            let used = shared.lock().restarts.get(id).copied().unwrap_or(0);
            if policy.starts_with("on-failure")
                && !restart_decision(policy, code.max(1), false, used).restart
            {
                continue;
            }
            if policy == "always"
                || (policy.starts_with("on-failure") && code != 0 && code != 137 && code != 143)
                || (!policy.is_empty() && kept.contains(name))
            {
                due.push((id.to_string(), name.to_string()));
                policies.insert(id.to_string(), policy.to_string());
            }
        }
        if due.is_empty() {
            shared.keep();
            return Vec::new();
        }
        if let Some(refused) = shared.refusal().await {
            for (id, name) in &due {
                shared.hold(name, &refused, Some(id));
                if !finished_by_others(&refused) {
                    shared.owe(name, id);
                }
            }
            return Vec::new();
        }
        let mut started = Vec::new();
        for (id, name) in due {
            if shared.lock().closed {
                break;
            }
            if (shared.run)(strings(["start", id.as_str()])).await.status == 0 {
                let count = shared.count_restart(&id);
                shared.started(&name);
                let policy = policies.get(&id).map(String::as_str).unwrap_or("");
                let why = "it was down when the daemon started, and its policy says it runs";
                shared.say_restarted(&name, "found down at a look", policy, count, why);
                shared.said_of(&shared.service_of(&name), policy, count, false, why);
                started.push(name);
            }
        }
        shared.keep();
        started
    }

    pub fn close(&self) {
        {
            let mut state = self.shared.lock();
            state.closed = true;
            if let Some(task) = state.retry_task.take() {
                task.abort();
            }
            for timer in state.timers.drain(..) {
                timer.abort();
            }
        }
        self.shared.events.close();
        if let Ok(mut task) = self.loop_task.lock()
            && let Some(task) = task.take()
        {
            task.abort();
        }
    }
}

impl SupervisorShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, SupervisorState> {
        self.state.lock_anyway()
    }

    /// How a service's restarts stand, said for `/state.restarts`.
    fn said_of(&self, service: &str, policy: &str, count: u32, gave_up: bool, why: &str) {
        self.said_with(service, policy, count, gave_up, why, Vec::new());
    }

    /// [`Self::said_of`] with the lines the death left.
    fn said_with(
        &self,
        service: &str,
        policy: &str,
        count: u32,
        gave_up: bool,
        why: &str,
        lines: Vec<String>,
    ) {
        if service.is_empty() {
            return;
        }
        let limit = ON_FAILURE
            .captures(policy)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse().ok());
        self.lock().said.insert(
            service.to_string(),
            RestartsSaid {
                restarts: count,
                limit,
                gave_up,
                why: why.to_string(),
                at: super::base::clock::now_iso(),
                lines,
            },
        );
    }

    /// The service of a container by its Compose name (`<project>-<service>-<n>`).
    fn service_of(&self, name: &str) -> String {
        let rest = name
            .strip_prefix(&format!("{}-", self.project))
            .unwrap_or(name);
        match rest.rsplit_once('-') {
            Some((service, n)) if n.chars().all(|c| c.is_ascii_digit()) => service.to_string(),
            _ => rest.to_string(),
        }
    }

    /// One more restart of a container: counted and kept on disk. Returns the count now.
    fn count_restart(&self, id: &str) -> u32 {
        let (now, all) = {
            let mut state = self.lock();
            let n = state.restarts.entry(id.to_string()).or_insert(0);
            *n += 1;
            (*n, state.restarts.clone())
        };
        if let Some(file) = counts_file(&self.held_file)
            && let Ok(text) = serde_json::to_string(&all)
        {
            let _ = std::fs::write(file, text);
        }
        now
    }

    /// A restart, said in the engine's log with how it was found and the count against the policy's limit.
    fn say_restarted(&self, container: &str, how: &str, policy: &str, count: u32, why: &str) {
        let limit = ON_FAILURE
            .captures(policy)
            .and_then(|c| c.get(1))
            .map(|m| format!(" of {}", m.as_str()))
            .unwrap_or_default();
        if !cfg!(test) {
            eprintln!(
                "railway stack serve: {container} restarted ({how}, restart {count}{limit}): {why}"
            );
        }
        self.push_log_quiet(container, "restarted", why);
    }

    fn push_log(&self, container: &str, did: &str, why: &str) {
        // Said in the engine's own log too: a restart, or a death left, is otherwise not seen there.
        if !cfg!(test) {
            eprintln!("railway stack serve: {container} {did}: {why}");
        }
        self.push_log_quiet(container, did, why);
    }

    fn push_log_quiet(&self, container: &str, did: &str, why: &str) {
        let mut state = self.lock();
        state.log.push(SupervisorLog {
            at: now_ms(),
            container: container.to_string(),
            did: did.to_string(),
            why: why.to_string(),
        });
        let len = state.log.len();
        if len > 200 {
            state.log.drain(0..len - 200);
        }
    }

    async fn refusal(&self) -> Option<String> {
        match (self.allowed)().await {
            Ok(Allowed::Yes) => None,
            Ok(Allowed::NotOpen) => Some(NOT_OPEN.to_string()),
            Ok(Allowed::ApplyInHand) => Some(APPLY_IN_HAND.to_string()),
            Ok(Allowed::Because(why)) => Some(why),
            Err(error) => Some(error),
        }
    }

    fn keep(&self) {
        let Some(file) = &self.held_file else { return };
        let names: Vec<String> = self.lock().owed.keys().map(String::from).collect();
        if names.is_empty() {
            let _ = std::fs::remove_file(file);
            return;
        }
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = format!(
            "{{\"owner\":{},\"held\":{}}}\n",
            serde_json::to_string(&self.owner).unwrap_or_default(),
            serde_json::to_string(&names).unwrap_or_default()
        );
        let _ = std::fs::write(file, text);
    }

    fn kept(&self) -> HashSet<String> {
        let Some(file) = &self.held_file else {
            return HashSet::new();
        };
        let Ok(text) = std::fs::read_to_string(file) else {
            return HashSet::new();
        };
        let Ok(read) = serde_json::from_str::<serde_json::Value>(&text) else {
            return HashSet::new();
        };
        if read.get("owner").and_then(|o| o.as_str()) != Some(self.owner.as_str()) {
            return HashSet::new();
        }
        read.get("held")
            .and_then(|h| h.as_array())
            .map(|held| {
                held.iter()
                    .map(|v| {
                        v.as_str()
                            .map(String::from)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn hold(&self, container: &str, why: &str, id: Option<&str>) {
        let at = now_ms();
        {
            let mut state = self.lock();
            let id = id
                .map(String::from)
                .or_else(|| state.owed.get(container).cloned())
                .or_else(|| state.held_ids.get(container).cloned())
                .unwrap_or_default();
            if !id.is_empty() {
                state.held_ids.insert(container.to_string(), id);
            }
            if let Some(index) = state.held.iter().position(|row| row.container == container) {
                state.held.remove(index);
            }
            state.held.push(NotStarted {
                at,
                container: container.to_string(),
                why: why.to_string(),
            });
            if state.held.len() > 50 {
                state.held.remove(0);
            }
        }
        self.push_log(container, "left", why);
    }

    fn started(&self, container: &str) {
        let removed = {
            let mut state = self.lock();
            if let Some(index) = state.held.iter().position(|row| row.container == container) {
                state.held.remove(index);
            }
            state.owed.shift_remove(container).is_some()
        };
        if removed {
            self.keep();
        }
    }

    fn gone(&self, id: &str) {
        let mut state = self.lock();
        let matching: Vec<String> = state
            .held_ids
            .iter()
            .filter(|(_, held)| {
                !held.is_empty() && (id == *held || id.starts_with(*held) || held.starts_with(id))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        for name in matching {
            state.held_ids.shift_remove(&name);
            if let Some(index) = state.held.iter().position(|row| row.container == name) {
                state.held.remove(index);
            }
        }
    }

    fn owe(self: &Arc<Self>, container: &str, id: &str) {
        self.lock()
            .owed
            .insert(container.to_string(), id.to_string());
        self.keep();
        let mut state = self.lock();
        if state.retry_task.is_some() || state.closed {
            return;
        }
        let shared = self.clone();
        let every = Duration::from_millis(self.retry_ms.max(1));
        state.retry_task = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                retry(&shared).await;
                if shared.lock().retry_task.is_none() {
                    break;
                }
            }
        }));
    }

    async fn policy(&self, id: &str) -> Option<(String, String)> {
        let ran = (self.run)(strings([
            "inspect".to_string(),
            "--format".into(),
            format!("{{{{index .Config.Labels \"{RESTART_LABEL}\"}}}}|{{{{.Name}}}}"),
            id.into(),
        ]))
        .await;
        if ran.status != 0 {
            return None;
        }
        let out = ran.stdout.trim().to_string();
        let mut parts = out.splitn(2, '|');
        let policy = parts.next().unwrap_or("").to_string();
        let name = parts
            .next()
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        (!policy.is_empty()).then_some((policy, name))
    }
}

async fn retry(shared: &Arc<SupervisorShared>) -> Vec<String> {
    {
        let mut state = shared.lock();
        if state.owed.is_empty() || state.closed {
            // Dropping the handle lets the retry loop end at its next turn.
            state.retry_task = None;
            return Vec::new();
        }
    }
    let refused = shared.refusal().await;
    if shared.lock().closed {
        return Vec::new();
    }
    if let Some(refused) = refused {
        if !finished_by_others(&refused) {
            let names: Vec<String> = shared.lock().owed.keys().map(String::from).collect();
            for name in names {
                shared.hold(&name, &refused, None);
            }
        }
        return Vec::new();
    }
    let owed: Vec<(String, String)> = shared.lock().owed.clone().into_iter().collect();
    let mut started = Vec::new();
    for (name, id) in owed {
        let ran = (shared.run)(strings(["start", id.as_str()])).await;
        if ran.status == 0 {
            shared.push_log(
                &name,
                "restarted",
                "it was held until this machine's guard was verified, and its policy says it runs",
            );
            started.push(name.clone());
        } else {
            shared.push_log(&name, "left", "it is gone");
        }
        shared.started(&name);
    }
    started
}

async fn supervise(shared: Arc<SupervisorShared>) {
    let mut opened = shared.events.opened();
    loop {
        if shared.lock().closed {
            break;
        }
        shared.events.wait(5000).await;
        // The stream opened again (it was not to be had, or it ended): a death it did not hear is found by looking,
        // as at the daemon's start (`reconcile`).
        let now_opened = shared.events.opened();
        if now_opened > opened {
            opened = now_opened;
            let again = RestartSupervisor {
                shared: shared.clone(),
                loop_task: Arc::new(Mutex::new(None)),
            };
            tokio::spawn(async move {
                again.reconcile().await;
            });
        }
        if shared.lock().closed {
            break;
        }
        for event in shared.events.drain() {
            let now = now_ms();
            if matches!(event.action.as_str(), "die" | "start" | "destroy") {
                let did = match event.action.as_str() {
                    "die" => "died",
                    "start" => "started",
                    _ => "was removed",
                };
                let short: String = event.id.chars().take(12).collect();
                shared.lock().last_change = Some((now, format!("a container ({short}) {did}")));
            }
            match event.action.as_str() {
                "kill" | "stop" => {
                    shared
                        .lock()
                        .asked
                        .insert(event.id.clone(), if event.at != 0 { event.at } else { now });
                }
                "start" => {
                    // When Docker says it started (its event's own time), else when heard.
                    let at = if event.at != 0 { event.at } else { now };
                    shared.lock().started_at.insert(event.id.clone(), at);
                    shared.gone(&event.id);
                }
                "destroy" => {
                    {
                        let mut state = shared.lock();
                        state.restarts.remove(&event.id);
                        state.started_at.remove(&event.id);
                        state.asked.remove(&event.id);
                    }
                    shared.gone(&event.id);
                }
                "die" => {
                    died(
                        &shared,
                        &event.id,
                        event.exit_code.unwrap_or(0),
                        if event.at != 0 { event.at } else { now },
                    )
                    .await;
                }
                _ => {}
            }
        }
    }
}

/// The lines of a dead container that say why (its last 60, devmode::classify::keep_why), read before it is started
/// again (a start begins a new log tail).
async fn death_lines(run: &DockerRun, name: &str) -> Vec<String> {
    // The run that died only: since the container's start, from its watcher's last restart on (never an error an
    // earlier run printed).
    let started = run(strings([
        "inspect".to_string(),
        "-f".into(),
        "{{.State.StartedAt}}".into(),
        name.into(),
    ]))
    .await;
    let started = started.stdout.trim().to_string();
    let mut args = vec![
        "logs".to_string(),
        "--timestamps".into(),
        "--tail".into(),
        "60".into(),
    ];
    if !started.is_empty() && !started.starts_with("0001-") {
        args.extend(["--since".to_string(), started]);
    }
    args.push(name.to_string());
    let out = run(args).await;
    let stamped: Vec<String> = format!("{}{}", out.stdout, out.stderr)
        .lines()
        .map(str::to_string)
        .collect();
    let run_lines = output_watch::this_run(&output_watch::last_run_of(&stamped, 60));
    output_watch::keep_why(&run_lines, 12)
}

async fn died(shared: &Arc<SupervisorShared>, id: &str, code: i64, at: i64) {
    let Some((policy, name)) = shared.policy(id).await else {
        return;
    };
    let (decision, closed) = {
        let state = shared.lock();
        if state.closed {
            return;
        }
        // A start that ran ten seconds begins the wait before the next start again, as Docker's restart manager
        // does (moby restartmanager: `executionDuration >= 10s` resets its timeout, never its restart count). The
        // count of an on-failure policy is the container's for its life: three exits of on-failure:2 are one run and
        // two restarts, whatever each run lasted. (Reset here, a service that runs ten seconds before each failure
        // would be restarted for ever, found live.)
        let ran_long = at - state.started_at.get(id).copied().unwrap_or(0) > 10_000;
        let asked_at = state.asked.get(id).copied().unwrap_or(0);
        let asked = asked_at > 0 && at - asked_at < 15_000 && at >= asked_at - 1000;
        let count = state.restarts.get(id).copied().unwrap_or(0);
        let mut decision = restart_decision(&policy, code, asked, count);
        if decision.restart && ran_long {
            decision.after_ms = restart_decision(&policy, code, asked, 0).after_ms;
        }
        (decision, state.closed)
    };
    if closed {
        return;
    }
    // What it printed before it died: said beside the restart, so why it died is read, not only that it did.
    let lines = death_lines(&shared.run, &name).await;
    if !decision.restart {
        if decision.why.ends_with("its limit") {
            let used = shared.lock().restarts.get(id).copied().unwrap_or(0);
            shared.said_with(
                &shared.service_of(&name),
                &policy,
                used,
                true,
                &decision.why,
                lines,
            );
        }
        shared.push_log(&name, "left", &decision.why);
        return;
    }
    let (shared2, id2) = (shared.clone(), id.to_string());
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(decision.after_ms)).await;
        if shared2.lock().closed {
            return;
        }
        let refused = shared2.refusal().await;
        if shared2.lock().closed {
            return;
        }
        if let Some(refused) = refused {
            shared2.hold(&name, &refused, Some(&id2));
            if !finished_by_others(&refused) {
                shared2.owe(&name, &id2);
            }
            return;
        }
        let count = shared2.count_restart(&id2);
        let started = (shared2.run)(strings(["start", id2.as_str()])).await;
        if started.status == 0 {
            shared2.say_restarted(&name, "a death heard", &policy, count, &decision.why);
            shared2.said_with(
                &shared2.service_of(&name),
                &policy,
                count,
                false,
                &decision.why,
                lines,
            );
            shared2.started(&name);
        } else {
            shared2.push_log(&name, "left", "it is gone");
        }
    });
    let mut state = shared.lock();
    state.timers.retain(|t| !t.is_finished());
    state.timers.push(timer);
}

// ---------------------------------------------------------------------------------------------------------------
// Before a capture: no workload container left to start ahead of the guard.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemovedWorkload {
    pub ok: bool,
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Force-removes every container the engine made for the project at `root` except its router, bounded by `timeout`.
/// Paused containers are killed first.
pub async fn remove_workload_containers(
    root: &str,
    timeout: Duration,
    run: &BoundedRun,
) -> RemovedWorkload {
    let deadline = Instant::now() + timeout;
    let left = || {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    };
    let list = || async {
        let listed = run(
            strings([
                "ps".to_string(),
                "-a".into(),
                "--filter".into(),
                format!("label=dev.railway.local.root={root}"),
                "--format".into(),
                "{{.ID}}|{{.Names}}|{{.Label \"dev.railway.local.kind\"}}|{{.State}}".into(),
            ]),
            left(),
        )
        .await;
        if listed.status != 0 {
            let why = listed.error.clone().unwrap_or_else(|| {
                let line = last_line(&listed.stderr);
                if line.is_empty() {
                    "docker ps failed".into()
                } else {
                    line
                }
            });
            return Err(why);
        }
        Ok(listed
            .stdout
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(|line| line.split('|').map(String::from).collect::<Vec<_>>())
            .filter(|parts| parts.get(2).map(String::as_str) != Some("router"))
            .collect::<Vec<_>>())
    };
    fn field(row: &[String], i: usize) -> String {
        row.get(i).cloned().unwrap_or_default()
    }
    let rows = match list().await {
        Ok(rows) => rows,
        Err(why) => {
            return RemovedWorkload {
                ok: false,
                removed: vec![],
                detail: Some(why),
            };
        }
    };
    if rows.is_empty() {
        return RemovedWorkload {
            ok: true,
            removed: vec![],
            detail: None,
        };
    }
    let rm = |ids: Vec<String>| [strings(["rm", "--force", "--volumes=false"]), ids].concat();
    // The scheduler container an older engine made (the engine now runs the schedules itself) goes first.
    let schedulers: Vec<&Vec<String>> = rows
        .iter()
        .filter(|r| field(r, 2) == "cron-scheduler")
        .collect();
    if !schedulers.is_empty() {
        run(
            rm(schedulers.iter().map(|r| field(r, 0)).collect()),
            left().min(Duration::from_secs(4)),
        )
        .await;
    }
    let paused: Vec<&Vec<String>> = rows.iter().filter(|r| field(r, 3) == "paused").collect();
    if !paused.is_empty() {
        let mut args = vec!["kill".to_string()];
        args.extend(paused.iter().map(|r| field(r, 0)));
        run(args, left().min(Duration::from_secs(4))).await;
    }
    let rest: Vec<String> = rows
        .iter()
        .filter(|r| field(r, 2) != "cron-scheduler")
        .map(|r| field(r, 0))
        .collect();
    let removed = if rest.is_empty() {
        RunOut::default()
    } else {
        run(rm(rest), left()).await
    };
    let mut names: Vec<String> = rows.iter().map(|r| field(r, 1)).collect();
    let paused_said = if paused.is_empty() {
        String::new()
    } else {
        format!(" ({} of {} were paused)", paused.len(), rows.len())
    };
    if removed.status != 0 {
        let why = removed.error.clone().unwrap_or_else(|| {
            let line = last_line(&removed.stderr);
            if line.is_empty() {
                "docker rm failed".into()
            } else {
                line
            }
        });
        return RemovedWorkload {
            ok: false,
            removed: vec![],
            detail: Some(format!("{why}{paused_said}")),
        };
    }
    let mut after = list().await;
    let again = match &after {
        Ok(rows) if !rows.is_empty() => Some(rows.clone()),
        _ => None,
    };
    if let Some(again) = again {
        run(rm(again.iter().map(|r| field(r, 0)).collect()), left()).await;
        for row in &again {
            let name = field(row, 1);
            if !names.contains(&name) {
                names.push(name);
            }
        }
        after = list().await;
    }
    match after {
        Err(why) => RemovedWorkload {
            ok: false,
            removed: vec![],
            detail: Some(format!(
                "the removal could not be checked ({why}){paused_said}"
            )),
        },
        Ok(still) if !still.is_empty() => RemovedWorkload {
            ok: false,
            removed: vec![],
            detail: Some(format!(
                "still there after two removals: {}{paused_said}",
                still
                    .iter()
                    .map(|r| format!("{} ({})", field(r, 1), field(r, 3)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
        Ok(_) => RemovedWorkload {
            ok: true,
            removed: names,
            detail: None,
        },
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A cron service's job, run once on demand.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub output: String,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_still_running: Option<bool>,
}

/// A job asked for while its schedule's run is going: that run is waited for, then the job is run once more. The
/// wait and the run share `timeout_ms`.
pub async fn job_after_scheduled_run<R, RF, S, SF>(timeout_ms: u64, running: R, start: S) -> JobRan
where
    R: Fn() -> RF,
    RF: std::future::Future<Output = bool>,
    S: FnOnce(u64) -> SF,
    SF: std::future::Future<Output = JobRan>,
{
    let began = Instant::now();
    let mut waited = false;
    while running().await {
        waited = true;
        if began.elapsed().as_millis() as u64 >= timeout_ms {
            return JobRan {
                running: Some(true),
                waited_ms: Some(began.elapsed().as_millis() as u64),
                scheduled_still_running: Some(true),
                ..Default::default()
            };
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let waited_ms = began.elapsed().as_millis() as u64;
    let budget = 1000u64.max(timeout_ms.saturating_sub(if waited { waited_ms } else { 0 }));
    let mut ran = start(budget).await;
    if waited {
        ran.waited_ms = Some(waited_ms);
    }
    ran
}

// ---------------------------------------------------------------------------------------------------------------
// The cron services' schedules, run by the engine: no container holds the Docker socket to start them.
// ---------------------------------------------------------------------------------------------------------------

/// Runs each cron service's schedule (five fields, in UTC, as crond read them): at each time, `docker start` of its
/// one container, which runs to its end, when `allowed` says the engine may start containers now (a sealed or closed
/// engine starts none). Ended when dropped.
pub struct CronRunner {
    jobs: Vec<super::compose::CronJob>,
    task: JoinHandle<()>,
}

/// Where a [`CronRunner`] reads the time and waits for it: the wall clock ([`WallClock`]), or a test's.
pub trait CronClock: Send + Sync + 'static {
    fn now(&self) -> chrono::DateTime<chrono::Utc>;
    /// Resolves at `at` (at once when it has passed).
    fn sleep_until(&self, at: chrono::DateTime<chrono::Utc>) -> BoxFuture<'static, ()>;
}

/// The machine's own clock.
pub struct WallClock;

impl CronClock for WallClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }

    fn sleep_until(&self, at: chrono::DateTime<chrono::Utc>) -> BoxFuture<'static, ()> {
        let wait = (at - chrono::Utc::now()).to_std().unwrap_or_default();
        Box::pin(tokio::time::sleep(wait))
    }
}

impl CronRunner {
    /// Starts running `jobs` on the wall clock (a schedule that does not parse is left out). Needs a tokio runtime.
    pub fn start(jobs: Vec<super::compose::CronJob>, run: DockerRun, allowed: MayStart) -> Self {
        Self::start_on(jobs, run, allowed, Arc::new(WallClock))
    }

    /// [`CronRunner::start`] on `clock`.
    pub fn start_on(
        jobs: Vec<super::compose::CronJob>,
        run: DockerRun,
        allowed: MayStart,
        clock: Arc<dyn CronClock>,
    ) -> Self {
        use std::str::FromStr;
        let parsed: Vec<(super::compose::CronJob, croner::Cron)> = jobs
            .iter()
            .filter_map(|job| {
                croner::Cron::from_str(&job.schedule)
                    .ok()
                    .map(|cron| (job.clone(), cron))
            })
            .collect();
        let task = tokio::spawn(async move {
            let mut after = clock.now();
            loop {
                // Never before the last time run: a wake a moment early does not run the same time twice.
                let from = after.max(clock.now());
                let Some((at, due)) = next_due(&parsed, from) else {
                    return;
                };
                clock.sleep_until(at).await;
                after = at;
                if !matches!(allowed().await, Ok(Allowed::Yes)) {
                    continue;
                }
                for container in due {
                    // A run that cannot start is the job's own failure, seen on its container; the schedule goes on.
                    let _ = run(strings(["start".to_string(), container])).await;
                }
            }
        });
        Self { jobs, task }
    }

    /// The schedules it runs.
    pub fn jobs(&self) -> &[super::compose::CronJob] {
        &self.jobs
    }
}

impl Drop for CronRunner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The soonest time after `from` that any job is due, and the containers due then. `None`: nothing is scheduled.
fn next_due(
    jobs: &[(super::compose::CronJob, croner::Cron)],
    from: chrono::DateTime<chrono::Utc>,
) -> Option<(chrono::DateTime<chrono::Utc>, Vec<String>)> {
    let times: Vec<(chrono::DateTime<chrono::Utc>, &super::compose::CronJob)> = jobs
        .iter()
        .filter_map(|(job, cron)| {
            cron.find_next_occurrence(&from, false)
                .ok()
                .map(|at| (at, job))
        })
        .collect();
    let at = times.iter().map(|(at, _)| *at).min()?;
    let due = times
        .iter()
        .filter(|(when, _)| *when == at)
        .map(|(_, job)| job.container.clone())
        .collect();
    Some((at, due))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::compose::CronJob;

    fn cron(container: &str, schedule: &str) -> (CronJob, croner::Cron) {
        use std::str::FromStr;
        let job = CronJob {
            container: container.into(),
            schedule: schedule.into(),
        };
        (job, croner::Cron::from_str(schedule).unwrap())
    }

    /// The engine runs each cron service's schedule in UTC: the next time is the soonest of them, and every job due
    /// then starts; after it, the next one.
    #[test]
    fn the_next_cron_time_is_the_soonest_and_names_every_job_due_then() {
        use chrono::TimeZone;
        let jobs = [
            cron("p-nightly-1", "0 2 * * *"),
            cron("p-beat-1", "*/5 * * * *"),
            cron("p-also-1", "0 2 * * *"),
        ];
        let at = |h, m| chrono::Utc.with_ymd_and_hms(2026, 12, 12, h, m, 0).unwrap();
        let all = vec![
            "p-nightly-1".to_string(),
            "p-beat-1".into(),
            "p-also-1".into(),
        ];
        assert_eq!(next_due(&jobs, at(1, 57)), Some((at(2, 0), all)));
        assert_eq!(
            next_due(&jobs, at(2, 0)),
            Some((at(2, 5), vec!["p-beat-1".into()]))
        );
        assert_eq!(next_due(&[], at(2, 0)), None);
    }

    /// A clock whose sleep moves its time to the moment asked for at once, counting the moments it reached.
    struct StepClock {
        now: Mutex<chrono::DateTime<chrono::Utc>>,
        steps: std::sync::atomic::AtomicUsize,
    }

    impl CronClock for StepClock {
        fn now(&self) -> chrono::DateTime<chrono::Utc> {
            *self.now.lock().unwrap()
        }

        fn sleep_until(&self, at: chrono::DateTime<chrono::Utc>) -> BoxFuture<'static, ()> {
            *self.now.lock().unwrap() = at;
            self.steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(tokio::task::yield_now())
        }
    }

    /// At its time a job's container is started through the seam, and not while the engine may not start any.
    #[tokio::test]
    async fn a_due_job_is_started_through_the_seam_only_when_allowed() {
        use chrono::TimeZone;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let started: Calls = Arc::default();
        let seen = started.clone();
        let run: DockerRun = Arc::new(move |args: Vec<String>| {
            seen.lock().unwrap().push(args);
            Box::pin(async { RunOut::default() })
        });
        let open = Arc::new(AtomicBool::new(false));
        let gate = open.clone();
        let allowed: MayStart = Arc::new(move || {
            let yes = gate.load(Ordering::SeqCst);
            Box::pin(async move { Ok(if yes { Allowed::Yes } else { Allowed::NotOpen }) })
        });
        let clock = Arc::new(StepClock {
            now: Mutex::new(
                chrono::Utc
                    .with_ymd_and_hms(2026, 12, 12, 1, 57, 30)
                    .unwrap(),
            ),
            steps: AtomicUsize::new(0),
        });
        let jobs = vec![CronJob {
            container: "p-beat-1".into(),
            schedule: "* * * * *".into(),
        }];
        let runner = CronRunner::start_on(jobs, run, allowed, clock.clone());
        // The runner's minutes go by as fast as it asks for them: wait for some, never on the wall clock.
        let reach = |steps: usize| {
            let clock = clock.clone();
            async move {
                for _ in 0..10_000 {
                    if clock.steps.load(Ordering::SeqCst) >= steps {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
                panic!("the runner did not reach {steps} times");
            }
        };
        reach(3).await;
        assert!(
            started.lock().unwrap().is_empty(),
            "not while the engine may not start containers"
        );
        open.store(true, Ordering::SeqCst);
        reach(6).await;
        drop(runner);
        let started = started.lock().unwrap().clone();
        assert!(!started.is_empty());
        assert!(
            started.iter().all(|args| args == &["start", "p-beat-1"]),
            "{started:?}"
        );
    }

    use super::*;

    use crate::commands::stack_engine::compose::ROUTER_KEY;
    use serde_json::Value;

    /// Every `docker` call a scripted runner was asked, its arguments in order.
    pub(crate) type Calls = Arc<Mutex<Vec<Vec<String>>>>;

    /// A scripted `docker`: each call is recorded; the answer is the first rule whose prefix matches.
    pub(crate) fn scripted(rules: Vec<(Vec<&'static str>, RunOut)>) -> (DockerRun, Calls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let run: DockerRun = Arc::new(move |args: Vec<String>| {
            seen.lock().unwrap().push(args.clone());
            let out = rules
                .iter()
                .find(|(prefix, _)| {
                    prefix.len() <= args.len()
                        && prefix.iter().zip(&args).all(|(p, a)| *p == a.as_str())
                })
                .map(|(_, out)| out.clone())
                .unwrap_or(RunOut {
                    status: 1,
                    ..Default::default()
                });
            Box::pin(async move { out })
        });
        (run, calls)
    }

    pub(crate) fn ok(stdout: &str) -> RunOut {
        RunOut {
            status: 0,
            stdout: stdout.into(),
            ..Default::default()
        }
    }

    pub(crate) fn ps_line(id: &str, service: &str, state: &str, status: &str) -> String {
        format!(
            r#"{{"ID":"{id}","Names":"p-{service}-1","State":"{state}","Status":"{status}","Labels":"com.docker.compose.service={service}"}}"#
        )
    }

    // A service by its name or key (case aside), its pre-deploy step after it, lines
    // put in Docker's order by their stamps; with no container of it, the services that have one, by name.
    #[tokio::test]
    pub(crate) async fn service_logs_reads_one_service_in_order() {
        let listing = [
            ps_line("a1", "api", "running", "Up"),
            ps_line("p1", "api-predeploy", "exited", "Exited (3) 1 minute ago"),
            ps_line("w1", "web", "running", "Up"),
            ps_line("r1", ROUTER_KEY, "running", "Up"),
        ]
        .join("\n");
        let (run, calls) = scripted(vec![
            (vec!["ps"], ok(&listing)),
            (
                vec![
                    "logs",
                    "--timestamps",
                    "--tail",
                    "2",
                    "--since",
                    "10m",
                    "a1",
                ],
                RunOut {
                    status: 0,
                    stdout: "2026-01-01T00:00:03.000Z three\n2026-01-01T00:00:01.000Z one\n".into(),
                    stderr: "2026-01-01T00:00:02.000Z two  \nunstamped\n".into(),
                    error: None,
                },
            ),
            (
                vec!["logs"],
                ok("2026-01-01T00:00:00.000Z migrate failed\n"),
            ),
        ]);
        let known = vec![
            ("API".to_string(), "api".to_string()),
            ("Web".to_string(), "web".to_string()),
        ];
        let found = service_logs(&run, "p", &known, "api", 2, Some("10m"))
            .await
            .unwrap();
        assert_eq!(
            found.service,
            Some(LogsService {
                name: Some("API".into()),
                key: "api".into()
            })
        );
        assert_eq!(
            found.containers[0],
            LogsContainer {
                container: "p-api-1".into(),
                state: "running".into(),
                lines: vec!["three".into(), "unstamped".into()]
            }
        );
        assert_eq!(
            found.containers[1],
            LogsContainer {
                container: "p-api-predeploy-1".into(),
                state: "exited 3".into(),
                lines: vec!["migrate failed".into()]
            }
        );
        assert_eq!(found.services, vec!["API", "Web", ROUTER_KEY]);
        assert_eq!(calls.lock().unwrap().len(), 3);
        // By name, case aside: the same service.
        assert_eq!(
            service_logs(&run, "p", &known, "web", 5, None)
                .await
                .unwrap()
                .service
                .unwrap()
                .name
                .as_deref(),
            Some("Web")
        );
        assert_eq!(
            service_logs(&run, "p", &known, "WEB", 5, None)
                .await
                .unwrap()
                .containers
                .len(),
            1
        );
        // Nothing of that name: no service, the ones that have a container.
        let none = service_logs(&run, "p", &known, "nope", 5, None)
            .await
            .unwrap();
        assert_eq!(
            (none.service, none.containers.len(), none.services.len()),
            (None, 0, 3)
        );
        // Docker not answering the listing is an error, said.
        let (down, _) = scripted(vec![(
            vec!["ps"],
            RunOut {
                status: 1,
                stderr: "Cannot connect to the Docker daemon\n".into(),
                ..Default::default()
            },
        )]);
        assert_eq!(
            service_logs(&down, "p", &known, "api", 5, None)
                .await
                .unwrap_err(),
            "Docker did not list this project's containers: Cannot connect to the Docker daemon"
        );
    }

    // The freezing seal (the daemon's default since seal-freeze-3): apps are paused before the stores are made durable,
    // and a store that cannot be made durable freezes nothing.
    #[tokio::test]
    pub(crate) async fn freeze_pauses_apps_then_makes_stores_durable_then_pauses_them() {
        let listing = [
            ps_line("a1", "api", "running", "Up"),
            ps_line("d1", "db", "running", "Up"),
            ps_line("r1", ROUTER_KEY, "running", "Up"),
        ]
        .join("\n");
        let (run, calls) = scripted(vec![
            (vec!["ps"], ok(&listing)),
            (vec!["pause"], ok("")),
            (vec!["exec", "d1"], ok("postgres: CHECKPOINT\n")),
        ]);
        let out = freeze_workload(&run, "p", ROUTER_KEY, |s| s == "db", |_| false).await;
        assert!(out.ok, "{out:?}");
        assert_eq!(out.frozen, vec!["p-api-1", "p-db-1"]);
        assert_eq!(out.durable, vec!["db: postgres: CHECKPOINT"]);
        // Read and let go of the runner's record before anything else is awaited.
        let verbs: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| format!("{} {}", c[0], c[1]))
            .collect();
        assert_eq!(verbs, vec!["ps -a", "pause a1", "exec d1", "pause d1"]);

        let (run, _) = scripted(vec![
            (vec!["ps"], ok(&listing)),
            (vec!["pause"], ok("")),
            (
                vec!["exec"],
                RunOut {
                    status: 3,
                    stdout: "no way known to make this store durable without stopping it".into(),
                    ..Default::default()
                },
            ),
        ]);
        let out = freeze_workload(&run, "p", ROUTER_KEY, |s| s == "db", |_| false).await;
        assert!(!out.ok && out.frozen.is_empty());
        assert_eq!(
            out.not_durable.unwrap(),
            vec![
                "db could not be made durable (no way known to make this store durable without stopping it)"
            ]
        );

        let (run, calls) = scripted(vec![(vec!["ps"], ok(&listing))]);
        let out = freeze_workload(&run, "p", ROUTER_KEY, |s| s == "db", |s| s == "api").await;
        assert!(!out.ok);
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "nothing paused when an app keeps a volume"
        );
    }

    /// A `docker ps` that fails is not known, never "no containers": the seal's stop, freeze and thaw
    /// are not ok and say why, and health back does not say healthy without looking.
    #[tokio::test]
    pub(crate) async fn a_failed_listing_is_never_taken_for_no_containers() {
        let (run, calls) = scripted(vec![]);
        let removed = Compose::with_run("p", "/c.json", run.clone())
            .remove_all_but(ROUTER_KEY)
            .await;
        assert_eq!(
            (removed.ok, removed.detail.as_deref()),
            (false, Some(NOT_LISTED))
        );
        assert!(
            !calls
                .lock()
                .unwrap()
                .iter()
                .any(|a| a.contains(&"rm".to_string())),
            "nothing removed on a guess"
        );
        let frozen = freeze_workload(&run, "p", ROUTER_KEY, |_| false, |_| false).await;
        assert_eq!(
            (frozen.ok, frozen.detail.as_deref()),
            (false, Some(NOT_LISTED))
        );
        let thawed = thaw_workload(&run, "p", ROUTER_KEY).await;
        assert_eq!(
            (thawed.ok, thawed.detail.as_deref()),
            (false, Some(NOT_LISTED))
        );
        let check: CheckFn = Arc::new(|_| Box::pin(async { true }));
        let back = health_back(&run, "p", ROUTER_KEY, 30, 10, check).await;
        assert!(!back.ok);
        assert!(back.lines.unwrap()[0].starts_with(NOT_LISTED));
    }

    /// A `docker inspect` that was cut or could not start is not known: never read as "the containers are not
    /// running" (which calls an edit broken). A container Docker does not know is still not running.
    #[tokio::test]
    pub(crate) async fn an_unanswered_inspect_is_not_read_as_stopped_containers() {
        let names = vec!["api-1".to_string(), "gone-1".to_string()];
        let (run, _) = scripted(vec![(vec!["inspect"], timed_out())]);
        assert!(running_for(&run, &names).await.is_err());
        let partly = RunOut {
            status: 1,
            stdout: "/api-1 true 2026-12-12T00:00:00.000000000Z\n".into(),
            stderr: "Error: No such object: gone-1".into(),
            error: None,
        };
        let (run, _) = scripted(vec![(vec!["inspect"], partly)]);
        let rows = running_for(&run, &names).await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.name.as_str(), r.running))
                .collect::<Vec<_>>(),
            [("api-1", true), ("gone-1", false)]
        );
    }

    /// The kind of a `docker` call chooses its bound; a stream has none.
    #[test]
    pub(crate) fn a_docker_call_is_bounded_by_its_kind() {
        let limit = |line: &str| docker_limit(&line.split(' ').collect::<Vec<_>>());
        for (line, want) in [
            (
                "ps -a --filter label=x --format {{json .}}",
                Some(DOCKER_LIST),
            ),
            ("inspect api-1 --format {{.State}}", Some(DOCKER_INSPECT)),
            ("logs --tail 12 api-1", Some(DOCKER_LOGS)),
            ("port api-1 80", Some(DOCKER_INSPECT)),
            (
                "image inspect node:22 --format {{.Architecture}}",
                Some(DOCKER_INSPECT),
            ),
            ("info --format {{json .}}", Some(DOCKER_INSPECT)),
            ("version", Some(DOCKER_INSPECT)),
            ("exec api-1 sh -c true", Some(DOCKER_EXEC)),
            ("start api-1", Some(DOCKER_CHANGE)),
            ("stop api-1", Some(DOCKER_CHANGE)),
            ("rm -f api-1", Some(DOCKER_CHANGE)),
            ("pause api-1", Some(DOCKER_CHANGE)),
            ("unpause api-1", Some(DOCKER_CHANGE)),
            ("tag a b", Some(DOCKER_CHANGE)),
            ("network connect n api-1", Some(DOCKER_CHANGE)),
            ("volume rm v", Some(DOCKER_CHANGE)),
            ("something-new", Some(DOCKER_CHANGE)),
            ("start -a sampleapp-api-predeploy-1", Some(DOCKER_RUN)),
            ("build -t x .", Some(DOCKER_BUILD)),
            ("buildx build --load .", Some(DOCKER_BUILD)),
            ("pull --quiet node:22", Some(DOCKER_PULL)),
            ("run --rm busybox ls", Some(DOCKER_RUN)),
            (
                "compose -p s -f /c.json --profile cron up -d --no-deps api",
                Some(DOCKER_RUN),
            ),
            (
                "compose -p s -f /c.json --profile cron rm --stop --force api",
                Some(DOCKER_CHANGE),
            ),
            (
                "compose -p s -f /c.json --profile cron config --hash api",
                Some(DOCKER_INSPECT),
            ),
            ("compose -p s -f /c.json --profile cron logs -f api", None),
            (
                "compose -p s -f /c.json --profile cron logs --tail 5 api",
                Some(DOCKER_LOGS),
            ),
            ("events --filter type=container", None),
            ("logs --timestamps --since 0s --follow api-1", None),
        ] {
            assert_eq!(limit(line), want, "{line}");
        }
    }

    /// A call that does not answer is ended at its bound, its child killed, in the words of [`timed_out`].
    #[tokio::test]
    pub(crate) async fn a_call_that_never_answers_is_ended_at_its_bound() {
        // A `docker` that never answers: the system's shell under that name, so the seam bounds it as a `docker`
        // call, told to wait. Not `sleep` itself: a multi-call `sleep` (one binary for every tool, chosen by the
        // name it is started under) refuses to run as `docker`. Nothing freshly written is executed.
        let dir = tempfile::tempdir().unwrap();
        let docker = dir.path().join("docker");
        std::os::unix::fs::symlink("/bin/sh", &docker).unwrap();
        let started = Instant::now();
        let cmd = exec::Cmd::new(
            &docker.to_string_lossy(),
            vec!["-c".into(), "exec sleep 30".into()],
        );
        let out = within(Duration::from_millis(200), exec::RealExec.run(cmd)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            (out.status, out.error.as_deref()),
            (-1, Some("docker did not answer in time"))
        );
        // A caller's own bound is the one a call is held to.
        let held = within(Duration::from_secs(7), async {
            bound_of(&["exec", "a", "true"])
        })
        .await;
        assert_eq!(held, Some(Duration::from_secs(7)));
        assert_eq!(bound_of(&["exec", "a", "true"]), Some(DOCKER_EXEC));
    }

    #[tokio::test]
    pub(crate) async fn thaw_names_what_is_missing() {
        let before = [
            ps_line("a1", "api", "paused", "Up (Paused)"),
            ps_line("w1", "web", "paused", "Up (Paused)"),
        ]
        .join("\n");
        let after = [
            ps_line("a1", "api", "running", "Up"),
            ps_line("w1", "web", "exited", "Exited (137) 1 second ago"),
            ps_line("m1", "migrate", "exited", "Exited (0) 1 minute ago"),
        ]
        .join("\n");
        let count = Arc::new(Mutex::new(0));
        let c = count.clone();
        let (before, after) = (before.clone(), after.clone());
        let run: DockerRun = Arc::new(move |args: Vec<String>| {
            let out = if args[0] == "ps" {
                let mut n = c.lock().unwrap();
                *n += 1;
                ok(if *n == 1 { &before } else { &after })
            } else {
                ok("")
            };
            Box::pin(async move { out })
        });
        let out = thaw_workload(&run, "p", ROUTER_KEY).await;
        assert!(out.ok);
        assert_eq!(out.thawed, vec!["p-api-1", "p-web-1"]);
        assert_eq!(out.missing, vec!["p-web-1"]);
    }

    pub(crate) struct FakeEvents {
        pub(crate) queue: Mutex<Vec<ContainerEvent>>,
        pub(crate) notify: Notify,
    }

    impl FakeEvents {
        pub(crate) fn push(&self, event: ContainerEvent) {
            self.queue.lock().unwrap().push(event);
            self.notify.notify_waiters();
        }
    }

    impl EventSource for FakeEvents {
        fn wait(&self, ms: u64) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                if !self.queue.lock().unwrap().is_empty() {
                    return;
                }
                let _ =
                    tokio::time::timeout(Duration::from_millis(ms.min(20)), self.notify.notified())
                        .await;
            })
        }
        fn drain(&self) -> Vec<ContainerEvent> {
            std::mem::take(&mut self.queue.lock().unwrap())
        }
        fn close(&self) {}
    }

    pub(crate) fn die(id: &str, code: i64) -> ContainerEvent {
        ContainerEvent {
            action: "die".into(),
            service: "api".into(),
            name: "p-api-1".into(),
            id: id.into(),
            exit_code: Some(code),
            at: now_ms(),
        }
    }

    /// Found live: every restart came from the look made when the events stream was opened again, every few
    /// seconds: under dash (the machines' `sh`) a tether reading `<&0` killed `docker events` as it started. The
    /// engine's tether keeps the stream while its caller's pipe is open, under dash as under bash, and ends it when the
    /// pipe closes. (Skipped where there is no /bin/dash.)
    #[tokio::test]
    pub(crate) async fn the_events_stream_lasts_under_dash() {
        if !std::path::Path::new("/bin/dash").exists() {
            return;
        }
        // `docker events` here is `sh events`: `docker` is a link to the system's shell and `events` a script it
        // reads. Nothing freshly written is executed, so a process another test starts at that moment cannot hold
        // it open for writing ("text file busy").
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("docker")).unwrap();
        std::fs::write(
            dir.path().join("events"),
            "sleep 1; echo heard\nexec sleep 30\n",
        )
        .unwrap();
        let path = format!("{}:/usr/bin:/bin", dir.path().display());
        let first_line = |tether: &'static str| {
            let path = path.clone();
            let here = dir.path().to_path_buf();
            async move {
                let mut child = tokio::process::Command::new("/bin/dash")
                    .args(["-c", tether, "sh", "events"])
                    .current_dir(here)
                    .env("PATH", path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let stdin = child.stdin.take();
                let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                    .await
                    .ok()
                    .and_then(|l| l.ok().flatten());
                drop(stdin);
                let ended = tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .is_ok();
                (line, ended)
            }
        };
        assert_eq!(
            first_line(EVENTS_TETHER).await,
            (Some("heard".to_string()), true)
        );
        assert_eq!(
            first_line(STDIN_EVENTS_TETHER).await.0,
            None,
            "the tether reading stdin ends at once under dash"
        );
    }

    /// The count is the container's, not one supervisor's: a supervisor made again between deaths (another
    /// project's apply, the engine started again) goes on from the count kept beside the held record.
    #[tokio::test]
    pub(crate) async fn the_restart_count_outlives_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let held_file = dir.path().join("not-started.json");
        let mut starts = 0;
        let mut left = None;
        for _ in 0..3 {
            let (run, calls) = scripted(vec![
                (vec!["inspect"], ok("on-failure:2|/p-flaky-1\n")),
                (vec!["start"], ok("")),
            ]);
            let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::Yes) }));
            let events = Arc::new(FakeEvents {
                queue: Mutex::new(vec![]),
                notify: Notify::new(),
            });
            let supervisor = RestartSupervisor::with(
                "p",
                may,
                SupervisorOptions {
                    run,
                    events: events.clone(),
                    held_file: Some(held_file.clone()),
                    owner: String::new(),
                    retry_ms: 30,
                },
            );
            events.push(ContainerEvent {
                action: "die".into(),
                service: "flaky".into(),
                name: "p-flaky-1".into(),
                id: "c8".into(),
                exit_code: Some(3),
                at: now_ms(),
            });
            for _ in 0..200 {
                if !supervisor.log().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            starts += calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c[0] == "start")
                .count();
            if let Some(l) = supervisor.log().into_iter().find(|l| l.did == "left") {
                left = Some(l.why);
            }
            supervisor.close();
        }
        assert_eq!(starts, 2);
        assert_eq!(
            left.as_deref(),
            Some("it has been restarted 2 times, its limit")
        );
    }

    /// Found live: on-failure:2, a service that fails forty seconds after each start was started four times and
    /// more. Three deaths, each after a run of more than ten seconds, are one run and two restarts; the third is
    /// left, and why is said ("its limit"). A look after the stream opened again does not start it once more.
    #[tokio::test]
    pub(crate) async fn on_failure_two_is_two_restarts_however_long_each_run_lasted() {
        let (run, calls) = scripted(vec![
            (vec!["inspect"], ok("on-failure:2|/p-flaky-1\n")),
            (vec!["start"], ok("")),
            (
                vec!["ps"],
                ok("c7|p-flaky-1|on-failure:2|Exited (3) 2 seconds ago\n"),
            ),
        ]);
        let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::Yes) }));
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events: events.clone(),
                held_file: None,
                owner: String::new(),
                retry_ms: 30,
            },
        );
        let starts = || {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c == &&vec!["start".to_string(), "c7".to_string()])
                .count()
        };
        let ran_40_s = |action: &str| ContainerEvent {
            action: action.into(),
            service: "flaky".into(),
            name: "p-flaky-1".into(),
            id: "c7".into(),
            exit_code: (action == "die").then_some(3),
            at: now_ms() - if action == "start" { 40_000 } else { 0 },
        };
        for round in 0..3 {
            events.push(ran_40_s("start"));
            events.push(ran_40_s("die"));
            let want = (round + 1).min(2);
            for _ in 0..300 {
                if starts() >= want
                    && (round < 2 || supervisor.log().iter().any(|l| l.did == "left"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if round == 0 {
                // `/state.restarts` mid-way: one restart of two, not given up.
                for _ in 0..100 {
                    if supervisor.restarts_said().contains_key("flaky") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let said = supervisor.restarts_said();
                let flaky = said.get("flaky").expect("said by service");
                assert_eq!(
                    (flaky.restarts, flaky.limit, flaky.gave_up),
                    (1, Some(2), false)
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(starts(), 2, "{:?}", calls.lock().unwrap());
        let left = supervisor
            .log()
            .into_iter()
            .find(|l| l.did == "left")
            .expect("left");
        assert_eq!(left.why, "it has been restarted 2 times, its limit");
        // `/state.restarts` after it ran out: given up, with the supervisor's why.
        let flaky = supervisor.restarts_said()["flaky"].clone();
        assert_eq!(
            (flaky.restarts, flaky.limit, flaky.gave_up),
            (2, Some(2), true)
        );
        assert_eq!(flaky.why, "it has been restarted 2 times, its limit");
        assert!(!flaky.at.is_empty());
        // The look a reopened stream makes finds it exited: it has used its restarts, so it is not started again.
        assert!(supervisor.reconcile().await.is_empty());
        assert_eq!(starts(), 2);
        supervisor.close();
    }

    /// Found live (a machine's restart policy never applied): the engine on the hosted path starts before Docker
    /// answers, so its supervisor's first `docker events` ends at once. The stream is opened again until it is had,
    /// and a death it then hears is restarted by the policy. (The unit tests of this group fed events to the
    /// supervisor by hand; none ran its own stream, so none saw it end.)
    #[tokio::test]
    pub(crate) async fn the_supervisor_hears_deaths_after_docker_comes_up_later_than_it() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let count = dir.path().join("asked");
        // A stand-in `docker`: the first `events` fails (Docker not answering yet); the next streams one death
        // of an on-failure container, then waits as `docker events` does.
        let line = r#"{"status":"die","id":"c9","Type":"container","Action":"die","Actor":{"ID":"c9","Attributes":{"exitCode":"3","name":"p-flaky-1","com.docker.compose.service":"flaky"}},"time":1,"timeNano":1000000}"#;
        let script = format!(
            "#!/bin/sh\nn=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}\nif [ \"$n\" -eq 1 ]; then echo 'Cannot connect to the Docker daemon' >&2; exit 1; fi\necho '{line}'\nexec sleep 30\n",
            c = count.display()
        );
        let docker = bin.join("docker");
        std::fs::write(&docker, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let events = Arc::new(ContainerEvents::lasting_with("p", 20, 50, Some(path)));
        let (run, calls) = scripted(vec![
            (vec!["inspect"], ok("on-failure:2|/p-flaky-1\n")),
            (vec!["ps"], ok("")),
            (vec!["start"], ok("")),
        ]);
        let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::Yes) }));
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events: events.clone(),
                held_file: None,
                owner: String::new(),
                retry_ms: 30,
            },
        );
        let started = || {
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == &vec!["start".to_string(), "c9".to_string()])
        };
        for _ in 0..500 {
            if started() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(started(), "{:?}", calls.lock().unwrap());
        assert!(events.opened() >= 2, "the stream was opened again");
        supervisor.close();
        EventSource::close(events.as_ref());
    }

    // The supervisor starts a dead container by its labelled policy only while the
    // workspace is open; held for the guard, it is owed and started once allowed; held for the lock, it is not owed.
    #[tokio::test]
    pub(crate) async fn supervisor_applies_the_policy_only_while_allowed() {
        let (run, calls) = scripted(vec![
            (vec!["inspect"], ok("always|/p-api-1\n")),
            (vec!["start"], ok("")),
        ]);
        let allowed = Arc::new(Mutex::new(Allowed::Because(
            "the guard is not verified".into(),
        )));
        let said = allowed.clone();
        let may: MayStart = Arc::new(move || {
            let answer = said.lock().unwrap().clone();
            Box::pin(async move { Ok(answer) })
        });
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let dir = tempfile::tempdir().unwrap();
        let held_file = dir.path().join("not-started.json");
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events: events.clone(),
                held_file: Some(held_file.clone()),
                owner: "machine".into(),
                retry_ms: 30,
            },
        );
        events.push(die("c1", 1));
        for _ in 0..100 {
            if !supervisor.not_started().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let held = supervisor.not_started();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].why, "the guard is not verified");
        let record: Value =
            serde_json::from_str(&std::fs::read_to_string(&held_file).unwrap()).unwrap();
        assert_eq!(
            record,
            serde_json::json!({ "owner": "machine", "held": ["p-api-1"] })
        );
        assert!(!calls.lock().unwrap().iter().any(|c| c[0] == "start"));
        *allowed.lock().unwrap() = Allowed::Yes;
        for _ in 0..100 {
            if calls.lock().unwrap().iter().any(|c| c[0] == "start") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == &vec!["start".to_string(), "c1".to_string()])
        );
        for _ in 0..50 {
            if !held_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!held_file.exists(), "nothing is owed any more");
        assert!(supervisor.not_started().is_empty());
        assert!(
            supervisor
                .log()
                .iter()
                .any(|row| row.container == "p-api-1" && row.did == "restarted"),
            "{:?}",
            supervisor.log()
        );
        supervisor.close();
    }

    #[tokio::test]
    pub(crate) async fn reconcile_starts_what_its_policy_says_runs() {
        let listed = "a|p-api-1|always|Exited (0) 1 minute ago\nb|p-web-1|on-failure|Exited (1) 2 minutes ago\nc|p-job-1|on-failure|Exited (137) 1 minute ago\nd|p-x-1|no|Exited (1) 1 minute ago\n";
        let (run, calls) = scripted(vec![(vec!["ps"], ok(listed)), (vec!["start"], ok(""))]);
        let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::Yes) }));
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events,
                held_file: None,
                owner: String::new(),
                retry_ms: 30_000,
            },
        );
        assert_eq!(supervisor.reconcile().await, vec!["p-api-1", "p-web-1"]);
        let starts: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c[0] == "start")
            .map(|c| c[1].clone())
            .collect();
        assert_eq!(starts, vec!["a", "b"]);
        supervisor.close();

        let (run, calls) = scripted(vec![(vec!["ps"], ok(listed))]);
        let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::NotOpen) }));
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events,
                held_file: None,
                owner: String::new(),
                retry_ms: 30_000,
            },
        );
        assert!(supervisor.reconcile().await.is_empty());
        assert_eq!(supervisor.not_started()[0].why, NOT_OPEN);
        assert!(!calls.lock().unwrap().iter().any(|c| c[0] == "start"));
        supervisor.close();

        // Open, with an apply in hand: held as the lock holds, not owed, and said as what
        // it is, not "the workspace is not open" (api's replicas after a broken build).
        let (run, calls) = scripted(vec![(vec!["ps"], ok(listed))]);
        let may: MayStart = Arc::new(|| Box::pin(async { Ok(Allowed::ApplyInHand) }));
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let held = tempfile::tempdir().unwrap();
        let file = held.path().join("not-started.json");
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events,
                held_file: Some(file.clone()),
                owner: String::new(),
                retry_ms: 30_000,
            },
        );
        assert!(supervisor.reconcile().await.is_empty());
        assert_eq!(supervisor.not_started()[0].why, APPLY_IN_HAND);
        assert!(!calls.lock().unwrap().iter().any(|c| c[0] == "start"));
        assert!(
            !file.exists(),
            "nothing owed: the apply in hand answers for it"
        );
        supervisor.close();
    }

    #[tokio::test]
    pub(crate) async fn remove_workload_spares_the_router_and_checks_by_listing_again() {
        let count = Arc::new(Mutex::new(0));
        let c = count.clone();
        let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen = calls.clone();
        let run: BoundedRun = Arc::new(move |args: Vec<String>, _limit| {
            seen.lock().unwrap().push(args.clone());
            let out = if args[0] == "ps" {
                let mut n = c.lock().unwrap();
                *n += 1;
                ok(if *n == 1 {
                    "a|p-api-1|code|running\nr|p-railway-router-1|router|running\nd|p-db-1|database|paused\ns|p-railway-cron-1|cron-scheduler|running\n"
                } else {
                    "r|p-railway-router-1|router|running\n"
                })
            } else {
                ok("")
            };
            Box::pin(async move { out })
        });
        let out = remove_workload_containers("/w", Duration::from_secs(5), &run).await;
        assert!(out.ok, "{out:?}");
        assert_eq!(out.removed, vec!["p-api-1", "p-db-1", "p-railway-cron-1"]);
        let calls = calls.lock().unwrap();
        assert_eq!(calls[1], strings(["rm", "--force", "--volumes=false", "s"]));
        assert_eq!(calls[2], strings(["kill", "d"]));
        assert_eq!(
            calls[3],
            strings(["rm", "--force", "--volumes=false", "a", "d"])
        );
    }

    /// A scheduled run going when asked and ending: waited for, the job is then run once more
    /// with what is left of the budget (never under a second), and the result says how long it waited.
    #[tokio::test]
    pub(crate) async fn a_job_asked_while_its_schedule_runs_gets_what_is_left_of_the_budget() {
        let polls = Arc::new(Mutex::new(0));
        let p = polls.clone();
        let budgets = Arc::new(Mutex::new(Vec::new()));
        let b = budgets.clone();
        let ran = job_after_scheduled_run(
            1_200,
            move || {
                let mut n = p.lock().unwrap();
                *n += 1;
                let going = *n <= 2;
                async move { going }
            },
            move |budget| {
                b.lock().unwrap().push(budget);
                async {
                    JobRan {
                        exit_code: Some(0),
                        output: "ran\n".into(),
                        ms: 3,
                        ..Default::default()
                    }
                }
            },
        )
        .await;
        // Two polls saw the run going (two waits of 250 ms), the third saw it ended.
        assert_eq!(*polls.lock().unwrap(), 3);
        let waited = ran.waited_ms.expect("it waited");
        assert!((500..1_200).contains(&waited), "{waited}");
        assert_eq!(
            *budgets.lock().unwrap(),
            [1_000],
            "1.2 s less the wait is under a second: a second"
        );
        assert_eq!(
            (
                ran.exit_code,
                ran.output.as_str(),
                ran.running,
                ran.scheduled_still_running
            ),
            (Some(0), "ran\n", None, None)
        );
    }

    pub(crate) async fn until(done: impl Fn() -> bool) -> bool {
        for _ in 0..200 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        done()
    }

    /// A look whose listing fails is asked once more a second later, and what that one lists is
    /// started by its policy; two that fail conclude nothing (nothing started).
    #[tokio::test]
    pub(crate) async fn reconcile_asks_again_when_its_listing_fails() {
        let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail_first = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let started: Arc<Mutex<Vec<String>>> = Arc::default();
        let run: DockerRun = {
            let (looks, fail_first, started) = (looks.clone(), fail_first.clone(), started.clone());
            Arc::new(move |args: Vec<String>| {
                let out = match args.first().map(String::as_str) {
                    Some("ps") => {
                        looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let failing = fail_first
                            .fetch_update(
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                                |n| n.checked_sub(1),
                            )
                            .is_ok();
                        if failing {
                            RunOut {
                                status: 1,
                                stdout: String::new(),
                                stderr: "Cannot connect to the Docker daemon".into(),
                                error: None,
                            }
                        } else {
                            ok("a|p-api-1|always|Exited (0) 1 minute ago\n")
                        }
                    }
                    Some("start") => {
                        started.lock().unwrap().push(args[1].clone());
                        ok("")
                    }
                    _ => ok(""),
                };
                Box::pin(async move { out }) as BoxFuture<'static, RunOut>
            })
        };
        let supervisor = RestartSupervisor::with(
            "p",
            Arc::new(|| Box::pin(async { Ok(Allowed::Yes) })),
            SupervisorOptions {
                run,
                events: Arc::new(FakeEvents {
                    queue: Mutex::new(vec![]),
                    notify: Notify::new(),
                }),
                held_file: None,
                owner: String::new(),
                retry_ms: 30_000,
            },
        );
        assert_eq!(supervisor.reconcile().await, vec!["p-api-1"]);
        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(started.lock().unwrap().clone(), vec!["a"]);
        // Both fail: nothing is concluded.
        fail_first.store(2, std::sync::atomic::Ordering::SeqCst);
        started.lock().unwrap().clear();
        assert!(supervisor.reconcile().await.is_empty());
        assert!(started.lock().unwrap().is_empty());
        supervisor.close();
    }

    // The `containers` look reads only what the engine was started with: no volume root, no mount is listed; nothing
    // blocked, no firewall is read.
    #[test]
    fn the_containers_look_follows_the_flags() {
        let plain = look_mounted(&[], false);
        assert!(
            !plain.contains("mountpoint")
                && !plain.contains("nft")
                && !plain.contains("resolv.conf")
        );
        assert!(plain.contains(r#"echo "__guard|0|0|""#) && plain.ends_with("echo __mounted_done"));
        let hosted = look_mounted(&[std::path::PathBuf::from("/srv/volumes")], true);
        assert!(hosted.contains(r#"for d in '/srv/volumes'/*; do mountpoint -q "$d""#));
        assert!(hosted.contains("nft list table inet railway_stack_guard"));
        assert!(look("containers").unwrap().contains("__ps_done") && look("other").is_none());
    }
}
