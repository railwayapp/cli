//! The state document (`/state`), the pieces `state()` spreads, the looks, and the progress of a bring-up.
//!
//! Routes: `/state`. The feed is feed.rs, feed/ and publish.rs.
//!
//! `/state` always carries `lock`, `loop`, `clients`, `builds`, `holds`, `manifest`; it never waits on a build, an
//! apply or the apply lock, so it answers while the lock is `preparing` or `failed`. `look` is a NAME of
//! `docker::LOOKS`, bounded 10 s and 512 KiB; `git: true` adds `/git`'s facts when the lock is readable.
//!
//! Files this area reads (records, documents, logs, Docker's and git's output) are optional: one that is absent, cannot
//! be read or does not parse is read as none (`.ok()`), and what is said is what could be read.

use super::base::lock::LockAnyway;
use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::Result;
use async_trait::async_trait;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::{io::AsyncReadExt, process::Command};

use super::base::clock::{iso, now_ms};

use super::base::clock::ms_of;
use super::base::file::read_json;
use super::base::paths::Paths;
use super::checks::daemon::Checks;
use super::devmode::DevLoop;
use super::docker::Docker;
use super::lifecycle::Lifecycle;
use super::stack::applied::AppliedPlan;
use super::types::{LockState, PlanInUse, ReadyStep, Where};
use super::{
    base::reply::{Reply, spread},
    docker::{LOOKS, look},
    types::{LookAnswer, Manifest, StateFields},
};

fn to_value<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------------------------------
// The handle: what the status area reads, and what it asks of the engine above it.
// ---------------------------------------------------------------------------------------------------------------

/// What the status area asks of the rest of the engine: the engine's own word on where it is, its lock, the ready
/// step, the relays, the plan in use, the lifecycle, and the pieces of `/state` only the server can read. Answered by
/// the server (server/status_host.rs).
#[async_trait]
pub trait StatusHost: Send + Sync {
    /// `WorkspaceCore.where()`; `None` once the engine is gone.
    fn where_(&self) -> Option<Where>;
    fn lock_now(&self) -> LockState;
    /// The ready step in hand.
    fn step(&self) -> Option<ReadyStep>;
    /// The relays attached.
    fn clients(&self) -> u32;
    /// What `/plan` last said of the plan in use.
    fn plan_in_use(&self) -> Option<PlanInUse>;
    /// Whether this engine runs in a sandbox.
    fn in_sandbox(&self) -> bool;
    /// The lifecycle's engine, once made.
    fn lifecycle(&self) -> Option<Arc<Lifecycle>>;
    /// The lifecycle's part of `/state`'s fields.
    fn fill_lifecycle(&self, fields: &mut StateFields);
    /// The kernel's table as read now, the own install beside it.
    async fn guard_now(&self) -> Option<Value>;
    /// Docker's word behind the engine's own probe after a thaw.
    async fn health_lag(&self) -> Option<Value>;
    /// `/git`'s facts, as `/state { git: true }` adds them.
    async fn git_facts(&self) -> Option<Value>;
    /// The hold port moved at this engine's start.
    fn hold_moved(&self) -> Option<Value>;
}

/// The status area's handle: what `/state`, `/logs` and the router's log read, and the guard as installed.
pub struct Status {
    pub paths: Paths,
    docker: Arc<Mutex<Docker>>,
    pub(crate) applied_plan: Arc<AppliedPlan>,
    pub(crate) dev: Arc<DevLoop>,
    pub(crate) checks: Arc<Checks>,
    pub(crate) host: Arc<dyn StatusHost>,
    /// The guard as this engine installed it at its start ([`record_guard`]).
    guard_said: Mutex<Option<GuardSaid>>,
}

impl Status {
    pub fn new(
        paths: Paths,
        docker: Arc<Mutex<Docker>>,
        applied_plan: Arc<AppliedPlan>,
        dev: Arc<DevLoop>,
        checks: Arc<Checks>,
        host: Arc<dyn StatusHost>,
    ) -> Self {
        Self {
            paths,
            docker,
            applied_plan,
            dev,
            checks,
            host,
            guard_said: Mutex::new(None),
        }
    }

    /// `where` as a reply says it.
    pub fn where_value(&self) -> Value {
        serde_json::to_value(self.host.where_()).unwrap_or(Value::Null)
    }

    /// How this engine asks Docker now.
    pub fn docker(&self) -> Docker {
        self.docker.lock_anyway().clone()
    }

