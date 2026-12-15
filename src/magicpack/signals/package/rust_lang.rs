use std::path::Path;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, detect_system_deps, dir_string, extract_rust_toolchain,
    extract_rust_toolchain_plain, parse_mise_toml, parse_tool_versions, read_text,
    strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, EnvVar, Language, LanguageConfig, PackageManagerInfo, RuntimeInfo,
    RustConfig,
};

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.cargo_toml {
        return None;
    }

    let raw = read_text(fs, &dir.join("Cargo.toml"))?;
    let cargo: toml::Value = toml::from_str(&raw).ok()?;

    let package = cargo.get("package");
    let workspace = cargo.get("workspace").is_some();

    // -- Binary name --
    let default_run = package
        .and_then(|p| p.get("default-run"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let first_bin = cargo
        .get("bin")
        .and_then(|v| v.as_array())
        .and_then(|bins| bins.first())
        .and_then(|b| b.get("name"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let binary_name = default_run.or(first_bin).or_else(|| {
        package
            .and_then(|p| p.get("name"))
            .and_then(|v| v.as_str())
            .map(String::from)
    });

    // -- Edition --
    let edition = package
        .and_then(|p| p.get("edition"))
        .and_then(|v| v.as_str())
        .map(String::from);

    // -- Runtime version --
    let (version, source) = detect_rust_version(dir, files, &cargo, fs);

    let runtime = RuntimeInfo {
        name: "rust".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: "cargo".into(),
        version: None,
    };

    // -- Dependencies --
    let deps = collect_dep_names(&cargo);
    let dep_refs: Vec<&str> = deps.iter().map(|s| s.as_str()).collect();

    // -- Framework --
    let framework_patterns: &[(&str, &str)] = &[
        ("axum", "axum"),
        ("actix-web", "actix-web"),
        ("warp", "warp"),
        ("rocket", "rocket"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns).map(String::from);

    // -- System deps --
    let sys_patterns: &[(&str, &[&str])] =
        &[("openssl", &["libssl-dev"]), ("diesel", &["libpq-dev"])];
    let system_deps = detect_system_deps(&dep_refs, sys_patterns);

    // -- Commands (Rust always gets defaults) --
    let start_cmd = match binary_name.as_deref() {
        Some(name) => format!("./target/release/{name}"),
        None => "./target/release/app".into(),
    };

    let commands = Commands {
        install: None,
        build: Some("cargo build --release".into()),
        start: Some(start_cmd),
        dev: Some("cargo run".into()),
    };

    // -- Language config --
    let language_config = LanguageConfig::Rust(RustConfig {
        edition,
        binary_name,
        workspace,
    });

    // -- Env vars --
    let mut env = Vec::new();
    if framework.as_deref() == Some("rocket") {
        env.push(EnvVar {
            key: "ROCKET_ADDRESS".into(),
            default: Some("0.0.0.0".into()),
            detected_by: vec!["rocket".into()],
        });
    }

    // -- Deploy profile (railpack parity) --
    let deploy = deploy::rust_lang::profile(&deploy::rust_lang::Facts {
        workspace_binary: resolve_workspace_binary(dir, &cargo, fs),
        bins: collect_bins(dir, &cargo, fs),
        default_run: package
            .and_then(|p| p.get("default-run"))
            .and_then(|v| v.as_str())
            .map(String::from),
        requested_version: deploy_requested_version(dir, &cargo, fs),
    });

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Rust),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck: None,
        env,
        system_deps,
    })
}

/// Requested rust version, railpack source order (later beats earlier):
/// edition floor < rust-version.txt/.rust-version < Cargo.toml rust-version <
/// rust-toolchain.toml channel < app mise config.
// Kept as ported (see PORT.md).
#[allow(clippy::redundant_closure)]
fn deploy_requested_version(
    dir: &Path,
    cargo: &toml::Value,
    fs: &dyn FileSystem,
) -> Option<String> {
    let mut version: Option<String> = None;

    if let Some(edition) = cargo
        .get("package")
        .and_then(|p| p.get("edition"))
        .and_then(|v| v.as_str())
        && let Some(floor) = deploy::rust_lang::edition_floor(edition)
    {
        version = Some(floor.to_string());
    }

    for file in ["rust-version.txt", ".rust-version"] {
        if let Some(content) = read_text(fs, &dir.join(file))
            && let Some(v) = deploy::versions::extract_semver(&content)
        {
            version = Some(v);
        }
    }

    if let Some(rv) = cargo
        .get("package")
        .and_then(|p| p.get("rust-version"))
        .and_then(|v| v.as_str())
        && let Some(v) = deploy::versions::extract_semver(rv)
    {
        version = Some(v);
    }

    if let Some(content) = read_text(fs, &dir.join("rust-toolchain.toml"))
        && let Ok(toolchain) = toml::from_str::<toml::Value>(&content)
        && let Some(tc) = toolchain.get("toolchain")
    {
        let channel = tc
            .get("channel")
            .or_else(|| tc.get("version"))
            .and_then(|v| v.as_str());
        if let Some(v) = channel.and_then(|c| deploy::versions::extract_semver(c)) {
            version = Some(v);
        }
    }

    deploy::versions::app_mise_version(dir, fs, &["rust"], &[]).or(version)
}

/// Non-workspace binaries: package name when src/main.rs exists, then
/// src/bin/* file stems sorted.
fn collect_bins(dir: &Path, cargo: &toml::Value, fs: &dyn FileSystem) -> Vec<String> {
    let mut bins = Vec::new();
    let name = cargo
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str());
    if let Some(name) = name
        && fs.read_file(&dir.join("src/main.rs")).is_ok()
    {
        bins.push(name.to_string());
    }
    if let Ok(entries) = fs.read_dir(&dir.join("src/bin")) {
        let mut stems: Vec<String> = entries
            .iter()
            .filter(|e| !e.is_dir && e.name.contains('.'))
            .filter_map(|e| e.name.rsplit_once('.').map(|(stem, _ext)| stem.to_string()))
            .collect();
        stems.sort();
        bins.extend(stems);
    }
    bins
}

