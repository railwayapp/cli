//! The gate as the daemon gives it: the promotion, the set's operations and the check, over the plan as last
//! applied, Docker, and the production set of checks.rs.
//!
//! - [`DaemonBeside`]: the set that is up, taken down by label, described for a record, asked what changed since
//!   one.
//! - [`promote`]: the background production build in flight waited for (wire/production.rs), the production
//!   images of the services in dev mode built (the installed stack's build, called), the set
//!   rendered (compose.rs `render_beside`, called) and started beside the dev servers (checks.rs `beside_up`), with
//!   the start bound of a dead reference (checks.rs `beside_start_ms`).
//! - [`daemon_check`]: the probes (probes.rs) on the set when one is up, its stores joined again first; the
//!   `program` rows of the dev servers that failed; the `image` rows when the daemon has build records; the
//!   services that only consume ended; what the set shared said (`production.said`).
//! - The hooks the other packages call: [`plan_changed`], [`settled`], [`end_for_seal`], [`down_left`],
//!   [`production_state`].
//!
//! - The build records (stack/reuse.rs) are what the `image` rows are judged against (stack/reuse.rs `built_image`).
//!
//! - Which services a promotion builds: one whose record says its image is of the tree is skipped, and a check with
//!   nothing changed builds nothing (`built: false`).
//! - What changed in the workload since a record is the restart supervisor's own events first, then Docker's start and
//!   finish times.

use super::super::base::lock::LockAnyway;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{Map, Value, json};

use super::super::base::paths::Paths;
use super::super::compose;
use super::super::devmode::DevPlan;
use super::super::docker::{self, DockerRun};
use super::super::files::FilesHost;
use super::super::git::GitFacts;
use super::super::probes::{self, CheckOn, ProbeDocker};
use super::super::run::{Barrier, CheckAsked, CheckDone, RunHost};
use super::super::stack::applied::AppliedPlan;
use super::super::stack::reuse::{BuiltImage, ImageAsk, built_image, image_of_tree};
use super::super::types::LockState;
use super::super::types::{
    CheckAnswer, CheckGroup, CheckRow, LocalPlan, LocalService, ServiceKind, ServiceMode,
    VerifiedProduction,
};
use super::gate::{BesideOps, Gate, GateHost, PromotedImage, Promotion, SetNow};
use super::{
    BesidePlan, BesideRendered, BesideService, BesideStore, BesideUp, BesideUpOptions, CheckError,
    DockerBeside, VerifiedStore,
};

// ---- the handle ------------------------------------------------------------------------------------------------

/// What the checks ask of the engine they run in, that only the engine's top can answer: its lock, Docker as set
/// now, the lifecycle's state, the workspace's dev plan and live generation. `server/` gives it over the daemon.
#[async_trait]
pub trait ChecksHost: Send + Sync {
    /// This engine's Docker, as set now.
    fn docker(&self) -> docker::Docker;
    /// Where a check's rows are said (Status's documents).
    fn publisher(&self) -> Arc<dyn super::super::up::Publish>;
    fn lock_now(&self) -> LockState;
    /// An agent host is registered in this machine now.
    fn engine_host_is_some(&self) -> bool;
    /// Why the engine itself has the stack not serving now, if it does (the standing check asks nothing then).
    fn engine_holds(&self) -> Option<&'static str>;
    /// The engine is starting a clone's whole stack (its first start after a hand-over).
    fn starting_copy(&self) -> bool;
    /// The newest generation the lifecycle settled: live, or failed. `None` before the lifecycle is made.
    fn settled_generation(&self) -> Option<u64>;
    /// The newest generation that is live.
    fn applied(&self) -> u64;
    /// The lifecycle has a build in hand.
    fn building(&self) -> bool;
    /// Waits until the lifecycle's state changes, `at_most` long.
    async fn changed(&self, at_most: Duration);
    /// The dev plan, once the plan-up package gave it.
    fn dev_plan(&self) -> Option<Arc<dyn DevPlan>>;
    /// The services whose last edit did not go live, by name, sorted.
    fn dev_failed_names(&self) -> Vec<String>;
    /// What the restart supervisor saw die, start or go since `since_ms`.
    fn supervisor_changed_since(&self, since_ms: i64) -> Option<String>;
    /// The sync loop's last live record (`lastLive`).
    fn last_live(&self) -> Option<Value>;
    /// The workspace's generation now, once its watcher runs.
    fn workspace_generation(&self) -> Option<u64>;
    /// The lifecycle as the background build reads it; `None` before the lifecycle is made.
    fn engine_now(&self) -> Option<super::production::EngineNow>;
    /// Says (or clears) the background build in flight in the lifecycle's state.
    fn set_production_run(&self, said: Option<String>);
}

/// The checks of one daemon: the verified record, the production gate and its set, the background production build,
/// and what they ask of the engine ([`ChecksHost`]).
pub struct Checks {
    pub paths: Paths,
    /// The machine this daemon runs in, by id.
    pub machine_id: Option<String>,
    pub started_at: String,
    pub applied_plan: Arc<AppliedPlan>,
    pub verified: Arc<VerifiedStore>,
    gate: std::sync::OnceLock<Arc<DaemonGate>>,
    pub production: super::production::Production,
    /// The last check's record is of the plan before the one in force, so it answers no
    /// check until a check has run on this plan. Set by `/plan`, cleared when a check is recorded.
    pub record_of_plan_before: AtomicBool,
    host: Arc<dyn ChecksHost>,
}

impl Checks {
    pub fn new(
        paths: Paths,
        machine_id: Option<String>,
        started_at: String,
        applied_plan: Arc<AppliedPlan>,
        host: Arc<dyn ChecksHost>,
    ) -> Self {
        let verified = Arc::new(VerifiedStore::new(
            &paths.work,
            machine_id.as_deref().unwrap_or(""),
        ));
        Self {
            paths,
            machine_id,
            started_at,
            applied_plan,
            verified,
            gate: std::sync::OnceLock::new(),
            production: super::production::Production::default(),
            record_of_plan_before: AtomicBool::new(false),
            host,
        }
    }

    pub fn host(&self) -> &dyn ChecksHost {
        self.host.as_ref()
    }

    /// This engine's Docker, as set now.
    pub fn docker(&self) -> docker::Docker {
        self.host.docker()
    }
}

// ---- the set that is up -------------------------------------------------------------------------------------

