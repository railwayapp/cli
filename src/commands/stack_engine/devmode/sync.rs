//! Making an edit live without a build. Everything that asks Docker comes in through `SyncDeps`, so the rules are
//! tested without it. Per service, side by side: its pre-deploy command when the edit calls for it; for a command that
//! watches, its own reload is waited for in its output and its health asked; a command that does not reload is
//! restarted; a command that serves each request from the files needs nothing but health.

use crate::commands::stack_engine::base::lock::LockAnyway;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::classify::{
    EditTarget, cannot_import, imported_as_code, lockfile_named, never_loaded, sync_step,
};
use super::plan::DevReload;

/// How long, after a reload was seen in a service with no healthcheck, its watcher is given to say the
/// program exited.
pub const UNPROBED_RELOAD_SETTLE_MS: i64 = 1000;
pub const RELOAD_WAIT_MS: i64 = 5000;
/// How long the reload of a runtime's own watch form is waited for before its service is restarted.
pub const OWN_RELOAD_WAIT_MS: i64 = 1500;
/// How long a target whose every code file is another target's is waited for after that other's reload was seen: a
/// watcher of its own that reloads for the same file prints at about the same moment.
pub const NEIGHBOUR_GRACE_MS: i64 = 300;
pub const RELOAD_LATE_MS: i64 = 5000;
pub const RELOAD_HEALTH_MS: i64 = 15_000;
/// How long a reloaded or restarted service may be unhealthy before its output is read for an error.
pub const BROKEN_AFTER_MS: i64 = 500;

#[derive(Debug, Clone, Copy)]
pub struct OutputOptions<'a> {
    pub timeout_ms: i64,
    pub settle_ms: i64,
    pub signal: Option<&'a CancellationToken>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ran {
    pub ok: bool,
    pub lines: Vec<String>,
}

/// The answer of a restart or a start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bounced {
    pub ok: bool,
    pub detail: Option<String>,
    /// A time of `now()`'s clock from which what the restarted containers print is read.
    pub at: Option<i64>,
    /// For a start: false when Compose kept the container (it was of the plan after all).
    pub replaced: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Broken {
    pub why: String,
    pub lines: Vec<String>,
    pub exited: bool,
}

/// What Docker is asked while an edit is synced. Optional dependencies are `has_*` flags or methods whose default says
/// "absent".
#[async_trait]
pub trait SyncDeps: Send + Sync {
    /// The running containers of a service, by name.
    async fn containers(&self, key: &str) -> anyhow::Result<Vec<String>>;
    /// The time (of `now()`'s clock) of the last output EVERY one of `names` wrote at or after `since_ms`,
    /// once each has written and none has for `settle_ms`; None at the bound or when the signal is cancelled.
    async fn output_since(
        &self,
        names: &[String],
        since_ms: i64,
        options: OutputOptions<'_>,
    ) -> anyhow::Result<Option<i64>>;
    /// One asking: whether every container passes its own health check now.
    async fn healthy(&self, key: &str, names: &[String]) -> anyhow::Result<bool>;
    async fn restart(&self, names: &[String]) -> anyhow::Result<Bounced>;
    /// Whether `start` (a service started from the plan as last applied) is given.
    fn has_start(&self) -> bool {
        false
    }
    async fn start(&self, _key: &str) -> anyhow::Result<Bounced> {
        anyhow::bail!("this daemon cannot start a service from the plan")
    }
    /// Whether `behind` is given.
    fn has_behind(&self) -> bool {
        false
    }
    /// Whether the RUNNING containers are of an older configuration than the applied plan, and in what.
    async fn behind(&self, _key: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn pre_deploy(&self, key: &str) -> anyhow::Result<Ran>;
    async fn last_lines(&self, name: &str) -> anyhow::Result<Vec<String>>;
    /// Runs an install in every container of the service. None: this daemon cannot.
    async fn install(
        &self,
        _key: &str,
        _names: &[String],
        _command: &str,
    ) -> Option<anyhow::Result<Ran>> {
        None
    }
    /// The name of a lockfile in the service's source directory, when there is one.
    async fn lockfile(&self, _key: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    /// Whether a container is not running, or has printed what reads as an error since `since_ms`.
    async fn broken(&self, _names: &[String], _since_ms: i64) -> anyhow::Result<Option<Broken>> {
        Ok(None)
    }
    /// Whether a source file of the service names one of `paths`. None when it cannot be told.
    async fn named(&self, _key: &str, _paths: &[String]) -> anyhow::Result<Option<bool>> {
        Ok(None)
    }
    /// Whether `exited` is given.
    fn has_exited(&self) -> bool {
        false
    }
    /// For a service with no healthcheck: whether its program has exited under its watcher.
    async fn exited(&self, _key: &str, _names: &[String]) -> anyhow::Result<Option<Broken>> {
        Ok(None)
    }
    fn now(&self) -> i64;
    async fn sleep(&self, ms: i64);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SyncedHow {
    #[serde(rename = "reload seen")]
    ReloadSeen,
    #[serde(rename = "restarted")]
    Restarted,
    #[serde(rename = "served on request")]
    ServedOnRequest,
    #[serde(rename = "not confirmed")]
    NotConfirmed,
    #[serde(rename = "installed")]
    Installed,
    #[serde(rename = "pre-deploy run")]
    PreDeployRun,
    #[serde(rename = "not loaded")]
    NotLoaded,
    #[serde(rename = "next run")]
    NextRun,
}

/// How one service's edit became live (key order is what readers of the record see).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Synced {
    pub how: SyncedHow,
    pub confirmed: bool,
    pub said: String,
    pub ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub printed_after_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockfile_not_changed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_deploy: Option<String>,
    /// what the sync of this service spent its time on, in order (`{ step, ms }`), for an /edit that
    /// waits to say where its time went. Absent when nothing was timed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<Phase>,
}

/// One timed part of a service's sync.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Phase {
    pub step: String,
    pub ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    pub synced: BTreeMap<String, Synced>,
    /// Services whose dev command watches and whose reload was not seen.
    pub not_seen: Vec<String>,
    /// Services whose reload was seen, and when.
    pub seen: BTreeMap<String, i64>,
    /// An install could not be run in a dev container: the edit is a real image build after all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_instead: Option<String>,
}

impl Default for SyncOutcome {
    fn default() -> Self {
        SyncOutcome {
            ok: true,
            superseded: false,
            service: None,
            lines: None,
            synced: BTreeMap::new(),
            not_seen: Vec::new(),
            seen: BTreeMap::new(),
            build_instead: None,
        }
    }
}

type KeyFn = Box<dyn Fn(&str) -> i64 + Send + Sync>;
/// Told what a service's sync is doing now (`None`: nothing), by its key.
pub type OnStep = Box<dyn Fn(&str, Option<&str>) + Send + Sync>;

/// What a sync is given beside the edit.
pub struct SyncOptions {
    /// Per service key: output older than this is not this edit's.
    pub since: KeyFn,
    pub signal: Option<CancellationToken>,
    pub reload_ms: Option<i64>,
    pub health_ms: Option<i64>,
    pub start_ms: Option<KeyFn>,
    /// Edits arrived close together: output must also have gone quiet.
    pub overlap: bool,
    pub on_step: Option<OnStep>,
    /// The services whose dev server has been seen to reload since its containers last started. None:
    /// every service counts as seen.
    pub reloads: Option<Arc<Mutex<HashSet<String>>>>,
}

impl SyncOptions {
    pub fn since(ms: i64) -> Self {
        SyncOptions {
            since: Box::new(move |_: &str| ms),
            signal: None,
            reload_ms: None,
            health_ms: None,
            start_ms: None,
            overlap: false,
            on_step: None,
            reloads: None,
        }
    }
    fn cancelled(&self) -> bool {
        self.signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
    fn start_bound(&self, key: &str) -> i64 {
        self.start_ms.as_ref().map(|f| f(key)).unwrap_or(60_000)
    }
    fn step(&self, key: &str, what: Option<&str>) {
        if let Some(f) = &self.on_step {
            f(key, what);
        }
    }
}

enum Health {
    Healthy,
    Bound,
    Broken(Broken),
}

/// True when healthy; Bound at the bound; the reason when seen broken first (asked from BROKEN_AFTER_MS on).
async fn until_healthy(
    deps: &dyn SyncDeps,
    key: &str,
    names: &[String],
    ms: i64,
    since: Option<i64>,
) -> Health {
    let began = deps.now();
    let mut wait = 25;
    loop {
        if deps.healthy(key, names).await.unwrap_or(false) {
            return Health::Healthy;
        }
        if deps.now() - began >= ms {
            return Health::Bound;
        }
        if let Some(since) = since
            && deps.now() - began >= BROKEN_AFTER_MS
        {
            // A failed asking is no break seen: health is asked again.
            if let Some(broken) = deps.broken(names, since).await.ok().flatten() {
                // Asked once more: a server that printed a warning and came up is not broken.
                return if deps.healthy(key, names).await.unwrap_or(false) {
                    Health::Healthy
                } else {
                    Health::Broken(broken)
                };
            }
        }
        deps.sleep(wait).await;
        wait = (wait * 2).min(250);
    }
}

/// `Math.round(ms / 100) / 10`, as JavaScript would print it.
fn js_secs(ms: i64) -> String {
    let secs = (ms as f64 / 100.0).round() / 10.0;
    format!("{secs}")
}

fn last12(lines: &[String]) -> Vec<String> {
    lines[lines.len().saturating_sub(12)..].to_vec()
}

fn with_detail(detail: &Option<String>) -> String {
    detail
        .as_ref()
        .filter(|d| !d.is_empty())
        .map(|d| format!(": {d}"))
        .unwrap_or_default()
}

struct Shared {
    outcome: Mutex<SyncOutcome>,
    /// Paths whose reload a watcher of this edit was seen to make: the file is that service's.
    reloaded_for: Mutex<HashMap<String, String>>,
}

impl Shared {
    fn fail(&self, service: &str, lines: Vec<String>) {
        let mut outcome = self.outcome.lock_anyway();
        if outcome.ok {
            outcome.ok = false;
            outcome.service = Some(service.to_string());
            outcome.lines = Some(lines);
        }
    }
    fn drop_not_seen(&self, name: &str) {
        let mut outcome = self.outcome.lock_anyway();
        // The last entry of that name: right under interleaving.
        if let Some(at) = outcome.not_seen.iter().rposition(|n| n == name) {
            outcome.not_seen.remove(at);
        }
    }
}

/// Makes an edit live in each target without a build. A service that is not healthy afterwards is a failure
/// with its last lines. Cancelled (a newer edit arrived) before anything was restarted: `superseded`.
pub async fn sync_edit(
    targets: &[EditTarget],
    deps: &dyn SyncDeps,
    options: &SyncOptions,
) -> anyhow::Result<SyncOutcome> {
    let shared = Shared {
        outcome: Mutex::new(SyncOutcome::default()),
        reloaded_for: Mutex::new(HashMap::new()),
    };
    let results = futures::future::join_all(
        targets
            .iter()
            .enumerate()
            .map(|(index, target)| sync_target(index, target, targets, deps, options, &shared)),
    )
    .await;
    for target in targets {
        options.step(&target.key, None);
    }
    results.into_iter().collect::<anyhow::Result<Vec<()>>>()?;
    let mut outcome = shared
        .outcome
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    if !outcome.ok {
        outcome.superseded = false;
    }
    Ok(outcome)
}

async fn sync_target(
    index: usize,
    target: &EditTarget,
    targets: &[EditTarget],
    deps: &dyn SyncDeps,
    options: &SyncOptions,
    shared: &Shared,
) -> anyhow::Result<()> {
    let sync = TargetSync {
        index,
        target,
        targets,
        deps,
        options,
        shared,
        began: deps.now(),
        phases: Mutex::new(Vec::new()),
    };
    sync.run().await
}

/// One target's sync: the edit, the other targets of the same edit, and what has been timed so far.
struct TargetSync<'a> {
    index: usize,
    target: &'a EditTarget,
    targets: &'a [EditTarget],
    deps: &'a dyn SyncDeps,
    options: &'a SyncOptions,
    shared: &'a Shared,
    began: i64,
    phases: Mutex<Vec<Phase>>,
}

/// A step of a target's sync either settles it (`Break`) or hands on to the next step.
type Step<T = ()> = ControlFlow<(), T>;

impl TargetSync<'_> {
    fn name(&self) -> &str {
        &self.target.name
    }

