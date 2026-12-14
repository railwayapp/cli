//! Extract a [`ParitySurface`] from a golden `plan.json` + `info.json` pair.
//!
//! Extraction is deliberately strict: any step name outside the known
//! families ∪ known-ignored set is an error, so a railpack bump that invents
//! or renames steps cannot silently fall out of the parity surface.

use super::surface::ParitySurface;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The corepack bootstrap railpack emits when package.json pins `packageManager`.
pub const COREPACK_BOOTSTRAP: &str =
    "sh -c 'npm i -g corepack@latest && corepack enable && corepack prepare --activate'";

const APT_PREFIX: &str = "sh -c 'apt-get update && apt-get install -y ";

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    caches: BTreeMap<String, Cache>,
    #[serde(default)]
    deploy: Deploy,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    #[serde(default)]
    commands: Option<Vec<Command>>,
}

/// Plan commands are polymorphic, disambiguated by field presence. Order
/// matters: `file` carries both `path` and `name`, so it must precede `path`.
#[derive(Deserialize)]
#[serde(untagged)]
enum Command {
    Exec {
        cmd: String,
    },
    Copy {
        #[allow(dead_code)]
        src: String,
        #[allow(dead_code)]
        dest: String,
    },
    File {
        #[allow(dead_code)]
        path: String,
        #[allow(dead_code)]
        name: String,
    },
    Path {
        #[allow(dead_code)]
        path: String,
    },
}

#[derive(Deserialize)]
struct Cache {
    #[serde(default)]
    directory: String,
}

#[derive(Deserialize, Default)]
struct Deploy {
    #[serde(default, rename = "startCommand")]
    start_command: Option<String>,
    #[serde(default)]
    variables: BTreeMap<String, String>,
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Deserialize)]
struct Info {
    #[serde(default, rename = "railpackVersion")]
    railpack_version: String,
    #[serde(default, rename = "detectedProviders")]
    detected_providers: Vec<String>,
    #[serde(default, rename = "resolvedPackages")]
    resolved_packages: BTreeMap<String, ResolvedPackage>,
}

#[derive(Deserialize)]
struct ResolvedPackage {
    #[serde(default, rename = "requestedVersion")]
    requested_version: Option<String>,
    #[serde(default)]
    source: String,
}

pub struct Golden {
    pub surface: ParitySurface,
    /// Fixture railpack serves via caddy (SPA): start + caddy package are
    /// masked — magicpack serves static output via SWS by design (no caddy,
    /// ever), so those dimensions are intentionally non-parity.
    pub spa_masked: bool,
    pub railpack_version: String,
}

