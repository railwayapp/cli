//! Which edits need no build, and the pure rules around it.

use crate::commands::sandbox_daemon::base::pattern;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use super::plan::{DevReload, DevSpec, PlanView, ServiceView};
pub use crate::commands::sandbox_daemon::docker::output_watch::{
    WatcherWord, keep_why, last_run_of, reads_as_broken, watcher_verdict, watcher_word,
};

static FORCES_BUILD: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(
        r"^(?:package\.json|package-lock\.json|npm-shrinkwrap\.json|yarn\.lock|pnpm-lock\.yaml|pnpm-workspace\.yaml|bun\.lockb?|deno\.lock|deno\.jsonc?|requirements[^/]*\.txt|constraints[^/]*\.txt|pyproject\.toml|poetry\.lock|uv\.lock|Pipfile(?:\.lock)?|setup\.(?:py|cfg)|Gemfile(?:\.lock)?|composer\.(?:json|lock)|go\.(?:mod|sum|work)|Cargo\.(?:toml|lock)|mix\.(?:exs|lock)|pom\.xml|build\.gradle(?:\.kts)?|settings\.gradle(?:\.kts)?|gradle\.properties|Dockerfile(?:\.[^/]*)?|[^/]*\.dockerfile|\.dockerignore|railpack\.json|nixpacks\.toml|Procfile|mise\.toml|\.mise\.toml|\.tool-versions|\.nvmrc|\.node-version|\.bun-version|\.python-version|\.ruby-version|runtime\.txt|\.npmrc|\.yarnrc(?:\.yml)?)$",
    )
});
static DEPENDENCY_MANIFEST: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(
        r"^(?:package\.json|package-lock\.json|npm-shrinkwrap\.json|yarn\.lock|pnpm-lock\.yaml|bun\.lockb?|requirements[^/]*\.txt|constraints[^/]*\.txt)$",
    )
});
static MIGRATIONS_DIR: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(
        r"(?i)(^|/)(?:migrations?|migrate|db/migrate|prisma|drizzle|alembic|schema|seeds?)(/|$)",
    )
});

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// A manifest or lockfile an install in the dev container can follow. Pure.
pub fn dependency_manifest(path: &str) -> bool {
    DEPENDENCY_MANIFEST.is_match(base_name(path))
}

/// Whether a change to `path` (relative to a service's source) forces a real build even in dev mode. Pure.
pub fn forces_build(path: &str) -> bool {
    FORCES_BUILD.is_match(base_name(path))
}

/// Whether an edit of `path` is one the pre-deploy command must run for: a migrations-like directory, or a
/// file the command itself names. Pure.
pub fn pre_deploy_due(path: &str, pre_deploy: &[String]) -> bool {
    if MIGRATIONS_DIR.is_match(path) {
        return true;
    }
    pre_deploy
        .iter()
        .flat_map(|c| c.split_whitespace())
        .map(|w| strip_quotes(w.strip_prefix("./").unwrap_or(w)))
        .any(|w| w == path)
}

fn strip_quotes(word: &str) -> &str {
    let word = word.strip_prefix(['"', '\'']).unwrap_or(word);
    word.strip_suffix(['"', '\'']).unwrap_or(word)
}

static OWN_WATCH: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^(?:node --watch |bun --watch run |deno run --watch )"));

/// Whether a dev command is a runtime's own watch form of a start command. Pure.
pub fn own_watch_form(command: Option<&str>) -> bool {
    OWN_WATCH.is_match(command.unwrap_or(""))
}

static TEST_DIR: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"(?:^|/)(?:__tests__|tests?|spec)/"));
static TEST_FILE: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"\.(?:test|spec)\.[^/]+$"));
static PAPERS: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(r"(?i)(?:^|/)(?:README|CHANGELOG|LICENSE|CONTRIBUTING)(?:\.[^/]*)?$")
});

/// A path no running service loads: a test, or one of a repository's own papers. Pure.
pub fn never_loaded(path: &str) -> bool {
    TEST_DIR.is_match(path) || TEST_FILE.is_match(path) || PAPERS.is_match(path)
}

/// The daemon's own first sentence of a failure recorded because a watcher said the program exited.
pub const PROGRAM_EXITED: &str = "program exited under its dev command";

static CODE_FILE: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"(?i)\.(?:[cm]?[jt]s|[jt]sx)$"));

