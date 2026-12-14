//! The sandbox's lifetime: the counted session's rule, the daemon's half of it (the keep and the agent host's
//! server), and the hold over a capture.
//!
//! Routes: `/alive`, `/keep`, `/host` (answered in any lock state, before the guard), `/forks`, `/hold`, `/release`.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::names;
use super::super::types::LockState;
use super::{Lifecycle, Obj, Reply, body_obj, iso, now_ms};
use crate::commands::sandbox_daemon::base::file::write_private;

/// In the daemon's state directory: the pid of the sandbox's counted session (`ALIVE_FILE`).
pub const ALIVE_FILE: &str = "alive.pid";
/// Design 4.6: the linger is the smaller of ten minutes and half the sandbox's own idle timeout.
pub const LINGER_MAX_MS: u64 = 10 * 60_000;
/// The words with a `/keep` or `/host` while no counted session runs.
pub const NO_SESSION_WARNING: &str = "No counted session is running in this sandbox, so nothing here can keep it: it goes at its idle timeout after the last call from outside. Only a client outside can start the session (Railway's tools do with their next call); this request was recorded.";

/// `lingerMs`.
pub fn linger_ms(idle_timeout_minutes: Option<u64>) -> u64 {
    match idle_timeout_minutes {
        Some(minutes) if minutes > 0 => LINGER_MAX_MS.min(minutes * 60_000 / 2),
        _ => LINGER_MAX_MS,
    }
}

/// The idle timeout the sandbox was created with, from the seed's record beside the workspace.
pub fn seed_idle_minutes(root: &Path) -> Option<u64> {
    let read: Value =
        super::super::base::file::read_json(&names::own_in(root.parent()?, "seed.json"))?;
    let value = read.get("idleTimeoutMinutes")?.as_f64()?;
    (value > 0.0).then_some(value as u64)
}

/// The process exists AND is not a zombie (state Z).
pub fn pid_runs(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => {}
        Err(_) => return false,
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let state = stat.rfind(')').and_then(|at| stat.get(at + 2..at + 3));
        return state != Some("Z");
    }
    let mut ps = crate::commands::sandbox_daemon::base::launch::std_command("ps", &[], &[]);
    ps.args(["-o", "stat=", "-p", &pid.to_string()]);
    let state = crate::commands::sandbox_daemon::lifecycle::printed(
        crate::commands::sandbox_daemon::base::launch::run_within(
            ps,
            Some(std::time::Duration::from_secs(5)),
        ),
    )
    .map(|out| out.trim().to_string())
    .unwrap_or_default();
    !state.starts_with('Z')
}

/// What the session's pid file says: the pid, and the sandbox the session runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliveFound {
    pub pid: i64,
    pub sandbox: Option<String>,
}

pub fn read_alive(state_dir: &Path) -> Option<AliveFound> {
    let text = std::fs::read_to_string(state_dir.join(ALIVE_FILE)).ok()?;
    let mut lines = text.split('\n');
    let pid: i64 = lines.next()?.trim().parse().ok()?;
    let sandbox = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (pid > 0).then_some(AliveFound { pid, sandbox })
}

/// The file's content for a session of `sandbox`.
pub fn alive_file_text(pid: u32, sandbox: &str) -> String {
    format!("{pid}\n{sandbox}\n")
}

/// The file names a sandbox and it is not `here`: it came with a copy of the disk.
pub fn alive_carried(found: Option<&AliveFound>, here: &str) -> bool {
    found
        .and_then(|f| f.sandbox.as_deref())
        .is_some_and(|sandbox| !here.is_empty() && sandbox != here)
}

/// The counted session's process is there and runs, and the file is this sandbox's.
pub fn alive_running(state_dir: &Path, here: &str) -> bool {
    let found = read_alive(state_dir);
    found
        .as_ref()
        .is_some_and(|f| !alive_carried(Some(f), here) && pid_runs(f.pid))
}

/// What the daemon answers on `/alive` (`AliveAnswer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliveAnswer {
    pub work: Vec<String>,
    pub idle_ms: u64,
    pub linger_ms: u64,
}

