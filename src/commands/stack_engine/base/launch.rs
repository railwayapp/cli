//! How the engine starts a program on the person's machine. Every child of the engine's is made here.
//!
//! WHICH PROGRAM: a bare name (`docker`, `git`) is the first executable of that name in an ABSOLUTE entry of `PATH`
//! ([`find_program`]); a relative entry (`.`, `bin`) is never searched, since it would resolve inside whatever
//! directory the engine runs in, which can be a repository's. A path is started as given.
//!
//! ON A MACHINE it sees the machine's whole environment, plus the caller's pairs. A machine is the platform's own
//! single-purpose machine: its environment is the platform's contract with the tools it installed there (git's
//! credential helper reads its token from it), and no person's secrets live there to protect.
//!
//! OFF A MACHINE it sees a cleared environment, then only
//! - [`BASE`]: where programs and home are, who the person is, the shell, the terminal, the temporary directory;
//! - the locale's `LANG` and `LC_*`;
//! - the extras the caller names for its program (a name, or a prefix written `NAME_*`), taken from the engine's
//!   own environment when set there;
//! - the `name=value` pairs the caller gives.
//!
//! Nothing else of the engine's environment reaches it: no token, cloud key or agent socket the person's shell
//! exported.
//!
//! HOW LONG IT RUNS: as long as its caller lets it. [`output_within`] (awaited) and [`run_within`] (on a thread) run
//! it to its end or kill it at `limit`, reading its output while it runs so a long answer cannot fill a pipe and
//! stall it. `None` is no limit: only for a caller that bounds it some other way.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What every child keeps of the engine's environment.
pub const BASE: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM", "TMPDIR",
];

/// Whether `name` is kept: in [`BASE`], a locale's `LC_*`, or one of `extra` (`NAME` exactly, or `PREFIX_*`).
fn kept(name: &str, extra: &[&str]) -> bool {
    BASE.contains(&name)
        || name.starts_with("LC_")
        || extra.iter().any(|want| match want.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == *want,
        })
}

/// Of `from` (the engine's environment), what a child keeps: all of it when `whole`, else what these `extra` names
/// let through.
pub fn kept_env(
    from: impl IntoIterator<Item = (OsString, OsString)>,
    extra: &[&str],
    whole: bool,
) -> Vec<(OsString, OsString)> {
    from.into_iter()
        .filter(|(name, _)| whole || name.to_str().is_some_and(|name| kept(name, extra)))
        .collect()
}

/// Whether children keep the engine's whole environment (`--pass-environment` on a dedicated machine,
/// [`super::settings`]), read once.
fn passes_whole_environment() -> bool {
    static PASSES: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| super::settings::get().passes_environment());
    *PASSES
}

/// A command for `program` ([`resolve`]d) from a cleared environment: [`kept_env`] of the engine's with `extra` (all
/// of it on a machine), then `set`.
pub fn tokio_command(
    program: impl AsRef<OsStr>,
    extra: &[&str],
    set: &[(&str, &OsStr)],
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(resolve(program.as_ref()));
    command
        .env_clear()
        .envs(kept_env(
            std::env::vars_os(),
            extra,
            passes_whole_environment(),
        ))
        .envs(set.iter().copied());
    command
}

/// [`tokio_command`] for a program run to its end on a thread.
pub fn std_command(
    program: impl AsRef<OsStr>,
    extra: &[&str],
    set: &[(&str, &OsStr)],
) -> std::process::Command {
    let mut command = std::process::Command::new(resolve(program.as_ref()));
    command
        .env_clear()
        .envs(kept_env(
            std::env::vars_os(),
            extra,
            passes_whole_environment(),
        ))
        .envs(set.iter().copied());
    command
}

