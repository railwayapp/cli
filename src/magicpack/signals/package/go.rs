// Static Regex patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, dir_string, parse_mise_toml, parse_tool_versions, read_text,
    strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, GoConfig, Language, LanguageConfig, PackageManagerInfo, RuntimeInfo,
};

static GO_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^go[ \t]+([0-9]+\.[0-9]+(?:\.[0-9]+)?)").unwrap());

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.go_mod && !files.go_work {
        return None;
    }

    let go_mod = read_text(fs, &dir.join("go.mod"));

    // -- Runtime version --
    let go_mod_str = go_mod.as_deref().unwrap_or("");
    let (version, source) = detect_go_version(dir, files, go_mod_str, fs);

    let runtime = RuntimeInfo {
        name: "go".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: "go".into(),
        version: None,
    };

    // -- Dependencies from go.mod require block --
    let deps = go_mod
        .as_deref()
        .map(collect_require_deps)
        .unwrap_or_default();

    let dep_refs: Vec<&str> = deps.iter().map(|s| s.as_str()).collect();

    // -- Framework --
    let framework_patterns: &[(&str, &str)] = &[
        ("github.com/gin-gonic/gin", "gin"),
        ("github.com/labstack/echo", "echo"),
        ("github.com/go-chi/chi", "chi"),
        ("github.com/gofiber/fiber", "fiber"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns).map(String::from);

    // -- CGO detection --
    let cgo_deps: &[&str] = &["mattn/go-sqlite3", "cznic/sqlite"];
    let cgo = dep_refs
        .iter()
        .any(|d| cgo_deps.iter().any(|c| d.contains(c)));

    // -- System deps --
    let mut system_deps = vec!["ca-certificates".to_string(), "tzdata".to_string()];
    if cgo {
        for dep in &["gcc", "g++", "libc6-dev"] {
            system_deps.push(dep.to_string());
        }
    }

    // -- Binary target --
    let binary_target = if files.has_cmd_dir {
        detect_cmd_target(dir, fs)
    } else {
        None
    };

    // -- Commands (Go always gets defaults) --
    let build_cmd = match binary_target.as_deref() {
        Some(target) => format!("go build -ldflags=\"-w -s\" -o app {target}"),
        None => "go build -ldflags=\"-w -s\" -o app .".into(),
    };

    let dev_cmd = match binary_target.as_deref() {
        Some(target) => format!("go run {target}"),
        None => "go run .".into(),
    };

    let commands = Commands {
        install: None,
        build: Some(build_cmd),
        start: Some("./app".into()),
        dev: Some(dev_cmd),
    };

    // -- Language config --
    let language_config = LanguageConfig::Go(GoConfig {
        cgo,
        binary_target,
        workspace: files.go_work,
    });

    // -- Deploy profile (railpack parity) --
    let deploy = deploy::go::profile(&deploy::go::Facts {
        go_mod: files.go_mod,
        go_work: files.go_work,
        root_go_files: has_root_go_files(dir, fs),
        cmd_dirs: list_cmd_dirs(dir, fs),
        workspace_pkgs_with_main: workspace_pkgs_with_main(dir, files, fs),
        has_main_go: fs.read_file(&dir.join("main.go")).is_ok(),
        requested_version: deploy::versions::app_mise_version(dir, fs, &["go", "golang"], &[])
            .or_else(|| go_mod_version(go_mod_str)),
    });

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Go),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck: None,
        env: Vec::new(),
        system_deps,
    })
}

/// Raw `go X[.Y[.Z]]` directive from go.mod — railpack's only source-file
/// version input for go (it does not read .go-version).
fn go_mod_version(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|line| {
        GO_VERSION_RE
            .captures(line.trim())
            .and_then(|caps| caps.get(1))
            .map(|v| v.as_str().to_string())
    })
}

