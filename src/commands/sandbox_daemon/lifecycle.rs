//! The daemon's lifecycle: the lock, the generation and the barrier's core half, seal and unseal, the ready
//! procedure on a forked disk, identity and fork detection, and the sandbox's lifetime.
//!
//! Routes: `/alive`, `/keep`, `/host`, `/ready`, `/fork-ready`, `/started`, `/saved`, `/forks`, `/hold`,
//! `/release`, `/take-check`, `/seal`, `/unseal`, `/close`; and the guard every other route passes (503 while
//! `preparing`/`failed`, 423 for `/edit` and `/run` under a seal or a close, 503 for `/wait` and `/run` while a
//! caller's bring-up is awaited).
//!
//! Everything that touches Docker, git snapshots, the watcher or the plan is behind [`Hooks`], which is also how
//! the tests stand fakes in.

pub mod down;
pub mod fork;
pub mod generation;
pub mod hold;
pub mod hosts;
pub mod identity;
pub mod lifetime;
pub mod lock;
pub mod ready;
pub mod seal;
pub mod settle;
pub mod teardown;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use anyhow::{Context as _, Result};

use super::base::clock::{iso, now_ms};
use super::base::lock::LockAnyway as _;
use super::devmode::live::Outcome;
use super::stack::guard;
use super::types;

use super::types::LockState;

/// A JSON object being built: a reply, a fragment of `/state`.
pub type Obj = Map<String, Value>;

/// A route's answer: its status and JSON body (the engine's one reply type).
pub use super::base::reply::Reply;

/// How long an edit or a run waits for a seal to be lifted before it is told "sealed" (`SEALED_WAIT_MS`).
pub const SEALED_WAIT_MS: u64 = 20_000;

/// What the counted session sets on the engine it starts detached.
pub const DETACHED_ENV: &str = "RAILWAY_DEV_DAEMON_DETACHED";
/// A start after a seal that failed is tried again after these (`START_AGAIN_MS`).
pub const START_AGAIN_MS: [u64; 2] = [10_000, 60_000];

/// What kind of failure a start's lines say (for a server to word it): "slow" (a service not ready,
/// or Compose making no container, within its bound, or Docker not answering: it may be tried again, and the engine
/// does), "build" (a build failed), "crashed" (a service exited or keeps crashing), else "other".
pub fn failure_kind(lines: &[String]) -> &'static str {
    let text = lines.join("\n");
    if text.contains("did not become ready within")
        || text.contains("has not created a container")
        || text.contains("did not answer")
    {
        "slow"
    } else if text.contains("Build failed") || text.contains("did not build") {
        "build"
    } else if text.contains("keeps crashing") || text.contains("exited") || text.contains("crashed")
    {
        "crashed"
    } else {
        "other"
    }
}

/// The first `most` characters of `text`.
pub fn cut(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

/// The first line of an error, cut to `most` characters.
pub fn first_line(text: &str, most: usize) -> String {
    cut(text.split('\n').next().unwrap_or(""), most)
}

pub use super::names::safe_id;

/// The sandbox this daemon runs in, as the platform names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxRef {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Why a step of the lifecycle failed: a sentence for the person reading the answer (a command's error, a file that
/// could not be written, a field of a request that is wrong). It is said as it is, so it carries no other structure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize)]
#[error("{0}")]
#[serde(transparent)]
pub struct LifecycleError(pub String);

impl From<LifecycleError> for String {
    fn from(error: LifecycleError) -> Self {
        error.0
    }
}

impl From<String> for LifecycleError {
    fn from(said: String) -> Self {
        Self(said)
    }
}

impl From<&str> for LifecycleError {
    fn from(said: &str) -> Self {
        Self(said.to_string())
    }
}

/// A step's result from a hook that only says whether it worked (remove containers, install the guard).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepResult {
    pub ok: bool,
    pub detail: Option<String>,
}

/// The workload's stop, answered: `container` names one that would not stop.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StopResult {
    pub ok: bool,
    pub container: Option<String>,
    pub detail: Option<String>,
}

/// The workload's freeze, answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FreezeResult {
    pub ok: bool,
    pub frozen: Vec<String>,
    pub durable: Vec<String>,
    pub not_durable: Vec<String>,
    pub container: Option<String>,
    pub detail: Option<String>,
    /// The freeze's own parts (`FreezeMs`), passed through to the seal's `parts.freeze`.
    pub ms: Option<Value>,
}

/// The workload's thaw, answered: `missing` are containers not running afterwards.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThawResult {
    pub ok: bool,
    pub missing: Vec<String>,
    pub detail: Option<String>,
}

/// What the settle of a forked disk did (step 0 of ready).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settled {
    pub copy: bool,
    /// The sandbox the disk came from, when the disk says.
    pub from: Option<String>,
    pub cleared: Vec<String>,
}

/// The source's after-check of a take, or a fork's check of its own disk (`TakeChecked`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TakeChecked {
    pub ok: bool,
    pub said: String,
    pub why: Option<String>,
    pub ms: u64,
    /// The whole answer, as the shell said it, for `/take-check`'s reply.
    pub reply: Obj,
}

/// Whether the sandbox's counted session runs.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub running: bool,
    pub ended: Option<(String, String)>,
}

/// What `/fork-ready` asks of the plan the fork holds: its own public addresses.
#[derive(Debug, Clone, PartialEq)]
pub enum Addresses {
    Set {
        domains: std::collections::BTreeMap<String, String>,
    },
    Refused {
        reason: String,
        needs: Option<Vec<String>>,
    },
}

