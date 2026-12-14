//! The plan Railway's API sends: a sandbox start document, `{ version, source, options, snapshot }`, and the LocalPlan
//! derived from it inside the VM.
//!
//! - [`check_input`]: the document's own checks, each error naming its field (its schema is
//!   `sandbox-start.schema.json`; the server builds the document).
//! - [`read_snapshot`], [`to_project`]: the environment's facts to the planner's project, the deployed images, the
//!   credentials of forked data.
//! - [`with_tree`], [`map_trees_described`]: which directory of the checkout a service under edit is built from; one
//!   the workspace's Railway file describes is built and started as the file says.
//! - [`derive_plan_in_order`]: the router port, host ports (moved off a port something else holds, then planned again),
//!   secrets kept in `state.json`, `.railway/local.env`, where a repository lives, the environment's notes in
//!   `notEmulated`, `frameOrigins`.
//!
//! Every outside fact comes through [`PlanEnv`], so the derivation is pure and its tests (the start documents of
//! `plan_fixtures/snapshots/`) run without a machine. [`StateEnv`] is the VM's.
//!
//! Order: the planner walks the snapshot's objects in sorted key order, so a document's own key order changes
//! nothing it plans.

use crate::commands::sandbox_daemon::base::file::read_json;
use crate::commands::sandbox_daemon::base::js;
use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::kept::Kept;
use crate::commands::sandbox_daemon::base::git_safe;
use crate::commands::sandbox_daemon::base::json::Json;
use crate::commands::sandbox_daemon::base::pattern::compile;
use serde_json::{Map, Value, json};

use super::{
    BuildSpec, Builder, LocalPlan, LocalService, Note, PlanError, PlanErrors, PlanOptions, Slice,
    Truth, write_private_atomic,
};
#[cfg(test)]
use super::{Origin, stable_id};
use crate::commands::sandbox_daemon::startcommand::{ImageType, said_of};

pub const FUNCTION_PORT: u16 = 3000;
pub const DEFAULT_PORT: u16 = 8080;
/// The ports the router tries first, then 28081 to 28480.
pub const ROUTER_PORTS: [u16; 5] = [80, 8080, 8880, 18080, 28080];
/// What was read of the environment, pretty, 0600.
pub const SNAPSHOT_FILE: &str = "environment.json";
/// The document's snapshot as handed over, 0600.
pub const START_SNAPSHOT_FILE: &str = "start.environment.json";
pub const STATE_FILE: &str = "state.json";
pub const ALPHANUMERIC: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const LETTERS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

// ---------------------------------------------------------------------------------------------------------------
// JavaScript's reading of JSON: `??`, truthiness, key order, Number().
// ---------------------------------------------------------------------------------------------------------------

/// `v ?? undefined`: a value that is not `null`.
fn present(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

/// `a ?? b`.
fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    present(a).or(present(b))
}

fn at<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v.and_then(|v| v.as_object()).and_then(|m| m.get(key))
}

fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// A string that is truthy.
fn nonempty(v: Option<&Value>) -> Option<String> {
    text(v).filter(|s| !s.is_empty())
}

/// A positive whole number (`a || b` reads 0 as absent).
fn positive(v: Option<&Value>) -> Option<u64> {
    let n = v?.as_f64()?;
    (n > 0.0 && n.fract() == 0.0 && n <= u64::MAX as f64).then_some(n as u64)
}

/// An array index as JavaScript orders object keys: such keys come first, ascending.
fn is_index(key: &str) -> bool {
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_digit())
        && (key == "0" || !key.starts_with('0'))
        && key.parse::<u64>().is_ok_and(|n| n < 4_294_967_295)
}

/// Keys in JavaScript's order: integer-like ascending, then the rest in the order given.
fn js_order(keys: Vec<String>) -> Vec<String> {
    let (mut index, rest): (Vec<String>, Vec<String>) = keys.into_iter().partition(|k| is_index(k));
    index.sort_by_key(|k| k.parse::<u64>().unwrap_or(0));
    index.extend(rest);
    index
}

/// `Object.entries(v ?? {})`, in JavaScript's order over the map's (sorted) keys.
fn entries(v: Option<&Value>) -> Vec<(String, &Value)> {
    let Some(map) = v.and_then(Value::as_object) else {
        return Vec::new();
    };
    // The keys in the order the document wrote them, when it is known (`to_project_in_order`), else the map's.
    let written = WRITTEN.with(|w| {
        w.borrow()
            .get(&(map as *const Map<String, Value> as usize))
            .cloned()
    });
    let keys: Vec<String> = match written {
        Some(mut keys) => {
            keys.retain(|k| map.contains_key(k));
            keys.extend(
                map.keys()
                    .filter(|k| !keys.contains(k))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            keys
        }
        None => map.keys().cloned().collect(),
    };
    js_order(keys)
        .into_iter()
        .map(|k| {
            let value = &map[&k];
            (k, value)
        })
        .collect()
}

fn array(v: Option<&Value>) -> Vec<&Value> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

/// node's `path.join`: joined with `/`, `.` and `..` folded, slashes collapsed, a trailing slash kept.
pub fn node_join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        return ".".into();
    }
    let absolute = joined.starts_with('/');
    let trailing = joined.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for segment in joined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|s| *s != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut path = out.join("/");
    if absolute {
        path.insert(0, '/');
    }
    if path.is_empty() {
        path.push('.');
    }
    if trailing && !path.ends_with('/') {
        path.push('/');
    }
    path
}

// ---------------------------------------------------------------------------------------------------------------
// The document.
// ---------------------------------------------------------------------------------------------------------------

/// Whether a request body is a start document rather than a LocalPlan: it carries a `snapshot`.
pub fn is_start_document(value: &Value) -> bool {
    value.get("snapshot").is_some_and(Value::is_object)
}

fn strings(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|a| a.iter().all(|i| i.as_str().is_some_and(|s| !s.is_empty())))
}

fn string_map(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        m.values()
            .all(|i| i.as_str().is_some_and(|s| !s.is_empty()))
    })
}

/// What is refused before anything starts, every refusal at once and naming its field, a snapshot project with
/// no name included.
pub fn check_input(value: &Value) -> Result<(), PlanErrors> {
    let mut errors: Vec<PlanError> = Vec::new();
    let mut refuse = |field: &str, why: String| errors.push(PlanError::new(field, why));
    let Some(map) = value.as_object() else {
        return Err(PlanErrors(vec![PlanError::new(
            "",
            "it is not a JSON object",
        )]));
    };
    if map.get("version") != Some(&json!(1)) {
        refuse(
            "version",
            format!(
                "version is {}, not 1",
                map.get("version")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "undefined".into())
            ),
        );
    }
    let options = map.get("options").filter(|o| o.is_object());
    let snapshot = map.get("snapshot").filter(|o| o.is_object());
    if options.is_none() {
        refuse("options", "it has no options object".into());
    }
    if snapshot.is_none() {
        refuse("snapshot", "it has no snapshot object".into());
    }
    let names = snapshot
        .map(|snapshot| check_snapshot(snapshot, &mut refuse))
        .unwrap_or_default();
    if let Some(options) = options {
        check_slice(options, snapshot.is_some(), &names, &mut refuse);
        check_other_options(options, &mut refuse);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(PlanErrors(errors))
    }
}

/// The snapshot's own fields; returns the names of its services.
fn check_snapshot(snapshot: &Value, refuse: &mut dyn FnMut(&str, String)) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if snapshot.get("version") != Some(&json!(1)) {
        refuse("snapshot.version", "snapshot.version is not 1".into());
    }
    if nonempty(at(Some(snapshot), "project").and_then(|p| p.get("id"))).is_none() {
        refuse(
            "snapshot.project.id",
            "snapshot.project.id is missing".into(),
        );
    }
    if nonempty(at(Some(snapshot), "project").and_then(|p| p.get("name"))).is_none() {
        refuse(
            "snapshot.project.name",
            "snapshot.project.name is missing: the project's name is the stack's name".into(),
        );
    }
    if nonempty(at(Some(snapshot), "environment").and_then(|p| p.get("id"))).is_none() {
        refuse(
            "snapshot.environment.id",
            "snapshot.environment.id is missing".into(),
        );
    }
    match snapshot.get("services").and_then(Value::as_array) {
        Some(services)
            if services
                .iter()
                .all(|s| s.get("name").is_some_and(Value::is_string)) =>
        {
            names = services
                .iter()
                .filter_map(|s| text(s.get("name")))
                .collect();
            for (i, service) in services.iter().enumerate() {
                if !service.get("id").is_some_and(Value::is_string) {
                    refuse(
                        &format!("snapshot.services[{i}].id"),
                        "a service has no id".into(),
                    );
                }
            }
        }
        _ => refuse(
            "snapshot.services",
            "snapshot.services is not a list of services with names".into(),
        ),
    }
    names
}

/// The slice: each list a list of the snapshot's service names (when the snapshot is the truth and names some).
fn check_slice(
    options: &Value,
    snapshot_given: bool,
    names: &[String],
    refuse: &mut dyn FnMut(&str, String),
) {
    let slice = options.get("slice").filter(|s| s.is_object());
    match slice {
        // An empty workspace's start (no service yet, nothing to name) may say `only: []`.
        Some(slice)
            if slice.get("only").is_some_and(|o| {
                strings(o)
                    && (o.as_array().is_some_and(|only| !only.is_empty())
                        || (snapshot_given && names.is_empty()))
            }) =>
        {
            for key in ["tree", "attach", "without"] {
                if slice.get(key).is_some_and(|v| !strings(v)) {
                    refuse(
                        &format!("options.slice.{key}"),
                        format!("options.slice.{key} is not a list of names"),
                    );
                }
            }
            for key in ["mounts", "ownMounts", "images"] {
                if slice.get(key).is_some_and(|v| !string_map(v)) {
                    refuse(
                        &format!("options.slice.{key}"),
                        format!("options.slice.{key} is not a map of service to text"),
                    );
                }
            }
            for key in ["mounts", "ownMounts"] {
                // Sorted, so the refusals come in one order whatever the map's.
                let mut named = entries(slice.get(key));
                named.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, path) in named {
                    if !path.as_str().is_some_and(|p| p.starts_with('/')) {
                        refuse(
                            &format!("options.slice.{key}.{name}"),
                            format!("options.slice.{key}.{name} is not an absolute path"),
                        );
                    }
                }
            }
            // With the file's truth the slice names the Railway file's services, which the planner checks.
            if snapshot_given
                && !names.is_empty()
                && options.get("truth").and_then(Value::as_str) != Some("file")
            {
                for key in ["only", "tree", "attach", "without"] {
                    for name in array(slice.get(key)).into_iter().filter_map(Value::as_str) {
                        if !names.iter().any(|n| n == name) {
                            refuse(
                                &format!("options.slice.{key}"),
                                format!(
                                    "options.slice.{key} names {name}, which is not a service of the snapshot"
                                ),
                            );
                        }
                    }
                }
                for key in ["mounts", "ownMounts", "images"] {
                    let mut named = entries(slice.get(key));
                    named.sort_by(|a, b| a.0.cmp(&b.0));
                    for (name, _) in named {
                        if !names.contains(&name) {
                            refuse(
                                &format!("options.slice.{key}.{name}"),
                                format!(
                                    "options.slice.{key} names {name}, which is not a service of the snapshot"
                                ),
                            );
                        }
                    }
                }
            }
        }
        _ => refuse(
            "options.slice.only",
            "options.slice.only names no service".into(),
        ),
    }
}

/// The other options: each of the type it must be.
fn check_other_options(options: &Value, refuse: &mut dyn FnMut(&str, String)) {
    if options
        .get("truth")
        .is_some_and(|t| t != "environment" && t != "file")
    {
        refuse(
            "options.truth",
            "options.truth is neither environment nor file".into(),
        );
    }
    if options.get("publicDomains").is_some_and(|v| !string_map(v)) {
        refuse(
            "options.publicDomains",
            "options.publicDomains is not a map of service to domain".into(),
        );
    }
    if options.get("spareDomains").is_some_and(|v| {
        !v.as_array()
            .is_some_and(|a| a.iter().all(|d| d.as_str().is_some_and(|d| !d.is_empty())))
    }) {
        refuse(
            "options.spareDomains",
            "options.spareDomains is not a list of addresses (\"host@port\")".into(),
        );
    }
    if options
        .get("frameOrigins")
        .is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
    {
        refuse(
            "options.frameOrigins",
            "options.frameOrigins is not a list of origins".into(),
        );
    }
    if options.get("treeDirs").is_some_and(|v| !string_map(v)) {
        refuse(
            "options.treeDirs",
            "options.treeDirs is not a map of service to directory".into(),
        );
    }
    if options
        .get("environment")
        .is_some_and(|e| !e.as_str().is_some_and(|s| !s.is_empty()))
    {
        refuse(
            "options.environment",
            "options.environment is not a name".into(),
        );
    }
    if options
        .get("maxReplicas")
        .is_some_and(|m| !m.as_u64().is_some_and(|n| n >= 1))
    {
        refuse(
            "options.maxReplicas",
            "options.maxReplicas is not a whole number of at least 1".into(),
        );
    }
    if options
        .get("startTimeout")
        .is_some_and(|m| !m.as_f64().is_some_and(|n| n >= 0.0))
    {
        refuse(
            "options.startTimeout",
            "options.startTimeout is not a number of seconds".into(),
        );
    }
}

/// The document's options as `PlanOptions` (they are an `up`'s options already), read leniently: a field of the
/// wrong type was refused by [`check_input`].
pub fn document_options(document: &Value) -> PlanOptions {
    super::super::types::lenient::<PlanOptions>(document.get("options").unwrap_or(&Value::Null))
}

// ---------------------------------------------------------------------------------------------------------------
// readSnapshot: the facts, defaults filled in.
// ---------------------------------------------------------------------------------------------------------------

/// The document's `snapshot`, checked and with its defaults filled in: what is kept as `environment.json`.
pub fn read_snapshot(snapshot: &Value) -> Result<Value, String> {
    let ok = snapshot.get("version") == Some(&json!(1))
        && js::truthy(at(Some(snapshot), "project").and_then(|p| p.get("id")))
        && js::truthy(at(Some(snapshot), "environment").and_then(|p| p.get("id")))
        && snapshot.get("services").is_some_and(Value::is_array);
    if !ok {
        return Err("the snapshot is not an environment snapshot (expected version 1 with project, environment and services).".into());
    }
    let services: Vec<Value> = array(snapshot.get("services"))
        .into_iter()
        .map(|service| {
            let mut service = service.as_object().cloned().unwrap_or_default();
            for (key, default) in [
                ("config", json!({})),
                ("instance", json!({})),
                ("serviceDomains", json!([])),
                ("customDomains", json!([])),
                ("tcpProxies", json!([])),
                ("rendered", json!({})),
                ("sealed", json!([])),
            ] {
                if present(service.get(key)).is_none() {
                    service.insert(key.into(), default);
                }
            }
            Value::Object(service)
        })
        .collect();
    let or = |key: &str, default: Value| present(snapshot.get(key)).cloned().unwrap_or(default);
    Ok(json!({
        "version": 1,
        "fetchedAt": or("fetchedAt", json!("1970-01-01T00:00:00.000Z")),
        "endpoint": or("endpoint", json!("snapshot")),
        "project": snapshot["project"],
        "environment": snapshot["environment"],
        "services": services,
        "volumes": or("volumes", json!([])),
        "buckets": or("buckets", json!([])),
        "sharedVariables": or("sharedVariables", json!({})),
    }))
}

