//! The workspace's Railway file.
//!
//! - `POST /railway-file {}`: `.railway/railway.ts` of the workspace evaluated (`{ file, root, project: { name,
//!   resources }, ms }`), and the git remote with any credentials cut (what the hosted `sandbox-project` reads). An
//!   evaluation that fails is `{ error }`. Evaluated by [`planlocal::evaluate_confined`] and put back into the
//!   planner's definition by planlocal.rs.
//! - Planning from the file: with no environment, the file alone; beside an environment's snapshot with
//!   `truth: "file"` (every sandbox with forked data), the file decides what runs and the snapshot gives what each
//!   deployment ran, the forked data's credentials and the values `preserve()` takes. `--tree` names for services the
//!   file describes are said, not refused; a name the file does not describe is refused. A plan handed in to
//!   `/plan/up` stays as it was handed in.
//! - The lend: the file imports `railway/iac`; a fresh clone has no node_modules and ESM ignores NODE_PATH. The CLI
//!   carries that one module (`lend/railway-iac.js`: `dist/iac/index.js` of the `railway` package 3.20.3, MIT, 17 KB,
//!   node built-ins only, byte-identical to the published file: sha256 below) and writes it once into a directory of
//!   its own outside the workspace. The evaluating `node` gets a resolve hook that answers `railway/...` from there
//!   only when the repository's own resolution fails, and a load hook that reads `.railway/railway.{ts,js}` as an ES
//!   module. Carried rather than fetched: it is small, it has no dependencies, a sandbox may not reach npm, and a
//!   carried copy cannot change under a pinned version. Needs `node` 22.6 or newer on PATH. Not lent: the package's
//!   root export (the API client); a Railway file imports `railway/iac`.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

use super::base::file::{read_json, write_private};
use super::base::hash::sha256_hex;
use super::base::json::Json;
use super::base::paths::Paths;
use super::base::reply::Reply;
use super::plan::{LocalPlan, Note, PlanOptions, Truth};
use super::planlocal::{self, WorkspaceOptions, WorkspaceState};

/// The route.
pub const RAILWAY_FILE_ROUTE: &str = "/railway-file";

/// The `railway` package whose `iac` module is lent.
pub const LEND_VERSION: &str = "3.20.3";
/// sha256 of `dist/iac/index.js` of that version, as published.
pub const LEND_SHA256: &str = "6f20dc48fe6d7936d26a7e54b803100b51327910e64774d21c95a85c3d2589d2";
const LEND_MODULE: &str = include_str!("lend/railway-iac.js");
const LEND_LICENSE: &str = include_str!("lend/LICENSE");

/// Where the lent package is kept: outside the workspace, so that evaluating a Railway file changes nothing under
/// the project directory. `RAILWAY_DEV_LEND_DIR` when set, else `~/.cache/railway/dev/lend/railway-<version>`, else a directory
/// of this user's under the system's temporary directory.
pub fn lend_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RAILWAY_DEV_LEND_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let named = format!("railway-{LEND_VERSION}");
    match std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        Some(home) => PathBuf::from(home)
            .join(".cache")
            .join("railway")
            .join("dev")
            .join("lend")
            .join(named),
        None => std::env::temp_dir()
            .join(format!("railway-dev-lend-{}", nix::unistd::getuid()))
            .join(named),
    }
}

/// [`ensure_lend_in`] at [`lend_dir`]. Under the shared temporary directory (no HOME), the lend's directory is used only when it is this user's own and nobody
/// else may write it: another user cannot have put or swap the module node loads.
pub fn ensure_lend() -> Option<PathBuf> {
    let dir = lend_dir();
    let shared = std::env::var_os("RAILWAY_DEV_LEND_DIR").is_none_or(|d| d.is_empty())
        && std::env::var_os("HOME").is_none_or(|h| h.is_empty());
    if shared {
        super::base::paths::private_dir(dir.parent()?).ok()?;
    }
    ensure_lend_in(&dir)
}

