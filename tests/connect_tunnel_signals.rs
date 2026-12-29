//! Verify `railway connect --tunnel-only` tears down its detached `ssh` forward
//! when stopped by `SIGTERM` or `SIGHUP` (not only `SIGINT`).
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const TEST_PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f test@localhost";
const TEST_FINGERPRINT: &str = "SHA256:ZkAslGjFiUHdGf/WUL8rQvkib4PTvQatUV0OUQSncCA";

fn start_fake_backboard() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/graphql/v2", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(&mut stream);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            let operation = request["operationName"].as_str().unwrap_or_default();

            let response = match operation {
                "Project" => json!({
                    "data": {
                        "project": {
                            "id": "proj-1",
                            "name": "proj-1",
                            "workspaceId": "ws-1",
                            "deletedAt": null,
                            "workspace": { "name": "workspace" },
                            "buckets": { "edges": [] },
                            "environments": {
                                "edges": [{
                                    "node": {
                                        "id": "env-1",
                                        "name": "production",
                                        "canAccess": true,
                                        "deletedAt": null,
                                        "unmergedChangesCount": 0
                                    }
                                }]
                            },
                            "services": {
                                "edges": [{
                                    "node": {
                                        "id": "svc-1",
                                        "name": "postgres",
                                        "kind": "DATABASE"
                                    }
                                }]
                            }
                        }
                    }
                }),
                "EnvironmentInstances" => json!({
                    "data": {
                        "environment": {
                            "id": "env-1",
                            "name": "production",
                            "serviceInstances": {
                                "edges": [{
                                    "node": {
                                        "id": "si-1",
                                        "serviceId": "svc-1",
                                        "serviceName": "postgres",
                                        "environmentId": "env-1",
                                        "numReplicas": 1,
                                        "latestDeployment": null,
                                        "activeDeployments": [],
                                        "source": {
                                            "repo": null,
                                            "image": "ghcr.io/railwayapp-templates/postgres-ssl:16"
                                        },
                                        "domains": {
                                            "serviceDomains": [],
                                            "customDomains": []
                                        },
                                        "cronSchedule": null,
                                        "nextCronRunAt": null,
                                        "startCommand": null,
                                        "tracingEnabled": false,
                                        "autoInstrumentationEnabled": false
                                    }
                                }],
                                "pageInfo": {
                                    "hasNextPage": false,
                                    "endCursor": null
                                }
                            },
                            "volumeInstances": {
                                "edges": [],
                                "pageInfo": {
                                    "hasNextPage": false,
                                    "endCursor": null
                                }
                            }
                        }
                    }
                }),
                "VariablesForServiceDeployment" => json!({
                    "data": {
                        "variablesForServiceDeployment": {
                            "DATABASE_URL": "postgresql://postgres:secret@postgres.railway.internal:5432/railway"
                        }
                    }
                }),
                "SshPublicKeys" => json!({
                    "data": {
                        "sshPublicKeys": {
                            "edges": [{
                                "node": {
                                    "id": "key-1",
                                    "name": "test-key",
                                    "publicKey": TEST_PUBKEY,
                                    "fingerprint": TEST_FINGERPRINT,
                                    "userId": "user-1",
                                    "workspaceId": null
                                }
                            }]
                        }
                    }
                }),
                "ServiceInstance" => json!({
                    "data": {
                        "serviceInstance": {
                            "id": "si-1"
                        }
                    }
                }),
                other => json!({
                    "errors": [{ "message": format!("unexpected operation: {other}") }]
                }),
            }
            .to_string();

            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
        }
    });
    url
}

