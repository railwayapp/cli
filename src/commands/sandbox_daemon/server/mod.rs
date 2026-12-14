//! The top of the engine: the context every route is answered with (`Ctx`), `railway stack serve` (the startup, the
//! listeners, the hold port, `apply-server.json`, shutdown) and `railway stack relay`.

mod checks_host;
mod status_host;
#[cfg(test)]
pub(crate) use status_host::StatusPublish;
mod hooks;
mod hosts;
mod http;
mod relay;
mod routes;
mod start;
mod upward;
mod v1;

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use clap::Parser;
use tokio::sync::{Notify, watch};

use self::{
    http::ReplyCache,
    types::{LockState, ReadyStep, SandboxRef, Where},
};
use super::{
    base, checks, compose, devmode, docker, feed, git, hosted, lifecycle, machine, plan, propose,
    railway_file, router_log, run, stack, standing, state, types,
};
use base::paths::{Paths, live_socket};

/// Keep a project's services running for a directory and serve its tools
///
/// The long-running half of `railway dev`: it builds and runs the services of the
/// directory's project in containers, makes each edit live, and answers requests from
/// Railway's tools on a local socket until it is stopped. Run it in the directory of a
/// project (a git checkout); it needs Docker. It calls no Railway API.
#[derive(Debug, Parser)]
#[clap(after_help = r#"Examples:
  railway stack serve
  railway stack serve --dir /work/my-app
  railway stack serve --version-json"#)]
pub struct ServeArgs {
    /// The project's directory (a git checkout); default: the current directory
    #[clap(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Print what this build of the engine is, as one JSON line, and exit
    #[clap(long)]
    pub version_json: bool,

    /// Also serve the routes on 127.0.0.1:<port>, with no token (debug builds only, for tests)
    ///
    /// Not in a release build: any local user could reach the port and run commands through `/run`. No caller
    /// outside tests uses it; the socket (0700 directory, this user's) is how every client reaches the engine.
    #[cfg(debug_assertions)]
    #[clap(long)]
    pub port: Option<u16>,

    /// The port the project's router asks before it answers (default: the one kept, else a free port)
    #[clap(long)]
    pub hold_port: Option<u16>,

    /// Stay in the foreground as the session that keeps a sandbox awake, with the engine itself in the background
    #[clap(long)]
    pub durable: bool,

    /// In a fork of a sandbox: once serving, make it ready with this JSON document
    #[clap(long, value_name = "FILE")]
    pub fork: Option<PathBuf>,
}

/// Relay JSON lines on stdin and stdout to the engine of a directory
#[derive(Debug, Parser)]
pub struct RelayArgs {
    /// The project's directory; default: the current directory
    #[clap(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
}

