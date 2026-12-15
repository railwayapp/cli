//! Local sandbox tools served by the `railway mcp` proxy beside the hosted
//! tools: `exec-in-sandbox`, `read-in-sandbox` and `edit-in-sandbox`.
//!
//! They run on the agent's machine and reach the sandbox straight through
//! tcp-proxy, the way the TypeScript SDK does:
//! - commands run over `/ws/exec` in a durable session, so a long command
//!   outlives the call and is read back by handle; a stop or a cancel signals
//!   the command's wrapper from another exec, so the wrapper stops the
//!   command's whole process group the way its time limit does;
//! - files are read over `/ws/files`, and listed or searched with one fixed
//!   command over `/ws/exec`;
//! - edits go through the stack engine inside the sandbox when one runs
//!   there (its `PATCH /v1/files`, reached with `railway stack relay` over
//!   `/ws/exec`), so each edit is checked against the hashes reads gave,
//!   applied all or none, and recorded under the caller's name. With no
//!   engine they go straight to the files over `/ws/files`, every check made
//!   before anything is written, and the answer says `engine: false`.
//!
//! The proxy appends these definitions to the hosted `tools/list` and answers
//! their `tools/call`s in-process; a hosted tool of the same name wins.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::controllers::sandbox_exec::{self, CaptureEnd, CaptureOptions, Captured};
use crate::controllers::shell_token::ShellScope;

mod direct;
mod edit;
mod exec;
mod read;
#[cfg(test)]
mod tests;

pub(crate) use exec::RunKeys;

pub(crate) const EXEC_TOOL: &str = "exec-in-sandbox";
pub(crate) const READ_TOOL: &str = "read-in-sandbox";
pub(crate) const EDIT_TOOL: &str = "edit-in-sandbox";
pub(crate) const TOOL_NAMES: [&str; 3] = [EXEC_TOOL, READ_TOOL, EDIT_TOOL];

/// The local tool definitions, as a `tools/list` result carries them, worded
/// for `tier`.
pub(crate) fn definitions(tier: Tier) -> Vec<Value> {
    vec![
        exec::definition(),
        read::definition(),
        edit::definition(tier),
    ]
}

/// The hosted tool the local tools are listed beside: `create-sandbox`, which
/// the hosted server serves to every signed-in person, ungated. The local
/// tools work on any sandbox, so with it in the hosted listing they are
/// listed; without it (signed out, or an older server) they are not.
pub(crate) const LISTED_WITH: &str = "create-sandbox";

/// Hosted tools that exist only behind the hosted sandbox gates. They decide
/// only how the local tools are worded (see [`Tier`]), never whether they are
/// listed.
pub(crate) const GATED_SANDBOX_TOOLS: [&str; 2] = ["sandbox-status", "sandbox-fork"];

/// What the hosted listing offers this person, and so what the local tools'
/// text may name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Tier {
    /// Only the ungated hosted sandbox tools: no text names a gated tool or
    /// the stack engine, which these sandboxes do not run.
    #[default]
    Open,
    /// The gated hosted sandbox tools are listed too: the full text.
    Gated,
}

/// What merging the local tools into one hosted listing did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Merged {
    /// The local tools now listed (none when `create-sandbox` is absent).
    pub listed: Vec<&'static str>,
    /// Local tools left out because a hosted tool has the same name.
    pub shadowed: Vec<&'static str>,
    /// How the listed tools are worded.
    pub tier: Tier,
}

/// One hosted `tools/list`, read page by page. The gate is decided over every
/// page of the listing, and the local tools are appended once, to the last
/// page (the one with no `nextCursor`).
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// Hosted tool names on the pages seen so far.
    hosted: std::collections::HashSet<String>,
}

