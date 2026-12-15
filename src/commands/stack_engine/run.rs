//! `/run`: named commands in the workspace or in a service's container.
//!
//! A command is `sh -c <command>` in the workspace, or the runner's argv (in production `docker exec <container>
//! sh -c`) for a service. It is started detached under a `sh` wrapper that writes its output and, once it has
//! ended, its exit status in one rename: `<stateDir>/runs/<name>/{out,pid,status,ranOn}`. It outlives the call.
//!
//! A run starts from a cleared environment (`base/launch.rs`, with [`HOST_RUN_EXTRA`]: no token, key or agent socket
//! of the engine's reaches it) unless the engine was started with `--pass-environment` on a dedicated machine
//! (`base/settings.rs`). Its process group is always recorded (`group`) so that the engine's stop and `/down` end it
//! ([`end_host_runs`]). Everything the daemon around `/run` owns (the build barrier, the check, the containers, the
//! cron jobs, the router's 5xx record) is reached through [`RunHost`].

use super::base::js;
use super::names::safe_id;
use crate::commands::stack_engine::base::lock::LockAnyway;
use std::{
    cmp::Ordering as Cmp,
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use anyhow::Result;

use super::{
    base::reply::Reply,
    compose::{self, plan::LocalPlan},
    docker::{self, Docker},
    files::{self, FilesHost},
    stack::{applied::AppliedPlan, guard::GuardCheck},
};

/// The most of a run's output a reply carries: its last 512 KiB.
pub const OUTPUT_BYTES: usize = 512 * 1024;
/// `timeoutSec` when the request does not say; it is held between 1 and 3,600.
pub const DEFAULT_TIMEOUT_SEC: f64 = 120.0;
/// The barrier's default bound (`barrier(needs, timeoutMs = 15 * 60_000)`).
pub const BARRIER_MS: u64 = 15 * 60_000;

/// The wrapper every run is started under: it writes the exit status only when the command has ended, in one rename.
/// Its temporary status file has a name no one can guess (`mktemp`), in the run's private directory. The output is
/// appended (`>>`), so every write lands at the file's end whatever [`bound_output`] did to the file before it.
const WRAPPER: &str = r#"exec >>"$RAILWAY_RUN_DIR/out" 2>&1 </dev/null; "$@"; code=$?; t=$(mktemp "$RAILWAY_RUN_DIR/status.XXXXXX") && echo $code >"$t" && mv "$t" "$RAILWAY_RUN_DIR/status""#;

/// What the barrier answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Barrier {
    pub generation: u64,
    pub applied: u64,
    /// `{ generation, service?, lines }`.
    pub build_failed: Option<Value>,
    pub timed_out: bool,
}

/// Where a command runs (`runner`'s argument).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunWhere {
    pub workspace: bool,
    pub service: Option<String>,
    pub container: Option<String>,
}

/// Docker's word on a service's containers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ServiceRunning {
    pub running: bool,
    pub container: Option<String>,
    pub why: Option<String>,
    /// Its schedule, when it is a cron service.
    pub cron: Option<String>,
}

/// A cron service's job run once.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JobRan {
    pub exit_code: Option<i64>,
    pub output: String,
    pub schedule: String,
    pub ms: u64,
    pub running: bool,
    pub waited_ms: Option<u64>,
    pub scheduled_still_running: bool,
}

/// What a check is asked with, once the command (if any) has run and the tree is flushed.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckAsked {
    /// The generation after the command's flush.
    pub after: u64,
    /// `again: true`: every probe even where already verified.
    pub again: bool,
    /// A command ran in this request (the record does not answer then).
    pub command: bool,
    /// `programExitedOnly(failed)` when the failure is a program that exited under its watcher.
    pub program_exited: Option<Value>,
}

/// A check's answer: the reply's `check`, `promotion` and `checkMs`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckDone {
    pub check: Value,
    pub promotion: Option<Value>,
    pub check_ms: Option<u64>,
}

/// The daemon's half of `/run`.
#[async_trait]
pub trait RunHost: FilesHost {
    /// The daemon's state directory: runs are kept in `<stateDir>/runs/<name>`.
    fn state_dir(&self) -> &Path;
    /// The newest generation that is live (`applied`): a run's `ranOn`.
    fn applied(&self) -> u64;
    /// Waits until a generation at least `needs` (and the current one) is applied.
    async fn barrier(&self, needs: u64, timeout_ms: u64) -> Barrier;
    /// `options.runner`: the argv a command line is appended to. The default runs `sh -c` in the workspace and
    /// refuses a service.
    fn runner(&self, at: &RunWhere) -> Result<Vec<String>, String> {
        match &at.service {
            Some(service) => Err(format!("no way to run in {service} from here")),
            None => Ok(vec!["sh".into(), "-c".into()]),
        }
    }
    /// Docker's word on the service's containers; `None` when the service is not known (the command is then run as asked).
    async fn service_running(&self, _service: &str) -> Option<ServiceRunning> {
        None
    }
    /// Runs a cron service's job once; `None` when this daemon cannot run a cron service.
    async fn run_job(&self, _service: &str, _timeout_ms: u64) -> Option<Result<JobRan, String>> {
        None
    }
    /// When a failed generation failed only because a service's program exited under its dev command (probes.rs),
    /// what to say of it instead of the failure.
    fn program_exited_only(&self, _failed: &Value) -> Option<Value> {
        None
    }
    /// The check of a `/run` with `check: true` (promotion, the record, the probes, recording the result). `None`
    /// when this daemon has no check. An `Err` is answered 500, after the host recorded it as a
    /// failed check.
    async fn check(&self, _asked: CheckAsked) -> Option<Result<CheckDone>> {
        None
    }
    /// What the router saw answered 5xx since the live generation went live.
    async fn seen(&self) -> Option<Value> {
        None
    }
    /// `lastLive`.
    fn last_live(&self) -> Option<Value> {
        None
    }
    /// A look by its NAME; never a command.
    async fn look(&self, _name: &Value) -> Option<Value> {
        None
    }
    /// `{ ...gitFacts(), ...verifiedState() }`, the reply's `git` after a check.
    fn git_and_verified(&self) -> Map<String, Value> {
        Map::new()
    }
    /// `unchangedMs` after a check: for how long what runs has been what the check saw.
    fn unchanged_ms(&self) -> u64 {
        0
    }
}

// ---- runs on disk ----------------------------------------------------------------------------------------------

/// The directory of the run `name`.
pub fn run_dir(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join("runs").join(name)
}

/// A number as JavaScript would put it in JSON: an integer without a fraction, NaN as null.
fn number_value(n: f64) -> Value {
    if n.is_nan() || n.is_infinite() {
        Value::Null
    } else if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

#[cfg(unix)]
fn process_alive(pid: i64) -> bool {
    use nix::{sys::signal::kill, unistd::Pid};
    i32::try_from(pid).is_ok_and(|pid| pid > 0 && kill(Pid::from_raw(pid), None).is_ok())
}

#[cfg(not(unix))]
fn process_alive(_pid: i64) -> bool {
    false
}

/// What a run in the workspace keeps of the engine's environment off a machine beyond the launch base
/// (`base/launch.rs`): what a build or a test tool needs to run at all (the terminal's colours, the time zone, the
/// XDG directories, the network's proxies and certificates, Docker's address, the tool managers' homes). A token, a
/// cloud key or an agent's socket is not among them.
pub const HOST_RUN_EXTRA: &[&str] = &[
    "COLORTERM",
    "NO_COLOR",
    "TZ",
    "XDG_*",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "NVM_DIR",
    "VOLTA_HOME",
    "PNPM_HOME",
    "BUN_INSTALL",
    "DENO_DIR",
    "PYENV_ROOT",
    "VIRTUAL_ENV",
];

/// How long a run's process group is given to end after SIGTERM before SIGKILL: what the engine gives a daemon
/// told to go.
pub const HOST_RUN_GO_MS: u64 = 10_000;

/// Ends the runs in the workspace this engine started off a machine (each recorded with its process group in
/// `group`): SIGTERM to the group, up to `go_ms` for it to end, then SIGKILL. For the engine's stop and `/down`. A
/// run in a service's container, or one in a machine, has no `group` and is left as it is.
#[cfg(unix)]
pub async fn end_host_runs(state_dir: &Path, go_ms: u64) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let Ok(runs) = fs::read_dir(state_dir.join("runs")) else {
        // No run was ever started: nothing to end.
        return;
    };
    let mut groups = Vec::new();
    for run in runs.flatten() {
        let file = run.path().join("group");
        // A run that ended wrote its status: its group number is no longer its own, and is never signalled.
        if run.path().join("status").exists() {
            // Gone already is as good as removed.
            let _ = fs::remove_file(&file);
            continue;
        }
        // A run carried from another machine's disk never names a group here; nor does a record whose leader is no
        // longer the process it names.
        let carried = run.path().join("carried").exists();
        let text = fs::read_to_string(&file).unwrap_or_default();
        let group = if carried {
            None
        } else {
            tokio::task::spawn_blocking(move || group_still_ours(&text))
                .await
                .ok()
                .flatten()
        };
        let Some(group) = group else {
            // Not this engine's to end, and never to be read again.
            let _ = fs::remove_file(&file);
            continue;
        };
        let group = Pid::from_raw(group);
        // A group already gone is what was wanted.
        let _ = killpg(group, Signal::SIGTERM);
        groups.push((group, file));
    }
    let alive = |group: Pid| killpg(group, None).is_ok();
    let mut waited = 0;
    while groups.iter().any(|(group, _)| alive(*group)) && waited < go_ms {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 50;
    }
    for (group, file) in groups {
        if alive(group) {
            // As above: gone is the aim.
            let _ = killpg(group, Signal::SIGKILL);
        }
        // Ended: its record goes, so a later stop does not signal a group number the system has given another.
        let _ = fs::remove_file(file);
    }
}

