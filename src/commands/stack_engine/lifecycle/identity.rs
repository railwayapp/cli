//! Identity: who this daemon is, and whether a record found on the disk can be this machine's, and the
//! lock that keeps one daemon per workspace.
//!
//! A pid does not identify a process across a boot or a copy of a disk, and a socket's file is copied with the disk:
//! a record is believed only when `/identity` on its socket answers with the record's own pid, in this machine.
//! The machine id the engine was started with (`--machine-id`) is the daemon's identity everywhere; absent means none.

use std::future::Future;
use std::io::Write as _;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{iso, now_ms};

/// The engine's record, in the project's state directory (and its name on a disk from an older engine).
pub use crate::commands::stack_engine::base::paths::SERVER_FILE;
/// Beside the record: who holds the workspace.
pub const DAEMON_LOCK_FILE: &str = "engine.lock";
/// How long a daemon that starts waits for a recorded daemon of its own process to answer.
pub const ASK_FOR_MS: u64 = 10_000;
/// How long a holder from other code is given to go before it is killed.
pub const GO_MS: u64 = 10_000;

/// What the binary at `exe` is, cheaply: its length, modification time and inode, hashed (a daemon is
/// the code on its disk, and for the CLI the code is the binary). `None` when it cannot be read.
pub fn exe_identity(exe: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(exe).ok()?;
    let said = format!(
        "{}:{}:{}:{}",
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ino()
    );
    Some(super::super::base::hash::sha256_hex_n(said.as_bytes(), 12))
}

/// The stamp a daemon puts in its lock record: its version and its binary's identity, so a daemon from a newer binary
/// of the same version is "from other code" and takes the workspace.
pub fn lock_stamp(version: &str, exe: Option<&Path>) -> String {
    match exe.and_then(exe_identity) {
        Some(id) => format!("{version}+{id}"),
        None => version.to_string(),
    }
}

/// Whether a daemon whose binary changed on disk starts its successor now: not while a seal is being carried out
/// (whoever asked is owed its answer by the daemon that began it), and once a minute at most.
/// `busy`: a bring-up of the daemon's own in hand (`/plan/up`), which the successor waits for.
pub fn replace_now(
    started_as: Option<&str>,
    now: Option<&str>,
    sealing: bool,
    busy: bool,
    last_replaced_ms: i64,
    now_ms: i64,
) -> bool {
    match (started_as, now) {
        (Some(was), Some(is)) if was != is => {
            !sealing && !busy && now_ms - last_replaced_ms > 60_000
        }
        _ => false,
    }
}

/// Whether and which machine: the one rule, in base (`base::machine_id`).
pub use super::super::base::machine_id::machine_id_for;

/// The engine's record (one type, written and read the same way).
pub use crate::commands::stack_engine::types::ServerRecord;

/// What a daemon says of itself on `/identity` (`DaemonIdentity`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub pid: i64,
    pub stamp: String,
    pub machine_id: String,
    pub started_at: String,
}

/// When this machine booted.
pub fn boot_time_ms() -> Option<i64> {
    if let Ok(stat) = std::fs::read_to_string("/proc/stat")
        && let Some(btime) = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|v| v.trim().parse::<i64>().ok())
    {
        return Some(btime * 1000);
    }
    // Elsewhere (a laptop): the kernel's boot time by sysctl.
    let mut sysctl = super::super::base::launch::std_command("sysctl", &[], &[]);
    sysctl.args(["-n", "kern.boottime"]);
    let text = super::printed(super::super::base::launch::run_within(
        sysctl,
        Some(Duration::from_secs(5)),
    ))?;
    let sec: i64 = text
        .split("sec = ")
        .nth(1)?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()?;
    Some(sec * 1000)
}

/// Where a record is judged from (`here`).
#[derive(Debug, Clone, Default)]
pub struct Here {
    pub machine_id: String,
    pub boot_ms: Option<i64>,
}

