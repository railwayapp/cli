//! `edit-in-sandbox`: change files in a sandbox.
//!
//! When the stack engine runs in the sandbox, the edit is the engine's own
//! `PATCH /v1/files`, reached with `railway stack relay` (JSON lines on stdin
//! and stdout) over `/ws/exec`. The engine checks every operation before
//! writing any (each against the hash a read gave), applies all or none, and
//! records the caller's name (`?by=`).
//!
//! When no engine runs there, the edit goes straight to the files over
//! `/ws/files`, as the SDK writes them: every file is read and every check
//! made first (hashes, old strings), then the changes are applied in order.
//! That answer says `engine: false`: nothing records the caller, nothing
//! reports a reload, and the check is not atomic with the write.

use std::time::Duration;

use rand::Rng;
use serde_json::{Map, Value, json};

use super::{
    Args, Ctx, EDIT_TOOL, EXEC_TOOL, READ_TOOL, TargetDefaults, Tier, Tokens, ToolError,
    check_path, invalid, next_call, resolve_target, short, success, target_args,
};
use crate::controllers::sandbox_exec::{LineEvent, LineSession};
use crate::controllers::shell_token::ShellScope;
use crate::util::shell::shell_quote;

/// Prints the working directory (relative paths resolve under it), then
/// hands stdin and stdout to the engine of the project there. The engine in a
/// sandbox is started with its state in the project and the sandbox's id as
/// its machine (`railway stack serve --state-in-project --machine-id <id>`);
/// the relay must say the same, or it finds no engine.
pub(super) fn relay_command(sandbox_id: &str) -> String {
    format!(
        "printf '%s\\n' \"$PWD\"; exec railway stack relay --dir . --state-in-project --machine-id {}",
        shell_quote(sandbox_id)
    )
}

const DEFAULT_WAIT_SECS: i64 = 0;
/// The most text (old and new strings, whole contents) one call carries:
/// 16 MiB. The engine refuses a request body over 32 MiB, and JSON escaping
/// can double text, so this keeps one call's relay line under that limit
/// (and bounds what the proxy holds in memory for it).
pub(super) const MAX_EDIT_BYTES: usize = 16 * 1024 * 1024;
const LINE_WAIT: Duration = Duration::from_secs(30);

/// The full description, for a person the gated hosted sandbox tools are
/// listed for.
const GATED_DESCRIPTION: &str = "Change files in a sandbox: replace an exact string, write a whole file, delete or rename. \
    Overwriting or deleting an existing file needs its hash from read-in-sandbox; a replace needs only its old string. \
    Every edit is checked before any is written. With the stack engine running in the sandbox, the edits apply all or \
    none and are recorded under `as`; without one they are written straight to the files and the answer says \
    `engine: false` (`as`, `key` and `waitSec` then do nothing). Relative paths are under the sandbox's working \
    directory. To run commands use exec-in-sandbox.";

/// The description for everyone else: their sandboxes run no stack engine,
/// so the edits are always written straight to the files.
const OPEN_DESCRIPTION: &str = "Change files in a sandbox: replace an exact string, write a whole file, delete or rename. \
    Overwriting or deleting an existing file needs its hash from read-in-sandbox; a replace needs only its old string. \
    Every edit is checked before any is written, then the edits are written straight to the files. Relative paths are \
    under the sandbox's working directory. To run commands use exec-in-sandbox.";

/// Inputs only an engine uses. Where the person has no gated sandbox tools
/// they are not listed, and a call that gives one is refused.
pub(super) const ENGINE_INPUTS: [&str; 3] = ["as", "key", "waitSec"];

