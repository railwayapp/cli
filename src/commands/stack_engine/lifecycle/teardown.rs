//! The teardown prepare: what a machine does for itself when its host is about to stop it. The take
//! shells beside it are git.rs's.
//!
//! The host runs the script the engine wrote where `--prepare-stop-file` named, if it exists, for at most 30 s before
//! it captures the disk; how it ends decides nothing there. So nothing here refuses or hangs: four steps, each with its own limit, each tried
//! whatever became of the one before, and what was done is written in the project's state
//! (`.railway/local/machine/teardown.json`):
//!
//!   1. the work in progress is committed to `refs/railway/wip/<branch>` (10 s), in an index of its own;
//!   2. the workload containers are force-removed without waiting (10 s);
//!   3. `sync` (5 s);
//!   4. the capture's manifest, by the shell the daemon left beside the record (what is left of 26 s, 15 s at most,
//!      not begun with less than 2 s), and only when steps 2 and 3 ended well. The capture's own earlier manifest,
//!      and the old single file, are removed FIRST, so a prepare cut anywhere leaves none.
//!   5. With `--stop-docker` on the prepare's own line (and `--may-stop-docker` on a dedicated machine): Docker's
//!      engine stopped.
//!
//! It never asks the daemon and never takes the lock. The file runs this same binary: `railway stack serve --dir
//! <root> --prepare-stop --machine-id <id>`, the machine's id riding in the file because the host runs it with no
//! other context. [`super::durable`] sends such a process here before anything of a daemon starts.
//!
//! Every git process of the snapshot is killed at the step's limit (`git::with_deadline`), so a
//! snapshot cut short writes no ref.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::super::names;
use super::LifecycleError;

/// The whole prepare, from its start: step 4 gets what is left of this.
pub const TEARDOWN_BUDGET_MS: u64 = 26_000;
const WHOLE_MOST_MS: u64 = 15_000;
const WHOLE_LEAST_MS: u64 = 2_000;
/// The most the engine's stop may take of the prepare's time.
const ENGINE_MOST_MS: u64 = 8_000;

/// Each step's limit, and the whole prepare's (`None`: [`TEARDOWN_BUDGET_MS`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub snapshot_ms: u64,
    pub containers_ms: u64,
    pub sync_ms: u64,
    pub budget_ms: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            snapshot_ms: 10_000,
            containers_ms: 10_000,
            sync_ms: 5_000,
            budget_ms: None,
        }
    }
}

/// `<project>/.railway/local/machine/<name>`, where the prepare writes (names.rs): inside the project's state.
fn own_file(root: &Path, name: &str) -> PathBuf {
    names::machine_file(root, name)
}

/// The shell step 4 runs, written by the daemon.
pub fn teardown_whole_file(root: &Path) -> PathBuf {
    own_file(root, "teardown-whole.sh")
}

/// The manifest a save writes last, the old single file.
pub fn saved_manifest_file(root: &Path) -> PathBuf {
    own_file(root, "template-whole")
}

/// The machine's id with only its letters and digits, or `unknown`.
pub fn capture_token(machine_id: &str) -> String {
    let token: String = machine_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if token.is_empty() {
        "unknown".into()
    } else {
        token
    }
}

/// The manifest of ONE teardown capture: `template-whole.capture.<token>`.
pub fn capture_manifest_file(root: &Path, machine_id: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}.capture.{}",
        saved_manifest_file(root).display(),
        capture_token(machine_id)
    ))
}

/// The record of the last prepare on this disk.
pub fn teardown_file(root: &Path) -> PathBuf {
    own_file(root, "teardown.json")
}

/// Step 5 is asked for on the prepare's own line (`--stop-docker`); no file switches it.
fn stop_engine_asked() -> bool {
    super::super::base::settings::get().stop_docker
}

/// The quiet step is asked for on the prepare's own line (`--quiet-writers`); no file switches it.
fn seal_quiet_asked() -> bool {
    super::super::base::settings::get().quiet_writers
}

/// One step of the record (`TeardownStep`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeardownStep {
    pub step: String,
    pub ok: bool,
    pub ms: u64,
    pub detail: String,
}

/// The record of a prepare, as written beside the workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeardownRecord {
    pub kind: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quieted: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_out: Option<Vec<String>>,
    pub steps: Vec<TeardownStep>,
}

/// The record, when it is one: `.railway/local/machine/teardown.json` of kind `railway.teardown`.
pub fn read_teardown(root: &Path) -> Option<TeardownRecord> {
    let record: TeardownRecord = super::super::base::file::read_json(&teardown_file(root))?;
    names::is_kind(Some(&record.kind), "teardown").then_some(record)
}

/// The record as `/state.teardown` says it: the whole file, as read.
pub fn teardown_state(root: &Path) -> Option<serde_json::Value> {
    read_teardown(root).and_then(|record| serde_json::to_value(record).ok())
}

use super::cut;

/// Seconds with one decimal, a whole number without its `.0`.
fn secs1(ms: f64) -> String {
    let v = (ms / 100.0).round() / 10.0;
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// SIGSTOP the status refresher and the daemon by their own files' pids. What was stopped, by name.
pub fn quiet_own_writers(
    local: &Path,
    kill: &dyn Fn(i32, nix::sys::signal::Signal) -> bool,
) -> Vec<String> {
    let me = std::process::id() as i32;
    let pid_in = |file: PathBuf, read: &dyn Fn(&str) -> Option<i64>| -> Option<i32> {
        let text = std::fs::read_to_string(file).ok()?;
        let pid = read(&text)?;
        (pid > 1 && pid != i64::from(me) && pid <= i64::from(i32::MAX)).then_some(pid as i32)
    };
    let feed = pid_in(local.join("feed.pid"), &|text| {
        text.split('\n').next()?.trim().parse().ok()
    });
    let daemon = pid_in(
        crate::commands::stack_engine::base::paths::record_file(local),
        &|text| {
            serde_json::from_str::<serde_json::Value>(text)
                .ok()?
                .get("pid")?
                .as_i64()
        },
    );
    let mut stopped = vec![];
    for (name, pid) in [("the status refresher", feed), ("the daemon", daemon)] {
        let Some(pid) = pid else { continue };
        if kill(pid, nix::sys::signal::Signal::SIGSTOP) {
            stopped.push(format!("{name} (pid {pid})"));
        }
    }
    stopped
}

/// Sends `signal` to `pid` only when it is the engine that holds this workspace's lock (`identity::holds_workspace`):
/// a pid read from a file in the project may name any process of the person's.
fn stop_if_engine(state_dir: &Path, pid: i32, signal: nix::sys::signal::Signal) -> bool {
    super::identity::holds_workspace(state_dir, i64::from(pid))
        && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal).is_ok()
}

/// What the engine's stop came to.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub ok: bool,
    pub detail: String,
}

/// Runs a program with its arguments for at most the given time: its exit code, `None` when it was cut or did not
/// start.
pub type RunBounded = Box<dyn Fn(&str, &[&str], Duration) -> Option<i32> + Send + Sync>;

/// [`stop_engine`]'s seams.
pub struct EngineDeps {
    pub run: RunBounded,
    pub pid: Box<dyn Fn() -> Option<i32> + Send + Sync>,
    pub alive: Box<dyn Fn(i32) -> bool + Send + Sync>,
    pub kill: Box<dyn Fn(i32) + Send + Sync>,
    pub pause: Box<dyn Fn(Duration) + Send + Sync>,
}