/// Why a daemon's record cannot be this machine's, or `None`. Pure.
pub fn record_stale(record: &ServerRecord, here: &Here) -> Option<String> {
    if let Some(named) = &record.machine_id
        && !here.machine_id.is_empty()
        && *named != here.machine_id
    {
        let said = if named.is_empty() {
            "no machine id".to_string()
        } else {
            format!("machine {named}")
        };
        return Some(format!(
            "it names {said}, and this is {}: the record came with a copy of the disk",
            here.machine_id
        ));
    }
    let started = super::super::base::clock::ms_of(&record.started_at);
    if let (Some(boot), Some(started)) = (here.boot_ms, started)
        && started < boot - 2000
    {
        return Some(format!(
            "it was written at {}, before this machine booted ({})",
            record.started_at,
            iso(boot)
        ));
    }
    None
}

/// What a daemon that starts is, for comparing with a record (`DaemonSelf`).
#[derive(Debug, Clone, Default)]
pub struct DaemonSelf {
    pub pid: i64,
    pub stamp: String,
    pub machine_id: String,
    pub mode: String,
    pub args: Vec<String>,
    pub instance: String,
}

/// What answered `/identity` on a record's socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answered {
    Is(Identity),
    /// Something answered that does not know the question (a daemon from older code).
    Other,
}

/// What `start_decision` concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub take: bool,
    pub why: String,
    pub signal: Option<i64>,
}

pub type Asking<'a> = Pin<Box<dyn Future<Output = Option<Answered>> + Send + 'a>>;
/// A record's staleness, said in words when it is stale.
pub type Stale<'a, T> = Box<dyn Fn(&T) -> Option<String> + Send + Sync + 'a>;

/// What `start_decision` asks of the machine (its `deps`).
pub struct StartDeps<'a> {
    pub stale: Stale<'a, ServerRecord>,
    pub ask: Box<dyn Fn(&ServerRecord) -> Asking<'a> + Send + Sync + 'a>,
    pub alive: Box<dyn Fn(i64) -> bool + Send + Sync + 'a>,
    pub is_daemon: Box<dyn Fn(i64) -> bool + Send + Sync + 'a>,
    pub said: Box<dyn Fn(&str) + Send + Sync + 'a>,
    pub ask_for_ms: u64,
}

/// What a daemon that is starting does about the record it finds. Bounded.
pub async fn start_decision(
    record: Option<&ServerRecord>,
    me: &DaemonSelf,
    deps: &StartDeps<'_>,
) -> Decided {
    let take = |why: String, signal: Option<i64>| Decided {
        take: true,
        why,
        signal,
    };
    let Some(record) = record else {
        return take("no daemon is recorded".into(), None);
    };
    if record.pid == me.pid {
        return take("the record is this process's own".into(), None);
    }
    if let Some(stale) = (deps.stale)(record) {
        (deps.said)(&format!(
            "replacing a record that is not this machine's ({stale})"
        ));
        return take(format!("the record is not this machine's: {stale}"), None);
    }
    let daemon = (deps.alive)(record.pid) && (deps.is_daemon)(record.pid);
    let until = now_ms() + if daemon { deps.ask_for_ms as i64 } else { 0 };
    (deps.said)(&format!(
        "asking the daemon recorded as process {} who it is{}",
        record.pid,
        if daemon {
            format!(", until {}", iso(until))
        } else {
            ", once: no daemon runs as that process".into()
        }
    ));
    let mut identity = (deps.ask)(record).await;
    while identity.is_none() && now_ms() < until {
        tokio::time::sleep(Duration::from_millis(200)).await;
        identity = (deps.ask)(record).await;
    }
    let itself = matches!(&identity, Some(Answered::Is(id)) if id.pid == record.pid && id.machine_id == me.machine_id);
    if let (true, Some(Answered::Is(id))) = (itself, &identity)
        && id.stamp == me.stamp
        && record.stamp == me.stamp
        && record.mode.as_deref().unwrap_or("") == me.mode
        && record.args == me.args
        && record.instance == me.instance
    {
        return Decided {
            take: false,
            why: format!(
                "the daemon recorded as process {} answers as itself, from this code, started the same way",
                record.pid
            ),
            signal: None,
        };
    }
    let why = if itself {
        "a daemon from other code or started otherwise answers there"
    } else if identity.is_some() {
        "what answers on the recorded socket is not the recorded daemon"
    } else {
        "nothing answers on the recorded socket"
    };
    // Only a process that answered as itself on this workspace's socket is told to go: a pid the record names and
    // nothing confirms may be anyone's (a planted record naming the person's engine for another project).
    let signal = ((deps.alive)(record.pid) && itself).then_some(record.pid);
    take(why.into(), signal)
}

