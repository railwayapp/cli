//! `exec-in-sandbox`: run a shell command in the sandbox, read a long one back
//! by handle, or stop it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::time::{Duration, Instant};

use rand::Rng;
use serde_json::{Value, json};

use super::{
    Args, Ctx, EXEC_TOOL, TargetDefaults, Tokens, ToolError, check_path, exclusive, invalid,
    next_call, resolve_target, short, success, target_args, unreachable_error,
};
use crate::controllers::sandbox_exec::{self, CaptureEnd, CaptureOptions, Captured, Tail};
use crate::controllers::shell_token::ShellScope;
use crate::util::shell::shell_quote;

/// The end of a command's output an answer keeps.
pub(super) const OUTPUT_BYTES: usize = 32 * 1024;
const DEFAULT_WAIT_SECS: i64 = 45;
const DEFAULT_TIMEOUT_SECS: i64 = 600;
/// The wrapper's exit status when the command's time limit ran out.
const TIMED_OUT_EXIT: i32 = 124;
/// Seconds between TERM and KILL when the wrapper stops a command's process
/// group.
pub(super) const KILL_GRACE_SECS: u64 = 10;
/// The line the wrapper writes to stderr when the time limit stops a command:
/// with exit 124 it tells the tool's own limit from a command that exits 124.
pub(super) const TIMED_OUT_LINE: &str = "railway: the command's time limit ran out; it was stopped";
/// The longest `key`.
const KEY_MAX: usize = 128;
/// The most keys one `railway mcp` process remembers; the oldest goes first.
pub(super) const KEPT_KEYS: usize = 256;

/// The runs started with a `key`, for this process: a resend with the same
/// sandbox and key answers with the first run instead of running again.
#[derive(Default)]
pub(crate) struct RunKeys {
    book: std::sync::Mutex<KeyBook>,
}

#[derive(Default)]
struct KeyBook {
    runs: HashMap<(String, String), KeyedRun>,
    /// Keys oldest first, for eviction.
    order: VecDeque<(String, String)>,
}

struct KeyedRun {
    /// What was run: a hash of the command and how it was run.
    fingerprint: String,
    session: String,
    /// A call is starting or reading this run now.
    busy: bool,
    /// The answer once the run ended (its output already cut to the tail).
    answer: Option<Value>,
}

/// What a call with a key is to do.
enum Claim {
    /// A new key: run the command under this session.
    Fresh(String),
    /// A run whose call ended without its result: look it up in the sandbox,
    /// and run it if it never started there.
    Owned(String),
    /// Another call is starting or reading this run: only read it back.
    Watch(String),
    /// The run ended: its answer.
    Done(Value),
    /// The key was used for another command; the handle of that run.
    Conflict(String),
}

/// A hash of what a run does, so a key can be checked against its first use
/// without keeping the command.
fn fingerprint(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    timeout_secs: i64,
) -> String {
    use sha2::{Digest, Sha256};
    let text = json!([command, cwd, env, timeout_secs]).to_string();
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl RunKeys {
    fn book(&self) -> std::sync::MutexGuard<'_, KeyBook> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn claim(&self, sandbox: &str, key: &str, fingerprint: &str) -> Claim {
        let mut book = self.book();
        let id = (sandbox.to_string(), key.to_string());
        if let Some(run) = book.runs.get_mut(&id) {
            if run.fingerprint != fingerprint {
                return Claim::Conflict(handle_of(sandbox, &run.session));
            }
            if let Some(answer) = &run.answer {
                return Claim::Done(answer.clone());
            }
            if run.busy {
                return Claim::Watch(run.session.clone());
            }
            run.busy = true;
            return Claim::Owned(run.session.clone());
        }
        while book.order.len() >= KEPT_KEYS {
            if let Some(oldest) = book.order.pop_front() {
                book.runs.remove(&oldest);
            }
        }
        let session = new_session_name();
        book.runs.insert(
            id.clone(),
            KeyedRun {
                fingerprint: fingerprint.to_string(),
                session: session.clone(),
                busy: true,
                answer: None,
            },
        );
        book.order.push_back(id);
        Claim::Fresh(session)
    }

    /// Run it again under a new session: the sandbox has no run of the old
    /// one.
    fn restart(&self, sandbox: &str, key: &str) -> String {
        let session = new_session_name();
        if let Some(run) = self.book().runs.get_mut(&(sandbox.into(), key.into())) {
            run.session = session.clone();
        }
        session
    }

    /// Keep an answer for the key's run once it says the run ended.
    fn record(&self, sandbox: &str, key: &str, session: &str, answer: &Value) {
        if answer.get("isError") == Some(&json!(true))
            || answer["structuredContent"]["state"] == "running"
        {
            return;
        }
        if let Some(run) = self.book().runs.get_mut(&(sandbox.into(), key.into()))
            && run.session == session
            && run.answer.is_none()
        {
            run.answer = Some(answer.clone());
        }
    }

    /// The call that held the run let go of it.
    fn release(&self, sandbox: &str, key: &str) {
        if let Some(run) = self.book().runs.get_mut(&(sandbox.into(), key.into())) {
            run.busy = false;
        }
    }
}

