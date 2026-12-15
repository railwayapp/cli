//! The lock:
//! what the daemon will do for a request, kept on disk so that a successor comes up in the same state.
//!
//! `preparing` and `failed` live in `W/manifest.json`; `sealing`, `sealed`, `closing`, "down" and "frozen" live in
//! `W/lock.json` under the machine's id. A copy of a sealed disk is another machine: the file does not seal it.

use crate::commands::stack_engine::base::file::write_private;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Lifecycle, Obj, Reply, State, iso, now_ms};

/// `preparing | failed | open | sealing | sealed | closing`: the shared type (types.rs), with the lifecycle's
/// own questions of it. Inherent methods and `Display` may live here: the type is this crate's.
use super::super::types::LockState;

impl LockState {
    /// Sealing or sealed: under a quiet seal nothing reaches the disk.
    pub fn sealish(self) -> bool {
        matches!(self, Self::Sealing | Self::Sealed)
    }
    /// The states `lock.json` holds.
    pub fn held(self) -> bool {
        matches!(self, Self::Sealing | Self::Sealed | Self::Closing)
    }
}

impl std::fmt::Display for LockState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A seal's holder as `lock.json` keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HolderRecord {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

/// `W/lock.json`: `{ machineId, lock, down, kind?, frozen?, durable?, holders?, sinceSeal, at }`, in that order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockRecord {
    #[serde(default)]
    pub machine_id: String,
    pub lock: LockState,
    #[serde(default)]
    pub down: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holders: Option<Vec<HolderRecord>>,
    #[serde(default)]
    pub since_seal: Vec<String>,
    #[serde(default)]
    pub at: String,
}

pub(crate) fn lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("lock.json")
}

fn read_record(file: &Path) -> Option<LockRecord> {
    super::super::base::file::read_json(file)
}

impl Lifecycle {
    /// The lock's setter: every assignment is written (`set lock`). Leaving a seal writes the replies kept aside.
    pub(crate) fn set_lock(&self, next: LockState) {
        let left_seal = {
            let mut st = self.st();
            let was = st.lock;
            st.lock = next;
            // A seal: every service is on its way up again from here (`this.upAgain.clear()`).
            if next == LockState::Sealed && was != next {
                st.up_again.clear();
            }
            self.keep_lock(&mut st, was != next);
            !next.sealish()
                && was != next
                && (!st.held_replies.is_empty() || self.opts.quiet_dir.is_some())
        };
        if left_seal {
            self.write_held_replies();
            // What http.rs's reply cache answered under the quiet seal reaches the disk too.
            self.hooks.write_held_replies();
        }
        self.wake();
    }

    /// A seal begun: `Open` becomes `Sealing` in one hold of the state, or the lock as it is when it is not open.
    pub(crate) fn begin_seal(&self) -> Result<(), LockState> {
        {
            let mut st = self.st();
            if st.lock != LockState::Open {
                return Err(st.lock);
            }
            st.since_seal.clear();
            st.lock = LockState::Sealing;
            self.keep_lock(&mut st, true);
        }
        self.wake();
        Ok(())
    }

    pub(crate) fn set_down(&self, st: &mut State, next: bool) {
        st.down = next;
        self.keep_lock(st, false);
    }

    pub(crate) fn set_frozen(&self, st: &mut State, next: bool) {
        st.frozen = next;
        self.keep_lock(st, false);
    }

