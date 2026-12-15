//! Checks beside the dev servers, the record of the last check, and ship's rule.
//!
//! - The production set: a second Compose project `<slug>-v` on its own network and file, with the dev project's
//!   stores joined under their private names. Its render is compose.rs's, and arrives here as [`BesideRendered`].
//! - The settle line and command; the settle itself is lifecycle's and is passed in.
//! - The record of the last check, and the rule of `/run { check: true }` that a pass stands: only the tree that
//!   passed is recorded as verified.
//! - Ship's rule, as the daemon can state it: only the commit the last passing check recorded, still where the
//!   workspace is.
//! - [`CheckJobs`]: a check that outlives its request returns a handle readable later.
//!
//! Routes: `/run { check: true }` is answered by the gate (checks/gate.rs, given to the daemon by checks/daemon.rs:
//! the production set beside the dev servers, the record, the rule that a pass stands) around the probes
//! (probes.rs). `/state` and `/git` spread [`VerifiedStore::verified_state`]; `/state`'s `production` carries the
//! gate's `lastPromotion`, `set` and `setsEnded`. Also here: the production set's start bound.

use super::base::lock::LockAnyway;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::base::{clock, file};
use super::docker::{Container, PS_FORMAT, container_rows};
use super::git::GitFacts;
use super::stack::guard::GuardState;
pub use super::types::{CheckAnswer, VerifiedProduction as Production, VerifiedRecord};

/// Why a check, a start of the production set, or a question about the set could not be answered. Its words are
/// what a person reads (a failed check records them).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckError {
    /// No plan has been brought up here.
    #[error("no plan has been brought up here (/plan/up): there is no production set to start")]
    NoPlan,
    #[error("no stack is installed in this daemon: the production images cannot be built")]
    NoStack,
    /// The daemon has started no production set, so there is none to ask about.
    #[error("no production set is known")]
    NoSet,
    #[error("{}", super::docker::NOT_LISTED)]
    NotListed,
    #[error(
        "the containers to check could not be listed: {}",
        super::docker::NOT_LISTED
    )]
    NothingToCheckListed,
    /// The plan in force could not be read or rendered, in the words of what read it.
    #[error("{0}")]
    Plan(String),
    /// What a host (or a stand-in for one) said, in its own words.
    #[error("{0}")]
    Host(String),
}

impl From<String> for CheckError {
    fn from(said: String) -> Self {
        Self::Host(said)
    }
}

impl From<&str> for CheckError {
    fn from(said: &str) -> Self {
        Self::Host(said.to_string())
    }
}

// ---- the production set: names ----------------------------------------------------------------------------

/// The production set's Compose project: its own, so no listing of the dev project ever sees it.
pub fn beside_project(slug: &str) -> String {
    format!("{slug}-v")
}
/// In the state directory: the production set's own Compose file and router files.
pub const BESIDE_DIR: &str = "beside";
/// The router's Compose key.
pub const ROUTER_KEY: &str = "railway-router";

/// Whether a pre-deploy step may be held: the same step and its service (image and entrypoint), as they were
/// when the step last ended with 0.
pub fn predeploy_holds(
    applied: Option<&Map<String, Value>>,
    desired: &Map<String, Value>,
    key: &str,
) -> bool {
    let Some(applied) = applied else { return false };
    let Some((service, _)) = super::plan::predeploy_step(key) else {
        return false;
    };
    let same = |name: &str| {
        let image = |v: Option<&Value>| {
            v.and_then(|s| s.get("image"))
                .and_then(Value::as_str)
                .filter(|i| !i.is_empty())
                .map(String::from)
        };
        // What it runs: its entrypoint and, for a Railpack image's step, its command (startcommand.go `Argv`).
        let entry = |v: Option<&Value>| {
            let field = |name: &str| v.and_then(|s| s.get(name)).cloned().unwrap_or(Value::Null);
            (field("entrypoint"), field("command"))
        };
        let (was, now) = (applied.get(name), desired.get(name));
        matches!((image(was), image(now)), (Some(a), Some(b)) if a == b) && entry(was) == entry(now)
    };
    same(key) && same(service)
}

// ---- containers ----------------------------------------------------------------------------------------------

// ---- the production set: what it is asked of Docker with --------------------------------------------------

/// How one `docker` command ended.
#[derive(Debug, Clone, Default)]
pub struct DockerRan {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// How one `docker compose` command ended (stdout and stderr together).
#[derive(Debug, Clone, Default)]
pub struct ComposeRan {
    pub status: i32,
    pub output: String,
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the set is asked of Docker with (`BesideDeps`): the daemon gives [`DockerBeside`], a test a fake.
pub trait BesideDeps: Send + Sync {
    fn run<'a>(&'a self, args: Vec<String>) -> Fut<'a, DockerRan>;
    fn compose<'a>(&'a self, args: Vec<String>) -> Fut<'a, ComposeRan>;
    /// The project's containers; `None`: the listing failed (not known, never "none").
    fn rows<'a>(&'a self, project: &'a str) -> Fut<'a, Option<Vec<Container>>>;
    /// Writes one of the set's own files (its Compose file, router file, pre-deploy record).
    fn write(&self, path: &str, text: &str) -> std::io::Result<()>;
    /// One of the set's own files; `None` when there is none.
    fn read(&self, path: &str) -> Option<String>;
    fn own_check<'a>(&'a self, name: &'a str) -> Fut<'a, bool>;
    fn last_lines<'a>(&'a self, name: &'a str) -> Fut<'a, Vec<String>>;
    fn now(&self) -> u64;
    fn sleep<'a>(&'a self, ms: u64) -> Fut<'a, ()>;
}

/// The production set as `compose::render_beside` gives it (compose.rs renders it; it arrives here).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BesideRendered {
    /// The Compose file as JSON: `{ name, services: { <key>: { image, entrypoint?, healthcheck?, … } }, … }`.
    pub compose: Value,
    /// The same file as written to `compose.json`: the typed file's own text, its keys in their order.
    pub compose_text: String,
    pub caddyfile: String,
    pub long_running: Vec<String>,
    pub one_shot: Vec<String>,
    pub cron: Vec<String>,
    pub stores: Vec<BesideStore>,
    pub consumers: Vec<String>,
    pub listens: Vec<u16>,
    pub network: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BesideStore {
    pub key: String,
    pub name: String,
    pub aliases: Vec<String>,
}

/// The parts of the plan the set needs (from `LocalPlan`, types.rs's once the scaffold lands).
#[derive(Debug, Clone, Default)]
pub struct BesidePlan {
    pub slug: String,
    pub services: Vec<BesideService>,
}

