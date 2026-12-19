//! Finding a service's dev command: what `launch` says of the service's own root (Railway's build rules, answered in
//! process by magicpack, detect.rs), and what launch does not say (the engine's own watch form of the declared start
//! command, how a command reloads, the order of the candidates, and the form of an install that runs in a dev
//! container).
//!
//! launch's answer is read in its JSON shape, `{ services: [{ name, dir, runtimes: [...], ... }] }`; a directory that
//! holds nothing it knows answers `{"services":[]}`.

use crate::commands::stack_engine::base::lock::LockAnyway;
use crate::commands::stack_engine::base::pattern;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::plan::DevReload;

/// One language runtime of a service, as launch prints it (keys are launch's own, snake case).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchRuntime {
    pub language: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<LaunchPackageManager>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchPackageManager {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LaunchHealthcheck {
    Path { path: String },
    Command { command: String },
}

/// launch's answer for one service. Field order is launch's own, so it serializes the same.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchService {
    pub name: String,
    /// Relative to the directory discovered; "." is that directory itself.
    pub dir: String,
    pub runtimes: Vec<LaunchRuntime>,
    /// Names of the environment variables the source reads. Names only.
    pub env: Vec<String>,
    pub detected_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<LaunchHealthcheck>,
}

/// What launch said of a service's root, or why it said nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchSaid {
    Ok {
        /// Boxed: a service as launch describes it is large, and most answers say nothing.
        service: Option<Box<LaunchService>>,
        ms: Option<u64>,
    },
    No {
        reason: String,
    },
}

static LAUNCH_MEMO: LazyLock<Mutex<HashMap<PathBuf, (Instant, LaunchSaid)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// launch run on one service's root (kept for two seconds, because one apply asks several times), or why
/// there is no answer.
pub fn launch_at(context: &Path) -> LaunchSaid {
    if let Some((at, said)) = LAUNCH_MEMO.lock_anyway().get(context)
        && at.elapsed() < Duration::from_secs(2)
    {
        return said.clone();
    }
    // magicpack in process (detect.rs).
    let said = crate::commands::stack_engine::detect::discover_in_process(context);
    LAUNCH_MEMO
        .lock_anyway()
        .insert(context.to_path_buf(), (Instant::now(), said.clone()));
    said
}

// ---- the dev command rules ----

/// A service's source directory, as the rules read it.
pub trait DevFiles {
    fn exists(&self, path: &str) -> bool;
    fn read(&self, path: &str) -> Option<String>;
    /// Top-level entries, by name.
    fn entries(&self) -> Vec<String> {
        Vec::new()
    }
}

/// A source directory on disk: files over 1 MiB are not read.
pub struct SourceFiles(pub PathBuf);

