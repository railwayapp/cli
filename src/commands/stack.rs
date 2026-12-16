//! `railway stack`: run a project's services on this machine from its Railway file (`.railway/railway.ts`).
//!
//! The work is done by a local engine: one long-running process per project directory that builds and runs the
//! services in Docker containers and answers requests on a Unix socket. `up`, `down`, `status`, `logs`, `exec` and
//! `job` are thin clients of that socket; `serve` (the engine itself) and `relay` (JSON lines on stdio to the socket, how
//! Railway's server reaches an engine inside a machine) are hidden, for Railway's own tools.
//!
//! The engine needs Unix sockets and runs on macOS and Linux only. On Windows it is not compiled, and every
//! `railway stack` command says so in one sentence (see the `windows` module at the end).

use std::path::PathBuf;

use clap::Subcommand;

use super::*;

/// Run a project's services on this machine from its Railway file (experimental)
#[derive(Debug, Parser)]
#[clap(
    hide = true,
    subcommand_required = true,
    arg_required_else_help = true,
    after_help = "Examples:\n\n  railway stack up -d\n  railway stack status\n  railway stack logs web -f\n  railway stack exec web -- ls -la\n  railway stack job sweep\n  railway stack dev worker -- node worker.js\n  railway stack down"
)]
pub struct Args {
    #[clap(subcommand)]
    command: Command,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Subcommand)]
enum Command {
    /// Build and start the project's services, starting the local engine if it is not running
    Up(UpArgs),
    /// Stop the project's services and the local engine
    Down(DirArgs),
    /// Show the local engine and the state of each service
    Status(StatusArgs),
    /// Show the recent output of a service, or of every service
    Logs(LogsArgs),
    /// Run a command inside a running service's container
    Exec(ExecArgs),
    /// Run a cron service's job once now, and exit with its exit code
    Job(JobArgs),
    /// Set the command a service runs here, run it as built, or go back to the engine's choice
    #[clap(
        after_help = "Examples:\n\n  railway stack dev worker -- node worker.js\n  railway stack dev web --forbid\n  railway stack dev worker --clear"
    )]
    Dev(DevArgs),
    /// Run the local engine in the foreground (for Railway's tools)
    #[clap(
        hide = true,
        after_help = "Examples:\n  railway stack serve\n  railway stack serve --dir ./my-app\n  railway stack serve --version-json"
    )]
    Serve(Box<ServeArgs>),
    /// Relay JSON lines on stdin and stdout to the local engine (for Railway's tools)
    #[clap(hide = true)]
    Relay(RelayArgs),
}