/// Everything the lifecycle does to the machine. Each method's default is what the lifecycle does when nothing is
/// hooked in; a hook's `Err` is that action failing.
#[async_trait]
pub trait Hooks: Send + Sync + 'static {
    /// The watcher's flush (the barrier's first half): the generation once every change written before the call has
    /// been counted. `None`: no watcher; the core's own count stands.
    async fn flush(&self) -> Option<u64> {
        None
    }
    /// The counted session (`None` outside a sandbox).
    fn session(&self) -> Option<SessionInfo> {
        None
    }
    /// The restart supervisor's refusals: `{ at, container, why }`, newest last.
    fn not_started(&self) -> Vec<Value> {
        Vec::new()
    }
    /// `/state.restarts`: by service, how its restart policy stands. `None`: nothing to say.
    fn restarts_said(&self) -> Option<Value> {
        None
    }
    /// The sandbox's idle timeout in minutes (the seed's record).
    fn idle_timeout_minutes(&self) -> Option<u64> {
        None
    }
    /// The builder's pump: a generation is wanted and no build is in hand. The lifecycle owns only the start after a
    /// seal; building generations is the builder's.
    fn pump(&self) {}
    /// A start after a seal began: one more of `/state.builds.started` (the builder's count).
    fn count_build(&self) {}
    /// Stops the build in hand where it safely can (the builder's abort); `/down` asks it.
    fn abort_build(&self) {}
    async fn stop_services(&self) -> Option<Result<StopResult, LifecycleError>> {
        None
    }
    fn can_freeze(&self) -> bool {
        false
    }
    async fn freeze_services(&self) -> Result<FreezeResult, LifecycleError> {
        Err("this daemon cannot freeze".into())
    }
    async fn thaw_services(&self) -> Option<Result<ThawResult, LifecycleError>> {
        None
    }
    /// After a thaw: whether Docker's health came back.
    fn can_heal(&self) -> bool {
        false
    }
    async fn health_back(&self) -> Result<Outcome, LifecycleError> {
        Ok(Outcome::ok())
    }
    /// Of `names`, those Docker does not call healthy now. `None`: not asked (no
    /// `/state.health`).
    async fn health_behind(&self, _names: &[String]) -> Option<Vec<String>> {
        None
    }
    /// Unseal: the same workspace's services started again. `None`: `start_services`.
    async fn restart_services(&self) -> Option<Result<Outcome, LifecycleError>> {
        None
    }
    /// The start of a ready procedure not asked by `/fork-ready`. `None`: nothing to start.
    async fn start_services(&self) -> Option<Result<Outcome, LifecycleError>> {
        None
    }
    /// `/fork-ready`'s start. `None`: `restart_services`.
    async fn start_copy(&self) -> Option<Result<Outcome, LifecycleError>> {
        None
    }
    /// Ready, step 1.
    async fn remove_containers(&self) -> Option<Result<StepResult, LifecycleError>> {
        None
    }
    /// Ready, step 2.
    async fn install_guard(&self) -> Option<Result<StepResult, LifecycleError>> {
        None
    }
    /// Ready, step 8: `None` when the daemon has no such wait.
    fn have_variables(&self) -> Option<bool> {
        None
    }
    /// Ready, step 0, the settle of a forked disk: owned elsewhere; the default settles nothing.
    fn settle_copy(&self, _sandbox_id: &str) -> Result<Settled, LifecycleError> {
        Ok(Settled::default())
    }
    /// The snapshot commit: the reply's `snapshot`, with `branch` and, on failure, `error`.
    async fn take_snapshot(&self) -> Value {
        json!({ "branch": "", "leftOut": [], "dropped": [], "branches": [], "error": "this daemon takes no snapshot" })
    }
    /// The seal's last write: `sync`.
    fn sync(&self) {
        // The seal's sync is best effort, at most a minute: a disk that cannot be synced is captured as it is.
        let _ = super::base::launch::run_within(
            super::base::launch::std_command("sync", &[], &[]),
            Some(Duration::from_secs(60)),
        );
    }
    /// A take's manifest under the seal; `None`: not given.
    async fn write_take(
        &self,
        _take: &seal::Take,
        _frozen: bool,
    ) -> Option<Result<Value, LifecycleError>> {
        None
    }
    /// The source's after-check of a take.
    async fn check_take(&self, _take: &seal::Take) -> Option<Result<TakeChecked, LifecycleError>> {
        None
    }
    /// `/fork-ready`: this fork's own disk against its take's manifest.
    async fn check_copy(&self, _take: &seal::Take) -> Option<Result<TakeChecked, LifecycleError>> {
        None
    }
    /// `/fork-ready`'s `spareDomains`: this fork's spares in place of its source's. `Ok` when there
    /// is nothing to do.
    fn set_spares(&self, _spares: &[String]) -> Result<(), LifecycleError> {
        Ok(())
    }
    /// `/fork-ready`: this sandbox's own addresses written into the plan it holds. `None`: not given.
    async fn set_addresses(
        &self,
        _domains: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Option<Result<Addresses, LifecycleError>> {
        None
    }
    /// `/down`'s account: the services that have a container now (their compose keys), read before they are
    /// stopped. `None`: the reply names none.
    async fn running_services(&self) -> Option<Vec<String>> {
        None
    }
    /// The turns in flight recorded with a save.
    fn record_turns_at_save(&self, _sandbox_id: &str) {}
    /// A check's record no longer answers (the verified record's owner).
    fn forget_check(&self) {}
    /// The seal: a production set that is up beside the dev servers is taken down before anything is stopped
    /// (checks/daemon.rs `end_for_seal`). True when one was.
    async fn end_beside(&self) -> bool {
        false
    }
    /// A background production build is asked to end after the service in hand.
    fn pause_production(&self) {}
    /// What runs under the host's server, as `/alive` words (CtxHooks over hosts.rs).
    fn host_work(&self, _now: i64) -> Vec<String> {
        vec![]
    }
    /// What the last teardown prepare on this disk did (`teardown`, `/state.teardown`).
    fn teardown(&self) -> Option<Value> {
        None
    }
    /// The rest of `/state` (state.rs), merged into replies that spread the state.
    fn state_extra(&self) -> Obj {
        Obj::new()
    }
    /// What the daemon counts that the lifecycle reads ([`Counts`]). `None`: nothing is counted outside it.
    fn counts(&self) -> Option<Counts> {
        None
    }
    /// The lifecycle's state, out to the daemon for its guard, its seal gate and `where`.
    fn publish(&self, _said: &Published) {}
    /// `where` as the daemon says it. `None`: the lifecycle says its own.
    fn where_value(&self) -> Option<Value> {
        None
    }
    /// At the unseal: what the daemon's reply cache answered under a quiet seal reaches the disk.
    fn write_held_replies(&self) {}
}

