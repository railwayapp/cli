//! The lifecycle's hooks as the daemon gives them ([`CtxHooks`]), the lifecycle made for a daemon ([`core`]) and
//! what the rest of the daemon asks of it.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

use super::super::base::clock::{iso, now_ms};
use super::super::devmode::live::Outcome;
use super::super::lifecycle::*;
use super::super::stack::guard;
use super::super::types;
use super::Ctx;
use super::start::*;

/// The lifecycle of `ctx` (`Ctx::lifecycle`), made with [`CtxHooks`] the first time it is asked for.
pub fn core(ctx: &Arc<Ctx>) -> Arc<Lifecycle> {
    ctx.lifecycle
        .get_or_init(|| lifecycle_for(ctx, Arc::new(CtxHooks::new(ctx, daemon_docker()))))
        .clone()
}

/// The lifecycle of a daemon's [`Ctx`], acting through `hooks`: its workspace, sandbox and state directories.
pub fn lifecycle_for(ctx: &Arc<Ctx>, hooks: Arc<dyn Hooks>) -> Arc<Lifecycle> {
    let mut opts = Options::for_root(
        ctx.paths.project.clone(),
        ctx.sandbox.as_ref().map(|s| SandboxRef {
            id: s.id.clone(),
            name: s.name.clone(),
        }),
    );
    opts.state_dir = ctx.paths.work.clone();
    opts.quiet_dir = ctx.paths.quiet.clone();
    opts.fork = ctx.fork.lock().ok().and_then(|f| f.clone());
    opts.sealed_wait_ms = ctx.sealed_wait.as_millis() as u64;
    Lifecycle::new(opts, hooks)
}

/// `/state`'s `health`, said only while Docker's word is behind
/// the daemon's own probe after a thaw. Docker is asked at most once a second; once it has followed, nothing more is
/// said for that thaw.
pub async fn health_lag(ctx: &Arc<Ctx>) -> Option<Value> {
    let core = ctx.lifecycle.get()?.clone();
    let now = now_ms();
    let (probed, cached) = {
        let mut st = core.st();
        if st
            .thaw_probed
            .as_ref()
            .is_some_and(|(at, _)| now - at > 120_000)
        {
            st.thaw_probed = None;
        }
        let probed = st
            .thaw_probed
            .clone()
            .filter(|(_, names)| !names.is_empty())?;
        let cached = st
            .lag_read
            .clone()
            .filter(|(at, _)| now - at < 1000)
            .map(|(_, pending)| pending);
        (probed, cached)
    };
    let pending = match cached {
        Some(pending) => pending,
        None => {
            let pending = core.hooks.health_behind(&probed.1).await?;
            core.st().lag_read = Some((now_ms(), pending.clone()));
            pending
        }
    };
    if pending.is_empty() {
        let mut st = core.st();
        if st.thaw_probed.as_ref() == Some(&probed) {
            st.thaw_probed = None;
        }
        st.lag_read = None;
        return None;
    }
    super::super::state::health_lag(probed.0, &pending)
}

/// `/state`'s guard is the kernel's table as read now (kept for
/// 1 s), the daemon's own last install beside it as `installed`; with no table read, the own record and `readFailed`.
/// `None` when the daemon has no guard record yet.
pub async fn guard_now(ctx: &Arc<Ctx>) -> Option<Value> {
    let core = ctx.lifecycle.get()?.clone();
    let own = core.guard.get()?.said()?;
    let own_json = guard::said_json(&own);
    let now = now_ms();
    let cached = core
        .table_read
        .lock()
        .ok()
        .and_then(|kept| kept.clone())
        .filter(|(at, _)| now - at < 1000);
    let read = match cached {
        Some((_, read)) => read,
        None => {
            let read =
                guard::read_guard(guard::host_resolv_conf().as_deref(), &guard::real_run()).await;
            if let Ok(mut kept) = core.table_read.lock() {
                *kept = Some((now, read.clone()));
            }
            read
        }
    };
    let Value::Object(own_map) = own_json else {
        return None;
    };
    let mut out = Obj::new();
    for (key, value) in &own_map {
        if key != "state" && key != "detail" && key != "at" {
            out.insert(key.clone(), value.clone());
        }
    }
    out.insert("state".into(), json!(read.state));
    out.insert("detail".into(), json!(read.detail));
    out.insert("at".into(), json!(iso(now)));
    out.insert("read".into(), json!(true));
    let mut installed = Obj::new();
    if let Some(state) = own_map.get("state") {
        installed.insert("state".into(), state.clone());
    }
    installed.insert(
        "detail".into(),
        own_map.get("detail").cloned().unwrap_or(Value::Null),
    );
    installed.insert(
        "at".into(),
        own_map.get("at").cloned().unwrap_or(Value::Null),
    );
    out.insert("installed".into(), Value::Object(installed));
    Some(Value::Object(out))
}

/// For the apply in hand to say each time
/// one service of its generation is ready (every replica new, running and healthy; or left as it was): requests held
/// for that service go. Down after a seal, the service counts as up again.
pub fn service_ready(ctx: &Arc<Ctx>, service: &str) {
    let core = core(ctx);
    core.pull();
    let building = {
        let mut st = core.st();
        let building = st.building;
        if building.is_some() && st.down {
            st.up_again.insert(service.to_string());
        }
        building
    };
    if let Some(generation) = building {
        super::super::state::set_ready_at(&ctx.status, service, generation);
    }
    // Published before the held requests go: the router
    // labels the first answers of the service's new replicas with this generation, not the one before.
    super::super::router_log::publish_now(&ctx.status);
    core.wake();
}

/// For up.rs: a `/plan/up` bring-up began. `/state` says `awaitingUp` and `notReady`, and `/wait` and `/run` answer
/// 503 with the reason, until [`bring_up_ended`].
pub fn bring_up_began(ctx: &Arc<Ctx>) {
    core(ctx).own_up_began();
}

/// For up.rs: the bring-up ended. Failed: `/state.bringUpFailed`
/// carries the reason and `/wait` and `/run` are refused with it until the next bring-up begins.
pub fn bring_up_ended(ctx: &Arc<Ctx>, ok: bool, reason: Option<&str>) {
    core(ctx).callers_up(ok, reason);
    // The plan in use, taken again after an up that went well: without it a sandbox whose engine started before its
    // own up has no /state.plan at ready.
    if ok
        && let Ok((_, Some(in_use))) =
            super::super::plan::take_plan(&ctx.paths.state, types::PlanHow::Start)
    {
        *ctx.plan_in_use.lock_anyway() = Some(in_use);
    }
    // Whatever was applied, the dev containers may be others now: followed, listed and their addresses known
    // before the first edit.
    refollow_soon(ctx);
}

/// `forgetDevContainers()` then `armDev()`, off the caller's path.
pub(crate) fn refollow_soon(ctx: &Arc<Ctx>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let ctx = ctx.clone();
        handle.spawn(async move {
            super::super::devmode::docker_sync::refollow_dev(&ctx.dev, true).await;
        });
    }
}