impl DevFiles for SourceFiles {
    fn exists(&self, path: &str) -> bool {
        self.0.join(path).exists()
    }
    fn read(&self, path: &str) -> Option<String> {
        let file = self.0.join(path);
        // A file that is not there, or cannot be read, is not in the tree.
        let meta = std::fs::metadata(&file).ok()?;
        if meta.len() > 1024 * 1024 {
            return None;
        }
        std::fs::read_to_string(file).ok()
    }
    fn entries(&self) -> Vec<String> {
        std::fs::read_dir(&self.0)
            .map(|dir| {
                // An entry that cannot be read is not listed.
                dir.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Whose rule gave a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DevBy {
    Launch,
    Ours,
}

impl DevBy {
    pub fn as_str(self) -> &'static str {
        match self {
            DevBy::Launch => "launch",
            DevBy::Ours => "ours",
        }
    }
}

/// One candidate dev command (key order is what `/state` shows).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DevCommand {
    pub command: String,
    pub reload: DevReload,
    /// The rule that gave it, in words.
    pub rule: String,
    pub by: DevBy,
}

fn json_object(text: Option<String>) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str::<Value>(&text?) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

static ON_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    // JavaScript's `(?![\w-])` lookahead is a consumed `(?:[^\w-]|$)`: only existence is asked.
    pattern::compile(
        r"\b(?:next dev|nuxt dev|vite(?: dev)?|astro dev|remix (?:vite:)?dev|gatsby develop|ng serve|vinxi dev|rw dev|blitz dev|quasar dev|ionic serve|hugo server|docusaurus start|gridsome develop|sanity dev|payload dev|keystone dev|streamlit run|php artisan serve|php -S|symfony serve|rails s(?:erver)?|mix phx\.server|quarkus:dev|quarkusDev)(?:[^\w-]|$)",
    )
});
static WATCHES: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(
        r"(?:--watch\b|--reload\b|--hot\b|--autoreload\b|\bnodemon\b|\btsx watch\b|\bts-node-dev\b|\bflask run --debug\b|\bmanage\.py runserver\b|\bmkdocs serve\b|\beleventy --serve\b|\bcargo watch\b|\bwatchexec\b)",
    )
});
const ON_REQUEST_FRAMEWORKS: &[&str] = &[
    "next",
    "nextjs",
    "nuxt",
    "remix",
    "react-router",
    "sveltekit",
    "astro",
    "gatsby",
    "vite",
    "angular",
    "tanstack-start",
    "solid-start",
    "docusaurus",
    "rails",
    "laravel",
    "symfony",
    "phoenix",
    "streamlit",
];
// A script's name, then the arguments passed on to it (`bun run dev --host 0.0.0.0`, `npm run dev -- --port 3000`).
static PM_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(r"^(?:npm|pnpm|yarn|bun)(?:\s+run)?\s+([\w:.-]+)(?:\s+\S.*)?$")
});
static DENO_TASK: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^deno\s+task\s+([\w:.-]+)(?:\s+\S.*)?$"));
static SHELL_C: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^(?:/(?:usr/)?bin/)?(?:sh|bash|dash|ash|zsh)\s+-c\s"));
static ENV_ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^[A-Za-z_][A-Za-z0-9_]*=\S*\s+"));

/// The command a dev command line runs as its server: the script of `sh -c '…'` (its last step, after any `;`, `&&`
/// or `||`: `npm install && npm run dev` serves with `npm run dev`), without a leading `exec`, `env` or variable
/// assignments. A line that is not one of these is itself. Pure.
pub fn served_command(command: &str) -> String {
    let mut line = command.trim().to_string();
    // Bounded: a wrapper within a wrapper is read through, a few levels deep.
    for _ in 0..4 {
        let bare = without_prefixes(&line);
        let next = match shlex::split(&bare).as_deref() {
            Some([_, flag, script, ..]) if SHELL_C.is_match(&bare) && flag == "-c" => {
                last_step(script)
            }
            _ => bare,
        };
        if next == line {
            break;
        }
        line = next;
    }
    line
}

/// A command line without a leading `exec`, `env` or variable assignments. Pure.
fn without_prefixes(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let before = rest;
        rest = rest
            .strip_prefix("exec ")
            .or_else(|| rest.strip_prefix("env "))
            .unwrap_or(rest)
            .trim_start();
        if let Some(found) = ENV_ASSIGNMENT.find(rest) {
            rest = rest[found.end()..].trim_start();
        }
        if rest == before {
            return rest.to_string();
        }
    }
}

/// The last step of a shell script: what follows its last `;`, `&&`, `||` or newline outside quotes. Pure.
fn last_step(script: &str) -> String {
    let (mut quote, mut start) = (None::<char>, 0);
    let chars: Vec<(usize, char)> = script.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ';' | '\n') => start = at + 1,
            (None, '&' | '|') if chars.get(i + 1).map(|(_, n)| *n) == Some(c) => {
                start = chars[i + 1].0 + 1;
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    script[start..].trim().to_string()
}
static DEV_SCRIPT_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^dev(?::|$)|^(?:watch|serve)$"));