#[derive(Debug, Clone, Default)]
pub struct BesideService {
    pub key: String,
    pub name: String,
    /// A store (a database): shared with the dev servers, never part of the set.
    pub store: bool,
    pub replicas: u32,
    pub cron: bool,
    /// The service's named volumes.
    pub volumes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRow {
    pub id: String,
    pub container: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsumerRow {
    pub key: String,
    pub started_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepMs {
    pub step: String,
    pub ms: u64,
}

/// What a start of the set came to (`BesideUp`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BesideUp {
    pub ok: bool,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_healthy: Option<String>,
    pub project: String,
    pub network: String,
    pub containers: Vec<String>,
    pub stores: BTreeMap<String, StoreRow>,
    pub ports: BTreeMap<u16, u16>,
    pub pre_deploy: BTreeMap<String, String>,
    pub consumers: BTreeMap<String, ConsumerRow>,
    pub cron: Vec<String>,
    pub fresh_volumes: BTreeMap<String, Vec<String>>,
    pub steps: Vec<StepMs>,
}

fn last_n(text: &str, count: usize) -> Vec<String> {
    let all: Vec<String> = text
        .trim()
        .split('\n')
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    all.get(all.len().saturating_sub(count)..)
        .unwrap_or_default()
        .to_vec()
}

use super::base::args::strings;

/// What [`beside_down`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BesideDown {
    pub ok: bool,
    pub removed: usize,
    pub detail: Option<String>,
}

/// Takes the production set down, whatever is left of it: its containers removed, the shared stores taken off
/// its network, then the network and its volumes. Found by label and name, never by a file. Nothing of the
/// dev project is touched but that one attachment.
pub async fn beside_down(slug: &str, deps: &dyn BesideDeps) -> BesideDown {
    let project = beside_project(slug);
    let network = format!("{project}_default");
    let label = format!("label=com.docker.compose.project={project}");
    let listed = deps.run(strings(["ps", "-aq", "--filter", &label])).await;
    if listed.status != 0 {
        return BesideDown {
            ok: false,
            removed: 0,
            detail: Some(
                last_n(&listed.stderr, 1)
                    .pop()
                    .unwrap_or_else(|| "Docker did not answer".into()),
            ),
        };
    }
    let ids: Vec<String> = listed
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let mut detail: Option<String> = None;
    if !ids.is_empty() {
        let mut args = strings(["rm", "--force", "--volumes"]);
        args.extend(ids.iter().cloned());
        let removed = deps.run(args).await;
        if removed.status != 0 {
            detail = last_n(&removed.stderr, 1).pop();
        }
    }
    let attached = deps
        .run(strings([
            "network",
            "inspect",
            &network,
            "--format",
            "{{range .Containers}}{{.Name}} {{end}}",
        ]))
        .await;
    if attached.status == 0 {
        for name in attached.stdout.split_whitespace() {
            deps.run(strings([
                "network",
                "disconnect",
                "--force",
                &network,
                name,
            ]))
            .await;
        }
        let gone = deps.run(strings(["network", "rm", &network])).await;
        if gone.status != 0 && detail.is_none() {
            detail = last_n(&gone.stderr, 1).pop();
        }
    }
    let volumes: Vec<String> = deps
        .run(strings(["volume", "ls", "-q", "--filter", &label]))
        .await
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if !volumes.is_empty() {
        let mut args = strings(["volume", "rm", "--force"]);
        args.extend(volumes);
        deps.run(args).await;
    }
    BesideDown {
        ok: detail.is_none(),
        removed: ids.len(),
        detail,
    }
}

/// What [`join_stores`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Joined {
    Ok {
        stores: BTreeMap<String, StoreRow>,
        joined: Vec<String>,
    },
    Failed {
        service: String,
        lines: Vec<String>,
    },
    /// The dev project's containers could not be listed: whether its stores run is not known (not "lost").
    NotKnown {
        lines: Vec<String>,
    },
}

/// Joins each of the dev project's stores to the set's network under its private names: check, then connect.
/// One already on the network is left alone; one whose container is another than before is joined again.
pub async fn join_stores(
    slug: &str,
    stores: &[BesideStore],
    network: &str,
    deps: &dyn BesideDeps,
) -> Joined {
    let Some(dev) = deps.rows(slug).await else {
        return Joined::NotKnown {
            lines: vec![format!(
                "{}: whether the stores to share with the production set run is not known",
                super::docker::NOT_LISTED
            )],
        };
    };
    let there = deps
        .run(strings([
            "network",
            "inspect",
            network,
            "--format",
            "{{range $id, $each := .Containers}}{{$id}} {{end}}",
        ]))
        .await;
    if there.status != 0 {
        return Joined::Failed {
            service: stores.first().map(|s| s.name.clone()).unwrap_or_default(),
            lines: vec![format!(
                "the production set's network ({network}) is not there"
            )],
        };
    }
    let attached: Vec<String> = there.stdout.split_whitespace().map(String::from).collect();
    // Side by side: each connect is its own round trip to the engine.
    let each = stores.iter().map(|store| {
        let dev = &dev;
        let attached = &attached;
        async move {
            let mine: Vec<&Container> = dev.iter().filter(|r| r.service == store.key && r.state == "running").collect();
            let Some(first) = mine.first() else {
                return Err((store.name.clone(), vec![format!("{} is not running beside the dev servers: the production set has no store to share", store.name)]));
            };
            let row = StoreRow { id: first.id.clone(), container: first.name.clone() };
            let mut joined = Vec::new();
            for row in &mine {
                if attached.iter().any(|id| id.starts_with(&row.id) || row.id.starts_with(id.as_str())) {
                    continue;
                }
                let mut args = strings(["network", "connect"]);
                for alias in &store.aliases {
                    args.extend(["--alias".to_string(), alias.clone()]);
                }
                args.extend([network.to_string(), row.id.clone()]);
                let ran = deps.run(args).await;
                if ran.status != 0 && !ran.stderr.contains("already exists") {
                    let mut lines = vec![format!("{} could not be joined to the production set's network", store.name)];
                    lines.extend(last_n(&ran.stderr, 3));
                    return Err((store.name.clone(), lines));
                }
                joined.push(store.name.clone());
            }
            Ok((store.name.clone(), row, joined))
        }
    });
    let results = futures_util::future::join_all(each).await;
    let mut found = BTreeMap::new();
    let mut joined = Vec::new();
    for result in results {
        match result {
            Err((service, lines)) => return Joined::Failed { service, lines },
            Ok((name, row, names)) => {
                found.insert(name, row);
                joined.extend(names);
            }
        }
    }
    Joined::Ok {
        stores: found,
        joined,
    }
}