    fn key(&self) -> &str {
        &self.target.key
    }

    fn timed(&self, step: &str, from: i64) {
        self.phases.lock_anyway().push(Phase {
            step: step.to_string(),
            ms: (self.deps.now() - from).max(0),
        });
    }

    fn done(
        &self,
        how: SyncedHow,
        confirmed: bool,
        said: String,
        printed_after_ms: Option<i64>,
        lockfile_not_changed: Option<String>,
    ) {
        self.shared.outcome.lock_anyway().synced.insert(
            self.name().to_string(),
            Synced {
                how,
                confirmed,
                said,
                ms: self.deps.now() - self.began,
                printed_after_ms,
                lockfile_not_changed,
                pre_deploy: self.target.pre_deploy_said.clone(),
                phases: self.phases.lock_anyway().clone(),
            },
        );
    }

    fn fail(&self, lines: Vec<String>) {
        self.shared.fail(self.name(), lines);
    }

    /// The edit's failure: `head`, then the last lines the service printed.
    fn fail_with(&self, head: String, lines: &[String]) {
        let mut all = vec![head];
        all.extend(last12(lines));
        self.fail(all);
    }

    /// The service's containers restart: its dev server has not reloaded since.
    fn forget_reload(&self) {
        if let Some(r) = &self.options.reloads {
            r.lock_anyway().remove(self.key());
        }
    }

    fn remember_reload(&self) {
        if let Some(r) = &self.options.reloads {
            r.lock_anyway().insert(self.key().to_string());
        }
    }

    fn reload_seen_at(&self, at: i64) {
        self.shared
            .outcome
            .lock_anyway()
            .seen
            .insert(self.name().to_string(), at);
        self.remember_reload();
    }

    fn superseded(&self) {
        self.shared.outcome.lock_anyway().superseded = true;
    }

    /// Waits for the service to answer healthy; when it does not, fails the edit with `broken` (given the reason
    /// it was seen broken) or `bound` (no answer in time) and its last lines.
    async fn healthy_or_fail(
        &self,
        names: &[String],
        bound_ms: i64,
        since: i64,
        broken: impl FnOnce(&str) -> String,
        bound: String,
    ) -> anyhow::Result<Step> {
        match until_healthy(self.deps, self.key(), names, bound_ms, Some(since)).await {
            Health::Healthy => Ok(ControlFlow::Continue(())),
            Health::Broken(up) => {
                self.fail_with(broken(&up.why), &up.lines);
                Ok(ControlFlow::Break(()))
            }
            Health::Bound => {
                let mut lines = vec![bound];
                if let Some(first) = names.first() {
                    lines.extend(self.deps.last_lines(first).await?);
                }
                self.fail(lines);
                Ok(ControlFlow::Break(()))
            }
        }
    }

    async fn run(&self) -> anyhow::Result<()> {
        if self.cron_waits_for_its_next_run() || self.run_pre_deploy().await?.is_break() {
            return Ok(());
        }
        let from = self.deps.now();
        let names = self.deps.containers(self.key()).await?;
        self.timed("its containers", from);
        if names.is_empty() {
            self.fail(vec![format!(
                "{} has no running container to reach with this edit",
                self.name()
            )]);
            return Ok(());
        }
        if self.replace_what_is_behind().await?.is_break() {
            return Ok(());
        }
        if let Some(only) = &self.target.only_pre_deploy {
            return self.only_pre_deploy(only, names).await;
        }
        if self.prose_nothing_loads().await {
            return Ok(());
        }
        if let Some(install) = &self.target.install {
            return self.install(install, &names).await;
        }
        if self.target.reload == DevReload::OnRequest {
            return self.served_on_request(&names).await;
        }
        let restarted_for = if self.target.reload == DevReload::Watches {
            match self.wait_for_its_reload(&names).await? {
                ControlFlow::Break(()) => return Ok(()),
                ControlFlow::Continue(why) => why,
            }
        } else {
            None
        };
        self.restart(&names, restarted_for).await
    }

    /// A cron service runs nothing between runs: a restart would be a run of the job nobody asked for.
    fn cron_waits_for_its_next_run(&self) -> bool {
        let (Some(cron), None) = (&self.target.cron, &self.target.install) else {
            return false;
        };
        let name = self.name();
        self.done(
            SyncedHow::NextRun,
            true,
            format!(
                "synced: {name} is a cron service ({cron}); nothing was restarted, and its next run starts from the files as they are"
            ),
            None,
            None,
        );
        true
    }

    async fn run_pre_deploy(&self) -> anyhow::Result<Step> {
        if !self.target.pre_deploy {
            return Ok(ControlFlow::Continue(()));
        }
        self.options.step(self.key(), Some(sync_step::PRE_DEPLOY));
        let from = self.deps.now();
        let ran = self.deps.pre_deploy(self.key()).await?;
        self.timed("pre-deploy", from);
        if ran.ok {
            return Ok(ControlFlow::Continue(()));
        }
        self.fail_with(
            format!("{}'s pre-deploy command failed on this edit", self.name()),
            &ran.lines,
        );
        Ok(ControlFlow::Break(()))
    }

    /// A bring-up that stopped at the pre-deploy step never replaced the service: what runs may be of the plan
    /// before it. It is replaced from the plan as last applied and waited healthy, and the result says so.
    async fn replace_what_is_behind(&self) -> anyhow::Result<Step> {
        let deps = self.deps;
        if !(self.target.pre_deploy && deps.has_behind() && deps.has_start()) {
            return Ok(ControlFlow::Continue(()));
        }
        // A failed asking is taken as "not behind": the sync goes on as it would with no answer.
        let Some(why) = deps.behind(self.key()).await.ok().flatten() else {
            return Ok(ControlFlow::Continue(()));
        };
        let name = self.name();
        let begun = deps.start(self.key()).await?;
        if !begun.ok {
            self.fail(vec![format!(
                "{name}'s pre-deploy command passed on this edit and {name}, which {why}, could not be replaced{}",
                with_detail(&begun.detail)
            )]);
            return Ok(ControlFlow::Break(()));
        }
        if begun.replaced == Some(false) {
            return Ok(ControlFlow::Continue(()));
        }
        let names = deps.containers(self.key()).await?;
        let at = deps.now();
        let up = self
            .healthy_or_fail(
                &names,
                self.options.start_bound(self.key()),
                at,
                |why| format!("{name}'s pre-deploy command passed on this edit and {name} failed when it was replaced: {why}"),
                format!("{name}'s pre-deploy command passed on this edit and {name} did not come up healthy when it was replaced"),
            )
            .await?;
        if up.is_continue() {
            let only = self
                .target
                .only_pre_deploy
                .as_ref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            self.done(
                SyncedHow::PreDeployRun,
                true,
                format!("pre-deploy run{only}; {name} {why}: replaced, healthy"),
                None,
                None,
            );
        }
        Ok(ControlFlow::Break(()))
    }

    /// Only migration-like paths changed: the pre-deploy command has run, and that is the whole of it.
    async fn only_pre_deploy(&self, only: &str, mut names: Vec<String>) -> anyhow::Result<()> {
        let (deps, key, name) = (self.deps, self.key(), self.name());
        if deps.healthy(key, &names).await.unwrap_or(false) {
            self.done(
                SyncedHow::PreDeployRun,
                true,
                format!("pre-deploy run: {only}"),
                None,
                None,
            );
            return Ok(());
        }
        // Not running: its last start stopped at this very step, which has now passed. Started from the plan as
        // last applied where the daemon can, never by restarting what an earlier bring-up left.
        let bounced = if deps.has_start() {
            deps.start(key).await?
        } else {
            deps.restart(&names).await?
        };
        if deps.has_start() && bounced.ok {
            names = deps.containers(key).await?;
        }
        if !bounced.ok {
            self.fail(vec![format!(
                "{name}'s pre-deploy command passed on this edit and {name}, which was not running, could not be started{}",
                with_detail(&bounced.detail)
            )]);
            return Ok(());
        }
        let at = deps.now();
        let up = self
            .healthy_or_fail(
                &names,
                self.options.start_bound(key),
                at,
                |why| format!("{name}'s pre-deploy command passed on this edit and {name} failed when it was started: {why}"),
                format!("{name}'s pre-deploy command passed on this edit and {name} did not come up healthy when it was started"),
            )
            .await?;
        if up.is_continue() {
            self.done(
                SyncedHow::PreDeployRun,
                true,
                format!(
                    "pre-deploy run: {only}; {name} was not running (its last start stopped at this step) and is started now, healthy"
                ),
                None,
                None,
            );
        }
        Ok(())
    }

