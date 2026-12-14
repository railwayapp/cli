//! The engine's record of dev mode: `S/dev.json`. On the disk, in the workspace's own state directory, so a
//! fork, a save and a resume carry it. Written atomically (a temporary name, renamed), as pretty JSON
//! with two-space indents and a newline.
//!
//! Per-service maps are `BTreeMap`s, so on a rewrite their keys come out sorted. Readers key by name;
//! nothing reads the order. Unknown top-level keys are kept.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEV_FILE: &str = "dev.json";

/// Set by a request to the daemon, per service name: a dev command, or that dev mode is forbidden.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DevSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forbid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FellBack {
    pub command: String,
    pub why: String,
    pub at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub command: String,
    pub at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Failed {
    pub key: String,
    pub at: String,
    pub lines: Vec<String>,
}

/// A dev command that was tried and given up: why, and what was seen of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevRejected {
    pub command: String,
    /// One sentence: "did not answer on port 8080 (...)".
    pub why: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
}

/// `DevRejected` less its command: what a candidate's `rejected` says.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectedWhy {
    pub why: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
}

impl DevRejected {
    pub fn why_part(&self) -> RejectedWhy {
        RejectedWhy {
            why: self.why.clone(),
            at: self.at.clone(),
            port: self.port,
            exit_code: self.exit_code,
            lines: self.lines.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevState {
    /// Set by a request: wins over what is found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<BTreeMap<String, DevSet>>,
    /// A dev command that was tried and did not come up healthy: not tried again while it is the one wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fell_back: Option<BTreeMap<String, FellBack>>,
    /// The dev command of a service that has come up healthy once: not on trial at its next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proven: Option<BTreeMap<String, String>>,
    /// Every dev command tried and given up, the latest last, six at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected: Option<BTreeMap<String, Vec<DevRejected>>>,
    /// Not written any more; read by nothing. Kept as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_seen: Option<BTreeMap<String, Value>>,
    /// When a reload of the service's dev command was last seen after an edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<BTreeMap<String, Seen>>,
    /// Its dev server failed on an edit and nothing has made it live since. Emptied when a daemon starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<BTreeMap<String, Failed>>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The record; `{}` when it is missing or does not parse.
pub fn read_dev_state(state_dir: &Path) -> DevState {
    // A record that is missing or does not parse is the empty one.
    super::super::base::file::read_json(&state_dir.join(DEV_FILE)).unwrap_or_default()
}

pub fn write_dev_state(state_dir: &Path, next: &DevState) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(next).map_err(std::io::Error::other)?;
    crate::commands::sandbox_daemon::base::file::write_private(
        &state_dir.join(DEV_FILE),
        format!("{text}\n"),
    )
}

/// Changes the record and writes it. A write that fails is not an error to the caller (the record is a
/// convenience for the next start); it is returned as it was meant to be.
pub fn update_dev_state(state_dir: &Path, change: impl FnOnce(&mut DevState)) -> DevState {
    let mut state = read_dev_state(state_dir);
    change(&mut state);
    // Said above: a record that cannot be written is not the caller's failure.
    let _ = write_dev_state(state_dir, &state);
    state
}

/// Records that a dev command was tried for a service and given up: the mode's reason (`fellBack`) and the
/// history a chooser reads (`rejected`, six at most, one per command).
pub fn record_rejected(state_dir: &Path, service: &str, rejected: DevRejected) -> DevState {
    update_dev_state(state_dir, |record| {
        record.fell_back.get_or_insert_with(BTreeMap::new).insert(
            service.to_string(),
            FellBack {
                command: rejected.command.clone(),
                why: rejected.why.clone(),
                at: rejected.at.clone(),
            },
        );
        let rows = record
            .rejected
            .get_or_insert_with(BTreeMap::new)
            .entry(service.to_string())
            .or_default();
        rows.retain(|row| row.command != rejected.command);
        rows.push(rejected);
        let excess = rows.len().saturating_sub(6);
        rows.drain(..excess);
    })
}

/// A dev command that came up healthy is proven: it is not on trial at its next start (marked after the
/// services wave). `services`: (name, dev command) of each service with a dev command.
pub fn mark_proven(state_dir: &Path, services: &[(String, String)]) {
    let record = read_dev_state(state_dir);
    let fresh: Vec<_> = services
        .iter()
        .filter(|(name, command)| record.proven.as_ref().and_then(|p| p.get(name)) != Some(command))
        .collect();
    if fresh.is_empty() {
        return;
    }
    update_dev_state(state_dir, |record| {
        let proven = record.proven.get_or_insert_with(BTreeMap::new);
        for (name, command) in fresh {
            proven.insert(name.clone(), command.clone());
        }
    });
}

/// Reloads seen by a sync, by service name: (dev command, ISO time).
pub fn record_seen(state_dir: &Path, seen: &[(String, String, String)]) {
    if seen.is_empty() {
        return;
    }
    update_dev_state(state_dir, |record| {
        let map = record.seen.get_or_insert_with(BTreeMap::new);
        for (name, command, at) in seen {
            map.insert(
                name.clone(),
                Seen {
                    command: command.clone(),
                    at: at.clone(),
                },
            );
        }
    });
}

/// Says, or takes back, that a service's dev server failed on an edit.
/// `name` None empties the record (a daemon starting knows nothing of what failed before it).
pub fn record_failed(
    state_dir: &Path,
    name: Option<&str>,
    key: &str,
    failed: Option<(String, Vec<String>)>,
) {
    update_dev_state(state_dir, |record| {
        match (name, failed) {
            (Some(name), Some((at, lines))) => {
                record.failed.get_or_insert_with(BTreeMap::new).insert(
                    name.to_string(),
                    Failed {
                        key: key.to_string(),
                        at,
                        lines,
                    },
                );
            }
            (Some(name), None) => {
                if let Some(map) = record.failed.as_mut() {
                    map.remove(name);
                }
            }
            (None, _) => {}
        }
        if name.is_none() || record.failed.as_ref().is_some_and(BTreeMap::is_empty) {
            record.failed = None;
        }
    });
}

/// What a `/dev` request asks of one service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DevAsk {
    pub service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forbid: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clear: bool,
}

/// The record's change for a `/dev` request: what was given up is forgotten for the
/// command asked for (or, with clear, everything), and the request is kept or cleared.
pub fn apply_dev_ask(record: &mut DevState, service: &str, asked: &DevAsk, at: &str) {
    if let Some(map) = record.fell_back.as_mut() {
        map.remove(service);
    }
    if let Some(map) = record.not_seen.as_mut() {
        map.remove(service);
    }
    if let Some(rows) = record.rejected.as_mut().and_then(|r| r.get_mut(service)) {
        if asked.clear {
            rows.clear();
        } else {
            rows.retain(|row| Some(&row.command) != asked.command.as_ref());
        }
    }
    if asked.clear {
        if let Some(map) = record.set.as_mut() {
            map.remove(service);
        }
    } else {
        let entry = if asked.forbid {
            DevSet {
                command: None,
                forbid: true,
                at: Some(at.to_string()),
            }
        } else {
            DevSet {
                command: asked.command.clone(),
                forbid: false,
                at: Some(at.to_string()),
            }
        };
        record
            .set
            .get_or_insert_with(BTreeMap::new)
            .insert(service.to_string(), entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dev_ask_changes_the_record_as_set_dev_does() {
        let mut record = DevState {
            fell_back: Some(
                [(
                    "api".to_string(),
                    FellBack {
                        command: "a".into(),
                        why: "w".into(),
                        at: "t".into(),
                    },
                )]
                .into_iter()
                .collect(),
            ),
            rejected: Some(
                [(
                    "api".to_string(),
                    vec![
                        DevRejected {
                            command: "a".into(),
                            ..Default::default()
                        },
                        DevRejected {
                            command: "b".into(),
                            ..Default::default()
                        },
                    ],
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };
        apply_dev_ask(
            &mut record,
            "api",
            &DevAsk {
                service: "api".into(),
                command: Some("a".into()),
                ..Default::default()
            },
            "now",
        );
        assert!(record.fell_back.as_ref().unwrap().is_empty());
        assert_eq!(
            record.rejected.as_ref().unwrap()["api"]
                .iter()
                .map(|r| r.command.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );
        assert_eq!(
            record.set.as_ref().unwrap()["api"],
            DevSet {
                command: Some("a".into()),
                forbid: false,
                at: Some("now".into())
            }
        );
        apply_dev_ask(
            &mut record,
            "api",
            &DevAsk {
                service: "api".into(),
                forbid: true,
                ..Default::default()
            },
            "now",
        );
        assert_eq!(
            serde_json::to_value(&record.set.as_ref().unwrap()["api"]).unwrap(),
            serde_json::json!({ "forbid": true, "at": "now" })
        );
        apply_dev_ask(
            &mut record,
            "api",
            &DevAsk {
                service: "api".into(),
                clear: true,
                ..Default::default()
            },
            "now",
        );
        assert!(record.set.as_ref().unwrap().is_empty());
        assert!(record.rejected.as_ref().unwrap()["api"].is_empty());
    }
}