/// Writes the lent package into `base` (once; again when what is there is not the carried bytes) and answers the
/// file the evaluator resolves `railway` beside (`<base>/package.json`), or `None` when it cannot be written.
pub fn ensure_lend_in(base: &Path) -> Option<PathBuf> {
    let base = base.to_path_buf();
    let package = base.join("node_modules").join("railway");
    let module = package.join("dist").join("iac").join("index.js");
    let have = std::fs::read(&module).ok().map(|b| sha256_hex(&b));
    if have.as_deref() != Some(LEND_SHA256) {
        let manifest = json!({
            "name": "railway",
            "version": LEND_VERSION,
            "type": "module",
            "license": "MIT",
            "exports": { "./iac": { "import": "./dist/iac/index.js", "default": "./dist/iac/index.js" } },
        });
        // Each file written whole through a new, randomly named temporary file: a link planted at a fixed name
        // cannot redirect a write.
        write_private(
            &package.join("package.json"),
            format!("{}\n", serde_json::to_string_pretty(&manifest).ok()?),
        )
        .ok()?;
        write_private(&package.join("LICENSE"), LEND_LICENSE).ok()?;
        write_private(&module, LEND_MODULE).ok()?;
        write_private(&base.join("package.json"), "{\"private\":true}\n").ok()?;
        // Checked again as it is handed to node: what is there now is the module carried.
        let written = std::fs::read(&module).ok()?;
        if sha256_hex(&written) != LEND_SHA256 {
            return None;
        }
    }
    Some(base.join("package.json"))
}

/// The CLI `railway/iac` asks for its version when the CLI evaluates it: this executable, unless set (a test's stand-in).
pub static CLI_FOR_LEND: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// A Railway file found and evaluated.
#[derive(Debug, Clone, PartialEq)]
pub struct Evaluated {
    pub file: PathBuf,
    /// The directory that holds `.railway/`: the root code services build from.
    pub root: PathBuf,
    /// `{ name, resources }`.
    /// The definition, `{ name, resources }`, every object in the order the file wrote it.
    pub project: Json,
    pub ms: u64,
}

/// `evaluateAsync(findConfigFile(project_dir), { environment })`, lent the `railway` package from `state_dir`.
/// Blocking (a child `node`): call it off the runtime's threads.
pub fn evaluate(project_dir: &Path, environment: &str) -> Result<Evaluated, String> {
    let started = Instant::now();
    let file = planlocal::find_config_file(project_dir).map_err(|e| e.to_string())?;
    let lend = ensure_lend();
    let evaluated = planlocal::evaluate_confined(&file, environment, lend.as_deref()).map_err(|error| {
        let said = format!("{error:#}");
        if said.contains("Cannot find package 'railway'") || said.contains("The Railway TypeScript SDK is not installed") {
            format!("{} imports \"railway/iac\", but the package is not installed. Run `npm install railway` next to it.", file.display())
        } else {
            let detail = said.trim_start_matches("node failed to evaluate IaC file.").trim();
            format!("Could not evaluate {}:\n{}", file.display(), if detail.is_empty() { "node exited with an error" } else { detail })
        }
    })?;
    let project = planlocal::definition_from_graph(&evaluated.graph, &evaluated.output);
    if !project
        .get("resources")
        .is_some_and(|r| r.as_array().is_some())
    {
        return Err(format!(
            "{} did not return project(name, {{ resources }}).",
            file.display()
        ));
    }
    let root = planlocal::project_root(&file);
    // The feed draws a service the slice leaves out from these (publish.rs `describe`).
    remember(&root, &project);
    Ok(Evaluated {
        root,
        file,
        project,
        ms: started.elapsed().as_millis() as u64,
    })
}