/// The set a check probes, while it is up.
#[derive(Debug, Clone)]
pub struct BesideNow {
    pub up: BesideUp,
    pub stores: Vec<BesideStore>,
    /// The build record of each service that builds, read when the set was started (`built`).
    pub built: BTreeMap<String, Option<BuiltImage>>,
    /// The production image of each service that is not a store.
    pub images: BTreeMap<String, String>,
    /// `{ service, host, url }` for each route of the set's router.
    pub routes: Vec<Value>,
    /// How long each service that only consumes ran, once ended.
    pub consumers_ran: Option<BTreeMap<String, u64>>,
}

/// The gate's [`BesideOps`] over the real Docker.
pub struct DaemonBeside {
    state_dir: std::path::PathBuf,
    run: DockerRun,
    /// The slug the set is of (the plan last applied when it was started).
    slug: Mutex<Option<String>>,
    pub now: Mutex<Option<BesideNow>>,
}

impl DaemonBeside {
    pub fn new(state_dir: std::path::PathBuf, run: DockerRun, slug: Option<String>) -> Self {
        Self {
            state_dir,
            run,
            slug: Mutex::new(slug),
            now: Mutex::new(None),
        }
    }
    fn deps(&self, slug: &str) -> DockerBeside {
        DockerBeside::with_run(&self.state_dir, slug, self.run.clone())
    }
}

#[async_trait]
impl BesideOps for DaemonBeside {
    async fn down(&self) {
        *self.now.lock_anyway() = None;
        let slug = self.slug.lock_anyway().clone();
        if let Some(slug) = slug {
            super::beside_down(&slug, &self.deps(&slug)).await;
        }
    }

    async fn now(&self) -> Option<SetNow> {
        let now = self.now.lock_anyway().clone()?;
        // Containers that cannot be listed are not known: no set is described for a record.
        let containers = docker::workload_ids(&self.run, &now.up.project)
            .await
            .ok()?;
        Some(SetNow {
            containers,
            stores: now
                .up
                .stores
                .iter()
                .map(|(name, store)| (name.clone(), store.id.clone()))
                .collect(),
            images: now.images.clone(),
        })
    }

    /// The set's own containers by Docker's record of each; and each store it shared is still the container it was.
    async fn changed(
        &self,
        since_ms: u64,
        recorded: &VerifiedProduction,
    ) -> Result<Option<String>, CheckError> {
        let Some(slug) = self.slug.lock_anyway().clone() else {
            return Err(CheckError::NoSet);
        };
        let project = super::beside_project(&slug);
        if let Some(said) = docker::workload_changed_since(
            &self.run,
            &project,
            since_ms as i64,
            Some(recorded.containers.as_slice()),
            None,
        )
        .await
        {
            return Ok(Some(said));
        }
        // A listing that failed: it cannot be told (`Err`), and the record is not taken as standing.
        let Some(dev) = docker::containers_listed(&self.run, &slug).await else {
            return Err(CheckError::NotListed);
        };
        let other = recorded.stores.iter().find(|(_, id)| {
            !dev.iter()
                .any(|row| &row.id == *id && row.state == "running")
        });
        Ok(other.map(|(name, _)| format!("{name}'s container is not the one the check shared")))
    }
}

/// The gate of one daemon, and its set (kept in [`Checks`]).
pub struct DaemonGate {
    pub gate: Arc<Gate>,
    pub beside: Arc<DaemonBeside>,
    /// A set a daemon before this one left (or one that came with a cloned disk), taken down at
    /// this daemon's start ([`start`]); a promotion waits for it.
    cleared: Mutex<Option<Shared<BoxFuture<'static, ()>>>>,
}

/// The plan a check, its production set and the background production build run: the plan in force (the applied plan's
/// `plan_document`: the Railway file's when it is the truth, else the plan applied). Not `S/applied-plan.json` alone:
/// the engine's own applies after a file edit do not rewrite it, so an edit (a variable, an image, a start command)
/// would be missing from the production set.
pub fn plan_in_force(checks: &Checks) -> Result<Option<LocalPlan>, CheckError> {
    checks
        .applied_plan
        .plan_document()
        .map_err(CheckError::Plan)
}

/// The slug of the plan in force, when one can be read (a plan that cannot be read names no set to take down).
fn slug_in_force(checks: &Checks) -> Option<String> {
    plan_in_force(checks).ok().flatten().map(|p| p.slug)
}

impl DaemonGate {
    fn new(checks: &Checks) -> Self {
        // The plan in force (the applied plan's `plan_document`: the Railway file's when it is the truth).
        let slug = slug_in_force(checks);
        let beside = Arc::new(DaemonBeside::new(
            checks.paths.state.clone(),
            checks.docker().run,
            slug,
        ));
        let gate = Gate::new(Some(beside.clone() as Arc<dyn BesideOps>));
        Self {
            gate,
            beside,
            cleared: Mutex::new(None),
        }
    }

    fn deps(&self, slug: &str) -> DockerBeside {
        self.beside.deps(slug)
    }
}

/// This daemon's gate, made on first use.
pub fn of(checks: &Checks) -> Arc<DaemonGate> {
    checks
        .gate
        .get_or_init(|| Arc::new(DaemonGate::new(checks)))
        .clone()
}

/// At the daemon's start (serve, with the builder): what is left of a set a daemon before this one started is taken
/// down, found by its label.
pub fn start(checks: &Checks) {
    let daemon = of(checks);
    let slug = daemon.beside.slug.lock_anyway().clone();
    let Some(slug) = slug else { return };
    let deps = daemon.deps(&slug);
    let cleared: Shared<BoxFuture<'static, ()>> = async move {
        super::beside_down(&slug, &deps).await;
    }
    .boxed()
    .shared();
    *daemon.cleared.lock_anyway() = Some(cleared.clone());
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(cleared);
    }
}

// ---- the hooks the other packages call ---------------------------------------------------------------------------

/// `/plan` took another plan (`core.planChanged()`): a set of the plan before is taken down, and the record answers
/// no check until one has run on the plan in force.
pub fn plan_changed(checks: &Checks) {
    of(checks).gate.plan_changed(&checks.record_of_plan_before);
}

