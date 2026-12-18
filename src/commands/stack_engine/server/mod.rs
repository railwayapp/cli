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

use crate::commands::stack_engine::base::lock::LockAnyway;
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
    types::{LockState, MachineRef, ReadyStep, Where},
};
use super::{
    base, checks, compose, devmode, docker, feed, git, hosted, lifecycle, machine, plan, propose,
    railway_file, router_log, run, stack, standing, state, types,
};
use base::paths::{Paths, live_socket};

/// Keep a project's services running for a directory and serve its tools
///
/// The long-running half of `railway stack`: it builds and runs the services of the
/// directory's project in containers, makes each edit live, and answers requests from
/// Railway's tools on a local socket until it is stopped. Run it in the directory of a
/// project (a git checkout); it needs Docker. It calls no Railway API.
// A flag given twice counts once (the last value wins): the prepare-to-stop script carries the engine's flags, and a
// host may add some of the same when it runs the script.
#[derive(Debug, Parser)]
#[clap(
    args_override_self = true,
    after_help = r#"Examples:
  railway stack serve
  railway stack serve --dir ./my-app
  railway stack serve --version-json"#
)]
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

    /// Stay in the foreground as the session that keeps a machine awake, with the engine itself in the background
    #[clap(long)]
    pub durable: bool,

    /// Once serving, rebind the engine with this JSON document (`POST /v1/machine/rebind`'s body)
    #[clap(long = "rebind", value_name = "FILE")]
    pub rebind: Option<PathBuf>,

    /// This machine's identity: state on the disk recorded under another identity is adopted only by a rebind
    #[clap(long, value_name = "ID")]
    pub machine_id: Option<String>,

    /// Keep the engine's state in `<project>/.railway/local`, where the program that started it reads it
    #[clap(long)]
    pub state_in_project: bool,

    /// This machine is dedicated to the engine (a hosted machine, never a person's own computer): the steps that
    /// change the machine (`--listen-all`, `--pass-environment`, `--may-stop-docker`, `--block-network`) act only with
    /// it. Needs `--machine-id`
    #[clap(long, requires = "machine_id")]
    pub dedicated_machine: bool,

    /// Publish the project's routes on every address (only with `--dedicated-machine`). Nothing else then guards the
    /// apps and the hold port: the machine's own network policy must
    #[clap(long)]
    pub listen_all: bool,

    /// A directory whose subdirectories may be mounted into containers as volumes (repeatable)
    #[clap(long, value_name = "DIR")]
    pub volume_root: Vec<PathBuf>,

    /// Children keep the engine's whole environment (only with `--dedicated-machine`)
    #[clap(long)]
    pub pass_environment: bool,

    /// The engine may stop the machine's Docker when the machine is about to stop (only with `--dedicated-machine`)
    #[clap(long)]
    pub may_stop_docker: bool,

    /// Block new connections from this machine and its containers to this network (CIDR, repeatable), through an
    /// nftables table of the engine's own. Needs `--dedicated-machine` and a working `nft`, or nothing is started;
    /// without it no firewall is touched
    #[clap(long = "block-network", value_name = "CIDR", value_parser = stack::guard::parse_network)]
    pub block_network: Vec<String>,

    /// The Railpack binary to build with, in place of the one on PATH or the one the engine fetches
    #[clap(long, value_name = "PATH")]
    pub railpack: Option<String>,

    /// Seconds every service has to become healthy, at least
    #[clap(long, value_name = "SECONDS")]
    pub start_timeout: Option<u64>,

    /// A factor on every start budget, for a slow machine
    #[clap(long, value_name = "FACTOR", value_parser = clap::value_parser!(u64).range(1..))]
    pub start_timeout_scale: Option<u64>,

    /// When the production image is built: `check` (only when a check asks for it) or `background` (by itself once
    /// edits have been quiet for 60 s); default: `background` on two or more CPUs
    #[clap(long, value_name = "WHEN", value_parser = ["check", "background"])]
    pub production_build: Option<String>,

    /// This process is the daemon a counted session started in the background (the engine to itself)
    #[clap(long, hide = true)]
    pub detached: bool,

    /// Write the project's prepare-to-stop script to this file, for the machine to run before it stops (with
    /// `--machine-id`)
    #[clap(long, value_name = "FILE")]
    pub prepare_stop_file: Option<PathBuf>,

    /// The prepare-to-stop script written with `--prepare-stop-file` ends its run within this many seconds
    /// (it is run with `--deadline-secs`); default: no forced end
    #[clap(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(3..))]
    pub prepare_stop_deadline_secs: Option<u64>,

    /// With `--prepare-stop`: the process is gone this many seconds after it began, whatever it is doing
    #[clap(long, hide = true, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(3..))]
    pub deadline_secs: Option<u64>,

    /// A directory outside the project where the program that started the engine keeps records for it: `seed.json`
    /// (`head`, the commit the workspace was seeded from; `idleTimeoutMinutes`), `origin.json` and `clone.json`.
    /// Without it nothing outside the project is read
    #[clap(long, value_name = "DIR")]
    pub records_dir: Option<PathBuf>,

    /// A file outside the project that every snapshot's take also vouches for (repeatable)
    #[clap(long, value_name = "FILE")]
    pub snapshot_file: Vec<PathBuf>,

    /// A directory outside the project (a data store, such as Docker's volume directory) that every snapshot's take
    /// also checks for writes (repeatable). Without it no directory outside the project is walked
    #[clap(long, value_name = "DIR")]
    pub snapshot_store: Vec<PathBuf>,

    /// A resolver (an IP address) to give every container while networks are blocked with `--block-network`
    /// (repeatable); default: the machine's own resolvers
    #[clap(long, value_name = "IP")]
    pub dns: Vec<std::net::IpAddr>,

    /// Where a `--rebind` start writes its record (its state and the rebind's answer) for the caller; without it no
    /// record is written
    #[clap(long, value_name = "FILE")]
    pub rebind_record: Option<PathBuf>,

    /// With `--prepare-stop`, or written into the `--prepare-stop-file` script: stop the engine's own writers of the
    /// project before the disk is synced
    #[clap(long, hide = true)]
    pub quiet_writers: bool,

    /// With `--prepare-stop`, or written into the `--prepare-stop-file` script: stop the machine's Docker last (with
    /// `--may-stop-docker` on a dedicated machine)
    #[clap(long, hide = true)]
    pub stop_docker: bool,

    /// Run once as the project's prepare-to-stop (the machine is about to stop), not as an engine
    #[clap(long, hide = true)]
    pub prepare_stop: bool,
}

