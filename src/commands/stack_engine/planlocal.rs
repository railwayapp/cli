//! The engine plans from the workspace's own Railway file: `.railway/railway.ts` evaluated by the CLI's own evaluator
//! (a child `node`; no Railway API, no token), read into the planner's [`Project`] ([`project_of`]), then planned
//! (`plan::local`) with ports and secrets kept in `.railway/local/state.json`.
//!
//! - [`evaluate_railway_file`]: the file found and evaluated, and the evaluator's graph put back into the
//!   `{ name, resources }` definition this module reads ([`definition_from_graph`]).
//! - [`plan_with_state`]: the router port, host ports moved off a port something else holds (then planned again),
//!   secrets, `.railway/local.env`, where a GitHub repository lives, the remembered slice, public domains, start
//!   timeout and frame origins, the applied image of a code service before its build.
//!
//! Order: a definition's objects are walked as JavaScript walks them, integer-like keys first ([`js_entries`]).
//!
//! Tests: `plan_fixtures/inputs/*.json` (a definition and what the case asks of the planner) planned here say the
//! facts their table in `planlocal/tests.rs` lists.

use super::base::js;
use crate::commands::stack_engine::base::lock::LockAnyway;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::base::json::Json;
use super::plan::kept::Kept;
use super::plan::local::{self, Front, PlanEnv, TEMPLATE, is_index, split_reference};
use super::plan::project::{
    BuildConfig, Deploy, Networking, Project, Resource, ResourceType, Source, VariableValue,
};
use super::plan::snapshot::{
    CheckoutHead, DeployedFacts, STATE_FILE, read_checkout_head, read_overrides,
};
use super::plan::{LocalPlan, Note, ServiceKind, Slice, VarRef, write_private_atomic};

// ---------------------------------------------------------------------------------------------------------------
// PlanInputs
// ---------------------------------------------------------------------------------------------------------------

/// Each service's kept variables, by service name: name -> (value, secret).
pub type Preserved = BTreeMap<String, IndexMap<String, (String, bool)>>;

// ---------------------------------------------------------------------------------------------------------------
// JavaScript's reading of a JSON value
// ---------------------------------------------------------------------------------------------------------------

/// `v?.[key]`, with `null` read as absent (what `??` and `?.` do with it).
fn at<'a>(v: Option<&'a Json>, key: &str) -> Option<&'a Json> {
    v?.get(key).filter(|x| !x.is_null())
}