/// The daemon's shared state. Each package reads what it needs; fields marked with an
/// owner are written only by that package.
pub(in crate::commands::sandbox_daemon::server) struct Ctx {
    pub paths: Paths,
    /// `RAILWAY_SANDBOX_ID` (and the sandbox's name from `seed.json`, lifecycle).
    pub sandbox: Option<SandboxRef>,
    /// The fork label, from `/work/.railway-dev-fork.json` (lifecycle).
    pub fork: Mutex<Option<String>>,
    /// What code this daemon is (`/identity.stamp`, the record's and the lock's): its version and its binary's
    /// identity (`lifecycle::identity::lock_stamp`). A successor
    /// started from a changed binary of the same version is from other code.
    pub stamp: String,
    pub started_at: String,
    pub pid: u32,
    /// The lock (written by lifecycle only).
    pub lock: watch::Sender<LockState>,
    /// The ready step in hand (lifecycle).
    pub step: Mutex<Option<ReadyStep>>,
    /// The dev loop: the watcher, the build loop's state, and the generation counters (devmode).
    pub dev: Arc<devmode::DevLoop>,
    /// `Some(running)` inside a sandbox: whether the counted session runs (lifecycle).
    pub session_running: Mutex<Option<bool>>,
    /// While a copy waits for its caller's bring-up: the 503 words for `/run` and `/wait`.
    pub awaiting_up: Mutex<Option<String>>,
    /// `/edit` and `/run` being carried out (a seal waits for them).
    pub in_flight: AtomicU32,
    pub runs_in_flight: AtomicU32,
    /// Requests being answered, for `/alive` (all but `/up/reply`).
    pub answering_now: AtomicU32,
    pub last_work: Mutex<Instant>,
    /// Woken whenever `in_flight` falls.
    pub settled: Notify,
    /// How long `/edit` and `/run` wait for a seal to lift (`SEALED_WAIT_MS`, 20 s).
    pub sealed_wait: Duration,
    /// Requests taken by each door (http.rs `Doors`): `/v1` and the older POST routes.
    pub doors: http::Doors,
    pub replies: ReplyCache,
    /// The lifecycle's engine (lifecycle.rs `core`), made on first use.
    pub lifecycle: std::sync::OnceLock<Arc<lifecycle::Lifecycle>>,
    /// This machine's guard, asked before a container found on the disk is started (`guardGate`).
    pub guard: stack::guard::GuardCheck,
    /// How this engine asks Docker (a test sets its own).
    pub docker: Arc<Mutex<docker::Docker>>,
    /// The plan in use (`stack/applied.rs`). Not `applied`: that is the newest live generation.
    pub applied_plan: Arc<stack::applied::AppliedPlan>,
    /// The restart supervisor of the project that runs (`hosts::ensure_supervisor`): its slug, and it.
    pub supervisor: Mutex<Option<(String, docker::RestartSupervisor)>>,
    /// The runner of the cron services' schedules (`hosts::ensure_cron`), while something is scheduled.
    pub cron: Mutex<Option<docker::CronRunner>>,
    /// The relays attached on `/attach`, and the requests sent up to them (`upward.rs`).
    pub upward: Arc<upward::Upward>,
    /// What `/state` and `/plan` say of the plan in use (`appliedPlan.inUse`): read at the start,
    /// and again each time an `up` hands its plan over on `/plan`.
    pub plan_in_use: Mutex<Option<types::PlanInUse>>,
    /// The checks: the verified record, the production gate and set, the background production build.
    pub checks: Arc<checks::daemon::Checks>,
    /// What `/state`, `/logs` and the router's log say (state.rs `Status`).
    pub status: Arc<state::Status>,
}

impl Ctx {
    pub fn new(paths: Paths) -> Arc<Self> {
        // RAILWAY_SANDBOX_ID, else the sandbox's own record on its disk (lifecycle/identity.rs).
        let sandbox = lifecycle::identity::sandbox_id_for(&paths.project)
            .map(|id| SandboxRef { id, name: None });
        let (lock, _) = watch::channel(LockState::Open);
        let replies = ReplyCache::new(&paths);
        let started_at = base::clock::now_iso();
        let applied_plan = Arc::new(stack::applied::AppliedPlan::new(
            paths.project.clone(),
            paths.state.clone(),
        ));
        let docker = Arc::new(Mutex::new(docker::Docker::default()));
        let ctx = Arc::new_cyclic(|ctx| {
            let checks = Arc::new(checks::daemon::Checks::new(
                paths.clone(),
                sandbox.as_ref().map(|s| s.id.clone()),
                started_at.clone(),
                applied_plan.clone(),
                Arc::new(checks_host::CtxChecks(ctx.clone())),
            ));
            let dev = Arc::new(devmode::DevLoop::new(
                paths.clone(),
                applied_plan.clone(),
                docker.clone(),
            ));
            let status = Arc::new(state::Status::new(
                paths.clone(),
                docker.clone(),
                applied_plan.clone(),
                dev.clone(),
                checks.clone(),
                Arc::new(status_host::CtxStatus(ctx.clone())),
            ));
            Self {
                checks,
                status,
                sandbox,
                fork: Mutex::new(None),
                stamp: lifecycle::identity::lock_stamp(
                    env!("CARGO_PKG_VERSION"),
                    lifecycle::lifetime::program_path().as_deref(),
                ),
                started_at,
                pid: std::process::id(),
                lock,
                step: Mutex::new(None),
                dev,
                session_running: Mutex::new(None),
                awaiting_up: Mutex::new(None),
                in_flight: AtomicU32::new(0),
                runs_in_flight: AtomicU32::new(0),
                answering_now: AtomicU32::new(0),
                last_work: Mutex::new(Instant::now()),
                settled: Notify::new(),
                sealed_wait: Duration::from_secs(20),
                replies,
                doors: http::Doors::default(),
                lifecycle: std::sync::OnceLock::new(),
                guard: stack::guard::GuardCheck::default(),
                docker,
                applied_plan,
                supervisor: Mutex::new(None),
                cron: Mutex::new(None),
                upward: Arc::new(upward::Upward::default()),
                plan_in_use: Mutex::new(None),
                paths,
            }
        });
        ctx.dev
            .give_up(Arc::new(hosts::CtxDevUp(Arc::downgrade(&ctx))));
        ctx
    }

