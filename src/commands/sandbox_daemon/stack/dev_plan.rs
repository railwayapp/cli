//! How a bring-up decides the mode it renders a plan in (dev mode, or the production image), and the mount points a
//! dev container keeps from its image, made before it starts. Pure but for the directories made.

use std::path::Path;

use serde_json::{Map, Value};

use crate::commands::sandbox_daemon::{
    compose,
    types::{self, PlanMode},
};

/// What an apply runs each service as. `asked` (`dev` or `production`) when given. Off the
/// workspace path, production. With the same data (the start after a seal) as last applied: production
/// only if every applied mode was production. Otherwise dev.
pub fn mode_rule(
    asked: Option<&str>,
    same_data: bool,
    workspace_path: bool,
    applied_modes: &[String],
) -> &'static str {
    match asked {
        Some("dev") => return "dev",
        Some("production") => return "production",
        _ => {}
    }
    if !workspace_path {
        return "production";
    }
    if same_data {
        return if !applied_modes.is_empty() && !applied_modes.iter().any(|m| m == "dev") {
            "production"
        } else {
            "dev"
        };
    }
    "dev"
}

/// The mode of the daemon's bring-up: a start after a seal or a fork (`sameData`) comes back as it was last applied
/// (production when the applied Compose services have modes and none is dev); anything else is dev mode. The daemon
/// is always on the workspace path.
pub fn apply_mode(same_data: Option<&str>, applied: Option<&Map<String, Value>>) -> PlanMode {
    mode_of(None, same_data, applied)
}

/// [`apply_mode`] with the environment given, through [`mode_rule`]. Pure.
pub fn mode_of(
    asked: Option<&str>,
    same_data: Option<&str>,
    applied: Option<&Map<String, Value>>,
) -> PlanMode {
    let modes: Vec<String> = compose::applied_modes(applied).values().cloned().collect();
    match mode_rule(
        asked,
        same_data.is_some_and(|s| !s.is_empty()),
        true,
        &modes,
    ) {
        "production" => PlanMode::Production,
        _ => PlanMode::Dev,
    }
}

/// The directories a mounted service keeps from its image must exist in the source directory (the mount is read-only
/// and the container cannot make its own mount point there: it fails to start). Each missing one is made empty.
/// Returns the ones made, relative to the root.
pub fn make_kept_mount_points(plan: &types::LocalPlan) -> Vec<String> {
    let mut made = Vec::new();
    for service in &plan.services {
        let (Some(dev), Some(build)) = (&service.dev, &service.build) else {
            continue;
        };
        for name in &dev.keep {
            let directory = Path::new(&build.context).join(name);
            if directory.exists() || std::fs::create_dir_all(&directory).is_err() {
                continue;
            }
            let shown = directory
                .strip_prefix(&plan.root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| directory.to_string_lossy().into_owned());
            made.push(shown);
        }
    }
    made
}
