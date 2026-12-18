//! A dev command is tried, never trusted: one
//! that does not come up healthy in the services wave is given up for the production start command on the mounted
//! tree, restarted on an edit, and the record says why (`S/dev.json`'s `fellBack` and `rejected`; `/state` repeats it
//! in the service's `chosen` and `found`). A guess never leaves a service down. One service at a time; a service
//! that fails without a dev command is a failure. Then a dev command that came up is proven: not on trial at its
//! next start.
//!
//! The bring-up (up.rs) calls [`fall_back`] when its services wave fails, over the same `Stack` it drives.
//!
//! The dead-reference rule: a service whose health check failed and that references a service off in this slice is not
//! given up for it. The reference is the likely cause and the start command, on the same variables, would wait as long
//! again for the same answer; the loop ends there, the dev command is not recorded as rejected, and the reference is
//! said in the plan's own sentence unless the wave's reason already names it (the cut in `follow`, stack/follow.rs:
//! "healthcheck failed: it answered, and not with success, for 30 s; the likely cause is a reference that does not
//! resolve here: ...").
//!
//! The trial's own bound is its process: a dev command not yet proven is given up when it exits, never for how long
//! it takes to answer and never at the service's start budget. stack.rs `run_wave` puts every unproven dev command of
//! the services wave on trial, the wave run again here included.

use std::path::Path;

use crate::commands::stack_engine::{
    plan::{LocalPlan, dead_references},
    types::ServiceMode,
    up::{HealthFailed, Rendered, Stack, Wave, WaveOutcome},
};

use super::dev_state::{mark_proven, read_dev_state};
use super::trial::{fell_back, fell_back_why};
use crate::commands::stack_engine::types::PlanMode;

/// What the loop did: the wave's last outcome, the plan rendered again when a command was given up (the bring-up
/// goes on with it), and the sentences to say (one per command given up).
#[derive(Debug, Default)]
pub struct FellBack {
    pub outcome: WaveOutcome,
    pub rendered: Option<Rendered>,
    pub said: Vec<String>,
}

/// The line said for a service kept from the fall-back by a dead reference, as up.rs says
/// every line of the loop: `<service>: <words>`.
pub fn dead_reference_said(service: &str, dead: &[String]) -> String {
    format!(
        "{service}: not healthy, and the likely cause is a reference that does not resolve here: {}. Its dev command was not given up for it",
        dead.join("; ")
    )
}

/// The fall-back loop for a failed services wave, then the proving of what came up.
pub async fn fall_back(
    stack: &dyn Stack,
    state_dir: &Path,
    plan: &mut LocalPlan,
    wave: &Wave,
    first: WaveOutcome,
    at: &str,
) -> FellBack {
    let mut out = FellBack {
        outcome: first,
        ..FellBack::default()
    };
    let mut tries = 0;
    while !out.outcome.ok && tries < plan.services.len() {
        tries += 1;
        let Some(key) = out.outcome.key.clone() else {
            break;
        };
        let Some(service) = plan.service_by_key(&key) else {
            break;
        };
        let Some(command) = service.dev.as_ref().and_then(|dev| dev.command.clone()) else {
            break;
        };
        let (name, port) = (service.name.clone(), service.port);
        let reason = out.outcome.reason.clone();
        // A newer `/dev` request ended the wait: nothing is held against this command, and the newer one runs next.
        if reason.as_deref() == Some(super::trial::ENDED_BY_A_NEWER_REQUEST) {
            break;
        }
        // A service that does not come up healthy and references a service that is off in this slice: the reference
        // is the likely cause, and the start command on the same variables would wait the same time over again for
        // the same answer (found live: 857 s, two waits of the health check's whole budget). Said, and not tried
        // twice; its dev command is not recorded as rejected for it.
        let dead = dead_references(plan, &name);
        if !dead.is_empty() && out.outcome.health.is_some() {
            // The follower already named the reference in its reason; otherwise it is said here.
            if out.outcome.health != Some(HealthFailed::DeadReference) {
                out.said.push(dead_reference_said(&name, &dead));
            }
            break;
        }
        // What was seen of it, for whoever chooses the next one: whether it had exited and with what, its last lines.
        // Not known (the listing failed) is not "it has no container": said, and the fall-back not made on a guess.
        let rows: Vec<_> = match stack.containers(&plan.slug).await {
            Ok(rows) => rows.into_iter().filter(|row| row.service == key).collect(),
            Err(error) => {
                // The wave's own failure stands; why its dev command was not given up is said beside it.
                out.said.push(format!(
                    "{name}: its dev command was not given up: the project's containers could not be listed ({error})"
                ));
                break;
            }
        };
        let exit_code = rows
            .first()
            .filter(|row| row.state != "running")
            .map(|row| row.exit_code);
        fell_back(
            state_dir,
            &name,
            &command,
            port,
            reason.as_deref(),
            exit_code,
            out.outcome.lines.clone(),
            at,
        );
        out.said.push(format!(
            "{name}: {}",
            fell_back_why(&command, port, reason.as_deref())
        ));
        stack.annotate(state_dir, plan, PlanMode::Dev);
        let rendered = match stack.render(plan).await {
            Ok(rendered) => rendered,
            Err(error) => {
                out.outcome = WaveOutcome {
                    ok: false,
                    key: Some(key),
                    reason: Some(format!(
                        "the Compose file could not be made again after its dev command was given up: {error}"
                    )),
                    lines: Vec::new(),
                    health: None,
                };
                break;
            }
        };
        out.rendered = Some(rendered);
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        if !ids.is_empty() {
            // A container left behind makes the wave below fail, and it says why.
            let _ = stack.remove_containers(&ids).await;
        }
        out.outcome = stack.run_wave(plan, wave).await;
    }
    if out.outcome.ok {
        let proven: Vec<(String, String)> = plan
            .services
            .iter()
            .filter(|s| s.mode != Some(ServiceMode::ProductionImage))
            .filter_map(|s| Some((s.name.clone(), s.dev.as_ref()?.command.clone()?)))
            .filter(|(name, command)| {
                read_dev_state(state_dir)
                    .proven
                    .as_ref()
                    .and_then(|p| p.get(name))
                    != Some(command)
            })
            .collect();
        mark_proven(state_dir, &proven);
    }
    out
}

