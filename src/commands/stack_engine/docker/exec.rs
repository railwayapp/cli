//! The one seam to the machine's commands: every `docker` child the engine starts is started here.
//!
//! - [`Exec`]: a command run to its end. [`RealExec`] is the only implementation that starts a process; a test gives
//!   its own and reads back the exact commands.
//! - [`stream`]: a command followed for as long as its owner wants (`docker events`, `docker logs --follow`).
//!
//! A `docker` call run to its end is always bounded: by the bound its [`Cmd`] carries, else by its caller's
//! ([`super::within`]), else by its kind ([`super::docker_limit`]). Only a stream has no bound.
//!
//! Every child starts through `base/launch.rs`: found on an absolute `PATH` entry, from a cleared environment with
//! only the extras its program needs ([`extras_for`]) and the command's own `env`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use super::super::base::launch;
use super::RunOut;

/// One command. `env` is set on top of the cleared environment (a build's variables; never logged by value).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    /// The command's output is appended here (a build's log).
    pub log: Option<PathBuf>,
    /// Written to the command's standard input (a restamp's Dockerfile).
    pub stdin: Option<String>,
}

impl Cmd {
    pub fn new(program: &str, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            ..Default::default()
        }
    }
    pub fn docker(args: Vec<String>) -> Self {
        Self::new("docker", args)
    }
    /// `program arg arg …`, as a test reads it.
    #[cfg(test)]
    pub fn line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[async_trait]
pub trait Exec: Send + Sync + 'static {
    /// Never fails: a command that cannot be started has status 127.
    async fn run(&self, cmd: Cmd) -> RunOut;
}

/// The real machine.
pub struct RealExec;

/// What of the engine's environment each program the runtime starts needs off a machine, beyond the cleared base
/// (`base/launch.rs`; on a machine a child keeps the whole environment): the names (or `PREFIX_*`) and nothing more.
/// A program not named here gets the base only.
pub fn extras_for(program: &str) -> &'static [&'static str] {
    /// Where the Docker engine is and how to reach it (`DOCKER_HOST`, `DOCKER_CONTEXT`, `DOCKER_CONFIG`, its TLS
    /// files) and which builder Buildx uses.
    const DOCKER: &[&str] = &["DOCKER_*", "BUILDX_*"];
    /// What reaching a release over the network can need: the proxy the person set, and the config beside home.
    const NETWORK: &[&str] = &[
        "XDG_CONFIG_HOME",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "all_proxy",
    ];
    /// [`NETWORK`] and what git itself authenticates to GitHub with on a person's machine: its askpass program and
    /// the tokens meant for GitHub (the clone's URL is always GitHub's).
    const GIT: &[&str] = &[
        "XDG_CONFIG_HOME",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "all_proxy",
        "GIT_ASKPASS",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ];
    match Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
    {
        // `sh` here is the events tether, which runs `docker events`.
        Some("docker" | "sh") => DOCKER,
        Some("git") => GIT,
        Some("railpack") => NETWORK,
        _ => &[],
    }
}

/// `cmd` as a child of the cleared environment: its program's extras ([`extras_for`]), then its own `env`.
fn launched_tokio(cmd: &Cmd) -> Command {
    let set: Vec<(&str, &std::ffi::OsStr)> = cmd
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_ref()))
        .collect();
    let mut command = launch::tokio_command(&cmd.program, extras_for(&cmd.program), &set);
    command.args(&cmd.args);
    command
}

/// The bound of `cmd`: its own, else a `docker` call's by its kind ([`super::bound_of`]); a stream (`events`,
/// `logs -f`) has none.
fn limit_of(cmd: &Cmd) -> Option<Duration> {
    let is_docker = Path::new(&cmd.program).file_name() == Some(std::ffi::OsStr::new("docker"));
    cmd.timeout
        .or_else(|| is_docker.then(|| super::bound_of(&cmd.args)).flatten())
}

/// What a child's end reads as to the runtime: a bound of the command's own says so by name; a `docker` call's kind
/// bound reads as [`super::timed_out`].
fn answer(cmd: &Cmd, ended: launch::Ended) -> RunOut {
    match ended {
        launch::Ended::Exited {
            status,
            stdout,
            stderr,
        } => RunOut {
            status,
            stdout,
            stderr,
            error: None,
        },
        launch::Ended::Failed(error) => RunOut {
            status: 127,
            stdout: String::new(),
            stderr: error.to_string(),
            error: Some(error.to_string()),
        },
        launch::Ended::OutOfTime => match cmd.timeout {
            Some(own) => RunOut {
                status: -1,
                error: Some(format!(
                    "{} timed out after {} s",
                    cmd.program,
                    own.as_secs()
                )),
                stderr: format!("timeout after {}s", own.as_secs()),
                ..Default::default()
            },
            None => super::timed_out(),
        },
    }
}

#[async_trait]
impl Exec for RealExec {
    async fn run(&self, cmd: Cmd) -> RunOut {
        let limit = limit_of(&cmd);
        let ended = launch::output_within(
            launched_tokio(&cmd),
            cmd.stdin.as_deref().map(str::as_bytes),
            limit,
        )
        .await;
        let out = answer(&cmd, ended);
        append_log(cmd.log.as_deref(), &out);
        out
    }
}

/// The most a command's log (a build's) holds before it is rotated once: a whole build's output with room to spare.
pub const COMMAND_LOG_CAP: u64 = 8 * 1024 * 1024;

/// Appends a command's output to its log. A log that cannot be written loses those lines only: the command's own
/// answer is what its caller reads.
fn append_log(log: Option<&Path>, out: &RunOut) {
    let Some(log) = log else { return };
    // Readable by its owner only (a build's output can print a variable's value), and never past its cap.
    use super::super::base::file::append_private_capped;
    let _ = append_private_capped(log, &out.stdout, COMMAND_LOG_CAP)
        .and_then(|_| append_private_capped(log, &out.stderr, COMMAND_LOG_CAP));
}

/// A command followed for as long as its owner wants (`docker events`, `docker logs --follow`, `docker start -a`):
/// the one place such a child is made. Its input is empty and it is killed when its handle is dropped; the caller
/// chooses which of its output streams to read, and may change either default before spawning.
pub fn stream<S: AsRef<std::ffi::OsStr>>(program: &str, args: &[S]) -> Command {
    let mut command = launch::tokio_command(program, extras_for(program), &[]);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}

/// [`RealExec::run`] for a caller that cannot await (a plan read on a synchronous path, a name looked up on a
/// blocking thread): the same command, the same bound and the same answer, the calling thread blocked until it ends
/// or is cut. No input, no log.
pub fn run_blocking(cmd: &Cmd) -> RunOut {
    let set: Vec<(&str, &std::ffi::OsStr)> = cmd
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_ref()))
        .collect();
    let mut command = launch::std_command(&cmd.program, extras_for(&cmd.program), &set);
    command.args(&cmd.args);
    answer(cmd, launch::run_within(command, limit_of(cmd)))
}
