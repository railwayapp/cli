//! A found dev command is a guess: it is tried, and given up for the production start command on the
//! mounted tree when it does not come up (the fall-back loop after the services wave). Whoever follows the services
//! wave (the compose package) asks `dev_trial_verdict` once a second for each service `on_trial` names, and
//! on a verdict records it with `fell_back` and plans again.

use std::collections::HashMap;
use std::path::Path;

use super::dev_state::{DevRejected, DevState, record_rejected};

/// How long a dev command that has never come up may run without answering before it is given up.
pub const DEV_TRIAL_DEFAULT_MS: i64 = 30_000;
/// How long output that reads as an error may stand, the service not answering, before the trial is over.
pub const DEV_TRIAL_BROKEN_MS: i64 = 2000;

/// What was seen of a dev command on trial.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrialSeen {
    /// How many times a new container of it exited non-zero.
    pub crashed: u32,
    pub exit_code: Option<i64>,
    pub running_ms: i64,
    /// How long what it printed has read as an error while it does not answer.
    pub broken_ms: Option<i64>,
}

/// Why a dev command on trial is given up now, or None to go on waiting. Pure.
pub fn dev_trial_verdict(seen: TrialSeen, limit_ms: i64) -> Option<String> {
    if seen.crashed >= 1 {
        return Some(format!(
            "its dev command exited {}",
            seen.exit_code.unwrap_or(1)
        ));
    }
    if seen.broken_ms.is_some_and(|b| b >= DEV_TRIAL_BROKEN_MS) {
        return Some("its dev command printed an error and does not answer".into());
    }
    if seen.running_ms >= limit_ms {
        return Some(format!(
            "its dev command did not answer in {} s",
            (limit_ms as f64 / 1000.0).round() as i64
        ));
    }
    None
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
pub fn production_quiet(env: &HashMap<String, String>, cpus: u32) -> (i64, String) {
    let quiet = PRODUCTION_QUIET_MS;
    let secs = format!("{}", quiet as f64 / 1000.0);
    let build = env
        .get("RAILWAY_DEV_PRODUCTION_BUILD")
        .filter(|v| !v.trim().is_empty());
    match build.map(String::as_str) {
        Some("check") => (
            0,
            "RAILWAY_DEV_PRODUCTION_BUILD=check: the production image is built when a check asks for it"
                .into(),
        ),
        Some("background") => (
            quiet,
            format!(
                "RAILWAY_DEV_PRODUCTION_BUILD=background: built by itself once edits have been quiet for {secs} s"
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

    // "dev mode: a dev command on trial is given up when it exits, when it has printed an error and does not answer, or after 30 s; never at the service's start bound"
    #[test]
    fn a_dev_command_on_trial() {
        let limit = DEV_TRIAL_DEFAULT_MS;
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    crashed: 1,
                    exit_code: Some(127),
                    ..Default::default()
                },
                limit
            )
            .as_deref(),
            Some("its dev command exited 127")
        );
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    running_ms: 4000,
                    broken_ms: Some(2100),
                    ..Default::default()
                },
                limit
            )
            .as_deref(),
            Some("its dev command printed an error and does not answer")
        );
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    running_ms: 4000,
                    broken_ms: Some(900),
                    ..Default::default()
                },
                limit
            ),
            None
        );
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    running_ms: 29_000,
                    ..Default::default()
                },
                limit
            ),
            None
        );
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    running_ms: 30_000,
                    ..Default::default()
                },
                limit
            )
            .as_deref(),
            Some("its dev command did not answer in 30 s")
        );
        assert_eq!(
            dev_trial_verdict(
                TrialSeen {
                    running_ms: 6000,
                    ..Default::default()
                },
                5000
            )
            .as_deref(),
            Some("its dev command did not answer in 5 s")
        );
    }
}
