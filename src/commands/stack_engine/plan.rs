//! The plan document, its validation, its records on disk, and the diff between an applied plan and a new one.
//!
//! The caller may hand the engine a complete `LocalPlan` (`POST /plan/up`, see `up.rs`), so this module also validates
//! one, with errors that name the field, and keeps it on disk as `S/applied-plan.json` beside `S/applied-up.json`.
//!
//! Plans in tests: the planner's own plans of `plan_fixtures/inputs/*.json` (`planlocal/tests.rs`); each must parse,
//! validate and serialize back to the same JSON.

#[cfg(test)]
pub(crate) mod facts;
pub mod kept;
pub mod local;
pub mod project;
pub mod snapshot;

use crate::commands::stack_engine::base::lock::LockAnyway;
use crate::commands::stack_engine::base::pattern::compile;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;

use super::base::clock::now_iso;
use super::base::file::read_json;
use super::base::hash::{sha256_hex, sha256_hex_n};
use super::base::slug::slugify;

use indexmap::IndexMap;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The repository of an image the engine builds: `railway-dev/<slug>-<service>:<tag>`.
pub const IMAGE_PREFIX: &str = "railway-dev/";
/// The buildx builder the engine creates when the image store is not containerd's.
pub const BUILDER_NAME: &str = "railway-dev";

// ---------------------------------------------------------------------------------------------------------------
// The plan, as the planner makes it. The types are in types.rs; this module adds what the plan does. Optional fields are absent, never `null`.
// ---------------------------------------------------------------------------------------------------------------

pub use super::types::{
    AppliedUp, Attached, BuildClone, BuildSpec, Builder, CanvasSite, DeployedImage, Fallback,
    Healthcheck, LocalBucket, LocalPlan, LocalService, Note, OffReference, Origin, PlanHow,
    PlanInUse, PlanOptions, Route, Router, ServiceKind, ServiceVolume, Slice, Storage, TcpProxy,
    Truth, VarEntry, VarRef,
};

pub const ROUTER_KEY: &str = "railway-router";
pub const STORAGE_KEY: &str = "railway-storage";
pub const CRON_KEY: &str = "railway-cron";
pub const STORAGE_PORT: u16 = 7070;
pub const PREDEPLOY_SUFFIX: &str = "-predeploy";

/// The Compose key of a service's pre-deploy step `index` (from 0): production runs each pre-deploy command in a
/// container of its own, in order. The first keeps the one name a step always had.
pub fn predeploy_step_key(key: &str, index: usize) -> String {
    if index == 0 {
        format!("{key}{PREDEPLOY_SUFFIX}")
    } else {
        format!("{key}{PREDEPLOY_SUFFIX}-{}", index + 1)
    }
}

/// The service a pre-deploy step's key belongs to, and the step's index: `<key>-predeploy` is step 0,
/// `<key>-predeploy-<n>` (n from 2) is step n-1. None for any other key.
pub fn predeploy_step(key: &str) -> Option<(&str, usize)> {
    if let Some(owner) = key.strip_suffix(PREDEPLOY_SUFFIX) {
        return Some((owner, 0));
    }
    let (head, n) = key.rsplit_once('-')?;
    if n.is_empty() || n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = n.parse().ok()?;
    let owner = head.strip_suffix(PREDEPLOY_SUFFIX)?;
    (n >= 2).then_some((owner, n - 1))
}

/// The service a key names: the owner of a pre-deploy step, else the key itself.
pub fn predeploy_owner(key: &str) -> &str {
    predeploy_step(key).map_or(key, |(owner, _)| owner)
}

/// The commands a service's pre-deploy steps run, one per step: each command trimmed, empty ones left out
/// . A dev-mode service keeps its one step running them joined in a
/// shell (the engine's own form).
pub fn predeploy_commands(pre_deploy: &[String], dev: bool) -> Vec<String> {
    if dev {
        return vec![pre_deploy.join(" && ")];
    }
    pre_deploy
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .collect()
}

impl LocalPlan {
    pub fn service_by_key(&self, key: &str) -> Option<&LocalService> {
        self.services.iter().find(|s| s.key == key)
    }
    #[cfg(test)]
    #[cfg(test)]
    pub fn service_by_name(&self, name: &str) -> Option<&LocalService> {
        self.services.iter().find(|s| s.name == name)
    }
    /// A data service: the bucket store or a database.
    pub fn is_data(&self, key: &str) -> bool {
        key == STORAGE_KEY
            || self
                .service_by_key(key)
                .is_some_and(|s| s.kind == ServiceKind::Database)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Names, ids and the plan's sentences.
// ---------------------------------------------------------------------------------------------------------------

pub fn project_slug(name: &str, instance: Option<&str>) -> String {
    match instance {
        Some(instance) => format!("{}-{}", slugify(name), slugify(instance)),
        None => slugify(name),
    }
}

/// Stand-ins for Railway's UUIDs, stable for a given project.
pub fn stable_id(parts: &[&str]) -> String {
    let hex = sha256_hex(parts.join("\0").as_bytes());
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

/// `repo:tag` pinned to a digest is `repo@digest`.
pub fn image_reference(image: &str, digest: Option<&str>) -> String {
    let Some(digest) = digest.filter(|d| !d.is_empty()) else {
        return image.to_string();
    };
    if image.contains('@') {
        return image.to_string();
    }
    let slash = image.rfind('/').map(|i| i as isize).unwrap_or(-1);
    let colon = image.rfind(':').map(|i| i as isize).unwrap_or(-1);
    let repo = if colon > slash {
        &image[..colon as usize]
    } else {
        image
    };
    format!("{repo}@{digest}")
}

static FORCES_BUILD: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:package\.json|package-lock\.json|npm-shrinkwrap\.json|yarn\.lock|pnpm-lock\.yaml|pnpm-workspace\.yaml|bun\.lockb?|deno\.lock|deno\.jsonc?|requirements[^/]*\.txt|constraints[^/]*\.txt|pyproject\.toml|poetry\.lock|uv\.lock|Pipfile(?:\.lock)?|setup\.(?:py|cfg)|Gemfile(?:\.lock)?|composer\.(?:json|lock)|go\.(?:mod|sum|work)|Cargo\.(?:toml|lock)|mix\.(?:exs|lock)|pom\.xml|build\.gradle(?:\.kts)?|settings\.gradle(?:\.kts)?|gradle\.properties|Dockerfile(?:\.[^/]*)?|[^/]*\.dockerfile|\.dockerignore|railpack\.json|nixpacks\.toml|Procfile|mise\.toml|\.mise\.toml|\.tool-versions|\.nvmrc|\.node-version|\.bun-version|\.python-version|\.ruby-version|runtime\.txt|\.npmrc|\.yarnrc(?:\.yml)?)$",
    )
});

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// A change to `path` forces a real build of the image even in dev mode.
pub fn forces_build(path: &str) -> bool {
    FORCES_BUILD.is_match(base_name(path))
}

pub fn attached_message(name: &str) -> String {
    format!(
        "ATTACHED TO THE ENVIRONMENT'S REAL {name} (--attach-private-network): anything here that talks to {name} talks to the running service and its real data. Writes there are NOT contained. Run without the option to detach."
    )
}

pub fn off_reference_message(service: &str, target: &str, variables: &[String]) -> String {
    format!(
        "{service} references {target} ({}), which is off in this slice: add {target} to the slice or it will not resolve. It never reaches the environment's real {target}.",
        variables.join(", ")
    )
}

pub fn dead_references(plan: &LocalPlan, service: &str) -> Vec<String> {
    plan.off_refs
        .iter()
        .filter(|r| r.service == service && r.attached != Some(true))
        .map(|r| off_reference_message(&r.service, &r.target, &r.variables))
        .collect()
}

pub fn dead_reference_cuts_short(dead: &[String], healthy_with_it: bool) -> bool {
    !dead.is_empty() && !healthy_with_it
}

// ---------------------------------------------------------------------------------------------------------------
// Validation. A plan handed in by a caller is checked before anything is done with it. Every error names the field
// it is about, as a path into the document (`services[2].volumes[0].mountPath`).
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanError {
    pub field: String,
    pub message: String,
}

impl PlanError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// Every error found, in document order. `Display` joins them with "; ".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanErrors(pub Vec<PlanError>);

impl fmt::Display for PlanErrors {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let joined: Vec<String> = self.0.iter().map(|e| e.to_string()).collect();
        f.write_str(&joined.join("; "))
    }
}

impl std::error::Error for PlanErrors {}

/// The keys of a `LocalPlan` and of a `LocalService`: an unknown key is refused by name rather than dropped (a
/// field the daemon does not know is one the caller meant something by).
const PLAN_KEYS: &[&str] = &[
    "project",
    "slug",
    "root",
    "environment",
    "services",
    "buckets",
    "storage",
    "router",
    "volumes",
    "off",
    "offRefs",
    "attached",
    "notEmulated",
    "warnings",
    "blocked",
];
const SERVICE_KEYS: &[&str] = &[
    "key",
    "name",
    "address",
    "kind",
    "engine",
    "image",
    "build",
    "start",
    "preDeploy",
    "cron",
    "port",
    "healthcheck",
    "replicas",
    "declaredReplicas",
    "restart",
    "user",
    "env",
    "privateDomain",
    "publicDomain",
    "publicUrl",
    "tcp",
    "volumes",
    "prebuilt",
    "deployed",
    "fallback",
    "tree",
    "dependsOn",
    "refs",
    "mode",
    "modeChosen",
    "devFound",
    "dev",
];