/// Options of a start of the set.
#[derive(Default)]
pub struct BesideUpOptions<'a> {
    /// Set when a newer edit arrived: the set is taken down and the answer is `superseded`.
    pub signal: Option<&'a AtomicBool>,
    /// How long the set may take to come up healthy once started (default 120 s).
    pub start_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PredeployRecord {
    #[serde(default)]
    ran: Map<String, Value>,
    #[serde(default)]
    at: BTreeMap<String, String>,
}

/// Starts the production set of `plan` beside its dev servers. In order: what is left of an
/// earlier set is taken down; the set's file and router file are written; every container is created; the
/// stores are joined; each pre-deploy step runs unless the very same step last ended well here; the services
/// and router are started and waited healthy. A job on a schedule is created and never started. A failure
/// carries its lines and leaves the set as it failed; whoever asked takes it down.
pub async fn beside_up(
    plan: &BesidePlan,
    rendered: &BesideRendered,
    deps: &dyn BesideDeps,
    options: BesideUpOptions<'_>,
) -> BesideUp {
    let mut start = SetStart::new(plan, rendered, deps, options.signal);
    match start.steps(options.start_ms.unwrap_or(120_000)).await {
        Ok(()) => BesideUp {
            ok: true,
            ms: deps.now() - start.began,
            ..start.up
        },
        Err(ended) => ended,
    }
}

/// One start of the production set, step by step. Each step either goes on or ends the start with its answer.
struct SetStart<'a> {
    plan: &'a BesidePlan,
    rendered: &'a BesideRendered,
    deps: &'a dyn BesideDeps,
    signal: Option<&'a AtomicBool>,
    /// The rendered Compose file's services, by key.
    services: Map<String, Value>,
    began: u64,
    /// When the last step ended.
    mark: u64,
    /// The answer, filled in as the steps go.
    up: BesideUp,
}

/// A step: `Err` is the start's answer, and nothing after it runs. The answer is large, but it is made once per
/// start and returned as it is, so it is not boxed.
type Step<T = ()> = Result<T, BesideUp>;

#[allow(clippy::result_large_err)]
impl<'a> SetStart<'a> {
    fn new(
        plan: &'a BesidePlan,
        rendered: &'a BesideRendered,
        deps: &'a dyn BesideDeps,
        signal: Option<&'a AtomicBool>,
    ) -> Self {
        let began = deps.now();
        let project = rendered
            .compose
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let services = rendered
            .compose
            .get("services")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut start = SetStart {
            plan,
            rendered,
            deps,
            signal,
            services,
            began,
            mark: began,
            up: BesideUp::default(),
        };
        let cron = rendered.cron.iter().map(|k| start.name_of(k)).collect();
        let mut fresh_volumes = BTreeMap::new();
        for service in &plan.services {
            if !service.store && !service.volumes.is_empty() {
                fresh_volumes.insert(
                    service.name.clone(),
                    service
                        .volumes
                        .iter()
                        .map(|v| format!("{project}_{v}"))
                        .collect(),
                );
            }
        }
        start.up = BesideUp {
            project,
            network: rendered.network.clone(),
            cron,
            fresh_volumes,
            ..BesideUp::default()
        };
        start
    }

    async fn steps(&mut self, start_ms: u64) -> Step {
        self.clear().await?;
        self.write_files()?;
        self.unless_superseded().await?;
        let scale = self.scale();
        self.create(&scale).await?;
        self.unless_superseded().await?;
        self.join().await?;
        self.unless_superseded().await?;
        self.pre_deploy().await?;
        let started_at = self.start(&scale).await?;
        let rows = self.wait_healthy(started_at, start_ms).await?;
        self.finish(&rows, started_at).await
    }