fn has_root_go_files(dir: &Path, fs: &dyn FileSystem) -> bool {
    fs.read_dir(dir)
        .map(|entries| entries.iter().any(|e| !e.is_dir && e.name.ends_with(".go")))
        .unwrap_or(false)
}

/// All cmd/<name> directories, sorted — railpack builds the first one
/// regardless of whether it contains a main.go.
fn list_cmd_dirs(dir: &Path, fs: &dyn FileSystem) -> Vec<String> {
    let Ok(entries) = fs.read_dir(&dir.join("cmd")) else {
        return Vec::new();
    };
    let mut dirs: Vec<String> = entries
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| e.name.clone())
        .collect();
    dirs.sort();
    dirs
}

/// go.work `use` entries (file order) that contain a main.go.
fn workspace_pkgs_with_main(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Vec<String> {
    if !files.go_work {
        return Vec::new();
    }
    let Some(content) = read_text(fs, &dir.join("go.work")) else {
        return Vec::new();
    };
    parse_go_work_use(&content)
        .into_iter()
        .filter(|pkg| fs.read_file(&dir.join(pkg).join("main.go")).is_ok())
        .collect()
}

/// Parse `use` entries from go.work: both block (`use ( ./a ./b )`) and
/// single-line (`use ./a`) forms, with `./` prefixes stripped.
fn parse_go_work_use(content: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    let mut in_use = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("use (") || trimmed == "use (" {
            in_use = true;
            continue;
        }
        if in_use {
            if trimmed == ")" {
                in_use = false;
                continue;
            }
            if !trimmed.is_empty() && !trimmed.starts_with("//") {
                pkgs.push(trimmed.trim_start_matches("./").to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("use ")
            && !rest.contains('(')
        {
            pkgs.push(rest.trim().trim_start_matches("./").to_string());
        }
    }
    pkgs
}

/// Extract Go version from .go-version, go.mod, .tool-versions, or .mise.toml.
fn detect_go_version(
    dir: &Path,
    files: &DirFiles,
    go_mod: &str,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .go-version
    if files.go_version_file {
        if let Some(raw) = read_text(fs, &dir.join(".go-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".go-version".into()));
            }
        }
    }

    // 2. go.mod "go X.Y.Z"
    for line in go_mod.lines() {
        if let Some(caps) = GO_VERSION_RE.captures(line.trim()) {
            if let Some(v) = caps.get(1) {
                return (Some(v.as_str().to_string()), Some("go.mod".into()));
            }
        }
    }

    // 3. .tool-versions (supports both "golang" and "go" keys)
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "golang")
                .or_else(|| parse_tool_versions(&content, "go"))
            {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 4. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "go") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Collect module paths from `require (...)` block in go.mod.
fn collect_require_deps(go_mod: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let mut in_require = false;

    for line in go_mod.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("require (") || trimmed == "require (" {
            in_require = true;
            continue;
        }
        if in_require {
            if trimmed == ")" {
                in_require = false;
                continue;
            }
            // Lines like: github.com/gin-gonic/gin v1.9.1
            if let Some(module) = trimmed.split_whitespace().next() {
                if !module.starts_with("//") {
                    deps.push(module.to_string());
                }
            }
        }
        // Single-line require: require github.com/foo v1.0.0
        if trimmed.starts_with("require ") && !trimmed.contains('(') {
            let rest = &trimmed["require ".len()..];
            if let Some(module) = rest.split_whitespace().next() {
                deps.push(module.to_string());
            }
        }
    }
    deps
}

/// Find the first cmd/ subdirectory with a main.go.
fn detect_cmd_target(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    let cmd_dir = dir.join("cmd");
    let entries = fs.read_dir(&cmd_dir).ok()?;
    for entry in &entries {
        if entry.is_dir {
            let main_go = cmd_dir.join(&entry.name).join("main.go");
            if fs.read_file(&main_go).is_ok() {
                return Some(format!("./cmd/{}", entry.name));
            }
        }
    }
    None
}
