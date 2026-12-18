//! The bring-up: `POST /plan/up`, the one deliberate addition to the daemon's contract.
//!
//! It runs the apply (guard, deployed images, builds, render, diff, the three waves, cron, `state.applied`, the
//! applied plan) and says how it ended. It writes the events file (one JSON line per event: `{ v: 1, ts, run, seq,
//! project, stage, … }`), gives each service a start budget and stretches its healthcheck to match. A service found
//! running from an older configuration than the plan's is replaced at its start, and the job says so.
//!
//! - A plan handed in is the request's (see plan.rs); a workspace's own Railway file is evaluated by railway_file.rs.
//!   `applied-up.json` is written; a handed-in plan itself is kept in `applied-plan.json`.
//! - The bring-up is a JOB: the route answers at once with the job (or waits with `wait: true`), its progress is in
//!   `S/bring-up.json` and in `S/events.ndjson`, and asking again reads it. A start can outlast a hosted call's 120 s
//!   (contract 6.3).
//! - Docker, Compose, the builders, the guard and `state.json` belong to the compose/docker/state package. They are
//!   reached through the `Stack` trait below, one method per thing the apply asks of them; nothing of theirs is done
//!   here.
//! - The dev-command trial and fall-back (stack/fallback.rs, stack/follow.rs), the renewal of a dev service's kept
//!   volumes and the early create of the services' containers are the stack's.
//!
//! What the base image must provide for the stack this calls: `docker` with the Compose v2 plugin (v5.8.1) and buildx
//! (v0.39.1); `railpack` 0.44.0 on PATH (or `--railpack`) and its frontend image
//! `ghcr.io/railwayapp/railpack-frontend:v0.44.0` (pullable or preloaded); `git` for a `clone` build source; `nft`
//! and `getent` for the guard. `node` 22.6+ only where the workspace's Railway file is evaluated (railway_file.rs).

use super::base::lock::LockAnyway;
use indexmap::IndexMap;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use serde_with::skip_serializing_none;
use tokio::sync::{Mutex, watch};

use super::base::clock::now_iso;
use super::base::json::Json;
use super::plan::snapshot::{self, StateEnv};

#[cfg(test)]
use super::plan::Action;
use super::plan::{
    BuildSpec, Change, ChangeKind, Classified, ContainerRow, LocalPlan, LocalService, Origin,
    PlanDiff, PlanOptions, ServiceDiff, behind_plan, behind_said, blocked_error, classify,
    diff_applied, diff_plans, env_against_running, parse_plan, plan_hash, predeploys_held, pretty,
    read_applied_document, redeploys, settled_keys, untrusted, write_applied_document,
    write_applied_up, write_private_atomic,
};

/// The route. The daemon's own `/up` is another route (a request sent up the held stream to an attached client), so
/// the bring-up cannot take that name.
pub const PLAN_UP_ROUTE: &str = "/plan/up";
/// The job's record: `S/bring-up.json`, 0600, atomic, rewritten at every step.
pub const JOB_FILE: &str = "bring-up.json";
/// The events file: `S/events.ndjson`.
pub const EVENTS_FILE: &str = "events.ndjson";
/// The longest a `wait: true` request is held when it names no `timeoutSec`: under a hosted call's 120 s.
pub const WAIT_DEFAULT_SEC: u64 = 110;
pub const WAIT_MOST_SEC: u64 = 3600;

// ---------------------------------------------------------------------------------------------------------------
// The seam to the compose/docker/state package. Each method is one thing the apply asks of it.
// ---------------------------------------------------------------------------------------------------------------

/// What `render` gives: the Compose services (`compose.json`'s `services`, in order) and how they are grouped
/// (long-running, one-shot, cron).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rendered {
    pub services: IndexMap<String, Value>,
    pub long_running: Vec<String>,
    pub one_shot: Vec<String>,
    pub cron: Vec<String>,
}

/// The guard's answer: `on`, `open` (no guard where one is needed: said loudly), or `none`
/// (no private network here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardOutcome {
    pub state: String,
    pub detail: String,
    pub attached: Vec<String>,
}

/// Whether a service that runs an image it does not build can have it here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageCheck {
    /// On this machine already, or pulled now.
    Ready,
    /// Another image is run instead: the deployed reference is for another CPU or cannot be pulled, and the plain tag
    /// can. The reason is said.
    Use {
        image: String,
        reason: Option<String>,
    },
    /// The deployed image cannot be pulled; the service is built from its `fallback` instead (the reason is said).
    UseFallback(String),
    /// Neither: the bring-up fails, naming the service.
    Failed(String),
}

/// The image now tagged for the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOutcome {
    pub ok: bool,
    pub image: Option<String>,
    /// Nothing the build reads changed: the image was reused.
    pub cached: bool,
    pub ms: u64,
    /// The build log's last lines (25) when it failed.
    pub lines: Vec<String>,
}

/// One wave as the apply hands it to Compose: `up -d --no-deps --quiet-pull [--remove-orphans] --scale k=n …
/// keys`, followed until every key is ready or one fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Wave {
    pub index: usize,
    pub name: &'static str,
    pub keys: Vec<String>,
    /// `--scale key=n` for each key whose service is not a cron service.
    pub scale: Vec<(String, u32)>,
    pub remove_orphans: bool,
    /// The pre-deploy wave: its containers run to their end (exit 0 is ready).
    pub one_shot: bool,
    /// The keys of this wave the generation changed: a container of one left in place by Compose counts as ready
    /// only on a health result newer than the change (stack/follow.rs).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
}

/// What a wave's follow sees of one key as it happens: told to the
/// bring-up, which writes each to the events file then, not when the whole wave ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// Its first container is seen (`unchanged`: every one of them was there before the wave).
    Starting { key: String, unchanged: bool },
    /// All of its containers are healthy, the first time.
    Healthy { key: String, ms: i64 },
    /// It is ready (`ran_to_completion`: a service never restarted that exited 0).
    Ready {
        key: String,
        ms: i64,
        ran_to_completion: bool,
    },
}

/// Who hears what a wave's follow sees ([`Seen`]).
pub type WaveSeen = Arc<dyn Fn(Seen) + Send + Sync>;

tokio::task_local! {
    /// Set by the bring-up around each wave it runs: the stack's follow tells it each key's progress.
    pub static WAVE_SEEN: WaveSeen;
}

/// Tells the bring-up whose wave is followed (nothing when no one listens).
pub fn wave_seen(seen: Seen) {
    let _ = WAVE_SEEN.try_with(|listen| listen(seen));
}

/// How a wave ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaveOutcome {
    pub ok: bool,
    /// The key that failed it.
    pub key: Option<String>,
    pub reason: Option<String>,
    /// Its last lines (12).
    pub lines: Vec<String>,
    /// When the wave failed because the service was not healthy: how. `None` for any other end.
    pub health: Option<HealthFailed>,
}

/// How a service of a wave was not healthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthFailed {
    /// Its health check failed.
    Check,
    /// Its health request was answered, and not with success, and a reference that does not resolve here is the
    /// likely cause (named in the outcome's `reason`).
    DeadReference,
}

/// The dev loop's decision of how an edit reaches each service, written on a plan before it is rendered: handed to
/// the stack by whoever makes it (the server), since the decision is the dev loop's and not the runtime's.
pub type Annotate = Arc<dyn Fn(&Path, &mut LocalPlan, super::types::PlanMode) + Send + Sync>;

/// What the bring-up and the checks say to the status documents (`publish.rs`, which Status owns): handed in from
/// above, as [`Annotate`] is, so the runtime names nothing of Status.
pub trait Publish: Send + Sync {
    /// The feed begun with `plan`: `building` when something is built, else `starting` (`publish::begin`).
    fn begin(&self, state_dir: &Path, plan: &LocalPlan, slice: Option<&super::types::Slice>);
    /// The containers found before the waves, published as `starting`.
    fn starting(
        &self,
        state_dir: &Path,
        plan: &LocalPlan,
        existing: &[ContainerRow],
        slice: Option<&super::types::Slice>,
    );
    /// How the bring-up ended (or where it is), recorded for the refresher to render (`publish::phase`).
    fn phase(
        &self,
        state_dir: &Path,
        plan: &LocalPlan,
        next: &str,
        slice: Option<&super::types::Slice>,
    );
    /// A check's rows, published with the containers it listed (`None`: the listing failed, nothing is said of
    /// them).
    fn checked(
        &self,
        state_dir: &Path,
        plan: &LocalPlan,
        containers: Option<Vec<super::docker::Container>>,
        slice: Option<&super::types::Slice>,
        results: &[Value],
    );
}

#[async_trait]
pub trait Stack: Send + Sync + 'static {
    /// The network guard, before anything is built or started. An error refuses the bring-up.
    async fn ensure_guard(&self, plan: &LocalPlan) -> Result<GuardOutcome, String>;
    /// Whether Docker has the plugins the apply runs (buildx, Compose), right after the guard. An error refuses the
    /// bring-up in plain words. Default: ready.
    async fn docker_ready(&self) -> Result<(), String> {
        Ok(())
    }
    /// Whether the image is here or can be pulled, for one service with no build.
    async fn check_image(&self, service: &LocalService) -> ImageCheck;
    /// The image reused when nothing its build reads changed, else built, for one service with a build.
    async fn build(&self, service: &LocalService, build: &BuildSpec) -> BuildOutcome;
    /// As [`Stack::build`], a Railpack build of a re-apply taking the frontend by
    /// the digest an earlier build resolved. Default: [`Stack::build`].
    async fn build_pinned(
        &self,
        service: &LocalService,
        build: &BuildSpec,
        _pin_frontend: bool,
    ) -> BuildOutcome {
        self.build(service, build).await
    }
    /// The render, and the writes that follow it in the apply: `compose.json`, `router/Caddyfile`,
    /// `router/site/index.html`.
    async fn render(&self, plan: &LocalPlan) -> Result<Rendered, String>;
    /// Writes on `plan` how an edit reaches each service (dev mode, `mode`): the dev loop's own decision, handed in
    /// from above ([`Annotate`]). Default: nothing is written.
    fn annotate(&self, _state_dir: &Path, _plan: &mut LocalPlan, _mode: super::types::PlanMode) {}
    /// Where this stack's bring-ups are said ([`Publish`]); `None`: nowhere.
    fn publisher(&self) -> Option<Arc<dyn Publish>>;
    /// The project's containers.
    async fn containers(&self, slug: &str) -> Result<Vec<ContainerRow>, String>;
    /// `docker rm -f <ids>`.
    async fn remove_containers(&self, ids: &[String]) -> Result<(), String>;
    /// One wave, to its end.
    async fn run_wave(&self, plan: &LocalPlan, wave: &Wave) -> WaveOutcome;
    /// `docker compose create <cron keys>`.
    async fn create_cron(&self, keys: &[String]) -> Result<(), String>;
    /// `docker compose config --hash <key>`: Compose's own hash of the rendered service.
    async fn config_hash(&self, key: &str) -> Option<String>;
    /// `docker inspect --format {{json .Config.Env}} <container>`.
    async fn container_env(&self, container: &str) -> Option<Vec<String>>;
    /// `state.json`'s `applied`: the Compose services of the last good apply.
    async fn applied_services(&self) -> Option<IndexMap<String, Value>>;
    /// Writes `state.json`'s `applied`.
    async fn save_applied(&self, services: &IndexMap<String, Value>) -> Result<(), String>;
    /// The router started before anything is built, once the guard
    /// stands; awaited by the stack before its first wave. Default: nothing.
    async fn serve_early(&self, _plan: &LocalPlan) {}
    /// Waits until the router serves the file this render
    /// wrote; a note when it did not within its bound. Default: at once.
    async fn router_took_up(&self, _plan: &LocalPlan) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Start budgets and the events file.
// ---------------------------------------------------------------------------------------------------------------

pub const PRE_DEPLOY_SECONDS: u64 = 900;
pub const NO_HEALTHCHECK_SECONDS: u64 = 120;
pub const GRACE_SECONDS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budget {
    pub seconds: u64,
    pub why: String,
}

/// How long one service may take from "its container exists" to "ready".
pub fn start_budget(
    service: Option<&LocalService>,
    one_shot: bool,
    over: Option<u64>,
    scale: u64,
) -> Budget {
    if let Some(seconds) = over.filter(|s| *s > 0) {
        return Budget {
            seconds,
            why: format!("--start-timeout {seconds}"),
        };
    }
    let scale = scale.max(1);
    let scaled = if scale > 1 {
        format!(", times {scale} (--start-timeout-scale)")
    } else {
        String::new()
    };
    if one_shot {
        return Budget {
            seconds: PRE_DEPLOY_SECONDS * scale,
            why: format!("the allowance for a pre-deploy command{scaled}"),
        };
    }
    if let Some(health) = service.and_then(|s| s.healthcheck.as_ref()) {
        let timeout = health.timeout_sec;
        return Budget {
            seconds: (timeout + GRACE_SECONDS) * scale,
            why: format!("its healthcheck timeout of {timeout}s plus {GRACE_SECONDS}s{scaled}"),
        };
    }
    Budget {
        seconds: NO_HEALTHCHECK_SECONDS * scale,
        why: format!("the allowance for a service with no healthcheck{scaled}"),
    }
}

/// More patience asked for reaches Docker's own healthcheck too.
pub fn stretch_healthchecks(plan: &mut LocalPlan, over: Option<u64>) {
    let Some(over) = over.filter(|s| *s > 0) else {
        return;
    };
    for service in &mut plan.services {
        if let Some(health) = service.healthcheck.as_mut()
            && health.timeout_sec < over
        {
            health.timeout_sec = over;
        }
    }
}

/// The values no event, job record or reply may carry: generated and overridden values, every value the plan
/// masks, and the bucket store's keys. Six characters or more, longest first.
pub fn secrets_of(plan: &LocalPlan) -> Vec<String> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    for service in &plan.services {
        for entry in service.env.values() {
            if matches!(entry.origin, Origin::Generated | Origin::Override)
                || entry.masked.is_some()
            {
                found.insert(entry.value.clone());
            }
        }
    }
    if let Some(storage) = &plan.storage {
        found.insert(storage.access_key.clone());
        found.insert(storage.secret_key.clone());
    }
    let mut known: Vec<String> = found
        .into_iter()
        .filter(|v| v.chars().count() >= 6)
        .collect();
    known.sort_by_key(|v| std::cmp::Reverse(v.len()));
    known
}

pub fn scrub(text: &str, secrets: &[String]) -> String {
    secrets.iter().fold(text.to_string(), |current, value| {
        current.replace(value.as_str(), "•••")
    })
}

