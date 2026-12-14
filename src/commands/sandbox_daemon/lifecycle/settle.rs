//! The settle of a forked disk and what `/state` says of it. The hosts' own settle and the home's check are
//! `hosts.rs`.

use std::path::Path;

use serde_json::{Value, json};

use super::super::base::file::read_json;
use super::super::types::LockState;
use super::lifetime::{looks_serve, pid_runs};
use super::ready::{MARK_FILE, SETTLE_STEP};
use super::{Obj, Settled, Step, iso};

/// [`SETTLE_STEP`] as manifests written by earlier engines hold it (`failed.what`).
const SETTLE_STEP_BEFORE: &str = "settle what the copy carried";

/// What the last settle of a disk did, for its sandbox (`SETTLED_FILE`).
pub const SETTLED_FILE: &str = "settled.json";
/// The turns in flight when the last save of this disk was taken.
pub const TURNS_AT_SAVE: &str = "turns-at-save.json";
/// On a fork: the turns the save it came from recorded in flight (they ended on the source).
pub const TURNS_ENDED: &str = "turns-ended-on-source.json";

fn write_json(file: &Path, value: &Value) -> std::io::Result<()> {
    crate::commands::sandbox_daemon::base::file::write_private(file, format!("{value}\n"))
}

/// `[{ host, id, since? }]` of a turns file, the rows that are well formed.
fn saved_turns(file: &Path) -> Vec<Value> {
    let Some(Value::Array(turns)) = read_json::<Value>(file).and_then(|v| v.get("turns").cloned())
    else {
        return vec![];
    };
    turns
        .into_iter()
        .filter_map(|turn| {
            let host = turn.get("host")?.as_str()?.to_string();
            let id = turn.get("id")?.as_str()?.to_string();
            let mut row = Obj::new();
            row.insert("host".into(), json!(host));
            row.insert("id".into(), json!(id));
            if let Some(since) = turn.get("since").filter(|s| s.is_number()) {
                row.insert("since".into(), since.clone());
            }
            Some(Value::Object(row))
        })
        .collect()
}