    /// This engine's Docker, as set now.
    pub fn docker(&self) -> docker::Docker {
        self.docker.lock_anyway().clone()
    }

    /// The engine's restart supervisor, if one was started.
    pub fn supervisor(&self) -> Option<docker::RestartSupervisor> {
        self.supervisor
            .lock_anyway()
            .as_ref()
            .map(|(_, supervisor)| supervisor.clone())
    }

    pub fn lock_now(&self) -> LockState {
        *self.lock.borrow()
    }

    /// `WorkspaceCore.where()`.
    pub fn where_(&self) -> Where {
        let generation = self.dev.generation.load(Ordering::SeqCst);
        let applied = self.dev.applied.load(Ordering::SeqCst);
        let failed = self
            .dev
            .failure
            .lock_anyway()
            .clone()
            .filter(|f| f.generation > applied);
        let session = match *self.session_running.lock_anyway() {
            Some(false) => Some(false),
            _ => None,
        };
        Where {
            sandbox: self.sandbox.clone(),
            fork: self.fork.lock_anyway().clone(),
            branch: git::branch_now(&self.paths.project),
            generation,
            applied,
            failed,
            session,
        }
    }

    /// Whether nothing may be written to the root disk now: sealing or sealed, with a
    /// quiet directory to write to instead (`quietNow`).
    pub fn quiet_now(&self) -> bool {
        matches!(self.lock_now(), LockState::Sealing | LockState::Sealed)
            && self.paths.quiet.is_some()
    }
}

/// `railway stack serve`.
pub async fn serve(args: ServeArgs) -> Result<()> {
    if args.version_json {
        println!("{}", version_json());
        return Ok(());
    }
    let dir = match &args.dir {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().context("no current directory")?,
    };
    let paths = Paths::for_project(&dir)?;
    // `--fork`: the document is checked, and the project a copy of one that was brought up, before anything is
    // written.
    let fork = match &args.fork {
        Some(file) => Some(lifecycle::fork::read_fork(
            file,
            &paths.state,
            &paths.project,
        )?),
        None => None,
    };
    prepare_state(&paths)?;
    // The counted session: in a sandbox, `--durable` not detached is not the daemon.
    if let Some(ended) = start::durable(&paths, args.durable).await {
        return ended.map(|_| ());
    }
    // A token a forked disk carried from another sandbox is replaced, and the router told. Its fate is said in the
    // feed's own files; the engine serves whatever it is.
    // The sandbox by name (the variable, else its seed record): the token says which sandbox it belongs to.
    let _ = super::compose::rotate_feed_token(
        &paths.state,
        &base::sandbox::sandbox_id_for(&paths.project).unwrap_or_default(),
    );
    let ctx = Ctx::new(paths);
    // `/plan/up` brings services up through the real Docker stack (stack.rs).
    hosts::install_for(&ctx);
    if let Ok((_, in_use)) = plan::take_plan(&ctx.paths.state, types::PlanHow::Start) {
        *ctx.plan_in_use.lock_anyway() = in_use;
    }
    if let Err(error) = start::start(&ctx).await {
        return hand_fork_over_or_fail(&ctx, fork, error).await;
    }
    start_background_work(&ctx);
    let listeners = bind_listeners(&ctx, &args).await?;
    start::write_server_record(&ctx)?;
    eprintln!(
        "railway stack serve: {} (socket {}, hold port {})",
        ctx.paths.project.display(),
        ctx.paths.socket.display(),
        listeners.hold_port,
    );
    serve_until_stopped(ctx, listeners, fork).await;
    Ok(())
}