    /// Writes the lock, "down" and what changed while sealed; removes the file when a successor needs
    /// to know nothing. Under a quiet seal only a change of the lock itself reaches the disk; the rest goes aside.
    pub(crate) fn keep_lock(&self, st: &mut State, changed: bool) {
        if !st.started {
            return;
        }
        let quiet = self.opts.quiet_dir.as_deref();
        let aside =
            !changed && st.lock == LockState::Sealed && st.sealed_written && quiet.is_some();
        if !aside {
            st.sealed_written = st.lock == LockState::Sealed && !st.sealers.is_empty();
        }
        let held = st.lock.held();
        if !aside && let Some(dir) = quiet {
            // Absent is the aim: an aside copy left behind is replaced by the next write.
            let _ = std::fs::remove_file(dir.join("lock.json"));
        }
        let file = lock_file(&self.opts.state_dir);
        if !held && !st.down && !st.frozen {
            // Absent is the aim; the lock in memory says open either way.
            let _ = std::fs::remove_file(&file);
            return;
        }
        let record = LockRecord {
            machine_id: self
                .opts
                .machine
                .as_ref()
                .map(|s| s.id.clone())
                .unwrap_or_default(),
            lock: if held { st.lock } else { LockState::Open },
            down: st.down,
            kind: st.frozen.then(|| "freeze".to_string()),
            frozen: st.frozen.then_some(true),
            durable: st.frozen.then(|| st.durable.clone()),
            holders: (!st.sealers.is_empty()).then(|| {
                st.sealers
                    .iter()
                    .map(|(token, h)| HolderRecord {
                        token: token.clone(),
                        by: h.by.clone(),
                        since: h.since,
                        until: h.until,
                    })
                    .collect()
            }),
            since_seal: st.since_seal.iter().cloned().collect(),
            at: iso(now_ms()),
        };
        let target = match (aside, quiet) {
            (true, Some(dir)) => dir.join("lock.json"),
            _ => file,
        };
        if let Ok(text) = serde_json::to_string(&record) {
            // Best effort: the lock in memory is the truth; the file is for a successor.
            let _ = write_private(&target, format!("{text}\n"));
        }
    }

    /// At start, before anything is served, the state the daemon before this one was in.
    pub(crate) fn take_lock(&self, st: &mut State) {
        let file = lock_file(&self.opts.state_dir);
        let mut kept = read_record(&file);
        if let (Some(dir), Some(found)) = (self.opts.quiet_dir.as_deref(), kept.as_ref())
            && found.lock == LockState::Sealed
            && let Some(aside) = read_record(&dir.join("lock.json"))
            && aside.lock == LockState::Sealed
            && aside.machine_id == found.machine_id
            && aside.at >= found.at
        {
            kept = Some(aside);
        }
        st.started = true;
        let Some(kept) = kept else { return };
        let here = self
            .opts
            .machine
            .as_ref()
            .map(|s| s.id.as_str())
            .unwrap_or("");
        if kept.machine_id != here || st.lock != LockState::Open {
            if st.lock == LockState::Open {
                // A stale keep left behind is read as stale again, so nothing depends on the removal.
                let _ = std::fs::remove_file(&file);
            }
            return;
        }
        st.since_seal.extend(kept.since_seal.iter().cloned());
        st.down = kept.down;
        st.frozen = kept.frozen == Some(true);
        if st.frozen
            && let Some(durable) = &kept.durable
        {
            st.durable = durable.clone();
        }
        if matches!(kept.lock, LockState::Sealed | LockState::Closing) {
            st.lock = kept.lock;
        }
        if kept.lock == LockState::Sealed {
            for holder in kept.holders.unwrap_or_default() {
                let since = if holder.since > 0 {
                    holder.since
                } else {
                    now_ms()
                };
                let by = if holder.by.is_empty() {
                    "a take".to_string()
                } else {
                    holder.by
                };
                st.sealers.push((
                    holder.token,
                    super::seal::Holder {
                        by,
                        since,
                        until: holder.until.filter(|u| *u > 0),
                    },
                ));
            }
        }
        if kept.lock == LockState::Sealing {
            st.down = true;
            st.interrupted = Some("a seal was in progress when the daemon before this one went: it was not completed, the workspace is open and its services are being started again".into());
        }
        self.keep_lock(st, false);
    }