/// What the daemon counts that the lifecycle reads: the requests in flight, the generation and what is applied.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Counts {
    pub in_flight: u32,
    pub runs_in_flight: u32,
    pub answering_now: u32,
    pub generation: u64,
    pub applied: u64,
}

/// The lifecycle's state as it is published to the daemon ([`Hooks::publish`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    pub lock: LockState,
    pub step: Option<types::ReadyStep>,
    pub generation: u64,
    pub applied: u64,
    pub failure: Option<types::WhereFailed>,
    pub awaiting_up: Option<String>,
}

/// How the lifecycle is set up (the values; the actions are [`Hooks`]).
#[derive(Debug, Clone)]
pub struct Options {
    /// The workspace (`/work/<slug>`).
    pub root: PathBuf,
    /// `W/`: `<root>/.railway/local/workspace`.
    pub state_dir: PathBuf,
    pub sandbox: Option<SandboxRef>,
    pub fork: Option<String>,
    /// The quiet directory under a seal (`/dev/shm/railway-dev-<slug>`).
    pub quiet_dir: Option<PathBuf>,
    /// Where `/forks` writes (`/work/.railway-dev-forks.json`).
    pub forks_file: PathBuf,
    /// How long `/edit` and `/run` wait for a seal to lift.
    pub sealed_wait_ms: u64,
}

impl Options {
    /// The defaults for a workspace: `W/` under it, the forks file beside it, the env's seal kind.
    pub fn for_root(root: PathBuf, sandbox: Option<SandboxRef>) -> Self {
        let state_dir = super::base::paths::state_dir(&root).join("workspace");
        let forks_file = root
            .parent()
            .map(|p| p.join(super::names::FORKS_FILE))
            .unwrap_or_else(|| PathBuf::from(super::names::FORKS_FILE));
        Self {
            root,
            state_dir,
            sandbox,
            fork: None,
            quiet_dir: None,
            forks_file,
            sealed_wait_ms: SEALED_WAIT_MS,
        }
    }
}

/// The ready step in hand, and why it could not be completed (`step`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub n: u32,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub damaged: bool,
    /// When the step began (epoch ms): `/state.step.since` while it is in hand.
    #[serde(skip)]
    pub since_ms: i64,
    /// A step that waits on something that did not answer in its bound: the try in hand, and what it says meanwhile.
    #[serde(skip)]
    pub tries: Option<u32>,
    #[serde(skip)]
    pub said: Option<String>,
}

impl Step {
    pub fn new(n: u32, what: impl Into<String>) -> Self {
        Self {
            n,
            what: what.into(),
            reason: None,
            damaged: false,
            since_ms: now_ms(),
            tries: None,
            said: None,
        }
    }

    /// The step, failed for `reason`.
    pub fn failed(n: u32, what: impl Into<String>, reason: String) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(n, what)
        }
    }
}

/// One step's wall time (`StepTime`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepTime {
    pub step: String,
    pub ms: u64,
}

/// Closes the step named and records its time.
pub(crate) struct StepTimer {
    at: std::time::Instant,
    pub steps: Vec<StepTime>,
}

impl StepTimer {
    pub fn new() -> Self {
        Self {
            at: std::time::Instant::now(),
            steps: Vec::new(),
        }
    }
    pub fn did(&mut self, step: impl Into<String>) {
        let now = std::time::Instant::now();
        self.steps.push(StepTime {
            step: step.into(),
            ms: now.duration_since(self.at).as_millis() as u64,
        });
        self.at = now;
    }
    pub fn total_ms(&self) -> u64 {
        self.steps.iter().map(|s| s.ms).sum()
    }
    pub fn json(&self) -> Value {
        serde_json::to_value(&self.steps).unwrap_or(Value::Array(vec![]))
    }
}