/// What an edit needs under `command`: its own words first; a script run through a package manager is read
/// through to what it runs; then the framework; a script called `dev` is taken to watch; anything else does
/// not notice a change. Pure.
pub fn reload_class(
    command: &str,
    framework: Option<&str>,
    files: Option<&dyn DevFiles>,
) -> DevReload {
    let told = |text: &str| {
        if WATCHES.is_match(text) {
            Some(DevReload::Watches)
        } else if ON_REQUEST.is_match(text) {
            Some(DevReload::OnRequest)
        } else {
            None
        }
    };
    if let Some(own) = told(command) {
        return own;
    }
    // A command given through a shell (`sh -c 'exec bun run dev --host 0.0.0.0'`) reloads as what it runs.
    let served = served_command(command);
    let trimmed = served.as_str();
    let script = PM_SCRIPT
        .captures(trimmed)
        .or_else(|| DENO_TASK.captures(trimmed))
        .map(|c| c[1].to_string());
    if let Some(script) = script {
        let scripts = files.and_then(|files| {
            json_object(files.read("package.json"))
                .and_then(|pkg| pkg.get("scripts").cloned())
                .or_else(|| {
                    json_object(files.read("deno.json"))
                        .or_else(|| json_object(files.read("deno.jsonc")))
                        .and_then(|deno| deno.get("tasks").cloned())
                })
        });
        let through = scripts
            .as_ref()
            .and_then(|s| s.get(&script))
            .and_then(Value::as_str)
            .and_then(told);
        if let Some(through) = through {
            return through;
        }
        if framework.is_some_and(|f| ON_REQUEST_FRAMEWORKS.contains(&f)) {
            return DevReload::OnRequest;
        }
        return if DEV_SCRIPT_NAME.is_match(&script) {
            DevReload::Watches
        } else {
            DevReload::None
        };
    }
    DevReload::None
}

static PM_START: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^(?:npm|pnpm|yarn|bun)(?:\s+run)?\s+start$"));
static SHELL_OPERATOR: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"[;&|<>()`$]"));
static ENTRY_FILE: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"\.(?:[cm]?[jt]sx?)$"));