/// After a generation settled (the lifecycle's `settle`, through its `forget_check` hook): the record's own answer
/// is forgotten, and a set of an older generation is taken down once the settle has been recorded.
pub fn settled(checks: &Arc<Checks>) {
    checks.verified.forget_check();
    let daemon = of(checks);
    if daemon.gate.beside_of().is_none() {
        return;
    }
    let checks = Arc::downgrade(checks);
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        // The settle writes what it settled right after its hooks: read once it has.
        tokio::task::yield_now().await;
        let Some(checks) = checks.upgrade() else {
            return;
        };
        let Some(settled) = checks.host().settled_generation() else {
            return;
        };
        of(&checks).gate.settled(settled);
    });
}

/// The seal: a start in hand is waited for, then a set that is up is taken down before anything is stopped. True
/// when one was (the seal's step "the production set beside the dev servers taken down").
pub async fn end_for_seal(checks: &Checks) -> bool {
    of(checks).gate.end_for_seal().await
}

/// Ready, step 1, and `down`: whatever is left of a set is removed, found by its label, through `run` (the caller's
/// Docker: the lifecycle's hooks carry their own).
pub async fn down_left(checks: &Checks, run: &DockerRun) {
    let daemon = of(checks);
    *daemon.beside.now.lock_anyway() = None;
    let slug = daemon
        .beside
        .slug
        .lock_anyway()
        .clone()
        .or_else(|| slug_in_force(checks));
    if let Some(slug) = slug {
        super::beside_down(
            &slug,
            &DockerBeside::with_run(&checks.paths.state, &slug, run.clone()),
        )
        .await;
    }
}

/// A newer edit: a start of the set in hand is stopped.
pub fn supersede(checks: &Checks) {
    if let Some(daemon) = checks.gate.get() {
        daemon.gate.supersede();
    }
}

/// A check's start of the production set is in hand: the background build waits.
pub fn promoting(checks: &Checks) -> bool {
    checks
        .gate
        .get()
        .is_some_and(|daemon| daemon.gate.promoting())
}

/// `/state`'s `production` with the gate's fields; as it is before the gate is made.
pub fn production_state(checks: &Checks, base: Map<String, Value>) -> Map<String, Value> {
    match checks.gate.get() {
        Some(daemon) => daemon.gate.production_state(base),
        None => base,
    }
}

/// When the last promotion ended (`unchangedMs` counts from it too).
pub fn last_promotion_ms(checks: &Checks) -> Option<i64> {
    checks
        .gate
        .get()
        .and_then(|daemon| daemon.gate.last_promotion_ms())
}

// ---- the services in dev mode -------------------------------------------------------------------------------

fn modes(checks: &Checks) -> Vec<(String, super::super::devmode::plan::ModeSaid)> {
    checks
        .host()
        .dev_plan()
        .map(|dev| dev.modes_now().0)
        .unwrap_or_default()
}