impl EngineDeps {
    pub fn machine() -> Self {
        Self {
            run: Box::new(run_bounded_blocking),
            pid: Box::new(|| {
                std::fs::read_to_string("/var/run/docker.pid")
                    .ok()?
                    .trim()
                    .parse()
                    .ok()
                    .filter(|p: &i32| *p > 0)
            }),
            alive: Box::new(|pid| Path::new(&format!("/proc/{pid}")).exists()),
            kill: Box::new(|pid| {
                // A process already gone is the aim.
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }),
            pause: Box::new(std::thread::sleep),
        }
    }
}

/// A command run to its end or killed at `timeout`; its exit, `None` when it was killed or could not start.
fn run_bounded_blocking(command: &str, args: &[&str], timeout: Duration) -> Option<i32> {
    // systemctl, service and the like: a cleared environment; the system bus they talk to is at its fixed path.
    let mut command = super::super::base::launch::std_command(command, &[], &[]);
    command.args(args);
    match super::super::base::launch::run_within(command, Some(timeout)) {
        super::super::base::launch::Ended::Exited { status, .. } => Some(status),
        _ => None,
    }
}

/// Docker's engine stopped by its service manager, else by a TERM to its pid; waits until it is gone,
/// at most `timeout`. Never panics.
pub fn stop_engine(timeout: Duration, deps: &EngineDeps) -> Said {
    let began = Instant::now();
    let Some(pid) = (deps.pid)().filter(|pid| (deps.alive)(*pid)) else {
        return Said {
            ok: true,
            detail: "the engine was not running".into(),
        };
    };
    let managed = (deps.run)(
        "systemctl",
        &["stop", "docker.socket", "docker.service"],
        timeout
            .saturating_sub(Duration::from_millis(500))
            .max(Duration::from_millis(1)),
    ) == Some(0);
    if !managed && (deps.alive)(pid) {
        (deps.kill)(pid);
    }
    while (deps.alive)(pid) && began.elapsed() < timeout {
        (deps.pause)(Duration::from_millis(100));
    }
    let ms = began.elapsed().as_millis() as u64;
    if (deps.alive)(pid) {
        Said {
            ok: false,
            detail: format!(
                "the engine (pid {pid}) was still running after {} s: its files may be in flight when the disk is taken",
                secs1(ms as f64)
            ),
        }
    } else {
        Said {
            ok: true,
            detail: format!(
                "the engine (pid {pid}) stopped {} in {ms} ms",
                if managed {
                    "by its service"
                } else {
                    "at a TERM"
                }
            ),
        }
    }
}

/// The removal step's seam: the workspace root and the step's limit.
pub type RemoveFn = Arc<
    dyn Fn(
            String,
            Duration,
        ) -> futures::future::BoxFuture<'static, super::super::docker::RemovedWorkload>
        + Send
        + Sync,
>;
/// The snapshot step's seam: the root, `W/`, the generation (blocking; run off the runtime).
pub type SnapshotFn =
    Arc<dyn Fn(PathBuf, PathBuf, Option<u64>) -> super::super::git::SnapshotResult + Send + Sync>;

/// The engine's stop within the given time (step 5's seam).
pub type StopEngineFn = Arc<dyn Fn(Duration) -> Result<Said, LifecycleError> + Send + Sync>;
/// The engine's own writers of the workspace at the root, stopped; what was stopped, by name (the quiet step's seam).
pub type QuietFn = Arc<dyn Fn(&Path) -> Vec<String> + Send + Sync>;

/// [`teardown_prepare`]'s seams. Each `None` is the machine's own.
#[derive(Default, Clone)]
pub struct Deps {
    pub remove_containers: Option<RemoveFn>,
    pub machine_id: Option<String>,
    pub stop_engine: Option<StopEngineFn>,
    pub quiet_own_writers: Option<QuietFn>,
    pub snapshot: Option<SnapshotFn>,
    /// The program run for the sync steps (`sync`).
    pub sync: Option<String>,
    /// The engine's state directory (`None`: where this process's flags put it, `base::paths::state_dir`).
    pub state_dir: Option<PathBuf>,
    /// Whether the machine may be stopped (`None`: `--may-stop-docker` on a dedicated machine). The quiet step and the
    /// engine's stop run only in one.
    pub may_stop_docker: Option<bool>,
    /// Whether the quiet step is asked for (`None`: `--quiet-writers`).
    pub quiet_writers: Option<bool>,
    /// Whether step 5 is asked for (`None`: `--stop-docker`).
    pub stop_docker: Option<bool>,
}

fn real_snapshot(
    root: PathBuf,
    state_dir: PathBuf,
    generation: Option<u64>,
) -> super::super::git::SnapshotResult {
    let mut options = super::super::git::SnapshotOptions::new(&state_dir);
    options.index = "teardown.index";
    options.generation = generation;
    super::super::git::take_snapshot(&root, &options)
}

/// A program run to its end, or killed (SIGKILL) at `limit`. `Err`: it was
/// cut or could not start; `Ok(code)` otherwise. Stdout and stderr come back for the whole step.
async fn run_bounded(
    program: &str,
    args: &[&str],
    limit: Duration,
) -> (Result<i32, ()>, String, String) {
    // Runs only on a machine, where a child keeps the machine's environment (Docker's settings included).
    let mut command = super::super::base::launch::tokio_command(program, &[], &[]);
    command.args(args);
    match super::super::base::launch::output_within(command, None, Some(limit)).await {
        super::super::base::launch::Ended::Exited {
            status,
            stdout,
            stderr,
        } => (Ok(status), stdout, stderr),
        _ => (Err(()), String::new(), String::new()),
    }
}

struct Writer {
    file: PathBuf,
}

impl Writer {
    /// The record on the disk, whole and synced before it replaces the last one.
    fn write(&self, record: &TeardownRecord) {
        let Ok(text) = serde_json::to_string_pretty(record) else {
            return;
        };
        // Best effort: the prepare never fails, and the record is only read afterwards.
        let _ = crate::commands::stack_engine::base::file::write_private(
            &self.file,
            format!("{text}\n"),
        );
    }
}

fn step_of(name: &str, ok: bool, ms: u64, detail: &str) -> TeardownStep {
    TeardownStep {
        step: name.into(),
        ok,
        ms,
        detail: cut(detail, 300),
    }
}

/// Said when the capture is left without a manifest.
const UNREAD: &str = "the capture holds no manifest: its resume reads it as a crash image (checked and reinstalled, slower)";

/// `path` with `suffix` appended to its last component.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

/// Seconds of a step's limit, rounded, as the record says them.
fn whole_secs(ms: u64) -> u64 {
    (ms as f64 / 1000.0).round() as u64
}

/// One run of the prepare: what it was given, and the record it keeps on the disk as it goes.
struct Prepare<'a> {
    root: &'a Path,
    limits: Limits,
    deps: Deps,
    started: Instant,
    budget: u64,
    /// The single manifest file, and this take's own beside it.
    single: PathBuf,
    own: PathBuf,
    record: TeardownRecord,
    writer: Writer,
}

/// Runs the steps on the workspace at `root`. Never fails; returns what it recorded.
pub async fn teardown_prepare(root: &Path, limits: Limits, deps: Deps) -> TeardownRecord {
    let mut prepare = Prepare::begin(root, limits, deps);
    prepare.snapshot().await;
    prepare.remove_containers().await;
    prepare.quiet_own_writers();
    prepare.sync().await;
    prepare.write_whole().await;
    prepare.stop_engine().await;
    prepare.record
}

