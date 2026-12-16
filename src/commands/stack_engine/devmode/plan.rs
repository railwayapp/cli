//! Dev mode on the plan: the mode of each service and how it was chosen, and what `/state` says of it.
//!
//! The plan's own types belong to the plan package. Here a service is seen through `ServiceView`: the
//! fields dev mode reads, and the four it writes (`dev`, `mode`, `mode_chosen`, `dev_found`). The plan
//! package converts its service to and from it, or embeds it.

use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};

use super::discover::{DevBy, DevDetection, DevFiles, LaunchService, reload_class};
use super::state::{DevRejected, DevState, RejectedWhy};

/// The plan's dev types are the frozen shared ones (types.rs): `ServiceMode` (with a fourth mode for a cron
/// service), `Reload` (here `DevReload`) and `DevSpec`.
pub use crate::commands::stack_engine::types::{
    DevSpec, PlanMode, Reload as DevReload, ServiceMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    Database,
    Code,
    Image,
    Function,
}

/// The part of a service's build dev mode reads.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BuildView {
    pub context: String,
    /// "railpack" or "dockerfile".
    pub builder: String,
    pub start_command: Option<String>,
    pub build_command: Option<String>,
    /// Built from a clone of another repository.
    pub clone: bool,
}

/// A service as dev mode sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceView {
    pub key: String,
    pub name: String,
    pub kind: ServiceKind,
    pub image: String,
    pub build: Option<BuildView>,
    /// The fallback build's context, when the deployed image cannot be pulled.
    pub fallback_context: Option<String>,
    pub start: Option<String>,
    pub pre_deploy: Vec<String>,
    pub cron: Option<String>,
    /// Its restart policy is "no": a service that runs once.
    pub runs_once: bool,
    pub has_healthcheck: bool,
    /// A function that runs the code file of this workspace's Railway file (not the environment's deployed copy).
    pub checkout_code: bool,
    // Written by `plan_dev`.
    pub dev: Option<DevSpec>,
    pub mode: Option<ServiceMode>,
    pub mode_chosen: Option<String>,
    pub dev_found: Option<DevFound>,
}

impl ServiceView {
    pub fn new(key: &str, name: &str, kind: ServiceKind) -> Self {
        ServiceView {
            key: key.into(),
            name: name.into(),
            kind,
            image: String::new(),
            build: None,
            fallback_context: None,
            start: None,
            pre_deploy: Vec::new(),
            cron: None,
            runs_once: false,
            has_healthcheck: false,
            checkout_code: false,
            dev: None,
            mode: None,
            mode_chosen: None,
            dev_found: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanView {
    pub root: String,
    pub services: Vec<ServiceView>,
}

impl PlanView {
    #[cfg(test)]
    pub fn service(&self, name: &str) -> Option<&ServiceView> {
        self.services.iter().find(|s| s.name == name)
    }
}

/// One command a rule gives, or one set by a request, as /state says it.
///
/// Its JSON key order follows where it came from: a request's (or one
/// "tried before") is `command, rule, by, reload`; a rule's is `command, reload, rule, by`; then
/// `rejected`, then `chosen`.
#[derive(Debug, Clone, PartialEq)]
pub struct DevCandidate {
    pub command: String,
    pub rule: String,
    /// `launch`, `ours` or `request`.
    pub by: String,
    pub reload: DevReload,
    pub chosen: bool,
    pub rejected: Option<RejectedWhy>,
}

impl Serialize for DevCandidate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("command", &self.command)?;
        if self.by == "request" {
            map.serialize_entry("rule", &self.rule)?;
            map.serialize_entry("by", &self.by)?;
            map.serialize_entry("reload", &self.reload)?;
        } else {
            map.serialize_entry("reload", &self.reload)?;
            map.serialize_entry("rule", &self.rule)?;
            map.serialize_entry("by", &self.by)?;
        }
        if let Some(rejected) = &self.rejected {
            map.serialize_entry("rejected", rejected)?;
        }
        if self.chosen {
            map.serialize_entry("chosen", &true)?;
        }
        map.end()
    }
}

/// The detection's output.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevFound {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<LaunchService>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_said: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    pub candidates: Vec<DevCandidate>,
}

/// What is known of a built image's working directory: where it is and its entries (directories end `/`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImageFacts {
    pub dir: String,
    pub entries: Vec<String>,
}

const DEPENDENCY_DIRS: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "vendor",
    ".bundle",
    "__pypackages__",
    "deps",
    "_build",
    "target",
];

/// The directories of the image's working directory that stay the image's own under the mounted source:
/// every dependency directory the image has, and every directory it has that the source does not. Pure.
pub fn kept_directories(facts: Option<&ImageFacts>, source: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = facts
        .map(|f| f.entries.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e.strip_suffix('/'))
        .filter(|name| DEPENDENCY_DIRS.contains(name) || !source.iter().any(|s| s == name))
        .map(str::to_string)
        .collect();
    kept.sort();
    kept
}