#[cfg(not(unix))]
pub async fn end_host_runs(_state_dir: &Path, _go_ms: u64) {}

/// Past this size a run's output file is cut to the line saying so and the last [`OUT_KEEP`] bytes.
const OUT_CAP: u64 = 4 * 1024 * 1024;
/// What [`bound_output`] keeps of a run's output: more than a reply ever carries ([`OUTPUT_BYTES`]).
const OUT_KEEP: u64 = 1024 * 1024;
/// How often the task that waits on a run's wrapper bounds its output while it runs.
const BOUND_EVERY: Duration = Duration::from_secs(5);
/// The line a cut output file begins with.
const CUT_LINE: &str = "[railway: ";

/// Keeps a run's output file at most about [`OUT_CAP`]: once over it, the same file (the run's shell holds it open
/// and appends) is rewritten as one line, `[railway: N earlier bytes of this run's output were cut]`, then the last
/// [`OUT_KEEP`] bytes starting at a line start. The shell's next append lands after them. Bytes the run appends in
/// the instant between this read and the rewrite are lost: megabytes are being cut on purpose here.
///
/// It is called at every read of a run (a reply's, a wait's) and every [`BOUND_EVERY`] by the task that waits on the
/// run's wrapper. A run that outlives its engine in a machine is not bounded until an engine reads it again.
fn bound_output(path: &Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    if len <= OUT_CAP {
        return Ok(());
    }
    // What an earlier cut already said.
    let mut head = Vec::new();
    (&file).take(200).read_to_end(&mut head)?;
    let earlier = head
        .strip_prefix(CUT_LINE.as_bytes())
        .and_then(|rest| rest.split(|b| *b == b' ').next())
        .and_then(|n| std::str::from_utf8(n).ok()?.parse::<u64>().ok());
    let said = match (earlier, head.iter().position(|b| *b == b'\n')) {
        (Some(_), Some(end)) => end as u64 + 1,
        _ => 0,
    };
    file.seek(SeekFrom::Start(len - OUT_KEEP))?;
    let mut tail = Vec::new();
    (&file).take(OUT_KEEP).read_to_end(&mut tail)?;
    // From a line start, when one is near; a single line that long is kept as it is.
    let from = tail
        .iter()
        .take(64 * 1024)
        .position(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    let kept = tail.get(from..).unwrap_or_default();
    let cut = earlier.unwrap_or(0) + (len - said - kept.len() as u64);
    let mut rewritten =
        format!("{CUT_LINE}{cut} earlier bytes of this run's output were cut]\n").into_bytes();
    rewritten.extend_from_slice(kept);
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    // One write, so the window in which an append is lost stays as small as it can be.
    file.write_all(&rewritten)
}

/// The last `bytes` of a file, read from there: a run's output may be far larger than what a reply carries, and it is
/// read again every 50 ms while a call waits on the run.
fn tail_of(path: &Path, bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(bytes as u64)))?;
    let mut out = Vec::new();
    file.take(bytes as u64).read_to_end(&mut out)?;
    Ok(out)
}

/// What is known of a run by its files: `{ name, output, ranOn?, carried?, exitCode | running |
/// unknown }`. Unknown is "it has no result and no process", never "it did not run".
pub fn read_run(state_dir: &Path, name: &str) -> Map<String, Value> {
    let dir = run_dir(state_dir, name);
    // An output file that cannot be bounded now is bounded at the next read; the tail below is read either way.
    let _ = bound_output(&dir.join("out"));
    let output = tail_of(&dir.join("out"), OUTPUT_BYTES)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        // A run's file that is missing or unreadable is a field the run does not have.
        .unwrap_or_default();
    let ran_on = fs::read_to_string(dir.join("ranOn"))
        .ok()
        .map(|text| js::number_text(&text))
        .filter(|n| *n != 0.0 && !n.is_nan());
    // A run of the machine this disk was copied from: readable, and never this machine's own running one.
    let carried = fs::read_to_string(dir.join("carried")).ok().map(|text| {
        let text = text.trim();
        if text.is_empty() {
            "another machine".to_string()
        } else {
            text.to_string()
        }
    });
    let mut out = Map::new();
    out.insert("name".into(), Value::String(name.to_string()));
    out.insert("output".into(), Value::String(output));
    if let Some(ran_on) = ran_on {
        out.insert("ranOn".into(), number_value(ran_on));
    }
    if let Some(carried) = &carried {
        out.insert("carried".into(), Value::String(carried.clone()));
    }
    if let Ok(status) = fs::read_to_string(dir.join("status")) {
        out.insert("exitCode".into(), number_value(js::number_text(&status)));
        return out;
    }
    let pid = fs::read_to_string(dir.join("pid"))
        .ok()
        .map(|t| js::number_text(&t))
        .filter(|n| !n.is_nan())
        .unwrap_or(0.0) as i64;
    let alive = pid != 0 && process_alive(pid);
    if alive && carried.is_none() {
        out.insert("running".into(), Value::Bool(true));
    } else {
        out.insert("unknown".into(), Value::Bool(true));
    }
    out
}

fn is_running(state_dir: &Path, name: &str) -> bool {
    read_run(state_dir, name).get("running") == Some(&Value::Bool(true))
}

/// Starts `command` detached (no stdin; it survives the daemon). `Ok(Some(error))` when the runner refuses the
/// place; `Err` when the run's files cannot be written (the route answers 500).
///
/// The wrapper runs in its own process group, which keeps it from the daemon's signals (a daemon has no terminal).
pub async fn start_run<H: RunHost + ?Sized>(
    host: &H,
    name: &str,
    command: &str,
    at: &RunWhere,
    ran_on: u64,
) -> std::io::Result<Option<String>> {
    let argv = match host.runner(at) {
        Ok(argv) => argv,
        Err(error) => return Ok(Some(error)),
    };
    let dir = run_dir(host.state_dir(), name);
    // No earlier run of this name: nothing to remove. One that cannot be removed fails the writes below.
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    // The run's files are the person's alone: what a command printed may hold anything.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(dir.join("ranOn"), ran_on.to_string())?;
    super::base::file::write_private(&dir.join("out"), "")?;
    // A run keeps the engine's whole environment only when the caller asked for it on a dedicated machine
    // (`--pass-environment` with `--dedicated-machine`, base/settings.rs); otherwise none of the engine's credentials
    // go with it. Either way its process group is recorded, so the engine's stop and `/down` end it.
    let mut cmd = super::base::launch::tokio_command("sh", HOST_RUN_EXTRA, &[]);
    cmd.arg("-c")
        .arg(WRAPPER)
        .arg("railway-run")
        .args(&argv)
        .arg(command)
        .current_dir(host.root())
        .env("RAILWAY_RUN_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    #[cfg(unix)]
    cmd.process_group(0);
    let pid = match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id().unwrap_or(0);
            // Reaped here, so an ended run is never a zombie that `kill(pid, 0)` would call running. If the daemon
            // goes first, the wrapper is reparented and reaped by init. While it waits, its output is kept bounded.
            let out = dir.join("out");
            tokio::spawn(async move {
                loop {
                    // Only reaped: the run's status is the wrapper's to write.
                    if tokio::time::timeout(BOUND_EVERY, child.wait())
                        .await
                        .is_ok()
                    {
                        break;
                    }
                    let out = out.clone();
                    // Off the async workers: a rewrite reads and writes a megabyte.
                    let _ = tokio::task::spawn_blocking(move || bound_output(&out)).await;
                }
            });
            pid
        }
        Err(_) => 0,
    };
    fs::write(dir.join("pid"), pid.to_string())?;
    // The wrapper leads its own process group: its id is the group's, which the engine's stop ends. The record also
    // names when the wrapper started, so a group number reused by another process (after a restart, or on a machine
    // a disk was copied to) is never taken for this run's.
    if pid > 0 {
        let started = tokio::task::spawn_blocking(move || leader_started(pid))
            .await
            .ok()
            .flatten();
        if let Some(started) = started {
            fs::write(dir.join("group"), group_record(pid, &started))?;
        }
    }
    Ok(None)
}