    /// A service's name by its Compose key (the key itself when the plan has none).
    fn name_of(&self, key: &str) -> String {
        self.plan
            .services
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| key.to_string())
    }

    fn replicas(&self, key: &str) -> usize {
        self.plan
            .services
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.replicas as usize)
            .unwrap_or(1)
    }

    /// Records how long the step that just ended took.
    fn did(&mut self, step: &str) {
        let now = self.deps.now();
        self.up.steps.push(StepMs {
            step: step.into(),
            ms: now - self.mark,
        });
        self.mark = self.deps.now();
    }

    fn fail(&mut self, lines: Vec<String>, service: Option<String>) -> BesideUp {
        BesideUp {
            ok: false,
            ms: self.deps.now() - self.began,
            service,
            lines: Some(lines),
            ..std::mem::take(&mut self.up)
        }
    }

    /// A newer edit arrived: the set is taken down and the start answers `superseded`.
    async fn unless_superseded(&mut self) -> Step {
        if !self.signal.is_some_and(|s| s.load(Ordering::SeqCst)) {
            return Ok(());
        }
        beside_down(&self.plan.slug, self.deps).await;
        Err(BesideUp {
            ok: false,
            superseded: Some(true),
            ms: self.deps.now() - self.began,
            ..std::mem::take(&mut self.up)
        })
    }

    async fn clear(&mut self) -> Step {
        let cleared = beside_down(&self.plan.slug, self.deps).await;
        if !cleared.ok {
            let why = format!(
                "what was left of an earlier production set could not be removed ({})",
                cleared.detail.unwrap_or_else(|| "no reason given".into())
            );
            return Err(self.fail(vec![why], None));
        }
        self.did("remove what was left of an earlier set");
        Ok(())
    }

    /// The set's Compose file and router file: a start on files that could not be written would run another set.
    fn write_files(&mut self) -> Step {
        let written = self
            .deps
            .write("compose.json", &self.rendered.compose_text)
            .and_then(|()| {
                self.deps
                    .write("router/Caddyfile", &self.rendered.caddyfile)
            });
        if let Err(error) = written {
            let line = format!("the production set's files could not be written ({error})");
            return Err(self.fail(vec![line], None));
        }
        Ok(())
    }

    /// `--scale <key>=<replicas>` for each service that runs (not a store, not a job on a schedule).
    fn scale(&self) -> Vec<String> {
        let mut scale = Vec::new();
        for service in &self.plan.services {
            if !service.store && !service.cron && self.services.contains_key(&service.key) {
                scale.extend([
                    "--scale".to_string(),
                    format!("{}={}", service.key, service.replicas),
                ]);
            }
        }
        scale
    }

    async fn create(&mut self, scale: &[String]) -> Step {
        let mut create = strings(["create", "--quiet-pull"]);
        create.extend(scale.iter().cloned());
        let created = self.deps.compose(create).await;
        if created.status != 0 {
            let mut lines =
                vec!["the production set's containers could not be created".to_string()];
            lines.extend(last_n(&created.output, 12));
            return Err(self.fail(lines, None));
        }
        self.did("create the containers and the network");
        Ok(())
    }

    async fn join(&mut self) -> Step {
        let (plan, rendered, deps) = (self.plan, self.rendered, self.deps);
        let joined = join_stores(&plan.slug, &rendered.stores, &rendered.network, deps).await;
        match joined {
            Joined::Failed { service, lines } => return Err(self.fail(lines, Some(service))),
            Joined::NotKnown { lines } => return Err(self.fail(lines, None)),
            Joined::Ok { stores, .. } => self.up.stores = stores,
        }
        self.did("join the shared stores to its network");
        Ok(())
    }

    /// Each pre-deploy step, unless the very same step (image and command) last ended well on this data.
    async fn pre_deploy(&mut self) -> Step {
        // A record that does not parse is none: each step then runs.
        let mut record: PredeployRecord = self
            .deps
            .read("predeploy.json")
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let rendered = self.rendered;
        for key in &rendered.one_shot {
            let owner = super::plan::predeploy_owner(key);
            let name = self.name_of(owner);
            if predeploy_holds(Some(&record.ran), &self.services, key) {
                let since = record
                    .at
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| "an earlier check".into());
                self.up.pre_deploy.insert(
                    name,
                    format!(
                        "held: the same command from the same image last ran on this data at {since}"
                    ),
                );
                continue;
            }
            let ran = self
                .deps
                .compose(strings(["up", "--no-deps", "--exit-code-from", key, key]))
                .await;
            if ran.status != 0 {
                let mut lines = vec![format!(
                    "{name}'s pre-deploy command failed on the production image"
                )];
                lines.extend(last_n(&ran.output, 12));
                return Err(self.fail(lines, Some(name)));
            }
            let at = clock::iso(i64::try_from(self.deps.now()).unwrap_or(i64::MAX));
            record
                .ran
                .insert(key.clone(), self.image_and_entrypoint(key));
            record
                .ran
                .insert(owner.to_string(), self.image_and_entrypoint(owner));
            record.at.insert(key.clone(), at.clone());
            // A record that could not be written only means the step runs again at the next start.
            let _ = self.deps.write(
                "predeploy.json",
                &format!(
                    "{}\n",
                    serde_json::to_string_pretty(&record).unwrap_or_default()
                ),
            );
            self.up.pre_deploy.insert(name, format!("ran at {at}"));
            self.unless_superseded().await?;
        }
        if !rendered.one_shot.is_empty() {
            self.did("pre-deploy");
        }
        Ok(())
    }

    /// What a pre-deploy record keeps of a service: its image and entrypoint.
    fn image_and_entrypoint(&self, key: &str) -> Value {
        let mut picked = Map::new();
        if let Some(image) = self.services.get(key).and_then(|s| s.get("image")) {
            picked.insert("image".into(), image.clone());
        }
        if let Some(entry) = self
            .services
            .get(key)
            .and_then(|s| s.get("entrypoint"))
            .filter(|e| !e.is_null())
        {
            picked.insert("entrypoint".into(), entry.clone());
        }
        Value::Object(picked)
    }

    /// Starts the services and the router; answers when they were started.
    async fn start(&mut self, scale: &[String]) -> Step<u64> {
        let mut up = strings(["up", "-d", "--no-deps", "--quiet-pull"]);
        up.extend(scale.iter().cloned());
        up.extend(self.rendered.long_running.iter().cloned());
        let started = self.deps.compose(up).await;
        if started.status != 0 {
            let mut lines = vec!["the production set could not be started".to_string()];
            lines.extend(last_n(&started.output, 12));
            return Err(self.fail(lines, None));
        }
        let started_at = self.deps.now();
        self.did("start the services and the router");
        Ok(started_at)
    }

    /// Waits until every long-running service has its replicas running and healthy (Docker's word, the container's
    /// own check asked now, or a second running when it has no check), within `start_ms` of the start. Answers the
    /// set's containers as last listed.
    async fn wait_healthy(&mut self, started_at: u64, start_ms: u64) -> Step<Vec<Container>> {
        let deadline = started_at + start_ms;
        let secs = ((deadline - started_at) as f64 / 1000.0).round() as u64;
        let project = self.up.project.clone();
        let mut running_since: HashMap<String, u64> = HashMap::new();
        let mut wait = 100;
        loop {
            self.unless_superseded().await?;
            // A listing that failed is not known: waited on as a service not yet up, within the same bound.
            let Some(rows) = self.deps.rows(&project).await else {
                if self.deps.now() >= deadline {
                    let lines = vec![format!(
                        "the production set's containers could not be listed in {secs} s: {}",
                        super::docker::NOT_LISTED
                    )];
                    return Err(self.fail(lines, None));
                }
                self.deps.sleep(wait).await;
                wait = (wait * 2).min(500);
                continue;
            };
            let Some(waiting) = self.not_yet_healthy(&rows, &mut running_since).await? else {
                self.did("wait for every service to be healthy");
                return Ok(rows);
            };
            if self.deps.now() >= deadline {
                read_ports(&rows, self.deps, &mut self.up.ports).await;
                self.up.containers = sorted_ids(&rows);
                let mut lines = vec![format!(
                    "{} did not come up healthy on its production image in {secs} s",
                    self.name_of(&waiting)
                )];
                if let Some(row) = rows.iter().find(|r| r.service == waiting) {
                    lines.extend(self.deps.last_lines(&row.name).await);
                }
                let name = self.name_of(&waiting);
                return Err(BesideUp {
                    not_healthy: Some(name.clone()),
                    ..self.fail(lines, Some(name))
                });
            }
            self.deps.sleep(wait).await;
            wait = (wait * 2).min(500);
        }
    }

    /// The first long-running service not yet up and healthy, if any. One that exited ends the start.
    async fn not_yet_healthy(
        &mut self,
        rows: &[Container],
        running_since: &mut HashMap<String, u64>,
    ) -> Step<Option<String>> {
        let rendered = self.rendered;
        let mut waiting: Option<String> = None;
        for key in &rendered.long_running {
            let mine: Vec<&Container> = rows.iter().filter(|r| &r.service == key).collect();
            if let Some(dead) = mine
                .iter()
                .find(|r| r.state == "exited" || r.state == "dead")
            {
                let mut lines = vec![format!(
                    "{} exited on its production image (code {})",
                    self.name_of(key),
                    dead.exit_code
                )];
                lines.extend(self.deps.last_lines(&dead.name).await);
                let name = self.name_of(key);
                return Err(self.fail(lines, Some(name)));
            }
            if mine.len() < self.replicas(key) || mine.iter().any(|r| r.state != "running") {
                waiting.get_or_insert_with(|| key.clone());
                continue;
            }
            for row in mine {
                let since = *running_since
                    .entry(row.name.clone())
                    .or_insert_with(|| self.deps.now());
                let probed = self
                    .services
                    .get(key)
                    .and_then(|s| s.get("healthcheck"))
                    .is_some_and(|h| !h.is_null());
                let well = if probed {
                    row.health == "healthy" || self.deps.own_check(&row.name).await
                } else {
                    self.deps.now() - since >= 1000
                };
                if !well {
                    waiting.get_or_insert_with(|| key.clone());
                }
            }
        }
        Ok(waiting)
    }

    /// Reads the router's published ports (each listen port must be), names the services that only consume, and
    /// says the set's containers.
    async fn finish(&mut self, rows: &[Container], started_at: u64) -> Step {
        read_ports(rows, self.deps, &mut self.up.ports).await;
        let missing: Vec<String> = self
            .rendered
            .listens
            .iter()
            .filter(|l| !self.up.ports.contains_key(l))
            .map(|l| l.to_string())
            .collect();
        if !missing.is_empty() {
            let line = format!(
                "the production router's port {} is not published on this machine",
                missing.join(", ")
            );
            return Err(self.fail(vec![line], None));
        }
        for key in &self.rendered.consumers {
            let name = self.name_of(key);
            self.up.consumers.insert(
                name,
                ConsumerRow {
                    key: key.clone(),
                    started_at,
                },
            );
        }
        self.up.containers = sorted_ids(rows);
        self.did("read the router's ports");
        Ok(())
    }
}

