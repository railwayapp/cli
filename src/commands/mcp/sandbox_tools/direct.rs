//! `edit-in-sandbox`: the files are changed over `/ws/files` with a
//! `files:read files:write` token, as the SDK writes them.
//!
//! Check everything, then apply: every file an edit touches is read first and
//! every edit is checked against what an earlier edit of the same call left
//! (the old string, a file to change that exists, a rename's free target).
//! Only when
//! all hold are the changes written, in order. The check is not atomic with
//! the writes (the files bridge has no conditional write), and a write that
//! fails part-way says what was and was not applied.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::edit::Edit;
use super::read::{READ_LIMIT, is_binary};
use super::{Ctx, READ_TOOL, Target, Tokens, ToolError, absolute, next_call, short, success};
use crate::controllers::sandbox_files::{FilesConnection, FilesError};
use crate::controllers::shell_token::ShellScope;

/// What a file holds: its bytes, or nothing (missing or removed).
type Content = Option<Vec<u8>>;

/// One change to write, once every check has passed.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Step {
    Write { path: String, bytes: Vec<u8> },
    Remove { path: String },
    Rename { from: String, to: String },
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
/// what earlier edits of the call leave; the steps to write when all hold: a
/// replace needs its file and its old string once (or `replaceAll`); a delete
/// or a rename needs its file; a rename needs a free target.
pub(super) fn plan(
    edits: &[Edit],
    original: &HashMap<String, Content>,
) -> Result<Vec<Step>, ToolError> {
    let mut now: HashMap<String, Content> = original.clone();
    let mut steps = Vec::new();
    let nothing = "Nothing was changed (all or none)";
    for (index, edit) in edits.iter().enumerate() {
        let path = edit.path().to_string();
        let have = now.get(&path).cloned().flatten();
        let missing = || {
            refused(
                "file_not_found",
                index,
                &path,
                format!("{nothing}: there is no file {path}."),
            )
        };
        match edit {
            Edit::Replace { old, new, all, .. } => {
                let Some(have) = have else {
                    return Err(missing());
                };
                if is_binary(&have) {
                    return Err(refused(
                        "binary_file",
                        index,
                        &path,
                        format!("{nothing}: {path} is binary."),
                    ));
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
                steps.push(Step::Write { path, bytes });
            }
            Edit::Write { content, .. } => {
                let bytes = content.clone().into_bytes();
                now.insert(path.clone(), Some(bytes.clone()));
                steps.push(Step::Write { path, bytes });
            }
            Edit::Delete { .. } => {
                if have.is_none() {
                    return Err(missing());
                }
                now.insert(path.clone(), None);
                steps.push(Step::Remove { path });
            }
            Edit::Rename { to, .. } => {
                let Some(have) = have else {
                    return Err(missing());
                };
                if to != &path && now.get(to).is_some_and(Option::is_some) {
                    return Err(refused(
                        "path_exists",
                        index,
                        to,
                        format!("{nothing}: a file is already at {to}."),
                    ));
                }
                now.insert(path.clone(), None);
                now.insert(to.clone(), Some(have));
                steps.push(Step::Rename {
                    from: path,
                    to: to.clone(),
                });
            }
        }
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
        Step::Rename { from, to } => match conn.rename(from, to).await {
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

/// Edit the files. `edits` carry the caller's paths;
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
        let path = match edit {
            Edit::Rename { to, .. } => to.as_str(),
            other => other.path(),
        };
        applied.push(json!({ "path": path, "op": edit.op() }));
    }
    conn.close().await;
    let n = edits.len();
    let files = if n == 1 { "" } else { "s" };
    Ok(success(
        format!("Edited {n} file{files}."),
        json!({ "sandbox": target.summary(), "applied": applied }),
    ))
}
