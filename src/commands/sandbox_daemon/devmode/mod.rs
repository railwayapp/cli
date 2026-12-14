//! How an edit goes live without a build: dev command discovery (`launch`, the watch-form fallback, the
//! trial), edit classification, file watching and the generation, restart/install/build decisions.
//!
//! Routes: `/dev`; the `confirm` wait of `/edit` (`live::edit_live`, with files.rs).
//!
//! - `discover`: what `launch` would say, answered in process by magicpack, and the engine's own watch form.
//! - `plan`: the mode per service and `modes` as `/state` says them.
//! - `state`: `S/dev.json`, written atomically.
//! - `trial`: the dev command's trial and falling back.
//! - `classify`: what an edit is.
//! - `sync`: carrying an edit to the running services.
//! - `watch`: the watcher, the generation and the flush barrier.
//! - `live`: what an edit's reply waits for.
//! - `route`: `/dev` over `DevHost`.

pub mod builder;
pub mod classify;
pub mod dev_plan;
pub mod discover;
pub mod docker_sync;
pub mod live;
pub mod plan;
pub mod rebuilds;
pub mod route;
pub mod sync;
pub mod watch;

// The dev record and the trial of a dev command are the bring-up's (stack/);
// the dev loop names them here as before.
pub use crate::commands::sandbox_daemon::stack::{dev_state as state, trial};

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Map, Value};

/// The dev loop's own state, per daemon: the watcher, the dev plan, what the build loop keeps beside the lifecycle,
/// the bring-ups its re-apply goes through, and the generation counters `where` reads; with the paths, the plan in
/// use and Docker it works over, and what it asks of the parts above it ([`builder::DevUp`]).
pub struct DevLoop {
    pub paths: crate::commands::sandbox_daemon::base::paths::Paths,
    /// The plan in use (`stack/applied.rs`).
    pub applied_plan: Arc<crate::commands::sandbox_daemon::stack::applied::AppliedPlan>,
    /// How the engine asks Docker (a test sets its own).
    pub docker: Arc<Mutex<crate::commands::sandbox_daemon::docker::Docker>>,
    up: std::sync::OnceLock<Arc<dyn builder::DevUp>>,
    /// The watcher over the workspace, once started.
    pub workspace: Mutex<Option<Arc<watch::Workspace>>>,
    /// Dev mode, given by the plan-up package ([`provide`]).
    pub dev_plan: Mutex<Option<Arc<dyn DevPlan>>>,
    pub core: live::Core,
    /// The builder's own state.
    pub builder: builder::Builder,
    /// The bring-ups the builder's re-apply goes through; `None`: the installed stack's (`up::bring_ups_for`).
    pub bring_ups: Mutex<Option<Arc<crate::commands::sandbox_daemon::up::BringUps>>>,
    /// The workspace's generation now.
    pub generation: AtomicU64,
    /// The newest generation that is live.
    pub applied: AtomicU64,
    /// The newest failed generation, said in `where.failed` while above `applied`.
    pub failure: Mutex<Option<crate::commands::sandbox_daemon::types::WhereFailed>>,
}

impl DevLoop {
    pub fn new(
        paths: crate::commands::sandbox_daemon::base::paths::Paths,
        applied_plan: Arc<crate::commands::sandbox_daemon::stack::applied::AppliedPlan>,
        docker: Arc<Mutex<crate::commands::sandbox_daemon::docker::Docker>>,
    ) -> Self {
        Self {
            paths,
            applied_plan,
            docker,
            up: std::sync::OnceLock::new(),
            workspace: Mutex::default(),
            dev_plan: Mutex::default(),
            core: live::Core::default(),
            builder: builder::Builder::default(),
            bring_ups: Mutex::default(),
            generation: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            failure: Mutex::default(),
        }
    }

    /// Gives the dev loop what it asks of the parts above it (once, at the daemon's making).
    pub fn give_up(&self, up: Arc<dyn builder::DevUp>) {
        // Given once: a second giving is the same daemon's, and the first stands.
        let _ = self.up.set(up);
    }

    pub fn up(&self) -> Option<Arc<dyn builder::DevUp>> {
        self.up.get().cloned()
    }

    /// This engine's Docker, as set now.
    pub fn docker(&self) -> crate::commands::sandbox_daemon::docker::Docker {
        self.docker.lock_anyway().clone()
    }
}

