//! The machine's size and what it says: its facts, the line said of them, the sandbox's size record, and the
//! warnings a build or an agent's home gets on a small machine. The `/state` fields made of them: `machine` while a
//! build is in hand (with the warning said before the build) and `homeFit` in a sandbox while a host is registered.
//! `loop.blocks` is [`blocks`].

use super::base::lock::LockAnyway;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use serde_json::{Map, Value, json};

/// Under this much memory reported a build beside running services is warned about, and a machine is too small to be
/// an agent's home (a small sandbox reports 2,259 MB, a medium 3,539 to 4,051 MB).
pub const SMALL_MACHINE_MB: u64 = 3000;

/// What the machine reports of its memory, swap, CPUs and load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineFacts {
    pub memory_mb: u64,
    pub available_mb: u64,
    pub swap_mb: u64,
    pub swap_free_mb: u64,
    pub cpus: u64,
    pub load: String,
    pub oom_kills: Option<u64>,
    /// Where there is no /proc: whose size this is.
    pub of: Option<String>,
}

impl MachineFacts {
    /// As `/state.machine` carries it: its own keys in its order.
    pub fn to_json(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("memoryMb".into(), json!(self.memory_mb));
        out.insert("availableMb".into(), json!(self.available_mb));
        out.insert("swapMb".into(), json!(self.swap_mb));
        out.insert("swapFreeMb".into(), json!(self.swap_free_mb));
        out.insert("cpus".into(), json!(self.cpus));
        out.insert("load".into(), json!(self.load));
        if let Some(kills) = self.oom_kills {
            out.insert("oomKills".into(), json!(kills));
        }
        if let Some(of) = &self.of {
            out.insert("of".into(), json!(of));
        }
        out
    }
}

/// /proc's word, `None` where there is no /proc (or no MemTotal in it).
pub fn machine_from_proc(read: &dyn Fn(&str) -> Option<String>) -> Option<MachineFacts> {
    let meminfo = read("/proc/meminfo")?;
    let mb = |name: &str| -> u64 {
        let kb = meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            let rest = rest.trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            (rest[digits.len()..].starts_with(" kB") && !digits.is_empty())
                .then(|| digits.parse::<f64>().ok())
                .flatten()
        });
        (kb.unwrap_or(0.0) / 1024.0).round() as u64
    };
    if mb("MemTotal") == 0 {
        return None;
    }
    let load = read("/proc/loadavg")
        .map(|text| text.split(' ').take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let cpus = read("/proc/stat")
        .map(|text| {
            text.lines()
                .filter(|line| {
                    line.strip_prefix("cpu").is_some_and(|rest| {
                        rest.find(' ').is_some_and(|at| {
                            at > 0 && rest[..at].chars().all(|c| c.is_ascii_digit())
                        })
                    })
                })
                .count() as u64
        })
        .unwrap_or(0);
    let oom_kills = read("/proc/vmstat").and_then(|text| {
        text.lines().find_map(|line| {
            line.strip_prefix("oom_kill ")
                .and_then(|n| n.trim_end().parse().ok())
        })
    });
    Some(MachineFacts {
        memory_mb: mb("MemTotal"),
        available_mb: mb("MemAvailable"),
        swap_mb: mb("SwapTotal"),
        swap_free_mb: mb("SwapFree"),
        cpus,
        load,
        oom_kills,
        of: None,
    })
}

/// Docker's own word (`docker info`: NCPU and MemTotal), else this machine's count.
pub fn machine_elsewhere(said: &str, host: Option<(u64, u64)>) -> Option<MachineFacts> {
    let numbers: Vec<f64> = said
        .split_whitespace()
        .map(|word| word.parse::<f64>().unwrap_or(f64::NAN))
        .collect();
    let sized = |cpus: u64, bytes: f64, of: &str| MachineFacts {
        memory_mb: (bytes / 1024.0 / 1024.0).round() as u64,
        cpus,
        of: Some(of.into()),
        ..MachineFacts::default()
    };
    if let (Some(&cpus), Some(&bytes)) = (numbers.first(), numbers.get(1))
        && cpus > 0.0
        && bytes > 0.0
    {
        return Some(sized(cpus as u64, bytes, "Docker's VM, by docker info"));
    }
    let (cpus, bytes) = host?;
    (cpus > 0 && bytes > 0).then(|| {
        sized(
            cpus,
            bytes as f64,
            "this machine (Docker did not say what it has)",
        )
    })
}

/// What Docker last said of its VM, and when it was asked.
type Asked = Option<(Instant, Option<MachineFacts>)>;
static ELSEWHERE: LazyLock<Mutex<Asked>> = LazyLock::new(|| Mutex::new(None));