/// The repository's remote, with any credentials in it cut (`https://user:token@host/…` -> `https://host/…`).
pub fn remote_of(root: &Path) -> Option<String> {
    let out = super::base::git_safe::read(
        root,
        &["config", "--get", "remote.origin.url"],
        super::plan::local::GIT_LIMIT,
    )
    .unwrap_or_default();
    let url = out.trim().to_string();
    (!url.is_empty()).then(|| cut_credentials(&url))
}

/// Pure half of [`remote_of`].
pub fn cut_credentials(url: &str) -> String {
    static USERINFO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(r"^([A-Za-z][A-Za-z0-9+.-]*://)[^@/]*@")
    });
    USERINFO.replace(url, "$1").into_owned()
}

/// The environment a route evaluates under: the body's, else the one the plan in force was made for, else `local`.
fn environment_of(state_dir: &Path, body: &Value) -> String {
    body.get("environment")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .or_else(|| super::plan::read_applied_up(state_dir).and_then(|a| a.options.environment))
        .unwrap_or_else(|| "local".into())
}

/// `POST /railway-file {}`: `{ where, file, root, project, ms, remote? }`, or `{ where, error, file? }`.
pub async fn route(
    paths: &Paths,
    where_: Value,
    body: Value,
    _id: Option<String>,
) -> anyhow::Result<Reply> {
    let (project_dir, state_dir) = (paths.project.clone(), paths.state.clone());
    let environment = environment_of(&state_dir, &body);
    let answer = tokio::task::spawn_blocking(move || {
        let evaluated = evaluate(&project_dir, &environment);
        let remote = remote_of(&project_dir);
        (evaluated, remote)
    })
    .await
    .map_err(|e| anyhow::anyhow!("the evaluation did not end: {e}"))?;
    let fields = match answer {
        (Ok(evaluated), remote) => {
            let mut fields = json!({
                "ok": true,
                "file": evaluated.file.to_string_lossy(),
                "root": evaluated.root.to_string_lossy(),
                "project": evaluated.project,
                "ms": evaluated.ms,
            });
            if let Some(remote) = remote {
                fields["remote"] = json!(remote);
            }
            fields
        }
        (Err(error), remote) => {
            let mut fields = json!({ "ok": false, "error": error });
            if let Some(remote) = remote {
                fields["remote"] = json!(remote);
            }
            fields
        }
    };
    Ok(Reply::with_where(where_, 200, fields))
}

/// What a plan from the file is made with: the options in force (the document's or the last applied), and the
/// environment's facts when the file is the truth beside a snapshot.
pub struct FromFile<'a> {
    pub project_dir: &'a Path,
    pub state_dir: &'a Path,
    pub options: PlanOptions,
    /// The snapshot as read (`environment.json`), for `--truth file` beside it.
    pub facts: Option<&'a Value>,
    /// The same snapshot in the order it was written (`start.environment.json`): what follows its order (the notes
    /// of what is not emulated, in its variables' order) follows it. None: the facts' own order.
    pub written: Option<&'a Json>,
    /// The snapshot's path, for `fromEnvironment` in `applied-up.json`.
    pub snapshot_file: Option<String>,
    /// Service keys with a running container (their ports stay theirs).
    pub running: HashSet<String>,
}