/// When process `pid` started, as `ps` says it (`lstart`, to the second, with its date), when it leads its own process
/// group: the same process says the same, and a process that took over its number after it ended says another.
/// `None`: no such process now, or it leads no group of its own.
fn leader_started(pid: u32) -> Option<String> {
    let mut ps = super::base::launch::std_command("ps", &[], &[]);
    ps.args(["-o", "pgid=,lstart=", "-p", &pid.to_string()]);
    let super::base::launch::Ended::Exited {
        status: 0, stdout, ..
    } = super::base::launch::run_within(ps, Some(Duration::from_secs(5)))
    else {
        return None;
    };
    let (group, started) = stdout.trim().split_once(char::is_whitespace)?;
    let started = started.trim();
    (group.parse::<u32>().ok() == Some(pid) && !started.is_empty()).then(|| started.to_string())
}

/// A run's `group` file: the group's number (its leader's pid) and when that leader started.
fn group_record(pid: u32, started: &str) -> String {
    format!("{pid}\n{started}\n")
}

/// The group a run's `group` file names, when it is still the one this run started: its leader still runs, leads that
/// group, and started when the record says. Anything else (a file from before this rule, a leader gone, a number
/// now another process's) is no group of this engine's.
fn group_still_ours(text: &str) -> Option<i32> {
    let mut lines = text.lines();
    let group = lines
        .next()?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|g| *g > 1)?;
    let started = lines.next()?.trim();
    (leader_started(u32::try_from(group).ok()?).as_deref() == Some(started)).then_some(group)
}

/// `until(() => !readRun(name).running, ms)` and then `readRun(name)`.
async fn settle(state_dir: &Path, name: &str, wait_ms: u64) -> Map<String, Value> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while is_running(state_dir, name) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    read_run(state_dir, name)
}

fn base36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---- the request -----------------------------------------------------------------------------------------------

/// Builds a reply object in order: `where` first, then each present field.
struct Out(Map<String, Value>);

impl Out {
    fn new<H: FilesHost + ?Sized>(host: &H) -> Self {
        let mut map = Map::new();
        map.insert("where".into(), host.where_());
        Self(map)
    }
    fn put(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.0.insert(key.into(), value.into());
        self
    }
    fn maybe(self, key: &str, value: Option<impl Into<Value>>) -> Self {
        match value {
            Some(value) => self.put(key, value),
            None => self,
        }
    }
    fn extend(mut self, rest: Map<String, Value>) -> Self {
        self.0.extend(rest);
        self
    }
}

/// `/run`'s request.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RunRequest {
    /// The command line to run (`sh -c`).
    pub command: Option<String>,
    /// The run's name, to read it by later.
    pub name: Option<String>,
    /// A name too, and the run is started only once under it.
    pub once: Option<String>,
    /// With `once`: started again all the same.
    pub rerun: bool,
    /// The check after the run.
    pub check: bool,
    /// The check even when nothing changed since the last one.
    pub again: bool,
    /// A cron service's job, run once now.
    pub job: Option<String>,
    /// An edit made first; a refused one runs nothing.
    pub edit: Option<RunEdit>,
    /// The call's limit, 1 to 3,600 s (120 when absent).
    pub timeout_sec: Option<f64>,
    /// The generation the run needs live first.
    pub needs: Option<f64>,
    /// Where it runs: the workspace (the default) or a service's container.
    #[serde(rename = "in")]
    pub at: Option<RunIn>,
    /// A service whose state the check's answer carries.
    pub look: Option<Value>,
}

/// `/run`'s `edit`: operations as `/edit` takes them.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RunEdit {
    pub operations: Vec<Value>,
}

/// `/run`'s `in`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RunIn {
    pub workspace: bool,
    pub service: Option<String>,
}

/// A text the request gives, when it is not empty.
fn nonempty(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

impl RunRequest {
    /// `name`, else `once`.
    fn named(&self) -> Option<&str> {
        nonempty(&self.name).or_else(|| nonempty(&self.once))
    }

    /// The call's limit: `timeoutSec`, held between 1 and 3,600 s.
    fn limit_ms(&self) -> u64 {
        (self
            .timeout_sec
            .unwrap_or(DEFAULT_TIMEOUT_SEC)
            .clamp(1.0, 3600.0)
            * 1000.0) as u64
    }

    fn needs(&self) -> u64 {
        self.needs.filter(|n| *n > 0.0).map_or(0, |n| n as u64)
    }

    /// `in.service`, for a command (a check runs in no service).
    fn in_service(&self, command: bool) -> Option<String> {
        if !command || self.check {
            return None;
        }
        self.at
            .as_ref()
            .and_then(|at| nonempty(&at.service))
            .map(str::to_string)
    }
}

/// The run's name: the one asked for (refused when it is not a safe id), else a fresh one.
fn run_name(named: Option<&str>) -> Option<String> {
    match named {
        Some(name) => safe_id(name),
        None => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            Some(format!(
                "run-{}-{}",
                base36(now),
                RUN_COUNTER.fetch_add(1, Ordering::SeqCst) + 1
            ))
        }
    }
}

/// The edit a run asked to make first. A refused edit runs nothing (`Break` with the reply): the command would run
/// on code the caller did not mean.
async fn edit_first<H: RunHost + ?Sized>(
    host: &H,
    asked: &RunRequest,
) -> Result<ControlFlow<Map<String, Value>, Option<Map<String, Value>>>> {
    let Some(edit) = &asked.edit else {
        return Ok(ControlFlow::Continue(None));
    };
    let edited = files::edit_ops(host, &edit.operations).await?;
    if edited.get("ok") != Some(&Value::Bool(true)) {
        return Ok(ControlFlow::Break(
            Out::new(host)
                .put("edit", Value::Object(edited))
                .put("output", "")
                .0,
        ));
    }
    Ok(ControlFlow::Continue(Some(edited)))
}

/// `/run` for any host: its request read (a field of the wrong type is a 400), then [`run_with`].
pub async fn run_route<H: RunHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    match files::request::<RunRequest>(host.where_(), body) {
        Ok(asked) => Ok(Reply::ok(Value::Object(run_with(host, &asked).await?))),
        Err(refused) => Ok(refused),
    }
}