/// What the session remembers between two askings (`AliveState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AliveState {
    pub last_answer_at: i64,
    pub last_start_at: i64,
}

/// One asking's outcome. Pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliveDecided {
    pub exit: Option<String>,
    pub start_daemon: bool,
    pub state: AliveState,
}

fn secs(ms: i64) -> i64 {
    (ms as f64 / 1000.0).round() as i64
}

pub fn alive_decision(
    state: AliveState,
    answer: Option<&AliveAnswer>,
    now: i64,
    fallback_linger_ms: u64,
) -> AliveDecided {
    if let Some(answer) = answer {
        let next = AliveState {
            last_answer_at: now,
            ..state
        };
        if !answer.work.is_empty() || answer.idle_ms < answer.linger_ms {
            return AliveDecided {
                exit: None,
                start_daemon: false,
                state: next,
            };
        }
        return AliveDecided {
            exit: Some(format!(
                "no work in hand for {} s (the linger is {} s)",
                secs(answer.idle_ms as i64),
                secs(answer.linger_ms as i64)
            )),
            start_daemon: false,
            state: next,
        };
    }
    if now - state.last_answer_at >= fallback_linger_ms as i64 {
        return AliveDecided {
            exit: Some(format!(
                "the daemon has not answered for {} s",
                secs(now - state.last_answer_at)
            )),
            start_daemon: false,
            state,
        };
    }
    if now - state.last_start_at >= 30_000 {
        return AliveDecided {
            exit: None,
            start_daemon: true,
            state: AliveState {
                last_start_at: now,
                ..state
            },
        };
    }
    AliveDecided {
        exit: None,
        start_daemon: false,
        state,
    }
}

