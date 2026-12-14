//! The engine's glue where its handles are made: what joins the runtime to the context of this server (the restart
//! supervisor, the installed stack, the `/plan/up` and `/images` routes).

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::sync::Arc;

use serde_json::Value;

use super::Ctx;
use crate::commands::sandbox_daemon::{
    base::reply::Reply,
    compose::CronJob,
    devmode::live::{self, BuildFailed, CoreLook},
    docker::{self, Allowed, MayStart, RestartSupervisor},
    lifecycle, router_log,
    stack::{self, DockerStack, GuardRecord, OnReady, RealExec, StackOptions, guard},
    up::{self, BringUpJob, BringUps, JobState, PLAN_UP_ROUTE, answer_in_order, bring_ups_for},
};

/// Whether the engine may start containers now: its lock open, the guard's asking at the start answered, and (for
/// the restart supervisor, `apply_blocks`) no apply in hand.
fn may_start(ctx: &Arc<Ctx>, apply_blocks: bool) -> MayStart {
    let weak = Arc::downgrade(ctx);
    Arc::new(move || {
        let weak = weak.clone();
        Box::pin(async move {
            use crate::commands::sandbox_daemon::types::LockState;
            let Some(ctx) = weak.upgrade() else {
                return Ok(Allowed::NotOpen);
            };
            let core = super::hooks::core(&ctx);
            let free = |core: &lifecycle::Lifecycle| {
                if core.lock() != LockState::Open {
                    Allowed::NotOpen
                } else if apply_blocks && !lifecycle::no_apply_in_hand(core) {
                    Allowed::ApplyInHand
                } else {
                    Allowed::Yes
                }
            };
            let first = free(&core);
            if first != Allowed::Yes {
                return Ok(first);
            }
            // The gate only reads the answer of the guard's asking at the daemon's start (and its retries).
            if let Some(record) = core.guard.get().cloned()
                && let Err(why) = record.gate().await
            {
                return Ok(Allowed::Because(why));
            }
            // The lock is read last: it can change while the guard is asked.
            Ok(free(&core))
        })
    })
}

/// The engine's runner of the cron services' schedules (docker.rs `CronRunner`): kept while it runs the same ones,
/// else ended and started anew; none when nothing is scheduled. It starts a job's container only when the engine may
/// start containers (its lock open, the guard answered); an apply in hand does not hold a job back.
pub fn ensure_cron(ctx: &Arc<Ctx>, jobs: &[CronJob]) {
    let mut current = ctx.cron.lock_anyway();
    if current.as_ref().is_some_and(|runner| runner.jobs() == jobs) {
        return;
    }
    // Dropping the old runner ends it.
    *current = None;
    if jobs.is_empty() {
        return;
    }
    let allowed = may_start(ctx, false);
    *current = Some(docker::CronRunner::start(
        jobs.to_vec(),
        ctx.docker().run,
        allowed,
    ));
}

/// The supervisor of `slug` for this daemon: started once, replaced when the project is another. Docker restarts no
/// workload container on the workspace path; this applies each container's labelled policy, never while the lock is
/// not open or an apply is in hand, and never in a boot whose guard this daemon has not verified (what the guard held
/// is kept in `W/not-started.json` for a successor of the same sandbox). A service that died while no daemon ran is
/// started now (`reconcile`). Needs a tokio runtime.
pub fn ensure_supervisor(ctx: &Arc<Ctx>, slug: &str) {
    if slug.is_empty() {
        return;
    }
    let mut current = ctx.supervisor.lock_anyway();
    if current.as_ref().is_some_and(|(have, _)| have == slug) {
        return;
    }
    if let Some((_, old)) = current.take() {
        old.close();
    }
    let allowed = may_start(ctx, true);
    let held = ctx.paths.work.join("not-started.json");
    // Which sandbox the held record is of: the engine's own, by name (the variable, else the seed record).
    let owner = ctx
        .sandbox
        .as_ref()
        .map(|s| s.id.clone())
        .unwrap_or_default();
    let supervisor = RestartSupervisor::start(slug, allowed, Some(held), &owner);
    let reconciling = supervisor.clone();
    tokio::spawn(async move {
        reconciling.reconcile().await;
    });
    *current = Some((slug.to_string(), supervisor));
}

