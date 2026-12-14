//! Extract a [`ParitySurface`] from magicpack's discovery of a fixture dir.
//!
//! The root service (`dir == "."`) is the comparison target — railpack roots
//! every build at the app root, including workspaces. Runtimes without a
//! deploy profile fall back to their dev fields so unported providers produce
//! informative (red) diffs instead of empty ones.

use super::surface::ParitySurface;
use crate::magicpack::{self, Language, Runtime, Service};
use std::collections::BTreeMap;
use std::path::Path;

pub fn extract(app_dir: &Path) -> Result<ParitySurface, String> {
    let discovery = magicpack::discover_local(app_dir)
        .map_err(|e| format!("discover_local({}): {e}", app_dir.display()))?;
    let service = discovery
        .services
        .iter()
        .find(|s| s.dir == ".")
        .ok_or_else(|| {
            format!(
                "no root service (dir == \".\") — got {:?}",
                discovery
                    .services
                    .iter()
                    .map(|s| s.dir.as_str())
                    .collect::<Vec<_>>()
            )
        })?;
    Ok(surface_of(service))
}

fn surface_of(service: &Service) -> ParitySurface {
    // Primary runtime = the one railpack's provider order would pick.
    let mut runtimes: Vec<&Runtime> = service.runtimes.iter().collect();
    runtimes.sort_by_key(|r| provider_precedence(r));
    let Some(primary) = runtimes.first().copied() else {
        return ParitySurface {
            provider: "<no runtimes>".into(),
            ..ParitySurface::default()
        };
    };

    let mut surface = ParitySurface {
        provider: provider_id(primary).to_string(),
        start: service.deploy_start().map(String::from),
        ..ParitySurface::default()
    };

    let any_profile = service.runtimes.iter().any(|r| r.deploy.is_some());

    for rt in &runtimes {
        // Family key: primary runtime owns "install"/"build"; secondary
        // runtimes get railpack's sub-context names ("install:node").
        let family = |base: &str| -> String {
            if std::ptr::eq(*rt, primary) {
                base.to_string()
            } else {
                format!("{base}:{}", provider_id(rt))
            }
        };

        match &rt.deploy {
            Some(dp) => {
                if !dp.install.is_empty() {
                    surface
                        .install
                        .insert(family("install"), dp.install.clone());
                }
                if !dp.build.is_empty() {
                    surface.build.insert(family("build"), dp.build.clone());
                }
                surface.uses_corepack |= dp.corepack;
                surface.apt.extend(dp.apt_packages.iter().cloned());
                surface.packages.extend(dp.tools.clone());
                surface.paths.extend(dp.paths.iter().cloned());
                // Deploy variables come from the primary provider only —
                // railpack's sub-providers (node-under-ruby) scope their env
                // to their own steps, not the deploy.
                if std::ptr::eq(*rt, primary) {
                    surface
                        .variables
                        .extend(dp.variables.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            // Unported provider: dev fields, so the parity diff shows the
            // actual current behavior rather than nothing.
            None => {
                if let Some(install) = &rt.install {
                    surface
                        .install
                        .insert(family("install"), vec![install.clone()]);
                }
                if let Some(build) = &rt.build {
                    surface.build.insert(family("build"), vec![build.clone()]);
                }
                let mut tools = BTreeMap::new();
                tools.insert(
                    rt.name.clone(),
                    rt.version.clone().unwrap_or_else(|| "(dev default)".into()),
                );
                if let Some(pm) = &rt.package_manager {
                    tools.insert(
                        pm.name.clone(),
                        pm.version.clone().unwrap_or_else(|| "(dev default)".into()),
                    );
                }
                surface.packages.extend(tools);
            }
        }
    }

    // Apt fallback: dev-inferred system deps only while nothing is ported —
    // once a profile exists, railpack's per-runtime apt list is authoritative.
    if !any_profile {
        surface.apt.extend(service.system_deps.iter().cloned());
    }

    normalize_standalone_pnpm(&mut surface);
    surface
}

/// Standalone-pnpm divergence: railpack sets `PNPM_HOME`/`/pnpm` (matched in
/// the paths + variables dimensions) via separate plan steps, so its
/// `pnpm add -g node-gyp` command runs bare. magicpack's mise-installed pnpm
/// has those vars active only at *runtime*, not in the build-time setup shell,
/// so the install step inlines the same `mkdir`/`export` prelude or it dies
/// with `ERR_PNPM_NO_GLOBAL_BIN_DIR`. The prelude is plumbing, not behavior —
/// strip it so the install command matches. (paths/variables already agree.)
fn normalize_standalone_pnpm(surface: &mut ParitySurface) {
    const PRELUDE: &str =
        "mkdir -p /pnpm && export PNPM_HOME=/pnpm && export PATH=\"/pnpm:$PATH\" && ";
    for steps in surface.install.values_mut() {
        for step in steps.iter_mut() {
            if let Some(rest) = step.strip_prefix(PRELUDE) {
                *step = rest.to_string();
            }
        }
    }
}

/// Railpack provider id for a runtime.
fn provider_id(rt: &Runtime) -> &'static str {
    match rt.language {
        Language::Php => "php",
        Language::Go => "golang",
        Language::Java => "java",
        Language::Rust => "rust",
        Language::Ruby => "ruby",
        Language::Elixir => "Elixir",
        Language::Python => "python",
        Language::JavaScript | Language::TypeScript => {
            if rt.name == "deno" {
                "deno"
            } else {
                // bun apps are railpack's node provider too.
                "node"
            }
        }
        Language::Html => "staticfile",
    }
}

/// Railpack's provider detection order (v0.17.2 core/providers/provider.go) —
/// the first matching provider wins, so the primary runtime of a
/// multi-runtime service is the lowest-precedence-index one.
fn provider_precedence(rt: &Runtime) -> usize {
    match provider_id(rt) {
        "php" => 0,
        "golang" => 1,
        "java" => 2,
        "rust" => 3,
        "ruby" => 4,
        "Elixir" => 5,
        "python" => 6,
        "deno" => 7,
        "node" => 8,
        "staticfile" => 9,
        _ => 10,
    }
}