impl Lifecycle {
    /// Names of the runs with no result yet whose process is alive.
    fn running_runs(&self) -> Vec<String> {
        let dir = self.opts.state_dir.join("runs");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .map(|read| {
                read.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
            .into_iter()
            .filter(|name| {
                let run = dir.join(name);
                if run.join("status").exists() || run.join("carried").exists() {
                    return false;
                }
                std::fs::read_to_string(run.join("pid"))
                    .ok()
                    .and_then(|text| text.trim().parse::<i64>().ok())
                    .is_some_and(|pid| {
                        pid > 0
                            && pid <= i64::from(i32::MAX)
                            && matches!(
                                nix::sys::signal::kill(
                                    nix::unistd::Pid::from_raw(pid as i32),
                                    None
                                ),
                                Ok(()) | Err(nix::errno::Errno::EPERM)
                            )
                    })
            })
            .collect()
    }

    /// Is there work in hand, and if not, for how long there has been none.
    pub fn work_in_hand(&self, now: i64) -> Obj {
        // The requests in hand as counted now (http.rs), not as last pulled: a /state being answered is one.
        self.pull();
        let running = self.running_runs();
        let kept = self.keep(now);
        let host = self.hooks.host_work(now);
        let linger = linger_ms(self.hooks.idle_timeout_minutes());
        let mut st = self.st();
        let mut work: Vec<String> = vec![];
        if st.answering_now > 0 || st.in_flight > 0 {
            work.push("a request is being answered".into());
        }
        if let Some(generation) = st.building {
            work.push(format!("generation {generation} is being built"));
        } else if matches!(st.lock, LockState::Open | LockState::Sealing) && Self::queued(&st) {
            work.push(format!("generation {} is waiting to be built", st.wanted));
        }
        if st.lock != st.lock_seen {
            st.lock_seen = st.lock;
            st.last_work = now;
        }
        if matches!(st.lock, LockState::Sealing | LockState::Closing) {
            work.push(format!("the workspace is {}", st.lock));
        }
        if !running.is_empty() {
            let who = if running.len() == 1 {
                "a run is".to_string()
            } else {
                format!("{} runs are", running.len())
            };
            work.push(format!(
                "{who} going ({})",
                running
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some((until, minutes)) = kept {
            work.push(format!("kept until {until} (asked for {minutes} min)"));
        }
        work.extend(host);
        if !work.is_empty() {
            st.last_work = now;
        }
        let idle = if work.is_empty() {
            (now - st.last_work).max(0)
        } else {
            0
        };
        let mut out = Obj::new();
        out.insert("work".into(), json!(work));
        out.insert("idleMs".into(), json!(idle));
        out.insert("lingerMs".into(), json!(linger));
        out
    }

    fn keep_file(&self) -> std::path::PathBuf {
        self.opts.state_dir.join("keep.json")
    }

    /// `keep`: the explicit keep in force, as `(until, minutes)`.
    pub fn keep(&self, now: i64) -> Option<(String, u64)> {
        let read: Value = super::super::base::file::read_json(&self.keep_file())?;
        let until = read.get("until")?.as_str()?.to_string();
        let minutes = read.get("minutes")?.as_u64()?;
        let at = super::super::base::clock::ms_of(&until)?;
        (at > now).then_some((until, minutes))
    }

    fn host_file(&self) -> std::path::PathBuf {
        self.opts.state_dir.join("host.json")
    }

    /// `host`: the host's server as registered, if its process is alive.
    pub fn host(&self) -> Option<Value> {
        let read: Value = super::super::base::file::read_json(&self.host_file())?;
        let pid = read.get("pid")?.as_i64()?;
        if pid_runs(pid) {
            let providers = read
                .get("providers")
                .cloned()
                .filter(Value::is_array)
                .unwrap_or(json!([]));
            return Some(json!({ "pid": pid, "providers": providers }));
        }
        self.host_was_alive(pid, now_ms());
        None
    }

    /// The last time an agent host was known registered here; the same dead one is stamped once.
    fn host_was_alive(&self, pid: i64, now: i64) {
        let file = self.opts.state_dir.join("host-last-alive.json");
        let kept: Value = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(json!({}));
        if kept.get("pid").and_then(Value::as_i64) == Some(pid)
            && kept.get("at").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
            && !pid_runs(pid)
        {
            return;
        }
        // A directory that cannot be made fails the write below.
        let _ = std::fs::create_dir_all(&self.opts.state_dir);
        // Best effort: the pid is held in memory; the file is for a successor.
        let _ = write_private(&file, format!("{}\n", json!({ "pid": pid, "at": now })));
    }

    /// Registers (pid > 0) or removes the host's server.
    pub fn set_host(&self, pid: f64, providers: &[Value]) -> Obj {
        let mut out = Obj::new();
        if let Some(was) = self
            .host()
            .and_then(|h| h.get("pid").and_then(Value::as_i64))
            && was as f64 != pid
        {
            self.host_was_alive(was, now_ms());
        }
        if pid.is_nan() || pid <= 0.0 {
            // Absent is the aim: no host is registered.
            let _ = std::fs::remove_file(self.host_file());
            return out;
        }
        let providers: Vec<String> = providers
            .iter()
            .map(|p| match p {
                Value::String(s) => s.clone(),
                Value::Null => "null".into(),
                other => other.to_string(),
            })
            .filter(|p| !p.is_empty())
            .take(20)
            .collect();
        // A directory that cannot be made fails the write below.
        let _ = std::fs::create_dir_all(&self.opts.state_dir);
        // Best effort: the host is held in memory; the file is for a successor.
        let _ = write_private(
            &self.host_file(),
            format!("{}\n", json!({ "pid": pid as i64, "providers": providers })),
        );
        if let Some(host) = self.host() {
            out.insert("host".into(), host);
        }
        out
    }

    /// What a `/keep` or `/host` says while no counted session runs.
    fn no_session(&self) -> Obj {
        let mut out = Obj::new();
        if self.hooks.session().is_some_and(|s| !s.running) {
            out.insert("session".into(), json!({ "running": false }));
            out.insert("warning".into(), json!(NO_SESSION_WARNING));
        }
        out
    }

    /// `POST /forks`: written at once when open and not held; otherwise the last one is owed.
    pub fn record_forks(&self, rows: Option<&Value>) -> Obj {
        let mut out = Obj::new();
        let Some(list) = rows.and_then(Value::as_array).filter(|r| r.len() <= 64) else {
            out.insert("written".into(), json!(false));
            out.insert("error".into(), json!("rows: an array of at most 64 forks"));
            return out;
        };
        let text = format!(
            "{}\n",
            json!({ "kind": names::kind("forks"), "rows": list })
        );
        // The bound counts UTF-16 units, as a browser's caller measures the record.
        if super::super::base::js::len16(&text) > 64 * 1024 {
            out.insert("written".into(), json!(false));
            out.insert("error".into(), json!("the record is larger than 64 KiB"));
            return out;
        }
        let lock = {
            let mut st = self.st();
            st.forks_owed = Some(text);
            st.lock
        };
        if lock != LockState::Open {
            out.insert("written".into(), json!(false));
            out.insert("queued".into(), json!(true));
            out.insert(
                "until".into(),
                json!(format!(
                    "the workspace is {lock}: written when it is open again"
                )),
            );
            return out;
        }
        if self.write_forks_owed() {
            out.insert("written".into(), json!(true));
        } else {
            out.insert("written".into(), json!(false));
            out.insert("error".into(), json!("the record could not be written"));
        }
        out
    }

    /// Writes the owed record if the disk may be written now. Read and written under one lock of
    /// the state, so no seal can begin in between.
    pub(crate) fn write_forks_owed(&self) -> bool {
        let mut st = self.st();
        let Some(text) = st
            .forks_owed
            .as_ref()
            .filter(|_| st.lock == LockState::Open)
        else {
            return false;
        };
        if write_private(&self.opts.forks_file, text).is_err() {
            return false;
        }
        st.forks_owed = None;
        true
    }
}

// ---- the counted session (`serve --durable` in a sandbox) -------------------------------------------------------

/// Beside the pid file: when and why the last session ended (`ALIVE_ENDED_FILE`).
pub const ALIVE_ENDED_FILE: &str = "alive.ended.json";

/// Often enough that the exit is within a sixth of a linger of when it was due; never more than once a second.
pub fn every_ms(fallback_linger_ms: u64) -> u64 {
    ((fallback_linger_ms as f64 / 6.0).round() as u64).clamp(1000, 15_000)
}

/// One `POST /alive` on the daemon's socket: the answer when it is a 200 that parses, else `None`. Bounded. Asked
/// through the engine's socket client, so a socket another user bound is not believed.
pub async fn ask_alive(socket: &Path) -> Option<AliveAnswer> {
    let socket = socket.to_string_lossy();
    let asking = super::ask_engine(&socket, "GET", "/v1/sandbox/alive", None, None);
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(10), asking)
        .await
        .ok()?
        .ok()?;
    if status != 200 {
        return None;
    }
    let read: Value = serde_json::from_str(&body).ok()?;
    Some(AliveAnswer {
        work: read
            .get("work")?
            .as_array()?
            .iter()
            .filter_map(|w| w.as_str().map(str::to_string))
            .collect(),
        idle_ms: read.get("idleMs")?.as_f64()?.max(0.0) as u64,
        linger_ms: read.get("lingerMs")?.as_f64()?.max(0.0) as u64,
    })
}

/// Starts the daemon detached: its own session, no stdio, so it outlives this process and is not counted.
/// Where the detached engine's own output goes (`S/engine.log`, 0600, appended; set aside as `engine.log.1` past its
/// cap): what a failed start or a failed fork prints is kept, so a caller can read it.
pub const DAEMON_LOG_FILE: &str = "engine.log";

/// Starts the daemon detached: its own SESSION (setsid), so it outlives this
/// process and the exec that started it (seen on a sandbox: only a process that left the exec's session lived),
/// and is not counted. Its stdout and stderr are appended to `S/engine.log`.
pub fn start_daemon_detached(project: &Path, args: &[String]) {
    let Some(exe) = program_path() else { return };
    start_detached_from(&exe, project, args);
}

/// The path this program was started from, as a path that runs: on Linux, once the file was replaced (the server puts
/// a new build in by `mv`), `current_exe` names it `<path> (deleted)`; the path itself now holds the new build, which is
/// the one to start.
pub fn program_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(live_path(&exe))
}

fn live_path(exe: &Path) -> std::path::PathBuf {
    let text = exe.to_string_lossy();
    match text.strip_suffix(" (deleted)") {
        Some(path) => std::path::PathBuf::from(path),
        None => exe.to_path_buf(),
    }
}

/// How large the detached daemon's log grows before it is set aside at the next start.
const DAEMON_LOG_MOST: u64 = 10 * 1024 * 1024;

/// The detached daemon's log, opened to append. `None` when it is a symbolic link (a repository could commit one that
/// points at a file of the person's, such as a shell's startup file) or cannot be opened: the daemon then starts with
/// its output going nowhere. A log over [`DAEMON_LOG_MOST`] becomes `engine.log.1` (replacing an older one) first, so
/// at most about twice that is kept.
fn open_daemon_log(log: &Path) -> Option<std::fs::File> {
    let found = std::fs::symlink_metadata(log);
    if found
        .as_ref()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return None;
    }
    if found.is_ok_and(|meta| meta.file_type().is_file() && meta.len() > DAEMON_LOG_MOST) {
        let mut aside = log.as_os_str().to_owned();
        aside.push(".1");
        // A log that cannot be set aside is appended to as before: it only grows past the cap.
        let _ = std::fs::rename(log, aside);
    }
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)
        .ok()
}

/// [`start_daemon_detached`] with the program named: a daemon whose own binary was replaced starts the new one by the
/// path it was started from (on Linux `current_exe` then names the deleted file).
pub fn start_detached_from(exe: &Path, project: &Path, args: &[String]) {
    let out = open_daemon_log(&project.join(".railway").join("local").join(DAEMON_LOG_FILE));
    let stdio = |file: &Option<std::fs::File>| {
        file.as_ref()
            .and_then(|f| f.try_clone().ok())
            .map(std::process::Stdio::from)
            .unwrap_or_else(std::process::Stdio::null)
    };
    // The engine itself, not another program: it keeps the session's whole environment (Railway's settings, Docker's,
    // the platform's), as the session that starts it has.
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env(super::DETACHED_ENV, "1")
        .env_remove("FORCE_COLOR")
        .stdin(std::process::Stdio::null())
        .stdout(stdio(&out))
        .stderr(stdio(&out));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // A group of its own: a signal to the starter's group (a terminal's Ctrl-C) does not reach the daemon. Its
        // stdin and output are files, so it needs no session of its own to be free of the terminal.
        command.process_group(0);
    }
    if let Ok(mut child) = command.spawn() {
        // Reaped in the background, so a daemon that exits leaves no zombie behind this session.
        std::thread::spawn(move || {
            // Only reaps the child; how it ended is the new daemon's to say.
            let _ = child.wait();
        });
    }
}