/// Makes the state directory and its workspace.
///
/// Off a sandbox the state directory is the person's own, outside the checkout (`base::paths::state_dir`): it must be
/// this user's, 0700 and not a link, and nothing in the project is looked at. An engine before this one kept it in
/// `<project>/.railway/local`; one found there is ignored, and said once.
///
/// In a sandbox it stays in the checkout, where the platform reads it: it is checked for what a repository could
/// have planted there ([`state_is_the_users`]) and kept out of git (`S/.gitignore` is `*`), so `/git` and
/// `/state { git }` never list the engine's own files as uncommitted.
///
/// The quiet directory is made private: it is in a tmpfs every user shares, and its entries are emptied (the
/// watcher's flush) and read back as replies.
fn prepare_state(paths: &Paths) -> Result<()> {
    let in_checkout = base::paths::in_checkout(&paths.project);
    if paths.state == in_checkout {
        state_is_the_users(paths)?;
    } else {
        if let Some(home) = paths.state.parent() {
            std::fs::create_dir_all(home)
                .with_context(|| format!("could not create {}", home.display()))?;
        }
        base::paths::private_dir(&paths.state)?;
        say_old_state_once(&in_checkout, &paths.state);
    }
    if let Some(quiet) = &paths.quiet {
        base::paths::private_dir(quiet)?;
    }
    std::fs::create_dir_all(&paths.work)
        .with_context(|| format!("could not create {}", paths.work.display()))?;
    if paths.state == in_checkout {
        let ignore = paths.state.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "*\n")
                .with_context(|| format!("could not write {}", ignore.display()))?;
        }
    }
    Ok(())
}

/// Off a sandbox: says, once, that a state directory left in the checkout by an earlier engine is no longer read and
/// can be deleted. Nothing of it is read, moved or deleted.
fn say_old_state_once(old: &Path, state: &Path) {
    let said = state.join("old-state-said");
    if std::fs::symlink_metadata(old).is_err() || said.exists() {
        return;
    }
    eprintln!(
        "railway stack serve: {} is from an earlier version and is no longer read (the state is kept in {} now); it \
         can be deleted",
        old.display(),
        state.display()
    );
    // Not kept: the line is said again at the next start, nothing worse.
    let _ = base::file::write_private(&said, "");
}

/// The most entries of the state directory looked at for a link at the start: far above what an engine leaves there,
/// so the look ends quickly whatever a repository holds.
const STATE_LOOK_MOST: usize = 20_000;

/// In a sandbox, where the state directory is in the checkout: refuses one the project could have planted. The engine
/// writes fixed names under `S` (build logs,
/// records, pid files) and reads them back as its own, so `.railway`, `S` or `W` as a link, or a link anywhere under
/// `S` (from a git checkout, a zip or a tarball alike), would send those writes wherever the link points: a fresh
/// copy of a project could have them overwrite a file of the user's. The engine makes no link there itself. `S` and
/// `W` must also be this user's.
fn state_is_the_users(paths: &Paths) -> Result<()> {
    let refuse = |what: String| {
        anyhow::anyhow!(
            "{what}: the engine keeps its state only in a directory of the project's own and this user's"
        )
    };
    for dir in [
        paths.project.join(".railway"),
        paths.state.clone(),
        paths.work.clone(),
    ] {
        let Ok(found) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if found.file_type().is_symlink() {
            return Err(refuse(format!("{} is a link", dir.display())));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if dir != paths.project.join(".railway")
                && found.uid() != nix::unistd::getuid().as_raw()
            {
                return Err(refuse(format!("{} belongs to another user", dir.display())));
            }
        }
    }
    match link_under(&paths.state, STATE_LOOK_MOST) {
        Some(link) => Err(refuse(format!("{} is a link", link.display()))),
        None => Ok(()),
    }
}

/// The first link found under `dir` (not following any), looking at `most` entries at most. A directory that cannot
/// be read holds nothing the engine could write through either.
fn link_under(dir: &Path, most: usize) -> Option<PathBuf> {
    let mut pending = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > most {
                return None;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                return Some(entry.path());
            }
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    None
}

