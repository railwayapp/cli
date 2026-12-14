//! What the engine starts beside its listeners, and the lifecycle's part of the daemon's start and stop: the workspace
//! taken, the session, the hosts, the hold port's record and `engine.json`.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

use super::super::base::clock::{iso, now_ms};
use super::super::devmode::live::Outcome;
use super::super::lifecycle::*;
use super::super::stack::guard;
use super::super::types;
#[cfg(not(test))]
use super::super::types::LockState;
use super::Ctx;
use super::hooks::*;
use crate::commands::sandbox_daemon::lifecycle::fork::{FORK_READY_WAIT, ForkAnswer, fork_asking};

/// `forkWorker`, in the daemon itself once it serves: `POST /fork-ready` with the document (`wait: true`), and the
/// record (`state`: starting | ready | failed, with the daemon's reply) kept at `record`. Asked again by a daemon
/// that replaces this one (the session starts it with the same arguments), `/fork-ready` does nothing twice.
pub async fn fork_start(ctx: Arc<Ctx>, body: Obj, record: PathBuf) {
    let project = ctx.paths.project.clone();
    fork_asking(&project, body, &record, |asked| async move {
        tokio::time::timeout(
            FORK_READY_WAIT,
            super::http::handle(&ctx, "/fork-ready".into(), asked, None),
        )
        .await
        .ok()
        .map(|a| ForkAnswer {
            status: a.status,
            body: a.body,
        })
    })
    .await
}

// ---- the lifecycle's part of the start and stop ----------------------------------------------------------------

/// Startup, before the listeners: one daemon per workspace (`S/daemon.lock`), then the lock state from the disk
/// (a copy comes up `preparing`; `failed` is read from the manifest; a seal stays sealed).
/// When the guard is verified: the first asking that holds releases what the
/// restart supervisor held while the guard was not verified.
pub(crate) fn retry_held(ctx: &Arc<Ctx>) -> Arc<dyn Fn() + Send + Sync> {
    let weak = Arc::downgrade(ctx);
    Arc::new(move || {
        let Some(supervisor) = weak.upgrade().and_then(|ctx| ctx.supervisor()) else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                supervisor.retry().await;
            });
        }
    })
}

pub async fn start(ctx: &Arc<Ctx>) -> Result<()> {
    // The stamp names the binary too (`Ctx::new`): a daemon of a newer binary takes
    // the workspace from one of the old, which it tells to go.
    let me = identity::Identity {
        pid: i64::from(ctx.pid),
        stamp: ctx.stamp.clone(),
        sandbox: ctx
            .sandbox
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default(),
        started_at: ctx.started_at.clone(),
    };
    take_workspace(ctx, &me).await?;
    let core = core(ctx);
    // The guard, installed and read back now, at this daemon's start: before the core starts, and so before anything
    // is started or carried. /state says it; ready's step 2 asks into the same record.
    let _ = core.guard.set(guard::GuardAtStart::start(
        guard_verify(&ctx.paths.state),
        Some(retry_held(ctx)),
    ));
    core.start();
    core.publish();
    #[cfg(not(test))]
    watch_own_binary(ctx, &core);
    // In a sandbox the platform runs /etc/sandbox/pre-teardown before it captures a disk it is about to delete: the
    // daemon is what has work to lose, so the daemon puts the file there. Its
    // last step writes this capture's own manifest by the client's shell, of this sandbox, its workspace and its
    // stores (the plan's mounts and Docker's volumes). A file that cannot be written changes nothing.
    if let Some(sandbox) = &ctx.sandbox {
        install_capture_prepare(
            ctx,
            &sandbox.id,
            std::path::Path::new(teardown::PRE_TEARDOWN_FILE),
        );
    }
    if core.hooks.session().is_some() {
        tell_session_every_while(ctx, &core);
    }
    if let (Some(sandbox), Some(home)) = (&ctx.sandbox, sandbox_home()) {
        tend_hosts(ctx, &core, &sandbox.id, home);
    }
    Ok(())
}