/// Whether `pid` is a `serve` process of this program (the session or the daemon), by its owner and its command line:
/// a process of this user whose command is [`is_serve_command`].
pub(crate) fn looks_serve(pid: i64) -> bool {
    let mut ps = crate::commands::sandbox_daemon::base::launch::std_command("ps", &[], &[]);
    ps.args(["-o", "uid=,command=", "-p", &pid.to_string()]);
    let Some(out) = crate::commands::sandbox_daemon::lifecycle::printed(
        crate::commands::sandbox_daemon::base::launch::run_within(
            ps,
            Some(std::time::Duration::from_secs(5)),
        ),
    ) else {
        return false;
    };
    let line = out.trim_start();
    let (uid, command) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    uid.parse::<u32>()
        .is_ok_and(|uid| uid == nix::unistd::getuid().as_raw())
        && is_serve_command(command, &own_program_name())
}

/// This binary's file name (`railway` when it cannot be read).
fn own_program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "railway".into())
}

/// Whether the engine recognises a running engine or counted session by its command line ([`is_serve_command`]).
///
/// Turning it on enables, wherever [`looks_serve`] is asked:
/// - a new counted session sending SIGTERM to the older session named in `alive.pid` (`counted_session`);
/// - the start's wait for another engine of this workspace to go, and the daemon lock refusing, or stopping, a live
///   holder (`identity`: `start_decision`, `take_daemon_lock`);
/// - keeping a session file whose process still runs instead of clearing it (`settle`: `clear_foreign_session`);
/// - the pre-teardown's freeze of the running engine (`teardown`).
///
/// Off until those paths have been exercised against a running engine: until then no process is ever taken for an
/// engine, and each of them acts as if none were running.
const RECOGNISE_RUNNING_ENGINE: bool = false;

