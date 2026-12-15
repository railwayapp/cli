//! `edit-in-sandbox` where no engine runs: the files are changed over
//! `/ws/files` with a `files:read files:write` token, as the SDK writes them.
//!
//! Check everything, then apply: every file an edit touches is read first and
//! every edit is checked against what an earlier edit of the same call left
//! (the hash a read gave, the old string, a rename's free target). Only when
//! all hold are the changes written, in order. The check is not atomic with
//! the writes (the files bridge has no conditional write), and a write that
//! fails part-way says what was and was not applied.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::edit::Edit;
use super::read::{READ_LIMIT, is_binary};
use super::{
    Ctx, READ_TOOL, Target, Tier, Tokens, ToolError, absolute, content_hash, next_call, short,
    success,
};
use crate::controllers::sandbox_files::{FilesConnection, FilesError};
use crate::controllers::shell_token::ShellScope;

/// What a file holds: its bytes, or nothing (missing or removed).
type Content = Option<Vec<u8>>;

/// One change to write, once every check has passed.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Step {
    Write {
        path: String,
        bytes: Vec<u8>,
    },
    Remove {
        path: String,
    },
    /// `hash` is the moved file's (its content does not change).
    Rename {
        from: String,
        to: String,
        hash: String,
    },
}

/// The edits with absolute paths (relative ones under `root`).
pub(super) fn absolute_edits(root: &str, edits: &[Edit]) -> Vec<Edit> {
    edits
        .iter()
        .cloned()
        .map(|mut edit| {
            match &mut edit {
                Edit::Replace { path, .. }
                | Edit::Write { path, .. }
                | Edit::Delete { path, .. } => {
                    *path = absolute(root, path);
                }
                Edit::Rename { path, to, .. } => {
                    *path = absolute(root, path);
                    *to = absolute(root, to);
                }
            }
            edit
        })
        .collect()
}

/// Every path the edits touch, in first-touched order.
pub(super) fn touched(edits: &[Edit]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for edit in edits {
        let mut add = |p: &str| {
            if !paths.iter().any(|q| q == p) {
                paths.push(p.to_string());
            }
        };
        add(edit.path());
        if let Edit::Rename { to, .. } = edit {
            add(to);
        }
    }
    paths
}

fn refused(code: &'static str, index: usize, path: &str, message: String) -> ToolError {
    ToolError::new(code, "local", message).detail(json!({ "path": path, "index": index }))
}

fn read_first(error: ToolError, path: &str) -> ToolError {
    error.next(next_call(
        READ_TOOL,
        json!({ "paths": [path] }),
        "read_file",
    ))
}

