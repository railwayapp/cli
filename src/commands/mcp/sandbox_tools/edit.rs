//! `edit-in-sandbox`: change files in a sandbox.
//!
//! The edit goes straight to the files over `/ws/files`, as the SDK writes
//! them: every file is read and every check made first (hashes, old strings),
//! then the changes are applied in order (see [`super::direct`]). Whatever
//! watches the files in the sandbox picks the change up from there.

use serde_json::{Value, json};

use super::{
    Args, Ctx, EDIT_TOOL, READ_TOOL, TargetDefaults, Tokens, ToolError, check_path, invalid,
    next_call, resolve_target, target_args,
};

/// The most text (old and new strings, whole contents) one call carries:
/// 16 MiB. This bounds what the proxy holds in memory for one call.
pub(super) const MAX_EDIT_BYTES: usize = 16 * 1024 * 1024;

const DESCRIPTION: &str = "Change files in a sandbox: replace an exact string, write a whole file, delete or rename. \
    Overwriting or deleting an existing file needs its hash from read-in-sandbox; a replace needs only its old string. \
    Every edit is checked before any is written, then the edits are written straight to the files. Relative paths are \
    under the sandbox's working directory. To run commands use exec-in-sandbox.";

pub(super) fn definition() -> Value {
    let edit = json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "oldString": { "type": "string", "description": "Replace: the exact text to replace." },
            "newString": { "type": "string", "description": "Replace: the text to put in its place." },
            "replaceAll": { "type": "boolean", "description": "Replace: every occurrence (else it must occur once)." },
            "content": { "type": "string", "description": "Write: the whole file." },
            "hash": { "type": "string", "description": "The file's hash from read-in-sandbox: needed to overwrite or delete a file that exists." },
            "delete": { "type": "boolean", "const": true, "description": "Delete the file (needs hash)." },
            "renameTo": { "type": "string", "description": "Rename (move) the file to this path." }
        },
        "required": ["path"],
        "additionalProperties": false
    });
    json!({
        "name": EDIT_TOOL,
        "title": "Edit files in a sandbox",
        "description": DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "properties": {
                "sandbox": { "type": "string", "description": "The sandbox's id. Defaults to the active sandbox." },
                "environmentId": { "type": "string", "description": "The sandbox's environment, when it is not known here." },
                "edits": { "type": "array", "minItems": 1, "maxItems": 100, "items": edit }
            },
            "required": ["edits"],
            "additionalProperties": false
        },
        "outputSchema": super::output_schema(vec![json!({
            "type": "object",
            "properties": {
                "sandbox": super::sandbox_schema(),
                "engine": { "type": "boolean" },
                "applied": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "op": { "enum": ["replace", "write", "delete", "rename"] },
                            "hash": { "type": ["string", "null"] }
                        },
                        "required": ["path", "op", "hash"]
                    }
                }
            },
            "required": ["sandbox", "engine", "applied"]
        })]),
        "annotations": {
            "title": "Edit files in a sandbox",
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": false
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Edit {
    Replace {
        path: String,
        old: String,
        new: String,
        all: bool,
        hash: Option<String>,
    },
    Write {
        path: String,
        content: String,
        hash: Option<String>,
    },
    Delete {
        path: String,
        hash: String,
    },
    Rename {
        path: String,
        to: String,
        hash: String,
    },
}

impl Edit {
    pub(super) fn path(&self) -> &str {
        match self {
            Self::Replace { path, .. }
            | Self::Write { path, .. }
            | Self::Delete { path, .. }
            | Self::Rename { path, .. } => path,
        }
    }

    pub(super) fn op(&self) -> &'static str {
        match self {
            Self::Replace { .. } => "replace",
            Self::Write { .. } => "write",
            Self::Delete { .. } => "delete",
            Self::Rename { .. } => "rename",
        }
    }

    /// The text this edit carries, in bytes.
    fn text_bytes(&self) -> usize {
        match self {
            Self::Replace { old, new, .. } => old.len() + new.len(),
            Self::Write { content, .. } => content.len(),
            Self::Delete { .. } | Self::Rename { .. } => 0,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Parsed {
    pub sandbox: Option<String>,
    pub environment: Option<String>,
    pub edits: Vec<Edit>,
}

fn hash_arg(args: &mut Args) -> Result<Option<String>, ToolError> {
    let hash = args.string("hash", 128)?;
    if let Some(h) = &hash
        && !h.chars().all(|c| c.is_ascii_alphanumeric() || c == ':')
    {
        return Err(invalid(
            "edits[].hash",
            "is not a hash read-in-sandbox gave",
        ));
    }
    Ok(hash)
}

fn parse_edit(index: usize, value: &Value) -> Result<Edit, ToolError> {
    let at = |e: ToolError| {
        let mut e = e;
        if let Value::Object(detail) = &mut e.detail {
            detail.insert("index".into(), json!(index));
        }
        e
    };
    let mut args =
        Args::of(Some(value)).map_err(|_| at(invalid("edits[]", "must be an object")))?;
    let path = args
        .string("path", 4096)
        .map_err(at)?
        .ok_or_else(|| at(invalid("edits[].path", "is required")))?;
    check_path("edits[].path", &path).map_err(at)?;
    let kinds: Vec<&str> = ["oldString", "content", "delete", "renameTo"]
        .into_iter()
        .filter(|k| args.has(k))
        .collect();
    let edit = match kinds.as_slice() {
        ["oldString"] => {
            let old = args
                .text("oldString", 4_000_000)
                .map_err(at)?
                .unwrap_or_default();
            if old.is_empty() {
                return Err(at(invalid("edits[].oldString", "must not be empty")));
            }
            let new = args
                .text("newString", 4_000_000)
                .map_err(at)?
                .ok_or_else(|| at(invalid("edits[].newString", "is required with oldString")))?;
            let all = args.flag("replaceAll").map_err(at)?.unwrap_or(false);
            let hash = hash_arg(&mut args).map_err(at)?;
            Edit::Replace {
                path,
                old,
                new,
                all,
                hash,
            }
        }
        ["content"] => {
            let content = args
                .text("content", 16_000_000)
                .map_err(at)?
                .unwrap_or_default();
            let hash = hash_arg(&mut args).map_err(at)?;
            Edit::Write {
                path,
                content,
                hash,
            }
        }
        ["delete"] => {
            if args.flag("delete").map_err(at)? != Some(true) {
                return Err(at(invalid("edits[].delete", "must be true")));
            }
            let hash = hash_arg(&mut args).map_err(at)?.ok_or_else(|| {
                at(ToolError::new(
                    "hash_required",
                    "local",
                    format!("Deleting {path} needs its hash from read-in-sandbox."),
                )
                .detail(json!({ "path": path }))
                .next(next_call(
                    READ_TOOL,
                    json!({ "paths": [path] }),
                    "read_file",
                )))
            })?;
            Edit::Delete { path, hash }
        }
        ["renameTo"] => {
            let to = args
                .string("renameTo", 4096)
                .map_err(at)?
                .unwrap_or_default();
            check_path("edits[].renameTo", &to).map_err(at)?;
            // A rename has no old text to guard it: only the hash a read gave
            // keeps it from moving a file changed since.
            let hash = hash_arg(&mut args).map_err(at)?.ok_or_else(|| {
                at(ToolError::new(
                    "hash_required",
                    "local",
                    format!("Renaming {path} needs its hash from read-in-sandbox."),
                )
                .detail(json!({ "path": path }))
                .next(next_call(
                    READ_TOOL,
                    json!({ "paths": [path] }),
                    "read_file",
                )))
            })?;
            Edit::Rename { path, to, hash }
        }
        _ => {
            return Err(at(ToolError::arg(
                "invalid_edit",
                "Each edit is one of: { path, oldString, newString }, { path, content }, { path, delete: true, hash } or { path, renameTo }.",
            )
            .detail(json!({ "fields": ["oldString", "content", "delete", "renameTo"] }))));
        }
    };
    args.finish().map_err(at)?;
    Ok(edit)
}

pub(super) fn parse(arguments: Option<&Value>) -> Result<Parsed, ToolError> {
    let mut args = Args::of(arguments)?;
    let (sandbox, environment) = target_args(&mut args)?;
    let edits = match args.raw("edits") {
        Some(Value::Array(items)) if !items.is_empty() && items.len() <= 100 => items
            .iter()
            .enumerate()
            .map(|(i, v)| parse_edit(i, v))
            .collect::<Result<Vec<_>, _>>()?,
        Some(Value::Array(_)) => return Err(invalid("edits", "must hold 1 to 100 edits")),
        Some(_) => return Err(invalid("edits", "must be a list")),
        None => return Err(invalid("edits", "is required")),
    };
    let total: usize = edits.iter().map(Edit::text_bytes).sum();
    if total > MAX_EDIT_BYTES {
        return Err(ToolError::arg(
            "edit_too_large",
            format!(
                "One call may carry at most {} MiB of text; split the edit or write large files another way.",
                MAX_EDIT_BYTES / (1024 * 1024)
            ),
        )
        .detail(json!({ "max": MAX_EDIT_BYTES, "given": total })));
    }
    args.finish()?;
    Ok(Parsed {
        sandbox,
        environment,
        edits,
    })
}

pub(super) async fn call<T: Tokens>(
    ctx: &Ctx<'_, T>,
    arguments: Option<&Value>,
    defaults: &TargetDefaults,
) -> Result<Value, ToolError> {
    let parsed = parse(arguments)?;
    let target = resolve_target(parsed.sandbox, parsed.environment, defaults)?;
    ctx.alive(&target, async {
        let root = ctx.root(&target).await?;
        super::direct::edit(ctx, &target, &root, &parsed.edits).await
    })
    .await
}