/// The plan from the workspace's file: the file evaluated (lent), then planned with the ports and secrets
/// kept in `S/state.json`, beside the environment's facts when given. Returns the plan and the options
/// `applied-up.json` keeps (`file`, `truth`). Blocking.
pub fn plan_from_file(input: FromFile) -> Result<(LocalPlan, PlanOptions), String> {
    let environment = input
        .options
        .environment
        .clone()
        .unwrap_or_else(|| "local".into());
    let evaluated = evaluate(input.project_dir, &environment)?;
    // --tree with the file's truth: a service the file describes is said, one it does not is refused.
    let described: Vec<String> = evaluated
        .project
        .get("resources")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("type").and_then(Json::as_str) == Some("service"))
        .filter_map(|r| r.get("name").and_then(Json::as_str).map(str::to_string))
        .collect();
    let mut tree_notes: Vec<Note> = Vec::new();
    if let Some(dirs) = input.options.tree_dirs.as_ref().filter(|d| !d.is_empty()) {
        let unknown: Vec<&String> = dirs
            .keys()
            .filter(|name| !described.contains(name))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "--tree <service>=<directory> says where a service's code is when the environment decides what runs; with --truth file the IaC file says it, and it describes no service named {}.",
                unknown
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for name in dirs.keys() {
            tree_notes.push(Note { subject: name.clone(), message: "already built from the code in this workspace: the Railway file says where its code is, so naming it as under edit changes nothing. An edit to it runs at the next start.".into(), preserve: None });
        }
    }
    let converted = input.facts.map(|facts| match input.written {
        Some(written) => super::plan::snapshot::to_project_in_order(facts, written),
        None => super::plan::snapshot::to_project(facts),
    });
    let options = WorkspaceOptions {
        environment: environment.clone(),
        max_replicas: input.options.max_replicas.unwrap_or(2),
        instance: None,
        public_domains: input
            .options
            .public_domains
            .clone()
            .filter(|d| !d.is_empty()),
        spare_domains: input.options.spare_domains.clone(),
        slice: input.options.slice.clone(),
        start_timeout: input.options.start_timeout.map(|s| s as f64),
        frame_origins: input.options.frame_origins.clone(),
        running: input.running,
        deployed: converted.as_ref().map(|c| c.deployed.clone()),
        credentials: converted.as_ref().map(|c| c.credentials.clone()),
        preserved: converted.as_ref().map(|c| c.written.clone()),
    };
    let mut state =
        WorkspaceState::open_in(input.state_dir, &evaluated.root, options.running.clone())
            .map_err(|e| e.to_string())?;
    let mut plan = planlocal::plan_with_state(
        &evaluated.project,
        &evaluated.root,
        &mut state,
        &options,
        &super::plan::snapshot::port_free,
    )
    .map_err(|e| format!("{e:#}"))?;
    let names: Vec<String> = plan.services.iter().map(|s| s.name.clone()).collect();
    if let Some(converted) = &converted {
        plan.not_emulated.extend(
            converted
                .notes
                .iter()
                .filter(|n| n.subject == "shared" || names.contains(&n.subject))
                .cloned(),
        );
    }
    plan.not_emulated.extend(
        tree_notes
            .into_iter()
            .filter(|n| names.contains(&n.subject)),
    );
    let applied = PlanOptions {
        file: Some(evaluated.file.to_string_lossy().into_owned()),
        environment: Some(environment),
        max_replicas: Some(options.max_replicas),
        truth: input.facts.map(|_| Truth::File),
        from_environment: input.facts.and(input.snapshot_file),
        ..input.options
    };
    Ok((plan, applied))
}

/// Whether the workspace itself holds a Railway file.
pub fn has_file(project_dir: &Path) -> bool {
    planlocal::CONFIG_FILES
        .iter()
        .any(|name| project_dir.join(".railway").join(name).exists())
}

/// Whether the plan in force is the workspace's Railway file's. The file is what runs unless an environment is linked
/// and the truth is the environment's; a sandbox's start links an environment only with forked data and then says
/// `--truth file`, so in a sandbox the file is the truth whenever there is one. The engine applies with its own file
/// and truth and takes only the slice, trees, public domains, start timeout and frame origins from an `up`:
/// - no Railway file in the workspace: never the file;
/// - nothing applied yet (no `applied-up.json`): the file;
/// - the plan in force was the file's (`applied-up.json` names `file`), or its truth is `file` beside a snapshot:
///   the file, beside that snapshot's facts;
/// - the plan in force came from an environment's snapshot with the environment's truth: the snapshot's (the file is
///   not read), except a snapshot with no service at all (an empty workspace's start): an environment that names
///   nothing decides nothing, and the file is the truth from the moment there is one; the Compose project stays the
///   one that runs;
/// - a plan handed in to `/plan/up` as a plan (no `file`, no snapshot): it stays as handed in.
pub enum Source {
    /// The plan in force is not the file's.
    Applied,
    /// The file's, with these options and facts; `keep_slug`: the Compose project that runs.
    File {
        /// Boxed: the options are most of the variant's size.
        options: Box<PlanOptions>,
        facts: Option<Value>,
        /// The snapshot as written, when `start.environment.json` holds it.
        written: Option<Json>,
        snapshot_file: Option<String>,
        keep_slug: Option<String>,
    },
}