impl StartDeps<'_> {
    /// The machine's own: the staleness test from here, `/identity` asked on the record's socket (two seconds a try),
    /// `kill(0)` and `is_daemon`.
    pub fn machine(
        me: &DaemonSelf,
        is_daemon: impl Fn(i64) -> bool + Send + Sync + 'static,
    ) -> StartDeps<'static> {
        let here = Here {
            machine_id: me.machine_id.clone(),
            boot_ms: boot_time_ms(),
        };
        StartDeps {
            stale: Box::new(move |record: &ServerRecord| record_stale(record, &here)),
            ask: Box::new(|record: &ServerRecord| {
                let socket = record.socket.clone();
                Box::pin(async move {
                    match crate::commands::stack_engine::base::socket::daemon_answers(
                        &socket,
                        Duration::from_secs(2),
                    )
                    .await
                    {
                        crate::commands::stack_engine::base::socket::Answers::Identity(said) => {
                            Some(match serde_json::from_value::<Identity>(said) {
                                Ok(identity) => Answered::Is(identity),
                                Err(_) => Answered::Other,
                            })
                        }
                        crate::commands::stack_engine::base::socket::Answers::Other => {
                            Some(Answered::Other)
                        }
                        crate::commands::stack_engine::base::socket::Answers::Nothing => None,
                    }
                })
            }),
            alive: Box::new(super::lifetime::pid_runs),
            is_daemon: Box::new(is_daemon),
            said: Box::new(|_: &str| {}),
            ask_for_ms: ASK_FOR_MS,
        }
    }
}

/// The engine's record as it is on the disk (`engine.json`), if it reads
/// as a record. Only a record that names this workspace's own socket is read: one naming another socket (planted, or
/// another project's engine) is no record of this workspace's.
pub fn read_server_record(state_dir: &Path) -> Option<ServerRecord> {
    let record: ServerRecord =
        serde_json::from_str(&super::super::base::paths::record_text(state_dir)?).ok()?;
    let own = super::super::base::paths::socket_path(state_dir, nix::unistd::getuid().as_raw());
    (Path::new(&record.socket) == own).then_some(record)
}

/// A daemon the start decided must go: SIGTERM, up to `go_ms` for it to end, then SIGKILL.
pub async fn tell_to_go(pid: i64, alive: impl Fn(i64) -> bool, go_ms: u64) {
    go_by(pid, alive, signal, go_ms).await;
}

/// `which` sent to `pid`; a process already gone is the aim, and the wait after it sees that.
fn signal(pid: i64, which: nix::sys::signal::Signal) {
    if let Ok(raw) = i32::try_from(pid) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), which);
    }
}

/// SIGTERM by `kill`, up to `go_ms` for `alive` to say it ended, then SIGKILL. Whether it had to be killed.
async fn go_by(
    pid: i64,
    alive: impl Fn(i64) -> bool,
    kill: impl Fn(i64, nix::sys::signal::Signal),
    go_ms: u64,
) -> bool {
    kill(pid, nix::sys::signal::Signal::SIGTERM);
    let mut waited = 0;
    while alive(pid) && waited < go_ms {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 50;
    }
    let killed = alive(pid);
    if killed {
        kill(pid, nix::sys::signal::Signal::SIGKILL);
    }
    killed
}

/// What the lock's file says of its holder: the same four fields as `/identity`.
pub type DaemonLock = Identity;

/// The lock's file, read; `None` when there is none or it is not one.
pub fn read_daemon_lock(file: &Path) -> Option<DaemonLock> {
    super::super::base::file::read_json(file)
}

/// Whether a pid is the engine of the workspace whose state directory is given.
pub type AnswersHere<'a> =
    Box<dyn Fn(&Path, i64) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'a>;