pub use super::local::{Front, PlanEnv, PlanInputs, plan_local};
pub use super::project::{
    BuildConfig, Deploy, Networking, Project, Resource, ResourceType, Source, VariableValue,
};

/// What a service's running deployment ran, as the start document says it (its commands always said).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeployedFacts {
    pub image: String,
    pub digest: Option<String>,
    pub deployment_id: Option<String>,
    pub start_command: Option<String>,
    pub pre_deploy_command: Option<Vec<String>>,
    pub mounts: Option<IndexMap<String, String>>,
    /// What that deployment's code came from (Deployment.meta's commitHash, commitMessage, branch, repo).
    pub git: GitFacts,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Converted {
    pub project: Project,
    pub deployed: BTreeMap<String, DeployedFacts>,
    pub credentials: BTreeMap<String, IndexMap<String, String>>,
    /// Name -> (value, secret).
    pub written: BTreeMap<String, IndexMap<String, (String, bool)>>,
    pub notes: Vec<Note>,
}

// ---------------------------------------------------------------------------------------------------------------
// toProject
// ---------------------------------------------------------------------------------------------------------------

static TEMPLATE_ONE: LazyLock<Regex> = LazyLock::new(|| compile(r"\$\{\{[^}]*\}\}"));
static SECRET_NAME_ENV: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?i)(PASS|SECRET|TOKEN|CREDENTIAL|PRIVATE|SIGNING|SALT|DSN|(^|_)(KEY|AUTH|JWT|COOKIE|SESSION)(_|$)|API_?KEY|ACCESS_?KEY)",
    )
});
static SECRET_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(sk|pk|rk)_(live|test)_|^gh[pousr]_|^github_pat_|^xox[abprs]-|^eyJ[A-Za-z0-9_-]{10,}\.|^-----BEGIN |^AKIA[0-9A-Z]{12}|^ya29\.|^glpat-|^npm_|^sk-[A-Za-z0-9]",
    )
});
static PLAIN_WORD: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)^(\d{1,9}|true|false|yes|no|on|off|null|none)$"));
static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)[a-z][a-z0-9+.-]*://[^/\s:@]*:([^@\s/]+)@"));
static RANDOM_RUN: LazyLock<Regex> = LazyLock::new(|| compile(r"^[A-Za-z0-9+/_=-]{24,}$"));
static KEBAB: LazyLock<Regex> = LazyLock::new(|| compile(r"^[a-z]+(-[a-z0-9]+)+$"));
static GENERATOR_BRACES: LazyLock<Regex> = LazyLock::new(|| compile(r"^\$\{\{\s*|\s*\}\}$"));
static FUNCTION_IMAGE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^ghcr\.io/railwayapp/function-"));

pub fn looks_secret(name: &str, value: &str) -> bool {
    if value.is_empty() || PLAIN_WORD.is_match(value) {
        return false;
    }
    if SECRET_PREFIX.is_match(value) {
        return true;
    }
    if let Some(caps) = USERINFO.captures(value)
        && !TEMPLATE_ONE.is_match(&caps[1])
    {
        return true;
    }
    if TEMPLATE_ONE.is_match(value) {
        return false;
    }
    if SECRET_NAME_ENV.is_match(name) {
        return true;
    }
    RANDOM_RUN.is_match(value)
        && value.bytes().any(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b.is_ascii_alphabetic())
        && !KEBAB.is_match(value)
}

static ENGINE_IMAGES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "postgres",
            compile(
                r"(?i)(^|/)(postgres|postgres-ssl|postgis|pgvector|timescaledb(-ha)?|postgresql)([:@]|$)",
            ),
        ),
        (
            "redis",
            compile(r"(?i)(^|/)(redis|redis-stack(-server)?|valkey|keydb|dragonfly)([:@]|$)"),
        ),
        (
            "mysql",
            compile(r"(?i)(^|/)(mysql|mariadb|mysql-server)([:@]|$)"),
        ),
        (
            "mongo",
            compile(r"(?i)(^|/)(mongo|mongodb|mongodb-community-server)([:@]|$)"),
        ),
    ]
});

fn engine_variables(engine: &str) -> &'static [&'static str] {
    match engine {
        "postgres" => &["POSTGRES_PASSWORD", "PGDATA", "PGPASSWORD"],
        "redis" => &["REDIS_PASSWORD", "REDISPASSWORD", "REDIS_URL"],
        "mysql" => &["MYSQL_ROOT_PASSWORD", "MYSQLPASSWORD"],
        "mongo" => &["MONGO_INITDB_ROOT_PASSWORD", "MONGOPASSWORD"],
        _ => &[],
    }
}

pub fn database_engine(
    image: Option<&str>,
    variable_names: &[String],
    has_volume: bool,
) -> Option<&'static str> {
    let image = image.filter(|i| !i.is_empty())?;
    let engine = ENGINE_IMAGES
        .iter()
        .find(|(_, pattern)| pattern.is_match(image))?
        .0;
    (has_volume
        || engine_variables(engine)
            .iter()
            .any(|n| variable_names.iter().any(|v| v == n)))
    .then_some(engine)
}

pub fn deployment_failed(status: Option<&str>) -> bool {
    matches!(status, Some("FAILED") | Some("CRASHED"))
}

pub fn deployment_said(deployment: &Value) -> String {
    match nonempty(deployment.get("commit")) {
        Some(commit) => {
            let message = nonempty(deployment.get("commitMessage"))
                .map(|m| {
                    format!(
                        " \"{}\"",
                        js::slice16(m.split('\n').next().unwrap_or(""), 72)
                    )
                })
                .unwrap_or_default();
            format!("commit {}{message}", js::slice16(&commit, 7))
        }
        None => format!(
            "deployment {} (no commit: not built from a repository)",
            js::slice16(&text(deployment.get("id")).unwrap_or_default(), 8)
        ),
    }
}

struct ConfigVariable {
    value: Option<String>,
    generator: Option<String>,
    default_value: Option<String>,
}

fn variable_of(entry: &Value) -> ConfigVariable {
    match entry {
        Value::String(s) => ConfigVariable {
            value: Some(s.clone()),
            generator: None,
            default_value: None,
        },
        Value::Object(_) => ConfigVariable {
            value: text(entry.get("value")),
            generator: text(entry.get("generator")),
            default_value: text(entry.get("defaultValue")),
        },
        _ => ConfigVariable {
            value: None,
            generator: None,
            default_value: None,
        },
    }
}

fn commands(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::String(s) if !s.is_empty() => Some(vec![s.clone()]),
        Value::Array(items) => {
            let list: Vec<String> = items
                .iter()
                .filter_map(|i| i.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .collect();
            (!list.is_empty()).then_some(list)
        }
        _ => None,
    }
}

thread_local! {
    /// While [`to_project_in_order`] runs on this thread: the order the document wrote each object's keys in, by the
    /// address of the object it became in the facts (which are not changed or moved meanwhile).
    static WRITTEN: std::cell::RefCell<HashMap<usize, Vec<String>>> = std::cell::RefCell::new(HashMap::new());
}

/// Each object of `facts` that `written` (the same document as sent, read in its own order) has at the same place,
/// with the keys in the order it wrote them.
fn written_order(facts: &Value, written: Option<&Json>, out: &mut HashMap<usize, Vec<String>>) {
    match facts {
        Value::Object(map) => {
            let mine = written.and_then(Json::as_object);
            if let Some(mine) = mine {
                out.insert(
                    map as *const Map<String, Value> as usize,
                    mine.keys().cloned().collect(),
                );
            }
            for (key, value) in map {
                written_order(value, mine.and_then(|m| m.get(key)), out);
            }
        }
        Value::Array(items) => {
            for (at, item) in items.iter().enumerate() {
                written_order(
                    item,
                    written.and_then(Json::as_array).and_then(|w| w.get(at)),
                    out,
                );
            }
        }
        _ => {}
    }
}

/// [`to_project`] reading every object of the facts in the order `snapshot` (the document's `snapshot`, as sent)
/// wrote it: a service's variables, domains, volumes and regions keep the order the environment gave them, whatever
/// serde_json's own maps do.
pub fn to_project_in_order(facts: &Value, snapshot: &Json) -> Converted {
    let mut order = HashMap::new();
    written_order(facts, Some(snapshot), &mut order);
    WRITTEN.with(|w| *w.borrow_mut() = order);
    let converted = to_project(facts);
    WRITTEN.with(|w| w.borrow_mut().clear());
    converted
}

/// A start document's environment facts (as [`read_snapshot`] returned them) as the planner's project, with what
/// each service last deployed, the credentials of its data, the values its variables were written with, and notes.
pub fn to_project(facts: &Value) -> Converted {
    let mut notes: Vec<Note> = Vec::new();
    let services = array(facts.get("services"));
    let volumes = array(facts.get("volumes"));
    let rewrites = Rewrites::of(&services);
    let mut resources: Vec<Resource> = Vec::new();
    let mut deployed: BTreeMap<String, DeployedFacts> = BTreeMap::new();
    let mut credentials: BTreeMap<String, IndexMap<String, String>> = BTreeMap::new();
    let mut written: BTreeMap<String, IndexMap<String, (String, bool)>> = BTreeMap::new();
    for service in &services {
        let name = text(service.get("name")).unwrap_or_default();
        let config = service.get("config");
        let mounts = service_mounts(service, &volumes);
        let deploy = deploy_of(config, service.get("instance"));
        let image = service_resource(
            service,
            &mounts,
            &deploy,
            &rewrites,
            &mut resources,
            &mut notes,
        );
        let running = present(service.get("deployed"));
        if let Some(running_image) = nonempty(at(running, "image")) {
            deployed.insert(
                name.clone(),
                deployed_facts(running, running_image, &deploy, &mounts),
            );
        } else if image.is_none() {
            notes.push(note(
                &name,
                nothing_deployed_said(running, present(service.get("latest"))),
            ));
        }
        if let Some(said) = failed_latest_said(running, present(service.get("latest"))) {
            notes.push(note(&name, said));
        }
        credentials.insert(
            name.clone(),
            entries(service.get("rendered"))
                .into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect(),
        );
        written.insert(name, written_values(at(config, "variables")));
    }
    for bucket in array(facts.get("buckets")) {
        let name = text(bucket.get("name")).unwrap_or_default();
        resources.push(Resource {
            address: format!("bucket.{name}"),
            kind_of: ResourceType::Bucket,
            name,
            ..Resource::default()
        });
    }
    let shared_variables =
        rewrites.translate("shared", facts.get("sharedVariables"), &[], &mut notes);
    Converted {
        project: Project {
            name: text(at(facts.get("project"), "name")).unwrap_or_default(),
            resources,
            shared_variables,
        },
        deployed,
        credentials,
        written,
        notes,
    }
}

fn note(subject: &str, message: impl Into<String>) -> Note {
    Note {
        subject: subject.into(),
        message: message.into(),
        preserve: None,
    }
}

/// Addresses the environment's own domains appear under (its TCP proxies, its public domains), turned back into the
/// references they stand for, so a fork's variables point at the fork, not at the live environment.
struct Rewrites(Vec<(String, String)>);

impl Rewrites {
    fn of(services: &[&Value]) -> Self {
        let mut rewrites: Vec<(String, String)> = Vec::new();
        for service in services {
            let name = text(service.get("name")).unwrap_or_default();
            for proxy in array(service.get("tcpProxies")) {
                rewrites.push((
                    format!(
                        "{}:{}",
                        text(proxy.get("domain")).unwrap_or_else(|| "undefined".into()),
                        js::string(proxy.get("proxyPort"))
                    ),
                    format!("${{{{{name}.RAILWAY_TCP_PROXY_DOMAIN}}}}:${{{{{name}.RAILWAY_TCP_PROXY_PORT}}}}"),
                ));
            }
            let networking = at(service.get("config"), "networking");
            let mut domains: Vec<String> = Vec::new();
            for domain in array(service.get("serviceDomains"))
                .into_iter()
                .chain(array(service.get("customDomains")))
            {
                domains.push(text(domain.get("domain")).unwrap_or_else(|| "undefined".into()));
            }
            for (domain, _) in entries(at(networking, "serviceDomains"))
                .into_iter()
                .chain(entries(at(networking, "customDomains")))
            {
                domains.push(domain);
            }
            let mut seen = HashSet::new();
            for domain in domains {
                if seen.insert(domain.clone()) {
                    rewrites.push((domain, format!("${{{{{name}.RAILWAY_PUBLIC_DOMAIN}}}}")));
                }
            }
        }
        // The longest address first, so a domain inside a longer one is not rewritten in its place.
        rewrites.sort_by_key(|rewrite| std::cmp::Reverse(js::len16(&rewrite.0)));
        Self(rewrites)
    }

    fn repoint(&self, owner: &str, name: &str, value: &str, notes: &mut Vec<Note>) -> String {
        let mut next = value.to_string();
        for (from, to) in &self.0 {
            if from.is_empty() || !next.contains(from.as_str()) {
                continue;
            }
            next = next.replace(from.as_str(), to);
            notes.push(note(owner, format!("{name} spells out {from}; read as {to} so it points at this fork, not the live environment")));
        }
        next
    }

    /// A service's (or the shared) variables: a sealed one with no value is `preserve()`; every other is the
    /// environment's literal, repointed, secret when it is generated or looks like one.
    fn translate(
        &self,
        owner: &str,
        variables: Option<&Value>,
        sealed: &[String],
        notes: &mut Vec<Note>,
    ) -> IndexMap<String, VariableValue> {
        let mut out: IndexMap<String, VariableValue> = IndexMap::new();
        for (name, entry) in entries(variables) {
            let config = variable_of(entry);
            if sealed.contains(&name) && config.value.as_deref().is_none_or(str::is_empty) {
                out.insert(name, VariableValue::Preserve);
                continue;
            }
            let written = config
                .value
                .clone()
                .or(config.default_value.clone())
                .unwrap_or_default();
            let value = self.repoint(owner, &name, &written, notes);
            let secret = (config.generator.as_deref().is_some_and(|g| !g.is_empty())
                && !TEMPLATE_ONE.is_match(&value))
                || looks_secret(&name, &value);
            let generator = config
                .generator
                .filter(|g| !g.is_empty())
                .map(|g| GENERATOR_BRACES.replace_all(&g, "").into_owned());
            out.insert(
                name,
                VariableValue::Literal {
                    value: Some(value),
                    default_value: None,
                    environment: true,
                    generator,
                    secret,
                },
            );
        }
        for name in sealed {
            if !out.contains_key(name) {
                out.insert(name.clone(), VariableValue::Preserve);
            }
        }
        out
    }
}

