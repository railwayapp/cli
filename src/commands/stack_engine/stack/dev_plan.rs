//! How a bring-up decides the mode it renders a plan in (dev mode, or the production image), and the mount points a
//! dev container keeps from its image, made before it starts. Pure but for the directories made.

use std::path::Path;

use serde_json::{Map, Value};

use crate::commands::stack_engine::{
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

/// The mode of the daemon's bring-up: a start after a seal or a clone (`sameData`) comes back as it was last applied
/// (production when the applied Compose services have modes and none is dev); anything else is dev mode. The daemon
/// is always on the workspace path.
pub fn apply_mode(same_data: Option<&str>, applied: Option<&Map<String, Value>>) -> PlanMode {
    mode_of(None, same_data, applied)
}

/// A dev command was given up for some service (`dev.json` `fellBack`): the last apply was in dev mode though no
/// container runs one, so a start that comes back as it was applied comes back in dev mode.
pub fn gave_up_a_dev_command(state_dir: &std::path::Path) -> bool {
    super::dev_state::read_dev_state(state_dir)
        .fell_back
        .is_some_and(|fell| !fell.is_empty())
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

/// The directories a mounted service keeps from its image must exist in the source directory. Each missing one is made
/// empty here, as the person running the engine, so Docker does not make it as root in their checkout.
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

#[cfg(test)]
mod gave_up_tests {
    use super::super::dev_state::{
        DevAsk, DevRejected, apply_dev_ask, record_rejected, update_dev_state,
    };
    use super::*;

    // A dev command given up leaves the next start in dev mode (that service runs its image, said as given up), never
    // in the production mode a check, a clone or a save asks for; a new ask takes the record back.
    #[test]
    fn a_dev_command_given_up_keeps_the_apply_in_dev_mode() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!gave_up_a_dev_command(dir.path()));
        record_rejected(
            dir.path(),
            "web",
            DevRejected {
                command: "bun run dev".into(),
                why: "its dev command exited 1".into(),
                at: "2026-12-18T00:00:00.000Z".into(),
                ..Default::default()
            },
        );
        assert!(gave_up_a_dev_command(dir.path()));
        update_dev_state(dir.path(), |record| {
            apply_dev_ask(
                record,
                "web",
                &DevAsk {
                    service: "web".into(),
                    command: Some("bun run dev".into()),
                    ..Default::default()
                },
                "2026-12-18T00:01:00.000Z",
            )
        });
        assert!(!gave_up_a_dev_command(dir.path()));
    }
}