/// Takes the workspace for this daemon: a recorded daemon that should go is told to, then the daemon lock is taken.
async fn take_workspace(ctx: &Arc<Ctx>, me: &identity::Identity) -> Result<()> {
    std::fs::create_dir_all(&ctx.paths.state)
        .with_context(|| format!("could not create {}", ctx.paths.state.display()))?;
    // The decision over `engine.json`, before the lock: a daemon recorded there that
    // answers as itself, from this code and started the same way, makes this one unneeded; one from other code or
    // started otherwise, or one that does not answer, is told to go first when its process is a daemon's.
    // The record's fields as `write_server_record` writes them.
    let me_recorded = identity::DaemonSelf {
        pid: me.pid,
        stamp: ctx.stamp.clone(),
        sandbox: me.sandbox.clone(),
        mode: "workspace".into(),
        args: std::env::args().skip(1).collect(),
        instance: String::new(),
    };
    let decided = identity::start_decision(
        identity::read_server_record(&ctx.paths.state).as_ref(),
        &me_recorded,
        &identity::StartDeps::machine(&me_recorded, is_daemon),
    )
    .await;
    if !decided.take {
        anyhow::bail!("another daemon serves this workspace: {}", decided.why);
    }
    if let Some(pid) = decided.signal {
        identity::tell_to_go(pid, lifetime::pid_runs, identity::GO_MS).await;
    }
    let file = ctx.paths.state.join(identity::DAEMON_LOCK_FILE);
    let deps = identity::LockDeps::machine(me, is_daemon);
    match identity::take_daemon_lock(&file, me, &deps)
        .await
        .context("could not take the workspace's daemon lock")?
    {
        identity::LockTaken::Held => {}
        identity::LockTaken::Refused { why, .. } => {
            anyhow::bail!("another daemon serves this workspace: {why}")
        }
    }
    Ok(())
}

/// A daemon whose own binary changed on disk starts its successor (every 15 s); the new one tells this one to go and
/// waits for it before it listens (`take_daemon_lock`); until then this one serves. Not in the unit tests.
#[cfg(not(test))]
fn watch_own_binary(ctx: &Arc<Ctx>, core: &Arc<Lifecycle>) {
    let Some(exe) = lifetime::program_path() else {
        return;
    };
    let started_as = identity::exe_identity(&exe);
    let weak = Arc::downgrade(core);
    let project = ctx.paths.project.clone();
    let args: Vec<String> = std::env::args().skip(1).collect();
    tokio::spawn(async move {
        let mut replaced_at = 0i64;
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let Some(core) = weak.upgrade() else { return };
            let now = identity::exe_identity(&exe);
            let busy = core
                .st()
                .awaiting_up
                .as_ref()
                .is_some_and(|a| a.failed.is_none());
            if identity::replace_now(
                started_as.as_deref(),
                now.as_deref(),
                core.lock() == LockState::Sealing,
                busy,
                replaced_at,
                now_ms(),
            ) {
                replaced_at = now_ms();
                lifetime::start_detached_from(&exe, &project, &args);
            }
        }
    });
}

/// `tellSession` every 5 s: only in a sandbox, where a session is counted.
fn tell_session_every_while(ctx: &Arc<Ctx>, core: &Arc<Lifecycle>) {
    let weak = Arc::downgrade(core);
    let upward = Arc::downgrade(ctx);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(super::upward::SESSION_CHECK_MS)).await;
            let (Some(core), Some(ctx)) = (weak.upgrade(), upward.upgrade()) else {
                return;
            };
            let running = core.hooks.session().is_none_or(|s| s.running);
            let now = now_ms();
            ctx.upward.tell_session(now, running, || {
                core.pull();
                core.work_in_hand(now)
                    .get("work")
                    .and_then(Value::as_array)
                    .map(|w| {
                        w.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            });
        }
    });
}