/// OURS: the runtime's own watch form of the declared start command, for a plain entry point. Pure.
pub fn watch_form_of(start: Option<&str>, files: &dyn DevFiles) -> Option<DevCommand> {
    let trimmed = start.unwrap_or("").trim();
    let mut command = trimmed
        .strip_prefix("exec")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(str::trim_start)
        .unwrap_or(trimmed)
        .to_string();
    if PM_START.is_match(&command) {
        command = json_object(files.read("package.json"))
            .and_then(|pkg| pkg.get("scripts").and_then(|s| s.get("start")).cloned())
            .map(|v| match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .unwrap_or_default()
            .trim()
            .to_string();
    }
    if command.is_empty() || SHELL_OPERATOR.is_match(&command) {
        return None;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    let entry = |word: Option<&&str>| {
        word.is_some_and(|w| {
            ENTRY_FILE.is_match(w) && files.exists(w.strip_prefix("./").unwrap_or(w))
        })
    };
    if words[0] == "bun" && !words.contains(&"--watch") && !words.contains(&"--hot") {
        let rest = if words.get(1) == Some(&"run") {
            &words[2..]
        } else {
            &words[1..]
        };
        if entry(rest.first()) {
            return Some(DevCommand {
                command: format!("bun --watch run {}", rest.join(" ")),
                reload: DevReload::Watches,
                rule: format!("bun's own watch form of the start command ({command})"),
                by: DevBy::Ours,
            });
        }
    }
    if words[0] == "node" && !words.iter().any(|w| w.starts_with("--watch")) {
        let at = words
            .iter()
            .enumerate()
            .position(|(i, w)| i > 0 && !w.starts_with('-'));
        if let Some(at) = at.filter(|at| *at > 0)
            && entry(words.get(at))
        {
            let mut out = vec!["node", "--watch"];
            out.extend(&words[1..]);
            return Some(DevCommand {
                command: out.join(" "),
                reload: DevReload::Watches,
                rule: format!("node's own watch form of the start command ({command})"),
                by: DevBy::Ours,
            });
        }
    }
    if words[0] == "deno"
        && words.get(1) == Some(&"run")
        && !words.contains(&"--watch")
        && entry(words.last())
    {
        let mut out = vec!["deno", "run", "--watch"];
        out.extend(&words[2..]);
        return Some(DevCommand {
            command: out.join(" "),
            reload: DevReload::Watches,
            rule: format!("deno's own watch form of the start command ({command})"),
            by: DevBy::Ours,
        });
    }
    None
}

static NODE_PM: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^(?:npm|pnpm|yarn|bun)\b"));
static RUNS_BUN: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^(?:exec\s+)?bun\b"));
static NPM_INSTALL: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^npm (?:install|ci|i)\b"));
static PNPM_INSTALL: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^pnpm (?:install|i)\b"));
static YARN_INSTALL: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^yarn(?: install)?\b"));
static BUN_INSTALL: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^bun (?:install|i)\b"));
static PIP_INSTALL: LazyLock<Regex> =
    LazyLock::new(|| pattern::compile(r"^pip install -r [\w./-]+$"));

/// The install of a service's dependencies as it can run in its dev container, where the source is mounted
/// and the dependency directory is the container's own: the same install with the person's lockfile left
/// unwritten. `install` is launch's; `runs` is the command the service runs. None for a form not known to
/// work that way (a manifest change is then a real image build). Pure.
pub fn install_in_place(install: Option<&str>, runs: Option<&str>) -> Option<String> {
    let text = install.unwrap_or("").trim();
    let node = NODE_PM.is_match(text);
    if node && RUNS_BUN.is_match(runs.unwrap_or("").trim()) {
        return Some("bun install --no-save".into());
    }
    if NPM_INSTALL.is_match(text) {
        return Some("npm install --no-package-lock --no-audit --no-fund".into());
    }
    // pnpm with no store named opens a temporary file in the read-only project directory (EROFS, seen live):
    // its store is named, inside node_modules, which is the container's own.
    if PNPM_INSTALL.is_match(text) {
        return Some(
            "pnpm install --no-lockfile --store-dir node_modules/.pnpm-store --config.confirmModulesPurge=false".into(),
        );
    }
    if YARN_INSTALL.is_match(text) {
        return Some("yarn install --no-lockfile --non-interactive".into());
    }
    if BUN_INSTALL.is_match(text) {
        return Some("bun install --no-save".into());
    }
    if PIP_INSTALL.is_match(text) {
        return Some(text.to_string());
    }
    None
}

/// Everything found for one service: launch's answer, and every candidate command with its rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DevDetection {
    pub launch: Option<LaunchService>,
    pub launch_said: Option<String>,
    pub start: Option<String>,
    pub candidates: Vec<DevCommand>,
    pub install: Option<String>,
}

/// The candidates, in order: launch's dev command when it reloads by itself; the engine's watch form of the declared
/// start command; launch's dev command that does not reload. A service whose declared start command is its own (not
/// the repo's start) runs that instead of launch's dev command: its watch form, else the command as is. No answer
/// from launch: no second rule set. Pure.
pub fn detect_dev(said: &LaunchSaid, files: &dyn DevFiles, start: Option<&str>) -> DevDetection {
    let service = match said {
        LaunchSaid::Ok { service, .. } => service.as_deref(),
        LaunchSaid::No { .. } => None,
    };
    let theirs = service.and_then(|service| {
        service.dev.as_ref().map(|dev| DevCommand {
            command: dev.clone(),
            reload: reload_class(dev, service.framework.as_deref(), Some(files)),
            rule: format!(
                "launch's dev command{}",
                service
                    .framework
                    .as_ref()
                    .map(|f| format!(" (framework {f})"))
                    .unwrap_or_default()
            ),
            by: DevBy::Launch,
        })
    });
    let watch = watch_form_of(start, files);
    // A start command of the service's own (not the repo's start) runs instead of launch's dev command: its watch
    // form, else the command itself.
    let repo_start = json_object(files.read("package.json")).and_then(|pkg| {
        pkg.get("scripts")?
            .get("start")?
            .as_str()
            .map(str::to_string)
    });
    let own_start = start
        .map(str::trim)
        .filter(|s| !s.is_empty() && !PM_START.is_match(s))
        .filter(|s| repo_start.as_deref().map(str::trim) != Some(*s));
    let reloads = theirs.as_ref().is_some_and(|t| t.reload != DevReload::None);
    let ordered = match own_start {
        Some(own) => {
            let as_is = theirs.as_ref().map(|_| DevCommand {
                command: own.to_string(),
                reload: reload_class(
                    own,
                    service.and_then(|s| s.framework.as_deref()),
                    Some(files),
                ),
                rule: "the service's own start command".into(),
                by: DevBy::Ours,
            });
            [watch.or(as_is), None]
        }
        _ if reloads => [theirs, watch],
        _ => [watch, theirs],
    };
    let mut candidates: Vec<DevCommand> = Vec::new();
    for each in ordered.into_iter().flatten() {
        if !candidates.iter().any(|known| known.command == each.command) {
            candidates.push(each);
        }
    }
    DevDetection {
        launch: service.cloned(),
        launch_said: match said {
            LaunchSaid::No { reason } => Some(reason.clone()),
            LaunchSaid::Ok { service: None, .. } => {
                Some("launch found no service at this service's root".into())
            }
            _ => None,
        },
        start: start.filter(|s| !s.is_empty()).map(str::to_string),
        candidates,
        install: service.and_then(|s| s.install.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    pub struct Tree(pub BTreeMap<String, String>);
    impl DevFiles for Tree {
        fn exists(&self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
    }
    fn tree(files: &[(&str, &str)]) -> Tree {
        Tree(
            files
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn pkg_start(start: &str) -> String {
        format!(r#"{{"scripts":{{"start":"{start}"}}}}"#)
    }

    // Ours: the runtime's own watch form of the DECLARED start command, for a plain entry point
    #[test]
    fn ours_the_watch_form() {
        let api_pkg = pkg_start("bun run src/index.ts");
        let api = tree(&[("package.json", &api_pkg), ("src/index.ts", "")]);
        let form = |files: &Tree, start: &str| watch_form_of(Some(start), files).map(|c| c.command);
        assert_eq!(
            form(&api, "bun run src/index.ts").as_deref(),
            Some("bun --watch run src/index.ts")
        );
        assert_eq!(
            form(&api, "bun src/index.ts").as_deref(),
            Some("bun --watch run src/index.ts")
        );
        assert_eq!(
            form(&api, "bun run start").as_deref(),
            Some("bun --watch run src/index.ts")
        );
        assert_eq!(
            form(
                &tree(&[("package.json", "{}"), ("server.js", "")]),
                "node server.js"
            )
            .as_deref(),
            Some("node --watch server.js")
        );
        assert_eq!(
            form(
                &tree(&[("server.mjs", "")]),
                "exec node --enable-source-maps ./server.mjs"
            )
            .as_deref(),
            Some("node --watch --enable-source-maps ./server.mjs")
        );
        assert_eq!(
            form(&tree(&[("main.ts", "")]), "deno run -A main.ts").as_deref(),
            Some("deno run --watch -A main.ts")
        );
        assert_eq!(
            watch_form_of(Some("node server.js"), &tree(&[("server.js", "")])),
            Some(DevCommand {
                command: "node --watch server.js".into(),
                reload: DevReload::Watches,
                rule: "node's own watch form of the start command (node server.js)".into(),
                by: DevBy::Ours
            })
        );
        let all = tree(&[("server.js", ""), ("src/index.ts", ""), ("main.py", "")]);
        for start in [
            "node server.js && echo done",
            "node --watch server.js",
            "bun --hot src/index.ts",
            "node missing.js",
            "npm run build",
            "./bin/server",
            "python main.py",
            "",
        ] {
            assert_eq!(watch_form_of(Some(start), &all), None, "{start}");
        }
    }

    // How a dev command reloads: by its own words, through the script it runs, by the framework
    #[test]
    fn how_a_dev_command_reloads() {
        for command in [
            "npx next dev",
            "pnpm exec vite dev",
            "vite",
            "bundle exec bin/rails server",
            "php artisan serve",
            "php -S 0.0.0.0:8000 -t public",
            "mix phx.server",
            "mvn quarkus:dev",
            "streamlit run app.py",
        ] {
            assert_eq!(
                reload_class(command, None, None),
                DevReload::OnRequest,
                "{command}"
            );
        }
        for command in [
            "node --watch server.js",
            "bun --hot src/index.ts",
            "uvicorn main:app --reload --host 0.0.0.0",
            "flask run --debug",
            "python manage.py runserver",
            "nest start --watch",
            "nodemon server.js",
            "tsx watch src/index.ts",
        ] {
            assert_eq!(
                reload_class(command, None, None),
                DevReload::Watches,
                "{command}"
            );
        }
        for command in [
            "python main.py",
            "go run .",
            "cargo run",
            "bundle exec ruby app.rb",
            "./gradlew bootRun",
            "mix run --no-halt",
            "vitest",
            "next build",
        ] {
            assert_eq!(
                reload_class(command, None, None),
                DevReload::None,
                "{command}"
            );
        }
        let scripts = |dev: &str| {
            tree(&[(
                "package.json",
                &format!(r#"{{"scripts":{{"dev":"{dev}","start":"node server.js"}}}}"#),
            )])
        };
        assert_eq!(
            reload_class("npm run dev", None, Some(&scripts("vite --port 3000"))),
            DevReload::OnRequest
        );
        assert_eq!(
            reload_class(
                "pnpm run dev",
                None,
                Some(&scripts("tsx watch src/index.ts"))
            ),
            DevReload::Watches
        );
        assert_eq!(
            reload_class(
                "deno task dev",
                None,
                Some(&tree(&[(
                    "deno.json",
                    r#"{"tasks":{"dev":"deno run --watch main.ts"}}"#
                )]))
            ),
            DevReload::Watches
        );
        assert_eq!(
            reload_class(
                "npm run dev",
                Some("next"),
                Some(&scripts("node scripts/dev.js"))
            ),
            DevReload::OnRequest
        );
        assert_eq!(
            reload_class("npm run dev", None, Some(&scripts("node scripts/dev.js"))),
            DevReload::Watches
        );
        assert_eq!(
            reload_class("turbo run dev --filter=web", None, None),
            DevReload::None
        );
        assert_eq!(
            reload_class("npm run start", None, Some(&scripts("x"))),
            DevReload::None
        );
        // The lookahead: a word that only begins like a dev server is not one.
        assert_eq!(
            reload_class("vite-node run.ts", None, None),
            DevReload::None
        );
    }

    // A dev command given through a shell, or with arguments for its script, reloads as what it runs: a Vite server set
    // as `sh -c 'exec bun run dev --host 0.0.0.0 --port $PORT'` serves an edit itself and is not restarted for it.
    #[test]
    fn a_dev_command_through_a_shell_or_with_arguments_reloads_as_what_it_runs() {
        let scripts = |dev: &str| {
            tree(&[(
                "package.json",
                &format!(r#"{{"scripts":{{"dev":"{dev}","start":"node server.js"}}}}"#),
            )])
        };
        let vite = scripts("vite dev");
        for command in [
            "sh -c 'exec bun run dev --host 0.0.0.0 --port $PORT'",
            "sh -c ': x; exec bun run dev --host 0.0.0.0 --port $PORT'",
            "/bin/bash -c \"npm install && npm run dev -- --port 3000\"",
            "bun run dev --host 0.0.0.0",
            "npm run dev -- --port 3000",
            "exec pnpm dev",
            "PORT=3000 HOST=0.0.0.0 yarn dev",
            "env NODE_ENV=development npm run dev",
        ] {
            assert_eq!(
                reload_class(command, None, Some(&vite)),
                DevReload::OnRequest,
                "{command}"
            );
        }
        assert_eq!(
            reload_class(
                "sh -c 'bun run dev --port 4000'",
                None,
                Some(&scripts("tsx watch src/index.ts"))
            ),
            DevReload::Watches
        );
        for command in [
            "sh -c 'python main.py'",
            "sh -c 'npm run dev; node worker.js'",
            "bun run start --port 3000",
            "sh -c 'exec node server.js'",
            "bun src/index.ts --port 3000",
        ] {
            assert_eq!(
                reload_class(command, None, Some(&vite)),
                DevReload::None,
                "{command}"
            );
        }
        assert_eq!(
            served_command("sh -c 'a=\"x;y\" && exec bun run dev'"),
            "bun run dev"
        );
        assert_eq!(served_command("node server.js"), "node server.js");
    }

    // A start command of the service's own runs instead of the repo's dev script: its watch form, else as is
    // (restarted on an edit); with no start command, or the repo's own start, the dev script comes first as before.
    #[test]
    fn a_services_own_start_command_over_the_repos_dev_script() {
        let repo = tree(&[
            (
                "package.json",
                r#"{"scripts":{"dev":"tsx watch server.ts","start":"node server.js"}}"#,
            ),
            ("server.js", ""),
            ("worker.js", ""),
        ]);
        let launch = LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                dev: Some("npm run dev".into()),
                ..Default::default()
            })),
            ms: None,
        };
        let first = |start: Option<&str>| {
            detect_dev(&launch, &repo, start)
                .candidates
                .first()
                .map(|c| (c.command.clone(), c.reload))
        };
        let worker = r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#;
        assert_eq!(first(Some(worker)), Some((worker.into(), DevReload::None)));
        assert_eq!(
            detect_dev(&launch, &repo, Some(worker)).candidates.len(),
            1,
            "the repo's dev script is not used for it"
        );
        for start in [
            None,
            Some(""),
            Some("npm start"),
            Some("pnpm start"),
            Some("bun run start"),
            Some("node server.js"),
        ] {
            assert_eq!(
                first(start),
                Some(("npm run dev".into(), DevReload::Watches)),
                "{start:?}"
            );
        }
        assert_eq!(
            first(Some("node worker.js")),
            Some(("node --watch worker.js".into(), DevReload::Watches))
        );
        // The same when the repo's dev command does not reload by itself.
        let quiet = LaunchSaid::Ok {
            service: Some(Box::new(LaunchService {
                dev: Some("node server.js".into()),
                ..Default::default()
            })),
            ms: None,
        };
        let commands = |start: &str| {
            detect_dev(&quiet, &repo, Some(start))
                .candidates
                .into_iter()
                .map(|c| (c.command, c.reload))
                .collect::<Vec<_>>()
        };
        assert_eq!(commands(worker), [(worker.to_string(), DevReload::None)]);
        assert_eq!(
            commands("node worker.js"),
            [("node --watch worker.js".to_string(), DevReload::Watches)]
        );
    }

    // Dev mode: a manifest or lockfile change runs the service's install (the `install_in_place` half)
    #[test]
    fn install_in_place_forms() {
        assert_eq!(
            install_in_place(Some("npm install"), None).as_deref(),
            Some("npm install --no-package-lock --no-audit --no-fund")
        );
        assert_eq!(
            install_in_place(Some("npm ci"), Some("node --watch server.js")).as_deref(),
            Some("npm install --no-package-lock --no-audit --no-fund")
        );
        assert_eq!(
            install_in_place(Some("npm install"), Some("bun --watch run src/index.ts")).as_deref(),
            Some("bun install --no-save")
        );
        let pnpm = "pnpm install --no-lockfile --store-dir node_modules/.pnpm-store --config.confirmModulesPurge=false";
        assert_eq!(
            install_in_place(Some("pnpm install --frozen-lockfile"), None).as_deref(),
            Some(pnpm)
        );
        assert_eq!(
            install_in_place(Some("bun install"), None).as_deref(),
            Some("bun install --no-save")
        );
        assert_eq!(
            install_in_place(Some("pnpm i"), None).as_deref(),
            Some(pnpm)
        );
        assert_eq!(
            install_in_place(Some("yarn install --frozen-lockfile"), None).as_deref(),
            Some("yarn install --no-lockfile --non-interactive")
        );
        assert_eq!(
            install_in_place(Some("yarn"), None).as_deref(),
            Some("yarn install --no-lockfile --non-interactive")
        );
        assert_eq!(install_in_place(Some("poetry install"), None), None);
        assert_eq!(
            install_in_place(Some("pip install -r requirements.txt"), None).as_deref(),
            Some("pip install -r requirements.txt")
        );
        for other in [
            None,
            Some(""),
            Some("bundle install"),
            Some("pip install -r requirements.txt && make"),
            Some("go mod download"),
        ] {
            assert_eq!(install_in_place(other, None), None, "{other:?}");
        }
    }
}