    /// Prose that no source file of the service names: no running service loads it. True when said so.
    async fn prose_nothing_loads(&self) -> bool {
        let target = self.target;
        // A failed asking is "cannot be told": the edit is waited for as usual.
        if target.install.is_some()
            || target.paths.is_empty()
            || !target.paths.iter().all(|p| cannot_import(p))
            || self
                .deps
                .named(self.key(), &target.paths)
                .await
                .ok()
                .flatten()
                != Some(false)
        {
            return false;
        }
        let name = self.name();
        let files: Vec<&str> = target
            .paths
            .iter()
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect();
        self.done(
            SyncedHow::NotLoaded,
            false,
            format!(
                "not loaded: no running service loads {}{} (not a file {name}'s runtime imports, and no source file of {name} names {}); nothing was waited for or restarted",
                files.iter().take(3).copied().collect::<Vec<_>>().join(", "),
                and_more(files.len()),
                if files.len() > 1 { "them" } else { "it" }
            ),
            None,
            None,
        );
        true
    }

    /// A manifest or a lockfile changed: the same install in the dev containers' own dependency directory, then a
    /// restart (a watcher does not watch its dependencies).
    async fn install(&self, install: &str, names: &[String]) -> anyhow::Result<()> {
        let (deps, key, name) = (self.deps, self.key(), self.name());
        self.options.step(key, Some(sync_step::INSTALL));
        let installed = match deps.install(key, names, install).await {
            Some(result) => result?,
            None => Ran {
                ok: false,
                lines: vec!["this daemon cannot run an install in a container".into()],
            },
        };
        if !installed.ok {
            let mut outcome = self.shared.outcome.lock_anyway();
            if outcome.build_instead.is_none() {
                outcome.build_instead = Some(format!(
                    "{name}: `{install}` did not succeed in its dev container ({}), so its image is built",
                    installed
                        .lines
                        .last()
                        .map(String::as_str)
                        .unwrap_or("no output")
                ));
            }
            return Ok(());
        }
        self.forget_reload();
        let bounced = deps.restart(names).await?;
        if !bounced.ok {
            self.fail(vec![format!(
                "{name} could not be restarted after the install{}",
                with_detail(&bounced.detail)
            )]);
            return Ok(());
        }
        let at = deps.now();
        let up = self
            .healthy_or_fail(
                names,
                self.options.start_bound(key),
                at,
                |why| format!("{name} failed after its dependencies were installed: {why}"),
                format!("{name} did not come back healthy after its dependencies were installed"),
            )
            .await?;
        if up.is_break() {
            return Ok(());
        }
        // The install in place writes no lockfile, and the image's build installs from it frozen: a manifest
        // changed without it is said here, at the edit. A failed asking is taken as "no lockfile".
        let stale = if self
            .target
            .paths
            .iter()
            .any(|p| lockfile_named(p).is_some())
        {
            None
        } else {
            deps.lockfile(key).await.ok().flatten()
        };
        let said = match &stale {
            Some(stale) => format!("dependencies installed in the dev container; the production image is rebuilt before a check. {stale} was not changed by this edit: if the edit changed the dependencies, the image's build, which installs from the lockfile as it is (frozen), will refuse it, as production's would. Update {stale} in the same tree"),
            None => "dependencies installed in the dev container; the production image is rebuilt before a check".into(),
        };
        self.done(SyncedHow::Installed, true, said, None, stale);
        Ok(())
    }

    /// A dev command that serves each request from the files needs nothing but health.
    async fn served_on_request(&self, names: &[String]) -> anyhow::Result<()> {
        let bound = self.options.health_ms.unwrap_or(RELOAD_HEALTH_MS);
        if !matches!(
            until_healthy(self.deps, self.key(), names, bound, None).await,
            Health::Healthy
        ) {
            let mut lines = vec![format!("{} is not healthy after the edit", self.name())];
            if let Some(first) = names.first() {
                lines.extend(self.deps.last_lines(first).await?);
            }
            self.fail(lines);
            return Ok(());
        }
        self.done(
            SyncedHow::ServedOnRequest,
            false,
            "synced, reload not confirmed: its dev command serves the next request from the files as they are".into(),
            None,
            None,
        );
        Ok(())
    }

    /// The code files of this edit the service's runtime may load.
    fn loaded_here(&self) -> Vec<String> {
        self.target
            .paths
            .iter()
            .filter(|p| !never_loaded(p))
            .cloned()
            .collect()
    }

    /// A dev command that watches: its own reload is waited for in its output and its health asked. Settled, or
    /// handed on to a restart, with what the restart is for when it is not the plain one.
    async fn wait_for_its_reload(&self, names: &[String]) -> anyhow::Result<Step<Option<String>>> {
        let (target, options) = (self.target, self.options);
        // A runtime's own watch form follows the files it imports: its reload is waited for a shorter while, and
        // when none is seen the service is restarted.
        let own = target.reload == DevReload::Watches && target.own;
        let unfollowed = own && target.paths.iter().any(|p| !never_loaded(p));
        let seen_before = options
            .reloads
            .as_ref()
            .map(|r| r.lock_anyway().contains(self.key()))
            .unwrap_or(true);
        let reload_ms = if own && seen_before {
            options
                .reload_ms
                .unwrap_or(RELOAD_WAIT_MS)
                .min(OWN_RELOAD_WAIT_MS)
        } else {
            options.reload_ms.unwrap_or(RELOAD_WAIT_MS)
        };
        let since = (options.since)(self.key());
        options.step(self.key(), Some(sync_step::RELOAD));
        let (at, reload_ms) = self
            .output_after_the_write(names, since, reload_ms, unfollowed)
            .await?;
        if let Some(at) = at {
            self.reload_seen(names, since, at).await?;
            return Ok(ControlFlow::Break(()));
        }
        self.no_reload_seen(names, since, reload_ms, unfollowed)
            .await
    }

    /// When the service printed after the write (its reload), within `reload_ms`; and the wait that was had, for
    /// what is said of it.
    async fn output_after_the_write(
        &self,
        names: &[String],
        since: i64,
        reload_ms: i64,
        unfollowed: bool,
    ) -> anyhow::Result<(Option<i64>, i64)> {
        let (deps, target, options) = (self.deps, self.target, self.options);
        let from = deps.now();
        // A target every code file of which is another target's (its command names it, or its watcher reloaded for
        // it on this edit) is waited for only a grace after that other's reload, not the whole bound: a web edit in
        // a directory a worker shares answered after five seconds for the worker.
        let loaded_here = self.loaded_here();
        let covered = || {
            let reloaded = self.shared.reloaded_for.lock_anyway();
            unfollowed
                && !loaded_here.is_empty()
                && loaded_here.iter().all(|p| {
                    imported_as_code(p)
                        && !target.entry.contains(p)
                        && reloaded.get(p).is_some_and(|n| n.as_str() != self.name())
                })
        };
        let waiting = options
            .signal
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        let output = deps.output_since(
            names,
            since,
            OutputOptions {
                timeout_ms: reload_ms,
                settle_ms: if options.overlap { 300 } else { 0 },
                signal: Some(&waiting),
            },
        );
        // Looked for only where it can be so: another target, and every code file one this target's command does
        // not name.
        let may_be_another = unfollowed
            && self.targets.len() > 1
            && !loaded_here.is_empty()
            && loaded_here
                .iter()
                .all(|p| imported_as_code(p) && !target.entry.contains(p));
        let another = async {
            if !may_be_another {
                return std::future::pending::<()>().await;
            }
            loop {
                if covered() {
                    deps.sleep(NEIGHBOUR_GRACE_MS).await;
                    return;
                }
                deps.sleep(25).await;
            }
        };
        let at = tokio::select! {
            at = output => at?,
            _ = another => {
                waiting.cancel();
                None
            }
        };
        let reload_ms = if at.is_none() && !options.cancelled() && covered() {
            (deps.now() - from).max(0)
        } else {
            reload_ms
        };
        self.timed("the wait for its reload to be seen", from);
        Ok((at, reload_ms))
    }

    /// Its reload was seen at `at`: live when it answers healthy (or, with no healthcheck, its program still runs).
    async fn reload_seen(&self, names: &[String], since: i64, at: i64) -> anyhow::Result<()> {
        let (deps, key, name, options) = (self.deps, self.key(), self.name(), self.options);
        {
            let mut reloaded = self.shared.reloaded_for.lock_anyway();
            for path in &self.target.paths {
                reloaded.insert(path.clone(), name.to_string());
            }
        }
        let from = deps.now();
        let health_ms = options.health_ms.unwrap_or(RELOAD_HEALTH_MS);
        let health = until_healthy(deps, key, names, health_ms, Some(since)).await;
        self.timed("its health after the reload", from);
        // Not yet healthy at the bound, and nothing it printed reads as an error (that is Broken): on a starved
        // machine a reload that answers slowly is not a failed edit (with many clones editing at once, a service can answer 200 in
        // its log and still give no healthy answer in 15 s). Made live, said not
        // confirmed; the standing check says it if it does not come up.
        let health_unconfirmed = match health {
            Health::Healthy => false,
            Health::Broken(up) => {
                self.fail_with(
                    format!("{name}'s dev server failed after the edit: {}", up.why),
                    &up.lines,
                );
                return Ok(());
            }
            Health::Bound => true,
        };
        if self.target.unprobed && deps.has_exited() && self.exited_in_the_settle(names).await {
            return Ok(());
        }
        self.reload_seen_at(at);
        let said = if health_unconfirmed {
            format!(
                "the dev server's own reload was seen in its output after the write; it had not answered healthy {} s after it, and nothing it printed reads as an error (a slow machine): made live, not confirmed",
                js_secs(health_ms)
            )
        } else if self.target.unprobed {
            format!(
                "the dev server's own reload was seen in its output after the write, and its program was still running {} s later (it has no healthcheck to ask)",
                UNPROBED_RELOAD_SETTLE_MS / 1000
            )
        } else {
            "the dev server's own reload was seen in its output after the write, and it is healthy"
                .into()
        };
        self.done(
            SyncedHow::ReloadSeen,
            !health_unconfirmed,
            said,
            Some((at - since).max(0)),
            None,
        );
        Ok(())
    }

    /// No healthcheck: the watcher is given a moment to say the program exited. True when it did (the edit failed).
    async fn exited_in_the_settle(&self, names: &[String]) -> bool {
        let settle_from = self.deps.now();
        let _settled = SettleTimed(self, settle_from);
        loop {
            // A failed asking is no exit seen: asked again until the settle ends.
            if let Some(gone) = self.deps.exited(self.key(), names).await.ok().flatten() {
                self.fail_with(
                    format!(
                        "{}'s program failed after the edit: {}",
                        self.name(),
                        gone.why
                    ),
                    &gone.lines,
                );
                return true;
            }
            if self.deps.now() - settle_from >= UNPROBED_RELOAD_SETTLE_MS {
                return false;
            }
            self.deps.sleep(100).await;
        }
    }