impl Listing {
    /// Take one page of the listing, in place. `None` while more pages
    /// follow; on the last page, what was appended to it. A page with a local
    /// tool's name keeps the hosted one (the hosted tool wins).
    pub fn page(&mut self, msg: &mut Value) -> Option<Merged> {
        let tools = msg
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)?;
        self.hosted.extend(
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string)),
        );
        let last = msg
            .pointer("/result/nextCursor")
            .is_none_or(|cursor| cursor.is_null());
        if !last {
            return None;
        }
        let hosted = std::mem::take(&mut self.hosted);
        let mut merged = Merged::default();
        if !hosted.contains(LISTED_WITH) {
            return Some(merged);
        }
        if GATED_SANDBOX_TOOLS.iter().any(|g| hosted.contains(*g)) {
            merged.tier = Tier::Gated;
        }
        let tools = msg
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)?;
        for definition in definitions(merged.tier) {
            let name = definition["name"].as_str().unwrap_or_default();
            let Some(known) = TOOL_NAMES.iter().copied().find(|n| *n == name) else {
                continue;
            };
            if hosted.contains(name) {
                merged.shadowed.push(known);
            } else {
                tools.push(definition);
                merged.listed.push(known);
            }
        }
        Some(merged)
    }
}

/// Append the local tools to a one-page `tools/list` result in place (see
/// [`Listing`]).
#[cfg(test)]
pub(crate) fn merge_into_listing(msg: &mut Value) -> Merged {
    Listing::default().page(msg).unwrap_or_default()
}

/// The local tool a `tools/call` names, when it names one.
pub(crate) fn local_call_name(msg: &Value) -> Option<&'static str> {
    if msg.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let name = msg.pointer("/params/name").and_then(Value::as_str)?;
    TOOL_NAMES.iter().copied().find(|n| *n == name)
}

// ---- answers ------------------------------------------------------------------------------------------------

/// A refusal: `isError: true`, `structuredContent: { error }`, the message as
/// the text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolError {
    pub code: &'static str,
    /// `local` (the arguments or this machine), `platform` (token, bridge) or
    /// `engine` (the stack engine in the sandbox).
    pub source: &'static str,
    pub message: String,
    pub retryable: bool,
    pub detail: Value,
    pub next: Vec<Value>,
}

impl ToolError {
    pub fn new(code: &'static str, source: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            source,
            message: message.into(),
            retryable: false,
            detail: json!({}),
            next: Vec::new(),
        }
    }

    pub fn arg(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(code, "local", message)
    }

    pub fn detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    pub fn next(mut self, next: Value) -> Self {
        self.next.push(next);
        self
    }

    pub fn into_result(self) -> Value {
        json!({
            "content": [{ "type": "text", "text": self.message }],
            "structuredContent": {
                "error": {
                    "code": self.code,
                    "source": self.source,
                    "message": self.message,
                    "retryable": self.retryable,
                    "detail": self.detail,
                    "next": self.next,
                }
            },
            "isError": true,
        })
    }
}

/// An `outputSchema`: one of the tool's success shapes, or the error
/// envelope every tool answers a refusal with.
pub(crate) fn output_schema(successes: Vec<Value>) -> Value {
    let next = next_schema();
    let mut shapes = successes;
    shapes.push(json!({
        "type": "object",
        "properties": {
            "error": {
                "type": "object",
                "properties": {
                    "code": { "type": "string" },
                    "source": { "enum": ["local", "platform", "engine"] },
                    "message": { "type": "string" },
                    "retryable": { "type": "boolean" },
                    "detail": { "type": "object" },
                    "next": next
                },
                "required": ["code", "source", "message", "retryable", "detail", "next"]
            }
        },
        "required": ["error"]
    }));
    json!({ "type": "object", "anyOf": shapes })
}

/// `sandbox` in every success.
pub(crate) fn sandbox_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "id": { "type": "string" }, "environmentId": { "type": "string" } },
        "required": ["id", "environmentId"]
    })
}

/// `next`: suggested follow-up calls.
pub(crate) fn next_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "tool": { "type": "string" },
                "args": { "type": "object" },
                "why": { "type": "string" }
            },
            "required": ["tool", "args", "why"]
        }
    })
}