pub fn extract(golden_dir: &Path, app_dir: &Path) -> Result<Golden, String> {
    let read = |name: &str| -> Result<String, String> {
        std::fs::read_to_string(golden_dir.join(name))
            .map_err(|e| format!("{}/{name}: {e}", golden_dir.display()))
    };
    let plan: Plan =
        serde_json::from_str(&read("plan.json")?).map_err(|e| format!("plan.json: {e}"))?;
    let info: Info =
        serde_json::from_str(&read("info.json")?).map_err(|e| format!("info.json: {e}"))?;

    if info.detected_providers.len() != 1 {
        return Err(format!(
            "expected exactly one detected provider, got {:?}",
            info.detected_providers
        ));
    }

    let cache_mkdirs: BTreeSet<String> = plan
        .caches
        .values()
        .filter(|c| !c.directory.is_empty())
        .map(|c| format!("mkdir -p {}", c.directory))
        .collect();

    let spa_masked = plan.steps.iter().any(|s| s.name == "caddy");

    let mut install: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut build: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut apt: BTreeSet<String> = BTreeSet::new();
    let mut uses_corepack = false;
    // PATH entries from install/build-step path commands + deploy.paths —
    // behavioral (venv/node_modules bins); mise plumbing excluded.
    let mut paths: BTreeSet<String> = plan
        .deploy
        .paths
        .iter()
        .filter(|p| !p.contains("/mise"))
        .cloned()
        .collect();

    for step in &plan.steps {
        let name = step.name.as_str();
        let execs = || -> Vec<String> {
            step.commands
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|c| match c {
                    Command::Exec { cmd } => Some(cmd.trim().to_string()),
                    _ => None,
                })
                .collect()
        };

        match name {
            // Toolchain steps — versions are compared via resolvedPackages.
            "packages:mise" | "packages:mise:runtime" => {}
            // Apt steps — parse the install command into the package set.
            "packages:apt:build" | "packages:apt:runtime" => {
                for cmd in execs() {
                    apt.extend(parse_apt(&cmd)?);
                }
            }
            // SPA caddy serving — masked per the no-caddy rule.
            "packages:caddy" | "caddy" if spa_masked => {}
            // Dev-dependency pruning shrinks the runtime image; the VM has
            // one filesystem, so prune steps are structurally inapplicable.
            n if n == "prune" || n.starts_with("prune:") => {}
            // Families compare commands, not step scaffolding: railpack
            // creates e.g. an empty `build` step for script-less node apps —
            // empty-command families are dropped on both sides.
            n if n == "install" || n.starts_with("install:") => {
                let mut cmds = Vec::new();
                for cmd in execs() {
                    if cmd == COREPACK_BOOTSTRAP {
                        uses_corepack = true;
                    } else if !cache_mkdirs.contains(&cmd) {
                        cmds.push(cmd);
                    }
                }
                if !cmds.is_empty() {
                    install.insert(name.to_string(), cmds);
                }
                paths.extend(step_paths(step));
            }
            n if n == "build" || n.starts_with("build:") => {
                let cmds = execs();
                if !cmds.is_empty() {
                    build.insert(name.to_string(), cmds);
                }
                paths.extend(step_paths(step));
            }
            other => {
                return Err(format!(
                    "unclassified step {other:?} — extend the extractor's known families"
                ));
            }
        }
    }

    let mut packages: BTreeMap<String, String> = BTreeMap::new();
    for (name, pkg) in &info.resolved_packages {
        let Some(requested) = &pkg.requested_version else {
            return Err(format!("package {name:?} has no requestedVersion"));
        };
        // pipx is the installer-of-the-installer for python package managers;
        // magicpack installs the manager itself via mise.
        if name == "pipx" {
            continue;
        }
        if spa_masked && name == "caddy" {
            continue;
        }
        let canonical = name.strip_prefix("pipx:").unwrap_or(name);
        // Mise-config-sourced versions: railpack lets mise *resolve* the raw
        // spec at prepare time (mise.toml `rust = "latest"` is recorded as
        // the concrete latest release). The parity-meaningful expectation is
        // the raw value in the app's file — magicpack reads the same file
        // and passes the spec through to mise at provision time.
        let expected = if matches!(
            pkg.source.as_str(),
            "mise.toml" | ".mise.toml" | ".tool-versions" | "idiomatic-version-file"
        ) {
            raw_mise_file_version(app_dir, &pkg.source, canonical)
                .unwrap_or_else(|| requested.clone())
        } else {
            requested.clone()
        };
        packages.insert(canonical.to_string(), expected);
    }

    // Rust's install step is BuildKit dependency-layer caching (dummy main +
    // `rm -rf src …`) — destructive on a real source tree, structurally
    // inapplicable to the VM. The deploy profile emits no rust install.
    if info.detected_providers[0] == "rust" {
        install.clear();
    }

    let start = if spa_masked {
        None
    } else {
        plan.deploy
            .start_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };

    Ok(Golden {
        surface: ParitySurface {
            provider: info.detected_providers[0].clone(),
            install,
            build,
            start,
            uses_corepack,
            apt,
            packages,
            variables: plan.deploy.variables,
            paths,
        },
        spa_masked,
        railpack_version: info.railpack_version,
    })
}

/// Path commands in a step, mise plumbing excluded.
fn step_paths(step: &Step) -> Vec<String> {
    step.commands
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|c| match c {
            Command::Path { path } => Some(path.clone()),
            _ => None,
        })
        .filter(|p| !p.contains("/mise"))
        .collect()
}

fn parse_apt(cmd: &str) -> Result<Vec<String>, String> {
    let inner = cmd
        .strip_prefix(APT_PREFIX)
        .and_then(|rest| rest.strip_suffix('\''))
        .ok_or_else(|| format!("unrecognized apt command shape: {cmd:?}"))?;
    Ok(inner.split_whitespace().map(String::from).collect())
}

/// Raw version spec for `tool` from the app's mise config file named by the
/// golden's package `source` field. Independent re-read on the harness side —
/// deliberately not magicpack's parser.
fn raw_mise_file_version(app_dir: &Path, source: &str, tool: &str) -> Option<String> {
    // "idiomatic-version-file": mise read the tool's plain version file.
    if source == "idiomatic-version-file" {
        let candidates: &[&str] = match tool {
            "python" => &[".python-version"],
            "node" => &[".nvmrc", ".node-version"],
            "ruby" => &[".ruby-version"],
            "go" => &[".go-version"],
            _ => &[],
        };
        return candidates.iter().find_map(|f| {
            std::fs::read_to_string(app_dir.join(f))
                .ok()
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
        });
    }
    let content = std::fs::read_to_string(app_dir.join(source)).ok()?;
    let aliases: &[&str] = match tool {
        "go" => &["go", "golang"],
        "node" => &["node", "nodejs"],
        _ => return single_alias_version(&content, source, tool),
    };
    aliases
        .iter()
        .find_map(|a| single_alias_version(&content, source, a))
}

fn single_alias_version(content: &str, source: &str, tool: &str) -> Option<String> {
    if source == ".tool-versions" {
        // `<tool> <version>` lines.
        return content.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next() == Some(tool)).then(|| parts.next().unwrap_or_default().to_string())
        });
    }
    // mise.toml / .mise.toml — `<tool> = "<version>"` under [tools].
    let mut in_tools = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_tools = line == "[tools]";
            continue;
        }
        if in_tools
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == tool
        {
            return Some(value.trim().trim_matches('"').to_string());
        }
    }
    None
}
