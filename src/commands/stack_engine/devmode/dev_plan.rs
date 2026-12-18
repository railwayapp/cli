//! The daemon's dev plan: the plan last
//! applied (`S/applied-plan.json`) with how an edit reaches each service decided on it (`devmode::plan::plan_dev`),
//! then narrowed to what was applied: a service whose containers run the image as built (the applied Compose file's
//! mode label, `S/compose.json`) is that, whatever it could have been.
//!
//! [`provide`] gives it to the daemon at startup; `/plan` calls `plan_changed`, which drops what was read. The view is
//! made again when the applied plan or the Compose file changes on disk.
//!
//! [`annotate_plan`] is the same decision written onto a plan before it is rendered to Compose: without it, the
//! bring-up starts every service from its image.

use crate::commands::stack_engine::base::lock::LockAnyway;
use std::{collections::HashSet, time::SystemTime};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, Value};

use super::{DevLoop, DevPlan, builder};
use crate::commands::stack_engine::{
    compose,
    devmode::{
        self,
        discover::{DevFiles, SourceFiles, detect_dev, install_in_place, launch_at},
        plan::{
            BuildView, DevInputs, ImageFacts, Modes, PlanMode, PlanView, ServiceKind, ServiceView,
            modes_of, plan_dev,
        },
        route::{decorate_modes, modes_state_fields},
        state::read_dev_state,
    },
    types::{self, ServiceMode},
};

/// A plan's services as dev mode sees them.
pub fn view_of(plan: &types::LocalPlan) -> PlanView {
    let services = plan
        .services
        .iter()
        .map(|service| {
            let kind = match service.kind {
                types::ServiceKind::Database => ServiceKind::Database,
                types::ServiceKind::Code => ServiceKind::Code,
                types::ServiceKind::Image => ServiceKind::Image,
                types::ServiceKind::Function => ServiceKind::Function,
            };
            let mut view = ServiceView::new(&service.key, &service.name, kind);
            view.image = service.image.clone();
            view.build = service.build.as_ref().map(|build| BuildView {
                context: build.context.clone(),
                builder: serde_json::to_value(build.builder)
                    // A unit variant always serializes to its word.
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                start_command: build.start_command.clone(),
                build_command: build.build_command.clone(),
                clone: build.clone.is_some(),
            });
            view.fallback_context = service.fallback.as_ref().map(|f| f.build.context.clone());
            view.start = service.start.clone();
            view.pre_deploy = service.pre_deploy.clone();
            view.cron = service.cron.clone();
            view.runs_once = service.restart == "no";
            view.has_healthcheck = service.healthcheck.is_some();
            view.checkout_code = service.kind == types::ServiceKind::Function
                && service.deployed.is_none()
                && service
                    .start
                    .as_deref()
                    .is_some_and(|s| crate::iac::functions::decode_function_code(s).is_some());
            view
        })
        .collect();
    PlanView {
        root: plan.root.clone(),
        services,
    }
}

/// The image the service's last build made, as its record pinned it.
pub fn recorded_image(state_dir: &Path, key: &str) -> Option<String> {
    crate::commands::stack_engine::stack::reuse::read_record(state_dir, key)
        .map(|record| record.image)
        .filter(|image| !image.is_empty())
}

/// An image's working directory and its entries, as the service's build record
/// (`S/build/<key>.inputs.json`, stack/reuse.rs) keeps them from when the image was built; `None` before a build.
pub fn image_facts(state_dir: &Path, key: &str) -> Option<ImageFacts> {
    crate::commands::stack_engine::stack::reuse::read_record(state_dir, key)
        .and_then(|record| record.app)
        .map(|app| ImageFacts {
            dir: app.dir,
            entries: app.entries,
        })
}

/// `plan::plan_dev` with this machine's inputs: the source files, the detection,
/// the install rule, and each image's facts from its build record (what is kept from the image over the read-only
/// source mount: its dependencies, and what the image has that the source does not, such as build output).
pub fn annotate(state_dir: &Path, view: &mut PlanView, mode: PlanMode) {
    let state = read_dev_state(state_dir);
    let files =
        |context: &str| -> Box<dyn DevFiles> { Box::new(SourceFiles(PathBuf::from(context))) };
    let detect = |context: &str, files: &dyn DevFiles, start: Option<&str>| {
        detect_dev(&launch_at(Path::new(context)), files, start)
    };
    let install = |a: Option<&str>, b: Option<&str>| install_in_place(a, b);
    let image = |service: &ServiceView| image_facts(state_dir, &service.key);
    let root = view.root.clone();
    let inputs = DevInputs {
        mode,
        state: &state,
        files: &files,
        detect: &detect,
        install_in_place: Some(&install),
        image: &image,
        root: &root,
    };
    plan_dev(view, &inputs);
}