impl<'a> Prepare<'a> {
    /// Removes the stale manifests and writes the record's first form, before any step is tried.
    fn begin(root: &'a Path, limits: Limits, deps: Deps) -> Self {
        let started = Instant::now();
        let budget = limits.budget_ms.unwrap_or(TEARDOWN_BUDGET_MS);
        // The machine's identity, as the file's own line gives it (`--machine-id`).
        let machine_id = deps
            .machine_id
            .clone()
            .or_else(|| super::super::base::settings::get().machine_id)
            .unwrap_or_default();
        // This take's own manifest from an earlier prepare, and the old single file, are nobody's now: removed first.
        let single = saved_manifest_file(root);
        let own = with_suffix(&single, &format!(".capture.{}", capture_token(&machine_id)));
        for stale in [
            own.clone(),
            with_suffix(&own, ".at"),
            with_suffix(&own, ".mark"),
            with_suffix(&own, ".tmp"),
            single.clone(),
            with_suffix(&single, ".at"),
            with_suffix(&single, ".tmp"),
        ] {
            // Most are absent; one that cannot be removed is caught by the whole step's own check.
            let _ = std::fs::remove_file(stale);
        }
        let record = TeardownRecord {
            kind: names::kind("teardown"),
            started_at: super::iso(super::now_ms()),
            finished_at: None,
            quieted: None,
            machine_id: (!machine_id.is_empty()).then(|| machine_id.clone()),
            generation: None,
            branch: None,
            commit: None,
            left_out: None,
            steps: vec![],
        };
        let writer = Writer {
            file: teardown_file(root),
        };
        // On disk before anything is tried: a prepare cut short has said that it began.
        writer.write(&record);
        Self {
            root,
            limits,
            deps,
            started,
            budget,
            single,
            own,
            record,
            writer,
        }
    }

    /// The engine's state directory, where its flags put it (`--state-in-project`).
    fn state_dir(&self) -> PathBuf {
        self.deps
            .state_dir
            .clone()
            .unwrap_or_else(|| super::super::base::paths::state_dir(self.root))
    }

    /// Whether the prepare may stop parts of the machine (its writers, its Docker): it knows its machine's id, and the
    /// engine was started with `--may-stop-docker` on a dedicated machine.
    fn may_stop_docker(&self) -> bool {
        self.record.machine_id.is_some()
            && self
                .deps
                .may_stop_docker
                .unwrap_or_else(|| super::super::base::settings::get().stops_docker())
    }

    /// Adds a finished step to the record and writes it.
    fn push(&mut self, name: &str, ok: bool, began: Instant, detail: &str) {
        self.record.steps.push(step_of(
            name,
            ok,
            began.elapsed().as_millis() as u64,
            detail,
        ));
        self.writer.write(&self.record);
    }

    /// Replaces the step last pushed (one written as begun) and writes the record.
    fn settle_last(&mut self, step: TeardownStep) {
        self.replace_last(step);
        self.writer.write(&self.record);
    }

    /// Replaces the step last pushed; with none pushed, the step is added.
    fn replace_last(&mut self, step: TeardownStep) {
        match self.record.steps.last_mut() {
            Some(last) => *last = step,
            None => self.record.steps.push(step),
        }
    }

    /// What is left of the prepare's time, less `reserve_ms`, at most `most_ms`.
    fn left_ms(&self, most_ms: u64, reserve_ms: i64) -> i64 {
        (most_ms as i64)
            .min(self.budget as i64 - self.started.elapsed().as_millis() as i64 - reserve_ms)
    }