/// The source files of a service's root, by its directory.
pub type FilesAt<'a> = dyn Fn(&str) -> Box<dyn DevFiles> + 'a;
/// Detection at a service's root over its files, given its start command.
pub type DetectAt<'a> = dyn Fn(&str, &dyn DevFiles, Option<&str>) -> DevDetection + 'a;

/// The install a service's dev containers run in place, from detection's install and the command that runs.
pub type InstallInPlace<'a> = dyn Fn(Option<&str>, Option<&str>) -> Option<String> + 'a;

pub struct DevInputs<'a> {
    pub mode: PlanMode,
    pub state: &'a DevState,
    pub files: &'a FilesAt<'a>,
    pub detect: &'a DetectAt<'a>,
    pub install_in_place: Option<&'a InstallInPlace<'a>>,
    pub image: &'a dyn Fn(&ServiceView) -> Option<ImageFacts>,
    pub root: &'a str,
}

pub const NOT_BUILT_HERE: &str = "it runs an image that is not built from this workspace";
/// a function that runs its code file from this workspace's Railway file.
pub const FUNCTION_FROM_CHECKOUT: &str = "it runs its code file from this workspace's Railway file: an edit to the code file is in force at its next run";
pub const DEV_HINT: &str =
    "a dev command can be given for it (the daemon's /dev request; the railway tools offer it)";

/// Decides, for every service of a plan, how an edit reaches it, and writes `dev`, `mode`, `mode_chosen`
/// and `dev_found` on it. Pure but for `inputs`.
pub fn plan_dev(plan: &mut PlanView, inputs: &DevInputs) {
    for service in &mut plan.services {
        decide(service, inputs);
    }
}

/// Why an edit cannot reach the service in dev mode (its `mode_chosen`); None when it can.
fn not_in_dev_mode(service: &ServiceView, inputs: &DevInputs) -> Option<String> {
    let Some(build) = service.build.as_ref() else {
        return Some(
            if service.kind == ServiceKind::Function && service.checkout_code {
                FUNCTION_FROM_CHECKOUT
            } else if matches!(service.kind, ServiceKind::Code | ServiceKind::Function) {
                NOT_BUILT_HERE
            } else {
                "it is not built from source"
            }
            .into(),
        );
    };
    if inputs.mode == PlanMode::Production {
        return Some(
            "the production image of this generation was asked for (a check, a clone or a save runs on it)".into(),
        );
    }
    let root = inputs.root.trim_end_matches('/');
    let inside = build.context == inputs.root || build.context.starts_with(&format!("{root}/"));
    if !inside || build.clone {
        return Some("its source is not in this workspace".into());
    }
    let set = inputs.state.set.as_ref().and_then(|s| s.get(&service.name));
    if set.is_some_and(|s| s.forbid) {
        return Some("dev mode was forbidden for it by a request".into());
    }
    None
}

/// Every dev command known for the service, in order: the one a request set, detection's, and those tried before;
/// each one tried before says why it was given up.
fn candidates_of(
    set_command: Option<&String>,
    detection: &DevDetection,
    rejected: &[DevRejected],
) -> Vec<DevCandidate> {
    let mut given: Vec<DevCandidate> = Vec::new();
    if let Some(c) = set_command {
        given.push(DevCandidate {
            command: c.clone(),
            rule: "set by a request".into(),
            by: "request".into(),
            reload: DevReload::Watches,
            chosen: false,
            rejected: None,
        });
    }
    for each in detection
        .candidates
        .iter()
        .filter(|e| Some(&e.command) != set_command)
    {
        given.push(DevCandidate {
            command: each.command.clone(),
            rule: each.rule.clone(),
            by: each.by.as_str().into(),
            reload: each.reload,
            chosen: false,
            rejected: None,
        });
    }
    for each in rejected {
        if !given.iter().any(|known| known.command == each.command) {
            given.push(DevCandidate {
                command: each.command.clone(),
                rule: "tried before".into(),
                by: "request".into(),
                reload: DevReload::Watches,
                chosen: false,
                rejected: None,
            });
        }
    }
    for candidate in &mut given {
        if let Some(row) = rejected.iter().find(|row| row.command == candidate.command)
            && !row.why.is_empty()
        {
            candidate.rejected = Some(row.why_part());
        }
    }
    given
}

/// What makes the service's image, when it is more than its source: a Dockerfile, a build command or package.json's
/// build script.
fn build_step_of(build: &BuildView, files: &dyn DevFiles) -> Option<String> {
    let has_build_script = files
        .read("package.json")
        // A package.json that does not parse has no build script.
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|pkg| {
            pkg.get("scripts")
                .and_then(|s| s.get("build"))
                .map(|b| b.is_string())
        })
        .unwrap_or(false);
    if build.builder == "dockerfile" {
        Some("a Dockerfile".to_string())
    } else if let Some(cmd) = build.build_command.as_ref().filter(|c| !c.is_empty()) {
        Some(format!("the build command {cmd}"))
    } else if has_build_script {
        Some("package.json's build script".to_string())
    } else {
        None
    }
}