    /// The guard every route below the mark passes: 503 `{ where, error, …state }` while `preparing` or `failed`.
    #[cfg(test)]
    pub fn guard(&self) -> Option<Reply> {
        let (lock, step) = {
            let st = self.st();
            (st.lock, st.step.clone())
        };
        if !matches!(lock, LockState::Preparing | LockState::Failed) {
            return None;
        }
        let error = if lock == LockState::Failed {
            format!(
                "this machine failed to become ready at step {} ({}): {}. It can only be destroyed.",
                step.as_ref()
                    .map(|s| s.n.to_string())
                    .unwrap_or_else(|| "undefined".into()),
                step.as_ref()
                    .map(|s| s.what.as_str())
                    .unwrap_or("undefined"),
                step.as_ref()
                    .and_then(|s| s.reason.as_deref())
                    .unwrap_or("undefined"),
            )
        } else {
            format!(
                "not ready: step {} ({})",
                step.as_ref().map(|s| s.n).unwrap_or(0),
                step.as_ref().map(|s| s.what.as_str()).unwrap_or("starting"),
            )
        };
        let mut rest = Obj::new();
        rest.insert("error".into(), json!(error));
        rest.extend(self.state());
        Some(Reply::new(
            503,
            serde_json::Value::Object(self.with_where(rest)),
        ))
    }

    /// `/edit` and `/run` (and `/plan/up`): under a seal they wait, bounded, for it to lift; closing refuses at once.
    /// On success the request counts as in flight until the guard drops (a seal waits for it).
    #[cfg(test)]
    pub async fn gate_edit_or_run(
        self: &std::sync::Arc<Self>,
        is_run: bool,
    ) -> Result<InFlight, Reply> {
        if self.lock().sealish() {
            let wait = self.opts.sealed_wait_ms;
            self.until(wait, |st| {
                matches!(st.lock, LockState::Open | LockState::Closing)
            })
            .await;
        }
        let lock = {
            let mut st = self.st();
            if st.lock == LockState::Open {
                st.in_flight += 1;
                if is_run {
                    st.runs_in_flight += 1;
                }
            }
            st.lock
        };
        if lock != LockState::Open {
            let error = if lock == LockState::Closing {
                "this machine is being stopped for good: nothing can be edited or run in it any more"
            } else {
                "paused for a snapshot: nothing can be edited or run until it is lifted"
            };
            let mut rest = Obj::new();
            rest.insert("ok".into(), json!(false));
            rest.insert("error".into(), json!(error));
            rest.insert("lock".into(), json!(lock));
            return Err(Reply::new(
                423,
                serde_json::Value::Object(self.with_where(rest)),
            ));
        }
        Ok(InFlight {
            core: self.clone(),
            is_run,
        })
    }

    /// `/wait` and `/run` while a caller's bring-up is awaited: refused with the reason, not held.
    pub fn awaiting_gate(&self) -> Option<Reply> {
        let (failed, said) = {
            let st = self.st();
            let awaiting = st.awaiting_up.as_ref()?;
            (awaiting.failed.clone(), super::ready::not_up_yet(awaiting))
        };
        let mut rest = Obj::new();
        rest.insert("error".into(), json!(said));
        match failed {
            Some(failed) => rest.insert("bringUpFailed".into(), json!(failed)),
            None => rest.insert("awaitingUp".into(), json!(true)),
        };
        Some(Reply::new(
            503,
            serde_json::Value::Object(self.with_where(rest)),
        ))
    }
}

/// An `/edit` or `/run` in flight: what a seal and a hold wait for. Dropped when the request has ended.
#[cfg(test)]
pub struct InFlight {
    core: std::sync::Arc<Lifecycle>,
    is_run: bool,
}

#[cfg(test)]
impl Drop for InFlight {
    fn drop(&mut self) {
        {
            let mut st = self.core.st();
            st.in_flight = st.in_flight.saturating_sub(1);
            if self.is_run {
                st.runs_in_flight = st.runs_in_flight.saturating_sub(1);
            }
        }
        self.core.wake();
    }
}
