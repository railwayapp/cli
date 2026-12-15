//! Every check's whole answer kept under its handle (`checkId`) and read back whole by `POST /git {"check": <handle>}`;
//! `/git.lastCheck` says the newest. The last [`KEEP`] are kept.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const KEEP: usize = 20;

fn dir(work: &Path) -> PathBuf {
    work.join("checks")
}

/// A handle as a file name: letters, digits, `.`, `_`, `-`, at most 100; anything else is not a handle.
fn file_of(work: &Path, handle: &str) -> Option<PathBuf> {
    let fine = !handle.is_empty()
        && handle.len() <= 100
        && !handle.starts_with('.')
        && handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    fine.then(|| dir(work).join(format!("{handle}.json")))
}

/// The record a check is kept as: its verdict flat (`count`, every row, generation, images, start and end), with
/// the whole `/run` reply beside it (`answer`).
pub fn record(handle: &str, now_ms: i64, answer: &Value) -> Value {
    let check = answer.get("check").cloned().unwrap_or(Value::Null);
    let passed = check.get("passed").and_then(Value::as_u64).unwrap_or(0);
    let failed = check.get("failed").and_then(Value::as_u64).unwrap_or(0);
    let check_ms = answer.get("checkMs").and_then(Value::as_i64).unwrap_or(0);
    let iso = super::super::base::clock::iso;
    let images: serde_json::Map<String, Value> = answer
        .pointer("/promotion/services")
        .and_then(Value::as_object)
        .map(|services| {
            services
                .iter()
                .filter_map(|(name, s)| Some((name.clone(), s.get("image")?.clone())))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "checkId": handle,
        "ok": failed == 0,
        "generation": answer.pointer("/where/generation").cloned().unwrap_or(Value::Null),
        "count": { "passed": passed, "failed": failed, "total": passed + failed },
        "rows": check.get("results").cloned().filter(|r| !r.is_null()).unwrap_or(json!([])),
        "failures": check.get("failures").cloned().filter(|r| !r.is_null()).unwrap_or(json!([])),
        "production": check.get("production").cloned().unwrap_or(Value::Null),
        "images": images,
        "startedAt": iso(now_ms - check_ms),
        "endedAt": iso(now_ms),
        "answer": answer,
    })
}

/// Keeps a check's reply (`answer`) under the caller's request id, or one made here, and says it as `checkId` in
/// the reply.
pub fn keep(work: &Path, asked: Option<&str>, answer: &mut Value) {
    let now = super::super::base::clock::now_ms();
    let made = format!("check-{now}-{:x}", rand::random::<u32>());
    let handle = asked
        .filter(|h| file_of(work, h).is_some())
        .map(str::to_string)
        .unwrap_or(made);
    let Some(object) = answer.as_object_mut() else {
        return;
    };
    object.insert("checkId".into(), json!(handle));
    let kept = record(&handle, now, answer);
    let (Some(file), Ok(())) = (file_of(work, &handle), std::fs::create_dir_all(dir(work))) else {
        return;
    };
    if super::super::base::file::write_atomic_if_changed(&file, kept.to_string(), 0o600).is_err() {
        return;
    }
    let last = json!({
        "checkId": handle,
        "at": kept.get("endedAt"),
        "ok": kept.get("ok"),
        "generation": kept.get("generation"),
        "count": kept.get("count"),
    });
    let _ = super::super::base::file::write_atomic_if_changed(
        &dir(work).join("last"),
        last.to_string(),
        0o600,
    );
    prune(work);
}

fn prune(work: &Path) {
    let Ok(entries) = std::fs::read_dir(dir(work)) else {
        return;
    };
    let mut kept: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    kept.sort();
    let over = kept.len().saturating_sub(KEEP);
    for (_, path) in kept.into_iter().take(over) {
        let _ = std::fs::remove_file(path);
    }
}

/// The kept answer of a check, by its handle.
pub fn read(work: &Path, handle: &str) -> Option<Value> {
    let text = std::fs::read_to_string(file_of(work, handle)?).ok()?;
    serde_json::from_str(&text).ok()
}

/// `/git.lastCheck`: the newest check kept.
pub fn last(work: &Path) -> Option<Value> {
    super::super::base::file::read_json(&dir(work).join("last"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_kept_whole_under_its_handle_and_the_last_is_said() {
        let work = tempfile::tempdir().unwrap();
        // A /run {"check": true} reply as run.rs makes it; the client reads the pointer (`lastCheck`: checkId, at,
        // ok, generation) and the kept record (`answer`, or count, rows, failures).
        let mut answer = json!({
            "where": { "generation": 4 },
            "checkMs": 1200,
            "check": { "passed": 1, "failed": 1, "failures": ["api: GET /health answered 500"],
                "results": [{ "ok": false, "subject": "api" }, { "ok": true, "subject": "web" }] },
        });
        keep(work.path(), Some("h-1"), &mut answer);
        assert_eq!(answer["checkId"], "h-1");
        let kept = read(work.path(), "h-1").unwrap();
        assert_eq!(kept["answer"], answer);
        assert_eq!(
            kept["count"],
            json!({ "passed": 1, "failed": 1, "total": 2 })
        );
        assert_eq!(kept["rows"], answer["check"]["results"]);
        assert_eq!(kept["failures"], answer["check"]["failures"]);
        let pointer = last(work.path()).unwrap();
        assert_eq!(pointer["checkId"], "h-1");
        assert_eq!(pointer["ok"], false);
        assert_eq!(pointer["generation"], 4);
        assert_eq!(pointer["at"], kept["endedAt"]);
        // No usable id: one is made.
        let mut other = json!({ "ok": true, "check": { "passed": 1, "failed": 0 } });
        keep(work.path(), Some("../x"), &mut other);
        let made = other["checkId"].as_str().unwrap().to_string();
        assert!(made.starts_with("check-"));
        assert!(read(work.path(), &made).is_some());
        assert!(read(work.path(), "../x").is_none());
        for n in 0..(KEEP + 3) {
            keep(
                work.path(),
                Some(&format!("n{n}")),
                &mut json!({ "ok": true }),
            );
        }
        let files = std::fs::read_dir(work.path().join("checks"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count();
        assert_eq!(files, KEEP);
    }
}