/// A suggested follow-up call.
pub(crate) fn next_call(tool: &str, args: Value, why: &str) -> Value {
    json!({ "tool": tool, "args": args, "why": why })
}

fn success(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
    })
}

// ---- arguments ----------------------------------------------------------------------------------------------

/// Arguments read one by one; anything left over is refused by name.
pub(crate) struct Args {
    map: Map<String, Value>,
}

impl Args {
    pub fn of(arguments: Option<&Value>) -> Result<Self, ToolError> {
        match arguments {
            None | Some(Value::Null) => Ok(Self { map: Map::new() }),
            Some(Value::Object(map)) => Ok(Self { map: map.clone() }),
            Some(_) => Err(ToolError::arg(
                "invalid_arguments",
                "The arguments must be an object.",
            )),
        }
    }

    fn take(&mut self, key: &str) -> Option<Value> {
        self.map.remove(key).filter(|v| !v.is_null())
    }

    pub fn has(&self, key: &str) -> bool {
        self.map.get(key).is_some_and(|v| !v.is_null())
    }

    pub fn raw(&mut self, key: &str) -> Option<Value> {
        self.take(key)
    }

    pub fn string(&mut self, key: &str, max: usize) -> Result<Option<String>, ToolError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::String(s)) => {
                check_text(key, &s, max)?;
                Ok(Some(s))
            }
            Some(_) => Err(invalid(key, "must be a string")),
        }
    }

    /// A string that may be empty (file content, a replacement).
    pub fn text(&mut self, key: &str, max: usize) -> Result<Option<String>, ToolError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::String(s)) if s.len() <= max => Ok(Some(s)),
            Some(Value::String(_)) => Err(invalid(key, &format!("is longer than {max} bytes"))),
            Some(_) => Err(invalid(key, "must be a string")),
        }
    }

    pub fn int(&mut self, key: &str, min: i64, max: i64) -> Result<Option<i64>, ToolError> {
        match self.take(key) {
            None => Ok(None),
            Some(v) => match v.as_i64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.fract() == 0.0 && f.is_finite())
                    .map(|f| f as i64)
            }) {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(invalid(
                    key,
                    &format!("must be a whole number from {min} to {max}"),
                )),
            },
        }
    }

    pub fn flag(&mut self, key: &str) -> Result<Option<bool>, ToolError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(b)),
            Some(_) => Err(invalid(key, "must be true or false")),
        }
    }

    /// Refuse any argument not read.
    pub fn finish(self) -> Result<(), ToolError> {
        let mut left: Vec<&String> = self
            .map
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, _)| k)
            .collect();
        left.sort();
        match left.first() {
            None => Ok(()),
            Some(key) => Err(ToolError::arg(
                "invalid_arguments",
                format!("Unknown argument `{key}`."),
            )
            .detail(json!({ "field": key }))),
        }
    }
}

pub(crate) fn invalid(field: &str, why: &str) -> ToolError {
    ToolError::arg("invalid_arguments", format!("`{field}` {why}."))
        .detail(json!({ "field": field }))
}

/// Text sent to the sandbox: bounded, and never a NUL (which no shell
/// argument or path can carry).
fn check_text(field: &str, value: &str, max: usize) -> Result<(), ToolError> {
    if value.is_empty() {
        return Err(invalid(field, "must not be empty"));
    }
    if value.len() > max {
        return Err(invalid(field, &format!("is longer than {max} bytes")));
    }
    if value.contains('\0') {
        return Err(invalid(field, "must not contain a NUL byte"));
    }
    Ok(())
}

/// `{ path }` text: a path in the sandbox.
pub(crate) fn check_path(field: &str, value: &str) -> Result<(), ToolError> {
    check_text(field, value, 4096)
}