/// The services whose mode is not `production image`, by name, sorted.
pub fn dev_services(checks: &Checks) -> Vec<String> {
    let mut names: Vec<String> = modes(checks)
        .into_iter()
        .filter(|(_, said)| said.mode != ServiceMode::ProductionImage)
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

// ---- promote ------------------------------------------------------------------------------------------------

fn is_database(service: &LocalService) -> bool {
    service.kind == ServiceKind::Database
}

/// The parts of the plan the set needs.
pub fn beside_plan_of(plan: &LocalPlan) -> BesidePlan {
    BesidePlan {
        slug: plan.slug.clone(),
        services: plan
            .services
            .iter()
            .map(|s| BesideService {
                key: s.key.clone(),
                name: s.name.clone(),
                store: is_database(s),
                replicas: s.replicas,
                cron: s.cron.is_some(),
                volumes: s.volumes.iter().map(|v| v.volume.clone()).collect(),
            })
            .collect(),
    }
}

/// compose.rs's render of the set, as checks.rs's start takes it.
pub fn rendered_of(rendered: &compose::BesideRendered) -> BesideRendered {
    BesideRendered {
        compose: serde_json::to_value(&rendered.rendered.compose).unwrap_or(Value::Null),
        compose_text: rendered.rendered.compose.to_text().unwrap_or_default(),
        caddyfile: rendered.rendered.caddyfile.clone(),
        long_running: rendered.rendered.long_running.clone(),
        one_shot: rendered.rendered.one_shot.clone(),
        cron: rendered.rendered.cron.clone(),
        stores: rendered
            .stores
            .iter()
            .map(|s| BesideStore {
                key: s.key.clone(),
                name: s.name.clone(),
                aliases: s.aliases.clone(),
            })
            .collect(),
        consumers: rendered.consumers.clone(),
        listens: rendered.listens.clone(),
        network: rendered.network.clone(),
    }
}

/// Whether a service's build record says its image is of the tree as it is.
pub fn image_is_current(state_dir: &std::path::Path, service: &LocalService) -> bool {
    built_image(state_dir, service).is_some_and(|b| b.current)
}

/// Whether a service's production image is due: it has a build, is in dev mode (`dev` names them), and its record
/// does not say its image is of the tree as it is. Only these are built for the production image.
pub fn production_due(state_dir: &std::path::Path, service: &LocalService, dev: &[String]) -> bool {
    service.build.is_some() && dev.contains(&service.name) && !image_is_current(state_dir, service)
}

/// [`production_due`], and also due when the image its record names is no longer in Docker, not only by the record.
/// Found live: a record said current while the tag-tidying after an apply had removed its image, and the check failed
/// pulling it ("could not be built or started") instead of building.
pub async fn production_due_now(
    run: &docker::DockerRun,
    state_dir: &std::path::Path,
    service: &LocalService,
    dev: &[String],
) -> bool {
    if production_due(state_dir, service, dev) {
        return true;
    }
    if service.build.is_none() || !dev.contains(&service.name) {
        return false;
    }
    let Some(image) = recorded_image(state_dir, service) else {
        return true;
    };
    run(vec![
        "image".into(),
        "inspect".into(),
        "--format".into(),
        "{{.Id}}".into(),
        image,
    ])
    .await
    .status
        != 0
}

/// A service as its production image is built: no dev mode, so the stack's reuse asks the whole fingerprint.
pub fn production_service(service: &LocalService) -> LocalService {
    LocalService {
        dev: None,
        ..service.clone()
    }
}

/// The routes of the set's router, as a promotion and a check say them.
pub fn set_routes(plan: &LocalPlan, up: &BesideUp) -> Vec<Value> {
    plan.router
        .routes
        .iter()
        .map(|route| {
            let service = plan.services.iter().find(|s| s.key == route.upstream).map(|s| s.name.clone()).unwrap_or_else(|| route.upstream.clone());
            let port = up.ports.get(&route.listen).map(|p| p.to_string()).unwrap_or_else(|| "undefined".into());
            json!({ "service": service, "host": format!("{}:{}", route.host, route.listen), "url": format!("http://127.0.0.1:{port}") })
        })
        .collect()
}

/// The promotion's `set`.
pub fn promotion_set(up: &BesideUp, routes: Option<&[Value]>) -> Value {
    let mut set = Map::new();
    set.insert("project".into(), json!(up.project));
    set.insert(
        "shared".into(),
        json!(
            up.stores
                .iter()
                .map(|(name, store)| (name.clone(), store.container.clone()))
                .collect::<BTreeMap<_, _>>()
        ),
    );
    if let Some(routes) = routes {
        set.insert("routes".into(), json!(routes));
    }
    set.insert("preDeploy".into(), json!(up.pre_deploy));
    set.insert(
        "onlyForTheCheck".into(),
        json!(up.consumers.keys().collect::<Vec<_>>()),
    );
    set.insert("notRun".into(), json!(up.cron));
    set.insert("freshVolumes".into(), json!(up.fresh_volumes));
    set.insert("steps".into(), json!(up.steps));
    Value::Object(set)
}

/// A check's promotion: the production images of the tree as it is, built; the set rendered, started beside the dev
/// servers and waited healthy. `signal` is set by a newer edit.
pub async fn promote(checks: &Checks, signal: Arc<AtomicBool>) -> Result<Promotion, CheckError> {
    let began = Instant::now();
    let ms = || began.elapsed().as_millis() as u64;
    let daemon = of(checks);
    let cleared = daemon.cleared.lock_anyway().clone();
    if let Some(cleared) = cleared {
        cleared.await;
    }
    // The plan in force: the Railway file's when it is the truth (an edit to it is in the set), else the plan
    // applied.
    let Some(plan) = plan_in_force(checks)? else {
        return Err(CheckError::NoPlan);
    };
    *daemon.beside.slug.lock_anyway() = Some(plan.slug.clone());
    let dev: Vec<String> = dev_services(checks);
    // The daemon's background production build in flight is of this very tree: waited for, not stopped.
    while super::production::state(checks).get("building").is_some() {
        checks.host().changed(Duration::from_millis(500)).await;
    }
    // The builds go through the installed stack (stack.rs's build, as the background build's).
    let Some(stack) = super::super::up::installed_stack() else {
        return Err(CheckError::NoStack);
    };
    let (images, services) =
        match production_images(checks, &plan, stack.as_ref(), &dev, &signal, began).await {
            Ok(built) => built,
            Err(ended) => return Ok(ended),
        };
    let shared = &plan;
    let env = compose::RenderEnv::read(&checks.paths.state);
    // Naming the attached hosts runs `getent` (up to 10 s a name): asked off the async runtime.
    let network =
        super::super::stack::container_network(shared, &super::super::stack::guard::real_run())
            .await;
    let rendered = compose::render_beside(shared, &env, &network, |s| images.get(&s.key).cloned());
    let rendered = rendered_of(&rendered);
    let start_ms = set_start_ms(checks, &plan).await;
    let deps = daemon.deps(&plan.slug);
    let up = super::beside_up(
        &beside_plan_of(&plan),
        &rendered,
        &deps,
        BesideUpOptions {
            signal: Some(&signal),
            start_ms: Some(start_ms),
        },
    )
    .await;
    let routes = set_routes(&plan, &up);
    let kept = up.ok || (up.not_healthy.is_some() && up.superseded != Some(true));
    *daemon.beside.now.lock_anyway() =
        kept.then(|| beside_now_of(checks, &plan, &up, &rendered, &images, routes.clone()));
    Ok(Promotion {
        ok: up.ok,
        ms: ms(),
        services,
        superseded: up.superseded,
        service: up.service.clone(),
        not_healthy: up
            .not_healthy
            .clone()
            .filter(|_| up.superseded != Some(true)),
        lines: if up.ok {
            None
        } else {
            Some(up.lines.clone().unwrap_or_default())
        },
        set: Some(promotion_set(&up, kept.then_some(routes.as_slice()))),
    })
}

/// The production images a promotion starts the set with: each service that builds, built where it is in dev mode and
/// its record does not say its image is of the tree as it is (or the image is gone from Docker). Answers each service's
/// image by key, and what the promotion says of each; `Err` is the promotion's answer (superseded, or a build that
/// failed).
async fn production_images(
    checks: &Checks,
    plan: &LocalPlan,
    stack: &dyn super::super::up::Stack,
    dev: &[String],
    signal: &AtomicBool,
    began: Instant,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, PromotedImage>), Promotion> {
    // What the stack applied is plain data: it always serializes; none applied is `null`.
    let applied = stack
        .applied_services()
        .await
        .and_then(|a| serde_json::to_value(a).ok())
        .unwrap_or(Value::Null);
    let applied_image = |key: &str| {
        applied
            .get(key)
            .and_then(|s| s.get("image"))
            .and_then(Value::as_str)
            .map(String::from)
    };
    let mut images: BTreeMap<String, String> = BTreeMap::new();
    let mut services: BTreeMap<String, PromotedImage> = BTreeMap::new();
    // `built` says, per service, whether its record was not current before.
    let current: BTreeMap<String, bool> = plan
        .services
        .iter()
        .filter(|s| s.build.is_some())
        .map(|s| (s.name.clone(), image_is_current(&checks.paths.state, s)))
        .collect();
    let ms = || began.elapsed().as_millis() as u64;
    let docker_now = checks.docker().run;
    for service in plan.services.iter() {
        let Some(build) = service.build.as_ref() else {
            continue;
        };
        let due = production_due_now(&docker_now, &checks.paths.state, service, dev).await;
        // An image found missing is built now, so it was not current.
        let was_current = current.get(&service.name).copied().unwrap_or(false) && !due;
        if due {
            let superseded = |services: BTreeMap<String, PromotedImage>| Promotion {
                ok: false,
                ms: ms(),
                services,
                superseded: Some(true),
                lines: Some(vec![]),
                ..Promotion::default()
            };
            if signal.load(Ordering::SeqCst) {
                return Err(superseded(services));
            }
            let built = stack.build(&production_service(service), build).await;
            if signal.load(Ordering::SeqCst) {
                return Err(superseded(services));
            }
            if !built.ok {
                let mut lines = vec![format!(
                    "the production image of {} did not build",
                    service.name
                )];
                lines.extend(built.lines.iter().rev().take(12).rev().cloned());
                return Err(Promotion {
                    ok: false,
                    ms: ms(),
                    services,
                    lines: Some(lines),
                    ..Promotion::default()
                });
            }
        }
        // The image its record names (`recorded_image`), else the plan's.
        let image = recorded_image(&checks.paths.state, service)
            .or_else(|| applied_image(&service.key))
            .unwrap_or_else(|| service.image.clone());
        images.insert(service.key.clone(), image.clone());
        services.insert(
            service.name.clone(),
            PromotedImage {
                image,
                built: !was_current,
            },
        );
    }
    Ok((images, services))
}

/// The set's start bound: the longest start budget of the services, no less than 60 s; 30 s where a dead reference
/// can be why a service never comes up (not where its dev containers are healthy with it now).
async fn set_start_ms(checks: &Checks, plan: &LocalPlan) -> u64 {
    let scale = super::super::base::settings::get()
        .start_timeout_scale
        .filter(|s| *s > 0)
        .unwrap_or(1);
    let budget = plan
        .services
        .iter()
        .map(|s| super::super::up::start_budget(Some(s), false, None, scale).seconds * 1000)
        .max()
        .unwrap_or(0)
        .max(60_000);
    let run = checks.docker().run;
    // A listing that fails is not known: asked once more; still failing, no service is taken for unhealthy (its start
    // keeps its whole bound rather than the dead-reference cut).
    let dev_rows = docker::containers_listed_again(&run, &plan.slug).await;
    let healthy = |name: &str| {
        let Some(dev_rows) = &dev_rows else {
            return true;
        };
        let Some(key) = plan
            .services
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.key.clone())
        else {
            return false;
        };
        let mine: Vec<_> = dev_rows.iter().filter(|r| r.service == key).collect();
        !mine.is_empty()
            && mine
                .iter()
                .all(|r| r.state == "running" && (r.health == "healthy" || r.health.is_empty()))
    };
    let dead: Vec<(String, Vec<String>)> = plan
        .services
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                super::super::plan::dead_references(plan, &s.name),
            )
        })
        .collect();
    super::beside_start_ms(budget, super::DEAD_REFERENCE_START_MS, &dead, healthy)
}

