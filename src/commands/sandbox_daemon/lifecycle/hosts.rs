//! Agent hosts in a sandbox: the seam where the engine would find a host's server, settle and put back what a forked
//! disk carries of it, and count the work and turns in flight under it. Today no host is known, so every answer here
//! is "none": nothing under a home directory is read or written, and no process table is read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

/// One process: pid and command line.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRow {
    pub pid: i64,
    pub command: String,
}

/// A process as a host is found by.
pub type Proc = ProcessRow;

/// An agent host: its server among the machine's processes, if one runs.
pub trait Host: Send + Sync {
    fn server(&self, table: &[Proc], home: &Path) -> Option<i64>;
}

/// Every host the engine knows: none.
pub fn hosts() -> Vec<Box<dyn Host>> {
    Vec::new()
}

/// The machine's processes, as hosts are found by: none are read while no host is known.
pub fn processes() -> Vec<Proc> {
    Vec::new()
}

/// The machine's processes, as the work under a registered host is judged: none are read while no host is known.
pub fn process_table() -> Vec<ProcessRow> {
    Vec::new()
}

/// A host left as it was on a fork (`unsettled`).
#[derive(Debug, Clone, PartialEq)]
pub struct Unsettled {
    pub host: String,
    pub base: String,
    pub why: String,
}

/// Every known host's carried state settled for `sandbox_id`: none is settled. A host whose server already runs here
/// is said left as it is.
pub fn settle_hosts(
    _state_dir: &Path,
    _sandbox_id: &str,
    home: &Path,
    hosts: &[Box<dyn Host>],
    table: &dyn Fn() -> Vec<Proc>,
) -> (Vec<String>, Vec<Unsettled>) {
    let unsettled = hosts
        .iter()
        .filter(|host| host.server(&table(), home).is_some())
        .map(|_| Unsettled {
            host: "agent host".into(),
            base: home.to_string_lossy().into(),
            why: "agent hosts are not settled by this engine: its state is left as the disk carried it".into(),
        })
        .collect();
    (Vec::new(), unsettled)
}

/// The hosts settled for this sandbox and not yet put back: none.
pub fn settled_hosts(_state_dir: &Path, _sandbox_id: &str) -> Vec<Value> {
    Vec::new()
}

/// How long the checks of a home's live-written state may take.
pub const HOME_CHECK_MS: u64 = 20_000;

/// The start-side checks of a home's live-written state, in words: no host's state is known, so there is nothing to
/// check.
pub fn check_home(
    _home: &Path,
    _host_runs: bool,
    _limit: Duration,
    _now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    vec!["the home's live-written state: checked, nothing there".into()]
}

/// The stdio tool servers registered with the agents of this home: none is known.
pub fn tool_servers(_home: &Path, _roots: &[PathBuf]) -> Vec<Vec<String>> {
    Vec::new()
}

/// A turn in flight, as a save recorded it.
pub type SavedTurn = Value;

/// The turns every known host's state shows in flight as a save is taken: none. The record is still written (with no
/// turn), as a fork's settle reads it. Never fails.
pub fn record_turns_at_save(
    state_dir: &Path,
    sandbox_id: &str,
    _home: &Path,
    _hosts: &[Box<dyn Host>],
    now: i64,
) -> Vec<SavedTurn> {
    // A directory that cannot be made fails the write below, which is best effort.
    let _ = std::fs::create_dir_all(state_dir);
    let record = json!({ "sandbox": sandbox_id, "at": super::iso(now), "turns": [] });
    let text = serde_json::to_string_pretty(&record).unwrap_or_default();
    // Best effort: the turns are shown on a fork, not acted on.
    let _ = crate::commands::sandbox_daemon::base::file::write_private(
        &state_dir.join(super::settle::TURNS_AT_SAVE),
        format!("{text}\n"),
    );
    Vec::new()
}

/// The turns the source recorded as ended when the save was taken: none is read while no host is known.
pub fn turns_ended_on_source(_state_dir: &Path) -> Vec<SavedTurn> {
    Vec::new()
}

/// Finds a known host's server among the processes and has it registered, and puts a settled host's settings back:
/// no host is known, so a look finds nothing and registers nothing.
pub struct HostTender {
    hosts: Vec<Box<dyn Host>>,
    home: PathBuf,
}