/// Everything the lifecycle keeps in memory. Never held across an await.
pub(crate) struct State {
    // the lock
    pub lock: LockState,
    pub step: Option<Step>,
    pub started: bool,
    pub sealed_written: bool,
    pub interrupted: Option<String>,
    pub since_seal: std::collections::BTreeSet<String>,
    pub down: bool,
    pub frozen: bool,
    pub durable: Vec<String>,
    pub fell_back: Option<String>,
    pub thawed: bool,
    /// After a thaw: when the daemon's own probes passed, and of which containers. Dropped once
    /// Docker's word has followed, at any other start or build, and after two minutes.
    pub thaw_probed: Option<(i64, Vec<String>)>,
    /// Docker's word on `thaw_probed` as last read for `/state`: when, and who is still behind.
    pub lag_read: Option<(i64, Vec<String>)>,
    /// The newest snapshot's generation and, when it failed, git's reason: `/state.snapshotFailed`.
    pub last_snapshot: Option<(u64, Option<String>)>,
    pub sealers: Vec<(String, seal::Holder)>,
    pub sealer_epoch: u64,
    pub lapsed: Vec<seal::Lapsed>,
    pub seal_wait_since: Option<i64>,
    pub head_moved: Option<String>,
    pub unnamed: Option<String>,
    // requests
    pub in_flight: u32,
    pub runs_in_flight: u32,
    pub answering_now: u32,
    // the generation (the core's half)
    pub generation: u64,
    pub applied: u64,
    pub failure: Option<generation::Failure>,
    pub wanted: u64,
    pub building: Option<u64>,
    pub production_run: Option<String>,
    // the start after a seal
    pub restarted: Option<Outcome>,
    pub start_failed: Option<Value>,
    pub start_tries: usize,
    /// The last `/fork-ready` that failed (500), `{ at, status, reason }`, until one goes well. A copy
    /// whose ready procedure failed says so in /state (`forkReadyFailed`, startPhase "failed"), not "waiting".
    pub fork_ready_failed: Option<Value>,
    pub start_epoch: u64,
    pub starting_copy: bool,
    /// How many starts a fork's own start (`/fork-ready`) has had, its retries included.
    pub fork_start_tries: u64,
    pub forks_owed: Option<String>,
    // a fork waiting for its caller's up
    pub awaiting_up: Option<ready::AwaitingUp>,
    pub await_epoch: u64,
    // stopped by the caller (`/down`)
    pub stopped: Option<down::Stopped>,
    // replies under a quiet seal
    pub held_replies: Vec<(String, Value)>,
    // lifetime
    pub last_work: i64,
    pub lock_seen: LockState,
    /// Down after a seal: the services whose replicas the start in hand has brought up.
    pub up_again: std::collections::BTreeSet<String>,
}

impl State {
    fn new() -> Self {
        let now = now_ms();
        Self {
            lock: LockState::Open,
            step: None,
            started: false,
            sealed_written: false,
            interrupted: None,
            since_seal: Default::default(),
            down: false,
            frozen: false,
            durable: vec![],
            fell_back: None,
            thawed: false,
            thaw_probed: None,
            lag_read: None,
            last_snapshot: None,
            sealers: vec![],
            sealer_epoch: 0,
            lapsed: vec![],
            seal_wait_since: None,
            head_moved: None,
            unnamed: None,
            in_flight: 0,
            runs_in_flight: 0,
            answering_now: 0,
            generation: 0,
            applied: 0,
            failure: None,
            wanted: 0,
            building: None,
            production_run: None,
            restarted: None,
            start_failed: None,
            start_tries: 0,
            fork_ready_failed: None,
            start_epoch: 0,
            starting_copy: false,
            fork_start_tries: 0,
            forks_owed: None,
            awaiting_up: None,
            await_epoch: 0,
            stopped: None,
            held_replies: vec![],
            last_work: now,
            lock_seen: LockState::Open,
            up_again: Default::default(),
        }
    }
}

/// The daemon's lifecycle. Shared as `Arc<Lifecycle>` by every route.
pub struct Lifecycle {
    pub(crate) opts: Options,
    pub(crate) hooks: Arc<dyn Hooks>,
    pub(crate) st: Mutex<State>,
    /// Woken on every change a waiter may be waiting for.
    pub(crate) changed: Notify,
    /// One ready procedure at a time.
    pub(crate) ready_lock: tokio::sync::Mutex<()>,
    /// One `/down` or `/services-up` at a time.
    pub(crate) down_lock: tokio::sync::Mutex<()>,
    /// The daemon's guard record, made at its start before anything is started or carried.
    pub(crate) guard: std::sync::OnceLock<Arc<guard::GuardAtStart>>,
    /// The kernel's table as last read for `/state`: when, and what.
    pub(crate) table_read: Mutex<Option<(i64, guard::GuardState)>>,
    /// The router's hold, counted (`holds`: passed, held, refused, stale, public, reloaded).
    pub(crate) holds: Mutex<types::HoldCounts>,
    /// Held while the state is published, so that two publishes reach the daemon in the order they were read.
    publishing: Mutex<()>,
}