    /// The newest live generation: the lifecycle's, or the dev loop's when it is ahead.
    fn applied(&self) -> u64 {
        self.host
            .lifecycle()
            .map(|engine| engine.applied())
            .unwrap_or(0)
            .max(self.dev.applied.load(Ordering::SeqCst))
    }

    /// The sync loop's last edit made live.
    fn last_live(&self) -> Option<Value> {
        self.dev
            .core
            .last_live
            .lock_anyway()
            .as_ref()
            .and_then(|live| serde_json::to_value(live).ok())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// `/state`.
// ---------------------------------------------------------------------------------------------------------------

/// `W/manifest.json` as it is, or empty.
pub fn manifest(status: &Status) -> Manifest {
    read_json(&status.paths.work.join("manifest.json")).unwrap_or_default()
}

/// `WorkspaceCore.state()`: what `/state` and the guard's 503 spread.
pub fn fields(status: &Status) -> StateFields {
    let mut fields = StateFields::minimal(status.host.lock_now(), manifest(status));
    fields.step = status.host.step();
    status.host.fill_lifecycle(&mut fields);
    // After the lifecycle's part: the attached relays and the plan in use are said by their own owners.
    fields.clients = status.host.clients();
    fields.plan = status.host.plan_in_use();
    // Each service's address by the plan in use (hosted.rs), after `services`; never fails /state.
    fields.addresses = super::hosted::addresses(status);
    // `machine` while a build is in hand, `homeFit` in a sandbox while a host is registered, `loop.blocks`.
    let building = fields.builds.building.is_some()
        || super::devmode::builder::builds_state(&status.dev)
            .get("building")
            .is_some();
    if building && fields.machine.is_none() {
        fields.machine =
            super::machine::machine_state(&status.paths.state, super::machine::machine_facts());
    }
    if fields.home_fit.is_none() {
        let host = status
            .host
            .lifecycle()
            .is_some_and(|core| core.host().is_some());
        fields.home_fit = super::machine::home_fit(
            &status.paths.state,
            &status.paths.project,
            status.host.in_sandbox(),
            host,
        )
        .map(Value::from);
    }
    if fields.loop_.blocks.is_none() {
        fields.loop_.blocks = super::machine::blocks(super::base::clock::now_ms());
    }
    // The sampler's word (machine.rs `start_lag`), when it runs (a serving engine).
    let (worst, building, samples) = super::machine::loop_lag();
    if samples > 0 {
        fields.loop_.worst_ms = worst;
        fields.loop_.worst_while_building_ms = building;
        fields.loop_.samples = samples;
    }
    fields
}

/// Filled with zero only when absent, so a typed value wins once the type carries it.
pub fn always_said(state: &mut Map<String, Value>) {
    if let Some(Value::Object(holds)) = state.get_mut("holds") {
        holds.entry("stale").or_insert(json!(0));
    }
    if let Some(Value::Object(lag)) = state.get_mut("loop") {
        lag.entry("snapshotMs").or_insert(json!(0));
    }
}

// ---- `services`: `live_of` and `relabel` ------------------------------------------------------------------------

/// One generation the watcher raised, and the services it rebuilds (`None`: not known).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raise {
    pub generation: u64,
    pub services: Option<Vec<String>>,
}

#[derive(Debug, Default)]
struct Labels {
    raised: Vec<Raise>,
    ready_at: std::collections::BTreeMap<String, u64>,
}

static LABELS: std::sync::LazyLock<Mutex<std::collections::HashMap<std::path::PathBuf, Labels>>> =
    std::sync::LazyLock::new(Default::default);

pub fn raised(work: &Path, generation: u64, services: Option<Vec<String>>) {
    let mut all = LABELS.lock_anyway();
    let labels = all.entry(work.to_path_buf()).or_default();
    labels.raised.push(Raise {
        generation,
        services,
    });
    if labels.raised.len() > 500 {
        labels.raised.remove(0);
    }
}

/// `relabel`: a generation that does not rebuild a service makes that service ready at that generation at once.
/// Walks the generations raised since each service's own, in order, and stops at the first that rebuilds it, whose
/// rebuilt services are not known, or that leaves a gap. Returns each service's `liveOf`.
pub fn relabel(
    names: &[String],
    applied: u64,
    raised: &[Raise],
    ready_at: &mut std::collections::BTreeMap<String, u64>,
) -> std::collections::BTreeMap<String, u64> {
    let mut everyone: Vec<String> = names.to_vec();
    everyone.extend(ready_at.keys().cloned());
    let mut out = std::collections::BTreeMap::new();
    for service in everyone {
        let live_of = |ready_at: &std::collections::BTreeMap<String, u64>| {
            applied.max(ready_at.get(&service).copied().unwrap_or(0))
        };
        let mut live = live_of(ready_at);
        for raise in raised {
            if raise.generation <= live {
                continue;
            }
            match &raise.services {
                Some(services) if raise.generation == live + 1 && !services.contains(&service) => {
                    live = raise.generation
                }
                _ => break,
            }
        }
        if live > live_of(ready_at) {
            ready_at.insert(service.clone(), live);
        }
        out.insert(service.clone(), live_of(ready_at));
    }
    out
}

/// `liveOf(service)`: the generation `service` is at, the applied one or a later one that already brought it up
/// (relabelled first, as `publishNow` does). For lifecycle/hold.rs's `GET /hold`.
pub fn live_of(status: &Status, service: &str) -> u64 {
    let applied = status
        .host
        .lifecycle()
        .map(|core| core.applied())
        .unwrap_or(0);
    let mut all = LABELS.lock_anyway();
    let labels = all.entry(status.paths.work.clone()).or_default();
    let raised = labels.raised.clone();
    relabel(
        &[service.to_string()],
        applied,
        &raised,
        &mut labels.ready_at,
    )
    .get(service)
    .copied()
    .unwrap_or(applied)
}

/// `serviceReady`'s label: `service` is up at `generation` (never moved back).
pub fn set_ready_at(status: &Status, service: &str, generation: u64) {
    let mut all = LABELS.lock_anyway();
    let labels = all.entry(status.paths.work.clone()).or_default();
    let at = labels.ready_at.entry(service.to_string()).or_insert(0);
    *at = (*at).max(generation);
}

/// `/state.services` at each service's `liveOf`, where `builder_state` said them at `applied`.
fn services_live(status: &Status, mut state: Map<String, Value>) -> Map<String, Value> {
    let Some(Value::Object(services)) = state.get("services").cloned() else {
        return state;
    };
    let applied = status
        .host
        .lifecycle()
        .map(|core| core.applied())
        .unwrap_or(0);
    let names: Vec<String> = services.keys().cloned().collect();
    let live = {
        let mut all = LABELS.lock_anyway();
        let labels = all.entry(status.paths.work.clone()).or_default();
        let raised = labels.raised.clone();
        relabel(&names, applied, &raised, &mut labels.ready_at)
    };
    let said: Map<String, Value> = names
        .iter()
        .map(|name| {
            (
                name.clone(),
                json!(live.get(name).copied().unwrap_or(applied)),
            )
        })
        .collect();
    if let Some(slot) = state.get_mut("services") {
        *slot = Value::Object(said);
    }
    state
}

/// The table as last read, per state directory (`tableRead`: read again after a second).
static TABLE_READ: std::sync::LazyLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, TableReadAt>>,
> = std::sync::LazyLock::new(Default::default);
/// The guard's table as read: when (ms), its state and its detail.
type TableReadAt = (i64, String, String);

/// `guardNow()` over the record `state()` said (`guard`): `{ ...rest, state, detail, at, read: true, installed: {
/// state?, detail, at } }`, where `rest` is the record without its state, detail and time. Nothing when the record
/// says nothing (the start's asking has not ended).
pub async fn guard_now_said(state_dir: &Path, mut state: Map<String, Value>) -> Map<String, Value> {
    let Some(Value::Object(own)) = state.get("guard").cloned() else {
        return state;
    };
    let now = now_ms();
    let cached = TABLE_READ
        .lock_anyway()
        .get(state_dir)
        .cloned()
        .filter(|(at, ..)| now - at < 1000);
    let (at, table, detail) = match cached {
        Some(read) => read,
        None => {
            let read = super::stack::guard::read_guard(
                super::stack::guard::host_resolv_conf().as_deref(),
                &super::stack::guard::real_run(),
            )
            .await;
            let read = (now, read.state, read.detail);
            TABLE_READ
                .lock_anyway()
                .insert(state_dir.to_path_buf(), read.clone());
            read
        }
    };
    if let Some(slot) = state.get_mut("guard") {
        *slot = guard_now_json(&own, &table, &detail, at);
    }
    state
}

/// `guardNow()`'s shape, from the record as `/state` words it and the table as read at `at_ms`.
pub fn guard_now_json(own: &Map<String, Value>, table: &str, detail: &str, at_ms: i64) -> Value {
    let mut out = own.clone();
    out.insert("state".into(), json!(table));
    out.insert("detail".into(), json!(detail));
    out.insert("at".into(), json!(iso(at_ms)));
    out.insert("read".into(), json!(true));
    let mut installed = Map::new();
    if let Some(state) = own
        .get("state")
        .filter(|s| s.as_str().is_some_and(|s| !s.is_empty()))
    {
        installed.insert("state".into(), state.clone());
    }
    installed.insert(
        "detail".into(),
        own.get("detail").cloned().unwrap_or(json!("")),
    );
    installed.insert("at".into(), own.get("at").cloned().unwrap_or(Value::Null));
    out.insert("installed".into(), Value::Object(installed));
    Value::Object(out)
}

/// `/state`: `{ where, ...state, guard?, health?, look?, git? }`, always 200, in every lock state.
/// `/state.notEmulated`: the plan in force's own notes, as the plan has them; `None` with no plan or no note.
pub fn not_emulated(status: &Status) -> Option<Value> {
    let plan = status.applied_plan.plan()?;
    (!plan.not_emulated.is_empty()).then(|| json!(plan.not_emulated))
}

pub async fn state(status: &Status, body: Value) -> Result<Reply> {
    let lock = status.host.lock_now();
    let readable = !lock.refuses();
    let asked_look = body.get("look").cloned();
    let asked_git = body.get("git") == Some(&Value::Bool(true));
    let root = status.paths.project.clone();
    let look_future = async {
        match &asked_look {
            // Bounded tighter than a look of its own: a slow Docker costs the caller this look ("did not end in 3 s"),
            // never the rest of the state (found live: a 2 GB machine whose Docker was loaded held every /state that
            // asked for containers for minutes).
            Some(name) => Some(look_named(name, &root, Duration::from_millis(STATE_LOOK_MS)).await),
            None => None,
        }
    };
    let git_future = async {
        if asked_git && readable {
            status.host.git_facts().await
        } else {
            None
        }
    };
    let (look, git) = tokio::join!(look_future, git_future);
    let mut state = match serde_json::to_value(fields(status))? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    always_said(&mut state);
    // The kernel's table as read now, the own install beside it (lifecycle.rs).
    if let Some(guard) = status.host.guard_now().await {
        state.insert("guard".into(), guard);
    }
    // `...(await this.guardNow())`: the kernel's table as read now over the daemon's own record of its guard.
    let state = guard_now_said(&status.paths.state, state).await;
    let state = builder_state(status, state);
    // Each routed service at `liveOf`.
    let state = services_live(status, state);
    let state = spread_modes_state(status, state);
    let mut reply = Map::new();
    reply.insert("where".into(), serde_json::to_value(status.host.where_())?);
    spread(&mut reply, Value::Object(state));
    // Always said: where the sandbox's start stands, in one word (`start_phase`).
    let phase = start_phase(&reply);
    reply.insert("startPhase".into(), json!(phase));
    // `...(await this.healthLag())`: Docker's word behind the daemon's own probe after a thaw.
    if let Some(health) = status.host.health_lag().await {
        reply.insert("health".into(), health);
    }
    engine_notes(status, &mut reply);
    if let Some(look) = look {
        reply.insert("look".into(), serde_json::to_value(look)?);
    }
    if let Some(git) = git {
        reply.insert("git".into(), git);
    }
    Ok(Reply::ok(Value::Object(reply)))
}

fn engine_notes(status: &Status, reply: &mut Map<String, Value>) {
    // The plan in force's notes of what runs here other than on Railway (`notEmulated`: `[{ subject, message }]`), so a
    // server can say each one. Absent when there are none.
    if let Some(notes) = not_emulated(status) {
        reply.insert("notEmulated".into(), notes);
    }
    // The hold port moved at this engine's start (its kept one was taken), and whether pages are held up until the next
    // apply renders the router (lifecycle.rs `move_hold`). Absent when it was not moved. directories of the workspace
    // that cannot be watched (an edit there is not made live).
    if let Some(unwatched) = super::devmode::watch::unwatched(&status.paths.project) {
        reply.insert("unwatched".into(), unwatched);
    }
    // The newest check kept for a read-back by its handle (checks/kept.rs, `/git.lastCheck`).
    if let Some(last) = super::checks::kept::last(&status.paths.work) {
        reply.insert("lastCheck".into(), last);
    }
    // The last outage of each service the standing check saw stop answering and answer again (standing.rs
    // `S/recovered.json`).
    if let Some(recovered) =
        read_json::<Value>(&status.paths.state.join(super::standing::RECOVERED_FILE))
    {
        reply.insert("recovered".into(), recovered);
    }
    // Services started and not yet answered once on their port (standing.rs): starting, not unhealthy, until their
    // start bound: `{ since, forS, boundS }` by key; startPhase "starting" while any is.
    let starting = super::standing::starting_of(&status.paths.state);
    if !starting.is_empty() {
        let now = super::base::clock::now_ms();
        let said: serde_json::Map<String, Value> = starting
            .iter()
            .map(|(key, (since, bound))| {
                (
                    key.clone(),
                    json!({ "since": iso(*since), "forS": (now - since) / 1000, "boundS": bound }),
                )
            })
            .collect();
        reply.insert("starting".into(), Value::Object(said));
        if reply.get("startPhase") == Some(&json!("ready")) {
            reply.insert("startPhase".into(), json!("starting"));
        }
    }
    // The engine's last pause of the stack (standing.rs `S/paused.json`), not an outage.
    if let Some(paused) = read_json::<Value>(&status.paths.state.join(super::standing::PAUSED_FILE))
    {
        reply.insert("paused".into(), paused);
    }
    if let Some(moved) = status.host.hold_moved() {
        reply.insert("holdPortMoved".into(), moved);
    }
    // Each service of the live stack gone bad since it was live (feed.rs, the refresher's `S/unhealthy.json`): `{
    // since, generation, why, lines }` by service name. Absent when none is.
    if let Some(unhealthy) = read_json::<serde_json::Map<String, Value>>(
        &status.paths.state.join(super::names::UNHEALTHY_FILE),
    )
    .map(|rows| {
        // Only what is said of the generation live now.
        let live = status.dev.applied.load(std::sync::atomic::Ordering::SeqCst);
        rows.into_iter()
            .filter(|(_, row)| row["generation"].as_u64() == Some(live))
            // Not one an edit's sync has since seen answer healthy (the file is the refresher's, a look later).
            .filter(|(name, row)| {
                let since = row["since"].as_str().and_then(ms_of);
                match (
                    super::standing::confirmed_at(&status.paths.state, name),
                    since,
                ) {
                    (Some(at), Some(since)) => at < since,
                    _ => true,
                }
            })
            .collect::<serde_json::Map<String, Value>>()
    })
    .filter(|rows| !rows.is_empty())
    {
        reply.insert("unhealthy".into(), Value::Object(unhealthy));
        // A live service gone bad: not ready (said after the start phase was read, so said here).
        if reply.get("startPhase") == Some(&json!("ready")) {
            reply.insert("startPhase".into(), json!("unhealthy"));
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ---------------------------------------------------------------------------------------------------------------

/// The guard's own last install (`CoreOptions.guard`).
#[derive(Debug, Clone, Default)]
pub struct GuardSaid {
    pub verified: bool,
    pub state: Option<String>,
    pub detail: String,
    pub at_ms: i64,
    pub attempts: Option<u64>,
    pub next_at_ms: Option<i64>,
}

/// `{ verified, state?, detail, at, attempts?, nextAt? }`.
pub fn guard_state(said: &GuardSaid) -> IndexMap<String, Value> {
    let mut guard = IndexMap::new();
    guard.insert("verified".into(), json!(said.verified));
    if let Some(state) = said.state.as_ref().filter(|s| !s.is_empty()) {
        guard.insert("state".into(), json!(state));
    }
    guard.insert("detail".into(), json!(said.detail));
    guard.insert("at".into(), json!(iso(said.at_ms)));
    if let Some(attempts) = said.attempts.filter(|a| *a != 0) {
        guard.insert("attempts".into(), json!(attempts));
    }
    if let Some(next) = said.next_at_ms.filter(|n| *n != 0) {
        guard.insert("nextAt".into(), json!(iso(next)));
    }
    guard
}

/// What reading the kernel's guard table came to (`CoreOptions.guardTable`), for `guard_now`.
#[derive(Debug, Clone)]
pub enum TableRead {
    Said {
        state: String,
        detail: String,
        at_ms: i64,
    },
}

/// The kernel's table as read now, the daemon's own last install kept beside it.
pub fn guard_now(own: Option<&GuardSaid>, read: &TableRead) -> Option<IndexMap<String, Value>> {
    let own = own?;
    let said = guard_state(own);
    match read {
        TableRead::Said {
            state,
            detail,
            at_ms,
        } => {
            let mut out = said;
            out.insert("state".into(), json!(state));
            out.insert("detail".into(), json!(detail));
            out.insert("at".into(), json!(iso(*at_ms)));
            out.insert("read".into(), json!(true));
            let mut installed: IndexMap<String, Value> = IndexMap::new();
            if let Some(state) = own.state.as_ref().filter(|s| !s.is_empty()) {
                installed.insert("state".into(), json!(state));
            }
            installed.insert("detail".into(), json!(own.detail));
            installed.insert("at".into(), json!(iso(own.at_ms)));
            out.insert("installed".into(), to_value(installed));
            Some(out)
        }
    }
}

/// Said only while Docker's word is behind the daemon's own probe after a thaw.
pub fn health_lag(probed_at_ms: i64, pending: &[String]) -> Option<Value> {
    if pending.is_empty() {
        return None;
    }
    let at = iso(probed_at_ms);
    let mut sorted = pending.to_vec();
    sorted.sort();
    let mut said = IndexMap::new();
    said.insert("ownProbePassedAt".to_string(), json!(at));
    said.insert("dockerPending".to_string(), json!(sorted));
    said.insert(
        "says".to_string(),
        json!(format!(
            "own probe passed at {}, Docker's word pending",
            &at[11..19]
        )),
    );
    Some(to_value(said))
}

// ---------------------------------------------------------------------------------------------------------------
// The looks.
// ---------------------------------------------------------------------------------------------------------------

/// The longest a look may take, and the most output it returns.
pub const LOOK_MS: u64 = 10_000;
/// A look asked inside `/state`.
pub const STATE_LOOK_MS: u64 = 3_000;
pub const LOOK_BYTES: usize = 512 * 1024;

fn look_failed(ms: u64, output: String, error: String) -> LookAnswer {
    LookAnswer {
        output,
        exit_code: None,
        ms,
        error: Some(error),
    }
}

/// A look asked for by name. The daemon's own command is run; a name it does not know is refused in words, with nothing
/// run.
pub async fn look_named(name: &Value, cwd: &Path, limit: Duration) -> LookAnswer {
    let Some(command) = name.as_str().and_then(look) else {
        let asked: String = super::base::js::string(Some(name))
            .chars()
            .take(60)
            .collect();
        let names = LOOKS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ");
        return look_failed(
            0,
            String::new(),
            format!(
                "no look is named {}: this daemon takes {names}. Nothing was run",
                serde_json::to_string(&asked).unwrap_or_default()
            ),
        );
    };
    run_look(command, cwd, limit).await
}

type Stream = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Runs one of the daemon's looks and returns what it printed (both streams, at most `LOOK_BYTES`). Never fails: a look
/// that could not run or did not end in `limit` says so in `error`.
pub async fn run_look(command: &str, cwd: &Path, limit: Duration) -> LookAnswer {
    let began = Instant::now();
    let spawned = Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            return look_failed(
                began.elapsed().as_millis() as u64,
                String::new(),
                error.to_string(),
            );
        }
    };
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let pump = |stream: Option<Stream>| {
        let output = output.clone();
        async move {
            let Some(mut stream) = stream else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stream.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut out) = output.lock() {
                    let room = LOOK_BYTES.saturating_sub(out.len());
                    out.extend_from_slice(chunk.get(..n.min(room)).unwrap_or_default());
                }
            }
        }
    };
    let stdout = child.stdout.take().map(|s| Box::new(s) as Stream);
    let stderr = child.stderr.take().map(|s| Box::new(s) as Stream);
    let waited = tokio::time::timeout(limit, async {
        tokio::join!(pump(stdout), pump(stderr));
        child.wait().await
    })
    .await;
    let text = output
        .lock()
        .map(|out| String::from_utf8_lossy(&out).into_owned())
        .unwrap_or_default();
    let ms = began.elapsed().as_millis() as u64;
    match waited {
        Ok(Ok(status)) => match status.code() {
            Some(code) => LookAnswer {
                output: text,
                exit_code: Some(code),
                ms,
                error: None,
            },
            None => look_failed(ms, text, "the look was stopped".into()),
        },
        Ok(Err(error)) => look_failed(ms, text, error.to_string()),
        Err(_) => look_failed(
            ms,
            text,
            format!(
                "the look did not end in {} s",
                (limit.as_millis() as f64 / 1000.0).round() as i64
            ),
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Progress: the events file of a bring-up.
// ---------------------------------------------------------------------------------------------------------------

/// One stage a service passes through, as the events file names it.
pub mod stage {
    pub const EDIT_LIVE: &str = "edit-live";
}

/// How an edit was made live per service, for `edit_live_event`.
#[derive(Debug, Clone)]
pub struct Synced {
    pub how: String,
    pub confirmed: bool,
    pub ms: f64,
}

/// The event of an edit the daemon made live with no build. Pure.
pub fn edit_live_event(
    generation: u64,
    ms: f64,
    synced: &IndexMap<String, Synced>,
) -> IndexMap<String, Value> {
    let mut each = IndexMap::new();
    for (name, row) in synced.iter() {
        each.insert(
            name,
            json!({ "how": row.how, "confirmed": row.confirmed, "ms": row.ms.round() as i64 }),
        );
    }
    let mut event = IndexMap::new();
    event.insert("stage".into(), json!(stage::EDIT_LIVE));
    event.insert("kind".into(), json!("sync"));
    event.insert("generation".into(), json!(generation));
    event.insert("services".into(), json!(synced.keys().collect::<Vec<_>>()));
    event.insert("synced".into(), to_value(each));
    event.insert(
        "confirmed".into(),
        json!(synced.values().all(|row| row.confirmed)),
    );
    event.insert("ms".into(), json!(ms.round() as i64));
    event
}

// ---------------------------------------------------------------------------------------------------------------
// `/state`'s modes, builder and guard parts.
// ---------------------------------------------------------------------------------------------------------------

/// `/state`'s modes part: the dev plan's `plan?, modes?`, the databases, `lastLive` (the sync loop's, when the dev
/// plan does not say it), and its production fields.
pub fn modes_state(status: &Status) -> Map<String, Value> {
    let dev_plan = status.dev.dev_plan.lock_anyway().clone();
    let mut said = dev_plan.map(|plan| plan.modes_state()).unwrap_or_default();
    if !said.contains_key("databases")
        && let Some(databases) = super::hosted::databases(status)
    {
        said.insert("databases".into(), databases);
    }
    if !said.contains_key("production") {
        said.insert("production".into(), production_state(status));
    }
    if !said.contains_key("lastLive")
        && let Some(live) = status.last_live()
    {
        said.insert("lastLive".into(), live);
    }
    said
}

/// The background build's (checks/production.rs).
fn production_state(status: &Status) -> Value {
    // The production set's fields (`lastPromotion`, `set`, `setsEnded`, a promotion's `generation`) are the gate's.
    match super::checks::production::state(&status.checks) {
        Value::Object(base) => Value::Object(super::checks::daemon::production_state(
            &status.checks,
            base,
        )),
        other => other,
    }
}

/// The guard as this daemon installed it at its start: verified and when.
pub fn record_guard(status: &Status) {
    let verified = super::stack::guard::guard_verify();
    let at_ms = crate::commands::sandbox_daemon::base::clock::now_ms();
    let said = match verified {
        Ok(()) => GuardSaid {
            verified: true,
            state: Some(super::stack::guard::guard_table().0),
            detail: super::stack::guard::guard_table().1,
            at_ms,
            attempts: Some(1),
            next_at_ms: None,
        },
        Err(error) => GuardSaid {
            verified: false,
            state: None,
            detail: error,
            at_ms,
            attempts: Some(1),
            next_at_ms: None,
        },
    };
    *status.guard_said.lock_anyway() = Some(said);
}

pub fn builder_state(status: &Status, mut state: Map<String, Value>) -> Map<String, Value> {
    state.insert(
        "builds".into(),
        super::devmode::builder::builds_state(&status.dev),
    );
    // `guard`.
    if !state.contains_key("guard")
        && let Some(own) = status.guard_said.lock_anyway().clone()
    {
        let (table, detail) = super::stack::guard::guard_table();
        let read = TableRead::Said {
            state: table,
            detail,
            at_ms: crate::commands::sandbox_daemon::base::clock::now_ms(),
        };
        if let Some(guard) = guard_now(Some(&own), &read)
            && let Ok(guard) = serde_json::to_value(guard)
        {
            state.insert("guard".into(), guard);
        }
    }
    // `router`: the counts of the router's access log (router_log.rs).
    if !state.contains_key("router") {
        state.insert("router".into(), super::router_log::of(status).counts());
    }
    let Some(plan) = status.applied_plan.plan() else {
        return state;
    };
    let mut names: Vec<String> = plan
        .router
        .routes
        .iter()
        .map(|route| route.upstream.clone())
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() || state.contains_key("services") {
        return state;
    }
    let live = status.applied();
    let services: Map<String, Value> = names.into_iter().map(|name| (name, json!(live))).collect();
    state.insert("services".into(), Value::Object(services));
    state
}

/// `state` with the modes part over it.
pub fn spread_modes_state(status: &Status, mut state: Map<String, Value>) -> Map<String, Value> {
    state.extend(modes_state(status));
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `relabel`: an untouched service moves with each generation that does not rebuild it, and stops at one that
    /// does, at one whose services are not known, and at a gap.
    #[test]
    fn relabel_moves_an_untouched_service_with_the_generations() {
        let names = vec!["api".to_string(), "web".to_string()];
        let raise = |generation: u64, services: Option<&[&str]>| Raise {
            generation,
            services: services.map(|s| s.iter().map(|n| n.to_string()).collect()),
        };
        let mut ready = std::collections::BTreeMap::new();
        let raised = vec![
            raise(1, Some(&[])),
            raise(2, Some(&[])),
            raise(3, Some(&["web"])),
            raise(4, Some(&[])),
        ];
        let live = relabel(&names, 1, &raised, &mut ready);
        assert_eq!((live["api"], live["web"]), (4, 2));
        let mut ready = std::collections::BTreeMap::new();
        let live = relabel(
            &names,
            1,
            &[raise(2, None), raise(3, Some(&[]))],
            &mut ready,
        );
        assert_eq!(live["api"], 1, "not known what 2 rebuilds: the label stays");
        let mut ready = std::collections::BTreeMap::new();
        let live = relabel(&names, 1, &[raise(3, Some(&[]))], &mut ready);
        assert_eq!(live["api"], 1, "a gap");
    }
}

/// `/state.startPhase`: where the sandbox's start stands, from what the state says: "sealed" (sealing or sealed),
/// "preparing" (a ready step in hand), "stopped" (closing, or its services stopped by /down), "failed" (the ready
/// failed, its bring-up failed, or the start failed with no try left), "starting" (down, awaiting its up, or a start to
/// be tried again), else "ready". Pure.
pub fn start_phase(state: &Map<String, Value>) -> &'static str {
    let lock = state.get("lock").and_then(Value::as_str).unwrap_or("");
    let has = |key: &str| state.get(key).is_some_and(|v| !v.is_null());
    let start_failed = state.get("startFailed").filter(|v| !v.is_null());
    match lock {
        "sealing" | "sealed" => "sealed",
        // A fork whose ready procedure failed (`forkReadyFailed`): failed, plainly, though it may be asked again.
        "preparing" if has("forkReadyFailed") => "failed",
        "preparing" => "preparing",
        "closing" => "stopped",
        "failed" => "failed",
        _ if has("step") => "preparing",
        _ if has("servicesStopped") => "stopped",
        // A bring-up that failed (its caller's or the engine's own): failed, never ready, until the next one begins.
        _ if has("bringUpFailed") => "failed",
        _ if start_failed.is_some_and(|f| f.get("againInMs").is_none()) => "failed",
        _ if has("awaitingUp")
            || start_failed.is_some()
            || state.get("down") == Some(&json!(true)) =>
        {
            "starting"
        }
        _ => "ready",
    }
}

#[cfg(test)]
mod start_phase_tests {
    use super::*;

    #[test]
    fn the_start_phase_is_said_in_one_word() {
        let of = |v: Value| start_phase(v.as_object().unwrap());
        assert_eq!(of(json!({ "lock": "open" })), "ready");
        assert_eq!(
            of(json!({ "lock": "preparing", "step": { "n": 1 } })),
            "preparing"
        );
        assert_eq!(of(json!({ "lock": "sealed" })), "sealed");
        assert_eq!(
            of(json!({ "lock": "open", "down": true, "awaitingUp": {} })),
            "starting"
        );
        assert_eq!(
            of(json!({ "lock": "open", "down": true, "startFailed": { "againInMs": 10000 } })),
            "starting"
        );
        assert_eq!(
            of(json!({ "lock": "open", "down": true, "startFailed": { "tries": 3 } })),
            "failed"
        );
        assert_eq!(
            of(json!({ "lock": "open", "servicesStopped": {} })),
            "stopped"
        );
        assert_eq!(of(json!({ "lock": "failed" })), "failed");
        assert_eq!(
            of(json!({ "lock": "open", "bringUpFailed": "api did not come up" })),
            "failed"
        );
        assert_eq!(
            of(json!({ "lock": "open", "down": true, "awaitingUp": {}, "bringUpFailed": "x" })),
            "failed"
        );
    }
}