/// Lets go of a keyed run when the call holding it ends, however it ends.
struct Held<'a> {
    keys: &'a RunKeys,
    sandbox: &'a str,
    key: &'a str,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.keys.release(self.sandbox, self.key);
    }
}

fn key_conflict(key: &str, handle: &str) -> ToolError {
    ToolError::arg(
        "key_conflict",
        format!(
            "The key `{key}` was already used for a different command in this sandbox; use a new key."
        ),
    )
    .detail(json!({ "key": key, "handle": handle }))
}

pub(super) fn definition() -> Value {
    json!({
        "name": EXEC_TOOL,
        "title": "Run a command in a sandbox",
        "description": "Run a shell command in a sandbox (tests, git, scripts) and return its exit code and output \
    (stdout and stderr together, the last 32 KB). A command that outlasts waitSec keeps running and is read back by \
    `handle`; `stop: true` with the handle stops it. Background children are part of the command, unless they call \
    setsid. A non-zero exit is a result, not an error. For long output, \
    redirect it to a file (`cmd > out.log 2>&1`) and read it by range with read-in-sandbox; to look at or search \
    files use read-in-sandbox, and to change them use edit-in-sandbox. Runs on this machine straight to the sandbox.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "sandbox": { "type": "string", "description": "The sandbox's id. Defaults to the active sandbox." },
                "environmentId": { "type": "string", "description": "The sandbox's environment, when it is not known here." },
                "command": { "type": "string", "maxLength": 64000, "description": "A shell command (sh -c)." },
                "cwd": { "type": "string", "description": "Directory to run in. Defaults to the sandbox's working directory." },
                "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Variables to set for the command." },
                "timeoutSec": { "type": "integer", "minimum": 1, "maximum": 3600, "description": "Stop the command after this long (default 600)." },
                "handle": { "type": "string", "description": "A handle from an earlier call: read that command back." },
                "stop": { "type": "boolean", "description": "With handle: stop that command (TERM, then KILL after 10 s)." },
                "waitSec": { "type": "integer", "minimum": 0, "maximum": 50, "description": "How long to wait before answering with the command still running (default 45)." },
                "key": { "type": "string", "maxLength": KEY_MAX, "pattern": "^[A-Za-z0-9_-]+$", "description": "Pass `key` to make a resend safe: the same key returns the first run instead of running again." }
            },
            "additionalProperties": false
        },
        "outputSchema": super::output_schema(vec![json!({
            "type": "object",
            "properties": {
                "sandbox": super::sandbox_schema(),
                "handle": { "type": ["string", "null"] },
                "state": { "enum": ["exited", "timed_out", "running", "stopped"] },
                "exitCode": { "type": ["integer", "null"] },
                "output": { "type": "string" },
                "truncated": { "type": "boolean" },
                "droppedBytes": { "type": "integer" },
                "durationMs": { "type": ["integer", "null"] },
                "durable": { "type": "boolean" },
                "next": super::next_schema()
            },
            "required": ["sandbox", "handle", "state", "exitCode", "output", "truncated", "next"]
        })]),
        "annotations": {
            "title": "Run a command in a sandbox",
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": true
        }
    })
}

#[derive(Debug, PartialEq)]
pub(super) enum Mode {
    Run {
        command: String,
        cwd: Option<String>,
        env: BTreeMap<String, String>,
        timeout_secs: i64,
        /// A resend with this key answers with the first run.
        key: Option<String>,
    },
    ReadBack {
        session: String,
    },
    Stop {
        session: String,
    },
}

#[derive(Debug, PartialEq)]
pub(super) struct Parsed {
    pub sandbox: Option<String>,
    pub environment: Option<String>,
    pub mode: Mode,
    pub wait: Duration,
}

/// A handle names its sandbox and the command's durable session.
pub(super) fn handle_of(sandbox_id: &str, session: &str) -> String {
    format!("run:{sandbox_id}:{session}")
}

