//! The production image built by the daemon itself, in the background.
//!
//! Dev mode is live, never verified: the production image of the generation that is live is built once edits have
//! been quiet for the quiet period (a minute), on a machine with two CPUs or more, one build at a time. A newer
//! edit stops the build in flight (`supersede`) and the quiet period starts again; a seal or a hold asks it to end
//! after the service it is building (`pause`), and none starts under either: one put off is built when the
//! workspace is open again (`owed`, scheduled by the builder's pump at the release or the unseal).
//!
//! The build itself is [`build_images`]: each service in dev mode built through the installed `Stack` (stack.rs
//! `build`), one after the other, but only one whose build record does not say its image is of the tree as it is
//! (checks/daemon.rs `production_due`), on the whole fingerprint. A superseded build is stopped by dropping it (the `docker build`
//! process is killed on drop), not by an abort signal inside it.

use super::super::base::lock::LockAnyway;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::daemon::Checks;
use crate::commands::sandbox_daemon::base::clock::now_ms;
use crate::commands::sandbox_daemon::{devmode, up};

/// The lifecycle as the background build reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineNow {
    /// The last generation failed.
    pub failure: bool,
    /// Something else is in hand: a down or up in flight, an awaited up, a request being carried out, a seal, a hold,
    /// a build.
    pub blocked: bool,
    /// The workspace is open and nothing holds it (no seal, no hold).
    pub open: bool,
    pub generation: u64,
    pub applied: u64,
}

/// How a background build ended ([`build_images`]' answer).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Built {
    pub ok: bool,
    pub superseded: bool,
    pub paused: bool,
    pub built: Vec<String>,
    pub lines: Vec<String>,
}

/// The background build in flight.
struct Run {
    generation: u64,
    abort: CancellationToken,
    pause: CancellationToken,
}

#[derive(Default)]
struct Inner {
    /// The generation whose production image is built, and when (`production`).
    built: Option<(u64, String)>,
    /// The quiet period's timer.
    timer: Option<CancellationToken>,
    run: Option<Run>,
    /// Due while none may start.
    owed: bool,
    paused: u64,
    builds: u64,
    superseded: u64,
    failed: Option<(u64, Vec<String>)>,
    /// Held back: why, and since when. Looked at again every [`HELD_RECHECK_MS`] until it may run.
    held_back: Option<(String, i64)>,
}

/// How often a production build held back is looked at again.
const HELD_RECHECK_MS: u64 = 5000;

/// Why the background production build must not start now: on a machine that builds it by itself (a small one), a build
/// beside a dev service that does not answer, is unhealthy, or whose last edit did not go live starves the machine for
/// nothing (found live: a 2 vCPU / 2 GB sandbox stopped answering for minutes while its api was broken). It starts when
/// the stack is healthy again.
pub fn held_back_why(checks: &Checks) -> Option<String> {
    let down = crate::commands::sandbox_daemon::standing::down_of(&checks.paths.state);
    if let Some((key, (_, why))) = down.iter().next() {
        return Some(format!(
            "{key} does not answer ({why}): held back until it does"
        ));
    }
    // No file (or one that does not parse): nothing is said unhealthy.
    let unhealthy: Option<serde_json::Map<String, Value>> = std::fs::read_to_string(
        checks
            .paths
            .state
            .join(crate::commands::sandbox_daemon::names::UNHEALTHY_FILE),
    )
    .ok()
    .and_then(|t| serde_json::from_str(&t).ok());
    if let Some((name, row)) = unhealthy.as_ref().and_then(|u| u.iter().next()) {
        return Some(format!(
            "{name} is unhealthy ({}): held back until it is well",
            row["why"].as_str().unwrap_or("its containers went bad")
        ));
    }
    if let Some(name) = checks.host().dev_failed_names().first() {
        return Some(format!(
            "{name}'s last edit did not go live: held back until an edit does"
        ));
    }
    None
}