/// Reads `value` as `T`; on failure says which key of the object is the cause when one key is (found by leaving
/// each key out in turn: the bad one is the key whose absence changes the error to "missing" or to none).
fn shape_at<T: DeserializeOwned>(
    value: &Value,
    path: &str,
    errors: &mut Vec<PlanError>,
) -> Option<T> {
    match serde_json::from_value::<T>(value.clone()) {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            let said = error.to_string();
            // A missing field is named by serde itself; leaving keys out would only blame an earlier required one.
            if let Some(object) = value
                .as_object()
                .filter(|_| !said.starts_with("missing field"))
            {
                // Sorted: the key blamed when two keys each fix the parse is not left to the map's order.
                let mut keys: Vec<&String> = object.keys().collect();
                keys.sort();
                for key in keys {
                    let mut without = object.clone();
                    without.remove(key);
                    let culprit = match serde_json::from_value::<T>(Value::Object(without)) {
                        Ok(_) => true,
                        Err(other) => other.to_string() == format!("missing field `{key}`"),
                    };
                    if culprit {
                        errors.push(PlanError::new(join_path(path, key), said));
                        return None;
                    }
                }
            }
            let field = said
                .strip_prefix("missing field `")
                .and_then(|rest| rest.split('`').next())
                .map(|name| join_path(path, name))
                .unwrap_or_else(|| {
                    if path.is_empty() {
                        "plan".to_string()
                    } else {
                        path.to_string()
                    }
                });
            let message = if said.starts_with("missing field") {
                "is required".to_string()
            } else {
                said
            };
            errors.push(PlanError::new(field, message));
            None
        }
    }
}

fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn unknown_keys(value: &Value, known: &[&str], path: &str, errors: &mut Vec<PlanError>) {
    if let Some(object) = value.as_object() {
        // Sorted, so the refusal lists them in one order whatever the map's.
        let mut keys: Vec<&String> = object.keys().collect();
        keys.sort();
        for key in keys {
            if !known.contains(&key.as_str()) {
                errors.push(PlanError::new(
                    join_path(path, key),
                    "is not a field of the plan",
                ));
            }
        }
    }
}

/// Reads a plan document from JSON and checks it. The services are read one by one, so a bad service is named by
/// its index and its field.
pub fn parse_plan(value: &Value) -> Result<LocalPlan, PlanErrors> {
    let mut errors = Vec::new();
    let Some(object) = value.as_object() else {
        return Err(PlanErrors(vec![PlanError::new(
            "plan",
            "is an object (a LocalPlan)",
        )]));
    };
    unknown_keys(value, PLAN_KEYS, "", &mut errors);
    if let Some(services) = object.get("services").and_then(Value::as_array) {
        for (index, service) in services.iter().enumerate() {
            let path = format!("services[{index}]");
            if !service.is_object() {
                errors.push(PlanError::new(path, "is an object (a LocalService)"));
                continue;
            }
            unknown_keys(service, SERVICE_KEYS, &path, &mut errors);
            shape_at::<LocalService>(service, &path, &mut errors);
        }
    }
    if !errors.is_empty() {
        return Err(PlanErrors(errors));
    }
    let Some(plan) = shape_at::<LocalPlan>(value, "", &mut errors) else {
        return Err(PlanErrors(errors));
    };
    let mut found = validate(&plan);
    if found.is_empty() {
        found = host_paths_refused(&plan);
    }
    if found.is_empty() {
        Ok(plan)
    } else {
        Err(PlanErrors(found))
    }
}

/// [`parse_plan`] for the plan an apply recorded (`S/applied-plan.json`): a plan with no service is one the engine
/// brought up (an empty workspace's start: the router alone), so it is read back as it was applied.
fn parse_applied_plan(value: &Value) -> Result<LocalPlan, PlanErrors> {
    match parse_plan(value) {
        Ok(plan) => Ok(plan),
        Err(PlanErrors(errors)) => {
            let rest: Vec<PlanError> = errors
                .into_iter()
                .filter(|e| !(e.field == "services" && e.message.starts_with("is empty")))
                .collect();
            if rest.is_empty() {
                let mut errors = Vec::new();
                shape_at::<LocalPlan>(value, "", &mut errors).ok_or(PlanErrors(errors))
            } else {
                Err(PlanErrors(rest))
            }
        }
    }
}

/// The most replicas of one service run on this machine, whatever a plan asks.
pub const MAX_LOCAL_REPLICAS: u32 = 16;
/// Where the recorded machine documents the engine's tests plan keep their volumes.
pub const TEST_VOLUMES: &str = "/data";