/// [`Source`] for this workspace now. Reads small files only.
pub fn source(project_dir: &Path, state_dir: &Path) -> Source {
    if !has_file(project_dir) {
        return Source::Applied;
    }
    let Some(applied) = super::plan::read_applied_up(state_dir).map(|a| a.options) else {
        return Source::File {
            options: Box::default(),
            facts: None,
            written: None,
            snapshot_file: None,
            keep_slug: None,
        };
    };
    let snapshot_file = state_dir.join(super::plan::snapshot::SNAPSHOT_FILE);
    let facts: Option<Value> = applied
        .from_environment
        .as_ref()
        .and_then(|_| read_json(&snapshot_file));
    // The snapshot as the start document wrote it, for its order; the facts above are the same snapshot read.
    let written: Option<Json> = facts
        .as_ref()
        .and_then(|_| {
            std::fs::read_to_string(state_dir.join(super::plan::snapshot::START_SNAPSHOT_FILE)).ok()
        })
        .and_then(|t| Json::parse(&t).ok());
    let keep = || {
        super::plan::read_applied_document(state_dir)
            .ok()
            .flatten()
            .map(|p| p.slug)
    };
    if applied.file.is_some() || applied.truth == Some(Truth::File) {
        return Source::File {
            options: Box::new(PlanOptions {
                file: None,
                truth: None,
                ..applied
            }),
            facts,
            written,
            snapshot_file: Some(snapshot_file.to_string_lossy().into_owned()),
            keep_slug: keep(),
        };
    }
    let empty = facts.as_ref().is_some_and(|f| {
        f.get("services")
            .and_then(Value::as_array)
            .is_none_or(|s| s.is_empty())
    });
    if applied.from_environment.is_some() && empty {
        return Source::File {
            options: Box::new(PlanOptions {
                file: None,
                truth: None,
                slice: None,
                from_environment: None,
                ..applied
            }),
            facts: None,
            written: None,
            snapshot_file: None,
            keep_slug: keep(),
        };
    }
    Source::Applied
}