/// The daemon's background production build (`Checks::production`).
#[derive(Default)]
pub struct Production {
    inner: Mutex<Inner>,
}

/// The quiet period before a background build, this machine's (from the environment and its CPUs): `(ms, why)`;
/// 0 ms: built when a check asks.
pub fn quiet() -> (i64, String) {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(0);
    devmode::trial::production_quiet(&env, cpus)
}

/// The production image of this generation is built once edits have been quiet, if this machine builds it by itself.
pub fn schedule(checks: &Arc<Checks>) {
    let production = &checks.production;
    let mut inner = production.inner.lock_anyway();
    if let Some(timer) = inner.timer.take() {
        timer.cancel();
    }
    inner.held_back = None;
    let (ms, _) = quiet();
    if up::installed_stack().is_none() || ms <= 0 {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    inner.owed = false;
    let timer = CancellationToken::new();
    inner.timer = Some(timer.clone());
    drop(inner);
    build_after(checks, &handle, timer, ms as u64);
}

/// [`build`] once `ms` have passed, unless `timer` is cancelled first (an edit, a check's start of the set).
fn build_after(
    checks: &Arc<Checks>,
    handle: &tokio::runtime::Handle,
    timer: CancellationToken,
    ms: u64,
) {
    let weak = Arc::downgrade(checks);
    handle.spawn(async move {
        tokio::select! {
            _ = timer.cancelled() => {}
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {
                if let Some(checks) = weak.upgrade() {
                    {
                        let mut inner = checks.production.inner.lock_anyway();
                        if inner.timer.as_ref().is_some_and(|t| t.is_cancelled()) {
                            return;
                        }
                        inner.timer = None;
                    }
                    build(&checks);
                }
            }
        }
    });
}

/// A newer edit: the quiet period starts again, and a production build in flight is of a tree
/// that is no longer the tree.
pub fn supersede(checks: &Checks) {
    // A check's own start of the production set is of a tree that is no longer the tree either.
    crate::commands::sandbox_daemon::checks::daemon::supersede(checks);
    let mut inner = checks.production.inner.lock_anyway();
    if let Some(timer) = inner.timer.take() {
        timer.cancel();
    }
    if let Some(run) = &inner.run {
        run.abort.cancel();
    }
}

/// Clears the quiet period's timer: a check's start of the production set holds the quiet period; a build it would
/// have started is put off by `build` while the start is in hand.
pub fn clear_timer(checks: &Checks) {
    if let Some(timer) = checks.production.inner.lock_anyway().timer.take() {
        timer.cancel();
    }
}

/// A seal or a hold is about to wait for the background build.
pub fn pause(checks: &Checks) {
    if let Some(run) = &checks.production.inner.lock_anyway().run {
        run.pause.cancel();
    }
}

/// The builder's pump, after a hold or a seal ended: a build that was due under it is scheduled now.
pub fn owed_now(checks: &Arc<Checks>) {
    let owed = checks.production.inner.lock_anyway().owed;
    if !owed {
        return;
    }
    let free = checks.host().engine_now().is_none_or(|engine| engine.open);
    if free {
        schedule(checks);
    }
}

/// After a sync or a build went live: the production build is scheduled when it was a sync, or when one is owed.
pub fn went_live(checks: &Arc<Checks>, synced: bool) {
    if synced || checks.production.inner.lock_anyway().owed {
        schedule(checks);
    }
}

/// The words a seal or a hold waits on.
pub fn said(generation: u64) -> String {
    format!(
        "the production image of generation {generation} is being built in the background (a copy is not taken while Docker's images are being written)"
    )
}

/// Starts the background build of the production images, unless one runs, it is held back or put off, or nothing is
/// due.
fn build(checks: &Arc<Checks>) {
    let Some(stack) = up::installed_stack() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let production = &checks.production;
    let mut inner = production.inner.lock_anyway();
    let (failure, blocked, generation, applied) = engine_now(checks);
    if inner.run.is_some() || failure {
        return;
    }
    // Held back while a dev service is not well (`held_back_why`): said in /state, looked at again shortly; an edit
    // starts the quiet period afresh (`schedule` cancels this timer).
    if let Some(why) = held_back_why(checks) {
        let since = inner
            .held_back
            .as_ref()
            .map(|(_, since)| *since)
            .unwrap_or_else(now_ms);
        inner.held_back = Some((why, since));
        let timer = CancellationToken::new();
        inner.timer = Some(timer.clone());
        drop(inner);
        build_after(checks, &handle, timer, HELD_RECHECK_MS);
        return;
    }
    inner.held_back = None;
    // Never under a seal or a hold (a copy of this disk is being taken: Docker's store must not move), nor beside a
    // build or a check's own start of the production set (`daemon::promoting`): put off, and scheduled again when that
    // has ended.
    if blocked || crate::commands::sandbox_daemon::checks::daemon::promoting(checks) {
        inner.owed = true;
        return;
    }
    let generation = checks
        .host()
        .workspace_generation()
        .unwrap_or(generation)
        .max(generation);
    let services = super::daemon::dev_services(checks);
    if applied != generation
        || inner.built.as_ref().is_some_and(|(g, _)| *g >= generation)
        || services.is_empty()
    {
        return;
    }
    let (abort, pause) = (CancellationToken::new(), CancellationToken::new());
    inner.run = Some(Run {
        generation,
        abort: abort.clone(),
        pause: pause.clone(),
    });
    inner.builds += 1;
    drop(inner);
    checks.host().set_production_run(Some(said(generation)));
    let checks = checks.clone();
    handle.spawn(async move {
        let outcome = build_images(&*stack, &checks, services, abort.clone(), pause.clone()).await;
        let reschedule = record_outcome(&checks, generation, &abort, outcome);
        checks.host().set_production_run(None);
        if reschedule {
            schedule(&checks);
        }
    });
}

/// What the engine says now: whether the last generation failed, whether something else is in hand, the generation,
/// and the one applied.
fn engine_now(checks: &Checks) -> (bool, bool, u64, u64) {
    match checks.host().engine_now() {
        Some(engine) => (
            engine.failure,
            engine.blocked,
            engine.generation,
            engine.applied,
        ),
        None => (
            false,
            false,
            checks.host().applied(),
            checks.host().applied(),
        ),
    }
}

/// Records how a background build ended; `true` when another is to be scheduled now.
fn record_outcome(
    checks: &Arc<Checks>,
    generation: u64,
    abort: &CancellationToken,
    outcome: Built,
) -> bool {
    let mut reschedule = false;
    let mut inner = checks.production.inner.lock_anyway();
    inner.run = None;
    if outcome.paused && !abort.is_cancelled() {
        // It made way for a seal or a hold after the service it was building: the rest is built when the
        // workspace is open again, or after a quiet period if neither came.
        inner.paused += 1;
        let open = checks.host().engine_now().is_none_or(|engine| engine.open);
        if open {
            reschedule = true
        } else {
            inner.owed = true
        }
    } else if outcome.superseded || abort.is_cancelled() {
        inner.superseded += 1;
        // The edit that stopped it may have gone quiet while it was still ending: counted anew from here.
        reschedule = true;
    } else if outcome.ok && checks.host().workspace_generation().unwrap_or(generation) == generation
    {
        inner.built = Some((
            generation,
            crate::commands::sandbox_daemon::base::clock::iso(now_ms()),
        ));
        inner.failed = None;
    } else if !outcome.ok {
        let lines = outcome.lines;
        let from = lines.len().saturating_sub(12);
        inner.failed = Some((generation, lines.get(from..).unwrap_or_default().to_vec()));
    }
    reschedule
}

/// `/state`'s `production`: the generation whose production image is built, the live one, the one building (not when an
/// edit has stopped it), the rule, the counts. `lastPromotion`, `set` and `setsEnded` are the check's (checks.rs);
/// `setsEnded` is 0 until the check counts it.
pub fn state(checks: &Checks) -> Value {
    let (ms, why) = quiet();
    let inner = checks.production.inner.lock_anyway();
    let mut out = Map::new();
    if let Some((generation, at)) = &inner.built {
        out.insert("generation".into(), json!(generation));
        out.insert("at".into(), json!(at));
    }
    out.insert("live".into(), json!(checks.host().applied()));
    if let Some(run) = inner.run.as_ref().filter(|run| !run.abort.is_cancelled()) {
        out.insert("building".into(), json!(run.generation));
    }
    out.insert("byItself".into(), json!(ms > 0));
    out.insert("quietMs".into(), json!(ms));
    out.insert("why".into(), json!(why));
    out.insert("builds".into(), json!(inner.builds));
    out.insert("superseded".into(), json!(inner.superseded));
    if inner.paused > 0 {
        out.insert("paused".into(), json!(inner.paused));
    }
    if let Some((why, since)) = &inner.held_back {
        out.insert(
            "heldBack".into(),
            json!({ "why": why, "since": super::super::base::clock::iso(*since) }),
        );
    }
    if let Some((generation, lines)) = &inner.failed {
        out.insert(
            "failed".into(),
            json!({ "generation": generation, "lines": lines }),
        );
    }
    out.insert("setsEnded".into(), json!(0));
    Value::Object(out)
}

/// The production image of the tree as it is, built over the installed stack and not started: each service in dev mode
/// with a build, one at a time. `abort`: a newer edit (stop now). `pause`: a seal or a hold waits (finish the service in
/// hand, start no other); a pause is honoured between two services, never inside one.
async fn build_images(
    stack: &dyn up::Stack,
    checks: &Arc<Checks>,
    services: Vec<String>,
    abort: CancellationToken,
    pause: CancellationToken,
) -> Built {
    // The plan in force.
    let plan = match crate::commands::sandbox_daemon::checks::daemon::plan_in_force(checks) {
        Ok(Some(plan)) => plan,
        // None, or one that cannot be read: there is nothing to build from.
        _ => {
            return Built {
                ok: false,
                lines: vec![
                    "no plan has been applied: there is no production image to build".into(),
                ],
                ..Built::default()
            };
        }
    };
    let mut built = Vec::new();
    // Only a service in dev mode whose build record does not say its image is of the tree
    // as it is; built on the whole fingerprint, never the dev one (checks/daemon.rs).
    let state = checks.paths.state.clone();
    let docker_now = checks.docker().run;
    let mut due = Vec::new();
    for service in &plan.services {
        if crate::commands::sandbox_daemon::checks::daemon::production_due_now(
            &docker_now,
            &state,
            service,
            &services,
        )
        .await
        {
            due.push(service);
        }
    }
    for service in due {
        let Some(spec) = service.build.as_ref() else {
            continue;
        };
        if abort.is_cancelled() {
            return Built {
                superseded: true,
                built,
                ..Built::default()
            };
        }
        if pause.is_cancelled() {
            return Built {
                paused: true,
                built,
                ..Built::default()
            };
        }
        let production =
            crate::commands::sandbox_daemon::checks::daemon::production_service(service);
        let ran = tokio::select! {
            // The Railpack frontend pinned by the digest an earlier build resolved.
            ran = stack.build_pinned(&production, spec, true) => ran,
            _ = abort.cancelled() => return Built { superseded: true, built, ..Built::default() },
        };
        if !ran.ok {
            let mut lines = vec![format!(
                "the production image of {} did not build",
                service.name
            )];
            let from = ran.lines.len().saturating_sub(12);
            lines.extend(ran.lines.iter().skip(from).cloned());
            return Built {
                ok: false,
                built,
                lines,
                ..Built::default()
            };
        }
        built.push(service.name.clone());
    }
    Built {
        ok: true,
        built,
        ..Built::default()
    }
}