/// The `docker` the daemon's lifecycle drives: the machine's own, except in the unit tests, where every test that
/// goes through [`core`] gets an inert one (each command answers 0 with nothing printed). No test may reach the
/// machine's Docker or name one of its Compose projects, even by accident.
fn daemon_docker() -> super::super::docker::DockerRun {
    #[cfg(test)]
    {
        Arc::new(|_args: Vec<String>| {
            Box::pin(async {
                super::super::docker::RunOut {
                    status: 0,
                    ..Default::default()
                }
            })
        })
    }
    #[cfg(not(test))]
    {
        super::super::docker::real_docker()
    }
}

/// `/wait` and `/run` while a caller's bring-up is awaited: 503 with `awaitingUp: true`, or `bringUpFailed`.
pub fn awaiting_reply(ctx: &Arc<Ctx>) -> Option<super::super::base::reply::Reply> {
    let core = core(ctx);
    // Stopped by `/down` is asked first.
    let refused = core.stopped_gate().or_else(|| core.awaiting_gate())?;
    Some(super::super::base::reply::Reply::new(
        refused.status,
        refused.body,
    ))
}

/// The hooks a daemon has before the other packages hand theirs: the generation as devmode counts it, the
/// counted session from `W/alive.pid`, the idle timeout from the seed. Everything else is the default for an
/// absent option.
pub(in crate::commands::sandbox_daemon::server) struct CtxHooks {
    ctx: std::sync::Weak<Ctx>,
    /// Every `docker` command (a test gives its own).
    docker: super::super::docker::DockerRun,
    /// The Compose project: the workspace directory's name, slugified.
    slug: String,
    /// What was seen under the host's server at the last lookings (`hostSeen`).
    host_seen: Mutex<hosts::HostSeen>,
    /// The agents' registered tool servers, read every 15 s at most (`serversRead`).
    servers_read: Mutex<Option<(i64, Vec<Vec<String>>)>>,
    /// When each turn without a time of its own was first seen in flight (`turnSeen`).
    turn_seen: hosts::TurnSeen,
    /// `/state`'s orphaned turns, looked at every 15 s at most (`homeLooked`).
    home_looked: Mutex<Option<(i64, Vec<String>)>>,
}

impl CtxHooks {
    pub fn new(ctx: &Arc<Ctx>, docker: super::super::docker::DockerRun) -> Self {
        let slug = ctx
            .paths
            .project
            .file_name()
            .map(|name| super::super::base::slug::slugify(&name.to_string_lossy()))
            .unwrap_or_default();
        Self {
            ctx: Arc::downgrade(ctx),
            docker,
            slug,
            host_seen: Mutex::new(Default::default()),
            servers_read: Mutex::new(None),
            turn_seen: Mutex::new(Default::default()),
            home_looked: Mutex::new(None),
        }
    }

