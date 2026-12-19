//! The builder: the pump over the lifecycle's state, which makes an edit live by a sync (`syncing`) or by a build
//! (`building`): an `up --reapply` of the plan as last applied.
//!
//! A generation the watcher raised is wanted; the pump takes the newest in hand when nothing else is (no build in
//! hand, open or sealing, not held for a capture, not waiting for a caller's up, not down after a seal: the start
//! after a seal is seal.rs's), and settles it with how it ended. An edit the dev plan classifies as a sync is made
//! live in the containers it is already in (docker_sync.rs); any other is built. A newer generation asks the one in
//! hand to stop (`abort`); changes made meanwhile are one more build, of the latest. Off until [`start`] (serve), so
//! the tests of other routes never reach a Docker.

use crate::commands::stack_engine::base::clock::now_ms;
use crate::commands::stack_engine::base::lock::LockAnyway;
use crate::commands::stack_engine::base::pattern;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{
    DevLoop,
    classify::{EditKind, EditTarget, classify_edit},
    live::{LastLive, Outcome},
    rebuilds::{IAC, contexts_of},
    sync::{SyncOptions, Synced, sync_edit},
};
use crate::commands::stack_engine::{
    compose::plan::LocalPlan,
    devmode, docker, plan as shared_plan,
    up::{self, BringUpRequest, JobState, Started},
};

/// The newest generation that is live: the engine's, or what the bring-up counted.
fn applied(dev: &DevLoop) -> u64 {
    dev.up()
        .and_then(|up| up.applied())
        .unwrap_or(0)
        .max(dev.applied.load(Ordering::SeqCst))
}

/// What the builder asks of the parts above it: the lifecycle's generation engine (what is wanted, in hand, applied
/// and failed, and settling a build), and what follows an edit made live (the background production build, the
/// checks, the standing record, the feed). The top gives it ([`DevLoop::give_up`]); the builder knows nothing else
/// of them.
pub trait DevUp: Send + Sync {
    /// Whether the lifecycle's engine is made: the builder takes nothing in hand before.
    fn engine_made(&self) -> bool;
    /// The generation in hand, when one is.
    fn building(&self) -> Option<u64>;
    /// The newest generation the engine has applied.
    fn applied(&self) -> Option<u64>;
    /// The generation the start-up apply takes: none while the workspace may not build, is down, or builds.
    fn startable(&self) -> Option<u64>;
    /// `(generation, a failure is on record, applied)` the pump may take now; none while it may not.
    fn wanted_now(&self) -> Option<(u64, bool, u64)>;
    /// What the other parts counted, into the engine's state.
    fn pull(&self);
    fn begin_build(&self, generation: u64);
    fn settle(&self, generation: u64, outcome: &Outcome);
    fn end_superseded(&self);
    /// A build or a sync makes or replaces containers: what was probed after a thaw is not these.
    fn forget_thaw_probe(&self);
    /// After a failed bring-up of the daemon's own nothing may be running to sync into.
    fn after_failed_up(&self) -> bool;
    /// A generation went live (by a sync when `synced`): the production build and the checks hear of it.
    fn went_live(&self, synced: bool);
    /// A background production build put off under a hold or a seal is scheduled once the workspace is open again.
    fn owed_now(&self);
    /// A newer generation was raised: a production build in hand is stopped.
    fn supersede(&self);
    /// The builder starts: what is left of an earlier daemon's production set is taken down.
    fn start_checks(&self);
    /// A service seen to answer healthy after a sync is not said down any longer.
    fn confirmed_answering(&self, key: &str, name: &str, at_ms: i64);
    /// A service an edit broke is said down again when it does not answer.
    fn forget_confirmed(&self, key: &str, name: &str);
    /// The changes document again, a moment after a generation is live.
    fn changes_soon(&self);
    /// The fields of the `edit-live` event for an edit made live by a sync.
    fn edit_live_fields(
        &self,
        generation: u64,
        ms: i64,
        synced: &BTreeMap<String, Synced>,
    ) -> up::Fields;
}