/// The set a check probes, as a promotion leaves it up.
fn beside_now_of(
    checks: &Checks,
    plan: &LocalPlan,
    up: &BesideUp,
    rendered: &BesideRendered,
    images: &BTreeMap<String, String>,
    routes: Vec<Value>,
) -> BesideNow {
    BesideNow {
        up: up.clone(),
        stores: rendered.stores.clone(),
        // The build records as they are when the set is started: what its images are judged against.
        built: plan
            .services
            .iter()
            .filter(|s| s.build.is_some())
            .map(|s| (s.name.clone(), built_image(&checks.paths.state, s)))
            .collect(),
        images: plan
            .services
            .iter()
            .filter(|s| !is_database(s))
            .map(|s| {
                (
                    s.name.clone(),
                    images
                        .get(&s.key)
                        .cloned()
                        .unwrap_or_else(|| s.image.clone()),
                )
            })
            .collect(),
        routes,
        consumers_ran: None,
    }
}

// ---- the check ------------------------------------------------------------------------------------------------

/// The image each service with a build last recorded, else none.
pub fn recorded_image(state_dir: &std::path::Path, service: &LocalService) -> Option<String> {
    service.build.as_ref()?;
    super::super::stack::reuse::read_record(state_dir, &service.key)
        .map(|r| r.image)
        .filter(|i| !i.is_empty())
}