/// Whether a command line is this program's `stack serve`, when the engine recognises a running engine at all
/// ([`RECOGNISE_RUNNING_ENGINE`]; the matching itself is [`matches_serve_command`]).
pub(crate) fn is_serve_command(command: &str, program: &str) -> bool {
    RECOGNISE_RUNNING_ENGINE && matches_serve_command(command, program)
}

/// Whether a command line is this program's `stack serve`: its program is this binary by file name (or `railway`), and
/// its arguments say `stack serve`. A text match anywhere is not enough: a
/// `pnpm stack serve` of the person's says it too.
fn matches_serve_command(command: &str, program: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some(first) = words.first() else {
        return false;
    };
    let name = first.rsplit('/').next().unwrap_or(first);
    (name == program || name == "railway") && words.windows(2).any(|w| w == ["stack", "serve"])
}

/// Ends when Ctrl-C comes. A handler that cannot be installed means none will come, so it then never ends: the
/// session is not told to go by an error.
async fn interrupted(ctrl_c: impl std::future::Future<Output = std::io::Result<()>>) {
    if ctrl_c.await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The counted session: the one process the platform's idle
/// reaper counts. It writes `S/alive.pid`, starts the daemon detached, asks `/alive` every `every_ms` and exits
/// when the rule says so (`alive_decision`), or when told to go, or when another session took its place. Returns
/// why it ended; the daemon and the services go on.
///
/// `args` are this process's own arguments (the daemon is started with the same ones).
pub async fn counted_session(
    state_dir: &Path,
    project: &Path,
    socket: &Path,
    args: Vec<String>,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("could not create {}", state_dir.display()))?;
    let file = state_dir.join(ALIVE_FILE);
    let here = super::super::base::sandbox::sandbox_id_for(project).unwrap_or_default();
    let me = std::process::id();
    // One session per project: an older one of THIS sandbox is told to go (a carried file's pid is another machine's).
    if let Some(older) = read_alive(state_dir)
        && older.pid != i64::from(me)
        && !alive_carried(Some(&older), &here)
        && pid_runs(older.pid)
        && looks_serve(older.pid)
        && let Ok(pid) = i32::try_from(older.pid)
    {
        // A process already gone is the aim.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    write_private(&file, alive_file_text(me, &here))
        .with_context(|| format!("could not write {}", file.display()))?;
    // Absent is the aim: this session has not ended.
    let _ = std::fs::remove_file(state_dir.join(ALIVE_ENDED_FILE));
    let mine = || read_alive(state_dir).is_some_and(|found| found.pid == i64::from(me));
    let fallback = linger_ms(seed_idle_minutes(project));
    let every = every_ms(fallback);

    let session = async {
        start_daemon_detached(project, &args);
        let mut state = AliveState {
            last_answer_at: now_ms(),
            last_start_at: now_ms(),
        };
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(every)).await;
            if !mine() {
                return "another session took its place".to_string();
            }
            let answer = ask_alive(socket).await;
            let decided = alive_decision(state, answer.as_ref(), now_ms(), fallback);
            state = decided.state;
            if let Some(why) = decided.exit {
                return why;
            }
            if decided.start_daemon {
                start_daemon_detached(project, &args);
            }
        }
    };
    let told = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut term) = signal(SignalKind::terminate()) {
                tokio::select! {
                    () = interrupted(tokio::signal::ctrl_c()) => {}
                    _ = term.recv() => {}
                }
                return;
            }
        }
        interrupted(tokio::signal::ctrl_c()).await;
    };
    let why = tokio::select! {
        why = session => why,
        () = told => "told to go".to_string(),
    };
    if mine() {
        // Absent is the aim; the ended record below says the session is over.
        let _ = std::fs::remove_file(&file);
        // Best effort: what reads it treats no record as a session that ended without a word.
        let _ = write_private(
            &state_dir.join(ALIVE_ENDED_FILE),
            format!("{}\n", json!({ "at": iso(now_ms()), "why": why })),
        );
    }
    eprintln!(
        "railway stack serve: {why}; this session ends, the daemon and the services go on until the platform takes the sandbox"
    );
    Ok(why)
}

