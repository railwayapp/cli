//! Whether the engine runs in a Railway sandbox: the one rule every part of the engine that acts differently in a
//! sandbox asks (where the state lives, a fork, the home directory's settle, the teardown, the hold's address).
//!
//! A sandbox is NAMED by the platform: `RAILWAY_SANDBOX_ID`, which it sets in every session of a sandbox, or, when a
//! process runs without it (the platform's pre-teardown, a session started before the variable), the sandbox's own
//! record beside its workspace, `<project's parent>/.railway-dev/seed.json`'s `sandbox` (a fork's ready procedure has the record rewritten to the
//! fork's own id).
//!
//! Naming is enough to say which sandbox; it is not enough to edit a person's home directory or stop the machine's
//! Docker, since a setting can be exported and a seed file put in place on any machine. For those the machine must
//! also BE one by its layout ([`machine_is_sandbox`]): `/work` is a real directory that belongs to root, which no
//! repository and no ordinary user on a person's machine can make.

use std::path::Path;

/// The sandbox the workspace at `project` is in, by name: `RAILWAY_SANDBOX_ID`, else the seed beside the workspace.
/// `None`: not a sandbox.
pub fn sandbox_id_for(project: &Path) -> Option<String> {
    if let Some(own) = std::env::var("RAILWAY_SANDBOX_ID")
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
    {
        return Some(own);
    }
    seed_sandbox(project)
}

/// `seed.json`'s `sandbox` beside the workspace at `project`, when it names one.
pub fn seed_sandbox(project: &Path) -> Option<String> {
    let seed = super::super::names::own_in(project.parent()?, "seed.json");
    let read: serde_json::Value = super::file::read_json(&seed)?;
    read.get("sandbox")?
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The sandbox this machine is named, by the same rule as [`machine_is_named_sandbox`]: the platform's name for it,
/// or its seed under `/work`. `None`: not named one.
pub fn machine_sandbox_id() -> Option<String> {
    sandbox_id_for(Path::new("/work/x"))
}

/// Whether this machine is named a sandbox: the platform's name for it, or its seed under `/work`.
pub fn machine_is_named_sandbox() -> bool {
    sandbox_id_for(Path::new("/work/x")).is_some()
}

/// Whether this machine is a sandbox by its layout as well as by name: named, and `/work` a real directory (not a
/// link) that belongs to root. What edits the home directory or stops the machine's Docker stands behind this.
pub fn machine_is_sandbox() -> bool {
    machine_is_named_sandbox() && roots_directory(Path::new("/work"))
}

/// Whether `dir` is a real directory (not a link) owned by root.
fn roots_directory(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(dir)
            .is_ok_and(|found| found.file_type().is_dir() && found.uid() == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}