/// The events file: one JSON line per event, appended.
struct EventLog {
    file: Option<PathBuf>,
    run: String,
    seq: u64,
    project: String,
    secrets: Vec<String>,
}

/// An event's own fields, in the order they are written.
pub type Fields = IndexMap<String, Value>;

/// [`Fields`] from `"key": value` pairs (each value as `json!` takes it), in the order given.
macro_rules! fields {
    ($($key:literal: $value:expr),* $(,)?) => {{
        let mut fields = Fields::new();
        $(fields.insert($key.to_string(), serde_json::json!($value));)*
        fields
    }};
}

/// One line of the events file: `v`, `ts`, `run`, `seq` and `project` first, in that order, then the event's own
/// fields in the order they were given. Written from this struct, so the order is the same however JSON objects are
/// kept; a field of the event that repeats one of the head's is left out.
#[derive(Serialize)]
pub struct EventLine<'a> {
    pub v: u32,
    pub ts: String,
    pub run: &'a str,
    pub seq: u64,
    pub project: &'a str,
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

impl<'a> EventLine<'a> {
    /// The line for `fields` (`stage` first among them, where the caller puts it).
    pub fn new(
        run: &'a str,
        seq: u64,
        project: &'a str,
        fields: impl IntoIterator<Item = (String, Value)>,
    ) -> Self {
        const HEAD: [&str; 5] = ["v", "ts", "run", "seq", "project"];
        Self {
            v: 1,
            ts: now_iso(),
            run,
            seq,
            project,
            fields: fields
                .into_iter()
                .filter(|(key, _)| !HEAD.contains(&key.as_str()))
                .collect(),
        }
    }

    /// The line as written: one JSON object and a newline.
    pub fn text(&self) -> String {
        format!("{}\n", serde_json::to_string(self).unwrap_or_default())
    }
}

/// The most the events file holds before it is rotated once (a line is a few hundred bytes: thousands of bring-ups).
pub const EVENTS_LOG_CAP: u64 = 4 * 1024 * 1024;

impl EventLog {
    fn emit(&mut self, stage: &str, detail: Fields) {
        let Some(file) = &self.file else { return };
        self.seq += 1;
        let fields = std::iter::once(("stage".to_string(), json!(stage))).chain(detail);
        let line = EventLine::new(&self.run, self.seq, &self.project, fields);
        let text = scrub(&line.text(), &self.secrets);
        // Readable by its owner only: a failure's lines can carry what a build printed.
        let wrote = super::base::file::append_private_capped(file, text, EVENTS_LOG_CAP);
        // A reader that went away must not take the bring-up down with it.
        if wrote.is_err() {
            self.file = None;
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The job and its record.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Done,
    Failed,
}

/// Where one service is. `notReached` is said of every service a failed bring-up did not get to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Queued,
    Image,
    Building,
    Built,
    Starting,
    Ready,
    Failed,
    NotReached,
}

#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceProgress {
    pub key: String,
    pub phase: Phase,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    /// The step it failed at: plan, guard, images, build, render, start, cron, verify, records.
    pub step: String,
    /// The service it failed on, by name, when one is the cause.
    pub service: Option<String>,
    pub reason: String,
    pub lines: Vec<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BringUpJob {
    pub id: String,
    /// The digest of the plan and options this job brings up: the same document is the same job.
    pub plan: String,
    pub state: JobState,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// The step in hand, or the last one.
    pub step: String,
    /// By service name, in the plan's order.
    pub services: IndexMap<String, ServiceProgress>,
    /// What the plan changes against the plan last applied (plan.rs `diff_plans`).
    pub changes: Option<Vec<ServiceDiff>>,
    /// The Compose diff's sum, once rendered.
    pub classified: Option<Classified>,
    /// Said along the way: the guard's state, a fallback taken, a service found behind the plan and replaced.
    pub notes: Vec<String>,
    pub failure: Option<Failure>,
    /// The bring-up stopped before its end, after it had started some services: what runs is partly of this plan.
    pub stopped_short: Option<bool>,
}

impl BringUpJob {
    fn new(id: String, plan: &LocalPlan, hash: String) -> Self {
        let services = plan
            .services
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    ServiceProgress {
                        key: s.key.clone(),
                        phase: Phase::Queued,
                        detail: None,
                    },
                )
            })
            .collect();
        Self {
            id,
            plan: hash,
            state: JobState::Running,
            started_at: now_iso(),
            ended_at: None,
            step: "queued".into(),
            services,
            changes: None,
            classified: None,
            notes: Vec::new(),
            failure: None,
            stopped_short: None,
        }
    }
}

/// `S/apply.lock`: created with this process's pid (0600), removed at the end when it
/// still names this process. The jobs of one state directory already run one at a time (`BringUps`), so it is
/// taken over rather than waited for.
pub const APPLY_LOCK_FILE: &str = "apply.lock";

struct ApplyLock(PathBuf);

impl ApplyLock {
    fn take(state_dir: &Path) -> Self {
        let file = state_dir.join(APPLY_LOCK_FILE);
        let _ = std::fs::create_dir_all(state_dir);
        let _ = write_private_atomic(
            state_dir,
            APPLY_LOCK_FILE,
            &format!("{}\n", std::process::id()),
        );
        Self(file)
    }
}