fn setup_fake_env(root: &Path) -> (PathBuf, PathBuf) {
    let ssh_dir = root.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    fs::write(ssh_dir.join("id_ed25519.pub"), format!("{TEST_PUBKEY}\n")).unwrap();
    fs::write(ssh_dir.join("id_ed25519"), "dummy-private-key\n").unwrap();

    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_ssh = bin_dir.join("ssh");
    let script = r#"#!/usr/bin/env python3
import os
import socket
import sys
import time

local_port = None
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "-L" and i + 1 < len(args):
        parts = args[i + 1].split(":")
        local_port = int(parts[1])
        i += 2
    else:
        i += 1

if local_port is None:
    sys.exit(2)

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.bind(("127.0.0.1", local_port))
sock.listen(4)

pid_file = os.environ["FAKE_SSH_PID_FILE"]
tmp_file = f"{pid_file}.tmp"
with open(tmp_file, "w") as fh:
    fh.write(str(os.getpid()))
os.replace(tmp_file, pid_file)

while True:
    time.sleep(1)
"#;
    fs::write(&fake_ssh, script).unwrap();
    let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&fake_ssh, perms).unwrap();

    (bin_dir, root.join("fake_ssh.pid"))
}

fn reserve_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_for_tunnel_ready(pid_file: &Path, port: u16, railway: &mut Child) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = railway.try_wait().unwrap() {
            panic!("railway exited prematurely with {status}");
        }
        if let Ok(raw) = fs::read_to_string(pid_file)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && TcpStream::connect_timeout(
                &([127, 0, 0, 1], port).into(),
                Duration::from_millis(100),
            )
            .is_ok()
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for fake ssh forward on port {port}");
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("railway did not exit within {timeout:?}");
}

fn process_alive(pid: i32) -> bool {
    !matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH))
}

struct OrphanCleanup(Option<i32>);

impl Drop for OrphanCleanup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take()
            && process_alive(pid)
        {
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

fn assert_tunnel_cleans_up_ssh_on_signal(sig: Signal) {
    let backboard = start_fake_backboard();
    let temp = TempDir::new().unwrap();
    let (bin_dir, pid_file) = setup_fake_env(temp.path());
    let port = reserve_free_port();
    let inherited_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let path_env = format!("{}:{inherited_path}", bin_dir.display());

    let mut railway = Command::new(env!("CARGO_BIN_EXE_railway"))
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", path_env)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("FAKE_SSH_PID_FILE", &pid_file)
        .env("RAILWAY_API_TOKEN", "test-token")
        .env("RAILWAY_BACKBOARD_URL", &backboard)
        .env("RAILWAY_NO_AUTO_UPDATE", "1")
        .env("DO_NOT_TRACK", "1")
        .env("NO_COLOR", "1")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .current_dir(temp.path())
        .args([
            "connect",
            "postgres",
            "--project",
            "proj-1",
            "--environment",
            "production",
            "--tunnel-only",
            "-P",
            &port.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let ssh_pid = wait_for_tunnel_ready(&pid_file, port, &mut railway);
    let _cleanup = OrphanCleanup(Some(ssh_pid));

    // Give railway a moment to finish wait_for_forward_ready and enter the signal wait.
    std::thread::sleep(Duration::from_millis(100));

    kill(Pid::from_raw(railway.id() as i32), sig).unwrap();
    let status = wait_for_child_exit(&mut railway, Duration::from_secs(5));

    // Brief grace window to observe any asynchronous cleanup before asserting.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline && process_alive(ssh_pid) {
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(
        !process_alive(ssh_pid),
        "ssh forward child (pid {ssh_pid}) stayed alive after railway received {sig:?} (railway status: {status:?})"
    );
    assert!(
        status.success(),
        "expected railway to exit cleanly on {sig:?}, got {status:?}"
    );
    assert!(
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(100))
            .is_err(),
        "forwarded port {port} remained open after railway received {sig:?}"
    );
}

#[test]
fn tunnel_only_stops_ssh_forward_on_sigterm() {
    assert_tunnel_cleans_up_ssh_on_signal(Signal::SIGTERM);
}

#[test]
fn tunnel_only_stops_ssh_forward_on_sighup() {
    assert_tunnel_cleans_up_ssh_on_signal(Signal::SIGHUP);
}
