//! What an `/edit` asked with `confirm` or `wait` waits for. The decision is pure over a look at the daemon's core; the loop asks it again
//! whenever the core says something moved, and every 250 ms at most.
//!
//! `LastLive` and `BuildFailed` are the core's records (as /state, /wait and /run give them); they are
//! typed here until the shared types hold them.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use super::sync::Synced;

/// How a build, a start or a sync ended (`BuildOutcome`). Fields the lifecycle does not read ride in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Outcome {
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Default::default()
        }
    }
    pub fn failed(line: impl Into<String>) -> Self {
        Self {
            ok: false,
            lines: Some(vec![line.into()]),
            ..Default::default()
        }
    }
}

/// How the last generation went live, as `/state`'s `lastLive` says it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastLive {
    pub generation: u64,
    /// "sync" (no build) or "build".
    pub kind: String,
    pub ms: i64,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced: Option<BTreeMap<String, Synced>>,
    /// An install that could not run in a dev container: why the edit was built after all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildFailed {
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub lines: Vec<String>,
}

/// What `edit_live` looks at.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CoreLook {
    pub failure: Option<BuildFailed>,
    pub applied: u64,
    pub down: bool,
    /// A build or a sync is in hand.
    pub building: bool,
    /// What is in hand is a sync (no build).
    pub building_sync: bool,
    pub last_live: Option<LastLive>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EditLive {
    /// Of this generation, or of a later one an edit since took it into.
    LastLive(LastLive),
    /// A dev server broke on it.
    BuildFailed(BuildFailed),
    /// A build is what makes it live: /wait is how to wait for one.
    Building,
    TimedOut,
    /// Nothing that runs is made from what changed, or nothing is started now.
    Nothing,
}

impl EditLive {
    /// The fields the reply spreads.
    pub fn fields(&self) -> Map<String, Value> {
        let mut map = Map::new();
        match self {
            EditLive::LastLive(live) => {
                map.insert(
                    "lastLive".into(),
                    serde_json::to_value(live).unwrap_or(Value::Null),
                );
            }
            EditLive::BuildFailed(failed) => {
                map.insert(
                    "buildFailed".into(),
                    serde_json::to_value(failed).unwrap_or(Value::Null),
                );
            }
            EditLive::Building => {
                map.insert("building".into(), Value::Bool(true));
            }
            EditLive::TimedOut => {
                map.insert("timedOut".into(), Value::Bool(true));
            }
            EditLive::Nothing => {}
        }
        map
    }
}

/// One asking: the answer now, or None to wait on. Pure.
pub fn edit_live_step(look: &CoreLook, generation: u64, past_deadline: bool) -> Option<EditLive> {
    if let Some(failure) = &look.failure
        && failure.generation >= generation
        && !look.building
    {
        return Some(EditLive::BuildFailed(failure.clone()));
    }
    if look.applied >= generation && !look.down {
        return Some(match &look.last_live {
            Some(live) if live.generation >= generation => EditLive::LastLive(live.clone()),
            _ => EditLive::Nothing,
        });
    }
    if !look.building {
        return Some(EditLive::Nothing);
    }
    if !look.building_sync {
        return Some(EditLive::Building);
    }
    if past_deadline {
        return Some(EditLive::TimedOut);
    }
    None
}

/// Waits for an edit's generation to go live without a build, at most `bound`. `look` reads the core;
/// `moved` is notified by the core whenever a build or a sync ends.
pub async fn edit_live(
    generation: u64,
    bound: Duration,
    look: impl Fn() -> CoreLook,
    moved: &Notify,
) -> EditLive {
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        let now = tokio::time::Instant::now();
        if let Some(answer) = edit_live_step(&look(), generation, now >= deadline) {
            return answer;
        }
        let wait = (deadline - now).clamp(Duration::from_millis(1), Duration::from_millis(250));
        // The bound ended the wait: what was waited for is read as it stands.
        let _ = tokio::time::timeout(wait, moved.notified()).await;
    }
}

// ---- what the build loop keeps beside the lifecycle ------------------------------------------------------------

pub type Seen = Arc<dyn Fn() -> Option<Value> + Send + Sync>;