fn sorted_ids(rows: &[Container]) -> Vec<String> {
    let mut ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    ids.sort();
    ids
}

/// The loopback port each of the router's listen ports is published on: `80/tcp -> 127.0.0.1:32801`.
async fn read_ports(rows: &[Container], deps: &dyn BesideDeps, ports: &mut BTreeMap<u16, u16>) {
    let Some(router) = rows.iter().find(|r| r.service == ROUTER_KEY) else {
        return;
    };
    let ran = deps.run(strings(["port", &router.name])).await;
    for line in ran.stdout.lines() {
        let line = line.trim();
        let Some((listen, published)) = line.split_once("/tcp -> 127.0.0.1:") else {
            continue;
        };
        if let (Ok(listen), Ok(published)) = (listen.parse(), published.parse())
            && listen_digits(line)
        {
            ports.insert(listen, published);
        }
    }
}

/// `^\d+/tcp -> 127\.0\.0\.1:\d+$`.
fn listen_digits(line: &str) -> bool {
    let Some((a, b)) = line.split_once("/tcp -> 127.0.0.1:") else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
}

/// Ends the services that only consume, once the probes are done: removed, so that the set
/// a record names holds nothing that ended. How long each ran, and the set's containers as they are now (`None`:
/// the listing failed, and nothing was removed: not known).
pub async fn end_consumers(
    up: &BesideUp,
    deps: &dyn BesideDeps,
) -> (BTreeMap<String, u64>, Option<Vec<String>>) {
    let keys: BTreeSet<&str> = up.consumers.values().map(|c| c.key.as_str()).collect();
    let listed = deps.rows(&up.project).await;
    let rows: &[Container] = listed.as_deref().unwrap_or_default();
    let mine: Vec<String> = rows
        .iter()
        .filter(|r| keys.contains(r.service.as_str()))
        .map(|r| r.id.clone())
        .collect();
    if !mine.is_empty() {
        let mut args = strings(["rm", "--force", "--volumes"]);
        args.extend(mine);
        deps.run(args).await;
    }
    let ended = deps.now();
    let ran = up
        .consumers
        .iter()
        .map(|(name, each)| (name.clone(), ended.saturating_sub(each.started_at)))
        .collect();
    let mut left: Vec<String> = rows
        .iter()
        .filter(|r| !keys.contains(r.service.as_str()))
        .map(|r| r.id.clone())
        .collect();
    left.sort();
    (ran, listed.map(|_| left))
}

/// What a check's result says of the set it ran on, one sentence each. Pure.
pub fn beside_said(up: &BesideUp, consumers_ran: &BTreeMap<String, u64>) -> Vec<String> {
    let mut said: Vec<String> = up
        .stores
        .keys()
        .map(|n| format!("{n}: shared with the dev servers"))
        .collect();
    if !up.stores.is_empty() {
        said.push("while the production set is up, a shared store is on both networks and resolves a service's private name to the PRODUCTION container: a store that calls a service by name reaches the production one until the set is taken down".into());
    }
    for name in up.consumers.keys() {
        let secs = (*consumers_ran.get(name).unwrap_or(&0) as f64 / 1000.0).round() as u64;
        said.push(format!(
            "{name} ran beside the dev {name} for {secs} s on the same stores"
        ));
    }
    let mut cron = up.cron.clone();
    cron.sort();
    said.extend(
        cron.iter().map(|n| {
            format!("{n}: created from its production image, not run (a job on a schedule)")
        }),
    );
    said.extend(
        up.pre_deploy
            .iter()
            .map(|(n, s)| format!("{n} pre-deploy: {s}")),
    );
    said.extend(up.fresh_volumes.iter().map(|(n, v)| {
        format!(
            "{n}: a fresh volume of the production set's own ({}), not the dev one",
            v.join(", ")
        )
    }));
    said
}

/// Where a check looks for the set: its containers and the shared stores' rows, its network,
/// its router's loopback ports.
pub async fn beside_check_on(
    slug: &str,
    up: &BesideUp,
    deps: &dyn BesideDeps,
) -> Result<(Vec<Container>, String, BTreeMap<u16, u16>), CheckError> {
    let (mine, dev) = futures_util::future::join(deps.rows(&up.project), deps.rows(slug)).await;
    let (Some(mine), Some(dev)) = (mine, dev) else {
        return Err(CheckError::NothingToCheckListed);
    };
    let shared: BTreeSet<&str> = up.stores.values().map(|s| s.id.as_str()).collect();
    let mut rows = mine;
    rows.extend(dev.into_iter().filter(|r| shared.contains(r.id.as_str())));
    Ok((rows, up.network.clone(), up.ports.clone()))
}

/// The set asked of Docker: its files under `<state>/beside`, written whole, 0600 (the real [`BesideDeps`]). Every
/// command goes through `run` (the daemon's own Docker, `Checks::docker`; the real `docker` by default).
pub struct DockerBeside {
    pub dir: PathBuf,
    pub project: String,
    run: super::docker::DockerRun,
}

impl DockerBeside {
    pub fn with_run(state_dir: &Path, slug: &str, run: super::docker::DockerRun) -> Self {
        Self {
            dir: state_dir.join(BESIDE_DIR),
            project: beside_project(slug),
            run,
        }
    }
    async fn docker(&self, args: &[String]) -> DockerRan {
        let out = (self.run)(args.to_vec()).await;
        let stderr = match out.error {
            Some(error) if out.stderr.is_empty() => error,
            _ => out.stderr,
        };
        DockerRan {
            status: out.status,
            stdout: out.stdout,
            stderr,
        }
    }
}