    /// The services of the plan last applied (`S/applied-plan.json`), as JSON.
    fn applied_services(&self) -> Vec<Value> {
        let Some(ctx) = self.ctx.upgrade() else {
            return vec![];
        };
        let read: Option<Value> = match ctx.applied_plan.file_plan() {
            Some(Ok(plan)) => serde_json::to_value(&*plan).ok(),
            _ => crate::commands::sandbox_daemon::base::file::read_json(
                &ctx.paths
                    .state
                    .join(super::super::plan::APPLIED_DOCUMENT_FILE),
            ),
        };
        read.as_ref()
            .and_then(|plan| plan.get("services"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// `takeStores`: the plan's mounts (`hostPath`s) and Docker's volumes, as the client takes them under a seal.
    fn take_stores(&self) -> Vec<String> {
        let services = self.applied_services();
        let paths = services.iter().flat_map(|service| {
            service
                .get("volumes")
                .and_then(Value::as_array)
                .map(|volumes| {
                    volumes
                        .iter()
                        .filter_map(|v| {
                            v.get("hostPath")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        super::super::git::take_stores(paths.collect::<Vec<_>>())
    }

    /// The seal's take as git.rs's type (the same JSON).
    fn git_take(take: &seal::Take) -> Result<super::super::git::Take, LifecycleError> {
        serde_json::to_value(take)
            .and_then(serde_json::from_value)
            .map_err(|error| error.to_string().into())
    }

    /// The Compose project the workload runs as: the slug of the plan last applied, and the workspace directory's
    /// slug only when no plan was ever applied. The directory's slug
    /// stays what names the `/work/<slug>` trees a take vouches for.
    fn project(&self) -> String {
        match self.ctx.upgrade() {
            Some(ctx) => plan_project(&ctx),
            None => self.slug.clone(),
        }
    }

    /// This sandbox's id for a take: `None` outside a sandbox (a take is only in a sandbox), `Err` with the
    /// reason in a workspace laid out as a sandbox's whose id is not known.
    fn sandbox_id(&self) -> Option<Result<String, LifecycleError>> {
        let ctx = self.ctx.upgrade()?;
        match ctx
            .sandbox
            .as_ref()
            .map(|s| s.id.clone())
            .or_else(|| identity::sandbox_id_for(&ctx.paths.project))
        {
            Some(id) => Some(Ok(id)),
            None if identity::looks_like_sandbox(&ctx.paths.project) => {
                Some(Err(identity::SANDBOX_ID_UNKNOWN.into()))
            }
            None => None,
        }
    }

    /// The services of the plan last applied: `(key, is a database, mounts a volume)`.
    fn plan_services(&self) -> Vec<(String, bool, bool)> {
        self.applied_services()
            .iter()
            .filter_map(|service| {
                let key = service.get("key")?.as_str()?.to_string();
                let database = service.get("kind").and_then(Value::as_str) == Some("database");
                let volumes = service
                    .get("volumes")
                    .and_then(Value::as_array)
                    .is_some_and(|v| !v.is_empty());
                Some((key, database, volumes))
            })
            .collect()
    }

    /// The services of the plan last applied, started by the daemon's own apply (`restartServices`, and
    /// `startCopy`): `same_data` says why the data is the one they ran on. No plan applied: the start cannot
    /// be made, and says so; the lifecycle keeps the workspace down and tries again by itself.
    async fn start_applied(&self, same_data: &str) -> Option<Result<Outcome, LifecycleError>> {
        let ctx = self.ctx.upgrade()?;
        let Some(bring_ups) = super::super::up::bring_ups_for(&ctx.paths.state) else {
            return Some(Ok(Outcome {
                ok: false,
                lines: Some(vec![
                    "this daemon has no stack to start the services with".into(),
                ]),
                ..Default::default()
            }));
        };
        // A start again is an apply, and every apply loads afresh: the Railway file's plan when it is
        // the truth (wire::file_plan, evaluated again when anything it reads changed), else the environment's snapshot
        // planned again (`.railway/local.env` and `state.json` read again: up.rs `plan_again_from_snapshot`), else the
        // plan handed in, as it was.
        let again = if ctx.applied_plan.file_plan().is_none() {
            super::super::up::plan_again_from_snapshot(&bring_ups, &ctx.paths.project).await
        } else {
            None
        };
        let (plan, options) = match again {
            Some(Ok((plan, options))) => (plan, options),
            Some(Err(error)) => {
                return Some(Ok(Outcome {
                    ok: false,
                    lines: Some(vec![error]),
                    ..Default::default()
                }));
            }
            None => {
                let plan = match ctx.applied_plan.plan_document() {
                    Ok(Some(plan)) => plan,
                    Ok(None) => {
                        return Some(Ok(Outcome {
                            ok: false,
                            lines: Some(vec![
                            "no plan has been applied in this workspace: there is nothing to start"
                                .into(),
                        ]),
                            ..Default::default()
                        }));
                    }
                    Err(error) => {
                        return Some(Ok(Outcome {
                            ok: false,
                            lines: Some(vec![error]),
                            ..Default::default()
                        }));
                    }
                };
                // The file's options when the file is the truth (wire::file_options, railway_file.rs's one rule), else the last `up`'s.
                let options = ctx.applied_plan.file_options().unwrap_or_else(|| {
                    super::super::plan::read_applied_up(&ctx.paths.state)
                        .map(|applied| applied.options)
                        .unwrap_or_default()
                });
                (plan, options)
            }
        };
        let request = super::super::up::BringUpRequest {
            plan,
            options,
            same_data: Some(same_data.into()),
            reapply: true,
        };
        let mut done = match bring_ups.start(request).await {
            super::super::up::Started::Job { done, .. } => done,
            super::super::up::Started::Busy(_) => {
                return Some(Ok(Outcome {
                    ok: false,
                    lines: Some(vec!["a bring-up of another plan is in hand".into()]),
                    ..Default::default()
                }));
            }
        };
        // The watch ends only when its sender goes, which is when the bring-up ended too.
        let _ = done.wait_for(|ended| *ended).await;
        let job = bring_ups.last().await;
        Some(Ok(match job {
            Some(job) if job.state == super::super::up::JobState::Done => Outcome::ok(),
            Some(job) => {
                let failure = job.failure.unwrap_or_else(|| super::super::up::Failure {
                    step: job.step.clone(),
                    service: None,
                    reason: "the bring-up did not end well".into(),
                    lines: vec![],
                });
                let mut lines = vec![failure.reason];
                lines.extend(failure.lines);
                Outcome {
                    ok: false,
                    service: failure.service,
                    lines: Some(lines),
                    ..Default::default()
                }
            }
            None => Outcome {
                ok: false,
                lines: Some(vec!["the bring-up left no record".into()]),
                ..Default::default()
            },
        }))
    }
}

#[async_trait]
impl Hooks for CtxHooks {
    /// The watcher's flush (devmode), the generation as it stands without one.
    async fn flush(&self) -> Option<u64> {
        let ctx = self.ctx.upgrade()?;
        Some(super::super::devmode::flush(&ctx.dev).await)
    }
    /// The builder's abort (wire/builder.rs).
    fn abort_build(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            super::super::devmode::builder::abort(&ctx.dev);
        }
    }
    /// A start after a seal counts one build: the builder's count.
    fn count_build(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            super::super::devmode::builder::count_build(&ctx.dev);
        }
    }
    /// The builder's pump (wire/builder.rs).
    fn pump(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            super::super::devmode::builder::pump(&ctx.dev);
        }
    }
    /// `pauseProduction` (wire/production.rs): a seal or a hold waits for the background build.
    fn pause_production(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            super::super::checks::production::pause(&ctx.checks);
        }
    }
    fn restarts_said(&self) -> Option<Value> {
        let ctx = self.ctx.upgrade()?;
        let said = ctx.supervisor()?.restarts_said();
        (!said.is_empty())
            .then(|| serde_json::to_value(said).ok())
            .flatten()
    }
    /// The services the restart supervisor has not started; none without one.
    fn not_started(&self) -> Vec<Value> {
        self.ctx
            .upgrade()
            .and_then(|ctx| ctx.supervisor())
            .map(|supervisor| {
                supervisor
                    .not_started()
                    .iter()
                    .filter_map(|row| serde_json::to_value(row).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn counts(&self) -> Option<Counts> {
        use std::sync::atomic::Ordering;
        let ctx = self.ctx.upgrade()?;
        Some(Counts {
            in_flight: ctx.in_flight.load(Ordering::SeqCst),
            runs_in_flight: ctx.runs_in_flight.load(Ordering::SeqCst),
            answering_now: ctx.answering_now.load(Ordering::SeqCst),
            generation: ctx.dev.generation.load(Ordering::SeqCst),
            applied: ctx.dev.applied.load(Ordering::SeqCst),
        })
    }
    fn publish(&self, said: &Published) {
        use std::sync::atomic::Ordering;
        let Some(ctx) = self.ctx.upgrade() else {
            return;
        };
        let lock = said.lock;
        ctx.lock.send_if_modified(|now| {
            let changed = *now != lock;
            *now = lock;
            changed
        });
        if let Ok(mut step) = ctx.step.lock() {
            *step = said.step.clone();
        }
        ctx.dev
            .generation
            .fetch_max(said.generation, Ordering::SeqCst);
        ctx.dev.applied.fetch_max(said.applied, Ordering::SeqCst);
        if let Ok(mut failure) = ctx.dev.failure.lock() {
            *failure = said.failure.clone();
        }
        if let Ok(mut awaiting) = ctx.awaiting_up.lock() {
            *awaiting = said.awaiting_up.clone();
        }
        if let (Ok(mut running), Some(session)) = (ctx.session_running.lock(), self.session()) {
            *running = Some(session.running);
        }
    }
    fn where_value(&self) -> Option<Value> {
        let ctx = self.ctx.upgrade()?;
        Some(serde_json::to_value(ctx.where_()).unwrap_or(Value::Null))
    }
    fn write_held_replies(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            ctx.replies.write_held();
        }
    }
    fn session(&self) -> Option<SessionInfo> {
        let ctx = self.ctx.upgrade()?;
        let here = ctx.sandbox.as_ref()?;
        let ended = crate::commands::sandbox_daemon::base::file::read_json::<Value>(
            &ctx.paths.state.join(lifetime::ALIVE_ENDED_FILE),
        )
        .and_then(|v| {
            Some((
                v.get("at")?.as_str()?.to_string(),
                v.get("why")?.as_str()?.to_string(),
            ))
        });
        Some(SessionInfo {
            running: lifetime::alive_running(&ctx.paths.state, &here.id),
            ended,
        })
    }
    /// The sandbox's idle limit, from its seed record.
    fn idle_timeout_minutes(&self) -> Option<u64> {
        lifetime::seed_idle_minutes(&self.ctx.upgrade()?.paths.project)
    }
    /// Ready, step 2: the guard, installed and read back from the kernel, into the daemon's
    /// one guard record. `open` (switched off by the user) does not make a copy ready.
    async fn install_guard(&self) -> Option<Result<StepResult, LifecycleError>> {
        let ctx = self.ctx.upgrade()?;
        let verify = guard_verify(&ctx.paths.state);
        let asked = match ctx
            .lifecycle
            .get()
            .and_then(|core| core.guard.get().cloned())
        {
            Some(record) => record.again(Some(verify)).await,
            None => verify().await,
        };
        Some(Ok(match asked {
            Ok(state) if state.state == "open" => StepResult {
                ok: false,
                detail: Some(state.detail),
            },
            Ok(state) => StepResult {
                ok: true,
                detail: Some(state.detail),
            },
            Err(error) => StepResult {
                ok: false,
                detail: Some(error),
            },
        }))
    }
    /// Ready, step 8: a project planned with an environment has that environment's facts
    /// (`S/environment.json`) at hand.
    fn have_variables(&self) -> Option<bool> {
        let ctx = self.ctx.upgrade()?;
        let planned_with: bool = crate::commands::sandbox_daemon::base::file::read_json::<Value>(
            &ctx.paths.state.join("state.json"),
        )
        .and_then(|state| state.get("environment").cloned())
        .is_some_and(|env| !matches!(env, Value::Null | Value::Bool(false)) && env != json!(""));
        Some(
            !planned_with
                || ctx
                    .paths
                    .state
                    .join(super::super::plan::snapshot::SNAPSHOT_FILE)
                    .exists(),
        )
    }
    /// Seal: every container of the project but the engine's own router, stopped and removed.
    async fn stop_services(&self) -> Option<Result<StopResult, LifecycleError>> {
        let ctx = self.ctx.upgrade()?;
        let file = ctx
            .paths
            .state
            .join("compose.json")
            .to_string_lossy()
            .to_string();
        let compose =
            super::super::docker::Compose::with_run(self.project(), file, self.docker.clone());
        let stopped = compose
            .remove_all_but(super::super::compose::ROUTER_KEY)
            .await;
        Some(Ok(if stopped.ok {
            StopResult {
                ok: true,
                ..Default::default()
            }
        } else {
            StopResult {
                ok: false,
                container: Some(stopped.container.unwrap_or_else(|| "a container".into())),
                detail: stopped.detail,
            }
        }))
    }
    fn can_freeze(&self) -> bool {
        true
    }
    /// The freezing seal: a store is a database service or the engine's bucket storage, by the plan
    /// last applied; a service that is not a store and mounts a volume makes the whole seal a stop.
    async fn freeze_services(&self) -> Result<FreezeResult, LifecycleError> {
        let services = self.plan_services();
        let is_store = |key: &str| {
            key == super::super::compose::STORAGE_KEY
                || services
                    .iter()
                    .any(|(k, database, _)| k == key && *database)
        };
        let has_volume = |key: &str| {
            services
                .iter()
                .any(|(k, database, volumes)| k == key && !*database && *volumes)
        };
        let frozen = super::super::docker::freeze_workload(
            &self.docker,
            &self.project(),
            super::super::compose::ROUTER_KEY,
            is_store,
            has_volume,
        )
        .await;
        Ok(FreezeResult {
            ok: frozen.ok,
            frozen: frozen.frozen,
            durable: frozen.durable,
            not_durable: frozen.not_durable.unwrap_or_default(),
            container: frozen.container,
            detail: frozen.detail,
            ms: frozen.ms.and_then(|ms| serde_json::to_value(ms).ok()),
        })
    }
    async fn thaw_services(&self) -> Option<Result<ThawResult, LifecycleError>> {
        let thawed = super::super::docker::thaw_workload(
            &self.docker,
            &self.project(),
            super::super::compose::ROUTER_KEY,
        )
        .await;
        Some(Ok(ThawResult {
            ok: thawed.ok,
            missing: thawed.missing,
            detail: thawed.detail,
        }))
    }
    /// After a thaw the services stay down until Docker's health is back.
    fn can_heal(&self) -> bool {
        true
    }
    /// Of `names`, those Docker does not yet say healthy.
    async fn health_behind(&self, names: &[String]) -> Option<Vec<String>> {
        Some(super::super::docker::health_behind(&self.docker, names).await)
    }
    /// Every workload container healthy again (the router aside; at most 60 s, asked every 250 ms), each one's own
    /// check run at once.
    async fn health_back(&self) -> Result<Outcome, LifecycleError> {
        let run = self.docker.clone();
        let check: super::super::docker::CheckFn = Arc::new(move |name: String| {
            let run = run.clone();
            Box::pin(async move { super::super::docker::own_check_passes(&run, &name).await })
        });
        let back = super::super::docker::health_back(
            &self.docker,
            &self.project(),
            super::super::compose::ROUTER_KEY,
            60_000,
            250,
            check,
        )
        .await;
        let mut extra = Obj::new();
        extra.insert("ms".into(), json!(back.ms));
        Ok(Outcome {
            ok: back.ok,
            lines: back.lines,
            checked: back.checked,
            extra,
            ..Outcome::ok()
        })
    }
    /// A sealing take's manifest, by the client's own shell (`writeTake`; only in a sandbox).
    async fn write_take(
        &self,
        take: &seal::Take,
        _frozen: bool,
    ) -> Option<Result<Value, LifecycleError>> {
        let sandbox = match self.sandbox_id()? {
            Ok(id) => id,
            Err(why) => return Some(Err(why)),
        };
        let take = match Self::git_take(take) {
            Ok(take) => take,
            Err(error) => return Some(Err(error)),
        };
        let written =
            super::super::git::write_take(&sandbox, &self.slug, &take, &self.take_stores()).await;
        Some(serde_json::to_value(written).map_err(|error| error.to_string().into()))
    }
    /// The source's after-check of a take (`checkTake`; only in a sandbox).
    async fn check_take(&self, take: &seal::Take) -> Option<Result<TakeChecked, LifecycleError>> {
        if let Err(why) = self.sandbox_id()? {
            return Some(Err(why));
        }
        let take = match Self::git_take(take) {
            Ok(take) => take,
            Err(error) => return Some(Err(error)),
        };
        let checked = super::super::git::check_take(&self.slug, &take, &self.take_stores()).await;
        let reply = match serde_json::to_value(&checked) {
            Ok(Value::Object(reply)) => reply,
            _ => Obj::new(),
        };
        Some(Ok(TakeChecked {
            ok: checked.ok,
            said: checked.said,
            why: checked.why,
            ms: checked.ms,
            reply,
        }))
    }
    /// Ready, step 1: whatever workload container the copied disk holds is removed, never started.
    async fn remove_containers(&self) -> Option<Result<StepResult, LifecycleError>> {
        // The production set first: found by its label, whatever daemon left it. Bounded as the rest of the step.
        let ctx = self.ctx.upgrade();
        if let Some(ctx) = &ctx
            && tokio::time::timeout(
                STEP1_BOUND,
                super::super::checks::daemon::down_left(&ctx.checks, &self.docker),
            )
            .await
            .is_err()
        {
            eprintln!(
                "railway stack serve: ready step 1: the production set's removal did not end in {} s: going on with the workload",
                STEP1_BOUND.as_secs()
            );
        }
        let weak = self.ctx.clone();
        let note = move |tries: u32, said: String| {
            let Some(core) = weak.upgrade().and_then(|ctx| ctx.lifecycle.get().cloned()) else {
                return;
            };
            if let Some(step) = core.st().step.as_mut().filter(|s| s.n == 1) {
                step.tries = Some(tries);
                step.said = Some(said);
            }
            core.wake();
        };
        Some(Ok(remove_workload(
            &self.docker,
            &self.project(),
            STEP1_BOUND,
            STEP1_TRIES,
            &note,
        )
        .await))
    }
    /// After a settle: the record's own answer is forgotten; a production set of an older generation is taken down.
    fn forget_check(&self) {
        if let Some(ctx) = self.ctx.upgrade() {
            super::super::checks::daemon::settled(&ctx.checks);
        }
    }
    async fn end_beside(&self) -> bool {
        match self.ctx.upgrade() {
            Some(ctx) => super::super::checks::daemon::end_for_seal(&ctx.checks).await,
            None => false,
        }
    }
    /// git.rs's snapshot of the work in progress, off the runtime's threads.
    async fn take_snapshot(&self) -> Value {
        let Some(ctx) = self.ctx.upgrade() else {
            return json!({ "branch": "", "leftOut": [], "dropped": [], "branches": [], "error": "the daemon is gone" });
        };
        let (root, state_dir) = (ctx.paths.project.clone(), ctx.paths.work.clone());
        let generation = ctx.dev.generation.load(std::sync::atomic::Ordering::SeqCst);
        let taken = tokio::task::spawn_blocking(move || {
            let mut options = super::super::git::SnapshotOptions::new(&state_dir);
            options.generation = Some(generation);
            super::super::git::take_snapshot(&root, &options)
        })
        .await
        .unwrap_or_else(|error| super::super::git::SnapshotResult {
            error: Some(error.to_string()),
            ..Default::default()
        });
        // `SnapshotResult & { generation }`: labelled with the generation it was taken at (`takeSnapshot`).
        let mut said = serde_json::to_value(taken).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut said {
            map.insert("generation".into(), json!(generation));
        }
        said
    }

    /// Unseal: the services of the plan last applied started again (`restartServices`: the daemon's apply with
    /// `same_data: "sealed and unsealed"`). No plan applied: the start cannot be made, and says so; the
    /// lifecycle keeps the workspace down and tries again by itself.
    async fn restart_services(&self) -> Option<Result<Outcome, LifecycleError>> {
        self.start_applied("sealed and unsealed").await
    }

    /// `/fork-ready`'s start (`startCopy`): the same apply as after a stopping seal, told that the data is a copy
    /// of data these services already ran on.
    async fn start_copy(&self) -> Option<Result<Outcome, LifecycleError>> {
        self.start_applied("a copy of the source's data").await
    }

    /// `/down`'s account: the services that have a container now, the engine's router aside. A
    /// listing that failed is not known: `None`, the reply names none (never "none ran").
    async fn running_services(&self) -> Option<Vec<String>> {
        let rows = super::super::docker::containers_listed(&self.docker, &self.project()).await?;
        Some(
            rows.into_iter()
                .map(|row| row.service)
                .filter(|service| service != super::super::compose::ROUTER_KEY)
                .collect(),
        )
    }

    /// `/fork-ready`, first of all: this fork's own disk against the manifest its source wrote under the take's
    /// seal (`checkCopy`; only in a sandbox).
    async fn check_copy(&self, take: &seal::Take) -> Option<Result<TakeChecked, LifecycleError>> {
        if let Err(why) = self.sandbox_id()? {
            return Some(Err(why));
        }
        let take = match Self::git_take(take) {
            Ok(take) => take,
            Err(error) => return Some(Err(error)),
        };
        let checked = super::super::git::check_copy(&take).await;
        let reply = match serde_json::to_value(&checked) {
            Ok(Value::Object(reply)) => reply,
            _ => Obj::new(),
        };
        Some(Ok(TakeChecked {
            ok: checked.ok,
            said: checked.said,
            why: checked.why,
            ms: checked.ms,
            reply,
        }))
    }

    /// `/fork-ready`'s `spareDomains`: this fork's spares in place of its source's (hosted.rs).
    fn set_spares(&self, spares: &[String]) -> Result<(), LifecycleError> {
        match self.ctx.upgrade() {
            Some(ctx) => fork::set_spares(&ctx.paths, spares).map_err(LifecycleError::from),
            None => Ok(()),
        }
    }

    /// `/fork-ready`: this sandbox's own addresses into the plan it holds (`setAddresses`; hosted.rs).
    async fn set_addresses(
        &self,
        domains: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Option<Result<Addresses, LifecycleError>> {
        let ctx = self.ctx.upgrade()?;
        set_addresses(&ctx, domains)
            .await
            .map(|set| set.map_err(LifecycleError::from))
    }

    /// Work under the registered host's server, and a turn in flight in a host whose server
    /// runs here.
    fn host_work(&self, now: i64) -> Vec<String> {
        let Some(ctx) = self.ctx.upgrade() else {
            return vec![];
        };
        let Some(host) = ctx.lifecycle.get().and_then(|core| core.host()) else {
            return vec![];
        };
        let Some(home) = dirs::home_dir() else {
            return vec![];
        };
        let table = hosts::process_table();
        let servers = {
            let mut read = self.servers_read.lock_anyway();
            if read
                .as_ref()
                .is_none_or(|(at, _)| now - at >= 15_000 || now < *at)
            {
                *read = Some((
                    now,
                    hosts::tool_servers(&home, std::slice::from_ref(&ctx.paths.project)),
                ));
            }
            read.as_ref().map(|(_, s)| s.clone()).unwrap_or_default()
        };
        let registered = hosts::Registered {
            pid: host.get("pid").and_then(Value::as_i64).unwrap_or(0),
            providers: host
                .get("providers")
                .and_then(Value::as_array)
                .map(|p| {
                    p.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            servers,
        };
        let mut seen = self.host_seen.lock_anyway();
        let (mut work, next) = hosts::host_work_of(&table, &registered, &seen, now);
        *seen = next;
        drop(seen);
        let procs: Vec<hosts::Proc> = table
            .iter()
            .map(|r| hosts::Proc {
                pid: r.pid,
                command: r.command.clone(),
            })
            .collect();
        work.extend(hosts::turns_in_flight(
            &procs,
            &home,
            &hosts::hosts(),
            now,
            &self.turn_seen,
        ));
        work
    }
    /// The turns in flight as a save is taken (`recordTurnsAtSave`).
    fn record_turns_at_save(&self, sandbox_id: &str) {
        let (Some(ctx), Some(home)) = (self.ctx.upgrade(), dirs::home_dir()) else {
            return;
        };
        hosts::record_turns_at_save(
            &ctx.paths.work,
            sandbox_id,
            &home,
            &hosts::hosts(),
            now_ms(),
        );
    }
    /// In a sandbox, `/state.orphanedTurns`: turns a host's state shows in flight with no server of that host running
    /// (`homeState`, every 15 s at most).
    fn state_extra(&self) -> Obj {
        let mut out = Obj::new();
        let Some(ctx) = self.ctx.upgrade() else {
            return out;
        };
        if ctx.sandbox.is_none()
            && identity::looks_like_sandbox(&ctx.paths.project)
            && identity::sandbox_id_for(&ctx.paths.project).is_none()
        {
            out.insert(
                "sandboxIdUnknown".into(),
                json!(identity::SANDBOX_ID_UNKNOWN),
            );
        }
        let (Some(_), Some(home)) = (ctx.sandbox.as_ref(), sandbox_home()) else {
            return out;
        };
        let now = now_ms();
        let mut looked = self.home_looked.lock_anyway();
        if looked.as_ref().is_none_or(|(at, _)| now - at >= 15_000) {
            let ended = hosts::turns_ended_on_source(&ctx.paths.work);
            let table: Vec<hosts::Proc> = hosts::process_table()
                .into_iter()
                .map(|r| hosts::Proc {
                    pid: r.pid,
                    command: r.command,
                })
                .collect();
            *looked = Some((
                now,
                hosts::turns_without_server(&table, &home, &hosts::hosts(), now, &ended),
            ));
        }
        if let Some((_, orphaned)) = looked.as_ref().filter(|(_, o)| !o.is_empty()) {
            out.insert("orphanedTurns".into(), json!(orphaned));
        }
        out
    }
    /// What the last teardown prepare on this disk did.
    fn teardown(&self) -> Option<Value> {
        teardown::teardown_state(&self.ctx.upgrade()?.paths.project)
    }

    /// Ready, step 0, and the daemon's start: a forked disk settled as this sandbox's.
    fn settle_copy(&self, sandbox_id: &str) -> Result<Settled, LifecycleError> {
        let ctx = self.ctx.upgrade().ok_or("the daemon is gone")?;
        // A fork's disk carries its source's word on bad services (`S/unhealthy.json`): not this sandbox's. The
        // refresher makes it again from this sandbox's own listings.
        let _ = std::fs::remove_file(ctx.paths.state.join(super::super::names::UNHEALTHY_FILE));
        settle::settle_copy(&ctx.paths.work, sandbox_id, sandbox_home().as_deref())
            .map_err(|error| error.to_string().into())
    }
}

/// The daemon's own seams.
pub fn deps_of(ctx: &Arc<Ctx>) -> hold::HoldDeps {
    let (a, b, c, d) = (
        Arc::downgrade(ctx),
        Arc::downgrade(ctx),
        Arc::downgrade(ctx),
        Arc::downgrade(ctx),
    );
    let p = Arc::downgrade(ctx);
    hold::HoldDeps {
        flush: Box::new(move || {
            let ctx = a.upgrade();
            Box::pin(async move {
                match ctx {
                    Some(ctx) => super::super::devmode::flush(&ctx.dev).await,
                    None => 0,
                }
            })
        }),
        live: Box::new(move |service| {
            b.upgrade()
                .map(|ctx| super::super::state::live_of(&ctx.status, service))
                .unwrap_or(0)
        }),
        generation: Arc::new(move || {
            c.upgrade()
                .map(|ctx| ctx.dev.generation.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(0)
        }),
        rebuilds: Box::new(move || {
            let ctx = d.upgrade()?;
            ctx.applied_plan.plan_cached()?;
            Some(
                crate::commands::sandbox_daemon::devmode::rebuilds::rebuilds(
                    &ctx.dev,
                    &super::super::devmode::builder::pending_paths(&ctx.dev),
                ),
            )
        }),
        bound: Duration::from_millis(hold::HOLD_BOUND_MS),
        published: Box::new(move || {
            if let Some(ctx) = p.upgrade() {
                super::super::router_log::publish_now(&ctx.status);
            }
        }),
    }
}

/// The public addresses the plan in use was made with, as `/plan` last handed it over.
pub fn in_use_domains(ctx: &Ctx) -> Option<std::collections::BTreeMap<String, String>> {
    ctx.plan_in_use
        .lock_anyway()
        .as_ref()
        .and_then(|p| p.options.public_domains.clone())
}

/// `/fork-ready`'s addresses step (lifecycle/fork.rs `set_addresses`) with what it needs from this engine: the plan
/// in use's addresses, and the plan taken up by the route that takes it (the Railway file's, or the plan document).
pub async fn set_addresses(
    ctx: &Arc<Ctx>,
    domains: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<Result<Addresses, String>> {
    let take_plan = |from_file: bool| async move {
        if from_file {
            match super::routes::take_file_plan(ctx) {
                Ok(()) => super::super::base::reply::Reply::ok(json!({ "ok": true })),
                Err(error) => super::super::base::reply::Reply::new(
                    500,
                    json!({ "ok": false, "error": error }),
                ),
            }
        } else {
            super::routes::plan(ctx, false).await
        }
    };
    fork::set_addresses(
        &ctx.paths,
        &ctx.applied_plan,
        in_use_domains(ctx),
        domains,
        take_plan,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::super::super::types::LockState;
    use super::super::testing;
    use super::*;

    // The supervisor's gate: nothing is restarted while a bring-up is in hand.
    #[tokio::test]
    async fn the_supervisor_waits_while_a_bring_up_or_a_build_is_in_hand() {
        let (_dir, ctx) = crate::commands::sandbox_daemon::server::testing::ctx();
        let core = core(&ctx);
        assert!(no_apply_in_hand(&core));
        bring_up_began(&ctx);
        assert!(!no_apply_in_hand(&core), "a /plan/up bring-up in hand");
        bring_up_ended(&ctx, false, Some("compose failed"));
        assert!(
            no_apply_in_hand(&core),
            "it ended (failed): nothing in hand"
        );
        core.st().building = Some(2);
        assert!(!no_apply_in_hand(&core), "a generation being built");
    }

    fn workload_docker(
        rm: fn() -> futures_util::future::BoxFuture<'static, super::super::super::docker::RunOut>,
    ) -> super::super::super::docker::DockerRun {
        Arc::new(move |args: Vec<String>| {
            if args.first().map(String::as_str) == Some("rm") {
                return rm();
            }
            Box::pin(async {
                super::super::super::docker::RunOut {
                    status: 0,
                    stdout: "{\"ID\":\"a1\",\"Names\":\"p-api-1\",\"State\":\"running\",\"Status\":\"Up\",\"Labels\":\"com.docker.compose.project=p,com.docker.compose.service=api\"}\n".into(),
                    ..Default::default()
                }
            })
        })
    }

    /// Ready step 1 with a `docker rm` that never returns: each try bounded and said (the try, what is tried next),
    /// then the step fails in words naming Docker; never a silent wait.
    #[tokio::test]
    async fn step_1_with_a_docker_rm_that_never_returns_is_bounded_said_and_failed_in_words() {
        let run = workload_docker(|| Box::pin(std::future::pending()));
        let notes: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
        let kept = notes.clone();
        let note = move |n: u32, said: String| kept.lock().unwrap().push((n, said));
        let began = std::time::Instant::now();
        let done = remove_workload(&run, "p", Duration::from_millis(100), 3, &note).await;
        assert!(began.elapsed() < Duration::from_secs(3));
        assert!(!done.ok);
        let detail = done.detail.unwrap();
        assert!(
            detail.starts_with("Docker did not answer, 3 times in a row"),
            "{detail}"
        );
        let notes = notes.lock().unwrap().clone();
        assert_eq!(
            notes.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(
            notes[0].1.contains("`docker rm --force`")
                && notes[0].1.ends_with("(try 1 of 3); asking again"),
            "{notes:?}"
        );
        assert!(notes[2].1.ends_with("(try 3 of 3)"), "{notes:?}");
    }

    // A publish while another thread holds the state waits for it: a failure settled just then reaches `where`.
    #[tokio::test]
    async fn a_publish_while_the_state_is_held_still_publishes() {
        let (_dir, ctx) = testing::ctx();
        let core = core(&ctx);
        let holding = {
            let core = core.clone();
            let (held, told) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let mut st = core.st();
                held.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                st.failure = Some(generation::Failure {
                    generation: 4,
                    service: Some("api".into()),
                    lines: vec!["exit 1".into()],
                    how: None,
                });
            });
            told.recv().unwrap();
            thread
        };
        core.publish();
        holding.join().unwrap();
        let published = ctx
            .dev
            .failure
            .lock()
            .unwrap()
            .as_ref()
            .map(|f| f.generation);
        assert_eq!(published, Some(4));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_a_sandbox_the_hold_listens_on_the_loopback_only() {
        let (_dir, ctx) = testing::ctx();
        let held = bind_hold(&ctx.paths.state, None).unwrap();
        assert!(held.listener.local_addr().unwrap().ip().is_loopback());
    }

    /// A fork's first start on a forked disk whose kept hold port is taken (by its source, or anything else) comes up
    /// on a new port in the range, its file and the router's file following; the engine says it in its log and /state,
    /// and does not exit.
    #[tokio::test]
    async fn a_forks_first_start_whose_kept_hold_port_is_taken_comes_up_on_a_new_port() {
        use super::super::super::compose::{self, plan::LocalPlan};
        let (_dir, ctx) = testing::ctx();
        let taken = std::net::TcpListener::bind((hold_address(), 0)).unwrap();
        let old = taken.local_addr().unwrap().port();
        // The copied disk: the source's hold port, and its router file asking the hold there.
        let golden: Value =
            serde_json::from_str(include_str!("../fixtures/compose/demo.json")).unwrap();
        let plan: LocalPlan = serde_json::from_value(golden["plan"].clone()).unwrap();
        let copied = compose::caddyfile(&plan, Some("t"), Some(u32::from(old)));
        assert!(copied.contains(&format!("host.docker.internal:{old} {{")));
        std::fs::write(ctx.paths.state.join("hold-port"), format!("{old}\n")).unwrap();
        std::fs::create_dir_all(ctx.paths.state.join("router")).unwrap();
        std::fs::write(
            ctx.paths.state.join(super::super::super::names::CADDYFILE),
            &copied,
        )
        .unwrap();
        let held = bind_hold(&ctx.paths.state, None).unwrap();
        let (from, why) = held.moved_from.clone().expect("moved");
        assert_eq!(from, old);
        assert!(HOLD_PORTS.contains(&held.port) && held.port != old);
        assert_eq!(
            std::fs::read_to_string(ctx.paths.state.join("hold-port")).unwrap(),
            format!("{}\n", held.port)
        );
        let said = move_hold(&ctx.paths.state, from, &why, held.port);
        assert_eq!(
            (
                said["from"].clone(),
                said["to"].clone(),
                said["pagesHeldUp"].clone()
            ),
            (json!(old), json!(held.port), json!(false)),
            "{said}"
        );
        let now =
            std::fs::read_to_string(ctx.paths.state.join(super::super::super::names::CADDYFILE))
                .unwrap();
        assert_eq!(
            now,
            compose::caddyfile(&plan, Some("t"), Some(u32::from(held.port))),
            "as a render with the new port"
        );
        assert_eq!(hold_moved(&ctx.paths.state), Some(said));
        drop(taken);
    }

    /// A Docker that knows one project: `api` running and `db` (a database) running, beside the router.
    fn fake_docker(said: Arc<Mutex<Vec<String>>>) -> super::super::super::docker::DockerRun {
        let state = Arc::new(Mutex::new(("running".to_string(), "running".to_string())));
        Arc::new(move |args: Vec<String>| {
            let said = said.clone();
            let state = state.clone();
            Box::pin(async move {
                said.lock().unwrap().push(args.join(" "));
                let mut st = state.lock().unwrap();
                let out = match args.first().map(String::as_str) {
                    Some("ps") => {
                        let row = |id: &str, service: &str, state: &str| {
                            json!({ "ID": id, "Names": format!("p-{service}-1"), "State": state, "Status": "Up", "Labels": format!("com.docker.compose.service={service}") }).to_string()
                        };
                        [
                            row("r1", "railway-router", "running"),
                            row("a1", "api", &st.0),
                            row("d1", "db", &st.1),
                        ]
                        .join("\n")
                    }
                    Some("pause") => {
                        if args.contains(&"a1".to_string()) {
                            st.0 = "paused".into();
                        }
                        if args.contains(&"d1".to_string()) {
                            st.1 = "paused".into();
                        }
                        String::new()
                    }
                    Some("unpause") => {
                        *st = ("running".into(), "running".into());
                        String::new()
                    }
                    Some("exec") => "postgres: CHECKPOINT".to_string(),
                    _ => String::new(),
                };
                super::super::super::docker::RunOut {
                    status: 0,
                    stdout: out,
                    stderr: String::new(),
                    error: None,
                }
            })
        })
    }

    // The real daemon's seal through http.rs: git.rs's snapshot, docker.rs's freeze (by the applied plan), the thaw.
    #[tokio::test]
    async fn the_daemon_seals_with_the_merged_hooks() {
        let (_dir, ctx) = testing::ctx();
        let root = ctx.paths.project.clone();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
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
                .unwrap()
        };
        std::fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "a.ts"]);
        git(&["commit", "-q", "-m", "one"]);
        std::fs::write(
            ctx.paths.state.join(super::super::super::plan::APPLIED_DOCUMENT_FILE),
            json!({ "services": [{ "key": "api", "kind": "code", "volumes": [] }, { "key": "db", "kind": "database", "volumes": [{ "mount": "/data" }] }] }).to_string(),
        )
        .unwrap();
        let said = Arc::new(Mutex::new(vec![]));
        let core = lifecycle_for(
            &ctx,
            Arc::new(CtxHooks::new(&ctx, fake_docker(said.clone()))),
        );
        assert!(ctx.lifecycle.set(core.clone()).is_ok());
        let sealed = super::super::http::handle(
            &ctx,
            "/seal".into(),
            json!({ "kind": "freeze", "token": "fork-1", "by": "fork" }),
            None,
        )
        .await;
        assert_eq!(
            (sealed.status, sealed.body["ok"].clone()),
            (200, json!(true)),
            "{}",
            sealed.body
        );
        assert_eq!(
            sealed.body["snapshot"]["branch"],
            json!("main"),
            "{}",
            sealed.body
        );
        assert_eq!(ctx.lock_now(), LockState::Sealed);
        let did = said.lock().unwrap().clone();
        assert!(did.iter().any(|c| c == "pause a1"), "{did:?}");
        assert!(did.iter().any(|c| c.starts_with("exec d1 ")), "{did:?}");
        assert!(did.iter().any(|c| c == "pause d1"), "{did:?}");
        assert!(
            !did.iter().any(|c| c.contains("r1") && !c.starts_with("ps")),
            "the router is never touched"
        );
        let edit =
            super::super::http::handle(&ctx, "/edit".into(), json!({ "operations": [] }), None)
                .await;
        assert_eq!(edit.status, 423);
        let unsealed =
            super::super::http::handle(&ctx, "/unseal".into(), json!({ "token": "fork-1" }), None)
                .await;
        assert_eq!(unsealed.body["ok"], json!(true), "{}", unsealed.body);
        assert_eq!(ctx.lock_now(), LockState::Open);
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("unpause"))
        );
    }

    // The workspace directory's name and the plan's project differ; stop, freeze, remove and the running services
    // act on the PLAN's project, never the directory's.
    #[tokio::test]
    async fn the_workload_is_the_plans_project_not_the_directorys() {
        let (_dir, ctx) = testing::ctx();
        std::fs::write(
            ctx.paths.state.join(super::super::super::plan::APPLIED_DOCUMENT_FILE),
            json!({ "slug": "launchpad-app-prod", "services": [{ "key": "api", "kind": "code", "volumes": [] }] }).to_string(),
        )
        .unwrap();
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let kept = said.clone();
        let docker: super::super::super::docker::DockerRun = Arc::new(move |args: Vec<String>| {
            kept.lock().unwrap().push(args.join(" "));
            let listed = args
                .iter()
                .any(|a| a.contains("com.docker.compose.project=launchpad-app-prod"));
            let out = if args.first().map(String::as_str) == Some("ps") && listed {
                json!({ "ID": "a1", "Names": "launchpad-app-prod-api-1", "State": "running", "Status": "Up", "Labels": "com.docker.compose.service=api" }).to_string()
            } else {
                String::new()
            };
            Box::pin(async move {
                super::super::super::docker::RunOut {
                    status: 0,
                    stdout: out,
                    ..Default::default()
                }
            })
        });
        let hooks = CtxHooks::new(&ctx, docker);
        assert_ne!(hooks.slug, "launchpad-app-prod");
        assert_eq!(hooks.project(), "launchpad-app-prod");
        assert_eq!(
            hooks.running_services().await,
            Some(vec!["api".to_string()])
        );
        hooks.freeze_services().await.unwrap();
        assert!(
            said.lock().unwrap().iter().any(|c| c == "pause a1"),
            "{:?}",
            said.lock().unwrap()
        );
        hooks.remove_containers().await.unwrap().unwrap();
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("rm --force") && c.contains("a1")),
            "{:?}",
            said.lock().unwrap()
        );
        hooks.stop_services().await.unwrap().unwrap();
        let did = said.lock().unwrap().clone();
        assert!(
            !did.iter()
                .any(|c| c.contains(&format!("project={}", hooks.slug))
                    || c.contains(&format!("-p {} ", hooks.slug))),
            "{did:?}"
        );
    }

    // Health back after a thaw: the router is left out, a container still starting has its own check run at once
    // (`docker inspect` its test, `docker exec` it) and passes; one that is not running after the thaw fails.
    #[tokio::test]
    async fn health_back_runs_each_containers_own_check() {
        let (_dir, ctx) = testing::ctx();
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let state = Arc::new(Mutex::new("running"));
        let (kept, now) = (said.clone(), state.clone());
        let docker: super::super::super::docker::DockerRun = Arc::new(move |args: Vec<String>| {
            kept.lock().unwrap().push(args.join(" "));
            let st = *now.lock().unwrap();
            let out = match args.first().map(String::as_str) {
                Some("ps") => {
                    let row = |id: &str, service: &str, state: &str, status: &str| {
                        json!({ "ID": id, "Names": format!("p-{service}-1"), "State": state, "Status": status, "Labels": format!("com.docker.compose.service={service}") }).to_string()
                    };
                    [
                        row("r1", "railway-router", "running", "Up (health: starting)"),
                        row("a1", "api", st, "Up 2 seconds (health: starting)"),
                    ]
                    .join("\n")
                }
                Some("inspect") => r#"["CMD-SHELL","curl -f localhost:3000/health"]"#.to_string(),
                _ => String::new(),
            };
            Box::pin(async move {
                super::super::super::docker::RunOut {
                    status: 0,
                    stdout: out,
                    ..Default::default()
                }
            })
        });
        let hooks = CtxHooks::new(&ctx, docker);
        assert!(hooks.can_heal());
        let back = hooks.health_back().await.unwrap();
        assert!(back.ok, "{back:?}");
        assert_eq!(back.checked, Some(vec!["p-api-1".to_string()]));
        let did = said.lock().unwrap().clone();
        assert!(
            did.contains(&"exec p-api-1 sh -c curl -f localhost:3000/health".to_string()),
            "{did:?}"
        );
        assert!(
            !did.iter().any(|c| c.contains("p-railway-router-1")),
            "the router is not waited for: {did:?}"
        );
        *state.lock().unwrap() = "restarting";
        let gone = hooks.health_back().await.unwrap();
        assert_eq!(
            (gone.ok, gone.lines),
            (
                false,
                Some(vec!["p-api-1 is restarting after the thaw".to_string()])
            )
        );
    }

    /// Something on a unix socket that answers every request with `body` (200, JSON), as a daemon's `/identity` does.
    fn answers_on(socket: &std::path::Path, body: Value) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let text = body.to_string();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        })
    }

    // Whether to start, read from the engine's record before the lock: a
    // daemon recorded there that answers as itself, from this code and started the same way, makes this start
    // unneeded even when it holds no lock; one started otherwise does not.
    #[tokio::test]
    async fn a_start_leaves_when_the_recorded_daemon_answers_as_itself_started_the_same_way() {
        let (_dir, ctx) = testing::ctx();
        let socket = ctx.paths.socket.clone();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let other_pid = 999_999_i64;
        let _server = answers_on(
            &socket,
            json!({ "pid": other_pid, "stamp": ctx.stamp, "sandbox": "", "startedAt": ctx.started_at }),
        );
        let record = |args: Vec<String>| {
            json!({
                "pid": other_pid,
                "socket": socket.to_string_lossy(),
                "stamp": ctx.stamp,
                "startedAt": ctx.started_at,
                "args": args,
                "instance": "",
                "mode": "workspace",
                "sandbox": "",
            })
            .to_string()
        };
        std::fs::create_dir_all(&ctx.paths.state).unwrap();
        let file = ctx.paths.state.join(identity::SERVER_FILE);
        std::fs::write(&file, record(std::env::args().skip(1).collect())).unwrap();
        let refused = start(&ctx).await.unwrap_err();
        assert!(
            format!("{refused:#}").contains(
                "another daemon serves this workspace: the daemon recorded as process 999999 answers as itself, from this code, started the same way"
            ),
            "{refused:#}"
        );
        assert!(!ctx.paths.state.join(identity::DAEMON_LOCK_FILE).exists());
        // Started otherwise: replaced (it is no process here, so nothing is signalled), and this one holds the lock.
        std::fs::write(
            &file,
            record(vec!["stack".into(), "serve".into(), "--other".into()]),
        )
        .unwrap();
        start(&ctx).await.unwrap();
        assert!(ctx.paths.state.join(identity::DAEMON_LOCK_FILE).exists());
        stop(&ctx).await;
    }
}