/// The dev decision written onto a plan before the bring-up renders it: each service's `dev`,
/// `mode`, `modeChosen` and `devFound`.
pub fn annotate_plan(state_dir: &Path, plan: &mut types::LocalPlan, mode: PlanMode) {
    let mut view = view_of(plan);
    annotate(state_dir, &mut view, mode);
    for service in &mut plan.services {
        let Some(decided) = view.services.iter().find(|s| s.key == service.key) else {
            continue;
        };
        service.dev = decided.dev.clone();
        service.mode = decided.mode;
        service.mode_chosen = decided.mode_chosen.clone();
        service.dev_found = decided
            .dev_found
            .as_ref()
            // Detection's record always serializes (plain fields).
            .and_then(|found| serde_json::to_value(found).ok());
    }
}

/// The plan in force with its modes as they were applied (the dev plan's `made`, on a `LocalPlan`): dev mode when any
/// applied Compose service is dev, and a service whose containers run the image as built said so. For a document said
/// of what runs (the feed after a check), where the plan in force is the Railway file's, which carries no modes.
pub fn annotate_as_applied(state_dir: &Path, plan: &mut types::LocalPlan) {
    let modes = applied_modes(state_dir);
    let dev = modes
        .as_ref()
        .is_none_or(|m| m.is_empty() || m.values().any(|mode| mode == "dev"));
    annotate_plan(
        state_dir,
        plan,
        if dev {
            PlanMode::Dev
        } else {
            PlanMode::Production
        },
    );
    let Some(modes) = modes else {
        return;
    };
    for service in &mut plan.services {
        if service.dev.is_none() || modes.get(&service.key).map(String::as_str) == Some("dev") {
            continue;
        }
        service.dev = None;
        service.mode = Some(ServiceMode::ProductionImage);
        service.mode_chosen = Some("its containers run the image as built".into());
    }
}

/// The applied Compose file's modes by service key (compose.rs).
fn applied_modes(state_dir: &Path) -> Option<indexmap::IndexMap<String, String>> {
    // No Compose record, or one that does not parse: nothing is known of it.
    let value: Value =
        crate::commands::stack_engine::base::file::read_json(&state_dir.join("compose.json"))?;
    Some(compose::applied_modes(
        value.get("services").and_then(Value::as_object),
    ))
}

fn stamp(path: &Path) -> Option<SystemTime> {
    // A file that is not there, or has no time, has none.
    std::fs::metadata(path).ok()?.modified().ok()
}

/// The files a dev plan is made of: applied-plan.json, compose.json, dev.json, applied-up.json, the Railway file, the
/// build records' directory (an image's facts decide what a dev container keeps from it), and whether an up has begun
/// (`S/feed.json`).
type Stamps = (
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    bool,
);

/// The dev plan made, and of which files.
struct Made {
    stamps: Stamps,
    view: Arc<PlanView>,
    applied: Option<HashSet<String>>,
}

/// The daemon's [`DevPlan`], over its dev loop.
pub struct LoopDevPlan {
    dev: Weak<DevLoop>,
    made: Mutex<Option<Made>>,
}

/// Gives the daemon its dev plan (serve, at startup).
pub fn provide(dev: &Arc<DevLoop>) {
    devmode::provide(
        dev,
        Arc::new(LoopDevPlan {
            dev: Arc::downgrade(dev),
            made: Mutex::new(None),
        }),
    );
}