/// The machine's own word: /proc where there is one, else what Docker last said of its VM
/// ([`remember_elsewhere`]). No child process here: `/state` reads it, and `docker info` (once a minute,
/// 5 s at most) is asked where a build starts, through the stack's own `docker` ([`elsewhere_due`]).
pub fn machine_facts() -> Option<MachineFacts> {
    if let Some(facts) = machine_from_proc(&|path| std::fs::read_to_string(path).ok()) {
        return Some(facts);
    }
    ELSEWHERE
        .lock_anyway()
        .as_ref()
        .and_then(|(_, facts)| facts.clone())
}

/// Whether `docker info` is to be asked again (no /proc here, and not asked in the last minute).
pub fn elsewhere_due() -> bool {
    if std::path::Path::new("/proc/meminfo").exists() {
        return false;
    }
    ELSEWHERE
        .lock_anyway()
        .as_ref()
        .is_none_or(|(at, _)| at.elapsed().as_secs() > 60)
}

/// What `docker info --format '{{.NCPU}} {{.MemTotal}}'` said (`""`: it did not answer).
pub fn remember_elsewhere(said: &str) {
    let host = std::thread::available_parallelism()
        .ok()
        .map(|n| (n.get() as u64, total_memory()));
    let facts = machine_elsewhere(said, host.filter(|(_, bytes)| *bytes > 0));
    *ELSEWHERE.lock_anyway() = Some((Instant::now(), facts));
}

/// The arguments of that ask.
pub const DOCKER_INFO_ARGS: [&str; 3] = ["info", "--format", "{{.NCPU}} {{.MemTotal}}"];

/// `os.totalmem()` where there is no /proc (macOS: `hw.memsize`).
fn total_memory() -> u64 {
    super::base::launch::std_command("sysctl", &[], &[])
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse().ok())
        .unwrap_or(0)
}

/// A whole number with a comma between each group of three digits (`12,345`).
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The facts in one line, for a status that waits on a build. Pure.
pub fn machine_line(facts: &MachineFacts) -> String {
    let s = |n: u64, one: &str, many: &str| {
        if n == 1 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    if let Some(of) = &facts.of {
        return format!(
            "{} MB and {} CPU{} ({of}); what is free there is not read",
            grouped(facts.memory_mb),
            facts.cpus,
            s(facts.cpus, "", "s")
        );
    }
    let mut parts = vec![format!(
        "memory {} MB available of {} MB",
        grouped(facts.available_mb),
        grouped(facts.memory_mb)
    )];
    parts.push(if facts.swap_mb > 0 {
        format!(
            "swap {} MB free of {} MB",
            grouped(facts.swap_free_mb),
            grouped(facts.swap_mb)
        )
    } else {
        "no swap".into()
    });
    if !facts.load.is_empty() {
        parts.push(format!(
            "load {}{}",
            facts.load,
            if facts.cpus > 0 {
                format!(" on {} CPU{}", facts.cpus, s(facts.cpus, "", "s"))
            } else {
                String::new()
            }
        ));
    }
    match facts.oom_kills {
        None => {}
        Some(0) => parts.push("no out-of-memory kill since boot".into()),
        Some(n) => parts.push(format!(
            "{n} process{} killed for want of memory since boot",
            s(n, "", "es")
        )),
    }
    parts.join("; ")
}

/// `SizeRecord`: the platform's own record of a sandbox's size (`/work/.railway-dev/size.json`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SizeRecord {
    pub cpu: Option<f64>,
    pub memory_mb: Option<f64>,
}

/// The size record: `<dirname(root)>/.railway-dev/size.json` when its `kind` is `railway.size`.
pub fn size_record(root: &Path) -> Option<SizeRecord> {
    let file = super::names::own_in(root.parent().unwrap_or(root), "size.json");
    let record: Value = super::base::file::read_json(&file)?;
    if !super::names::is_kind(record.get("kind").and_then(Value::as_str), "size") {
        return None;
    }
    Some(SizeRecord {
        cpu: record.get("cpu").and_then(Value::as_f64),
        memory_mb: record.get("memoryMb").and_then(Value::as_f64),
    })
}

/// Told by memory (the record's, else the one reported); a record of 1 vCPU is a small.
pub fn sandbox_size_of(memory_mb: u64, size: Option<&SizeRecord>) -> &'static str {
    if size.and_then(|s| s.cpu).is_some_and(|cpu| cpu <= 1.0) {
        return "small";
    }
    let mb = size.and_then(|s| s.memory_mb).unwrap_or(memory_mb as f64);
    if mb < SMALL_MACHINE_MB as f64 {
        "small"
    } else if mb < 6000.0 {
        "medium"
    } else {
        "large"
    }
}

/// `where` by default: "sandbox" when the machine is named one (a word said, nothing changed by it), else "machine".
pub fn where_default() -> &'static str {
    if super::base::sandbox::machine_is_named_sandbox() {
        "sandbox"
    } else {
        "machine"
    }
}