/// ONE idempotent step, run at the daemon's start and first in the ready procedure. A disk is a copy
/// when its mark names another sandbox, or, never marked, when its manifest does; one with neither is marked and
/// nothing is cleared. The mark is written last, so a step killed half-way is done again by the next caller.
/// `home`: the home whose live-written state is checked and whose hosts are settled (a sandbox's own; `None` on a
/// machine that is not one).
pub fn settle_copy(
    state_dir: &Path,
    sandbox_id: &str,
    home: Option<&Path>,
) -> std::io::Result<Settled> {
    let mark = state_dir.join(MARK_FILE);
    let marked = std::fs::read_to_string(&mark)
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    if marked == sandbox_id {
        return Ok(Settled::default());
    }
    let manifest = read_json::<Value>(&state_dir.join("manifest.json"))
        .and_then(|m| {
            m.get("sandboxId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|id| !id.is_empty());
    let from = if !marked.is_empty() {
        Some(marked)
    } else {
        manifest.filter(|id| id != sandbox_id)
    };
    std::fs::create_dir_all(state_dir)?;
    let Some(from) = from else {
        crate::commands::sandbox_daemon::base::file::write_private(
            &mark,
            format!("{sandbox_id}\n"),
        )?;
        return Ok(Settled::default());
    };
    let mut cleared: Vec<String> = vec![];
    for (file, what) in [
        ("keep.json", "an explicit keep"),
        ("host.json", "the registered host"),
    ] {
        if state_dir.join(file).exists() {
            // Said cleared either way: a file that cannot be removed is one this fork cannot act on.
            let _ = std::fs::remove_file(state_dir.join(file));
            cleared.push(what.into());
        }
    }
    cleared.extend(mark_carried_runs(state_dir, &from));
    cleared.extend(clear_foreign_session(state_dir, sandbox_id));
    cleared.extend(end_saved_turns(state_dir, &from)?);
    // The home's live-written state, checked before any host is settled or started on it; then each
    // known host's carried identity and leave to continue turns.
    let mut unsettled = vec![];
    if let Some(home) = home {
        let hosts = super::hosts::hosts();
        let table = super::hosts::processes();
        let host_runs = hosts.iter().any(|host| host.server(&table, home).is_some());
        cleared.extend(super::hosts::check_home(
            home,
            host_runs,
            std::time::Duration::from_millis(super::hosts::HOME_CHECK_MS),
            chrono::Utc::now(),
        ));
        let (said, left) =
            super::hosts::settle_hosts(state_dir, sandbox_id, home, &hosts, &|| table.clone());
        cleared.extend(said);
        unsettled = left;
    }
    let at = iso(super::super::base::clock::now_ms());
    let mut record =
        json!({ "sandbox": sandbox_id, "copy": true, "from": from, "cleared": cleared });
    if !unsettled.is_empty() {
        record["unsettled"] = json!(
            unsettled
                .iter()
                .map(|u| json!({ "host": u.host, "base": u.base, "why": u.why }))
                .collect::<Vec<_>>()
        );
    }
    record["at"] = json!(at);
    write_json(&state_dir.join(SETTLED_FILE), &record)?;
    crate::commands::sandbox_daemon::base::file::write_private(&mark, format!("{sandbox_id}\n"))?;
    Ok(Settled {
        copy: true,
        from: Some(from),
        cleared,
    })
}

/// Marks each run the source started as carried from it (a run in flight there loses its pid: how it ended is not
/// known here). Says how many were marked.
fn mark_carried_runs(state_dir: &Path, from: &str) -> Option<String> {
    let mut runs: Vec<String> = std::fs::read_dir(state_dir.join("runs"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    runs.sort();
    let (mut flying, mut marked_runs) = (0u32, 0u32);
    for name in runs {
        let dir = state_dir.join("runs").join(name);
        if dir.join("carried").exists() {
            continue;
        }
        if std::fs::write(dir.join("carried"), format!("{from}\n")).is_ok() {
            marked_runs += 1;
            if !dir.join("status").exists() && dir.join("pid").exists() {
                // The run is marked carried, so its pid is not read again even if this removal fails.
                let _ = std::fs::remove_file(dir.join("pid"));
                flying += 1;
            }
        }
    }
    (marked_runs > 0).then(|| {
        format!(
            "{marked_runs} run{} of the source marked as its own{}",
            if marked_runs == 1 { "" } else { "s" },
            if flying > 0 {
                format!(
                    " ({flying} in flight there: how {} ended is not known here)",
                    if flying == 1 { "it" } else { "they" }
                )
            } else {
                String::new()
            }
        )
    })
}

/// The session's pid file: one that names its sandbox is this sandbox's or it is not; one from older code names none,
/// and is kept only if its pid is a serve process of this machine. Says when the source's was removed.
fn clear_foreign_session(state_dir: &Path, sandbox_id: &str) -> Option<String> {
    let parent = state_dir.parent()?;
    let session = parent.join("alive.pid");
    let text = std::fs::read_to_string(&session).ok()?;
    let mut lines = text.split('\n');
    let pid: i64 = lines.next().unwrap_or("").trim().parse().unwrap_or(0);
    let named = lines.next().unwrap_or("").trim().to_string();
    let foreign = if named.is_empty() {
        !(pid != 0 && pid_runs(pid) && looks_serve(pid))
    } else {
        named != sandbox_id
    };
    if !foreign {
        return None;
    }
    // Best effort: a session file left behind names another sandbox, so it is not believed on this fork.
    let _ = std::fs::remove_file(&session);
    // The ended record of a foreign session says nothing on this fork; absent is the aim.
    let _ = std::fs::remove_file(parent.join("alive.ended.json"));
    Some("the source's session pid file".into())
}

/// The turns the save recorded in flight: on this fork they ended on the source. Says how many.
fn end_saved_turns(state_dir: &Path, from: &str) -> std::io::Result<Option<String>> {
    let at_save = saved_turns(&state_dir.join(TURNS_AT_SAVE));
    // Already read: a file that cannot be removed changes nothing this settle says.
    let _ = std::fs::remove_file(state_dir.join(TURNS_AT_SAVE));
    let Some(first) = at_save.first() else {
        // Absent is the usual case; nothing here depends on the removal.
        let _ = std::fs::remove_file(state_dir.join(TURNS_ENDED));
        return Ok(None);
    };
    write_json(
        &state_dir.join(TURNS_ENDED),
        &json!({ "from": from, "turns": at_save }),
    )?;
    let n = at_save.len();
    let since = first
        .get("since")
        .and_then(Value::as_i64)
        .map(|s| format!(", since {}", iso(s)))
        .unwrap_or_default();
    Ok(Some(format!(
        "{} in flight when the save was taken ({} thread {}{since}{}): {} ended on the source, not here",
        if n == 1 {
            "a turn".to_string()
        } else {
            format!("{n} turns")
        },
        first["host"].as_str().unwrap_or(""),
        first["id"].as_str().unwrap_or(""),
        if n > 1 {
            format!(", and {} more", n - 1)
        } else {
            String::new()
        },
        if n == 1 { "it" } else { "they" },
    )))
}

/// What the last settle of this disk did, when it was this sandbox's.
pub fn last_settle(state_dir: &Path, sandbox_id: &str) -> Option<Vec<String>> {
    let kept = read_json::<Value>(&state_dir.join(SETTLED_FILE))
        .filter(|kept| kept.get("sandbox").and_then(Value::as_str) == Some(sandbox_id))?;
    Some(
        kept.get("cleared")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| r.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// What this disk carried when this sandbox first met it, and the settle's own
/// failure. `None` when there is nothing to say.
pub fn carried_state(
    state_dir: &Path,
    sandbox_id: &str,
    lock: LockState,
    step: Option<&Step>,
) -> Option<Value> {
    let last = read_json::<Value>(&state_dir.join(SETTLED_FILE))
        .filter(|kept| kept.get("sandbox").and_then(Value::as_str) == Some(sandbox_id));
    let failed = (lock == LockState::Failed && step.is_some_and(|s| s.what == SETTLE_STEP || s.what == SETTLE_STEP_BEFORE)).then(|| {
        format!(
            "the settle of what this disk carried failed ({}): what it carried may still act or hold here, and nothing is claimed of this fork",
            step.and_then(|s| s.reason.clone()).unwrap_or_else(|| "no reason given".into())
        )
    });
    if last.is_none()
        && failed.is_none()
        && super::hosts::settled_hosts(state_dir, sandbox_id).is_empty()
    {
        return None;
    }
    let last = last.unwrap_or(Value::Null);
    let mut out = Obj::new();
    if let Some(from) = last
        .get("from")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty())
    {
        out.insert("from".into(), json!(from));
    }
    out.insert(
        "cleared".into(),
        last.get("cleared")
            .cloned()
            .filter(Value::is_array)
            .unwrap_or(json!([])),
    );
    if let Some(at) = last
        .get("at")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
    {
        out.insert("at".into(), json!(at));
    }
    out.insert(
        "hosts".into(),
        json!(super::hosts::settled_hosts(state_dir, sandbox_id)),
    );
    if let Some(unsettled) = last
        .get("unsettled")
        .filter(|u| u.as_array().is_some_and(|a| !a.is_empty()))
    {
        out.insert("unsettled".into(), unsettled.clone());
        out.insert("claimed".into(), json!(false));
    }
    if let Some(restored) = last
        .get("restored")
        .filter(|r| r.as_array().is_some_and(|a| !a.is_empty()))
    {
        out.insert("restored".into(), restored.clone());
    }
    if let Some(failed) = failed {
        out.insert("failed".into(), json!(failed));
        out.insert("claimed".into(), json!(false));
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "aaaaaaaa-1111-2222-3333-444444444444";
    const COPY: &str = "bbbbbbbb-9999-8888-7777-666666666666";

    // A fork's keep, host, runs and session are cleared once; the mark is last.
    #[test]
    fn a_copy_is_settled_once_and_said_in_state() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path().join("local").join("workspace");
        std::fs::create_dir_all(w.join("runs/r1")).unwrap();
        std::fs::write(
            w.join("manifest.json"),
            json!({ "sandboxId": SOURCE, "branch": "main" }).to_string(),
        )
        .unwrap();
        std::fs::write(w.join("keep.json"), "{}").unwrap();
        std::fs::write(w.join("runs/r1/pid"), "123").unwrap();
        std::fs::write(dir.path().join("local/alive.pid"), format!("1\n{SOURCE}\n")).unwrap();
        let settled = settle_copy(&w, COPY, None).unwrap();
        assert_eq!(
            (settled.copy, settled.from.as_deref()),
            (true, Some(SOURCE))
        );
        assert_eq!(
            settled.cleared,
            vec![
                "an explicit keep".to_string(),
                "1 run of the source marked as its own (1 in flight there: how it ended is not known here)".into(),
                "the source's session pid file".into()
            ]
        );
        assert_eq!(
            std::fs::read_to_string(w.join("runs/r1/carried")).unwrap(),
            format!("{SOURCE}\n")
        );
        assert!(!w.join("runs/r1/pid").exists() && !w.join("keep.json").exists());
        assert_eq!(
            std::fs::read_to_string(w.join(MARK_FILE)).unwrap(),
            format!("{COPY}\n")
        );
        // Once: the mark names this sandbox.
        assert_eq!(settle_copy(&w, COPY, None).unwrap(), Settled::default());
        let carried = carried_state(&w, COPY, LockState::Preparing, None).unwrap();
        assert_eq!(
            (
                carried["from"].clone(),
                carried["hosts"].clone(),
                carried["cleared"].as_array().map(Vec::len)
            ),
            (json!(SOURCE), json!([]), Some(3))
        );
        assert_eq!(carried_state(&w, "another", LockState::Open, None), None);
    }

    // A disk with no mark and a manifest naming no other sandbox is this sandbox's own first boot: marked only.
    #[test]
    fn a_first_boot_is_marked_and_nothing_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path().join("workspace");
        std::fs::create_dir_all(&w).unwrap();
        std::fs::write(w.join("keep.json"), "{}").unwrap();
        assert_eq!(settle_copy(&w, COPY, None).unwrap(), Settled::default());
        assert!(w.join("keep.json").exists());
        assert_eq!(
            std::fs::read_to_string(w.join(MARK_FILE)).unwrap(),
            format!("{COPY}\n")
        );
        assert_eq!(carried_state(&w, COPY, LockState::Open, None), None);
    }

    // A failed settle is said under the step's name now and under the name earlier engines wrote in the manifest;
    // another failed step is not the settle's.
    #[test]
    fn a_failed_settle_is_said_under_either_name() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path().join("workspace");
        std::fs::create_dir_all(&w).unwrap();
        for what in [SETTLE_STEP, SETTLE_STEP_BEFORE] {
            let step = Step::failed(0, what, "the disk is damaged".into());
            let carried = carried_state(&w, COPY, LockState::Failed, Some(&step)).unwrap();
            assert_eq!(carried["claimed"], json!(false), "{what}");
            assert!(
                carried["failed"]
                    .as_str()
                    .is_some_and(|f| f.contains("the disk is damaged")),
                "{carried}"
            );
        }
        let other = Step::failed(3, "start the services", "no".into());
        assert_eq!(
            carried_state(&w, COPY, LockState::Failed, Some(&other)),
            None
        );
    }
}