pub(crate) fn exclusive(fields: &[&str]) -> ToolError {
    ToolError::arg(
        "exclusive_arguments",
        format!("Give exactly one of {}.", fields.join(", ")),
    )
    .detail(json!({ "fields": fields }))
}

// ---- the target ---------------------------------------------------------------------------------------------

/// The sandbox a call acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub sandbox_id: String,
    pub environment_id: String,
}

impl Target {
    pub fn summary(&self) -> Value {
        json!({ "id": self.sandbox_id, "environmentId": self.environment_id })
    }
}

/// What this machine knows that fills in a target the call left out.
#[derive(Debug, Clone, Default)]
pub(crate) struct TargetDefaults {
    /// The CLI's active sandbox (`railway sandbox create`/`exec` set it).
    pub active: Option<Target>,
    /// Sandboxes the CLI has seen: id to environment.
    pub known: HashMap<String, String>,
    /// The environment `railway link` chose here.
    pub linked_environment: Option<String>,
}

fn check_id(field: &str, value: &str) -> Result<(), ToolError> {
    if value.is_empty()
        || value.len() > 120
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(invalid(
            field,
            "must be an id: 1-120 letters, digits, `-`, `_` or `.`",
        ));
    }
    Ok(())
}

/// Read `sandbox` and `environmentId`.
pub(crate) fn target_args(args: &mut Args) -> Result<(Option<String>, Option<String>), ToolError> {
    let sandbox = args.string("sandbox", 120)?;
    let environment = args.string("environmentId", 120)?;
    if let Some(s) = &sandbox {
        check_id("sandbox", s)?;
    }
    if let Some(e) = &environment {
        check_id("environmentId", e)?;
    }
    Ok((sandbox, environment))
}

/// The sandbox: the one named (its environment from the call, from what this
/// machine has seen, or from the link), else the active sandbox.
pub(crate) fn resolve_target(
    sandbox: Option<String>,
    environment: Option<String>,
    defaults: &TargetDefaults,
) -> Result<Target, ToolError> {
    match sandbox {
        Some(sandbox_id) => {
            let environment_id = environment
                .or_else(|| defaults.known.get(&sandbox_id).cloned())
                .or_else(|| {
                    defaults
                        .active
                        .as_ref()
                        .filter(|a| a.sandbox_id == sandbox_id)
                        .map(|a| a.environment_id.clone())
                })
                .or_else(|| defaults.linked_environment.clone())
                .ok_or_else(|| {
                    ToolError::arg(
                        "environment_required",
                        "This sandbox's environment is not known here: pass environmentId.",
                    )
                    .detail(json!({ "sandbox": sandbox_id }))
                })?;
            Ok(Target {
                sandbox_id,
                environment_id,
            })
        }
        None => defaults.active.clone().ok_or_else(|| {
            ToolError::arg(
                "sandbox_required",
                "No sandbox named and none is active: pass sandbox (its id).",
            )
        }),
    }
}

// ---- reaching the sandbox -----------------------------------------------------------------------------------

/// What the tools ask of Railway's API: bridge tokens, and the heartbeat that
/// keeps a sandbox from being reaped as idle. The proxy mints with the stored
/// login and caches; tests stand in.
pub(crate) trait Tokens: Send + Sync {
    fn token(
        &self,
        target: &Target,
        scope: ShellScope,
    ) -> impl Future<Output = anyhow::Result<String>> + Send;
    fn evict(
        &self,
        target: &Target,
        scope: ShellScope,
        jwt: &str,
    ) -> impl Future<Output = ()> + Send;
    /// `sandboxHeartbeat`: reset the sandbox's idle countdown.
    fn heartbeat(&self, target: &Target) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// How often the tools tell Railway a sandbox is in use, at most.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// When each sandbox was last kept alive. The local tools never pass through
/// Railway's API on their own, so nothing else resets a sandbox's idle
/// countdown while an agent works in it. A heartbeat is sent from a tool call
/// only, at most once per interval per sandbox: an idle agent sends none.
pub(crate) struct Heartbeats {
    interval: Duration,
    last: std::sync::Mutex<HashMap<String, std::time::Instant>>,
}

impl Heartbeats {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Default::default(),
        }
    }

    /// Whether a heartbeat is due for this sandbox now; marks it sent.
    pub fn due(&self, sandbox_id: &str) -> bool {
        let now = std::time::Instant::now();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        match last.get(sandbox_id) {
            Some(at) if now.duration_since(*at) < self.interval => false,
            _ => {
                last.insert(sandbox_id.to_string(), now);
                true
            }
        }
    }
}