/// A session name this tool makes: `agent-` and 16 hex digits.
fn issued_session(session: &str) -> bool {
    session
        .strip_prefix("agent-")
        .is_some_and(|hex| hex.len() == 16 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `(sandbox id, session)` from a handle. Only handles this tool gave are
/// taken, so it never reads back or stops a session someone else started.
pub(super) fn parse_handle(handle: &str) -> Result<(String, String), ToolError> {
    let bad = || invalid("handle", "is not a handle this tool gave");
    let rest = handle.strip_prefix("run:").ok_or_else(bad)?;
    let (sandbox, session) = rest.split_once(':').ok_or_else(bad)?;
    if sandbox.is_empty() || !issued_session(session) {
        return Err(bad());
    }
    Ok((sandbox.to_string(), session.to_string()))
}

fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 200
}

pub(super) fn parse(arguments: Option<&Value>) -> Result<Parsed, ToolError> {
    let mut args = Args::of(arguments)?;
    let (mut sandbox, environment) = target_args(&mut args)?;
    let command = args.string("command", 64_000)?;
    let handle = args.string("handle", 300)?;
    let stop = args.flag("stop")?.unwrap_or(false);
    let cwd = args.string("cwd", 4096)?;
    if let Some(cwd) = &cwd {
        check_path("cwd", cwd)?;
    }
    let env = match args.raw("env") {
        None => BTreeMap::new(),
        Some(Value::Object(map)) => {
            if map.len() > 100 {
                return Err(invalid("env", "has more than 100 variables"));
            }
            let mut env = BTreeMap::new();
            for (name, value) in map {
                if !env_name_ok(&name) {
                    return Err(invalid(
                        "env",
                        &format!("has a name that is not a variable name: {name:?}"),
                    ));
                }
                match value {
                    Value::String(v) if !v.contains('\0') && v.len() <= 64_000 => {
                        env.insert(name, v);
                    }
                    _ => return Err(invalid("env", &format!("{name} must be a string"))),
                }
            }
            env
        }
        Some(_) => return Err(invalid("env", "must be an object of strings")),
    };
    let timeout = args.int("timeoutSec", 1, 3600)?;
    let wait = args.int("waitSec", 0, 50)?.unwrap_or(DEFAULT_WAIT_SECS);
    let key = args.string("key", KEY_MAX)?;
    if let Some(key) = &key
        && !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(invalid("key", "must be letters, digits, `_` or `-`"));
    }
    args.finish()?;

    if key.is_some() && command.is_none() && handle.is_some() {
        return Err(ToolError::arg(
            "exclusive_arguments",
            "key goes with a command, not a handle.",
        )
        .detail(json!({ "fields": ["handle", "key"] })));
    }
    let mode = match (command, handle, stop) {
        (Some(_), Some(_), _) | (None, None, false) => {
            return Err(exclusive(&["command", "handle"]));
        }
        (Some(_), None, true) => return Err(exclusive(&["command", "stop"])),
        (None, None, true) => {
            return Err(ToolError::arg(
                "handle_required",
                "stop needs the command's handle.",
            ));
        }
        (Some(command), None, false) => Mode::Run {
            command,
            cwd,
            env,
            timeout_secs: timeout.unwrap_or(DEFAULT_TIMEOUT_SECS),
            key,
        },
        (None, Some(handle), stop) => {
            if cwd.is_some() || !env.is_empty() || timeout.is_some() {
                return Err(ToolError::arg(
                    "exclusive_arguments",
                    "cwd, env and timeoutSec go with a command, not a handle.",
                )
                .detail(json!({ "fields": ["handle", "cwd", "env", "timeoutSec"] })));
            }
            let (from, session) = parse_handle(&handle)?;
            if sandbox.as_ref().is_some_and(|named| *named != from) {
                return Err(invalid(
                    "handle",
                    "belongs to another sandbox than `sandbox`",
                ));
            }
            sandbox = Some(from);
            if stop {
                Mode::Stop { session }
            } else {
                Mode::ReadBack { session }
            }
        }
    };
    Ok(Parsed {
        sandbox,
        environment,
        mode,
        wait: Duration::from_secs(wait as u64),
    })
}

/// Where a command's wrapper records itself in the sandbox, so a stop that
/// comes on another connection can find it: `<session>.pid` holds the
/// wrapper's pid and the command's process group; `<session>.stop` asks a
/// wrapper that has not started its command yet not to.
pub(super) const RUNS_DIR: &str = "/tmp/.railway-runs";