/// Relay JSON lines on stdin and stdout to the engine of a directory
#[derive(Debug, Parser)]
pub struct RelayArgs {
    /// The project's directory
    #[clap(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// With no `--dir`: the newest engine of a project directly under this directory
    #[clap(long, value_name = "DIR", conflicts_with = "dir")]
    pub search_root: Option<PathBuf>,

    /// This machine's identity, as its engine was started with (a session record naming another one is not believed)
    #[clap(long, value_name = "ID")]
    pub machine_id: Option<String>,

    /// The engine keeps its state in the project (`serve --state-in-project`)
    #[clap(long)]
    pub state_in_project: bool,
}

/// The daemon's shared state. Each package reads what it needs; fields marked with an
/// owner are written only by that package.
pub(in crate::commands::stack_engine::server) struct Ctx {
    pub paths: Paths,
    /// The machine the engine was started as (`--machine-id`).
    pub machine: Option<MachineRef>,
    /// The clone's label, when the machine is one (lifecycle).
    pub clone_label: Mutex<Option<String>>,
    /// The kernel's lock on the workspace, held from the start until the stop (`identity::hold_workspace`).
    pub workspace_hold: Mutex<Option<lifecycle::identity::WorkspaceHold>>,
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
    /// `Some(running)` inside a machine: whether the counted session runs (lifecycle).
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
        let machine = lifecycle::identity::machine_id_for(&paths.project);
        Self::new_as(paths, machine)
    }

    /// [`Ctx::new`] for the machine named `machine` (`--machine-id`; a test gives its own).
    pub fn new_as(paths: Paths, machine_id: Option<String>) -> Arc<Self> {
        let machine = machine_id.map(|id| MachineRef { id, name: None });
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
                machine.as_ref().map(|m| m.id.clone()),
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
                machine,
                clone_label: Mutex::new(None),
                workspace_hold: Mutex::new(None),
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
            machine: self.machine.clone(),
            clone_label: self.clone_label.lock_anyway().clone(),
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
    let machine_id = args
        .machine_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let dedicated = base::settings::dedicated(args.dedicated_machine, machine_id.as_deref());
    // A firewall the caller asked for is never left out quietly: refused before anything is set or written.
    if !args.prepare_stop {
        may_block(&args.block_network, dedicated, stack::guard::nft_runs)?;
    }
    // Before anything reads them: where the state lives depends on them.
    base::settings::set(base::settings::Settings {
        machine_id,
        state_in_project: args.state_in_project,
        listen_all: args.listen_all,
        volume_roots: args.volume_root.clone(),
        pass_environment: args.pass_environment,
        may_stop_docker: args.may_stop_docker,
        dedicated,
        prepare_stop: args.prepare_stop,
        prepare_stop_file: args.prepare_stop_file.clone(),
        block_networks: args.block_network.clone(),
        railpack: args.railpack.clone().filter(|p| !p.trim().is_empty()),
        start_timeout: args.start_timeout.filter(|s| *s > 0),
        start_timeout_scale: args.start_timeout_scale,
        production_build: args.production_build.clone(),
        detached: args.detached,
        deadline_secs: args.deadline_secs,
        prepare_stop_deadline_secs: args.prepare_stop_deadline_secs,
        records_dir: args.records_dir.clone(),
        snapshot_files: args.snapshot_file.clone(),
        snapshot_stores: args.snapshot_store.clone(),
        dns: args.dns.iter().map(ToString::to_string).collect(),
        rebind_record: args.rebind_record.clone(),
        quiet_writers: args.quiet_writers,
        stop_docker: args.stop_docker,
    });
    let paths = Paths::for_project(&dir)?;
    // The machine's prepare-to-stop (the script `--prepare-stop-file` writes): nothing of an engine starts, and the
    // live engine's state and the note its clients read are left as they are.
    if args.prepare_stop {
        return lifecycle::teardown::run_as_prepare(&paths.project)
            .await
            .map(|_| ());
    }
    // Where clients find this engine's state: a note in this user's own state home, or none.
    base::paths::note_state_place(&paths.project, args.state_in_project);
    // `--rebind`: the document is checked, and the project a copy of one that was brought up, before anything is
    // written.
    let rebind = match &args.rebind {
        Some(file) => Some(lifecycle::rebind::read_rebind(
            file,
            &paths.state,
            &paths.project,
        )?),
        None => None,
    };
    prepare_state(&paths)?;
    // The counted session: in a machine, `--durable` not detached is not the daemon.
    if let Some(ended) = start::durable(&paths, args.durable).await {
        return ended.map(|_| ());
    }
    // A token a cloned disk carried from another machine is replaced, and the router told. Its fate is said in the
    // feed's own files; the engine serves whatever it is.
    // The machine by name (the variable, else its seed record): the token says which machine it belongs to.
    let _ = super::compose::rotate_feed_token(
        &paths.state,
        &base::machine_id::machine_id_for(&paths.project).unwrap_or_default(),
    );
    let ctx = Ctx::new(paths);
    // `/plan/up` brings services up through the real Docker stack (stack.rs).
    hosts::install_for(&ctx);
    // Docker's buildx and Compose plugins, asked once at start off the start's path: a miss is said here, and each
    // bring-up refuses in the same words (stack.rs `docker_ready`).
    tokio::spawn(async {
        if let Some(stack) = super::up::installed_stack()
            && let Err(missing) = stack.docker_ready().await
        {
            eprintln!("railway stack serve: {missing}");
        }
    });
    if let Ok((_, in_use)) = plan::take_plan(&ctx.paths.state, types::PlanHow::Start) {
        *ctx.plan_in_use.lock_anyway() = in_use;
    }
    if let Err(error) = start::start(&ctx).await {
        return hand_rebind_over_or_fail(&ctx, rebind, error).await;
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
    serve_until_stopped(ctx, listeners, rebind).await;
    Ok(())
}

/// Whether the networks named with `--block-network` can be blocked here: on a dedicated machine whose `nft` runs.
/// Nothing named, nothing is asked of the machine.
fn may_block(
    networks: &[String],
    dedicated: bool,
    nft_runs: impl FnOnce() -> Result<(), stack::guard::GuardError>,
) -> Result<(), stack::guard::GuardError> {
    if networks.is_empty() {
        return Ok(());
    }
    if !dedicated {
        return Err(stack::guard::GuardError::NotDedicated);
    }
    nft_runs()
}

/// Makes the state directory and its workspace.
///
/// Off a machine the state directory is the person's own, outside the checkout (`base::paths::state_dir`): it must be
/// this user's, 0700 and not a link, and nothing in the project is looked at.
///
/// With `--state-in-project` it stays in the checkout, where the program that started the engine reads it: it is checked for what a repository could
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
    }
    if base::settings::get().machine_id.is_some() {
        machine_dir_is_the_users(&paths.project)?;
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

/// The most entries of the state directory looked at for a link at the start: far above what an engine leaves there,
/// so the look ends quickly whatever a repository holds.
const STATE_LOOK_MOST: usize = 20_000;

/// In a machine, where the state directory is in the checkout: refuses one the project could have planted. The engine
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

/// With `--machine-id`, the machine operations (a pause's take, the prepare-to-stop) keep files in
/// `<project>/.railway/local/machine` (names.rs), whatever the state directory is. None of `.railway`,
/// `.railway/local` or `.railway/local/machine` may be a link a repository planted, which would send those writes
/// outside the project; and `.railway/local` is kept out of git (`.gitignore` is `*`), so the take's files never show
/// as the person's changes.
fn machine_dir_is_the_users(project: &Path) -> Result<()> {
    let local = base::paths::in_checkout(project);
    let machine = super::names::machine_dir(project);
    for dir in [project.join(".railway"), local.clone(), machine.clone()] {
        if std::fs::symlink_metadata(&dir).is_ok_and(|found| found.file_type().is_symlink()) {
            anyhow::bail!(
                "{} is a link: the engine keeps its machine files only in a directory of the project's own",
                dir.display()
            );
        }
    }
    std::fs::create_dir_all(&machine)
        .with_context(|| format!("could not create {}", machine.display()))?;
    let ignore = local.join(".gitignore");
    if std::fs::symlink_metadata(&ignore).is_err() {
        std::fs::write(&ignore, "*\n")
            .with_context(|| format!("could not write {}", ignore.display()))?;
    }
    Ok(())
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

/// A start that failed. In a clone where a plain session's engine came up first, the clone document goes to that
/// engine instead of away, and this process ends well; otherwise the failure is the answer.
async fn hand_rebind_over_or_fail(
    ctx: &Arc<Ctx>,
    rebind: Option<RebindDocument>,
    error: anyhow::Error,
) -> Result<()> {
    let taken = error.downcast_ref::<start::WorkspaceTaken>().is_some();
    let Some(body) = rebind.filter(|_| taken) else {
        return Err(error);
    };
    eprintln!(
        "railway stack serve: another engine serves this workspace: the rebind document is handed to it"
    );
    lifecycle::rebind::rebind_hand_over(
        &live_socket(&ctx.paths),
        &ctx.paths.project,
        body,
        base::settings::get().rebind_record.as_deref(),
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

/// The document `serve --rebind` was given, checked (`lifecycle::rebind::read_rebind`).
type RebindDocument = serde_json::Map<String, serde_json::Value>;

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
async fn serve_until_stopped(ctx: Arc<Ctx>, listeners: Listeners, rebind: Option<RebindDocument>) {
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(http::serve_unix(ctx.clone(), listeners.unix));
    if let Some(tcp) = listeners.tcp {
        tasks.spawn(http::serve_tcp(ctx.clone(), tcp));
    }
    tasks.spawn(http::serve_hold(ctx.clone(), listeners.hold));
    let feed_stop = tokio_util::sync::CancellationToken::new();
    let feed_task = tokio::spawn(keep_feed(ctx.paths.state.clone(), feed_stop.clone()));
    if let Some(body) = rebind {
        tasks.spawn(start::rebind_start(
            ctx.clone(),
            body,
            base::settings::get().rebind_record,
        ));
    }

    StopSignals::listen(ctx.machine.is_none()).wait().await;
    // A dev server still starting is not waited for at a stop.
    super::stack::trial::newer_request(&ctx.paths.state);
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
    if ctx.machine.is_none()
        && let Some(said) = still_running(&ctx)
    {
        eprintln!("railway stack serve: stopped. {said}");
    }
}

/// The `docker ps` filters that find this workspace's containers, whatever their Compose project is called: Compose
/// labels each container with the directory of its Compose file, which is this workspace's own state directory (one
/// per checkout), never a folder name two checkouts could share. Compose writes that directory as it was given, which
/// may run through a link (`/var` on macOS, a linked home or project), so the label may carry either the path as given
/// or its real path. Docker requires every label filter of one `docker ps` to match, so each path is its own filter
/// set, run as its own `docker ps`.
fn workspace_filters(state_dir: &Path) -> Vec<Vec<String>> {
    let mut dirs = vec![state_dir.to_path_buf()];
    if let Ok(real) = state_dir.canonicalize()
        && real != state_dir
    {
        dirs.push(real);
    }
    dirs.iter()
        .map(|dir| {
            vec![
                "--filter".to_string(),
                format!(
                    "label=com.docker.compose.project.working_dir={}",
                    dir.display()
                ),
            ]
        })
        .collect()
}

/// What `down`'s Docker keeps of the environment beyond the launch base.
const DOCKER_EXTRA: &[&str] = &["DOCKER_*", "BUILDX_*"];

/// Docker as the engine's own calls run it: the person's `DOCKER_*` and `BUILDX_*` settings (a remote daemon, a
/// context, a config) are kept.
fn docker_command(args: &[String]) -> std::process::Command {
    let mut docker = base::launch::std_command("docker", DOCKER_EXTRA, &[]);
    docker.args(args);
    docker
}

/// With no engine answering: stops the containers this workspace's engines started (found by
/// [`workspace_filters`], so a container is found from the moment it is made, a first bring-up cut short included),
/// as `railway stack down` does through a running engine. The workspace's lock is taken first and held throughout, so
/// nothing is stopped behind an engine that holds it, and no engine starts meanwhile. `Ok(n)`: how many were
/// stopped (0: none was running).
pub fn stop_left_containers(state_dir: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|error| format!("could not create {}: {error}", state_dir.display()))?;
    let held = lifecycle::identity::hold_workspace(state_dir)
        .map_err(|error| format!("could not take the workspace's lock: {error}"))?;
    let Some(_held) = held else {
        return Err(match lifecycle::identity::workspace_holder(state_dir) {
            Some(pid) => format!(
                "the engine with process id {pid} holds this workspace but does not answer; stop it with `kill {pid}`, then run `railway stack down` again"
            ),
            None => "another engine holds this workspace but does not answer".to_string(),
        });
    };
    let run = |args: Vec<String>| -> Result<String, String> {
        let shown = args.join(" ");
        match base::launch::run_within(docker_command(&args), Some(Duration::from_secs(120))) {
            base::launch::Ended::Exited {
                status: 0, stdout, ..
            } => Ok(stdout),
            base::launch::Ended::Exited { status, stderr, .. } => Err(format!(
                "`docker {shown}` ended {status}: {}",
                stderr.trim()
            )),
            base::launch::Ended::Failed(error) => Err(format!("Docker could not be run: {error}")),
            base::launch::Ended::OutOfTime => {
                Err(format!("`docker {shown}` did not end within 120 s"))
            }
        }
    };
    let mut ids: Vec<String> = Vec::new();
    for filters in workspace_filters(state_dir) {
        let mut list = vec!["ps".to_string(), "-q".to_string()];
        list.extend(filters);
        for id in run(list)?.lines().map(str::trim) {
            if !id.is_empty() && !ids.iter().any(|seen| seen == id) {
                ids.push(id.to_string());
            }
        }
    }
    if ids.is_empty() {
        return Ok(0);
    }
    let mut stop = vec!["stop".to_string()];
    stop.extend(ids.iter().cloned());
    run(stop)?;
    Ok(ids.len())
}

/// What this engine started that goes on after it stops, said plainly at its exit off a machine: the project's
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
/// `railway` on the same path (`/usr/bin/railway` in a plain machine has no `stack serve`). `engine` is the version of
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
    "planUp",      // POST /plan/up: a plan or a start document handed in, the bring-up as a job
    "railwayFile", // POST /railway-file, and planning from the workspace's Railway file (with the lend)
    "planSource",  // POST /plan/source: where the plan in force came from
    "propose",     // POST /propose: a Railway file proposed from the code, and written on request
    "down",        // POST /down and POST /services-up
    "hold", // GET /hold holds a request until its service's generation is live (60 s at most)
    "reloadSeen", // a held request passed early when the dev server reloads itself (X-Railway-Reload: seen)
    "doorIds", // /up keyed by the caller's Idempotency-Key, carried up the door unchanged; a re-send joins
    "session", // /session sent up an attached stream while work is in hand and no counted session runs
    "rebindHandOver", // serve --rebind hands its document to the engine already serving the clone
    "logs",    // POST /logs
    "mcpEngineDir", // `railway mcp --engine-dir <dir>` sends every message up through this engine
    "spareDomains", // `spareDomains` taken by POST /plan/up (start document) and POST /rebind (the clone's own)
    "stateRestarts", // GET /state carries `restarts`: by service, its restart count, limit, and any give-up
    "railwayNames",  // shared names in Railway's spelling (names.rs): S/related.json, the project's
    // .railway/local/machine/, and the records read from --records-dir
    "v1", // the /v1 door: routes by method and path beside the POST spellings (server/v1.rs)
    "machineApi", // /v1/machine/* and /v1/upward/*, and serve's --machine-id, --rebind and the other machine flags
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
/// From a cleared environment and, on the engine's multi-threaded runtime, off its workers. With nothing blocked
/// (`--block-network`) nothing is read: there is no guard.
fn read_guard() -> feed::GuardState {
    let Some(blocked) = stack::guard::blocked_here() else {
        return feed::GuardState {
            state: "none".into(),
            attached: vec![],
            detail: stack::guard::NOTHING_BLOCKED.into(),
        };
    };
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
    let read = stack::guard::guard_read(&blocked.networks, status, &stdout);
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
    base::settings::set(base::settings::Settings {
        machine_id: args
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        state_in_project: args.state_in_project,
        ..base::settings::Settings::default()
    });
    match (args.dir, args.search_root) {
        (Some(dir), _) => relay::run(Paths::for_project(&dir)?).await,
        // The newest engine under a root: a caller that runs the bare command through a login shell, whose working
        // directory is no workspace.
        (None, Some(root)) => relay::run_newest(&root).await,
        (None, None) => {
            relay::run(Paths::for_project(
                &std::env::current_dir().context("no current directory")?,
            )?)
            .await
        }
    }
}

/// The signals that stop the engine: SIGINT or SIGTERM; and off a machine SIGHUP too, so a closed terminal stops it
/// as Ctrl-C does (removing its socket and stopping its workspace) instead of killing it where it stands. In a
/// machine the session that keeps it is detached, and SIGHUP keeps its old meaning.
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

#[cfg(test)]
mod args_tests {
    use super::*;

    fn serve(words: &[&str]) -> Result<ServeArgs, clap::Error> {
        ServeArgs::try_parse_from(std::iter::once("serve").chain(words.iter().copied()))
    }

    // A dedicated machine is something its caller states, with the machine's id; never the default.
    #[test]
    fn a_dedicated_machine_is_stated_with_its_id() {
        assert!(!serve(&[]).unwrap().dedicated_machine);
        assert!(serve(&["--dedicated-machine"]).is_err());
        let args = serve(&["--dedicated-machine", "--machine-id", "m-1"]).unwrap();
        assert!(args.dedicated_machine);
    }

    // What used to be read from the environment is a flag of serve's: none of them is set unless given.
    #[test]
    fn the_engines_knobs_are_flags() {
        let none = serve(&[]).unwrap();
        assert_eq!(
            (
                none.railpack,
                none.start_timeout,
                none.start_timeout_scale,
                none.production_build,
                none.detached
            ),
            (None, None, None, None, false)
        );
        let all = serve(&[
            "--railpack",
            "/opt/railpack",
            "--start-timeout",
            "90",
            "--start-timeout-scale",
            "3",
            "--production-build",
            "check",
            "--detached",
        ])
        .unwrap();
        assert_eq!(
            (
                all.railpack.as_deref(),
                all.start_timeout,
                all.start_timeout_scale,
                all.production_build.as_deref(),
                all.detached
            ),
            (
                Some("/opt/railpack"),
                Some(90),
                Some(3),
                Some("check"),
                true
            )
        );
        assert!(serve(&["--production-build", "sometimes"]).is_err());
        assert!(serve(&["--start-timeout-scale", "0"]).is_err());
    }

    // The prepare-to-stop is ended early only when its caller names a deadline; the steps then fit two seconds inside it.
    #[test]
    fn the_prepare_to_stop_has_a_deadline_only_when_given() {
        let none = serve(&["--prepare-stop"]).unwrap();
        assert_eq!(
            (none.deadline_secs, none.prepare_stop_deadline_secs),
            (None, None)
        );
        let given = serve(&["--prepare-stop", "--deadline-secs", "28"]).unwrap();
        assert_eq!(given.deadline_secs, Some(28));
        assert!(serve(&["--deadline-secs", "1"]).is_err());
        let written = serve(&["--prepare-stop-deadline-secs", "28"]).unwrap();
        assert_eq!(written.prepare_stop_deadline_secs, Some(28));
        assert_eq!(lifecycle::teardown::budget_for(None), None);
        assert_eq!(lifecycle::teardown::budget_for(Some(28)), Some(26_000));
        assert_eq!(lifecycle::teardown::budget_for(Some(3)), Some(1_000));
    }

    // No network is blocked unless named; each one named is a network, said canonically.
    #[test]
    fn networks_are_blocked_only_as_named() {
        assert!(serve(&[]).unwrap().block_network.is_empty());
        let args = serve(&[
            "--block-network",
            "10.1.0.0/8",
            "--block-network",
            "fd12::/16",
        ])
        .unwrap();
        assert_eq!(args.block_network, vec!["10.0.0.0/8", "fd12::/16"]);
        assert!(serve(&["--block-network", "10.0.0.1"]).is_err());
    }

    // Asked to block a network, the engine starts only on a dedicated machine whose nft runs, and says why not;
    // asked nothing, it asks nothing of the machine.
    #[test]
    fn blocking_a_network_needs_a_dedicated_machine_and_nft() {
        use stack::guard::GuardError;
        let asked = std::cell::Cell::new(0);
        let nft = || {
            asked.set(asked.get() + 1);
            Ok(())
        };
        assert_eq!(may_block(&[], false, nft), Ok(()));
        assert_eq!(asked.get(), 0, "nothing named: nft is not even looked for");
        let ten = vec!["10.0.0.0/8".to_string()];
        assert_eq!(
            may_block(&ten, false, || unreachable!("not dedicated: refused first")),
            Err(GuardError::NotDedicated)
        );
        assert_eq!(
            may_block(&ten, true, || Err(GuardError::NftUnavailable(
                "No such file or directory".into()
            ))),
            Err(GuardError::NftUnavailable(
                "No such file or directory".into()
            ))
        );
        assert_eq!(may_block(&ten, true, nft), Ok(()));
        assert!(
            GuardError::NftUnavailable("x".into())
                .to_string()
                .starts_with("--block-network needs nftables, and nft could not be run (x): nothing was started")
        );
    }
}

#[cfg(test)]
mod serve_args_tests {
    use super::*;

    // The prepare-to-stop script carries the engine's flags and passes the host's own after them ("$@"): a flag given
    // twice must not make the prepare refuse to run.
    #[test]
    fn a_flag_given_twice_is_taken_once() {
        let parsed = ServeArgs::try_parse_from([
            "serve",
            "--prepare-stop",
            "--machine-id",
            "m-1",
            "--stop-docker",
            "--deadline-secs",
            "20",
            "--stop-docker",
            "--deadline-secs",
            "30",
            "--machine-id",
            "m-1",
        ])
        .unwrap();
        assert!(parsed.stop_docker && parsed.prepare_stop);
        assert_eq!(parsed.deadline_secs, Some(30));
    }
}