/// Check every edit against `original` (each touched file as it is now) and
/// what earlier edits of the call leave; the steps to write when all hold. The
/// rules are the engine's: changing a file that exists needs the hash a read
/// gave, unless an earlier edit of this call made what it holds; a replace
/// needs its old string once (or `replaceAll`); a rename needs a free target.
pub(super) fn plan(
    edits: &[Edit],
    original: &HashMap<String, Content>,
) -> Result<Vec<Step>, ToolError> {
    let mut now: HashMap<String, Content> = original.clone();
    // Paths whose content an earlier edit of this call made.
    let mut made: Vec<String> = Vec::new();
    let mut steps = Vec::new();
    let nothing = "Nothing was changed (all or none)";
    for (index, edit) in edits.iter().enumerate() {
        let path = edit.path().to_string();
        let have = now.get(&path).cloned().flatten();
        let seen = |hash: Option<&String>, have: &Vec<u8>| -> Result<(), ToolError> {
            if made.contains(&path) {
                return Ok(());
            }
            match hash {
                None => Err(read_first(
                    refused(
                        "hash_required",
                        index,
                        &path,
                        format!(
                            "{nothing}: {path} exists, so changing it needs its hash from read-in-sandbox."
                        ),
                    ),
                    &path,
                )),
                Some(h) if *h != content_hash(have) => Err(read_first(
                    refused(
                        "hash_mismatch",
                        index,
                        &path,
                        format!("{nothing}: {path} changed since the read that hash came from."),
                    ),
                    &path,
                )),
                Some(_) => Ok(()),
            }
        };
        match edit {
            Edit::Replace {
                old,
                new,
                all,
                hash,
                ..
            } => {
                let Some(have) = have else {
                    return Err(refused(
                        "file_not_found",
                        index,
                        &path,
                        format!("{nothing}: there is no file {path}."),
                    ));
                };
                if is_binary(&have) {
                    return Err(refused(
                        "binary_file",
                        index,
                        &path,
                        format!("{nothing}: {path} is binary."),
                    ));
                }
                // A replace without a hash is guarded by its old string.
                if hash.is_some() {
                    seen(hash.as_ref(), &have)?;
                }
                let text = String::from_utf8_lossy(&have).into_owned();
                let count = text.matches(old.as_str()).count();
                if count == 0 {
                    return Err(read_first(
                        refused(
                            "no_match",
                            index,
                            &path,
                            format!(
                                "{nothing}: oldString was not found in {path}; it must match exactly."
                            ),
                        ),
                        &path,
                    ));
                }
                if count > 1 && !all {
                    let mut error = read_first(
                        refused(
                            "many_matches",
                            index,
                            &path,
                            format!(
                                "{nothing}: oldString occurs {count} times in {path}; extend it or set replaceAll."
                            ),
                        ),
                        &path,
                    );
                    error.detail["count"] = json!(count);
                    return Err(error);
                }
                let replaced = if *all {
                    text.replace(old.as_str(), new)
                } else {
                    text.replacen(old.as_str(), new, 1)
                };
                let bytes = replaced.into_bytes();
                now.insert(path.clone(), Some(bytes.clone()));
                steps.push(Step::Write {
                    path: path.clone(),
                    bytes,
                });
            }
            Edit::Write { content, hash, .. } => {
                if let Some(have) = &have {
                    seen(hash.as_ref(), have)?;
                }
                let bytes = content.clone().into_bytes();
                now.insert(path.clone(), Some(bytes.clone()));
                steps.push(Step::Write {
                    path: path.clone(),
                    bytes,
                });
            }
            Edit::Delete { hash, .. } => {
                let Some(have) = have else {
                    return Err(refused(
                        "file_not_found",
                        index,
                        &path,
                        format!("{nothing}: there is no file {path}."),
                    ));
                };
                seen(Some(hash), &have)?;
                now.insert(path.clone(), None);
                steps.push(Step::Remove { path: path.clone() });
            }
            Edit::Rename { to, hash, .. } => {
                let Some(have) = have else {
                    return Err(refused(
                        "file_not_found",
                        index,
                        &path,
                        format!("{nothing}: there is no file {path}."),
                    ));
                };
                seen(hash.as_ref(), &have)?;
                if to != &path && now.get(to).is_some_and(Option::is_some) {
                    return Err(refused(
                        "path_exists",
                        index,
                        to,
                        format!("{nothing}: a file is already at {to}."),
                    ));
                }
                let hash = content_hash(&have);
                now.insert(path.clone(), None);
                now.insert(to.clone(), Some(have));
                made.push(to.clone());
                steps.push(Step::Rename {
                    from: path.clone(),
                    to: to.clone(),
                    hash,
                });
            }
        }
        made.push(path);
    }
    Ok(steps)
}

fn lost(e: anyhow::Error) -> ToolError {
    ToolError::new(
        "connection_lost",
        "platform",
        format!(
            "The connection to the sandbox failed: {}",
            short(&format!("{e:#}"))
        ),
    )
    .retryable()
}