/// The shell text sent to the bridge. It sets the directory and the
/// variables, sets its signal traps (before anything starts, so an early stop
/// is not lost), then starts the command in a process group of its own (a new
/// session with `setsid`, else the shell's job control), records where it is
/// under [`RUNS_DIR`], and stays as its parent:
/// - a TERM, INT or HUP to it (a stop, a cancel) goes to the command's whole
///   group, and KILL follows after `grace_secs` if anything is left; the
///   wrapper waits for the whole group to be gone before it exits;
/// - children the command left running in its group (`cmd &`, `nohup`) are
///   part of it: the wrapper waits for them too, so the time limit and a stop
///   reach them (a child that calls `setsid` itself leaves the group);
/// - the time limit stops the group the same way, writes [`TIMED_OUT_LINE`]
///   to stderr and exits 124;
/// - a stop asked before the command started keeps it from starting;
/// - otherwise it exits with the command's status.
///
/// Its exit status (and whether the time limit ran out) stays recorded in
/// `<session>.exit`, so a read-back long after still finds how it ended, and
/// a handle that names no run is told apart from one that ran.
///
/// Its timers (the time limit, the KILL after the grace) count in one-second
/// sleeps and end within a second of it, even when the TERM it sends them at
/// its exit is lost (a subshell can miss a signal that comes as it starts):
/// nothing it started outlives it.
///
/// Every value the caller gave reaches the shell quoted.
pub(super) fn build_command(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    timeout_secs: i64,
    grace_secs: u64,
    session: &str,
    runs_dir: &str,
) -> String {
    let mut script = String::new();
    if let Some(cwd) = cwd {
        script.push_str(&format!("cd -- {} || exit 1\n", shell_quote(cwd)));
    }
    for (name, value) in env {
        script.push_str(&format!("export {name}={}\n", shell_quote(value)));
    }
    let quoted = shell_quote(command);
    let timed_out = shell_quote(TIMED_OUT_LINE);
    let session = shell_quote(session);
    let runs_dir = shell_quote(runs_dir);
    let settle = grace_secs + 2;
    script.push_str(&format!(
        r#"n={session}
r={runs_dir}
c=
a=0
k=0
t=0
g=
down() {{ [ -n "$c" ] || return 0; kill -"$1" -"$c" 2>/dev/null || kill -"$1" "$c" 2>/dev/null; }}
later() {{ ( i=0; while [ "$i" -lt "$1" ]; do sleep 1; kill -0 $$ 2>/dev/null || exit 0; i=$((i+1)); done; shift; "$@" ) >/dev/null 2>&1 & }}
stop() {{ a=1; [ -n "$c" ] && [ "$k" = 0 ] || return 0; k=1; down TERM; later {grace_secs} down KILL; g=$!; }}
trap stop TERM INT HUP
timeup() {{ t=1; echo {timed_out} >&2; stop; }}
trap timeup USR1
fin() {{ mkdir -p "$r" 2>/dev/null && echo "$1 $t" > "$r/$n.x$$" 2>/dev/null && mv -f "$r/$n.x$$" "$r/$n.exit" 2>/dev/null; rm -f "$r/$n.pid" "$r/$n.stop"; exit "$1"; }}
if [ -e "$r/$n.stop" ]; then fin 143; fi
if command -v setsid >/dev/null 2>&1; then setsid sh -c {quoted} </dev/null & else set -m 2>/dev/null; sh -c {quoted} </dev/null & set +m 2>/dev/null; fi
c=$!
mkdir -p "$r" 2>/dev/null && echo "$$ $c" > "$r/$n.$$" 2>/dev/null && mv -f "$r/$n.$$" "$r/$n.pid" 2>/dev/null
[ -e "$r/$n.stop" ] && a=1
[ "$a" = 1 ] && stop
later {timeout_secs} kill -USR1 $$
w=$!
while :; do wait "$c"; s=$?; kill -0 "$c" 2>/dev/null || break; done
while [ "$k" = 0 ] && kill -0 -"$c" 2>/dev/null; do sleep 1; done
if [ "$k" = 1 ]; then i=0; while kill -0 -"$c" 2>/dev/null && [ "$i" -lt {settle} ]; do sleep 1; i=$((i+1)); done; kill -KILL -"$c" 2>/dev/null; fi
kill "$w" $g 2>/dev/null
[ "$t" = 1 ] && fin {TIMED_OUT_EXIT}
fin "$s""#
    ));
    script
}