#[cfg(test)]
mod tests {
    //! "beside, in the CLI's own text: ... does not wait a second time behind a dead reference", and the loop
    //! around it.
    use super::*;
    use crate::commands::stack_engine::plan::{BuildSpec, ContainerRow, LocalService};
    use crate::commands::stack_engine::types::{DevSpec, OffReference, Reload};
    use crate::commands::stack_engine::up::{BuildOutcome, GuardOutcome, ImageCheck};
    use async_trait::async_trait;
    use indexmap::IndexMap;
    use serde_json::Value;
    use std::sync::Mutex;

    /// A stack whose waves end as told, in order, and which records what it was asked.
    #[derive(Default)]
    struct Waves {
        outcomes: Mutex<Vec<WaveOutcome>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Stack for Waves {
        fn publisher(
            &self,
        ) -> Option<std::sync::Arc<dyn crate::commands::stack_engine::up::Publish>> {
            None
        }
        fn annotate(
            &self,
            state_dir: &std::path::Path,
            plan: &mut crate::commands::stack_engine::plan::LocalPlan,
            mode: crate::commands::stack_engine::types::PlanMode,
        ) {
            crate::commands::stack_engine::devmode::dev_plan::annotate_plan(state_dir, plan, mode);
        }
        async fn ensure_guard(&self, _plan: &LocalPlan) -> Result<GuardOutcome, String> {
            unreachable!()
        }
        async fn check_image(&self, _service: &LocalService) -> ImageCheck {
            unreachable!()
        }
        async fn build(&self, _service: &LocalService, _build: &BuildSpec) -> BuildOutcome {
            unreachable!()
        }
        async fn render(&self, _plan: &LocalPlan) -> Result<Rendered, String> {
            self.calls.lock().unwrap().push("render".into());
            Ok(Rendered::default())
        }
        async fn containers(&self, _slug: &str) -> Result<Vec<ContainerRow>, String> {
            Ok(vec![ContainerRow {
                id: "c1".into(),
                service: "api".into(),
                name: "demo-api-1".into(),
                state: "running".into(),
                health: "unhealthy".into(),
                exit_code: 0,
                config_hash: None,
            }])
        }
        async fn remove_containers(&self, ids: &[String]) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("rm {}", ids.join(",")));
            Ok(())
        }
        async fn run_wave(&self, _plan: &LocalPlan, wave: &Wave) -> WaveOutcome {
            self.calls
                .lock()
                .unwrap()
                .push(format!("wave {}", wave.name));
            let mut outcomes = self.outcomes.lock().unwrap();
            if outcomes.is_empty() {
                WaveOutcome {
                    ok: true,
                    ..WaveOutcome::default()
                }
            } else {
                outcomes.remove(0)
            }
        }
        async fn create_cron(&self, _keys: &[String]) -> Result<(), String> {
            Ok(())
        }
        async fn config_hash(&self, _key: &str) -> Option<String> {
            None
        }
        async fn container_env(&self, _container: &str) -> Option<Vec<String>> {
            None
        }
        async fn applied_services(&self) -> Option<IndexMap<String, Value>> {
            None
        }
        async fn save_applied(&self, _services: &IndexMap<String, Value>) -> Result<(), String> {
            Ok(())
        }
    }

    /// demo.json with api on a dev command; with `dead`, api references db, which is off in this slice.
    fn plan(dead: bool) -> LocalPlan {
        let mut plan: LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
        api.dev = Some(DevSpec {
            command: Some("bun dev".into()),
            reload: Reload::Watches,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        if dead {
            plan.off_refs.push(OffReference {
                service: "api".into(),
                target: "db".into(),
                variables: vec!["DATABASE_URL".into()],
                host: "db.railway.internal".into(),
                port: Some(5432),
                attached: None,
            });
        }
        plan
    }

    fn wave() -> Wave {
        Wave {
            index: 2,
            name: "services",
            keys: vec!["api".into()],
            scale: vec![],
            remove_orphans: false,
            one_shot: false,
            changed: Vec::new(),
        }
    }

    fn failed(reason: &str, health: Option<HealthFailed>) -> WaveOutcome {
        WaveOutcome {
            ok: false,
            key: Some("api".into()),
            reason: Some(reason.into()),
            lines: vec![],
            health,
        }
    }

    const DEAD: &str = "api references db (DATABASE_URL), which is off in this slice: add db to the slice or it will not resolve. It never reaches the environment's real db.";

    // "a service with a dead reference is not started a second time for the same wait", "and its
    // dev command is not recorded as rejected for it".
    #[tokio::test]
    async fn a_service_with_a_dead_reference_is_not_started_a_second_time_for_the_same_wait() {
        let dir = tempfile::tempdir().unwrap();
        let stack = Waves::default();
        let mut plan = plan(true);
        let out = fall_back(
            &stack,
            dir.path(),
            &mut plan,
            &wave(),
            failed("healthcheck failed", Some(HealthFailed::Check)),
            "2026-12-09T00:00:00.000Z",
        )
        .await;
        assert_eq!(
            out.outcome,
            failed("healthcheck failed", Some(HealthFailed::Check))
        );
        assert!(out.rendered.is_none());
        assert_eq!(
            out.said,
            vec![format!(
                "api: not healthy, and the likely cause is a reference that does not resolve here: {DEAD}. Its dev command was not given up for it"
            )]
        );
        assert!(
            stack.calls.lock().unwrap().is_empty(),
            "nothing removed, rendered or run again"
        );
        let state = read_dev_state(dir.path());
        assert!(
            state.fell_back.is_none() && state.rejected.is_none(),
            "{state:?}"
        );
    }

    // Any other failure of a service with a dead reference (its dev command exited, the trial's bound) is a dev
    // command given up as ever; and a health failure without a dead reference is too.
    #[tokio::test]
    async fn only_a_failed_health_check_is_kept_from_the_fall_back_by_a_dead_reference() {
        for (dead, reason, health) in [
            (true, "its dev command exited 1", None),
            (true, "its dev command did not answer in 30 s", None),
            (false, "healthcheck failed", Some(HealthFailed::Check)),
            // The words alone decide nothing: a reason that mentions a health check, from a failure that is not one.
            (true, "its dev command exited 1 (healthcheck failed)", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let stack = Waves::default();
            let mut plan = plan(dead);
            let out = fall_back(
                &stack,
                dir.path(),
                &mut plan,
                &wave(),
                failed(reason, health),
                "x",
            )
            .await;
            assert!(out.outcome.ok, "{reason}");
            assert_eq!(
                out.said,
                vec![format!(
                    "api: dev command `bun dev` did not answer on port 8080 ({reason}); restarting on edit instead"
                )],
                "{reason}"
            );
            assert_eq!(
                *stack.calls.lock().unwrap(),
                vec!["render", "rm c1", "wave services"],
                "{reason}"
            );
            assert!(
                read_dev_state(dir.path())
                    .fell_back
                    .is_some_and(|f| f.contains_key("api"))
            );
        }
    }
}
