use std::path::Path;

use serde_json::Value;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    dir_string, parse_mise_toml, parse_tool_versions, read_text, strip_version_prefix,
};
use crate::magicpack::types::{Commands, DirContext, Language, PackageManagerInfo, RuntimeInfo};

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.deno_json && !files.deno_jsonc {
        return None;
    }

    // Read deno.json/deno.jsonc
    let config_name = if files.deno_json {
        "deno.json"
    } else {
        "deno.jsonc"
    };
    let raw = read_text(fs, &dir.join(config_name));
    let config: Option<Value> = raw.as_deref().and_then(|s| serde_json::from_str(s).ok());

    // -- Language --
    let language = Language::TypeScript;

    // -- Runtime --
    let (version, source) = detect_deno_version(dir, files, fs);

    let runtime = RuntimeInfo {
        name: "deno".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: "deno".into(),
        version: None,
    };

    // -- Framework --
    let framework = config.as_ref().and_then(detect_framework);

    // -- Main file --
    let main_file = detect_main_file(dir, fs);

    // -- Commands --
    let tasks = config.as_ref().and_then(|cfg| cfg.get("tasks"));
    let has_task = |name: &str| {
        tasks
            .and_then(|t| t.get(name))
            .and_then(|v| v.as_str())
            .is_some()
    };

    let start = if has_task("start") {
        Some("deno task start".into())
    } else {
        main_file
            .as_ref()
            .map(|f| format!("deno run --allow-all {f}"))
    };

    let build = if has_task("build") {
        Some("deno task build".into())
    } else {
        main_file.as_ref().map(|f| format!("deno cache {f}"))
    };

    let dev = if has_task("dev") {
        Some("deno task dev".into())
    } else {
        None
    };

    let commands = Commands {
        install: None,
        build,
        start,
        dev,
    };

    // -- Deploy profile (railpack parity) --
    let deploy = deploy::deno::profile(&deploy::deno::Facts {
        main_file: main_file.clone().or_else(|| first_script_file(dir, fs)),
        requested_version: deploy::versions::app_mise_version(dir, fs, &["deno"], &[]),
    });

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(language),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: None,
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck: None,
        env: Vec::new(),
        system_deps: Vec::new(),
    })
}

/// Railpack's main-file fallback: the first *.{ts,js,mjs,mts} in the app when
/// no root main.* candidate exists.
fn first_script_file(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    let entries = fs.read_dir(dir).ok()?;
    let mut names: Vec<String> = entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.name.clone())
        .filter(|n| {
            [".ts", ".js", ".mjs", ".mts"]
                .iter()
                .any(|ext| n.ends_with(ext))
        })
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Detect Deno version from version files, in priority order.
fn detect_deno_version(
    dir: &Path,
    files: &DirFiles,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .deno-version
    if files.deno_version {
        if let Some(raw) = read_text(fs, &dir.join(".deno-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".deno-version".into()));
            }
        }
    }

    // 2. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "deno") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 3. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "deno") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Detect framework from deno.json imports map.
fn detect_framework(config: &Value) -> Option<String> {
    // Check imports map for framework specifiers
    let imports = config.get("imports").and_then(|v| v.as_object())?;

    let patterns: &[(&str, &str)] = &[
        ("$fresh/", "fresh"),
        ("@hono/", "hono"),
        ("hono/", "hono"),
        ("@oak/oak", "oak"),
        ("oak/", "oak"),
    ];

    for (pattern, name) in patterns {
        if imports.keys().any(|k| k.contains(pattern))
            || imports
                .values()
                .filter_map(|v| v.as_str())
                .any(|v| v.contains(pattern))
        {
            return Some((*name).into());
        }
    }

    None
}

/// Detect the main entry file for the Deno project.
fn detect_main_file(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    let candidates = ["main.ts", "main.js", "main.mjs", "main.mts"];
    for name in &candidates {
        if fs.read_file(&dir.join(name)).is_ok() {
            return Some((*name).into());
        }
    }
    None
}