/// Stops the command of session `$1` (its wrapper's records in `$3`) from
/// another connection, with `$2` seconds of grace: it asks a wrapper that has
/// not started yet not to start (the `.stop` mark), and sends TERM to a
/// running wrapper, checked by its pid and by the session name in its command
/// line, so the wrapper stops the command's group exactly as its time limit
/// does. It then waits for the
/// group to be gone, KILLs whatever is left of that group, and prints one
/// word: `gone`, `left` (something survived), `none` (nothing of the session
/// is running under a wrapper) or `lost` (the wrapper is gone but its group
/// is not).
///
/// The bridge's own signals are not used: it drops a signal that comes before
/// it has registered the command (an immediate cancel, a stop on a reattach),
/// and its KILL reaches only the wrapper's group, which orphaned the command
/// and its time limit with it.
pub(super) const STOP_SCRIPT: &str = r#"n=$1
g=$2
r=$3
mkdir -p "$r" 2>/dev/null; : > "$r/$n.stop" 2>/dev/null
own() { if [ -r "/proc/$1/cmdline" ]; then tr '\0' ' ' < "/proc/$1/cmdline"; else ps -ww -o args= -p "$1" 2>/dev/null; fi | grep -qF -- "n=$n"; }
read -r w c < "$r/$n.pid" 2>/dev/null || { echo none; exit 0; }
case "$w:$c" in *[!0-9:]*|:*|*:) echo none; exit 0;; esac
if ! own "$w"; then
  if kill -0 -"$c" 2>/dev/null; then echo lost; else echo none; fi
  exit 0
fi
kill -TERM "$w" 2>/dev/null
i=0
while kill -0 -"$c" 2>/dev/null && [ "$i" -lt $((g + 3)) ]; do sleep 1; i=$((i + 1)); done
if kill -0 -"$c" 2>/dev/null; then kill -KILL -"$c" 2>/dev/null; sleep 1; fi
if kill -0 -"$c" 2>/dev/null; then echo left; else echo gone; fi"#;

pub(super) fn stop_command(session: &str, grace_secs: u64, runs_dir: &str) -> String {
    format!(
        "sh -c {} sh {} {grace_secs} {}",
        shell_quote(STOP_SCRIPT),
        shell_quote(session),
        shell_quote(runs_dir)
    )
}

/// What the stop found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopOutcome {
    Gone,
    Left,
    None,
    Lost,
}

pub(super) fn parse_stop(stdout: &str) -> Option<StopOutcome> {
    match stdout.lines().map(str::trim).rfind(|l| !l.is_empty())? {
        "gone" => Some(StopOutcome::Gone),
        "left" => Some(StopOutcome::Left),
        "none" => Some(StopOutcome::None),
        "lost" => Some(StopOutcome::Lost),
        _ => None,
    }
}

/// What the wrapper's records in `$2` say of session `$1`: `running` (its
/// wrapper runs), `exited <status> <timed out 0|1>`, `gone` (its wrapper died
/// with no exit recorded) or `unknown` (no run of that name). The pid record
/// is read before the exit record, as the wrapper writes the exit record
/// before it removes the pid record.
pub(super) const STATE_SCRIPT: &str = r#"n=$1
r=$2
own() { if [ -r "/proc/$1/cmdline" ]; then tr '\0' ' ' < "/proc/$1/cmdline"; else ps -ww -o args= -p "$1" 2>/dev/null; fi | grep -qF -- "n=$n"; }
p=0
if read -r w c < "$r/$n.pid" 2>/dev/null; then p=1; case "$w" in ''|*[!0-9]*) ;; *) own "$w" && { echo running; exit 0; };; esac; fi
if read -r s t < "$r/$n.exit" 2>/dev/null; then echo "exited $s ${t:-0}"; exit 0; fi
if [ "$p" = 1 ]; then echo gone; else echo unknown; fi"#;

pub(super) fn state_command(session: &str, runs_dir: &str) -> String {
    format!(
        "sh -c {} sh {} {}",
        shell_quote(STATE_SCRIPT),
        shell_quote(session),
        shell_quote(runs_dir)
    )
}

/// A run as the wrapper's records in the sandbox tell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunState {
    Running,
    Exited { code: i32, timed_out: bool },
    Gone,
    Unknown,
}

pub(super) fn parse_state(stdout: &str) -> Option<RunState> {
    let line = stdout.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let mut words = line.split_whitespace();
    match words.next()? {
        "running" => Some(RunState::Running),
        "gone" => Some(RunState::Gone),
        "unknown" => Some(RunState::Unknown),
        "exited" => {
            let code = words.next()?.parse().ok()?;
            let timed_out = words.next() == Some("1");
            Some(RunState::Exited { code, timed_out })
        }
        _ => None,
    }
}

/// The run's state from its records. A run that has only just started may
/// not have written them yet, so `unknown` is asked once more after a moment.
async fn run_state<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
) -> Result<RunState, ToolError> {
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let captured = ctx
            .run_short(
                target,
                state_command(session, RUNS_DIR),
                4 * 1024,
                Duration::from_secs(20),
            )
            .await?;
        let state = parse_state(&captured.stdout.text()).ok_or_else(|| {
            ToolError::new(
                "sandbox_unreachable",
                "platform",
                format!(
                    "Could not read the command's state: {}",
                    short(&captured.output.text())
                ),
            )
            .retryable()
        })?;
        if state != RunState::Unknown {
            return Ok(state);
        }
    }
    Ok(RunState::Unknown)
}