pub(super) fn definition(tier: Tier) -> Value {
    let gated = tier == Tier::Gated;
    let description = if gated {
        GATED_DESCRIPTION
    } else {
        OPEN_DESCRIPTION
    };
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
    let mut properties = json!({
        "sandbox": { "type": "string", "description": "The sandbox's id. Defaults to the active sandbox." },
        "environmentId": { "type": "string", "description": "The sandbox's environment, when it is not known here." },
        "edits": { "type": "array", "minItems": 1, "maxItems": 100, "items": edit }
    });
    if gated {
        properties["as"] = json!({ "type": "string", "pattern": "^[A-Za-z0-9._-]{1,40}$", "description": "Your name, recorded with the change." });
        properties["key"] = json!({ "type": "string", "description": "Repeat-safe key: the same key answers the first edit and never applies twice." });
        properties["waitSec"] = json!({ "type": "integer", "minimum": 0, "maximum": 50, "description": "Wait up to this long for the change to go live (default 0)." });
    }
    json!({
        "name": EDIT_TOOL,
        "title": "Edit files in a sandbox",
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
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
                },
                "generation": { "type": ["integer", "null"] }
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
        hash: Option<String>,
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

    /// A replace may leave the hash out: the engine is then given the file's
    /// hash as it stands (the old string still guards the replace).
    fn wants_current_hash(&self) -> bool {
        matches!(self, Self::Replace { hash: None, .. })
    }

    /// The text this edit carries, in bytes.
    fn text_bytes(&self) -> usize {
        match self {
            Self::Replace { old, new, .. } => old.len() + new.len(),
            Self::Write { content, .. } => content.len(),
            Self::Delete { .. } | Self::Rename { .. } => 0,
        }
    }

    fn set_hash(&mut self, value: String) {
        match self {
            Self::Replace { hash, .. } | Self::Rename { hash, .. } => *hash = Some(value),
            _ => {}
        }
    }

    /// The engine's operation.
    fn operation(&self) -> Value {
        let mut op = Map::new();
        op.insert("op".into(), json!(self.op()));
        op.insert("path".into(), json!(self.path()));
        let hash = match self {
            Self::Replace {
                old,
                new,
                all,
                hash,
                ..
            } => {
                op.insert("old".into(), json!(old));
                op.insert("new".into(), json!(new));
                if *all {
                    op.insert("all".into(), json!(true));
                }
                hash.clone()
            }
            Self::Write { content, hash, .. } => {
                op.insert("content".into(), json!(content));
                hash.clone()
            }
            Self::Delete { hash, .. } => Some(hash.clone()),
            Self::Rename { to, hash, .. } => {
                op.insert("to".into(), json!(to));
                hash.clone()
            }
        };
        if let Some(hash) = hash {
            op.insert("hash".into(), json!(hash));
        }
        Value::Object(op)
    }

    fn relative_to(&mut self, root: &str) {
        let strip = |p: &mut String| {
            if let Some(rel) = p
                .strip_prefix(root)
                .and_then(|r| r.strip_prefix('/'))
                .filter(|r| !r.is_empty())
            {
                *p = rel.to_string();
            }
        };
        match self {
            Self::Replace { path, .. } | Self::Write { path, .. } | Self::Delete { path, .. } => {
                strip(path)
            }
            Self::Rename { path, to, .. } => {
                strip(path);
                strip(to);
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Parsed {
    pub sandbox: Option<String>,
    pub environment: Option<String>,
    pub edits: Vec<Edit>,
    pub caller: Option<String>,
    pub key: Option<String>,
    pub wait_secs: i64,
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
            Edit::Rename {
                path,
                to,
                hash: Some(hash),
            }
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
    let caller = args.string("as", 40)?;
    if let Some(name) = &caller
        && !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(invalid(
            "as",
            "must be 1-40 letters, digits, `.`, `_` or `-`",
        ));
    }
    let key = args.string("key", 100)?;
    if let Some(key) = &key
        && !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Err(invalid(
            "key",
            "must be letters, digits, `.`, `_`, `:` or `-`",
        ));
    }
    let wait_secs = args.int("waitSec", 0, 50)?.unwrap_or(DEFAULT_WAIT_SECS);
    args.finish()?;
    Ok(Parsed {
        sandbox,
        environment,
        edits,
        caller,
        key,
        wait_secs,
    })
}

fn random_id(prefix: &str) -> String {
    let bytes: [u8; 8] = rand::thread_rng().r#gen();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

/// The relay line for the edit.
pub(super) fn edit_request(
    id: &str,
    edits: &[Edit],
    caller: Option<&str>,
    wait_secs: i64,
) -> Value {
    let path = match caller {
        // `as` is checked to letters, digits and `._-`: nothing to encode.
        Some(name) => format!("/v1/files?by={name}"),
        None => "/v1/files".to_string(),
    };
    let mut body = json!({ "operations": edits.iter().map(Edit::operation).collect::<Vec<_>>() });
    if wait_secs > 0 {
        body["confirm"] = json!(true);
        body["waitMs"] = json!(wait_secs * 1000);
    }
    json!({ "id": id, "method": "PATCH", "path": path, "body": body })
}

/// The relay could not be reached or ended: no engine answers here.
fn engine_unavailable(why: &str) -> ToolError {
    ToolError::new(
        "engine_unavailable",
        "engine",
        "No stack engine answers in this sandbox.",
    )
    .detail(json!({ "why": short(why) }))
    .next(next_call(EXEC_TOOL, json!({}), "run_job"))
}

/// An error as `tier` may say it. Where the person has no gated sandbox tools
/// their sandboxes run no stack engine, so a relay that never answered is
/// told as the edit failing to start, with no engine named and no next step
/// toward one.
pub(super) fn worded_for(tier: Tier, error: ToolError) -> ToolError {
    if tier == Tier::Gated || error.code != "engine_unavailable" {
        return error;
    }
    ToolError {
        message: "Could not start the edit in the sandbox.".into(),
        next: Vec::new(),
        ..error
    }
}

/// Wait for the relay's answer to `id`, skipping other lines.
async fn answer_to(
    session: &mut LineSession,
    id: &str,
    wait: Duration,
) -> Result<Value, ToolError> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = session.next_line(left).await.map_err(|e| {
            ToolError::new(
                "engine_unanswered",
                "engine",
                format!("The engine did not answer: {}", short(&format!("{e:#}"))),
            )
            .retryable()
        })?;
        match event {
            LineEvent::Line(line) => {
                let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if reply.get("id").and_then(Value::as_str) == Some(id) {
                    return Ok(reply);
                }
                // An answer with no id is the relay speaking for itself (no
                // engine, not a JSON line).
                if reply.get("id").is_none() && reply.get("status").is_some() {
                    return Ok(reply);
                }
            }
            LineEvent::Exited(code) => {
                return Err(engine_unavailable(&format!(
                    "the relay exited ({code}): {}",
                    session.stderr_text()
                )));
            }
            LineEvent::Closed => {
                return Err(engine_unavailable(&format!(
                    "the connection closed: {}",
                    session.stderr_text()
                )));
            }
        }
    }
}

/// A relay answer that is not a 2xx: the engine's own refusal, or no engine.
fn non_success(reply: &Value) -> Option<ToolError> {
    let status = reply.get("status").and_then(Value::as_u64).unwrap_or(0);
    if (200..300).contains(&status) {
        return None;
    }
    let body = &reply["reply"];
    let said = body
        .get("message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("no reason given");
    if status == 503 && (said.contains("no workspace daemon") || said.contains("not answering")) {
        return Some(engine_unavailable(said));
    }
    if let Some(code) = body.get("code").and_then(Value::as_str) {
        // The engine's envelope (`ok: false, code, detail`). Codes are kept
        // as the engine named them; the text is its message.
        let mut error = ToolError::new("engine_refused", "engine", short(said))
            .detail(json!({ "code": code, "status": status, "detail": body.get("detail").cloned().unwrap_or(json!({})) }));
        error.retryable = body
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(matches!(status, 423 | 503));
        return Some(error);
    }
    let mut error = ToolError::new(
        "engine_error",
        "engine",
        format!("The engine refused the edit ({status}): {}", short(said)),
    )
    .detail(json!({ "status": status }));
    error.retryable = matches!(status, 409 | 423 | 503);
    Some(error)
}

/// The engine's refusal of one operation, as this tool's error.
pub(super) fn refusal(refused: &Value, edits: &[Edit]) -> ToolError {
    let index = refused.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let path = refused
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| edits.get(index).map(|e| e.path().to_string()))
        .unwrap_or_default();
    let reason = refused.get("reason").and_then(Value::as_str).unwrap_or("");
    let message = refused
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!("Nothing was changed: the edit to {path} was refused ({reason}).")
        });
    let read_it = next_call(READ_TOOL, json!({ "paths": [path] }), "read_file");
    let mut detail = json!({ "path": path, "index": index });
    let code = match reason {
        "stale" if refused.get("hashRequired") == Some(&json!(true)) => "hash_required",
        "stale" => "hash_mismatch",
        "no-match" => "no_match",
        "many-matches" => {
            detail["count"] = refused.get("matches").cloned().unwrap_or(Value::Null);
            detail["lines"] = refused.get("matchLines").cloned().unwrap_or(json!([]));
            "many_matches"
        }
        "missing" => "file_not_found",
        "exists" => "path_exists",
        "outside" => "path_outside_workspace",
        "binary" => "binary_file",
        "too-large" => "file_too_large",
        _ => "invalid_edit",
    };
    if let Some(hash) = refused.get("currentHash") {
        detail["hash"] = hash.clone();
    }
    if let Some(near) = refused.get("near") {
        detail["near"] = near.clone();
    }
    let mut error = ToolError::new(code, "engine", message).detail(detail);
    if matches!(
        code,
        "hash_required" | "hash_mismatch" | "no_match" | "many_matches"
    ) {
        error = error.next(read_it);
    }
    error
}