/// A scalar as text (a number as JSON writes it); `None` for absent, `null`, objects and arrays.
fn text(v: Option<&Json>) -> Option<String> {
    match v? {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        Json::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A string that is truthy.
fn nonempty(v: Option<&Json>) -> Option<String> {
    text(v).filter(|s| !s.is_empty())
}

fn number(v: Option<&Json>) -> Option<f64> {
    match v? {
        Json::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn truthy(v: Option<&Json>) -> bool {
    v.is_some_and(Json::truthy)
}

fn str_of(v: Option<&Json>) -> Option<String> {
    v.and_then(Json::as_str).map(str::to_string)
}

/// `Object.entries(v ?? {})`, in JavaScript's order.
pub fn js_entries(v: Option<&Json>) -> Vec<(&str, &Json)> {
    let Some(Json::Object(map)) = v else {
        return Vec::new();
    };
    let mut indexes: Vec<(&str, &Json)> = map
        .iter()
        .filter(|(k, _)| is_index(k))
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    indexes.sort_by_key(|(k, _)| k.parse::<u64>().unwrap_or(0));
    indexes.extend(
        map.iter()
            .filter(|(k, _)| !is_index(k))
            .map(|(k, v)| (k.as_str(), v)),
    );
    indexes
}

/// A string array, or a lone string as one entry.
fn strings(v: Option<&Json>) -> Option<Vec<String>> {
    match v? {
        Json::Array(items) => Some(items.iter().filter_map(|i| text(Some(i))).collect()),
        Json::String(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// A whole, non-negative count; a fraction counts its whole part, anything else none.
fn count(v: Option<&Json>) -> Option<u64> {
    number(v)
        .filter(|n| n.is_finite() && *n >= 1.0)
        .map(|n| n as u64)
}

// ---------------------------------------------------------------------------------------------------------------
// The definition to the planner's project
// ---------------------------------------------------------------------------------------------------------------

/// The references a resource's own variables make to other resources, as the plan's `refs` of a service that
/// runs (one per variable and target output, in the variables' order): drawn from the file's resource for a service
/// the slice leaves out, so its row says them too. A reference is to the target's name, `shared` for a shared
/// variable; a database's own recipe and a generated value refer to no other resource.
pub fn declared_refs_in(resource: &Json, resources: &[Json]) -> Vec<VarRef> {
    let own = text(at(Some(resource), "name")).unwrap_or_default();
    let name_at = |address: &str| {
        resources
            .iter()
            .find(|r| text(at(Some(*r), "address")).as_deref() == Some(address))
            .and_then(|r| text(at(Some(r), "name")))
    };
    let mut refs = Vec::new();
    for (var, value) in js_entries(at(Some(resource), "variables")) {
        let v = Some(value);
        let template = match at(v, "type").and_then(Json::as_str) {
            Some("reference") => {
                let address = text(at(v, "resource")).unwrap_or_default();
                let Some(target) = name_at(&address) else {
                    continue;
                };
                let output = text(at(v, "output")).unwrap_or_else(|| "undefined".into());
                format!("${{{{{target}.{output}}}}}")
            }
            Some("sharedReference") => {
                format!(
                    "${{{{shared.{}}}}}",
                    text(at(v, "name")).unwrap_or_else(|| "undefined".into())
                )
            }
            Some(kind @ ("raw" | "literal")) => {
                let config = if kind == "raw" { at(v, "value") } else { v };
                text(at(config, "value"))
                    .or_else(|| text(at(config, "defaultValue")))
                    .unwrap_or_default()
            }
            _ => continue,
        };
        let mut seen: Vec<String> = Vec::new();
        for caps in TEMPLATE.captures_iter(&template) {
            let (namespace, output) = split_reference(&caps[1]);
            let Some(target) = namespace.filter(|n| *n != own) else {
                continue;
            };
            let id = format!("{target}.{output}");
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            refs.push(VarRef {
                variable: var.to_string(),
                target,
                output,
            });
        }
    }
    refs
}

/// The evaluated file's `{ name, resources }` as the planner's project: its services, databases and buckets (other
/// resources are read only where a service names them: a volume, a reference's target), each as the SDK's
/// JavaScript reads it.
pub fn project_of(definition: &Json) -> Project {
    let resources: Vec<&Json> = at(Some(definition), "resources")
        .and_then(Json::as_array)
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    let mut by_address: HashMap<String, &Json> = HashMap::new();
    for resource in &resources {
        by_address.insert(
            text(at(Some(*resource), "address")).unwrap_or_else(|| "undefined".into()),
            resource,
        );
    }
    let mut shared_variables = IndexMap::new();
    for (name, value) in js_entries(at(Some(definition), "sharedVariables")) {
        let v = Some(value);
        if at(v, "type").and_then(Json::as_str) != Some("literal") {
            continue;
        }
        shared_variables.insert(
            name.to_string(),
            VariableValue::Literal {
                value: text(at(v, "value")),
                default_value: None,
                environment: at(v, "from").and_then(Json::as_str) == Some("environment"),
                generator: None,
                secret: truthy(at(v, "secret")),
            },
        );
    }
    Project {
        name: text(at(Some(definition), "name")).unwrap_or_else(|| "undefined".into()),
        resources: resources
            .iter()
            .filter_map(|r| resource_of(r, &by_address))
            .collect(),
        shared_variables,
    }
}

/// One resource of the definition; None for one the planner does not plan (a volume, ...).
fn resource_of(resource: &Json, by_address: &HashMap<String, &Json>) -> Option<Resource> {
    let r = Some(resource);
    let kind_of = match at(r, "type").and_then(Json::as_str) {
        Some("service") => ResourceType::Service,
        Some("database") => ResourceType::Database,
        Some("bucket") => ResourceType::Bucket,
        _ => return None,
    };
    let networking = at(r, "networking");
    let domains = |key: &str| -> Vec<(String, Option<u64>)> {
        js_entries(at(networking, key))
            .into_iter()
            .map(|(d, v)| (d.to_string(), domain_port(Some(v))))
            .collect()
    };
    let mut variables = IndexMap::new();
    for (name, value) in js_entries(at(r, "variables")) {
        if let Some(value) = variable_of(value, by_address) {
            variables.insert(name.to_string(), value);
        }
    }
    let mut volume_mounts = IndexMap::new();
    for (volume, mount) in js_entries(at(r, "volumeMounts")) {
        volume_mounts.insert(
            volume.to_string(),
            text(at(Some(mount), "mountPath")).unwrap_or_default(),
        );
    }
    let volume_attachments = js_entries(at(r, "volumeAttachments"))
        .into_iter()
        .map(|(_, attachment)| {
            let address =
                text(at(Some(attachment), "volume")).unwrap_or_else(|| "undefined".into());
            let name = by_address
                .get(&address)
                .and_then(|v| text(at(Some(v), "name")))
                .unwrap_or_else(|| address.split('.').skip(1).collect::<Vec<_>>().join("."));
            (
                name,
                text(at(Some(attachment), "mountPath")).unwrap_or_default(),
            )
        })
        .collect();
    Some(Resource {
        address: text(at(r, "address")).unwrap_or_else(|| "undefined".into()),
        kind_of,
        name: text(at(r, "name")).unwrap_or_else(|| "undefined".into()),
        kind: str_of(at(r, "kind")),
        engine: text(at(r, "engine")),
        image: text(at(r, "image")),
        source: at(r, "source").map(|source| {
            let s = Some(source);
            Source {
                kind: str_of(at(s, "type")).unwrap_or_default(),
                image: text(at(s, "image")),
                repo: nonempty(at(s, "repo")),
                branch: nonempty(at(s, "branch")),
                root_directory: text(at(s, "rootDirectory")),
            }
        }),
        build: at(r, "build").map(|build| {
            let b = Some(build);
            BuildConfig {
                builder: str_of(at(b, "builder")),
                build_command: nonempty(at(b, "buildCommand")),
                dockerfile_path: text(at(b, "dockerfilePath")),
            }
        }),
        deploy: at(r, "deploy").map(deploy_of),
        networking: Networking {
            service_domains: domains("serviceDomains"),
            custom_domains: domains("customDomains"),
            tcp_proxies: js_entries(at(networking, "tcpProxies"))
                .into_iter()
                .map(|(k, _)| k.to_string())
                .collect(),
        },
        variables,
        volume_mounts,
        volume_attachments,
        default_mount_path: truthy(at(r, "defaultMountPath"))
            .then(|| text(at(r, "defaultMountPath")))
            .flatten(),
        cdn: truthy(at(r, "cdn")),
        tracing: truthy(at(r, "tracing")),
        image_auto_updates: truthy(at(at(r, "source"), "autoUpdates")),
    })
}

/// A domain's port: none when it says none; a port that is said but is no port reads as `u64::MAX` (so the
/// service falls back to the default port, as `Number()` of it does).
fn domain_port(domain: Option<&Json>) -> Option<u64> {
    let port = at(domain, "port");
    truthy(port).then(|| {
        number(port)
            .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0)
            .map_or(u64::MAX, |n| n as u64)
    })
}

fn deploy_of(deploy: &Json) -> Deploy {
    let d = Some(deploy);
    let retries = at(d, "restartPolicyMaxRetries");
    let regions: Vec<(String, Option<u64>)> = js_entries(at(d, "multiRegionConfig"))
        .into_iter()
        .map(|(region, value)| (region.to_string(), count(at(Some(value), "numReplicas"))))
        .collect();
    Deploy {
        start_command: text(at(d, "startCommand")),
        pre_deploy: strings(at(d, "preDeployCommand")),
        healthcheck_path: nonempty(at(d, "healthcheckPath")),
        healthcheck_timeout: number(at(d, "healthcheckTimeout")).map(|t| t.max(0.0) as u64),
        restart_policy_type: str_of(at(d, "restartPolicyType")),
        restart_policy_max_retries: truthy(retries).then(|| count(retries)).flatten(),
        cron_schedule: nonempty(at(d, "cronSchedule")),
        multi_region: (!regions.is_empty()).then_some(regions),
        num_replicas: count(at(d, "numReplicas")),
        sleep_application: truthy(at(d, "sleepApplication")),
    }
}

/// One of a resource's variables; None for a kind the planner does not know.
fn variable_of(value: &Json, by_address: &HashMap<String, &Json>) -> Option<VariableValue> {
    let v = Some(value);
    Some(match at(v, "type").and_then(Json::as_str)? {
        "reference" => {
            let address = text(at(v, "resource")).unwrap_or_else(|| "undefined".into());
            VariableValue::Reference {
                target: by_address
                    .get(&address)
                    .map(|t| text(at(Some(*t), "name")).unwrap_or_default()),
                address,
                output: text(at(v, "output")).unwrap_or_else(|| "undefined".into()),
            }
        }
        "sharedReference" => VariableValue::SharedReference {
            name: text(at(v, "name")).unwrap_or_else(|| "undefined".into()),
        },
        "preserve" => VariableValue::Preserve,
        kind @ ("raw" | "literal") => {
            let config = if kind == "raw" { at(v, "value") } else { v };
            let literal = kind == "literal";
            VariableValue::Literal {
                value: text(at(config, "value")),
                default_value: text(at(config, "defaultValue")),
                environment: literal && at(v, "from").and_then(Json::as_str) == Some("environment"),
                generator: nonempty(at(config, "generator")),
                secret: literal && truthy(at(v, "secret")),
            }
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// ---------------------------------------------------------------------------------------------------------------

/// The names a Railway file may have, in the order they are looked for.
pub const CONFIG_FILES: [&str; 4] = ["railway.ts", "railway.mts", "railway.js", "railway.mjs"];

/// `.railway/railway.{ts,mts,js,mjs}` here or in the nearest parent that has one.
pub fn find_config_file(cwd: &Path) -> Result<PathBuf> {
    let start = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for dir in start.ancestors() {
        for name in CONFIG_FILES {
            let file = dir.join(".railway").join(name);
            if file.exists() {
                return Ok(file);
            }
        }
    }
    bail!(
        "No .railway/railway.ts found here or in any parent directory. Pass --file to point at one."
    )
}

/// The directory that holds `.railway/`: the root code services build from.
pub fn project_root(file: &Path) -> PathBuf {
    let railway_dir = file.parent().unwrap_or(Path::new("/"));
    if railway_dir.to_string_lossy().ends_with(".railway") {
        railway_dir.parent().unwrap_or(railway_dir).to_path_buf()
    } else {
        railway_dir.to_path_buf()
    }
}

/// The evaluator's context: `command: "dev"` and the environment, so a file can branch on a local run. No project, no environment id, no token.
pub fn eval_context(environment: &str) -> crate::iac::EvalContext {
    crate::iac::EvalContext {
        command: Some("dev".into()),
        environment: Some(environment.into()),
        environment_name: Some(environment.into()),
        ..Default::default()
    }
}

/// The Railway file of the workspace at `project_dir` (found in it or a directory above), evaluated
/// ([`evaluate_confined`]; no Railway API and no token: it reads no config and makes no request), as the
/// `{ name, resources }` definition the planner reads ([`definition_from_graph`]).
pub fn evaluate_railway_file(project_dir: &Path, environment: &str) -> Result<Json> {
    let file = find_config_file(project_dir)?;
    evaluate_file(&file, environment)
}

/// [`evaluate_railway_file`] for a named file.
pub fn evaluate_file(file: &Path, environment: &str) -> Result<Json> {
    // The `railway` package lent from the engine's own cache, outside the workspace, when the repository has none (railway_file.rs).
    let lend = super::railway_file::ensure_lend();
    let (evaluated, printed) = evaluate_confined(file, environment, lend.as_deref())
        .with_context(|| format!("Could not evaluate {}", file.display()))?;
    Ok(definition_from_graph(&evaluated.graph, &printed))
}

/// How long node may take to evaluate a Railway file.
pub const EVALUATION_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The Railway file evaluated by node, which runs the repository's own code, so it is started confined:
/// - from a cleared environment (`base::launch`): no token, cloud key or agent socket of the person's reaches it;
///   the evaluator gives it only its own variables (the context, the lend, `NODE_PATH`);
/// - where node has its permission model and strips TypeScript's types itself (22.18 and later, 23.6 and later), it
///   may read only the project, the lent package and the `node_modules` the file resolves from, and may not write a
///   file or start a process (worker threads are allowed when the lend is used: node runs its resolve hook on one);
///   an older node evaluates as before;
/// - it is stopped after [`EVALUATION_LIMIT`].
///
/// `lend` is the lent package's `package.json` ([`super::railway_file::ensure_lend`]). Answers the evaluation and what
/// it printed.
pub fn evaluate_confined(
    file: &Path,
    environment: &str,
    lend: Option<&Path>,
) -> Result<(crate::iac::EvaluatedFile, String)> {
    let cli = super::railway_file::CLI_FOR_LEND.get().cloned();
    let confined = node_version().is_some_and(|(major, minor)| {
        major >= 24 || (major == 23 && minor >= 6) || (major == 22 && minor >= 18)
    });
    let mut flags = Vec::new();
    if confined {
        flags.push("--permission".to_string());
        let mut readable: Vec<PathBuf> = vec![project_root(file)];
        readable.extend(lend.and_then(Path::parent).map(Path::to_path_buf));
        readable.extend(
            file.ancestors()
                .map(|d| d.join("node_modules"))
                .find(|d| d.is_dir()),
        );
        // One flag per path. A node that read the value as a comma-separated list would grant the parts of a path
        // with a comma in it, not the path: such a project is refused rather than given a wrong grant.
        for path in readable {
            let path = path.canonicalize().unwrap_or(path);
            if path.to_string_lossy().contains(',') {
                bail!(
                    "{} has a comma in it, which node's permission model cannot be limited to: the Railway file is not evaluated. Move the project (or its node_modules) to a path without a comma.",
                    path.display()
                );
            }
            flags.push(format!("--allow-fs-read={}", path.display()));
        }
        if lend.is_some() {
            flags.push("--allow-worker".to_string());
        }
    }
    // The `railway` package lent: a resolve hook answers `railway` and `railway/...` from the lent package only
    // after the file's own resolution failed, and a load hook reads `.railway/railway.{ts,js}` as an ES module
    // whatever the repository's package.json says. Nothing is installed into the repository.
    if lend.is_some() {
        flags.extend(["--import".to_string(), lend_register()]);
    }
    let start_node = || {
        let mut command = super::base::launch::std_command("node", &[], &[]);
        command.args(&flags);
        if let Some(lend) = lend {
            // `railway/iac` asks the CLI that evaluates it for its version (`$_ --version`): the CLI named, else the one
            // the shell said started this process, else this executable.
            if let Some(cli) = cli.clone().or_else(|| {
                if std::env::var_os("_").is_some() {
                    None
                } else {
                    std::env::current_exe().ok()
                }
            }) {
                command.env("_", cli);
            }
            let url = url::Url::from_file_path(lend)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| format!("file://{}", lend.display()));
            command.env("RAILWAY_IAC_LENT", url);
        }
        command
    };
    // What the evaluation printed, as it printed it: its objects in the order the file wrote them.
    let printed = std::cell::RefCell::new(String::new());
    let run_node = |command: &mut std::process::Command| {
        let output = output_within(command, EVALUATION_LIMIT)?;
        *printed.borrow_mut() = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(output)
    };
    let node = crate::iac::NodeRun {
        command: &start_node,
        strips_types: confined,
        run: &run_node,
    };
    let evaluated =
        crate::iac::evaluate_file_with_node(file, &eval_context(environment), Some(&node))
            .map_err(|error| {
                if format!("{error:#}").contains("ERR_ACCESS_DENIED") {
                    error.context("the Railway file tried to write a file, start a process or read outside the project: evaluating it may only read the project")
                } else {
                    error
                }
            })?;
    Ok((evaluated, printed.into_inner()))
}

/// The lend's hooks, registered by `--import` in the evaluating child.
const LEND_HOOK: &str = r#"
const lent = process.env.RAILWAY_IAC_LENT;
export async function resolve(specifier, context, nextResolve) {
  try {
    return await nextResolve(specifier, context);
  } catch (error) {
    if (lent && (specifier === "railway" || specifier.startsWith("railway/")) && error && error.code === "ERR_MODULE_NOT_FOUND") return nextResolve(specifier, { ...context, parentURL: lent });
    throw error;
  }
}
export async function load(url, context, nextLoad) {
  // The CLI imports the file with a `?t=` query (a fresh import each time): read past it.
  const own = /\/\.railway\/railway\.(ts|js)(\?[^/]*)?$/.exec(url);
  return nextLoad(url, own ? { ...context, format: own[1] === "ts" ? "module-typescript" : "module" } : context);
}
"#;

/// The `--import` value that registers [`LEND_HOOK`]: a `data:` module.
fn lend_register() -> String {
    let encode = |text: &str| -> String {
        let mut out = String::new();
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    };
    let hook = format!("data:text/javascript,{}", encode(LEND_HOOK));
    let register = format!(
        "import {{ register }} from \"node:module\"; register({});",
        serde_json::to_string(&hook).unwrap_or_default()
    );
    format!("data:text/javascript,{}", encode(&register))
}

/// `command`'s output; the program is stopped, and an error said, when it runs past `limit`.
fn output_within(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                // A read error leaves what was read: the output is only shown to say what went wrong.
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(std::io::Error::other(format!(
                "it did not finish within {} seconds, and was stopped",
                limit.as_secs()
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// The installed node's (major, minor) version; None when there is no node to run.
fn node_version() -> Option<(u32, u32)> {
    static VERSION: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *VERSION.get_or_init(|| {
        use super::base::launch::{Ended, run_within, std_command};
        let mut command = std_command("node", &[], &[]);
        command.arg("--version");
        let Ended::Exited {
            status: 0, stdout, ..
        } = run_within(command, Some(std::time::Duration::from_secs(10)))
        else {
            return None;
        };
        let mut parts = stdout.trim().trim_start_matches('v').split('.');
        Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    })
}

/// The CLI evaluator's graph back to the `{ name, resources }` definition the planner reads:
/// - The graph adds a `volume` resource, after the file's own, for every volume a service attaches that the file
///   does not declare. Taken out again: the trailing run of volume resources of the graph's own shape (`address`,
///   `type`, `name`, `config` only) that a `volumeAttachments` entry names. The planner reads a volume resource only
///   for its name, and the one the graph makes has the name the planner falls back to, so a declared bare volume at
///   the very end taken out by mistake plans the same.
/// - A resource with no `type` is a service (the evaluator defaults it only inside the address). Set here.
pub fn definition_from_graph(graph: &crate::iac::RailwayGraph, output: &str) -> Json {
    let attached: HashSet<String> = graph
        .resources
        .iter()
        .filter_map(|r| r.get("volumeAttachments").and_then(Value::as_object))
        .flat_map(|attachments| {
            attachments
                .values()
                .filter_map(|a| a.get("volume").and_then(Value::as_str))
        })
        .map(str::to_string)
        .collect();
    let added_by_graph = |r: &Value| {
        r.get("type").and_then(Value::as_str) == Some("volume")
            && r.as_object().is_some_and(|o| {
                o.keys()
                    .all(|k| matches!(k.as_str(), "address" | "type" | "name" | "config"))
            })
            && r.get("address")
                .and_then(Value::as_str)
                .is_some_and(|a| attached.contains(a))
    };
    // The graph appends what it adds after the file's own resources: only that tail is taken out.
    let kept = graph.resources.len()
        - graph
            .resources
            .iter()
            .rev()
            .take_while(|r| added_by_graph(r))
            .count();
    let written = written_resources(output);
    let resources: Vec<Json> = graph
        .resources
        .iter()
        .take(kept)
        .enumerate()
        .map(|(at, r)| {
            let mut r = ordered_like(r, written.get(at));
            if let Some(obj) = r.as_object_mut()
                && obj.get("type").is_none_or(Json::is_null)
            {
                // `{ ...resource, type, address }`: an existing key keeps its place, a new one goes last.
                obj.insert("type".into(), Json::String("service".into()));
            }
            r
        })
        .collect();
    let mut definition = indexmap::IndexMap::new();
    definition.insert("name".to_string(), Json::String(graph.project.name.clone()));
    definition.insert("resources".to_string(), Json::Array(resources));
    Json::Object(definition)
}

/// The resources as the evaluation printed them (`{ project }`, `{ graph }` or the project itself; `resources`,
/// `Resources` or `services`; nested lists flattened, as the evaluator reads them): what says the order the file
/// wrote each object's keys in.
fn written_resources(output: &str) -> Vec<Json> {
    fn flatten(value: &Json, out: &mut Vec<Json>) {
        match value {
            Json::Array(items) => items.iter().for_each(|item| flatten(item, out)),
            other => out.push(other.clone()),
        }
    }
    let Ok(printed) = Json::parse(output) else {
        return Vec::new();
    };
    let project = printed
        .get("project")
        .or_else(|| printed.get("graph"))
        .unwrap_or(&printed);
    let mut out = Vec::new();
    if let Some(resources) = project
        .get("resources")
        .or_else(|| project.get("Resources"))
        .or_else(|| project.get("services"))
    {
        flatten(resources, &mut out);
    }
    out
}

/// `value` with each object's keys in the order `written` (what the file printed for the same place) has them;
/// keys the evaluator added after. A `variables` the evaluator made of the file's `env` follows `env`'s order.
fn ordered_like(value: &Value, written: Option<&Json>) -> Json {
    match value {
        Value::Object(map) => {
            let mine = written.and_then(Json::as_object);
            let mut out = indexmap::IndexMap::new();
            for (key, was) in mine.into_iter().flatten() {
                if let Some(now) = map.get(key) {
                    out.insert(key.clone(), ordered_like(now, Some(was)));
                }
            }
            for (key, now) in map {
                if !out.contains_key(key) {
                    let was = (key == "variables")
                        .then(|| mine.and_then(|m| m.get("env")))
                        .flatten();
                    out.insert(key.clone(), ordered_like(now, was));
                }
            }
            Json::Object(out)
        }
        Value::Array(items) => Json::Array(
            items
                .iter()
                .enumerate()
                .map(|(at, item)| {
                    ordered_like(
                        item,
                        written.and_then(Json::as_array).and_then(|w| w.get(at)),
                    )
                })
                .collect(),
        ),
        other => Json::from(other),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A plan from the workspace's Railway file, with ports and secrets kept between runs
// ---------------------------------------------------------------------------------------------------------------

/// What a plan from the Railway file is asked with. `Default`: environment `local`, two replicas at most.
#[derive(Debug, Clone)]
pub struct WorkspaceOptions {
    pub environment: String,
    pub max_replicas: u32,
    pub instance: Option<String>,
    /// `--public-domain`: kept in the state, so later commands agree.
    pub public_domains: Option<BTreeMap<String, String>>,
    /// `spareDomains` (a machine made empty): addresses not yet anyone's, "host@port" in order; a
    /// public service with no `public_domains` entry takes the next free one ([`bind_spares`]), kept in the state.
    pub spare_domains: Option<Vec<String>>,
    /// Replaces the remembered slice; an empty one goes back to the whole project.
    pub slice: Option<Slice>,
    /// `--start-timeout` seconds; 0 forgets a remembered value.
    pub start_timeout: Option<f64>,
    /// `--frame-origin`; empty forgets.
    pub frame_origins: Option<Vec<String>>,
    /// Service keys with a running container: a port they hold stays theirs.
    pub running: HashSet<String>,
    /// `--truth file` beside an environment's snapshot: what each service's deployment
    /// ran, the cloned data's credentials, and the plain values the environment holds for `preserve()`.
    pub deployed: Option<BTreeMap<String, DeployedFacts>>,
    pub credentials: Option<BTreeMap<String, IndexMap<String, String>>>,
    pub preserved: Option<Preserved>,
}

impl Default for WorkspaceOptions {
    fn default() -> Self {
        Self {
            environment: "local".into(),
            max_replicas: 2,
            instance: None,
            public_domains: None,
            spare_domains: None,
            slice: None,
            start_timeout: None,
            frame_origins: None,
            running: HashSet::new(),
            deployed: None,
            credentials: None,
            preserved: None,
        }
    }
}

/// `.railway/local/state.json`: ports and secrets kept between runs. Unknown keys are kept as they
/// are (others write there too).
pub struct WorkspaceState {
    pub dir: PathBuf,
    state: Map<String, Value>,
    kept: Kept,
    /// This state directory held from the read in `open` to the write in `save` (or this value's end), plan.rs
    /// `StateDirLock`.
    held: std::sync::Mutex<Option<super::plan::StateDirLock>>,
}

impl WorkspaceState {
    /// The state in `dir` (the workspace's is `<root>/.railway/local/`, `base::paths::state_dir`), made with a
    /// `.gitignore` of `*` inside a checkout.
    pub fn open_in(dir: &Path, root: &Path, running: HashSet<String>) -> Result<Self> {
        let dir = dir.to_path_buf();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Could not make {}", dir.display()))?;
        // Inside the checkout (a machine's state directory), nothing of it is to be committed; elsewhere it is the
        // person's own state home, where a .gitignore means nothing.
        let ignore = dir.join(".gitignore");
        if dir.starts_with(root) && !ignore.exists() {
            std::fs::write(&ignore, "*\n")?;
        }
        // Held before the read: no other plan of this directory reads or writes until this one is done.
        let held = super::plan::StateDirLock::take(&dir);
        let state: Map<String, Value> =
            super::base::file::read_json(&dir.join(STATE_FILE)).unwrap_or_default();
        Ok(Self {
            dir,
            kept: Kept::of(&state, running),
            state,
            held: std::sync::Mutex::new(Some(held)),
        })
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.state.get(key).filter(|v| !v.is_null())
    }

    pub fn set(&mut self, key: &str, value: Option<Value>) {
        match value {
            Some(value) => {
                self.state.insert(key.into(), value);
            }
            None => {
                self.state.remove(key);
            }
        }
    }

    #[cfg(test)]
    pub fn port(&self, name: &str) -> Option<u16> {
        self.kept.port(name)
    }

    pub fn router_port(&mut self, free: &dyn Fn(u16) -> bool) -> Result<u16> {
        self.kept.router_port(free).map_err(anyhow::Error::msg)
    }

    pub fn host_port(&mut self, key: &str, internal: u16) -> u16 {
        self.kept.host_port(key, internal)
    }

    pub fn secret(&mut self, key: &str, length: usize, alphabet: &str) -> String {
        self.kept.secret(key, length, alphabet)
    }

    pub fn settle_ports(&mut self, free: &dyn Fn(u16) -> bool) -> bool {
        self.kept.settle_ports(free)
    }

    /// Pretty JSON with a newline, 0600, atomic.
    pub fn save(&self) -> std::io::Result<()> {
        let mut state = self.state.clone();
        self.kept.write_into(&mut state);
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(state)).unwrap_or_else(|_| "{}".into())
        );
        let written = write_private_atomic(&self.dir, STATE_FILE, &text);
        // Written: the directory is another's to change now.
        self.held.lock_anyway().take();
        written
    }
}

/// The machine of a plan from the Railway file: the ports and secrets kept in the workspace's state, the repository
/// a source names, the checkout's head, and the file system.
struct WorkspaceEnv<'a> {
    state: &'a mut WorkspaceState,
    root: &'a Path,
    state_dir: &'a Path,
}

impl PlanEnv for WorkspaceEnv<'_> {
    fn host_port(&mut self, key: &str, internal: u16) -> u16 {
        self.state.host_port(key, internal)
    }
    fn secret(&mut self, key: &str, length: usize, alphabet: &str) -> String {
        self.state.secret(key, length, alphabet)
    }
    fn resolve_repo(&self, repo: &str) -> (String, bool) {
        local::resolve_repo(repo, self.root, self.state_dir)
    }
    fn checkout_head(&self, directory: &str) -> Option<CheckoutHead> {
        read_checkout_head(directory)
    }
}

// ---- patience ----

/// The seconds asked for with the plan's `--start-timeout`, or serve's (`flag_value`).
pub fn start_timeout_override(stored: Option<f64>, env_value: Option<&str>) -> Option<f64> {
    let from_env = env_value.map(js::number_text).unwrap_or(f64::NAN);
    if from_env.is_finite() && from_env > 0.0 {
        return Some(from_env);
    }
    stored.filter(|s| *s > 0.0)
}

/// The plan of a workspace with a Railway file and no linked environment: evaluate, plan, move host ports off ports
/// something else holds and plan again, keep the state. In-process; no Railway API at all. `free` says whether
/// a port can be bound (`port_free` on a real machine).
#[cfg(test)]
pub fn plan_from_workspace_with(
    project_dir: &Path,
    options: &WorkspaceOptions,
    free: &dyn Fn(u16) -> bool,
) -> Result<LocalPlan> {
    let file = find_config_file(project_dir)?;
    let project = evaluate_file(&file, &options.environment)?;
    let root = project_root(&file);
    let mut state = WorkspaceState::open_in(
        &super::base::paths::state_dir(&root),
        &root,
        options.running.clone(),
    )?;
    plan_with_state(&project, &root, &mut state, options, free)
}

/// Spare addresses (`spareDomains`; a machine made empty has addresses before it has services): `public` (the plan's
/// public services that no `publicDomains` entry names, in plan order) bound to `spares` ("host@port", in order).
/// What `bound` already gives a service still public stays its own; a service gone or no longer public frees its
/// spare; the others take the next free spare in order. Returns the binding and the services left without one. Pure.
pub fn bind_spares(
    spares: &[String],
    bound: &BTreeMap<String, String>,
    public: &[String],
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut next: BTreeMap<String, String> = bound
        .iter()
        .filter(|(name, domain)| public.contains(name) && spares.contains(domain))
        .map(|(name, domain)| (name.clone(), domain.clone()))
        .collect();
    let mut free = spares
        .iter()
        .filter(|spare| !next.values().any(|d| d == *spare))
        .cloned()
        .collect::<Vec<_>>()
        .into_iter();
    let mut left_out = Vec::new();
    for name in public {
        if next.contains_key(name) {
            continue;
        }
        match free.next() {
            Some(spare) => {
                next.insert(name.clone(), spare);
            }
            None => left_out.push(name.clone()),
        }
    }
    (next, left_out)
}

/// A plan of an evaluated definition: everything kept in `state`, then the planner (twice when a port moved).
pub fn plan_with_state(
    project: &Json,
    root: &Path,
    state: &mut WorkspaceState,
    options: &WorkspaceOptions,
    free: &dyn Fn(u16) -> bool,
) -> Result<LocalPlan> {
    let root_text = root.to_string_lossy().into_owned();
    if let Some(slice) = &options.slice {
        state.set(
            "slice",
            (*slice != Slice::default())
                .then(|| serde_json::to_value(slice).unwrap_or(Value::Null)),
        );
    }
    let router_port = state.router_port(free)?;
    if let Some(domains) = &options.public_domains {
        state.set("publicDomains", Some(serde_json::to_value(domains)?));
    }
    if let Some(spares) = &options.spare_domains {
        state.set("spareDomains", (!spares.is_empty()).then(|| json!(spares)));
    }
    if let Some(seconds) = options.start_timeout {
        state.set("startTimeout", (seconds > 0.0).then(|| json!(seconds)));
    }
    if let Some(origins) = &options.frame_origins {
        state.set(
            "frameOrigins",
            (!origins.is_empty()).then(|| json!(origins)),
        );
    }
    let given_domains: BTreeMap<String, String> = state
        .get("publicDomains")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let spares: Vec<String> = state
        .get("spareDomains")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let mut bound: BTreeMap<String, String> = state
        .get("spareBound")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    // What the plan is made with: the given domains, and the spares bound so far (kept from the last plan).
    let effective = |bound: &BTreeMap<String, String>| {
        let mut all = given_domains.clone();
        for (name, domain) in bound {
            all.entry(name.clone()).or_insert_with(|| domain.clone());
        }
        Some(all).filter(|d| !d.is_empty())
    };
    let slice: Option<Slice> = state
        .get("slice")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let project = project_of(project);
    let mut inputs = local::PlanInputs {
        root: root_text,
        environment: options.environment.clone(),
        router_port,
        overrides: read_overrides(root),
        max_replicas: options.max_replicas,
        instance: options.instance.clone(),
        public_domains: effective(&bound),
        slice: slice.unwrap_or_default(),
        deployed: options.deployed.clone().unwrap_or_default(),
        credentials: options.credentials.clone().unwrap_or_default(),
        preserved: options.preserved.clone().unwrap_or_default(),
        front: Front::RailwayFile,
    };
    let state_dir = state.dir.clone();
    let mut env = WorkspaceEnv {
        state,
        root,
        state_dir: &state_dir,
    };
    let mut planned = local::plan_local(&project, &inputs, &mut env).map_err(anyhow::Error::msg)?;
    if env.state.settle_ports(free) {
        planned = local::plan_local(&project, &inputs, &mut env).map_err(anyhow::Error::msg)?;
    }
    let outside = super::plan::host_paths_refused(&planned);
    if !outside.is_empty() {
        bail!("{}", super::plan::PlanErrors(outside));
    }
    // Spare addresses: bound to the plan's public services that have no domain given, kept, and the plan
    // made again with them when the binding changed.
    let mut overflow: Vec<String> = Vec::new();
    if !spares.is_empty() || !bound.is_empty() {
        let public: Vec<String> = planned
            .services
            .iter()
            .filter(|s| s.public_domain.is_some() && !given_domains.contains_key(&s.name))
            .map(|s| s.name.clone())
            .collect();
        let (next, left_out) = bind_spares(&spares, &bound, &public);
        overflow = left_out;
        if next != bound {
            bound = next;
            inputs.public_domains = effective(&bound);
            planned = local::plan_local(&project, &inputs, &mut env).map_err(anyhow::Error::msg)?;
        }
        env.state.set(
            "spareBound",
            (!bound.is_empty()).then(|| serde_json::to_value(&bound).unwrap_or(Value::Null)),
        );
    }
    for name in &overflow {
        let at = planned
            .services
            .iter()
            .find(|s| &s.name == name)
            .and_then(|s| s.public_domain.clone())
            .unwrap_or_default();
        planned.warnings.push(Note {
            subject: name.clone(),
            message: format!(
                "no spare public address is left for it ({} given, all bound): it is served at {at} only",
                spares.len()
            ),
            preserve: None,
        });
    }
    let state = env.state;
    state
        .save()
        .with_context(|| format!("Could not write {}", state.dir.join(STATE_FILE).display()))?;

    // How patient it was asked to be: Docker's healthcheck gives up after the timeout, so a longer wait reaches it.
    let stored = state.get("startTimeout").and_then(Value::as_f64);
    if let Some(seconds) = start_timeout_override(
        stored,
        super::base::settings::get()
            .start_timeout
            .map(|s| s.to_string())
            .as_deref(),
    )
    .filter(|s| *s > 0.0)
    {
        for service in &mut planned.services {
            if let Some(check) = service.healthcheck.as_mut()
                && (check.timeout_sec as f64) < seconds
            {
                check.timeout_sec = seconds.ceil() as u64;
            }
        }
    }
    if let Some(origins) = state
        .get("frameOrigins")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .filter(|o| !o.is_empty())
    {
        planned.router.frame_origins = Some(origins);
    }
    // Until `up` builds it, a code service's image is the one applied last.
    for service in &mut planned.services {
        let applied = state
            .get("applied")
            .and_then(|a| a.get(&service.key))
            .and_then(|s| s.get("image"))
            .and_then(Value::as_str)
            .filter(|i| !i.is_empty());
        if let (Some(_), Some(applied)) = (&service.build, applied) {
            service.image = applied.to_string();
        }
    }
    Ok(planned)
}

#[cfg(test)]
pub(crate) mod tests;

/// The refusal of a slice that names a service not built from source as `tree`. A function's code is its code file,
/// carried in the Railway file and run in the function's image, so a function is told so; every other kind is told
/// that nothing here says where its code is.
pub fn tree_refused(name: &str, kind: ServiceKind, image: &str) -> String {
    if kind == ServiceKind::Function {
        return format!(
            "Slice names {name} as tree, but {name} is a function: its code is its code file in the Railway file, run in the function's image ({}); a function is never built from the working tree. Name it in only, not tree, and it runs from the file's code.",
            if image.is_empty() { "(none)" } else { image },
        );
    }
    format!(
        "Slice names {name} as tree, but nothing here says where its code is: it runs the image {}. Describe it in .railway/railway.ts (a service named {name} with a root directory) and it is built from there.",
        if image.is_empty() { "(none)" } else { image },
    )
}