fn unknown_run(handle: &str) -> ToolError {
    ToolError::new(
        "unknown_run",
        "local",
        "The sandbox has no command with this handle: it never started there, or the sandbox restarted.",
    )
    .detail(json!({ "handle": handle }))
}

/// How long a read-back of a command that has exited waits for its last
/// output.
const DRAIN_WAIT: Duration = Duration::from_secs(3);

fn new_session_name() -> String {
    let bytes: [u8; 8] = rand::thread_rng().r#gen();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("agent-{hex}")
}

/// Stop session `session`'s command on its own connection and say what was
/// found.
async fn stop_session<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
) -> Result<StopOutcome, ToolError> {
    let captured = ctx
        .run_short(
            target,
            stop_command(session, KILL_GRACE_SECS, RUNS_DIR),
            8 * 1024,
            Duration::from_secs(KILL_GRACE_SECS + 15),
        )
        .await?;
    parse_stop(&captured.stdout.text()).ok_or_else(|| {
        ToolError::new(
            "stop_failed",
            "platform",
            format!(
                "Could not stop the command: {}",
                short(&captured.output.text())
            ),
        )
        .retryable()
    })
}

/// Read a session back for a short while: its output and, when it ended, its
/// exit.
async fn read_back<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    wait: Duration,
) -> Result<Captured, ToolError> {
    let ws = ctx
        .open(target, ShellScope::Shell, &ctx.exec_endpoint)
        .await?;
    sandbox_exec::capture(
        ws,
        CaptureOptions {
            command: None,
            session: Some(session.to_string()),
            resume_from_last_read: true,
            wait,
            kill_at_wait: false,
            hold_until_durable: false,
            keep_bytes: OUTPUT_BYTES,
        },
    )
    .await
    .map_err(unreachable_error)
}

/// A read-back by handle. The wrapper's records decide how the run stands:
/// a handle that names no run is an error, and a run that has exited stays
/// exited (the bridge's reattach only adds the output not read yet).
async fn read_back_answer<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    wait: Duration,
    started: Instant,
) -> Result<Value, ToolError> {
    let state = run_state(ctx, target, session).await?;
    read_back_in(ctx, target, session, wait, started, state).await
}

/// A read-back of a run whose records said `state`.
async fn read_back_in<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    wait: Duration,
    started: Instant,
    state: RunState,
) -> Result<Value, ToolError> {
    let handle = handle_of(&target.sandbox_id, session);
    match state {
        RunState::Unknown => Err(unknown_run(&handle)),
        RunState::Exited { code, timed_out } => {
            exited_answer(ctx, target, session, wait, code, timed_out, started).await
        }
        RunState::Running | RunState::Gone => {
            let mut captured = read_back(ctx, target, session, wait).await?;
            let mut timed_out = false;
            if captured.end != CaptureEnd::Running {
                // The records have the last word on how it ended.
                if let RunState::Exited {
                    code,
                    timed_out: out,
                } = run_state(ctx, target, session).await?
                {
                    captured.end = CaptureEnd::Exited(code);
                    timed_out = out;
                }
            }
            answer(
                target,
                &captured,
                false,
                false,
                timed_out,
                started.elapsed(),
            )
        }
    }
}

/// The answer for a run its records say exited: how it ended, with the
/// output not read yet (none when the sandbox no longer keeps its session).
async fn exited_answer<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    wait: Duration,
    code: i32,
    timed_out: bool,
    started: Instant,
) -> Result<Value, ToolError> {
    let mut captured = match read_back(ctx, target, session, wait.min(DRAIN_WAIT)).await {
        Ok(captured) => captured,
        Err(_) => Captured {
            end: CaptureEnd::Closed,
            session_name: Some(session.to_string()),
            durable: false,
            output: Tail::new(OUTPUT_BYTES),
            stdout: Tail::new(OUTPUT_BYTES),
            stderr: Tail::new(OUTPUT_BYTES),
        },
    };
    captured.end = CaptureEnd::Exited(code);
    answer(
        target,
        &captured,
        false,
        false,
        timed_out,
        started.elapsed(),
    )
}

fn not_stopped(outcome: StopOutcome, handle: &str) -> ToolError {
    let message = match outcome {
        StopOutcome::Lost => {
            "The command's wrapper is gone but some of its processes still run; they were not touched."
        }
        _ => "The command did not stop: some of its processes are still running.",
    };
    ToolError::new("stop_failed", "platform", message)
        .retryable()
        .detail(json!({ "handle": handle }))
}