/// What was applied, in the order asked, each with the hash its path now has.
pub(super) fn applied(edits: &[Edit], hashes: &Value) -> Vec<Value> {
    edits
        .iter()
        .map(|edit| {
            let path = match edit {
                Edit::Rename { to, .. } => to.as_str(),
                other => other.path(),
            };
            json!({
                "path": path,
                "op": edit.op(),
                "hash": hashes.get(path).cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

pub(super) async fn call<T: Tokens>(
    ctx: &Ctx<'_, T>,
    arguments: Option<&Value>,
    defaults: &TargetDefaults,
) -> Result<Value, ToolError> {
    if ctx.tier == Tier::Open
        && let Some(field) = ENGINE_INPUTS.into_iter().find(|k| {
            arguments
                .and_then(|a| a.get(k))
                .is_some_and(|v| !v.is_null())
        })
    {
        return Err(ToolError::arg(
            "invalid_arguments",
            format!("Unknown argument `{field}`: edits here are written straight to the files."),
        )
        .detail(json!({ "field": field })));
    }
    let mut parsed = parse(arguments)?;
    let target = resolve_target(parsed.sandbox.clone(), parsed.environment.clone(), defaults)?;
    ctx.alive(&target, async {
        let ws = ctx
            .open(&target, ShellScope::Shell, &ctx.exec_endpoint)
            .await?;
        let mut session = LineSession::start(ws, &relay_command(&target.sandbox_id))
            .await
            .map_err(super::unreachable_error)?;
        let result = edit_over(&mut session, &target, &mut parsed).await;
        session.finish(Duration::from_secs(2)).await;
        match result.map_err(|e| worded_for(ctx.tier, e))? {
            Through::Engine(answer) => Ok(answer),
            Through::Files { root } => {
                super::direct::edit(ctx, &target, &root, &parsed.edits).await
            }
        }
    })
    .await
}

/// How an edit went.
enum Through {
    /// The engine answered it.
    Engine(Value),
    /// No engine runs here: the files are to be edited directly, with
    /// relative paths under `root`.
    Files { root: String },
}

/// Whether an engine answers on the relay: `Ok(true)` when one does,
/// `Ok(false)` when none runs (the relay is missing, or found no engine), an
/// error when one runs and is not answering (editing around it would race
/// it).
async fn engine_answers(session: &mut LineSession) -> Result<bool, ToolError> {
    let id = random_id("probe");
    let line = json!({ "id": id, "method": "GET", "path": "/v1" });
    if session.send_line(&line.to_string()).await.is_err() {
        return Ok(false);
    }
    match answer_to(session, &id, LINE_WAIT).await {
        Ok(reply) => {
            let status = reply.get("status").and_then(Value::as_u64).unwrap_or(0);
            let said = reply["reply"]["error"].as_str().unwrap_or_default();
            if (200..300).contains(&status) {
                Ok(true)
            } else if status == 503 && said.contains("no workspace daemon") {
                Ok(false)
            } else {
                Err(non_success(&reply).unwrap_or_else(|| engine_unavailable(said)))
            }
        }
        Err(e) if e.code == "engine_unavailable" => Ok(false),
        Err(e) => Err(e),
    }
}

async fn edit_over(
    session: &mut LineSession,
    target: &super::Target,
    parsed: &mut Parsed,
) -> Result<Through, ToolError> {
    // The first line is the working directory; anything else means the shell
    // never ran the relay command.
    let root = match session.next_line(LINE_WAIT).await {
        Ok(LineEvent::Line(line)) if line.starts_with('/') => line,
        Ok(LineEvent::Line(line)) => return Err(engine_unavailable(&line)),
        Ok(other) => {
            return Err(engine_unavailable(&format!(
                "{other:?}: {}",
                session.stderr_text()
            )));
        }
        Err(e) => return Err(engine_unavailable(&format!("{e:#}"))),
    };
    if !engine_answers(session).await? {
        return Ok(Through::Files { root });
    }
    for edit in &mut parsed.edits {
        edit.relative_to(&root);
    }

    // Replace and rename without a hash take the file's hash as it stands.
    let wanted: Vec<String> = parsed
        .edits
        .iter()
        .filter(|e| e.wants_current_hash())
        .map(|e| e.path().to_string())
        .collect();
    if !wanted.is_empty() {
        let id = random_id("read");
        let files: Vec<Value> = wanted
            .iter()
            .map(|p| json!({ "path": p, "from": 1, "to": 1 }))
            .collect();
        let line = json!({ "id": id, "method": "POST", "path": "/v1/files/read", "body": { "files": files } });
        session
            .send_line(&line.to_string())
            .await
            .map_err(|e| engine_unavailable(&format!("{e:#}")))?;
        let reply = answer_to(session, &id, LINE_WAIT).await?;
        if let Some(error) = non_success(&reply) {
            return Err(error);
        }
        let hashes: std::collections::HashMap<String, String> = reply["reply"]["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| {
                Some((
                    f.get("path")?.as_str()?.to_string(),
                    f.get("hash")?.as_str()?.to_string(),
                ))
            })
            .collect();
        for edit in &mut parsed.edits {
            if edit.wants_current_hash()
                && let Some(hash) = hashes.get(edit.path())
            {
                edit.set_hash(hash.clone());
            }
        }
    }

    let id = parsed.key.clone().unwrap_or_else(|| random_id("edit"));
    let request = edit_request(
        &id,
        &parsed.edits,
        parsed.caller.as_deref(),
        parsed.wait_secs,
    );
    session
        .send_line(&request.to_string())
        .await
        .map_err(|e| engine_unavailable(&format!("{e:#}")))?;
    let reply = answer_to(
        session,
        &id,
        LINE_WAIT + Duration::from_secs(parsed.wait_secs as u64),
    )
    .await?;
    answer(target, &parsed.edits, &reply).map(Through::Engine)
}

/// The tool's answer from the relay's reply to the edit.
pub(super) fn answer(
    target: &super::Target,
    edits: &[Edit],
    reply: &Value,
) -> Result<Value, ToolError> {
    if let Some(error) = non_success(reply) {
        return Err(error);
    }
    let body = &reply["reply"];
    if body.get("ok") != Some(&json!(true)) {
        return Err(match body.get("refused") {
            Some(refused) => refusal(refused, edits),
            None => ToolError::new(
                "engine_error",
                "engine",
                "The engine did not apply the edit and said no reason.",
            ),
        });
    }
    let applied = applied(edits, body.get("hashes").unwrap_or(&Value::Null));
    let mut out = json!({
        "sandbox": target.summary(),
        "engine": true,
        "applied": applied,
        "generation": body.get("generation").cloned().unwrap_or(Value::Null),
    });
    if let Some(rebuilds) = body.get("rebuilds") {
        out["rebuilds"] = rebuilds.clone();
    }
    for key in ["live", "lastLive", "settled"] {
        if let Some(v) = body.get(key) {
            out[key] = v.clone();
        }
    }
    let n = edits.len();
    let text = format!(
        "Edited {n} file{}{}.",
        if n == 1 { "" } else { "s" },
        body.get("generation")
            .and_then(Value::as_u64)
            .map(|g| format!("; generation {g}"))
            .unwrap_or_default()
    );
    Ok(success(text, out))
}