/// Installs the real stack for this daemon, its apply's guard install recorded in the daemon's one guard record
/// (stack/guard.rs `GuardAtStart`).
pub fn install_for(ctx: &Arc<Ctx>) -> bool {
    let weak = Arc::downgrade(ctx);
    let record: GuardRecord = Arc::new(move |answer: &Result<guard::GuardState, String>| {
        let Some(ctx) = weak.upgrade() else { return };
        let Some(record) = ctx
            .lifecycle
            .get()
            .and_then(|core| core.guard.get().cloned())
        else {
            return;
        };
        match answer {
            Ok(state) => record.took(state),
            Err(error) => record.failed(error),
        }
    });
    let weak = Arc::downgrade(ctx);
    let on_applied: stack::OnApplied = Arc::new(move |slug: &str, cron: &[CronJob]| {
        if let Some(ctx) = weak.upgrade() {
            ensure_supervisor(&ctx, slug);
            ensure_cron(&ctx, cron);
            // The stack is said up (`upSince`): the router's 5xx from before it are history (`beforeReady`).
            router_log::of(&ctx.status).stack_up();
        }
    });
    // Each service of the apply in hand ready (its replicas new, running and healthy): requests held for it go
    // (the hold, lifecycle's hold.rs).
    let weak = Arc::downgrade(ctx);
    let on_ready: OnReady = Arc::new(move |key: &str, _crashed| {
        if let Some(ctx) = weak.upgrade() {
            super::hooks::service_ready(&ctx, key);
        }
    });
    let options = StackOptions {
        guard_record: Some(record),
        on_applied: Some(on_applied),
        on_ready: Some(on_ready),
        annotate: Some(Arc::new(
            crate::commands::sandbox_daemon::devmode::dev_plan::annotate_plan,
        )),
        publish: Some(Arc::new(super::status_host::StatusPublish)),
        ..StackOptions::from_env()
    };
    up::install_stack(Arc::new(DockerStack::with(
        &ctx.paths.state,
        Arc::new(RealExec),
        options,
    )))
}

/// `POST /plan/up`: `{ plan: LocalPlan, options?, wait?, timeoutSec?, sameData? }`, or the start
/// document Railway's API sends, `{ version, source?, options, snapshot }` (alone or as `plan`), from which the plan
/// is derived here (plan/snapshot.rs). `{}` reads the job in hand or the last one. Every reply carries `where`.
pub async fn plan_up(
    ctx: &Arc<Ctx>,
    body: Value,
    order: Option<super::super::base::json::Json>,
    _id: Option<String>,
) -> anyhow::Result<Reply> {
    let Some(bring_ups) = bring_ups_for(&ctx.paths.state) else {
        return Ok(Reply::not_implemented(
            super::http::where_value(ctx),
            PLAN_UP_ROUTE,
        ));
    };
    let (status, fields) =
        answer_in_order(&bring_ups, body, order.as_ref(), &ctx.paths.project).await;
    // The caller's bring-up is awaited: a copy is not ready until the caller's up ends. `/state` says `awaitingUp`
    // while it runs and `bringUpFailed` with the
    // failure's words when it fails; its end is the `/started` path.
    if status == 200 && fields.get("joined") == Some(&Value::Bool(false)) {
        await_callers_up(ctx, &bring_ups).await;
    }
    Ok(Reply::with_where(
        super::http::where_value(ctx),
        status,
        fields,
    ))
}

/// The job in hand is the caller's up as the lifecycle awaits it (`super::hooks::bring_up_began`), and its end ends
/// the wait with the job's ok or its failure's words (`super::hooks::bring_up_ended`).
async fn await_callers_up(ctx: &Arc<Ctx>, bring_ups: &Arc<BringUps>) {
    let Some(mut done) = bring_ups.current_done().await else {
        return;
    };
    let ended = |job: Option<BringUpJob>| match job {
        Some(job) if job.state == JobState::Done => (true, None),
        Some(job) => (
            false,
            Some(
                job.failure
                    .map(|f| {
                        if f.reason.is_empty() {
                            format!("the {} step failed", f.step)
                        } else {
                            f.reason
                        }
                    })
                    .unwrap_or_else(|| "the bring-up did not end".into()),
            ),
        ),
        None => (false, Some("the bring-up's record is gone".to_string())),
    };
    super::hooks::bring_up_began(ctx);
    if *done.borrow() {
        let (ok, reason) = ended(bring_ups.last().await);
        super::hooks::bring_up_ended(ctx, ok, reason.as_deref());
        return;
    }
    let (ctx, bring_ups) = (ctx.clone(), bring_ups.clone());
    tokio::spawn(async move {
        let _ = done.wait_for(|d| *d).await;
        let (ok, reason) = ended(bring_ups.last().await);
        super::hooks::bring_up_ended(&ctx, ok, reason.as_deref());
    });
}