/// The `image` rows of a whole check: one for each code or function service whose image can be judged against the
/// tree; a service in dev mode with no set up has one only when it fails. `records` reads a service's build record.
pub fn image_rows(
    plan: &LocalPlan,
    set: Option<&BesideNow>,
    applied: &Value,
    records: &dyn Fn(&LocalService) -> Option<BuiltImage>,
    has_machine_id: bool,
) -> Vec<CheckRow> {
    let mut rows = Vec::new();
    for service in &plan.services {
        if service.kind != ServiceKind::Code && service.kind != ServiceKind::Function {
            continue;
        }
        let mounted = set.is_none() && service.dev.is_some();
        let builds = service.build.is_some();
        let ask = ImageAsk {
            name: service.name.clone(),
            builds,
            code_here: builds || service.fallback.is_some() || service.prebuilt == Some(true),
            has_machine_id,
            named: service.prebuilt == Some(true),
            dev: mounted,
            record: if !builds {
                None
            } else {
                match set {
                    Some(set) => set.built.get(&service.name).cloned().flatten(),
                    None => records(service),
                }
            },
            probed: match set {
                Some(set) => set.images.get(&service.name).cloned(),
                None => Some(
                    applied
                        .get(&service.key)
                        .and_then(|s| s.get("image"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| service.image.clone()),
                ),
            },
        };
        if let Some((ok, target, detail)) = image_of_tree(&ask)
            && !(mounted && ok)
        {
            rows.push(CheckRow {
                group: CheckGroup::Health,
                ok,
                subject: service.name.clone(),
                what: "image".into(),
                target,
                detail,
                ms: None,
            });
        }
    }
    rows
}

/// The `program` rows: a service whose program the daemon knows has failed fails the check in so many words. `modes` is
/// each service's mode as said now.
pub fn program_rows(modes: &[(String, super::super::devmode::plan::ModeSaid)]) -> Vec<CheckRow> {
    modes
        .iter()
        .filter_map(|(name, said)| {
            let failed = said.failed.as_ref()?;
            let detail: String = failed
                .lines
                .first()
                .cloned()
                .unwrap_or_else(|| "its program failed".into())
                .chars()
                .take(300)
                .collect();
            Some(CheckRow {
                group: CheckGroup::Health,
                ok: false,
                subject: name.clone(),
                what: "program".into(),
                target: said
                    .command
                    .clone()
                    .unwrap_or_else(|| "its dev server".into()),
                detail,
                ms: None,
            })
        })
        .collect()
}

/// The build records' source: the image a service was built as, when it was.
pub type ImageRecords = dyn Fn(&LocalService) -> Option<BuiltImage> + Sync;

/// A check of the groups asked. `records` reads a service's build record.
pub async fn daemon_check(
    checks: &Checks,
    groups: Option<Vec<CheckGroup>>,
    docker: Arc<dyn ProbeDocker>,
    records: &ImageRecords,
) -> Result<CheckAnswer, CheckError> {
    // The plan in force.
    let Some(plan) = plan_in_force(checks)? else {
        return Ok(CheckAnswer {
            passed: 0,
            failed: 1,
            failures: Some(vec![
                "no plan has been brought up here (/plan/up): there is nothing to check".into(),
            ]),
            results: None,
            production: None,
        });
    };
    let daemon = of(checks);
    // With the set up, it is what is probed; asked for some groups only (a set that could not be started), what runs.
    let set = if groups.is_some() {
        None
    } else {
        daemon.beside.now.lock_anyway().clone()
    };
    let deps = daemon.deps(&plan.slug);
    let mut set = set;
    if let Some(now) = set.as_mut()
        && let Err(lost) = rejoin_stores(&daemon, &plan.slug, now, &deps).await
    {
        return Ok(lost);
    }
    let run = checks.docker().run;
    let listed = match &set {
        Some(now) => super::beside_check_on(&plan.slug, &now.up, &deps)
            .await
            .map(|(rows, network, ports)| (rows, Some(CheckOn { network, ports }))),
        None => docker::containers_listed(&run, &plan.slug)
            .await
            .map(|rows| (rows, None))
            .ok_or(CheckError::NothingToCheckListed),
    };
    // Not known is not "nothing runs": the check answers that it could not look, rather than failing each probe.
    let (rows, on) = match listed {
        Ok(listed) => listed,
        Err(why) => {
            return Ok(CheckAnswer {
                passed: 0,
                failed: 1,
                failures: Some(vec![why.to_string()]),
                results: None,
                production: None,
            });
        }
    };
    let mut results = probes::check(&plan, &rows, groups.as_deref(), docker, on.as_ref()).await;
    if groups.is_none() {
        // What the stack applied is plain data: it always serializes; none applied is `null`.
        let applied = match super::super::up::installed_stack() {
            Some(stack) => stack
                .applied_services()
                .await
                .and_then(|a| serde_json::to_value(a).ok())
                .unwrap_or(Value::Null),
            None => Value::Null,
        };
        results.extend(image_rows(
            &plan,
            set.as_ref(),
            &applied,
            records,
            checks.machine_id.is_some(),
        ));
        results.extend(program_rows(&modes(checks)));
    }
    let mut answer = probes::answer_of(&results);
    if let Some(now) = set.as_mut() {
        answer.production = Some(production_said(&daemon, now, &deps).await);
    }
    Ok(answer)
}

/// A failed check's answer of one sentence.
fn failed_with(failure: String) -> CheckAnswer {
    CheckAnswer {
        passed: 0,
        failed: 1,
        failures: Some(vec![failure]),
        results: None,
        production: None,
    }
}

/// The set's shared stores joined again before its probes (a store's container may be another one now); `Err` is the
/// check's answer when one is lost or cannot be told.
async fn rejoin_stores(
    daemon: &DaemonGate,
    slug: &str,
    now: &mut BesideNow,
    deps: &DockerBeside,
) -> Result<(), CheckAnswer> {
    match super::join_stores(slug, &now.stores, &now.up.network, deps).await {
        super::Joined::Failed { lines, .. } => Err(failed_with(format!(
            "the production set lost a store it shares with the dev servers: {}",
            lines.join("; ")
        ))),
        super::Joined::NotKnown { lines } => Err(failed_with(format!(
            "whether the production set still has the stores it shares with the dev servers is not known: {}",
            lines.join("; ")
        ))),
        super::Joined::Ok { stores, .. } => {
            now.up.stores = stores.clone();
            if let Some(kept) = daemon.beside.now.lock_anyway().as_mut() {
                kept.up.stores = stores;
            }
            Ok(())
        }
    }
}

/// The answer's `production`: the services that only consume ended (they ran for the probes only, ended before
/// anything is recorded), and what the set shared, ran and did not run said.
async fn production_said(
    daemon: &DaemonGate,
    now: &mut BesideNow,
    deps: &DockerBeside,
) -> BTreeMap<String, Value> {
    if now.consumers_ran.is_none() {
        let (ran, _) = super::end_consumers(&now.up, deps).await;
        now.consumers_ran = Some(ran.clone());
        if let Some(kept) = daemon.beside.now.lock_anyway().as_mut() {
            kept.consumers_ran = Some(ran);
        }
    }
    let said = super::beside_said(
        &now.up,
        now.consumers_ran.as_ref().unwrap_or(&BTreeMap::new()),
    );
    let mut production = BTreeMap::new();
    production.insert("project".to_string(), json!(now.up.project));
    production.insert("said".to_string(), json!(said));
    production.insert("routes".to_string(), json!(now.routes));
    production
}

// ---- the daemon's GateHost ------------------------------------------------------------------------------------

/// What one `/run { check: true }` asks of the daemon.
pub struct DaemonHost<'a, H: RunHost + ?Sized> {
    pub checks: &'a Checks,
    pub host: &'a H,
    pub docker: Arc<dyn ProbeDocker>,
}

/// When an agent host was last alive (epoch ms); 0 when none has said so (no file, or one that does not parse).
fn host_last_alive(checks: &Checks) -> u64 {
    super::super::base::file::read_json::<Value>(&checks.paths.work.join("host-last-alive.json"))
        .and_then(|v| v.get("at").and_then(Value::as_f64))
        .map(|at| at.max(0.0) as u64)
        .unwrap_or(0)
}

/// The project's git facts, against the head it was seeded from.
pub fn git_facts_of(checks: &Checks) -> GitFacts {
    let root = checks.paths.project.clone();
    let base =
        super::super::git::seed_file_of(&root).and_then(|f| super::super::git::seed_head(&f));
    super::super::git::git_facts(&root, base.as_deref(), &Default::default())
}