    /// 1. The snapshot, in an index of its own.
    async fn snapshot(&mut self) {
        let began = Instant::now();
        let state_dir = self.state_dir().join("workspace");
        self.record.generation = std::fs::read_to_string(state_dir.join("workspace.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|v| v.get("generation").and_then(serde_json::Value::as_u64))
            .filter(|g| *g > 0);
        let snapshot = self
            .deps
            .snapshot
            .clone()
            .unwrap_or_else(|| Arc::new(real_snapshot));
        let (r, s, g) = (self.root.to_path_buf(), state_dir, self.record.generation);
        let limit = Duration::from_millis(self.limits.snapshot_ms);
        // Every git of the snapshot is killed at the step's limit: a snapshot cut short
        // writes no ref, since the ref is its last step.
        let deadline = Instant::now() + limit;
        let taken = tokio::time::timeout(
            limit + Duration::from_millis(500),
            tokio::task::spawn_blocking(move || {
                super::super::git::with_deadline(deadline, || snapshot(r, s, g))
            }),
        )
        .await;
        let late = format!(
            "not finished in {} s; the files are on the disk as files",
            whole_secs(self.limits.snapshot_ms)
        );
        let (ok, detail) = match taken {
            Err(_) => (false, late),
            Ok(Err(error)) => (
                false,
                format!("{error}; the files are on the disk as files"),
            ),
            Ok(Ok(taken)) => {
                if !taken.branch.is_empty() {
                    self.record.branch = Some(taken.branch.clone());
                }
                self.record.commit = taken.commit.clone();
                if !taken.left_out.is_empty() {
                    self.record.left_out = Some(taken.left_out.clone());
                }
                snapshot_said(&taken, began.elapsed() >= limit, late)
            }
        };
        self.push("snapshot", ok, began, &detail);
    }

    /// 2. The workload containers, force-removed.
    async fn remove_containers(&mut self) {
        let began = Instant::now();
        let remove = self.deps.remove_containers.clone().unwrap_or_else(|| {
            Arc::new(|root: String, limit: Duration| {
                Box::pin(async move {
                    super::super::docker::remove_workload_containers(
                        &root,
                        limit,
                        &super::super::docker::real_bounded(),
                    )
                    .await
                })
            })
        });
        let limit = Duration::from_millis(self.limits.containers_ms);
        let removed = tokio::time::timeout(
            limit + Duration::from_millis(500),
            remove(self.root.to_string_lossy().to_string(), limit),
        )
        .await;
        let (ok, detail) = match removed {
            Err(_) => (
                false,
                format!(
                    "not finished in {} s",
                    whole_secs(self.limits.containers_ms)
                ),
            ),
            Ok(removed) if removed.ok => (
                true,
                if removed.removed.is_empty() {
                    "none to remove".into()
                } else {
                    format!("removed {}", removed.removed.join(", "))
                },
            ),
            Ok(removed) => (
                false,
                removed
                    .detail
                    .unwrap_or_else(|| "could not be removed".into()),
            ),
        };
        self.push("containers", ok, began, &detail);
    }

    /// With `--quiet-writers`: the engine's own writers of the root are stopped before the sync. Only in a machine.
    fn quiet_own_writers(&mut self) {
        if !(self.deps.quiet_writers.unwrap_or_else(seal_quiet_asked)) || !self.may_stop_docker() {
            return;
        }
        let quieted = match &self.deps.quiet_own_writers {
            Some(quiet) => quiet(self.root),
            None => {
                let state = self.state_dir();
                quiet_own_writers(&state, &|pid, signal| stop_if_engine(&state, pid, signal))
            }
        };
        if !quieted.is_empty() {
            self.record.quieted = Some(quieted);
        }
    }

    fn sync_program(&self) -> String {
        self.deps.sync.clone().unwrap_or_else(|| "sync".into())
    }

    /// 3. `sync`: what the record says of it is on the disk before it, assumed, then corrected.
    async fn sync(&mut self) {
        let began = Instant::now();
        self.record.steps.push(step_of("sync", true, 0, "synced"));
        self.record.finished_at = Some(super::iso(super::now_ms()));
        self.writer.write(&self.record);
        let (synced, _, _) = run_bounded(
            &self.sync_program(),
            &[],
            Duration::from_millis(self.limits.sync_ms),
        )
        .await;
        let ms = began.elapsed().as_millis() as u64;
        if let Some(last) = self.record.steps.last_mut() {
            last.ms = ms;
        }
        match synced {
            Ok(0) => {}
            Ok(code) => {
                self.settle_last(step_of("sync", false, ms, &format!("sync exited {code}")));
            }
            Err(()) => {
                let detail = format!("not finished in {} s", whole_secs(self.limits.sync_ms));
                self.settle_last(step_of("sync", false, ms, &detail));
            }
        }
    }

    /// Step 4, the capture's manifest, when the daemon left its shell, and only after a sound removal and sync.
    async fn write_whole(&mut self) {
        let shell = teardown_whole_file(self.root);
        if !shell.exists() {
            return;
        }
        let unsound = self
            .record
            .steps
            .iter()
            .find(|s| (s.step == "containers" || s.step == "sync") && !s.ok)
            .cloned();
        if let Some(unsound) = unsound {
            let detail = format!(
                "not written: the {} step did not end well ({}), so nothing is vouched for; {UNREAD}",
                unsound.step,
                cut(&unsound.detail, 120)
            );
            self.record.steps.push(step_of("whole", false, 0, &detail));
            self.writer.write(&self.record);
            return;
        }
        let left = self.left_ms(WHOLE_MOST_MS, 0);
        if left < WHOLE_LEAST_MS as i64 {
            let detail = format!(
                "not begun: {} s were left of the prepare's time; {UNREAD}",
                secs1(left.max(0) as f64)
            );
            self.record.steps.push(step_of("whole", false, 0, &detail));
            self.writer.write(&self.record);
            return;
        }
        let began = Instant::now();
        self.record.steps.push(step_of(
            "whole",
            false,
            0,
            &format!("begun and not finished; {UNREAD}"),
        ));
        self.writer.write(&self.record);
        let shell_path = shell.to_string_lossy().to_string();
        let (ran, stdout, stderr) =
            run_bounded("sh", &[&shell_path], Duration::from_millis(left as u64)).await;
        let said = cut(
            &stdout
                .trim()
                .split('\n')
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            200,
        );
        let ok = ran == Ok(0) && self.own.exists();
        let detail = if ok {
            format!("the capture's manifest is written ({said})")
        } else {
            format!("{}; {UNREAD}", whole_failure(ran, &said, &stderr, left))
        };
        self.replace_last(step_of(
            "whole",
            ok,
            began.elapsed().as_millis() as u64,
            &detail,
        ));
        // A manifest that is there after a step that did not end well is not one to trust.
        if !ok {
            self.remove_manifests();
        }
        self.writer.write(&self.record);
    }

    /// Removes this take's manifest and the single file, with their time marks.
    fn remove_manifests(&self) {
        for file in [
            self.own.clone(),
            with_suffix(&self.own, ".at"),
            self.single.clone(),
            with_suffix(&self.single, ".at"),
        ] {
            // Absent is the aim; a file that cannot be removed has nothing better to be done for it here.
            let _ = std::fs::remove_file(file);
        }
    }

    /// Step 5, with `--stop-docker`: the engine stopped, last, and the disk synced once more.
    /// Only in a machine: Docker's engine on a person's machine is never stopped from here.
    async fn stop_engine(&mut self) {
        if !(self.deps.stop_docker.unwrap_or_else(stop_engine_asked)) || !self.may_stop_docker() {
            return;
        }
        let left = self.left_ms(ENGINE_MOST_MS, 1000);
        if left < 1000 {
            let detail = format!(
                "not begun: {} s were left of the prepare's time; the engine runs on as before",
                secs1(left.max(0) as f64)
            );
            self.record.steps.push(step_of("engine", false, 0, &detail));
            self.writer.write(&self.record);
            return;
        }
        let began = Instant::now();
        self.record
            .steps
            .push(step_of("engine", false, 0, "begun and not finished"));
        self.writer.write(&self.record);
        let limit = Duration::from_millis(left as u64);
        let stop = self.deps.stop_engine.clone();
        let stopped = tokio::task::spawn_blocking(move || match stop {
            Some(stop) => stop(limit),
            None => Ok(stop_engine(limit, &EngineDeps::machine())),
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string().into()));
        let said = stopped.unwrap_or_else(|detail| Said {
            ok: false,
            detail: detail.into(),
        });
        self.settle_last(step_of(
            "engine",
            said.ok,
            began.elapsed().as_millis() as u64,
            &said.detail,
        ));
        // The last sync is best effort: the engine's stop is already recorded, and nothing follows it.
        let _ = run_bounded(
            &self.sync_program(),
            &[],
            Duration::from_millis(self.limits.sync_ms),
        )
        .await;
    }
}

/// What the snapshot step says of a snapshot that ran: `late` when it ran past its limit.
fn snapshot_said(
    taken: &super::super::git::SnapshotResult,
    past_limit: bool,
    late: String,
) -> (bool, String) {
    if let Some(error) = &taken.error {
        let why = if past_limit {
            late.trim_end_matches("; the files are on the disk as files")
                .to_string()
        } else {
            error.clone()
        };
        return (false, format!("{why}; the files are on the disk as files"));
    }
    if past_limit {
        return (false, late);
    }
    if taken.branch.is_empty() {
        return (false, "no branch is checked out here (not a repository, or a detached HEAD): nothing was committed; the files are on the disk as files".into());
    }
    match &taken.commit {
        Some(commit) => (
            true,
            format!(
                "work in progress on {} is {} at {}",
                taken.branch,
                cut(commit, 12),
                taken.reference.clone().unwrap_or_default()
            ),
        ),
        None => (
            true,
            format!(
                "nothing in progress on {}: its commits say it all",
                taken.branch
            ),
        ),
    }
}

/// Why the capture's shell did not vouch for the disk.
fn whole_failure(ran: Result<i32, ()>, said: &str, stderr: &str, left_ms: i64) -> String {
    match ran {
        Err(()) => format!("not finished in {} s", secs1(left_ms as f64)),
        Ok(47) => format!("the disk was still being written ({said})"),
        Ok(code) => {
            let tail = if said.is_empty() {
                stderr
                    .trim()
                    .split('\n')
                    .next_back()
                    .unwrap_or("")
                    .to_string()
            } else {
                said.to_string()
            };
            format!("exit {code} ({})", cut(&tail, 200))
        }
    }
}

use super::super::git::sh_quote as quote;

/// The flags this engine was started with that its prepare needs too: who the machine is, whether it is dedicated,
/// where the state and the caller's records are, leave to stop its Docker, and which of the prepare's own steps were
/// asked for.
fn settings_flags(machine_id: &str) -> String {
    flags_of(&super::super::base::settings::get(), machine_id)
}

/// [`settings_flags`] for the settings given.
fn flags_of(settings: &super::super::base::settings::Settings, machine_id: &str) -> String {
    let mut flags = String::new();
    if !machine_id.is_empty() {
        flags.push_str(&format!(" --machine-id {}", quote(machine_id)));
    }
    if settings.dedicated {
        flags.push_str(" --dedicated-machine");
    }
    if settings.state_in_project {
        flags.push_str(" --state-in-project");
    }
    if let Some(dir) = &settings.records_dir {
        flags.push_str(&format!(" --records-dir {}", quote(&dir.to_string_lossy())));
    }
    for file in &settings.snapshot_files {
        flags.push_str(&format!(
            " --snapshot-file {}",
            quote(&file.to_string_lossy())
        ));
    }
    for store in &settings.snapshot_stores {
        flags.push_str(&format!(
            " --snapshot-store {}",
            quote(&store.to_string_lossy())
        ));
    }
    if settings.may_stop_docker {
        flags.push_str(" --may-stop-docker");
    }
    if settings.stop_docker {
        flags.push_str(" --stop-docker");
    }
    if settings.quiet_writers {
        flags.push_str(" --quiet-writers");
    }
    if let Some(secs) = settings.prepare_stop_deadline_secs {
        flags.push_str(&format!(" --deadline-secs {secs}"));
    }
    flags
}

/// The file the machine runs: this binary as the prepare, on the workspace at `root`, with the engine's own flags
/// ([`settings_flags`]) and any the caller adds when it runs the file (`"$@"`). `sh`, because that is all the caller
/// promises. The machine's id rides in the file.
pub fn pre_teardown_script(root: &Path, machine_id: &str, exe: &Path) -> String {
    [
        "#!/bin/sh".to_string(),
        "# Written by the Railway CLI (railway stack serve), to be run before this machine stops: the work in progress".into(),
        "# is committed, workload containers are removed, the disk is synced. Best effort; what was done is in".into(),
        "# the project's state, .railway/local/machine/teardown.json.".into(),
        format!("exec {} stack serve --dir {} --prepare-stop{} \"$@\"", quote(&exe.to_string_lossy()), quote(&root.to_string_lossy()), settings_flags(machine_id)),
        String::new(),
    ]
    .join("\n")
}

/// Writes the machine's prepare-to-stop file for the workspace at `root` (and step 4's shell beside the
/// record when given, rewritten only when it changed). False, changing nothing more, where it cannot.
pub fn install_teardown_prepare(
    root: &Path,
    file: &Path,
    whole: Option<&str>,
    machine_id: &str,
    exe: &Path,
) -> bool {
    use crate::commands::stack_engine::base::file::write_atomic as write;
    let done = (|| -> std::io::Result<()> {
        if let Some(whole) = whole {
            let shell = teardown_whole_file(root);
            if std::fs::read_to_string(&shell).ok().as_deref() != Some(whole) {
                write(&shell, whole, 0o700)?;
            }
        }
        let script = pre_teardown_script(root, machine_id, exe);
        if std::fs::read_to_string(file).ok().as_deref() == Some(script.as_str()) {
            return Ok(());
        }
        write(file, &script, 0o755)
    })();
    done.is_ok()
}

/// The shell step 4 runs in a machine: the client's own manifest shell for a capture of this
/// machine, its workspace and its stores (the plan's mounts and each `--snapshot-store`), written to this take's own
/// file.
pub fn capture_whole_shell(root: &Path, slug: &str, machine_id: &str, mounts: &[String]) -> String {
    let stores = super::super::git::take_stores(mounts.iter().cloned());
    let _ = slug;
    let vouched = super::super::git::vouched_for(root, "capture", &stores);
    let own = capture_manifest_file(root, machine_id);
    format!(
        "{}\n",
        super::super::git::whole_write_shell(
            machine_id,
            "capture",
            &vouched,
            10,
            &own.to_string_lossy(),
            1.0
        )
    )
}

/// The steps' whole budget under a deadline of `secs`: two seconds less, so the record is written before the end.
pub fn budget_for(deadline_secs: Option<u64>) -> Option<u64> {
    deadline_secs.map(|secs| secs.saturating_sub(2).max(1) * 1000)
}

/// The file's own process (the script's entry): the prepare on `root`, its lines printed, `Err` when a step failed.
/// With `--deadline-secs`, this process is gone by then whatever it is doing; without it, nothing ends it early.
pub async fn run_as_prepare(root: &Path) -> anyhow::Result<String> {
    let deadline = super::super::base::settings::get().deadline_secs;
    if let Some(secs) = deadline {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            std::process::exit(1);
        });
    }
    let limits = Limits {
        budget_ms: budget_for(deadline).map(|b| b.min(TEARDOWN_BUDGET_MS)),
        ..Limits::default()
    };
    let deps = Deps {
        machine_id: super::super::base::settings::get().machine_id,
        ..Default::default()
    };
    let record = teardown_prepare(root, limits, deps).await;
    let mut out = String::new();
    for step in &record.steps {
        out.push_str(&format!(
            "{} {} ({} ms): {}\n",
            if step.ok { "ok" } else { "FAILED" },
            step.step,
            step.ms,
            step.detail
        ));
    }
    print!("{out}");
    if record.steps.iter().all(|s| s.ok) {
        Ok("prepared".into())
    } else {
        anyhow::bail!("the teardown prepare did not end well")
    }
}