// ---- the dev loop's way up (workspace) --------------------------------------------------------------------------

use std::collections::BTreeMap;

use serde_json::Map;

use crate::commands::sandbox_daemon::{
    devmode::{builder::DevUp, live::Outcome, sync::Synced},
    lifecycle::Lifecycle,
};

/// The dev loop's [`DevUp`] over the daemon: the lifecycle's engine, the production build, the checks, the standing
/// record, the feed and `/state`'s events.
pub(in crate::commands::sandbox_daemon::server) struct CtxDevUp(pub std::sync::Weak<Ctx>);

impl CtxDevUp {
    fn ctx(&self) -> Option<Arc<Ctx>> {
        self.0.upgrade()
    }

    fn engine(&self) -> Option<Arc<Lifecycle>> {
        self.ctx()?.lifecycle.get().cloned()
    }
}

impl DevUp for CtxDevUp {
    fn engine_made(&self) -> bool {
        self.engine().is_some()
    }

    fn building(&self) -> Option<u64> {
        self.engine()?.st().building
    }

    fn applied(&self) -> Option<u64> {
        Some(self.engine()?.applied())
    }

    fn startable(&self) -> Option<u64> {
        let engine = self.engine()?;
        let st = engine.st();
        (Lifecycle::may_build(&st) && !st.down && st.building.is_none()).then_some(st.generation)
    }

    fn wanted_now(&self) -> Option<(u64, bool, u64)> {
        let engine = self.engine()?;
        let st = engine.st();
        let failed = st.failure.as_ref().map(|f| f.generation).unwrap_or(0);
        let free = Lifecycle::may_build(&st) && !st.down && st.building.is_none();
        (free && st.wanted > st.applied.max(failed)).then_some((
            st.generation,
            st.failure.is_some(),
            st.applied,
        ))
    }

    fn pull(&self) {
        if let Some(engine) = self.engine() {
            engine.pull();
        }
    }

    fn begin_build(&self, generation: u64) {
        if let Some(engine) = self.engine() {
            engine.begin_build(generation);
        }
    }

    fn settle(&self, generation: u64, outcome: &Outcome) {
        if let Some(engine) = self.engine() {
            engine.settle(generation, outcome);
        }
    }

    fn end_superseded(&self) {
        if let Some(engine) = self.engine() {
            engine.end_superseded();
        }
    }

    fn forget_thaw_probe(&self) {
        if let Some(engine) = self.engine() {
            let mut st = engine.st();
            st.thaw_probed = None;
            st.lag_read = None;
        }
    }

    fn after_failed_up(&self) -> bool {
        self.engine().is_some_and(|engine| {
            engine
                .st()
                .awaiting_up
                .as_ref()
                .is_some_and(|a| a.own && a.failed.is_some())
        })
    }