#[async_trait]
impl<H: RunHost + ?Sized> GateHost for DaemonHost<'_, H> {
    async fn barrier(&self, needs: u64) -> Barrier {
        self.host.barrier(needs, 300_000).await
    }
    async fn flush(&self) -> u64 {
        FilesHost::flush(self.host).await
    }
    fn applied(&self) -> u64 {
        self.checks.host().applied()
    }
    async fn until_not_building(&self) {
        let deadline = Instant::now() + Duration::from_secs(15 * 60);
        while self.checks.host().building() && Instant::now() < deadline {
            self.checks.host().changed(Duration::from_millis(500)).await;
        }
    }
    fn dev_services(&self) -> Vec<String> {
        dev_services(self.checks)
    }
    async fn promote(&self, signal: Arc<AtomicBool>) -> Result<Promotion, CheckError> {
        // The quiet period's timer is cleared; a newer edit stops this start
        // through `production::supersede` (the gate's `supersede`).
        super::production::clear_timer(self.checks);
        promote(self.checks, signal).await
    }
    async fn check(&self, groups: Option<Vec<CheckGroup>>) -> Result<CheckAnswer, CheckError> {
        // The image row's build records.
        let state = self.checks.paths.state.clone();
        let records = move |s: &LocalService| built_image(&state, s);
        daemon_check(self.checks, groups, self.docker.clone(), &records).await
    }
    fn store(&self) -> Arc<VerifiedStore> {
        self.checks.verified.clone()
    }
    fn git_facts(&self) -> GitFacts {
        git_facts_of(self.checks)
    }
    fn knows_workload(&self) -> bool {
        true
    }
    async fn workload(&self) -> Option<Vec<String>> {
        let plan = self.checks.applied_plan.plan()?;
        // A listing that failed: the workload is not known (a record then names none).
        docker::workload_ids(&self.checks.docker().run, &plan.slug)
            .await
            .ok()
    }
    async fn workload_changed(
        &self,
        since_ms: u64,
        recorded: Option<&[String]>,
    ) -> Option<Result<Option<String>, CheckError>> {
        // The supervisor's own events first: a death, start or removal it saw.
        if let Some(said) = self.checks.host().supervisor_changed_since(since_ms as i64) {
            return Some(Ok(Some(said)));
        }
        let Some(plan) = self.checks.applied_plan.plan() else {
            return Some(Err(CheckError::NoPlan));
        };
        Some(Ok(docker::workload_changed_since(
            &self.checks.docker().run,
            &plan.slug,
            since_ms as i64,
            recorded,
            None,
        )
        .await))
    }
    fn host_registered(&self) -> bool {
        self.checks.host().engine_host_is_some()
    }
    fn host_last_alive_ms(&self) -> u64 {
        host_last_alive(self.checks)
    }
    fn command_since(&self, since_ms: u64) -> bool {
        let work = self.checks.paths.work.clone();
        super::command_since(&work.join("runs"), since_ms, |name| {
            super::super::run::read_run(&work, name).get("running") == Some(&Value::Bool(true))
        })
        .is_some()
    }
    fn modes_images(&self) -> BTreeMap<String, String> {
        modes(self.checks)
            .into_iter()
            .filter_map(|(name, said)| said.image.map(|image| (name, image)))
            .collect()
    }
    fn record_of_plan_before(&self) -> &AtomicBool {
        &self.checks.record_of_plan_before
    }
    fn now_iso(&self) -> String {
        super::super::base::clock::now_iso()
    }
}

/// `RunHost::check` for the daemon: the gate's check block; then the check's rows to the state feed.
pub async fn host_check<H: RunHost + ?Sized>(
    checks: &Checks,
    host: &H,
    asked: CheckAsked,
    docker: Arc<dyn ProbeDocker>,
) -> Option<anyhow::Result<CheckDone>> {
    let gate = of(checks).gate.clone();
    let daemon = DaemonHost {
        checks,
        host,
        docker,
    };
    let done = gate
        .run_check(&daemon, asked)
        .await
        .map_err(anyhow::Error::new);
    if let Ok(done) = &done {
        publish_check(checks, &done.check).await;
    }
    Some(done)
}