fn sized(at: &str, memory_mb: u64, size: Option<&SizeRecord>) -> String {
    if at == "sandbox" {
        format!("this {} sandbox", sandbox_size_of(memory_mb, size))
    } else {
        format!("this {at}")
    }
}

fn enough(at: &str) -> &'static str {
    if at == "sandbox" {
        "a medium sandbox (2 vCPU / 4 GB) or larger"
    } else {
        "about 4 GB of memory or more"
    }
}

/// Said BEFORE a build that may not fit. Never a refusal. Pure.
pub fn build_fit_warning(
    memory_mb: Option<u64>,
    running: usize,
    at: &str,
    host: bool,
    size: Option<&SizeRecord>,
) -> Option<String> {
    let memory_mb = memory_mb.filter(|mb| *mb > 0 && *mb < SMALL_MACHINE_MB)?;
    let s = if running == 1 { "" } else { "s" };
    if host {
        return Some(format!(
            "{} has {} MB and carries an agent's host and {running} service{s}; a home of 2,259 MB with a host, an agent and five services ran out of memory with no build at all (everything in it was killed); a build here may do the same; {} avoids it",
            sized(at, memory_mb, size),
            grouped(memory_mb),
            enough(at)
        ));
    }
    if running < 2 {
        return None;
    }
    Some(format!(
        "{} has {} MB and {running} services running; a build here has run the machine out of memory before; {}, or stopping services first, avoids it",
        sized(at, memory_mb, size),
        grouped(memory_mb),
        enough(at)
    ))
}

/// What a machine that is an agent's home says of its size. Never a refusal. Pure.
pub fn home_fit_warning(
    memory_mb: Option<u64>,
    at: &str,
    size: Option<&SizeRecord>,
) -> Option<String> {
    let memory_mb = memory_mb.filter(|mb| *mb > 0 && *mb < SMALL_MACHINE_MB)?;
    Some(format!(
        "{} has {} MB and an agent lives in it; a home of 2,259 MB carrying a host's server, an agent and a project's services ran out of memory and had every process in it killed; a home needs {}",
        sized(at, memory_mb, size),
        grouped(memory_mb),
        enough(at)
    ))
}

// ---- The warning said before a build, kept for `/state.machine` while the build is in hand ---------------------------

static FIT_WARNING: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Default::default);

/// The fit warning: set before the builds, cleared after them. Keyed by state directory.
pub fn set_fit_warning(state_dir: &Path, warning: Option<String>) {
    let mut kept = FIT_WARNING.lock_anyway();
    match warning {
        Some(warning) => kept.insert(state_dir.to_path_buf(), warning),
        None => kept.remove(state_dir),
    };
}

/// `/state.machine` while a build is in hand: the facts, `line`, and the warning if one was said.
pub fn machine_state(state_dir: &Path, facts: Option<MachineFacts>) -> Option<Value> {
    let facts = facts?;
    let mut out = facts.to_json();
    out.insert("line".into(), json!(machine_line(&facts)));
    if let Some(warning) = FIT_WARNING.lock_anyway().get(state_dir) {
        out.insert("warning".into(), json!(warning));
    }
    Some(Value::Object(out))
}

/// What is kept for the stack whose state directory is `state_dir` let go (its stack stopped): its fit warning and
/// when its home fit was last looked at.
pub fn forget(state_dir: &Path) {
    FIT_WARNING.lock_anyway().remove(state_dir);
    HOME_LOOKED.lock_anyway().remove(state_dir);
}

// ---- homeFit: looked at every 15 s at most ------------------------------------------------------------------------

/// By project: when its home fit was last looked at, and what it said then.
type Looked = HashMap<PathBuf, (Instant, Option<String>)>;
static HOME_LOOKED: LazyLock<Mutex<Looked>> = LazyLock::new(Default::default);

/// `/state.homeFit`: only in a sandbox, only while a host is registered,
/// looked at every 15 s at most. `root`: the workspace (its size record sits beside it).
pub fn home_fit(state_dir: &Path, root: &Path, sandbox: bool, host: bool) -> Option<String> {
    if !sandbox {
        return None;
    }
    let mut looked = HOME_LOOKED.lock_anyway();
    if let Some((at, said)) = looked.get(state_dir)
        && at.elapsed().as_millis() < 15_000
    {
        return said.clone();
    }
    let said = if host {
        home_fit_warning(
            machine_facts().map(|f| f.memory_mb),
            where_default(),
            size_record(root).as_ref(),
        )
    } else {
        None
    };
    looked.insert(state_dir.to_path_buf(), (Instant::now(), said.clone()));
    said
}

// ---- loop.blocks: a synchronous child process that held a runtime thread for 100 ms or more -----------------------