/// A start that failed. In a fork where a plain session's engine came up first, the fork document goes to that
/// engine instead of away, and this process ends well; otherwise the failure is the answer.
async fn hand_fork_over_or_fail(
    ctx: &Arc<Ctx>,
    fork: Option<ForkDocument>,
    error: anyhow::Error,
) -> Result<()> {
    let taken = format!("{error:#}").contains("another daemon serves this workspace");
    let Some(body) = fork.filter(|_| taken) else {
        return Err(error);
    };
    eprintln!(
        "railway stack serve: another engine serves this workspace: the fork document is handed to it"
    );
    lifecycle::fork::fork_hand_over(
        &live_socket(&ctx.paths),
        &ctx.paths.project,
        body,
        Path::new(lifecycle::fork::FORK_RECORD),
    )
    .await;
    Ok(())
}

/// What runs beside the listeners for as long as the engine does: the restart supervisor, the router's log, the
/// watcher and the build loop, the standing check, the changes document and the loop's lag sampler.
fn start_background_work(ctx: &Arc<Ctx>) {
    // The restart supervisor of the project that runs (docker.rs): Docker restarts no workload container on the
    // workspace path. Started again for another project by an apply (stack.rs `on_applied`).
    let slug = ctx
        .applied_plan
        .plan()
        .map(|plan| plan.slug.clone())
        .unwrap_or_else(|| {
            ctx.paths
                .project
                .file_name()
                .map(|name| base::slug::slugify(&name.to_string_lossy()))
                .unwrap_or_default()
        });
    hosts::ensure_supervisor(ctx, &slug);
    // The cron services' schedules, run by the engine (docker.rs `CronRunner`). Started again by an apply.
    let cron = ctx
        .applied_plan
        .plan()
        .map(|plan| compose::cron_jobs(&plan))
        .unwrap_or_default();
    hosts::ensure_cron(ctx, &cron);
    // The router's access log and its generation files (router_log.rs).
    router_log::start(&ctx.status);
    if let Err(error) = start_watcher(ctx) {
        eprintln!("railway stack serve: the workspace is not watched: {error:#}");
    }
    start::counted_at_start(ctx);
    // Dev mode: the plan last applied, with how an edit reaches each service (wire/dev_plan.rs). The generations
    // the watcher raises are built from here on (wire/builder.rs).
    devmode::dev_plan::provide(&ctx.dev);
    // The guard as installed now, at the start, for /state.
    state::record_guard(&ctx.status);
    devmode::builder::start(&ctx.dev);
    // The standing check: a service with a port that stops answering is said unhealthy (standing.rs).
    standing::start(&ctx.checks);
    // The changes document made again when the repository's HEAD moves (a commit, a reset), not only at an edit.
    feed::changes::watch_repository(ctx.paths.state.clone(), ctx.paths.project.clone());
    // The loop's own lag, sampled every 250 ms for /state.loop.
    let weak = Arc::downgrade(ctx);
    machine::start_lag(Arc::new(move || {
        weak.upgrade().is_some_and(|ctx| hosts::building(&ctx))
    }));
}

/// The document `serve --fork` was given, checked (`lifecycle::fork::read_fork`).
type ForkDocument = serde_json::Map<String, serde_json::Value>;

/// The engine's listeners, bound and not yet served.
struct Listeners {
    unix: tokio::net::UnixListener,
    tcp: Option<tokio::net::TcpListener>,
    hold: tokio::net::TcpListener,
    hold_port: u16,
}

/// Binds the socket, the hold port (its kept port, else a new one, and the router's file told; a taken hold port is
/// never an exit: lifecycle.rs `bind_hold`) and, with `--port` (debug builds only), the loopback TCP port.
async fn bind_listeners(ctx: &Ctx, args: &ServeArgs) -> Result<Listeners> {
    let held = lifecycle::bind_hold(&ctx.paths.state, args.hold_port)?;
    let hold_port = held.port;
    if let Some((from, why)) = &held.moved_from {
        start::move_hold(&ctx.paths.state, *from, why, hold_port);
    }
    let unix = http::bind_unix(&ctx.paths.socket)?;
    #[cfg(debug_assertions)]
    let tcp = match args.port {
        Some(port) => Some(
            tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("could not listen on 127.0.0.1:{port}"))?,
        ),
        None => None,
    };
    #[cfg(not(debug_assertions))]
    let tcp = None;
    let hold_at = held.listener.local_addr().map_or_else(
        |_| format!("the hold port {hold_port}"),
        |at| at.to_string(),
    );
    held.listener
        .set_nonblocking(true)
        .context("could not set the hold listener non-blocking")?;
    let hold = tokio::net::TcpListener::from_std(held.listener)
        .with_context(|| format!("could not listen on {hold_at}"))?;
    Ok(Listeners {
        unix,
        tcp,
        hold,
        hold_port,
    })
}