    fn went_live(&self, synced: bool) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::checks::production::went_live(&ctx.checks, synced);
        }
    }

    fn owed_now(&self) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::checks::production::owed_now(&ctx.checks);
        }
    }

    fn supersede(&self) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::checks::production::supersede(&ctx.checks);
        }
    }

    fn start_checks(&self) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::checks::daemon::start(&ctx.checks);
        }
    }

    fn confirmed_answering(&self, key: &str, name: &str, at_ms: i64) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::standing::confirmed_answering(
                &ctx.paths.state,
                key,
                name,
                at_ms,
            );
        }
    }

    fn forget_confirmed(&self, key: &str, name: &str) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::standing::forget_confirmed(
                &ctx.paths.state,
                key,
                name,
            );
        }
    }

    fn changes_soon(&self) {
        if let Some(ctx) = self.ctx() {
            crate::commands::sandbox_daemon::feed::changes::refresh_changes_soon(&ctx.paths.state);
        }
    }

    fn edit_live_fields(
        &self,
        generation: u64,
        ms: i64,
        synced: &BTreeMap<String, Synced>,
    ) -> up::Fields {
        let mut rows = indexmap::IndexMap::new();
        for (name, each) in synced {
            let how = serde_json::to_value(each.how)
                // A unit variant always serializes to its word.
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            rows.insert(
                name.clone(),
                crate::commands::sandbox_daemon::state::Synced {
                    how,
                    confirmed: each.confirmed,
                    ms: each.ms as f64,
                },
            );
        }
        crate::commands::sandbox_daemon::state::edit_live_event(generation, ms as f64, &rows)
    }
}

// ---- the workspace's routes over the daemon (workspace) ---------------------------------------------------------

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::json;

use crate::commands::sandbox_daemon::{
    devmode,
    files::{self, EditAnnotations, FilesHost},
    git,
    run::{
        self, Barrier, CheckAsked, CheckDone, JobRan, RunWhere, ServiceRunning, barrier,
        docker_run_job, docker_runner, docker_service_running,
    },
};

/// The daemon's context as the file routes see it. The watcher (`flush`, `count`), what an edit reaches and how
/// it went live are devmode's and the build loop's.
pub(in crate::commands::sandbox_daemon::server) struct CtxHost<'a>(pub &'a Ctx);

#[async_trait]
impl FilesHost for CtxHost<'_> {
    fn root(&self) -> &Path {
        &self.0.paths.project
    }
    fn where_(&self) -> Value {
        super::http::where_value(self.0)
    }
    async fn flush(&self) -> u64 {
        devmode::flush(&self.0.dev).await
    }
    async fn count(&self) -> u64 {
        devmode::count(&self.0.dev).await
    }
    async fn edit_annotations(&self, changed: &[String]) -> EditAnnotations {
        edit_annotations(self.0, changed)
    }
    async fn edit_live(&self, generation: u64, bound_ms: u64) -> Map<String, Value> {
        edit_live(self.0, generation, bound_ms).await
    }
}
/// `/read`: `{ files: [{ path, from?, to? }] }` → `{ where, files: ReadFile[] }`.
pub async fn read(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    files::read_with(&CtxHost(ctx.as_ref()), &body).await
}

/// `/edit`: `EditRequest` → `{ where, ...EditResult, generation?, ... }`. The seal gate and the in-flight count
/// are the router's (`http::seal_gate`).
pub async fn edit(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    files::edit_with(&CtxHost(ctx.as_ref()), &body).await
}

/// `/list`: `{ glob }` or `{ path? }` → `{ where, entries, truncated? }`.
pub async fn list(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    files::list_with(&CtxHost(ctx.as_ref()), &body).await
}

/// `/search`: `SearchRequest` → `{ where, matches, truncated?, error? }`.
pub async fn search(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    files::search_with(&CtxHost(ctx.as_ref()), &body).await
}
/// An edit's annotations after the count: `rebuilds` and the `modes` of the services it touches (the dev plan's).
/// No hold is said: the engine has no
/// save hold.
pub fn edit_annotations(ctx: &Ctx, changed: &[String]) -> EditAnnotations {
    let rebuilds = devmode::rebuilds::rebuilds(&ctx.dev, changed);
    let dev_plan = devmode::plan_of(&ctx.dev);
    let said = match dev_plan.map(|plan| serde_json::to_value(plan.modes_now())) {
        Some(Ok(Value::Object(said))) => said,
        _ => Map::new(),
    };
    let modes = files::modes_reached(&said, &rebuilds);
    EditAnnotations { rebuilds, modes }
}

// ---- /run and /wait over the daemon (workspace) ---------------------------------------------------------------------------------------