/// A service's volumes, (name, mount path): those its config mounts, then those attached to it by id.
fn service_mounts(service: &Value, volumes: &[&Value]) -> Vec<(String, String)> {
    let id = text(service.get("id")).unwrap_or_default();
    let volume_by_id = |id: &str| {
        volumes
            .iter()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(id))
            .copied()
    };
    let mut mounts: Vec<(String, String)> = Vec::new();
    for (volume_id, mount) in entries(at(service.get("config"), "volumeMounts")) {
        let volume = volume_by_id(&volume_id);
        let mount_path = text(coalesce(
            at(Some(mount), "mountPath"),
            volume.and_then(|v| v.get("mountPath")),
        ))
        .filter(|s| !s.is_empty());
        if let Some(mount_path) = mount_path {
            mounts.push((
                text(volume.and_then(|v| v.get("name"))).unwrap_or(volume_id),
                mount_path,
            ));
        }
    }
    for volume in volumes {
        let volume_name = text(volume.get("name")).unwrap_or_default();
        if volume.get("serviceId").and_then(Value::as_str) == Some(id.as_str())
            && !mounts.iter().any(|(n, _)| *n == volume_name)
        {
            mounts.push((
                volume_name,
                text(volume.get("mountPath")).unwrap_or_default(),
            ));
        }
    }
    mounts
}

/// How a service deploys: its config's deploy settings, each falling back to the service instance's.
fn deploy_of(config: Option<&Value>, instance: Option<&Value>) -> Deploy {
    let live = present(at(config, "deploy"));
    let pick = |key: &str| coalesce(at(live, key), at(instance, key));
    let said = |key: &str| js::truthy(pick(key)).then(|| text(pick(key))).flatten();
    let multi_region = js::truthy(at(live, "multiRegionConfig")).then(|| {
        entries(at(live, "multiRegionConfig"))
            .into_iter()
            .map(|(region, value)| (region, positive(at(Some(value), "numReplicas"))))
            .collect::<Vec<_>>()
    });
    Deploy {
        start_command: said("startCommand"),
        pre_deploy: commands(at(live, "preDeployCommand"))
            .or_else(|| commands(at(instance, "preDeployCommand"))),
        healthcheck_path: said("healthcheckPath"),
        healthcheck_timeout: positive(pick("healthcheckTimeout")),
        restart_policy_type: nonempty(pick("restartPolicyType")),
        restart_policy_max_retries: positive(pick("restartPolicyMaxRetries")),
        cron_schedule: said("cronSchedule"),
        num_replicas: if multi_region.is_some() {
            None
        } else {
            positive(pick("numReplicas"))
        },
        multi_region,
        sleep_application: js::truthy(pick("sleepApplication")),
    }
}

/// A service's domains (from its config, then those the environment has) and TCP proxies.
fn networking_of(service: &Value) -> Networking {
    let config = at(service.get("config"), "networking");
    let domains = |key: &str| {
        let mut found: IndexMap<String, Option<u64>> = IndexMap::new();
        for (domain, entry) in entries(at(config, key)) {
            found.insert(domain, positive(at(Some(entry), "port")));
        }
        for domain in array(service.get(key)) {
            let key = text(domain.get("domain")).unwrap_or_else(|| "undefined".into());
            if !found.contains_key(&key) {
                found.insert(key, positive(domain.get("targetPort")));
            }
        }
        found.into_iter().collect()
    };
    let mut tcp_keys: Vec<String> = entries(at(config, "tcpProxies"))
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    for proxy in array(service.get("tcpProxies")) {
        let key = js::string(proxy.get("applicationPort"));
        if !tcp_keys.contains(&key) {
            tcp_keys.push(key);
        }
    }
    Networking {
        service_domains: domains("serviceDomains"),
        custom_domains: domains("customDomains"),
        tcp_proxies: js_order(tcp_keys),
    }
}

/// The service as a resource of the project: a database when its image and variables say one, else an image, else
/// code built from a repository or the working tree. Returns the image it runs, if any.
fn service_resource(
    service: &Value,
    mounts: &[(String, String)],
    deploy: &Deploy,
    rewrites: &Rewrites,
    resources: &mut Vec<Resource>,
    notes: &mut Vec<Note>,
) -> Option<String> {
    let name = text(service.get("name")).unwrap_or_default();
    let config = service.get("config");
    let instance = service.get("instance");
    let source_of = |key: &str| {
        text(coalesce(
            at(at(config, "source"), key),
            at(at(instance, "source"), key),
        ))
        .filter(|s| !s.is_empty())
    };
    let image = source_of("image");
    let repo = source_of("repo");
    let variable_names: Vec<String> = entries(at(config, "variables"))
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let engine = database_engine(image.as_deref(), &variable_names, !mounts.is_empty());
    let sealed: Vec<String> = array(service.get("sealed"))
        .into_iter()
        .filter_map(|s| text(Some(s)))
        .collect();
    let common = Resource {
        address: format!("service.{name}"),
        kind_of: ResourceType::Service,
        name: name.clone(),
        deploy: (!deploy.is_empty()).then(|| deploy.clone()),
        networking: networking_of(service),
        variables: rewrites.translate(&name, at(config, "variables"), &sealed, notes),
        volume_mounts: mounts.iter().cloned().collect(),
        ..Resource::default()
    };
    let image_source = |image: &str| Source {
        kind: "image".into(),
        image: Some(image.to_string()),
        ..Default::default()
    };
    if let Some(engine) = engine {
        let image = image.clone().unwrap_or_default();
        if mounts.is_empty() {
            notes.push(note(&name, format!("runs {image} with no volume in the environment; its data here lasts as long as its container")));
        }
        resources.push(Resource {
            address: format!("database.{name}"),
            kind_of: ResourceType::Database,
            kind: Some("database".into()),
            engine: Some(engine.into()),
            image: Some(image.clone()),
            source: Some(image_source(&image)),
            ..common
        });
    } else if let Some(image) = &image {
        let is_function = FUNCTION_IMAGE.is_match(image);
        resources.push(Resource {
            kind: Some(if is_function { "function" } else { "image" }.into()),
            source: Some(image_source(image)),
            ..common
        });
    } else {
        let setting =
            |key: &str| nonempty(coalesce(at(at(config, "build"), key), at(instance, key)));
        let build = BuildConfig {
            builder: setting("builder"),
            build_command: setting("buildCommand"),
            dockerfile_path: setting("dockerfilePath"),
        };
        if let Some(builder) = build
            .builder
            .as_deref()
            .filter(|b| !["RAILPACK", "DOCKERFILE"].contains(b))
            && build.dockerfile_path.is_none()
        {
            notes.push(note(&name, format!("the environment builds it with {builder}; a build from the working tree here uses Railpack")));
        }
        let root_directory = nonempty(coalesce(
            at(at(config, "source"), "rootDirectory"),
            at(instance, "rootDirectory"),
        ));
        let source = match &repo {
            Some(repo) => Source {
                kind: "github".into(),
                repo: Some(repo.clone()),
                branch: nonempty(at(at(config, "source"), "branch"))
                    .or_else(|| nonempty(service.get("branch"))),
                root_directory,
                image: None,
            },
            None => Source {
                kind: "empty".into(),
                root_directory,
                ..Default::default()
            },
        };
        resources.push(Resource {
            kind: Some(if repo.is_some() { "github" } else { "empty" }.into()),
            source: Some(source),
            build: (build != BuildConfig::default()).then_some(build),
            ..common
        });
    }
    image
}

/// What the service's running deployment ran.
fn deployed_facts(
    running: Option<&Value>,
    image: String,
    deploy: &Deploy,
    mounts: &[(String, String)],
) -> DeployedFacts {
    DeployedFacts {
        image,
        digest: nonempty(at(running, "imageDigest")),
        deployment_id: text(at(running, "id")),
        start_command: deploy.start_command.clone(),
        pre_deploy_command: deploy.pre_deploy.clone(),
        mounts: (!mounts.is_empty()).then(|| mounts.iter().cloned().collect()),
        git: GitFacts {
            commit: nonempty(at(running, "commit")),
            author: None,
            branch: nonempty(at(running, "branch")),
            message: nonempty(at(running, "commitMessage")),
            repo: nonempty(at(running, "repo")),
        },
    }
}

/// Why a code service with no deployed image is built from the working tree.
fn nothing_deployed_said(running: Option<&Value>, latest: Option<&Value>) -> String {
    if running.is_some() {
        return "its running deployment does not name an image, so it is built from the working tree".to_string();
    }
    let said = latest
        .map(|l| {
            let commit = if js::truthy(l.get("commit")) {
                format!(", {}", deployment_said(l))
            } else {
                String::new()
            };
            format!(" (the latest is {}{commit})", js::string(l.get("status")))
        })
        .unwrap_or_default();
    format!(
        "has no successful deployment{said}, so there is no built image to run; it is built from the working tree"
    )
}

/// When the latest deployment failed and an older one runs: which, and how to reproduce the failure.
fn failed_latest_said(running: Option<&Value>, latest: Option<&Value>) -> Option<String> {
    let (running, latest) = (running?, latest?);
    if !deployment_failed(latest.get("status").and_then(Value::as_str)) {
        return None;
    }
    let when = nonempty(latest.get("createdAt"))
        .map(|c| format!(", {} UTC", js::slice16(&c, 16).replacen('T', " ", 1)))
        .unwrap_or_default();
    Some(format!(
        "its latest deployment {} ({}{when}, deployment {}); what runs is the one before it ({}). To reproduce the failure, start a sandbox from the failed deployment (railway_up target=\"sandbox\" deployment=\"failed\")",
        js::string(latest.get("status")),
        deployment_said(latest),
        js::string(latest.get("id")),
        deployment_said(running)
    ))
}