/// The rows a whole check's answer gives the feed: its own rows; an answer with none (a set that could not start, a
/// check that gave failures only) is one failing Health row per failure.
pub fn feed_rows(check: &Value) -> Vec<Value> {
    if let Some(rows) = check.get("results").and_then(Value::as_array) {
        return rows.clone();
    }
    let failures: Vec<String> = check
        .get("failures")
        .and_then(Value::as_array)
        .map(|f| {
            f.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .filter(|f: &Vec<String>| !f.is_empty())
        .unwrap_or_else(|| vec!["the daemon's check gave no result".into()]);
    failures
        .into_iter()
        .map(|detail| json!({ "group": "Health", "ok": false, "subject": "production", "what": "start", "target": "the production set", "detail": detail }))
        .collect()
}

/// A whole check's rows into the state feed: they replace the check on record, ride along every later refresh, and are
/// dropped by the next `up` (publish.rs: a phase of `starting` or `building` starts over). A whole check is the
/// daemon's `/run { check }`, so it publishes here. Part of a check (`--groups`) is never published: the daemon has
/// none to publish.
pub async fn publish_check(checks: &Checks, check: &Value) {
    // A plan that cannot be read has no services to publish the check's rows under.
    let Some(mut plan) = plan_in_force(checks).ok().flatten() else {
        return;
    };
    // Its modes as applied: a plan from the Railway file carries none, and the feed would lose every service's mode at
    // each check.
    super::super::devmode::dev_plan::annotate_as_applied(&checks.paths.state, &mut plan);
    // A listing that fails is not known: the check is recorded and nothing is rendered from it, so no document says a
    // healthy stack is stopped; the refresher renders it with what it last read.
    let listed = docker::containers_listed(&checks.docker().run, &plan.slug).await;
    let unlisted = listed.is_none();
    let containers = listed.unwrap_or_default();
    let slice =
        super::super::plan::read_applied_up(&checks.paths.state).and_then(|up| up.options.slice);
    let results = feed_rows(check);
    checks.host.publisher().checked(
        &checks.paths.state,
        &plan,
        (!unlisted).then_some(containers),
        slice.as_ref(),
        &results,
    );
}

#[cfg(test)]
pub(crate) mod tests {
    //! The daemon's halves of the check that need no Docker: the rows it adds, the set's render as checks.rs starts it,
    //! and what a promotion says of the set.
    use super::*;

    pub(crate) fn demo() -> LocalPlan {
        serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap()
    }

    /// With a set, the set's images against the records read when it started; without one, what is applied against
    /// the records now, and a service in dev mode only when its row fails.
    #[test]
    pub(crate) fn the_image_rows_of_a_whole_check() {
        let mut plan = demo();
        let applied = json!({ "web": { "image": "local/sampleapp-web@sha256:w1" }, "api": { "image": "local/sampleapp-api@sha256:a1" } });
        let current = |s: &LocalService| {
            Some(BuiltImage {
                image: format!("local/sampleapp-{}@sha256:{}1", s.key, &s.key[..1]),
                current: true,
                dev_current: None,
            })
        };
        let rows = image_rows(&plan, None, &applied, &current, false);
        let said: Vec<String> = rows
            .iter()
            .map(|r| format!("{}:{}:{}", r.subject, r.ok, r.target))
            .collect();
        // web and api are probed as applied and built from the tree; worker is applied as its plan's tag, another image.
        assert_eq!(
            said,
            [
                "web:true:local/sampleapp-web@sha256:w1",
                "api:true:local/sampleapp-api@sha256:a1",
                "worker:false:local/sampleapp-worker:latest"
            ]
        );
        assert!(
            rows.iter()
                .all(|r| r.group == CheckGroup::Health && r.what == "image")
        );
        // A function that is an image by its definition has no row; in a machine it still has none (no code here).
        assert!(
            image_rows(&plan, None, &applied, &current, true)
                .iter()
                .all(|r| r.subject != "hello")
        );
        // A service in dev mode with no set: a passing row is noise, a failing one is said.
        let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
        api.dev = Some(serde_json::from_value(json!({ "command": "bun --watch src/index.ts", "reload": "watches", "mount": "/app", "keep": [] })).unwrap());
        let stale = |s: &LocalService| {
            Some(BuiltImage {
                image: format!("local/sampleapp-{}@sha256:{}1", s.key, &s.key[..1]),
                current: false,
                dev_current: Some(s.key != "api"),
            })
        };
        let mounted = image_rows(&plan, None, &applied, &stale, false);
        let api_row = mounted.iter().find(|r| r.subject == "api").unwrap();
        assert!(
            !api_row.ok,
            "something that forces a build changed: the dev server does not run the workspace"
        );
        let fine = |s: &LocalService| {
            Some(BuiltImage {
                image: format!("local/sampleapp-{}@sha256:{}1", s.key, &s.key[..1]),
                current: false,
                dev_current: Some(true),
            })
        };
        assert!(
            image_rows(&plan, None, &applied, &fine, false)
                .iter()
                .all(|r| r.subject != "api"),
            "a dev server on its mounted source has no row"
        );
        // With a set: its images, against the records read when it started.
        let set = BesideNow {
            up: BesideUp::default(),
            stores: vec![],
            built: BTreeMap::from([
                (
                    "api".to_string(),
                    Some(BuiltImage {
                        image: "local/sampleapp-api@sha256:p2".into(),
                        current: true,
                        dev_current: None,
                    }),
                ),
                ("web".to_string(), None),
            ]),
            images: BTreeMap::from([
                (
                    "api".to_string(),
                    "local/sampleapp-api@sha256:p2".to_string(),
                ),
                (
                    "web".to_string(),
                    "local/sampleapp-web@sha256:w1".to_string(),
                ),
            ]),
            routes: vec![],
            consumers_ran: None,
        };
        let on_set = image_rows(&plan, Some(&set), &applied, &current, false);
        let by: BTreeMap<String, bool> = on_set.iter().map(|r| (r.subject.clone(), r.ok)).collect();
        assert_eq!(
            (by.get("api"), by.get("web")),
            (Some(&true), Some(&false)),
            "the set's api passes on its record; web has none"
        );
    }

    /// A service's build record: `current` while the fingerprint is the tree's; after a source edit only `devCurrent`
    /// holds; after a manifest edit neither.
    #[test]
    pub(crate) fn the_build_record_is_what_an_image_is_judged_against() {
        use crate::commands::stack_engine::stack::reuse;
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("api");
        std::fs::create_dir_all(&context).unwrap();
        std::fs::write(context.join("package.json"), "{\"name\":\"api\"}\n").unwrap();
        std::fs::write(context.join("index.js"), "console.log(1)\n").unwrap();
        let state = dir.path().join("state");
        let mut plan = demo();
        let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
        api.build.as_mut().unwrap().context = context.to_string_lossy().into_owned();
        let api = api.clone();
        let build = api.build.clone().unwrap();
        assert_eq!(built_image(&state, &api), None, "no record, no word");
        let inputs = reuse::build_inputs(&api, &build);
        reuse::remember_build(
            &state,
            &api,
            &build,
            &inputs,
            "local/sampleapp-api@sha256:a1",
            None,
        );
        assert_eq!(
            built_image(&state, &api),
            Some(BuiltImage {
                image: "local/sampleapp-api@sha256:a1".into(),
                current: true,
                dev_current: Some(true)
            })
        );
        assert_eq!(
            recorded_image(&state, &api).as_deref(),
            Some("local/sampleapp-api@sha256:a1")
        );
        std::fs::write(context.join("index.js"), "console.log(2)\n").unwrap();
        assert_eq!(
            built_image(&state, &api).map(|b| (b.current, b.dev_current)),
            Some((false, Some(true))),
            "a source edit: a dev server's mounted source is still of the tree"
        );
        std::fs::write(context.join("package.json"), "{\"name\":\"api\",\"v\":2}\n").unwrap();
        assert_eq!(
            built_image(&state, &api).map(|b| (b.current, b.dev_current)),
            Some((false, Some(false))),
            "a manifest forces a build"
        );
        // The fault this guards against: after a source edit the stack's reuse in dev mode keeps the old image; the
        // production image is built (and so a promoted set is judged of the tree).
        let mut dev_api = api.clone();
        dev_api.dev = Some(serde_json::from_value(json!({ "command": "node index.js", "reload": "watches", "mount": "/app", "keep": [] })).unwrap());
        std::fs::write(context.join("package.json"), "{\"name\":\"api\"}\n").unwrap();
        let record = reuse::read_record(&state, "api");
        let now = reuse::build_inputs(&dev_api, &build);
        assert!(
            matches!(
                reuse::reuse_verdict(record.as_ref(), Some(&now), &build, dev_api.dev.is_some()),
                reuse::Reuse::Image(_)
            ),
            "dev mode reuses the image after a source edit"
        );
        let production = production_service(&dev_api);
        assert_eq!(
            reuse::reuse_verdict(
                record.as_ref(),
                Some(&now),
                &build,
                production.dev.is_some()
            ),
            reuse::Reuse::Build,
            "the production image is built"
        );
    }
}