impl BesideDeps for DockerBeside {
    fn run<'a>(&'a self, args: Vec<String>) -> Fut<'a, DockerRan> {
        Box::pin(async move { self.docker(&args).await })
    }
    fn compose<'a>(&'a self, args: Vec<String>) -> Fut<'a, ComposeRan> {
        Box::pin(async move {
            let file = self.dir.join("compose.json").to_string_lossy().to_string();
            let mut all = strings([
                "compose",
                "-p",
                &self.project,
                "-f",
                &file,
                "--profile",
                "cron",
            ]);
            all.extend(args);
            let ran = self.docker(&all).await;
            ComposeRan {
                status: ran.status,
                output: format!("{}{}", ran.stdout, ran.stderr),
            }
        })
    }
    fn rows<'a>(&'a self, project: &'a str) -> Fut<'a, Option<Vec<Container>>> {
        Box::pin(async move {
            let ran = self
                .docker(&strings([
                    "ps",
                    "-a",
                    "--filter",
                    &format!("label=com.docker.compose.project={project}"),
                    "--format",
                    PS_FORMAT,
                ]))
                .await;
            (ran.status == 0).then(|| container_rows(&ran.stdout))
        })
    }
    fn write(&self, path: &str, text: &str) -> std::io::Result<()> {
        file::write_private(&self.dir.join(path), text)
    }
    fn read(&self, path: &str) -> Option<String> {
        // None there, or none that can be read: no file.
        std::fs::read_to_string(self.dir.join(path)).ok()
    }
    fn own_check<'a>(&'a self, name: &'a str) -> Fut<'a, bool> {
        Box::pin(super::probes::healthcheck_passes(
            name,
            move |args| async move {
                let ran = self.docker(&args).await;
                (ran.status, ran.stdout)
            },
        ))
    }
    fn last_lines<'a>(&'a self, name: &'a str) -> Fut<'a, Vec<String>> {
        Box::pin(async move {
            let ran = self.docker(&strings(["logs", "--tail", "12", name])).await;
            last_n(&format!("{}{}", ran.stdout, ran.stderr), 12)
        })
    }
    fn now(&self) -> u64 {
        u64::try_from(clock::now_ms()).unwrap_or(0)
    }
    fn sleep<'a>(&'a self, ms: u64) -> Fut<'a, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}

// ---- the pure halves of the probes ---------------------------------------------------------------------------

pub use super::types::{Attached, CheckGroup, CheckRow, OffReference};

/// A check's results for a `/run` answer: every row, each bounded: 400 rows, 400 characters a detail.
pub fn check_rows(results: &[CheckRow]) -> Vec<CheckRow> {
    results
        .iter()
        .take(400)
        .map(|row| CheckRow {
            detail: super::base::js::slice16(&row.detail, 400).to_string(),
            ..row.clone()
        })
        .collect()
}