// On Windows the engine's commands only refuse: their arguments are not read.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct UpArgs {
    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// The project's directory, as `--dir` gives it
    #[clap(value_name = "DIR", conflicts_with = "dir", hide = true)]
    path: Option<PathBuf>,

    /// Leave the engine running in the background and return once the services are up (exit 1 if they fail)
    #[clap(short, long)]
    detach: bool,

    /// Start only this service (repeat for more); default: every service in the Railway file
    #[clap(long = "service", value_name = "SERVICE")]
    services: Vec<String>,

    /// Print the result as JSON on stdout (progress still goes to stderr)
    #[clap(long)]
    json: bool,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct DirArgs {
    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct StatusArgs {
    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Print the engine's answers as JSON
    #[clap(long)]
    json: bool,

    /// Keep watching, printing again whenever something changes (Ctrl-C to stop)
    #[clap(long, conflicts_with = "json")]
    watch: bool,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct LogsArgs {
    /// The service (default: every service)
    service: Option<String>,

    /// Keep printing new output (Ctrl-C to stop)
    #[clap(short, long)]
    follow: bool,

    /// How many recent lines of each service (at most 400)
    #[clap(short = 'n', long = "lines", default_value_t = 60)]
    lines: u32,

    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct ExecArgs {
    /// The service whose container runs the command
    service: String,

    /// The command and its arguments, after `--`
    #[clap(last = true, required = true, value_name = "COMMAND")]
    command: Vec<String>,

    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
struct JobArgs {
    /// The cron service whose job runs
    service: String,

    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Parser)]
#[clap(group(clap::ArgGroup::new("what").required(true).args(["command", "forbid", "clear"])))]
struct DevArgs {
    /// The service
    service: String,

    /// The command the service runs, after `--`
    #[clap(last = true, value_name = "COMMAND")]
    command: Vec<String>,

    /// Run the service as built, with no dev command
    #[clap(long)]
    forbid: bool,

    /// Go back to the command the engine chooses
    #[clap(long)]
    clear: bool,

    /// The project's directory (default: the current directory)
    #[clap(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Print the engine's answer as JSON
    #[clap(long)]
    json: bool,
}

pub use platform::{RelayArgs, ServeArgs, capabilities, relay, serve};

pub async fn command(args: Args) -> Result<()> {
    match args.command {
        // The engine and its relay speak to programs: no banner.
        Command::Serve(serve_args) => serve(*serve_args).await,
        Command::Relay(relay_args) => relay(relay_args).await,
        command => {
            eprintln!(
                "{}",
                "Experimental feature. API may change without notice.".yellow()
            );
            platform::person(command).await
        }
    }
}

#[cfg(not(windows))]
use client as platform;
#[cfg(windows)]
use windows as platform;

/// The client side of the engine's socket, and the engine's own entry points.
#[cfg(not(windows))]
mod client {
    use std::{
        path::{Path, PathBuf},
        process::Stdio,
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, bail};
    use indexmap::IndexMap;
    use serde::Deserialize;
    use serde_json::{Value, json};

    use crate::commands::stack_engine::{
        Answers, DAEMON_LOG_FILE, Paths, daemon_answers, in_checkout, live_socket, private_dir,
        request_unix, stop_left_containers, version_json,
    };
    pub use crate::commands::stack_engine::{RelayArgs, ServeArgs, relay, serve};

    use super::{Command, DevArgs, DirArgs, ExecArgs, JobArgs, LogsArgs, StatusArgs, UpArgs};

    /// What `railway version --json` says of the engine: what `serve --version-json` prints.
    pub fn capabilities() -> Value {
        version_json()
    }

    pub async fn person(command: Command) -> Result<()> {
        match command {
            Command::Up(args) => up(args).await,
            Command::Down(args) => down(args).await,
            Command::Status(args) => status(args).await,
            Command::Logs(args) => logs(args).await,
            Command::Exec(args) => exec(args).await,
            Command::Job(args) => job(args).await,
            Command::Dev(args) => dev(args).await,
            Command::Serve(_) | Command::Relay(_) => Ok(()),
        }
    }

    /// How long a just-started engine has to answer on its socket.
    const START_WAIT: Duration = Duration::from_secs(60);
    /// How often a bring-up or a followed log is read again.
    const POLL: Duration = Duration::from_secs(1);

    fn project_paths(dir: Option<PathBuf>) -> Result<Paths> {
        let dir = match dir {
            Some(dir) => dir,
            None => std::env::current_dir().context("no current directory")?,
        };
        Paths::for_project(&dir)
    }

    /// An engine answering on its socket.
    struct Engine {
        socket: String,
    }

    impl Engine {
        /// The engine serving this project now, if one answers.
        async fn find(paths: &Paths) -> Option<Self> {
            let socket = live_socket(paths).to_string_lossy().into_owned();
            match daemon_answers(&socket, Duration::from_secs(2)).await {
                Answers::Identity(_) => Some(Self { socket }),
                _ => None,
            }
        }

        /// One request on the engine's `/v1` door (`GET` with no body): the status and the reply's JSON.
        async fn call(
            &self,
            method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<(u16, Value)> {
            let body = body.map(Value::to_string);
            let (status, text) = request_unix(&self.socket, method, path, None, body.as_deref())
                .await
                .map_err(|why| {
                    anyhow::anyhow!("the local engine did not answer {method} {path}: {why}")
                })?;
            let reply = serde_json::from_str(&text).with_context(|| {
                format!("the local engine's answer to {method} {path} is not JSON")
            })?;
            Ok((status, reply))
        }

        /// A request that must succeed: its reply, or the engine's error in its own words.
        async fn ask(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
            let (status, reply) = self.call(method, path, body).await?;
            if status != 200 {
                bail!("{}", error_of(&reply, status));
            }
            Ok(reply)
        }

        /// The engine's process id, as it says it (`GET /v1`).
        async fn pid(&self) -> Result<i32> {
            let identity = self.ask("GET", "/v1", None).await?;
            identity
                .get("pid")
                .and_then(Value::as_i64)
                .and_then(|pid| i32::try_from(pid).ok())
                .context("the local engine did not say its process id")
        }
    }

    /// A path segment: anything but letters, digits and `-._~` percent-encoded.
    fn segment(text: &str) -> String {
        text.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    fn error_of(reply: &Value, status: u16) -> String {
        match reply.get("error").and_then(Value::as_str) {
            Some(error) => error.to_string(),
            None => format!("the local engine answered {status}"),
        }
    }

    fn no_engine(paths: &Paths) -> String {
        format!(
            "No local engine is running for {}. Start one with `railway stack up`.",
            paths.project.display()
        )
    }

    // ---- up ------------------------------------------------------------------------------------------------------

    /// The bring-up job as the engine reports it (`GET /v1/up`).
    #[derive(Debug, Deserialize)]
    struct Job {
        state: String,
        step: String,
        #[serde(default)]
        services: IndexMap<String, Progress>,
        failure: Option<Failure>,
    }

    #[derive(Debug, Clone, PartialEq, Deserialize)]
    struct Progress {
        phase: String,
        detail: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct Failure {
        step: String,
        service: Option<String>,
        reason: String,
        #[serde(default)]
        lines: Vec<String>,
    }

    async fn up(args: UpArgs) -> Result<()> {
        let paths = project_paths(args.dir.or(args.path))?;
        let (engine, mut started) = match Engine::find(&paths).await {
            Some(engine) => (engine, None),
            None => {
                eprintln!("Starting the local engine for {}", paths.project.display());
                let mut child = start_engine(&paths)?;
                // The engine runs in a process group of its own, so a Ctrl-C here does not reach it: one pressed
                // while it starts stops it too, and nothing is left running.
                let waited = tokio::select! {
                    waited = wait_for_engine(&paths, &mut child) => waited,
                    _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("interrupted")),
                };
                match waited {
                    Ok(engine) => (engine, Some(child)),
                    Err(error) => {
                        stop_child(&mut child).await;
                        return Err(error);
                    }
                }
            }
        };
        let attached = started.is_some() && !args.detach;
        let brought_up = tokio::select! {
            result = bring_up(&engine, &args.services, args.json) => result,
            _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("interrupted")),
        };
        if let Err(error) = brought_up {
            // An engine this command started for a bring-up that never began is not left behind; one that ran a
            // failed bring-up is, when detached, so that `status` and `logs` can say what failed.
            if let Some(child) = started.as_mut()
                && (attached || error.downcast_ref::<NotStarted>().is_some())
            {
                stop_child(child).await;
            }
            return Err(error);
        }
        let Some(mut child) = started.filter(|_| attached) else {
            return Ok(());
        };
        eprintln!(
            "The services are up. Press Ctrl-C to stop the engine; the containers keep running until `railway stack down`."
        );
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                stop_child(&mut child).await;
                Ok(())
            }
            ended = child.wait() => {
                let log = paths.state.join(DAEMON_LOG_FILE);
                bail!("the local engine stopped ({}); its log is {}", ended?, log.display())
            }
        }
    }

    /// The bring-up was refused before it began (nothing was built or started).
    #[derive(Debug)]
    struct NotStarted(String);

    impl std::fmt::Display for NotStarted {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for NotStarted {}

    async fn bring_up(engine: &Engine, services: &[String], json: bool) -> Result<()> {
        // The services named, planned from the project's Railway file (none named: every service it describes).
        let (status, reply) = engine
            .call("POST", "/v1/up", Some(&json!({ "services": services })))
            .await?;
        if status != 200 {
            return Err(NotStarted(error_of(&reply, status)).into());
        }
        let job = follow_bring_up(engine).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&job.1)?);
        }
        let job = job.0;
        match (job.state.as_str(), job.failure) {
            ("done", _) => Ok(()),
            (_, Some(failure)) => {
                for line in &failure.lines {
                    eprintln!("  {line}");
                }
                match failure.service {
                    Some(service) => {
                        bail!("{service} failed at {}: {}", failure.step, failure.reason)
                    }
                    None => bail!(
                        "the bring-up failed at {}: {}",
                        failure.step,
                        failure.reason
                    ),
                }
            }
            (state, None) => bail!("the bring-up ended {state} at {}", job.step),
        }
    }

    /// Reads the job until it ends, saying each service's change of phase on stderr. Returns the job and its JSON.
    async fn follow_bring_up(engine: &Engine) -> Result<(Job, Value)> {
        let mut seen: IndexMap<String, Progress> = IndexMap::new();
        loop {
            let reply = engine.ask("GET", "/v1/up", None).await?;
            let value = reply
                .get("job")
                .cloned()
                .context("the local engine has no bring-up")?;
            let job: Job =
                serde_json::from_value(value.clone()).context("the bring-up the engine reports")?;
            for (name, progress) in &job.services {
                if seen.get(name) != Some(progress) {
                    match &progress.detail {
                        Some(detail) => eprintln!("  {name}: {} ({detail})", progress.phase),
                        None => eprintln!("  {name}: {}", progress.phase),
                    }
                    seen.insert(name.clone(), progress.clone());
                }
            }
            if job.state != "running" {
                return Ok((job, value));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Starts `railway stack serve` for the project in its own process group (a Ctrl-C in this terminal is not
    /// its), its output appended to the engine's log in the project's state directory.
    fn start_engine(paths: &Paths) -> Result<tokio::process::Child> {
        use std::os::unix::process::CommandExt;
        // The person's own state directory (outside the checkout, off a machine) is made private before the log is
        // opened in it; a machine's, in the checkout, keeps its mode.
        if paths.state == in_checkout(&paths.project) {
            std::fs::create_dir_all(&paths.state)
                .with_context(|| format!("could not create {}", paths.state.display()))?;
        } else {
            if let Some(home) = paths.state.parent() {
                std::fs::create_dir_all(home)
                    .with_context(|| format!("could not create {}", home.display()))?;
            }
            private_dir(&paths.state)?;
        }
        let log_path = paths.state.join(DAEMON_LOG_FILE);
        let log = open_engine_log(&log_path)
            .with_context(|| format!("could not open {}", log_path.display()))?;
        let exe = std::env::current_exe().context("could not find this program's path")?;
        let mut command = std::process::Command::new(exe);
        command
            .args(["stack", "serve", "--dir"])
            .arg(&paths.project)
            .current_dir(&paths.project)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0);
        tokio::process::Command::from(command)
            .spawn()
            .context("could not start the local engine")
    }

    /// The most the engine's log grows to across starts: at each start a log past it becomes `<name>.1` (replacing
    /// an older one) and a new log begins, so about twice this is kept.
    const ENGINE_LOG_CAP: u64 = 10 << 20;

    /// The engine's log, opened to append, readable by this user only. A link there (a project could carry one
    /// pointing at a file of the person's) is never followed: the open fails.
    fn open_engine_log(path: &Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        if std::fs::symlink_metadata(path)
            .is_ok_and(|found| found.is_file() && found.len() > ENGINE_LOG_CAP)
        {
            let mut rotated = path.as_os_str().to_owned();
            rotated.push(".1");
            std::fs::rename(path, rotated)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
    }

    async fn wait_for_engine(paths: &Paths, child: &mut tokio::process::Child) -> Result<Engine> {
        let began = Instant::now();
        loop {
            if let Some(engine) = Engine::find(paths).await {
                return Ok(engine);
            }
            if let Some(ended) = child.try_wait()? {
                bail!(
                    "the local engine stopped as it started ({ended}); its log is {}",
                    paths.state.join(DAEMON_LOG_FILE).display()
                );
            }
            if began.elapsed() > START_WAIT {
                bail!(
                    "the local engine did not answer within {} s; its log is {}",
                    START_WAIT.as_secs(),
                    paths.state.join(DAEMON_LOG_FILE).display()
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Asks a process to end (SIGTERM). False when it could not be asked.
    fn terminate(pid: i32) -> bool {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        kill(Pid::from_raw(pid), Signal::SIGTERM).is_ok()
    }

    /// Asks the engine this command started to end, and kills it if it has not within 30 s.
    async fn stop_child(child: &mut tokio::process::Child) {
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            terminate(pid);
        }
        if tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .is_err()
        {
            // It did not end when asked: nothing more can be learned from it.
            let _ = child.kill().await;
        }
    }

    // ---- down ----------------------------------------------------------------------------------------------------

    async fn down(args: DirArgs) -> Result<()> {
        let paths = project_paths(args.dir)?;
        let Some(engine) = Engine::find(&paths).await else {
            // No engine answers: the containers this workspace's engines left running (an engine stopped with Ctrl-C
            // keeps them) are stopped, unless an engine that does not answer still holds the workspace.
            let state = paths.state.clone();
            let stopped = tokio::task::spawn_blocking(move || stop_left_containers(&state))
                .await
                .context("the stop of the project's containers did not finish")?;
            match stopped {
                Ok(0) => eprintln!("{}", no_engine(&paths)),
                Ok(_) => eprintln!("No local engine was running. The services are stopped."),
                Err(why) => bail!("The project's containers were not stopped: {why}"),
            }
            return Ok(());
        };
        let pid = engine.pid().await?;
        engine.ask("POST", "/v1/down", Some(&json!({}))).await?;
        eprintln!("Stopping the local engine.");
        if !terminate(pid) {
            bail!("the local engine (process {pid}) could not be asked to stop");
        }
        let began = Instant::now();
        while Engine::find(&paths).await.is_some() {
            if began.elapsed() > Duration::from_secs(30) {
                bail!(
                    "the local engine (process {pid}) is still running 30 s after it was asked to stop"
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // The engine's answer is not taken as the proof: whatever of the project still runs once it is gone is
        // stopped here, so "stopped" is said only of what Docker shows stopped. The workspace's lock can outlive the
        // engine's socket by a moment, so a refusal is tried again briefly.
        let began = Instant::now();
        loop {
            let state = paths.state.clone();
            let swept = tokio::task::spawn_blocking(move || stop_left_containers(&state))
                .await
                .context("the stop of the project's containers did not finish")?;
            match swept {
                Ok(_) => break,
                Err(_) if began.elapsed() < Duration::from_secs(5) => {
                    tokio::time::sleep(Duration::from_millis(200)).await
                }
                Err(why) => {
                    bail!("The local engine stopped, but the project's containers were not: {why}")
                }
            }
        }
        eprintln!("The services are stopped.");
        Ok(())
    }

    // ---- status --------------------------------------------------------------------------------------------------

    async fn status(args: StatusArgs) -> Result<()> {
        let paths = project_paths(args.dir)?;
        let mut last = String::new();
        loop {
            let said = read_status(&paths).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&said)?);
                return Ok(());
            }
            let text = render_status(&paths, &said);
            if text != last {
                print!("{text}");
                last = text;
            }
            if !args.watch {
                return Ok(());
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }

    /// `{ engine, state, bringUp }`: the engine's identity, status and its bring-up job, each `null` when there
    /// is none.
    async fn read_status(paths: &Paths) -> Result<Value> {
        let Some(engine) = Engine::find(paths).await else {
            return Ok(json!({ "engine": null, "state": null, "bringUp": null }));
        };
        let identity = engine.ask("GET", "/v1", None).await?;
        let state = engine.ask("GET", "/v1/status", None).await?;
        let (status, reply) = engine.call("GET", "/v1/up", None).await?;
        let (job, not_running) = if status == 200 {
            (reply.get("job").cloned(), reply.get("notRunning").cloned())
        } else {
            (None, None)
        };
        Ok(json!({ "engine": identity, "state": state, "bringUp": job, "notRunning": not_running }))
    }

    pub(super) fn render_status(paths: &Paths, said: &Value) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let Some(pid) = said["engine"].get("pid") else {
            // The logs of an engine that stopped stay where its state is.
            return match paths.state.exists() {
                true => format!(
                    "{}\nState and logs: {}\n",
                    no_engine(paths),
                    paths.state.display()
                ),
                false => format!("{}\n", no_engine(paths)),
            };
        };
        let _ = writeln!(
            out,
            "Engine: running (process {pid}) for {}",
            paths.project.display()
        );
        let _ = writeln!(out, "State and logs: {}", paths.state.display());
        let lock = said["state"]["lock"].as_str().unwrap_or("unknown");
        if lock != "open" {
            let _ = writeln!(out, "Workspace: {lock}");
        }
        if said["state"]["down"] == json!(true) {
            let _ = writeln!(out, "Services: stopped (`railway stack up` starts them)");
        }
        let job: Option<Job> = serde_json::from_value(said["bringUp"].clone()).ok();
        let Some(job) = job else {
            let _ = writeln!(
                out,
                "No services have been started (`railway stack up` starts them)."
            );
            return out;
        };
        match (job.state.as_str(), &job.failure) {
            ("running", _) => {
                let _ = writeln!(out, "Bring-up: running ({})", job.step);
            }
            (_, Some(failure)) => {
                let _ = writeln!(
                    out,
                    "Bring-up: failed at {}: {}",
                    failure.step, failure.reason
                );
            }
            _ => {}
        }
        // The address of each public service, by name (`/state.addresses`, keyed by compose key).
        let addresses: IndexMap<String, String> = said["state"]["addresses"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, row)| {
                Some((
                    row["name"].as_str()?.to_string(),
                    row["url"].as_str()?.to_string(),
                ))
            })
            .collect();
        let width = job
            .services
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
            .max(7);
        let _ = writeln!(out, "{:width$}  {:10}  ADDRESS", "SERVICE", "STATE");
        for (name, progress) in &job.services {
            let address = addresses.get(name).map(String::as_str).unwrap_or("");
            // What its containers do now, when that is not running well: the bring-up's word is of its own end.
            let phase = said["notRunning"][name]
                .as_str()
                .unwrap_or(progress.phase.as_str());
            let _ = writeln!(out, "{name:width$}  {phase:10}  {address}");
        }
        out
    }

    // ---- logs ----------------------------------------------------------------------------------------------------

    async fn logs(args: LogsArgs) -> Result<()> {
        let paths = project_paths(args.dir)?;
        let engine = Engine::find(&paths)
            .await
            .with_context(|| no_engine(&paths))?;
        let services = match args.service {
            Some(service) => vec![service],
            None => {
                let (status, reply) = engine.call("GET", "/v1/up", None).await?;
                let job: Option<Job> = (status == 200)
                    .then(|| serde_json::from_value(reply["job"].clone()).ok())
                    .flatten();
                let names: Vec<String> = job
                    .map(|j| j.services.into_keys().collect())
                    .unwrap_or_default();
                if names.is_empty() {
                    bail!(
                        "no services have been started here: name one, or start them with `railway stack up`"
                    );
                }
                names
            }
        };
        let prefix = services.len() > 1;
        let mut since: Option<String> = None;
        loop {
            let asked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            for service in &services {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                query.append_pair("lines", &args.lines.to_string());
                if let Some(since) = &since {
                    query.append_pair("since", since);
                }
                let path = format!("/v1/services/{}/logs?{}", segment(service), query.finish());
                let reply = engine.ask("GET", &path, None).await?;
                print_logs(service, &reply, prefix);
            }
            if !args.follow {
                return Ok(());
            }
            since = Some(asked_at);
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = tokio::time::sleep(POLL) => {}
            }
        }
    }

    fn print_logs(service: &str, reply: &Value, prefix: bool) {
        if reply["found"] != json!(true) {
            if let Some(error) = reply["error"].as_str() {
                eprintln!("{error}");
            }
            return;
        }
        let lines = reply["containers"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|container| container["lines"].as_array().into_iter().flatten())
            .chain(reply["buildLog"].as_array().into_iter().flatten())
            .filter_map(Value::as_str);
        for line in lines {
            if prefix {
                println!("{service} | {line}");
            } else {
                println!("{line}");
            }
        }
    }

    // ---- exec ----------------------------------------------------------------------------------------------------

    /// The longest one command may run.
    const EXEC_LIMIT_SEC: u64 = 3600;

    async fn exec(args: ExecArgs) -> Result<()> {
        let paths = project_paths(args.dir)?;
        let engine = Engine::find(&paths)
            .await
            .with_context(|| no_engine(&paths))?;
        let command = shlex::try_join(args.command.iter().map(String::as_str))
            .context("the command cannot be quoted for a shell")?;
        let mut reply = engine
            .ask(
                "POST",
                "/v1/runs",
                Some(&json!({ "command": command, "in": { "service": args.service }, "timeoutSec": EXEC_LIMIT_SEC })),
            )
            .await?;
        // Past the call's limit the run goes on: read it again by its name until it ends.
        while reply["running"] == json!(true) {
            let name = reply["name"]
                .as_str()
                .context("the run went on but has no name")?
                .to_string();
            let path = format!("/v1/runs/{}?timeoutSec={EXEC_LIMIT_SEC}", segment(&name));
            reply = engine.ask("GET", &path, None).await?;
        }
        if let Some(said) = reply["notRunning"]["said"].as_str() {
            bail!("{said}");
        }
        print_output(&reply);
        match reply["exitCode"].as_i64() {
            Some(0) => Ok(()),
            Some(code) => std::process::exit(i32::try_from(code).unwrap_or(1)),
            None => bail!("{}", error_of(&reply, 200)),
        }
    }

    /// A run's `output` on stdout, ended with a newline.
    fn print_output(reply: &Value) {
        if let Some(output) = reply["output"].as_str().filter(|o| !o.is_empty()) {
            print!("{output}");
            if !output.ends_with('\n') {
                println!();
            }
        }
    }

    // ---- dev -----------------------------------------------------------------------------------------------------

    async fn dev(args: DevArgs) -> Result<()> {
        let paths = project_paths(args.dir.clone())?;
        let engine = Engine::find(&paths)
            .await
            .with_context(|| no_engine(&paths))?;
        let path = format!("/v1/services/{}/dev", segment(&args.service));
        let reply = engine.ask("PUT", &path, Some(&dev_body(&args)?)).await?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&reply)?);
        }
        let said = dev_said(&reply);
        if !args.json {
            match &said {
                Ok(text) => print!("{text}"),
                Err(text) => eprint!("{text}"),
            }
        }
        match said {
            Ok(_) => Ok(()),
            Err(_) => bail!("{} was not set", args.service),
        }
    }

    /// The body of `PUT /v1/services/<service>/dev`: one word is a whole command line; more are quoted for a shell.
    pub(super) fn dev_body(args: &DevArgs) -> Result<Value> {
        if args.forbid {
            return Ok(json!({ "forbid": true }));
        }
        if args.clear {
            return Ok(json!({ "clear": true }));
        }
        let command = match args.command.as_slice() {
            [one] => one.clone(),
            many => shlex::try_join(many.iter().map(String::as_str))
                .context("the command cannot be quoted for a shell")?,
        };
        Ok(json!({ "command": command }))
    }

    /// What the engine says the service now runs, in plain lines; `Err` when it was not set or did not come up.
    pub(super) fn dev_said(reply: &Value) -> std::result::Result<String, String> {
        use std::fmt::Write;
        let mut out = String::new();
        if let Some(error) = reply["error"].as_str() {
            return Err(format!("{error}\n"));
        }
        let service = reply["service"].as_str().unwrap_or("the service");
        let mode = reply["mode"].as_str().unwrap_or("unknown");
        let _ = writeln!(out, "{service}: {mode}");
        if let Some(command) = reply["command"].as_str() {
            let _ = writeln!(out, "  runs: {command}");
        }
        if let Some(chosen) = reply["chosen"].as_str() {
            let _ = writeln!(out, "  why: {chosen}");
        }
        if let Some(fell) = reply["fellBack"].as_str() {
            let _ = writeln!(out, "  fell back: {fell}");
        }
        for line in reply["lines"].as_array().into_iter().flatten() {
            if let Some(line) = line.as_str() {
                let _ = writeln!(out, "  {line}");
            }
        }
        if reply["ok"] == json!(true) {
            Ok(out)
        } else {
            Err(out)
        }
    }

    // ---- job -----------------------------------------------------------------------------------------------------

    /// The engine runs the job to its end (or to the call's limit) and answers once, with all its output: there is
    /// nothing to stream.
    async fn job(args: JobArgs) -> Result<()> {
        let paths = project_paths(args.dir)?;
        let engine = Engine::find(&paths)
            .await
            .with_context(|| no_engine(&paths))?;
        let reply = engine
            .ask(
                "POST",
                "/v1/runs",
                Some(&json!({ "job": args.service, "timeoutSec": EXEC_LIMIT_SEC })),
            )
            .await?;
        let ended = job_ended(&args.service, &reply);
        if let Some(note) = &ended.note {
            eprintln!("{note}");
        }
        print_output(&reply);
        match ended.exit {
            Ok(0) => Ok(()),
            Ok(code) => std::process::exit(code),
            Err(said) => bail!("{said}"),
        }
    }

    /// How a job's run ended, from the engine's answer to `POST /v1/runs { job }`.
    #[derive(Debug, PartialEq)]
    pub(super) struct JobEnded {
        /// Said on stderr first: that a scheduled run was waited for.
        pub note: Option<String>,
        /// The job's exit code, or why there is none.
        pub exit: Result<i32, String>,
    }

    pub(super) fn job_ended(service: &str, reply: &Value) -> JobEnded {
        let waited = reply["job"]["waited"].as_str().map(str::to_string);
        if reply["job"]["scheduledStillRunning"] == json!(true) {
            let said = waited.unwrap_or_else(|| {
                format!("a scheduled run of {service} is still going: the job was not started")
            });
            return JobEnded {
                note: None,
                exit: Err(said),
            };
        }
        let exit = if let Some(code) = reply["exitCode"].as_i64() {
            Ok(i32::try_from(code).unwrap_or(1))
        } else if let Some(error) = reply["error"].as_str() {
            Err(error.to_string())
        } else if let Some(failed) = reply.get("buildFailed") {
            let mut said = String::new();
            for line in failed["lines"].as_array().into_iter().flatten() {
                if let Some(line) = line.as_str() {
                    said.push_str(&format!("  {line}\n"));
                }
            }
            match failed["service"].as_str() {
                Some(failed) => said.push_str(&format!(
                    "{failed} failed to build, so {service} was not run"
                )),
                None => said.push_str(&format!("the build failed, so {service} was not run")),
            }
            Err(said)
        } else if reply["running"] == json!(true) {
            Err(format!(
                "{service} is still running after {EXEC_LIMIT_SEC} s; it goes on in its container"
            ))
        } else {
            Err(error_of(reply, 200))
        };
        JobEnded { note: waited, exit }
    }
}

/// Windows: the engine needs Unix sockets and is not compiled. Every `railway stack` command, the hidden
/// `serve` and `relay` included, says so in one sentence and exits 1.
#[cfg(windows)]
mod windows {
    use std::ffi::OsString;

    use anyhow::Result;
    use serde_json::Value;

    use super::Command;

    const NOT_SUPPORTED: &str =
        "Running a project's services with the local engine is not supported on Windows yet.";

    /// Whatever the engine's commands were given: nothing of it is read.
    #[derive(Debug, clap::Args)]
    pub struct NotSupported {
        #[clap(hide = true, allow_hyphen_values = true, trailing_var_arg = true)]
        _given: Vec<OsString>,
    }

    pub type ServeArgs = NotSupported;
    pub type RelayArgs = NotSupported;

    fn refuse() -> ! {
        eprintln!("{NOT_SUPPORTED}");
        std::process::exit(1)
    }

    pub fn capabilities() -> Value {
        Value::Null
    }

    pub async fn serve(_: ServeArgs) -> Result<()> {
        refuse()
    }

    pub async fn relay(_: RelayArgs) -> Result<()> {
        refuse()
    }

    pub async fn person(_: Command) -> Result<()> {
        refuse()
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    fn parse(words: &[&str]) -> clap::ArgMatches {
        crate::build_args()
            .try_get_matches_from(std::iter::once("railway").chain(words.iter().copied()))
            .unwrap()
    }

    // `job` takes one service; it is required.
    #[test]
    fn job_needs_a_service() {
        assert!(
            crate::build_args()
                .try_get_matches_from(["railway", "stack", "job"])
                .is_err()
        );
        let matches = parse(&["stack", "job", "sweep"]);
        let (_, stack) = matches.subcommand().unwrap();
        let (name, job) = stack.subcommand().unwrap();
        assert_eq!(name, "job");
        assert_eq!(job.get_one::<String>("service").unwrap(), "sweep");
    }

    // The job's exit code is the command's; the engine's refusals are said in its own words.
    #[test]
    fn a_jobs_exit_code_and_the_engines_refusals() {
        use super::client::job_ended;
        use serde_json::json;
        let ran = json!({ "exitCode": 3, "output": "boom\n", "job": { "service": "sweep", "schedule": "* * * * *", "ms": 9 } });
        assert_eq!(job_ended("sweep", &ran).exit, Ok(3));
        assert_eq!(job_ended("sweep", &ran).note, None);
        let unknown = json!({ "output": "", "error": "no service is named \"nope\"" });
        assert_eq!(
            job_ended("nope", &unknown).exit,
            Err("no service is named \"nope\"".to_string())
        );
        let not_cron =
            json!({ "output": "", "error": "web is not a cron service; it runs all the time" });
        assert_eq!(
            job_ended("web", &not_cron).exit,
            Err("web is not a cron service; it runs all the time".to_string())
        );
        let failed = json!({ "output": "", "buildFailed": { "generation": 2, "service": "sweep", "lines": ["error: x"] } });
        assert_eq!(
            job_ended("sweep", &failed).exit,
            Err("  error: x\nsweep failed to build, so sweep was not run".to_string())
        );
    }

    // A job past the call's limit, or one that waited on a scheduled run, says so; a scheduled run still going means
    // nothing was started here.
    #[test]
    fn a_job_still_running_or_behind_a_scheduled_run() {
        use super::client::job_ended;
        use serde_json::json;
        let long = json!({ "running": true, "output": "half\n", "job": { "service": "sweep" } });
        assert!(
            job_ended("sweep", &long)
                .exit
                .unwrap_err()
                .contains("still running")
        );
        let waited = json!({ "exitCode": 0, "output": "", "job": { "waited": "a scheduled run of sweep was going" } });
        let ended = job_ended("sweep", &waited);
        assert_eq!(
            (ended.exit, ended.note.as_deref()),
            (Ok(0), Some("a scheduled run of sweep was going"))
        );
        let blocked = json!({ "output": "", "job": { "scheduledStillRunning": true, "waited": "the job was NOT started by this call" } });
        assert_eq!(
            job_ended("sweep", &blocked),
            super::client::JobEnded {
                note: None,
                exit: Err("the job was NOT started by this call".to_string())
            }
        );
    }

    // `exec` takes the command after `--`; a command is required.
    #[test]
    fn exec_needs_a_command_after_the_service() {
        assert!(
            crate::build_args()
                .try_get_matches_from(["railway", "stack", "exec", "web"])
                .is_err()
        );
        let matches = parse(&["stack", "exec", "web", "--", "ls", "-la"]);
        let (_, stack) = matches.subcommand().unwrap();
        let (_, exec) = stack.subcommand().unwrap();
        let command: Vec<&String> = exec.get_many::<String>("command").unwrap().collect();
        assert_eq!(command, ["ls", "-la"]);
    }

    // `dev` takes a service and one of a command after `--`, `--forbid` or `--clear`; the engine's route gets the
    // command as one shell line, and its answer is said plainly.
    #[test]
    fn dev_sets_a_command_forbids_or_clears() {
        use super::client::{dev_body, dev_said};
        use clap::FromArgMatches;
        use serde_json::json;
        for words in [
            &["stack", "dev", "worker"][..],
            &["stack", "dev", "worker", "--forbid", "--clear"],
            &[
                "stack",
                "dev",
                "worker",
                "--clear",
                "--",
                "node",
                "worker.js",
            ],
        ] {
            assert!(
                crate::build_args()
                    .try_get_matches_from(std::iter::once("railway").chain(words.iter().copied()))
                    .is_err(),
                "{words:?}"
            );
        }
        let body = |words: &[&str]| {
            let matches = parse(words);
            let (_, stack) = matches.subcommand().unwrap();
            let (name, dev) = stack.subcommand().unwrap();
            assert_eq!(name, "dev");
            dev_body(&super::DevArgs::from_arg_matches(dev).unwrap()).unwrap()
        };
        assert_eq!(
            body(&[
                "stack",
                "dev",
                "worker",
                "--",
                "node",
                "-e",
                "console.log('worker alive')"
            ]),
            json!({ "command": "node -e \"console.log('worker alive')\"" })
        );
        assert_eq!(
            body(&["stack", "dev", "worker", "--", "npm run worker"]),
            json!({ "command": "npm run worker" })
        );
        // A start command with quotes, as a shell splits it after `--`, runs exactly as written: the shell line
        // sent splits back to the same words; pasted as one argument, it is sent as it is.
        let start = r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#;
        let words = shlex::split(start).unwrap();
        let mut typed = vec!["stack", "dev", "worker", "--"];
        typed.extend(words.iter().map(String::as_str));
        let sent = body(&typed);
        assert_eq!(sent, json!({ "command": start }));
        assert_eq!(
            shlex::split(sent["command"].as_str().unwrap()).unwrap(),
            words
        );
        assert_eq!(
            body(&["stack", "dev", "worker", "--", start]),
            json!({ "command": start })
        );
        assert_eq!(
            body(&["stack", "dev", "web", "--forbid"]),
            json!({ "forbid": true })
        );
        assert_eq!(
            body(&["stack", "dev", "web", "--clear"]),
            json!({ "clear": true })
        );

        let set = json!({ "ok": true, "service": "worker", "mode": "restarts on edit", "command": "node worker.js", "chosen": "set by a request: node worker.js" });
        assert_eq!(
            dev_said(&set),
            Ok("worker: restarts on edit\n  runs: node worker.js\n  why: set by a request: node worker.js\n".to_string())
        );
        let unknown = json!({ "ok": false, "error": "no service named nope in this slice" });
        assert_eq!(
            dev_said(&unknown),
            Err("no service named nope in this slice\n".to_string())
        );
        let failed = json!({ "ok": false, "service": "worker", "mode": "restarts on edit", "lines": ["error: build failed"] });
        assert!(
            dev_said(&failed)
                .unwrap_err()
                .contains("  error: build failed\n")
        );
    }

    // A service the bring-up said ready whose container has stopped is said by its container, not as ready.
    #[test]
    fn status_says_a_stopped_service_by_its_container() {
        use super::client::render_status;
        use crate::commands::stack_engine::Paths;
        use serde_json::json;
        let paths = Paths {
            project: "/w/site".into(),
            state: "/w/site/.railway/local".into(),
            work: "/w/site/.railway/local/workspace".into(),
            socket: "/tmp/s.sock".into(),
            quiet: None,
        };
        let job = json!({ "state": "done", "step": "done", "services": {
            "postgres": { "phase": "ready" }, "web": { "phase": "ready" } } });
        let said = json!({ "engine": { "pid": 7 }, "state": { "lock": "open" }, "bringUp": job,
            "notRunning": { "web": "exited 1" } });
        let text = render_status(&paths, &said);
        assert!(text.contains("postgres  ready"), "{text}");
        assert!(text.contains("web       exited 1"), "{text}");
        let said = json!({ "engine": { "pid": 7 }, "state": { "lock": "open" }, "bringUp": job, "notRunning": null });
        assert!(render_status(&paths, &said).contains("web       ready"));
    }
}
