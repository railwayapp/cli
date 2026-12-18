//! A found dev command is a guess: it is tried, and given up for the production start command on the
//! mounted tree when its process fails (the fall-back loop after the services wave). Whoever follows the services
//! wave (the compose package) asks `dev_trial_verdict` for each service `on_trial` names, and on a verdict records it
//! with `fell_back` and plans again. A dev command that runs is waited for until its port answers.

use std::path::Path;

use super::dev_state::{DevRejected, DevState, record_rejected};

/// How many requests that replace what is starting (a `/dev`, a `/down`) each state directory's engine has taken: a
/// dev server is waited for until it answers, so a newer request ends that wait instead of queueing behind it.
static NEWER_REQUESTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, u64>>,
> = std::sync::LazyLock::new(Default::default);

/// A request that replaces what is starting was taken for the project whose state is in `state_dir`.
pub fn newer_request(state_dir: &Path) {
    use super::super::base::lock::LockAnyway;
    *NEWER_REQUESTS
        .lock_anyway()
        .entry(state_dir.to_path_buf())
        .or_default() += 1;
}

/// How many requests that replace what is starting have been taken for `state_dir`.
pub fn newer_requests(state_dir: &Path) -> u64 {
    use super::super::base::lock::LockAnyway;
    NEWER_REQUESTS
        .lock_anyway()
        .get(state_dir)
        .copied()
        .unwrap_or(0)
}

/// The reason a dev command's wait ends when a newer `/dev` request came: not a failure of the command, so nothing
/// is recorded against it and the fall-back is not made.
pub const ENDED_BY_A_NEWER_REQUEST: &str =
    "a newer dev request came while it started: that one runs instead";

/// What was seen of a dev command on trial.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrialSeen {
    /// How many times a new container of it exited non-zero.
    pub crashed: u32,
    pub exit_code: Option<i64>,
}

/// Why a dev command on trial is given up now, or None to go on waiting. Only its process failing gives it up: a
/// dev server is up once its port answers, however long its first start takes, and what it prints is never read as
/// its failure while it runs. Pure.
pub fn dev_trial_verdict(seen: TrialSeen) -> Option<String> {
    (seen.crashed >= 1).then(|| format!("its dev command exited {}", seen.exit_code.unwrap_or(1)))
}

/// Whether a container's listening sockets (its `/proc/net/tcp` and `/proc/net/tcp6`, as read inside it) take `port`
/// only on a loopback address: the dev server is up, but nothing outside its container can reach it. A server not
/// listening on `port` yet is not this (it may still be starting). Pure.
pub fn listens_only_on_loopback(proc_net: &str, port: u16) -> bool {
    let port_hex = format!("{port:04X}");
    let mut on_port = proc_net.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (address, state) = (fields.get(1)?, fields.get(3)?);
        let (ip, at) = address.rsplit_once(':')?;
        (*state == "0A" && at.eq_ignore_ascii_case(&port_hex)).then(|| ip.to_ascii_uppercase())
    });
    // 127.0.0.0/8 (little-endian: its last byte is 7F), ::1, and ::ffff:127.x.
    let loopback = |ip: &str| match ip.len() {
        8 => ip.ends_with("7F"),
        32 => {
            ip == "00000000000000000000000001000000"
                || (ip.starts_with("0000000000000000FFFF0000") && ip.ends_with("7F"))
        }
        _ => false,
    };
    let Some(first) = on_port.next() else {
        return false;
    };
    loopback(&first) && on_port.all(|ip| loopback(&ip))
}

/// Why a dev command on trial is given up when it listens only on its container's own loopback.
pub fn loopback_only_verdict(port: u16) -> String {
    format!(
        "its dev command listens on port {port} only on localhost inside its container, which nothing outside it can reach: have it listen on 0.0.0.0 (for example --host 0.0.0.0)"
    )
}

/// The sentence recorded when a dev command is given up: the mode's reason.
pub fn fell_back_why(command: &str, port: Option<u16>, reason: Option<&str>) -> String {
    format!(
        "dev command `{command}` did not answer{} ({}); restarting on edit instead",
        port.map(|p| format!(" on port {p}")).unwrap_or_default(),
        reason.unwrap_or("it did not come up")
    )
}