impl Lifecycle {
    /// A lifecycle over `opts`, acting on the machine through `hooks`.
    pub fn new(opts: Options, hooks: Arc<dyn Hooks>) -> Arc<Self> {
        Arc::new(Self {
            opts,
            hooks,
            st: Mutex::new(State::new()),
            changed: Notify::new(),
            ready_lock: tokio::sync::Mutex::new(()),
            down_lock: tokio::sync::Mutex::new(()),
            guard: std::sync::OnceLock::new(),
            table_read: Mutex::new(None),
            holds: Mutex::new(Default::default()),
            publishing: Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// The snapshot just taken, `{ …, error?, generation? }`;
    /// with no generation in it, `generation` is the one it was taken at.
    pub(crate) fn snapshot_taken(&self, taken: &Value, generation: u64) {
        let generation = taken
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(generation);
        let error = taken
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map(str::to_string);
        self.st().last_snapshot = Some((generation, error));
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock_anyway()
    }

    /// Wakes every waiter.
    pub(crate) fn wake(&self) {
        self.publish();
        self.changed.notify_waiters();
    }

    /// What the other packages count, into the lifecycle's state: requests in flight (http.rs), the generation
    /// (devmode.rs) and what is applied (docker.rs). Each only rises here, except the request counts.
    pub(crate) fn pull(&self) {
        let Some(counts) = self.hooks.counts() else {
            return;
        };
        let Ok(mut st) = self.st.try_lock() else {
            return;
        };
        st.in_flight = counts.in_flight;
        st.runs_in_flight = counts.runs_in_flight;
        st.answering_now = counts.answering_now;
        if counts.generation > st.generation {
            st.generation = counts.generation;
            st.wanted = st.wanted.max(counts.generation);
        }
        st.applied = st.applied.max(counts.applied);
    }

    /// The lifecycle's state, out to the daemon ([`Hooks::publish`]) for its guard, its seal gate and `where`.
    pub(crate) fn publish(&self) {
        let _in_order = self.publishing.lock_anyway();
        // Waits for the state rather than skipping: a publish skipped while another thread held it left `where`
        // (a failure just settled) stale until some later publish. Nothing calls this with the state held.
        let said = {
            let st = self.st();
            Published {
                lock: st.lock,
                step: st.step.as_ref().map(|s| types::ReadyStep {
                    n: s.n,
                    what: s.what.clone(),
                    reason: s.reason.clone(),
                    damaged: s.damaged.then_some(true),
                    // While in hand (not failed): since when, and the tries of a step waiting on what does not answer.
                    since: (s.reason.is_none() && s.since_ms > 0).then(|| iso(s.since_ms)),
                    tries: s.tries.filter(|_| s.reason.is_none()),
                    said: s.said.clone().filter(|_| s.reason.is_none()),
                }),
                generation: st.generation,
                applied: st.applied,
                failure: st.failure.as_ref().map(|f| types::WhereFailed {
                    generation: f.generation,
                    service: f.service.clone(),
                    how: f.how.clone(),
                }),
                awaiting_up: st.awaiting_up.as_ref().map(ready::not_up_yet),
            }
        };
        self.hooks.publish(&said);
    }

    /// `until`: waits, at most `ms`, for `done`; true when it held.
    pub(crate) async fn until(&self, ms: u64, done: impl Fn(&State) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            self.pull();
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done(&self.st()) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let step = (deadline - now).min(Duration::from_millis(50));
            // Woken or timed out, the loop looks again either way.
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    /// The lock now.
    pub fn lock(&self) -> LockState {
        self.st().lock
    }

    /// `where`: in every reply that says where it is from.
    pub fn where_obj(&self) -> Value {
        self.publish();
        if let Some(said) = self.hooks.where_value() {
            return said;
        }
        let branch = ready::branch_now(&self.opts.root);
        let session = self.hooks.session();
        let st = self.st();
        let mut w = Obj::new();
        if let Some(sandbox) = &self.opts.sandbox {
            w.insert(
                "sandbox".into(),
                serde_json::to_value(sandbox).unwrap_or(Value::Null),
            );
        }
        if let Some(fork) = &self.opts.fork {
            w.insert("fork".into(), json!(fork));
        }
        w.insert("branch".into(), json!(branch));
        w.insert("generation".into(), json!(st.generation));
        w.insert("applied".into(), json!(st.applied));
        if let Some(failure) = st.failure.as_ref().filter(|f| f.generation > st.applied) {
            let mut failed = Obj::new();
            failed.insert("generation".into(), json!(failure.generation));
            if let Some(service) = &failure.service {
                failed.insert("service".into(), json!(service));
            }
            w.insert("failed".into(), Value::Object(failed));
        }
        if session.is_some_and(|s| !s.running) {
            w.insert("session".into(), json!(false));
        }
        Value::Object(w)
    }

    /// A reply object that starts with a `where` said before the route acted (so it tells
    /// where the workspace stood when the request came, not after the route changed it).
    pub fn with_where_at(at: Value, rest: Obj) -> Obj {
        let mut reply = Obj::new();
        reply.insert("where".into(), at);
        reply.extend(rest);
        reply
    }

    /// A reply object that starts with `where`.
    pub fn with_where(&self, rest: Obj) -> Obj {
        let mut reply = Obj::new();
        reply.insert("where".into(), self.where_obj());
        reply.extend(rest);
        reply
    }
}

/// One request to the engine at `socket` on its `/v1` door: `method` on `path`, under `key` when it is a write.
pub(crate) async fn ask_engine(
    socket: &str,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&str>,
) -> std::result::Result<(u16, String), super::base::socket::PostError> {
    super::base::socket::request_unix(socket, method, path, key, body).await
}

/// What a program run by [`base::launch::run_within`](super::base::launch::run_within) printed, when it ran to its
/// end; `None` when it could not start or was cut at its limit.
pub(crate) fn printed(ended: super::base::launch::Ended) -> Option<String> {
    match ended {
        super::base::launch::Ended::Exited { stdout, .. } => Some(stdout),
        _ => None,
    }
}

/// Reads a JSON body field as an object, `{}` when it is anything else (a body that does not parse is `{}`).
pub(crate) fn body_obj(body: &Value) -> Obj {
    body.as_object().cloned().unwrap_or_default()
}

// ---- the daemon's routes, as http.rs calls them ------------------------------------------------------------------

/// Whether no apply is in hand in this process: no
/// generation being built, or a `/plan/up` bring-up in hand (the daemon's own Compose `up`: `awaitingUp`, not yet
/// failed). No restart races either. (The lock is read apart: it is not taken with the state.)
pub fn no_apply_in_hand(core: &Lifecycle) -> bool {
    let st = core.st();
    st.building.is_none()
        && !st
            .awaiting_up
            .as_ref()
            .is_some_and(|up| up.failed.is_none())
}

/// The routes this package answers, after the shared dispatcher has done the reply cache. `None`: not one of
/// lifecycle's routes (the dispatcher goes on, through [`Lifecycle::guard`] first).
#[cfg(test)]
pub async fn route(core: &Arc<Lifecycle>, route: &str, body: Value) -> Option<Reply> {
    Some(match route {
        "/alive" => lifetime::alive_route(core, body).await,
        "/host" => lifetime::host_route(core, body).await,
        "/fork-ready" => ready::fork_ready_route(core, body).await,
        _ => {
            if let Some(refused) = core.guard() {
                return Some(refused);
            }
            match route {
                "/forks" => lifetime::forks_route(core, body).await,
                "/take-check" => seal::take_check_route(core, body).await,
                "/seal" => seal::seal_route(core, body).await,
                "/unseal" => seal::unseal_route(core, body).await,
                "/down" => down::down_route(core, body).await,
                "/services-up" => down::services_up_route(core, body).await,
                _ => return None,
            }
        }
    })
}

/// What `GET /hold` answers.
pub struct HoldSaid {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Whether `pid` is a daemon's process, by its command line.
pub(crate) fn is_daemon(pid: i64) -> bool {
    lifetime::looks_serve(pid)
}

/// One asking of the guard for the plan LAST applied (its attached hosts resolved now), as the supervisor and
/// ready's step 2 ask it.
pub fn guard_verify(state: &std::path::Path) -> guard::Verify {
    let state = state.to_path_buf();
    Arc::new(move || {
        let state = state.clone();
        Box::pin(async move {
            let read: Option<Value> =
                std::fs::read_to_string(state.join(super::plan::APPLIED_DOCUMENT_FILE))
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok());
            let domains: Vec<(String, String)> = read
                .as_ref()
                .and_then(|plan| plan.get("attached"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    Some((
                        entry.get("name")?.as_str()?.to_string(),
                        entry.get("host")?.as_str()?.to_string(),
                    ))
                })
                .collect();
            let resolv = guard::host_resolv_conf();
            let run = guard::real_run();
            let attached = guard::resolve_attached(&domains, resolv.as_deref(), &run).await;
            guard::ensure_guard(
                &attached,
                resolv.as_deref(),
                super::names::network_guard().as_deref(),
                &run,
            )
            .await
        })
    })
}

/// The home a sandbox's hosts live in: `$HOME`, and only inside a sandbox (never a person's own home on a laptop).
pub fn sandbox_home() -> Option<std::path::PathBuf> {
    super::base::sandbox::machine_is_sandbox().then(dirs::home_dir)?
}

/// The plan's mounts (`hostPath`s of the plan last applied), each once.
pub(crate) fn applied_mounts(state: &std::path::Path) -> Vec<String> {
    let read: Option<Value> =
        std::fs::read_to_string(state.join(super::plan::APPLIED_DOCUMENT_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
    let mut mounts: Vec<String> = vec![];
    for service in read
        .as_ref()
        .and_then(|plan| plan.get("services"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for volume in service
            .get("volumes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(path) = volume.get("hostPath").and_then(Value::as_str)
                && !mounts.iter().any(|m| m == path)
            {
                mounts.push(path.to_string());
            }
        }
    }
    mounts
}

/// Ready step 1's bound on each Docker call, and how many times it is asked before the ready fails in words (so a
/// Docker that does not answer fails the ready in words, not a wait without end).
pub const STEP1_BOUND: Duration = Duration::from_secs(60);
pub const STEP1_TRIES: u32 = 3;

/// Ready step 1's workload removal, bounded: the project's containers but the
/// router's, listed and removed with `docker rm --force`. A call that does not answer in `bound` is asked again, up
/// to `tries` times, each wait said (`note`: the try and its words, for `/state.step` and the log); then the step
/// fails in words naming Docker, never a silent wait. A `docker rm` that answers with an error fails it at once.
pub async fn remove_workload(
    run: &super::docker::DockerRun,
    project: &str,
    bound: Duration,
    tries: u32,
    note: &(dyn Fn(u32, String) + Send + Sync),
) -> StepResult {
    let mut last = String::new();
    for attempt in 1..=tries {
        let waited = |what: &str| {
            let said = format!(
                "{what} did not answer in {} s (try {attempt} of {tries}){}",
                bound.as_secs_f64(),
                if attempt < tries {
                    "; asking again"
                } else {
                    ""
                }
            );
            eprintln!("railway stack serve: ready step 1: {said}");
            note(attempt, said.clone());
            said
        };
        let listed =
            match tokio::time::timeout(bound, super::docker::containers_listed(run, project)).await
            {
                Err(_) => {
                    last = waited("Docker's list of the workload containers (`docker ps`)");
                    continue;
                }
                Ok(None) => {
                    last = waited(
                        "Docker's list of the workload containers (`docker ps`, which failed)",
                    );
                    continue;
                }
                Ok(Some(rows)) => rows,
            };
        let left: Vec<String> = listed
            .into_iter()
            .filter(|row| row.service != super::compose::ROUTER_KEY)
            .map(|row| row.id)
            .collect();
        if left.is_empty() {
            return StepResult {
                ok: true,
                detail: None,
            };
        }
        let ran = match tokio::time::timeout(
            bound,
            run([vec!["rm".to_string(), "--force".into()], left].concat()),
        )
        .await
        {
            Err(_) => {
                last = waited("`docker rm --force` of the workload containers");
                continue;
            }
            Ok(ran) => ran,
        };
        return if ran.status == 0 {
            StepResult {
                ok: true,
                detail: None,
            }
        } else {
            StepResult {
                ok: false,
                detail: Some(
                    ran.stderr
                        .trim()
                        .split('\n')
                        .next_back()
                        .filter(|l| !l.is_empty())
                        .unwrap_or("docker rm failed")
                        .to_string(),
                ),
            }
        };
    }
    StepResult {
        ok: false,
        detail: Some(format!(
            "Docker did not answer, {tries} times in a row ({last}): the workload containers could not be removed; Docker may be starting or the machine short of memory. The next ready tries again."
        )),
    }
}

/// Where a NEW hold port is chosen: not the kernel's ephemeral range, where outbound connections and Docker's
/// unnumbered publishes take ports too, so a kept one could be found taken at a later start. Clear of what the engine
/// hands out: service host ports (their own port, else +10000 and up: 10000-19999 for the common ones), the spare
/// addresses (8101-8105), the router (80, 8080, 8880, 18080, 28080, then 28081-28480); the apply server is a unix
/// socket and the relay is stdio.
pub const HOLD_PORTS: std::ops::Range<u16> = 20000..28000;

/// The hold listener, bound (`S/hold-port`): a port given is bound as given; the kept port when it can be bound (a
/// running sandbox, or a fork's copied disk, keeps its port and its router file); a kept port found taken is replaced
/// by a new one (`moved_from`), and so is none kept. The engine never exits for a taken hold port, nor runs on
/// without one (every page's `forward_auth` would then fail).
pub struct HoldBound {
    pub listener: std::net::TcpListener,
    pub port: u16,
    /// The kept port that was taken, and why it could not be bound.
    pub moved_from: Option<(u16, String)>,
}

/// Where the hold listens. Only the router's container asks it, as `host.docker.internal`. In a sandbox, every
/// address. On a person's machine never every address, so nobody else on the network can hold or start the services:
/// on Linux the default bridge's own address (Docker's `host-gateway`, what the router's container reaches the host
/// by), else the loopback; on macOS and Windows the loopback, where Docker Desktop carries the router's asking.
pub(crate) fn hold_address() -> std::net::IpAddr {
    if super::base::sandbox::machine_is_named_sandbox() {
        return std::net::Ipv4Addr::UNSPECIFIED.into();
    }
    let bridge = if cfg!(target_os = "linux") {
        bridge_address()
    } else {
        None
    };
    bridge.unwrap_or(std::net::Ipv4Addr::LOCALHOST).into()
}

/// The IPv4 address of Docker's default bridge (`docker0`) on this machine, as `ip` says it.
fn bridge_address() -> Option<std::net::Ipv4Addr> {
    let mut ip = super::base::launch::std_command("ip", &[], &[]);
    ip.args(["-o", "-4", "addr", "show", "dev", "docker0"]);
    let out = printed(super::base::launch::run_within(
        ip,
        Some(Duration::from_secs(5)),
    ))?;
    bridge_address_in(&out)
}

/// The address in `ip -o -4 addr show` output: the word after `inet`, without its prefix length.
fn bridge_address_in(said: &str) -> Option<std::net::Ipv4Addr> {
    let mut words = said.split_whitespace();
    words.find(|w| *w == "inet")?;
    words.next()?.split('/').next()?.parse().ok()
}

pub fn bind_hold(state_dir: &std::path::Path, given: Option<u16>) -> Result<HoldBound> {
    let address = hold_address();
    if let Some(port) = given {
        let listener = std::net::TcpListener::bind((address, port))
            .with_context(|| format!("could not listen on {address}:{port}"))?;
        return Ok(HoldBound {
            listener,
            port,
            moved_from: None,
        });
    }
    let file = state_dir.join("hold-port");
    let kept = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| text.trim().parse::<u16>().ok())
        .filter(|port| *port > 1023);
    let mut moved_from = None;
    if let Some(port) = kept {
        match std::net::TcpListener::bind((address, port)) {
            Ok(listener) => {
                return Ok(HoldBound {
                    listener,
                    port,
                    moved_from: None,
                });
            }
            Err(error) => moved_from = Some((port, error.to_string())),
        }
    }
    let span = HOLD_PORTS.end - HOLD_PORTS.start;
    let from = (std::process::id() % u32::from(span)) as u16;
    for step in 0..span {
        let port = HOLD_PORTS.start + (from + step) % span;
        if Some(port) == kept {
            continue;
        }
        if let Ok(listener) = std::net::TcpListener::bind((address, port)) {
            super::base::file::write_private(&file, format!("{port}\n"))
                .with_context(|| format!("could not write {}", file.display()))?;
            return Ok(HoldBound {
                listener,
                port,
                moved_from,
            });
        }
    }
    anyhow::bail!(
        "could not find a free port for the hold in {}-{}",
        HOLD_PORTS.start,
        HOLD_PORTS.end - 1
    )
}

#[cfg(test)]
mod tests {
    // A person's machine: the hold never listens on every address (a later edit could open it again unseen).
    #[test]
    fn off_a_sandbox_the_hold_never_listens_on_every_address() {
        if super::super::base::sandbox::machine_is_named_sandbox() {
            return;
        }
        assert!(!super::hold_address().is_unspecified());
    }
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Fakes for the lifecycle's tests.

    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// What the fake hooks did, in order: "stop", "freeze", "thaw", "restart", "start", "remove", "guard".
    #[derive(Default)]
    pub struct Fake {
        pub did: Mutex<Vec<String>>,
        pub generation: AtomicU64,
        pub freeze: AtomicBool,
        pub fail_freeze: AtomicBool,
        pub not_durable: Mutex<Vec<String>>,
        pub missing: Mutex<Vec<String>>,
        pub stop_fails: Mutex<Option<String>>,
        pub restart_fails: AtomicBool,
        /// The next starts that fail as a slow service does (a router not ready in its bound), then they pass.
        pub restart_slow_times: AtomicU64,
        pub guard_fails: Mutex<Option<String>>,
        pub remove_fails: Mutex<Option<String>>,
        pub variables: Mutex<Option<bool>>,
        pub synced: Mutex<Vec<String>>,
        pub lock_file: Mutex<Option<PathBuf>>,
        pub snapshot_error: Mutex<Option<String>>,
        /// Starts after a seal counted as builds (`count_build`).
        pub builds: AtomicU64,
        /// Whether the build in hand was asked to stop (`abort_build`).
        pub aborted: AtomicBool,
        pub running: Mutex<Option<Vec<String>>>,
        /// `/fork-ready`'s addresses refused with this reason (no `needs`: a 500), as a plan that cannot take them.
        pub addresses_fail: Mutex<Option<String>>,
    }

    impl Fake {
        pub fn did(&self) -> Vec<String> {
            self.did.lock().unwrap().clone()
        }
        fn push(&self, what: &str) {
            self.did.lock().unwrap().push(what.into());
        }
    }

    #[async_trait]
    impl Hooks for Fake {
        async fn set_addresses(
            &self,
            _domains: Option<&std::collections::BTreeMap<String, String>>,
        ) -> Option<Result<Addresses, LifecycleError>> {
            let reason = self.addresses_fail.lock().unwrap().clone()?;
            Some(Ok(Addresses::Refused {
                reason,
                needs: None,
            }))
        }
        async fn flush(&self) -> Option<u64> {
            Some(self.generation.load(Ordering::SeqCst))
        }
        async fn stop_services(&self) -> Option<Result<StopResult, LifecycleError>> {
            self.push("stop");
            Some(Ok(match self.stop_fails.lock().unwrap().clone() {
                Some(container) => StopResult {
                    ok: false,
                    container: Some(container),
                    detail: None,
                },
                None => StopResult {
                    ok: true,
                    ..Default::default()
                },
            }))
        }
        fn can_freeze(&self) -> bool {
            self.freeze.load(Ordering::SeqCst)
        }
        async fn freeze_services(&self) -> Result<FreezeResult, LifecycleError> {
            self.push("freeze");
            let not_durable = self.not_durable.lock().unwrap().clone();
            if !not_durable.is_empty() {
                return Ok(FreezeResult {
                    ok: false,
                    durable: vec!["db: postgres: CHECKPOINT".into()],
                    not_durable,
                    ..Default::default()
                });
            }
            if self.fail_freeze.load(Ordering::SeqCst) {
                return Ok(FreezeResult {
                    ok: false,
                    container: Some("api-1".into()),
                    detail: Some("cannot pause".into()),
                    ..Default::default()
                });
            }
            Ok(FreezeResult {
                ok: true,
                frozen: vec!["api-1".into(), "db-1".into()],
                durable: vec![
                    "db: postgres: CHECKPOINT".into(),
                    "cache: redis: SAVE".into(),
                ],
                ..Default::default()
            })
        }
        async fn thaw_services(&self) -> Option<Result<ThawResult, LifecycleError>> {
            self.push("thaw");
            Some(Ok(ThawResult {
                ok: true,
                missing: self.missing.lock().unwrap().clone(),
                detail: None,
            }))
        }
        async fn restart_services(&self) -> Option<Result<Outcome, LifecycleError>> {
            self.push("restart");
            if self
                .restart_slow_times
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Some(Ok(Outcome::failed(
                    "railway-router did not come up in the services wave: did not become ready within 120s (the allowance for a service with no healthcheck). It logged nothing.",
                )));
            }
            Some(Ok(if self.restart_fails.load(Ordering::SeqCst) {
                Outcome::failed("launchpad is not running here any more: not applying the change.")
            } else {
                Outcome::ok()
            }))
        }
        async fn start_services(&self) -> Option<Result<Outcome, LifecycleError>> {
            self.push("start");
            Some(Ok(Outcome::ok()))
        }
        async fn remove_containers(&self) -> Option<Result<StepResult, LifecycleError>> {
            self.push("remove");
            Some(Ok(match self.remove_fails.lock().unwrap().clone() {
                Some(detail) => StepResult {
                    ok: false,
                    detail: Some(detail),
                },
                None => StepResult {
                    ok: true,
                    detail: None,
                },
            }))
        }
        async fn install_guard(&self) -> Option<Result<StepResult, LifecycleError>> {
            self.push("guard");
            Some(Ok(match self.guard_fails.lock().unwrap().clone() {
                Some(detail) => StepResult {
                    ok: false,
                    detail: Some(detail),
                },
                None => StepResult {
                    ok: true,
                    detail: None,
                },
            }))
        }
        fn have_variables(&self) -> Option<bool> {
            *self.variables.lock().unwrap()
        }
        async fn take_snapshot(&self) -> Value {
            match self.snapshot_error.lock().unwrap().clone() {
                Some(error) => {
                    json!({ "branch": "", "leftOut": [], "dropped": [], "branches": [], "error": error })
                }
                None => {
                    json!({ "branch": "main", "leftOut": [], "dropped": [], "branches": ["main"] })
                }
            }
        }
        fn sync(&self) {
            // What a fork's daemon would read at the seal's last write: the lock file as it is then.
            let said = self
                .lock_file
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|file| std::fs::read_to_string(file).ok())
                .unwrap_or_default();
            self.synced.lock().unwrap().push(said);
        }
        fn count_build(&self) {
            self.builds.fetch_add(1, Ordering::SeqCst);
        }
        fn abort_build(&self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
        async fn running_services(&self) -> Option<Vec<String>> {
            self.running.lock().unwrap().clone()
        }
    }

    /// A scratch workspace: a git repository on `main` with one commit, and `W/` beside it.
    pub struct Scratch {
        pub dir: PathBuf,
        pub root: PathBuf,
        pub state: PathBuf,
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub fn git(root: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub fn scratch() -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lifecycle-test-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            now_ms()
        ));
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/f0.ts"), "export const v0 = 0;\n").unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "one"]);
        let state = dir.join("state");
        Scratch { dir, root, state }
    }

    pub const BASE: &str = "aaaaaaaa-1111-2222-3333-444444444444";

    pub fn options(s: &Scratch, sandbox: Option<&str>) -> Options {
        Options {
            root: s.root.clone(),
            state_dir: s.state.clone(),
            sandbox: sandbox.map(|id| SandboxRef {
                id: id.into(),
                name: None,
            }),
            fork: None,
            quiet_dir: None,
            forks_file: s.dir.join(super::super::names::FORKS_FILE),
            sealed_wait_ms: SEALED_WAIT_MS,
        }
    }

    pub fn make(opts: Options, fake: &Arc<Fake>) -> Arc<Lifecycle> {
        let core = Lifecycle::new(opts, fake.clone() as Arc<dyn Hooks>);
        core.start();
        core
    }

    pub fn body(reply: &Reply) -> &Obj {
        reply.body.as_object().expect("an object")
    }
}