/// Stop a command and answer for it: `stopped` once nothing of it runs.
/// `by_handle`: a stop the caller asked for by handle, so a handle that names
/// no run is an error and a run that already exited answers with its exit. A
/// cancel always stops, whenever it comes (even before the command started).
async fn stop_and_answer<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    by_handle: bool,
    started: Instant,
) -> Result<Value, ToolError> {
    let handle = handle_of(&target.sandbox_id, session);
    if by_handle {
        match run_state(ctx, target, session).await? {
            RunState::Unknown => return Err(unknown_run(&handle)),
            RunState::Exited { code, timed_out } => {
                return exited_answer(ctx, target, session, DRAIN_WAIT, code, timed_out, started)
                    .await;
            }
            RunState::Running | RunState::Gone => {}
        }
    }
    let outcome = stop_session(ctx, target, session).await?;
    if matches!(outcome, StopOutcome::Left | StopOutcome::Lost) {
        return Err(not_stopped(outcome, &handle));
    }
    let captured = read_back(ctx, target, session, DRAIN_WAIT).await?;
    let stopped = match (outcome, captured.end) {
        // It had ended before the stop: that exit is the answer.
        (StopOutcome::None, CaptureEnd::Exited(_)) => false,
        // Running with no wrapper record: not a command this stop can reach.
        (StopOutcome::None, CaptureEnd::Running) if captured.durable => {
            return Err(not_stopped(StopOutcome::Left, &handle));
        }
        _ => true,
    };
    answer(target, &captured, false, stopped, false, started.elapsed())
}

pub(super) async fn call<T: Tokens>(
    ctx: &Ctx<'_, T>,
    arguments: Option<&Value>,
    defaults: &TargetDefaults,
    cancel: impl Future<Output = ()> + Send,
) -> Result<Value, ToolError> {
    let parsed = parse(arguments)?;
    let target = resolve_target(parsed.sandbox.clone(), parsed.environment.clone(), defaults)?;
    let started = Instant::now();
    match parsed.mode {
        Mode::Stop { session } => {
            ctx.alive(
                &target,
                stop_and_answer(ctx, &target, &session, true, started),
            )
            .await
        }
        Mode::ReadBack { session } => {
            ctx.alive(
                &target,
                read_back_answer(ctx, &target, &session, parsed.wait, started),
            )
            .await
        }
        Mode::Run {
            command,
            cwd,
            env,
            timeout_secs,
            key,
        } => {
            let Some(key) = key else {
                let session = new_session_name();
                return run_command(
                    ctx,
                    &target,
                    &session,
                    &command,
                    cwd.as_deref(),
                    &env,
                    timeout_secs,
                    parsed.wait,
                    started,
                    cancel,
                )
                .await;
            };
            let keys = ctx.run_keys;
            let id = &target.sandbox_id;
            let print = fingerprint(&command, cwd.as_deref(), &env, timeout_secs);
            let claim = keys.claim(id, &key, &print);
            // A call that starts or looks up the run holds it until it ends.
            let _held = matches!(claim, Claim::Fresh(_) | Claim::Owned(_)).then_some(Held {
                keys,
                sandbox: id,
                key: &key,
            });
            let session = match claim {
                Claim::Conflict(handle) => return Err(key_conflict(&key, &handle)),
                Claim::Done(answer) => return Ok(answer),
                Claim::Watch(session) => {
                    // Another call holds the run: read it back, never start it.
                    let answer = ctx
                        .alive(&target, async {
                            match run_state(ctx, &target, &session).await? {
                                RunState::Unknown => Err(ToolError::new(
                                    "run_starting",
                                    "local",
                                    "The first call with this key is still starting the command; try again in a moment.",
                                )
                                .retryable()
                                .detail(json!({ "key": key }))),
                                state => {
                                    read_back_in(ctx, &target, &session, parsed.wait, started, state)
                                        .await
                                }
                            }
                        })
                        .await?;
                    keys.record(id, &key, &session, &answer);
                    return Ok(answer);
                }
                Claim::Fresh(session) => session,
                Claim::Owned(session) => {
                    let state = ctx
                        .alive(&target, run_state(ctx, &target, &session))
                        .await?;
                    if state != RunState::Unknown {
                        let answer = ctx
                            .alive(
                                &target,
                                read_back_in(ctx, &target, &session, parsed.wait, started, state),
                            )
                            .await?;
                        keys.record(id, &key, &session, &answer);
                        return Ok(answer);
                    }
                    // The earlier call never started it in the sandbox.
                    keys.restart(id, &key)
                }
            };
            let answer = run_command(
                ctx,
                &target,
                &session,
                &command,
                cwd.as_deref(),
                &env,
                timeout_secs,
                parsed.wait,
                started,
                cancel,
            )
            .await?;
            keys.record(id, &key, &session, &answer);
            Ok(answer)
        }
    }
}

