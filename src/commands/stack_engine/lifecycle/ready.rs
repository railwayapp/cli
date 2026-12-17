//! The clone and the ready procedure: the manifest, a caller's up awaited, what `/state` says, the data a copy
//! holds, and `/rebind`.
//!
//! A disk is a copy when `W/manifest.json` names another machine than the engine's `--machine-id`, or (a manifest that
//! names none) when its settle mark `W/settled-for` does. Until the ready procedure has run, the lock is
//! `preparing` and nothing is served. Every step can be run again; `failed` is terminal.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::types::LockState;
use super::{
    Lifecycle, LifecycleError, Obj, Outcome, Reply, Step, StepTimer, body_obj, first_line, iso,
    now_ms, safe_id,
};
use crate::commands::stack_engine::base::file::write_private;
use crate::commands::stack_engine::base::pattern::compile;

/// The ready step that settles a copy; a failure of it is what `/state` calls "not claimed".
pub const SETTLE_STEP: &str = "settle what the clone carried";
/// The settle's mark, the second copy detector.
pub const MARK_FILE: &str = "settled-for";

/// What a clone's data is to the commands that ran once on the source's (`DataIs`).
/// A ready procedure always says `Copy` (a clone's data is its source's); the other words are read from older disks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DataIs {
    Same,
    Copy,
    Fresh,
    Unknown,
}

/// What the last ready procedure took the data to be, who said, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataSaid {
    pub is: DataIs,
    pub by: String,
    pub why: String,
}

/// `W/manifest.json`: what the machine says of itself. Fields the engine does not know are kept as they were.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<DataSaid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Step>,
    #[serde(flatten)]
    pub extra: Obj,
}

/// The kernel's words for a filesystem it will not trust.
fn disk_damage(detail: &str) -> Option<String> {
    let re = compile(
        r"(?i)structure needs cleaning|input/output error|read-only file system|bad message|filesystem (?:is )?corrupt",
    );
    re.find(detail).map(|m| m.as_str().to_lowercase())
}

/// A git command's result.
#[derive(Debug, Clone, Default)]
pub struct GitRan {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

/// How long one git of the ready procedure or the seal may run before it is killed.
const GIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// `git` in `root` through the workspace's runner ([`git::git_in`]): hooks off, no prompt, optional locks off,
/// killed at [`GIT_LIMIT`].
pub async fn git(root: &Path, args: &[&str]) -> GitRan {
    let root = root.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let ran = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + GIT_LIMIT;
        super::super::git::with_deadline(deadline, || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            super::super::git::git_in(&root, &args)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .run()
        })
    })
    .await;
    match ran {
        Ok(ran) => GitRan {
            ok: ran.ok,
            out: ran.out,
            err: ran.err,
        },
        Err(error) => GitRan {
            ok: false,
            out: String::new(),
            err: error.to_string(),
        },
    }
}

/// Lock files git left (`index.lock`, `HEAD.lock`, refs' locks).
pub fn git_locks(root: &Path) -> Vec<String> {
    fn walk(top: &Path, dir: &Path, depth: u32, found: &mut Vec<String>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if name.ends_with(".lock") {
                found.push(path.display().to_string());
            } else if depth < 6 && (name == "refs" || dir != top) && path.is_dir() {
                walk(top, &path, depth + 1, found);
            }
        }
    }
    let top = root.join(".git");
    let mut found = vec![];
    walk(&top, &top, 0, &mut found);
    found
}

/// The branch, `HEAD` when detached, `""` with no repository.
pub fn branch_now(root: &Path) -> String {
    let dir = root.join(".git");
    if let Ok(head) = std::fs::read_to_string(dir.join("HEAD")) {
        let head = head.trim();
        if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
            let packed = std::fs::read_to_string(dir.join("packed-refs"))
                .map(|text| {
                    text.lines()
                        .any(|line| line.ends_with(&format!(" refs/heads/{branch}")))
                })
                .unwrap_or(false);
            if dir.join("refs/heads").join(branch).exists() || packed {
                return branch.to_string();
            }
        } else if (40..=64).contains(&head.len())
            && head
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return "HEAD".into();
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let ran = super::super::git::with_deadline(deadline, || {
        super::super::git::git_in(root, &["rev-parse", "--abbrev-ref", "HEAD"]).run()
    });
    if ran.ok { ran.out } else { String::new() }
}

/// A clone waiting for its caller's up (`awaitingUp`).
#[derive(Debug, Clone, PartialEq)]
pub struct AwaitingUp {
    pub since: i64,
    pub failed: Option<String>,
    /// A bring-up of the daemon's own (`own_up_began`), not a caller's. Failed, the next change builds again
    /// (`may_build`), as later generations do; a build that goes well ends it (generation.rs `settle`).
    pub own: bool,
}

/// Why the workspace is not ready while a caller's up is awaited.
pub fn not_up_yet(awaiting: &AwaitingUp) -> String {
    match &awaiting.failed {
        Some(failed) => format!(
            "not ready: the bring-up of this machine's services failed ({failed}). Bring them up again; nothing is checked or run against services that did not come up"
        ),
        None => format!(
            "not ready: this machine's services are being started by its caller's own bring-up, begun {} s ago; nothing is checked or run before that ends",
            ((now_ms() - awaiting.since) as f64 / 1000.0).round() as i64
        ),
    }
}

/// `/ready`'s body.
#[derive(Debug, Clone, Default)]
pub struct ReadyAsk {
    pub kind_clone: bool,
    pub id: Option<String>,
    /// `/rebind`: the daemon starts the services itself; `true` waits for the start.
    pub own: Option<bool>,
}

impl Lifecycle {
    fn manifest_file(&self) -> PathBuf {
        self.opts.state_dir.join("manifest.json")
    }

    /// `W/manifest.json` as it is (`{}` when it cannot be read).
    pub fn manifest(&self) -> Manifest {
        std::fs::read_to_string(self.manifest_file())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Written whole, indented, atomically.
    pub(crate) fn write_manifest(&self, next: &Manifest) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(next).map_err(std::io::Error::other)?;
        write_private(&self.manifest_file(), format!("{text}\n"))
    }

    /// This daemon's own id into a manifest that names none; said in `/state` when it fails.
    pub(crate) fn name_manifest(&self) {
        let Some(machine) = &self.opts.machine else {
            return;
        };
        let manifest = self.manifest();
        if manifest.machine_id.is_some() {
            self.st().unnamed = None;
            return;
        }
        let result = self.write_manifest(&Manifest {
            machine_id: Some(machine.id.clone()),
            ..manifest
        });
        self.st().unnamed = result.err().map(|error| {
            format!(
                "this machine's id could not be written into its manifest ({}): a copy of this disk would name no source; tried again each time a build or an apply ends",
                first_line(&error.to_string(), 200)
            )
        });
    }