/// The values a service's variables were written with (not templates), and whether each looks like a secret.
fn written_values(variables: Option<&Value>) -> IndexMap<String, (String, bool)> {
    entries(variables)
        .into_iter()
        .filter_map(|(k, entry)| {
            let value = variable_of(entry).value?;
            (!value.is_empty() && !TEMPLATE_ONE.is_match(&value)).then(|| {
                let secret = looks_secret(&k, &value);
                (k, (value, secret))
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// mapTrees
// ---------------------------------------------------------------------------------------------------------------

pub const PROJECT_FILES: [&str; 21] = [
    "Dockerfile",
    "package.json",
    "bun.lock",
    "bun.lockb",
    "deno.json",
    "pyproject.toml",
    "requirements.txt",
    "Pipfile",
    "main.py",
    "app.py",
    "manage.py",
    "go.mod",
    "Cargo.toml",
    "Gemfile",
    "composer.json",
    "mix.exs",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "index.html",
    "Staticfile",
];
pub const TREE_PARENTS: [&str; 4] = ["apps", "services", "packages", "."];

fn project_file_in(directory: &str, env: &dyn PlanEnv) -> Option<&'static str> {
    let names: HashSet<String> = env.list(directory).into_iter().collect();
    PROJECT_FILES.iter().find(|n| names.contains(**n)).copied()
}

fn clean(directory: &str) -> String {
    static LEADING_DOT: LazyLock<Regex> = LazyLock::new(|| compile(r"^\./+"));
    static EDGE_SLASHES: LazyLock<Regex> = LazyLock::new(|| compile(r"^/+|/+$"));
    let a = LEADING_DOT.replace(directory, "");
    let b = EDGE_SLASHES.replace_all(&a, "");
    if b.is_empty() {
        ".".into()
    } else {
        b.into_owned()
    }
}

/// (directory, the project file that makes it one).
pub fn candidates_for(service: &str, root: &str, env: &dyn PlanEnv) -> Vec<(String, &'static str)> {
    let mut found = Vec::new();
    for parent in TREE_PARENTS {
        let base = if parent == "." {
            root.to_string()
        } else {
            node_join(&[root, parent])
        };
        for entry in env.list(&base) {
            if entry.to_lowercase() != service.to_lowercase() || entry.starts_with('.') {
                continue;
            }
            let directory = if parent == "." {
                entry.clone()
            } else {
                format!("{parent}/{entry}")
            };
            if !env.is_dir(&node_join(&[root, &directory])) {
                continue;
            }
            if let Some(because) = project_file_in(&node_join(&[root, &directory]), env) {
                found.push((directory, because));
            }
        }
    }
    found
}

/// With the environment deciding what runs and a Railway file in the workspace,
/// each service under edit (`tree`) that the file describes takes from the file where its code is and how it starts:
/// its kind, source and build, and the file's start and pre-deploy commands (the environment's own are dropped: they
/// start what the environment deployed). Everything else stays the environment's. `file` is the evaluated file's
/// `{ name, resources }`.
pub fn with_tree(live: &Project, file: Option<&Value>, tree: &[String]) -> Project {
    let Some(file) = file.filter(|_| !tree.is_empty()) else {
        return live.clone();
    };
    let described = crate::commands::sandbox_daemon::planlocal::project_of(&Json::from(file));
    let mut out = live.clone();
    for resource in &mut out.resources {
        if resource.kind_of != ResourceType::Service || !tree.contains(&resource.name) {
            continue;
        }
        let Some(local) = described
            .resources
            .iter()
            .find(|r| r.kind_of == ResourceType::Service && r.name == resource.name)
        else {
            continue;
        };
        resource.kind = local.kind.clone();
        resource.source = local.source.clone();
        resource.build = local.build.clone();
        let mut deploy = resource.deploy.clone().unwrap_or_default();
        deploy.start_command = local.deploy.as_ref().and_then(|d| d.start_command.clone());
        deploy.pre_deploy = local.deploy.as_ref().and_then(|d| d.pre_deploy.clone());
        resource.deploy = Some(deploy);
    }
    out
}

/// The services a Railway file describes, by name.
pub fn described_by(file: Option<&Value>) -> Vec<String> {
    file.and_then(|f| f.get("resources"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter(|r| r.get("type").and_then(Value::as_str).unwrap_or("service") == "service")
                .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Where each service under edit is built from in the checkout. The services the workspace's Railway file describes,
/// which [`with_tree`] has already taken from the file, are left as they are (a directory given for one is refused).
pub fn map_trees_described(
    project: &Project,
    root: &str,
    tree: &[String],
    described: &[String],
    given: &BTreeMap<String, String>,
    env: &dyn PlanEnv,
) -> Result<(Project, Vec<Note>), String> {
    let mut notes = Vec::new();
    if let Some(unknown) = given.keys().find(|name| !tree.contains(name)) {
        return Err(format!(
            "--tree {unknown}={} names a directory for {unknown}, which is not one of the --tree services.",
            given[unknown]
        ));
    }
    let mut resources = Vec::new();
    for resource in &project.resources {
        if resource.kind_of != ResourceType::Service
            || !tree.contains(&resource.name)
            || resource.kind.as_deref() == Some("function")
        {
            resources.push(resource.clone());
            continue;
        }
        let name = resource.name.clone();
        if described.contains(&name) {
            if let Some(dir) = given.get(&name) {
                return Err(format!(
                    "--tree {name}={dir}: the IaC file already says where {name}'s code is. Use --tree {name}."
                ));
            }
            resources.push(resource.clone());
            continue;
        }
        let image = resource
            .image
            .clone()
            .or_else(|| resource.source.as_ref().and_then(|s| s.image.clone()))
            .filter(|i| !i.is_empty());
        let repo = resource
            .source
            .as_ref()
            .filter(|s| s.kind == "github")
            .and_then(|s| s.repo.clone());
        let check = |directory: &str, origin: &str| -> Result<String, String> {
            let relative = clean(directory);
            if directory.starts_with('/') || relative.split('/').any(|s| s == "..") {
                return Err(format!(
                    "--tree {name}={directory}: give a directory inside {root}, relative to it."
                ));
            }
            if !env.is_dir(&node_join(&[root, &relative])) {
                return Err(format!(
                    "--tree {name}: {origin} {relative}, and there is no such directory in {root}. Say where its code is: --tree {name}=<directory>"
                ));
            }
            Ok(relative)
        };
        let settings = if image.is_some() {
            None
        } else {
            resource
                .source
                .as_ref()
                .and_then(|s| s.root_directory.clone())
                .filter(|s| !s.is_empty())
        };
        let (directory, how) = if let Some(dir) = given.get(&name).filter(|d| !d.is_empty()) {
            (check(dir, "you gave")?, "flag")
        } else if let Some(settings) = settings.filter(|s| clean(s) != ".") {
            (
                check(
                    &clean(&settings),
                    "the environment's root directory for it is",
                )?,
                "environment",
            )
        } else if image.is_none() && project_file_in(root, env).is_some() {
            (".".to_string(), "environment")
        } else {
            let candidates = candidates_for(&name, root, env);
            let why = match &image {
                Some(image) => format!(
                    "the environment runs {name} as the image {image}, so it records no root directory"
                ),
                None => format!("the environment records no root directory for {name}"),
            };
            if candidates.is_empty() {
                let parents = TREE_PARENTS
                    .iter()
                    .map(|p| {
                        if *p == "." {
                            "./".to_string()
                        } else {
                            format!("{p}/")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "--tree {name}: {why}, and no directory named {name} with a project file was found in {parents} under {root}.\nSay where its code is: --tree {name}=<directory>"
                ));
            }
            if candidates.len() > 1 {
                let mut lines = vec![format!(
                    "--tree {name}: {why}, and more than one directory here could be it:"
                )];
                lines.extend(candidates.iter().map(|(d, b)| format!("  {d}  (has {b})")));
                lines.push(format!(
                    "Choose one, for example: --tree {name}={}  (it is remembered)",
                    candidates[0].0
                ));
                return Err(lines.join("\n"));
            }
            let (directory, because) = candidates[0].clone();
            notes.push(Note { subject: name.clone(), message: format!("built from ./{directory}: {why}, and that is the only directory named {name} with a project file ({because}). --tree {name}=<directory> chooses another"), preserve: None });
            (directory, "inferred")
        };
        let shown = if directory == "." {
            String::new()
        } else {
            directory.clone()
        };
        if how == "environment" {
            let from = repo
                .as_ref()
                .map(|r| format!(" (it deploys from github.com/{r})"))
                .unwrap_or_default();
            notes.push(Note {
                subject: name.clone(),
                message: format!(
                    "built from ./{shown}: the environment's root directory for it{from}"
                ),
                preserve: None,
            });
        }
        if how == "flag" {
            notes.push(Note {
                subject: name.clone(),
                message: format!("built from ./{shown}: as given with --tree"),
                preserve: None,
            });
        }
        let source = Source {
            kind: "empty".into(),
            root_directory: (directory != ".").then(|| directory.clone()),
            ..Default::default()
        };
        let mut mapped = resource.clone();
        mapped.kind = Some("empty".into());
        mapped.source = Some(source);
        if let Some(image) = image {
            let mut deploy = resource.deploy.clone().unwrap_or_default();
            let start = deploy.start_command.take();
            let pre_deploy = deploy.pre_deploy.take();
            let mut dropped = Vec::new();
            if start.is_some() {
                dropped.push("start command");
            }
            if pre_deploy.as_ref().is_some_and(|p| !p.is_empty()) {
                dropped.push("pre-deploy command");
            }
            if !dropped.is_empty() {
                let many = dropped.len() > 1;
                notes.push(Note {
                    subject: name.clone(),
                    message: format!(
                        "the environment's {} belong{} to the image {image} and {} not used for the build from ./{directory}: it starts the way the builder finds there{}",
                        dropped.join(" and "),
                        if many { "" } else { "s" },
                        if many { "are" } else { "is" },
                        if pre_deploy.as_ref().is_some_and(|p| !p.is_empty()) { ", and no pre-deploy command runs" } else { "" }
                    ),
                    preserve: None,
                });
            }
            mapped.image = None;
            mapped.deploy = (!deploy.is_empty()).then_some(deploy);
        }
        resources.push(mapped);
    }
    Ok((
        Project {
            resources,
            ..project.clone()
        },
        notes,
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// Database recipes, run-as users, the variables production gives, generated secrets, `.railway/local.env`
// ---------------------------------------------------------------------------------------------------------------

pub enum RecipeVariable {
    Value(&'static str),
    Generator(String),
}

pub struct Recipe {
    pub port: u16,
    pub variables: Vec<(&'static str, RecipeVariable)>,
    pub healthcheck: &'static str,
    pub user: Option<&'static str>,
}

/// The variables, port, healthcheck and user of each database engine the engine knows.
pub fn database_recipe(engine: &str) -> Option<Recipe> {
    use RecipeVariable::{Generator, Value as V};
    let secret = || Generator(format!("secret(32, \"{LETTERS}\")"));
    Some(match engine {
        "postgres" => Recipe {
            port: 5432,
            variables: vec![
                ("PGDATA", V("/var/lib/postgresql/data/pgdata")),
                ("PGHOST", V("${{RAILWAY_PRIVATE_DOMAIN}}")),
                ("PGPORT", V("5432")),
                ("PGUSER", V("${{POSTGRES_USER}}")),
                ("PGDATABASE", V("${{POSTGRES_DB}}")),
                ("PGPASSWORD", V("${{POSTGRES_PASSWORD}}")),
                ("POSTGRES_DB", V("railway")),
                (
                    "DATABASE_URL",
                    V(
                        "postgresql://${{PGUSER}}:${{POSTGRES_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:5432/${{PGDATABASE}}",
                    ),
                ),
                ("POSTGRES_USER", V("postgres")),
                ("SSL_CERT_DAYS", V("820")),
                ("POSTGRES_PASSWORD", secret()),
                (
                    "DATABASE_PUBLIC_URL",
                    V(
                        "postgresql://${{PGUSER}}:${{POSTGRES_PASSWORD}}@${{RAILWAY_TCP_PROXY_DOMAIN}}:${{RAILWAY_TCP_PROXY_PORT}}/${{PGDATABASE}}",
                    ),
                ),
            ],
            healthcheck: r#"pg_isready -q -h 127.0.0.1 -p 5432 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#,
            user: None,
        },
        "redis" => Recipe {
            port: 6379,
            variables: vec![
                ("REDISHOST", V("${{RAILWAY_PRIVATE_DOMAIN}}")),
                ("REDISPORT", V("6379")),
                ("REDISUSER", V("default")),
                ("REDIS_PASSWORD", secret()),
                ("REDISPASSWORD", V("${{REDIS_PASSWORD}}")),
                (
                    "REDIS_URL",
                    V("redis://${{REDISUSER}}:${{REDIS_PASSWORD}}@${{REDISHOST}}:${{REDISPORT}}"),
                ),
                (
                    "REDIS_PUBLIC_URL",
                    V(
                        "redis://default:${{REDIS_PASSWORD}}@${{RAILWAY_TCP_PROXY_DOMAIN}}:${{RAILWAY_TCP_PROXY_PORT}}",
                    ),
                ),
            ],
            healthcheck: r#"redis-cli -a "$REDIS_PASSWORD" --no-auth-warning ping | grep -q PONG"#,
            user: Some("0:0"),
        },
        "mysql" => Recipe {
            port: 3306,
            variables: vec![
                ("MYSQLHOST", V("${{RAILWAY_PRIVATE_DOMAIN}}")),
                ("MYSQLPORT", V("3306")),
                ("MYSQLUSER", V("root")),
                ("MYSQL_ROOT_PASSWORD", secret()),
                ("MYSQLPASSWORD", V("${{MYSQL_ROOT_PASSWORD}}")),
                ("MYSQL_DATABASE", V("railway")),
                ("MYSQLDATABASE", V("${{MYSQL_DATABASE}}")),
                (
                    "MYSQL_URL",
                    V(
                        "mysql://${{MYSQLUSER}}:${{MYSQL_ROOT_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:3306/${{MYSQL_DATABASE}}",
                    ),
                ),
                (
                    "MYSQL_PUBLIC_URL",
                    V(
                        "mysql://${{MYSQLUSER}}:${{MYSQL_ROOT_PASSWORD}}@${{RAILWAY_TCP_PROXY_DOMAIN}}:${{RAILWAY_TCP_PROXY_PORT}}/${{MYSQL_DATABASE}}",
                    ),
                ),
            ],
            healthcheck: r#"mysqladmin ping -h 127.0.0.1 -uroot -p"$MYSQL_ROOT_PASSWORD" --silent"#,
            user: None,
        },
        "mongo" => Recipe {
            port: 27017,
            variables: vec![
                ("MONGOHOST", V("${{RAILWAY_PRIVATE_DOMAIN}}")),
                ("MONGOPORT", V("27017")),
                ("MONGO_INITDB_ROOT_USERNAME", V("mongo")),
                ("MONGO_INITDB_ROOT_PASSWORD", secret()),
                ("MONGOUSER", V("${{MONGO_INITDB_ROOT_USERNAME}}")),
                ("MONGOPASSWORD", V("${{MONGO_INITDB_ROOT_PASSWORD}}")),
                (
                    "MONGO_URL",
                    V(
                        "mongodb://${{MONGO_INITDB_ROOT_USERNAME}}:${{MONGO_INITDB_ROOT_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:27017",
                    ),
                ),
                (
                    "MONGO_PUBLIC_URL",
                    V(
                        "mongodb://${{MONGO_INITDB_ROOT_USERNAME}}:${{MONGO_INITDB_ROOT_PASSWORD}}@${{RAILWAY_TCP_PROXY_DOMAIN}}:${{RAILWAY_TCP_PROXY_PORT}}",
                    ),
                ),
            ],
            healthcheck: r#"mongosh --quiet --eval "db.adminCommand('ping').ok" | grep -q 1"#,
            user: None,
        },
        _ => return None,
    })
}

/// One of the two run-as variables of a service, as the plan has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAsVariable {
    Absent,
    /// Its value, resolved.
    Known(String),
    /// Set on Railway, but its value is not here (sealed or withheld with no local value, or a reference that
    /// does not resolve).
    Unknown,
}

/// The user a service's container runs as, as production picks it:
/// RAILWAY_RUN_AS_ROOT present with any value gives "0" and wins; else RAILWAY_RUN_UID read as JavaScript's
/// `parseInt(v, 10)` gives "<uid>"; else `fallback` (a database recipe's user), else the image's USER.
/// Ok((user, note)): `note` says why a RAILWAY_RUN_UID set on Railway is not followed here.
/// Err: the sentence a plan blocks the service with, where production fails its deploy.
pub fn container_user(
    as_root: &RunAsVariable,
    run_uid: &RunAsVariable,
    fallback: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let fallback = fallback.map(str::to_string);
    if *as_root != RunAsVariable::Absent {
        return Ok((Some("0".into()), None));
    }
    match run_uid {
        RunAsVariable::Absent => Ok((fallback, None)),
        RunAsVariable::Unknown => Ok((
            fallback,
            Some("RAILWAY_RUN_UID has no value here, so the container runs as its image's user, not the uid Railway runs it as".into()),
        )),
        RunAsVariable::Known(value) => match run_uid_of(false, Some(value))? {
            Some(uid) => Ok((Some(uid.to_string()), None)),
            None => Ok((fallback, None)),
        },
    }
}

/// runas.go `runUIDOf`: the uid podman runs a container as, or None for the image's USER.
pub fn run_uid_of(as_root: bool, run_uid: Option<&str>) -> Result<Option<u32>, String> {
    if as_root {
        return Ok(Some(0));
    }
    let Some(value) = run_uid else {
        return Ok(None);
    };
    let refused = || {
        Err(format!(
            "RAILWAY_RUN_UID is \"{value}\", which is not a valid uid: Railway fails this service's deploy. Set it to a uid from 0 to 2147483647, or remove it."
        ))
    };
    // JavaScript's parseInt(v, 10), as protobufjs's int32 writer sends it.
    let text = value.trim_start_matches(js_white_space);
    let negative = text.starts_with('-');
    let text = if negative || text.starts_with('+') {
        &text[1..]
    } else {
        text
    };
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    // Rounds as V8 does and gives infinity past f64; no digits is NaN, which keeps its 0.
    let mut number: f64 = text[..end].parse().unwrap_or(0.0);
    if negative
        && number != 0.0
        && (number.is_infinite() || number % 18_446_744_073_709_551_616.0 == 0.0)
    {
        return refused();
    }
    if negative {
        number = -number;
    }
    let uid = js_to_uint32(number) as i32;
    if uid < 0 {
        return refused();
    }
    Ok(Some(uid as u32))
}

/// JavaScript's white space and line terminators (what `parseInt` skips).
fn js_white_space(c: char) -> bool {
    matches!(
        c,
        '\t'..='\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// ECMAScript ToUint32.
fn js_to_uint32(number: f64) -> u32 {
    if !number.is_finite() {
        return 0;
    }
    let mut m = number.trunc() % 4_294_967_296.0;
    if m < 0.0 {
        m += 4_294_967_296.0;
    }
    m as u32
}

/// What a service's own settings say, where production lets a variable stand in for a setting that is not set (the
/// Dockerfile path, the healthcheck timeout).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetOnService {
    pub dockerfile_path: bool,
    pub healthcheck_timeout: bool,
}

/// RAILWAY_DOCKERFILE_PATH, as production folds it into the build (a Dockerfile path makes the builder DOCKERFILE):
/// with no Dockerfile path set on the
/// service, the variable's value (resolved, references read) is the Dockerfile the service is built from, by a
/// Dockerfile build, here and for the build its deployed image falls back to. Some(warning) where it is set on
/// Railway and the plan has no value for it.
pub fn follow_dockerfile_variable(
    service: &mut LocalService,
    variable: &RunAsVariable,
    set: SetOnService,
) -> Option<String> {
    if set.dockerfile_path || (service.build.is_none() && service.fallback.is_none()) {
        return None;
    }
    let path = match variable {
        RunAsVariable::Absent => return None,
        RunAsVariable::Unknown => {
            return Some("RAILWAY_DOCKERFILE_PATH has no value here, so it is built without it, not from the Dockerfile Railway builds it from".into());
        }
        RunAsVariable::Known(path) if path.is_empty() => "Dockerfile".to_string(),
        RunAsVariable::Known(path) => path.clone(),
    };
    // A Railpack build bakes the start command into its image; a Dockerfile build runs it as an override.
    let to_dockerfile = |build: &mut BuildSpec, start: &mut Option<String>| {
        if build.builder == Builder::Railpack && start.is_none() {
            *start = build.start_command.clone();
        }
        build.builder = Builder::Dockerfile;
        build.dockerfile = Some(path.clone());
    };
    if let Some(build) = service.build.as_mut() {
        to_dockerfile(build, &mut service.start);
    }
    if let Some(fallback) = service.fallback.as_mut() {
        to_dockerfile(&mut fallback.build, &mut fallback.start);
    }
    None
}

/// RAILWAY_HEALTHCHECK_TIMEOUT_SEC, as production folds it in (only with a healthcheck path; a value above 0, else
/// 300): with no timeout set on the service, the variable read as JavaScript's parseInt and sent as an int32 is the
/// healthcheck's timeout. Some(warning) where it is set on Railway and the plan has no value for it.
pub fn follow_healthcheck_timeout_variable(
    service: &mut LocalService,
    variable: &RunAsVariable,
    set: SetOnService,
) -> Option<String> {
    let check = service.healthcheck.as_mut().filter(|c| c.path.is_some())?;
    if set.healthcheck_timeout {
        return None;
    }
    match variable {
        RunAsVariable::Absent => None,
        RunAsVariable::Unknown => Some("RAILWAY_HEALTHCHECK_TIMEOUT_SEC has no value here, so its healthcheck waits 300 s, not the time Railway gives it".into()),
        RunAsVariable::Known(value) => {
            let seconds = js_parse_int(value).map_or(0, |n| js_to_uint32(n) as i32);
            check.timeout_sec = if seconds > 0 { seconds as u64 } else { 300 };
            None
        }
    }
}

/// RAILWAY_SHM_SIZE_BYTES set on Railway with no value here: /dev/shm is the default (compose.rs `shm_size_bytes`).
pub fn shm_variable_note(variable: &RunAsVariable) -> Option<String> {
    (*variable == RunAsVariable::Unknown).then(|| "RAILWAY_SHM_SIZE_BYTES has no value here, so /dev/shm is 64 MB, not the size Railway gives it".into())
}

/// JavaScript's `parseInt(v, 10)`: white space skipped, a sign, the digits that follow; None for NaN.
pub fn js_parse_int(value: &str) -> Option<f64> {
    let text = value.trim_start_matches(js_white_space);
    let negative = text.starts_with('-');
    let text = if negative || text.starts_with('+') {
        &text[1..]
    } else {
        text
    };
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let number: f64 = text[..end].parse().unwrap_or(f64::INFINITY);
    Some(if negative { -number } else { number })
}

/// The region a replica says it runs in (RAILWAY_REPLICA_REGION) when the service names none: production's
/// default region, where a sandbox runs too.
pub const DEFAULT_REGION: &str = "us-west2";

/// What the code a service runs came from, as a deployment's meta has it (commitHash, commitAuthor, branch,
/// commitMessage, repo).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitFacts {
    pub commit: Option<String>,
    pub author: Option<String>,
    pub branch: Option<String>,
    pub message: Option<String>,
    /// `owner/name`.
    pub repo: Option<String>,
}

/// The variables production sets from a deployment's git facts (the repository split into owner and name): for a
/// service deployed from a repository only; a fact that is missing gives no variable.
pub fn git_variables(facts: &GitFacts) -> Vec<(&'static str, String)> {
    let Some(repo) = facts.repo.as_deref().filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or_default().to_string();
    let name = parts.next().map(str::to_string);
    [
        ("RAILWAY_GIT_COMMIT_SHA", facts.commit.clone()),
        ("RAILWAY_GIT_AUTHOR", facts.author.clone()),
        ("RAILWAY_GIT_BRANCH", facts.branch.clone()),
        ("RAILWAY_GIT_COMMIT_MESSAGE", facts.message.clone()),
        ("RAILWAY_GIT_REPO_NAME", name),
        ("RAILWAY_GIT_REPO_OWNER", Some(owner)),
    ]
    .into_iter()
    .filter_map(|(variable, value)| value.map(|v| (variable, v)))
    .collect()
}

/// The legacy `RAILWAY_SERVICE_<NAME>_URL` every service is given for every service, named as production names it:
/// the first `-` made `_`, emoji ranges removed
/// (as JavaScript's UTF-16 regex sees them), every run of anything but `[A-Za-z0-9_+]` made `_`, upper-cased.
pub fn legacy_url_variable(service: &str) -> String {
    let first_dash = service.replacen('-', "_", 1);
    let kept: String = first_dash
        .chars()
        .filter(|c| {
            let code = *c as u32;
            let removed_bmp = (0x2700..=0x27bf).contains(&code)
                || (0xe000..=0xf8ff).contains(&code)
                || (0x2011..=0x26ff).contains(&code);
            let removed_astral =
                (0x1f000..=0x1f7ff).contains(&code) || (0x1f910..=0x1f9ff).contains(&code);
            !(removed_bmp || removed_astral)
        })
        .collect();
    let mut name = String::with_capacity(kept.len());
    let mut run = false;
    for c in kept.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '+' {
            name.push(c.to_ascii_uppercase());
            run = false;
        } else if !run {
            name.push('_');
            run = true;
        }
    }
    format!("RAILWAY_SERVICE_{name}_URL")
}

/// The checkout a service is built from, as git has it: what production's meta says of a deployment from a
/// repository, read from the code that actually runs here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutHead {
    pub commit: String,
    pub author: String,
    /// None on a detached HEAD.
    pub branch: Option<String>,
    pub message: String,
    /// `owner/name` of the `origin` remote, when it names one.
    pub origin: Option<String>,
}

/// `git -C <directory>`: HEAD's commit, author name, branch, full message, and the `origin` remote's repository.
/// None where it is not a git checkout with a commit. A plan is made often (each hold, each edit's apply): the answer
/// is kept for a checkout whose HEAD, branch tips and config are unchanged since it was read, so git runs once per
/// commit, not once per plan.
pub fn read_checkout_head(directory: &str) -> Option<CheckoutHead> {
    /// By checkout: the key it was read under (HEAD, branch tips, config), and what was read.
    type Kept = HashMap<String, (String, Option<CheckoutHead>)>;
    static KEPT: LazyLock<std::sync::Mutex<Kept>> = LazyLock::new(Default::default);
    let key = checkout_key(directory);
    if let Some(key) = &key {
        let kept = KEPT.lock_anyway();
        if let Some((at, head)) = kept.get(directory).filter(|(at, _)| at == key) {
            let _ = at;
            return head.clone();
        }
    }
    let head = read_checkout_head_now(directory);
    if let Some(key) = key {
        KEPT.lock_anyway()
            .insert(directory.to_string(), (key, head.clone()));
    }
    head
}

/// What a checkout's HEAD stands on, cheaply: `.git/HEAD`'s text, and the size and time of the ref it names, of
/// packed-refs and of config. None where `<directory>/.git` is not a directory (nothing kept then).
fn checkout_key(directory: &str) -> Option<String> {
    let git = Path::new(directory).join(".git");
    if !git.is_dir() {
        return None;
    }
    let head = std::fs::read_to_string(git.join("HEAD")).ok()?;
    let stamp = |path: PathBuf| {
        std::fs::metadata(&path)
            .map(|m| format!("{}:{:?}", m.len(), m.modified().ok()))
            .unwrap_or_default()
    };
    let named = head
        .trim()
        .strip_prefix("ref: ")
        .map(|r| stamp(git.join(r)))
        .unwrap_or_default();
    Some(format!(
        "{head}|{named}|{}|{}",
        stamp(git.join("packed-refs")),
        stamp(git.join("config"))
    ))
}

fn read_checkout_head_now(directory: &str) -> Option<CheckoutHead> {
    let git = |args: &[&str]| git_safe::read(Path::new(directory), args, super::local::GIT_LIMIT);
    // One call for the commit, its author, the branch HEAD points at (`HEAD -> <branch>` among the decorations) and
    // the message.
    let log = git(&[
        "log",
        "-1",
        "--no-show-signature",
        "--format=%H%x00%an%x00%D%x00%B",
    ])?;
    let mut parts = log.splitn(4, '\0');
    let commit = parts.next()?.trim().to_string();
    let author = parts.next()?.to_string();
    let branch = parts
        .next()?
        .split(", ")
        .find_map(|d| d.strip_prefix("HEAD -> "))
        .map(str::to_string)
        .filter(|b| !b.is_empty());
    let message = parts.next().unwrap_or_default().trim_end().to_string();
    if commit.is_empty() {
        return None;
    }
    let origin =
        git(&["config", "--get", "remote.origin.url"]).and_then(|url| repo_of_remote(url.trim()));
    Some(CheckoutHead {
        commit,
        author,
        branch,
        message,
        origin,
    })
}

/// `owner/name` of a remote URL (`https://github.com/owner/name(.git)`, `git@github.com:owner/name.git`).
pub fn repo_of_remote(url: &str) -> Option<String> {
    let path = url
        .strip_suffix(".git")
        .unwrap_or(url)
        .trim_end_matches('/');
    let path = match path.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => path.split_once(':')?.1,
    };
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    (parts.len() >= 2).then(|| format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]))
}

/// The image type production gives what a plan's service runs (startcommand.rs `ImageType::of`): its builder when
/// the plan builds it or runs the image that builder made (its fallback), a plain image otherwise.
pub fn image_type_of(service: &LocalService) -> ImageType {
    let name = |builder: Builder| match builder {
        Builder::Railpack => "railpack",
        Builder::Dockerfile => "dockerfile",
    };
    ImageType::of(
        service.build.as_ref().map(|b| name(b.builder)),
        service.fallback.as_ref().map(|f| name(f.build.builder)),
    )
}

/// What production makes of a service's start command and pre-deploy commands (startcommand.go `Parse`/`Argv`):
/// a warning where it runs one as words and runs less than it says or passes shell syntax as written, and the
/// sentence that blocks the service where one does not split (Railway fails the deploy).
/// Ok(warnings) or Err(the block). A Railpack build's start command is the build's (baked into the image).
pub fn command_notes(service: &LocalService) -> Result<Vec<String>, String> {
    let image_type = image_type_of(service);
    let mut said = Vec::new();
    let start = service
        .start
        .clone()
        .or_else(|| service.build.as_ref().and_then(|b| b.start_command.clone()))
        .filter(|s| !s.is_empty());
    if let Some(start) = start {
        said.extend(said_of("start command", &start, image_type)?);
    }
    if service.cron.is_none() {
        for command in service
            .pre_deploy
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
        {
            said.extend(said_of("pre-deploy command", command, image_type)?);
        }
    }
    Ok(said)
}

pub fn http_healthcheck(path: &str) -> String {
    let safe = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    [
        format!("u=\"http://127.0.0.1:${{PORT}}{safe}\""),
        "if command -v curl >/dev/null 2>&1; then curl -fsS -o /dev/null \"$u\"".to_string(),
        "elif command -v wget >/dev/null 2>&1; then wget -q -O /dev/null \"$u\"".to_string(),
        "elif command -v bun >/dev/null 2>&1; then bun -e 'const r=await fetch(process.argv[1]);process.exit(r.ok?0:1)' \"$u\"".to_string(),
        "elif command -v node >/dev/null 2>&1; then node -e 'fetch(process.argv[1]).then(r=>process.exit(r.ok?0:1),()=>process.exit(1))' \"$u\"".to_string(),
        "elif command -v python3 >/dev/null 2>&1; then python3 -c 'import sys,urllib.request;urllib.request.urlopen(sys.argv[1],timeout=4)' \"$u\"".to_string(),
        format!("elif command -v bash >/dev/null 2>&1; then bash -c 'exec 3<>/dev/tcp/127.0.0.1/'\"$PORT\"' && printf \"GET {safe} HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n\" >&3 && head -n1 <&3 | grep -q \" 2[0-9][0-9]\"'"),
        "else exit 0; fi".to_string(),
    ]
    .join("\n")
}

/// Railway's `secret(length, "alphabet")`, both optional.
pub fn parse_generator(generator: &str) -> Option<(usize, String)> {
    static GENERATOR: LazyLock<Regex> =
        LazyLock::new(|| compile(r#"secret\(\s*(\d+)?\s*(?:,\s*"((?:[^"\\]|\\.)*)")?\s*\)"#));
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| compile(r"\\(.)"));
    let caps = GENERATOR.captures(generator)?;
    let length = caps
        .get(1)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(32);
    let alphabet = caps
        .get(2)
        .map(|m| ESCAPE.replace_all(m.as_str(), "$1").into_owned())
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| ALPHANUMERIC.into());
    Some((length, alphabet))
}

/// `.railway/local.env`.
pub fn read_overrides(root: &Path) -> IndexMap<String, String> {
    let Ok(text) = std::fs::read_to_string(root.join(".railway").join("local.env")) else {
        return IndexMap::new();
    };
    let mut out = IndexMap::new();
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(eq) = trimmed.find('=').filter(|e| *e > 0) else {
            continue;
        };
        let mut value = trimmed[eq + 1..].trim().to_string();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = value[1..value.len() - 1].to_string();
        }
        out.insert(trimmed[..eq].trim().to_string(), value);
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// A start document's plan, and the options an `up` records.
// ---------------------------------------------------------------------------------------------------------------

/// What a start document comes to.
#[derive(Debug, Clone)]
pub struct Derived {
    pub plan: LocalPlan,
    /// The options `applied-up.json` keeps: the document's, with what an `up` adds (`fromEnvironment`, `truth`, and
    /// the defaults of `environment` and `maxReplicas`).
    pub options: PlanOptions,
    /// The facts as read (`environment.json`). Holds what the document holds, secrets of forked volumes included.
    pub facts: Value,
}

/// The plan's errors as the route says them: the field, and why.
fn refused(field: &str, message: impl Into<String>) -> PlanErrors {
    PlanErrors(vec![PlanError::new(field, message)])
}

/// The plan of a checked start document, read in its own order as well (`written`, the same document as sent, its
/// objects in the order it wrote them): the plan follows the document's order, not the order serde_json's maps keep.
/// `router_port` is the port the router binds (see [`StateEnv::router_port`]).
pub fn derive_plan_in_order(
    document: &Value,
    written: &Json,
    root: &str,
    router_port: u16,
    overrides: IndexMap<String, String>,
    start_snapshot: &str,
    env: &mut dyn PlanEnv,
) -> Result<Derived, PlanErrors> {
    check_input(document)?;
    let facts = read_snapshot(&document["snapshot"]).map_err(|e| refused("snapshot", e))?;
    let given = document_options(document);
    let slice = given.slice.clone().unwrap_or_default();
    let converted = to_project_in_order(&facts, &written["snapshot"]);
    let tree = slice.tree.clone().unwrap_or_default();
    let tree_dirs = given.tree_dirs.clone().unwrap_or_default();
    // 150 (`withTree`) and :164-171 (`mapTrees` with `described`): a service under edit that the workspace's
    // Railway file describes is built and started as the file says.
    // The file is evaluated whenever there is one, and one that does not evaluate stops the plan.
    let file = env
        .railway_file(root, given.environment.as_deref().unwrap_or("local"))
        .map_err(|e| refused("railwayFile", e))?;
    let live = with_tree(&converted.project, file.as_ref(), &tree);
    let described = described_by(file.as_ref());
    let (project, tree_notes) = if !tree.is_empty() || given.tree_dirs.is_some() {
        map_trees_described(&live, root, &tree, &described, &tree_dirs, env)
            .map_err(|e| refused("options.slice.tree", e))?
    } else {
        (converted.project.clone(), Vec::new())
    };
    let inputs = PlanInputs {
        root: root.into(),
        environment: given.environment.clone().unwrap_or_else(|| "local".into()),
        router_port,
        overrides,
        max_replicas: given.max_replicas.unwrap_or(2),
        instance: None,
        public_domains: given.public_domains.clone().filter(|p| !p.is_empty()),
        slice: slice.clone(),
        deployed: converted.deployed.clone(),
        credentials: converted.credentials.clone(),
        preserved: converted.written.clone(),
        front: Front::StartDocument,
    };
    let mut plan = plan_local(&project, &inputs, env).map_err(|e| refused("options.slice", e))?;
    if env.settle_ports() {
        plan = plan_local(&project, &inputs, env).map_err(|e| refused("options.slice", e))?;
    }
    let names: Vec<String> = plan.services.iter().map(|s| s.name.clone()).collect();
    let outside = super::host_paths_refused(&plan);
    if !outside.is_empty() {
        return Err(PlanErrors(outside));
    }
    plan.not_emulated.extend(
        converted
            .notes
            .iter()
            .chain(tree_notes.iter())
            .filter(|n| n.subject == "shared" || names.contains(&n.subject))
            .cloned(),
    );
    if let Some(origins) = given.frame_origins.clone().filter(|o| !o.is_empty()) {
        plan.router.frame_origins = Some(origins);
    }
    let options = PlanOptions {
        environment: Some(inputs.environment.clone()),
        max_replicas: Some(inputs.max_replicas),
        from_environment: Some(start_snapshot.into()),
        truth: Some(given.truth.unwrap_or(Truth::Environment)),
        file: None,
        ..given
    };
    Ok(Derived {
        plan,
        options,
        facts,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// The VM's machine: state.json's secrets and ports, the checkout, git.
// ---------------------------------------------------------------------------------------------------------------

/// Free on 0.0.0.0 and on 127.0.0.1. A refusal for lack of rights says nothing about the port.
pub fn port_free(port: u16) -> bool {
    ["0.0.0.0", "127.0.0.1"]
        .iter()
        .all(|host| match std::net::TcpListener::bind((*host, port)) {
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
        })
}

/// The machine for [`derive_plan_in_order`] in the VM. Reads `S/state.json` once; [`StateEnv::save`] writes back only the keys
/// a plan changes (`secrets`, `ports`, `environment`, `slice`, `publicDomains`, `startTimeout`, `frameOrigins`) over
/// the file as it is then, so what the compose/state package keeps there (`applied`, `images`) is left as it is.
pub struct StateEnv {
    pub state_dir: PathBuf,
    pub root: PathBuf,
    kept: Kept,
}

impl StateEnv {
    pub fn load(state_dir: &Path, root: &Path, running: HashSet<String>) -> Self {
        let state: Map<String, Value> = read_json(&state_dir.join(STATE_FILE)).unwrap_or_default();
        Self {
            state_dir: state_dir.into(),
            root: root.into(),
            kept: Kept::of(&state, running),
        }
    }

    /// The router's port, kept while it is usable, else the first free of [`ROUTER_PORTS`], then 28081 up.
    pub fn router_port(&mut self) -> Result<u16, String> {
        self.kept.router_port(&port_free)
    }

    /// Writes the state back: the keys a plan sets, over `state.json` as it is now. 0600, atomic.
    pub fn save(&self, options: &PlanOptions, facts: &Value) -> std::io::Result<()> {
        // One read-change-write of state.json at a time (plan.rs `StateDirLock`).
        let _held = super::StateDirLock::take(&self.state_dir);
        let mut state: Map<String, Value> =
            read_json(&self.state_dir.join(STATE_FILE)).unwrap_or_default();
        self.kept.write_into(&mut state);
        let same = state.get("environment").and_then(|e| e.get("environment"))
            == facts.get("environment").and_then(|e| e.get("id"));
        if !same {
            state.remove("images");
        }
        state.insert(
            "environment".into(),
            json!({
                "project": facts["project"]["id"],
                "environment": facts["environment"]["id"],
                "projectName": facts["project"].get("name").cloned().unwrap_or(Value::Null),
                "environmentName": facts["environment"].get("name").cloned().unwrap_or(Value::Null),
                "truth": "environment",
                "endpoint": facts["endpoint"],
                "fetchedAt": facts["fetchedAt"],
            }),
        );
        match options.slice.as_ref().filter(|s| **s != Slice::default()) {
            Some(slice) => state.insert(
                "slice".into(),
                serde_json::to_value(slice).unwrap_or(Value::Null),
            ),
            None => state.remove("slice"),
        };
        if let Some(domains) = &options.public_domains {
            state.insert(
                "publicDomains".into(),
                serde_json::to_value(domains).unwrap_or(Value::Null),
            );
        }
        if let Some(seconds) = options.start_timeout {
            if seconds > 0 {
                state.insert("startTimeout".into(), json!(seconds))
            } else {
                state.remove("startTimeout")
            };
        }
        if let Some(origins) = &options.frame_origins {
            if origins.is_empty() {
                state.remove("frameOrigins")
            } else {
                state.insert("frameOrigins".into(), json!(origins))
            };
        }
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(state)).unwrap_or_else(|_| "{}".into())
        );
        write_private_atomic(&self.state_dir, STATE_FILE, &text)
    }
}

impl PlanEnv for StateEnv {
    fn checkout_head(&self, directory: &str) -> Option<CheckoutHead> {
        read_checkout_head(directory)
    }
    fn railway_file(&self, root: &str, environment: &str) -> Result<Option<Value>, String> {
        let root = Path::new(root);
        let here = crate::commands::sandbox_daemon::planlocal::CONFIG_FILES
            .iter()
            .any(|name| root.join(".railway").join(name).is_file());
        if !here {
            return Ok(None);
        }
        match crate::commands::sandbox_daemon::planlocal::evaluate_railway_file(root, environment) {
            Ok(file) => Ok(Some(file.to_value())),
            // 148: "Could not evaluate <file>:" then what the evaluation said.
            Err(error) => {
                let cause: Vec<String> = error.chain().skip(1).map(|c| c.to_string()).collect();
                Err(if cause.is_empty() {
                    error.to_string()
                } else {
                    format!("{error}:\n{}", cause.join("\n"))
                })
            }
        }
    }
    fn host_port(&mut self, key: &str, internal: u16) -> u16 {
        self.kept.host_port(key, internal)
    }

    fn secret(&mut self, key: &str, length: usize, alphabet: &str) -> String {
        self.kept.secret(key, length, alphabet)
    }

    fn resolve_repo(&self, repo: &str) -> (String, bool) {
        super::local::resolve_repo(repo, &self.root, &self.state_dir)
    }

    fn settle_ports(&mut self) -> bool {
        self.kept.settle_ports(&port_free)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The fixtures' machine: fixed answers and a file system in memory.
    pub(crate) struct FakeEnv {
        pub(crate) fs: BTreeMap<&'static str, Vec<&'static str>>,
        pub(crate) head: Option<CheckoutHead>,
    }

    impl FakeEnv {
        fn new() -> Self {
            let fs = BTreeMap::from([
                ("/project", vec!["apps", "package.json"]),
                ("/project/apps", vec!["api", "web", "worker"]),
                ("/project/apps/api", vec!["package.json"]),
                ("/project/apps/web", vec!["package.json"]),
                ("/project/apps/worker", vec!["main.py"]),
            ]);
            Self { fs, head: None }
        }
    }

    impl PlanEnv for FakeEnv {
        fn host_port(&mut self, _key: &str, internal: u16) -> u16 {
            internal
        }
        fn secret(&mut self, key: &str, _length: usize, _alphabet: &str) -> String {
            format!("generated-{key}")
        }
        fn resolve_repo(&self, repo: &str) -> (String, bool) {
            (format!("/clones/{repo}"), true)
        }
        fn holds_data(&self, _directory: &str) -> bool {
            true
        }
        fn exists(&self, path: &str) -> bool {
            self.fs.contains_key(path)
                || self
                    .fs
                    .iter()
                    .any(|(dir, names)| names.iter().any(|n| format!("{dir}/{n}") == path))
        }
        fn list(&self, directory: &str) -> Vec<String> {
            self.fs
                .get(directory)
                .map(|n| n.iter().map(|s| s.to_string()).collect())
                .unwrap_or_default()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.fs.contains_key(path)
        }
        fn checkout_head(&self, _directory: &str) -> Option<CheckoutHead> {
            self.head.clone()
        }
    }

    pub(crate) const SNAPSHOTS: &[(&str, &str)] = &[
        (
            "launchpad-api-tree",
            include_str!("../plan_fixtures/snapshots/launchpad-api-tree.json"),
        ),
        (
            "launchpad-api-deployed",
            include_str!("../plan_fixtures/snapshots/launchpad-api-deployed.json"),
        ),
        (
            "launchpad-web-worker",
            include_str!("../plan_fixtures/snapshots/launchpad-web-worker.json"),
        ),
        (
            "launchpad-cron",
            include_str!("../plan_fixtures/snapshots/launchpad-cron.json"),
        ),
        // Replicas under, over and across regions; a volume holds one.
        (
            "launchpad-replicas",
            include_str!("../plan_fixtures/snapshots/launchpad-replicas.json"),
        ),
        // A cron from a repository (in the tree, asking 3 replicas) and from an
        // image, a function with no cron, a function on a cron.
        (
            "launchpad-jobs",
            include_str!("../plan_fixtures/snapshots/launchpad-jobs.json"),
        ),
    ];

    /// A start document given as text, planned in the order it is written.
    pub(crate) fn derive_written(text: &str) -> Result<Derived, PlanErrors> {
        let document: Value = serde_json::from_str(text).unwrap();
        derive_plan_in_order(
            &document,
            &Json::parse(text).unwrap(),
            "/project",
            80,
            IndexMap::new(),
            "/project/.railway/local/start.environment.json",
            &mut FakeEnv::new(),
        )
    }

    pub(crate) fn derive(document: &Value) -> Result<Derived, PlanErrors> {
        derive_plan_in_order(
            document,
            &Json::from(document),
            "/project",
            80,
            IndexMap::new(),
            "/project/.railway/local/start.environment.json",
            &mut FakeEnv::new(),
        )
    }

    /// What each start document (the client's format) plans, as facts (plan/facts.rs): the first in full, the
    /// others as what they change from it. Every plan validates.
    #[test]
    pub(crate) fn every_start_document_plans_its_facts() {
        let plan_of = |document: &str| {
            let derived = derive_written(document).unwrap();
            assert!(super::super::validate(&derived.plan).is_empty());
            serde_json::to_value(&derived.plan).unwrap()
        };
        let base = plan_of(SNAPSHOTS[0].1);
        assert_eq!(START_FACTS.len(), SNAPSHOTS.len());
        for ((name, document), (named, want)) in SNAPSHOTS.iter().zip(START_FACTS) {
            assert_eq!(name, named);
            let plan = plan_of(document);
            let got = if *name == SNAPSHOTS[0].0 {
                super::super::facts::of(&plan)
            } else {
                super::super::facts::delta(&base, &plan)
            };
            let want: Vec<&str> = want
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            assert_eq!(got, want, "{name}");
        }
    }

    const START_FACTS: &[(&str, &str)] = &[
        (
            "launchpad-api-tree",
            r#"
    service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    env api DATABASE_URL= (environment db.DATABASE_URL)
    env api HELLO_URL=http://hello.railway.internal:3000 (environment hello.RAILWAY_PRIVATE_DOMAIN, hello.PORT)
    env api LEGACY_DB= (missing)
    env api LOG_LEVEL=info (environment)
    env api PAYMENTS_API_KEY= (missing)
    env api REDIS_URL= (environment cache.REDIS_URL)
    env api REGION=us-west1 (environment shared.REGION)
    env api SESSION_SECRET= (missing)
    env api STRIPE_SECRET_KEY= (missing)
    env api WEB_ORIGIN=http://web.launchpad-prod.localhost (environment web.RAILWAY_PUBLIC_DOMAIN)
    service cache: database image redis:8.2.1 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache-volume:/data] pre=0 cron=-
    env cache REDISPORT=6379 (environment the mounted data's own)
    env cache REDISUSER=default (environment the mounted data's own)
    env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    env cache REDIS_URL= (missing)
    env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    service db: database image ghcr.io/railwayapp-templates/postgres-ssl@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa port=5432 replicas=1/1 restart=on-failure public=- depends=[] volumes=[db-volume:/var/lib/postgresql/data] pre=0 cron=-
    env db DATABASE_URL= (missing)
    env db PGDATA=/var/lib/postgresql/data/pgdata (environment the mounted data's own)
    env db POSTGRES_DB=railway (environment the mounted data's own)
    env db POSTGRES_PASSWORD=pgSENTINELaaaaaaaaaaaaaaaaaaaaaa01 (environment the mounted data's own)
    env db POSTGRES_USER=postgres (environment the mounted data's own)
    env db database: DATABASE_PUBLIC_URL,PGDATABASE,PGHOST,PGPASSWORD,PGPORT,PGUSER,SSL_CERT_DAYS
    router 80
    route api.launchpad-prod.localhost -> api:8080 listen=80 external=false
    route storage.launchpad-prod.localhost -> railway-storage:7070 listen=80 external=false
    off heartbeat
    off hello
    off web
    off worker
    bucket uploads
    not emulated public URLs
    not emulated api
    not emulated api
    warning api
    warning api
    warning api
    warning api
    warning cache
    warning db
    warning api
    warning api
    off ref api -> web [WEB_ORIGIN]
    off ref api -> hello [HELLO_URL]
    storage port=7070
    "#,
        ),
        (
            "launchpad-api-deployed",
            r#"
    - service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    - env cache REDISPORT=6379 (environment the mounted data's own)
    - env cache REDISUSER=default (environment the mounted data's own)
    - env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    - env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    - env db PGDATA=/var/lib/postgresql/data/pgdata (environment the mounted data's own)
    - env db POSTGRES_DB=railway (environment the mounted data's own)
    - env db POSTGRES_PASSWORD=pgSENTINELaaaaaaaaaaaaaaaaaaaaaa01 (environment the mounted data's own)
    - env db POSTGRES_USER=postgres (environment the mounted data's own)
    - route api.launchpad-prod.localhost -> api:8080 listen=80 external=false
    + service api: code image registry.railway.internal/4e445fcc@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa port=8080 replicas=1/1 restart=on-failure:10 public=https://api-abc.sandbox.example depends=[db,cache] volumes=[] pre=1 cron=-
    + env cache REDISUSER=default (environment)
    + env cache REDIS_PASSWORD= (missing)
    + env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDIS_PUBLIC_URL
    + env db PGDATA=/var/lib/postgresql/data/pgdata (environment)
    + env db POSTGRES_DB=railway (environment)
    + env db POSTGRES_PASSWORD= (missing)
    + env db POSTGRES_USER=postgres (environment)
    + route api-abc.sandbox.example -> api:8080 listen=80 external=true
    + volume cache-volume
    + attached hello
    + warning hello
    "#,
        ),
        (
            "launchpad-web-worker",
            r#"
    - service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    - env api DATABASE_URL= (environment db.DATABASE_URL)
    - env api HELLO_URL=http://hello.railway.internal:3000 (environment hello.RAILWAY_PRIVATE_DOMAIN, hello.PORT)
    - env api LEGACY_DB= (missing)
    - env api LOG_LEVEL=info (environment)
    - env api PAYMENTS_API_KEY= (missing)
    - env api REDIS_URL= (environment cache.REDIS_URL)
    - env api REGION=us-west1 (environment shared.REGION)
    - env api SESSION_SECRET= (missing)
    - env api STRIPE_SECRET_KEY= (missing)
    - env api WEB_ORIGIN=http://web.launchpad-prod.localhost (environment web.RAILWAY_PUBLIC_DOMAIN)
    - service cache: database image redis:8.2.1 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache-volume:/data] pre=0 cron=-
    - env cache REDISPORT=6379 (environment the mounted data's own)
    - env cache REDISUSER=default (environment the mounted data's own)
    - env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    - env cache REDIS_URL= (missing)
    - env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    - env db PGDATA=/var/lib/postgresql/data/pgdata (environment the mounted data's own)
    - env db POSTGRES_DB=railway (environment the mounted data's own)
    - env db POSTGRES_PASSWORD=pgSENTINELaaaaaaaaaaaaaaaaaaaaaa01 (environment the mounted data's own)
    - env db POSTGRES_USER=postgres (environment the mounted data's own)
    - route api.launchpad-prod.localhost -> api:8080 listen=80 external=false
    - off web
    - off worker
    - not emulated api
    - not emulated api
    - off ref api -> web [WEB_ORIGIN]
    - off ref api -> hello [HELLO_URL]
    + env db PGDATA=/var/lib/postgresql/data/pgdata (environment)
    + env db POSTGRES_DB=railway (environment)
    + env db POSTGRES_PASSWORD= (missing)
    + env db POSTGRES_USER=postgres (environment)
    + service web: code build /project/apps/web start=node server.js port=3000 replicas=1/1 restart=on-failure public=http://web.launchpad-prod.localhost depends=[] volumes=[] pre=0 cron=-
    + env web API_URL=http://api.launchpad-prod.localhost (environment api.RAILWAY_PUBLIC_DOMAIN)
    + service worker: code image registry.example/worker:abc port=8080 replicas=1/1 restart=on-failure public=- depends=[db] volumes=[worker-journal:/data] pre=0 cron=-
    + env worker DATABASE_URL= (environment db.DATABASE_URL)
    + env worker REDIS_URL= (environment cache.REDIS_URL)
    + route web.launchpad-prod.localhost -> web:3000 listen=80 external=false
    + volume db-volume
    + volume worker-journal
    + off api
    + off cache
    + not emulated web
    + not emulated worker
    + not emulated web
    + warning web
    + warning worker
    + off ref web -> api [API_URL]
    + off ref worker -> cache [REDIS_URL]
    "#,
        ),
        (
            "launchpad-cron",
            r#"
    - service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    - env cache REDISPORT=6379 (environment the mounted data's own)
    - env cache REDISUSER=default (environment the mounted data's own)
    - env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    - env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    - off heartbeat
    + service api: code image registry.railway.internal/4e445fcc@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    + env cache REDISUSER=default (environment)
    + env cache REDIS_PASSWORD= (missing)
    + env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDIS_PUBLIC_URL
    + service heartbeat: function image ghcr.io/railwayapp/function-bun:1.3.0 port=3000 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=*/5 * * * *
    + env heartbeat DATABASE_URL= (environment db.DATABASE_URL)
    + volume cache-volume
    "#,
        ),
        (
            "launchpad-replicas",
            r#"
    - service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    - env cache REDISPORT=6379 (environment the mounted data's own)
    - env cache REDISUSER=default (environment the mounted data's own)
    - env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    - env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    - off hello
    - off web
    - off worker
    - off ref api -> web [WEB_ORIGIN]
    - off ref api -> hello [HELLO_URL]
    + service api: code image registry.railway.internal/4e445fcc@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa port=8080 replicas=2/2 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    + env cache REDISUSER=default (environment)
    + env cache REDIS_PASSWORD= (missing)
    + env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDIS_PUBLIC_URL
    + service hello: function image ghcr.io/railwayapp/function-bun:1.3.0 port=3000 replicas=3/3 restart=on-failure public=http://hello.launchpad-prod.localhost depends=[] volumes=[] pre=0 cron=-
    + service web: code build /clones/acme/launchpad/apps/web start=node server.js port=3000 replicas=3/5 restart=on-failure public=http://web.launchpad-prod.localhost depends=[] volumes=[] pre=0 cron=-
    + env web API_URL=http://api.launchpad-prod.localhost (environment api.RAILWAY_PUBLIC_DOMAIN)
    + service worker: code build /clones/acme/launchpad/apps/worker start=python main.py port=8080 replicas=1/4 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
    + env worker DATABASE_URL= (environment db.DATABASE_URL)
    + env worker REDIS_URL= (environment cache.REDIS_URL)
    + route hello.launchpad-prod.localhost -> hello:3000 listen=80 external=false
    + route web.launchpad-prod.localhost -> web:3000 listen=80 external=false
    + volume cache-volume
    + volume worker-journal
    + not emulated hello
    + not emulated web
    + not emulated worker
    + not emulated web
    + not emulated worker
    "#,
        ),
        (
            "launchpad-jobs",
            r#"
    - service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=1/1 restart=on-failure:10 public=http://api.launchpad-prod.localhost depends=[db,cache] volumes=[] pre=1 cron=-
    - env api DATABASE_URL= (environment db.DATABASE_URL)
    - env api HELLO_URL=http://hello.railway.internal:3000 (environment hello.RAILWAY_PRIVATE_DOMAIN, hello.PORT)
    - env api LEGACY_DB= (missing)
    - env api LOG_LEVEL=info (environment)
    - env api PAYMENTS_API_KEY= (missing)
    - env api REDIS_URL= (environment cache.REDIS_URL)
    - env api REGION=us-west1 (environment shared.REGION)
    - env api SESSION_SECRET= (missing)
    - env api STRIPE_SECRET_KEY= (missing)
    - env api WEB_ORIGIN=http://web.launchpad-prod.localhost (environment web.RAILWAY_PUBLIC_DOMAIN)
    - env cache REDISPORT=6379 (environment the mounted data's own)
    - env cache REDISUSER=default (environment the mounted data's own)
    - env cache REDIS_PASSWORD=rdSENTINELbbbbbbbbbbbbbbbbbbbbbb02 (environment the mounted data's own)
    - env cache database: REDISHOST,REDISPASSWORD,REDIS_PUBLIC_URL
    - route api.launchpad-prod.localhost -> api:8080 listen=80 external=false
    - off heartbeat
    - off hello
    - off worker
    - not emulated api
    - not emulated api
    - off ref api -> web [WEB_ORIGIN]
    - off ref api -> hello [HELLO_URL]
    + env cache REDISUSER=default (environment)
    + env cache REDIS_PASSWORD= (missing)
    + env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDIS_PUBLIC_URL
    + service heartbeat: function image ghcr.io/railwayapp/function-bun:1.3.0 port=3000 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=*/5 * * * *
    + env heartbeat DATABASE_URL= (environment db.DATABASE_URL)
    + service hello: function image ghcr.io/railwayapp/function-bun:1.3.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad-prod.localhost depends=[] volumes=[] pre=0 cron=-
    + service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/3 restart=no public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=0 * * * *
    + env worker DATABASE_URL= (environment db.DATABASE_URL)
    + env worker REDIS_URL= (environment cache.REDIS_URL)
    + service report: image image ghcr.io/acme/report:1.4.0 port=8080 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=30 6 * * 1-5
    + env report DATABASE_URL= (environment db.DATABASE_URL)
    + route hello.launchpad-prod.localhost -> hello:3000 listen=80 external=false
    + volume cache-volume
    + volume worker-journal
    + off api
    + not emulated worker
    + not emulated worker
    + not emulated worker
    "#,
        ),
    ];

    #[test]
    pub(crate) fn the_golden_document_derives_what_the_live_run_found() {
        let document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        let derived = derive(&document).unwrap();
        let plan = &derived.plan;
        let names: Vec<&str> = plan.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "cache", "db"]);
        assert_eq!(plan.off, ["heartbeat", "hello", "web", "worker"]);
        let db = plan.service_by_name("db").unwrap();
        assert_eq!(
            db.env["POSTGRES_PASSWORD"].origin,
            Origin::Environment,
            "a forked volume keeps the password it was made with"
        );
        assert_eq!(db.volumes[0].host_path.as_deref(), Some("/data/db"));
        let cache = plan.service_by_name("cache").unwrap();
        assert_eq!(cache.env["REDIS_PASSWORD"].origin, Origin::Environment);
        let api = plan.service_by_name("api").unwrap();
        assert_eq!(api.tree, Some(true));
        assert_eq!(api.build.as_ref().unwrap().context, "/project/apps/api");
        let missing: Vec<&str> = api
            .env
            .iter()
            .filter(|(_, v)| v.origin == Origin::Missing)
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(
            missing,
            [
                "LEGACY_DB",
                "PAYMENTS_API_KEY",
                "SESSION_SECRET",
                "STRIPE_SECRET_KEY"
            ]
        );
        assert!(plan.blocked.is_none());
        // The options applied-up.json keeps: the document's, with what an `up` adds.
        assert_eq!(derived.options.environment.as_deref(), Some("production"));
        assert_eq!(derived.options.truth, Some(Truth::Environment));
        assert_eq!(derived.options.max_replicas, Some(2));
        assert_eq!(
            derived.options.from_environment.as_deref(),
            Some("/project/.railway/local/start.environment.json")
        );
    }

    #[test]
    pub(crate) fn check_input_names_every_field_it_refuses() {
        let bad = json!({ "version": 2, "options": { "slice": { "only": [], "mounts": { "db": "relative" } }, "truth": "file" }, "snapshot": { "version": 1, "project": {}, "environment": { "id": "e" }, "services": [{ "id": "s", "name": "db" }] } });
        let errors = check_input(&bad).unwrap_err();
        let fields: Vec<&str> = errors.0.iter().map(|e| e.field.as_str()).collect();
        // `truth: "file"` is served (railway_file.rs).
        assert_eq!(
            fields,
            [
                "version",
                "snapshot.project.id",
                "snapshot.project.name",
                "options.slice.only"
            ]
        );
        let names = json!({ "version": 1, "options": { "slice": { "only": ["ghost"], "mounts": { "db": "relative" } } }, "snapshot": { "version": 1, "project": { "id": "p", "name": "n" }, "environment": { "id": "e" }, "services": [{ "id": "s", "name": "db" }] } });
        let errors = check_input(&names).unwrap_err();
        let fields: Vec<&str> = errors.0.iter().map(|e| e.field.as_str()).collect();
        assert_eq!(fields, ["options.slice.mounts.db", "options.slice.only"]);
        assert!(
            errors.0[1]
                .message
                .contains("ghost, which is not a service of the snapshot")
        );
        assert!(check_input(&serde_json::from_str::<Value>(SNAPSHOTS[0].1).unwrap()).is_ok());
    }

    // A slice is checked against the snapshot's services only when the snapshot is the truth and names some: with the
    // Railway file as the truth, or an empty project, a slice naming a service the snapshot lacks is accepted.
    #[test]
    pub(crate) fn a_slice_is_checked_against_the_snapshot_only_when_it_is_the_truth() {
        let document = |truth: Option<&str>, services: Value| {
            let mut options = json!({ "slice": { "only": ["worker"] } });
            if let Some(truth) = truth {
                options["truth"] = json!(truth);
            }
            json!({ "version": 1, "options": options, "snapshot": { "version": 1, "project": { "id": "p", "name": "n" }, "environment": { "id": "e" }, "services": services } })
        };
        let api = json!([{ "id": "s", "name": "api" }]);
        assert!(check_input(&document(Some("file"), api.clone())).is_ok());
        assert!(check_input(&document(None, json!([]))).is_ok());
        let refused = check_input(&document(None, api)).unwrap_err();
        assert_eq!(refused.0[0].field, "options.slice.only");
    }

    #[test]
    pub(crate) fn a_slice_the_project_cannot_plan_is_refused_with_the_reference_words() {
        let mut document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        document["options"]["slice"] = json!({ "only": ["api"], "attach": ["api"] });
        let error = derive(&document).unwrap_err();
        assert_eq!(error.0[0].field, "options.slice");
        assert!(
            error.0[0]
                .message
                .starts_with("--attach-private-network names api, which runs in this slice."),
            "{}",
            error.0[0].message
        );
        document["options"]["slice"] = json!({ "only": ["api"], "tree": ["cache"] });
        let error = derive(&document).unwrap_err();
        assert!(
            error.0[0]
                .message
                .contains("Slice names cache as tree, but nothing here says where its code is"),
            "{}",
            error.0[0].message
        );
    }

    /// The orchestrator's runas_test.go `TestRunUIDFollowsPodmansVariables`, case for case.
    #[test]
    pub(crate) fn run_uid_follows_podmans_variables() {
        let nines = "9".repeat(29);
        let minus_nines = format!("-{nines}");
        let zeros = format!("{}1000", "0".repeat(1000));
        let overflow = "9".repeat(400);
        let minus_infinity = format!("-1{}", "0".repeat(309));
        // (what, RUN_UID's own name's value, RUN_UID, the user it runs as; Err: blocked)
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            Option<&'a str>,
            Result<Option<u32>, ()>,
        );
        let cases: Vec<Case> = vec![
            ("neither set runs as the image USER", None, None, Ok(None)),
            ("RUN_UID", None, Some("1000"), Ok(Some(1000))),
            ("RUN_UID 0", None, Some("0"), Ok(Some(0))),
            ("RUN_AS_ROOT", Some("true"), None, Ok(Some(0))),
            (
                "RUN_AS_ROOT counts when present, whatever its value",
                Some("false"),
                None,
                Ok(Some(0)),
            ),
            (
                "RUN_AS_ROOT wins over RUN_UID",
                Some("1"),
                Some("1000"),
                Ok(Some(0)),
            ),
            (
                "RUN_AS_ROOT wins over a negative RUN_UID",
                Some(""),
                Some("-5"),
                Ok(Some(0)),
            ),
            ("a name runs as root", None, Some("app"), Ok(Some(0))),
            ("empty runs as root", None, Some(""), Ok(Some(0))),
            (
                "trailing junk is dropped",
                None,
                Some("1000abc"),
                Ok(Some(1000)),
            ),
            (
                "uid:gid takes the uid",
                None,
                Some("1000:1000"),
                Ok(Some(1000)),
            ),
            (
                "leading space and plus sign",
                None,
                Some(" +7"),
                Ok(Some(7)),
            ),
            ("int32 max", None, Some("2147483647"), Ok(Some(2147483647))),
            (
                "past 2^32 wraps to a valid uid",
                None,
                Some("4294968296"),
                Ok(Some(1000)),
            ),
            ("negative fails", None, Some("-5"), Err(())),
            (
                "past int32 max wraps negative and fails",
                None,
                Some("3000000000"),
                Err(()),
            ),
            (
                "BOM is whitespace to JS",
                None,
                Some("\u{feff}1000"),
                Ok(Some(1000)),
            ),
            (
                "NBSP is whitespace to JS",
                None,
                Some("\u{a0}7"),
                Ok(Some(7)),
            ),
            (
                "Zs ogham space is whitespace to JS",
                None,
                Some("\u{1680}7"),
                Ok(Some(7)),
            ),
            (
                "ideographic space is whitespace to JS",
                None,
                Some("\u{3000}7"),
                Ok(Some(7)),
            ),
            (
                "line separator is whitespace to JS",
                None,
                Some("\u{2028}7"),
                Ok(Some(7)),
            ),
            (
                "NEL is not whitespace to JS",
                None,
                Some("\u{85}7"),
                Ok(Some(0)),
            ),
            (
                "zero width space is not whitespace to JS",
                None,
                Some("\u{200b}7"),
                Ok(Some(0)),
            ),
            (
                "fullwidth digits are not digits",
                None,
                Some("\u{ff11}\u{ff12}"),
                Ok(Some(0)),
            ),
            ("exponent is junk", None, Some("1e3"), Ok(Some(1))),
            ("minus zero", None, Some("-0"), Ok(Some(0))),
            (
                "negative wraps to a valid uid",
                None,
                Some("-4294966296"),
                Ok(Some(1000)),
            ),
            ("leading zeros", None, Some(&zeros), Ok(Some(1000))),
            (
                "2^53+1 rounds to 2^53",
                None,
                Some("9007199254740993"),
                Ok(Some(0)),
            ),
            (
                "past 2^53 rounds to even",
                None,
                Some("9007199254741993"),
                Ok(Some(1000)),
            ),
            (
                "past 2^53 rounds half to even",
                None,
                Some("9007199254741995"),
                Ok(Some(1004)),
            ),
            (
                "past 2^64 rounds before wrapping",
                None,
                Some("18446744073709552616"),
                Ok(Some(0)),
            ),
            ("29 nines", None, Some(&nines), Ok(Some(0))),
            ("minus 29 nines", None, Some(&minus_nines), Ok(Some(0))),
            ("overflow to Infinity", None, Some(&overflow), Ok(Some(0))),
            (
                "past 2^53 negative fails",
                None,
                Some("-9007199254741993"),
                Err(()),
            ),
            (
                "minus 2^64 fails",
                None,
                Some("-18446744073709551616"),
                Err(()),
            ),
            ("minus Infinity fails", None, Some(&minus_infinity), Err(())),
        ];
        for (name, as_root, run_uid, want) in cases {
            let got = run_uid_of(as_root.is_some(), run_uid);
            assert_eq!(got.clone().map_err(|_| ()), want, "{name}");
            // The shared resolver agrees, with the variables as the plan has them.
            let of = |v: Option<&str>| match v {
                None => RunAsVariable::Absent,
                Some(v) => RunAsVariable::Known(v.into()),
            };
            let user = container_user(&of(as_root), &of(run_uid), None);
            match want {
                Ok(uid) => assert_eq!(user, Ok((uid.map(|u| u.to_string()), None)), "{name}"),
                Err(()) => assert!(
                    user.unwrap_err().starts_with(&format!(
                        "RAILWAY_RUN_UID is \"{}\", which is not a valid uid",
                        run_uid.unwrap()
                    )),
                    "{name}"
                ),
            }
        }
        // A recipe's user stands when neither is set, and gives way to either.
        let known = |v: &str| RunAsVariable::Known(v.into());
        let absent = RunAsVariable::Absent;
        assert_eq!(
            container_user(&absent, &absent, Some("0:0")),
            Ok((Some("0:0".into()), None))
        );
        assert_eq!(
            container_user(&absent, &known("999"), Some("0:0")),
            Ok((Some("999".into()), None))
        );
        assert_eq!(
            container_user(&known(""), &absent, None),
            Ok((Some("0".into()), None))
        );
        // A value the plan cannot see: the root flag still counts by presence; a uid falls back and says so.
        assert_eq!(
            container_user(&RunAsVariable::Unknown, &known("-5"), None),
            Ok((Some("0".into()), None))
        );
        let (user, why) = container_user(&absent, &RunAsVariable::Unknown, Some("0:0")).unwrap();
        assert_eq!(user.as_deref(), Some("0:0"));
        assert!(
            why.unwrap()
                .starts_with("RAILWAY_RUN_UID has no value here")
        );
    }

    pub(crate) fn service_named<'a>(d: &'a mut Value, name: &str) -> &'a mut Value {
        d["snapshot"]["services"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["name"] == name)
            .unwrap()
    }

    /// The variables production injects that the engine had not: the git set for a service deployed from a
    /// repository (of the checkout's HEAD when built from it here, of the deployed commit when its image runs as is;
    /// none for a plain image), the replica's id and region, the volume's id, RAILWAY_STATIC_URL and the legacy
    /// RAILWAY_SERVICE_<NAME>_URL of every public service.
    #[test]
    pub(crate) fn production_injected_variables_are_given() {
        let head = CheckoutHead {
            commit: "1234567890abcdef1234567890abcdef12345678".into(),
            author: "Ada".into(),
            branch: Some("sandbox/try-it".into()),
            message: "Fix the cart\n\nAnd its test.".into(),
            origin: Some("acme/launchpad".into()),
        };
        let mut document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        document["snapshot"]["services"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "svc-files",
                "name": "files",
                "config": { "source": { "image": "ghcr.io/acme/files:1" } },
                "instance": {},
                "serviceDomains": [],
                "customDomains": [],
                "tcpProxies": [],
                "rendered": {},
                "sealed": []
            }));
        document["options"]["slice"]["only"] = json!(["api", "files"]);
        let mut env = FakeEnv::new();
        env.head = Some(head.clone());
        let derived = derive_plan_in_order(
            &document,
            &Json::from(&document),
            "/project",
            80,
            IndexMap::new(),
            "/project/.railway/local/start.environment.json",
            &mut env,
        )
        .unwrap();
        let value = |service: &str, name: &str| {
            derived
                .plan
                .service_by_name(service)
                .unwrap()
                .env
                .get(name)
                .map(|e| e.value.clone())
        };
        // Built from the checkout (a tree service): its HEAD, and the checkout's own repository (its origin).
        for (name, want) in [
            ("RAILWAY_GIT_COMMIT_SHA", head.commit.as_str()),
            ("RAILWAY_GIT_AUTHOR", "Ada"),
            ("RAILWAY_GIT_BRANCH", "sandbox/try-it"),
            (
                "RAILWAY_GIT_COMMIT_MESSAGE",
                "Fix the cart\n\nAnd its test.",
            ),
            ("RAILWAY_GIT_REPO_OWNER", "acme"),
            ("RAILWAY_GIT_REPO_NAME", "launchpad"),
        ] {
            assert_eq!(value("api", name).as_deref(), Some(want), "{name}");
        }
        // A plain image has none of them, as on Railway.
        let files = derived.plan.service_by_name("files").unwrap();
        assert!(
            !files.env.keys().any(|k| k.starts_with("RAILWAY_GIT_")),
            "{:?}",
            files.env.keys()
        );
        // The replica, the volume, the public addresses.
        let slug = derived.plan.slug.clone();
        assert_eq!(
            value("api", "RAILWAY_REPLICA_ID"),
            Some(stable_id(&[&slug, "replica", "api"]))
        );
        assert_eq!(
            value("files", "RAILWAY_REPLICA_REGION").as_deref(),
            Some(DEFAULT_REGION)
        );
        let db = derived.plan.service_by_name("db").unwrap();
        assert_eq!(
            value("db", "RAILWAY_VOLUME_ID"),
            Some(stable_id(&[&slug, "volume", &db.volumes[0].volume]))
        );
        assert_eq!(
            value("api", "RAILWAY_STATIC_URL"),
            value("api", "RAILWAY_PUBLIC_DOMAIN")
        );
        assert!(value("api", "RAILWAY_STATIC_URL").is_some());
        assert_eq!(value("files", "RAILWAY_STATIC_URL"), None);
        assert_eq!(
            value("files", "RAILWAY_SERVICE_API_URL"),
            value("api", "RAILWAY_PUBLIC_DOMAIN")
        );
        assert_eq!(value("files", "RAILWAY_SERVICE_FILES_URL"), None);

        // The deployed image run as is: the deployed commit's facts (the snapshot carries no author).
        let mut deployed: Value = serde_json::from_str(SNAPSHOTS[1].1).unwrap();
        service_named(&mut deployed, "api")["deployed"]["commitMessage"] = json!("Ship it");
        let mut env = FakeEnv::new();
        env.head = Some(head);
        let derived = derive_plan_in_order(
            &deployed,
            &Json::from(&deployed),
            "/project",
            80,
            IndexMap::new(),
            "/project/.railway/local/start.environment.json",
            &mut env,
        )
        .unwrap();
        let api = derived.plan.service_by_name("api").unwrap();
        assert!(api.deployed.is_some());
        let get = |name: &str| api.env.get(name).map(|e| e.value.as_str());
        assert_eq!(
            get("RAILWAY_GIT_COMMIT_SHA"),
            Some("c0ffee0000000000000000000000000000000001")
        );
        assert_eq!(get("RAILWAY_GIT_BRANCH"), Some("main"));
        assert_eq!(get("RAILWAY_GIT_COMMIT_MESSAGE"), Some("Ship it"));
        assert_eq!(get("RAILWAY_GIT_REPO_OWNER"), Some("acme"));
        assert_eq!(get("RAILWAY_GIT_REPO_NAME"), Some("launchpad"));
        assert_eq!(get("RAILWAY_GIT_AUTHOR"), None);
    }

    #[test]
    pub(crate) fn legacy_url_variables_are_named_as_production_names_them() {
        for (name, want) in [
            ("api", "RAILWAY_SERVICE_API_URL"),
            ("my-api-v2", "RAILWAY_SERVICE_MY_API_V2_URL"),
            ("Web+App", "RAILWAY_SERVICE_WEB+APP_URL"),
            ("api \u{1f680}", "RAILWAY_SERVICE_API__URL"),
            ("\u{1f680}api", "RAILWAY_SERVICE_API_URL"),
            ("caf\u{e9} bar", "RAILWAY_SERVICE_CAF_BAR_URL"),
            ("a -b", "RAILWAY_SERVICE_A__B_URL"),
        ] {
            assert_eq!(legacy_url_variable(name), want, "{name}");
        }
        assert_eq!(
            repo_of_remote("https://github.com/acme/launchpad.git").as_deref(),
            Some("acme/launchpad")
        );
        assert_eq!(
            repo_of_remote("git@github.com:acme/launchpad.git").as_deref(),
            Some("acme/launchpad")
        );
        assert_eq!(
            repo_of_remote("https://github.com/acme/launchpad").as_deref(),
            Some("acme/launchpad")
        );
        assert_eq!(repo_of_remote("/local/path"), None);
        assert_eq!(
            git_variables(&GitFacts {
                commit: Some("abc".into()),
                ..Default::default()
            }),
            vec![]
        );
    }

    /// The checkout's HEAD as git has it.
    #[test]
    pub(crate) fn a_checkouts_head_is_read_from_git() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args([
                    "-c",
                    "user.name=Ada",
                    "-c",
                    "user.email=ada@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        assert_eq!(read_checkout_head(path), None);
        git(&["init", "-q", "-b", "work"]);
        git(&[
            "remote",
            "add",
            "origin",
            "git@github.com:acme/launchpad.git",
        ]);
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "First line",
            "-m",
            "Body",
        ]);
        let head = read_checkout_head(path).unwrap();
        assert_eq!(head.commit.len(), 40);
        assert_eq!(head.author, "Ada");
        assert_eq!(head.branch.as_deref(), Some("work"));
        assert_eq!(head.message, "First line\n\nBody");
        assert_eq!(head.origin.as_deref(), Some("acme/launchpad"));
        // Kept while HEAD stands; a new commit is read again.
        assert_eq!(read_checkout_head(path), Some(head.clone()));
        git(&["commit", "-q", "--allow-empty", "-m", "Second"]);
        let next = read_checkout_head(path).unwrap();
        assert_ne!(next.commit, head.commit);
        assert_eq!(next.message, "Second");
        git(&["checkout", "-q", "--detach"]);
        assert_eq!(read_checkout_head(path).unwrap().branch, None);
    }

    #[test]
    pub(crate) fn looks_secret_and_engines_match_the_reference() {
        // A live Stripe-shaped key, spelled in parts so the source holds no provider-shaped literal.
        assert!(looks_secret(
            "STRIPE_KEY",
            &format!("{}_{}_{}", "sk", "live", "abc")
        ));
        assert!(looks_secret("URL", "postgres://u:pw@host/db"));
        assert!(!looks_secret(
            "URL",
            "postgres://u:${{db.PASSWORD}}@host/db"
        ));
        assert!(!looks_secret("PASSWORD", "${{db.PASSWORD}}"));
        assert!(looks_secret("SESSION_SECRET", "x"));
        assert!(!looks_secret("PORT", "8080"));
        assert!(!looks_secret("SLUG", "my-very-long-kebab-case-name-2024"));
        assert!(looks_secret("BLOB", "aB3dE5gH7jK9mN1pQ3sT5vW7"));
        assert_eq!(
            database_engine(
                Some("ghcr.io/railwayapp-templates/postgres-ssl:18"),
                &[],
                true
            ),
            Some("postgres")
        );
        assert_eq!(database_engine(Some("redis:8.2.1"), &[], false), None);
        assert_eq!(
            database_engine(Some("redis:8.2.1"), &["REDIS_PASSWORD".into()], false),
            Some("redis")
        );
        assert_eq!(database_engine(Some("node:22"), &[], true), None);
    }

    #[test]
    pub(crate) fn state_env_keeps_secrets_and_ports_and_leaves_the_rest_of_state_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STATE_FILE), r#"{"secrets":{"db.POSTGRES_PASSWORD":"kept"},"ports":{"db:5432":15432},"applied":{"db":{"image":"x"}},"images":{"api":{}}}"#).unwrap();
        let mut env = StateEnv::load(dir.path(), dir.path(), HashSet::new());
        assert_eq!(env.secret("db.POSTGRES_PASSWORD", 32, ALPHANUMERIC), "kept");
        let fresh = env.secret("cache.REDIS_PASSWORD", 32, LETTERS);
        assert_eq!(fresh.len(), 32);
        assert!(fresh.chars().all(|c| LETTERS.contains(c)));
        assert_eq!(
            env.secret("cache.REDIS_PASSWORD", 32, LETTERS),
            fresh,
            "generated once, then kept"
        );
        assert_eq!(env.host_port("db", 5432), 15432);
        let document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        let facts = read_snapshot(&document["snapshot"]).unwrap();
        env.save(&document_options(&document), &facts).unwrap();
        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap())
                .unwrap();
        assert_eq!(state["secrets"]["db.POSTGRES_PASSWORD"], "kept");
        assert_eq!(state["secrets"]["cache.REDIS_PASSWORD"], json!(fresh));
        assert_eq!(
            state["applied"]["db"]["image"], "x",
            "the compose package's keys are left alone"
        );
        assert!(
            state.get("images").is_none(),
            "another environment's images are forgotten"
        );
        assert_eq!(state["environment"]["environment"], "env-production");
        assert_eq!(state["slice"]["only"], json!(["api"]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.path().join(STATE_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    pub(crate) fn read_overrides_reads_local_env_as_the_reference() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".railway")).unwrap();
        std::fs::write(
            dir.path().join(".railway/local.env"),
            "# note\nA=1\n api.B = \"two words\" \n=bad\nC='x'\n",
        )
        .unwrap();
        let overrides = read_overrides(dir.path());
        assert_eq!(overrides.get("A").map(String::as_str), Some("1"));
        assert_eq!(
            overrides.get("api.B").map(String::as_str),
            Some("two words")
        );
        assert_eq!(overrides.get("C").map(String::as_str), Some("x"));
        assert_eq!(overrides.len(), 3);
    }
}