/// What the builder keeps beside the lifecycle: whether it is on, the claim that keeps two pumps from taking the same
/// generation, the changed paths not yet applied (path to the generation that raised it and when), and the stop of what
/// is in hand (`abort`) with its generation.
#[derive(Default)]
pub struct Builder {
    on: AtomicBool,
    pumping: AtomicBool,
    pending: Mutex<BTreeMap<String, (u64, i64)>>,
    abort: Mutex<Option<(u64, CancellationToken)>>,
    /// `/state`'s `builds`: builds and syncs begun, ended superseded, and generations applied with no build because
    /// nothing a service is made from changed.
    builds: AtomicU64,
    syncs: AtomicU64,
    superseded: AtomicU64,
    unbuilt: AtomicU64,
}

/// `/state`'s `builds { started, superseded, unbuilt, synced, building? }`.
pub fn builds_state(dev: &DevLoop) -> Value {
    let builder = &dev.builder;
    let mut builds = json!({
        "started": builder.builds.load(Ordering::SeqCst),
        "superseded": builder.superseded.load(Ordering::SeqCst),
        "unbuilt": builder.unbuilt.load(Ordering::SeqCst),
        "synced": builder.syncs.load(Ordering::SeqCst),
    });
    if let Some(building) = dev.up().and_then(|up| up.building()) {
        builds["building"] = json!(building);
    }
    builds
}

/// One more build begun (`this.builds += 1`): the lifecycle's start after a seal counts here too.
pub fn count_build(dev: &DevLoop) {
    dev.builder.builds.fetch_add(1, Ordering::SeqCst);
}

/// Stops the build in hand where it safely can: for `/down`, which ends what is in hand before the containers are
/// removed under it.
pub fn abort(dev: &DevLoop) {
    if let Some((_, stop)) = dev.builder.abort.lock_anyway().as_ref() {
        stop.cancel();
    }
}

/// The changed paths not yet applied, for lifecycle/hold.rs's `GET /hold`.
pub fn pending_paths(dev: &DevLoop) -> Vec<String> {
    dev.builder
        .pending
        .lock()
        .map(|pending| pending.keys().cloned().collect())
        .unwrap_or_default()
}

/// The daemon builds the generations its watcher raises from here on; the first pump is now.
pub fn start(dev: &Arc<DevLoop>) {
    dev.builder.on.store(true, Ordering::SeqCst);
    // What is left of a production set a daemon before this one started is taken down (checks/daemon.rs).
    if let Some(up) = dev.up() {
        up.start_checks();
    }
    // What failed before this daemon started is not known to it: nothing is said of it.
    if devmode::state::read_dev_state(&dev.paths.state)
        .failed
        .is_some()
    {
        devmode::state::record_failed(&dev.paths.state, None, "", None);
    }
    // The dev containers' output followed from the start, each line to the watcher's check.
    super::docker_sync::follow_dev(dev);
    // What the start counted as applied (`counted_at_start`) is not pending.
    applied_now(dev, applied(dev));
    if !start_apply(dev) {
        pump(dev);
    }
}

/// [`start`] without the start-up apply: for a test of what an edit does, from a daemon already applied.
#[cfg(test)]
pub fn start_without_apply(dev: &Arc<DevLoop>) {
    dev.builder.on.store(true, Ordering::SeqCst);
    applied_now(dev, applied(dev));
    pump(dev);
}