/// Serves until SIGINT or SIGTERM, then removes the socket and stops the workspace and the lifecycle.
async fn serve_until_stopped(ctx: Arc<Ctx>, listeners: Listeners, fork: Option<ForkDocument>) {
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(http::serve_unix(ctx.clone(), listeners.unix));
    if let Some(tcp) = listeners.tcp {
        tasks.spawn(http::serve_tcp(ctx.clone(), tcp));
    }
    tasks.spawn(http::serve_hold(ctx.clone(), listeners.hold));
    let feed_stop = tokio_util::sync::CancellationToken::new();
    let feed_task = tokio::spawn(keep_feed(ctx.paths.state.clone(), feed_stop.clone()));
    if let Some(body) = fork {
        tasks.spawn(start::fork_start(
            ctx.clone(),
            body,
            PathBuf::from(lifecycle::fork::FORK_RECORD),
        ));
    }

    StopSignals::listen(ctx.sandbox.is_none()).wait().await;
    feed_stop.cancel();
    // It ends at the cancel; a panic in it has nothing left to stop at shutdown.
    let _ = feed_task.await;
    tasks.abort_all();
    // Gone already is as good as removed.
    let _ = std::fs::remove_file(&ctx.paths.socket);
    devmode::stop_workspace(&ctx.dev);
    run::end_host_runs(&ctx.paths.work, run::HOST_RUN_GO_MS).await;
    super::stack::forget(&ctx.paths.state);
    start::stop(&ctx).await;
    if ctx.sandbox.is_none()
        && let Some(said) = still_running(&ctx)
    {
        eprintln!("railway stack serve: stopped. {said}");
    }
}