/// The reply body of `/run`, for any host. The 503 while the caller's bring-up is awaited,
/// the seal gate and the in-flight counts are the router's; `check: true` goes to checks.rs.
pub async fn run_with<H: RunHost + ?Sized>(
    host: &H,
    asked: &RunRequest,
) -> Result<Map<String, Value>> {
    let state_dir = host.state_dir().to_path_buf();
    let named = asked.named();
    let Some(name) = run_name(named) else {
        return Ok(Out::new(host)
            .put("output", "")
            .put(
                "error",
                "a run's name is letters, digits, dot, dash, underscore and colon",
            )
            .0);
    };
    let limit_ms = asked.limit_ms();
    let command = nonempty(&asked.command).map(str::to_string);
    let check_asked = asked.check;
    let exists = run_dir(&state_dir, &name).exists();

    // Asked for by name with no command: how that run stands now (waiting up to the call's limit for it to end).
    if command.is_none() && named.is_some() && exists {
        let wait = if asked.timeout_sec.is_some_and(|t| t != 0.0) {
            limit_ms
        } else {
            0
        };
        return Ok(Out::new(host)
            .extend(settle(&state_dir, &name, wait).await)
            .0);
    }
    // A command marked `once` that was already started is reported, not started again.
    if nonempty(&asked.once).is_some() && !asked.rerun && exists {
        return Ok(Out::new(host)
            .extend(settle(&state_dir, &name, 0).await)
            .put("recorded", true)
            .0);
    }
    let edit = match edit_first(host, asked).await? {
        ControlFlow::Break(reply) => return Ok(reply),
        ControlFlow::Continue(edit) => edit,
    };
    let edit_generation = edit
        .as_ref()
        .and_then(|e| e.get("generation"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let passed = host
        .barrier(asked.needs().max(edit_generation), BARRIER_MS)
        .await;

    if let Some(job) = nonempty(&asked.job) {
        return Ok(run_job_once(
            host,
            job,
            command.is_some() || check_asked,
            &passed,
            limit_ms,
            &edit,
        )
        .await);
    }
    let in_service = asked.in_service(command.is_some());
    let state = match &in_service {
        Some(service) => host.service_running(service).await,
        None => None,
    };
    if let (Some(service), Some(state)) = (&in_service, &state)
        && let Some(reply) = not_running(host, service, state, &passed, &edit)
    {
        return Ok(reply);
    }
    let (beside, program_exited) =
        match ran_beside_failure(host, &passed, command.is_some(), check_asked, &edit) {
            ControlFlow::Break(reply) => return Ok(reply),
            ControlFlow::Continue(beside) => beside,
        };
    if passed.timed_out {
        return Ok(Out::new(host)
            .maybe("edit", edit_value(&edit))
            .put("output", "")
            .put("error", "the build of this generation is still running")
            .0);
    }
    let ran_on = host.applied();
    let mut result: Option<Map<String, Value>> = None;
    if let Some(command) = &command {
        let at = where_to_run(asked, &in_service, state.as_ref());
        if let Some(error) = start_run(host, &name, command, &at, ran_on).await? {
            return Ok(Out::new(host)
                .maybe("edit", edit_value(&edit))
                .put("exitCode", 127)
                .put("output", error)
                .put("ranOn", ran_on)
                .0);
        }
        // It outlives the call's limit: reported as running, with the name to read it by later.
        result = Some(settle(&state_dir, &name, limit_ms).await);
    }
    let ran = Ran {
        result,
        ran_on,
        command: command.is_some(),
        beside,
        program_exited,
        edit,
    };
    after_the_run(host, asked, &passed, ran).await
}

/// What a `/run` did before its check: what is said with it in the reply.
struct Ran {
    /// The command's run, as read when the call's limit ended.
    result: Option<Map<String, Value>>,
    ran_on: u64,
    command: bool,
    beside: Option<Value>,
    program_exited: Option<Value>,
    edit: Option<Map<String, Value>>,
}

/// A command can write files: flushed again, and said so; then the check when one was asked, and the reply.
async fn after_the_run<H: RunHost + ?Sized>(
    host: &H,
    asked: &RunRequest,
    passed: &Barrier,
    ran: Ran,
) -> Result<Map<String, Value>> {
    let check_asked = asked.check;
    let after = host.flush().await;
    let still_running = ran
        .result
        .as_ref()
        .is_some_and(|r| r.get("running") == Some(&Value::Bool(true)));
    let mut checked: Option<CheckDone> = None;
    if check_asked && !still_running {
        match host
            .check(CheckAsked {
                after,
                again: asked.again,
                command: ran.command,
                program_exited: ran.program_exited,
            })
            .await
        {
            None => {}
            Some(Err(error)) => return Err(error),
            Some(Ok(done)) => checked = Some(done),
        }
    }
    let seen = host.seen().await;
    let look = match &asked.look {
        Some(name) if check_asked && !still_running => host.look(name).await,
        _ => None,
    };
    let git = checked
        .as_ref()
        .map(|_| Value::Object(host.git_and_verified()));
    let unchanged_ms = checked.as_ref().map(|_| host.unchanged_ms());
    let (check, promotion, check_ms) = match checked {
        Some(done) => (Some(done.check), done.promotion, done.check_ms),
        None => (None, None, None),
    };
    let mut out = Out::new(host)
        .maybe("look", look)
        .maybe("git", git)
        .maybe("unchangedMs", unchanged_ms)
        .maybe("checkMs", check_ms)
        .maybe("ranBesideFailure", ran.beside);
    out = match ran.result {
        Some(result) => out.extend(result),
        None => out.put("output", ""),
    };
    Ok(out
        .put("ranOn", ran.ran_on)
        .maybe("changedTo", (after > passed.generation).then_some(after))
        .maybe("edit", edit_value(&ran.edit))
        .maybe("check", check)
        .maybe("promotion", promotion)
        .maybe("lastLive", host.last_live())
        .maybe("seen", seen)
        .0)
}

fn edit_value(edit: &Option<Map<String, Value>>) -> Option<Value> {
    edit.clone().map(Value::Object)
}

/// A cron service's job, run once on demand: its own start command in its own container, to its end.
async fn run_job_once<H: RunHost + ?Sized>(
    host: &H,
    job: &str,
    with_more: bool,
    passed: &Barrier,
    limit_ms: u64,
    edit: &Option<Map<String, Value>>,
) -> Map<String, Value> {
    if with_more {
        return Out::new(host).put("output", "").put("error", "a job is run alone: `job` names a cron service, and no command or check goes with it").0;
    }
    if let Some(failed) = &passed.build_failed {
        return Out::new(host)
            .maybe("edit", edit_value(edit))
            .put("output", "")
            .put("buildFailed", failed.clone())
            .0;
    }
    if passed.timed_out {
        return Out::new(host)
            .maybe("edit", edit_value(edit))
            .put("output", "")
            .put("error", "the build of this generation is still running")
            .0;
    }
    let ran = match host.run_job(job, limit_ms).await {
        None => {
            return Out::new(host)
                .put("output", "")
                .put("error", "this daemon cannot run a cron service")
                .0;
        }
        Some(Err(not)) => {
            return Out::new(host)
                .maybe("edit", edit_value(edit))
                .put("output", "")
                .put("error", not)
                .0;
        }
        Some(Ok(ran)) => ran,
    };
    let mut said = Map::new();
    said.insert("service".into(), json!(job));
    said.insert("schedule".into(), json!(ran.schedule));
    said.insert("ms".into(), json!(ran.ms));
    if let Some(waited_ms) = ran.waited_ms {
        let seconds = (waited_ms as f64 / 1000.0).round() as u64;
        said.insert("waitedMs".into(), json!(waited_ms));
        said.insert(
            "waited".into(),
            json!(if ran.scheduled_still_running {
                format!("a scheduled run of {job} was going when this was asked and had not ended after {seconds} s: the job was NOT started by this call, and that run goes on")
            } else {
                format!("a scheduled run of {job} was going when this was asked: it was waited for ({seconds} s), and the job was then run once more; this result is that run's")
            }),
        );
    }
    if ran.scheduled_still_running {
        said.insert("scheduledStillRunning".into(), json!(true));
    }
    Out::new(host)
        .maybe("edit", edit_value(edit))
        .maybe("exitCode", ran.exit_code)
        .maybe("running", ran.running.then_some(true))
        .put("output", ran.output)
        .put("ranOn", host.applied())
        .put("job", Value::Object(said))
        .0
}

/// A command asked in a service none of whose containers runs: nothing is run, and what would run it is said.
fn not_running<H: RunHost + ?Sized>(
    host: &H,
    service: &str,
    state: &ServiceRunning,
    passed: &Barrier,
    edit: &Option<Map<String, Value>>,
) -> Option<Map<String, Value>> {
    if state.running {
        return None;
    }
    if let Some(cron) = &state.cron {
        // A cron service between runs: no container of it is ever running then. What does run it is named.
        let said = format!(
            "Nothing was run: {service} is a cron service ({cron}) and is not running between runs, so there is no container of it to run a command in. To run its job once now, ask for the job itself: /run with {{\"job\":\"{service}\"}} runs its start command once and returns its exit status and output. A command of your own runs in a service that is running, or in the workspace."
        );
        return Some(
            Out::new(host)
                .maybe("edit", edit_value(edit))
                .put("output", "")
                .put(
                    "notRunning",
                    json!({ "service": service, "said": said, "job": service }),
                )
                .0,
        );
    }
    let failed = passed.build_failed.clone();
    let failure = failed.as_ref().map(|f| {
        let service = f
            .get("service")
            .filter(|v| js::truthy(Some(v)))
            .map(|s| format!(" in {}", js::string(Some(s))))
            .unwrap_or_default();
        format!(
            ", and generation {} failed{service}",
            js::string(f.get("generation"))
        )
    });
    let why = state
        .why
        .as_ref()
        .filter(|w| !w.is_empty())
        .map(|w| format!(" ({w})"))
        .unwrap_or_default();
    let said = format!(
        "Nothing was run: no container of {service} is running{why}{}. Its containers are started by the next edit to the service's own files (its dev server does not answer, so they are restarted) or by the next apply (railway stack up bringing it up, or an edit that is built). Its last output is in its logs. A command in a service that is running, or in the workspace, still runs.",
        failure.unwrap_or_default()
    );
    Some(
        Out::new(host)
            .maybe("edit", edit_value(edit))
            .put("output", "")
            .maybe("buildFailed", failed)
            .put("notRunning", json!({ "service": service, "said": said }))
            .0,
    )
}

/// A failed generation does not refuse a command: it runs against what was running before, said first (the first
/// of the pair). Refused only: a check, and a command in a service that is itself not running (`not_running`). A
/// check of a program that exited under its watcher goes on, with that failure (the second of the pair).
#[allow(clippy::type_complexity)]
fn ran_beside_failure<H: RunHost + ?Sized>(
    host: &H,
    passed: &Barrier,
    command: bool,
    check_asked: bool,
    edit: &Option<Map<String, Value>>,
) -> ControlFlow<Map<String, Value>, (Option<Value>, Option<Value>)> {
    let Some(failed) = &passed.build_failed else {
        return ControlFlow::Continue((None, None));
    };
    let program_exited = if check_asked && !command {
        host.program_exited_only(failed)
    } else {
        None
    };
    if program_exited.is_some() {
        return ControlFlow::Continue((None, program_exited));
    }
    if !command || check_asked {
        return ControlFlow::Break(
            Out::new(host)
                .maybe("edit", edit_value(edit))
                .put("output", "")
                .put("buildFailed", failed.clone())
                .0,
        );
    }
    let generation = js::string(failed.get("generation"));
    let service = failed
        .get("service")
        .filter(|v| js::truthy(Some(v)))
        .cloned();
    let in_text = service
        .as_ref()
        .map(|s| format!(" in {}", js::string(Some(s))))
        .unwrap_or_default();
    let mut said = Map::new();
    said.insert(
        "generation".into(),
        failed.get("generation").cloned().unwrap_or(Value::Null),
    );
    if let Some(service) = service {
        said.insert("service".into(), service);
    }
    said.insert(
        "lines".into(),
        failed.get("lines").cloned().unwrap_or(json!([])),
    );
    said.insert("said".into(), json!(format!("Generation {generation} failed{in_text}: this command ran against what was running before the failed edit (generation {}).", host.applied())));
    ControlFlow::Continue((Some(Value::Object(said)), None))
}

/// Where the command runs: the service's running container, else as `in` asks, else the workspace.
fn where_to_run(
    asked: &RunRequest,
    in_service: &Option<String>,
    state: Option<&ServiceRunning>,
) -> RunWhere {
    if let (Some(service), Some(container)) = (in_service, state.and_then(|s| s.container.clone()))
    {
        return RunWhere {
            workspace: false,
            service: Some(service.clone()),
            container: Some(container),
        };
    }
    match &asked.at {
        Some(at) => RunWhere {
            workspace: at.workspace,
            service: nonempty(&at.service).map(str::to_string),
            container: None,
        },
        None => RunWhere {
            workspace: true,
            service: None,
            container: None,
        },
    }
}

// ---- /run in a service: Docker over the plan in use ------------------------------------------------------------

fn service_of<'a>(plan: &'a LocalPlan, asked: &str) -> Option<&'a compose::plan::LocalService> {
    plan.services
        .iter()
        .find(|service| service.name == asked || service.key == asked)
}