#[cfg(test)]
mod tests {
    //! The teardown prepare never refuses and never hangs; its last step writes the capture's own manifest; it stops
    //! the engine last; and the Docker-free half of the prepare as a machine runs it.
    use super::super::testkit::{git, scratch};
    use super::*;
    use std::sync::Mutex;

    fn removed_ok() -> RemoveFn {
        Arc::new(|_, _| {
            Box::pin(async {
                super::super::super::docker::RemovedWorkload {
                    ok: true,
                    removed: vec![],
                    detail: None,
                }
            })
        })
    }

    fn base(s: &super::super::testkit::Scratch) -> Deps {
        Deps {
            remove_containers: Some(removed_ok()),
            state_dir: Some(s.root.join(".railway/local")),
            may_stop_docker: Some(true),
            ..Default::default()
        }
    }

    fn steps(record: &TeardownRecord) -> Vec<String> {
        record
            .steps
            .iter()
            .map(|s| format!("{}:{}", s.step, s.ok))
            .collect()
    }

    // "the teardown prepare never refuses and never hangs": git, Docker and sync hang; each is cut at its own limit.
    #[tokio::test]
    async fn never_refuses_and_never_hangs() {
        let s = scratch();
        std::fs::write(s.root.join("src/f1.ts"), "changed\n").unwrap();
        let bin = s.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let hang = bin.join("hang");
        std::fs::write(&hang, "#!/bin/sh\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let deps = Deps {
            snapshot: Some(Arc::new(|_, _, _| {
                std::thread::sleep(Duration::from_secs(2));
                super::super::super::git::SnapshotResult::default()
            })),
            remove_containers: Some(Arc::new(|_, _| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    super::super::super::docker::RemovedWorkload {
                        ok: true,
                        removed: vec![],
                        detail: None,
                    }
                })
            })),
            sync: Some(hang.to_string_lossy().to_string()),
            ..Default::default()
        };
        let began = Instant::now();
        let record = teardown_prepare(
            &s.root,
            Limits {
                snapshot_ms: 300,
                containers_ms: 300,
                sync_ms: 300,
                budget_ms: None,
            },
            deps,
        )
        .await;
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "three hung steps ended in {:?}",
            began.elapsed()
        );
        assert_eq!(
            steps(&record),
            ["snapshot:false", "containers:false", "sync:false"]
        );
        assert!(
            record.steps[0].detail.contains("on the disk as files"),
            "{}",
            record.steps[0].detail
        );
        assert_eq!(git(&s.root, &["for-each-ref", "refs/railway"]), "");
        assert_eq!(
            read_teardown(&s.root)
                .unwrap()
                .steps
                .iter()
                .map(|s| s.ok)
                .collect::<Vec<_>>(),
            [false, false, false]
        );
        // Not a repository at all, no Docker: recorded, and the sync still runs.
        let plain = s.dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let second = teardown_prepare(
            &plain,
            Limits::default(),
            Deps {
                remove_containers: Some(Arc::new(|_, _| {
                    Box::pin(async {
                        super::super::super::docker::RemovedWorkload {
                            ok: false,
                            removed: vec![],
                            detail: Some("Cannot connect to the Docker daemon".into()),
                        }
                    })
                })),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            steps(&second),
            ["snapshot:false", "containers:false", "sync:true"]
        );
        assert!(second.steps[1].detail.contains("Cannot connect"));
        assert!(second.finished_at.is_some());
        // A place the file cannot be written: install says so and nothing breaks.
        assert!(!install_teardown_prepare(
            &s.root,
            Path::new("/proc/nowhere/pre-teardown"),
            None,
            "",
            Path::new("/bin/true")
        ));
        drop(s);
    }

    // The Docker-free half of the teardown prepare, as a machine runs it: the work in progress is a commit the
    // capture holds (a secret-named file left out), parent HEAD, by an index of its own while the daemon's is
    // locked; the user's index and tree as they were; the record; installing again changes nothing.
    #[tokio::test]
    async fn the_work_in_progress_is_a_commit_and_the_record_says_it() {
        let s = scratch();
        git(&s.root, &["checkout", "-q", "-b", "work-1"]);
        std::fs::write(
            s.root.join("src/f0.ts"),
            "export const v1 = 'unsaved work';\n",
        )
        .unwrap();
        std::fs::write(s.root.join("src/new.ts"), "export {};\n").unwrap();
        std::fs::write(s.root.join(".env"), "TOKEN=never\n").unwrap();
        let w = s.root.join(".railway/local/workspace");
        std::fs::create_dir_all(&w).unwrap();
        std::fs::write(w.join("snapshot.index.lock"), "").unwrap();
        std::fs::write(w.join("workspace.json"), r#"{"generation":7}"#).unwrap();
        let record = teardown_prepare(
            &s.root,
            Limits::default(),
            Deps {
                machine_id: Some("machine-1".into()),
                ..base(&s)
            },
        )
        .await;
        assert_eq!(
            steps(&record),
            ["snapshot:true", "containers:true", "sync:true"],
            "{record:?}"
        );
        let wip = "refs/railway/wip/work-1";
        assert_eq!(Some(git(&s.root, &["rev-parse", wip])), record.commit);
        assert_eq!(
            git(&s.root, &["rev-parse", &format!("{wip}^")]),
            git(&s.root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            git(&s.root, &["show", &format!("{wip}:src/f0.ts")]),
            "export const v1 = 'unsaved work';"
        );
        let tree = git(&s.root, &["ls-tree", "-r", "--name-only", wip]);
        let named: Vec<&str> = tree
            .split('\n')
            .filter(|n| *n == ".env" || *n == "src/new.ts" || n.starts_with(".railway/"))
            .collect();
        assert_eq!(named, ["src/new.ts"]);
        // (testkit's `git` trims its output, so the first line's leading space goes.)
        let mut status: Vec<String> = git(&s.root, &["status", "--porcelain"])
            .split('\n')
            .map(|l| l.trim().to_string())
            .collect();
        status.sort();
        assert_eq!(
            status,
            ["?? .env", "?? .railway/", "?? src/new.ts", "M src/f0.ts"]
        );
        let read = read_teardown(&s.root).unwrap();
        assert_eq!(
            (
                read.finished_at.is_some(),
                read.machine_id.as_deref(),
                read.branch.as_deref(),
                read.generation,
                read.left_out.clone()
            ),
            (
                true,
                Some("machine-1"),
                Some("work-1"),
                Some(7),
                Some(vec![".env".to_string()])
            )
        );
        assert_eq!(
            teardown_file(&s.root),
            s.root.join(".railway/local/machine/teardown.json")
        );
        assert_eq!(read.kind, "railway.teardown");
        // Installed, executable; installing again changes nothing.
        let file = s.dir.join("etc/pre-teardown");
        assert!(install_teardown_prepare(
            &s.root,
            &file,
            None,
            "machine-1",
            Path::new("/usr/local/bin/railway")
        ));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o111,
            0o111
        );
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(install_teardown_prepare(
            &s.root,
            &file,
            None,
            "machine-1",
            Path::new("/usr/local/bin/railway")
        ));
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("--machine-id 'machine-1'")
                && text.contains(&format!("--dir '{}'", s.root.display())),
            "{text}"
        );
        assert!(!pre_teardown_script(&s.root, "", Path::new("/x")).contains("machine-1"));
    }

    const LIMITS: Limits = Limits {
        snapshot_ms: 5000,
        containers_ms: 5000,
        sync_ms: 5000,
        budget_ms: None,
    };

    /// A workspace whose capture is the `whole` step's: this take's manifest, the older single one, and another
    /// take's, which no step of this take may touch.
    struct Capture {
        s: super::super::testkit::Scratch,
        manifest: PathBuf,
        old: PathBuf,
        saves_own: PathBuf,
        file: PathBuf,
    }

    impl Capture {
        fn new() -> Self {
            let s = scratch();
            let manifest = capture_manifest_file(&s.root, "machine-1");
            let old = saved_manifest_file(&s.root);
            let saves_own = PathBuf::from(format!("{}.save.0123456789ab", old.display()));
            let file = s.dir.join("etc/pre-teardown");
            Capture {
                s,
                manifest,
                old,
                saves_own,
                file,
            }
        }
        /// The daemon's shell for the `whole` step.
        fn shell(&self, script: &str) -> bool {
            let exe = Path::new("/usr/local/bin/railway");
            install_teardown_prepare(&self.s.root, &self.file, Some(script), "machine-1", exe)
        }
        /// A shell that writes this take's manifest and ends well.
        fn writes(&self) -> String {
            let m = self.manifest.display();
            format!("echo \"save machine-1 capture\" > '{m}'; echo waited_s=1; echo whole_ms=3\n")
        }
        /// Earlier manifests on the disk, then the prepare, told the machine.
        async fn run(&self, limits: Limits, deps: Deps) -> TeardownRecord {
            std::fs::create_dir_all(self.manifest.parent().unwrap()).unwrap();
            std::fs::write(&self.manifest, "save old capture\n").unwrap();
            std::fs::write(&self.old, "save old automatic\n").unwrap();
            std::fs::write(&self.saves_own, "save machine-1 automatic\n").unwrap();
            let deps = Deps {
                machine_id: Some("machine-1".into()),
                ..deps
            };
            teardown_prepare(&self.s.root, limits, deps).await
        }
    }

    // "the teardown prepare's last step writes the capture's own manifest (one manifest per take) …": with no shell,
    // three steps and this take's earlier manifests removed; with the daemon's shell, run last, its manifest is the
    // capture's, told the machine by the file; another take's manifest is left as it is.
    #[tokio::test]
    async fn the_last_step_writes_the_captures_own_manifest() {
        let c = Capture::new();
        let three = c.run(LIMITS, base(&c.s)).await;
        let names: Vec<&str> = three.steps.iter().map(|s| s.step.as_str()).collect();
        assert_eq!(names, ["snapshot", "containers", "sync"]);
        assert_eq!(
            (c.manifest.exists(), c.old.exists(), c.saves_own.exists()),
            (false, false, true)
        );
        assert!(c.shell(&c.writes()));
        assert!(teardown_whole_file(&c.s.root).exists());
        let installed = std::fs::read_to_string(&c.file).unwrap();
        assert!(
            installed.contains("--machine-id 'machine-1'"),
            "{installed}"
        );
        let whole = c.run(LIMITS, base(&c.s)).await;
        assert_eq!(
            (whole.machine_id.as_deref(), steps(&whole).join(" ")),
            (
                Some("machine-1"),
                "snapshot:true containers:true sync:true whole:true".to_string()
            )
        );
        let read = |file: &PathBuf| std::fs::read_to_string(file).unwrap();
        assert_eq!(
            (read(&c.manifest), read(&c.saves_own)),
            (
                "save machine-1 capture\n".into(),
                "save machine-1 automatic\n".into()
            )
        );
        assert!(!PathBuf::from(format!("{}.capture.unknown", c.old.display())).exists());
    }

    // Cut inside the step, or no time left to begin it: no manifest, new or old, and the record names the step.
    #[tokio::test]
    async fn a_capture_cut_short_leaves_no_manifest() {
        let c = Capture::new();
        c.shell(&format!(
            "sleep 30; echo late > '{}'\n",
            c.manifest.display()
        ));
        let began = Instant::now();
        let cut_short = c
            .run(
                Limits {
                    budget_ms: Some(2600),
                    ..LIMITS
                },
                base(&c.s),
            )
            .await;
        assert!(began.elapsed() < Duration::from_secs(8));
        assert_eq!((cut_short.steps[3].ok, c.manifest.exists()), (false, false));
        let recorded = read_teardown(&c.s.root).unwrap();
        let names: Vec<&str> = recorded.steps.iter().map(|s| s.step.as_str()).collect();
        assert_eq!(names, ["snapshot", "containers", "sync", "whole"]);
        let none = c
            .run(
                Limits {
                    budget_ms: Some(1),
                    ..LIMITS
                },
                base(&c.s),
            )
            .await;
        assert_eq!((none.steps[3].ok, c.manifest.exists()), (false, false));
    }

    // A shell that ends badly (the disk still being written: exit 47; another exit; one that writes nothing): no
    // manifest of this take is left, not even one it wrote; another take's is. And a container step that did not
    // end well: the shell is not run, nothing is vouched for.
    #[tokio::test]
    async fn a_capture_step_that_did_not_end_well_leaves_no_manifest() {
        let c = Capture::new();
        let m = c.manifest.display().to_string();
        let at = PathBuf::from(format!("{m}.at"));
        for script in [
            "echo \"whole=moving /work/app/x\"; exit 47\n".to_string(),
            format!("echo \"save machine-1 capture\" > '{m}'; exit 3\n"),
            "echo waited_s=1\n".to_string(),
        ] {
            c.shell(&script);
            std::fs::write(&at, "").unwrap();
            let ran = c.run(LIMITS, base(&c.s)).await;
            assert_eq!(
                (
                    ran.steps[3].ok,
                    c.manifest.exists(),
                    at.exists(),
                    c.old.exists(),
                    c.saves_own.exists()
                ),
                (false, false, false, false, true),
                "{script}"
            );
        }
        c.shell(&c.writes());
        let unsound = Deps {
            remove_containers: Some(Arc::new(|_, _| {
                Box::pin(async {
                    super::super::super::docker::RemovedWorkload {
                        ok: false,
                        removed: vec![],
                        detail: Some("docker did not answer in time (5 of 5 were paused)".into()),
                    }
                })
            })),
            ..Default::default()
        };
        let unsound = c.run(LIMITS, unsound).await;
        assert_eq!(
            steps(&unsound),
            [
                "snapshot:true",
                "containers:false",
                "sync:true",
                "whole:false"
            ]
        );
        assert!(!c.manifest.exists());
    }

    // "the prepare stops the engine last, only behind its switch …".
    #[tokio::test]
    async fn the_engine_is_stopped_last_only_behind_its_switch() {
        let s = scratch();
        let limits = Limits {
            snapshot_ms: 5000,
            containers_ms: 2000,
            sync_ms: 5000,
            budget_ms: None,
        };
        let called = Arc::new(Mutex::new(0u32));
        // `asked`: `--stop-docker` on the prepare's line. A file named as the old switch is not one.
        std::fs::create_dir_all(names::machine_dir(&s.root)).unwrap();
        std::fs::write(names::machine_file(&s.root, "teardown-stop-engine"), "").unwrap();
        let with_stop =
            |stop: Arc<dyn Fn(Duration) -> Result<Said, LifecycleError> + Send + Sync>,
             asked: bool| Deps {
                machine_id: Some("machine-e".into()),
                stop_engine: Some(stop),
                stop_docker: Some(asked),
                ..base(&s)
            };
        let c = called.clone();
        let off = teardown_prepare(
            &s.root,
            limits,
            with_stop(
                Arc::new(move |_| {
                    *c.lock().unwrap() += 1;
                    Ok(Said {
                        ok: true,
                        detail: String::new(),
                    })
                }),
                false,
            ),
        )
        .await;
        assert_eq!(
            (
                off.steps.iter().any(|s| s.step == "engine"),
                *called.lock().unwrap()
            ),
            (false, 0)
        );
        let c = called.clone();
        let on = teardown_prepare(
            &s.root,
            limits,
            with_stop(
                Arc::new(move |left| {
                    *c.lock().unwrap() += 1;
                    Ok(Said {
                        ok: true,
                        detail: format!(
                            "the engine (pid 7) stopped at a TERM in 12 ms; {} ms were its",
                            left.as_millis()
                        ),
                    })
                }),
                true,
            ),
        )
        .await;
        let last = on.steps.last().unwrap();
        assert_eq!(
            (last.step.as_str(), last.ok, *called.lock().unwrap()),
            ("engine", true, 1)
        );
        assert!(
            last.detail
                .contains("stopped at a TERM in 12 ms; 8000 ms were its"),
            "{}",
            last.detail
        );
        assert_eq!(
            read_teardown(&s.root).unwrap().steps.last().unwrap().step,
            "engine"
        );
        let stuck = teardown_prepare(
            &s.root,
            limits,
            with_stop(
                Arc::new(|_| {
                    Ok(Said {
                        ok: false,
                        detail: "the engine (pid 7) was still running after 8 s".into(),
                    })
                }),
                true,
            ),
        )
        .await;
        assert_eq!(
            (
                stuck.steps.last().unwrap().step.as_str(),
                stuck.steps.last().unwrap().ok
            ),
            ("engine", false)
        );
        let threw = teardown_prepare(
            &s.root,
            limits,
            with_stop(Arc::new(|_| Err("no such process".into())), true),
        )
        .await;
        assert_eq!(
            (
                threw.steps.last().unwrap().ok,
                threw.steps.last().unwrap().detail.as_str()
            ),
            (false, "no such process")
        );
        let c = called.clone();
        let late = teardown_prepare(
            &s.root,
            Limits {
                budget_ms: Some(1500),
                ..limits
            },
            with_stop(
                Arc::new(move |_| {
                    *c.lock().unwrap() += 100;
                    Ok(Said {
                        ok: true,
                        detail: String::new(),
                    })
                }),
                true,
            ),
        )
        .await;
        assert!(late.steps.last().unwrap().detail.starts_with("not begun: "));
        assert!(
            *called.lock().unwrap() < 100,
            "not called with no time left"
        );
        // The stop itself.
        let deps = |pid: Option<i32>,
                    alive: Arc<Mutex<bool>>,
                    run_ok: bool,
                    killed: Arc<Mutex<Vec<i32>>>| {
            let (a1, a2, a3) = (alive.clone(), alive.clone(), alive.clone());
            EngineDeps {
                run: Box::new(move |command, args, _| {
                    assert_eq!(
                        (command, args),
                        (
                            "systemctl",
                            &["stop", "docker.socket", "docker.service"][..]
                        )
                    );
                    if run_ok {
                        *a1.lock().unwrap() = false;
                        Some(0)
                    } else {
                        Some(1)
                    }
                }),
                pid: Box::new(move || pid),
                alive: Box::new(move |_| *a2.lock().unwrap()),
                kill: Box::new(move |pid| killed.lock().unwrap().push(pid)),
                pause: Box::new(move |_| *a3.lock().unwrap() = false),
            }
        };
        let killed = Arc::new(Mutex::new(vec![]));
        assert_eq!(
            stop_engine(
                Duration::from_secs(1),
                &deps(None, Arc::new(Mutex::new(true)), true, killed.clone())
            ),
            Said {
                ok: true,
                detail: "the engine was not running".into()
            }
        );
        let by_service = stop_engine(
            Duration::from_secs(1),
            &deps(Some(7), Arc::new(Mutex::new(true)), true, killed.clone()),
        );
        assert!(
            by_service
                .detail
                .starts_with("the engine (pid 7) stopped by its service in ")
                && by_service.detail.ends_with(" ms"),
            "{}",
            by_service.detail
        );
        assert!(
            killed.lock().unwrap().is_empty(),
            "no TERM when the service stopped it"
        );
        let by_term = stop_engine(
            Duration::from_secs(1),
            &deps(Some(7), Arc::new(Mutex::new(true)), false, killed.clone()),
        );
        assert_eq!(
            (
                by_term.ok,
                killed.lock().unwrap().clone(),
                by_term.detail.contains("stopped at a TERM")
            ),
            (true, vec![7], true)
        );
        let never = stop_engine(
            Duration::from_millis(250),
            &EngineDeps {
                run: Box::new(|_, _, _| Some(1)),
                pid: Box::new(|| Some(7)),
                alive: Box::new(|_| true),
                kill: Box::new(|_| {}),
                pause: Box::new(|_| std::thread::sleep(Duration::from_millis(60))),
            },
        );
        assert_eq!(
            (never.ok, never.detail.contains("was still running after")),
            (false, true)
        );
    }

    // No snapshot ref is written by a snapshot cut short: a git still running at the deadline is killed and says so.
    #[test]
    fn a_git_past_its_deadline_is_killed() {
        let s = scratch();
        let began = Instant::now();
        let ran = super::super::super::git::with_deadline(
            Instant::now() + Duration::from_millis(200),
            || {
                super::super::super::git::git_in(&s.root, &["-c", "alias.slow=!sleep 5", "slow"])
                    .run()
            },
        );
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "cut at its deadline: {:?}",
            began.elapsed()
        );
        assert!(
            !ran.ok && ran.err.contains("killed at the deadline"),
            "{ran:?}"
        );
        // Outside the deadline git runs as before.
        assert!(
            super::super::super::git::git_in(&s.root, &["rev-parse", "HEAD"])
                .run()
                .ok
        );
    }

    // The prepare-to-stop script carries every setting the prepare acts on, so a step the engine was started for
    // (stopping Docker, quieting its writers) can run through it, and the prepare finds the engine's state and records
    // where the engine keeps them. The caller may add flags of its own when it runs the file.
    #[test]
    fn the_prepare_script_carries_every_setting_the_prepare_needs() {
        let settings = super::super::super::base::settings::Settings {
            dedicated: true,
            state_in_project: true,
            records_dir: Some(PathBuf::from("/records dir")),
            snapshot_files: vec![PathBuf::from("/etc/app.conf")],
            snapshot_stores: vec![PathBuf::from("/data")],
            may_stop_docker: true,
            stop_docker: true,
            quiet_writers: true,
            prepare_stop_deadline_secs: Some(20),
            ..Default::default()
        };
        let flags = flags_of(&settings, "m-1");
        for want in [
            " --machine-id 'm-1'",
            " --dedicated-machine",
            " --state-in-project",
            " --records-dir '/records dir'",
            " --snapshot-file '/etc/app.conf'",
            " --snapshot-store '/data'",
            " --may-stop-docker",
            " --stop-docker",
            " --quiet-writers",
            " --deadline-secs 20",
        ] {
            assert!(flags.contains(want), "{want} is not in {flags}");
        }
        assert_eq!(flags_of(&Default::default(), ""), "");
        let script = pre_teardown_script(Path::new("/w/app"), "m-1", Path::new("/bin/railway"));
        assert!(
            script.trim_end().ends_with(r#" "$@""#),
            "the caller's own flags are passed on: {script}"
        );
    }

    #[test]
    fn quiet_stops_the_refresher_and_the_daemon_by_their_files() {
        let s = scratch();
        let local = s.root.join(".railway/local");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("feed.pid"), "4242\nmachine\n").unwrap();
        std::fs::write(local.join("engine.json"), r#"{"pid":4343}"#).unwrap();
        let sent = Mutex::new(vec![]);
        let stopped = quiet_own_writers(&local, &|pid, signal| {
            sent.lock().unwrap().push((pid, signal));
            true
        });
        assert_eq!(
            stopped,
            ["the status refresher (pid 4242)", "the daemon (pid 4343)"]
        );
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .all(|(_, s)| *s == nix::sys::signal::Signal::SIGSTOP)
        );
    }

    #[test]
    fn a_pid_from_a_file_is_stopped_only_when_it_is_an_engine() {
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i32::try_from(other.id()).unwrap();
        // A workspace no engine holds, and one held by this test (another process than `pid`).
        let state = tempfile::tempdir().unwrap();
        assert!(!stop_if_engine(
            state.path(),
            pid,
            nix::sys::signal::Signal::SIGSTOP
        ));
        let _held = super::super::identity::hold_workspace(state.path())
            .unwrap()
            .unwrap();
        assert!(!stop_if_engine(
            state.path(),
            pid,
            nix::sys::signal::Signal::SIGSTOP
        ));
        let stat = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&stat.stdout)
                .trim_start()
                .starts_with('T')
        );
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[tokio::test]
    async fn without_a_machine_id_nothing_is_stopped() {
        let s = scratch();
        let called = Arc::new(Mutex::new(0u32));
        let (stop, quiet) = (called.clone(), called.clone());
        let record = teardown_prepare(
            &s.root,
            LIMITS,
            Deps {
                stop_engine: Some(Arc::new(move |_| {
                    *stop.lock().unwrap() += 1;
                    Ok(Said {
                        ok: true,
                        detail: String::new(),
                    })
                })),
                quiet_own_writers: Some(Arc::new(move |_| {
                    *quiet.lock().unwrap() += 1;
                    vec!["the daemon (pid 1)".into()]
                })),
                stop_docker: Some(true),
                quiet_writers: Some(true),
                ..base(&s)
            },
        )
        .await;
        assert_eq!(record.machine_id, None);
        assert!(!record.steps.iter().any(|s| s.step == "engine"));
        assert_eq!((record.quieted, *called.lock().unwrap()), (None, 0));
    }
}