/// `path` with every link in it followed: the part that exists is resolved, the rest (not made yet, so no link)
/// is joined to it as written.
pub fn resolved(path: &Path) -> std::path::PathBuf {
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return rest.iter().rev().fold(real, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `/data` holds volumes: in the engine's own tests only (elsewhere `--volume-root` says where). The engine's
/// tests plan the recorded machine documents (their volumes under `/data`) on whatever machine runs them.
fn in_tests() -> bool {
    cfg!(test)
}

fn inside(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// The host directories a plan puts into containers, links followed: a build context (bind-mounted in dev mode)
/// must be inside the project (or, for a clone, inside the clone's checkout), and a volume's host
/// directory inside the project or under a `--volume-root` (in the engine's tests, under [`TEST_VOLUMES`]). A link in the repository, or a plan
/// naming any other directory (the home directory, `/`), is refused: the code in a container would read or write
/// what is outside what it was given.
pub fn host_paths_refused(plan: &LocalPlan) -> Vec<PlanError> {
    let root = resolved(Path::new(&plan.root));
    // `/data` is a machine's volumes only on a machine (by its layout, not its name alone); on a laptop it is no
    // more than any other directory.
    let mut volumes: Vec<std::path::PathBuf> = super::base::settings::get()
        .volume_roots
        .iter()
        .map(|r| resolved(r))
        .collect();
    if in_tests() {
        volumes.push(resolved(Path::new(TEST_VOLUMES)));
    }
    let mut errors = Vec::new();
    for (index, service) in plan.services.iter().enumerate() {
        let builds = [
            (service.build.as_ref(), "build"),
            (
                service.fallback.as_ref().map(|f| &f.build),
                "fallback.build",
            ),
        ];
        for (build, field) in builds {
            let Some(build) = build else { continue };
            // A clone's build is of the clone's own checkout (where the clone goes is checked where it is made).
            let own = match &build.clone {
                Some(clone) => resolved(Path::new(&clone.directory)),
                None => root.clone(),
            };
            let real = resolved(Path::new(&build.context));
            if !inside(&real, &own) {
                errors.push(PlanError::new(
                    format!("services[{index}].{field}.context"),
                    format!(
                        "{:?} leads to {:?}, outside {:?}: a service is built from its own code",
                        build.context, real, own
                    ),
                ));
            }
        }
        for (i, volume) in service.volumes.iter().enumerate() {
            let Some(host) = &volume.host_path else {
                continue;
            };
            let real = resolved(Path::new(host));
            let under_a_volume_root = volumes.iter().any(|v| inside(&real, v) && real != *v);
            if !inside(&real, &root) && !under_a_volume_root {
                errors.push(PlanError::new(
                    format!("services[{index}].volumes[{i}].hostPath"),
                    format!(
                        "{host:?} leads to {real:?}: a directory mounted into a container is inside the project {root:?} (or under a directory the engine was started with as a --volume-root)"
                    ),
                ));
            }
        }
    }
    errors
}

static KEY_SHAPE: LazyLock<Regex> = LazyLock::new(|| compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$"));
static RESTART_SHAPE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^(?:no|always|on-failure(?::[1-9][0-9]*)?)$"));
static VARIABLE_NAME: LazyLock<Regex> = LazyLock::new(|| compile(r"^[^=\x00]+$"));

fn absolute(path: &str) -> bool {
    Path::new(path).is_absolute() && !path.split('/').any(|part| part == "..")
}

fn under(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    path == root || path.starts_with(&format!("{root}/"))
}

/// The rules a plan the planner made always keeps, checked of a plan a caller made. Pure.
pub fn validate(plan: &LocalPlan) -> Vec<PlanError> {
    let mut errors = Vec::new();
    let mut err = |field: String, message: String| errors.push(PlanError { field, message });
    check_plan_fields(plan, &mut err);
    let mut keys: HashSet<&str> = HashSet::new();
    let mut names: HashSet<&str> = HashSet::new();
    let mut host_ports: BTreeMap<u16, String> = BTreeMap::new();
    for (index, service) in plan.services.iter().enumerate() {
        check_service_identity(index, service, &mut keys, &mut names, &mut err);
        check_what_runs(plan, index, service, &mut err);
        check_how_it_runs(index, service, &mut err);
        check_ports_and_volumes(index, service, &mut host_ports, &mut err);
    }
    check_dependencies(plan, &keys, &mut err);
    check_storage_and_router(plan, &keys, &mut err);
    check_volumes_and_slice(plan, &names, &mut err);
    errors
}

/// The plan's own fields: its project, slug, root, and that it runs something.
fn check_plan_fields(plan: &LocalPlan, err: &mut dyn FnMut(String, String)) {
    if plan.project.trim().is_empty() {
        err("project".into(), "is empty".into());
    }
    if !KEY_SHAPE.is_match(&plan.slug) {
        err(
            "slug".into(),
            format!(
                "{:?} is not a Compose project name (lowercase letters, digits and single dashes)",
                plan.slug
            ),
        );
    }
    if !absolute(&plan.root) {
        err(
            "root".into(),
            format!("{:?} is not an absolute path", plan.root),
        );
    }
    if plan.services.is_empty() {
        err(
            "services".into(),
            "is empty: there is nothing to bring up".into(),
        );
    }
}

/// A service's key and name: well formed, not the engine's own, and each the only one.
fn check_service_identity<'p>(
    index: usize,
    service: &'p LocalService,
    keys: &mut HashSet<&'p str>,
    names: &mut HashSet<&'p str>,
    err: &mut dyn FnMut(String, String),
) {
    let at = |field: &str| format!("services[{index}].{field}");
    if !KEY_SHAPE.is_match(&service.key) {
        err(
            at("key"),
            format!(
                "{:?} is not a Compose service key (lowercase letters, digits and single dashes)",
                service.key
            ),
        );
    } else if [ROUTER_KEY, STORAGE_KEY, CRON_KEY].contains(&service.key.as_str()) {
        err(
            at("key"),
            format!("{:?} is reserved for the engine's own service", service.key),
        );
    } else if predeploy_step(&service.key).is_some() {
        err(
            at("key"),
            format!(
                "{:?} ends in {PREDEPLOY_SUFFIX}, which names a service's pre-deploy step",
                service.key
            ),
        );
    }
    if !keys.insert(&service.key) {
        err(
            at("key"),
            format!("{:?} is the key of another service too", service.key),
        );
    }
    if service.name.trim().is_empty() {
        err(at("name"), "is empty".into());
    } else if !names.insert(&service.name) {
        err(
            at("name"),
            format!("{:?} is the name of another service too", service.name),
        );
    }
}

/// What a service runs: its image, its build or its fallback's, the deployed image, its commands, port and
/// healthcheck.
fn check_what_runs(
    plan: &LocalPlan,
    index: usize,
    service: &LocalService,
    mut err: &mut dyn FnMut(String, String),
) {
    let at = |field: &str| format!("services[{index}].{field}");
    if service.image.trim().is_empty() {
        err(
            at("image"),
            "is empty: nothing says what this service runs".into(),
        );
    }
    if let Some(build) = &service.build {
        check_build(
            build,
            &plan.root,
            &format!("services[{index}].build"),
            &mut err,
        );
        if !matches!(service.kind, ServiceKind::Code | ServiceKind::Function) {
            err(
                at("build"),
                format!("a {:?} service is not built from source", service.kind).to_lowercase(),
            );
        }
    }
    if let Some(fallback) = &service.fallback {
        check_build(
            &fallback.build,
            &plan.root,
            &format!("services[{index}].fallback.build"),
            &mut err,
        );
        if service.deployed.is_none() {
            err(
                at("fallback"),
                "is what runs when the deployed image cannot be pulled; there is no `deployed`"
                    .into(),
            );
        }
    }
    if service.build.is_some() && service.deployed.is_some() {
        err(
            at("deployed"),
            "a service runs the environment's deployed image or is built here, not both".into(),
        );
    }
    if let Some(deployed) = &service.deployed {
        // The deployed reference, or its plain tag: the bring-up runs the tag (and keeps `deployed`) when the pinned
        // reference cannot be pulled or is for another CPU, and the plan is recorded so.
        if deployed.reference != service.image && deployed.image != service.image {
            err(
                at("image"),
                format!(
                    "is {:?}, but the deployed image it runs is {:?} (or its tag {:?})",
                    service.image, deployed.reference, deployed.image
                ),
            );
        }
    }
    for (i, command) in service.pre_deploy.iter().enumerate() {
        if command.trim().is_empty() {
            err(at(&format!("preDeploy[{i}]")), "is empty".into());
        }
    }
    if let Some(cron) = &service.cron
        && cron.split_whitespace().count() != 5
    {
        err(
            at("cron"),
            format!("{cron:?} is not a five-field cron schedule"),
        );
    }
    if service.port == Some(0) {
        err(at("port"), "is 0".into());
    }
    if let Some(health) = &service.healthcheck {
        if health.test.trim().is_empty() {
            err(at("healthcheck.test"), "is empty".into());
        }
        if health.timeout_sec == 0 {
            err(at("healthcheck.timeoutSec"), "is 0".into());
        }
    }
}

/// How a service runs: replicas, restart policy, variable names, its private and public addresses.
fn check_how_it_runs(index: usize, service: &LocalService, err: &mut dyn FnMut(String, String)) {
    let at = |field: &str| format!("services[{index}].{field}");
    if service.replicas == 0 {
        err(at("replicas"), "is 0".into());
    }
    if service.replicas > MAX_LOCAL_REPLICAS {
        err(
            at("replicas"),
            format!(
                "is {}; at most {MAX_LOCAL_REPLICAS} replicas of a service run here",
                service.replicas
            ),
        );
    }
    if service.replicas > service.declared_replicas.max(1) {
        err(
            at("replicas"),
            format!(
                "is {}, more than the {} declared",
                service.replicas, service.declared_replicas
            ),
        );
    }
    let single = service.kind == ServiceKind::Database
        || service.cron.is_some()
        || !service.volumes.is_empty();
    if single && service.replicas != 1 {
        err(
            at("replicas"),
            "is 1 for a database, a cron service and a service with a volume".into(),
        );
    }
    if !RESTART_SHAPE.is_match(&service.restart) {
        err(
            at("restart"),
            format!(
                "{:?} is not no, always, on-failure or on-failure:<n>",
                service.restart
            ),
        );
    }
    for name in service.env.keys() {
        if !VARIABLE_NAME.is_match(name) {
            err(at(&format!("env.{name}")), "is not a variable name".into());
        }
    }
    if service.private_domain != format!("{}.railway.internal", service.key) {
        err(
            at("privateDomain"),
            format!(
                "is {:?}; a service's private name is <key>.railway.internal",
                service.private_domain
            ),
        );
    }
    if service.public_url.is_some() && service.public_domain.is_none() {
        err(at("publicUrl"), "is set without publicDomain".into());
    }
    if let Some(url) = &service.public_url
        && !(url.starts_with("http://") || url.starts_with("https://"))
    {
        err(at("publicUrl"), format!("{url:?} is not an http(s) URL"));
    }
}

/// A service's TCP proxies (each host port published once across the plan), volumes, flags and dev mount.
fn check_ports_and_volumes(
    index: usize,
    service: &LocalService,
    host_ports: &mut BTreeMap<u16, String>,
    err: &mut dyn FnMut(String, String),
) {
    let at = |field: &str| format!("services[{index}].{field}");
    for (i, proxy) in service.tcp.iter().enumerate() {
        if proxy.internal == 0 || proxy.host == 0 {
            err(at(&format!("tcp[{i}]")), "a port is 0".into());
        } else if let Some(other) = host_ports.insert(proxy.host, service.key.clone()) {
            err(
                at(&format!("tcp[{i}].host")),
                format!("{} is published for {other} too", proxy.host),
            );
        }
    }
    for (i, volume) in service.volumes.iter().enumerate() {
        let vat = |field: &str| at(&format!("volumes[{i}].{field}"));
        if volume.volume.trim().is_empty() {
            err(vat("volume"), "is empty".into());
        }
        if !absolute(&volume.mount_path) {
            err(
                vat("mountPath"),
                format!("{:?} is not an absolute path", volume.mount_path),
            );
        }
        if let Some(host) = &volume.host_path
            && !absolute(host)
        {
            err(vat("hostPath"), format!("{host:?} is not an absolute path"));
        }
        if volume.own == Some(false) {
            err(vat("own"), "is true or absent".into());
        }
        if volume.own == Some(true) && volume.host_path.is_none() {
            err(
                vat("own"),
                "says the host directory is this machine's own; there is no hostPath".into(),
            );
        }
    }
    if service.prebuilt == Some(false) || service.tree == Some(false) {
        err(
            at(if service.prebuilt == Some(false) {
                "prebuilt"
            } else {
                "tree"
            }),
            "is true or absent".into(),
        );
    }
    if let Some(dev) = &service.dev {
        if !absolute(&dev.mount) {
            err(
                at("dev.mount"),
                format!("{:?} is not an absolute path", dev.mount),
            );
        }
        for (i, name) in dev.keep.iter().enumerate() {
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
                err(
                    at(&format!("dev.keep[{i}]")),
                    format!("{name:?} is not one directory name"),
                );
            }
        }
    }
}

/// Across services: what one waits for must be in this plan, and not itself.
fn check_dependencies(plan: &LocalPlan, keys: &HashSet<&str>, err: &mut dyn FnMut(String, String)) {
    for (index, service) in plan.services.iter().enumerate() {
        for (i, key) in service.depends_on.iter().enumerate() {
            let known =
                keys.contains(key.as_str()) || (key == STORAGE_KEY && plan.storage.is_some());
            if !known {
                err(
                    format!("services[{index}].dependsOn[{i}]"),
                    format!("{key:?} is no service of this plan"),
                );
            } else if *key == service.key {
                err(
                    format!("services[{index}].dependsOn[{i}]"),
                    "a service does not wait for itself".into(),
                );
            }
        }
    }
}

/// The storage server (there exactly when there are buckets) and the router's routes.
fn check_storage_and_router(
    plan: &LocalPlan,
    keys: &HashSet<&str>,
    err: &mut dyn FnMut(String, String),
) {
    if plan.buckets.is_empty() != plan.storage.is_none() {
        err(
            "storage".into(),
            "is there exactly when the plan has buckets".into(),
        );
    }
    if let Some(storage) = &plan.storage
        && storage.key != STORAGE_KEY
    {
        err("storage.key".into(), format!("is {STORAGE_KEY}"));
    }
    if plan.router.key != ROUTER_KEY {
        err("router.key".into(), format!("is {ROUTER_KEY}"));
    }
    if plan.router.port == 0 {
        err("router.port".into(), "is 0".into());
    }
    for (i, route) in plan.router.routes.iter().enumerate() {
        let known = keys.contains(route.upstream.as_str())
            || (route.upstream == STORAGE_KEY && plan.storage.is_some());
        if !known {
            err(
                format!("router.routes[{i}].upstream"),
                format!("{:?} is no service of this plan", route.upstream),
            );
        }
        if route.port == 0 || route.listen == 0 {
            err(format!("router.routes[{i}]"), "a port is 0".into());
        }
    }
}

/// The Docker volumes listed, and what the slice leaves out, refers to and attaches.
fn check_volumes_and_slice(
    plan: &LocalPlan,
    names: &HashSet<&str>,
    err: &mut dyn FnMut(String, String),
) {
    let expected: BTreeSet<&str> = plan
        .services
        .iter()
        .flat_map(|s| {
            s.volumes
                .iter()
                .filter(|v| v.host_path.is_none())
                .map(|v| v.volume.as_str())
        })
        .collect();
    let listed: Vec<&str> = plan.volumes.iter().map(String::as_str).collect();
    if listed != expected.iter().copied().collect::<Vec<_>>() {
        err(
            "volumes".into(),
            format!(
                "is the sorted Docker volumes the services use: {:?}",
                expected.iter().collect::<Vec<_>>()
            ),
        );
    }
    for (i, name) in plan.off.iter().enumerate() {
        if names.contains(name.as_str()) {
            err(
                format!("off[{i}]"),
                format!("{name:?} is off, but the plan runs it"),
            );
        }
    }
    for (i, reference) in plan.off_refs.iter().enumerate() {
        if !names.contains(reference.service.as_str()) {
            err(
                format!("offRefs[{i}].service"),
                format!("{:?} is no service of this plan", reference.service),
            );
        }
        if names.contains(reference.target.as_str()) {
            err(
                format!("offRefs[{i}].target"),
                format!("{:?} runs in this plan: it is not off", reference.target),
            );
        }
    }
    for (i, attached) in plan.attached.iter().enumerate() {
        if names.contains(attached.name.as_str()) {
            err(
                format!("attached[{i}].name"),
                format!(
                    "{:?} runs in this slice; only a service it leaves out is attached",
                    attached.name
                ),
            );
        }
    }
}

fn check_build(build: &BuildSpec, root: &str, path: &str, err: &mut impl FnMut(String, String)) {
    if !absolute(&build.context) {
        err(
            format!("{path}.context"),
            format!("{:?} is not an absolute path", build.context),
        );
    } else if build.clone.is_none() && !under(&build.context, root) {
        err(
            format!("{path}.context"),
            format!(
                "{:?} is outside the workspace {root:?}, and it is no clone",
                build.context
            ),
        );
    }
    if build.tag.trim().is_empty() {
        err(format!("{path}.tag"), "is empty".into());
    }
    match (build.builder, &build.dockerfile) {
        (Builder::Dockerfile, None) => err(
            format!("{path}.dockerfile"),
            "is required with the dockerfile builder".into(),
        ),
        (Builder::Railpack, Some(_)) => err(
            format!("{path}.dockerfile"),
            "is only for the dockerfile builder".into(),
        ),
        _ => {}
    }
    if let Some(clone) = &build.clone {
        if !absolute(&clone.directory) {
            err(
                format!("{path}.clone.directory"),
                format!("{:?} is not an absolute path", clone.directory),
            );
        } else if !under(&build.context, &clone.directory) {
            err(
                format!("{path}.context"),
                "is not inside the clone's directory".into(),
            );
        }
    }
}

/// The refusal `up` gives a plan that could only fail, in its words.
pub fn blocked_error(plan: &LocalPlan) -> Option<String> {
    let notes = plan.blocked.as_ref().filter(|b| !b.is_empty())?;
    Some(
        notes
            .iter()
            .map(|n| format!("{}: {}", n.subject, n.message))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// A digest of the plan and the options it is applied with: the same document is the same bring-up.
pub fn plan_hash(plan: &LocalPlan, options: &PlanOptions) -> String {
    let mut bytes = serde_json::to_vec(plan).unwrap_or_default();
    bytes.push(0);
    bytes.extend(serde_json::to_vec(options).unwrap_or_default());
    sha256_hex_n(&bytes, 32)
}

// ---------------------------------------------------------------------------------------------------------------
// Records on disk.
// ---------------------------------------------------------------------------------------------------------------

pub const APPLIED_PLAN_FILE: &str = "applied-up.json";
/// The plan document itself, as handed in to `/plan/up`: a plan handed in has no Railway file to evaluate again
/// (railway_file.rs does that for a workspace's own), so it is kept. 0600, atomic.
pub const APPLIED_DOCUMENT_FILE: &str = "applied-plan.json";

/// One read-change-write of a state directory's `state.json` at a time in this engine, which is one process with many
/// tasks. Two plans of one workspace at once each read the file,
/// changed their part and wrote the whole: the last write lost the other's (a newly bound spare address, a moved
/// port). Held from the read to the write; released when dropped. Never taken twice on one thread.
/// The longest a change of a state directory's `state.json` waits for another to end.
pub const STATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

pub struct StateDirLock {
    dir: std::path::PathBuf,
}

static HELD_STATE_DIRS: std::sync::LazyLock<(
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    std::sync::Condvar,
)> = std::sync::LazyLock::new(Default::default);

impl StateDirLock {
    /// Waits until no one else holds `dir`, then holds it. Never waits more than [`STATE_LOCK_WAIT`]: a holder that
    /// never lets go (a bug) costs a wait, said in the engine's log, not a hang.
    pub fn take(dir: &Path) -> Self {
        let dir: std::path::PathBuf = dir.components().collect();
        let (held, freed) = &*HELD_STATE_DIRS;
        let mut set = held.lock_anyway();
        let began = std::time::Instant::now();
        while set.contains(&dir) {
            let left = STATE_LOCK_WAIT.saturating_sub(began.elapsed());
            if left.is_zero() {
                eprintln!(
                    "railway stack serve: {} was held for {} s by another change of its state: going on without it",
                    dir.display(),
                    STATE_LOCK_WAIT.as_secs()
                );
                break;
            }
            set = freed
                .wait_timeout(set, left)
                .map(|(set, _)| set)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        set.insert(dir.clone());
        Self { dir }
    }
}

impl StateDirLock {
    /// Whether someone holds `dir` now.
    pub fn is_held(dir: &Path) -> bool {
        let dir: std::path::PathBuf = dir.components().collect();
        HELD_STATE_DIRS.0.lock_anyway().contains(&dir)
    }
}

impl Drop for StateDirLock {
    fn drop(&mut self) {
        let (held, freed) = &*HELD_STATE_DIRS;
        held.lock_anyway().remove(&self.dir);
        freed.notify_all();
    }
}

/// Writes `contents` to `dir/name`, readable by its owner only ([`super::base::file::write_private`]).
pub fn write_private_atomic(dir: &Path, name: &str, contents: &str) -> std::io::Result<()> {
    super::base::file::write_private(&dir.join(name), contents)
}

/// `JSON.stringify(value, null, 2) + "\n"`: serde_json's pretty form is the same two-space layout.
pub fn pretty(value: &impl Serialize) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into());
    text.push('\n');
    text
}

pub fn write_applied_up(
    state_dir: &Path,
    options: &PlanOptions,
    at: Option<String>,
) -> std::io::Result<AppliedUp> {
    let record = AppliedUp {
        at: at.unwrap_or_else(now_iso),
        options: options.clone(),
    };
    write_private_atomic(state_dir, APPLIED_PLAN_FILE, &pretty(&record))?;
    Ok(record)
}

/// A record that does not parse, or has no object `options`, is no record.
pub fn read_applied_up(state_dir: &Path) -> Option<AppliedUp> {
    let value: Value = read_json(&state_dir.join(APPLIED_PLAN_FILE))?;
    let options = value.get("options")?;
    // An array is an object to the record's writers and names no option.
    if options.is_array() {
        return Some(AppliedUp {
            at: value
                .get("at")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            options: PlanOptions::default(),
        });
    }
    if !options.is_object() {
        return None;
    }
    serde_json::from_value::<AppliedUp>(value).ok()
}

/// Writes the plan document as last applied (`S/applied-plan.json`).
pub fn write_applied_document(state_dir: &Path, plan: &LocalPlan) -> std::io::Result<()> {
    write_private_atomic(state_dir, APPLIED_DOCUMENT_FILE, &pretty(plan))
}

/// Reads the plan document last applied. A file that does not parse or does not validate is no plan: the error
/// says which, for `/plan`'s 500.
pub fn read_applied_document(state_dir: &Path) -> Result<Option<LocalPlan>, String> {
    let text = match std::fs::read_to_string(state_dir.join(APPLIED_DOCUMENT_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{APPLIED_DOCUMENT_FILE}: {error}")),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{APPLIED_DOCUMENT_FILE}: {e}"))?;
    parse_applied_plan(&value)
        .map(Some)
        .map_err(|e| format!("{APPLIED_DOCUMENT_FILE}: {e}"))
}

/// What `/plan` does: the plan in use is read again from disk,
/// `applied-plan.json` for the plan and `applied-up.json` for when and with what. A plan that does not load replaces
/// nothing (the caller keeps the one it holds). `Ok((None, None))`: no `up` has recorded a plan.
pub fn take_plan(
    state_dir: &Path,
    how: PlanHow,
) -> Result<(Option<LocalPlan>, Option<PlanInUse>), String> {
    let plan = read_applied_document(state_dir)?;
    let in_use = read_applied_up(state_dir).map(|applied| PlanInUse {
        applied_at: applied.at,
        adopted_at: now_iso(),
        how,
        options: applied.options,
    });
    Ok((plan, in_use))
}

// ---------------------------------------------------------------------------------------------------------------
// What changed: between the Compose services last applied and those rendered now, and
// between two plans (what must be rebuilt, restarted, or left alone, before anything is rendered).
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Add,
    Change,
    Remove,
    Same,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub service: String,
    pub kind: ChangeKind,
    pub fields: Vec<String>,
}

fn json_text(value: Option<&Value>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

/// Services in `desired`'s order, then the removed ones in `applied`'s.
pub fn diff_applied(
    applied: Option<&IndexMap<String, Value>>,
    desired: &IndexMap<String, Value>,
) -> Vec<Change> {
    let empty = IndexMap::new();
    let before = applied.unwrap_or(&empty);
    let mut changes = Vec::new();
    for (service, next) in desired.iter() {
        match before.get(service) {
            // `String(service.image ?? "")`.
            None => changes.push(Change {
                service: service.to_string(),
                kind: ChangeKind::Add,
                fields: vec![
                    next.get("image")
                        .filter(|v| !v.is_null())
                        .map(|v| super::base::js::string(Some(v)))
                        .unwrap_or_default(),
                ],
            }),
            Some(previous) => {
                let fields = changed_fields(previous, next);
                let kind = if fields.is_empty() {
                    ChangeKind::Same
                } else {
                    ChangeKind::Change
                };
                changes.push(Change {
                    service: service.to_string(),
                    kind,
                    fields,
                });
            }
        }
    }
    for (service, _) in before.iter() {
        if !desired.contains_key(service) {
            changes.push(Change {
                service: service.to_string(),
                kind: ChangeKind::Remove,
                fields: vec!["no longer in the file".into()],
            });
        }
    }
    changes
}

fn object_keys(value: &Value) -> Vec<String> {
    value
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

fn changed_fields(previous: &Value, next: &Value) -> Vec<String> {
    let mut fields = Vec::new();
    let mut keys = object_keys(previous);
    for key in object_keys(next) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    for key in keys {
        if key == "labels" {
            continue;
        }
        let a = previous.get(&key);
        let b = next.get(&key);
        if json_text(a) == json_text(b) {
            continue;
        }
        match key.as_str() {
            "environment" => {
                let none = Value::Object(Default::default());
                let before = a.unwrap_or(&none);
                let after = b.unwrap_or(&none);
                let mut names = object_keys(before);
                for name in object_keys(after) {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                for name in names {
                    let (x, y) = (before.get(&name), after.get(&name));
                    if x == y {
                        continue;
                    }
                    fields.push(if x.is_none() {
                        format!("+{name}")
                    } else if y.is_none() {
                        format!("-{name}")
                    } else {
                        format!("{name} changed")
                    });
                }
            }
            "deploy" => {
                let count = |v: Option<&Value>| {
                    v.and_then(|d| d.get("replicas"))
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                };
                fields.push(format!("replicas {} -> {}", count(a), count(b)));
            }
            "image" => {
                let after = super::base::js::string(b);
                fields.push(if after.starts_with(IMAGE_PREFIX) {
                    "rebuilt from changed source".into()
                } else {
                    format!("image {} -> {after}", super::base::js::string(a))
                });
            }
            "entrypoint" => fields.push("start command".into()),
            "depends_on" => fields.push("dependencies".into()),
            other => fields.push(other.replace('_', " ")),
        }
    }
    fields
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeClass {
    Same,
    Add,
    Remove,
    Variables,
    Settings,
    Source,
}

static VARIABLE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^[+-][A-Za-z_][A-Za-z0-9_]*$|^[A-Za-z_][A-Za-z0-9_]* changed$"));
static SOURCE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^rebuilt from changed source$|^image "));

pub fn classify_change(change: &Change) -> ChangeClass {
    match change.kind {
        ChangeKind::Same => ChangeClass::Same,
        ChangeKind::Add => ChangeClass::Add,
        ChangeKind::Remove => ChangeClass::Remove,
        ChangeKind::Change => {
            if change.fields.iter().any(|f| SOURCE_FIELD.is_match(f)) {
                ChangeClass::Source
            } else if change.fields.iter().all(|f| VARIABLE_FIELD.is_match(f)) {
                ChangeClass::Variables
            } else {
                ChangeClass::Settings
            }
        }
    }
}

/// A new deployment of the service, when its pre-deploy command runs.
pub fn redeploys(change: &Change) -> bool {
    matches!(change.kind, ChangeKind::Add | ChangeKind::Change)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClassifiedKind {
    None,
    Variables,
    Settings,
    Source,
    Structure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Classified {
    pub kind: ClassifiedKind,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub rebuilt: Vec<String>,
    pub restarted: Vec<String>,
}

/// A pre-deploy step counts as part of its service.
pub fn classify(changes: &[Change]) -> Classified {
    let owner = |service: &str| predeploy_owner(service).to_string();
    let rank = |class: ChangeClass| match class {
        ChangeClass::Same => 0,
        ChangeClass::Variables => 1,
        ChangeClass::Settings => 2,
        ChangeClass::Source => 3,
        ChangeClass::Add | ChangeClass::Remove => 4,
    };
    let mut worst: Vec<(String, ChangeClass)> = Vec::new();
    for change in changes {
        let name = owner(&change.service);
        let kind = classify_change(change);
        let counted = if name != change.service
            && matches!(kind, ChangeClass::Add | ChangeClass::Remove)
            && changes
                .iter()
                .any(|other| other.service == name && classify_kind_differs(other.kind, kind))
        {
            ChangeClass::Settings
        } else {
            kind
        };
        match worst.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => {
                if rank(counted) > rank(slot.1) {
                    slot.1 = counted;
                }
            }
            None => {
                if rank(counted) > 0 {
                    worst.push((name, counted));
                }
            }
        }
    }
    let of = |class: ChangeClass| {
        let mut names: Vec<String> = worst
            .iter()
            .filter(|(_, c)| *c == class)
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        names
    };
    let added = of(ChangeClass::Add);
    let removed = of(ChangeClass::Remove);
    let rebuilt = of(ChangeClass::Source);
    let settings = of(ChangeClass::Settings);
    let mut restarted = of(ChangeClass::Variables);
    restarted.extend(settings.iter().cloned());
    restarted.sort();
    let kind = if !added.is_empty() || !removed.is_empty() {
        ClassifiedKind::Structure
    } else if !rebuilt.is_empty() {
        ClassifiedKind::Source
    } else if !settings.is_empty() {
        ClassifiedKind::Settings
    } else if !restarted.is_empty() {
        ClassifiedKind::Variables
    } else {
        ClassifiedKind::None
    };
    Classified {
        kind,
        added,
        removed,
        rebuilt,
        restarted,
    }
}

/// `other.kind !== kind` in classify: a Change's raw kind against the step's class (add or remove).
fn classify_kind_differs(other: ChangeKind, class: ChangeClass) -> bool {
    let same = matches!(
        (other, class),
        (ChangeKind::Add, ChangeClass::Add) | (ChangeKind::Remove, ChangeClass::Remove)
    );
    !same
}

/// What has to happen to one service between the plan applied and the plan handed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// New in this plan.
    Add,
    /// In the applied plan and not in this one.
    Remove,
    /// Its build changed: built anew (the builder may still reuse layers).
    Rebuild,
    /// It runs another image it does not build: pulled.
    Pull,
    /// Same image, other configuration: its containers are replaced.
    Restart,
    /// Nothing of it changed: left alone (unless found behind the plan when it runs, see `behind_plan`).
    Leave,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceDiff {
    pub key: String,
    pub name: String,
    pub action: Action,
    /// What changed.
    pub fields: Vec<String>,
    /// Its pre-deploy command runs (a new deployment of a service that has one; never a cron service's).
    pub pre_deploy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanDiff {
    pub services: Vec<ServiceDiff>,
}

impl PlanDiff {
    #[cfg(test)]
    pub fn of(&self, action: Action) -> Vec<&str> {
        self.services
            .iter()
            .filter(|s| s.action == action)
            .map(|s| s.key.as_str())
            .collect()
    }
}

/// The diff between the plan applied and a new one, service by service, by key. Pure.
///
/// [`diff_applied`] makes this decision on the rendered Compose services, after the builds; this one is made on the
/// plan, before them, for the job to say what it will do and to know what to build. Both
/// agree on the class: an image change is `source` (rebuild/pull), a variable is `variables`, anything else of the
/// service's own is `settings` (restart), and nothing changes for a neighbour's sake.
pub fn diff_plans(applied: Option<&LocalPlan>, next: &LocalPlan) -> PlanDiff {
    let mut services = Vec::new();
    // The Compose project changed name: everything is new under the new one, and the old one is left as it is.
    let before = applied.filter(|a| a.slug == next.slug);
    for service in &next.services {
        let runs_pre_deploy = !service.pre_deploy.is_empty() && service.cron.is_none();
        let Some(was) = before.and_then(|a| a.service_by_key(&service.key)) else {
            services.push(ServiceDiff {
                key: service.key.clone(),
                name: service.name.clone(),
                action: Action::Add,
                fields: vec![service.image.clone()],
                pre_deploy: runs_pre_deploy,
            });
            continue;
        };
        let (action, fields) = service_change(was, service);
        let pre_deploy = runs_pre_deploy && action != Action::Leave;
        services.push(ServiceDiff {
            key: service.key.clone(),
            name: service.name.clone(),
            action,
            fields,
            pre_deploy,
        });
    }
    if let Some(applied) = before {
        for was in &applied.services {
            if next.service_by_key(&was.key).is_none() {
                services.push(ServiceDiff {
                    key: was.key.clone(),
                    name: was.name.clone(),
                    action: Action::Remove,
                    fields: vec!["no longer in the plan".into()],
                    pre_deploy: false,
                });
            }
        }
    }
    PlanDiff { services }
}

fn service_change(was: &LocalService, now: &LocalService) -> (Action, Vec<String>) {
    let mut fields = Vec::new();
    let mut action = Action::Leave;
    match (&was.build, &now.build) {
        (Some(a), Some(b)) if a != b => {
            action = Action::Rebuild;
            fields.push("rebuilt from changed build settings".into());
        }
        (None, Some(_)) => {
            action = Action::Rebuild;
            fields.push("built from source here".into());
        }
        (_, None) if was.image != now.image => {
            action = Action::Pull;
            fields.push(format!("image {} -> {}", was.image, now.image));
        }
        _ => {}
    }
    // Variables.
    let mut names: Vec<&str> = was.env.keys().map(String::as_str).collect();
    for name in now.env.keys().map(String::as_str) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut variables = Vec::new();
    for name in names {
        match (was.env.get(name), now.env.get(name)) {
            (Some(a), Some(b)) if a.value == b.value => {}
            (None, Some(_)) => variables.push(format!("+{name}")),
            (Some(_), None) => variables.push(format!("-{name}")),
            _ => variables.push(format!("{name} changed")),
        }
    }
    let mut settings = Vec::new();
    if was.replicas != now.replicas {
        settings.push(format!("replicas {} -> {}", was.replicas, now.replicas));
    }
    if was.start != now.start {
        settings.push("start command".into());
    }
    if was.depends_on != now.depends_on {
        settings.push("dependencies".into());
    }
    let pairs: [(&str, bool); 11] = [
        ("pre-deploy command", was.pre_deploy != now.pre_deploy),
        ("cron", was.cron != now.cron),
        ("port", was.port != now.port),
        ("healthcheck", was.healthcheck != now.healthcheck),
        ("restart", was.restart != now.restart),
        ("user", was.user != now.user),
        ("ports", was.tcp != now.tcp),
        ("volumes", was.volumes != now.volumes),
        ("dev mode", was.dev != now.dev),
        ("kind", was.kind != now.kind || was.engine != now.engine),
        ("public domain", was.public_domain != now.public_domain),
    ];
    for (name, differs) in pairs {
        if differs {
            settings.push(name.into());
        }
    }
    if action == Action::Leave && (!variables.is_empty() || !settings.is_empty()) {
        action = Action::Restart;
    }
    fields.extend(variables);
    fields.extend(settings);
    (action, fields)
}

// ---------------------------------------------------------------------------------------------------------------
// The gate that says a running service is behind the applied plan. Names only: no value leaves.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Differs {
    Absent,
    Different,
}

/// The plan's variables against a container's own list ("NAME=value").
pub fn env_against_running(
    plan: &IndexMap<String, String>,
    container: &[String],
) -> IndexMap<String, Differs> {
    let held: BTreeMap<&str, &str> = container
        .iter()
        .map(|entry| match entry.find('=') {
            Some(at) => (&entry[..at], &entry[at + 1..]),
            // `entry.slice(0, max(0, -1))` is "" and `entry.slice(0)` is the whole entry.
            None => ("", entry.as_str()),
        })
        .collect();
    let mut differs = IndexMap::new();
    for (name, value) in plan.iter() {
        match held.get(name.as_str()) {
            None => _ = differs.insert(name.clone(), Differs::Absent),
            Some(&"") if !value.is_empty() => _ = differs.insert(name.clone(), Differs::Absent),
            Some(have) if *have != value.as_str() => {
                _ = differs.insert(name.clone(), Differs::Different)
            }
            _ => {}
        }
    }
    differs
}

/// By Compose's own config hash when both sides have one, else by the variables.
pub fn behind_plan(
    running: &[Option<String>],
    wanted: Option<&str>,
    differs: &IndexMap<String, Differs>,
) -> bool {
    if running.is_empty() {
        return false;
    }
    if let Some(wanted) = wanted.filter(|w| !w.is_empty())
        && running
            .iter()
            .all(|h| h.as_deref().is_some_and(|h| !h.is_empty()))
    {
        return running.iter().any(|h| h.as_deref() != Some(wanted));
    }
    !differs.is_empty()
}

/// The middle of a sentence. Names only.
pub fn behind_said(differs: &IndexMap<String, Differs>) -> String {
    let absent: Vec<&str> = differs
        .iter()
        .filter(|(_, d)| **d == Differs::Absent)
        .map(|(n, _)| n.as_str())
        .collect();
    let other: Vec<&str> = differs
        .iter()
        .filter(|(_, d)| **d == Differs::Different)
        .map(|(n, _)| n.as_str())
        .collect();
    let mut parts = Vec::new();
    if !absent.is_empty() {
        parts.push(format!("without {}", absent.join(", ")));
    }
    if !other.is_empty() {
        parts.push(format!("with an older value of {}", other.join(", ")));
    }
    let tail = if parts.is_empty() {
        "with an older configuration than the plan's".to_string()
    } else {
        format!(
            "{}, as the plan now has {}",
            parts.join(" and "),
            if absent.len() + other.len() == 1 {
                "it"
            } else {
                "them"
            }
        )
    };
    format!(
        "was still running from an earlier start (the start after it stopped before replacing it), {tail}"
    )
}

// ---------------------------------------------------------------------------------------------------------------
// What the bring-up's waves decide from the containers' rows (pure).
// ---------------------------------------------------------------------------------------------------------------

/// A row of `docker compose ps` (the fields the bring-up reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerRow {
    pub id: String,
    pub service: String,
    pub name: String,
    pub state: String,
    pub health: String,
    pub exit_code: i64,
    pub config_hash: Option<String>,
}

pub fn predeploy_holds(
    applied: Option<&IndexMap<String, Value>>,
    desired: &IndexMap<String, Value>,
    key: &str,
) -> bool {
    let (Some(applied), Some((service, _))) = (applied, predeploy_step(key)) else {
        return false;
    };
    let same = |name: &str| {
        let image = |v: Option<&Value>| {
            v.and_then(|s| s.get("image"))
                .and_then(Value::as_str)
                .filter(|i| !i.is_empty())
                .map(str::to_string)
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

/// Held only when the bring-up is TOLD the data is the very data the step ran on.
pub fn predeploys_held(
    same_data: Option<&str>,
    applied: Option<&IndexMap<String, Value>>,
    desired: &IndexMap<String, Value>,
    one_shot: &[String],
) -> Vec<String> {
    match same_data.filter(|s| !s.is_empty()) {
        Some(_) => one_shot
            .iter()
            .filter(|k| predeploy_holds(applied, desired, k))
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

pub fn settled_keys(
    changes: &[Change],
    containers: &[ContainerRow],
    services: &IndexMap<String, Value>,
    replicas_of: impl Fn(&str) -> u32,
) -> (BTreeSet<String>, bool) {
    let mut keys = BTreeSet::new();
    if changes.is_empty() {
        return (keys, true);
    }
    let structural = changes
        .iter()
        .any(|c| matches!(c.kind, ChangeKind::Remove | ChangeKind::Add))
        || containers
            .iter()
            .any(|row| !services.contains_key(&row.service));
    for change in changes {
        if change.kind != ChangeKind::Same {
            continue;
        }
        let mine: Vec<&ContainerRow> = containers
            .iter()
            .filter(|row| row.service == change.service)
            .collect();
        if mine.len() as u32 != replicas_of(&change.service) {
            continue;
        }
        if mine
            .iter()
            .all(|row| row.state == "running" && (row.health.is_empty() || row.health == "healthy"))
        {
            keys.insert(change.service.clone());
        }
    }
    (keys, structural)
}

/// Carried containers an apply removes rather than starts again as they are.
pub fn untrusted<'a>(containers: &'a [ContainerRow], one_shot: &[String]) -> Vec<&'a ContainerRow> {
    let down =
        |row: &ContainerRow| row.state == "dead" || (row.state == "exited" && row.exit_code != 0);
    let standing: HashSet<&str> = containers
        .iter()
        .filter(|r| !down(r))
        .map(|r| r.service.as_str())
        .collect();
    containers
        .iter()
        .filter(|row| {
            row.service != ROUTER_KEY
                && !one_shot.contains(&row.service)
                && down(row)
                && !standing.contains(row.service.as_str())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    /// Found live: `/services-up` answered "Could not write …/state.json: No such file or directory" while the
    /// directory was there and writable. Two writes of one file at once must each land, the file whole.
    #[test]
    fn writes_of_one_file_at_once_all_land_and_leave_it_whole() {
        let dir = tempfile::tempdir().unwrap();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let dir = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    for n in 0..100 {
                        let text = format!(
                            "{{\"writer\":{t},\"n\":{n},\"pad\":\"{}\"}}\n",
                            "x".repeat(4096)
                        );
                        write_private_atomic(&dir, "state.json", &text)
                            .unwrap_or_else(|e| panic!("writer {t} write {n}: {e}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["pad"].as_str().map(str::len), Some(4096));
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    use super::*;

    /// an empty workspace's start applies a plan with no service (the router alone). Its
    /// record is read back as it was applied; the engine used to refuse it ("services: is empty"), so every edit in an
    /// empty workspace failed before a Railway file was written. A plan handed in with no service is still refused.
    #[test]
    fn an_applied_plan_with_no_service_is_read_back() {
        let mut plan: LocalPlan =
            serde_json::from_str(include_str!("plan_fixtures/plans/demo.json")).unwrap();
        plan.services.clear();
        plan.volumes.clear();
        plan.router.routes.clear();
        plan.router.canvas_sites.clear();
        plan.storage = None;
        plan.buckets.clear();
        plan.off.clear();
        plan.off_refs.clear();
        let errors = validate(&plan);
        assert!(errors.iter().any(|e| e.field == "services"), "{errors:?}");
        let dir = tempfile::tempdir().unwrap();
        write_applied_document(dir.path(), &plan).unwrap();
        let read = read_applied_document(dir.path())
            .unwrap()
            .expect("the applied plan");
        assert!(read.services.is_empty());
        assert_eq!(read.slug, plan.slug);
        // Handed in as a plan to bring up: still nothing to bring up.
        assert!(parse_plan(&serde_json::to_value(&plan).unwrap()).is_err());
    }
    use serde_json::json;

    // A link in the repository, or a plan naming a directory outside the project, never puts that directory into a
    // container; a clone of a repository named `..` stays under the state directory's sources.
    #[cfg(unix)]
    #[test]
    fn host_directories_outside_the_project_are_refused() {
        let outside = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("app")).unwrap();
        let mut plan = golden("demo");
        plan.root = project.path().to_string_lossy().into_owned();
        for service in &mut plan.services {
            service.fallback = None;
            if let Some(build) = service.build.as_mut() {
                build.context = plan.root.clone();
            }
            for volume in &mut service.volumes {
                volume.host_path = None;
            }
        }
        let root = plan.root.clone();
        let api = plan
            .services
            .iter_mut()
            .find(|s| s.build.is_some())
            .unwrap();
        api.build.as_mut().unwrap().context = format!("{root}/app");
        assert!(
            host_paths_refused(&plan)
                .iter()
                .any(|e| e.field.ends_with("build.context"))
        );
        let api = plan
            .services
            .iter_mut()
            .find(|s| s.build.is_some())
            .unwrap();
        api.build.as_mut().unwrap().context = root;
        assert!(host_paths_refused(&plan).is_empty());
        let db = plan
            .services
            .iter_mut()
            .find(|s| !s.volumes.is_empty())
            .unwrap();
        db.volumes[0].host_path = Some(outside.path().to_string_lossy().into_owned());
        assert!(
            host_paths_refused(&plan)
                .iter()
                .any(|e| e.field.ends_with("hostPath"))
        );
        assert_eq!(local::clone_dir_name(".."), "--");
        assert_eq!(local::clone_dir_name("acme/web"), "acme-web");
    }

    fn golden(name: &str) -> LocalPlan {
        serde_json::from_value(golden_value(name)).unwrap()
    }

    fn golden_value(name: &str) -> Value {
        super::super::planlocal::tests::planned(name)
    }

    fn service<'a>(plan: &'a LocalPlan, name: &str) -> &'a LocalService {
        plan.service_by_name(name)
            .unwrap_or_else(|| panic!("service {name}"))
    }

    // ---- validation -----------------------------------------------------------------------------------------

    fn fields(value: Value) -> Vec<String> {
        parse_plan(&value)
            .err()
            .map(|e| e.0.into_iter().map(|e| e.field).collect())
            .unwrap_or_default()
    }

    #[test]
    fn validation_names_the_field() {
        let mut plan = golden_value("demo");
        plan["services"][1]["volumes"] = json!([{ "volume": "x", "mountPath": "relative/path" }]);
        plan["services"][0]["key"] = json!("Web App");
        plan["services"][2]["restart"] = json!("sometimes");
        plan["services"][3]["dependsOn"] = json!(["nobody"]);
        let found = fields(plan);
        assert!(found.contains(&"services[0].key".to_string()), "{found:?}");
        assert!(
            found.contains(&"services[1].volumes[0].mountPath".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&"services[2].restart".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&"services[3].dependsOn[0]".to_string()),
            "{found:?}"
        );
    }

    #[test]
    fn validation_names_shape_errors_by_service_and_field() {
        let mut plan = golden_value("demo");
        plan["services"][1]["port"] = json!("eighty");
        assert_eq!(fields(plan), ["services[1].port"]);

        let mut plan = golden_value("demo");
        plan["services"][0].as_object_mut().unwrap().remove("key");
        let errors = parse_plan(&plan).unwrap_err();
        assert_eq!(
            errors.0,
            vec![PlanError::new("services[0].key", "is required")]
        );

        let mut plan = golden_value("demo");
        plan["services"][0]["build"]["builder"] = json!("nixpacks");
        let errors = parse_plan(&plan).unwrap_err();
        assert_eq!(errors.0[0].field, "services[0].build");
        assert!(
            errors.0[0].message.contains("nixpacks"),
            "{}",
            errors.0[0].message
        );

        let mut plan = golden_value("demo");
        plan["services"][0]["colour"] = json!("blue");
        plan["extra"] = json!(1);
        let found = fields(plan);
        assert_eq!(found, ["extra", "services[0].colour"]);

        assert_eq!(parse_plan(&json!([])).unwrap_err().0[0].field, "plan");
        let mut plan = golden_value("demo");
        plan.as_object_mut().unwrap().remove("router");
        assert_eq!(fields(plan), ["router"]);
    }

    #[test]
    fn validation_cross_checks() {
        let mut plan = golden("demo");
        plan.services[1].key = plan.services[0].key.clone();
        plan.services[1].private_domain = format!("{}.railway.internal", plan.services[0].key);
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == "services[1].key" && e.message.contains("another service"))
        );

        let mut plan = golden("demo");
        plan.volumes.push("ghost".into());
        assert!(validate(&plan).iter().any(|e| e.field == "volumes"));

        let mut plan = golden("demo");
        let db = plan.services.iter().position(|s| s.name == "db").unwrap();
        plan.services[db].replicas = 2;
        plan.services[db].declared_replicas = 2;
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == format!("services[{db}].replicas"))
        );

        let mut plan = golden("demo");
        plan.services[0].build.as_mut().unwrap().context = "/elsewhere/app".into();
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == "services[0].build.context"
                    && e.message.contains("outside the workspace"))
        );

        let mut plan = golden("demo");
        plan.services[0].key = ROUTER_KEY.into();
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == "services[0].key" && e.message.contains("reserved"))
        );

        let mut plan = golden("demo");
        plan.router.routes[0].upstream = "nobody".into();
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == "router.routes[0].upstream")
        );

        let mut plan = golden("demo-only-api");
        plan.off.push("api".into());
        assert!(validate(&plan).iter().any(|e| e.field.starts_with("off[")));

        let mut plan = golden("demo");
        plan.buckets.clear();
        assert!(validate(&plan).iter().any(|e| e.field == "storage"));

        // "names that slug to the same key stay distinct": different names, different keys pass.
        assert!(validate(&golden("names")).is_empty());

        // The plan recorded after a bring-up runs the deployed image's tag and
        // keeps `deployed` (found on the first real-Docker run: /plan refused applied-plan.json, and with it /run in
        // a service and /edit's rebuilds). Any other image is still refused.
        let mut plan = golden("demo");
        let db = plan.services.iter().position(|s| s.name == "db").unwrap();
        plan.services[db].deployed = Some(DeployedImage {
            image: "pg:18".into(),
            reference: "pg@sha256:a".into(),
            digest: Some("sha256:a".into()),
            deployment_id: None,
        });
        plan.services[db].image = "pg@sha256:a".into();
        assert!(
            !validate(&plan)
                .iter()
                .any(|e| e.field == format!("services[{db}].image"))
        );
        plan.services[db].image = "pg:18".into();
        assert!(
            !validate(&plan)
                .iter()
                .any(|e| e.field == format!("services[{db}].image")),
            "{:?}",
            validate(&plan)
        );
        plan.services[db].image = "something:else".into();
        assert!(
            validate(&plan)
                .iter()
                .any(|e| e.field == format!("services[{db}].image"))
        );
    }

    // ---- applied-up.json --------------------------------------------------------------------------------------

    // ---- diff -------------------------------------------------------------------------------------------

    fn compose_service(overrides: Value) -> Value {
        let mut base = json!({ "image": "local/p-api:aaa", "environment": { "A": "1" }, "entrypoint": ["/bin/sh", "-c", "run"], "restart": "always" });
        for (k, v) in overrides.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    }

    fn services(pairs: &[(&str, Value)]) -> IndexMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    // "a variable-only change is classified as variables: restart, no rebuild"
    #[test]
    fn a_variable_only_change_is_variables() {
        let applied = services(&[
            ("api", compose_service(json!({}))),
            ("db", compose_service(json!({ "image": "postgres:18" }))),
        ]);
        let next = services(&[
            (
                "api",
                compose_service(json!({ "environment": { "A": "1", "B": "2" } })),
            ),
            ("db", compose_service(json!({ "image": "postgres:18" }))),
        ]);
        let added = diff_applied(Some(&applied), &next);
        let api = added.iter().find(|c| c.service == "api").unwrap();
        assert_eq!(api.fields, ["+B"]);
        assert_eq!(classify_change(api), ChangeClass::Variables);
        assert_eq!(
            classify(&added),
            Classified {
                kind: ClassifiedKind::Variables,
                added: vec![],
                removed: vec![],
                rebuilt: vec![],
                restarted: vec!["api".into()]
            }
        );
        let changed = diff_applied(
            Some(&services(&[(
                "api",
                compose_service(json!({ "environment": { "A": "1", "B": "2" } })),
            )])),
            &services(&[(
                "api",
                compose_service(json!({ "environment": { "A": "9" } })),
            )]),
        );
        assert_eq!(classify_change(&changed[0]), ChangeClass::Variables);
        assert_eq!(
            classify(&diff_applied(Some(&applied), &applied)).kind,
            ClassifiedKind::None
        );
    }

    // "start command, healthcheck and replicas are settings: restart or scale, no rebuild"
    #[test]
    fn settings_changes() {
        let applied = services(&[("api", compose_service(json!({})))]);
        for next in [
            compose_service(json!({ "entrypoint": ["/bin/sh", "-c", "other"] })),
            compose_service(json!({ "healthcheck": { "test": ["CMD", "x"] } })),
            compose_service(json!({ "deploy": { "replicas": 2 } })),
        ] {
            let changes = diff_applied(Some(&applied), &services(&[("api", next)]));
            assert_eq!(
                classify_change(&changes[0]),
                ChangeClass::Settings,
                "{:?}",
                changes[0].fields
            );
            assert_eq!(
                classify(&changes),
                Classified {
                    kind: ClassifiedKind::Settings,
                    added: vec![],
                    removed: vec![],
                    rebuilt: vec![],
                    restarted: vec!["api".into()]
                }
            );
        }
    }

    // "a different image is source; a service that comes or goes is structure"
    #[test]
    fn source_and_structure() {
        let applied = services(&[
            ("api", compose_service(json!({}))),
            (
                "api-predeploy",
                compose_service(json!({ "entrypoint": ["/bin/sh", "-c", "migrate"] })),
            ),
            ("db", compose_service(json!({ "image": "postgres:18" }))),
        ]);
        let rebuilt = diff_applied(
            Some(&applied),
            &services(&[
                (
                    "api",
                    compose_service(
                        json!({ "image": "local/p-api:bbb", "environment": { "A": "1", "B": "2" } }),
                    ),
                ),
                (
                    "api-predeploy",
                    compose_service(
                        json!({ "image": "local/p-api:bbb", "entrypoint": ["/bin/sh", "-c", "migrate"] }),
                    ),
                ),
                ("db", compose_service(json!({ "image": "postgres:18" }))),
            ]),
        );
        assert_eq!(
            classify(&rebuilt),
            Classified {
                kind: ClassifiedKind::Source,
                added: vec![],
                removed: vec![],
                rebuilt: vec!["api".into()],
                restarted: vec![]
            }
        );
        let mut with_extra = applied.clone();
        with_extra.insert(
            "extra".to_string(),
            compose_service(json!({ "image": "busybox:1.36" })),
        );
        assert_eq!(
            classify(&diff_applied(Some(&applied), &with_extra)),
            Classified {
                kind: ClassifiedKind::Structure,
                added: vec!["extra".into()],
                removed: vec![],
                rebuilt: vec![],
                restarted: vec![]
            }
        );
        let mut without_db = applied.clone();
        without_db.shift_remove("db");
        assert_eq!(
            classify(&diff_applied(Some(&applied), &without_db)),
            Classified {
                kind: ClassifiedKind::Structure,
                added: vec![],
                removed: vec!["db".into()],
                rebuilt: vec![],
                restarted: vec![]
            }
        );
        let mut no_pre = applied.clone();
        no_pre.shift_remove("api-predeploy");
        assert_eq!(
            classify(&diff_applied(Some(&no_pre), &applied)),
            Classified {
                kind: ClassifiedKind::Settings,
                added: vec![],
                removed: vec![],
                rebuilt: vec![],
                restarted: vec!["api".into()]
            }
        );
    }

    // "pre-deploy runs for a new deployment of the service, and never because a neighbour changed"
    #[test]
    fn pre_deploy_runs_for_a_new_deployment_only() {
        let applied = services(&[
            ("api", compose_service(json!({}))),
            ("db", compose_service(json!({ "image": "postgres:18" }))),
        ]);
        let of = |next: Value, name: &str| {
            let mut desired = applied.clone();
            desired.insert("api".to_string(), next);
            diff_applied(Some(&applied), &desired)
                .into_iter()
                .find(|c| c.service == name)
                .unwrap()
        };
        for next in [
            compose_service(json!({ "environment": { "A": "2" } })),
            compose_service(json!({ "image": "local/p-api:bbb" })),
            compose_service(json!({ "entrypoint": ["/bin/sh", "-c", "other"] })),
            compose_service(json!({ "healthcheck": { "test": ["CMD", "x"] } })),
            compose_service(json!({ "deploy": { "replicas": 3 } })),
        ] {
            assert!(redeploys(&of(next.clone(), "api")));
            assert!(
                !redeploys(&of(next, "db")),
                "the database beside it is not redeployed"
            );
        }
        assert!(
            !redeploys(&of(compose_service(json!({})), "api")),
            "nothing changed"
        );
        assert!(
            redeploys(
                &diff_applied(
                    Some(&IndexMap::new()),
                    &services(&[("api", compose_service(json!({})))])
                )[0]
            ),
            "a new service"
        );
        let removed = diff_applied(
            Some(&applied),
            &services(&[("api", compose_service(json!({})))]),
        );
        assert!(
            !redeploys(removed.iter().find(|c| c.service == "db").unwrap()),
            "a removed service"
        );
    }

    // ---- plan to plan --------------------------------------------------------------------------------------------

    #[test]
    fn plan_diff_rebuild_restart_leave() {
        let applied = golden("demo");
        assert!(
            diff_plans(Some(&applied), &applied)
                .services
                .iter()
                .all(|s| s.action == Action::Leave && !s.pre_deploy)
        );

        let first = diff_plans(None, &applied);
        assert!(first.services.iter().all(|s| s.action == Action::Add));
        assert!(
            first
                .services
                .iter()
                .find(|s| s.name == "api")
                .unwrap()
                .pre_deploy,
            "a new api runs its migration"
        );
        assert!(
            !first
                .services
                .iter()
                .find(|s| s.name == "heartbeat")
                .unwrap()
                .pre_deploy
                || service(&applied, "heartbeat").pre_deploy.is_empty()
        );

        let mut next = applied.clone();
        let api = next.services.iter().position(|s| s.name == "api").unwrap();
        next.services[api].env.insert(
            "FEATURE".into(),
            VarEntry {
                value: "on".into(),
                origin: Origin::Override,
                detail: None,
                masked: None,
            },
        );
        let web = next.services.iter().position(|s| s.name == "web").unwrap();
        next.services[web].build.as_mut().unwrap().build_command = Some("npm run build".into());
        let worker = next
            .services
            .iter()
            .position(|s| s.name == "worker")
            .unwrap();
        next.services[worker].replicas = 1;
        let diff = diff_plans(Some(&applied), &next);
        let of = |name: &str| {
            diff.services
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .clone()
        };
        assert_eq!(
            (
                of("api").action,
                of("api").fields.clone(),
                of("api").pre_deploy
            ),
            (Action::Restart, vec!["+FEATURE".to_string()], true)
        );
        assert_eq!(of("web").action, Action::Rebuild);
        assert_eq!(
            of("db").action,
            Action::Leave,
            "a neighbour's change leaves the database alone"
        );
        assert!(!of("db").pre_deploy);
        let _ = of("worker");

        let only = golden("demo-only-api");
        let shrunk = diff_plans(Some(&applied), &only);
        let mut removed = shrunk.of(Action::Remove);
        removed.sort();
        assert_eq!(removed, ["heartbeat", "hello", "web", "worker"]);

        let renamed = diff_plans(Some(&applied), &golden("demo-instance"));
        assert!(renamed.services.iter().all(|s| s.action == Action::Add));

        let image = diff_plans(Some(&applied), &golden("demo-image-web"));
        assert_eq!(
            image
                .services
                .iter()
                .find(|s| s.name == "web")
                .unwrap()
                .action,
            Action::Pull
        );
    }

    // ---- the gate ----------------------------------------------------------------------------------------------

    // "the gate that says a running service is behind the applied plan: Compose's own hash
    // when both sides have one, the variables otherwise; names only"
    #[test]
    fn the_gate_that_says_a_running_service_is_behind_the_plan() {
        let none = IndexMap::new();
        let absent: IndexMap<String, Differs> =
            [("X".to_string(), Differs::Absent)].into_iter().collect();
        let h = |s: &str| Some(s.to_string());
        assert!(behind_plan(&[h("aaa")], Some("bbb"), &none));
        assert!(!behind_plan(&[h("bbb")], Some("bbb"), &absent));
        assert!(
            behind_plan(&[h("bbb"), h("aaa")], Some("bbb"), &none),
            "one replica of an older configuration is enough"
        );
        assert!(behind_plan(&[None], Some("bbb"), &absent));
        assert!(!behind_plan(&[h("aaa")], None, &none));
        assert!(
            !behind_plan(&[], Some("bbb"), &absent),
            "nothing runs: there is nothing to be behind"
        );

        let plan: IndexMap<String, String> = [
            ("LEDGER_SIGNING_KEY", "v1:stand-in"),
            ("DEFAULT_PLAN", "pro"),
            ("PORT", "8080"),
            ("URL", "a=b=c"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let container: Vec<String> = [
            "DEFAULT_PLAN=free",
            "PORT=8080",
            "URL=a=b=c",
            "PATH=/usr/bin",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let differs = env_against_running(&plan, &container);
        assert_eq!(
            differs.as_slice(),
            [
                ("LEDGER_SIGNING_KEY".to_string(), Differs::Absent),
                ("DEFAULT_PLAN".to_string(), Differs::Different)
            ]
            .into_iter()
            .collect::<IndexMap<String, Differs>>()
            .as_slice()
        );
        let empty_plan: IndexMap<String, String> =
            [("LEDGER_SIGNING_KEY", "v1:stand-in"), ("EMPTY", "")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        let empty_held: Vec<String> = vec!["LEDGER_SIGNING_KEY=".into(), "EMPTY=".into()];
        assert_eq!(
            env_against_running(&empty_plan, &empty_held),
            [("LEDGER_SIGNING_KEY".to_string(), Differs::Absent)]
                .into_iter()
                .collect::<IndexMap<String, Differs>>(),
            "written empty where the plan now has a value is without it"
        );
        let said = behind_said(&differs);
        assert_eq!(
            said,
            "was still running from an earlier start (the start after it stopped before replacing it), without LEDGER_SIGNING_KEY and with an older value of DEFAULT_PLAN, as the plan now has them"
        );
        assert!(
            !said.contains("stand-in") && !said.contains("pro,") && !said.contains("free"),
            "no value is said"
        );
        assert!(
            behind_said(&IndexMap::new()).ends_with("with an older configuration than the plan's")
        );
    }

    // ---- waves ----------------------------------------------------------------------------------

    fn step(image: &str, command: &str) -> Value {
        json!({ "image": image, "entrypoint": ["/bin/sh", "-c", command] })
    }

    // (predeploysHeld)
    #[test]
    fn predeploys_held_only_on_the_very_data() {
        let applied = services(&[
            ("api", step("local/app-api:aaa", "bun run src/index.ts")),
            (
                "api-predeploy",
                step("local/app-api:aaa", "bun run migrate"),
            ),
        ]);
        let one = vec!["api-predeploy".to_string()];
        assert!(predeploys_held(None, Some(&applied), &applied, &one).is_empty());
        assert!(predeploys_held(Some(""), Some(&applied), &applied, &one).is_empty());
        assert_eq!(
            predeploys_held(Some("the-source-machine"), Some(&applied), &applied, &one),
            one
        );
        let rebuilt = services(&[
            ("api", step("local/app-api:bbb", "bun run src/index.ts")),
            (
                "api-predeploy",
                step("local/app-api:bbb", "bun run migrate"),
            ),
        ]);
        assert!(
            predeploys_held(Some("the-source-machine"), Some(&applied), &rebuilt, &one).is_empty()
        );
        assert!(
            predeploys_held(Some("x"), None, &applied, &one).is_empty(),
            "no record of an apply: it runs"
        );
    }

    fn row(service: &str, state: &str, health: &str, exit_code: i64) -> ContainerRow {
        ContainerRow {
            id: format!("{service}-{state}"),
            service: service.into(),
            name: format!("p-{service}-1"),
            state: state.into(),
            health: health.into(),
            exit_code,
            config_hash: None,
        }
    }

    #[test]
    fn settled_and_untrusted() {
        let services_now = services(&[("api", json!({})), ("db", json!({}))]);
        let same = |s: &str| Change {
            service: s.into(),
            kind: ChangeKind::Same,
            fields: vec![],
        };
        let rows = vec![
            row("api", "running", "healthy", 0),
            row("db", "running", "starting", 0),
        ];
        let (keys, structural) =
            settled_keys(&[same("api"), same("db")], &rows, &services_now, |_| 1);
        assert_eq!(keys.into_iter().collect::<Vec<_>>(), ["api"]);
        assert!(!structural);
        assert!(
            settled_keys(&[], &rows, &services_now, |_| 1).1,
            "no changes: structural, everything is handed over"
        );
        let (_, structural) = settled_keys(
            &[same("api")],
            &[row("gone", "running", "", 0)],
            &services_now,
            |_| 1,
        );
        assert!(
            structural,
            "a container of a service the plan no longer has"
        );

        let carried = vec![
            row("api", "exited", "", 255),
            row("db", "exited", "", 0),
            row("router", "dead", "", 1),
            row("web", "exited", "", 1),
            row("web", "running", "", 0),
        ];
        let mut carried = carried;
        carried[2].service = ROUTER_KEY.into();
        let found: Vec<&str> = untrusted(&carried, &[])
            .iter()
            .map(|r| r.service.as_str())
            .collect();
        assert_eq!(
            found,
            ["api"],
            "not the router, not exit 0, not a service with one still standing"
        );
    }
}