/// Where the plan in force comes from, in words a tool can say (`POST /plan/source`, http.rs): [`source`]'s own
/// decision, read anew at each asking, with the Railway file found and the linked environment's names.
///
/// `{ kind: "file" | "environment" | "handed-in", why, railwayFile: ".railway/<name>" | null, environment?: { id,
/// name, project?: { id, name } } }`. `why`: `no-file`, `nothing-applied`, `file-named`, `truth-file`,
/// `truth-environment`, `empty-environment`, and `handed-in` (a plan handed in as a plan while a file is there: the
/// plan stays). With no file and nothing applied, nothing is in force yet: `handed-in` / `nothing-applied` (the plan
/// will be the one handed to `/plan/up`).
pub fn source_said(project_dir: &Path, state_dir: &Path) -> Value {
    let file = planlocal::CONFIG_FILES
        .iter()
        .find(|name| project_dir.join(".railway").join(name).exists())
        .map(|name| format!(".railway/{name}"));
    let applied = super::plan::read_applied_up(state_dir).map(|a| a.options);
    let environment = applied.as_ref().and_then(|a| a.from_environment.as_ref()).and_then(|_| read_json::<Value>(&state_dir.join(super::plan::snapshot::SNAPSHOT_FILE))).and_then(|facts| {
        let env = facts.get("environment")?;
        let mut out = serde_json::json!({ "id": env.get("id").cloned().unwrap_or(Value::Null), "name": env.get("name").cloned().unwrap_or(Value::Null) });
        if let Some(project) = facts.get("project") {
            out["project"] = serde_json::json!({ "id": project.get("id").cloned().unwrap_or(Value::Null), "name": project.get("name").cloned().unwrap_or(Value::Null) });
        }
        Some(out)
    });
    let linked = applied
        .as_ref()
        .is_some_and(|a| a.from_environment.is_some());
    let (kind, why) = match (&file, &applied, source(project_dir, state_dir)) {
        (None, None, _) => ("handed-in", "nothing-applied"),
        (None, Some(_), _) => (if linked { "environment" } else { "handed-in" }, "no-file"),
        (Some(_), None, _) => ("file", "nothing-applied"),
        (Some(_), Some(a), Source::File { .. }) => (
            "file",
            if a.file.is_some() {
                "file-named"
            } else if a.truth == Some(Truth::File) {
                "truth-file"
            } else {
                "empty-environment"
            },
        ),
        (Some(_), Some(_), Source::Applied) => {
            if linked {
                ("environment", "truth-environment")
            } else {
                ("handed-in", "handed-in")
            }
        }
    };
    let mut said = serde_json::json!({ "kind": kind, "why": why, "railwayFile": file });
    if let Some(environment) = environment {
        said["environment"] = environment;
    }
    said
}

/// The plan from the file when [`source`] says the file is the truth: the plan and the options `applied-up.json` keeps.
/// `None`: the plan in force stays. Blocking.
pub fn plan_for_reapply(
    project_dir: &Path,
    state_dir: &Path,
    running: HashSet<String>,
) -> Option<Result<(LocalPlan, PlanOptions), String>> {
    let Source::File {
        options,
        facts,
        written,
        snapshot_file,
        keep_slug,
    } = source(project_dir, state_dir)
    else {
        return None;
    };
    let planned = plan_from_file(FromFile {
        project_dir,
        state_dir,
        options: *options,
        facts: facts.as_ref(),
        written: written.as_ref(),
        snapshot_file,
        running,
    });
    Some(planned.map(|(mut plan, options)| {
        if let Some(slug) = keep_slug {
            plan.slug = slug;
        }
        (plan, options)
    }))
}

/// Every resource of the Railway file as last evaluated, per project root: what `describe` draws a service the
/// slice leaves out from (`source.evaluated.project.resources`; publish.rs `describe`). Set at each evaluation.
static RESOURCES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<Json>>>,
> = std::sync::LazyLock::new(Default::default);

/// Keeps the evaluated project's `resources`, in the file's order, for the plans made from that root.
fn remember(root: &Path, project: &Json) {
    let resources = project
        .get("resources")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    RESOURCES
        .lock_anyway()
        .insert(root.to_string_lossy().into_owned(), resources);
}

/// For tests: [`remember`] of a definition, as an evaluation would keep it.
#[cfg(test)]
pub fn remember_resources(root: &Path, project: &Json) {
    remember(root, project);
}

/// The resources kept for the plans made from `root`, in the file's order; none when its file was never evaluated
/// here.
pub fn declared_resources(root: &str) -> Vec<Json> {
    RESOURCES
        .lock_anyway()
        .get(root)
        .cloned()
        .unwrap_or_default()
}

/// For tests: a stand-in CLI that says its version as this one would (the test binary does not answer `--version`).
#[cfg(test)]
pub fn stand_in_cli() {
    let path = std::env::temp_dir().join(format!("rsd-cli-{}.sh", std::process::id()));
    if !path.exists() {
        let _ = std::fs::write(
            &path,
            format!("#!/bin/sh\necho railway {}\n", env!("CARGO_PKG_VERSION")),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
    }
    let _ = CLI_FOR_LEND.set(path);
}

#[cfg(test)]
pub(crate) mod tests;