impl HostTender {
    pub fn new(
        _state_dir: PathBuf,
        _sandbox_id: String,
        home: PathBuf,
        hosts: Vec<Box<dyn Host>>,
    ) -> Self {
        Self { hosts, home }
    }

    /// One look: `register(pid, providers)` for a known host's server found running that is not the one registered.
    pub fn tend(
        &self,
        table: &[Proc],
        _now: i64,
        registered: Option<i64>,
        register: &dyn Fn(i64, Vec<String>),
    ) -> (Vec<String>, Vec<String>) {
        for host in &self.hosts {
            if let Some(pid) = host.server(table, &self.home)
                && registered != Some(pid)
            {
                register(pid, Vec::new());
            }
        }
        (Vec::new(), Vec::new())
    }
}

/// Turns a host's state shows in flight while its server does not run here: none.
pub fn turns_without_server(
    _table: &[Proc],
    _home: &Path,
    _hosts: &[Box<dyn Host>],
    _now: i64,
    _ended: &[SavedTurn],
) -> Vec<String> {
    Vec::new()
}

/// Host:base:turn → when first seen in flight.
pub type TurnSeen = Mutex<HashMap<String, i64>>;

/// Turns in flight in a known host whose server runs here: none.
pub fn turns_in_flight(
    _table: &[Proc],
    _home: &Path,
    _hosts: &[Box<dyn Host>],
    _now: i64,
    _seen: &TurnSeen,
) -> Vec<String> {
    Vec::new()
}

/// Each process under the server's CPU time at the last lookings.
pub type HostSeen = HashMap<i64, Vec<(i64, i64)>>;

/// The registered host (`/host`).
#[derive(Debug, Clone, PartialEq)]
pub struct Registered {
    pub pid: i64,
    pub providers: Vec<String>,
    pub servers: Vec<Vec<String>>,
}

/// Work under the registered host's server: none is counted while no host is known.
pub fn host_work_of(
    _table: &[ProcessRow],
    _host: &Registered,
    _before: &HostSeen,
    _now: i64,
) -> (Vec<String>, HostSeen) {
    (Vec::new(), HostSeen::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    // No host is known: nothing is found running, settled, put back, counted as work or said in flight, and nothing
    // is read from the home or written to it; a save's turns record is written with no turn.
    #[test]
    fn no_agent_host_is_known() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("state")).unwrap();
        assert!(hosts().is_empty() && processes().is_empty() && process_table().is_empty());
        let (said, left) = settle_hosts(state.path(), "s", home.path(), &hosts(), &processes);
        assert!(said.is_empty() && left.is_empty());
        assert!(settled_hosts(state.path(), "s").is_empty());
        assert_eq!(
            check_home(
                home.path(),
                false,
                Duration::from_millis(HOME_CHECK_MS),
                chrono::Utc::now()
            ),
            ["the home's live-written state: checked, nothing there"]
        );
        assert!(tool_servers(home.path(), &[home.path().to_path_buf()]).is_empty());
        assert!(turns_ended_on_source(state.path()).is_empty());
        assert!(turns_without_server(&[], home.path(), &hosts(), 0, &[]).is_empty());
        assert!(turns_in_flight(&[], home.path(), &hosts(), 0, &TurnSeen::default()).is_empty());
        let registered = Registered {
            pid: 1,
            providers: vec![],
            servers: vec![],
        };
        assert_eq!(
            host_work_of(&[], &registered, &HostSeen::new(), 0),
            (vec![], HostSeen::new())
        );
        let tender = HostTender::new(state.path().into(), "s".into(), home.path().into(), hosts());
        let asked = std::sync::atomic::AtomicBool::new(false);
        let tended = tender.tend(&[], 0, None, &|_, _| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        assert_eq!(tended, (vec![], vec![]));
        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(record_turns_at_save(state.path(), "s", home.path(), &hosts(), 0).is_empty());
        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(state.path().join(super::super::settle::TURNS_AT_SAVE))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (record["sandbox"].as_str(), record["turns"].clone()),
            (Some("s"), json!([]))
        );
        // The home is as it was.
        let left_in_home: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left_in_home, [std::ffi::OsString::from("state")]);
    }
}