fn decide(service: &mut ServiceView, inputs: &DevInputs) {
    service.dev = None;
    service.dev_found = None;
    service.mode = Some(ServiceMode::ProductionImage);
    if let Some(why) = not_in_dev_mode(service, inputs) {
        service.mode_chosen = Some(why);
        return;
    }
    let Some(build) = service.build.clone() else {
        return;
    };
    let set = inputs.state.set.as_ref().and_then(|s| s.get(&service.name));
    let set_command = set.and_then(|s| s.command.clone());
    let files = (inputs.files)(&build.context);
    let start = build
        .start_command
        .clone()
        .or_else(|| service.start.clone());
    let detection = (inputs.detect)(&build.context, files.as_ref(), start.as_deref());
    let found = if set_command.is_some() {
        None
    } else {
        detection.candidates.first().cloned()
    };
    let fell = inputs
        .state
        .fell_back
        .as_ref()
        .and_then(|f| f.get(&service.name));
    let wanted = set_command
        .clone()
        .or_else(|| found.as_ref().map(|f| f.command.clone()));
    let tried = matches!((&wanted, fell), (Some(w), Some(f)) if &f.command == w);
    // A cron service is never put under a dev command (a watcher keeps its container up after the job); a
    // request can still set one.
    let command = if (service.cron.is_some() && set_command.is_none()) || tried {
        None
    } else {
        wanted
    };
    let rejected: &[DevRejected] = inputs
        .state
        .rejected
        .as_ref()
        .and_then(|r| r.get(&service.name))
        .map(Vec::as_slice)
        .unwrap_or_default();
    service.dev_found = Some(DevFound {
        launch: detection.launch.clone(),
        launch_said: detection.launch_said.clone(),
        start: detection.start.clone(),
        candidates: candidates_of(set_command.as_ref(), &detection, rejected),
    });
    let facts = (inputs.image)(service);
    // A Dockerfile says where its source goes, and it is not read here: mounted only at the image's own working
    // directory.
    let mount = facts
        .as_ref()
        .map(|f| f.dir.clone())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| {
            if build.builder == "railpack" {
                "/app".into()
            } else {
                String::new()
            }
        });
    let fell_why = || fell.map(|f| f.why.clone()).unwrap_or_default();
    if command.is_none()
        && let Some(step) = build_step_of(&build, files.as_ref())
    {
        let tried_why = if tried {
            format!("{}; ", fell_why())
        } else {
            String::new()
        };
        service.mode_chosen = Some(format!(
            "{tried_why}its image is made by {step} and no dev command is known for it, so an edit is built; {DEV_HINT}"
        ));
        return;
    }
    if mount.is_empty() {
        service.mode_chosen = Some(format!(
            "where its image keeps the source is not known until it is built once; {DEV_HINT}"
        ));
        return;
    }
    let keep = kept_directories(facts.as_ref(), &files.entries());
    if let (Some(cron), None) = (&service.cron, &command) {
        service.dev = Some(DevSpec {
            command: None,
            reload: DevReload::None,
            mount,
            keep,
            install: None,
        });
        service.mode = Some(ServiceMode::RunsOnSchedule);
        service.mode_chosen = Some(format!(
            "a cron service: its start command runs to its end at each run ({cron}, or a run of {} asked of the engine), on the mounted tree; no dev command is put over it and an edit restarts nothing: its next run starts from the files as they are",
            service.name
        ));
        return;
    }
    let reload = match (&command, &set_command, &found) {
        (None, _, _) => DevReload::None,
        // A set command reloads as the same rule says of a found one.
        (Some(c), Some(_), _) => reload_class(
            c,
            detection
                .launch
                .as_ref()
                .and_then(|l| l.framework.as_deref()),
            Some(files.as_ref()),
        ),
        (Some(_), None, Some(found)) => found.reload,
        (Some(_), None, None) => DevReload::None,
    };
    // A Dockerfile says how its dependencies are installed: there a manifest change is a build.
    let install = if build.builder == "dockerfile" {
        None
    } else {
        let runs = command
            .clone()
            .or_else(|| build.start_command.clone())
            .or_else(|| service.start.clone());
        inputs
            .install_in_place
            .and_then(|f| f(detection.install.as_deref(), runs.as_deref()))
    };
    service.dev = Some(DevSpec {
        command: command.clone(),
        reload,
        mount,
        keep,
        install,
    });
    if let Some(found) = service.dev_found.as_mut() {
        for each in &mut found.candidates {
            if Some(&each.command) == command.as_ref() {
                each.chosen = true;
                each.reload = reload;
            }
        }
    }
    service.mode = Some(if command.is_some() && reload != DevReload::None {
        ServiceMode::DevServer
    } else {
        ServiceMode::RestartsOnEdit
    });
    let mut chosen = match (&set_command, &command, &found) {
        (Some(_), Some(c), _) => format!("set by a request: {c}"),
        (_, Some(c), Some(found)) => format!(
            "found: {} ({}): {c}{}",
            found.rule,
            if found.by == DevBy::Ours {
                "the engine's rule"
            } else {
                "launch"
            },
            if reload == DevReload::None {
                "; it does not reload by itself, so it is restarted on an edit"
            } else {
                ""
            }
        ),
        _ => format!(
            "{}its start command runs on the mounted tree and it is restarted on an edit; {DEV_HINT}",
            if tried {
                format!("{}; ", fell_why())
            } else {
                "no dev command was found for it: ".into()
            }
        ),
    };
    if let (Some(said), None) = (&detection.launch_said, &set_command) {
        chosen.push_str(&format!("; {said}"));
    }
    service.mode_chosen = Some(chosen);
}