/// The hosts of this sandbox, every 5 s: a known host's server is found among the processes and registered with no
/// `/host` from anyone, and a host settled on this fork is put back when its recovery has run.
fn tend_hosts(ctx: &Arc<Ctx>, core: &Arc<Lifecycle>, sandbox_id: &str, home: std::path::PathBuf) {
    let tender = hosts::HostTender::new(
        ctx.paths.work.clone(),
        sandbox_id.to_string(),
        home,
        hosts::hosts(),
    );
    let core = Arc::downgrade(core);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let Some(core) = core.upgrade() else { return };
            let table: Vec<hosts::Proc> = tokio::task::spawn_blocking(hosts::process_table)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|r| hosts::Proc {
                    pid: r.pid,
                    command: r.command,
                })
                .collect();
            let registered = core
                .host()
                .and_then(|h| h.get("pid").and_then(Value::as_i64));
            tender.tend(&table, now_ms(), registered, &|pid, providers| {
                let providers: Vec<Value> = providers.into_iter().map(Value::String).collect();
                core.set_host(pid as f64, &providers);
            });
        }
    });
}

/// The workload's Compose project: the plan in use names it (the Railway file's when it is the newer source,
/// `wire::file_plan`, else the one handed in, as it is on disk), else the workspace directory's slug.
pub fn plan_project(ctx: &Arc<Ctx>) -> String {
    if let Some(Ok(plan)) = ctx.applied_plan.file_plan()
        && !plan.slug.is_empty()
    {
        return plan.slug.clone();
    }
    crate::commands::sandbox_daemon::base::file::read_json::<Value>(
        &ctx.paths
            .state
            .join(super::super::plan::APPLIED_DOCUMENT_FILE),
    )
    .and_then(|plan| plan.get("slug").and_then(Value::as_str).map(str::to_string))
    .filter(|slug| !slug.is_empty())
    .unwrap_or_else(|| {
        ctx.paths
            .project
            .file_name()
            .map(|name| super::super::base::slug::slugify(&name.to_string_lossy()))
            .unwrap_or_default()
    })
}

/// `installTeardownPrepare(root, PRE_TEARDOWN_FILE, <capture shell>, id)` with this binary as the prepare.
pub fn install_capture_prepare(ctx: &Ctx, sandbox_id: &str, file: &std::path::Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let slug = ctx
        .paths
        .project
        .file_name()
        .map(|name| super::super::base::slug::slugify(&name.to_string_lossy()))
        .unwrap_or_default();
    let whole = teardown::capture_whole_shell(
        &ctx.paths.project,
        &slug,
        sandbox_id,
        &applied_mounts(&ctx.paths.state),
    );
    teardown::install_teardown_prepare(&ctx.paths.project, file, Some(&whole), sandbox_id, &exe)
}

/// Once the watcher has counted the tree: what is on disk counts as applied when nothing was applied yet. The
/// watcher starts after [`start`] (which takes the daemon lock first), so [`Lifecycle::start`] saw generation 0 and
/// this settles the generation the watcher counted.
pub fn counted_at_start(ctx: &Arc<Ctx>) {
    let core = core(ctx);
    core.pull();
    if core.applied() == 0 {
        core.settle(core.generation(), &Outcome::ok());
    }
    core.publish();
}