impl Default for Heartbeats {
    fn default() -> Self {
        Self::new(HEARTBEAT_INTERVAL)
    }
}

/// Everything a call needs besides its arguments.
pub(crate) struct Ctx<'a, T: Tokens> {
    pub tokens: &'a T,
    pub exec_endpoint: String,
    pub files_endpoint: String,
    /// Each sandbox's working directory, read once (relative paths resolve
    /// under it).
    pub roots: &'a std::sync::Mutex<HashMap<String, String>>,
    pub heartbeats: &'a Heartbeats,
    /// The runs started with a `key` in this process.
    pub run_keys: &'a RunKeys,
    /// How the last listing worded the tools; answers are worded the same.
    pub tier: Tier,
}

fn token_error(e: anyhow::Error) -> ToolError {
    let why = format!("{e:#}");
    let error = ToolError::new(
        "token_refused",
        "platform",
        format!(
            "Railway did not grant access to this sandbox: {}",
            short(&why)
        ),
    );
    // A sandbox that does not exist will not exist on a retry either.
    if why.to_ascii_lowercase().contains("not found") {
        error
    } else {
        error.retryable()
    }
}

fn unreachable_error(e: anyhow::Error) -> ToolError {
    ToolError::new(
        "sandbox_unreachable",
        "platform",
        format!("Could not reach the sandbox: {}", short(&format!("{e:#}"))),
    )
    .retryable()
}

pub(crate) fn short(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 300 {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(299).collect();
        cut.push('…');
        cut
    }
}