/// What /state and the feed say of a service's mode.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeSaid {
    pub key: String,
    pub mode: ServiceMode,
    pub chosen: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub found: Option<DevFound>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reload_seen_at: Option<String>,
    /// A cron service: its schedule. A server reads it to say the
    /// service's row as scheduled rather than exited between runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// A service that runs once (restart "no", not a cron service): `runsOnce: true`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub runs_once: bool,
    /// Its dev server failed after an edit: when, and its last lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<FailedSaid>,
    /// While an edit is being made live in it with no build: what is being done now, and since when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doing: Option<Doing>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailedSaid {
    pub at: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Doing {
    pub what: String,
    pub since: String,
}

/// The modes by service name, in the plan's order (a JSON object whose keys keep that order).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Modes(pub Vec<(String, ModeSaid)>);

impl Modes {
    pub fn get(&self, name: &str) -> Option<&ModeSaid> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, m)| m)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[cfg(test)]
    pub fn names(&self) -> Vec<&str> {
        self.0.iter().map(|(n, _)| n.as_str()).collect()
    }
}

impl Serialize for Modes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, said) in &self.0 {
            map.serialize_entry(name, said)?;
        }
        map.end()
    }
}

/// Every service with a mode, databases aside.
pub fn modes_of(plan: &PlanView, state: &DevState) -> Modes {
    let mut said = Vec::new();
    for service in &plan.services {
        let Some(mode) = service.mode else { continue };
        if service.kind == ServiceKind::Database {
            continue;
        }
        let command = service.dev.as_ref().and_then(|d| d.command.clone());
        let seen = state.seen.as_ref().and_then(|s| s.get(&service.name));
        said.push((
            service.name.clone(),
            ModeSaid {
                key: service.key.clone(),
                mode,
                chosen: service.mode_chosen.clone().unwrap_or_default(),
                command: command.clone(),
                image: (service.build.is_some() && !service.image.is_empty())
                    .then(|| service.image.clone()),
                found: service.dev_found.clone(),
                reload_seen_at: seen
                    .filter(|s| Some(&s.command) == command.as_ref())
                    .map(|s| s.at.clone()),
                cron: service.cron.clone().filter(|c| !c.is_empty()),
                runs_once: service.runs_once && service.cron.as_deref().is_none_or(str::is_empty),
                failed: None,
                doing: None,
            },
        ));
    }
    Modes(said)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::DevReload::{OnRequest, Watches};
    use super::ServiceMode::{DevServer, ProductionImage, RestartsOnEdit, RunsOnSchedule};
    use super::*;
    use crate::commands::stack_engine::devmode::discover::{
        LaunchRuntime, LaunchSaid, detect_dev, install_in_place,
    };
    use crate::commands::stack_engine::devmode::state::{DevSet, FellBack, Seen};
    use std::collections::{BTreeMap, HashMap};

    pub struct Tree(pub BTreeMap<String, String>);
    impl DevFiles for Tree {
        fn exists(&self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = self
                .0
                .keys()
                .map(|k| k.split('/').next().unwrap().to_string())
                .collect();
            names.dedup();
            names
        }
    }

    pub fn code(name: &str, start: &str) -> ServiceView {
        let mut s = ServiceView::new(name, name, ServiceKind::Code);
        s.image = format!("local/p-{name}:abc");
        s.build = Some(BuildView {
            context: format!("/project/{name}"),
            builder: "railpack".into(),
            start_command: Some(start.into()),
            ..Default::default()
        });
        s.has_healthcheck = true;
        s
    }

    /// A plan: api and web built from /project/api and /project/web, and a database.
    pub fn plan() -> PlanView {
        let mut db = ServiceView::new("db", "db", ServiceKind::Database);
        db.image = "postgres:17".into();
        PlanView {
            root: "/project".into(),
            services: vec![
                code("api", "bun run src/index.ts"),
                code("web", "node server.js"),
                db,
            ],
        }
    }

    pub fn sources(context: &str) -> Tree {
        let files: &[(&str, &str)] = match context {
            "/project/api" => &[
                (
                    "package.json",
                    r#"{"scripts":{"start":"bun run src/index.ts"}}"#,
                ),
                ("bun.lock", ""),
                ("src/index.ts", ""),
            ],
            "/project/web" => &[
                ("package.json", r#"{"scripts":{"start":"node server.js"}}"#),
                ("package-lock.json", ""),
                ("server.js", ""),
            ],
            _ => &[],
        };
        Tree(
            files
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    /// What launch says of a service with a start command and no dev command.
    pub fn quiet_launch(name: &str) -> LaunchSaid {
        LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                name: name.into(),
                dir: ".".into(),
                runtimes: vec![LaunchRuntime {
                    language: "javascript".into(),
                    name: "node".into(),
                    start: Some("npm run start".into()),
                    ..Default::default()
                }],
                language: Some("javascript".into()),
                package_manager: Some("npm".into()),
                start: Some("npm run start".into()),
                env: vec!["PORT".into()],
                detected_by: vec!["package".into()],
                ..Default::default()
            })),
            ms: Some(3),
        }
    }

    /// Runs plan_dev with the test's inputs; `launches` overrides launch's answer per context.
    pub fn run(
        mut made: PlanView,
        state: &DevState,
        mode: PlanMode,
        launches: &HashMap<String, LaunchSaid>,
        install: bool,
        files: Option<&FilesAt<'_>>,
    ) -> PlanView {
        let default_files = |c: &str| -> Box<dyn DevFiles> { Box::new(sources(c)) };
        let detect = |context: &str, files: &dyn DevFiles, start: Option<&str>| {
            let said = launches
                .get(context)
                .cloned()
                .unwrap_or_else(|| quiet_launch(context.rsplit('/').next().unwrap()));
            detect_dev(&said, files, start)
        };
        let image = |_: &ServiceView| {
            Some(ImageFacts {
                dir: "/app".into(),
                entries: vec![
                    "node_modules/".into(),
                    "src/".into(),
                    "package.json".into(),
                    "dist/".into(),
                ],
            })
        };
        let iip = |a: Option<&str>, b: Option<&str>| install_in_place(a, b);
        let inputs = DevInputs {
            mode,
            state,
            files: files.unwrap_or(&default_files),
            detect: &detect,
            install_in_place: if install { Some(&iip) } else { None },
            image: &image,
            root: "/project",
        };
        plan_dev(&mut made, &inputs);
        made
    }

    pub fn dev(made: PlanView, state: &DevState) -> PlanView {
        run(made, state, PlanMode::Dev, &HashMap::new(), false, None)
    }

    fn of<'a>(made: &'a PlanView, name: &str) -> &'a ServiceView {
        made.service(name).unwrap()
    }
    fn cmd(s: &ServiceView) -> Option<&str> {
        s.dev.as_ref().and_then(|d| d.command.as_deref())
    }
    fn set(name: &str, command: Option<&str>, forbid: bool) -> DevState {
        DevState {
            set: Some(
                [(
                    name.to_string(),
                    DevSet {
                        command: command.map(Into::into),
                        forbid,
                        at: None,
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..DevState::default()
        }
    }
    fn with_build(mut p: PlanView, name: &str, build: BuildView) -> PlanView {
        p.services
            .iter_mut()
            .find(|s| s.name == name)
            .unwrap()
            .build = Some(build);
        p
    }

    /// A service's (mode, dev command, how it reloads); the reload is None when it has no dev spec.
    fn row<'a>(
        made: &'a PlanView,
        name: &str,
    ) -> (Option<ServiceMode>, Option<&'a str>, Option<DevReload>) {
        let s = of(made, name);
        (s.mode, cmd(s), s.dev.as_ref().map(|d| d.reload))
    }

    fn run_sh() -> BuildView {
        BuildView {
            context: "/project/api".into(),
            builder: "railpack".into(),
            start_command: Some("./run.sh".into()),
            ..Default::default()
        }
    }

    // Dev mode: the mode of each service, in order: production asked, forbidden, a set command, a found one, the
    // restart floor, the image.
    #[test]
    fn the_mode_of_each_service_in_order() {
        let found = dev(plan(), &DevState::default());
        assert_eq!(
            row(&found, "api"),
            (
                Some(DevServer),
                Some("bun --watch run src/index.ts"),
                Some(Watches)
            )
        );
        assert_eq!(
            row(&found, "web"),
            (
                Some(DevServer),
                Some("node --watch server.js"),
                Some(Watches)
            )
        );
        assert_eq!(row(&found, "db"), (Some(ProductionImage), None, None));
        let api = of(&found, "api").dev.as_ref().unwrap();
        assert_eq!(api.mount, "/app");
        assert_eq!(api.keep, ["dist", "node_modules"]);

        let production = run(
            plan(),
            &set("api", Some("bun dev"), false),
            PlanMode::Production,
            &HashMap::new(),
            false,
            None,
        );
        assert!(
            production
                .services
                .iter()
                .all(|s| s.mode == Some(ProductionImage) && s.dev.is_none())
        );

        let forbidden = dev(plan(), &set("api", None, true));
        assert_eq!(of(&forbidden, "web").mode, Some(DevServer));

        let cloned = BuildView {
            context: "/clones/x".into(),
            builder: "railpack".into(),
            clone: true,
            ..Default::default()
        };
        let make = BuildView {
            build_command: Some("make".into()),
            ..run_sh()
        };
        let cases = [
            ("forbidden", forbidden, (Some(ProductionImage), None, None)),
            (
                "set",
                dev(plan(), &set("api", Some("bun --hot src/index.ts"), false)),
                (
                    Some(DevServer),
                    Some("bun --hot src/index.ts"),
                    Some(Watches),
                ),
            ),
            (
                "no dev command",
                dev(with_build(plan(), "api", run_sh()), &DevState::default()),
                (Some(RestartsOnEdit), None, Some(DevReload::None)),
            ),
            (
                "a build step",
                dev(with_build(plan(), "api", make), &DevState::default()),
                (Some(ProductionImage), None, None),
            ),
            (
                "cloned",
                dev(with_build(plan(), "api", cloned), &DevState::default()),
                (Some(ProductionImage), None, None),
            ),
        ];
        for (case, made, want) in &cases {
            assert_eq!(row(made, "api"), *want, "{case}");
        }
    }

    // The client tells a service put on its image on purpose from one rebuilt on an edit by these words in
    // `modes.<service>.chosen`.
    #[test]
    fn image_reasons_in_the_words_the_client_matches() {
        let make = BuildView {
            build_command: Some("make".into()),
            ..run_sh()
        };
        let cases = [
            (
                dev(plan(), &set("api", None, true)),
                "dev mode was forbidden for it by a request",
            ),
            (
                dev(with_build(plan(), "api", make), &DevState::default()),
                "so an edit is built",
            ),
            (
                run(
                    plan(),
                    &DevState::default(),
                    PlanMode::Production,
                    &HashMap::new(),
                    false,
                    None,
                ),
                "production image of this generation was asked for",
            ),
        ];
        for (made, words) in &cases {
            let chosen = of(made, "api").mode_chosen.as_deref().unwrap();
            assert!(chosen.contains(*words), "{chosen}");
        }
    }

    fn fell(command: &str, why: &str) -> BTreeMap<String, FellBack> {
        [(
            "api".to_string(),
            FellBack {
                command: command.into(),
                why: why.into(),
                at: "t".into(),
            },
        )]
        .into_iter()
        .collect()
    }

    // Dev mode: a command that was tried and did not answer falls back to restarts on edit, and says why; a newly
    // set command is tried again.
    #[test]
    fn a_command_tried_falls_back() {
        let why = "dev command `bun --watch run src/index.ts` did not answer on port 3000 (healthcheck failed); restarting on edit instead";
        let state = DevState {
            fell_back: Some(fell("bun --watch run src/index.ts", why)),
            ..DevState::default()
        };
        let made = dev(plan(), &state);
        let api = of(&made, "api");
        assert_eq!(
            (
                api.mode,
                cmd(api),
                api.dev.as_ref().map(|d| d.reload),
                api.dev.as_ref().map(|d| d.mount.as_str())
            ),
            (
                Some(ServiceMode::RestartsOnEdit),
                None,
                Some(DevReload::None),
                Some("/app")
            )
        );
        assert!(api.mode_chosen.as_deref().unwrap().starts_with(&format!(
            "{why}; its start command runs on the mounted tree and it is restarted on an edit"
        )));
        assert_eq!(of(&made, "web").mode, Some(ServiceMode::DevServer));
        let mut other = set("api", Some("bun dev"), false);
        other.fell_back = Some(fell("bun --watch run src/index.ts", why));
        let made = dev(plan(), &other);
        assert_eq!(
            (of(&made, "api").mode, cmd(of(&made, "api"))),
            (Some(ServiceMode::DevServer), Some("bun dev"))
        );
        let mut set_fell = set("api", Some("bun dev"), false);
        set_fell.fell_back = Some(fell(
            "bun dev",
            "dev command `bun dev` did not answer on port 3000 (exited 1); restarting on edit instead",
        ));
        let made = dev(plan(), &set_fell);
        assert_eq!(
            (of(&made, "api").mode, cmd(of(&made, "api"))),
            (Some(ServiceMode::RestartsOnEdit), None)
        );
        assert!(
            of(&made, "api")
                .mode_chosen
                .as_deref()
                .unwrap()
                .starts_with("dev command `bun dev` did not answer on port 3000")
        );
    }

    // Dev mode: a reload that was not seen demotes nothing; /state says the mode, how it was chosen, the command and
    // when a reload was last seen.
    #[test]
    fn modes_of_says_mode_command_and_reload_seen() {
        let command = "bun --watch run src/index.ts";
        let state = DevState {
            not_seen: Some(
                [(
                    "api".to_string(),
                    serde_json::json!({ "command": command, "at": "t", "misses": 9 }),
                )]
                .into_iter()
                .collect(),
            ),
            ..DevState::default()
        };
        let often = dev(plan(), &state);
        assert_eq!(
            (
                of(&often, "api").mode,
                of(&often, "api").dev.as_ref().map(|d| d.reload)
            ),
            (Some(ServiceMode::DevServer), Some(DevReload::Watches))
        );
        let seen = DevState {
            seen: Some(
                [(
                    "api".to_string(),
                    Seen {
                        command: command.into(),
                        at: "2026-01-01T00:00:00.000Z".into(),
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ..DevState::default()
        };
        let said = modes_of(&dev(plan(), &DevState::default()), &seen);
        assert_eq!(said.names(), vec!["api", "web"]);
        let api = said.get("api").unwrap();
        assert_eq!(
            (
                api.mode,
                api.command.as_deref(),
                api.reload_seen_at.as_deref(),
                said.get("web").unwrap().reload_seen_at.as_deref()
            ),
            (
                ServiceMode::DevServer,
                Some(command),
                Some("2026-01-01T00:00:00.000Z"),
                None
            )
        );
    }

    // Dev mode: which directories are kept from the image.
    #[test]
    fn kept_from_the_image() {
        let facts = ImageFacts {
            dir: "/app".into(),
            entries: ["node_modules/", "src/", ".next/", "package.json", "vendor/"]
                .map(String::from)
                .to_vec(),
        };
        let source = ["src", "package.json", "node_modules", "vendor"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            kept_directories(Some(&facts), &source),
            vec![".next", "node_modules", "vendor"]
        );
        assert!(kept_directories(None, &["src".to_string()]).is_empty());
    }

    fn with_dev(dev: &str, framework: Option<&str>) -> LaunchSaid {
        LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                name: "api".into(),
                dir: ".".into(),
                language: Some("javascript".into()),
                framework: framework.map(Into::into),
                package_manager: Some("npm".into()),
                start: Some("npm run start".into()),
                dev: Some(dev.into()),
                ..Default::default()
            })),
            ms: None,
        }
    }

    /// Each candidate detection found: (command, who proposed it, how it reloads, chosen).
    fn rows(found: &DevFound) -> Vec<(&str, &str, DevReload, bool)> {
        found
            .candidates
            .iter()
            .map(|c| (c.command.as_str(), c.by.as_str(), c.reload, c.chosen))
            .collect()
    }

    fn found_of<'a>(made: &'a PlanView, name: &str) -> &'a DevFound {
        of(made, name).dev_found.as_ref().unwrap()
    }

    // Dev mode: the order: set by a request, launch's dev command when it reloads by itself, and so on.
    #[test]
    fn the_order_on_the_plan() {
        let on = |made: PlanView, state: &DevState, said: LaunchSaid| {
            let launches = HashMap::from([("/project/api".to_string(), said)]);
            run(made, state, PlanMode::Dev, &launches, false, None)
        };
        let none = DevState::default();
        let next = on(plan(), &none, with_dev("npm run dev", Some("next")));
        assert_eq!(
            row(&next, "api"),
            (Some(DevServer), Some("npm run dev"), Some(OnRequest))
        );
        let ours = ("bun --watch run src/index.ts", "ours", Watches, false);
        assert_eq!(
            rows(found_of(&next, "api")),
            [("npm run dev", "launch", OnRequest, true), ours]
        );
        let set_cmd = on(
            plan(),
            &set("api", Some("bun --hot src/index.ts"), false),
            with_dev("npm run dev", Some("next")),
        );
        assert_eq!(
            rows(found_of(&set_cmd, "api")),
            [
                ("bun --hot src/index.ts", "request", Watches, true),
                ("npm run dev", "launch", OnRequest, false),
                ours
            ]
        );
        // launch's dev command that does not reload comes after ours; with no watch form of ours it is restarted.
        let python = || with_dev("python main.py", None);
        let plain = on(plan(), &none, python());
        assert_eq!(
            rows(found_of(&plain, "api")),
            [
                ("bun --watch run src/index.ts", "ours", Watches, true),
                ("python main.py", "launch", DevReload::None, false)
            ]
        );
        // A start command of the service's own runs instead of launch's dev command, restarted on an edit.
        let script = on(with_build(plan(), "api", run_sh()), &none, python());
        assert_eq!(
            row(&script, "api"),
            (
                Some(RestartsOnEdit),
                Some("./run.sh"),
                Some(DevReload::None)
            )
        );
        // launch absent: ours is used and what launch said is on the plan.
        let reason = "launch v0.3.2 is not installed here, so only the engine's own watch form was looked for";
        let absent = || LaunchSaid::No {
            reason: reason.into(),
        };
        let without = on(plan(), &none, absent());
        assert_eq!(
            row(&without, "api"),
            (
                Some(DevServer),
                Some("bun --watch run src/index.ts"),
                Some(Watches)
            )
        );
        let found = found_of(&without, "api");
        assert_eq!(
            (found.launch.is_none(), found.launch_said.as_deref()),
            (true, Some(reason))
        );
        assert_eq!(found_of(&without, "web").launch_said, None);
        let neither = on(with_build(plan(), "api", run_sh()), &none, absent());
        assert_eq!(
            row(&neither, "api"),
            (Some(RestartsOnEdit), None, Some(DevReload::None))
        );
    }

    /// Three services made from ONE directory, as the fixture: web (a healthcheck), worker (none), sweep (cron).
    pub fn shared_plan() -> PlanView {
        let files = |_: &str| -> Box<dyn DevFiles> {
            Box::new(Tree(
                [
                    "package.json",
                    "package-lock.json",
                    "web.js",
                    "worker.js",
                    "sweep.js",
                ]
                .iter()
                .map(|p| {
                    (
                        p.to_string(),
                        if *p == "package.json" {
                            "{}".to_string()
                        } else {
                            String::new()
                        },
                    )
                })
                .collect(),
            ))
        };
        let shared = |start: &str| BuildView {
            context: "/project".into(),
            builder: "railpack".into(),
            start_command: Some(start.into()),
            ..Default::default()
        };
        let mut worker = code("worker", "node worker.js");
        worker.build = Some(shared("node worker.js"));
        worker.has_healthcheck = false;
        let mut web = code("web", "node web.js");
        web.build = Some(shared("node web.js"));
        let mut sweep = code("sweep", "node sweep.js");
        sweep.build = Some(shared("node sweep.js"));
        sweep.cron = Some("*/5 * * * *".into());
        sweep.has_healthcheck = false;
        run(
            PlanView {
                root: "/project".into(),
                services: vec![worker, web, sweep],
            },
            &DevState::default(),
            PlanMode::Dev,
            &HashMap::new(),
            false,
            Some(&files),
        )
    }

    // Services that are not HTTP: a cron service is never under a dev command.
    #[test]
    fn a_cron_service_is_never_under_a_dev_command() {
        let made = shared_plan();
        let sweep = of(&made, "sweep");
        let d = sweep.dev.as_ref().unwrap();
        assert_eq!(
            (
                sweep.mode,
                d.command.as_deref(),
                d.reload,
                d.mount.as_str(),
                d.install.as_deref()
            ),
            (Some(RunsOnSchedule), None, DevReload::None, "/app", None)
        );
        assert_eq!(
            (cmd(of(&made, "web")), cmd(of(&made, "worker"))),
            (Some("node --watch web.js"), Some("node --watch worker.js"))
        );
        let files = |_: &str| -> Box<dyn DevFiles> {
            Box::new(Tree(
                [
                    ("sweep.js".to_string(), String::new()),
                    ("package.json".to_string(), "{}".to_string()),
                ]
                .into_iter()
                .collect(),
            ))
        };
        let asked = run(
            made.clone(),
            &set("sweep", Some("node --watch sweep.js"), false),
            PlanMode::Dev,
            &HashMap::new(),
            false,
            Some(&files),
        );
        assert_eq!(cmd(of(&asked, "sweep")), Some("node --watch sweep.js"));
    }

    // Two services from one repo with a dev script: the one with no start command of its own runs the dev script;
    // the one whose start command is its own runs that and is restarted on an edit; a command set by a request
    // reloads as the same rule says.
    #[test]
    fn a_services_own_start_command_and_a_set_command_reload_by_the_rule() {
        let worker_start = r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#;
        let files = |_: &str| -> Box<dyn DevFiles> {
            Box::new(Tree(
                [(
                    "package.json".to_string(),
                    r#"{"scripts":{"dev":"node --watch server.js","start":"node server.js"}}"#
                        .to_string(),
                )]
                .into_iter()
                .collect(),
            ))
        };
        let with_dev = LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                dev: Some("npm run dev".into()),
                ..Default::default()
            })),
            ms: None,
        };
        let launches: HashMap<String, LaunchSaid> = ["/project/web", "/project/worker"]
            .into_iter()
            .map(|c| (c.to_string(), with_dev.clone()))
            .collect();
        let two = PlanView {
            root: "/project".into(),
            services: vec![code("web", "npm start"), code("worker", worker_start)],
        };
        let made = run(
            two,
            &DevState::default(),
            PlanMode::Dev,
            &launches,
            false,
            Some(&files),
        );
        assert_eq!(
            row(&made, "web"),
            (Some(DevServer), Some("npm run dev"), Some(Watches))
        );
        assert_eq!(
            row(&made, "worker"),
            (
                Some(RestartsOnEdit),
                Some(worker_start),
                Some(DevReload::None)
            )
        );

        let asked = |command: &str| {
            let made = dev(plan(), &set("api", Some(command), false));
            let api = of(&made, "api");
            let candidate = api.dev_found.as_ref().unwrap().candidates[0].reload;
            let (mode, command, reload) = row(&made, "api");
            ((mode, command.map(str::to_string), reload), candidate)
        };
        assert_eq!(
            asked(worker_start),
            (
                (
                    Some(RestartsOnEdit),
                    Some(worker_start.to_string()),
                    Some(DevReload::None)
                ),
                DevReload::None
            )
        );
        assert_eq!(
            asked("node --watch src/index.ts"),
            (
                (
                    Some(DevServer),
                    Some("node --watch src/index.ts".to_string()),
                    Some(Watches)
                ),
                Watches
            )
        );
    }
}