/// Whether a host name or address from the plan may be put on a probe's shell line: letters, digits and `_.:-`
/// only, and not an option (no leading `-`). Anything else is never a host that resolves.
fn shell_safe_host(h: &str) -> bool {
    !h.is_empty()
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// The script one probe container runs: every target tried at once, one marked line each.
pub fn connect_script(targets: &[(String, u16)]) -> String {
    let host_ok = shell_safe_host;
    let parts: Vec<String> = targets
        .iter()
        .enumerate()
        .map(|(index, (host, port))| {
            if host_ok(host) {
                format!("(nc -z -w 3 {host} {port} >/dev/null 2>&1 && echo \"__ok|{index}\" || echo \"__no|{index}\") &")
            } else {
                format!("echo \"__no|{index}\";")
            }
        })
        .collect();
    format!("{} wait", parts.join(" "))
}

/// `^__<word>\|(\d+)$` on one line.
fn marked_index(line: &str, word: &str) -> Option<usize> {
    let digits = line.strip_prefix(word)?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// What a probe container printed, one verdict per target, in order.
pub fn connect_verdicts(count: usize, stdout: &str, failure: &str) -> Vec<(bool, String)> {
    let ok: BTreeSet<usize> = stdout
        .split('\n')
        .filter_map(|l| marked_index(l, "__ok|"))
        .collect();
    let answered: BTreeSet<usize> = stdout
        .split('\n')
        .filter_map(|l| marked_index(l, "__ok|").or_else(|| marked_index(l, "__no|")))
        .collect();
    (0..count)
        .map(|index| {
            if ok.contains(&index) {
                (true, "resolved and connected".to_string())
            } else if answered.contains(&index) || failure.is_empty() {
                (false, "could not connect".to_string())
            } else {
                (false, failure.to_string())
            }
        })
        .collect()
}

/// One private address of the environment that a connection is tried to (`Probe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub name: String,
    pub address: String,
    pub port: u16,
}

/// What was seen from the machine and from inside the slice's network (`IsolationFacts`).
#[derive(Debug, Clone)]
pub struct IsolationFacts {
    pub guard: GuardState,
    pub probes: Vec<Probe>,
    pub open_from_machine: Vec<String>,
    pub open_from_container: Vec<String>,
    pub names: Vec<String>,
    pub resolved: Vec<String>,
    pub asked: bool,
}

fn isolation_row(
    ok: bool,
    subject: &str,
    what: String,
    target: String,
    detail: String,
) -> CheckRow {
    CheckRow {
        group: CheckGroup::Isolation,
        ok,
        subject: subject.to_string(),
        what,
        target,
        detail,
        ms: None,
    }
}

/// The Isolation rows for what was seen.
pub fn isolation_results(
    off_refs: &[OffReference],
    attached: &[Attached],
    facts: &IsolationFacts,
) -> Vec<CheckRow> {
    let mut results = vec![guard_row(facts)];
    for entry in attached {
        let name = &entry.name;
        results.push(isolation_row(true, "production", "ATTACHED".into(), name.clone(), format!("this machine reaches the environment's REAL {name} (--attach-private-network): writes to it are not contained")));
    }
    results.push(addresses_row(facts));
    if !facts.names.is_empty() {
        results.push(names_row(facts));
    }
    results.extend(
        off_refs
            .iter()
            .filter(|r| r.attached != Some(true))
            .map(|r| reference_row(r, facts)),
    );
    results
}

/// The network guard: on, or NOT ISOLATED.
fn guard_row(facts: &IsolationFacts) -> CheckRow {
    let on = facts.guard.state == "on";
    isolation_row(
        on,
        "production",
        "network guard".into(),
        "this machine".into(),
        if on {
            facts.guard.detail.clone()
        } else {
            format!(
                "NOT ISOLATED: {}. A write from here can reach the environment's real services",
                facts.guard.detail
            )
        },
    )
}

/// The environment's private addresses: each tried from the machine and from the slice's network; any that
/// accepted a connection is REACHABLE.
fn addresses_row(facts: &IsolationFacts) -> CheckRow {
    let mut open: Vec<String> = Vec::new();
    for said in facts
        .open_from_machine
        .iter()
        .map(|t| format!("{t} from the machine"))
        .chain(
            facts
                .open_from_container
                .iter()
                .map(|t| format!("{t} from a container")),
        )
    {
        if !open.contains(&said) {
            open.push(said);
        }
    }
    let tried: Vec<String> = facts
        .probes
        .iter()
        .map(|p| format!("{} {}:{}", p.name, p.address, p.port))
        .collect();
    let count = facts.probes.len();
    isolation_row(
        open.is_empty() && facts.asked,
        "production",
        if count > 0 {
            format!(
                "{count} private {}",
                if count == 1 { "address" } else { "addresses" }
            )
        } else {
            "private addresses".into()
        },
        "refuse a connection from here".into(),
        if !open.is_empty() {
            format!(
                "REACHABLE: {}. The environment's real service accepted a connection from this machine",
                open.join(", ")
            )
        } else if !facts.asked {
            "could not be tried from inside the slice's network".into()
        } else if count > 0 {
            format!(
                "refused from the machine and from the slice's network: {}",
                tried.join(", ")
            )
        } else {
            "the environment publishes no private address for these services; nothing to reach"
                .into()
        },
    )
}

/// The private names of services off in this slice: none may resolve here.
fn names_row(facts: &IsolationFacts) -> CheckRow {
    isolation_row(
        facts.resolved.is_empty() && facts.asked,
        "production",
        "private names of services off in this slice".into(),
        "do not resolve here".into(),
        if !facts.resolved.is_empty() {
            format!(
                "RESOLVES: {} resolved inside the slice's network, to something that is not this slice",
                facts.resolved.join(", ")
            )
        } else if facts.asked {
            format!("no such host: {}", facts.names.join(", "))
        } else {
            "could not be tried from inside the slice's network".into()
        },
    )
}

/// One reference to a service off in this slice (not attached): it must not resolve here.
fn reference_row(reference: &OffReference, facts: &IsolationFacts) -> CheckRow {
    let resolves = facts.resolved.contains(&reference.host);
    let what = if reference.variables.len() > 2 {
        format!(
            "{} +{} more",
            reference
                .variables
                .first()
                .map(String::as_str)
                .unwrap_or_default(),
            reference.variables.len() - 1
        )
    } else {
        reference.variables.join(", ")
    };
    let target = match reference.port {
        Some(port) if port != 0 => format!("{}:{port}", reference.host),
        _ => reference.host.clone(),
    };
    let detail = if resolves {
        format!(
            "{} is off in this slice, yet its name resolves here",
            reference.target
        )
    } else {
        format!(
            "{} references {}, which is off in this slice: add it or it will not resolve (it never reaches the environment's {})",
            reference.service, reference.target, reference.target
        )
    };
    isolation_row(!resolves, &reference.service, what, target, detail)
}

/// How long a set is given where a dead reference can be why it never comes up.
pub const DEAD_REFERENCE_START_MS: u64 = 30_000;

/// How long a check's production set may take to come up healthy: `budget_ms`, or
/// `short_ms` when a service's dead reference can be why it will not; `services` is each
/// service's name and dead references, `healthy` whether its dev containers are all running and healthy now. Pure.
pub fn beside_start_ms(
    budget_ms: u64,
    short_ms: u64,
    services: &[(String, Vec<String>)],
    healthy: impl Fn(&str) -> bool,
) -> u64 {
    let short = services
        .iter()
        .any(|(name, dead)| super::plan::dead_reference_cuts_short(dead, healthy(name)));
    if short {
        budget_ms.min(short_ms)
    } else {
        budget_ms
    }
}

/// How long one connection attempt to an environment address may go unanswered; each is tried twice.
pub const ISOLATION_WAIT_SEC: u64 = 1;

/// What the isolation probe runs inside the slice's network.
pub fn isolation_script(probes: &[Probe], names: &[String]) -> String {
    let w = ISOLATION_WAIT_SEC;
    let mut parts: Vec<String> = probes
        .iter()
        .map(|p| format!("({{ nc -z -w {w} {a} {port} 2>/dev/null || nc -z -w {w} {a} {port} 2>/dev/null; }} && echo \"__open|{a}:{port}\") &", a = p.address, port = p.port))
        .collect();
    // A name that is not a host name cannot resolve, and is never put on the shell line.
    parts.extend(names.iter().filter(|name| shell_safe_host(name)).map(|name| {
        format!(
            "(ping -c 1 -W 1 {name} 2>&1 | grep -q \"bad address\" || echo \"__resolves|{name}\") &"
        )
    }));
    parts.push("wait; echo __isolation_done".into());
    parts.join(" ")
}

/// True when a connection to `host:port` is accepted, on either of two tries (`accepts`).
pub async fn accepts(host: &str, port: u16) -> bool {
    for _ in 0..2 {
        let tried = tokio::time::timeout(
            Duration::from_secs(ISOLATION_WAIT_SEC),
            tokio::net::TcpStream::connect((host, port)),
        )
        .await;
        if matches!(tried, Ok(Ok(_))) {
            return true;
        }
    }
    false
}

/// What Docker said went wrong: its last line that is not the pointer to `--help`.
pub fn last_word(stderr: &str) -> String {
    let help = |line: &str| {
        let Some(rest) = line
            .strip_prefix("Run 'docker ")
            .or_else(|| line.strip_prefix("See 'docker "))
        else {
            return false;
        };
        rest.trim_start_matches(|c: char| c.is_ascii_lowercase() || c == ' ')
            .starts_with("--help'")
    };
    let last = stderr
        .trim()
        .split('\n')
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !help(l))
        .unwrap_or("");
    last.strip_prefix("docker: ").unwrap_or(last).to_string()
}

// ---- the verified record (W/verified.json) -----------------------------------------------------------------

/// The sentence a pass that cannot stand is recorded with (`/run { check: true }`).
pub const PASS_DOES_NOT_STAND: &str = "the check passed, but the build had failed, the tree changed while it ran (superseded by an edit: ask again), or what it probed was not the production set of this generation: nothing is verified by it";

/// The record of this daemon's machine: read, written atomically, and said in `/state` and `/git`.
pub struct VerifiedStore {
    file: PathBuf,
    machine_id: String,
    lost: Mutex<Option<String>>,
}