    fn unconfirmed(&self, reload_ms: i64) {
        self.done(
            SyncedHow::NotConfirmed,
            false,
            format!(
                "synced, reload not confirmed: its dev server printed nothing in {} s after the write and is healthy (a file it does not load reloads nothing)",
                js_secs(reload_ms)
            ),
            None,
            None,
        );
    }

    /// No reload seen within the wait.
    async fn no_reload_seen(
        &self,
        names: &[String],
        since: i64,
        reload_ms: i64,
        unfollowed: bool,
    ) -> anyhow::Result<Step<Option<String>>> {
        // A newer edit arrived while its reload was waited for: nothing was restarted.
        if self.options.cancelled() {
            self.superseded();
            return Ok(ControlFlow::Break(()));
        }
        let name = self.name();
        self.shared
            .outcome
            .lock_anyway()
            .not_seen
            .push(name.to_string());
        if self.deps.healthy(self.key(), names).await.unwrap_or(false) {
            if !unfollowed {
                self.unconfirmed(reload_ms);
                return Ok(ControlFlow::Break(()));
            }
            if self.loaded_by_another(reload_ms) {
                return Ok(ControlFlow::Break(()));
            }
            self.shared.drop_not_seen(name);
            return Ok(ControlFlow::Continue(Some(format!(
                "restarted: the file is not one the watcher follows ({} follows the files it imports, and printed nothing in {} s after the write); its containers were restarted and are healthy",
                self.target.command.as_deref().unwrap_or("undefined"),
                js_secs(reload_ms)
            ))));
        }
        self.late_reload(names, since, reload_ms).await
    }

    /// Several services made from one directory: a code file that is another service's own is not this service's,
    /// and it is not restarted for it. True when every file of the edit is another's (said so).
    fn loaded_by_another(&self, reload_ms: i64) -> bool {
        let (target, name) = (self.target, self.name());
        let loaded: Vec<&String> = target.paths.iter().filter(|p| !never_loaded(p)).collect();
        let reloaded = self.shared.reloaded_for.lock_anyway().clone();
        let of_another = |path: &String| -> Option<String> {
            if target.entry.contains(path) {
                return None;
            }
            self.targets
                .iter()
                .enumerate()
                .find(|(i, other)| {
                    *i != self.index && other.paths.contains(path) && other.entry.contains(path)
                })
                .map(|(_, other)| other.name.clone())
                .or_else(|| reloaded.get(path).filter(|n| n.as_str() != name).cloned())
        };
        let mut whose: Vec<String> = Vec::new();
        for path in &loaded {
            match of_another(path) {
                Some(w) if imported_as_code(path) => {
                    if !whose.contains(&w) {
                        whose.push(w);
                    }
                }
                _ => return false,
            }
        }
        if loaded.is_empty() {
            return false;
        }
        self.shared.drop_not_seen(name);
        self.done(
            SyncedHow::NotLoaded,
            false,
            format!(
                "not loaded: {}{} {} {}'s (named by its command, or its watcher reloaded for it), and {name}'s watcher, which follows the files its program imports, printed nothing in {} s after the write; {name} was not restarted",
                loaded.iter().take(3).map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                and_more(loaded.len()),
                if loaded.len() > 1 { "are" } else { "is" },
                whose.join(" and "),
                js_secs(reload_ms)
            ),
            None,
            None,
        );
        true
    }

    /// Not healthy at the bound, and not exited: a reload that began late. Given as long again.
    async fn late_reload(
        &self,
        names: &[String],
        since: i64,
        reload_ms: i64,
    ) -> anyhow::Result<Step<Option<String>>> {
        let (deps, options) = (self.deps, self.options);
        match until_healthy(deps, self.key(), names, RELOAD_LATE_MS, Some(since)).await {
            Health::Healthy => {
                // Healthy again: its line may not have reached the daemon yet. Watched for until RELOAD_WAIT_MS after
                // the write, a second at least.
                let left =
                    1000.max(options.reload_ms.unwrap_or(RELOAD_WAIT_MS) - (deps.now() - since));
                let at = deps
                    .output_since(
                        names,
                        since,
                        OutputOptions {
                            timeout_ms: left,
                            settle_ms: 0,
                            signal: options.signal.as_ref(),
                        },
                    )
                    .await?;
                if options.cancelled() {
                    self.superseded();
                    return Ok(ControlFlow::Break(()));
                }
                let Some(at) = at else {
                    self.unconfirmed(reload_ms);
                    return Ok(ControlFlow::Break(()));
                };
                self.reload_seen_at(at);
                self.shared.drop_not_seen(self.name());
                self.done(
                    SyncedHow::ReloadSeen,
                    true,
                    "the dev server's own reload was seen in its output after the write (late), and it is healthy".into(),
                    Some((at - since).max(0)),
                    None,
                );
                Ok(ControlFlow::Break(()))
            }
            Health::Broken(late) if !late.exited => {
                self.fail_with(
                    format!(
                        "{}'s dev server failed after the edit: {}",
                        self.name(),
                        late.why
                    ),
                    &late.lines,
                );
                Ok(ControlFlow::Break(()))
            }
            _ => Ok(ControlFlow::Continue(None)),
        }
    }

    /// A command that does not reload, or a reload not seen: its containers are restarted and waited healthy.
    async fn restart(&self, names: &[String], restarted_for: Option<String>) -> anyhow::Result<()> {
        let (deps, key, name) = (self.deps, self.key(), self.name());
        self.options.step(key, Some(sync_step::RESTART));
        self.forget_reload();
        let from = deps.now();
        let restarted = deps.restart(names).await?;
        self.timed("its restart", from);
        if !restarted.ok {
            self.fail(vec![format!(
                "{name} could not be restarted{}",
                with_detail(&restarted.detail)
            )]);
            return Ok(());
        }
        let restarted_at = restarted.at.unwrap_or_else(|| deps.now());
        let from = deps.now();
        let health = until_healthy(
            deps,
            key,
            names,
            self.options.start_bound(key),
            Some(restarted_at),
        )
        .await;
        self.timed("its health after the restart", from);
        match health {
            Health::Healthy => {}
            Health::Broken(back) => {
                self.fail_with(
                    format!(
                        "{name} failed after it was restarted on the edit: {}",
                        back.why
                    ),
                    &back.lines,
                );
                return Ok(());
            }
            Health::Bound => {
                let mut lines = vec![format!(
                    "{name} did not come back healthy after it was restarted on the edit"
                )];
                if let Some(first) = names.first() {
                    lines.extend(deps.last_lines(first).await?);
                }
                self.fail(lines);
                return Ok(());
            }
        }
        let said = restarted_for.unwrap_or_else(|| {
            if self.target.reload == DevReload::Watches {
                "its dev server was not healthy after the edit and no reload was seen, so its containers were restarted and are healthy".into()
            } else {
                "its containers were restarted on the edit and are healthy".into()
            }
        });
        self.done(SyncedHow::Restarted, true, said, None, None);
        Ok(())
    }
}

/// " and N more" past the first three of `count`, or nothing.
fn and_more(count: usize) -> String {
    if count > 3 {
        format!(" and {} more", count - 3)
    } else {
        String::new()
    }
}

/// Times the unprobed settle when it ends, however it ends.
struct SettleTimed<'a, 'b>(&'a TargetSync<'b>, i64);