impl Drop for ApplyLock {
    fn drop(&mut self) {
        let ours = std::fs::read_to_string(&self.0)
            .ok()
            .is_some_and(|text| text.trim() == std::process::id().to_string());
        if ours {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// A failed bring-up as the engine's log says it: its reason, then its own lines (a build's: the end of its build log),
/// indented. Secrets are already scrubbed.
fn failure_said(reason: &str, lines: &[String]) -> String {
    let mut said = format!("railway stack serve: {reason}\n");
    for line in lines.iter().filter(|l| !l.trim().is_empty()) {
        said.push_str("  ");
        said.push_str(line.trim_end());
        said.push('\n');
    }
    said
}

/// The job as it runs: the record in memory, written to `S/bring-up.json` at every change, and the events file.
#[derive(Clone)]
struct Progress {
    job: Arc<StdMutex<BringUpJob>>,
    /// Whether the record is kept on disk (`S/bring-up.json`): for a plan handed in to `/plan/up` only. A start of the
    /// engine's own (after an unseal, an edit's apply) keeps no such file.
    record: bool,
    state_dir: PathBuf,
    events: Arc<StdMutex<EventLog>>,
    secrets: Arc<Vec<String>>,
    /// The plan as the feed last had it (dev mode decided on it): how the bring-up ended is said of that plan, the
    /// source it last published, not of the plan as it was handed in.
    published: Arc<StdMutex<Option<LocalPlan>>>,
}

impl Progress {
    /// The plan just published to the feed.
    fn published(&self, plan: &LocalPlan) {
        *self.published.lock_anyway() = Some(plan.clone());
    }

    fn update(&self, change: impl FnOnce(&mut BringUpJob)) {
        let snapshot = {
            let mut job = self.job.lock_anyway();
            change(&mut job);
            job.clone()
        };
        // Said, not fatal: the record on disk is a reader's copy of what is in memory.
        if self.record {
            let _ = write_private_atomic(&self.state_dir, JOB_FILE, &pretty(&snapshot));
        }
    }
    fn snapshot(&self) -> BringUpJob {
        self.job.lock_anyway().clone()
    }
    fn emit(&self, stage: &str, detail: Fields) {
        self.events.lock_anyway().emit(stage, detail);
    }
    fn phase(&self, name: &str, phase: Phase, detail: Option<String>) {
        let detail = detail.map(|d| scrub(&d, &self.secrets));
        self.update(|job| {
            if let Some((_, slot)) = job.services.iter_mut().find(|(n, _)| n.as_str() == name) {
                slot.phase = phase;
                slot.detail = detail;
            }
        });
    }
    fn step(&self, step: &str) {
        self.update(|job| job.step = step.to_string());
    }
    fn note(&self, note: String) {
        let note = scrub(&note, &self.secrets);
        self.update(|job| job.notes.push(note));
    }
    /// Ends the job failed. Every service not ready is said: failed, or not reached. Never "done".
    fn fail(
        &self,
        step: &str,
        service: Option<String>,
        reason: String,
        lines: Vec<String>,
    ) -> BringUpJob {
        let reason = scrub(&reason, &self.secrets);
        let lines: Vec<String> = lines.iter().map(|l| scrub(l, &self.secrets)).collect();
        // Said in the engine's own log (`S/daemon.log` when detached): the reason, then the failure's last lines. The
        // end of that log is the failure's own lines, not whatever the engine said before it (a restart supervisor's
        // line, say).
        if !cfg!(test) {
            eprint!("{}", failure_said(&reason, &lines));
        }
        self.emit("up-end", fields! { "ok": false, "error": reason });
        self.update(|job| {
            for (name, slot) in job.services.iter_mut() {
                if Some(name.as_str()) == service.as_deref() {
                    slot.phase = Phase::Failed;
                    slot.detail = Some(reason.clone());
                } else if slot.phase != Phase::Ready && slot.phase != Phase::Failed {
                    slot.phase = Phase::NotReached;
                }
            }
            job.state = JobState::Failed;
            job.step = step.to_string();
            job.ended_at = Some(now_iso());
            job.failure = Some(Failure {
                step: step.to_string(),
                service,
                reason,
                lines,
            });
        });
        self.snapshot()
    }
}

/// What a bring-up is asked to do: the plan, the options `applied-up.json` records, and what the caller knows of
/// the data (the data is the very data a pre-deploy step ran on).
#[derive(Debug, Clone)]
pub struct BringUpRequest {
    pub plan: LocalPlan,
    pub options: PlanOptions,
    pub same_data: Option<String>,
    /// The daemon's own apply of the plan in force (a build after an edit, the start after an unseal), not a caller's
    /// bring-up: a Railpack build may use the frontend digest an earlier build resolved.
    pub reapply: bool,
}

/// The command a pre-deploy step's key runs (plan.rs `predeploy_commands`), or None for any other key.
fn predeploy_command_of(service: &LocalService, key: &str) -> Option<String> {
    let (_, index) = super::plan::predeploy_step(key)?;
    let dev = service.dev.is_some() && service.build.is_some();
    super::plan::predeploy_commands(&service.pre_deploy, dev)
        .into_iter()
        .nth(index)
}

fn owner(key: &str) -> &str {
    super::plan::predeploy_owner(key)
}

/// The three waves of the apply: data first, then the pre-deploy steps due, then everything else. A
/// pre-deploy step is due when its service is deployed anew (new, changed, or not running) and is not held. A key
/// already settled (its definition the one applied, every replica running and healthy) is left out of the data and
/// services waves unless the change is structural. Pure.
pub fn compute_waves(
    plan: &LocalPlan,
    rendered: &Rendered,
    changed: &BTreeSet<String>,
    running: &HashSet<String>,
    held: &BTreeSet<String>,
    settled: &BTreeSet<String>,
    structural: bool,
) -> Vec<Wave> {
    let all: [Vec<String>; 3] = [
        rendered
            .long_running
            .iter()
            .filter(|k| plan.is_data(k))
            .cloned()
            .collect(),
        rendered
            .one_shot
            .iter()
            .filter(|k| {
                (changed.contains(k.as_str())
                    || changed.contains(owner(k))
                    || !running.contains(owner(k)))
                    && !held.contains(k.as_str())
            })
            .cloned()
            .collect(),
        rendered
            .long_running
            .iter()
            .filter(|k| !plan.is_data(k))
            .cloned()
            .collect(),
    ];
    let names = ["data", "pre-deploy", "services"];
    let mut waves = Vec::new();
    for (index, keys) in all.iter().enumerate() {
        let run: Vec<String> = if index == 1 || structural {
            keys.clone()
        } else {
            keys.iter()
                .filter(|k| !settled.contains(k.as_str()))
                .cloned()
                .collect()
        };
        if run.is_empty() {
            continue;
        }
        let scale = run
            .iter()
            .filter_map(|k| {
                plan.service_by_key(k)
                    .filter(|s| s.cron.is_none())
                    .map(|s| (k.clone(), s.replicas))
            })
            .collect();
        let remove_orphans = index == 2 && run.len() == keys.len();
        let changed_here = run
            .iter()
            .filter(|k| changed.contains(k.as_str()) || changed.contains(owner(k)))
            .cloned()
            .collect();
        waves.push(Wave {
            index,
            name: names[index],
            keys: run,
            scale,
            remove_orphans,
            one_shot: index == 1,
            changed: changed_here,
        });
    }
    waves
}

/// One bring-up, to its end. Never says done over missing work: done only when every wave ran to its end, the cron
/// containers exist, every long-running service has its replicas running, and the records are written.
async fn bring_up(
    stack: &dyn Stack,
    state_dir: &Path,
    request: BringUpRequest,
    progress: &Progress,
) -> BringUpJob {
    let steps = Steps {
        stack,
        state_dir,
        progress,
    };
    match steps.bring_up(request).await {
        Ok(done) | Err(done) => done,
    }
}

/// A step that failed ends the bring-up with the job as it failed (`Progress::fail`).
type Step<T> = Result<T, BringUpJob>;

/// What every step of one bring-up uses: the stack it asks, the state directory and the progress it says.
struct Steps<'a> {
    stack: &'a dyn Stack,
    state_dir: &'a Path,
    progress: &'a Progress,
}

impl Steps<'_> {
    /// The steps in order: plan, guard, images, build, render, start (the waves), cron, verify, records.
    async fn bring_up(&self, request: BringUpRequest) -> Step<BringUpJob> {
        let (stack, state_dir, progress) = (self.stack, self.state_dir, self.progress);
        let BringUpRequest {
            mut plan,
            options,
            same_data,
            reapply,
        } = request;
        let began = Instant::now();
        announce(progress, &plan);
        stretch_healthchecks(&mut plan, options.start_timeout);
        // Dev mode:
        // how an edit reaches each service is decided on the plan, so a dev server runs from the mounted source
        // (wire/dev_plan.rs).
        let applied_at_start = stack.applied_services().await;
        let applied_map: Option<serde_json::Map<String, Value>> =
            applied_at_start.as_ref().map(|services| {
                services
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            });
        let dev_mode = if super::stack::dev_plan::gave_up_a_dev_command(state_dir) {
            super::types::PlanMode::Dev
        } else {
            super::stack::dev_plan::apply_mode(same_data.as_deref(), applied_map.as_ref())
        };
        stack.annotate(state_dir, &mut plan, dev_mode);

        progress.step("plan");
        if let Some(error) = blocked_error(&plan) {
            return Err(progress.fail("plan", None, error, Vec::new()));
        }
        // The state feed: the plan is recorded from here, and mod.rs `keep_feed` starts the
        // refresher that keeps its documents fresh. No `docker ps` of its own here: the
        // commands a bring-up runs are pinned (stack/tests.rs), and the write wakes the refresher, which lists them.
        if let Some(publisher) = stack.publisher() {
            publisher.begin(state_dir, &plan, options.slice.as_ref());
        }
        progress.published(&plan);
        let applied_plan = read_applied_document(state_dir).ok().flatten();
        let planned: PlanDiff = diff_plans(applied_plan.as_ref(), &plan);
        progress.update(|job| job.changes = Some(planned.services.clone()));

        // In a machine: before anything is built or started, this machine is taken off the environment's services.
        progress.step("guard");
        match stack.ensure_guard(&plan).await {
            // The guard's own words, said as they are.
            Err(error) => return Err(progress.fail("guard", None, error, Vec::new())),
            Ok(guard) if guard.state == "open" => progress.note(format!("isolation OFF. {}. Writes from here can reach production.", guard.detail)),
            Ok(guard) if !guard.attached.is_empty() => progress.note(format!("ATTACHED to the environment's real {}; every other service of the environment is unreachable from here", guard.attached.join(", "))),
            Ok(_) => {}
        }
        // Docker's buildx and Compose plugins, before the first build or start runs them.
        progress.step("docker");
        if let Err(error) = stack.docker_ready().await {
            return Err(progress.fail("docker", None, error, Vec::new()));
        }
        // The router serves the state feed: started before the builds (stack.rs), only once nothing above refused.
        stack.serve_early(&plan).await;

        // Services that run what their environment already built: each image can be had here, or its fallback is built.
        self.check_images(&mut plan).await?;
        // Builds: once per distinct build (the same source, builder and settings is one image), all in parallel.
        self.build_images(&mut plan, reapply).await?;
        // Dev mode, decided again now that each image is built: with each image's facts, what
        // the container keeps from its image over the mounted source (its dependencies, its build output) is known; a
        // kept directory's mount point is made in the source.
        if dev_mode == super::types::PlanMode::Dev {
            stack.annotate(state_dir, &mut plan, dev_mode);
            super::stack::dev_plan::make_kept_mount_points(&plan);
        }

        progress.step("render");
        let mut rendered = match stack.render(&plan).await {
            Ok(rendered) => rendered,
            Err(error) => {
                return Err(progress.fail(
                    "render",
                    None,
                    format!("the Compose file could not be made: {error}"),
                    Vec::new(),
                ));
            }
        };
        let applied = stack.applied_services().await;
        let changes: Vec<Change> = diff_applied(applied.as_ref(), &rendered.services);
        progress.update(|job| job.classified = Some(classify(&changes)));

        let existing = self.list_and_publish(&plan, &options, &rendered).await?;
        let running: HashSet<String> = existing
            .iter()
            .filter(|r| r.state == "running")
            .map(|r| r.service.clone())
            .collect();
        let mut changed: BTreeSet<String> = changes
            .iter()
            .filter(|c| redeploys(c))
            .map(|c| c.service.clone())
            .collect();
        let behind = self.behind_plan(&plan, &changes, &existing).await;
        changed.extend(behind.iter().cloned());
        let held = self.held_predeploys(&plan, same_data.as_deref(), applied.as_ref(), &rendered);
        // A re-up leaves alone what it cannot have touched; a first bring-up (no record of an apply) hands Compose
        // everything.
        let (mut settled, structural) = if applied.is_some() {
            settled_keys(&changes, &existing, &rendered.services, |k| {
                plan.service_by_key(k).map(|s| s.replicas).unwrap_or(1)
            })
        } else {
            (BTreeSet::new(), true)
        };
        settled.retain(|k| !behind.contains(k));
        for key in &settled {
            if let Some(service) = plan.service_by_key(key) {
                progress.phase(
                    &service.name,
                    Phase::Ready,
                    Some("unchanged, left running".into()),
                );
            }
        }

        let waves = compute_waves(
            &plan, &rendered, &changed, &running, &held, &settled, structural,
        );
        self.run_waves(&mut plan, &mut rendered, &waves, &options)
            .await?;

        // Nothing is called ready before the router serves this render's file.
        if let Some(note) = stack.router_took_up(&plan).await {
            progress.note(note);
        }

        self.start_cron(&plan, &rendered, &existing, &changes, applied.is_some())
            .await?;
        self.verify_running(&plan, &rendered).await?;
        self.write_records(&plan, &rendered, &options).await?;
        let ms = began.elapsed().as_millis() as u64;
        progress.emit("up-end", fields! { "ok": true, "ms": ms });
        progress.update(|job| {
            job.state = JobState::Done;
            job.step = "done".into();
            job.ended_at = Some(now_iso());
            job.stopped_short = None;
        });
        Ok(progress.snapshot())
    }

    /// Each image the environment deployed can be had here, or its fallback is built instead (the plan changes to
    /// that build). Said per service as the `image` stage.
    async fn check_images(&self, plan: &mut LocalPlan) -> Step<()> {
        let (stack, progress) = (self.stack, self.progress);
        progress.step("images");
        let unbuilt: Vec<usize> = plan
            .services
            .iter()
            .enumerate()
            .filter(|(_, s)| s.build.is_none())
            .map(|(i, _)| i)
            .collect();
        let checks = futures_util::future::join_all(unbuilt.iter().map(|&i| {
            let service = &plan.services[i];
            async move {
                let began = Instant::now();
                let check = stack.check_image(service).await;
                (check, began.elapsed().as_millis() as u64)
            }
        }))
        .await;
        for (&i, (check, ms)) in unbuilt.iter().zip(checks) {
            let name = plan.services[i].name.clone();
            // An `image` stage is said only of a service the environment deployed (a database's or cache's image is not
            // one), with the decision (`use`: deployed, tag, build or fail), the reference deployed, the image run
            // (none for a build or a failure), the reason, and how long it took.
            let deployed = plan.services[i]
                .deployed
                .as_ref()
                .map(|d| d.reference.clone());
            let said_image = |used: &str, image: Option<&str>, reason: Option<&str>| {
                let Some(deployed) = &deployed else { return };
                let mut detail = fields! { "service": name, "use": used, "deployed": deployed };
                if let Some(image) = image {
                    detail.insert("image".into(), json!(image));
                }
                if let Some(reason) = reason {
                    detail.insert("reason".into(), json!(reason));
                }
                detail.insert("ms".into(), json!(ms));
                progress.emit("image", detail);
            };
            match check {
                ImageCheck::Ready => {
                    let image = deployed
                        .clone()
                        .unwrap_or_else(|| plan.services[i].image.clone());
                    said_image("deployed", Some(&image), None);
                    progress.phase(&name, Phase::Image, Some(plan.services[i].image.clone()));
                }
                ImageCheck::Use { image, reason } => {
                    // The deployed reference itself (run emulated, with a reason) is "deployed"; another tag is "tag".
                    let used = if deployed.as_deref() == Some(image.as_str()) {
                        "deployed"
                    } else {
                        "tag"
                    };
                    said_image(used, Some(&image), reason.as_deref());
                    progress.phase(&name, Phase::Image, Some(image.clone()));
                    if let Some(reason) = reason {
                        progress.note(format!("{name}: {reason}"));
                    }
                    plan.services[i].image = image;
                }
                ImageCheck::UseFallback(why) => {
                    said_image(
                        "build",
                        None,
                        Some(&format!(
                            "the image its deployment ran ({}) cannot be pulled here: {why}. Built from the working tree instead",
                            deployed.clone().unwrap_or_default()
                        )),
                    );
                    let service = &mut plan.services[i];
                    let Some(fallback) = service.fallback.take() else {
                        return Err(progress.fail("images", Some(name.clone()), format!("{name}'s image cannot be had here ({why}), and the plan gives nothing to build instead"), Vec::new()));
                    };
                    service.image = fallback.image;
                    service.build = Some(fallback.build);
                    service.start = fallback.start;
                    service.pre_deploy = fallback.pre_deploy;
                    service.deployed = None;
                    progress.note(format!("{name}: the environment's deployed image cannot be pulled here ({why}); built from its source instead"));
                }
                ImageCheck::Failed(why) => {
                    said_image("fail", None, Some(&why));
                    return Err(progress.fail(
                        "images",
                        Some(name.clone()),
                        format!("{name}'s image cannot be had here: {why}"),
                        Vec::new(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Builds every distinct build once, all in parallel; each service runs the image its build made.
    async fn build_images(&self, plan: &mut LocalPlan, reapply: bool) -> Step<()> {
        let (stack, progress) = (self.stack, self.progress);
        progress.step("build");
        // Each distinct build, the service it is built for, and every service (by index) that runs its image.
        let mut groups: Vec<(BuildSpec, LocalService, Vec<usize>)> = Vec::new();
        for (i, service) in plan.services.iter().enumerate() {
            let Some(build) = &service.build else {
                continue;
            };
            let same = |b: &BuildSpec| {
                BuildSpec {
                    tag: String::new(),
                    ..b.clone()
                } == BuildSpec {
                    tag: String::new(),
                    ..build.clone()
                }
            };
            match groups.iter_mut().find(|(b, _, _)| same(b)) {
                Some((_, _, members)) => members.push(i),
                None => groups.push((build.clone(), service.clone(), vec![i])),
            }
        }
        for (_, _, members) in &groups {
            for &i in members {
                let service = &plan.services[i];
                progress.emit("building", fields!{ "service": service.name, "kind": service.kind, "builder": service.build.as_ref().map(|b| b.builder) });
                progress.phase(&service.name, Phase::Building, None);
            }
        }
        // Each build's end is said as that build ends:
        // the feed shows a short build built while a longer one still runs.
        let outcomes = {
            let services = &plan.services;
            futures_util::future::join_all(groups.iter().map(|(build, lead, members)| async move {
                let built = stack.build_pinned(lead, build, reapply);
                let outcome = built.await;
                for &i in members {
                    let name = &services[i].name;
                    let stage = if outcome.ok { "built" } else { "build-failed" };
                    progress.emit(stage, fields!{ "service": name, "kind": services[i].kind, "builder": build.builder, "ms": outcome.ms, "cached": outcome.cached });
                    if outcome.ok {
                        progress.phase(
                            name,
                            Phase::Built,
                            Some(if outcome.cached {
                                "no change, not rebuilt".into()
                            } else {
                                format!("built in {} ms", outcome.ms)
                            }),
                        );
                    } else {
                        progress.phase(name, Phase::Failed, Some("its build failed".into()));
                    }
                }
                outcome
            }))
            .await
        };
        let mut failed: Option<(String, BuildOutcome)> = None;
        for ((build, _, members), outcome) in groups.iter().zip(outcomes) {
            for &i in members {
                if outcome.ok {
                    plan.services[i].image =
                        outcome.image.clone().unwrap_or_else(|| build.tag.clone());
                } else if failed.is_none() {
                    failed = Some((plan.services[i].name.clone(), outcome.clone()));
                }
            }
        }
        if let Some((name, outcome)) = failed {
            return Err(progress.fail(
                "build",
                Some(name.clone()),
                format!("Build failed: {name}. Nothing was started or replaced."),
                outcome.lines,
            ));
        }
        Ok(())
    }

    /// The project's containers before the waves (a carried one that exited non-zero removed first), published as
    /// `starting`.
    async fn list_and_publish(
        &self,
        plan: &LocalPlan,
        options: &PlanOptions,
        rendered: &Rendered,
    ) -> Step<Vec<ContainerRow>> {
        let (stack, state_dir, progress) = (self.stack, self.state_dir, self.progress);
        progress.step("start");
        let found = match stack.containers(&plan.slug).await {
            Ok(rows) => rows,
            Err(error) => {
                return Err(progress.fail(
                    "start",
                    None,
                    format!("the project's containers could not be listed: {error}"),
                    Vec::new(),
                ));
            }
        };
        // A carried container that exited non-zero is never started again as it is: removed, and made by its wave.
        let distrusted: Vec<String> = untrusted(&found, &rendered.one_shot)
            .iter()
            .map(|r| r.id.clone())
            .collect();
        let existing = if distrusted.is_empty() {
            found
        } else {
            let _ = stack.remove_containers(&distrusted).await;
            match stack.containers(&plan.slug).await {
                Ok(rows) => rows,
                Err(error) => {
                    return Err(progress.fail(
                        "start",
                        None,
                        format!("the project's containers could not be listed: {error}"),
                        Vec::new(),
                    ));
                }
            }
        };
        if let Some(publisher) = stack.publisher() {
            publisher.starting(state_dir, plan, &existing, options.slice.as_ref());
        }
        progress.published(plan);
        Ok(existing)
    }

    /// The running services the plan leaves alone that run from an older configuration (a bring-up that stopped
    /// short, a hand that changed it): each is replaced, and said. Compose's hash decides; the variables otherwise.
    async fn behind_plan(
        &self,
        plan: &LocalPlan,
        changes: &[Change],
        existing: &[ContainerRow],
    ) -> BTreeSet<String> {
        let (stack, progress) = (self.stack, self.progress);
        let mut behind: BTreeSet<String> = BTreeSet::new();
        // Each running service's wanted hash, asked of Compose all at once: one `compose config --hash` is a few
        // hundred milliseconds on a machine, and asked one service after another they held every edit's build for a
        // second before its pre-deploy began (1.1 s between api's build and its
        // deploy).
        let asked: Vec<String> = changes
            .iter()
            .filter(|c| c.kind == ChangeKind::Same)
            .filter_map(|c| plan.service_by_key(&c.service))
            .filter(|s| {
                existing
                    .iter()
                    .any(|r| r.service == s.key && r.state == "running")
            })
            .map(|s| s.key.clone())
            .collect();
        let mut wanted_hashes: HashMap<String, Option<String>> = asked
            .iter()
            .cloned()
            .zip(
                futures_util::future::join_all(asked.iter().map(|key| stack.config_hash(key)))
                    .await,
            )
            .collect();
        for change in changes.iter().filter(|c| c.kind == ChangeKind::Same) {
            let Some(service) = plan.service_by_key(&change.service) else {
                continue;
            };
            let rows: Vec<&ContainerRow> = existing
                .iter()
                .filter(|r| r.service == service.key && r.state == "running")
                .collect();
            if rows.is_empty() {
                continue;
            }
            let wanted = wanted_hashes.remove(&service.key).flatten();
            let hashes: Vec<Option<String>> = rows.iter().map(|r| r.config_hash.clone()).collect();
            let by_hash = wanted.is_some()
                && hashes
                    .iter()
                    .all(|h| h.as_deref().is_some_and(|h| !h.is_empty()));
            let differs = if by_hash {
                IndexMap::new()
            } else {
                let env: IndexMap<String, String> = service
                    .env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.value.clone()))
                    .collect();
                match stack.container_env(&rows[0].name).await {
                    Some(held) => env_against_running(&env, &held),
                    None => IndexMap::new(),
                }
            };
            if behind_plan(&hashes, wanted.as_deref(), &differs) {
                behind.insert(service.key.clone());
                progress.note(format!(
                    "{} {}: replaced",
                    service.name,
                    behind_said(&differs)
                ));
            }
        }
        behind
    }

    /// The pre-deploy steps already run on this very data from the same image: not run again, and said skipped.
    fn held_predeploys(
        &self,
        plan: &LocalPlan,
        same_data: Option<&str>,
        applied: Option<&IndexMap<String, Value>>,
        rendered: &Rendered,
    ) -> BTreeSet<String> {
        let progress = self.progress;
        let held: BTreeSet<String> =
            predeploys_held(same_data, applied, &rendered.services, &rendered.one_shot)
                .into_iter()
                .collect();
        for key in &held {
            let name = plan
                .service_by_key(owner(key))
                .map(|s| s.name.clone())
                .unwrap_or_else(|| owner(key).to_string());
            progress.emit("pre-deploy-end", fields!{ "service": name, "key": key, "exitCode": 0, "skipped": true, "reason": format!("already run on this data, from the same image ({})", same_data.unwrap_or_default()) });
        }
        held
    }

    /// The waves in order, each followed to its end; a dev command that did not come up falls back to the start
    /// command and its wave runs again. A wave that fails ends the bring-up, the plan recorded as stopped short.
    async fn run_waves(
        &self,
        plan: &mut LocalPlan,
        rendered: &mut Rendered,
        waves: &[Wave],
        options: &PlanOptions,
    ) -> Step<()> {
        let (stack, state_dir, progress) = (self.stack, self.state_dir, self.progress);
        for wave in waves {
            for key in &wave.keys {
                if let Some(service) = plan.service_by_key(owner(key)) {
                    let detail = if wave.one_shot {
                        format!(
                            "pre-deploy: {}",
                            predeploy_command_of(service, key)
                                .unwrap_or_else(|| service.pre_deploy.join(" && "))
                        )
                    } else {
                        "starting".into()
                    };
                    progress.phase(&service.name, Phase::Starting, Some(detail));
                    // `starting` is said per key when its container is seen (below); a pre-deploy's start is said
                    // when its wave begins.
                    if wave.one_shot {
                        progress.emit(
                            "pre-deploy-start",
                            fields! { "service": service.name, "key": key },
                        );
                    }
                }
            }
            let (listen, told) = wave_listener(progress, plan, wave);
            let mut outcome = WAVE_SEEN
                .scope(listen.clone(), stack.run_wave(plan, wave))
                .await;
            // A dev command that did not come up is given up for the start command, and the wave run again (devmode).
            if !wave.one_shot && wave.index == 2 {
                let fell = WAVE_SEEN
                    .scope(
                        listen.clone(),
                        super::stack::fallback::fall_back(
                            stack,
                            state_dir,
                            plan,
                            wave,
                            outcome,
                            &now_iso(),
                        ),
                    )
                    .await;
                for said in fell.said {
                    progress.note(said);
                }
                if let Some(again) = fell.rendered {
                    *rendered = again;
                }
                outcome = fell.outcome;
            }
            if !outcome.ok {
                return Err(wave_failed(
                    progress, state_dir, plan, wave, options, outcome,
                ));
            }
            wave_said_done(progress, plan, wave, &listen, &told);
        }
        Ok(())
    }

    /// Cron services are created, not started: the scheduler starts them. Left as they are when nothing of them
    /// changed since the last apply.
    async fn start_cron(
        &self,
        plan: &LocalPlan,
        rendered: &Rendered,
        existing: &[ContainerRow],
        changes: &[Change],
        reapplied: bool,
    ) -> Step<()> {
        let (stack, progress) = (self.stack, self.progress);
        progress.step("cron");
        let cron_untouched = rendered.cron.iter().all(|k| {
            existing.iter().any(|r| &r.service == k)
                && changes
                    .iter()
                    .any(|c| &c.service == k && c.kind == ChangeKind::Same)
        });
        if !rendered.cron.is_empty()
            && !(reapplied && cron_untouched)
            && let Err(error) = stack.create_cron(&rendered.cron).await
        {
            return Err(progress.fail(
                "cron",
                None,
                format!("could not create cron containers: {error}"),
                Vec::new(),
            ));
        }
        for key in &rendered.cron {
            if let Some(service) = plan.service_by_key(key) {
                progress.phase(
                    &service.name,
                    Phase::Ready,
                    Some(format!(
                        "scheduled {} UTC",
                        service.cron.clone().unwrap_or_default()
                    )),
                );
            }
        }
        Ok(())
    }

    /// Looked at, not assumed: every long-running service has its replicas running (or ran to completion where
    /// that is done).
    async fn verify_running(&self, plan: &LocalPlan, rendered: &Rendered) -> Step<()> {
        let (stack, progress) = (self.stack, self.progress);
        progress.step("verify");
        let now = match stack.containers(&plan.slug).await {
            Ok(rows) => rows,
            Err(error) => {
                return Err(progress.fail(
                    "verify",
                    None,
                    format!(
                        "the project's containers could not be listed after the start: {error}"
                    ),
                    Vec::new(),
                ));
            }
        };
        for key in rendered
            .long_running
            .iter()
            .filter(|k| !rendered.cron.contains(k))
        {
            let service = plan.service_by_key(key);
            let wanted = service.map(|s| s.replicas).unwrap_or(1) as usize;
            let up = now
                .iter()
                .filter(|r| &r.service == key && r.state == "running")
                .count();
            // One that exited 0 under any policy but always has run to completion, as the wave saw it: done, not down.
            let mine: Vec<_> = now.iter().filter(|r| &r.service == key).collect();
            let finished = service.is_some_and(|s| s.exit_0_is_done())
                && mine.len() >= wanted
                && mine.iter().all(|r| r.state == "exited" && r.exit_code == 0);
            if up < wanted && !finished {
                let what = service
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| key.clone());
                return Err(progress.fail(
                    "verify",
                    service.map(|s| s.name.clone()),
                    format!("{what} has {up} of {wanted} containers running after the start"),
                    Vec::new(),
                ));
            }
        }
        Ok(())
    }

    /// `state.json`'s `applied`, `S/applied-up.json`, and (for a plan handed in) `S/applied-plan.json`.
    async fn write_records(
        &self,
        plan: &LocalPlan,
        rendered: &Rendered,
        options: &PlanOptions,
    ) -> Step<()> {
        let (stack, state_dir, progress) = (self.stack, self.state_dir, self.progress);
        progress.step("records");
        if let Err(error) = stack.save_applied(&rendered.services).await {
            return Err(progress.fail(
                "records",
                None,
                format!("the services are up, but state.json could not be written: {error}"),
                Vec::new(),
            ));
        }
        // `S/applied-plan.json` (the record of a plan handed in) only for a plan handed in: an own start's plan is the
        // file's or the one already recorded (railway_file::source).
        if let Err(error) = write_applied_up(state_dir, options, None).and_then(|_| {
            if progress.record {
                write_applied_document(state_dir, plan)
            } else {
                Ok(())
            }
        }) {
            return Err(progress.fail(
                "records",
                None,
                format!("the services are up, but the applied plan could not be written: {error}"),
                Vec::new(),
            ));
        }
        Ok(())
    }
}

/// Says the bring-up began and each service queued, with where its image comes from.
fn announce(progress: &Progress, plan: &LocalPlan) {
    progress.emit("up-start", fields!{ "services": plan.services.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), "off": plan.off });
    for service in &plan.services {
        let source = match &service.build {
            Some(_) => fields! { "source": "build" },
            None => {
                fields! { "source": "image", "image": service.deployed.as_ref().map(|d| d.reference.clone()).unwrap_or_else(|| service.image.clone()) }
            }
        };
        let mut detail = fields! { "service": service.name, "kind": service.kind };
        detail.extend(source);
        progress.emit("queued", detail);
    }
}

/// Whether a key was said `starting` and said `ready` by the follow.
type Told = Arc<StdMutex<BTreeMap<String, (bool, bool)>>>;

/// The listener of one wave: says each key's `starting`, `healthy` and `ready` as the follow sees them, once each.
fn wave_listener(progress: &Progress, plan: &LocalPlan, wave: &Wave) -> (WaveSeen, Told) {
    let told: Told = Arc::default();
    let listen: WaveSeen = {
        let (progress, told, one_shot) = (progress.clone(), told.clone(), wave.one_shot);
        // The bucket store is named for its buckets, the router "router".
        let names: BTreeMap<String, (String, Value)> = wave
            .keys
            .iter()
            .filter_map(|k| {
                if k == super::plan::STORAGE_KEY {
                    let buckets: Vec<&str> = plan.buckets.iter().map(|b| b.name.as_str()).collect();
                    let name = if buckets.is_empty() {
                        "storage".to_string()
                    } else {
                        buckets.join(", ")
                    };
                    return Some((k.clone(), (name, json!("storage"))));
                }
                if k == super::plan::ROUTER_KEY {
                    return Some((k.clone(), ("router".to_string(), json!("router"))));
                }
                plan.service_by_key(owner(k)).map(|s| {
                    (
                        k.clone(),
                        (
                            s.name.clone(),
                            serde_json::to_value(s.kind).unwrap_or(Value::Null),
                        ),
                    )
                })
            })
            .collect();
        Arc::new(move |seen: Seen| {
            if one_shot {
                return;
            }
            let key = match &seen {
                Seen::Starting { key, .. }
                | Seen::Healthy { key, .. }
                | Seen::Ready { key, .. } => key.clone(),
            };
            let Some((name, kind)) = names.get(&key) else {
                return;
            };
            // The service's name, its key only where it is not the name, its kind.
            let identity = || {
                let mut detail = fields! { "service": name };
                if *name != key {
                    detail.insert("key".into(), json!(key));
                }
                if !kind.is_null() {
                    detail.insert("kind".into(), kind.clone());
                }
                detail
            };
            let mut told = told.lock_anyway();
            let said = told.entry(key.clone()).or_default();
            match seen {
                Seen::Starting { unchanged, .. } if !said.0 => {
                    said.0 = true;
                    let mut detail = identity();
                    if unchanged {
                        detail.insert("unchanged".into(), json!(true));
                    }
                    progress.emit("starting", detail);
                }
                Seen::Healthy { ms, .. } => {
                    let mut detail = identity();
                    detail.insert("ms".into(), json!(ms));
                    progress.emit("healthy", detail);
                }
                Seen::Ready {
                    ms,
                    ran_to_completion,
                    ..
                } if !said.1 => {
                    if !said.0 {
                        said.0 = true;
                        progress.emit("starting", identity());
                    }
                    said.1 = true;
                    let mut detail = identity();
                    detail.insert("ms".into(), json!(ms));
                    if ran_to_completion {
                        detail.insert("ranToCompletion".into(), json!(true));
                    }
                    progress.emit("ready", detail);
                    progress.phase(name, Phase::Ready, None);
                }
                _ => {}
            }
        })
    };
    (listen, told)
}

/// A wave that failed: what is said (the key, its pre-deploy command, the plan's warnings for it), the plan
/// recorded as stopped short, and the failed job.
fn wave_failed(
    progress: &Progress,
    state_dir: &Path,
    plan: &LocalPlan,
    wave: &Wave,
    options: &PlanOptions,
    outcome: WaveOutcome,
) -> BringUpJob {
    let key = outcome
        .key
        .clone()
        .or_else(|| wave.keys.first().cloned())
        .unwrap_or_default();
    let name = plan.service_by_key(owner(&key)).map(|s| s.name.clone());
    let what = name.clone().unwrap_or_else(|| key.clone());
    // A pre-deploy step is named by the command it ran (production fails the deploy at that command).
    let step = plan
        .service_by_key(owner(&key))
        .filter(|service| !(service.dev.is_some() && service.build.is_some()))
        .and_then(|service| predeploy_command_of(service, &key))
        .map(|command| format!(" (its pre-deploy command `{command}`)"))
        .unwrap_or_default();
    let reason = format!(
        "{what} did not come up in the {} wave{step}: {}",
        wave.name,
        outcome
            .reason
            .clone()
            .unwrap_or_else(|| "no reason was given".into())
    );
    // What the plan warned of is said with the failure: a reference that does not resolve is the likely cause.
    for note in plan
        .warnings
        .iter()
        .filter(|n| Some(&n.subject) == name.as_ref())
    {
        progress.note(format!("{}: {}", note.subject, note.message));
    }
    // The containers that run now are of THIS plan: the daemon goes by it from here, as after a start that
    // worked, and says it stopped short.
    let _ = write_applied_up(state_dir, options, None);
    if progress.record {
        let _ = write_applied_document(state_dir, plan);
    }
    progress.update(|job| job.stopped_short = Some(true));
    progress.fail("start", name, reason, outcome.lines)
}

/// A wave that ran to its end: each pre-deploy said ended, each service said ready (where the follow did not).
fn wave_said_done(
    progress: &Progress,
    plan: &LocalPlan,
    wave: &Wave,
    listen: &WaveSeen,
    told: &Told,
) {
    for key in &wave.keys {
        if !wave.one_shot && (key == super::plan::STORAGE_KEY || key == super::plan::ROUTER_KEY) {
            let said = told.lock_anyway().get(key).copied().unwrap_or_default();
            if !said.1 {
                listen(Seen::Ready {
                    key: key.clone(),
                    ms: 0,
                    ran_to_completion: false,
                });
            }
            continue;
        }
        if let Some(service) = plan.service_by_key(owner(key)) {
            if wave.one_shot {
                progress.emit(
                    "pre-deploy-end",
                    fields! { "service": service.name, "key": key, "exitCode": 0 },
                );
                progress.phase(
                    &service.name,
                    Phase::Starting,
                    Some("pre-deploy ran".into()),
                );
            } else {
                let said = told.lock_anyway().get(key).copied().unwrap_or_default();
                if !said.1 {
                    listen(Seen::Ready {
                        key: key.clone(),
                        ms: 0,
                        ran_to_completion: false,
                    });
                }
                progress.phase(&service.name, Phase::Ready, None);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The jobs of one daemon: one at a time. The same plan asked again while it runs joins it; another plan is refused
// until it ends. Asked again after it ended, the same plan runs again (idempotent: what is settled is left alone).
// ---------------------------------------------------------------------------------------------------------------

struct Current {
    hash: String,
    progress: Progress,
    done: watch::Receiver<bool>,
}

pub struct BringUps {
    state_dir: PathBuf,
    stack: Arc<dyn Stack>,
    current: Mutex<Option<Current>>,
}

pub enum Started {
    /// A new job, or the one in hand for the same plan (`joined`).
    Job {
        job: BringUpJob,
        done: watch::Receiver<bool>,
        joined: bool,
    },
    /// Another plan's job is in hand.
    Busy(BringUpJob),
}

impl BringUps {
    pub fn new(state_dir: impl Into<PathBuf>, stack: Arc<dyn Stack>) -> Self {
        Self {
            state_dir: state_dir.into(),
            stack,
            current: Mutex::new(None),
        }
    }

    /// A start of the engine's own: no record on disk ([`Progress::record`]).
    pub async fn start(&self, request: BringUpRequest) -> Started {
        self.start_with(request, false).await
    }

    /// A plan handed in to `/plan/up`: the job's record is kept in `S/bring-up.json` for a caller (and a later engine)
    /// to read.
    pub async fn start_recorded(&self, request: BringUpRequest) -> Started {
        self.start_with(request, true).await
    }

    async fn start_with(&self, request: BringUpRequest, record: bool) -> Started {
        let hash = plan_hash(&request.plan, &request.options);
        let mut current = self.current.lock().await;
        if let Some(running) = current.as_ref().filter(|c| !*c.done.borrow()) {
            let job = running.progress.snapshot();
            return if running.hash == hash {
                Started::Job {
                    job,
                    done: running.done.clone(),
                    joined: true,
                }
            } else {
                Started::Busy(job)
            };
        }
        let id = format!(
            "up-{}-{}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ"),
            &hash[..8]
        );
        let secrets = secrets_of(&request.plan);
        let events = EventLog {
            file: Some(self.state_dir.join(EVENTS_FILE)),
            run: id.clone(),
            seq: 0,
            project: request.plan.slug.clone(),
            secrets: secrets.clone(),
        };
        let progress = Progress {
            job: Arc::new(StdMutex::new(BringUpJob::new(
                id,
                &request.plan,
                hash.clone(),
            ))),
            record,
            state_dir: self.state_dir.clone(),
            events: Arc::new(StdMutex::new(events)),
            secrets: Arc::new(secrets),
            published: Arc::new(StdMutex::new(None)),
        };
        let _ = std::fs::create_dir_all(&self.state_dir);
        progress.update(|_| {});
        let (tx, rx) = watch::channel(false);
        let (stack, dir, running) = (self.stack.clone(), self.state_dir.clone(), progress.clone());
        tokio::spawn(async move {
            let (plan, slice) = (request.plan.clone(), request.options.slice.clone());
            // The apply lock is held while the job applies: one apply of a project at a time. Taken here for the job's
            // life and given back at its end.
            let lock = ApplyLock::take(&dir);
            let job = bring_up(stack.as_ref(), &dir, request, &running).await;
            drop(lock);
            // How it ended, in the feed, for a stack whose feed this job began. The containers are the refresher's to
            // list (the write wakes it), as at the start.
            let next = if job.state == JobState::Done {
                "up"
            } else {
                "failed"
            };
            // The plan the feed last had (its modes decided), else the one handed in.
            let published = running.published.lock_anyway().take();
            let published = published.unwrap_or(plan);
            // The phase is recorded and nothing is rendered here: the refresher, which the write wakes, renders it with
            // the containers it lists (found live: a render here with none read "stopped", "Nothing running", for one
            // document between "starting" and "ready"). The commands a bring-up runs stay as pinned (no listing here).
            if let Some(publisher) = stack.publisher() {
                publisher.phase(&dir, &published, next, slice.as_ref());
            }
            let _ = tx.send(true);
        });
        let job = progress.snapshot();
        *current = Some(Current {
            hash,
            progress,
            done: rx.clone(),
        });
        Started::Job {
            job,
            done: rx,
            joined: false,
        }
    }

    /// The plan of the bring-up in hand, as the feed was begun with it (`publish::begin`), while it runs: the daemon
    /// has its plan from the start of an up, so its dev plan, and `/state.modes`, exist while the first up still
    /// builds. `None` when no job runs, or its lock is held this instant.
    pub fn in_flight_plan(&self) -> Option<LocalPlan> {
        let current = self.current.try_lock().ok()?;
        let running = current.as_ref().filter(|c| !*c.done.borrow())?;
        running.progress.published.lock_anyway().clone()
    }

    /// The end signal of the job in hand (or the last one this process ran).
    pub async fn current_done(&self) -> Option<watch::Receiver<bool>> {
        self.current.lock().await.as_ref().map(|c| c.done.clone())
    }

    /// The job in hand, or the last one: from memory, else from `S/bring-up.json` (a daemon restarted mid-job finds
    /// it there, still `running`: it says so as `interrupted`, never as done).
    pub async fn last(&self) -> Option<BringUpJob> {
        if let Some(current) = self.current.lock().await.as_ref() {
            return Some(current.progress.snapshot());
        }
        let mut job: BringUpJob = super::base::file::read_json(&self.state_dir.join(JOB_FILE))?;
        if job.state == JobState::Running {
            job.state = JobState::Failed;
            job.failure = Some(Failure { step: job.step.clone(), service: None, reason: "interrupted: the daemon that ran this bring-up went before it ended; what it reached is not known".into(), lines: Vec::new() });
        }
        Some(job)
    }

    /// The services the job brought up ready whose containers are not running well now, by name: why, from Docker's
    /// own listing of the applied project. Empty while the job runs, or when the containers cannot be listed.
    async fn gone_bad(&self, job: &BringUpJob) -> BTreeMap<String, String> {
        if job.state == JobState::Running {
            return BTreeMap::new();
        }
        let applied: Option<Value> =
            super::base::file::read_json(&self.state_dir.join("compose.json"));
        let Some(applied) = applied else {
            return BTreeMap::new();
        };
        let Some(slug) = applied["name"].as_str().filter(|s| !s.is_empty()) else {
            return BTreeMap::new();
        };
        // A cron service runs only at its runs: no container of it is expected to be up.
        let cron: HashSet<String> = applied["services"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, service)| !service["labels"]["dev.railway.local.cron"].is_null())
            .map(|(key, _)| key.clone())
            .collect();
        match self.stack.containers(slug).await {
            Ok(rows) => gone_bad(job, &rows, &cron),
            Err(_) => BTreeMap::new(),
        }
    }
}

/// Of the services a bring-up said ready, each whose containers are not running well now, by name: "restarting",
/// "exited N", "unhealthy" (its healthcheck fails) or "stopped" (no container of it is there). A service one of whose
/// containers runs and does not fail its healthcheck is well; a cron service (`cron`, by key) is never said. Pure.
pub fn gone_bad(
    job: &BringUpJob,
    rows: &[ContainerRow],
    cron: &HashSet<String>,
) -> BTreeMap<String, String> {
    let mut gone = BTreeMap::new();
    for (name, progress) in &job.services {
        if progress.phase != Phase::Ready || cron.contains(&progress.key) {
            continue;
        }
        let mine: Vec<&ContainerRow> = rows.iter().filter(|r| r.service == progress.key).collect();
        if mine
            .iter()
            .any(|r| r.state == "running" && r.health != "unhealthy")
        {
            continue;
        }
        let why = if mine.iter().any(|r| r.state == "restarting") {
            "restarting".to_string()
        } else if mine.iter().any(|r| r.state == "running") {
            "unhealthy".to_string()
        } else if let Some(row) = mine.iter().find(|r| r.state == "exited") {
            format!("exited {}", row.exit_code)
        } else {
            "stopped".to_string()
        };
        gone.insert(name.clone(), why);
    }
    gone
}

// ---------------------------------------------------------------------------------------------------------------
// The route. The daemon's context has no slot for the bring-up (types are frozen): the compose/docker/state package
// installs its `Stack` once at startup with `install_stack`, and the jobs of each state directory are kept here.
// ---------------------------------------------------------------------------------------------------------------

static STACK: std::sync::OnceLock<Arc<dyn Stack>> = std::sync::OnceLock::new();
static JOBS: std::sync::LazyLock<StdMutex<BTreeMap<PathBuf, Arc<BringUps>>>> =
    std::sync::LazyLock::new(|| StdMutex::new(BTreeMap::new()));

/// The bring-ups of the state directory `state_dir` let go (its stack stopped).
pub fn forget_jobs(state_dir: &Path) {
    JOBS.lock_anyway().remove(state_dir);
}

/// Installs the stack `/plan/up` drives (once; a second call is refused and says so).
pub fn install_stack(stack: Arc<dyn Stack>) -> bool {
    STACK.set(stack).is_ok()
}

/// The stack installed at startup, for the background production build (wire/production.rs).
pub fn installed_stack() -> Option<Arc<dyn Stack>> {
    STACK.get().cloned()
}

/// The plan of a bring-up running for this state directory ([`BringUps::in_flight_plan`]), when there is one. Never
/// makes a job list.
pub fn in_flight_plan(state_dir: &Path) -> Option<LocalPlan> {
    let ups = JOBS.lock_anyway().get(state_dir).cloned()?;
    ups.in_flight_plan()
}

/// The jobs of one state directory, over the installed stack.
pub fn bring_ups_for(state_dir: &Path) -> Option<Arc<BringUps>> {
    let stack = STACK.get()?.clone();
    let mut jobs = JOBS.lock_anyway();
    Some(
        jobs.entry(state_dir.to_path_buf())
            .or_insert_with(|| Arc::new(BringUps::new(state_dir, stack)))
            .clone(),
    )
}

fn errors_listed(errors: &super::plan::PlanErrors, prefix: &str) -> Vec<Value> {
    errors.0.iter().map(|e| json!({ "field": if e.field.is_empty() { prefix.trim_end_matches('.').to_string() } else { format!("{prefix}{}", e.field) }, "message": e.message })).collect()
}

/// A start again (`/services-up`, an unseal, a clone's start, a retry) of a plan that came from an environment's
/// snapshot: planned afresh from that snapshot (`S/start.environment.json`) and the last `up`'s options, as every apply
/// loads: `.railway/local.env`, `state.json`'s secrets and ports are read again, so a stand-in written between a stop
/// and a start reaches the services. `None`: the plan in force did not come from a snapshot (the Railway file's:
/// `wire::file_plan` plans it afresh; one handed in as a plan: it stays).
pub async fn plan_again_from_snapshot(
    bring_ups: &BringUps,
    root: &Path,
) -> Option<Result<(LocalPlan, PlanOptions), String>> {
    let applied = super::plan::read_applied_up(&bring_ups.state_dir)?.options;
    if applied.from_environment.is_none() || applied.truth == Some(super::types::Truth::File) {
        return None;
    }
    let text =
        std::fs::read_to_string(bring_ups.state_dir.join(snapshot::START_SNAPSHOT_FILE)).ok()?;
    // Read twice: as a value, and in the order the file was written (the order the caller wrote the snapshot in),
    // which the plan follows.
    let (Ok(snapshot), Ok(snapshot_in_order)) =
        (serde_json::from_str::<Value>(&text), Json::parse(&text))
    else {
        return Some(Err(format!(
            "{} does not parse: the plan cannot be made again",
            snapshot::START_SNAPSHOT_FILE
        )));
    };
    // The document's options are the `up`'s; where the snapshot is kept is the daemon's own, said again by the derive.
    let options = PlanOptions {
        from_environment: None,
        file: None,
        ..applied
    };
    // The start document's own `version`; its `source` (the repository and commit) is
    // not read by the derive.
    let document = json!({ "version": 1, "snapshot": snapshot, "options": options });
    let mut in_order = Json::from(&document);
    if let Some(fields) = in_order.as_object_mut() {
        fields.insert("snapshot".into(), snapshot_in_order);
    }
    Some(
        from_document(bring_ups, &document, Some(&in_order), "", root)
            .await
            .map_err(|(_, reply)| {
                reply["error"]
                    .as_str()
                    .unwrap_or("the plan could not be made again")
                    .to_string()
            }),
    )
}

/// The plan of a start document: checked, derived, and its records written (`start.environment.json`,
/// `environment.json`, `state.json`'s secrets and ports). `written`: the same document in the order it was written,
/// when it was read from text; the plan follows that order, and the snapshot is kept in it. Err: the reply.
async fn from_document(
    bring_ups: &BringUps,
    document: &Value,
    written: Option<&Json>,
    prefix: &str,
    root: &Path,
) -> Result<(LocalPlan, PlanOptions), (u16, Value)> {
    let read_back;
    let written = match written {
        Some(written) => written,
        None => {
            read_back = Json::from(document);
            &read_back
        }
    };
    // The snapshot as it is kept: in the order it was written, so a plan made again from it is this plan.
    let kept_snapshot = format!(
        "{}\n",
        serde_json::to_string(&written["snapshot"]).unwrap_or_default()
    );
    let refuse = |errors: super::plan::PlanErrors| {
        (
            400,
            json!({ "ok": false, "error": format!("the start document is refused: {errors}"), "errors": errors_listed(&errors, prefix) }),
        )
    };
    snapshot::check_input(document).map_err(refuse)?;
    let name = document["snapshot"]["project"]["name"]
        .as_str()
        .unwrap_or_default();
    let slug = super::plan::project_slug(name, None);
    // A port a running container of this stack holds stays its own. The stack is the one last applied as well as the
    // snapshot's name: a plan from the Railway file keeps the Compose project that runs, which can be named otherwise
    // (the file's project), and with its containers unseen every port they hold read as taken and moved at each up (found:
    // the router went from 8080 to 8880 and the address in a person's browser stopped answering).
    let last_applied =
        super::base::file::read_json::<Value>(&bring_ups.state_dir.join("compose.json"))
            .and_then(|applied| applied["name"].as_str().map(str::to_string))
            .filter(|name| !name.is_empty() && *name != slug);
    let mut running: HashSet<String> = HashSet::new();
    for stack in std::iter::once(&slug).chain(last_applied.as_ref()) {
        match bring_ups.stack.containers(stack).await {
            Ok(rows) => running.extend(
                rows.into_iter()
                    .filter(|r| r.state == "running")
                    .map(|r| r.service),
            ),
            Err(error) => {
                return Err((
                    500,
                    json!({ "ok": false, "error": format!("the stack's containers could not be listed to choose its ports: {error}") }),
                ));
            }
        }
    }
    let state_dir = bring_ups.state_dir.clone();
    let start_snapshot = state_dir.join(snapshot::START_SNAPSHOT_FILE);
    // `--truth file` beside the snapshot: the workspace's Railway file decides what runs (railway_file.rs).
    if document["options"]["truth"] == "file" {
        let facts = snapshot::read_snapshot(&document["snapshot"]).map_err(|e| {
            refuse(super::plan::PlanErrors(vec![super::plan::PlanError {
                field: "snapshot".into(),
                message: e,
            }]))
        })?;
        let given = snapshot::document_options(document);
        let (project_dir, dir, from) = (
            root.to_path_buf(),
            state_dir.clone(),
            start_snapshot.to_string_lossy().into_owned(),
        );
        let (held, held_written) = (facts.clone(), written["snapshot"].clone());
        let planned = tokio::task::spawn_blocking(move || {
            super::railway_file::plan_from_file(super::railway_file::FromFile { project_dir: &project_dir, state_dir: &dir, options: PlanOptions { from_environment: Some(from.clone()), ..given }, facts: Some(&held), written: Some(&held_written), snapshot_file: Some(from), running })
        })
        .await
        .map_err(|e| (500, json!({ "ok": false, "error": format!("the plan from the Railway file did not end: {e}") })))?
        .map_err(|e| (422, json!({ "ok": false, "error": e })))?;
        let written =
            write_private_atomic(&state_dir, snapshot::START_SNAPSHOT_FILE, &kept_snapshot)
                .and_then(|_| {
                    write_private_atomic(&state_dir, snapshot::SNAPSHOT_FILE, &pretty(&facts))
                });
        if let Err(error) = written {
            return Err((
                500,
                json!({ "ok": false, "error": format!("the environment's snapshot could not be kept in {}: {error}", state_dir.display()) }),
            ));
        }
        return Ok(planned);
    }
    let mut env = StateEnv::load(&state_dir, root, running);
    let router_port = env
        .router_port()
        .map_err(|e| (500, json!({ "ok": false, "error": e })))?;
    let overrides = snapshot::read_overrides(root);
    let derived = snapshot::derive_plan_in_order(
        document,
        written,
        &root.to_string_lossy(),
        router_port,
        overrides,
        &start_snapshot.to_string_lossy(),
        &mut env,
    )
    .map_err(refuse)?;
    let written = write_private_atomic(&state_dir, snapshot::START_SNAPSHOT_FILE, &kept_snapshot)
        .and_then(|_| {
            write_private_atomic(&state_dir, snapshot::SNAPSHOT_FILE, &pretty(&derived.facts))
        })
        .and_then(|_| env.save(&derived.options, &derived.facts));
    if let Err(error) = written {
        return Err((
            500,
            json!({ "ok": false, "error": format!("the environment's snapshot and the plan's secrets could not be kept in {}: {error}", state_dir.display()) }),
        ));
    }
    Ok((derived.plan, derived.options))
}

/// The start from the project's Railway file alone: an environment's start document whose snapshot is empty and
/// whose `truth` is the file, so nothing is taken from any environment. `services` names the slice; empty is every
/// service the file describes. The project's directory name stands for its name.
pub fn start_from_file(project: &Path, services: &[String]) -> Value {
    let name = project
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    json!({
        "version": 1,
        // `only` is always said (a slice without it is refused); empty means every service.
        "options": { "truth": "file", "slice": { "only": services } },
        "snapshot": {
            "version": 1,
            "project": { "id": "local", "name": name },
            "environment": { "id": "local" },
            "services": [],
        },
    })
}

/// A body with neither a plan nor a start document but `services` (`{ services: [] }` for every service): the start
/// from the Railway file it asks for, `wait` and `timeoutSec` carried. `None`: the body says no such thing (an empty
/// `{}` reads the job, as it always has; `POST /v1/up` sends `services`).
fn from_file_asked(body: &Value, root: &Path) -> Option<Result<Value, (u16, Value)>> {
    let given = body.get("services")?;
    let services = match serde_json::from_value::<Vec<String>>(given.clone()) {
        Ok(services) if services.iter().all(|s| !s.is_empty()) => services,
        _ => {
            return Some(Err((
                400,
                json!({ "ok": false, "error": "services: a list of service names", "errors": [{ "field": "services", "message": "a list of service names" }] }),
            )));
        }
    };
    let mut document = start_from_file(root, &services);
    for carried in ["wait", "timeoutSec"] {
        if let Some(value) = body.get(carried) {
            document[carried] = value.clone();
        }
    }
    Some(Ok(document))
}

/// The route's answer: a status and the fields beside `where`.
#[cfg(test)]
pub async fn answer(bring_ups: &BringUps, body: Value, root: &Path) -> (u16, Value) {
    answer_in_order(bring_ups, body, None, root).await
}

/// [`answer`] of a body also read in its written order (`order`, the same body as the caller wrote it): a start
/// document in it is planned in that order.
pub async fn answer_in_order(
    bring_ups: &BringUps,
    body: Value,
    order: Option<&Json>,
    root: &Path,
) -> (u16, Value) {
    let neither = body.get("plan").is_none() && !snapshot::is_start_document(&body);
    // A start from the Railway file is made here: the order the caller wrote is not its order.
    let (body, order) = match neither.then(|| from_file_asked(&body, root)).flatten() {
        Some(Ok(document)) => (document, None),
        Some(Err(reply)) => return reply,
        None => (body, order),
    };
    let document = if snapshot::is_start_document(&body) {
        Some((&body, order, ""))
    } else {
        body.get("plan")
            .filter(|p| snapshot::is_start_document(p))
            .map(|p| (p, order.and_then(|order| order.get("plan")), "plan."))
    };
    let (plan, options) = if let Some((document, written, prefix)) = document {
        match from_document(bring_ups, document, written, prefix, root).await {
            Ok(derived) => derived,
            Err(reply) => return reply,
        }
    } else {
        let Some(given) = body.get("plan") else {
            return match bring_ups.last().await {
                Some(job) => {
                    let mut reply = json!({ "ok": job.state != JobState::Failed, "job": job });
                    let gone = bring_ups.gone_bad(&job).await;
                    if !gone.is_empty() {
                        reply["notRunning"] = json!(gone);
                    }
                    (200, reply)
                }
                None => (
                    404,
                    json!({ "ok": false, "error": "no bring-up has been asked of this daemon: send { plan } to start one" }),
                ),
            };
        };
        let plan = match parse_plan(given) {
            Ok(plan) => plan,
            Err(errors) => {
                let listed: Vec<Value> = errors.0.iter().map(|e| json!({ "field": format!("plan.{}", e.field).replace("plan.plan", "plan"), "message": e.message })).collect();
                return (
                    400,
                    json!({ "ok": false, "error": format!("the plan is not one this daemon can bring up: {errors}"), "errors": listed }),
                );
            }
        };
        let options: PlanOptions = match body.get("options").filter(|v| !v.is_null()) {
            None => PlanOptions::default(),
            Some(given) => match serde_json::from_value(given.clone()) {
                Ok(options) => options,
                Err(error) => {
                    return (
                        400,
                        json!({ "ok": false, "error": format!("options: {error}"), "errors": [{ "field": "options", "message": error.to_string() }] }),
                    );
                }
            },
        };
        (plan, options)
    };
    if let Some(error) = blocked_error(&plan) {
        return (
            422,
            json!({ "ok": false, "error": error, "blocked": plan.blocked }),
        );
    }
    let same_data = body
        .get("sameData")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wait = body.get("wait").and_then(Value::as_bool).unwrap_or(false);
    let bound = body
        .get("timeoutSec")
        .and_then(Value::as_u64)
        .filter(|s| *s > 0)
        .unwrap_or(WAIT_DEFAULT_SEC)
        .min(WAIT_MOST_SEC);
    match bring_ups
        .start_recorded(BringUpRequest {
            plan,
            options,
            same_data,
            reapply: false,
        })
        .await
    {
        Started::Busy(job) => (
            409,
            json!({ "ok": false, "error": "a bring-up of another plan is in hand: ask again when it has ended (send {} to read it)", "job": job }),
        ),
        Started::Job {
            job,
            mut done,
            joined,
        } => {
            if !wait {
                return (
                    200,
                    json!({ "ok": true, "running": true, "joined": joined, "job": job }),
                );
            }
            let ended = tokio::time::timeout(Duration::from_secs(bound), done.wait_for(|d| *d))
                .await
                .is_ok();
            let job = bring_ups.last().await.unwrap_or(job);
            if ended {
                (
                    200,
                    json!({ "ok": job.state == JobState::Done, "joined": joined, "job": job }),
                )
            } else {
                (
                    200,
                    json!({ "ok": true, "running": true, "timedOut": true, "joined": joined, "job": job }),
                )
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::commands::stack_engine::plan::{APPLIED_PLAN_FILE, STORAGE_KEY};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // `POST /v1/up { services }` plans from the Railway file alone: a start document the engine accepts, sliced to
    // the services named (none named: every service).
    #[test]
    fn the_start_from_the_file_is_a_start_document_of_the_services_named() {
        for services in [vec![], vec!["web".to_string(), "db".to_string()]] {
            let document = start_from_file(Path::new("/w/app"), &services);
            assert!(snapshot::is_start_document(&document));
            assert!(snapshot::check_input(&document).is_ok());
            assert_eq!(document["options"]["slice"]["only"], json!(services));
            assert_eq!(document["options"]["truth"], json!("file"));
        }
    }

    pub(crate) fn demo() -> LocalPlan {
        serde_json::from_str(include_str!("plan_fixtures/plans/demo.json")).unwrap()
    }

    /// A stack that keeps containers in memory and records every call, in order.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub(crate) calls: StdMutex<Vec<String>>,
        pub(crate) rows: StdMutex<Vec<ContainerRow>>,
        pub(crate) applied: StdMutex<Option<IndexMap<String, Value>>>,
        pub(crate) fail_wave_key: Option<String>,
        pub(crate) drop_after_start: Option<String>,
        pub(crate) hash_of: StdMutex<BTreeMap<String, String>>,
        pub(crate) gate: Option<Arc<tokio::sync::Semaphore>>,
        /// The build of this key waits for a permit of its semaphore: a build longer than the others.
        pub(crate) slow_build: Option<(String, Arc<tokio::sync::Semaphore>)>,
        /// What the services wave's follow tells, in order (stack/follow.rs `wave_seen`).
        pub(crate) tells: Vec<Seen>,
        /// Each `compose config --hash` takes this long, as on a machine; how many are asked at once, at most.
        pub(crate) hash_ms: u64,
        pub(crate) hashing: AtomicUsize,
        pub(crate) most_hashing: AtomicUsize,
    }

    impl Fake {
        fn call(&self, what: String) {
            self.calls.lock().unwrap().push(what);
        }
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    pub(crate) fn render_of(plan: &LocalPlan) -> Rendered {
        let mut rendered = Rendered::default();
        for service in &plan.services {
            let env: serde_json::Map<String, Value> = service
                .env
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.value.clone())))
                .collect();
            let definition =
                json!({ "image": service.image, "environment": env, "entrypoint": service.start });
            if !service.pre_deploy.is_empty() && service.cron.is_none() {
                // One step per command, as compose.rs renders them.
                for (index, command) in
                    super::super::plan::predeploy_commands(&service.pre_deploy, false)
                        .iter()
                        .enumerate()
                {
                    let key = super::super::plan::predeploy_step_key(&service.key, index);
                    rendered.services.insert(
                        key.clone(),
                        json!({ "image": service.image, "entrypoint": [command] }),
                    );
                    rendered.one_shot.push(key);
                }
            }
            rendered.services.insert(service.key.clone(), definition);
            if service.cron.is_some() {
                rendered.cron.push(service.key.clone());
            } else {
                rendered.long_running.push(service.key.clone());
            }
        }
        if plan.storage.is_some() {
            rendered.services.insert(
                STORAGE_KEY.into(),
                json!({ "image": crate::commands::stack_engine::compose::IMAGE_STORAGE }),
            );
            rendered.long_running.push(STORAGE_KEY.into());
        }
        rendered.services.insert(
            "railway-router".into(),
            json!({ "image": crate::commands::stack_engine::compose::IMAGE_ROUTER }),
        );
        rendered.long_running.push("railway-router".into());
        rendered
    }

    #[async_trait]
    impl Stack for Fake {
        fn publisher(&self) -> Option<Arc<dyn crate::commands::stack_engine::up::Publish>> {
            Some(Arc::new(
                crate::commands::stack_engine::server::StatusPublish,
            ))
        }
        fn annotate(
            &self,
            state_dir: &std::path::Path,
            plan: &mut crate::commands::stack_engine::plan::LocalPlan,
            mode: crate::commands::stack_engine::types::PlanMode,
        ) {
            crate::commands::stack_engine::devmode::dev_plan::annotate_plan(state_dir, plan, mode);
        }
        async fn ensure_guard(&self, _plan: &LocalPlan) -> Result<GuardOutcome, String> {
            self.call("guard".into());
            Ok(GuardOutcome {
                state: "on".into(),
                detail: String::new(),
                attached: vec![],
            })
        }
        async fn check_image(&self, service: &LocalService) -> ImageCheck {
            self.call(format!("image {}", service.key));
            ImageCheck::Ready
        }
        async fn build(&self, service: &LocalService, build: &BuildSpec) -> BuildOutcome {
            self.call(format!("build {}", service.key));
            if let Some((key, gate)) = &self.slow_build
                && *key == service.key
            {
                let _ = gate.acquire().await;
            }
            BuildOutcome {
                ok: true,
                image: Some(format!("{}-built", build.tag)),
                cached: false,
                ms: 5,
                lines: vec![],
            }
        }
        async fn render(&self, plan: &LocalPlan) -> Result<Rendered, String> {
            self.call("render".into());
            Ok(render_of(plan))
        }
        async fn containers(&self, _slug: &str) -> Result<Vec<ContainerRow>, String> {
            Ok(self.rows.lock().unwrap().clone())
        }
        async fn remove_containers(&self, ids: &[String]) -> Result<(), String> {
            self.call(format!("rm {}", ids.join(",")));
            self.rows.lock().unwrap().retain(|r| !ids.contains(&r.id));
            Ok(())
        }
        async fn run_wave(&self, plan: &LocalPlan, wave: &Wave) -> WaveOutcome {
            self.call(format!("wave {} {}", wave.name, wave.keys.join(",")));
            if wave.index == 2 {
                for seen in &self.tells {
                    wave_seen(seen.clone());
                }
            }
            if let Some(gate) = &self.gate {
                let _ = gate.acquire().await;
            }
            if let Some(key) = self
                .fail_wave_key
                .as_ref()
                .filter(|k| wave.keys.contains(k))
            {
                return WaveOutcome {
                    ok: false,
                    key: Some(key.clone()),
                    reason: Some("healthcheck failed".into()),
                    lines: vec!["listening on 8080".into()],
                    health: Some(HealthFailed::Check),
                };
            }
            let mut rows = self.rows.lock().unwrap();
            for key in &wave.keys {
                rows.retain(|r| &r.service != key);
                let replicas = plan.service_by_key(key).map(|s| s.replicas).unwrap_or(1);
                for n in 1..=replicas {
                    let hash = self.hash_of.lock().unwrap().get(key).cloned();
                    rows.push(ContainerRow {
                        id: format!("{key}-{n}-{}", self.calls.lock().unwrap().len()),
                        service: key.clone(),
                        name: format!("{}-{key}-{n}", plan.slug),
                        state: if wave.one_shot {
                            "exited".into()
                        } else {
                            "running".into()
                        },
                        health: String::new(),
                        exit_code: 0,
                        config_hash: hash,
                    });
                }
            }
            if let Some(dropped) = &self.drop_after_start {
                rows.retain(|r| &r.service != dropped);
            }
            WaveOutcome {
                ok: true,
                ..Default::default()
            }
        }
        async fn create_cron(&self, keys: &[String]) -> Result<(), String> {
            self.call(format!("cron {}", keys.join(",")));
            let mut rows = self.rows.lock().unwrap();
            for key in keys {
                rows.retain(|r| &r.service != key);
                rows.push(ContainerRow {
                    id: format!("{key}-cron"),
                    service: key.clone(),
                    name: format!("p-{key}-1"),
                    state: "created".into(),
                    ..Default::default()
                });
            }
            Ok(())
        }
        async fn config_hash(&self, key: &str) -> Option<String> {
            let now = self.hashing.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_hashing.fetch_max(now, Ordering::SeqCst);
            if self.hash_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.hash_ms)).await;
            }
            self.hashing.fetch_sub(1, Ordering::SeqCst);
            Some(format!("{key}-wanted"))
        }
        async fn container_env(&self, _container: &str) -> Option<Vec<String>> {
            None
        }
        async fn applied_services(&self) -> Option<IndexMap<String, Value>> {
            self.applied.lock().unwrap().clone()
        }
        async fn save_applied(&self, services: &IndexMap<String, Value>) -> Result<(), String> {
            self.call("save applied".into());
            *self.applied.lock().unwrap() = Some(services.clone());
            Ok(())
        }
    }

    pub(crate) fn wanted_hashes(fake: &Fake, plan: &LocalPlan) {
        let mut hashes = fake.hash_of.lock().unwrap();
        for key in render_of(plan).services.keys() {
            hashes.insert(key.to_string(), format!("{key}-wanted"));
        }
    }

    pub(crate) async fn run(fake: Arc<Fake>, dir: &Path, plan: LocalPlan) -> BringUpJob {
        let ups = BringUps::new(dir, fake);
        let Started::Job { mut done, .. } = ups
            .start_recorded(BringUpRequest {
                plan,
                options: PlanOptions::default(),
                same_data: None,
                reapply: false,
            })
            .await
        else {
            panic!("busy")
        };
        done.wait_for(|d| *d).await.unwrap();
        ups.last().await.unwrap()
    }

    pub(crate) fn stages_of(dir: &Path) -> Vec<(String, String)> {
        std::fs::read_to_string(dir.join(EVENTS_FILE))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|e| {
                (
                    e["stage"].as_str().unwrap_or_default().to_string(),
                    e["service"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    // Each build's `built` is said as ITS build ends, so
    // the feed shows a short build built while a long one still runs.
    #[tokio::test]
    pub(crate) async fn a_short_build_is_said_built_before_a_long_one_ends() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fake = Arc::new(Fake {
            slow_build: Some(("worker".into(), gate.clone())),
            ..Default::default()
        });
        let task = tokio::spawn({
            let dir = dir.path().to_path_buf();
            let fake = fake.clone();
            async move { run(fake, &dir, demo()).await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let stages = stages_of(dir.path());
            if stages.contains(&("built".into(), "web".into()))
                && stages.contains(&("built".into(), "api".into()))
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{stages:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stages = stages_of(dir.path());
        assert!(
            !stages
                .iter()
                .any(|(stage, service)| service == "worker" && stage == "built"),
            "{stages:?}"
        );
        let record: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(JOB_FILE)).unwrap())
                .unwrap();
        assert_eq!(record["services"]["web"]["phase"], "built", "{record}");
        assert_eq!(
            record["services"]["worker"]["phase"], "building",
            "{record}"
        );
        gate.add_permits(1);
        let job = task.await.unwrap();
        assert_eq!(job.state, JobState::Done, "{:?}", job.failure);
        let stages = stages_of(dir.path());
        let at = |stage: &str, service: &str| {
            stages
                .iter()
                .position(|(a, b)| a == stage && b == service)
                .unwrap_or_else(|| panic!("{stage} {service} in {stages:?}"))
        };
        assert!(at("built", "web") < at("built", "worker"));
    }

    // Per service, `starting` when its first container is seen, `healthy` the
    // first time all its containers are, `ready` when it is: as the follow sees each, not per wave. A service the
    // follow told nothing of is said at the wave's end.
    #[tokio::test]
    pub(crate) async fn a_wave_says_each_services_starting_healthy_and_ready_as_seen() {
        let dir = tempfile::tempdir().unwrap();
        let ms = 7;
        let fake = Arc::new(Fake {
            tells: vec![
                Seen::Starting {
                    key: "web".into(),
                    unchanged: false,
                },
                Seen::Starting {
                    key: "api".into(),
                    unchanged: false,
                },
                Seen::Healthy {
                    key: "api".into(),
                    ms,
                },
                Seen::Ready {
                    key: "api".into(),
                    ms,
                    ran_to_completion: false,
                },
                Seen::Starting {
                    key: "web".into(),
                    unchanged: false,
                },
                Seen::Healthy {
                    key: "web".into(),
                    ms,
                },
                Seen::Ready {
                    key: "web".into(),
                    ms,
                    ran_to_completion: false,
                },
            ],
            ..Default::default()
        });
        let job = run(fake, dir.path(), demo()).await;
        assert_eq!(job.state, JobState::Done, "{:?}", job.failure);
        let stages: Vec<(String, String)> = stages_of(dir.path())
            .into_iter()
            .filter(|(stage, service)| {
                ["starting", "healthy", "ready"].contains(&stage.as_str())
                    && (service == "web" || service == "api")
            })
            .collect();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            stages,
            vec![
                pair("starting", "web"),
                pair("starting", "api"),
                pair("healthy", "api"),
                pair("ready", "api"),
                pair("healthy", "web"),
                pair("ready", "web"),
            ]
        );
        // worker: told nothing, said at the wave's end, once each.
        let worker: Vec<String> = stages_of(dir.path())
            .into_iter()
            .filter(|(_, service)| service == "worker")
            .map(|(stage, _)| stage)
            .filter(|stage| stage == "starting" || stage == "ready")
            .collect();
        assert_eq!(worker, vec!["starting".to_string(), "ready".to_string()]);
    }

    // Start budgets, and healthchecks stretched to match.
    #[test]
    pub(crate) fn budgets() {
        let plan = demo();
        let api = plan.service_by_name("api").unwrap();
        assert_eq!(
            start_budget(Some(api), false, None, 1),
            Budget {
                seconds: 360,
                why: "its healthcheck timeout of 300s plus 60s".into()
            }
        );
        assert_eq!(start_budget(Some(api), true, None, 2).seconds, 1800);
        assert_eq!(start_budget(None, false, None, 1).seconds, 120);
        assert_eq!(start_budget(Some(api), false, Some(42), 3).seconds, 42);
        let mut stretched = plan.clone();
        stretch_healthchecks(&mut stretched, Some(900));
        assert_eq!(
            stretched
                .service_by_name("api")
                .unwrap()
                .healthcheck
                .as_ref()
                .unwrap()
                .timeout_sec,
            900
        );
    }

    /// A second `/plan/up` that widens the slice of a running stack (the hosted machine-up's widen): an `up` over a
    /// stack already running. A running service that nothing changed for is left as it is (no wave, the same
    /// container); the new one is built and started; a running one is started again only when its own variables change
    /// because the new one joined. And while the narrow plan is still being brought up, the wide one is refused (409),
    /// not joined.
    #[tokio::test]
    pub(crate) async fn a_second_plan_that_adds_a_service_starts_it_and_leaves_the_running_ones() {
        let wide = || {
            let mut plan = demo();
            let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
            let mut entry = api.env.get("PORT").unwrap().clone();
            entry.value = "http://worker.railway.internal:8080".into();
            api.env.insert("WORKER_URL".into(), entry);
            plan
        };
        let narrow = || {
            let mut plan = wide();
            plan.services.retain(|s| s.key != "worker");
            // The Docker volumes are the ones the services that run use (worker's goes with it).
            let volumes: BTreeSet<String> = plan
                .services
                .iter()
                .flat_map(|s| {
                    s.volumes
                        .iter()
                        .filter(|v| v.host_path.is_none())
                        .map(|v| v.volume.clone())
                })
                .collect();
            plan.volumes = volumes.into_iter().collect();
            // The reference to a service the slice leaves out fails closed: empty until it joins.
            let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
            api.env.get_mut("WORKER_URL").unwrap().value = String::new();
            plan.off.push("worker".into());
            plan
        };
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        wanted_hashes(&fake, &wide());
        assert_eq!(
            super::super::plan::validate(&narrow()),
            vec![],
            "the narrow plan is a plan"
        );
        let first = run(fake.clone(), dir.path(), narrow()).await;
        assert_eq!(first.state, JobState::Done, "{:?}", first.failure);
        let running = |key: &str| -> Vec<String> {
            fake.rows
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.service == key)
                .map(|r| r.id.clone())
                .collect()
        };
        let (web_before, api_before) = (running("web"), running("api"));
        assert!(running("worker").is_empty());
        let before = fake.calls().len();

        let job = run(fake.clone(), dir.path(), wide()).await;
        assert_eq!(job.state, JobState::Done, "{:?}", job.failure);
        let later: Vec<String> = fake.calls()[before..].to_vec();
        assert!(later.iter().any(|c| c == "build worker"), "{later:?}");
        assert!(
            later
                .iter()
                .any(|c| c.starts_with("wave") && c.split([' ', ',']).any(|k| k == "worker")),
            "the new service is started: {later:?}"
        );
        assert!(!running("worker").is_empty());
        // web reads nothing that changed: left (no pre-deploy), and the definition Compose is handed for it
        // is the one it runs, so Compose keeps its container. A service joining is a structural change:
        // Compose is handed every service then, and Compose recreates only what differs.
        // (Every service with a build is handed to the builder on each up: its cache makes an
        // unchanged one a no-op; what matters is that nothing of web's changed and Compose is not asked to change it.)
        assert_eq!(
            narrow().services.iter().find(|s| s.key == "web"),
            wide().services.iter().find(|s| s.key == "web"),
            "web's own definition is the same"
        );
        // api's WORKER_URL now names the worker: started again (a new container), not rebuilt.
        assert_ne!(running("api"), api_before);
        let _ = web_before;
        let changes = job.changes.unwrap();
        let action = |key: &str| changes.iter().find(|c| c.key == key).map(|c| c.action);
        assert_eq!(action("web"), Some(Action::Leave), "{changes:?}");
        assert_eq!(action("api"), Some(Action::Restart), "{changes:?}");
        assert_eq!(action("worker"), Some(Action::Add), "{changes:?}");
        let api = changes.iter().find(|c| c.key == "api").unwrap();
        assert!(
            api.fields.iter().any(|f| f.contains("WORKER_URL")),
            "{api:?}"
        );

        // While the narrow plan is still being brought up, the wide one is another plan: 409, not joined.
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fake = Arc::new(Fake {
            gate: Some(gate.clone()),
            ..Default::default()
        });
        let ups = BringUps::new(dir.path(), fake.clone());
        let first = route(&ups, json!({ "plan": narrow() })).await;
        assert_eq!(first.status, 200, "{}", first.body);
        let busy = route(&ups, json!({ "plan": wide() })).await;
        assert_eq!(busy.status, 409, "{}", busy.body);
        gate.add_permits(100);
    }

    /// `/down` removes every container but the router, the bucket store's too; `/services-up` starts the applied plan
    /// again on the same data (its own up), and the store is in its data wave again: running once the start ends.
    #[tokio::test]
    pub(crate) async fn after_down_the_start_again_brings_the_bucket_store_back() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let plan = demo();
        assert!(plan.storage.is_some(), "the demo has a bucket");
        wanted_hashes(&fake, &plan);
        assert_eq!(
            run(fake.clone(), dir.path(), plan.clone()).await.state,
            JobState::Done
        );
        // /down: every container but the router's is removed.
        fake.rows
            .lock()
            .unwrap()
            .retain(|r| r.service == "railway-router");
        let before = fake.calls().len();
        let ups = BringUps::new(dir.path(), fake.clone());
        let Started::Job { mut done, .. } = ups
            .start(BringUpRequest {
                plan,
                options: PlanOptions::default(),
                same_data: Some("sealed and unsealed".into()),
                reapply: true,
            })
            .await
        else {
            panic!("busy")
        };
        done.wait_for(|d| *d).await.unwrap();
        let job = ups.last().await.unwrap();
        assert_eq!(job.state, JobState::Done, "{:?}", job.failure);
        let later = fake.calls()[before..].to_vec();
        assert!(
            later
                .iter()
                .any(|c| c.starts_with("wave data") && c.contains(STORAGE_KEY)),
            "{later:?}"
        );
        assert!(
            fake.rows
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.service == STORAGE_KEY && r.state == "running"),
            "the store runs again"
        );
    }

    #[tokio::test]
    pub(crate) async fn a_service_found_behind_the_plan_is_replaced_and_said() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        wanted_hashes(&fake, &demo());
        run(fake.clone(), dir.path(), demo()).await;
        // worker's container now carries another configuration than the plan's.
        for row in fake
            .rows
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|r| r.service == "worker")
        {
            row.config_hash = Some("older".into());
        }
        let before = fake.calls().len();
        let job = run(fake.clone(), dir.path(), demo()).await;
        assert_eq!(job.state, JobState::Done);
        assert!(
            fake.calls()[before..]
                .iter()
                .any(|c| c == "wave services worker"),
            "{:?}",
            fake.calls()
        );
        assert!(
            job.notes.iter().any(|n| n
                .starts_with("worker was still running from an earlier start")
                && n.ends_with("replaced")),
            "{:?}",
            job.notes
        );
    }

    // An edit's apply asks each running unchanged service's wanted hash all at once, not one after another (1.1 s between api's build and its pre-deploy, one `compose config --hash` per
    // service). What it decides is unchanged (a_service_found_behind_the_plan_is_replaced_and_said).
    #[tokio::test]
    pub(crate) async fn the_running_services_hashes_are_asked_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake {
            hash_ms: 200,
            ..Default::default()
        });
        wanted_hashes(&fake, &demo());
        run(fake.clone(), dir.path(), demo()).await;
        fake.most_hashing.store(0, Ordering::SeqCst);
        let job = run(fake.clone(), dir.path(), demo()).await;
        assert_eq!(job.state, JobState::Done);
        let at_once = fake.most_hashing.load(Ordering::SeqCst);
        assert!(at_once >= 3, "{at_once} asked at once");
    }