impl VerifiedStore {
    /// `state_dir` is `W` (`S/workspace`); `machine_id` is this daemon's machine id ("" outside a machine).
    pub fn new(state_dir: &Path, machine_id: &str) -> Self {
        Self {
            file: state_dir.join("verified.json"),
            machine_id: machine_id.to_string(),
            lost: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// `checkRecordLost` for `/state`: why the last check's answer is not on disk.
    pub fn record_lost(&self) -> Option<String> {
        self.lost.lock_anyway().clone()
    }

    /// The record whole. None while a write was lost, when none is there, or when it does not parse.
    pub fn read(&self) -> Option<VerifiedRecord> {
        if self.record_lost().is_some() {
            return None;
        }
        // No file, or one that does not parse: no record.
        super::base::file::read_json(&self.file)
    }

    /// Whether a record is of a check THIS daemon's machine ran.
    pub fn own(&self, record: &VerifiedRecord) -> bool {
        record.machine_id.as_deref().unwrap_or("") == self.machine_id
    }

    /// What the last check proved, or None (failed, none, or a clone's): the record less `check`, `machineId`,
    /// `failed`, `failures` and `containers`.
    pub fn verified(&self) -> Option<Value> {
        let kept = self.read()?;
        if kept.failed == Some(true) || !self.own(&kept) {
            return None;
        }
        let said = VerifiedRecord {
            check: None,
            machine_id: None,
            failed: None,
            failures: None,
            containers: None,
            ..kept
        };
        // A record is plain data: it always serializes.
        serde_json::to_value(said).ok()
    }

    /// For `/state` and `/git`: `verified`, `lastCheckFailed` or `verifiedInSource`, or nothing.
    pub fn verified_state(&self) -> Map<String, Value> {
        let mut state = Map::new();
        let Some(kept) = self.read() else {
            return state;
        };
        let failed = kept.failed == Some(true);
        if !self.own(&kept) {
            if !failed {
                state.insert(
                    "verifiedInSource".into(),
                    json!({ "machineId": kept.machine_id.clone().unwrap_or_default(), "at": kept.at, "generation": kept.generation, "head": kept.head, "tree": kept.tree }),
                );
            }
            return state;
        }
        if failed {
            let mut row = json!({ "at": kept.at, "generation": kept.generation, "head": kept.head, "tree": kept.tree });
            if let (Some(failures), Some(row)) = (
                kept.failures.as_ref().filter(|f| !f.is_empty()),
                row.as_object_mut(),
            ) {
                row.insert(
                    "failures".into(),
                    json!(failures.iter().take(20).collect::<Vec<_>>()),
                );
            }
            state.insert("lastCheckFailed".into(), row);
            return state;
        }
        if let Some(verified) = self.verified() {
            state.insert("verified".into(), verified);
        }
        state
    }

    /// Writes the record atomically; on failure removes what was there, and reads nothing until the next write.
    pub fn write(&self, record: &VerifiedRecord) {
        let written = serde_json::to_string(record)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                // The record goes into the state directory as it is; a missing one is not made here.
                if !self.file.parent().is_some_and(Path::is_dir) {
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                file::write_private(&self.file, format!("{text}\n"))
            });
        let mut lost = self.lost.lock_anyway();
        match written {
            Ok(()) => *lost = None,
            Err(error) => {
                let removed = match std::fs::remove_file(&self.file) {
                    Ok(()) => true,
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                };
                let first: String = error
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect();
                *lost = Some(format!(
                    "the last check's answer ({}, generation {}) could not be written ({first}); {}: nothing is verified until a check is recorded",
                    if record.failed == Some(true) {
                        "it failed"
                    } else {
                        "it passed"
                    },
                    record.generation,
                    if removed {
                        "the record before it was removed"
                    } else {
                        "the record before it could not be removed either, and is not read by this daemon"
                    }
                ));
            }
        }
    }

    /// The last check's answer, whichever it was: a pass is what was verified; a failure
    /// withdraws any pass before it. With no commit to name, the record is removed.
    #[allow(clippy::too_many_arguments)]
    pub fn record_check(
        &self,
        facts: &GitFacts,
        generation: u64,
        check: &CheckAnswer,
        passed: bool,
        containers: Option<Vec<String>>,
        images: BTreeMap<String, String>,
        production: Option<Production>,
        at: String,
    ) {
        if facts.head.is_empty() {
            // No record is what is wanted; one already gone is fine.
            let _ = std::fs::remove_file(&self.file);
            return;
        }
        let base = VerifiedRecord {
            machine_id: Some(self.machine_id.clone()),
            generation,
            head: facts.head.clone(),
            tree: facts.tree.clone(),
            clean: facts.uncommitted.is_empty(),
            uncommitted: facts.uncommitted.iter().map(|u| u.path.clone()).collect(),
            at,
            check: None,
            containers: None,
            images: None,
            production: None,
            failed: None,
            failures: None,
        };
        if !passed {
            let failures: Vec<String> = check.failures.iter().flatten().take(40).cloned().collect();
            self.write(&VerifiedRecord {
                failed: Some(true),
                failures: Some(failures),
                ..base
            });
            return;
        }
        self.write(&VerifiedRecord {
            check: Some(check.clone()),
            containers,
            images: if images.is_empty() {
                None
            } else {
                Some(images)
            },
            production,
            ..base
        });
    }

    /// After an apply or a seal: keep what was verified, drop the check's own answer.
    pub fn forget_check(&self) {
        if let Some(kept) = self.read().filter(|k| k.check.is_some()) {
            self.write(&VerifiedRecord {
                check: None,
                ..kept
            });
        }
    }

    /// The record's modification time, epoch ms.
    /// `None` when there is no record (or the system cannot say when it was written).
    pub fn written_ms(&self) -> Option<u64> {
        u64::try_from(super::base::file::modified_ms(&self.file)?).ok()
    }
}

/// A `/run` command running now, or whose `status` or `pid` file is at or after `since_ms`.
/// `running` is the `running` field of run.rs's `read_run`. Runs marked `carried` (a clone's) are not this daemon's.
pub fn command_since(
    runs_dir: &Path,
    since_ms: u64,
    running: impl Fn(&str) -> bool,
) -> Option<String> {
    // No runs directory: no command ran. A file whose time cannot be read is not counted.
    let entries = std::fs::read_dir(runs_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let dir = entry.path();
        if dir.join("carried").exists() {
            continue;
        }
        for file in ["status", "pid"] {
            let at = super::base::file::modified_ms(&dir.join(file))
                .and_then(|ms| u64::try_from(ms).ok());
            if at.is_some_and(|ms| ms >= since_ms) {
                return Some(name);
            }
        }
        if running(&name) {
            return Some(name);
        }
    }
    None
}

pub mod daemon;
pub mod gate;
pub mod hand_over;
pub mod kept;
pub mod production;

#[cfg(test)]
mod tests;
