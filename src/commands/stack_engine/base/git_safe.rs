//! What every git the engine runs is started with.

/// The `-c` settings that turn off what a repository's own config could otherwise run on an automatic call: a
/// filesystem monitor, an ssh command, an external diff.
pub const GIT_NEUTRAL: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.sshCommand=false",
    "-c",
    "diff.external=",
];

/// What a git command that only reads prints in `dir`: run from a cleared environment (`launch.rs`, git reads the
/// person's config from HOME and XDG's), with hooks off and [`GIT_NEUTRAL`], no prompt, and killed with whatever it
/// started at `within`. `None` when git is not here, fails, or is not finished in time.
pub fn read(dir: &std::path::Path, args: &[&str], within: std::time::Duration) -> Option<String> {
    use super::launch::{Ended, RunOptions, run_with, std_command};
    let mut command = std_command("git", &["XDG_CONFIG_HOME"], &[]);
    command
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(GIT_NEUTRAL)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    let options = RunOptions {
        input: None,
        kill_group: true,
    };
    match run_with(command, Some(within), options) {
        Ended::Exited {
            status: 0, stdout, ..
        } => Some(stdout),
        _ => None,
    }
}