impl<T: Tokens> Ctx<'_, T> {
    /// Keep the sandbox alive while a tool works in it: at most once per
    /// interval, best effort (a failure never fails the call).
    async fn touch(&self, target: &Target) {
        if self.heartbeats.due(&target.sandbox_id) {
            let _ =
                tokio::time::timeout(Duration::from_secs(5), self.tokens.heartbeat(target)).await;
        }
    }

    /// Run `work` with the sandbox kept alive beside it.
    async fn alive<R>(&self, target: &Target, work: impl Future<Output = R>) -> R {
        let (_, result) = tokio::join!(self.touch(target), work);
        result
    }

    /// Open a bridge socket with a token of `scope`. A refused dial drops the
    /// token and tries once more with a fresh one.
    async fn open(
        &self,
        target: &Target,
        scope: ShellScope,
        endpoint: &str,
    ) -> Result<reqwest_websocket::WebSocket, ToolError> {
        let mut last = None;
        for _ in 0..2 {
            let jwt = self
                .tokens
                .token(target, scope)
                .await
                .map_err(token_error)?;
            match sandbox_exec::connect_to(endpoint, &jwt).await {
                Ok(ws) => return Ok(ws),
                Err(e) => {
                    self.tokens.evict(target, scope, &jwt).await;
                    last = Some(e);
                }
            }
        }
        Err(unreachable_error(
            last.unwrap_or_else(|| anyhow::anyhow!("no connection")),
        ))
    }

    async fn open_files(
        &self,
        target: &Target,
        scope: ShellScope,
    ) -> Result<crate::controllers::sandbox_files::FilesConnection, ToolError> {
        let mut last = None;
        for _ in 0..2 {
            let jwt = self
                .tokens
                .token(target, scope)
                .await
                .map_err(token_error)?;
            match crate::controllers::sandbox_files::FilesConnection::connect(
                &self.files_endpoint,
                &jwt,
            )
            .await
            {
                Ok(conn) => return Ok(conn),
                Err(e) => {
                    self.tokens.evict(target, scope, &jwt).await;
                    last = Some(e);
                }
            }
        }
        Err(unreachable_error(
            last.unwrap_or_else(|| anyhow::anyhow!("no connection")),
        ))
    }

    /// Run one short command to its end and keep its output. A command still
    /// running when the wait ends is killed, its whole group with it.
    async fn run_short(
        &self,
        target: &Target,
        command: String,
        keep_bytes: usize,
        wait: Duration,
    ) -> Result<Captured, ToolError> {
        let ws = self
            .open(target, ShellScope::Shell, &self.exec_endpoint)
            .await?;
        let captured = sandbox_exec::capture(
            ws,
            CaptureOptions {
                command: Some(command),
                session: None,
                resume_from_last_read: false,
                wait,
                kill_at_wait: true,
                hold_until_durable: false,
                keep_bytes,
            },
        )
        .await
        .map_err(unreachable_error)?;
        match captured.end {
            CaptureEnd::Exited(_) => Ok(captured),
            CaptureEnd::Running => Err(ToolError::new(
                "timed_out",
                "platform",
                format!("The sandbox did not answer within {} s.", wait.as_secs()),
            )
            .retryable()),
            CaptureEnd::Closed => Err(ToolError::new(
                "connection_lost",
                "platform",
                "The connection to the sandbox closed before the command ended.",
            )
            .retryable()),
        }
    }

    /// The sandbox's working directory, read once per sandbox.
    async fn root(&self, target: &Target) -> Result<String, ToolError> {
        if let Some(root) = self
            .roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&target.sandbox_id)
        {
            return Ok(root.clone());
        }
        let captured = self
            .run_short(target, "pwd".into(), 8 * 1024, Duration::from_secs(20))
            .await?;
        let text = captured.stdout.text();
        let root = text
            .lines()
            .map(str::trim)
            .rfind(|l| l.starts_with('/'))
            .ok_or_else(|| {
                ToolError::new(
                    "sandbox_unreachable",
                    "platform",
                    "Could not read the sandbox's working directory.",
                )
                .retryable()
            })?
            .to_string();
        self.roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target.sandbox_id.clone(), root.clone());
        Ok(root)
    }
}

/// `path` as the sandbox names it: absolute paths as given, relative ones
/// under `root`.
pub(crate) fn absolute(root: &str, path: &str) -> String {
    if path.starts_with('/') {
        return path.to_string();
    }
    let rel = path.trim_start_matches("./");
    if rel.is_empty() || rel == "." {
        return root.to_string();
    }
    format!("{}/{}", root.trim_end_matches('/'), rel)
}

/// The engine's hash of a file's content: the first 16 hex digits of its
/// SHA-256. Reads give it so edits can name what they replace.
pub(crate) fn content_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

// ---- dispatch -----------------------------------------------------------------------------------------------

/// Answer one local `tools/call`: the `result` object of its response.
/// `cancel` resolving (the harness cancelled the request) stops a running
/// command.
pub(crate) async fn call<T: Tokens>(
    ctx: &Ctx<'_, T>,
    name: &str,
    arguments: Option<&Value>,
    defaults: &TargetDefaults,
    cancel: impl Future<Output = ()> + Send,
) -> Value {
    let answer = match name {
        EXEC_TOOL => exec::call(ctx, arguments, defaults, cancel).await,
        READ_TOOL => read::call(ctx, arguments, defaults).await,
        EDIT_TOOL => edit::call(ctx, arguments, defaults).await,
        _ => Err(ToolError::arg(
            "unknown_tool",
            format!("No local tool {name}."),
        )),
    };
    answer.unwrap_or_else(ToolError::into_result)
}