/// What the plan-up package gives dev mode: the slice's services, its modes, and the apply that starts them
/// the way `S/dev.json` now says. A daemon given none has no dev mode (`/dev` answers 404).
#[async_trait]
pub trait DevPlan: Send + Sync {
    /// A service of the applied slice by name or key: (name, key, built from this workspace).
    fn service(&self, asked: &str) -> Option<(String, String, bool)>;
    /// `/state`'s `plan?, modes?, lastLive?, production...` (`route::modes_state_fields`).
    fn modes_state(&self) -> Map<String, Value>;
    /// The apply that starts the services as the record now says: whether it went well, its lines when not.
    async fn apply_dev(&self) -> (bool, Vec<String>);
    /// The modes as the plan says them now.
    fn modes_now(&self) -> plan::Modes;
    /// An `up` handed this daemon another plan (`/plan`): what was read of the applied Compose file and learned
    /// of the dev containers is of the plan before.
    fn plan_changed(&self) {}
    /// The plan as last applied with its dev annotations, which the builder classifies
    /// an edit against (`classify::classify_edit`) to make it live by a sync instead of a build. `None`: every
    /// generation is built.
    fn plan_view(&self) -> Option<plan::PlanView> {
        None
    }
}

/// Gives this daemon dev mode (kept in `dev_plan`).
pub fn provide(dev: &DevLoop, plan: Arc<dyn DevPlan>) {
    *dev.dev_plan.lock_anyway() = Some(plan);
}

pub fn plan_of(dev: &DevLoop) -> Option<Arc<dyn DevPlan>> {
    dev.dev_plan.lock_anyway().clone()
}

/// Starts the watcher over the workspace (`W/workspace.json`, `W/flush/`, or `flush_dir` under a seal) and
/// keeps the generation as it counts. `make_ignored` is the files package's ignore rules.
pub fn start_workspace(
    dev: &Arc<DevLoop>,
    make_ignored: watch::MakeIgnored,
    flush_dir: Option<PathBuf>,
    on_generation: Option<watch::OnGeneration>,
) -> Result<Arc<watch::Workspace>> {
    let mut options =
        watch::WorkspaceOptions::new(&dev.paths.project, &dev.paths.work, make_ignored);
    options.flush_dir = flush_dir;
    let weak = Arc::downgrade(dev);
    options.on_generation = Some(Arc::new(move |generation, changed: &[String]| {
        if let Some(dev) = weak.upgrade() {
            dev.generation.fetch_max(generation, Ordering::SeqCst);
        }
        if let Some(on) = &on_generation {
            on(generation, changed);
        }
    }));
    let workspace = watch::Workspace::start(options)?;
    dev.generation
        .fetch_max(workspace.generation(), Ordering::SeqCst);
    *dev.workspace.lock_anyway() = Some(workspace.clone());
    Ok(workspace)
}

/// This daemon's watcher, once started.
pub fn workspace(dev: &DevLoop) -> Option<Arc<watch::Workspace>> {
    dev.workspace.lock_anyway().clone()
}

/// Stops this daemon's watcher.
pub fn stop_workspace(dev: &DevLoop) {
    let taken = dev.workspace.lock_anyway().take();
    if let Some(workspace) = taken {
        workspace.close();
    }
}

/// `Workspace.flush` for the read routes: the generation once every change written before the call is
/// counted. Without a watcher, the generation as it stands.
pub async fn flush(dev: &DevLoop) -> u64 {
    match workspace(dev) {
        Some(workspace) => workspace.flush().await,
        None => dev.generation.load(Ordering::SeqCst),
    }
}

/// `Workspace.count`: for a caller that wrote the change itself (an `/edit`).
pub async fn count(dev: &DevLoop) -> u64 {
    match workspace(dev) {
        Some(workspace) => workspace.count().await,
        None => dev.generation.load(Ordering::SeqCst),
    }
}

/// The watcher's ignore rules for `root`, made again when a `.gitignore` changes.
pub fn make_ignored(root: PathBuf) -> watch::MakeIgnored {
    Arc::new(move || {
        let ignore = Arc::new(crate::commands::sandbox_daemon::base::ignore::Ignore::new(
            &root,
        ));
        Arc::new(move |path: &str, is_directory: bool| ignore.ignored(path, is_directory))
            as watch::Ignored
    })
}