    /// `start`: before anything is served, the state the disk says this daemon is in.
    pub fn start(self: &Arc<Self>) {
        // A directory that cannot be made fails the first reply written into it, which says why.
        let _ = std::fs::create_dir_all(self.opts.state_dir.join("replies"));
        let applied = self.read_applied();
        let manifest = self.manifest();
        let here = self.opts.machine.as_ref().map(|s| s.id.clone());
        let counted = std::fs::read_to_string(self.opts.state_dir.join("workspace.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v.get("generation").and_then(Value::as_u64))
            .unwrap_or(0);
        let mut name = false;
        {
            let mut st = self.st();
            st.applied = applied.applied;
            st.failure = applied.failure;
            st.generation = st.generation.max(counted);
            if let Some(failed) = &manifest.failed {
                st.lock = LockState::Failed;
                st.step = Some(failed.clone());
            } else if manifest.preparing == Some(true) {
                st.lock = LockState::Preparing;
                st.step = Some(Step::new(
                    0,
                    "the ready procedure was interrupted; the next /ready completes it",
                ));
            } else if let (Some(here), Some(named)) = (&here, &manifest.machine_id) {
                if named != here {
                    st.lock = LockState::Preparing;
                    st.step = Some(Step::new(
                        0,
                        format!(
                            "this disk is a copy of {}: waiting for the ready procedure",
                            short(named)
                        ),
                    ));
                }
            } else if let Some(here) = &here {
                let marked = std::fs::read_to_string(self.opts.state_dir.join(MARK_FILE))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !marked.is_empty() && marked != *here {
                    st.lock = LockState::Preparing;
                    st.step = Some(Step::new(
                        0,
                        format!(
                            "this disk is a copy of {} (by its settle mark; its manifest named no machine): waiting for the ready procedure",
                            short(&marked)
                        ),
                    ));
                } else {
                    name = true;
                }
            }
        }
        if name {
            self.name_manifest();
        }
        {
            let mut st = self.st();
            self.take_lock(&mut st);
        }
        // Stopped by its caller before this daemon began (`/down`): it stays stopped.
        self.read_stopped();
        if let Some(here) = &here
            && self.lock() != LockState::Failed
            && let Err(reason) = self.hooks.settle_copy(here)
        {
            let step = Step::failed(0, SETTLE_STEP, reason.into());
            {
                let mut st = self.st();
                st.lock = LockState::Failed;
                st.step = Some(step.clone());
            }
            // Best effort: the lock in memory says failed; a successor without the file settles again and fails the same way.
            let _ = self.write_manifest(&Manifest {
                failed: Some(step),
                ..self.manifest()
            });
        }
        let (applied, generation) = {
            let st = self.st();
            (st.applied, st.generation)
        };
        if applied == 0 {
            self.settle(generation, &Outcome::ok());
        } else if generation > applied {
            self.st().wanted = generation;
            self.hooks.pump();
        }
        let restart = {
            let mut st = self.st();
            let restart = st.down && st.lock == LockState::Open;
            if restart {
                st.wanted = st.wanted.max(st.generation);
                if st
                    .failure
                    .as_ref()
                    .is_some_and(|f| f.generation <= st.generation)
                {
                    self.clear_failure(&mut st);
                }
            }
            restart
        };
        if restart {
            self.kick();
        }
        if !self.st().sealers.is_empty() {
            self.arm_sealers();
        }
        self.wake();
    }

    /// `/state`'s fields of the seal: frozen, its holders, those whose time ran out, a fall back.
    fn insert_seal_state(st: &super::State, out: &mut Obj) {
        if st.frozen {
            out.insert("frozen".into(), json!({ "durable": st.durable }));
        }
        if !st.sealers.is_empty() {
            out.insert("sealHolders".into(), Self::sealers_said(st));
        }
        if !st.lapsed.is_empty() {
            let rows: Vec<Value> = st
                .lapsed
                .iter()
                .map(|row| {
                    let mut said = Obj::new();
                    said.insert("by".into(), json!(row.by));
                    if !row.token.is_empty() {
                        said.insert(
                            "token".into(),
                            json!(row.token.chars().take(12).collect::<String>()),
                        );
                    }
                    said.insert("at".into(), json!(iso(row.at)));
                    Value::Object(said)
                })
                .collect();
            out.insert("sealLapsed".into(), Value::Array(rows));
        }
        if let (Some(fell), LockState::Sealed) = (&st.fell_back, st.lock) {
            out.insert("sealFellBack".into(), json!(fell));
        }
    }

    /// The lifecycle's part of `/state` (`state`), with state.rs's fields from [`super::Hooks::state_extra`].
    pub fn state(&self) -> Obj {
        let manifest = self.manifest();
        let session = self.hooks.session();
        let alive = session.as_ref().map(|_| self.work_in_hand(now_ms()));
        let not_started = self.hooks.not_started();
        let st = self.st();
        let mut out = Obj::new();
        out.insert("lock".into(), json!(st.lock));
        if let Some(data) = &manifest.data {
            out.insert(
                "data".into(),
                serde_json::to_value(data).unwrap_or(Value::Null),
            );
        }
        if st.down {
            out.insert("down".into(), json!(true));
        }
        if let Some(stopped) = Self::stopped_state(&st) {
            out.insert("servicesStopped".into(), stopped);
        }
        if let Some(awaiting) = &st.awaiting_up {
            match &awaiting.failed {
                Some(failed) => {
                    out.insert("bringUpFailed".into(), json!(failed));
                }
                None => {
                    out.insert("awaitingUp".into(), json!({ "since": iso(awaiting.since) }));
                }
            }
            out.insert("notReady".into(), json!(not_up_yet(awaiting)));
        }
        Self::insert_seal_state(&st, &mut out);
        // The supervisor's refusals, the newest ten.
        if let Some(rows) = not_started_said(&not_started) {
            out.insert("notStarted".into(), rows);
        }
        // How each service's restart policy stands, a
        // give-up included. Absent when nothing was restarted.
        if let Some(restarts) = self.hooks.restarts_said() {
            out.insert("restarts".into(), restarts);
        }
        if let Some(unnamed) = &st.unnamed {
            out.insert("manifestUnnamed".into(), json!(unnamed));
        }
        if let Some(said) = self.guard.get().and_then(|record| record.said()) {
            out.insert("guard".into(), super::super::stack::guard::said_json(&said));
        }
        if let (LockState::Sealing, Some(since), Some(waiting)) =
            (st.lock, st.seal_wait_since, Self::in_hand(&st))
        {
            out.insert(
                "sealing".into(),
                json!({ "waitingFor": waiting, "forMs": now_ms() - since }),
            );
        }
        if let (true, Some(failed)) = (st.down, &st.start_failed) {
            out.insert("startFailed".into(), failed.clone());
        }
        if let Some(interrupted) = &st.interrupted {
            out.insert("interrupted".into(), json!(interrupted));
        }
        if let Some(carried) = self.opts.machine.as_ref().and_then(|s| {
            super::settle::carried_state(&self.opts.state_dir, &s.id, st.lock, st.step.as_ref())
        }) {
            out.insert("adopted".into(), carried);
        }
        if let (Some(session), Some(alive)) = (session, alive) {
            out.insert("alive".into(), alive_said(session, alive));
        }
        if let Some(step) = &st.step {
            out.insert(
                "step".into(),
                serde_json::to_value(step).unwrap_or(Value::Null),
            );
        }
        // While the clone is still preparing (a refusal) or failed (its ready procedure failed): not once it is open.
        if let Some(failed) = st
            .rebind_failed
            .as_ref()
            .filter(|_| matches!(st.lock, LockState::Preparing | LockState::Failed))
        {
            out.insert("rebindFailed".into(), failed.clone());
        }
        out.insert(
            "manifest".into(),
            serde_json::to_value(&manifest).unwrap_or(json!({})),
        );
        // `snapshotFailed` while the newest snapshot failed.
        if let Some(failed) = st
            .last_snapshot
            .as_ref()
            .and_then(|(generation, error)| snapshot_failed_said(*generation, error.as_deref()?))
        {
            out.insert("snapshotFailed".into(), failed);
        }
        if let Some(teardown) = self.hooks.teardown() {
            out.insert("teardown".into(), teardown);
        }
        if let Some(moved) = &st.head_moved {
            out.insert("headMoved".into(), json!(moved));
        }
        if !st.since_seal.is_empty() {
            out.insert(
                "changedWhileSealed".into(),
                json!(st.since_seal.iter().collect::<Vec<_>>()),
            );
        }
        drop(st);
        for (key, value) in self.hooks.state_extra() {
            out.entry(key).or_insert(value);
        }
        out
    }

    fn fail_ready(&self, n: u32, what: &str, reason: String) -> Obj {
        let step = Step::failed(n, what, reason);
        self.st().step = Some(step.clone());
        self.set_lock(LockState::Failed);
        // Best effort: the lock in memory says failed, and the answer says the step and why.
        let _ = self.write_manifest(&Manifest {
            failed: Some(step),
            ..self.manifest()
        });
        self.state()
    }

    /// Names step `n` and closes the one before it (`at`).
    fn at_step(&self, timer: &mut StepTimer, n: u32, what: &str) {
        {
            let mut st = self.st();
            if let Some(step) = st.step.as_ref().filter(|s| s.n < n) {
                timer.did(format!("{}. {}", step.n, step.what));
            }
            st.step = Some(Step::new(n, what));
        }
        self.wake();
    }

    fn step_what(&self) -> String {
        self.st()
            .step
            .as_ref()
            .map(|s| s.what.clone())
            .unwrap_or_default()
    }

    /// The ready procedure. Callers serialize on `ready_lock`.
    pub async fn ready(self: &Arc<Self>, ask: ReadyAsk) -> Obj {
        let id = ask
            .id
            .clone()
            .or_else(|| self.opts.machine.as_ref().map(|s| s.id.clone()))
            .unwrap_or_default();
        let was = self.manifest();
        let lock = self.lock();
        if lock == LockState::Failed {
            return self.state();
        }
        if !id.is_empty()
            && was.machine_id.as_deref() == Some(id.as_str())
            && was.preparing != Some(true)
            && lock != LockState::Preparing
        {
            return self.state();
        }
        self.set_lock(LockState::Preparing);
        // Best effort: the lock already says preparing; step 7 writes the manifest again and fails if it cannot.
        let _ = self.write_manifest(&Manifest {
            preparing: Some(true),
            ..was.clone()
        });
        let mut timer = StepTimer::new();
        match self.ready_steps(&ask, &id, &was, &mut timer).await {
            Ok(()) => {}
            Err(said) => return said,
        }
        self.at_step(
            &mut timer,
            8,
            "receive the environment's variables from a client",
        );
        if self.hooks.have_variables() == Some(false) {
            return self.state();
        }
        if let Some(wait) = ask.own {
            return self.ready_own_start(wait, timer).await;
        }
        self.ready_start(timer).await
    }

    /// Steps 0 to 7 of the ready procedure. `Err` is the answer of the step that failed.
    async fn ready_steps(
        self: &Arc<Self>,
        ask: &ReadyAsk,
        id: &str,
        was: &Manifest,
        timer: &mut StepTimer,
    ) -> Result<(), Obj> {
        self.settle_step(id, timer)?;
        self.st().step = None;
        self.remove_containers_step(timer).await?;
        self.guard_step(timer).await?;
        self.at_step(timer, 3, "remove stale git lock files");
        for lock in git_locks(&self.opts.root) {
            if let Err(error) = std::fs::remove_file(&lock)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                let what = self.step_what();
                return Err(self.fail_ready(3, &what, error.to_string()));
            }
        }
        let head = self.repository_step(timer).await?;
        self.at_step(timer, 5, "compare HEAD with the HEAD recorded at the seal");
        self.st().head_moved = was
            .head
            .as_ref()
            .filter(|h| !h.is_empty() && **h != head)
            .map(|h| {
                format!(
                    "HEAD moved after the seal: {} → {}",
                    cut(h, 12),
                    cut(&head, 12)
                )
            });
        let branch = self.branch_step(ask, id, was, timer).await?;
        self.ready_manifest_step(id, was, branch, head, timer)
    }

    /// Step 0: the settle, first of all.
    fn settle_step(&self, id: &str, timer: &mut StepTimer) -> Result<(), Obj> {
        let settled = if id.is_empty() {
            Ok(super::Settled::default())
        } else {
            self.hooks.settle_copy(id)
        };
        let settled = settled.map_err(|reason| self.fail_ready(0, SETTLE_STEP, reason.into()))?;
        // The same step ran when this daemon started: here it usually finds the disk settled already and says what
        // that settle cleared.
        let earlier = if settled.copy {
            None
        } else {
            super::settle::last_settle(&self.opts.state_dir, id)
        };
        let cleared = if settled.copy {
            settled.cleared.clone()
        } else {
            earlier.clone().unwrap_or_default()
        };
        timer.did(format!(
            "settle what the clone carried{}: {}",
            if earlier.is_some() {
                " (done when the daemon started)"
            } else {
                ""
            },
            if cleared.is_empty() {
                "nothing".to_string()
            } else {
                cleared.join("; ")
            }
        ));
        Ok(())
    }

    /// Step 1: the workload containers the clone carried, removed without being started. A damaged disk is said so.
    async fn remove_containers_step(&self, timer: &mut StepTimer) -> Result<(), Obj> {
        self.at_step(timer, 1, "remove workload containers without starting them");
        let removed = match self.hooks.remove_containers().await {
            None => super::StepResult {
                ok: true,
                detail: None,
            },
            Some(Ok(r)) => r,
            Some(Err(e)) => super::StepResult {
                ok: false,
                detail: Some(e.into()),
            },
        };
        if removed.ok {
            return Ok(());
        }
        let detail = removed
            .detail
            .unwrap_or_else(|| "a container could not be removed".into());
        let what = self.step_what();
        let Some(damage) = disk_damage(&detail) else {
            return Err(self.fail_ready(1, &what, detail));
        };
        let mut failed = self.fail_ready(1, &what, format!("this disk's filesystem is damaged (the kernel says \"{damage}\" of the engine's own directory): it was not whole when it was taken, whatever its manifest vouches of the trees it names, and it cannot be made ready. Destroy this machine and start again without this capture; the work is in the exported branch. The engine said: {detail}"));
        let step = {
            let mut st = self.st();
            if let Some(step) = st.step.as_mut() {
                step.damaged = true;
            }
            st.step.clone()
        };
        failed.insert(
            "step".into(),
            serde_json::to_value(step).unwrap_or(Value::Null),
        );
        Err(failed)
    }

    /// Step 2: the isolation guard, installed and verified.
    async fn guard_step(&self, timer: &mut StepTimer) -> Result<(), Obj> {
        self.at_step(timer, 2, "install the isolation guard and verify it");
        let guard = match self.hooks.install_guard().await {
            None => super::StepResult {
                ok: true,
                detail: None,
            },
            Some(Ok(r)) => r,
            Some(Err(e)) => super::StepResult {
                ok: false,
                detail: Some(e.into()),
            },
        };
        if guard.ok {
            return Ok(());
        }
        let what = self.step_what();
        Err(self.fail_ready(
            2,
            &what,
            guard
                .detail
                .unwrap_or_else(|| "the guard could not be installed".into()),
        ))
    }

    /// Step 4: the repository reads, and HEAD resolves; `Ok` is HEAD's commit.
    async fn repository_step(&self, timer: &mut StepTimer) -> Result<String, Obj> {
        self.at_step(timer, 4, "git status succeeds and HEAD resolves");
        let status = git(&self.opts.root, &["status", "--porcelain"]).await;
        let head = git(
            &self.opts.root,
            &["rev-parse", "-q", "--verify", "HEAD^{commit}"],
        )
        .await;
        if status.ok && head.ok {
            return Ok(head.out);
        }
        let said = [status.err.as_str(), head.err.as_str()]
            .into_iter()
            .find(|e| !e.is_empty())
            .unwrap_or("the repository cannot be read")
            .to_string();
        let what = self.step_what();
        Err(self.fail_ready(4, &what, first_line(&said, 200)))
    }

    /// Step 6: a clone switches to a branch of its own at HEAD; anything else keeps the branch. `Ok` is the branch.
    async fn branch_step(
        &self,
        ask: &ReadyAsk,
        id: &str,
        was: &Manifest,
        timer: &mut StepTimer,
    ) -> Result<String, Obj> {
        self.at_step(
            timer,
            6,
            if ask.kind_clone {
                "create this clone's own branch at HEAD and switch to it"
            } else {
                "keep the branch"
            },
        );
        let branch = git(&self.opts.root, &["symbolic-ref", "--short", "-q", "HEAD"])
            .await
            .out;
        if !ask.kind_clone {
            return Ok(branch);
        }
        let base = [was.branch.clone().unwrap_or_default(), branch.clone()]
            .into_iter()
            .find(|b| !b.is_empty())
            .unwrap_or_else(|| "work".into());
        let wanted = format!(
            "{base}-{}",
            cut(if id.is_empty() { "clone" } else { id }, 8)
        );
        // The name is made from the manifest's recorded branch, which a cloned disk carries: it is checked as far as
        // git itself would refuse it (a name read as an option).
        if wanted.starts_with('-') {
            let what = self.step_what();
            return Err(self.fail_ready(
                6,
                &what,
                format!("{} is not a git branch name", cut(&wanted, 80)),
            ));
        }
        if branch == wanted {
            return Ok(branch);
        }
        let made = git(&self.opts.root, &["switch", "-c", &wanted]).await;
        let switched = if made.ok {
            made
        } else {
            git(&self.opts.root, &["switch", &wanted]).await
        };
        if !switched.ok {
            let what = self.step_what();
            return Err(self.fail_ready(6, &what, first_line(&switched.err, 200)));
        }
        Ok(wanted)
    }

    /// Step 7: the manifest names this machine, its branch, HEAD and what its data is (a copy).
    fn ready_manifest_step(
        &self,
        id: &str,
        was: &Manifest,
        branch: String,
        head: String,
        timer: &mut StepTimer,
    ) -> Result<(), Obj> {
        self.at_step(timer, 7, "write the manifest with this machine's id");
        // A clone's data is a copy of its source's: once-claims (migrations, seeds) stand.
        let data = DataSaid {
            is: DataIs::Copy,
            by: "caller".into(),
            why: "the caller said so".into(),
        };
        let next = Manifest {
            machine_id: if id.is_empty() {
                was.machine_id.clone()
            } else {
                Some(id.to_string())
            },
            branch: Some(branch),
            head: Some(head),
            data: Some(data.clone()),
            preparing: Some(true),
            ..was.clone()
        };
        if let Err(error) = self.write_manifest(&next) {
            let what = self.step_what();
            return Err(self.fail_ready(7, &what, error.to_string()));
        }
        self.st().step = Some(Step::new(
            7,
            "write the manifest with this machine's id; the data is a copy of the source's: once-claims stand (said by the caller)",
        ));
        Ok(())
    }

    /// Step 9 of a ready procedure not asked by `/rebind` (`own` not given): the start hook's start, then the
    /// workspace is open.
    async fn ready_start(self: &Arc<Self>, mut timer: StepTimer) -> Obj {
        self.at_step(&mut timer, 9, "start services");
        let started = self
            .hooks
            .start_services()
            .await
            .unwrap_or_else(|| Ok(Outcome::ok()))
            .unwrap_or_else(Outcome::failed);
        timer.did(format!("9. {}", self.step_what()));
        // The manifest's preparing mark is a hint for a successor; the lock below is what says open.
        let _ = self.write_manifest(&Manifest {
            preparing: None,
            ..self.manifest()
        });
        self.st().step = None;
        self.set_lock(LockState::Open);
        let mut out = self.state();
        out.insert(
            "started".into(),
            serde_json::to_value(&started).unwrap_or(Value::Null),
        );
        out.insert("steps".into(), timer.json());
        out
    }

    /// Step 9 of a ready procedure whose services are the daemon's own to start (`/rebind`).
    async fn ready_own_start(self: &Arc<Self>, wait: bool, mut timer: StepTimer) -> Obj {
        if let Some(step) = self.st().step.clone().filter(|s| s.n < 9) {
            timer.did(format!("{}. {}", step.n, step.what));
        }
        // The manifest's preparing mark is a hint for a successor; the lock set after this says open.
        let _ = self.write_manifest(&Manifest {
            preparing: None,
            ..self.manifest()
        });
        {
            let mut st = self.st();
            st.step = None;
            st.starting_copy = true;
            st.restarted = None;
            self.clear_failure(&mut st);
            st.start_tries = 0;
            st.start_failed = None;
            st.rebind_start_tries = 0;
            self.set_down(&mut st, true);
        }
        self.set_lock(LockState::Open);
        self.kick();
        let started = if !wait {
            timer.did("9. start services from the plan this clone holds (begun; not waited for)");
            json!({ "ok": false, "pending": true })
        } else {
            // Through the engine's own tries of the start (START_AGAIN_MS), not only the first (a clone whose
            // first start was slow comes up on the next, and is not said to have failed while one is to come).
            self.until(24 * 3_600_000, |st| {
                st.building.is_none()
                    && (st.restarted.as_ref().is_none_or(|o| o.ok)
                        || st.lock != LockState::Open
                        || st
                            .start_failed
                            .as_ref()
                            .is_some_and(|f| f.get("againInMs").is_none()))
            })
            .await;
            timer.did("9. start services from the plan this clone holds");
            let tries = self.st().rebind_start_tries.max(1);
            match self.st().restarted.clone() {
                Some(outcome) => {
                    let mut said = serde_json::to_value(&outcome).unwrap_or(Value::Null);
                    if let Some(said) = said.as_object_mut() {
                        said.insert("tries".into(), json!(tries));
                        if !outcome.ok {
                            let lines = outcome.lines.clone().unwrap_or_default();
                            said.insert("kind".into(), json!(super::failure_kind(&lines)));
                        }
                    }
                    said
                }
                None => {
                    json!({ "ok": false, "lines": ["the start did not run: the workspace was sealed, held or closed before it began"] })
                }
            }
        };
        let mut out = self.state();
        out.insert("started".into(), started);
        out.insert("steps".into(), timer.json());
        out
    }

    /// A bring-up of the daemon's own (`/plan/up`, up.rs) has begun, as a caller's `up` does. Open for
    /// edits and NOT ready: `/wait` and `/run` are refused
    /// with the reason until [`Self::callers_up`] says how it ended. No fallback timer: the daemon itself is the
    /// bring-up, and its end always comes.
    pub fn own_up_began(&self) {
        {
            let mut st = self.st();
            // Not `down` (unlike the wait after a clone's `/ready { start: false }`): nothing was stopped, the first
            // services are being made, and `/state.down` would read as stopped (seen in testing: a fresh
            // machine said STOPPED while its first bring-up ran, the server reading `down` before `awaitingUp`).
            st.awaiting_up = Some(AwaitingUp {
                since: now_ms(),
                failed: None,
                own: true,
            });
            st.await_epoch += 1;
        }
        self.wake();
    }

    /// The caller's up ended, as it says (`/started`) or as found.
    pub fn callers_up(&self, ok: bool, reason: Option<&str>) -> Obj {
        let mut out = Obj::new();
        let mut st = self.st();
        // An up that went well started the services, so they are no longer stopped, awaited or not: kept, the record
        // would hold the router and make the next `/down` answer "already" while the services run.
        if st.awaiting_up.is_some() && st.stopped.is_some() && ok {
            drop(st);
            self.set_stopped(None);
            st = self.st();
        }
        // A caller's own up after `/down`: it started the services, so they are no longer stopped.
        if st.awaiting_up.is_none() && st.stopped.is_some() && ok {
            drop(st);
            self.set_stopped(None);
            let mut st = self.st();
            self.set_down(&mut st, false);
            st.start_failed = None;
            st.last_work = now_ms();
            drop(st);
            self.wake();
            out.insert("awaited".into(), json!(false));
            out.insert("ready".into(), json!(true));
            return out;
        }
        let Some(awaiting) = st.awaiting_up.as_mut() else {
            out.insert("awaited".into(), json!(false));
            return out;
        };
        out.insert("awaited".into(), json!(true));
        if !ok {
            let failed = first_line(reason.unwrap_or("it gave no reason"), 300);
            awaiting.failed = Some(failed.clone());
            drop(st);
            self.wake();
            out.insert("ready".into(), json!(false));
            out.insert("failed".into(), json!(failed));
            return out;
        }
        st.awaiting_up = None;
        st.await_epoch += 1;
        self.set_down(&mut st, false);
        st.start_failed = None;
        st.last_work = now_ms();
        let generation = st.generation;
        let stale = st
            .failure
            .as_ref()
            .is_some_and(|f| f.generation <= generation);
        drop(st);
        // The up applied the tree as it is: a failure of a generation it covers (a change refused before the stack
        // existed, "not running here any more") is not pending any more, and is not kept (found: READY with a
        // generation-1 failure in W/applied.json).
        if stale {
            self.settle(generation, &Outcome::ok());
        }
        self.wake();
        out.insert("ready".into(), json!(true));
        out
    }

    /// `/rebind`: the one call that makes a clone ready when no client stands beside it. A try that
    /// failed (500) is kept for /state (`rebindFailed`) until one goes well; the clone is still `preparing`, so it
    /// can be asked again (its refusals leave the lock as it was).
    pub async fn rebind(self: &Arc<Self>, body: &Value) -> Reply {
        let reply = self.rebind_once(body).await;
        let failed_ok = reply.body.get("ok") == Some(&json!(false));
        // Why: a refusal's `error`; a ready procedure that failed answers 200 with `ok: false` and its `reason`.
        let reason = reply
            .body
            .get("error")
            .or_else(|| reply.body.get("reason"))
            .or_else(|| reply.body.pointer("/step/reason"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut st = self.st();
        match (reply.status, failed_ok, reason) {
            (500, _, Some(reason)) | (200, true, Some(reason)) => {
                st.rebind_failed = Some(json!({
                    "at": crate::commands::stack_engine::base::clock::iso(
                        crate::commands::stack_engine::base::clock::now_ms()
                    ),
                    "status": reply.status,
                    "reason": reason,
                }));
            }
            (200, false, _) => st.rebind_failed = None,
            _ => {}
        }
        drop(st);
        reply
    }

    async fn rebind_once(self: &Arc<Self>, body: &Value) -> Reply {
        let _one = self.ready_lock.lock().await;
        let where_now = self.where_obj();
        if self.lock() != LockState::Preparing {
            return self.rebind_already(where_now);
        }
        let b = body_obj(body);
        let ask = match rebind_ask_of(&b) {
            Ok(ask) => ask,
            Err(error) => return self.refuse_rebind(&where_now, 400, error.into(), Obj::new()),
        };
        // 2. The disk, before anything on it is used.
        let disk = match self.check_clone_disk(ask.take.as_ref()).await {
            Ok(disk) => disk,
            Err((status, error, more)) => {
                return self.refuse_rebind(&where_now, status, error, more);
            }
        };
        // 3. Its own addresses, before any service is started under its source's.
        let bound = match self.bind_clone_addresses(&ask).await {
            Ok(bound) => bound,
            Err((status, error, more)) => {
                return self.refuse_rebind(&where_now, status, error, more);
            }
        };
        // 4 and 5. A clone's data is a copy of its source's.
        let made = self
            .ready(ReadyAsk {
                kind_clone: true,
                id: ask.id,
                own: Some(ask.wait),
            })
            .await;
        let started_ok = made.get("started").is_some_and(|s| {
            s.get("ok") == Some(&json!(true)) || s.get("pending") == Some(&json!(true))
        });
        let mut out = Obj::new();
        out.insert("where".into(), self.where_obj());
        out.insert(
            "ok".into(),
            json!(self.lock() == LockState::Open && started_ok),
        );
        out.insert("disk".into(), disk);
        if let Some(bound) = bound {
            out.insert("domains".into(), json!(bound));
        }
        out.extend(made);
        Reply::ok(Value::Object(out))
    }

    /// `/rebind` asked of a machine that is not a clone waiting: nothing is done, and the answer says why.
    fn rebind_already(&self, where_now: Value) -> Reply {
        let (lock, down, step) = {
            let st = self.st();
            (st.lock, st.down, st.step.clone())
        };
        let said = if lock == LockState::Failed {
            format!(
                "this machine failed to become ready at step {} ({}): {}. It can only be destroyed.",
                step.as_ref()
                    .map(|s| s.n.to_string())
                    .unwrap_or_else(|| "undefined".into()),
                step.as_ref()
                    .map(|s| s.what.as_str())
                    .unwrap_or("undefined"),
                step.as_ref()
                    .and_then(|s| s.reason.as_deref())
                    .unwrap_or("undefined")
            )
        } else {
            format!("this machine is {lock}, not a clone waiting to be rebound: nothing was done")
        };
        let mut out = Obj::new();
        out.insert("where".into(), where_now);
        out.insert("ok".into(), json!(lock == LockState::Open && !down));
        out.insert("already".into(), json!(true));
        out.insert("said".into(), json!(said));
        out.extend(self.state());
        Reply::ok(Value::Object(out))
    }

    /// A `/rebind` refused: the lock as it is, and why.
    fn refuse_rebind(&self, where_now: &Value, status: u16, error: String, more: Obj) -> Reply {
        let mut out = Obj::new();
        out.insert("where".into(), where_now.clone());
        out.insert("ok".into(), json!(false));
        out.insert("error".into(), json!(error));
        out.extend(more);
        out.insert("lock".into(), json!(self.lock()));
        Reply::new(status, Value::Object(out))
    }

    /// Step 2 of `/rebind`: the disk checked against the take its source vouched for, when one is named.
    async fn check_clone_disk(&self, take: Option<&super::seal::Take>) -> Result<Value, Refusal> {
        let unchecked = json!({
            "checked": false,
            "why": if take.is_some() { "this daemon cannot check a clone's disk" } else { "no take was named: nothing says this disk is the one its source vouched for" }
        });
        let Some(take) = take else {
            return Ok(unchecked);
        };
        let Some(checked) = self.hooks.check_copy(take).await else {
            return Ok(unchecked);
        };
        let checked = checked.unwrap_or_else(|failed| super::TakeChecked {
            ok: false,
            why: Some(first_line(&failed.0, 200)),
            ..Default::default()
        });
        if !checked.ok {
            let why = checked
                .why
                .unwrap_or_else(|| "the check gave no reason".into());
            let mut more = Obj::new();
            more.insert("notVouched".into(), json!(why));
            return Err((
                409,
                format!(
                    "this clone's disk is not the one its source vouched for ({why}): nothing was started in it. Destroy this clone; it is not to be handed over."
                ),
                more,
            ));
        }
        Ok(json!({ "checked": true, "said": checked.said, "ms": checked.ms }))
    }

    /// Step 3 of `/rebind`: the clone's spare addresses and its domains written into its plan. `Ok` is the
    /// domains bound, when the plan took them.
    async fn bind_clone_addresses(
        &self,
        ask: &RebindAsk,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, Refusal> {
        if let Some(spares) = &ask.spares {
            self.hooks
                .set_spares(spares)
                .map_err(|error| (500, error.into(), Obj::new()))?;
        }
        match self.hooks.set_addresses(ask.domains.as_ref()).await {
            None if ask.domains.is_some() => Err((
                400,
                "this daemon holds no plan to write addresses into: ask without domains".into(),
                Obj::new(),
            )),
            None => Ok(None),
            Some(Err(failed)) => Err((500, first_line(&failed.0, 300), Obj::new())),
            Some(Ok(super::Addresses::Refused { reason, needs })) => {
                let mut more = Obj::new();
                let status = if let Some(needs) = needs {
                    more.insert("needs".into(), json!(needs));
                    409
                } else {
                    500
                };
                Err((status, reason, more))
            }
            Some(Ok(super::Addresses::Set { domains })) => Ok(Some(domains)),
        }
    }
}

/// A refused request: its status, why, and any more fields of the answer.
type Refusal = (u16, String, Obj);

/// What a `/rebind` asks, read from its body.
struct RebindAsk {
    domains: Option<std::collections::BTreeMap<String, String>>,
    /// `spareDomains`: this clone's own spare addresses, "host@port" in order, for a source made
    /// empty; each binding the source made is pointed at the clone's spare in the same place.
    spares: Option<Vec<String>>,
    take: Option<super::seal::Take>,
    id: Option<String>,
    wait: bool,
}

/// Reads a `/rebind` body; `Err` says which field is wrong (a 400).
fn rebind_ask_of(b: &Obj) -> Result<RebindAsk, LifecycleError> {
    let host = compile(r"^[A-Za-z0-9](?:[A-Za-z0-9.-]{0,251}[A-Za-z0-9])?(?:@\d{1,5})?$");
    let is_host = |raw: &str| host.is_match(raw);
    let mut domains: Option<std::collections::BTreeMap<String, String>> = None;
    if let Some(given) = b.get("domains") {
        let Some(given) = given.as_object().filter(|g| g.len() <= 50) else {
            return Err("domains is an object of at most 50 entries: service (its name or compose key) to host, or host@port".into());
        };
        // Walked in sorted order, so the entry a 400 names does not depend on how the body's object was read.
        let mut entries: Vec<(&String, &Value)> = given.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let mut out = std::collections::BTreeMap::new();
        for (name, value) in entries {
            let raw = value.as_str().unwrap_or("").trim();
            let raw = raw
                .strip_prefix("https://")
                .or_else(|| raw.strip_prefix("http://"))
                .unwrap_or(raw);
            let raw = raw.strip_suffix('/').unwrap_or(raw);
            if name.trim().is_empty() || name.chars().count() > 200 || !is_host(raw) {
                return Err(format!("domains.{} is not a host or host@port", cut(name, 80)).into());
            }
            // Two names that are one after trimming would leave the service the address of whichever came last.
            if out
                .insert(name.trim().to_string(), raw.to_string())
                .is_some()
            {
                return Err(format!(
                    "domains.{} names a service another entry already names",
                    cut(name.trim(), 80)
                )
                .into());
            }
        }
        domains = Some(out);
    }
    let spares = string_list(b.get("spareDomains"), |d| {
        !d.is_empty() && !d.contains(char::is_whitespace)
    })
    .map_err(|()| "spareDomains is a list of at most 20 addresses (\"host@port\")".to_string())?;
    let take = match b.get("take") {
        None => None,
        Some(token) => Some(super::seal::take_of(
            &json!({ "kind": "clone", "token": token }),
        )?),
    };
    let id = b
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| safe_id(id).is_some())
        .map(str::to_string);
    Ok(RebindAsk {
        domains,
        spares,
        take,
        id,
        wait: b.get("wait") != Some(&json!(false)),
    })
}

/// An optional list of at most 20 strings, each passing `each`; `Err` when it is something else.
fn string_list(
    given: Option<&Value>,
    each: impl Fn(&str) -> bool,
) -> Result<Option<Vec<String>>, ()> {
    match given {
        None => Ok(None),
        Some(Value::Array(list))
            if list.len() <= 20 && list.iter().all(|v| v.as_str().is_some_and(&each)) =>
        {
            Ok(Some(
                list.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            ))
        }
        Some(_) => Err(()),
    }
}

/// `/state`'s `alive`: the session, and the work in hand that keeps the machine alive.
fn alive_said(session: super::SessionInfo, alive: Obj) -> Value {
    let mut said = Obj::new();
    let mut s = Obj::new();
    s.insert("running".into(), json!(session.running));
    if let Some((at, why)) = session.ended {
        s.insert("ended".into(), json!({ "at": at, "why": why }));
    }
    said.insert("session".into(), Value::Object(s));
    said.extend(alive);
    Value::Object(said)
}

use super::cut;

fn short(id: &str) -> String {
    cut(id, 8)
}

// ---- routes --------------------------------------------------------------------------------------------------

/// `POST /rebind`. Not kept by id: asked again it says what the machine is now.
pub async fn rebind_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    core.rebind(&body).await
}

/// `notStarted`: the supervisor's refusals, the newest ten.
pub fn not_started_said(rows: &[Value]) -> Option<Value> {
    if rows.is_empty() {
        return None;
    }
    let from = rows.len().saturating_sub(10);
    Some(Value::Array(rows[from..].to_vec()))
}

/// `snapshotFailed`: `{ generation, error }` while the newest snapshot failed.
pub fn snapshot_failed_said(generation: u64, error: &str) -> Option<Value> {
    (!error.is_empty()).then(|| json!({ "generation": generation, "error": error }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testkit::*;
    use super::super::*;
    use super::*;

    // A bring-up of the daemon's own is the caller's up: not ready while it runs; a failure is
    // said with its reason and refuses /wait and /run; the next bring-up begins afresh; a good end is ready.
    #[tokio::test]
    pub(crate) async fn own_bring_up_is_not_ready_until_it_ends() {
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        core.own_up_began();
        let state = core.state();
        assert!(
            state.get("awaitingUp").is_some() && state.get("notReady").is_some(),
            "{state:?}"
        );
        assert!(
            state.get("down").is_none(),
            "a first bring-up in hand is not stopped: {state:?}"
        );
        assert_eq!(core.awaiting_gate().map(|r| r.status), Some(503));
        let failed = core.callers_up(false, Some("api did not come up healthy"));
        assert_eq!(failed["failed"], json!("api did not come up healthy"));
        assert_eq!(
            core.state()["bringUpFailed"],
            json!("api did not come up healthy")
        );
        assert_eq!(
            core.awaiting_gate().unwrap().body["bringUpFailed"],
            json!("api did not come up healthy")
        );
        core.own_up_began();
        assert!(core.state().get("bringUpFailed").is_none());
        assert_eq!(core.callers_up(true, None)["ready"], json!(true));
        assert!(core.awaiting_gate().is_none() && core.state().get("awaitingUp").is_none());
    }
    // Stopped by `/down`, then brought up by the daemon's own bring-up: the services run, so the stop is forgotten
    // (in memory and on the disk) and the next `/down` stops them rather than answering "already".
    #[tokio::test]
    pub(crate) async fn an_own_bring_up_after_down_is_not_stopped() {
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        core.set_stopped(Some(super::super::down::Stopped {
            since: 1,
            services: vec!["web".into()],
        }));
        core.own_up_began();
        assert_eq!(core.callers_up(true, None)["ready"], json!(true));
        assert!(core.st().stopped.is_none());
        assert!(
            !core
                .opts
                .state_dir
                .join(super::super::down::STOPPED_FILE)
                .exists()
        );
    }
    // A failed first bring-up of the daemon's own: with no change nothing builds; the next
    // change builds again, as later generations do; bringUpFailed is said until a build goes well, then ready.
    #[tokio::test]
    pub(crate) async fn a_failed_own_bring_up_builds_again_on_the_next_change() {
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        core.own_up_began();
        assert!(
            !Lifecycle::may_build(&core.st()),
            "not while the bring-up runs"
        );
        core.callers_up(false, Some("api: the lockfile changed during the install"));
        {
            let st = core.st();
            assert!(
                Lifecycle::may_build(&st),
                "a failed own up does not stop the next change"
            );
            assert!(
                st.wanted <= st.applied,
                "no change: nothing is wanted, nothing spins"
            );
        }
        // A change: wanted, and a build of it that fails keeps the bring-up failed said.
        let next = core.generation() + 1;
        core.on_generation(next, &["api/package-lock.json".to_string()]);
        {
            let st = core.st();
            assert!(st.wanted > st.applied);
        }
        core.begin_build(next);
        core.settle(
            next,
            &Outcome {
                ok: false,
                lines: Some(vec!["npm ci: lockfile out of date".into()]),
                ..Default::default()
            },
        );
        assert!(core.state().get("bringUpFailed").is_some());
        // The fix: the next change builds, goes well, and the stack is ready.
        let fixed = next + 1;
        core.on_generation(fixed, &["api/package-lock.json".to_string()]);
        core.begin_build(fixed);
        core.settle(fixed, &Outcome::ok());
        let said = core.state();
        assert!(
            said.get("bringUpFailed").is_none() && said.get("awaitingUp").is_none(),
            "{said:?}"
        );
        assert!(core.awaiting_gate().is_none());
        // A caller's up (a clone's) is not changed: still no build while it is awaited, failed or not.
        let t = scratch();
        let copy = make(options(&t, None), &Arc::new(Fake::default()));
        copy.st().awaiting_up = Some(AwaitingUp {
            since: 0,
            failed: Some("x".into()),
            own: false,
        });
        assert!(!Lifecycle::may_build(&copy.st()));
    }

    // The test's own `git` (sync), not the procedure's.
    use super::super::testkit::git;

    pub(crate) const COPY: &str = "bbbbbbbb-9999-8888-7777-666666666666";

    pub(crate) async fn sealed_base(s: &Scratch, fake: &Arc<Fake>) {
        let first = make(options(s, Some(BASE)), fake);
        first.seal(Default::default()).await;
    }

    /// A disk copied from a machine that was never sealed: only a manifest naming its source.
    pub(crate) fn unsealed_copy(s: &Scratch) {
        std::fs::create_dir_all(&s.state).unwrap();
        let manifest = json!({ "machineId": "the-source-of-this-disk" });
        std::fs::write(s.state.join("manifest.json"), manifest.to_string()).unwrap();
    }

    pub(crate) fn clone_ask() -> ReadyAsk {
        ReadyAsk {
            kind_clone: true,
            ..Default::default()
        }
    }

    pub(crate) fn branch(root: &Path) -> String {
        git(root, &["symbolic-ref", "--short", "HEAD"])
    }

    // A copied disk serves nothing and runs nothing until it is on its own branch behind a verified guard.
    #[tokio::test]
    pub(crate) async fn a_copied_disk_serves_nothing_until_ready() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        std::fs::write(s.root.join("src/f0.ts"), "export const carried = 1;\n").unwrap();
        std::fs::write(s.root.join("untracked.txt"), "kept\n").unwrap();
        sealed_base(&s, &fake).await;
        fake.did.lock().unwrap().clear();
        *fake.variables.lock().unwrap() = Some(false);
        let copy = make(options(&s, Some(COPY)), &fake);
        assert_eq!(copy.lock(), LockState::Preparing);
        let state = copy.ready(clone_ask()).await;
        assert_eq!(
            (state["lock"].clone(), state["step"]["n"].clone()),
            (json!("preparing"), json!(8))
        );
        assert_eq!(fake.did(), vec!["remove", "guard"]);
        let refused = copy.guard().expect("refused while preparing");
        assert_eq!(
            (refused.status, body(&refused)["step"]["n"].clone()),
            (503, json!(8))
        );
        assert_eq!(branch(&s.root), "main-bbbbbbbb");
        let read = |file: &str| std::fs::read_to_string(s.root.join(file)).unwrap();
        assert_eq!(
            (read("src/f0.ts"), read("untracked.txt")),
            ("export const carried = 1;\n".into(), "kept\n".into())
        );
        // Killed after any step: a new daemon completes it; a stale index.lock is no obstacle.
        std::fs::write(s.root.join(".git/index.lock"), "").unwrap();
        *fake.variables.lock().unwrap() = Some(true);
        let copy = make(options(&s, Some(COPY)), &fake);
        let state = copy.ready(clone_ask()).await;
        assert_eq!(
            (state["lock"].clone(), state.get("step")),
            (json!("open"), None)
        );
        assert!(!s.root.join(".git/index.lock").exists());
        let did = fake.did();
        let last = |what: &str| did.iter().rposition(|d| d == what).unwrap();
        assert!(
            last("remove") < last("guard")
                && last("guard") < last("start")
                && last("start") == did.len() - 1
        );
        assert_eq!(copy.manifest().machine_id.as_deref(), Some(COPY));
        assert!(copy.guard().is_none(), "served once open");
        copy.ready(clone_ask()).await;
        assert_eq!(
            fake.did().len(),
            did.len(),
            "asked again with the same id: nothing is redone"
        );
    }

    // HEAD moved after the seal: reported (naming the commit it is on now), not refused; a restore keeps the branch.
    #[tokio::test]
    pub(crate) async fn a_head_moved_after_the_seal_is_reported_not_refused() {
        let m = scratch();
        let fake = Arc::new(Fake::default());
        sealed_base(&m, &fake).await;
        git(
            &m.root,
            &["commit", "-q", "--allow-empty", "-m", "after the seal"],
        );
        let head = git(&m.root, &["rev-parse", "HEAD"]);
        let reported = make(options(&m, Some(COPY)), &fake)
            .ready(ReadyAsk::default())
            .await;
        assert_eq!(reported["lock"], json!("open"));
        assert!(
            reported["headMoved"]
                .as_str()
                .unwrap()
                .contains(&head[..12]),
            "{reported:?}"
        );
        assert_eq!(branch(&m.root), "main");
    }

    // A failed /rebind is answered 200 with ok false, and the clone's own /state says why (`rebindFailed`,
    // which the client reads); the clone record's reason names the failed step.
    #[tokio::test]
    pub(crate) async fn a_failed_rebind_is_answered_ok_false_and_kept_in_state() {
        use crate::commands::stack_engine::lifecycle::rebind::ready_failed_reason;
        let v = scratch();
        unsealed_copy(&v);
        let fake = Arc::new(Fake::default());
        *fake.guard_fails.lock().unwrap() = Some("nft: operation not permitted".into());
        let copy = make(options(&v, Some(COPY)), &fake);
        let answered = route(&copy, "/rebind", json!({})).await.unwrap();
        assert_eq!(
            (answered.status, body(&answered)["ok"].clone()),
            (200, json!(false))
        );
        let said = copy.state();
        let failed = &said["rebindFailed"];
        assert_eq!(
            (failed["status"].clone(), failed["reason"].clone()),
            (json!(200), json!("nft: operation not permitted"))
        );
        let reason = ready_failed_reason(&Value::Object(body(&answered).clone())).unwrap();
        assert!(
            reason.contains("step 2") && reason.ends_with("nft: operation not permitted"),
            "{reason}"
        );
        assert_eq!(ready_failed_reason(&json!({ "ok": false })), None);
    }

    // The guard cannot be installed: failed at step 2, terminal (also to a successor), nothing started, refused.
    #[tokio::test]
    pub(crate) async fn a_guard_that_cannot_be_installed_fails_for_good() {
        let u = scratch();
        unsealed_copy(&u);
        let fake = Arc::new(Fake::default());
        *fake.guard_fails.lock().unwrap() = Some("nft: operation not permitted".into());
        let copy = make(options(&u, Some(COPY)), &fake);
        let failed = copy.ready(clone_ask()).await;
        let step = &failed["step"];
        assert_eq!(
            (
                failed["lock"].clone(),
                step["n"].clone(),
                step["reason"].clone()
            ),
            (
                json!("failed"),
                json!(2),
                json!("nft: operation not permitted")
            )
        );
        assert!(!fake.did().contains(&"start".to_string()));
        let refused = copy.guard().unwrap();
        assert_eq!(
            (refused.status, body(&refused)["lock"].clone()),
            (503, json!("failed"))
        );
        assert_eq!(
            copy.ready(ReadyAsk::default()).await["lock"],
            json!("failed"),
            "failed is terminal"
        );
        assert_eq!(
            make(options(&u, Some(COPY)), &fake).lock(),
            LockState::Failed
        );
    }

    #[tokio::test]
    pub(crate) async fn a_corrupt_repository_fails_at_step_four() {
        let c = scratch();
        std::fs::write(c.root.join(".git/HEAD"), "this is not a ref\n").unwrap();
        unsealed_copy(&c);
        let broken = make(options(&c, Some(COPY)), &Arc::new(Fake::default()));
        let result = broken.ready(clone_ask()).await;
        assert_eq!(
            (result["lock"].clone(), result["step"]["n"].clone()),
            (json!("failed"), json!(4))
        );
    }

    // "a clone whose engine directory is damaged fails ready step 1 and says so by a field"; another failure of
    // the same step is not called damage.
    #[tokio::test]
    pub(crate) async fn a_damaged_disk_fails_step_one_by_a_field() {
        for (detail, damaged) in [
            (
                "rm /var/lib/docker/x: Structure needs cleaning",
                Some(json!(true)),
            ),
            ("container in use", None),
        ] {
            let s = scratch();
            let fake = Arc::new(Fake::default());
            sealed_base(&s, &fake).await;
            *fake.remove_fails.lock().unwrap() = Some(detail.into());
            let failed = make(options(&s, Some(COPY)), &fake)
                .ready(ReadyAsk::default())
                .await;
            let step = &failed["step"];
            assert_eq!(
                (step["n"].clone(), step.get("damaged").cloned()),
                (json!(1), damaged),
                "{detail}"
            );
        }
    }

    // b1: a first start names its machine; a later copy of that disk comes up preparing and names its source, told
    // by the manifest, or, when the manifest names none, by another machine's settle mark.
    #[tokio::test]
    pub(crate) async fn b1_a_copy_is_known_by_its_manifest_or_its_settle_mark() {
        let me = "cccccccc-0000-0000-0000-000000000000";
        let never = scratch();
        let fake = Arc::new(Fake::default());
        let first = make(options(&never, Some(BASE)), &fake);
        assert_eq!(first.lock(), LockState::Open);
        assert_eq!(first.manifest().machine_id.as_deref(), Some(BASE));
        let captured = make(options(&never, Some(me)), &fake);
        assert_eq!(captured.lock(), LockState::Preparing);
        assert!(
            captured.state()["step"]["what"]
                .as_str()
                .unwrap()
                .contains("aaaaaaaa")
        );
        let old = scratch();
        std::fs::create_dir_all(&old.state).unwrap();
        std::fs::write(old.state.join(MARK_FILE), "an-older-source\n").unwrap();
        let unnamed = make(options(&old, Some(me)), &fake);
        assert_eq!(unnamed.lock(), LockState::Preparing);
        assert!(
            unnamed.state()["step"]["what"]
                .as_str()
                .unwrap()
                .contains("an-older")
        );
        assert!(!old.state.join("manifest.json").exists());
    }

    /// A clone whose first start is slow (a router not ready in its bound) comes up on the engine's own next try:
    /// `/rebind` with `wait` waits through it and answers ok, with `tries` 2.
    #[tokio::test]
    pub(crate) async fn a_clone_start_slow_once_comes_up_on_the_second_try() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        sealed_base(&s, &fake).await;
        fake.did.lock().unwrap().clear();
        fake.restart_slow_times
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let copy = make(options(&s, Some(COPY)), &fake);
        let made = route(&copy, "/rebind", json!({ "wait": true }))
            .await
            .unwrap();
        let reply = body(&made);
        assert_eq!(
            (
                reply["ok"].clone(),
                reply["started"]["ok"].clone(),
                reply["started"]["tries"].clone()
            ),
            (json!(true), json!(true), json!(2)),
            "{reply:?}"
        );
        assert_eq!(fake.did().iter().filter(|d| *d == "restart").count(), 2);
    }

    /// A clone whose start never comes up: answered failed only after the last scheduled try, with how many tries and
    /// the kind (`slow`), in words that are true.
    #[tokio::test]
    pub(crate) async fn a_clone_start_that_never_comes_up_fails_after_the_last_try_in_true_words() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        sealed_base(&s, &fake).await;
        fake.did.lock().unwrap().clear();
        fake.restart_slow_times
            .store(100, std::sync::atomic::Ordering::SeqCst);
        let copy = make(options(&s, Some(COPY)), &fake);
        let made = route(&copy, "/rebind", json!({ "wait": true }))
            .await
            .unwrap();
        let reply = body(&made);
        let tries = 1 + START_AGAIN_MS.len() as u64;
        assert_eq!(
            (
                reply["ok"].clone(),
                reply["started"]["ok"].clone(),
                reply["started"]["tries"].clone(),
                reply["started"]["kind"].clone()
            ),
            (json!(false), json!(false), json!(tries), json!("slow")),
            "{reply:?}"
        );
        assert_eq!(
            fake.did().iter().filter(|d| *d == "restart").count() as u64,
            tries
        );
        assert!(
            reply["started"]["lines"]
                .to_string()
                .contains("did not become ready within"),
            "{reply:?}"
        );
        let state = copy.state();
        assert_eq!(state["startFailed"]["kind"], json!("slow"), "{state:?}");
        assert!(
            state["startFailed"].get("againInMs").is_none(),
            "no try is left"
        );
    }
}