/// The program a bare name starts: the first executable of that name in an absolute entry of `PATH`. `None`: none.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// What `program` names: a path as it is; a bare name as [`find_program`] finds it, else as given (so starting it
/// fails as a missing program does).
pub fn resolve(program: &OsStr) -> PathBuf {
    match program.to_str() {
        Some(name) if !name.contains('/') => {
            find_program(name).unwrap_or_else(|| PathBuf::from(program))
        }
        _ => PathBuf::from(program),
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// How a child run by [`output_within`] or [`run_within`] ended.
#[derive(Debug)]
pub enum Ended {
    /// It ran to its end: its exit code (1 when a signal ended it) and what it printed.
    Exited {
        status: i32,
        stdout: String,
        stderr: String,
    },
    /// It could not be started or waited on.
    Failed(std::io::Error),
    /// It was still running at its limit and was killed.
    OutOfTime,
}

/// Runs `command` to its end, awaited: `input` written to it (else its input is empty), its output read as it runs,
/// killed at `limit`.
pub async fn output_within(
    mut command: tokio::process::Command,
    input: Option<&[u8]>,
    limit: Option<Duration>,
) -> Ended {
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(match input {
            Some(_) => std::process::Stdio::piped(),
            None => std::process::Stdio::null(),
        });
    let run = async {
        let mut child = command.spawn()?;
        if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
            use tokio::io::AsyncWriteExt;
            // A child that exits before reading its input closes the pipe; what it printed says why.
            let _ = pipe.write_all(input).await;
        }
        child.wait_with_output().await
    };
    let finished = match limit {
        // Dropping the run at the limit drops the child, which kills it (`kill_on_drop`).
        Some(limit) => match tokio::time::timeout(limit, run).await {
            Ok(finished) => finished,
            Err(_) => return Ended::OutOfTime,
        },
        None => run.await,
    };
    match finished {
        Ok(out) => Ended::Exited {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(error) => Ended::Failed(error),
    }
}

/// What [`run_with`] gives a program beyond its command: its input, and whether its whole process group ends with it
/// at the limit.
#[derive(Debug, Default)]
pub struct RunOptions {
    /// Written to its stdin, which is then closed; `None`: its stdin is empty.
    pub input: Option<Vec<u8>>,
    /// It leads its own process group, and at the limit the whole group is killed: nothing it started holds its pipes
    /// or outlives it.
    pub kill_group: bool,
}

/// [`output_within`] on the calling thread, which is blocked until the child ends or is killed at `limit`. Its input
/// is empty.
pub fn run_within(command: std::process::Command, limit: Option<Duration>) -> Ended {
    run_with(command, limit, RunOptions::default())
}

/// [`run_within`] with [`RunOptions`].
pub fn run_with(
    mut command: std::process::Command,
    limit: Option<Duration>,
    options: RunOptions,
) -> Ended {
    use std::io::{Read, Write};
    use std::process::Stdio;
    command
        .stdin(if options.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if options.kill_group {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Ended::Failed(error),
    };
    if let (Some(input), Some(mut stdin)) = (options.input, child.stdin.take()) {
        // Written beside the readers, so a program that prints before it has read all its input never blocks.
        std::thread::spawn(move || {
            // A program that exits early (a refusal) closes its stdin: that is not ours to report.
            let _ = stdin.write_all(&input);
        });
    }
    // Both streams are read while the child runs.
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = pipe {
                // A read that fails ends the text there; the exit status still says how the command ended.
                let _ = pipe.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    // The child's end wakes the caller at once: a thread waits on it and says so; the caller waits for that word, at
    // most until the limit.
    let pid = child.id();
    let reaped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (said, heard) = std::sync::mpsc::channel();
    let waiter = {
        let reaped = reaped.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            reaped.store(true, std::sync::atomic::Ordering::SeqCst);
            // The caller may have stopped listening (it never does before the child is reaped): nothing to tell.
            let _ = said.send(status);
        })
    };
    let waited = match limit {
        None => heard.recv().ok(),
        Some(limit) => heard.recv_timeout(limit).ok(),
    };
    let status = match waited {
        Some(status) => status,
        None => {
            // At the limit: killed by its id while it is still not reaped (the waiter marks that the moment it is),
            // its whole group first when it leads one, so nothing it started still holds the pipes.
            #[cfg(unix)]
            if !reaped.load(std::sync::atomic::Ordering::SeqCst)
                && let Ok(pid) = i32::try_from(pid)
            {
                let pid = nix::unistd::Pid::from_raw(pid);
                if options.kill_group {
                    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
                }
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
            }
            // The waiter reaps it; the readers end with its pipes.
            let _ = waiter.join();
            return Ended::OutOfTime;
        }
    };
    match status {
        Ok(status) => Ended::Exited {
            status: status.code().unwrap_or(1),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        },
        Err(error) => Ended::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A variable of the engine's that no caller named (a token, say) does not reach a child; the
    // base, the locale and a named extra (by name or by prefix) do.
    #[test]
    fn a_child_gets_none_of_the_engines_other_variables() {
        let engine = [
            ("PATH", "/usr/bin"),
            ("EXAMPLE_SERVICE_TOKEN", "made-up-value"),
            ("LC_ALL", "C"),
            ("DOCKER_HOST", "unix:///tmp/d.sock"),
            ("JAVA_HOME", "/opt/java"),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        let kept: Vec<String> = kept_env(engine, &["DOCKER_*", "JAVA_HOME"], false)
            .into_iter()
            .filter_map(|(name, _)| name.into_string().ok())
            .collect();
        assert_eq!(kept, ["PATH", "LC_ALL", "DOCKER_HOST", "JAVA_HOME"]);
    }

    // On a machine the machine's whole environment reaches a child: the platform's own tools (git's credential
    // helper) read what they need from it.
    #[test]
    fn with_pass_environment_a_child_gets_the_whole_environment() {
        let machine = [
            ("PATH", "/usr/bin"),
            ("EXAMPLE_HELPER_URL", "made-up-value"),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        let kept: Vec<String> = kept_env(machine, &[], true)
            .into_iter()
            .filter_map(|(name, _)| name.into_string().ok())
            .collect();
        assert_eq!(kept, ["PATH", "EXAMPLE_HELPER_URL"]);
    }
}