impl Drop for SettleTimed<'_, '_> {
    fn drop(&mut self) {
        self.0.timed("the settle (no healthcheck to ask)", self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::stack_engine::devmode::classify::{
        EnvDiffers, behind_said, classify_edit,
    };
    use crate::commands::stack_engine::devmode::plan::tests::shared_plan;

    type Overriding<A, R> = Box<dyn Fn(&Fake, A) -> R + Send + Sync>;
    type Over<A, R> = Option<Overriding<A, R>>;

    /// Boxes an override, with its closure's signature taken from the bound (higher-ranked over `&Fake`).
    fn over<A, R, F>(f: F) -> Overriding<A, R>
    where
        F: Fn(&Fake, A) -> R + Send + Sync + 'static,
    {
        Box::new(f)
    }

    /// Docker, as a script: what each service does after an edit.
    #[derive(Default)]
    struct Script {
        reloads_at: HashMap<String, Option<i64>>,
        healthy_after: HashMap<String, i64>,
        broken: HashMap<String, String>,
        pre_deploy_fails: bool,
        restart_fails: bool,
    }

    #[derive(Default)]
    struct Fake {
        script: Script,
        clock: Mutex<i64>,
        did: Mutex<Vec<String>>,
        restarted_at: Mutex<HashMap<String, i64>>,
        output_since: Over<(Vec<String>, i64, i64, i64), Option<i64>>,
        healthy: Over<String, bool>,
        restart: Over<Vec<String>, Bounced>,
        start: Over<String, Bounced>,
        behind: Over<String, Option<String>>,
        broken: Over<(Vec<String>, i64), Option<Broken>>,
        install: Over<(String, Vec<String>, String), Ran>,
        lockfile: Over<String, Option<String>>,
        named: Over<Vec<String>, Option<bool>>,
        exited: Over<String, Option<Broken>>,
        containers: Over<String, Vec<String>>,
    }

    fn service_of(name: &str) -> String {
        name.split('-').nth(1).unwrap_or("").to_string()
    }

    impl Fake {
        fn new(script: Script) -> Self {
            Fake {
                script,
                clock: Mutex::new(1000),
                ..Default::default()
            }
        }
        fn now_(&self) -> i64 {
            *self.clock.lock().unwrap()
        }
        fn did(&self) -> Vec<String> {
            self.did.lock().unwrap().clone()
        }
        fn push(&self, line: String) {
            self.did.lock().unwrap().push(line);
        }
        fn base_output_since(
            &self,
            names: &[String],
            since: i64,
            timeout: i64,
            settle: i64,
        ) -> Option<i64> {
            self.push(format!(
                "wait {} since {since} settle {settle}",
                names.join(",")
            ));
            match self
                .script
                .reloads_at
                .get(&service_of(&names[0]))
                .copied()
                .flatten()
            {
                None => {
                    *self.clock.lock().unwrap() += timeout;
                    None
                }
                Some(at) => {
                    let mut clock = self.clock.lock().unwrap();
                    *clock = (*clock).max(at);
                    Some(at)
                }
            }
        }
        fn base_healthy(&self, key: &str) -> bool {
            let restarted = self
                .restarted_at
                .lock()
                .unwrap()
                .get(key)
                .copied()
                .unwrap_or(0);
            self.now_() >= restarted + self.script.healthy_after.get(key).copied().unwrap_or(0)
                && !self.script.broken.contains_key(key)
        }
        fn base_restart(&self, names: &[String]) -> Bounced {
            self.push(format!("restart {}", names.join(",")));
            let now = self.now_();
            for name in names {
                self.restarted_at
                    .lock()
                    .unwrap()
                    .insert(service_of(name), now);
            }
            if self.script.restart_fails {
                Bounced {
                    ok: false,
                    detail: Some("no such container".into()),
                    ..Default::default()
                }
            } else {
                Bounced {
                    ok: true,
                    ..Default::default()
                }
            }
        }
    }

    #[async_trait]
    impl SyncDeps for Fake {
        async fn containers(&self, key: &str) -> anyhow::Result<Vec<String>> {
            Ok(match &self.containers {
                Some(f) => f(self, key.to_string()),
                None => vec![format!("p-{key}-1")],
            })
        }
        async fn output_since(
            &self,
            names: &[String],
            since_ms: i64,
            options: OutputOptions<'_>,
        ) -> anyhow::Result<Option<i64>> {
            tokio::task::yield_now().await;
            Ok(match &self.output_since {
                Some(f) => f(
                    self,
                    (
                        names.to_vec(),
                        since_ms,
                        options.timeout_ms,
                        options.settle_ms,
                    ),
                ),
                None => {
                    self.base_output_since(names, since_ms, options.timeout_ms, options.settle_ms)
                }
            })
        }
        async fn healthy(&self, key: &str, _names: &[String]) -> anyhow::Result<bool> {
            Ok(match &self.healthy {
                Some(f) => f(self, key.to_string()),
                None => self.base_healthy(key),
            })
        }
        async fn restart(&self, names: &[String]) -> anyhow::Result<Bounced> {
            Ok(match &self.restart {
                Some(f) => f(self, names.to_vec()),
                None => self.base_restart(names),
            })
        }
        fn has_start(&self) -> bool {
            self.start.is_some()
        }
        async fn start(&self, key: &str) -> anyhow::Result<Bounced> {
            Ok(self.start.as_ref().unwrap()(self, key.to_string()))
        }
        fn has_behind(&self) -> bool {
            self.behind.is_some()
        }
        async fn behind(&self, key: &str) -> anyhow::Result<Option<String>> {
            Ok(self.behind.as_ref().unwrap()(self, key.to_string()))
        }
        async fn pre_deploy(&self, key: &str) -> anyhow::Result<Ran> {
            self.push(format!("pre-deploy {key}"));
            Ok(if self.script.pre_deploy_fails {
                Ran {
                    ok: false,
                    lines: vec!["relation exists".into()],
                }
            } else {
                Ran {
                    ok: true,
                    lines: vec![],
                }
            })
        }
        async fn last_lines(&self, name: &str) -> anyhow::Result<Vec<String>> {
            Ok(vec![format!("last line of {name}")])
        }
        async fn install(
            &self,
            key: &str,
            names: &[String],
            command: &str,
        ) -> Option<anyhow::Result<Ran>> {
            self.install.as_ref().map(|f| {
                Ok(f(
                    self,
                    (key.to_string(), names.to_vec(), command.to_string()),
                ))
            })
        }
        async fn lockfile(&self, key: &str) -> anyhow::Result<Option<String>> {
            Ok(self
                .lockfile
                .as_ref()
                .and_then(|f| f(self, key.to_string())))
        }
        async fn broken(&self, names: &[String], since_ms: i64) -> anyhow::Result<Option<Broken>> {
            if let Some(f) = &self.broken {
                return Ok(f(self, (names.to_vec(), since_ms)));
            }
            Ok(self
                .script
                .broken
                .get(&service_of(&names[0]))
                .map(|why| Broken {
                    why: why.clone(),
                    lines: vec!["SyntaxError: Unexpected token".into()],
                    exited: false,
                }))
        }
        async fn named(&self, _key: &str, paths: &[String]) -> anyhow::Result<Option<bool>> {
            Ok(self.named.as_ref().and_then(|f| f(self, paths.to_vec())))
        }
        fn has_exited(&self) -> bool {
            self.exited.is_some()
        }
        async fn exited(&self, key: &str, _names: &[String]) -> anyhow::Result<Option<Broken>> {
            Ok(self.exited.as_ref().unwrap()(self, key.to_string()))
        }
        fn now(&self) -> i64 {
            self.now_()
        }
        async fn sleep(&self, ms: i64) {
            *self.clock.lock().unwrap() += ms;
            tokio::task::yield_now().await;
        }
    }

    fn reloads(pairs: &[(&str, Option<i64>)]) -> HashMap<String, Option<i64>> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }
    fn after(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }
    fn broke(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }
    fn target(key: &str, f: impl FnOnce(&mut EditTarget)) -> EditTarget {
        let mut t = EditTarget::new(key);
        f(&mut t);
        t
    }
    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    async fn sync(targets: &[EditTarget], fake: &Fake, options: SyncOptions) -> SyncOutcome {
        sync_edit(targets, fake, &options).await.unwrap()
    }
    fn with_reload_ms(ms: i64) -> SyncOptions {
        SyncOptions {
            reload_ms: Some(ms),
            ..SyncOptions::since(1100)
        }
    }
    const BROKEN_WHY: &str = "what it printed since the edit reads as an error";

    /// A fake whose service `key` prints its reload at `at` (None: it never prints one).
    fn reloading(key: &str, at: Option<i64>) -> Fake {
        Fake::new(Script {
            reloads_at: reloads(&[(key, at)]),
            ..Default::default()
        })
    }
    /// An install that passes in every container.
    fn install_ok() -> Over<(String, Vec<String>, String), Ran> {
        Some(over(|_, _| Ran {
            ok: true,
            lines: vec![],
        }))
    }
    fn restarted_any(fake: &Fake) -> bool {
        fake.did().iter().any(|d| d.starts_with("restart"))
    }

    // Dev mode: an edit is live when the dev server's own reload is seen in its output after the write and it is
    // healthy; never before
    #[tokio::test]
    async fn live_when_its_own_reload_is_seen() {
        let fake = Arc::new(Fake::new(Script {
            reloads_at: reloads(&[("api", Some(1400))]),
            healthy_after: after(&[("api", 1450)]),
            ..Default::default()
        }));
        let options = SyncOptions::since(1100);
        let outcome = sync_edit(&[target("api", |_| {})], fake.as_ref(), &options)
            .await
            .unwrap();
        let api = &outcome.synced["api"];
        assert_eq!(
            (outcome.ok, api.how, api.confirmed),
            (true, SyncedHow::ReloadSeen, true)
        );
        assert_eq!(
            outcome.seen,
            [("api".to_string(), 1400)].into_iter().collect()
        );
        assert!(outcome.not_seen.is_empty());
        assert_eq!(fake.did(), vec!["wait p-api-1 since 1100 settle 0"]);
        let overlapped = reloading("api", Some(1400));
        sync(
            &[target("api", |_| {})],
            &overlapped,
            SyncOptions {
                overlap: true,
                ..SyncOptions::since(1100)
            },
        )
        .await;
        assert_eq!(overlapped.did(), vec!["wait p-api-1 since 1100 settle 300"]);
    }

    // Dev mode: no reload seen and the service healthy: nothing is restarted
    #[tokio::test]
    async fn no_reload_seen_and_healthy_restarts_nothing() {
        let silent = Fake::new(Script::default());
        let missed = sync(
            &[target("api", |t| t.paths = paths(&["README.md"]))],
            &silent,
            with_reload_ms(5000),
        )
        .await;
        let api = &missed.synced["api"];
        assert_eq!(
            (missed.ok, api.how, api.confirmed, missed.not_seen.clone()),
            (
                true,
                SyncedHow::NotConfirmed,
                false,
                vec!["api".to_string()]
            )
        );
        assert!(missed.seen.is_empty());
        assert_eq!(silent.did(), vec!["wait p-api-1 since 1100 settle 0"]);

        let down = Fake::new(Script {
            healthy_after: after(&[("api", 20_000)]),
            ..Default::default()
        });
        let bounced = sync(&[target("api", |_| {})], &down, with_reload_ms(5000)).await;
        let api = &bounced.synced["api"];
        assert_eq!(
            (bounced.ok, api.how, api.confirmed),
            (true, SyncedHow::Restarted, true)
        );
        assert_eq!(
            down.did(),
            vec!["wait p-api-1 since 1100 settle 0", "restart p-api-1"]
        );

        // A reload printed after the first wait is still this edit's: seen, nothing restarted.
        let asked = Mutex::new(0);
        let slow = Fake {
            output_since: Some(over(
                move |f, (names, since, timeout, settle): (Vec<String>, i64, i64, i64)| {
                    let mut asked = asked.lock().unwrap();
                    *asked += 1;
                    if *asked == 1 {
                        f.base_output_since(&names, since, timeout, settle)
                    } else {
                        Some(7600)
                    }
                },
            )),
            ..Fake::new(Script {
                healthy_after: after(&[("api", 8000)]),
                ..Default::default()
            })
        };
        let late = sync(&[target("api", |_| {})], &slow, with_reload_ms(5000)).await;
        let api = &late.synced["api"];
        assert_eq!(
            (late.ok, api.how, api.confirmed),
            (true, SyncedHow::ReloadSeen, true)
        );
        assert_eq!(late.seen, [("api".to_string(), 7600)].into_iter().collect());
        assert!(late.not_seen.is_empty());
        assert_eq!(slow.did(), vec!["wait p-api-1 since 1100 settle 0"]);

        let gone = Fake {
            broken: Some(over(|f, _| {
                if f.did().contains(&"restart p-api-1".to_string()) {
                    None
                } else {
                    Some(Broken {
                        why: "its container is not running".into(),
                        lines: vec![],
                        exited: true,
                    })
                }
            })),
            ..Fake::new(Script {
                healthy_after: after(&[("api", 20_000)]),
                ..Default::default()
            })
        };
        let exited = sync(&[target("api", |_| {})], &gone, with_reload_ms(5000)).await;
        assert_eq!(
            (
                exited.ok,
                exited.synced["api"].how,
                gone.did().last().cloned()
            ),
            (true, SyncedHow::Restarted, Some("restart p-api-1".into()))
        );
        assert!(
            gone.now_() < 1000 + 5000 + 2000 + 20_000 + 500,
            "restarted soon after the bound"
        );

        let floor = Fake::new(Script::default());
        let restarted = sync(
            &[target("api", |t| t.reload = DevReload::None)],
            &floor,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (
                restarted.synced["api"].how,
                restarted.not_seen.len(),
                floor.did()
            ),
            (SyncedHow::Restarted, 0, vec!["restart p-api-1".to_string()])
        );

        let php = Fake::new(Script::default());
        let served = sync(
            &[target("api", |t| t.reload = DevReload::OnRequest)],
            &php,
            SyncOptions::since(1100),
        )
        .await;
        let api = &served.synced["api"];
        assert_eq!(
            (served.ok, api.how, api.confirmed, php.did().len()),
            (true, SyncedHow::ServedOnRequest, false, 0)
        );
    }

    // Dev mode: a broken save is known as fast as a good one
    #[tokio::test]
    async fn a_broken_save_is_known_fast() {
        let docker = Fake {
            output_since: Some(over(
                |f, (names, since, timeout, settle): (Vec<String>, i64, i64, i64)| {
                    if names[0] == "p-web-1" {
                        Some(1400)
                    } else {
                        f.base_output_since(&names, since, timeout, settle)
                    }
                },
            )),
            ..Fake::new(Script {
                reloads_at: reloads(&[("api", Some(1400))]),
                broken: broke(&[("api", BROKEN_WHY)]),
                ..Default::default()
            })
        };
        let outcome = sync(
            &[target("api", |_| {}), target("web", |_| {})],
            &docker,
            SyncOptions {
                health_ms: Some(15_000),
                ..SyncOptions::since(1100)
            },
        )
        .await;
        assert_eq!(
            (outcome.ok, outcome.service.as_deref()),
            (false, Some("api"))
        );
        assert_eq!(
            outcome.lines.unwrap(),
            vec![
                format!("api's dev server failed after the edit: {BROKEN_WHY}"),
                "SyntaxError: Unexpected token".into()
            ]
        );
        assert!(
            docker.now_() < 1400 + 2000,
            "known in {} ms",
            docker.now_() - 1400
        );
        assert_eq!(outcome.synced["web"].how, SyncedHow::ReloadSeen);
    }

    /// An edit that calls only for api's pre-deploy command (`p` is a migration).
    fn only_pre_deploy(p: &str) -> EditTarget {
        target("api", |t| {
            t.paths = paths(&[p]);
            t.pre_deploy = true;
            t.pre_deploy_said = Some(format!("run: {p} changed"));
            t.only_pre_deploy = Some(p.into());
        })
    }

    // Dev mode: the pre-deploy command runs first when the edit calls for it, and its failure is the edit's
    #[tokio::test]
    async fn the_pre_deploy_runs_first() {
        let docker = reloading("api", Some(1400));
        let ran = sync(
            &[target("api", |t| {
                t.pre_deploy = true;
                t.pre_deploy_said = Some("run: migrations/2.sql changed".into());
            })],
            &docker,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (
                ran.ok,
                docker.did()[0].as_str(),
                ran.synced["api"].pre_deploy.as_deref()
            ),
            (
                true,
                "pre-deploy api",
                Some("run: migrations/2.sql changed")
            )
        );

        // Only a migration changed: the pre-deploy command is the whole of it, no reload is waited for.
        let only = reloading("api", None);
        let migrated = sync(
            &[only_pre_deploy("migrations/2.sql")],
            &only,
            with_reload_ms(5000),
        )
        .await;
        let s = &migrated.synced["api"];
        assert_eq!(
            (migrated.ok, s.how, s.confirmed, only.did()),
            (
                true,
                SyncedHow::PreDeployRun,
                true,
                vec!["pre-deploy api".to_string()]
            )
        );
        assert!(s.ms < 1000);

        // Its failure is the edit's, with what it printed; nothing runs after it.
        let failing = Fake::new(Script {
            pre_deploy_fails: true,
            ..Default::default()
        });
        let failed = sync(
            &[target("api", |t| t.pre_deploy = true)],
            &failing,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!((failed.ok, failed.service.as_deref()), (false, Some("api")));
        assert_eq!(
            failed.lines.unwrap().last().map(String::as_str),
            Some("relation exists")
        );
        assert_eq!(failing.did(), vec!["pre-deploy api"]);

        // No pre-deploy on the edit: whether what runs is behind the plan is not asked.
        let asked = Arc::new(Mutex::new(0));
        let a = asked.clone();
        let quiet = Fake {
            behind: Some(over(move |_, _| {
                *a.lock().unwrap() += 1;
                None
            })),
            start: Some(over(|_, _| Bounced {
                ok: true,
                ..Default::default()
            })),
            ..reloading("api", Some(1400))
        };
        sync(&[target("api", |_| {})], &quiet, SyncOptions::since(1100)).await;
        assert_eq!(*asked.lock().unwrap(), 0);

        // A newer edit arrives during the wait: superseded, nothing restarted.
        let token = CancellationToken::new();
        let t2 = token.clone();
        let waiting = Fake {
            output_since: Some(over(move |_, _: (Vec<String>, i64, i64, i64)| {
                t2.cancel();
                None
            })),
            ..Fake::new(Script::default())
        };
        let superseded = sync(
            &[target("api", |_| {})],
            &waiting,
            SyncOptions {
                signal: Some(token),
                ..SyncOptions::since(1100)
            },
        )
        .await;
        assert_eq!(
            (
                superseded.ok,
                superseded.superseded,
                superseded.not_seen.len(),
                waiting.did().len()
            ),
            (true, true, 0, 0)
        );
    }

    /// The client says a "pre-deploy run" row as a start when its `said` matches
    /// `/ (is started now|replaced), healthy$/`.
    fn client_reads_a_start(said: &str) -> bool {
        said.ends_with(" is started now, healthy") || said.ends_with(" replaced, healthy")
    }

    // After its pre-deploy passed, a service that is not running, or runs from an older start than the plan, is started
    // and waited healthy; its row says so in the words the client matches, and a plain pre-deploy run does not.
    #[tokio::test]
    async fn a_service_started_after_its_pre_deploy_is_said_in_the_words_the_client_matches() {
        // Not running, and no way to start from the plan: restarted.
        let up = Arc::new(Mutex::new(false));
        let (u1, u2) = (up.clone(), up);
        let down = Fake {
            healthy: Some(over(move |_, _| *u1.lock().unwrap())),
            restart: Some(over(move |f, names: Vec<String>| {
                *u2.lock().unwrap() = true;
                f.base_restart(&names)
            })),
            ..reloading("api", None)
        };
        let revived = sync(
            &[only_pre_deploy("migrate.js")],
            &down,
            with_reload_ms(5000),
        )
        .await;
        assert_eq!(
            (revived.ok, revived.synced["api"].how, down.did()),
            (
                true,
                SyncedHow::PreDeployRun,
                vec!["pre-deploy api".to_string(), "restart p-api-1".to_string()]
            )
        );
        assert!(client_reads_a_start(&revived.synced["api"].said));

        // Not running, and the daemon can start from the plan: started from it, never restarted.
        let from_plan = Arc::new(Mutex::new(false));
        let acted = Arc::new(Mutex::new(Vec::<String>::new()));
        let (p1, p2, a1, a2) = (from_plan.clone(), from_plan, acted.clone(), acted.clone());
        let stale = Fake {
            healthy: Some(over(move |_, _| *p1.lock().unwrap())),
            restart: Some(over(move |f, names: Vec<String>| {
                a1.lock().unwrap().push("restart".into());
                f.base_restart(&names)
            })),
            start: Some(over(move |f, key: String| {
                *p2.lock().unwrap() = true;
                a2.lock().unwrap().push(format!("start {key}"));
                Bounced {
                    ok: true,
                    at: Some(f.now_()),
                    ..Default::default()
                }
            })),
            ..reloading("api", None)
        };
        let anew = sync(
            &[only_pre_deploy("migrate.js")],
            &stale,
            with_reload_ms(5000),
        )
        .await;
        assert_eq!(
            (anew.ok, acted.lock().unwrap().clone()),
            (true, vec!["start api".to_string()])
        );
        assert!(client_reads_a_start(&anew.synced["api"].said));

        // Running but behind the plan: compared, then replaced; running as the plan has it: compared only.
        for is_behind in [true, false] {
            let acted = Arc::new(Mutex::new(Vec::<String>::new()));
            let (a1, a2, a3) = (acted.clone(), acted.clone(), acted.clone());
            let gate = Fake {
                behind: Some(over(move |_, key| {
                    a1.lock().unwrap().push(format!("compared {key}"));
                    is_behind
                        .then(|| behind_said(&[("LEDGER_SIGNING_KEY".into(), EnvDiffers::Absent)]))
                })),
                start: Some(over(move |f, key| {
                    a2.lock().unwrap().push(format!("replaced {key}"));
                    Bounced {
                        ok: true,
                        at: Some(f.now_()),
                        replaced: Some(true),
                        ..Default::default()
                    }
                })),
                restart: Some(over(move |f, names: Vec<String>| {
                    a3.lock().unwrap().push("restart".into());
                    f.base_restart(&names)
                })),
                ..reloading("api", None)
            };
            let ran = sync(
                &[only_pre_deploy("migrate.js")],
                &gate,
                with_reload_ms(5000),
            )
            .await;
            let api = &ran.synced["api"];
            assert_eq!((ran.ok, api.how), (true, SyncedHow::PreDeployRun));
            assert_eq!(
                acted.lock().unwrap().clone(),
                if is_behind {
                    vec!["compared api".to_string(), "replaced api".to_string()]
                } else {
                    vec!["compared api".to_string()]
                }
            );
            assert_eq!(client_reads_a_start(&api.said), is_behind, "{}", api.said);
            // What differed is named.
            assert_eq!(api.said.contains("LEDGER_SIGNING_KEY"), is_behind);
        }

        // Compose kept the container (it was of the plan after all): nothing was started.
        let kept = Fake {
            behind: Some(over(|_, _| Some(behind_said(&[])))),
            start: Some(over(|_, _| Bounced {
                ok: true,
                replaced: Some(false),
                ..Default::default()
            })),
            ..reloading("api", None)
        };
        let ran = sync(
            &[only_pre_deploy("migrate.js")],
            &kept,
            SyncOptions::since(1100),
        )
        .await;
        assert!(!client_reads_a_start(&ran.synced["api"].said));

        // Started and never healthy within its bound: the edit fails on it.
        let stuck = Fake {
            healthy: Some(over(|_, _| false)),
            ..reloading("api", None)
        };
        let never = sync(
            &[only_pre_deploy("migrate.js")],
            &stuck,
            SyncOptions {
                start_ms: Some(Box::new(|_: &str| 2000)),
                ..SyncOptions::since(1100)
            },
        )
        .await;
        assert_eq!((never.ok, never.service.as_deref()), (false, Some("api")));
    }

    // Many clones editing at once on one machine: web's reload seen, its log answering 200, yet no healthy answer to
    // the engine within the bound on a starved machine, and the edit was said FAILED. A reload seen with nothing
    // printed that reads as an error is made live, said not confirmed; never a failed generation.
    #[tokio::test]
    async fn a_reload_seen_that_is_slow_to_answer_is_live_not_failed() {
        let slow = Fake::new(Script {
            reloads_at: reloads(&[("api", Some(1300))]),
            healthy_after: after(&[("api", 120_000)]),
            ..Default::default()
        });
        let went = sync(&[target("api", |_| {})], &slow, SyncOptions::since(1100)).await;
        assert_eq!(
            (
                went.ok,
                went.synced["api"].how,
                went.synced["api"].confirmed
            ),
            (true, SyncedHow::ReloadSeen, false)
        );
        assert!(
            went.synced["api"].said.contains("made live, not confirmed"),
            "{}",
            went.synced["api"].said
        );
    }

    fn web_own(p: &[&str]) -> EditTarget {
        target("web", |t| {
            t.paths = paths(p);
            t.command = Some("node --watch server.js".into());
            t.own = true;
        })
    }

    // Dev mode: a file the program reads and does not import is not followed by a runtime's own watch form
    #[tokio::test]
    async fn an_unfollowed_file_restarts_an_own_watch_form() {
        let page = Fake::new(Script::default());
        let went = sync(&[web_own(&["index.html"])], &page, SyncOptions::since(1100)).await;
        assert_eq!(
            (
                went.ok,
                went.synced["web"].how,
                went.synced["web"].confirmed,
                went.not_seen.len()
            ),
            (true, SyncedHow::Restarted, true, 0)
        );
        assert_eq!(
            page.did(),
            vec!["wait p-web-1 since 1100 settle 0", "restart p-web-1"]
        );
        assert_eq!(page.now_(), 1000 + OWN_RELOAD_WAIT_MS);
        let module = reloading("web", Some(1300));
        let seen = sync(
            &[web_own(&["server.js"])],
            &module,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (seen.synced["web"].how, module.did()),
            (
                SyncedHow::ReloadSeen,
                vec!["wait p-web-1 since 1100 settle 0".to_string()]
            )
        );
        let papers = Fake::new(Script::default());
        let left = sync(
            &[web_own(&["README.md", "src/app.test.js"])],
            &papers,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (
                left.synced["web"].how,
                left.synced["web"].confirmed,
                left.not_seen.clone(),
                papers.did(),
                papers.now_()
            ),
            (
                SyncedHow::NotConfirmed,
                false,
                vec!["web".to_string()],
                vec!["wait p-web-1 since 1100 settle 0".to_string()],
                2500
            )
        );

        let waits = Arc::new(Mutex::new(Vec::<i64>::new()));
        let w = waits.clone();
        let tail = Fake {
            output_since: Some(over(
                move |f, (names, since, timeout, settle): (Vec<String>, i64, i64, i64)| {
                    w.lock().unwrap().push(timeout);
                    if w.lock().unwrap().len() == 1 {
                        f.base_output_since(&names, since, timeout, settle)
                    } else {
                        Some(5500)
                    }
                },
            )),
            ..Fake::new(Script {
                healthy_after: after(&[("web", 2700)]),
                ..Default::default()
            })
        };
        let caught = sync(&[web_own(&["server.js"])], &tail, SyncOptions::since(1100)).await;
        let s = &caught.synced["web"];
        assert_eq!(
            (
                s.how,
                s.confirmed,
                s.printed_after_ms,
                caught.not_seen.len(),
                tail.did()
            ),
            (
                SyncedHow::ReloadSeen,
                true,
                Some(4400),
                0,
                vec!["wait p-web-1 since 1100 settle 0".to_string()]
            )
        );
        assert_eq!(
            caught.seen,
            [("web".to_string(), 5500)].into_iter().collect()
        );
        let w = waits.lock().unwrap().clone();
        assert_eq!(w[0], 1500);
        assert!(
            w[1] >= 1000 && w[1] <= 5000 - 1400,
            "the second watch is what is left of 5 s: {}",
            w[1]
        );
        let never = Fake::new(Script {
            healthy_after: after(&[("web", 2700)]),
            ..Default::default()
        });
        let unseen = sync(&[web_own(&["server.js"])], &never, SyncOptions::since(1100)).await;
        assert_eq!(
            (
                unseen.synced["web"].how,
                unseen.synced["web"].confirmed,
                unseen.not_seen.clone()
            ),
            (SyncedHow::NotConfirmed, false, vec!["web".to_string()])
        );
        assert!(!restarted_any(&never));
        assert!(
            never.now_() >= 1100 + 5000,
            "watched until 5 s after the write: {}",
            never.now_()
        );
        let mixed = Fake::new(Script::default());
        assert_eq!(
            sync(
                &[web_own(&["README.md", "index.html"])],
                &mixed,
                SyncOptions::since(1100)
            )
            .await
            .synced["web"]
                .how,
            SyncedHow::Restarted
        );
        let vite = Fake::new(Script::default());
        let kept = sync(
            &[target("web", |t| {
                t.paths = paths(&["index.html"]);
                t.command = Some("npm run dev".into());
            })],
            &vite,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (kept.synced["web"].how, vite.did(), vite.now_()),
            (
                SyncedHow::NotConfirmed,
                vec!["wait p-web-1 since 1100 settle 0".to_string()],
                6000
            )
        );
        let token = CancellationToken::new();
        let t2 = token.clone();
        let newer = Fake {
            output_since: Some(over(
                move |f, (n, s, t, st): (Vec<String>, i64, i64, i64)| {
                    t2.cancel();
                    f.base_output_since(&n, s, t, st)
                },
            )),
            ..Fake::new(Script::default())
        };
        let superseded = sync(
            &[web_own(&["index.html"])],
            &newer,
            SyncOptions {
                signal: Some(token),
                ..SyncOptions::since(1100)
            },
        )
        .await;
        assert_eq!(
            (superseded.superseded, newer.did()),
            (true, vec!["wait p-web-1 since 1100 settle 0".to_string()])
        );
    }

    fn bun_install() -> EditTarget {
        target("api", |t| {
            t.paths = paths(&["package.json"]);
            t.install = Some("bun install --no-save".into());
        })
    }

    // Dev mode: a manifest or lockfile change runs the service's install in its dev containers and restarts them (the
    // sync half)
    #[tokio::test]
    async fn a_manifest_change_installs_and_restarts() {
        let ran = Arc::new(Mutex::new(Vec::<String>::new()));
        let r = ran.clone();
        let fake = Fake {
            install: Some(over(
                move |_, (key, names, command): (String, Vec<String>, String)| {
                    r.lock()
                        .unwrap()
                        .push(format!("{key} {} {command}", names.join(",")));
                    Ran {
                        ok: true,
                        lines: vec![],
                    }
                },
            )),
            ..Fake::new(Script {
                healthy_after: after(&[("api", 400)]),
                ..Default::default()
            })
        };
        let live = sync(&[bun_install()], &fake, SyncOptions::since(1100)).await;
        let api = &live.synced["api"];
        assert_eq!(
            (
                live.ok,
                api.how,
                api.confirmed,
                api.lockfile_not_changed.clone()
            ),
            (true, SyncedHow::Installed, true, None)
        );
        assert_eq!(
            (ran.lock().unwrap().clone(), fake.did()),
            (
                vec!["api p-api-1 bun install --no-save".to_string()],
                vec!["restart p-api-1".to_string()]
            )
        );

        // A manifest changed and the lockfile beside it did not: the lockfile is named (the image's frozen install
        // would refuse the edit).
        let yarn = |p: &[&str]| {
            target("api", |t| {
                t.paths = paths(p);
                t.install = Some("yarn install --no-lockfile --non-interactive".into());
            })
        };
        for (changed, lockfile, flagged) in [
            (&["package.json"][..], Some("yarn.lock"), Some("yarn.lock")),
            (&["package.json", "yarn.lock"][..], Some("yarn.lock"), None),
            (&["package.json"][..], None, None),
        ] {
            let fake = Fake {
                install: install_ok(),
                lockfile: Some(over(move |_, _| lockfile.map(String::from))),
                ..Fake::new(Script::default())
            };
            let outcome = sync(&[yarn(changed)], &fake, SyncOptions::since(1100)).await;
            let api = &outcome.synced["api"];
            assert_eq!(
                (api.how, api.lockfile_not_changed.as_deref()),
                (SyncedHow::Installed, flagged),
                "{changed:?} {lockfile:?}"
            );
        }

        // The install fails in the dev container: its image is built instead, with what the install printed;
        // nothing is restarted or said synced.
        let failing = Fake {
            install: Some(over(|_, _| Ran {
                ok: false,
                lines: vec!["it exited 1 in p-api-1".into()],
            })),
            ..Fake::new(Script::default())
        };
        let failed = sync(&[bun_install()], &failing, SyncOptions::since(1100)).await;
        assert!(
            failed
                .build_instead
                .as_deref()
                .is_some_and(|why| why.contains("it exited 1 in p-api-1")),
            "{:?}",
            failed.build_instead
        );
        assert!(failed.synced.is_empty() && failing.did().is_empty());

        // Installed, restarted, and then broken: the edit fails on it, with what it printed.
        let broken = Fake {
            install: install_ok(),
            ..Fake::new(Script {
                broken: broke(&[("api", BROKEN_WHY)]),
                ..Default::default()
            })
        };
        let down = sync(&[bun_install()], &broken, SyncOptions::since(1100)).await;
        assert_eq!((down.ok, down.service.as_deref()), (false, Some("api")));
        assert!(down.lines.unwrap()[0].contains(BROKEN_WHY));
    }

    // Prose no source file of the service names is loaded by nothing: nothing is waited for or restarted. Named,
    // unknown, beside code, or not prose: waited for as usual.
    #[tokio::test]
    async fn a_file_no_service_loads_restarts_nothing() {
        let prose = Fake {
            named: Some(over(|_, _| Some(false))),
            ..Fake::new(Script::default())
        };
        let note = sync(
            &[target("api", |t| {
                t.paths = paths(&["NOTES.md"]);
                t.own = true;
            })],
            &prose,
            SyncOptions::since(1100),
        )
        .await;
        let api = &note.synced["api"];
        assert_eq!(
            (note.ok, api.how, api.confirmed, prose.did().len()),
            (true, SyncedHow::NotLoaded, false, 0)
        );
        for (p, named) in [
            (vec!["NOTES.md"], Some(true)),
            (vec!["NOTES.md"], None),
            (vec!["NOTES.md", "src/index.ts"], Some(false)),
            (vec!["robots.txt"], Some(false)),
        ] {
            let other = Fake {
                named: Some(over(move |_, _| named)),
                ..reloading("api", Some(1300))
            };
            let r = sync(
                &[target("api", |t| t.paths = paths(&p))],
                &other,
                SyncOptions::since(1100),
            )
            .await;
            assert_eq!(
                r.synced["api"].how,
                SyncedHow::ReloadSeen,
                "{p:?} {named:?}"
            );
        }
    }

    // Services that are not HTTP: an edit of another service's file restarts nobody (the sync half)
    #[tokio::test]
    async fn services_that_are_not_http_sync() {
        let made = shared_plan();
        let edit = classify_edit(&paths(&["worker.js"]), &made, Some(".railway"));
        let exits = Arc::new(Mutex::new(Vec::<String>::new()));
        let e = exits.clone();
        let good = Fake {
            exited: Some(over(move |_, key| {
                e.lock().unwrap().push(key);
                None
            })),
            ..reloading("worker", Some(1300))
        };
        let outcome = sync(&edit.targets, &good, SyncOptions::since(1100)).await;
        assert!(outcome.ok);
        assert_eq!(
            (
                outcome.synced["worker"].how,
                outcome.synced["web"].how,
                outcome.synced["sweep"].how
            ),
            (
                SyncedHow::ReloadSeen,
                SyncedHow::NotLoaded,
                SyncedHow::NextRun
            )
        );
        assert!(!restarted_any(&good));
        assert!(!good.did().iter().any(|d| d.contains("sweep")));
        // The worker has no healthcheck: whether its program exited is asked, more than once, of it alone.
        let e = exits.lock().unwrap().clone();
        assert!(e.len() >= 2 && e.iter().all(|k| k == "worker"));
        assert!(outcome.not_seen.is_empty());

        // A service with a healthcheck is asked its healthcheck, and is live at its reload.
        let by_web = edit
            .targets
            .iter()
            .find(|t| t.name == "web")
            .unwrap()
            .clone();
        let probed = Fake {
            exited: Some(over(|_, _| {
                panic!("a service with a healthcheck is asked its healthcheck")
            })),
            ..reloading("web", Some(1300))
        };
        let web = sync(
            &[EditTarget {
                paths: paths(&["web.js"]),
                ..by_web
            }],
            &probed,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (web.synced["web"].how, probed.now_()),
            (SyncedHow::ReloadSeen, 1300)
        );

        let page = Fake::new(Script::default());
        let pages = sync(
            &classify_edit(&paths(&["page.html"]), &made, Some(".railway")).targets,
            &page,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (
                pages.synced["web"].how,
                pages.synced["worker"].how,
                pages.synced["sweep"].how
            ),
            (
                SyncedHow::Restarted,
                SyncedHow::Restarted,
                SyncedHow::NextRun
            )
        );
        let lone = Fake::new(Script::default());
        assert_eq!(
            sync(
                &classify_edit(&paths(&["lib/shared.js"]), &made, Some(".railway")).targets,
                &lone,
                SyncOptions::since(1100)
            )
            .await
            .synced["web"]
                .how,
            SyncedHow::Restarted
        );
        let lib = reloading("worker", Some(1250));
        let libs = sync(
            &classify_edit(&paths(&["lib/queue.js"]), &made, Some(".railway")).targets,
            &lib,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(
            (libs.synced["worker"].how, libs.synced["web"].how),
            (SyncedHow::ReloadSeen, SyncedHow::NotLoaded)
        );
        assert!(!restarted_any(&lib));
        // The grace: web, whose every code file is the worker's (its watcher reloaded for it at 1250),
        // is waited for a grace after that reload, never the whole bound (1100 + 5000).
        // The grace itself is not timed here: this Fake's output wait moves its clock to the bound at once.

        let own = Fake::new(Script::default());
        let only_web: Vec<_> = classify_edit(&paths(&["web.js"]), &made, Some(".railway"))
            .targets
            .into_iter()
            .filter(|t| t.name == "web")
            .collect();
        assert_eq!(
            sync(&only_web, &own, SyncOptions::since(1100)).await.synced["web"].how,
            SyncedHow::Restarted
        );
    }

    // A worker (no healthcheck) whose program exits under its watcher on the edit fails the edit, in the words the
    // client matches: `/^(.*?)'s program failed after ([^:]*):\s*(.*)$/`.
    #[tokio::test]
    async fn a_worker_that_exits_on_the_edit_fails_it_in_the_words_the_client_matches() {
        const WHY: &str = "its watcher says the program exited (Failed running 'worker.js')";
        let made = shared_plan();
        let edit = classify_edit(&paths(&["worker.js"]), &made, Some(".railway"));
        let thrown = Fake {
            exited: Some(over(|_, _| {
                Some(Broken {
                    why: WHY.into(),
                    lines: vec!["Error: worker cannot start".into()],
                    exited: false,
                })
            })),
            ..reloading("worker", Some(1300))
        };
        let failed = sync(&edit.targets, &thrown, SyncOptions::since(1100)).await;
        assert_eq!(
            (failed.ok, failed.service.as_deref()),
            (false, Some("worker"))
        );
        assert_eq!(
            failed.lines.unwrap(),
            [
                format!("worker's program failed after the edit: {WHY}"),
                "Error: worker cannot start".to_string()
            ]
        );
        assert!(!failed.synced.contains_key("worker"));
    }

    // A cron service in dev mode is said "next run" before anything else, its pre-deploy command included (a migration
    // edit runs nothing in it); only an install (a manifest change under a command a request set) goes on past that
    // gate.
    #[tokio::test]
    async fn a_cron_service_in_dev_mode_runs_nothing_on_an_edit_unless_it_installs() {
        let cron = EditTarget {
            cron: Some("*/5 * * * *".into()),
            reload: DevReload::None,
            command: None,
            pre_deploy: true,
            only_pre_deploy: Some("migrations/001.sql".into()),
            ..EditTarget::new("sweep")
        };
        let quiet = Fake::new(Script::default());
        let outcome = sync(
            std::slice::from_ref(&cron),
            &quiet,
            SyncOptions::since(1100),
        )
        .await;
        assert!(outcome.ok);
        assert_eq!(
            (
                outcome.synced["sweep"].how,
                outcome.synced["sweep"].confirmed
            ),
            (SyncedHow::NextRun, true)
        );
        assert!(quiet.did().is_empty(), "{:?}", quiet.did());

        let installs = EditTarget {
            install: Some("npm install".into()),
            pre_deploy: false,
            only_pre_deploy: None,
            ..cron
        };
        let busy = Fake::new(Script::default());
        let outcome = sync(
            std::slice::from_ref(&installs),
            &busy,
            SyncOptions::since(1100),
        )
        .await;
        // Past the gate: the install is asked for (this fake has none, so its image is to be built).
        assert!(outcome.synced.is_empty() && outcome.build_instead.is_some());
    }

    // The row the client reads as `lastLive.synced`, and the `how` words it compares.
    #[test]
    fn the_outcome_serializes_as_the_reference_reads_it() {
        let mut outcome = SyncOutcome::default();
        outcome.synced.insert(
            "api".into(),
            Synced {
                how: SyncedHow::Installed,
                confirmed: true,
                said: "x".into(),
                ms: 3,
                printed_after_ms: Some(1),
                lockfile_not_changed: Some("yarn.lock".into()),
                pre_deploy: Some("run: migrations/2.sql changed".into()),
                phases: Vec::new(),
            },
        );
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            serde_json::json!({
                "ok": true,
                "synced": {"api": {
                    "how": "installed",
                    "confirmed": true,
                    "said": "x",
                    "ms": 3,
                    "printedAfterMs": 1,
                    "lockfileNotChanged": "yarn.lock",
                    "preDeploy": "run: migrations/2.sql changed"
                }},
                "notSeen": [],
                "seen": {}
            })
        );
        for (how, word) in [
            (SyncedHow::NotLoaded, "not loaded"),
            (SyncedHow::NotConfirmed, "not confirmed"),
            (SyncedHow::ReloadSeen, "reload seen"),
            (SyncedHow::Restarted, "restarted"),
            (SyncedHow::ServedOnRequest, "served on request"),
            (SyncedHow::Installed, "installed"),
            (SyncedHow::PreDeployRun, "pre-deploy run"),
        ] {
            assert_eq!(serde_json::to_value(how).unwrap(), word);
        }
    }

    // A service replaced after its pre-deploy whose new container is already gone (no container to read): the edit
    // fails in words, and the engine does not panic.
    #[tokio::test]
    async fn a_service_replaced_to_no_container_fails_the_edit() {
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let mut fake = Fake::new(Script::default());
        fake.containers = Some(over(move |_, key: String| {
            if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                vec![format!("p-{key}-1")]
            } else {
                Vec::new()
            }
        }));
        fake.behind = Some(over(|_, _| Some("runs an older start".to_string())));
        fake.start = Some(over(|_, _| Bounced {
            ok: true,
            replaced: Some(true),
            ..Default::default()
        }));
        fake.healthy = Some(over(|_, _| false));
        fake.broken = Some(over(|_, _| None));
        let edit = target("api", |t| t.pre_deploy = true);
        let said = sync(&[edit], &fake, with_reload_ms(100)).await;
        assert!(!said.ok);
        assert!(
            said.lines.unwrap()[0].contains("did not come up healthy when it was replaced"),
            "the edit's failure says the replace"
        );
    }

    // A command set by a request that does not watch its own files is restarted on an edit; one that does is left
    // to reload itself.
    #[tokio::test]
    async fn a_set_command_is_restarted_on_an_edit_unless_it_watches() {
        use crate::commands::stack_engine::devmode::plan::tests::{dev, plan};
        use crate::commands::stack_engine::devmode::state::{DevSet, DevState};
        let edit_under = |command: &str| {
            let state = DevState {
                set: Some(
                    [(
                        "api".to_string(),
                        DevSet {
                            command: Some(command.into()),
                            forbid: false,
                            at: None,
                        },
                    )]
                    .into_iter()
                    .collect(),
                ),
                ..DevState::default()
            };
            classify_edit(
                &paths(&["api/src/index.ts"]),
                &dev(plan(), &state),
                Some(".railway"),
            )
            .targets
        };
        let plain = reloading("api", Some(1400));
        let ran = sync(
            &edit_under(r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#),
            &plain,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(ran.synced["api"].how, SyncedHow::Restarted);
        assert!(restarted_any(&plain));

        let watching = reloading("api", Some(1400));
        let ran = sync(
            &edit_under("node --watch src/index.ts"),
            &watching,
            SyncOptions::since(1100),
        )
        .await;
        assert_eq!(ran.synced["api"].how, SyncedHow::ReloadSeen);
        assert!(!restarted_any(&watching));
    }
}
