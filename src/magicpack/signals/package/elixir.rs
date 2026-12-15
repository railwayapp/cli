// Static Regex patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    dir_string, parse_mise_toml, parse_tool_versions, read_text, strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, ElixirConfig, EnvVar, Healthcheck, Language, LanguageConfig,
    PackageManagerInfo, RuntimeInfo,
};

/// Matches `elixir: "~> 1.17"` in mix.exs.
static ELIXIR_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"elixir:[ \t]*"~>[ \t]*([0-9]+\.[0-9]+)"#).unwrap());

/// Matches `{:phoenix, "~> 1.7"}` style deps in mix.exs.
static MIX_DEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\{:([a-zA-Z0-9_]+),"#).unwrap());

/// Matches `app: :my_app` in mix.exs.
static MIX_APP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"app:[ \t]+:([a-zA-Z0-9_]+)").unwrap());

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.mix_exs {
        return None;
    }

    let mix_exs = read_text(fs, &dir.join("mix.exs"))?;

    // -- Runtime version --
    let (version, source) = detect_elixir_version(dir, files, &mix_exs, fs);

    let runtime = RuntimeInfo {
        name: "elixir".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: "mix".into(),
        version: None,
    };

    // -- Dependencies --
    let deps = collect_mix_deps(&mix_exs);
    let dep_refs: Vec<&str> = deps.iter().map(|s| s.as_str()).collect();

    // -- Framework --
    let has_phoenix = dep_refs.contains(&"phoenix");
    let framework = if has_phoenix {
        Some("phoenix".to_string())
    } else {
        None
    };

    // -- App name from mix.exs (needed for start command) --
    let app_name = MIX_APP_RE
        .captures(&mix_exs)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string());

    // -- Assets deploy detection --
    let has_assets_deploy = mix_exs.contains("assets.deploy");

    // -- Commands --
    let install = Some("mix deps.get --only prod".into());

    // Build: compile + assets.deploy (if present) + release
    let mut build_parts = vec!["mix compile".to_string()];
    if has_assets_deploy {
        build_parts.push("mix assets.deploy".into());
    }
    build_parts.push("mix release".into());
    let build = Some(build_parts.join(" && "));

    // Start: use release binary
    let start = app_name
        .as_deref()
        .map(|name| format!("_build/prod/rel/{name}/bin/{name} start"));

    let dev = if has_phoenix {
        Some("mix phx.server".into())
    } else {
        Some("mix run --no-halt".into())
    };

    let commands = Commands {
        install,
        build,
        start,
        dev,
    };

    // -- System deps --
    let system_deps = Vec::new();

    // -- Erlang version --
    let (erlang_version, erlang_version_source) = detect_erlang_version(dir, files, fs);

    // -- Ecto detection --
    let has_ecto = dep_refs.iter().any(|d| *d == "ecto" || *d == "ecto_sql");

    // -- Language config --
    let language_config = LanguageConfig::Elixir(ElixirConfig {
        erlang_version,
        erlang_version_source,
        app_name,
        has_assets_deploy,
        has_ecto,
    });

    // -- Env vars --
    let env = vec![EnvVar {
        key: "MIX_ENV".into(),
        default: Some("prod".into()),
        detected_by: vec!["mix.exs".into()],
    }];

    // -- Health check --
    // Phoenix 1.7+ ships GET /health in the generated router skeleton.
    let healthcheck = match framework.as_deref() {
        Some("phoenix") => Some(Healthcheck::Path("/health".into())),
        _ => None,
    };

    // -- Deploy profile (railpack parity) --
    let deploy = deploy::elixir::profile(&deploy::elixir::Facts {
        app_name: MIX_APP_RE
            .captures(&mix_exs)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string()),
        has_assets_setup: mix_exs.contains("assets.setup"),
        has_assets_deploy: mix_exs.contains("assets.deploy"),
        has_ecto_deploy: mix_exs.contains("ecto.deploy"),
        elixir_version: deploy::versions::app_mise_version(dir, fs, &["elixir"], &[])
            .or_else(|| read_text(fs, &dir.join(".elixir-version")).map(|v| v.trim().to_string()))
            .or_else(|| {
                ELIXIR_VERSION_RE
                    .captures(&mix_exs)
                    .and_then(|c| c.get(1))
                    .and_then(|m| deploy::versions::extract_semver(m.as_str()))
            }),
        erlang_version: deploy::versions::app_mise_version(dir, fs, &["erlang"], &[])
            .or_else(|| read_text(fs, &dir.join(".erlang-version")).map(|v| v.trim().to_string())),
    });

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Elixir),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck,
        env,
        system_deps,
    })
}

/// Detect Elixir version from mix.exs, .tool-versions, or .mise.toml.
fn detect_elixir_version(
    dir: &Path,
    files: &DirFiles,
    mix_exs: &str,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 0. .elixir-version
    if files.elixir_version_file {
        if let Some(raw) = read_text(fs, &dir.join(".elixir-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".elixir-version".into()));
            }
        }
    }

    // 1. mix.exs `elixir: "~> 1.17"`
    if let Some(caps) = ELIXIR_VERSION_RE.captures(mix_exs) {
        if let Some(v) = caps.get(1) {
            return (Some(v.as_str().to_string()), Some("mix.exs".into()));
        }
    }

    // 2. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "elixir") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 3. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "elixir") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Detect Erlang/OTP version from .tool-versions or .mise.toml.
fn detect_erlang_version(
    dir: &Path,
    files: &DirFiles,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 0. .erlang-version
    if files.erlang_version_file {
        if let Some(raw) = read_text(fs, &dir.join(".erlang-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".erlang-version".into()));
            }
        }
    }

    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "erlang") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "erlang") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Collect dependency atom names from mix.exs.
fn collect_mix_deps(mix_exs: &str) -> Vec<String> {
    let mut deps = Vec::new();
    for caps in MIX_DEP_RE.captures_iter(mix_exs) {
        if let Some(m) = caps.get(1) {
            deps.push(m.as_str().to_string());
        }
    }
    deps
}