/// `serve --durable` in a sandbox, not detached: this process is the counted session, not the daemon. `None`:
/// serve as the daemon. mod.rs calls it before `Ctx::new`.
pub async fn durable(
    paths: &super::super::base::paths::Paths,
    durable: bool,
) -> Option<Result<String>> {
    // The platform's pre-teardown file runs this binary as the prepare (teardown.rs): nothing of a daemon starts.
    if teardown::is_prepare() {
        return Some(teardown::run_as_prepare(&paths.project).await);
    }
    let sandbox = identity::sandbox_id_for(&paths.project).unwrap_or_default();
    if !durable
        || sandbox.is_empty()
        || super::super::names::env(DETACHED_ENV).as_deref() == Some("1")
    {
        return None;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    Some(
        lifetime::counted_session(
            &paths.state,
            &paths.project,
            &super::super::base::paths::live_socket(paths),
            args,
        )
        .await,
    )
}

/// Shutdown, after the listeners stop: the daemon lock goes.
pub async fn stop(ctx: &Arc<Ctx>) {
    if let Some(record) = ctx
        .lifecycle
        .get()
        .and_then(|core| core.guard.get().cloned())
    {
        record.close();
    }
    identity::drop_daemon_lock(
        &ctx.paths.state.join(identity::DAEMON_LOCK_FILE),
        i64::from(ctx.pid),
    );
}

/// A hold port moved at this start: the router's file asks the new one (rewritten in place, its id made again; the
/// router runs with `--watch` and reloads it), else it says why not, and that pages are held up until the next apply
/// renders the router. What `/state` says (`holdPortMoved`) and the engine's log line.
pub fn move_hold(state_dir: &std::path::Path, from: u16, why: &str, to: u16) -> Value {
    let file = state_dir.join(super::super::names::CADDYFILE);
    let router = match std::fs::read_to_string(&file) {
        Err(_) => Ok("no router file yet: the next apply renders it with the new port".to_string()),
        Ok(text) => match super::super::compose::rehold_caddyfile(&text, from, to) {
            None => Err(format!("the router's file does not ask the hold at {from}")),
            Some(new) => {
                let mode = std::fs::metadata(&file)
                    .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
                    .unwrap_or(0o644);
                super::super::base::file::write_atomic_if_changed(&file, &new, mode)
                    .map(|_| {
                        "the router's file was rewritten to ask it (the router reloads it)"
                            .to_string()
                    })
                    .map_err(|e| format!("the router's file could not be rewritten ({e})"))
            }
        },
    };
    let (router_said, held_up) = match router {
        Ok(said) => (said, false),
        Err(said) => (
            format!("{said}: pages are held up until the next apply renders the router"),
            true,
        ),
    };
    let says = format!(
        "the hold port {from} was in use by another program ({why}; who holds it could not be asked): the hold listens on {to} now; {router_said}"
    );
    eprintln!("railway stack serve: {says}");
    let mut said = serde_json::Map::new();
    said.insert("from".into(), json!(from));
    said.insert("to".into(), json!(to));
    said.insert("at".into(), json!(iso(now_ms())));
    said.insert("pagesHeldUp".into(), json!(held_up));
    said.insert("says".into(), json!(says));
    let said = Value::Object(said);
    HOLD_MOVED
        .lock_anyway()
        .insert(state_dir.to_path_buf(), said.clone());
    said
}

static HOLD_MOVED: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, Value>>> =
    std::sync::LazyLock::new(Default::default);

/// `/state.holdPortMoved`: the hold port this engine moved at its start, and what became of the
/// router's file. `None`: not moved.
pub fn hold_moved(state_dir: &std::path::Path) -> Option<Value> {
    HOLD_MOVED.lock_anyway().get(state_dir).cloned()
}

/// `S/engine.json` (0600, atomic).
pub fn write_server_record(ctx: &Ctx) -> Result<()> {
    let record = types::ServerRecord {
        pid: i64::from(ctx.pid),
        socket: ctx.paths.socket.to_string_lossy().to_string(),
        stamp: ctx.stamp.clone(),
        started_at: ctx.started_at.clone(),
        args: std::env::args().skip(1).collect(),
        // Both always written, "" when there is none.
        instance: String::new(),
        mode: Some("workspace".into()),
        sandbox: Some(
            ctx.sandbox
                .as_ref()
                .map(|s| s.id.clone())
                .unwrap_or_default(),
        ),
    };
    let file = ctx.paths.state.join(identity::SERVER_FILE);
    super::super::base::file::write_private(&file, serde_json::to_vec(&record)?)
        .with_context(|| format!("could not write {}", file.display()))
}