/// The barrier over the daemon's context: the generation's core half is the lifecycle's (`wire.rs`).
#[async_trait]
impl run::BarrierHost for CtxHost<'_> {
    async fn flush_generation(&self) -> u64 {
        self.flush().await
    }
    fn want(&self, generation: u64) {
        want(self.0, generation);
    }
    fn applied_generation(&self) -> u64 {
        applied(self.0)
    }
    fn down(&self) -> bool {
        down(self.0)
    }
    fn failure(&self) -> Option<(u64, Value)> {
        let failed = failure(self.0)?;
        // A failure record always serializes (plain fields).
        Some((failed.generation, serde_json::to_value(&failed).ok()?))
    }
    fn building(&self) -> bool {
        building(self.0)
    }
    async fn changed(&self, at_most: Duration) {
        changed(self.0, at_most).await;
    }
}

fn lock_seen(ctx: &Ctx) -> Option<devmode::live::Seen> {
    ctx.dev.core.seen.lock_anyway().clone()
}

/// `/run` over the daemon's context: the runner, the service's containers and the cron job are Docker's over the
/// applied plan, `seen` and `lastLive` the build loop's (`wire.rs`).
#[async_trait]
impl run::RunHost for CtxHost<'_> {
    fn state_dir(&self) -> &Path {
        &self.0.paths.work
    }
    fn in_sandbox(&self) -> bool {
        self.0.sandbox.is_some()
    }
    fn applied(&self) -> u64 {
        self.0.dev.applied.load(Ordering::SeqCst)
    }
    async fn barrier(&self, needs: u64, timeout_ms: u64) -> Barrier {
        barrier(self, needs, timeout_ms).await
    }
    fn runner(&self, at: &RunWhere) -> Result<Vec<String>, String> {
        docker_runner(&self.0.docker(), &self.0.applied_plan, at)
    }
    async fn service_running(&self, service: &str) -> Option<ServiceRunning> {
        docker_service_running(&self.0.docker(), &self.0.applied_plan, service).await
    }
    async fn run_job(&self, service: &str, timeout_ms: u64) -> Option<Result<JobRan, String>> {
        docker_run_job(
            &self.0.docker(),
            &self.0.applied_plan,
            &self.0.guard,
            service,
            timeout_ms,
        )
        .await
    }
    async fn seen(&self) -> Option<Value> {
        // The router's access log, drained through a mark (router_log.rs); the slot a test sets otherwise.
        match lock_seen(self.0) {
            Some(seen) => seen(),
            None => crate::commands::sandbox_daemon::router_log::seen_now(&self.0.status)
                .await
                .or_else(|| seen(self.0)),
        }
    }
    fn last_live(&self) -> Option<Value> {
        last_live(self.0)
    }
    /// `programExitedOnly` (probes.rs): a program that exited is checked beside, not refused as a build.
    fn program_exited_only(&self, failed: &Value) -> Option<Value> {
        crate::commands::sandbox_daemon::probes::program_exited_only(failed)
    }
    /// The check (probes.rs): from the record when it answers, else the probes, recorded as the last check.
    async fn check(&self, asked: CheckAsked) -> Option<Result<CheckDone>> {
        crate::commands::sandbox_daemon::probes::host_check(
            &self.0.checks,
            self,
            asked,
            Arc::new(crate::commands::sandbox_daemon::probes::RealDocker),
        )
        .await
    }
    fn git_and_verified(&self) -> Map<String, Value> {
        crate::commands::sandbox_daemon::probes::git_and_verified(&self.0.checks)
    }
    fn unchanged_ms(&self) -> u64 {
        crate::commands::sandbox_daemon::probes::unchanged_ms(&self.0.checks)
    }
    /// The one copy of `lookNamed` (state.rs, over `docker::LOOKS`).
    async fn look(&self, name: &Value) -> Option<Value> {
        let said = crate::commands::sandbox_daemon::state::look_named(
            name,
            &self.0.paths.project,
            std::time::Duration::from_millis(crate::commands::sandbox_daemon::state::LOOK_MS),
        )
        .await;
        // A look always serializes (plain fields).
        serde_json::to_value(said).ok()
    }
}

/// `/run`: `RunRequest` → `RunReply`.
pub async fn run(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    run::run_route(&CtxHost(ctx.as_ref()), &body).await
}