/// What each touched file holds now. A directory or a file too large to check
/// is refused before anything is written.
async fn read_originals(
    conn: &mut FilesConnection,
    paths: &[String],
) -> Result<HashMap<String, Content>, ToolError> {
    let mut original = HashMap::new();
    for path in paths {
        let content = match conn.stat(path).await {
            Err(FilesError::NotFound(_)) => None,
            Err(FilesError::Remote(why)) => {
                return Err(ToolError::new(
                    "files_refused",
                    "platform",
                    format!("Could not read {path}: {}", short(&why)),
                )
                .detail(json!({ "path": path })));
            }
            Err(FilesError::Transport(e)) => return Err(lost(e)),
            Ok(entry) if entry.is_dir => {
                return Err(ToolError::new(
                    "invalid_edit",
                    "local",
                    format!("Nothing was changed: {path} is a directory."),
                )
                .detail(json!({ "path": path })));
            }
            Ok(entry) if entry.size > READ_LIMIT => {
                return Err(ToolError::new(
                    "file_too_large",
                    "local",
                    format!(
                        "Nothing was changed: {path} is too large to check ({} bytes).",
                        entry.size
                    ),
                )
                .detail(json!({ "path": path, "bytes": entry.size })));
            }
            Ok(entry) => match conn.read_all(path, entry.size).await {
                Ok(bytes) => Some(bytes),
                Err(FilesError::NotFound(_)) => None,
                Err(FilesError::Remote(why)) => {
                    return Err(ToolError::new(
                        "files_refused",
                        "platform",
                        format!("Could not read {path}: {}", short(&why)),
                    )
                    .detail(json!({ "path": path })));
                }
                Err(FilesError::Transport(e)) => return Err(lost(e)),
            },
        };
        original.insert(path.clone(), content);
    }
    Ok(original)
}

async fn apply(conn: &mut FilesConnection, step: &Step) -> Result<(), FilesError> {
    match step {
        Step::Write { path, bytes } => conn.write(path, bytes).await,
        Step::Remove { path } => conn.remove(path).await,
        Step::Rename { from, to, .. } => match conn.rename(from, to).await {
            // A missing target directory: make it and try once more.
            Err(FilesError::NotFound(_)) if to.rfind('/').is_some_and(|at| at > 0) => {
                let parent = &to[..to.rfind('/').unwrap_or(0)];
                conn.mkdir(parent).await?;
                conn.rename(from, to).await
            }
            other => other,
        },
    }
}

/// Edit the files directly (no engine). `edits` carry the caller's paths;
/// relative ones resolve under `root`.
pub(super) async fn edit<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &Target,
    root: &str,
    edits: &[Edit],
) -> Result<Value, ToolError> {
    let absolute = absolute_edits(root, edits);
    let mut conn = ctx.open_files(target, ShellScope::FilesReadWrite).await?;
    let original = read_originals(&mut conn, &touched(&absolute)).await?;
    let steps = match plan(&absolute, &original) {
        Ok(steps) => steps,
        Err(mut error) => {
            // Name the path as the caller gave it.
            if let Some(index) = error.detail["index"].as_u64()
                && let Some(edit) = edits.get(index as usize)
                && error.code != "path_exists"
            {
                error.detail["path"] = json!(edit.path());
                for next in &mut error.next {
                    next["args"]["paths"] = json!([edit.path()]);
                }
            }
            conn.close().await;
            return Err(error);
        }
    };
    let mut applied: Vec<Value> = Vec::new();
    for (index, (step, edit)) in steps.iter().zip(edits).enumerate() {
        if let Err(e) = apply(&mut conn, step).await {
            conn.close().await;
            let not_applied: Vec<&str> = edits[index..].iter().map(Edit::path).collect();
            return Err(ToolError::new(
                "partly_applied",
                "platform",
                format!(
                    "{} of {} edits were applied; {} failed: {}. The rest were not applied.",
                    index,
                    edits.len(),
                    edit.path(),
                    short(&e.to_string())
                ),
            )
            .detail(
                json!({ "applied": applied, "failed": edit.path(), "notApplied": not_applied }),
            ));
        }
        let (path, hash) = match (step, edit) {
            (Step::Write { bytes, .. }, _) => (edit.path().to_string(), json!(content_hash(bytes))),
            (Step::Remove { .. }, _) => (edit.path().to_string(), Value::Null),
            (Step::Rename { hash, .. }, Edit::Rename { to, .. }) => (to.clone(), json!(hash)),
            (Step::Rename { hash, .. }, _) => (edit.path().to_string(), json!(hash)),
        };
        applied.push(json!({ "path": path, "op": edit.op(), "hash": hash }));
    }
    conn.close().await;
    let n = edits.len();
    let files = if n == 1 { "" } else { "s" };
    Ok(success(
        match ctx.tier {
            Tier::Gated => format!(
                "Edited {n} file{files} directly (no engine runs here, so the change is not recorded and nothing reloads)."
            ),
            Tier::Open => format!("Edited {n} file{files}."),
        },
        json!({ "sandbox": target.summary(), "engine": false, "applied": applied }),
    ))
}