/// Railpack's resolveCargoWorkspace: the first workspace member (default
/// members first, globs expanded, exclusions honored) whose manifest names a
/// package and looks like a binary.
fn resolve_workspace_binary(
    dir: &Path,
    cargo: &toml::Value,
    fs: &dyn FileSystem,
) -> Option<String> {
    let workspace = cargo.get("workspace")?;
    let members = |key: &str| -> Vec<String> {
        workspace
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    let exclude = members("exclude");
    let expand = |member: &str| -> Vec<String> {
        if member.contains('*') || member.contains('?') {
            // Glob members are `<parent>/*` shaped in practice.
            let parent = member.trim_end_matches(['*', '?']).trim_end_matches('/');
            let Ok(entries) = fs.read_dir(&dir.join(parent)) else {
                return Vec::new();
            };
            let mut dirs: Vec<String> = entries
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| format!("{parent}/{}", e.name))
                .collect();
            dirs.sort();
            dirs
        } else {
            vec![member.to_string()]
        }
    };

    for key in ["default-members", "members"] {
        for member in members(key) {
            if exclude.contains(&member) {
                continue;
            }
            for candidate in expand(&member) {
                if let Some(binary) = member_binary(dir, &candidate, fs) {
                    return Some(binary);
                }
            }
        }
    }
    None
}

/// findBinary: the member's package name when it has src/main.rs, a src/bin
/// dir, [[bin]] entries, or no src/lib.rs.
fn member_binary(dir: &Path, member: &str, fs: &dyn FileSystem) -> Option<String> {
    let manifest = read_text(fs, &dir.join(member).join("Cargo.toml"))?;
    let manifest: toml::Value = toml::from_str(&manifest).ok()?;
    let name = manifest
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())?
        .to_string();

    let has = |rel: &str| fs.read_file(&dir.join(member).join(rel)).is_ok();
    let has_bin_dir = fs.read_dir(&dir.join(member).join("src/bin")).is_ok();
    let has_bin_entries = manifest
        .get("bin")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());

    if has("src/main.rs") || has_bin_dir || has_bin_entries || !has("src/lib.rs") {
        return Some(name);
    }
    None
}

/// Detect Rust version from rust-toolchain.toml, Cargo.toml rust-version, .tool-versions, or .mise.toml.
fn detect_rust_version(
    dir: &Path,
    files: &DirFiles,
    cargo: &toml::Value,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. rust-toolchain.toml (current standard — takes precedence over plain text per rustup docs)
    if files.rust_toolchain_toml {
        if let Some(content) = read_text(fs, &dir.join("rust-toolchain.toml")) {
            if let Some(v) = extract_rust_toolchain(&content) {
                return (Some(v), Some("rust-toolchain.toml".into()));
            }
        }
    }

    // 1.5. rust-toolchain (legacy plain text)
    if files.rust_toolchain {
        if let Some(content) = read_text(fs, &dir.join("rust-toolchain")) {
            if let Some(v) = extract_rust_toolchain_plain(&content) {
                return (Some(v), Some("rust-toolchain".into()));
            }
        }
    }

    // 2. rust-version.txt, .rust-version
    for (flag, filename) in [
        (files.rust_version_txt, "rust-version.txt"),
        (files.rust_version_file, ".rust-version"),
    ] {
        if flag {
            if let Some(raw) = read_text(fs, &dir.join(filename)) {
                let v = strip_version_prefix(&raw);
                if !v.is_empty() {
                    return (Some(v), Some(filename.into()));
                }
            }
        }
    }

    // 3. Cargo.toml rust-version
    if let Some(v) = cargo
        .get("package")
        .and_then(|p| p.get("rust-version"))
        .and_then(|v| v.as_str())
    {
        return (Some(strip_version_prefix(v)), Some("Cargo.toml".into()));
    }

    // 4. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "rust") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 5. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "rust") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    // 6. Edition-based minimum version fallback
    if let Some(edition) = cargo
        .get("package")
        .and_then(|p| p.get("edition"))
        .and_then(|v| v.as_str())
    {
        let v = match edition {
            "2015" => Some("1.30.0"),
            "2018" => Some("1.55.0"),
            "2021" => Some("1.84.0"),
            "2024" => Some("1.85.1"),
            _ => None,
        };
        if let Some(v) = v {
            return (Some(v.into()), Some("Cargo.toml".into()));
        }
    }

    (None, None)
}

/// Collect dependency crate names from [dependencies] and [dev-dependencies].
fn collect_dep_names(cargo: &toml::Value) -> Vec<String> {
    let mut names = Vec::new();
    for section in &["dependencies", "dev-dependencies"] {
        if let Some(deps) = cargo.get(section).and_then(|v| v.as_table()) {
            for key in deps.keys() {
                names.push(key.clone());
            }
        }
    }
    names
}
