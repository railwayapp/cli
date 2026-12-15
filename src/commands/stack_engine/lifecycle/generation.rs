//! The generation's core half: the newest generation counted, the newest applied, the failure on record, and the
//! flush barrier an edit's confirmation, a run and a check wait at.
//!
//! The watcher that counts generations is devmode.rs's: it calls
//! [`Lifecycle::on_generation`], and its flush is [`super::Hooks::flush`]. Builds of a generation are the
//! builder's: it calls [`Lifecycle::begin_build`] and [`Lifecycle::settle`]. The lifecycle builds nothing itself
//! but the start after a seal (seal.rs).

use serde::{Deserialize, Serialize};

use super::super::types::LockState;
use super::{Lifecycle, Outcome, now_ms};
use crate::commands::stack_engine::base::file::write_private;

/// A failure on record: the generation whose build failed, which service, and its last lines (at most 40).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default)]
    pub lines: Vec<String>,
    /// How the generation was being made live when it failed, `"sync"` (files written into the
    /// running dev servers, no build) or `"build"` (an image built and the stack applied). Absent on a record an older
    /// engine wrote; a reader that does not know it reads the lines as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
}

/// `W/applied.json`: `{ applied, failure? }`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppliedRecord {
    #[serde(default)]
    pub applied: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

impl Lifecycle {
    fn applied_file(&self) -> std::path::PathBuf {
        self.opts.state_dir.join("applied.json")
    }