impl LoopDevPlan {
    /// The dev plan, made again when the applied plan or the applied Compose file changed.
    fn made(&self) -> Option<(Arc<PlanView>, Option<HashSet<String>>)> {
        let dev = self.dev.upgrade()?;
        let state = &dev.paths.state;
        // The dev record too (`devStamp = -1` when it is written): a command given up, a reload seen.
        // The plan in force may be the workspace's Railway file's (an own start keeps no applied-plan.json): its file
        // and applied-up.json are watched too.
        let railway_file = crate::commands::stack_engine::planlocal::CONFIG_FILES
            .iter()
            .map(|name| dev.paths.project.join(".railway").join(name))
            .find(|file| file.is_file());
        let stamps = (
            stamp(&state.join("applied-plan.json")),
            stamp(&state.join("compose.json")),
            stamp(&state.join("dev.json")),
            stamp(&state.join("applied-up.json")),
            railway_file.as_deref().and_then(stamp),
            stamp(&state.join("build")),
            state
                .join(crate::commands::stack_engine::names::PRIVATE_FILE)
                .exists(),
        );
        if let Some(made) = self
            .made
            .lock_anyway()
            .as_ref()
            .filter(|made| made.stamps == stamps)
        {
            return Some((made.view.clone(), made.applied.clone()));
        }
        // The plan in force (wire::plan_document: the Railway file's when it is the truth, else the plan applied), not
        // only a plan handed in: found live, /state.modes was empty on a machine planned from its file.
        // Only once an up has begun: the feed's own record of it (`S/feed.json`, written by every up's `begin`), or an up
        // on record (`applied-up.json`, `applied-plan.json`). Before any, there is no dev plan and /state says no
        // modes. From the start of an up there is: while the first up builds,
        // the plan is the one that up runs, and with no Compose file applied yet each service is a production image.
        let began = stamps.6;
        if !began
            && !state.join("applied-up.json").exists()
            && !state.join("applied-plan.json").exists()
        {
            return None;
        }
        let in_flight = || {
            dev.bring_ups
                .lock_anyway()
                .clone()
                .and_then(|ups| ups.in_flight_plan())
                .or_else(|| crate::commands::stack_engine::up::in_flight_plan(state))
        };
        // A plan that cannot be read is no plan on record: the up in hand's is used.
        let (plan, cached) = match dev.applied_plan.plan_document().ok().flatten() {
            Some(plan) => (plan, true),
            // The plan of the up in hand is not kept on disk until it ends: not cached, so the plan on record replaces
            // it as soon as it is written.
            None => (in_flight()?, false),
        };
        let modes = applied_modes(state);
        // A dev command given up runs its production image, but the apply was in dev mode: said as given up, not as a
        // production image asked for.
        let dev = modes
            .as_ref()
            .is_some_and(|m| m.values().any(|mode| mode == "dev"))
            || crate::commands::stack_engine::stack::dev_plan::gave_up_a_dev_command(state);
        let mut view = view_of(&plan);
        annotate(
            state,
            &mut view,
            if dev {
                PlanMode::Dev
            } else {
                PlanMode::Production
            },
        );
        // What runs is what was applied.
        if let Some(modes) = &modes {
            for service in &mut view.services {
                if service.dev.is_none()
                    || modes.get(&service.key).map(String::as_str) == Some("dev")
                {
                    continue;
                }
                service.dev = None;
                service.mode = Some(ServiceMode::ProductionImage);
                service.mode_chosen = Some("its containers run the image as built".into());
            }
        }
        let applied = modes.map(|m| m.keys().cloned().collect::<HashSet<String>>());
        let view = Arc::new(view);
        if cached {
            *self.made.lock_anyway() = Some(Made {
                stamps,
                view: view.clone(),
                applied: applied.clone(),
            });
        }
        Some((view, applied))
    }
}

#[async_trait]
impl DevPlan for LoopDevPlan {
    fn service(&self, asked: &str) -> Option<(String, String, bool)> {
        let (view, _) = self.made()?;
        let service = view
            .services
            .iter()
            .find(|s| s.name == asked || s.key == asked)?;
        Some((
            service.name.clone(),
            service.key.clone(),
            service.build.is_some(),
        ))
    }

    /// `plan?, modes?`: `lastLive` and `production` are the daemon's (wire.rs `modes_state`).
    fn modes_state(&self) -> Map<String, Value> {
        modes_state_fields(None, &self.modes_now(), None, Map::new())
    }

    /// The apply a `/dev` request makes: the generation as it stands, the plan as last
    /// applied applied again in dev mode with the record as it now is, and that generation settled by it. An apply
    /// that went well takes back every dev server's failure; it may start the dev containers anew.
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        let Some(dev) = self.dev.upgrade() else {
            return (false, vec!["the daemon is going".into()]);
        };
        let generation = devmode::flush(&dev).await;
        dev.core.reloads.lock_anyway().clear();
        let outcome = builder::reapply(&dev, &CancellationToken::new()).await;
        if outcome.ok {
            super::docker_sync::clear_dev_failed(&dev);
        }
        if generation > 0
            && let Some(up) = dev.up()
        {
            up.settle(generation, &outcome);
        }
        self.plan_changed();
        (outcome.ok, outcome.lines.unwrap_or_default())
    }

    /// The modes of the applied slice: only services the applied Compose file runs;
    /// a built service's image as its build record pinned it, not the moving tag the plan names.
    fn modes_now(&self) -> Modes {
        let Some(dev) = self.dev.upgrade() else {
            return Modes(Vec::new());
        };
        let Some((view, applied)) = self.made() else {
            return Modes(Vec::new());
        };
        let modes = modes_of(&view, &read_dev_state(&dev.paths.state));
        let applied =
            applied.unwrap_or_else(|| modes.0.iter().map(|(_, said)| said.key.clone()).collect());
        // A dev server that failed after an edit, and what a sync in flight is doing.
        let failed = dev.core.dev_failed.lock_anyway().clone();
        let doing = dev.core.doing.lock_anyway().clone();
        decorate_modes(
            modes,
            &applied,
            |key| recorded_image(&dev.paths.state, key),
            &failed,
            &doing,
        )
    }

    fn plan_view(&self) -> Option<PlanView> {
        self.made().map(|(view, _)| (*view).clone())
    }

    /// `/plan`: what was read is of the plan before.
    fn plan_changed(&self) {
        *self.made.lock_anyway() = None;
    }
}