/// A file a JavaScript runtime imports as code, by its name. Pure.
pub fn imported_as_code(path: &str) -> bool {
    CODE_FILE.is_match(path)
}

/// The files a start or dev command names as its own, relative to the service's directory. Pure.
pub fn entry_files(commands: &[Option<&str>]) -> Vec<String> {
    let mut seen = Vec::new();
    for word in commands.iter().flatten().flat_map(|c| c.split_whitespace()) {
        let word = strip_quotes(word);
        let word = word.strip_prefix("./").unwrap_or(word);
        if imported_as_code(word) && !word.starts_with('-') && !seen.iter().any(|s| s == word) {
            seen.push(word.to_string());
        }
    }
    seen
}

static PROSE: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"(?i)\.(?:md|markdown|rst|adoc)$"));

/// A file no runtime imports as code: prose. Pure.
pub fn cannot_import(path: &str) -> bool {
    PROSE.is_match(path)
}

const LOCKFILE_OF: &[(&str, &str)] = &[
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
    ("yarn.lock", "yarn"),
    ("pnpm-lock.yaml", "pnpm"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
];

/// The lockfile's name when `path` is one (at any depth). Pure.
pub fn lockfile_named(path: &str) -> Option<&'static str> {
    let name = base_name(path);
    LOCKFILE_OF
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(n, _)| *n)
}

static INSTALLS: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^(npm|pnpm|yarn)\b"));

/// When `path` is the lockfile of another package manager than the one the service's in-place install runs:
/// (the lockfile's manager, the one that installs). Pure.
pub fn other_managers_lockfile(
    path: &str,
    install: Option<&str>,
) -> Option<(&'static str, String)> {
    let name = lockfile_named(path)?;
    let installs = INSTALLS.captures(install.unwrap_or(""))?[1].to_string();
    let lockfile = LOCKFILE_OF
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, m)| *m)?;
    (lockfile != installs).then_some((lockfile, installs))
}

/// One service an edit reaches without a build.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditTarget {
    pub key: String,
    pub name: String,
    /// The changed paths in this service's source, relative to it.
    pub paths: Vec<String>,
    pub reload: DevReload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unprobed: bool,
    pub entry: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    pub pre_deploy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_deploy_said: Option<String>,
    /// A manifest or lockfile changed: this install runs in the service's dev containers, then a restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// Every changed path is one the pre-deploy command runs for: the first of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only_pre_deploy: Option<String>,
}