/// The argv a run starts: `sh -c` in the workspace, or `docker exec <container> sh -c` in a service of the slice
/// (its first replica unless a container is named). Without an applied plan, a service is refused.
pub fn docker_runner(
    docker: &Docker,
    applied: &AppliedPlan,
    at: &RunWhere,
) -> Result<Vec<String>, String> {
    let Some(asked) = &at.service else {
        return Ok(vec!["sh".into(), "-c".into()]);
    };
    let Some(plan) = applied.plan() else {
        return Err(format!("no way to run in {asked} from here"));
    };
    let Some(service) = service_of(&plan, asked) else {
        return Err(format!("no service named {asked} in this slice"));
    };
    let container = at
        .container
        .clone()
        .unwrap_or_else(|| compose::container_name(&plan, &service.key, 1));
    Ok(vec![
        docker.program.clone(),
        "exec".into(),
        container,
        "sh".into(),
        "-c".into(),
    ])
}

/// `localeCompare(b, undefined, { numeric: true })` for container names: digit runs compare as numbers.
fn numeric_order(a: &str, b: &str) -> Cmp {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Cmp::Equal,
            (None, Some(_)) => return Cmp::Less,
            (Some(_), None) => return Cmp::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        it.next();
                    }
                    digits.trim_start_matches('0').to_string()
                };
                let (m, n) = (take(&mut a), take(&mut b));
                let order = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if order != Cmp::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != Cmp::Equal {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Docker's word on the service's containers; a command runs in the
/// first replica by name that is running. `None` for a service the slice does not have (or no plan).
pub async fn docker_service_running(
    docker: &Docker,
    applied: &AppliedPlan,
    asked: &str,
) -> Option<ServiceRunning> {
    let plan = applied.plan()?;
    let service = service_of(&plan, asked)?;
    // A listing that failed (asked once more) is not "it has no container": the command is run in the first replica
    // by name, and Docker's own answer says whether it runs.
    let Some(rows) = docker::containers_listed_again(&docker.run, &plan.slug).await else {
        return Some(ServiceRunning {
            running: true,
            ..ServiceRunning::default()
        });
    };
    let mut rows: Vec<docker::Container> = rows
        .into_iter()
        .filter(|row| row.service == service.key)
        .collect();
    rows.sort_by(|a, b| numeric_order(&a.name, &b.name));
    if rows.is_empty() {
        return Some(ServiceRunning {
            running: false,
            cron: service.cron.clone(),
            why: Some("it has no container".into()),
            container: None,
        });
    }
    if let Some(up) = rows.iter().find(|row| row.state == "running") {
        return Some(ServiceRunning {
            running: true,
            container: Some(up.name.clone()),
            ..ServiceRunning::default()
        });
    }
    let why = rows
        .iter()
        .map(|row| {
            format!(
                "{} is {}{}",
                row.name,
                row.state,
                if row.state == "exited" {
                    format!(", exit {}", row.exit_code)
                } else {
                    String::new()
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(ServiceRunning {
        running: false,
        cron: service.cron.clone(),
        why: Some(why),
        container: None,
    })
}

/// `<docker> start -a` of the job's container, followed to its end or to `limit`.
/// Its stdout and stderr go into one output in the order they arrive, each chunk decoded as it comes, the last
/// 64,000 UTF-16 units kept. At the limit only the follower is ended (the job goes on in its container) and what it
/// printed so far is the output, with `running`. `program` is the Docker CLI (`Docker::program`; a test's script).
async fn start_job(program: &str, container: &str, limit_ms: u64) -> docker::JobRan {
    use tokio::io::AsyncReadExt;
    let began = std::time::Instant::now();
    let ms = |began: std::time::Instant| began.elapsed().as_millis() as u64;
    let child = docker::exec::stream(program, &["start", "-a", container])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            return docker::JobRan {
                exit_code: Some(127),
                output: format!("{container} could not be started: {error}"),
                ms: ms(began),
                ..docker::JobRan::default()
            };
        }
    };
    let output: Arc<std::sync::Mutex<String>> = Arc::default();
    // `take`: `output = (output + chunk.toString("utf8")).slice(-64_000)`.
    fn take(output: &std::sync::Mutex<String>, chunk: &[u8]) {
        let mut kept = output.lock_anyway();
        kept.push_str(&String::from_utf8_lossy(chunk));
        let units: Vec<u16> = kept.encode_utf16().collect();
        if units.len() > 64_000 {
            *kept = String::from_utf16_lossy(&units[units.len() - 64_000..]);
        }
    }
    fn follow<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
        stream: Option<R>,
        output: Arc<std::sync::Mutex<String>>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let Some(mut stream) = stream else { return };
            let mut buffer = vec![0u8; 16 * 1024];
            while let Ok(read) = stream.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                take(&output, &buffer[..read]);
            }
        })
    }
    let readers = [
        follow(child.stdout.take(), output.clone()),
        follow(child.stderr.take(), output.clone()),
    ];
    let said = |output: &Arc<std::sync::Mutex<String>>| output.lock_anyway().clone();
    match tokio::time::timeout(Duration::from_millis(limit_ms), child.wait()).await {
        Ok(status) => {
            // `close`: after the process has ended and its streams have closed.
            for reader in readers {
                let _ = reader.await;
            }
            let exit_code = status.ok().and_then(|status| status.code()).unwrap_or(1);
            docker::JobRan {
                exit_code: Some(exit_code),
                output: said(&output),
                ms: ms(began),
                ..docker::JobRan::default()
            }
        }
        Err(_) => {
            // Only the follower is ended: the job goes on in its container.
            let _ = child.start_kill();
            for reader in &readers {
                reader.abort();
            }
            docker::JobRan {
                running: Some(true),
                output: said(&output),
                ms: ms(began),
                ..docker::JobRan::default()
            }
        }
    }
}

/// Runs a cron service's job once, behind this machine's network guard (stack/guard.rs, installed at start and by
/// each apply).
pub async fn docker_run_job(
    docker: &Docker,
    applied: &AppliedPlan,
    guard: &GuardCheck,
    asked: &str,
    timeout_ms: u64,
) -> Option<Result<JobRan, String>> {
    let plan = applied.plan()?;
    let Some(service) = service_of(&plan, asked) else {
        return Some(Err(format!("no service is named \"{asked}\"")));
    };
    let Some(schedule) = service.cron.clone() else {
        return Some(Err(format!(
            "{} is not a cron service: it runs all the time, and a command is run in it with `in: {{ service }}`",
            service.name
        )));
    };
    // Started behind this machine's guard, as every container found on the disk is.
    if let Err(why) = guard.gate() {
        return Some(Err(format!("{} was not started: {why}", service.name)));
    }
    let container = compose::container_name(&plan, &service.key, 1);
    let running = || {
        let (run, container) = (docker.run.clone(), container.clone());
        async move {
            run(vec![
                "inspect".into(),
                "--format".into(),
                "{{.State.Running}}".into(),
                container,
            ])
            .await
            .stdout
            .trim()
                == "true"
        }
    };
    let program = docker.program.clone();
    let start = |limit: u64| {
        let (program, container) = (program.clone(), container.clone());
        async move { start_job(&program, &container, limit).await }
    };
    let ran = docker::job_after_scheduled_run(timeout_ms, running, start).await;
    Some(Ok(JobRan {
        exit_code: ran.exit_code.map(i64::from),
        output: ran.output,
        schedule,
        ms: ran.ms,
        running: ran.running == Some(true),
        waited_ms: ran.waited_ms,
        scheduled_still_running: ran.scheduled_still_running == Some(true),
    }))
}