    /// Reads `W/applied.json` at start.
    pub(crate) fn read_applied(&self) -> AppliedRecord {
        std::fs::read_to_string(self.applied_file())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// The watcher raised a generation: wanted, work, what changed while sealed; the builder pumps.
    pub fn on_generation(&self, generation: u64, changed: &[String]) {
        {
            let mut st = self.st();
            st.last_work = now_ms();
            st.generation = st.generation.max(generation);
            st.wanted = st.wanted.max(generation);
            if st.lock.held() {
                st.since_seal.extend(changed.iter().cloned());
                if !changed.is_empty() {
                    self.keep_lock(&mut st, false);
                }
            }
        }
        self.hooks.pump();
        self.wake();
    }

    /// The generation counted now (the watcher's last word).
    pub fn generation(&self) -> u64 {
        self.st().generation
    }

    /// The newest generation applied.
    pub fn applied(&self) -> u64 {
        self.st().applied
    }

    /// The failure on record, if any.
    pub fn failure(&self) -> Option<Failure> {
        self.st().failure.clone()
    }

    /// The builder took a generation in hand: a seal and a hold wait for it, `/alive` calls it work.
    pub fn begin_build(&self, generation: u64) {
        self.st().building = Some(generation);
        self.wake();
    }

    /// A build ended superseded: neither applied nor failed.
    pub fn end_superseded(&self) {
        self.st().building = None;
        self.wake();
    }

    /// A background production build in hand, in words; `None` when it ends.
    pub fn set_production_run(&self, said: Option<String>) {
        self.st().production_run = said;
        self.wake();
    }

    /// `settle`: records how a build of `generation` ended, keeps it in `W/applied.json`, and wakes the barrier.
    pub fn settle(&self, generation: u64, outcome: &Outcome) {
        if self.st().unnamed.is_some() {
            self.name_manifest();
        }
        self.hooks.forget_check();
        {
            // The record is written under the same lock that makes the outcome visible: whoever sees the outcome in
            // the state and then reads `W/applied.json` reads this record, and two settles write in their order.
            let mut st = self.st();
            if st.building == Some(generation) {
                st.building = None;
            }
            if outcome.ok {
                st.applied = st.applied.max(generation);
                // A build that went well after a failed bring-up of the daemon's own: the stack is up, ready.
                if st
                    .awaiting_up
                    .as_ref()
                    .is_some_and(|a| a.own && a.failed.is_some())
                {
                    st.awaiting_up = None;
                    st.await_epoch += 1;
                }
                if st
                    .failure
                    .as_ref()
                    .is_some_and(|f| f.generation <= generation)
                {
                    st.failure = None;
                }
            } else if generation >= st.failure.as_ref().map(|f| f.generation).unwrap_or(0) {
                let lines = outcome.lines.clone().unwrap_or_default();
                let cut = lines.len().saturating_sub(40);
                st.failure = Some(Failure {
                    generation,
                    service: outcome.service.clone(),
                    lines: lines[cut..].to_vec(),
                    how: outcome
                        .extra
                        .get("how")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                });
            }
            self.keep_applied(&st);
        }
        self.wake();
    }

    /// `W/applied.json` written from `st`. Called with the state's lock held, by whoever changed `applied` or
    /// `failure`: a caller that sees the change and then reads the record reads this one.
    fn keep_applied(&self, st: &super::State) {
        let record = AppliedRecord {
            applied: st.applied,
            failure: st.failure.clone(),
        };
        if let Ok(text) = serde_json::to_string(&record) {
            // Best effort: a successor that finds no record builds once more.
            let _ = write_private(&self.applied_file(), format!("{text}\n"));
        }
    }

    /// The failure on record cleared, in memory and in `W/applied.json`, under the lock the caller holds.
    pub(crate) fn clear_failure(&self, st: &mut super::State) {
        if st.failure.take().is_some() {
            self.keep_applied(st);
        }
    }

    /// Whether a build is wanted that nobody has started (`wanted > max(applied, failure)`).
    pub(crate) fn queued(st: &super::State) -> bool {
        st.wanted
            > st.applied
                .max(st.failure.as_ref().map(|f| f.generation).unwrap_or(0))
    }

    /// What is in hand, in words: what a seal waits for.
    pub(crate) fn in_hand(st: &super::State) -> Option<String> {
        let edits = st.in_flight.saturating_sub(st.runs_in_flight);
        let mut parts = vec![];
        if let Some(g) = st.building {
            parts.push(format!("generation {g} is being built and applied"));
        }
        if st.runs_in_flight > 0 {
            parts.push(format!(
                "{} command{} running through /run (a call returns at its own time limit; the command goes on)",
                st.runs_in_flight,
                if st.runs_in_flight == 1 { " is" } else { "s are" }
            ));
        }
        if edits > 0 {
            parts.push(format!(
                "{edits} edit{} being answered",
                if edits == 1 { " is" } else { "s are" }
            ));
        }
        if let Some(said) = &st.production_run {
            parts.push(said.clone());
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Whether the lock lets a build start.
    pub(crate) fn may_build(st: &super::State) -> bool {
        matches!(st.lock, LockState::Open | LockState::Sealing)
            // A failed bring-up of the daemon's own does not stop the next change from building (a caller's up has its
            // linger to fall back on; an own up has none, and a developer's watcher builds again when the file is
            // fixed).
            && st
                .awaiting_up
                .as_ref()
                .is_none_or(|a| a.own && a.failed.is_some())
            && st.stopped.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;

    // `how` beside a failure: a sync's failure says "sync", a build's "build", kept in W/applied.json and said in
    // where.failed; a record without it (an older engine's) still reads, and nothing it had is changed.
    #[tokio::test]
    async fn a_failure_says_how_it_was_being_made_live() {
        use super::{Failure, Outcome};
        use std::sync::Arc;
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        core.begin_build(2);
        let mut failed = Outcome::failed("web's dev server failed after the edit: SyntaxError");
        failed.service = Some("web".into());
        failed.extra.insert("how".into(), serde_json::json!("sync"));
        core.settle(2, &failed);
        let failure = core.st().failure.clone().unwrap();
        assert_eq!(
            (
                failure.generation,
                failure.service.as_deref(),
                failure.how.as_deref()
            ),
            (2, Some("web"), Some("sync"))
        );
        assert_eq!(
            failure.lines,
            vec!["web's dev server failed after the edit: SyntaxError"]
        );
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(core.applied_file()).unwrap()).unwrap();
        assert_eq!(record["failure"]["how"], serde_json::json!("sync"));
        // An older engine's record, without `how`: read as before.
        let old: Failure = serde_json::from_value(
            serde_json::json!({ "generation": 3, "service": "api", "lines": ["x"] }),
        )
        .unwrap();
        assert_eq!(old.how, None);
        assert!(serde_json::to_value(&old).unwrap().get("how").is_none());
    }

    // "the daemon's id written into its manifest at its first start: a write that fails is said in /state and tried
    // again at the next settle" (the daemon's half; the guard's half is guard.rs's twin).
    #[tokio::test]
    async fn the_daemons_id_written_into_its_manifest_at_its_first_start() {
        use super::super::testkit::*;
        let s = scratch();
        std::fs::create_dir_all(&s.state).unwrap();
        // The write's temporary file, named for this test, made a directory: the write fails.
        crate::commands::stack_engine::base::file::testing::fix_temp_suffix(Some("blocked"));
        let blocked = s.state.join("manifest.json.tmp-blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        let core = make(
            options(&s, Some("machine-first")),
            &Arc::new(Fake::default()),
        );
        let said = core
            .state()
            .get("manifestUnnamed")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        assert!(said.starts_with("this machine's id could not be written into its manifest (") && said.ends_with("): a copy of this disk would name no source; tried again each time a build or an apply ends"), "{said}");
        core.settle(1, &Outcome::ok());
        assert!(
            core.state().get("manifestUnnamed").is_some(),
            "still failing: still said"
        );
        std::fs::remove_dir_all(&blocked).unwrap();
        crate::commands::stack_engine::base::file::testing::fix_temp_suffix(None);
        core.settle(2, &Outcome::failed("x"));
        assert_eq!(core.manifest().machine_id.as_deref(), Some("machine-first"));
        assert!(core.state().get("manifestUnnamed").is_none());
        let fine = scratch();
        let core = make(
            options(&fine, Some("machine-fine")),
            &Arc::new(Fake::default()),
        );
        assert!(core.state().get("manifestUnnamed").is_none());
    }
    use super::super::*;
}