/// Run a command under `session` and answer for it. A cancel stops it the way
/// `stop` does, whenever it comes: before the command started, or while it
/// runs.
#[allow(clippy::too_many_arguments)]
async fn run_command<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    session: &str,
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    timeout_secs: i64,
    wait: Duration,
    started: Instant,
    cancel: impl Future<Output = ()> + Send,
) -> Result<Value, ToolError> {
    let run = async {
        let ws = ctx
            .open(target, ShellScope::Shell, &ctx.exec_endpoint)
            .await?;
        sandbox_exec::capture(
            ws,
            CaptureOptions {
                command: Some(build_command(
                    command,
                    cwd,
                    env,
                    timeout_secs,
                    KILL_GRACE_SECS,
                    session,
                    RUNS_DIR,
                )),
                session: Some(session.to_string()),
                resume_from_last_read: false,
                wait,
                kill_at_wait: false,
                hold_until_durable: true,
                keep_bytes: OUTPUT_BYTES,
            },
        )
        .await
        .map_err(unreachable_error)
    };
    let cancelled = tokio::select! {
        captured = ctx.alive(target, run) => Err(captured),
        () = cancel => Ok(()),
    };
    match cancelled {
        Err(captured) => answer(target, &captured?, true, false, false, started.elapsed()),
        Ok(()) => stop_and_answer(ctx, target, session, false, started).await,
    }
}

/// The answer for a capture that ended. `stopped`: a stop ended it.
/// `timed_out`: the run's records say its time limit ended it.
pub(super) fn answer(
    target: &super::Target,
    captured: &Captured,
    fresh: bool,
    stopped: bool,
    timed_out: bool,
    elapsed: Duration,
) -> Result<Value, ToolError> {
    let handle = captured
        .session_name
        .as_deref()
        .map(|s| handle_of(&target.sandbox_id, s));
    let (state, exit_code) = match captured.end {
        CaptureEnd::Exited(code) if stopped => ("stopped", Some(code)),
        _ if stopped => ("stopped", None),
        CaptureEnd::Exited(code)
            if code == TIMED_OUT_EXIT
                && (timed_out || captured.stderr.text().contains(TIMED_OUT_LINE)) =>
        {
            ("timed_out", Some(code))
        }
        CaptureEnd::Exited(code) => ("exited", Some(code)),
        CaptureEnd::Running => ("running", None),
        CaptureEnd::Closed if captured.durable => ("running", None),
        CaptureEnd::Closed => {
            return Err(ToolError::new(
                "connection_lost",
                "platform",
                "The connection to the sandbox closed before the command ended.",
            )
            .retryable()
            .detail(json!({ "handle": handle })));
        }
    };
    let dropped = captured.output.dropped();
    let mut out = json!({
        "sandbox": target.summary(),
        "handle": handle,
        "state": state,
        "exitCode": exit_code,
        "output": captured.output.text(),
        "truncated": dropped > 0,
        "durationMs": (fresh && state != "running").then_some(elapsed.as_millis() as u64),
        "next": [],
    });
    if dropped > 0 {
        out["droppedBytes"] = json!(dropped);
    }
    let secs = format!("{:.1} s", elapsed.as_secs_f64());
    let mut text = match state {
        "exited" => format!("exit {} in {secs}.", exit_code.unwrap_or(0)),
        "timed_out" => format!("Timed out after {secs} (the command's time limit ran out)."),
        "stopped" => format!("Stopped ({}).", handle.as_deref().unwrap_or("no handle")),
        _ => {
            out["next"] = json!([next_call(
                EXEC_TOOL,
                json!({ "sandbox": target.sandbox_id, "handle": handle }),
                "read_result",
            )]);
            format!(
                "Still running after {secs} ({}). Read it back with this handle.",
                handle.as_deref().unwrap_or("no handle")
            )
        }
    };
    if captured.end == CaptureEnd::Closed && state == "running" {
        text.push_str(" The connection closed; the command runs on.");
    }
    if state == "running" && fresh && !captured.durable {
        out["durable"] = json!(false);
        text.push_str(
            " The sandbox kept no session for it, so it may have stopped when the wait ended.",
        );
    }
    if dropped > 0 {
        text.push_str(&format!(
            " Last {} KB shown, {dropped} bytes before it dropped: redirect to a file and read it by range.",
            super::exec::OUTPUT_BYTES / 1024
        ));
    }
    Ok(success(text, out))
}
