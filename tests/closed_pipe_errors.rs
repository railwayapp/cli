//! A caller such as an MCP client can close its end of stdout/stderr before the
//! CLI reports a fatal error. The failed write must not turn into a panic,
//! which release builds (`panic = "abort"`) escalate to SIGABRT.
#![cfg(unix)]

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, ExitStatus, Stdio};

/// A stream whose reader is already gone, so every write to it fails.
fn closed_pipe() -> Stdio {
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    OwnedFd::from(writer).into()
}

/// Without credentials the command fails and goes through the top-level reporter.
fn run_cli(args: &[&str], stdout: Stdio, stderr: Stdio) -> ExitStatus {
    let home = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_railway"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("DO_NOT_TRACK", "1")
        .env("RAILWAY_NO_AUTO_UPDATE", "1")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .status()
        .unwrap()
}

#[test]
fn fatal_error_with_closed_stderr_exits_normally() {
    let status = run_cli(&["whoami"], Stdio::null(), closed_pipe());
    assert_eq!(status.code(), Some(1), "{status}");
}

#[test]
fn json_fatal_error_with_closed_stdout_exits_normally() {
    let status = run_cli(&["up", "--json"], closed_pipe(), Stdio::null());
    assert_eq!(status.code(), Some(1), "{status}");
}