/// Whether `pid` is this user's engine serving the workspace at `project`, by what a file cannot plant: the process
/// is this user's and its command is this program's `stack serve` (`lifetime::looks_serve`), and its working directory
/// is the workspace (the engine starts there). The directory is read on Linux from `/proc/<pid>/cwd`, on macOS from
/// `lsof -a -p <pid> -d cwd -Fn`; where neither answers, it is not this workspace's engine.
pub fn serves_workspace(pid: i64, project: &Path) -> bool {
    let (Some(cwd), Ok(project)) = (process_cwd(pid), std::fs::canonicalize(project)) else {
        return false;
    };
    super::lifetime::looks_serve(pid) && std::fs::canonicalize(cwd).is_ok_and(|cwd| cwd == project)
}

/// The working directory of `pid`, where this machine says it.
fn process_cwd(pid: i64) -> Option<std::path::PathBuf> {
    if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
        return Some(cwd);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut command = super::super::base::launch::std_command("lsof", &[], &[]);
    command.args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"]);
    let out = super::printed(super::super::base::launch::run_within(
        command,
        Some(Duration::from_secs(5)),
    ))?;
    out.lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(std::path::PathBuf::from)
}

/// The file the kernel's lock of a workspace is taken on ([`hold_workspace`]).
pub const WORKSPACE_HOLD_FILE: &str = "engine.hold";

/// The kernel's exclusive lock (`flock`) on the workspace's [`WORKSPACE_HOLD_FILE`], held while this value lives. The
/// kernel releases it when the process ends however it ends, so it never names a process that is gone, and no
/// process has to be recognised by its command line for it to hold.
#[derive(Debug)]
pub struct WorkspaceHold(std::fs::File);

impl Drop for WorkspaceHold {
    /// Unlock rather than only close: a child being spawned on another thread shares the open file until it execs,
    /// and the lock lives until every holder of it closes. Unlocking lets go at once.
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// The workspace's lock for this process: `Ok(None)` while another process holds it.
pub fn hold_workspace(state_dir: &Path) -> std::io::Result<Option<WorkspaceHold>> {
    use fs2::FileExt as _;
    let mut open = std::fs::OpenOptions::new();
    open.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
    }
    let mut file = open.open(state_dir.join(WORKSPACE_HOLD_FILE))?;
    match file.try_lock_exclusive() {
        Ok(()) => {
            // The holder's pid, for [`holds_workspace`]: written only while the lock is held.
            file.set_len(0)?;
            file.write_all(format!("{}\n", std::process::id()).as_bytes())?;
            Ok(Some(WorkspaceHold(file)))
        }
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The process that holds the workspace's lock now, as the file names it. `None`: nobody holds it (or the file names
/// no process).
pub fn workspace_holder(state_dir: &Path) -> Option<i64> {
    let pid = std::fs::read_to_string(state_dir.join(WORKSPACE_HOLD_FILE))
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    holds_workspace(state_dir, pid).then_some(pid)
}

/// Whether `pid` is the engine that holds the workspace's lock now: the lock is held (it cannot be taken), and the
/// file names `pid`, as only the holder writes it. No command line is read.
pub fn holds_workspace(state_dir: &Path, pid: i64) -> bool {
    let file = state_dir.join(WORKSPACE_HOLD_FILE);
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(nix::libc::O_NOFOLLOW);
    }
    let Ok(held) = open.open(&file) else {
        return false;
    };
    if held.try_lock_shared().is_ok() {
        // Nobody holds it: no engine runs. Let go at once (dropping the file would too).
        let _ = fs2::FileExt::unlock(&held);
        return false;
    }
    std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        == Some(pid)
}

/// [`hold_workspace`], asked again every 100 ms for up to `wait`: an engine told to go (a replaced binary's) lets go
/// of it as it ends. `Ok(None)`: another process still holds it.
pub async fn hold_workspace_within(
    state_dir: &Path,
    wait: Duration,
) -> std::io::Result<Option<WorkspaceHold>> {
    let began = std::time::Instant::now();
    loop {
        if let Some(hold) = hold_workspace(state_dir)? {
            return Ok(Some(hold));
        }
        if began.elapsed() >= wait {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// What `take_daemon_lock` asks of the machine.
pub struct LockDeps<'a> {
    pub alive: Box<dyn Fn(i64) -> bool + Send + Sync + 'a>,
    pub is_daemon: Box<dyn Fn(i64) -> bool + Send + Sync + 'a>,
    pub stale: Stale<'a, DaemonLock>,
    pub kill: Box<dyn Fn(i64, nix::sys::signal::Signal) + Send + Sync + 'a>,
    /// Whether the process `pid` is the engine of the workspace whose lock is in the directory: it answers as itself
    /// on that workspace's socket, or, answering or not (a hung engine, one of older code on another socket), it is
    /// this user's engine serve command running in that workspace ([`serves_workspace`]).
    pub answers_here: AnswersHere<'a>,
    pub said: Box<dyn Fn(&str) + Send + Sync + 'a>,
    pub settle_ms: u64,
    pub go_ms: u64,
}

impl LockDeps<'_> {
    /// The machine's own: `kill(0)` and the zombie check, `stale` by `record_stale` from here.
    pub fn machine(
        me: &DaemonLock,
        is_daemon: impl Fn(i64) -> bool + Send + Sync + 'static,
    ) -> LockDeps<'static> {
        let here = Here {
            machine_id: me.machine_id.clone(),
            boot_ms: boot_time_ms(),
        };
        LockDeps {
            alive: Box::new(super::lifetime::pid_runs),
            is_daemon: Box::new(is_daemon),
            stale: Box::new(move |lock: &DaemonLock| {
                let record = ServerRecord {
                    pid: lock.pid,
                    stamp: lock.stamp.clone(),
                    started_at: lock.started_at.clone(),
                    machine_id: Some(lock.machine_id.clone()),
                    ..Default::default()
                };
                record_stale(&record, &here)
            }),
            kill: Box::new(|pid, signal| {
                if let Ok(pid) = i32::try_from(pid) {
                    // A process already gone is the aim; the caller looks again.
                    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal);
                }
            }),
            answers_here: Box::new(|state_dir: &Path, pid: i64| {
                let socket = super::super::base::paths::socket_path(
                    state_dir,
                    nix::unistd::getuid().as_raw(),
                );
                let project = state_dir
                    .parent()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf);
                Box::pin(async move {
                    let answers = match super::super::base::socket::daemon_answers(
                        &socket.to_string_lossy(),
                        Duration::from_secs(2),
                    )
                    .await
                    {
                        super::super::base::socket::Answers::Identity(said) => {
                            serde_json::from_value::<Identity>(said)
                                .is_ok_and(|identity| identity.pid == pid)
                        }
                        _ => false,
                    };
                    let Some(project) = project.filter(|_| !answers) else {
                        return answers;
                    };
                    tokio::task::spawn_blocking(move || serves_workspace(pid, &project))
                        .await
                        .unwrap_or(false)
                })
            }),
            said: Box::new(|_: &str| {}),
            settle_ms: 150,
            go_ms: GO_MS,
        }
    }
}