#[allow(clippy::too_many_arguments)]
/// Records a dev command given up: in `S/dev.json`, with what was seen of it (its exit code when its
/// container had exited, its last lines). The next plan runs the service on its start command.
pub fn fell_back(
    state_dir: &Path,
    service: &str,
    command: &str,
    port: Option<u16>,
    reason: Option<&str>,
    exit_code: Option<i64>,
    lines: Vec<String>,
    at: &str,
) -> DevState {
    record_rejected(
        state_dir,
        service,
        DevRejected {
            command: command.into(),
            why: fell_back_why(command, port, reason),
            at: at.into(),
            port,
            exit_code,
            lines: (!lines.is_empty()).then_some(lines),
        },
    )
}

/// When the daemon builds the production image by itself: after edits have been quiet this long.
pub const PRODUCTION_QUIET_MS: i64 = 60_000;

/// `{ ms, why }`: 0 means the image is built when a check asks for it. Pure.
pub fn production_quiet(build: Option<&str>, cpus: u32) -> (i64, String) {
    let quiet = PRODUCTION_QUIET_MS;
    let secs = format!("{}", quiet as f64 / 1000.0);
    match build.map(str::trim) {
        Some("check") => (
            0,
            "--production-build check: the production image is built when a check asks for it"
                .into(),
        ),
        Some("background") => (
            quiet,
            format!(
                "--production-build background: built by itself once edits have been quiet for {secs} s"
            ),
        ),
        _ if cpus >= 2 => (
            quiet,
            format!(
                "this machine has {cpus} CPUs: built by itself once edits have been quiet for {secs} s"
            ),
        ),
        _ => (
            0,
            format!(
                "this machine has {} CPU{}: a build beside a dev server would slow its reloads, so the production image is built when a check asks for it",
                if cpus == 0 {
                    "one".to_string()
                } else {
                    cpus.to_string()
                },
                if cpus > 1 { "s" } else { "" }
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // "dev mode: a dev command on trial is given up when it exits; never for taking long, never for what it printed"
    #[test]
    fn a_dev_command_on_trial() {
        assert_eq!(
            dev_trial_verdict(TrialSeen {
                crashed: 1,
                exit_code: Some(127),
            })
            .as_deref(),
            Some("its dev command exited 127")
        );
        assert_eq!(dev_trial_verdict(TrialSeen::default()), None);
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;

    // Vite without --host: its port taken on ::1 (or 127.0.0.1) only is up and out of reach; on any address, or not
    // taken yet, it is not.
    #[test]
    fn a_dev_server_on_its_containers_loopback_only_is_out_of_reach() {
        let head = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let v4 = |ip: &str, port: &str, st: &str| {
            format!(
                "   0: {ip}:{port} 00000000:0000 {st} 00000000:00000000 00:00000000 00000000     0        0 1\n"
            )
        };
        let on_v6_loopback = format!(
            "{head}{}",
            v4("00000000000000000000000001000000", "1F90", "0A")
        );
        assert!(listens_only_on_loopback(&on_v6_loopback, 8080));
        let on_v4_loopback = format!(
            "{head}{}{}",
            v4("0100007F", "1F90", "0A"),
            v4("0B00007F", "A0C1", "0A")
        );
        assert!(listens_only_on_loopback(&on_v4_loopback, 8080));
        let everywhere = format!(
            "{head}{}{}",
            v4("0100007F", "1F90", "0A"),
            v4("00000000", "1F90", "0A")
        );
        assert!(!listens_only_on_loopback(&everywhere, 8080));
        let not_yet = format!("{head}{}", v4("0100007F", "A0C1", "0A"));
        assert!(
            !listens_only_on_loopback(&not_yet, 8080),
            "still starting: not listening on its port"
        );
        let connected = format!("{head}{}", v4("0100007F", "1F90", "01"));
        assert!(
            !listens_only_on_loopback(&connected, 8080),
            "a connection is not a listener"
        );
        assert!(!listens_only_on_loopback("", 8080));
        assert!(loopback_only_verdict(8080).contains("0.0.0.0"));
    }
}