/// What the routes read of the build loop that the lifecycle does not keep. Written by the sync loop (devmode's
/// `sync_edit` around a build) and the router follower (`seen`).
#[derive(Default)]
pub struct Core {
    /// What the lifecycle's `building` has in hand is a sync, no build.
    pub building_sync: AtomicBool,
    /// How the last generation went live (`lastLive`).
    pub last_live: Mutex<Option<LastLive>>,
    /// `seen()`: the router's 5xx record since the live generation went live (the router follower's).
    pub seen: Mutex<Option<Seen>>,
    pub(crate) waiters: Notify,
    /// A service whose dev server failed after an edit, or whose program exited under its watcher: said in `/state` until an edit or an apply makes it live again. By service name.
    pub dev_failed: Mutex<std::collections::BTreeMap<String, super::plan::FailedSaid>>,
    /// What a sync in flight is doing in each service, by key.
    pub doing: Mutex<std::collections::HashMap<String, super::plan::Doing>>,
    /// The services whose dev server has reloaded since its containers last started, by key.
    pub reloads: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Per service key: the time of the output last taken as a reload.
    pub last_evidence: Mutex<std::collections::HashMap<String, i64>>,
    /// When the last sync ended.
    pub last_sync_end: std::sync::atomic::AtomicI64,
    /// The services found or made to be of the applied plan since the bring-up that stopped short.
    pub matches_plan: Arc<Mutex<(String, std::collections::HashSet<String>)>>,
    /// Each dev container's address, for the health asked after an edit.
    pub dev_addresses: Arc<Mutex<std::collections::HashMap<String, String>>>,
    /// Each dev service's containers, kept across syncs until forgotten, so an edit does not list the containers again.
    pub dev_containers: Arc<Mutex<std::collections::HashMap<String, Vec<String>>>>,
    /// The re-arm in hand (`rearming`): a later one replaces it.
    pub rearm_epoch: std::sync::atomic::AtomicU64,
}

impl Core {
    /// What is in hand is a sync (true) or a build; set before the lifecycle's `begin_build`.
    pub fn set_sync(&self, sync: bool) {
        self.building_sync
            .store(sync, std::sync::atomic::Ordering::SeqCst);
        self.waiters.notify_waiters();
    }

    /// A generation went live; called before the lifecycle's `settle`.
    pub fn went_live(&self, live: LastLive) {
        *self.last_live.lock_anyway() = Some(live);
        self.waiters.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(generation: u64) -> LastLive {
        LastLive {
            generation,
            kind: "sync".into(),
            ms: 40,
            at: "t".into(),
            synced: None,
            why: None,
        }
    }

    // Dev mode in the daemon: an /edit asked with `confirm` answers with how its own generation was made live; a broken
    // save with what the dev server said; an edit that starts a build at once.
    #[test]
    fn what_an_edit_reply_waits_for() {
        let syncing = CoreLook {
            applied: 1,
            building: true,
            building_sync: true,
            ..Default::default()
        };
        assert_eq!(
            edit_live_step(&syncing, 2, false),
            None,
            "a sync in hand is waited for"
        );
        assert_eq!(edit_live_step(&syncing, 2, true), Some(EditLive::TimedOut));
        let building = CoreLook {
            building: true,
            ..syncing.clone()
        };
        assert_eq!(
            edit_live_step(
                &CoreLook {
                    building_sync: false,
                    ..building
                },
                2,
                false
            ),
            Some(EditLive::Building)
        );
        let done = CoreLook {
            applied: 2,
            last_live: Some(live(2)),
            ..Default::default()
        };
        assert_eq!(
            edit_live_step(&done, 2, false),
            Some(EditLive::LastLive(live(2)))
        );
        let later = CoreLook {
            applied: 3,
            last_live: Some(live(3)),
            ..Default::default()
        };
        assert_eq!(
            edit_live_step(&later, 2, false),
            Some(EditLive::LastLive(live(3))),
            "taken into a later generation"
        );
        let failed = BuildFailed {
            generation: 2,
            service: Some("api".into()),
            lines: vec!["SyntaxError".into()],
        };
        assert_eq!(
            edit_live_step(
                &CoreLook {
                    applied: 1,
                    failure: Some(failed.clone()),
                    ..Default::default()
                },
                2,
                false
            ),
            Some(EditLive::BuildFailed(failed))
        );
        assert_eq!(
            edit_live_step(
                &CoreLook {
                    applied: 1,
                    ..Default::default()
                },
                2,
                false
            ),
            Some(EditLive::Nothing),
            "nothing in hand: nothing to wait for"
        );
        assert_eq!(
            edit_live_step(
                &CoreLook {
                    applied: 2,
                    down: true,
                    ..Default::default()
                },
                2,
                false
            ),
            Some(EditLive::Nothing)
        );
        assert_eq!(
            serde_json::to_value(EditLive::Building.fields()).unwrap(),
            serde_json::json!({ "building": true })
        );
        assert_eq!(
            serde_json::to_value(EditLive::TimedOut.fields()).unwrap(),
            serde_json::json!({ "timedOut": true })
        );
        assert_eq!(
            serde_json::to_value(EditLive::LastLive(live(2)).fields()).unwrap(),
            serde_json::json!({ "lastLive": { "generation": 2, "kind": "sync", "ms": 40, "at": "t" } })
        );
    }
}