// ---- routes --------------------------------------------------------------------------------------------------

/// `POST /alive`: `{ work, idleMs, lingerMs }`, no `where`; not itself work.
pub async fn alive_route(core: &Arc<Lifecycle>, _body: Value) -> Reply {
    Reply::ok(Value::Object(core.work_in_hand(now_ms())))
}

/// `POST /host { pid?, providers? }`: an agent host's registration.
pub async fn host_route(core: &Arc<Lifecycle>, _body: Value) -> Reply {
    // Agent hosts in a sandbox are not handled yet (hosts.rs): a registration is not kept, and none is said.
    Reply::ok(Value::Object(core.with_where(core.no_session())))
}

/// `POST /forks { rows }`: 400 when the record is not one.
pub async fn forks_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    let said = core.record_forks(body_obj(&body).get("rows"));
    let status = if said.contains_key("error") { 400 } else { 200 };
    Reply::new(status, Value::Object(core.with_where(said)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testkit::*;
    use super::super::*;

    #[test]
    pub(crate) fn a_replaced_program_is_started_by_its_path() {
        assert_eq!(
            live_path(Path::new("/usr/local/bin/railway (deleted)")),
            std::path::PathBuf::from("/usr/local/bin/railway")
        );
        assert_eq!(
            live_path(Path::new("/usr/local/bin/railway")),
            std::path::PathBuf::from("/usr/local/bin/railway")
        );
    }

    // "a pid counts as running only if it exists and is not a zombie: a zombie session is not a running session, a
    // zombie host server is not a registered host".
    #[test]
    pub(crate) fn a_zombie_is_not_running() {
        let mut live = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut dead = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        // Not reaped: it stays a zombie until waited for.
        let pid = i64::from(dead.id());
        for _ in 0..100 {
            if !pid_runs(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(pid_runs(i64::from(live.id())));
        assert!(!pid_runs(pid), "a zombie is not running");
        assert!(!pid_runs(0) && !pid_runs(-1));
        let s = scratch();
        std::fs::create_dir_all(&s.state).unwrap();
        std::fs::write(
            s.state.join("host.json"),
            format!("{{\"pid\":{pid},\"providers\":[]}}"),
        )
        .unwrap();
        let core = make(options(&s, Some("sbx")), &Arc::new(Fake::default()));
        assert!(
            core.host().is_none(),
            "a zombie host server is not a registered host"
        );
        let _ = live.kill();
        let _ = live.wait();
        let _ = dead.wait();
    }
    use super::*;

    // The rule: the linger, and each asking's outcome.
    #[test]
    pub(crate) fn w17_the_rule() {
        assert_eq!(
            [
                linger_ms(None),
                linger_ms(Some(0)),
                linger_ms(Some(10)),
                linger_ms(Some(60))
            ],
            [600_000, 600_000, 300_000, 600_000]
        );
        let state = AliveState {
            last_answer_at: 0,
            last_start_at: 0,
        };
        let answer = |work: &[&str], idle: u64| AliveAnswer {
            work: work.iter().map(|w| w.to_string()).collect(),
            idle_ms: idle,
            linger_ms: 300_000,
        };
        assert_eq!(
            alive_decision(
                state,
                Some(&answer(&["a request is being answered"], 0)),
                1000,
                300_000
            )
            .exit,
            None
        );
        assert_eq!(
            alive_decision(state, Some(&answer(&[], 299_999)), 1000, 300_000).exit,
            None
        );
        let gone = alive_decision(state, Some(&answer(&[], 300_000)), 1000, 300_000);
        assert_eq!(
            gone.exit.as_deref(),
            Some("no work in hand for 300 s (the linger is 300 s)")
        );
        assert_eq!(gone.state.last_answer_at, 1000);
        let silent = alive_decision(state, None, 31_000, 300_000);
        assert_eq!(
            (silent.start_daemon, silent.state.last_start_at, silent.exit),
            (true, 31_000, None)
        );
        assert!(
            !alive_decision(
                AliveState {
                    last_answer_at: 0,
                    last_start_at: 20_000
                },
                None,
                31_000,
                300_000
            )
            .start_daemon
        );
        assert_eq!(
            alive_decision(state, None, 300_000, 300_000)
                .exit
                .as_deref(),
            Some("the daemon has not answered for 300 s")
        );
    }

    // "the session's pid file names its sandbox: a file that came with a copy says nothing of this one".
    #[test]
    pub(crate) fn the_session_pid_file_names_its_sandbox() {
        let s = scratch();
        std::fs::create_dir_all(&s.state).unwrap();
        assert_eq!(read_alive(&s.state), None);
        std::fs::write(
            s.state.join(ALIVE_FILE),
            alive_file_text(std::process::id(), "here"),
        )
        .unwrap();
        let found = read_alive(&s.state).unwrap();
        assert_eq!(
            (found.pid, found.sandbox.as_deref()),
            (i64::from(std::process::id()), Some("here"))
        );
        assert!(alive_running(&s.state, "here"));
        assert!(!alive_running(&s.state, "another"));
        assert!(alive_carried(Some(&found), "another"));
        std::fs::write(
            s.state.join(ALIVE_FILE),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        assert!(
            alive_running(&s.state, "anything"),
            "a file of older code: the pid decides"
        );
        std::fs::write(s.state.join(ALIVE_FILE), "not a pid\n").unwrap();
        assert_eq!(read_alive(&s.state), None);
        assert!(pid_runs(i64::from(std::process::id())));
        assert!(!pid_runs(0) && !pid_runs(-1));
    }

    #[test]
    pub(crate) fn the_seed_says_the_idle_timeout() {
        let s = scratch();
        assert_eq!(seed_idle_minutes(&s.root), None);
        std::fs::create_dir_all(s.dir.join(".railway-dev")).unwrap();
        std::fs::write(
            s.dir.join(".railway-dev/seed.json"),
            r#"{"idleTimeoutMinutes":30}"#,
        )
        .unwrap();
        assert_eq!(seed_idle_minutes(&s.root), Some(30));
        std::fs::write(
            s.dir.join(".railway-dev/seed.json"),
            r#"{"idleTimeoutMinutes":"30"}"#,
        )
        .unwrap();
        assert_eq!(seed_idle_minutes(&s.root), None);
    }

    #[test]
    pub(crate) fn the_daemon_log_is_not_written_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join("startup-file");
        std::fs::write(&theirs, "kept\n").unwrap();
        let log = dir.path().join(DAEMON_LOG_FILE);
        std::os::unix::fs::symlink(&theirs, &log).unwrap();
        assert!(open_daemon_log(&log).is_none());
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "kept\n");
        let plain = dir.path().join("plain.log");
        assert!(open_daemon_log(&plain).is_some());
    }

    #[test]
    pub(crate) fn only_this_programs_stack_serve_is_an_engine() {
        assert!(matches_serve_command(
            "/usr/local/bin/railway stack serve --dir /w",
            "railway"
        ));
        assert!(matches_serve_command(
            "./target/debug/railway-dev stack serve",
            "railway-dev"
        ));
        assert!(!matches_serve_command(
            "node /usr/bin/pnpm stack serve",
            "railway"
        ));
        assert!(!matches_serve_command("pnpm stack serve", "railway"));
        assert!(!matches_serve_command(
            "vim notes-about-railway-stack-serve",
            "railway"
        ));
        // A matching command line is taken for a running engine only while recognition is on.
        assert_eq!(
            is_serve_command("/usr/local/bin/railway stack serve --dir /w", "railway"),
            RECOGNISE_RUNNING_ENGINE
        );
    }

    #[tokio::test]
    pub(crate) async fn a_ctrl_c_handler_that_cannot_be_installed_does_not_end_the_session() {
        let failed = interrupted(async { Err(std::io::Error::other("no handler")) });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), failed)
                .await
                .is_err()
        );
        let pressed = interrupted(async { Ok(()) });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pressed)
                .await
                .is_ok()
        );
    }
}