/// `/wait`: `WaitRequest` → `{ where, generation, applied, buildFailed?, timedOut?, ... }`.
pub async fn wait(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    run::wait_with(&CtxHost(ctx.as_ref()), &body).await
}
/// `/git`: `GitRequest` -> `{ where, branch, head, tree, base?, commits, uncommitted, ..., verified state }`.
/// The watcher is flushed first, outside the barrier (a flush only).
pub async fn git(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    // A check's whole answer read back by its handle (checks/kept.rs).
    if let Some(handle) = body.get("check").and_then(Value::as_str) {
        return Ok(
            match crate::commands::sandbox_daemon::checks::kept::read(&ctx.paths.work, handle) {
                Some(kept) => Reply::new(
                    200,
                    serde_json::json!({ "ok": true, "checkId": handle, "check": kept }),
                ),
                None => Reply::new(
                    404,
                    serde_json::json!({ "ok": false, "error": format!("no check {handle} is kept") }),
                ),
            },
        );
    }
    devmode::flush(&ctx.dev).await;
    let root = ctx.paths.project.clone();
    let base = git::seed_head(&git::seed_file_of(&root));
    let verified = ctx.checks.verified.verified_state();
    let mut fields = match git::git_route(root, base, body, verified).await {
        Ok(fields) => fields,
        Err(error) => {
            return Ok(Reply::with_where(
                super::http::where_value(ctx),
                400,
                json!({ "error": error }),
            ));
        }
    };
    if let Some(last) = crate::commands::sandbox_daemon::checks::kept::last(&ctx.paths.work) {
        fields.insert("lastCheck".into(), last);
    }
    Ok(Reply::with_where(
        super::http::where_value(ctx),
        200,
        Value::Object(fields),
    ))
}

struct CtxDev {
    ctx: Arc<Ctx>,
    plan: Option<Arc<dyn devmode::DevPlan>>,
}

#[async_trait]
impl devmode::route::DevHost for CtxDev {
    fn where_(&self) -> Value {
        super::http::where_value(&self.ctx)
    }
    fn lock(&self) -> String {
        self.ctx.lock_now().as_str().to_string()
    }
    /// The daemon always has dev mode, so `/dev` is never 404 here:
    /// without a dev plan, `/dev {}` reads the modes and a set says the service is not in the slice.
    fn has_dev_mode(&self) -> bool {
        true
    }
    /// `modesState` as `/state` says it (wire.rs): the dev plan's part, `lastLive`, and `production`.
    fn modes_state(&self) -> Map<String, Value> {
        crate::commands::sandbox_daemon::state::modes_state(&self.ctx.status)
    }
    fn service(&self, asked: &str) -> Option<(String, String, bool)> {
        self.plan.as_ref().and_then(|p| p.service(asked))
    }
    fn state_dir(&self) -> PathBuf {
        self.ctx.paths.state.clone()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        match &self.plan {
            Some(plan) => plan.apply_dev().await,
            None => (false, vec!["this daemon has no dev mode".into()]),
        }
    }
    fn modes_now(&self) -> devmode::plan::Modes {
        self.plan
            .as_ref()
            .map(|p| p.modes_now())
            .unwrap_or(devmode::plan::Modes(Vec::new()))
    }
}

/// `/dev`: `DevRequest` → `{ where, ..., modes?, lastLive?, production? }`; 423 unless open; 404 without dev
/// mode.
pub async fn dev(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    let host = CtxDev {
        ctx: ctx.clone(),
        plan: devmode::plan_of(&ctx.dev),
    };
    devmode::route::dev_route(&host, body).await
}

// ---- the lifecycle's state, as the barrier, the checks and the routes read it -----------------------------------

/// The lifecycle engine, once made (`server::hooks::core`; every route that waits makes it first).
fn engine(ctx: &Ctx) -> Option<Arc<lifecycle::Lifecycle>> {
    ctx.lifecycle.get().cloned()
}

/// The failure with its lines: the lifecycle's record, else `where`'s (which carries none).
pub fn failure(ctx: &Ctx) -> Option<BuildFailed> {
    if let Some(engine) = engine(ctx) {
        return engine.failure().map(|f| BuildFailed {
            generation: f.generation,
            service: f.service,
            lines: f.lines,
        });
    }
    let failed = ctx.dev.failure.lock().ok()?.clone()?;
    Some(BuildFailed {
        generation: failed.generation,
        service: failed.service,
        lines: Vec::new(),
    })
}