/// `up --serve`'s own apply at the daemon's start: with a project known (an applied plan, or a definition in the tree),
/// the generation counted at the start is applied once more before the daemon listens; nothing of the project running
/// fails it with `NotRunning`, kept in `W/applied.json`.
fn start_apply(dev: &Arc<DevLoop>) -> bool {
    if dev.applied_plan.plan().is_none() && definition_name(dev).is_none() {
        return false;
    }
    if state_is_tracked(dev) {
        eprintln!(
            "railway stack serve: git tracks files under {}: a plan kept there is the repository's, not one applied \
             here, so nothing is applied at start (the next change applies the plan in force)",
            dev.paths.state.display()
        );
        return false;
    }
    let Some(up) = dev.up().filter(|up| up.engine_made()) else {
        return false;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let builder = &dev.builder;
    if builder.pumping.swap(true, Ordering::SeqCst) {
        return false;
    }
    let generation = up.startable();
    let Some(generation) = generation else {
        builder.pumping.store(false, Ordering::SeqCst);
        return false;
    };
    let stop = CancellationToken::new();
    *builder.abort.lock_anyway() = Some((generation, stop.clone()));
    builder.builds.fetch_add(1, Ordering::SeqCst);
    up.begin_build(generation);
    builder.pumping.store(false, Ordering::SeqCst);
    let dev = dev.clone();
    handle.spawn(async move {
        let began = now_ms();
        let outcome = reapply(&dev, &stop).await;
        let finished = Finished {
            generation,
            began,
            outcome,
            synced: false,
            built_instead: None,
            synced_map: None,
        };
        ended(&dev, up.as_ref(), finished);
        pump(&dev);
    });
    true
}

/// Whether git tracks anything under the daemon's state directory. A plan found there was committed to the
/// repository, not applied by this person: the daemon's start does not bring it up. Not a
/// repository, or git missing: nothing is tracked.
fn state_is_tracked(dev: &DevLoop) -> bool {
    let Ok(state) = dev.paths.state.strip_prefix(&dev.paths.project) else {
        return false;
    };
    let state = state.to_string_lossy();
    let ls_files = ["ls-files", "-z", "--", state.as_ref()];
    let listed = crate::commands::stack_engine::git::git_in(&dev.paths.project, &ls_files).run();
    listed.ok && !listed.out.is_empty()
}

/// How a build or a sync ended.
struct Finished {
    generation: u64,
    /// When it began (ms).
    began: i64,
    outcome: Outcome,
    /// Asked as a sync.
    synced: bool,
    /// Why a sync went to a build after all (an install).
    built_instead: Option<String>,
    /// Each service's sync, when it was one.
    synced_map: Option<BTreeMap<String, Synced>>,
}

/// How a build or a sync of `generation` ended, recorded.
fn ended(dev: &Arc<DevLoop>, up: &dyn DevUp, finished: Finished) {
    let Finished {
        generation,
        began,
        mut outcome,
        synced,
        built_instead,
        synced_map,
    } = finished;
    *dev.builder.abort.lock_anyway() = None;
    // How it was being made live, kept with a failure (`where.failed.how`): a sync's failure is not a build's.
    // Made live by a sync (no build), unless an install sent it to a build after all.
    let by_sync = synced && built_instead.is_none();
    let how = if by_sync { "sync" } else { "build" };
    if !outcome.ok && !outcome.superseded {
        outcome.extra.insert("how".into(), serde_json::json!(how));
    }
    if outcome.superseded {
        dev.builder.superseded.fetch_add(1, Ordering::SeqCst);
        up.end_superseded();
    } else {
        if outcome.ok {
            // An edit made live with no build runs no `up`: its line in the events file is written here.
            if by_sync && let Some(synced) = &synced_map {
                emit_edit_live(dev, generation, now_ms() - began, synced);
            }
            dev.core.went_live(LastLive {
                generation,
                kind: how.into(),
                ms: now_ms() - began,
                at: crate::commands::stack_engine::base::clock::iso(now_ms()),
                synced: synced_map,
                why: built_instead,
            });
        }
        up.settle(generation, &outcome);
        if outcome.ok {
            applied_now(dev.as_ref(), generation);
            up.went_live(synced);
            // The changes document again, a moment after the generation is live.
            up.changes_soon();
        }
    }
    dev.core.set_sync(false);
}

/// The project's name as the definition in the tree gives it (`project("<name>", …)` in `.railway/railway.ts`), for a
/// daemon that has no plan yet. The definition is not evaluated; its literal name is read.
fn definition_name(dev: &DevLoop) -> Option<String> {
    static NAME: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| pattern::compile(r#"\bproject\(\s*["'`]([^"'`]+)["'`]"#));
    ["railway.ts", "railway.js", "railway.mts"]
        .iter()
        .find_map(|file| {
            // A definition file that is not there, or cannot be read, names no project.
            let text = std::fs::read_to_string(dev.paths.project.join(IAC).join(file)).ok()?;
            NAME.captures(&text).map(|c| c[1].to_string())
        })
}

/// A new generation: a build of an older generation is asked to stop, and what changed is pending until a build of it
/// settles.
pub fn changed(dev: &DevLoop, generation: u64, paths: &[String]) {
    if let Some(up) = dev.up() {
        up.supersede();
    }
    if let Some((building, stop)) = dev.builder.abort.lock_anyway().as_ref()
        && generation > *building
    {
        stop.cancel();
    }
    let at = now_ms();
    let mut pending = dev.builder.pending.lock_anyway();
    for path in paths {
        pending.insert(path.clone(), (generation, at));
    }
}

/// An edit made live without a build: its targets and what Docker is asked for it.
struct Syncing {
    targets: Vec<EditTarget>,
    deps: super::docker_sync::DockerSync,
    since: BTreeMap<String, i64>,
}

/// Output older than the newest write among the target's paths (never older than two seconds before the edit, never in
/// the future) is not the edit's; a second before `at` when none of them is on the disk.
fn written_at(dev: &DevLoop, plan: &LocalPlan, target: &EditTarget, at: i64) -> i64 {
    let directory = plan
        .services
        .iter()
        .find(|s| s.key == target.key)
        .and_then(|s| s.build.as_ref())
        .map(|b| dev.paths.project.join(&b.context))
        .unwrap_or_else(|| dev.paths.project.clone());
    let written = target
        .paths
        .iter()
        // A path not on the disk, or with no time, says nothing of when the edit was written.
        .filter_map(|path| {
            crate::commands::stack_engine::base::file::modified_ms(&directory.join(path))
        })
        .max()
        .unwrap_or(0);
    if written > 0 {
        (at - 2000).max(written.min(now_ms()))
    } else {
        at - 1000
    }
}

/// Whether an edit is a sync: the dev plan's classification of the pending paths; `None` is a build.
fn syncing(dev: &DevLoop, paths: &[String], at: i64) -> Option<Syncing> {
    let view = dev.dev_plan.lock_anyway().clone()?.plan_view()?;
    let edit = classify_edit(paths, &view, Some(IAC));
    if edit.kind != EditKind::Sync {
        return None;
    }
    let plan = dev.applied_plan.plan()?;
    // Output older than the newest write among the target's paths (never older than two seconds before the edit) is not
    // the edit's.
    let since = edit
        .targets
        .iter()
        .map(|target| (target.key.clone(), written_at(dev, &plan, target, at)))
        .collect();
    let deps =
        super::docker_sync::DockerSync::new(dev.docker(), plan, view, dev.paths.project.clone())
            .with_state(dev.paths.state.clone(), dev.core.matches_plan.clone())
            .with_addresses(dev.core.dev_addresses.clone())
            .with_containers(dev.core.dev_containers.clone());
    Some(Syncing {
        targets: edit.targets,
        deps,
        since,
    })
}

/// Takes the newest wanted generation in hand when nothing else is, and builds or syncs it.
pub fn pump(dev: &Arc<DevLoop>) {
    let builder = &dev.builder;
    if !builder.on.load(Ordering::SeqCst) {
        return;
    }
    let Some(up) = dev.up().filter(|up| up.engine_made()) else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    // A background production build put off under a hold or a seal is scheduled once the workspace is open again.
    up.owed_now();
    if builder.pumping.swap(true, Ordering::SeqCst) {
        return;
    }
    up.pull();
    let Some((generation, failed, applied_was)) = up.wanted_now() else {
        builder.pumping.store(false, Ordering::SeqCst);
        return;
    };
    let (pending, pending_since): (Vec<String>, i64) = {
        let pending = builder.pending.lock_anyway();
        (
            pending.keys().cloned().collect(),
            pending.values().map(|(_, at)| *at).min().unwrap_or(0),
        )
    };
    // Everything changed since what is applied is known, and none of it is anything a service is made from: what runs
    // is already this generation.
    if !failed && !pending.is_empty() && !affects(dev, &pending) {
        builder.pumping.store(false, Ordering::SeqCst);
        builder.unbuilt.fetch_add(1, Ordering::SeqCst);
        up.settle(generation, &Outcome::ok());
        applied_now(dev, generation);
        return pump(dev);
    }
    let began = now_ms();
    // A build or a sync makes or replaces containers: what was probed after a thaw is not these.
    up.forget_thaw_probe();
    // After a failed bring-up of the daemon's own nothing may be running to sync into: the whole plan is applied.
    let after_failed_up = up.after_failed_up();
    let sync = if pending.is_empty() || after_failed_up {
        None
    } else {
        syncing(
            dev,
            &pending,
            if pending_since > 0 {
                pending_since
            } else {
                began
            },
        )
    };
    let stop = CancellationToken::new();
    *builder.abort.lock_anyway() = Some((generation, stop.clone()));
    dev.core.set_sync(sync.is_some());
    (if sync.is_some() {
        &builder.syncs
    } else {
        &builder.builds
    })
    .fetch_add(1, Ordering::SeqCst);
    up.begin_build(generation);
    builder.pumping.store(false, Ordering::SeqCst);
    let dev = dev.clone();
    handle.spawn(async move {
        let synced = sync.is_some();
        if !synced {
            // An apply may start the dev containers anew (`reloadSeen.clear()`).
            dev.core.reloads.lock_anyway().clear();
        }
        let (outcome, built_instead, synced_map) = match sync {
            Some(sync) => sync_or_build(&dev, sync, &stop, generation, applied_was).await,
            None => (reapply(&dev, &stop).await, None, None),
        };
        // An apply that went well takes back every dev server's failure.
        if !synced && outcome.ok {
            super::docker_sync::clear_dev_failed(&dev);
        }
        // After an apply the dev containers may be others; after a failed sync they are the same and stay followed:
        // either way what runs is followed again.
        if !synced {
            super::docker_sync::refollow_dev(&dev, true).await;
        } else if !outcome.ok && !outcome.superseded {
            super::docker_sync::refollow_dev(&dev, false).await;
        }
        let finished = Finished {
            generation,
            began,
            outcome,
            synced,
            built_instead,
            synced_map,
        };
        ended(&dev, up.as_ref(), finished);
        // Changes that arrived meanwhile are one more build, of the latest: never one per change.
        pump(&dev);
    });
}

/// What a sync's options say of it: when its output counts from, per service, what stops it, whether it overlaps an
/// edit before it, and where its steps are said (`/state`'s `doing`).
fn sync_options(
    dev: &Arc<DevLoop>,
    sync: &Syncing,
    stop: &CancellationToken,
    generation: u64,
    applied_was: u64,
) -> SyncOptions {
    let core = &dev.core;
    // An edit's output is never older than the last evidence used for the service.
    let since: BTreeMap<String, i64> = {
        let evidence = core.last_evidence.lock_anyway();
        sync.since
            .iter()
            .map(|(key, at)| {
                (
                    key.clone(),
                    (*at).max(evidence.get(key).map_or(0, |e| e + 1)),
                )
            })
            .collect()
    };
    let mut options = SyncOptions::since(0);
    options.since = Box::new(move |key: &str| since.get(key).copied().unwrap_or(0));
    options.signal = Some(stop.clone());
    options.overlap = generation.saturating_sub(applied_was) > 1
        || now_ms() - core.last_sync_end.load(Ordering::SeqCst) < 1000;
    options.reloads = Some(core.reloads.clone());
    let weak = Arc::downgrade(dev);
    options.on_step = Some(Box::new(move |key: &str, what: Option<&str>| {
        let Some(dev) = weak.upgrade() else { return };
        let mut doing = dev.core.doing.lock_anyway();
        match what {
            Some(what) => {
                doing.insert(
                    key.to_string(),
                    devmode::plan::Doing {
                        what: what.to_string(),
                        since: crate::commands::stack_engine::base::clock::iso(now_ms()),
                    },
                );
            }
            None => {
                doing.remove(key);
            }
        }
    }));
    options
}

/// The edit made live without a build; or, when an install could not be run in a dev container, built after all.
/// How it ended, why it was built instead, and how each service was made live.
async fn sync_or_build(
    dev: &Arc<DevLoop>,
    sync: Syncing,
    stop: &CancellationToken,
    generation: u64,
    applied_was: u64,
) -> (
    Outcome,
    Option<String>,
    Option<BTreeMap<String, devmode::sync::Synced>>,
) {
    let options = sync_options(dev, &sync, stop, generation, applied_was);
    let said = sync_edit(&sync.targets, &sync.deps, &options).await;
    dev.core.last_sync_end.store(now_ms(), Ordering::SeqCst);
    if let Ok(said) = &said {
        synced_records(dev, &sync.targets, said);
    }
    match said {
        Err(error) => (Outcome::failed(error.to_string()), None, None),
        // An install that could not be run in the dev container: the edit is a real build after all.
        Ok(said) if said.build_instead.is_some() => {
            (reapply(dev, stop).await, said.build_instead, None)
        }
        Ok(said) if said.superseded => (superseded(), None, None),
        Ok(said) if said.ok => (Outcome::ok(), None, Some(said.synced)),
        Ok(said) => (
            Outcome {
                ok: false,
                service: said.service,
                lines: said.lines,
                ..Default::default()
            },
            None,
            None,
        ),
    }
}

/// What a sync leaves on record: the reloads seen (`S/dev.json`'s `seen`, and the evidence no later edit may use
/// again), the failures taken back for every service it made live, and the one it broke.
fn synced_records(dev: &Arc<DevLoop>, targets: &[EditTarget], said: &devmode::sync::SyncOutcome) {
    let command_of = |name: &str| {
        targets
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.command.clone())
            .unwrap_or_default()
    };
    let seen: Vec<(String, String, String)> = said
        .seen
        .iter()
        .map(|(name, at)| {
            (
                name.clone(),
                command_of(name),
                crate::commands::stack_engine::base::clock::iso(*at),
            )
        })
        .collect();
    devmode::state::record_seen(&dev.paths.state, &seen);
    {
        let mut evidence = dev.core.last_evidence.lock_anyway();
        for target in targets {
            if let Some(at) = said.seen.get(&target.name) {
                evidence.insert(target.key.clone(), *at);
            }
        }
    }
    for name in said.synced.keys() {
        super::docker_sync::say_dev_failed(dev, name, None);
    }
    // A service the sync saw answer healthy after its reload is not said down any longer, from now.
    let up = dev.up();
    for target in targets {
        if let Some(up) = &up
            && said.synced.get(&target.name).is_some_and(|s| s.confirmed)
        {
            up.confirmed_answering(&target.key, &target.name, now_ms());
        }
    }
    if !said.ok
        && let Some(service) = &said.service
    {
        if let (Some(up), Some(target)) = (&up, targets.iter().find(|t| &t.name == service)) {
            up.forget_confirmed(&target.key, &target.name);
        }
        let lines = devmode::classify::dev_failed_lines(said.lines.as_deref().unwrap_or_default());
        super::docker_sync::say_dev_failed(
            dev,
            service,
            Some(devmode::plan::FailedSaid {
                at: crate::commands::stack_engine::base::clock::now_iso(),
                lines,
            }),
        );
    }
}

/// What was pending, settled: applied up to `generation`.
fn applied_now(dev: &DevLoop, generation: u64) {
    dev.builder
        .pending
        .lock_anyway()
        .retain(|_, (raised, _)| *raised > generation);
}

/// Whether any of `paths` affects what runs: a path of the definition, or one under a service's source. With no plan
/// known, everything affects.
fn affects(dev: &DevLoop, paths: &[String]) -> bool {
    let Some(plan) = dev.applied_plan.plan() else {
        return true;
    };
    let contexts = contexts_of(&plan.root, &plan.services);
    let beside = |path: &str, directory: &str| {
        directory.is_empty()
            || directory == "."
            || path == directory
            || path.starts_with(&format!("{}/", directory.trim_end_matches('/')))
    };
    paths.iter().any(|path| {
        beside(path, IAC)
            || contexts
                .iter()
                .any(|(_, directory)| beside(path, directory))
    })
}

/// Docker could not be asked what runs (two listings failed): not applied, and not said to be stopped.
pub fn not_listed(project: &str) -> String {
    format!(
        "Docker could not say whether {project} is running (its container list could not be read, twice): not applying the change now; the next change applies it."
    )
}

pub fn not_running(project: &str) -> String {
    format!(
        "{project} is not running here any more: not applying the change. railway stack up starts it (and following) again."
    )
}

/// A build a newer generation stopped before it changed anything: neither applied nor failed.
fn superseded() -> Outcome {
    Outcome {
        ok: false,
        superseded: true,
        ..Default::default()
    }
}

pub async fn reapply(dev: &Arc<DevLoop>, stop: &CancellationToken) -> Outcome {
    reapply_with(dev, stop, None).await
}

/// The project as the plan in use names it, and its Compose project (slug); with no plan, the definition's name, else
/// the workspace directory's slug.
fn project_names(dev: &DevLoop) -> (String, String) {
    if let Some(plan) = dev.applied_plan.plan() {
        let project = if plan.project.is_empty() {
            plan.slug.clone()
        } else {
            plan.project.clone()
        };
        return (project, plan.slug.clone());
    }
    if let Some(name) = definition_name(dev) {
        let slug = shared_plan::project_slug(&name, None);
        return (name, slug);
    }
    let slug = dev
        .paths
        .project
        .file_name()
        .map(|name| crate::commands::stack_engine::base::slug::slugify(&name.to_string_lossy()))
        .unwrap_or_default();
    (slug.clone(), slug)
}

async fn reapply_with(
    dev: &Arc<DevLoop>,
    stop: &CancellationToken,
    same_data: Option<&str>,
) -> Outcome {
    let (project, slug) = project_names(dev);
    let docker = dev.docker();
    // A listing that fails is not known, never "not running": asked once more; still failing, the change is not applied
    // and the words say why.
    let Some(rows) = docker::containers_listed_again(&docker.run, &slug).await else {
        return Outcome::failed(not_listed(&project));
    };
    let running = rows.iter().any(|c| c.state == "running");
    if !running && same_data.is_none() {
        return Outcome::failed(not_running(&project));
    }
    // The plan in force: the workspace's Railway file's when it is the truth (railway_file.rs `source`, one rule), else
    // the plan applied (wire::plan_document).
    let plan = match dev.applied_plan.plan_document() {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            return Outcome::failed(format!(
                "{project} has no plan applied by this daemon: not applying the change. POST /plan/up brings it up."
            ));
        }
        Err(error) => return Outcome::failed(error),
    };
    let file_options = dev.applied_plan.file_options();
    let from_file = file_options.is_some();
    let Some(bring_ups) = dev
        .bring_ups
        .lock_anyway()
        .clone()
        .or_else(|| up::bring_ups_for(&dev.paths.state))
    else {
        return Outcome::failed("this daemon has no stack to apply the change with");
    };
    // A plan that came from an environment's snapshot is planned afresh for every apply, so overrides made since count:
    // `.railway/local.env` and `state.json` are read again (up.rs `plan_again_from_snapshot`). The file's plan is
    // already fresh (wire::file_plan); a plan handed in stays.
    let (plan, file_options) = match file_options {
        Some(options) => (plan, Some(options)),
        None => match up::plan_again_from_snapshot(&bring_ups, &dev.paths.project).await {
            Some(Ok((again, options))) => (again, Some(options)),
            Some(Err(error)) => return Outcome::failed(error),
            None => (plan, None),
        },
    };
    let options = file_options.unwrap_or_else(|| {
        shared_plan::read_applied_up(&dev.paths.state)
            .map(|applied| applied.options)
            .unwrap_or_default()
    });
    let request = BringUpRequest {
        plan,
        options,
        same_data: same_data.map(str::to_string),
        reapply: true,
    };
    let Some(mut done) = start_when_free(&bring_ups, request, stop).await else {
        return superseded();
    };
    // A closed channel is a job that ended without saying so: its record below says how.
    let _ = done.wait_for(|ended| *ended).await;
    match bring_ups.last().await {
        Some(job) if job.state == JobState::Done => {
            // What the apply wrote does not send the next asking back to node for the same plan.
            if from_file {
                dev.applied_plan.applied_from_file();
            }
            Outcome::ok()
        }
        Some(job) => {
            let failure = job.failure.unwrap_or_else(|| up::Failure {
                step: job.step.clone(),
                service: None,
                reason: "the apply failed".into(),
                lines: Vec::new(),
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
        None => Outcome::failed("the apply's job could not be read back"),
    }
}

/// One apply at a time: behind a bring-up of another plan, this one waits for it to end. The started job's end, or None
/// when a newer generation stopped the wait.
async fn start_when_free(
    bring_ups: &up::BringUps,
    request: BringUpRequest,
    stop: &CancellationToken,
) -> Option<tokio::sync::watch::Receiver<bool>> {
    loop {
        if stop.is_cancelled() {
            return None;
        }
        match bring_ups.start(request.clone()).await {
            Started::Job { done, .. } => return Some(done),
            Started::Busy(_) => {
                while bring_ups
                    .last()
                    .await
                    .is_some_and(|job| job.state == JobState::Running)
                {
                    if stop.is_cancelled() {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }
}

/// The `edit-live` line appended to the events file of the last `up` (`S/events.ndjson`), after its lines, never
/// emptied here. `run` is "" (no run of an `up`), `seq` follows the file's last line, `project` is the plan's slug.
fn emit_edit_live(dev: &DevLoop, generation: u64, ms: i64, synced: &BTreeMap<String, Synced>) {
    use std::io::Write;
    let Some(up) = dev.up() else { return };
    let file = dev.paths.state.join(up::EVENTS_FILE);
    let event = up.edit_live_fields(generation, ms, synced);
    let last_seq = std::fs::read_to_string(&file)
        // No events file yet, or one that cannot be read: the sequence starts at 1.
        .ok()
        .and_then(|text| {
            text.lines().rev().find_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()?
                    .get("seq")?
                    .as_u64()
            })
        })
        .unwrap_or(0);
    let project = dev
        .applied_plan
        .plan()
        .map(|p| p.slug.clone())
        .unwrap_or_default();
    let line = up::EventLine::new("", last_seq + 1, &project, event);
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut out) = options.open(file) {
        // The events file is the client's record; an edit stays live when its line cannot be written.
        let _ = out.write_all(line.text().as_bytes());
    }
}