impl EditTarget {
    /// A bare target, for tests.
    #[cfg(test)]
    pub fn new(key: &str) -> Self {
        EditTarget {
            key: key.into(),
            name: key.into(),
            paths: vec!["src/index.ts".into()],
            reload: DevReload::Watches,
            cron: None,
            unprobed: false,
            entry: Vec::new(),
            command: Some("bun --watch run src/index.ts".into()),
            own: false,
            pre_deploy: false,
            pre_deploy_said: None,
            install: None,
            only_pre_deploy: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EditKind {
    /// No image is built and nothing is planned.
    Sync,
    /// The daemon's apply.
    Build,
    /// Nothing that runs is made from what changed.
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditClass {
    pub kind: EditKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub targets: Vec<EditTarget>,
}

/// `context` relative to `root`: "" for the root itself, the rest for a path under
/// it, and something starting ".." otherwise.
fn relative_to(root: &str, context: &str) -> String {
    let root = root.trim_end_matches('/');
    let context = context.trim_end_matches('/');
    if context == root {
        String::new()
    } else if let Some(rest) = context.strip_prefix(&format!("{root}/")) {
        rest.to_string()
    } else {
        "..".into()
    }
}

/// What an edit of `paths` (relative to the root) needs, against the plan as last applied. `iac`: the
/// definition's directory; None when everything is beside it. Pure.
pub fn classify_edit(paths: &[String], plan: &PlanView, iac: Option<&str>) -> EditClass {
    let Some(iac) = iac else {
        return EditClass {
            kind: EditKind::Build,
            why: Some("the project's definition is at the root of the tree: any change may be a change to it".into()),
            targets: Vec::new(),
        };
    };
    let definition = iac.trim_end_matches('/');
    let mut targets: Vec<EditTarget> = Vec::new();
    let mut build: Option<String> = None;
    let unique: BTreeSet<&String> = paths.iter().collect();
    for path in unique {
        if path == definition || path.starts_with(&format!("{definition}/")) {
            build.get_or_insert_with(|| format!("{path} is the project's definition or beside it"));
            continue;
        }
        for service in &plan.services {
            let Some(inside) = path_in_service(&plan.root, service, path) else {
                continue;
            };
            let Some(dev) = &service.dev else {
                build.get_or_insert_with(|| {
                    format!(
                        "{} runs its image as built ({})",
                        service.name,
                        service.mode_chosen.as_deref().unwrap_or("no dev mode")
                    )
                });
                continue;
            };
            // A directory that stays the image's own in the container: what is under it is not what runs.
            if dev
                .keep
                .iter()
                .any(|name| inside == *name || inside.starts_with(&format!("{name}/")))
            {
                continue;
            }
            if let Some(why) = built_for(path, &inside, service, dev) {
                build.get_or_insert(why);
                continue;
            }
            let at = match targets.iter().position(|t| t.key == service.key) {
                Some(at) => at,
                None => {
                    targets.push(target_of(service, dev));
                    targets.len() - 1
                }
            };
            let target = &mut targets[at];
            if forces_build(&inside) {
                target.install = dev.install.clone();
            }
            target.paths.push(inside);
        }
    }
    if let Some(why) = build {
        return EditClass {
            kind: EditKind::Build,
            why: Some(why),
            targets: Vec::new(),
        };
    }
    for target in &mut targets {
        // Every target was made from one of the plan's services above.
        if let Some(service) = plan.services.iter().find(|s| s.key == target.key) {
            say_pre_deploy(target, service);
        }
    }
    EditClass {
        kind: if targets.is_empty() {
            EditKind::None
        } else {
            EditKind::Sync
        },
        why: None,
        targets,
    }
}

/// `path` as it is under the service's source directory ("" for the directory itself); None when it is not under it
/// (or the service has no source here).
fn path_in_service(root: &str, service: &ServiceView, path: &str) -> Option<String> {
    let context = service
        .build
        .as_ref()
        .map(|b| b.context.as_str())
        .or(service.fallback_context.as_deref())?;
    let directory = relative_to(root, context);
    if directory.starts_with("..") {
        None
    } else if directory.is_empty() {
        Some(path.to_string())
    } else if path == directory {
        Some(String::new())
    } else {
        path.strip_prefix(&format!("{directory}/"))
            .map(str::to_string)
    }
}

/// Why an edit of `path` (`inside` the service's source) is a build of the service's image: it changes what the
/// image is built from, or it is another package manager's lockfile.
fn built_for(path: &str, inside: &str, service: &ServiceView, dev: &DevSpec) -> Option<String> {
    if forces_build(inside) && !(dev.install.is_some() && dependency_manifest(inside)) {
        return Some(format!(
            "{path} changes what {}'s image is built from (a manifest, a lockfile or the builder's own input)",
            service.name
        ));
    }
    let (lockfile, installs) = other_managers_lockfile(inside, dev.install.as_deref())?;
    Some(format!(
        "{path} is {lockfile}'s lockfile and {} was built with {installs}: its image is built with {lockfile}, which the dev container does not have",
        service.name
    ))
}

/// A service an edit reaches, before its paths are added.
fn target_of(service: &ServiceView, dev: &DevSpec) -> EditTarget {
    let start_command = service
        .build
        .as_ref()
        .and_then(|b| b.start_command.as_deref());
    EditTarget {
        key: service.key.clone(),
        name: service.name.clone(),
        paths: Vec::new(),
        reload: dev.reload,
        cron: service.cron.clone(),
        unprobed: !service.has_healthcheck && service.cron.is_none(),
        entry: entry_files(&[
            dev.command.as_deref(),
            start_command,
            service.start.as_deref(),
        ]),
        command: dev.command.clone(),
        own: dev.reload == DevReload::Watches && own_watch_form(dev.command.as_deref()),
        pre_deploy: false,
        pre_deploy_said: None,
        install: None,
        only_pre_deploy: None,
    }
}

/// Whether the edit runs the service's pre-deploy command (a changed path it runs for), and what is said of it.
fn say_pre_deploy(target: &mut EditTarget, service: &ServiceView) {
    if service.pre_deploy.is_empty() || service.cron.is_some() {
        return;
    }
    let due = target
        .paths
        .iter()
        .find(|p| pre_deploy_due(p, &service.pre_deploy))
        .cloned();
    target.pre_deploy = due.is_some();
    if let Some(due) = &due
        && target.install.is_none()
        && target
            .paths
            .iter()
            .all(|p| pre_deploy_due(p, &service.pre_deploy))
    {
        target.only_pre_deploy = Some(due.clone());
    }
    target.pre_deploy_said = Some(match &due {
        Some(due) => format!("run: {due} changed"),
        None => format!(
            "skipped: no migration path and not the command's own file changed ({}{})",
            target
                .paths
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if target.paths.len() > 3 { ", ..." } else { "" }
        ),
    });
}

/// The lines kept of a service whose edit did not go live: the first (the daemon's sentence), then what says why
/// ([`keep_why`], twelve). Pure.
pub fn dev_failed_lines(lines: &[String]) -> Vec<String> {
    if lines.len() <= 13 {
        return lines.to_vec();
    }
    let mut out = vec![lines[0].clone()];
    out.extend(keep_why(&lines[1..], 12));
    out
}

#[cfg(test)]
mod keep_why_tests {
    use super::*;

    /// A node syntax error with a long stack: the kept lines hold the file, the caret and the SyntaxError line.
    #[test]
    fn a_syntax_error_with_a_long_stack_keeps_why() {
        let mut lines: Vec<String> = vec![
            "file:///app/web.js:3".into(),
            "const queue = connect(;".into(),
            "                      ^".into(),
            "".into(),
            "SyntaxError: Unexpected token ';'".into(),
        ];
        for n in 0..30 {
            lines.push(format!(
                "    at ModuleLoader.moduleStrategy (node:internal/modules/esm/translators:{n}:5)"
            ));
        }
        lines.push("Node.js v26.13.1".into());
        lines.push("Failed running 'web.js'. Waiting for file changes before restarting...".into());
        let kept = keep_why(&lines, 12);
        assert_eq!(kept.len(), 12);
        assert!(
            kept.iter()
                .any(|l| l.starts_with("SyntaxError: Unexpected token")),
            "{kept:#?}"
        );
        assert!(kept.iter().any(|l| l.contains("connect(;")), "{kept:#?}");
        let said = dev_failed_lines(
            &[
                vec!["web's dev server failed after the edit".to_string()],
                lines.clone(),
            ]
            .concat(),
        );
        assert!(said[0].starts_with("web's dev server failed"));
        assert!(
            said.iter().any(|l| l.starts_with("SyntaxError")),
            "{said:#?}"
        );
        // Seen in practice: stdout's watcher line first, an earlier line that reads as an error (a
        // request log naming "error"), then node's own output with its blank line. The SyntaxError line is kept,
        // with the file and the caret before it.
        let mut live: Vec<String> = vec![
            "GET /health 200 (no error)".into(),
            "Failed running 'web.js'. Waiting for file changes before restarting...".into(),
            "file:///app/web.js:5".into(),
            "const queue = connect(;".into(),
            "                      ^".into(),
            "".into(),
            "SyntaxError: Unexpected token ';'".into(),
        ];
        for frame in [
            "compileSourceTextModule (node:internal/modules/esm/utils:355:16)",
            "ModuleLoader.moduleStrategy (node:internal/modules/esm/translators:94:18)",
            "#translate (node:internal/modules/esm/loader:441:20)",
            "afterLoad (node:internal/modules/esm/loader:509:29)",
            "ModuleLoader.loadAndTranslate (node:internal/modules/esm/loader:514:12)",
            "#getOrCreateModuleJobAfterResolve (node:internal/modules/esm/loader:567:36)",
            "afterResolve (node:internal/modules/esm/loader:614:52)",
            "ModuleLoader.getOrCreateModuleJob (node:internal/modules/esm/loader:620:12)",
            "node:internal/modules/esm/loader:639:32",
            "TracingChannel.tracePromise (node:diagnostics_channel:582:22)",
        ] {
            live.push(format!("    at {frame}"));
        }
        live.extend(["".to_string(), "Node.js v26.13.1".to_string()]);
        for blanks_dropped in [false, true] {
            let input: Vec<String> = live
                .iter()
                .filter(|l| !blanks_dropped || !l.is_empty())
                .cloned()
                .collect();
            let kept = keep_why(&input, 12);
            let error = kept
                .iter()
                .position(|l| l.starts_with("SyntaxError: Unexpected token"))
                .expect("the error line");
            let place = kept
                .iter()
                .position(|l| l == "file:///app/web.js:5")
                .expect("the source location");
            let frame = kept
                .iter()
                .position(|l| l.trim_start().starts_with("at "))
                .unwrap();
            assert!(place < error && error < frame, "{kept:#?}");
        }
        // Nothing reads as an error: the last twelve, as before.
        let plain: Vec<String> = (0..20).map(|n| format!("line {n}")).collect();
        assert_eq!(keep_why(&plain, 12), plain[8..].to_vec());
    }
}

/// What a sync is doing in a service, in the words /state says while it does it.
pub mod sync_step {
    pub const PRE_DEPLOY: &str = "running the pre-deploy command";
    pub const INSTALL: &str = "installing dependencies in the dev container";
    pub const RELOAD: &str = "waiting for the dev server to reload";
    pub const RESTART: &str = "restarting on the edit";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvDiffers {
    Absent,
    Different,
}

/// A plan's variables against what a running container was started with. Names only. Pure. The result is
/// in the plan's order (`plan` is given as pairs for that reason).
pub fn env_against_running(
    plan: &[(String, String)],
    container: &[String],
) -> Vec<(String, EnvDiffers)> {
    let held: HashMap<&str, &str> = container
        .iter()
        .map(|entry| match entry.find('=') {
            Some(at) => (&entry[..at], &entry[at + 1..]),
            // `entry.indexOf("=")` is -1: the name is "" and the value is the whole entry.
            None => ("", entry.as_str()),
        })
        .collect();
    let mut differs = Vec::new();
    for (name, value) in plan {
        match held.get(name.as_str()) {
            None => differs.push((name.clone(), EnvDiffers::Absent)),
            Some(&"") if !value.is_empty() => differs.push((name.clone(), EnvDiffers::Absent)),
            Some(held) if *held != value.as_str() => {
                differs.push((name.clone(), EnvDiffers::Different))
            }
            _ => {}
        }
    }
    differs
}

/// Whether a service's running containers are of another configuration than the applied plan's: by
/// Compose's hash when both are known, otherwise by the variables. Pure.
pub fn behind_plan(
    running: &[Option<String>],
    wanted: Option<&str>,
    differs: &[(String, EnvDiffers)],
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

/// How a service that is behind the plan is described, as the middle of a sentence. Names only. Pure.
pub fn behind_said(differs: &[(String, EnvDiffers)]) -> String {
    let absent: Vec<&str> = differs
        .iter()
        .filter(|(_, h)| *h == EnvDiffers::Absent)
        .map(|(n, _)| n.as_str())
        .collect();
    let other: Vec<&str> = differs
        .iter()
        .filter(|(_, h)| *h == EnvDiffers::Different)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::sandbox_daemon::devmode::discover::{LaunchSaid, LaunchService};
    use crate::commands::sandbox_daemon::devmode::plan::tests::{dev, plan, run};
    use crate::commands::sandbox_daemon::devmode::plan::{BuildView, PlanMode};
    use crate::commands::sandbox_daemon::devmode::state::{DevSet, DevState};

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    // Dev mode: what is kept from the image, which paths force a build, and when the pre-deploy command runs on an edit.
    #[test]
    fn which_paths_force_a_build_and_when_pre_deploy_runs() {
        for path in [
            "package.json",
            "bun.lock",
            "bun.lockb",
            "packages/ui/package.json",
            "pnpm-lock.yaml",
            "requirements.txt",
            "requirements-dev.txt",
            "pyproject.toml",
            "uv.lock",
            "go.mod",
            "Cargo.lock",
            "Gemfile.lock",
            "Dockerfile",
            "Dockerfile.api",
            ".dockerignore",
            "railpack.json",
            "nixpacks.toml",
            "Procfile",
            ".nvmrc",
            "mise.toml",
        ] {
            assert!(forces_build(path), "{path}");
        }
        for path in [
            "src/index.ts",
            "README.md",
            "src/package.json.ts",
            "public/app.css",
            "docs/Dockerfiles.md",
        ] {
            assert!(!forces_build(path), "{path}");
        }
        assert!(pre_deploy_due(
            "migrations/0002_add.sql",
            &s(&["bun run migrate.ts"])
        ));
        assert!(pre_deploy_due(
            "db/migrate/2026.rb",
            &s(&["rake db:migrate"])
        ));
        assert!(pre_deploy_due(
            "prisma/schema.prisma",
            &s(&["npx prisma migrate deploy"])
        ));
        assert!(pre_deploy_due("migrate.ts", &s(&["bun run ./migrate.ts"])));
        assert!(!pre_deploy_due("src/index.ts", &s(&["bun run migrate.ts"])));
    }

    fn with_pre_deploy() -> crate::commands::sandbox_daemon::devmode::plan::PlanView {
        let mut p = plan();
        p.services[0].pre_deploy = s(&["bun run migrate.ts"]);
        dev(p, &DevState::default())
    }

    /// What an edit of `paths` needs, the definition under `.railway`.
    fn edit(paths: &[&str], made: &PlanView) -> EditClass {
        classify_edit(&s(paths), made, Some(".railway"))
    }

    /// The edit is a build, and its reason names `named` (the path, or the service).
    fn build_naming(edit: EditClass, named: &str) {
        assert_eq!(
            (edit.kind, edit.targets.len()),
            (EditKind::Build, 0),
            "{named}"
        );
        let why = edit.why.unwrap();
        assert!(why.contains(named), "{why}");
    }

    // Dev mode: which edits need no build: a sync when every path is in a mounted service and none forces a build;
    // else a build, and why.
    #[test]
    fn which_edits_need_no_build() {
        let made = with_pre_deploy();
        let sync = edit(&["api/src/index.ts", "web/server.js"], &made);
        assert_eq!(sync.kind, EditKind::Sync);
        let rows: Vec<_> = sync
            .targets
            .iter()
            .map(|t| {
                (
                    t.key.as_str(),
                    t.paths.clone(),
                    t.reload,
                    t.command.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "api",
                    s(&["src/index.ts"]),
                    DevReload::Watches,
                    Some("bun --watch run src/index.ts")
                ),
                (
                    "web",
                    s(&["server.js"]),
                    DevReload::Watches,
                    Some("node --watch server.js")
                )
            ]
        );
        // Only the service with a pre-deploy command says whether it runs; here it does not.
        let pre_deploy = |t: &EditTarget| (t.pre_deploy, t.pre_deploy_said.is_some());
        assert_eq!(
            (pre_deploy(&sync.targets[0]), pre_deploy(&sync.targets[1])),
            ((false, true), (false, false))
        );
        let migration = edit(&["api/migrations/0002.sql"], &made);
        let api = &migration.targets[0];
        assert_eq!(
            (
                migration.kind,
                pre_deploy(api),
                api.only_pre_deploy.as_deref()
            ),
            (EditKind::Sync, (true, true), Some("migrations/0002.sql"))
        );
        let with_code = edit(&["api/migrations/0002.sql", "api/src/index.ts"], &made);
        assert_eq!(with_code.targets[0].only_pre_deploy, None);
        for path in [
            "api/package.json",
            "api/bun.lock",
            "web/.dockerignore",
            "api/railpack.json",
        ] {
            build_naming(edit(&["api/src/index.ts", path], &made), path);
        }
        build_naming(edit(&[".railway/railway.ts"], &made), ".railway/railway.ts");
        assert_eq!(
            classify_edit(&s(&["api/src/index.ts"]), &made, None).kind,
            EditKind::Build
        );
        let mut forbid = DevState::default();
        forbid.set = Some(
            [(
                "web".to_string(),
                DevSet {
                    forbid: true,
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        );
        let mixed = dev(plan(), &forbid);
        build_naming(edit(&["web/server.js"], &mixed), "web");
        assert_eq!(edit(&["api/src/index.ts"], &mixed).kind, EditKind::Sync);
        assert_eq!(edit(&["README.md"], &made).kind, EditKind::None);
        assert_eq!(
            edit(&["api/node_modules/x/index.js", "api/dist"], &made).kind,
            EditKind::None
        );
    }

    // Dev mode: a file the program reads and does not import is not followed by a runtime's own watch form.
    #[test]
    fn own_watch_forms_and_never_loaded() {
        for c in [
            "node --watch server.js",
            "bun --watch run src/index.ts",
            "deno run --watch main.ts",
        ] {
            assert!(own_watch_form(Some(c)), "{c}");
        }
        for c in [
            Some("npm run dev"),
            Some("next dev"),
            Some("vite"),
            Some("python manage.py runserver"),
            Some("uvicorn main:app --reload"),
            Some("node server.js"),
            None,
        ] {
            assert!(!own_watch_form(c), "{c:?}");
        }
        for p in [
            "README.md",
            "docs/README",
            "LICENSE",
            "CHANGELOG.md",
            "src/app.test.ts",
            "src/app.spec.js",
            "test/helpers.js",
            "src/__tests__/a.js",
            "tests/fixtures/page.html",
        ] {
            assert!(never_loaded(p), "{p}");
        }
        for p in [
            "index.html",
            "content/post.md",
            "templates/home.ejs",
            "src/index.ts",
            "data/seed.json",
            "latest/app.js",
            "src/contest.js",
        ] {
            assert!(!never_loaded(p), "{p}");
        }
        let mut made = dev(plan(), &DevState::default());
        let edit = classify_edit(
            &s(&["web/index.html", "api/src/index.ts"]),
            &made,
            Some(".railway"),
        );
        let rows: Vec<_> = edit
            .targets
            .iter()
            .map(|t| (t.name.as_str(), t.command.as_deref(), t.own))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("api", Some("bun --watch run src/index.ts"), true),
                ("web", Some("node --watch server.js"), true)
            ]
        );
        made.services[1].dev.as_mut().unwrap().command = Some("npm run dev".into());
        let rows: Vec<_> = classify_edit(&s(&["web/index.html"]), &made, Some(".railway"))
            .targets
            .iter()
            .map(|t| (t.command.clone(), t.own))
            .collect();
        assert_eq!(rows, vec![(Some("npm run dev".to_string()), false)]);
    }

    // Dev mode: a manifest or lockfile change runs the service's install (how the edit is classified).
    #[test]
    fn a_manifest_change_is_an_install_or_a_build() {
        for p in [
            "package.json",
            "bun.lock",
            "packages/a/package.json",
            "requirements-dev.txt",
        ] {
            assert!(dependency_manifest(p), "{p}");
        }
        for p in [
            "Dockerfile",
            "railpack.json",
            ".nvmrc",
            "pyproject.toml",
            "go.mod",
            "src/package.json.ts",
        ] {
            assert!(!dependency_manifest(p), "{p}");
        }
        assert_eq!(
            other_managers_lockfile(
                "pnpm-lock.yaml",
                Some("npm install --no-package-lock --no-audit --no-fund")
            ),
            Some(("pnpm", "npm".to_string()))
        );
        assert_eq!(
            other_managers_lockfile("packages/a/yarn.lock", Some("pnpm install --no-lockfile")),
            Some(("yarn", "pnpm".to_string()))
        );
        for (path, install) in [
            ("package-lock.json", Some("npm install --no-package-lock")),
            ("yarn.lock", Some("yarn install --no-lockfile")),
            ("package.json", Some("npm install")),
            ("pnpm-lock.yaml", None),
            ("package-lock.json", Some("bun install --no-save")),
            ("src/index.ts", Some("npm install")),
        ] {
            assert_eq!(
                other_managers_lockfile(path, install),
                None,
                "{path} with {install:?}"
            );
        }
        assert_eq!(
            (
                lockfile_named("apps/web/pnpm-lock.yaml"),
                lockfile_named("package.json"),
                lockfile_named("bun.lockb")
            ),
            (Some("pnpm-lock.yaml"), None, Some("bun.lockb"))
        );

        let with_install = || LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                name: "x".into(),
                dir: ".".into(),
                install: Some("npm install".into()),
                start: Some("npm run start".into()),
                ..Default::default()
            })),
            ms: None,
        };
        let launches: HashMap<String, LaunchSaid> = [
            ("/project/api".to_string(), with_install()),
            ("/project/web".to_string(), with_install()),
        ]
        .into_iter()
        .collect();
        let made = run(
            plan(),
            &DevState::default(),
            PlanMode::Dev,
            &launches,
            true,
            None,
        );
        let manifest = edit(&["api/package.json", "api/src/index.ts"], &made);
        let rows: Vec<_> = manifest
            .targets
            .iter()
            .map(|t| (t.key.as_str(), t.paths.clone(), t.install.as_deref()))
            .collect();
        assert_eq!(
            (manifest.kind, rows),
            (
                EditKind::Sync,
                vec![(
                    "api",
                    s(&["package.json", "src/index.ts"]),
                    Some("bun install --no-save")
                )]
            )
        );
        assert_eq!(edit(&["api/src/index.ts"], &made).targets[0].install, None);
        assert_eq!(
            edit(&["api/package.json", "api/Dockerfile"], &made).kind,
            EditKind::Build
        );
        let mut npm_made = made.clone();
        npm_made.services[0].dev.as_mut().unwrap().install =
            Some("npm install --no-package-lock --no-audit --no-fund".into());
        build_naming(
            edit(&["api/package.json", "api/pnpm-lock.yaml"], &npm_made),
            "api/pnpm-lock.yaml",
        );
        assert_eq!(
            edit(&["api/package.json", "api/package-lock.json"], &npm_made).kind,
            EditKind::Sync
        );
        assert_eq!(edit(&["api/.nvmrc"], &made).kind, EditKind::Build);
        let mut docker_plan = plan();
        docker_plan.services[0].build = Some(BuildView {
            context: "/project/api".into(),
            builder: "dockerfile".into(),
            start_command: Some("bun run src/index.ts".into()),
            ..Default::default()
        });
        let docker = run(
            docker_plan,
            &DevState::default(),
            PlanMode::Dev,
            &launches,
            true,
            None,
        );
        assert_eq!(edit(&["api/package.json"], &docker).kind, EditKind::Build);
    }

    #[test]
    fn prose_and_broken_lines() {
        assert_eq!(
            [
                "a/NOTES.md",
                "x.MD",
                "docs/a.rst",
                "robots.txt",
                "a.mdx",
                "src/index.ts",
                "README"
            ]
            .map(cannot_import),
            [true, true, true, false, false, false, false]
        );
        assert!(!reads_as_broken(&s(&["Listening on :3000"])));
        for line in [
            "error: Cannot find module './x'",
            "SyntaxError: Unexpected token '}'",
            "Traceback (most recent call last):",
            "    at file:///app/src/index.ts:3:7",
            "panic: runtime error",
        ] {
            assert!(reads_as_broken(&s(&[line])), "{line}");
        }
    }

    // The gate that says a running service is behind the applied plan.
    #[test]
    fn the_gate_behind_the_plan() {
        let h = |x: &[Option<&str>]| x.iter().map(|v| v.map(String::from)).collect::<Vec<_>>();
        let absent = vec![("X".to_string(), EnvDiffers::Absent)];
        assert!(behind_plan(&h(&[Some("aaa")]), Some("bbb"), &[]));
        assert!(!behind_plan(&h(&[Some("bbb")]), Some("bbb"), &absent));
        assert!(behind_plan(
            &h(&[Some("bbb"), Some("aaa")]),
            Some("bbb"),
            &[]
        ));
        assert!(behind_plan(&h(&[None]), Some("bbb"), &absent));
        assert!(!behind_plan(&h(&[Some("aaa")]), None, &[]));
        assert!(!behind_plan(&[], Some("bbb"), &absent));
        let p = |x: &[(&str, &str)]| {
            x.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        };
        let differs = env_against_running(
            &p(&[
                ("LEDGER_SIGNING_KEY", "v1:stand-in"),
                ("DEFAULT_PLAN", "pro-tier"),
                ("PORT", "8080"),
                ("URL", "a=b=c"),
            ]),
            &s(&[
                "DEFAULT_PLAN=free",
                "PORT=8080",
                "URL=a=b=c",
                "PATH=/usr/bin",
            ]),
        );
        assert_eq!(
            differs,
            vec![
                ("LEDGER_SIGNING_KEY".to_string(), EnvDiffers::Absent),
                ("DEFAULT_PLAN".to_string(), EnvDiffers::Different)
            ]
        );
        assert_eq!(
            env_against_running(
                &p(&[("LEDGER_SIGNING_KEY", "v1:stand-in"), ("EMPTY", "")]),
                &s(&["LEDGER_SIGNING_KEY=", "EMPTY="])
            ),
            vec![("LEDGER_SIGNING_KEY".to_string(), EnvDiffers::Absent)]
        );
        let said = behind_said(&differs);
        let names = ["LEDGER_SIGNING_KEY", "DEFAULT_PLAN"];
        assert!(names.iter().all(|n| said.contains(*n)), "{said}");
        let values = ["v1:stand-in", "pro-tier", "free"];
        assert!(!values.iter().any(|v| said.contains(*v)), "{said}");
    }
}