// ---- the barrier and /wait -------------------------------------------------------------------------------------

/// What the barrier reads of the daemon's build state. The builds themselves are another package's; this is how they are asked.
#[async_trait]
pub trait BarrierHost: Send + Sync {
    /// `Workspace.flush`.
    async fn flush_generation(&self) -> u64;
    /// `wanted = max(wanted, generation); pump()`: a build of at least this generation is wanted.
    fn want(&self, _generation: u64) {}
    /// The newest generation that is live.
    fn applied_generation(&self) -> u64;
    /// After a seal the services are down until their start has ended.
    fn down(&self) -> bool {
        false
    }
    /// The newest failure: `(generation, { generation, service?, lines })`.
    fn failure(&self) -> Option<(u64, Value)>;
    /// A build is running.
    fn building(&self) -> bool;
    /// Waits for a change of the above, at most `at_most`. The default polls.
    async fn changed(&self, at_most: Duration) {
        tokio::time::sleep(at_most.min(Duration::from_millis(50))).await;
    }
}

/// Resolves when what runs is at least the generation current after a flush (or
/// `needs`), or when that generation's build failed, which is returned and never papered over with an older
/// result; or at the bound, `timedOut`.
pub async fn barrier<B: BarrierHost + ?Sized>(state: &B, needs: u64, timeout_ms: u64) -> Barrier {
    let generation = state.flush_generation().await.max(needs);
    state.want(generation);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let applied = state.applied_generation();
        if applied >= generation && !state.down() {
            return Barrier {
                generation,
                applied,
                ..Barrier::default()
            };
        }
        if let Some((failed, said)) = state.failure()
            && failed >= generation
            && !state.building()
        {
            return Barrier {
                generation,
                applied,
                build_failed: Some(said),
                ..Barrier::default()
            };
        }
        let now = Instant::now();
        if now >= deadline {
            return Barrier {
                generation,
                applied,
                timed_out: true,
                ..Barrier::default()
            };
        }
        state
            .changed((deadline - now).min(Duration::from_millis(1000)))
            .await;
    }
}

/// The barrier's answer as the reply spreads it: `{ generation, applied, buildFailed?, timedOut? }`.
pub fn barrier_fields(passed: &Barrier) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("generation".into(), json!(passed.generation));
    out.insert("applied".into(), json!(passed.applied));
    if let Some(failed) = &passed.build_failed {
        out.insert("buildFailed".into(), failed.clone());
    }
    if passed.timed_out {
        out.insert("timedOut".into(), json!(true));
    }
    out
}

/// `/wait`'s request.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WaitRequest {
    /// The generation to wait for (the current one when absent).
    pub needs: Option<f64>,
    /// The bound (900 s when absent or 0).
    pub timeout_sec: Option<f64>,
}