    /// Production runs each pre-deploy command in a container of its own, in order, and fails the deploy at the first
    /// that exits non-zero: with two, the second failing, the service is not started and the
    /// failure names that command.
    #[tokio::test]
    pub(crate) async fn the_second_of_two_pre_deploy_commands_failing_stops_the_service_and_is_named()
     {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = demo();
        let api = plan.services.iter_mut().find(|s| s.name == "api").unwrap();
        api.pre_deploy = vec![
            "bun run src/migrate.ts".into(),
            " bun run src/seed.ts ".into(),
        ];
        // Its deployed image, run as is (a service built from the checkout here would be put in dev mode).
        api.build = None;
        api.image = "registry.railway.internal/api@sha256:aaaa".into();
        let key = api.key.clone();
        let fake = Arc::new(Fake {
            fail_wave_key: Some(format!("{key}-predeploy-2")),
            ..Default::default()
        });
        let job = run(fake.clone(), dir.path(), plan).await;
        assert_eq!(job.state, JobState::Failed);
        let failure = job.failure.clone().unwrap();
        assert_eq!(failure.service.as_deref(), Some("api"));
        assert!(
            failure
                .reason
                .contains("pre-deploy wave (its pre-deploy command `bun run src/seed.ts`)"),
            "{}",
            failure.reason
        );
        let calls = fake.calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .any(|c| c == &format!("wave pre-deploy {key}-predeploy,{key}-predeploy-2")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("wave services")),
            "{calls:?}"
        );
        assert_ne!(job.services.get("api").unwrap().phase, Phase::Ready);
    }

    #[tokio::test]
    pub(crate) async fn a_failed_wave_stops_short_and_says_what_was_not_reached() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake {
            fail_wave_key: Some("api-predeploy".into()),
            ..Default::default()
        });
        let job = run(fake.clone(), dir.path(), demo()).await;
        assert_eq!(job.state, JobState::Failed);
        let failure = job.failure.clone().unwrap();
        assert_eq!(
            (failure.step.as_str(), failure.service.as_deref()),
            ("start", Some("api"))
        );
        assert!(
            failure.reason.contains("pre-deploy wave")
                && failure.reason.contains("healthcheck failed"),
            "{}",
            failure.reason
        );
        assert_eq!(job.services.get("web").unwrap().phase, Phase::NotReached);
        assert_eq!(
            job.services.get("db").unwrap().phase,
            Phase::Ready,
            "the data wave ran"
        );
        assert_eq!(job.stopped_short, Some(true));
        assert!(
            dir.path().join(APPLIED_PLAN_FILE).exists(),
            "the daemon goes by this plan from here"
        );
        assert!(
            fake.applied.lock().unwrap().is_none(),
            "state.json's applied is a good apply's only"
        );
    }

    #[tokio::test]
    pub(crate) async fn done_is_never_said_over_a_missing_container() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake {
            drop_after_start: Some("worker".into()),
            ..Default::default()
        });
        let job = run(fake.clone(), dir.path(), demo()).await;
        assert_eq!(job.state, JobState::Failed);
        let failure = job.failure.unwrap();
        assert_eq!(
            (failure.step.as_str(), failure.service.as_deref()),
            ("verify", Some("worker"))
        );
        assert_eq!(
            failure.reason,
            "worker has 0 of 1 containers running after the start"
        );
    }

    pub(crate) struct Answer {
        pub(crate) status: u16,
        pub(crate) body: Value,
    }

    pub(crate) async fn route(ups: &BringUps, body: Value) -> Answer {
        let (status, body) = answer(ups, body, Path::new("/project")).await;
        Answer { status, body }
    }

    /// The document Railway's API sends (as recorded from a live run): checked, the plan derived
    /// here, the snapshot and the secrets kept, and the bring-up started from it.
    #[tokio::test]
    pub(crate) async fn a_start_document_is_derived_into_a_plan_and_brought_up() {
        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(checkout.path().join("apps/api")).unwrap();
        std::fs::write(checkout.path().join("apps/api/package.json"), "{}").unwrap();
        let state = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let ups = BringUps::new(state.path(), fake.clone());
        let document: Value = serde_json::from_str(include_str!(
            "plan_fixtures/snapshots/sampleapp-api-tree.json"
        ))
        .unwrap();

        let mut bad = document.clone();
        bad["options"]["slice"]["only"] = json!(["nobody"]);
        let refused = answer(&ups, json!({ "plan": bad }), checkout.path()).await;
        assert_eq!(refused.0, 400);
        assert_eq!(
            refused.1["errors"][0]["field"], "plan.options.slice.only",
            "{}",
            refused.1
        );

        let mut body = document.clone();
        body["wait"] = json!(true);
        body["timeoutSec"] = json!(30);
        let (status, reply) = answer(&ups, body, checkout.path()).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["job"]["state"], "done", "{reply}");
        let plan = read_applied_document(state.path()).unwrap().unwrap();
        let names: Vec<&str> = plan.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "cache", "db"]);
        assert_eq!(
            plan.service_by_name("api")
                .unwrap()
                .build
                .as_ref()
                .unwrap()
                .context,
            checkout.path().join("apps/api").to_string_lossy()
        );
        let applied: Value = serde_json::from_str(
            &std::fs::read_to_string(state.path().join(APPLIED_PLAN_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(applied["options"]["truth"], "environment");
        assert_eq!(
            applied["options"]["fromEnvironment"],
            json!(
                state
                    .path()
                    .join("start.environment.json")
                    .to_string_lossy()
            )
        );
        for file in ["start.environment.json", "environment.json", "state.json"] {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(state.path().join(file))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600,
                    "{file}"
                );
            }
        }
        // The same document again is the same plan (the secrets were kept): nothing is rebuilt or replaced.
        let mut body = document.clone();
        body["wait"] = json!(true);
        let (status, again) = answer(&ups, body, checkout.path()).await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["job"]["state"], "done", "{again}");
        assert_eq!(
            read_applied_document(state.path()).unwrap().unwrap(),
            plan,
            "the same document plans the same plan"
        );
    }

    /// Every apply loads afresh, and a start after a stop is an apply: a stand-in written to `.railway/local.env`
    /// between a stop and a start reaches the service's environment. Environment case: the plan is made again from the
    /// snapshot kept at the `up`.
    #[tokio::test]
    pub(crate) async fn a_stand_in_written_to_local_env_between_a_stop_and_a_start_reaches_the_service_environment_case()
     {
        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(checkout.path().join("apps/api")).unwrap();
        std::fs::write(checkout.path().join("apps/api/package.json"), "{}").unwrap();
        let state = tempfile::tempdir().unwrap();
        let ups = BringUps::new(state.path(), Arc::new(Fake::default()));
        let mut body: Value = serde_json::from_str(include_str!(
            "plan_fixtures/snapshots/sampleapp-api-tree.json"
        ))
        .unwrap();
        body["wait"] = json!(true);
        let (status, reply) = answer(&ups, body, checkout.path()).await;
        assert_eq!(
            (status, reply["job"]["state"].clone()),
            (200, json!("done")),
            "{reply}"
        );
        let value_of = |plan: &LocalPlan| {
            serde_json::to_value(plan).unwrap()["services"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == "api")
                .unwrap()["env"]["PAYMENTS_API_KEY"]["value"]
                .clone()
        };
        let before = value_of(&read_applied_document(state.path()).unwrap().unwrap());
        assert_ne!(before, json!("stand-in-for-the-withheld-key"));
        // Stopped, the stand-in written, started again.
        std::fs::create_dir_all(checkout.path().join(".railway")).unwrap();
        std::fs::write(
            checkout.path().join(".railway/local.env"),
            "api.PAYMENTS_API_KEY=stand-in-for-the-withheld-key\n",
        )
        .unwrap();
        let (plan, options) = plan_again_from_snapshot(&ups, checkout.path())
            .await
            .expect("planned from the snapshot")
            .unwrap();
        assert_eq!(value_of(&plan), json!("stand-in-for-the-withheld-key"));
        assert_eq!(
            (options.truth, options.slice.and_then(|s| s.only)),
            (
                Some(super::super::types::Truth::Environment),
                Some(vec!["api".to_string()])
            ),
            "the up's options kept"
        );
        assert_eq!(
            plan.slug,
            read_applied_document(state.path()).unwrap().unwrap().slug,
            "the same stack"
        );
    }

    #[tokio::test]
    pub(crate) async fn the_route_validates_refuses_blocked_joins_the_same_plan_and_refuses_another()
     {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fake = Arc::new(Fake {
            gate: Some(gate.clone()),
            ..Default::default()
        });
        let ups = BringUps::new(dir.path(), fake.clone());

        let none = route(&ups, json!({})).await;
        assert_eq!(none.status, 404);

        let mut bad = serde_json::to_value(demo()).unwrap();
        bad["services"][0]["volumes"] = json!([{ "volume": "x", "mountPath": "data" }]);
        let refused = route(&ups, json!({ "plan": bad })).await;
        assert_eq!(refused.status, 400);
        assert!(
            refused.body["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["field"] == "plan.services[0].volumes[0].mountPath"),
            "{}",
            refused.body
        );

        let mut blocked = demo();
        blocked.blocked = Some(vec![super::super::plan::Note {
            subject: "db".into(),
            message: "holds data".into(),
            preserve: None,
        }]);
        assert_eq!(route(&ups, json!({ "plan": blocked })).await.status, 422);

        let first = route(&ups, json!({ "plan": demo() })).await;
        assert_eq!(
            (
                first.status,
                first.body["running"].as_bool(),
                first.body["joined"].as_bool()
            ),
            (200, Some(true), Some(false))
        );
        let again = route(&ups, json!({ "plan": demo() })).await;
        assert_eq!(
            again.body["joined"].as_bool(),
            Some(true),
            "the same plan joins the job in hand"
        );
        assert_eq!(again.body["job"]["id"], first.body["job"]["id"]);
        let mut other = demo();
        other.environment = "staging".into();
        let busy = route(&ups, json!({ "plan": other })).await;
        assert_eq!(busy.status, 409);

        let timed = route(
            &ups,
            json!({ "plan": demo(), "wait": true, "timeoutSec": 1 }),
        )
        .await;
        assert_eq!(timed.body["timedOut"].as_bool(), Some(true));
        gate.add_permits(100);
        let waited = route(
            &ups,
            json!({ "plan": demo(), "wait": true, "timeoutSec": 30 }),
        )
        .await;
        assert_eq!(waited.body["job"]["state"], "done", "{}", waited.body);
        assert_eq!(waited.body["ok"].as_bool(), Some(true));
        let read = route(&ups, json!({})).await;
        assert_eq!(read.body["job"]["state"], "done");
    }

    #[tokio::test]
    pub(crate) async fn a_job_left_running_by_a_daemon_that_went_reads_as_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = BringUpJob::new("up-x".into(), &demo(), "h".into());
        job.step = "start".into();
        write_private_atomic(dir.path(), JOB_FILE, &pretty(&job)).unwrap();
        let ups = BringUps::new(dir.path(), Arc::new(Fake::default()));
        let read = ups.last().await.unwrap();
        assert_eq!(read.state, JobState::Failed);
        assert!(read.failure.unwrap().reason.starts_with("interrupted"));
    }

    #[test]
    pub(crate) fn secrets_are_scrubbed() {
        let plan = demo();
        let secrets = secrets_of(&plan);
        assert!(
            secrets
                .iter()
                .any(|s| s == "secret-for-db.POSTGRES_PASSWORD")
        );
        assert_eq!(
            scrub("pw=secret-for-db.POSTGRES_PASSWORD;", &secrets),
            "pw=•••;"
        );
    }

    // A service the bring-up said ready but whose container has since exited, crash-loops or fails its healthcheck is
    // said by what its container does now; one running well, one not said ready, and a cron service are not.
    #[test]
    fn a_ready_service_whose_container_stopped_is_said_not_running() {
        let progress = |key: &str, phase: Phase| ServiceProgress {
            key: key.into(),
            phase,
            detail: None,
        };
        let mut job = BringUpJob {
            id: "j".into(),
            plan: "p".into(),
            state: JobState::Done,
            started_at: String::new(),
            ended_at: None,
            step: "done".into(),
            services: IndexMap::new(),
            changes: None,
            classified: None,
            notes: Vec::new(),
            failure: None,
            stopped_short: None,
        };
        for (name, key, phase) in [
            ("web", "web", Phase::Ready),
            ("api", "api", Phase::Ready),
            ("worker", "worker", Phase::Ready),
            ("cache", "cache", Phase::Ready),
            ("gone", "gone", Phase::Ready),
            ("sweep", "sweep", Phase::Ready),
            ("late", "late", Phase::Failed),
            ("two", "two", Phase::Ready),
        ] {
            job.services.insert(name.into(), progress(key, phase));
        }
        let row = |service: &str, state: &str, health: &str, exit_code: i64| ContainerRow {
            id: format!("{service}-{state}"),
            service: service.into(),
            name: format!("p-{service}-1"),
            state: state.into(),
            health: health.into(),
            exit_code,
            config_hash: None,
        };
        let rows = vec![
            row("web", "exited", "", 1),
            row("api", "running", "healthy", 0),
            row("worker", "restarting", "", 1),
            row("cache", "running", "unhealthy", 0),
            row("late", "exited", "", 1),
            row("sweep", "exited", "", 0),
            row("two", "exited", "", 137),
            row("two", "running", "", 0),
        ];
        let cron: HashSet<String> = ["sweep".to_string()].into();
        let gone = gone_bad(&job, &rows, &cron);
        let want: BTreeMap<String, String> = [
            ("web", "exited 1"),
            ("worker", "restarting"),
            ("cache", "unhealthy"),
            ("gone", "stopped"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(gone, want);
    }
}