fn core_look(ctx: &Ctx) -> CoreLook {
    let (applied, down, building) = match engine(ctx) {
        Some(engine) => {
            let st = engine.st();
            (st.applied, st.down, st.building.is_some())
        }
        None => (ctx.dev.applied.load(Ordering::SeqCst), false, false),
    };
    CoreLook {
        failure: failure(ctx),
        applied,
        down,
        building,
        building_sync: building && ctx.dev.core.building_sync.load(Ordering::SeqCst),
        last_live: ctx.dev.core.last_live.lock_anyway().clone(),
    }
}

/// Whether an edit is live, over the lifecycle's state and the sync loop's.
pub async fn edit_live(ctx: &Ctx, generation: u64, bound_ms: u64) -> Map<String, Value> {
    let bound = Duration::from_millis(bound_ms);
    let look = || core_look(ctx);
    let said = match engine(ctx) {
        Some(engine) => live::edit_live(generation, bound, look, &engine.changed).await,
        None => live::edit_live(generation, bound, look, &ctx.dev.core.waiters).await,
    };
    said.fields()
}

// ---- the barrier's reads, the lifecycle's state ----------------------------------------------------------------

/// `this.wanted = Math.max(this.wanted, generation); if (autoBuild !== false) this.pump()`.
pub fn want(ctx: &Ctx, generation: u64) {
    if let Some(engine) = engine(ctx) {
        {
            let mut st = engine.st();
            st.wanted = st.wanted.max(generation);
        }
        engine.hooks.pump();
    }
}

pub fn applied(ctx: &Ctx) -> u64 {
    engine(ctx)
        .map(|engine| engine.applied())
        .unwrap_or(0)
        .max(ctx.dev.applied.load(Ordering::SeqCst))
}

pub fn down(ctx: &Ctx) -> bool {
    engine(ctx).is_some_and(|engine| engine.st().down)
}

pub fn building(ctx: &Ctx) -> bool {
    engine(ctx).is_some_and(|engine| engine.st().building.is_some())
}

/// The barrier's wait (`waiters`, at most 1 s): woken by the lifecycle's `wake`.
pub async fn changed(ctx: &Ctx, at_most: Duration) {
    let at_most = at_most.min(Duration::from_millis(1000));
    match engine(ctx) {
        Some(engine) => {
            let _ = tokio::time::timeout(at_most, engine.changed.notified()).await;
        }
        None => tokio::time::sleep(at_most.min(Duration::from_millis(50))).await,
    }
}

/// What the router has seen: the router follower's record when there is one; else, before the router has seen
/// anything, the live generation and no errors.
pub fn seen(ctx: &Ctx) -> Option<Value> {
    if let Some(seen) = ctx.dev.core.seen.lock_anyway().clone() {
        return seen();
    }
    Some(json!({ "generation": applied(ctx), "errors": [] }))
}

/// `lastLive`.
pub fn last_live(ctx: &Ctx) -> Option<Value> {
    ctx.dev
        .core
        .last_live
        .lock_anyway()
        .as_ref()
        .and_then(|live| serde_json::to_value(live).ok())
}

#[cfg(test)]
mod devmode_tests {
    use super::*;
    use crate::commands::sandbox_daemon::base::paths::Paths;

    // The router's handler over a real Ctx: with no dev plan given, `/dev {}` still reads the modes (the daemon
    // always has dev mode), and closing refuses it 423 first.
    #[tokio::test]
    async fn dev_reads_the_modes_with_no_dev_plan_and_is_refused_while_closing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(Paths::for_project(dir.path()).unwrap());
        let reply = dev(&ctx, serde_json::json!({}), None).await.unwrap();
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(reply.body.get("where").is_some());
        assert!(
            reply.body["production"]["byItself"].is_boolean(),
            "{}",
            reply.body
        );
        ctx.lock
            .send_replace(crate::commands::sandbox_daemon::types::LockState::Closing);
        let closing = dev(&ctx, serde_json::json!({}), None).await.unwrap();
        assert_eq!(
            (closing.status, closing.body["lock"].clone()),
            (423, Value::from("closing")),
            "{}",
            closing.body
        );
    }
}