/// What this engine started that goes on after it stops, said plainly at its exit off a sandbox: the project's
/// containers (the engine stops none of them, so the next start finds them as they were) and the commands of `/run`
/// still going (each in its own process group, by design). `None` when there is neither.
fn still_running(ctx: &Ctx) -> Option<String> {
    let mut said = Vec::new();
    if let Some(plan) = ctx.applied_plan.plan() {
        said.push(format!(
            "The project's containers keep running; `docker compose -p {} stop` stops them.",
            plan.slug
        ));
    }
    // A run is still going while its directory has no `status` (written when the command ends) and its process is.
    let alive = |dir: &Path| {
        std::fs::read_to_string(dir.join("pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
            .is_some_and(|pid| {
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
            })
    };
    let going = std::fs::read_dir(ctx.paths.work.join("runs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|run| !run.path().join("status").exists() && alive(&run.path()))
        .count();
    if going > 0 {
        said.push(format!(
            "{going} command(s) started by a run request are still going."
        ));
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// What `railway stack serve --version-json` prints: how a caller tells a build that has the engine from an older
/// `railway` on the same path (`/usr/bin/railway` in a plain sandbox has no `stack serve`). `engine` is the version of
/// the contract the engine speaks; it rises only when the wire changes.
pub fn version_json() -> serde_json::Value {
    serde_json::json!({
        "engine": ENGINE_CONTRACT,
        "api": v1::API,
        "version": env!("CARGO_PKG_VERSION"),
        "serve": "railway stack serve",
        "relay": "railway stack relay",
        "planUp": true,
        "railwayFile": true,
        // The commit the binary was built from, when the build said it (`RAILWAY_BUILD_COMMIT=<sha> cargo build`).
        "commit": option_env!("RAILWAY_BUILD_COMMIT"),
        "features": ENGINE_FEATURES,
    })
}

/// What this build of the engine offers that a server may depend on, one name per thing a server would break without
/// (`GET /v1`'s `features`). A name is added with the thing; a name is never reused for another meaning.
pub const ENGINE_FEATURES: &[&str] = &[
    "planUp",       // POST /plan/up: a plan or a start document handed in, the bring-up as a job
    "railwayFile", // POST /railway-file, and planning from the workspace's Railway file (with the lend)
    "planSource",  // POST /plan/source: where the plan in force came from
    "propose",     // POST /propose: a Railway file proposed from the code, and written on request
    "down",        // POST /down and POST /services-up
    "hold", // GET /hold holds a request until its service's generation is live (60 s at most)
    "reloadSeen", // a held request passed early when the dev server reloads itself (X-Railway-Reload: seen)
    "doorIds", // /up keyed by the caller's Idempotency-Key, carried up the door unchanged; a re-send joins
    "session", // /session sent up an attached stream while work is in hand and no counted session runs
    "forkHandOver", // serve --fork hands its document to the engine already serving the fork
    "logs",    // POST /logs
    "mcpThroughDev", // `railway mcp` with RAILWAY_MCP_THROUGH_DEV sends every message up through this engine
    "spareDomains", // `spareDomains` taken by POST /plan/up (start document) and POST /fork-ready (the fork's own)
    "stateRestarts", // GET /state carries `restarts`: by service, its restart count, limit, and any give-up
    "railwayNames", // shared names in Railway's spelling too (names.rs): /tmp/railway-dev-fork.json and
    // /work/.railway-dev-forks.json written beside the old; .railway-dev-* and .railway-dev/ read first
    "v1", // the /v1 door: routes by method and path beside the POST spellings (server/v1.rs)
];

/// The version of the engine's contract (`version_json`).
pub const ENGINE_CONTRACT: u32 = 1;

/// The stack's status refresher (feed.rs `Refresher`). Started once the record names a stack, and again
/// only when a later `up` writes the record anew: a refresher that ended (its stack gone, or
/// another refresher took the state directory over) is not fought for.
async fn keep_feed(state: PathBuf, stop: tokio_util::sync::CancellationToken) {
    let file = state.join(feed::PRIVATE_FILE);
    let mut started_for: Option<SystemTime> = None;
    loop {
        // Not written yet (or unreadable): nothing to start a refresher for.
        let written = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        if written.is_some()
            && written != started_for
            && let Some(slug) = feed_slug(&file)
        {
            started_for = written;
            let refresher = feed::Refresher {
                state_dir: state.clone(),
                slug,
                docker: Arc::new(feed::DockerCli),
                // The kernel's guard table as it is now: the feed's `machine` is written only once both its mounts and
                // its guard are read, so without this reader it is never written.
                guard: Some(Arc::new(|| Some(read_guard()))),
            };
            // A refresher that ended (its stack gone, or another took the state directory over) is not fought
            // for: the next record written starts a new one.
            let _ = refresher.spawn(stop.child_token()).await;
            continue;
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(FEED_LOOK) => {}
        }
    }
}

/// The kernel's guard table, read as the feed says it: `nft list table inet <guard>`; a command that cannot run, or runs past [`GUARD_READ`], is status 127, as a shell says.
/// From a cleared environment and, on the engine's multi-threaded runtime, off its workers.
fn read_guard() -> feed::GuardState {
    let list = |table: &str| {
        let mut nft = base::launch::std_command("nft", &[], &[]);
        nft.args(["list", "table", "inet", table]);
        base::launch::run_within(nft, Some(GUARD_READ))
    };
    let read = || list(stack::guard::GUARD_TABLE);
    let off_the_workers = tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    });
    let listed = if off_the_workers {
        tokio::task::block_in_place(read)
    } else {
        read()
    };
    let (status, stdout) = match listed {
        base::launch::Ended::Exited { status, stdout, .. } => (status, stdout),
        _ => (127, String::new()),
    };
    let read = stack::guard::guard_read(status, &stdout);
    feed::GuardState {
        state: read.state,
        attached: read.attached,
        detail: read.detail,
    }
}

/// The longest the guard's table is read for.
const GUARD_READ: Duration = Duration::from_secs(3);

/// How often `keep_feed` looks for a record it has not started a refresher for.
const FEED_LOOK: Duration = Duration::from_secs(2);

/// The stack `S/feed.json` is of (`doc.slug`), when it is there and whole.
fn feed_slug(file: &Path) -> Option<String> {
    let value: serde_json::Value = base::file::read_json(file)?;
    value
        .get("doc")
        .and_then(|doc| doc.get("slug"))
        .and_then(serde_json::Value::as_str)
        .filter(|slug| !slug.is_empty())
        .map(str::to_string)
}

/// Starts the watcher at daemon startup: root the project, state `W`, flush sentinels under the quiet directory
/// when there is one (`<quiet>/flush`). Each generation goes to the lifecycle's `on_generation` (wanted, work,
/// changed while sealed, pump).
fn start_watcher(ctx: &Arc<Ctx>) -> Result<Arc<devmode::watch::Workspace>> {
    let flush_dir = ctx.paths.quiet.as_ref().map(|quiet| quiet.join("flush"));
    let weak = Arc::downgrade(ctx);
    let on_generation: devmode::watch::OnGeneration =
        Arc::new(move |generation, changed: &[String]| {
            if let Some(ctx) = weak.upgrade() {
                devmode::builder::changed(&ctx.dev, generation, changed);
                let rebuilt = || Some(devmode::rebuilds::rebuilds(&ctx.dev, changed));
                // A raise, with the services it rebuilds, for the router log's stale reads (`raised`).
                router_log::of(&ctx.status).raised(generation, rebuilt());
                // `raised`: what each generation rebuilds, for /state's `services` (state.rs `relabel`).
                state::raised(&ctx.paths.work, generation, rebuilt());
                hooks::core(&ctx).on_generation(generation, changed);
                // The generation's publish: the pending file and the labels a generation
                // that rebuilds nothing moves, written as it is raised, not up to a poll later.
                router_log::publish_now(&ctx.status);
            }
        });
    devmode::start_workspace(
        &ctx.dev,
        devmode::make_ignored(ctx.paths.project.clone()),
        flush_dir,
        Some(on_generation),
    )
}

/// `railway stack relay` (`relay.rs`).
pub async fn relay(args: RelayArgs) -> Result<()> {
    // Without `--dir`: the newest daemon under /work, as the server looks (it runs the
    // bare command through `bash -lc`, whose working directory is no workspace).
    match args.dir {
        Some(dir) => relay::run(Paths::for_project(&dir)?).await,
        None => relay::run_newest().await,
    }
}

/// The signals that stop the engine: SIGINT or SIGTERM; and off a sandbox SIGHUP too, so a closed terminal stops it
/// as Ctrl-C does (removing its socket and stopping its workspace) instead of killing it where it stands. In a
/// sandbox the session that keeps it is detached, and SIGHUP keeps its old meaning.
struct StopSignals {
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
}

impl StopSignals {
    /// Listens from now on. A signal that cannot be listened for keeps its default (SIGTERM, SIGHUP: the process ends).
    fn listen(hangup: bool) -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                term: signal(SignalKind::terminate()).ok(),
                hup: hangup.then(|| signal(SignalKind::hangup()).ok()).flatten(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = hangup;
            Self {}
        }
    }

    /// Returns at the first of them.
    async fn wait(self) {
        #[cfg(unix)]
        {
            let Self { mut term, mut hup } = self;
            async fn on(signal: Option<&mut tokio::signal::unix::Signal>) {
                match signal {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }
            tokio::select! {
                // A Ctrl-C that cannot be listened for is a stop now, as before.
                _ = tokio::signal::ctrl_c() => {}
                _ = on(term.as_mut()) => {}
                _ = on(hup.as_mut()) => {}
            }
        }
        #[cfg(not(unix))]
        {
            // A Ctrl-C that cannot be listened for is a stop now.
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(test)]
mod testing {
    use super::*;

    /// A daemon context over a temporary workspace. Keep the `TempDir` alive.
    pub fn ctx() -> (tempfile::TempDir, Arc<Ctx>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut paths = Paths::for_project(dir.path()).expect("paths");
        paths.quiet = Some(dir.path().join("shm"));
        std::fs::create_dir_all(&paths.work).expect("work dir");
        let ctx = Ctx::new(paths);
        (dir, ctx)
    }
}

#[cfg(test)]
mod layers;
#[cfg(all(test, unix))]
mod tests;