/// `/wait`: `{ needs?, timeoutSec? }` → `{ where, generation, applied, buildFailed?, timedOut?,
/// lastLive?, seen? }`. The bound is `timeoutSec` (default 900 s). The 503 while the caller's bring-up is awaited
/// is the router's.
pub async fn wait_with<H: RunHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    let asked: WaitRequest = match files::request(host.where_(), body) {
        Ok(asked) => asked,
        Err(refused) => return Ok(refused),
    };
    let needs = asked.needs.filter(|n| *n > 0.0).map_or(0, |n| n as u64);
    // Absent or 0: the default bound.
    let timeout_sec = asked.timeout_sec.filter(|t| *t != 0.0).unwrap_or(900.0);
    let timeout_ms = (timeout_sec * 1000.0).max(0.0) as u64;
    let passed = host.barrier(needs, timeout_ms).await;
    let seen = host.seen().await;
    // How the generation waited for was made live: beside the wait's own answer.
    let last_live = if passed.build_failed.is_none() {
        host.last_live()
    } else {
        None
    };
    let out = Out::new(host)
        .extend(barrier_fields(&passed))
        .maybe("lastLive", last_live)
        .maybe("seen", seen);
    Ok(Reply::ok(Value::Object(out.0)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::commands::stack_engine::files::tests::TestHost;
    use std::sync::Mutex;

    struct Host {
        files: TestHost,
        state: PathBuf,
        build_failed: Mutex<Option<Value>>,
        services: Mutex<Vec<(String, ServiceRunning)>>,
        /// The cron job run, scripted: what it gives (`None`: this daemon cannot run a cron service), and what it was
        /// asked (service, limit).
        job: Mutex<Option<Result<JobRan, String>>>,
        jobs_asked: Mutex<Vec<(String, u64)>>,
    }

    impl Host {
        fn new(root: &Path, state: &Path) -> Self {
            Self {
                files: TestHost::new(root),
                state: state.to_path_buf(),
                build_failed: Mutex::new(None),
                services: Mutex::new(Vec::new()),
                job: Mutex::new(None),
                jobs_asked: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl FilesHost for Host {
        fn root(&self) -> &Path {
            self.files.root()
        }
        fn where_(&self) -> Value {
            self.files.where_()
        }
        async fn flush(&self) -> u64 {
            self.files.flush().await
        }
        async fn count(&self) -> u64 {
            self.files.count().await
        }
    }

    #[async_trait]
    impl RunHost for Host {
        fn state_dir(&self) -> &Path {
            &self.state
        }
        fn applied(&self) -> u64 {
            self.files.generation.load(Ordering::SeqCst)
        }
        async fn barrier(&self, _needs: u64, _timeout_ms: u64) -> Barrier {
            let generation = self.flush().await;
            Barrier {
                generation,
                applied: generation,
                build_failed: self.build_failed.lock().unwrap().clone(),
                timed_out: false,
            }
        }
        fn runner(&self, at: &RunWhere) -> Result<Vec<String>, String> {
            match &at.service {
                // Stands in for `docker exec <container> sh -c`: says where it ran.
                Some(_) => Ok(vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "echo in {}; sh -c \"$0\"",
                        at.container.clone().unwrap_or_default()
                    ),
                ]),
                None => Ok(vec!["sh".into(), "-c".into()]),
            }
        }
        async fn service_running(&self, service: &str) -> Option<ServiceRunning> {
            self.services
                .lock()
                .unwrap()
                .iter()
                .find(|(name, _)| name == service)
                .map(|(_, s)| s.clone())
        }
        async fn run_job(&self, service: &str, timeout_ms: u64) -> Option<Result<JobRan, String>> {
            let given = self.job.lock().unwrap().clone()?;
            self.jobs_asked
                .lock()
                .unwrap()
                .push((service.to_string(), timeout_ms));
            Some(given)
        }
    }

    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let base_path = fs::canonicalize(base.path()).unwrap();
        let root = base_path.join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "node_modules\ndist\n").unwrap();
        for index in 0..20 {
            fs::write(
                root.join("src").join(format!("f{index}.ts")),
                format!("export const v{index} = 0;\n"),
            )
            .unwrap();
        }
        let state = base_path.join("state");
        fs::create_dir_all(&state).unwrap();
        (base, root, state)
    }

    async fn ask(host: &Host, body: Value) -> Value {
        run_route(host, &body).await.unwrap().body
    }

    // A run that outlives the call's limit is reported as running, with a name, and read later by that name; it holds
    // no stdin and outlives the daemon.
    #[tokio::test]
    async fn a_long_run_is_read_later_by_name() {
        let (_tmp, root, state) = scratch();
        let first_host = Host::new(&root, &state);
        let release = state.join("release-slow-one");
        let command = format!(
            "echo started; while [ ! -f '{}' ]; do sleep 0.1; done; echo finished; exit 7",
            release.display()
        );
        let first = ask(
            &first_host,
            json!({ "command": command, "name": "slow-one", "timeoutSec": 1 }),
        )
        .await;
        assert_eq!(
            (
                first.get("running"),
                first["name"].clone(),
                first.get("exitCode")
            ),
            (Some(&json!(true)), json!("slow-one"), None)
        );
        // The daemon is replaced while the command runs.
        drop(first_host);
        let second = Host::new(&root, &state);
        let mut still = ask(&second, json!({ "name": "slow-one" })).await;
        for _ in 0..300 {
            if still["output"] == json!("started\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            still = ask(&second, json!({ "name": "slow-one" })).await;
        }
        assert_eq!(
            (still.get("running"), still["output"].clone()),
            (Some(&json!(true)), json!("started\n"))
        );
        fs::write(&release, "").unwrap();
        let done = ask(&second, json!({ "name": "slow-one", "timeoutSec": 60 })).await;
        assert_eq!(
            (
                done.get("running"),
                done["exitCode"].clone(),
                done["output"].clone(),
                done["ranOn"].clone()
            ),
            (
                None,
                json!(7),
                json!("started\nfinished\n"),
                first["ranOn"].clone()
            )
        );
        // A command reads nothing from stdin: one that tries gets end-of-file.
        let stdin = ask(&second, json!({ "command": "cat; echo eof-seen" })).await;
        assert_eq!(
            (stdin["output"].clone(), stdin["exitCode"].clone()),
            (json!("eof-seen\n"), json!(0))
        );
        assert!(stdin["name"].as_str().unwrap().starts_with("run-"));
        for file in ["out", "pid", "status", "ranOn"] {
            assert!(run_dir(&state, "slow-one").join(file).exists(), "{file}");
        }
    }

    // Once: a command already started is never started again: its result if it finished, running if it runs, unknown
    // if the machine lost it.
    #[tokio::test]
    async fn once_is_never_started_again() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        let first = ask(
            &host,
            json!({ "command": "echo x >> counter.txt; cat counter.txt", "once": "migrate-9" }),
        )
        .await;
        let again = ask(
            &host,
            json!({ "command": "echo x >> counter.txt; cat counter.txt", "once": "migrate-9" }),
        )
        .await;
        assert_eq!(
            (
                first["output"].clone(),
                first.get("recorded"),
                again["output"].clone(),
                again["exitCode"].clone(),
                again.get("recorded"),
                fs::read_to_string(root.join("counter.txt")).unwrap()
            ),
            (
                json!("x\n"),
                None,
                json!("x\n"),
                json!(0),
                Some(&json!(true)),
                "x\n".to_string()
            )
        );
        // Started, and the machine went down before it ended: a claim, no result and no process.
        let dir = state.join("runs/migrate-10");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("out"), "applying 0007_add_column...\n").unwrap();
        fs::write(dir.join("pid"), "999999").unwrap();
        let lost = ask(
            &host,
            json!({ "command": "echo must-not-run >> counter.txt", "once": "migrate-10" }),
        )
        .await;
        assert_eq!(
            (
                lost.get("unknown"),
                lost.get("recorded"),
                lost.get("exitCode"),
                lost["output"].clone()
            ),
            (
                Some(&json!(true)),
                Some(&json!(true)),
                None,
                json!("applying 0007_add_column...\n")
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("counter.txt")).unwrap(),
            "x\n",
            "it was not run a second time"
        );
        // Only an explicit rerun starts it again.
        let rerun = ask(&host, json!({ "command": "echo y >> counter.txt; cat counter.txt", "once": "migrate-10", "rerun": true })).await;
        assert_eq!(
            (rerun["output"].clone(), rerun.get("recorded")),
            (json!("x\ny\n"), None)
        );
    }

    // A run that writes a file reports a new generation; one that does not, does not.
    #[tokio::test]
    async fn a_run_that_writes_reports_a_new_generation() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        let quiet = ask(&host, json!({ "command": "true" })).await;
        assert_eq!(
            (quiet["exitCode"].clone(), quiet.get("changedTo")),
            (json!(0), None)
        );
        let wrote = ask(
            &host,
            json!({ "command": "echo made > src/made-by-run.txt" }),
        )
        .await;
        assert_eq!(
            wrote["changedTo"],
            json!(wrote["ranOn"].as_u64().unwrap() + 1)
        );
        let ignored = ask(
            &host,
            json!({ "command": "mkdir -p node_modules/x && echo x > node_modules/x/i.js" }),
        )
        .await;
        assert_eq!(
            ignored.get("changedTo"),
            None,
            "a command that writes only ignored files changed nothing of the workspace"
        );
    }

    // A failed build returns the failure, and a command still runs beside it; a check, and a command in a service that
    // is not running, are refused.
    #[tokio::test]
    async fn a_failed_generation_does_not_refuse_a_command() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        let failure = json!({ "generation": 5, "service": "api", "lines": ["npm error 404", "ERROR: failed to build"] });
        *host.build_failed.lock().unwrap() = Some(failure.clone());
        let ran = ask(&host, json!({ "command": "echo still" })).await;
        assert_eq!(
            (
                ran["output"].clone(),
                ran["exitCode"].clone(),
                ran.get("buildFailed")
            ),
            (json!("still\n"), json!(0), None)
        );
        let applied = host.applied();
        assert_eq!(
            ran["ranBesideFailure"],
            json!({ "generation": 5, "service": "api", "lines": ["npm error 404", "ERROR: failed to build"], "said": format!("Generation 5 failed in api: this command ran against what was running before the failed edit (generation {applied}).") })
        );
        let check = ask(&host, json!({ "check": true })).await;
        assert_eq!(
            (check["buildFailed"].clone(), check["output"].clone()),
            (failure.clone(), json!(""))
        );
        host.services.lock().unwrap().push((
            "api".into(),
            ServiceRunning {
                running: false,
                why: Some("api-1 is exited, exit 1".into()),
                ..Default::default()
            },
        ));
        let not = ask(
            &host,
            json!({ "command": "echo nope > src/nope.txt", "in": { "service": "api" } }),
        )
        .await;
        assert_eq!(not["buildFailed"], failure);
        assert_eq!(not["notRunning"]["service"], json!("api"));
        assert!(not["notRunning"]["said"].as_str().unwrap().starts_with("Nothing was run: no container of api is running (api-1 is exited, exit 1), and generation 5 failed in api. "));
        assert!(!root.join("src/nope.txt").exists());
    }

    // A cron service is run once on demand by name (/run with `job`); a command asked in a cron service between runs is
    // refused with what does run it.
    #[tokio::test]
    async fn a_command_in_a_service() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        host.services.lock().unwrap().push((
            "nightly".into(),
            ServiceRunning {
                running: false,
                cron: Some("0 3 * * *".into()),
                ..Default::default()
            },
        ));
        host.services.lock().unwrap().push((
            "web".into(),
            ServiceRunning {
                running: true,
                container: Some("web-2".into()),
                ..Default::default()
            },
        ));
        let cron = ask(
            &host,
            json!({ "command": "date", "in": { "service": "nightly" } }),
        )
        .await;
        assert_eq!(
            (cron["notRunning"]["job"].clone(), cron["output"].clone()),
            (json!("nightly"), json!(""))
        );
        assert!(
            cron["notRunning"]["said"]
                .as_str()
                .unwrap()
                .contains("/run with {\"job\":\"nightly\"}")
        );
        let web = ask(
            &host,
            json!({ "command": "echo hi", "in": { "service": "web" } }),
        )
        .await;
        assert_eq!(
            web["output"],
            json!("in web-2\nhi\n"),
            "the command runs in the running replica"
        );
        let job = ask(&host, json!({ "job": "nightly" })).await;
        assert_eq!(job["error"], json!("this daemon cannot run a cron service"));
        let alone = ask(&host, json!({ "job": "nightly", "command": "x" })).await;
        assert_eq!(
            alone["error"],
            json!(
                "a job is run alone: `job` names a cron service, and no command or check goes with it"
            )
        );
    }

    // Run-now of a cron service with no run of it going: its exit status, its
    // output, `ranOn`, and `job` with its schedule and how long it took; nothing says it waited. The call's limit is
    // the job's.
    #[tokio::test]
    async fn run_now_of_a_cron_service() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        *host.job.lock().unwrap() = Some(Ok(JobRan {
            exit_code: Some(0),
            output: "swept 3 rows\n".into(),
            schedule: "0 3 * * *".into(),
            ms: 812,
            ..Default::default()
        }));
        let ran = ask(&host, json!({ "job": "nightly", "timeoutSec": 30 })).await;
        assert_eq!(
            (
                ran["exitCode"].clone(),
                ran["output"].clone(),
                ran.get("running"),
                ran["ranOn"].clone()
            ),
            (
                json!(0),
                json!("swept 3 rows\n"),
                None,
                ran["where"]["applied"].clone()
            ),
            "{ran}"
        );
        assert_eq!(
            ran["job"],
            json!({ "service": "nightly", "schedule": "0 3 * * *", "ms": 812 })
        );
        assert_eq!(
            *host.jobs_asked.lock().unwrap(),
            [("nightly".to_string(), 30_000)]
        );
    }

    // The daemon's routes: an edit is one generation, returned in its reply; a refused edit runs nothing.
    #[tokio::test]
    async fn a_refused_edit_runs_nothing() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        let refused = ask(&host, json!({ "command": "touch ran.txt", "edit": { "operations": [{ "op": "write", "path": "src/f0.ts", "content": "x" }] } })).await;
        assert_eq!(
            (refused["edit"]["ok"].clone(), refused["output"].clone()),
            (json!(false), json!(""))
        );
        assert!(!root.join("ran.txt").exists());
        let hash = files::hash_of(&fs::read(root.join("src/f0.ts")).unwrap());
        let edited = ask(&host, json!({ "command": "cat src/f0.ts", "edit": { "operations": [{ "op": "write", "path": "src/f0.ts", "content": "y\n", "hash": hash }] } })).await;
        assert_eq!(
            (edited["output"].clone(), edited["edit"]["ok"].clone()),
            (json!("y\n"), json!(true))
        );
        assert_eq!(edited["ranOn"], edited["edit"]["generation"]);
    }

    struct Builds {
        generation: AtomicU64,
        applied: AtomicU64,
        building: std::sync::atomic::AtomicBool,
        failure: Mutex<Option<(u64, Value)>>,
        wanted: AtomicU64,
    }

    #[async_trait]
    impl BarrierHost for Builds {
        async fn flush_generation(&self) -> u64 {
            self.generation.load(Ordering::SeqCst)
        }
        fn want(&self, generation: u64) {
            self.wanted.fetch_max(generation, Ordering::SeqCst);
        }
        fn applied_generation(&self) -> u64 {
            self.applied.load(Ordering::SeqCst)
        }
        fn failure(&self) -> Option<(u64, Value)> {
            self.failure.lock().unwrap().clone()
        }
        fn building(&self) -> bool {
            self.building.load(Ordering::SeqCst)
        }
    }

    // A run right after a change runs on a generation that is at least the change's; a failed build returns the
    // failure.
    #[tokio::test]
    async fn the_barrier() {
        let builds = std::sync::Arc::new(Builds {
            generation: AtomicU64::new(3),
            applied: AtomicU64::new(2),
            building: true.into(),
            failure: Mutex::new(None),
            wanted: AtomicU64::new(0),
        });
        // Waits until the generation current after the flush is applied, and asks for its build.
        let later = builds.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            later.applied.store(3, Ordering::SeqCst);
        });
        let passed = barrier(&*builds, 0, 5_000).await;
        assert_eq!(
            (
                passed.generation,
                passed.applied,
                passed.timed_out,
                builds.wanted.load(Ordering::SeqCst)
            ),
            (3, 3, false, 3)
        );
        // `needs` above the generation is waited for; at the bound, timedOut.
        let timed = barrier(&*builds, 4, 100).await;
        assert_eq!(
            (timed.generation, timed.timed_out, timed.build_failed),
            (4, true, None)
        );
        // A failure of this generation or a later one, nothing building: the failure is the answer.
        builds.generation.store(5, Ordering::SeqCst);
        *builds.failure.lock().unwrap() = Some((5, json!({ "generation": 5, "lines": ["x"] })));
        let still = barrier(&*builds, 0, 100).await;
        assert!(still.timed_out, "not while a build runs");
        builds.building.store(false, Ordering::SeqCst);
        let failed = barrier(&*builds, 0, 5_000).await;
        assert_eq!(barrier_fields(&failed), json!({ "generation": 5, "applied": 3, "buildFailed": { "generation": 5, "lines": ["x"] } }).as_object().unwrap().clone());
        // An older failure is never the answer for a newer generation.
        builds.generation.store(6, Ordering::SeqCst);
        let newer = barrier(&*builds, 0, 200).await;
        assert!(newer.timed_out && newer.build_failed.is_none());
    }

    // Off a machine, a run in the workspace that is still going when the engine stops is ended with it.
    #[tokio::test]
    async fn a_run_on_the_host_ends_with_the_engine() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        let at = RunWhere {
            workspace: true,
            ..RunWhere::default()
        };
        assert_eq!(
            start_run(&host, "long", "sleep 30", &at, 1).await.unwrap(),
            None
        );
        let group: i32 = fs::read_to_string(run_dir(&state, "long").join("group"))
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let alive = || nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), None).is_ok();
        assert!(alive(), "the run is going");
        end_host_runs(&state, HOST_RUN_GO_MS).await;
        assert!(!alive(), "the engine's stop ended the run's whole group");
        assert!(!run_dir(&state, "long").join("group").exists());
    }

    // The engine's stop signals only groups it started: a run carried from another machine's disk, and a record whose
    // number is now another process's (a restart, a reused number), are never signalled, and their records go.
    #[tokio::test]
    async fn a_stop_never_signals_a_group_that_is_not_its_own() {
        use std::os::unix::process::CommandExt as _;
        let (_tmp, _root, state) = scratch();
        let mut others = Vec::new();
        for (name, carried, honest) in [("carried", true, true), ("reused", false, false)] {
            let mut other = std::process::Command::new("sleep");
            other.arg("30").process_group(0);
            let other = other.spawn().unwrap();
            let pid = other.id();
            let started = leader_started(pid).expect("the stand-in leads its own group");
            let dir = run_dir(&state, name);
            fs::create_dir_all(&dir).unwrap();
            let said = if honest {
                started
            } else {
                "Mon Jan  1 00:00:00 2001".to_string()
            };
            fs::write(dir.join("group"), group_record(pid, &said)).unwrap();
            if carried {
                fs::write(dir.join("carried"), "machine-a\n").unwrap();
            }
            others.push((name, other));
        }
        end_host_runs(&state, 200).await;
        for (name, mut other) in others {
            assert!(
                other.try_wait().unwrap().is_none(),
                "{name}: a group that is not the engine's was signalled"
            );
            assert!(!run_dir(&state, name).join("group").exists(), "{name}");
            other.kill().unwrap();
            other.wait().unwrap();
        }
    }

    // No run gets the engine's whole environment unless the engine was started with `--pass-environment` on a
    // dedicated machine (none is, here), whether in the workspace or in a service; and every run's process group is
    // recorded, so the engine's stop ends it. `CARGO_MANIFEST_DIR` stands in for a credential: cargo sets it for the
    // test process and the launch base does not keep it.
    #[tokio::test]
    async fn no_run_keeps_the_engines_environment_and_every_run_is_ended_with_it() {
        let (_tmp, root, state) = scratch();
        let host = Host::new(&root, &state);
        for (name, at) in [
            (
                "here",
                RunWhere {
                    workspace: true,
                    ..RunWhere::default()
                },
            ),
            (
                "there",
                RunWhere {
                    service: Some("web".into()),
                    container: Some("web-1".into()),
                    ..RunWhere::default()
                },
            ),
        ] {
            assert_eq!(
                start_run(
                    &host,
                    name,
                    "echo \"[$CARGO_MANIFEST_DIR]\"; sleep 30",
                    &at,
                    1
                )
                .await
                .unwrap(),
                None
            );
            assert!(
                run_dir(&state, name).join("group").exists(),
                "{name}: the run's group is recorded"
            );
            let out = run_dir(&state, name).join("out");
            let began = Instant::now();
            while !fs::read_to_string(&out).unwrap_or_default().contains(']')
                && began.elapsed() < Duration::from_secs(10)
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let said = fs::read_to_string(&out).unwrap();
            assert!(said.contains("[]"), "{name}: {said}");
        }
        end_host_runs(&state, HOST_RUN_GO_MS).await;
        for name in ["here", "there"] {
            assert!(!run_dir(&state, name).join("group").exists(), "{name}");
        }
    }

    // A run's output file over the cap becomes the line saying so plus the last megabyte from a line
    // start, in the same file; the run's next append lands after it, and a second cut counts the first.
    #[test]
    fn a_runs_output_over_the_cap_is_cut_in_place() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let line = "0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijk\n";
        let lines = (OUT_CAP as usize / line.len()) + 10;
        fs::write(&out, line.repeat(lines)).unwrap();
        let mut shell = fs::OpenOptions::new().append(true).open(&out).unwrap();
        bound_output(&out).unwrap();
        shell.write_all(b"after the cut\n").unwrap();
        let text = fs::read_to_string(&out).unwrap();
        let (first, rest) = text.split_once('\n').unwrap();
        let kept = rest.len() - "after the cut\n".len();
        assert_eq!(
            kept % line.len(),
            0,
            "the kept output starts at a line start"
        );
        assert!(kept as u64 <= OUT_KEEP && kept as u64 > OUT_KEEP - line.len() as u64);
        let cut = line.len() * lines - kept;
        assert_eq!(
            first,
            format!("[railway: {cut} earlier bytes of this run's output were cut]")
        );
        assert!(rest.ends_with(&format!("{line}after the cut\n")));
        // Under the cap: untouched.
        bound_output(&out).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), text);
        // Over it again: the count adds up.
        shell.write_all(line.repeat(lines).as_bytes()).unwrap();
        bound_output(&out).unwrap();
        let total = text.len() - first.len() - 1 + line.len() * lines + cut;
        let again = fs::read_to_string(&out).unwrap();
        let (first, rest) = again.split_once('\n').unwrap();
        assert_eq!(
            first,
            format!(
                "[railway: {} earlier bytes of this run's output were cut]",
                total - rest.len()
            )
        );
    }
}