/// How `take_daemon_lock` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockTaken {
    Held,
    Refused { holder: DaemonLock, why: String },
}

/// The workspace for this daemon, before it watches or serves anything. A file created
/// exclusively; a live holder from this code refuses; one from other code is told to go (killed after `go_ms`); a
/// holder that is nobody is renamed aside (only one contender wins the rename). Bounded.
pub async fn take_daemon_lock(
    file: &Path,
    me: &DaemonLock,
    deps: &LockDeps<'_>,
) -> std::io::Result<LockTaken> {
    let text = format!(
        "{}\n",
        serde_json::to_string(me).map_err(std::io::Error::other)?
    );
    let mut unread = 0;
    for _ in 0..200 {
        let mut create = std::fs::OpenOptions::new();
        create.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            create.mode(0o600);
        }
        match create.open(file) {
            Ok(mut f) => {
                f.write_all(text.as_bytes())?;
                drop(f);
                tokio::time::sleep(Duration::from_millis(deps.settle_ms)).await;
                if read_daemon_lock(file).is_some_and(|l| l.pid == me.pid) {
                    return Ok(LockTaken::Held);
                }
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let holder = read_daemon_lock(file);
        if holder.is_none() {
            unread += 1;
            if unread <= 5 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        }
        if holder.as_ref().is_some_and(|h| h.pid == me.pid) {
            return Ok(LockTaken::Held);
        }
        if let Some(holder) = holder
            .filter(|h| (deps.stale)(h).is_none() && (deps.alive)(h.pid) && (deps.is_daemon)(h.pid))
        {
            if holder.stamp == me.stamp {
                let why = format!(
                    "daemon {}, started {} from this code, holds this workspace",
                    holder.pid, holder.started_at
                );
                return Ok(LockTaken::Refused { holder, why });
            }
            // A lock names a pid; only this workspace's own engine (`answers_here`) is told to go, answering or not.
            // Any other (a planted lock naming the person's engine for another project) is never signalled.
            let here = file.parent().unwrap_or(Path::new("."));
            if !(deps.answers_here)(here, holder.pid).await {
                (deps.said)(&format!(
                    "the lock names process {}, which is not this workspace's engine: not signalled",
                    holder.pid
                ));
            } else {
                (deps.said)(&format!(
                    "telling the daemon that holds the workspace (process {}, from other code) to go, for ten seconds at most",
                    holder.pid
                ));
                if go_by(holder.pid, &deps.alive, &deps.kill, deps.go_ms).await {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        let aside = file.with_file_name(format!(
            "{}.stale-{}",
            file.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            me.pid
        ));
        if std::fs::rename(file, &aside).is_ok() {
            // The lock was moved aside first, so the workspace is free whether or not the aside copy goes.
            let _ = std::fs::remove_file(&aside);
        }
        unread = 0;
    }
    let holder = read_daemon_lock(file).unwrap_or_else(|| me.clone());
    Ok(LockTaken::Refused {
        holder,
        why: "the workspace's lock could not be taken".into(),
    })
}

/// Releases the lock if this process holds it.
pub fn drop_daemon_lock(file: &Path, pid: i64) {
    if read_daemon_lock(file).is_some_and(|l| l.pid == pid) {
        // Absent is the aim; a lock left behind names a pid that no longer runs.
        let _ = std::fs::remove_file(file);
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::scratch;
    use super::*;

    // A daemon is the code on its disk: a binary replaced on disk is another identity, and a daemon started
    // from it is "from other code"; the daemon that runs the old one starts it, not while sealing, once a minute.
    #[test]
    fn a_replaced_binary_is_other_code() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("railway");
        std::fs::write(&exe, b"old build").unwrap();
        let was = exe_identity(&exe).unwrap();
        assert_eq!(
            exe_identity(&exe).as_deref(),
            Some(was.as_str()),
            "the same file is the same code"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        let new = dir.path().join("railway.new");
        std::fs::write(&new, b"a newer build").unwrap();
        std::fs::rename(&new, &exe).unwrap();
        let is = exe_identity(&exe).unwrap();
        assert_ne!(was, is);
        assert_ne!(lock_stamp("5.79.0", Some(&exe)), format!("5.79.0+{was}"));
        assert!(lock_stamp("5.79.0", Some(&exe)).starts_with("5.79.0+"));
        assert_eq!(
            lock_stamp("5.79.0", Some(&dir.path().join("gone"))),
            "5.79.0"
        );
        assert!(replace_now(Some(&was), Some(&is), false, false, 0, 100_000));
        assert!(
            !replace_now(Some(&was), Some(&is), true, false, 0, 100_000),
            "not while sealing"
        );
        assert!(
            !replace_now(Some(&was), Some(&is), false, true, 0, 100_000),
            "not while a bring-up is in hand"
        );
        assert!(
            !replace_now(Some(&was), Some(&is), false, false, 50_000, 100_000),
            "once a minute at most"
        );
        assert!(!replace_now(
            Some(&was),
            Some(&was),
            false,
            false,
            0,
            100_000
        ));
        assert!(
            !replace_now(Some(&was), None, false, false, 0, 100_000),
            "a binary that cannot be read is not a new one"
        );
    }
    use std::sync::Arc;

    fn lock_of(pid: i64, stamp: &str) -> DaemonLock {
        Identity {
            pid,
            stamp: stamp.into(),
            machine_id: "here".into(),
            started_at: iso(now_ms()),
        }
    }

    fn lock_deps<'a>(
        alive: Arc<std::sync::Mutex<Vec<i64>>>,
        killed: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> LockDeps<'a> {
        let alive_too = alive.clone();
        LockDeps {
            alive: Box::new(move |pid| alive.lock().unwrap().contains(&pid)),
            is_daemon: Box::new(|_| true),
            stale: Box::new(|_: &DaemonLock| -> Option<String> { None }),
            kill: Box::new(move |pid: i64, signal: nix::sys::signal::Signal| {
                killed.lock().unwrap().push(format!("{pid} {signal:?}"));
                if signal == nix::sys::signal::Signal::SIGKILL {
                    alive_too.lock().unwrap().retain(|p| *p != pid);
                }
            }),
            answers_here: Box::new(|_: &Path, _| Box::pin(async { true })),
            said: Box::new(|_: &str| {}),
            settle_ms: 10,
            go_ms: 200,
        }
    }

    // The workspace's lock holds against a live engine with no stand-in for recognising one: while one open file
    // holds it (an engine), no other can take it; once that one lets go (the engine ended), the next takes it. Two
    // opens of one file are as separate as two processes to the kernel's lock.
    #[tokio::test]
    async fn the_workspace_lock_holds_against_a_live_engine() {
        let s = scratch();
        std::fs::create_dir_all(&s.state).unwrap();
        let first = hold_workspace(&s.state)
            .unwrap()
            .expect("the first takes it");
        assert!(
            hold_workspace(&s.state).unwrap().is_none(),
            "a second is refused"
        );
        assert!(
            hold_workspace_within(&s.state, Duration::from_millis(300))
                .await
                .unwrap()
                .is_none(),
            "and stays refused while the first lives"
        );
        let me = i64::from(std::process::id());
        assert!(
            holds_workspace(&s.state, me),
            "the holder is recognised by the lock"
        );
        assert!(!holds_workspace(&s.state, me + 1), "no other process is");
        drop(first);
        assert!(!holds_workspace(&s.state, me), "nor a holder that let go");
        assert!(
            hold_workspace(&s.state).unwrap().is_some(),
            "taken once it is let go"
        );
    }

    // One daemon per workspace: of two that start at once exactly one holds the lock; a live holder from this code
    // refuses the next; one from other code is told to go; a stale lock is taken.
    #[tokio::test]
    async fn one_daemon_per_workspace() {
        let s = scratch();
        std::fs::create_dir_all(&s.state).unwrap();
        let file = s.state.join(DAEMON_LOCK_FILE);
        let alive = Arc::new(std::sync::Mutex::new(vec![101, 102]));
        let killed = Arc::new(std::sync::Mutex::new(vec![]));
        let d = lock_deps(alive.clone(), killed.clone());
        let (one, two) = (lock_of(101, "s1"), lock_of(102, "s1"));
        let (a, b) = tokio::join!(
            take_daemon_lock(&file, &one, &d),
            take_daemon_lock(&file, &two, &d)
        );
        let held: Vec<bool> = [a.unwrap(), b.unwrap()]
            .iter()
            .map(|t| *t == LockTaken::Held)
            .collect();
        assert_eq!(
            held.iter().filter(|h| **h).count(),
            1,
            "exactly one holds it"
        );
        let holder = read_daemon_lock(&file).unwrap().pid;
        let third = take_daemon_lock(&file, &lock_of(103, "s1"), &d)
            .await
            .unwrap();
        match third {
            LockTaken::Refused { holder: h, why } => {
                assert_eq!(h.pid, holder);
                assert!(
                    why.contains("from this code, holds this workspace"),
                    "{why}"
                );
            }
            LockTaken::Held => panic!("a live holder from this code refuses"),
        }
        // From other code: told to go, killed when it does not, and the lock taken.
        let newer = take_daemon_lock(&file, &lock_of(104, "s2"), &d)
            .await
            .unwrap();
        assert_eq!(newer, LockTaken::Held);
        assert_eq!(
            *killed.lock().unwrap(),
            vec![format!("{holder} SIGTERM"), format!("{holder} SIGKILL")]
        );
        // A holder that is gone: taken, nothing signalled.
        killed.lock().unwrap().clear();
        let gone = take_daemon_lock(&file, &lock_of(105, "s2"), &d)
            .await
            .unwrap();
        assert_eq!(gone, LockTaken::Held);
        assert!(killed.lock().unwrap().is_empty());
        drop_daemon_lock(&file, 999);
        assert!(file.exists(), "only its holder drops it");
        drop_daemon_lock(&file, 105);
        assert!(!file.exists());
        assert!(
            !std::fs::read_dir(&s.state)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".stale-"))
        );
    }
}