/// `SyncBlock`: how long, what (the program and its first plain words), and from where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncBlock {
    pub at_ms: i64,
    pub ms: u64,
    pub what: String,
    pub where_: String,
}

const SYNC_BLOCK_MS: u64 = 100;
const LAG_WINDOW_MS: i64 = 5 * 60_000;
static SYNC_BLOCKS: LazyLock<Mutex<Vec<SyncBlock>>> = LazyLock::new(Default::default);

/// The program's name and the words after it that are plain (letters and dashes), up to four words.
pub fn plain_command(program: &str, args: &[&str]) -> String {
    let first = program.split_whitespace().next().unwrap_or("");
    let mut words = vec![first.rsplit('/').next().unwrap_or("").to_string()];
    for word in args {
        let plain = word.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && word.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        if words.len() >= 4 || !plain {
            break;
        }
        words.push(word.to_string());
    }
    words.join(" ")
}

/// Records one synchronous call that held its thread `ms` (kept only at 100 ms or more; the newest 200).
pub fn record_block(ms: u64, what: String, where_: &str) {
    record_in(&SYNC_BLOCKS, ms, what, where_);
}

fn record_in(store: &Mutex<Vec<SyncBlock>>, ms: u64, what: String, where_: &str) {
    if ms < SYNC_BLOCK_MS {
        return;
    }
    let mut rows = store.lock_anyway();
    rows.push(SyncBlock {
        at_ms: super::base::clock::now_ms(),
        ms,
        what,
        where_: where_.into(),
    });
    while rows.len() > 200 {
        rows.remove(0);
    }
}

/// A synchronous child process run and timed: what the daemon's own blocking calls go
/// through, so one that held its thread is said in `/state.loop.blocks`. `where_`: the caller, as `file.rs:line`.
#[track_caller]
pub fn timed_output(command: &mut std::process::Command) -> std::io::Result<std::process::Output> {
    let caller = std::panic::Location::caller();
    let began = Instant::now();
    let out = command.output();
    let program = command.get_program().to_string_lossy().into_owned();
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let file = caller
        .file()
        .rsplit("sandbox_daemon/")
        .next()
        .unwrap_or(caller.file());
    record_block(
        began.elapsed().as_millis() as u64,
        plain_command(&program, &args),
        &format!("{file}:{}", caller.line()),
    );
    out
}

/// Those of the last five minutes, the longest first, eight at most. `None`: none (the key is not said).
pub fn blocks(now_ms: i64) -> Option<Value> {
    blocks_in(&SYNC_BLOCKS, now_ms)
}

fn blocks_in(store: &Mutex<Vec<SyncBlock>>, now_ms: i64) -> Option<Value> {
    let rows = store.lock_anyway();
    let mut recent: Vec<&SyncBlock> = rows
        .iter()
        .filter(|row| now_ms - row.at_ms <= LAG_WINDOW_MS)
        .collect();
    if recent.is_empty() {
        return None;
    }
    recent.sort_by_key(|row| std::cmp::Reverse(row.ms));
    Some(Value::Array(recent.into_iter().take(8).map(|row| json!({ "at": row.at_ms, "ms": row.ms, "what": row.what, "where": row.where_ })).collect()))
}

#[cfg(test)]
mod tests;

// ---- the loop's own lag ---------------------------------------------------------------------------------------------

/// How often the timer that measures lateness fires, and how long its samples are kept.
pub const LAG_EVERY_MS: u64 = 250;

/// One sample: when, how late, whether a build was in hand.
type LagRow = (i64, u64, bool);

static LAGS: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<LagRow>>> =
    std::sync::LazyLock::new(Default::default);

/// Starts the sampler (serve): every 250 ms, how late the timer fired; kept five minutes.
pub fn start_lag(building: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let every = std::time::Duration::from_millis(LAG_EVERY_MS);
        let mut due = std::time::Instant::now() + every;
        loop {
            tokio::time::sleep_until(due.into()).await;
            let now = std::time::Instant::now();
            let late = now.saturating_duration_since(due).as_millis() as u64;
            due = now + every;
            let at = super::base::clock::now_ms();
            let mut lags = LAGS.lock_anyway();
            lags.push_back((at, late, building()));
            while lags.front().is_some_and(|(t, _, _)| at - t > LAG_WINDOW_MS) {
                lags.pop_front();
            }
        }
    });
}

/// The worst lateness, the worst while building, and how many samples.
pub fn loop_lag() -> (u64, u64, u64) {
    let lags = LAGS.lock_anyway();
    let worst = lags.iter().map(|(_, ms, _)| *ms).max().unwrap_or(0);
    let building = lags
        .iter()
        .filter(|(_, _, b)| *b)
        .map(|(_, ms, _)| *ms)
        .max()
        .unwrap_or(0);
    (worst, building, lags.len() as u64)
}
