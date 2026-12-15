//! The names the engine keeps in a project's state and on the machine.
//!
//! Every record is in Railway's spelling, and its kind is `railway.<what>`. The engine reads and writes nothing
//! outside the project and its state directory unless a flag names the place.

use std::path::{Path, PathBuf};

/// A record's kind prefix.
pub const KIND_PREFIX: &str = "railway.";

/// Where the machine operations (a pause's take, the prepare-to-stop) keep their files: inside the project's state,
/// `<project>/.railway/local/machine`, which a copy of the project's disk carries.
pub fn machine_dir(project: &Path) -> PathBuf {
    super::base::paths::in_checkout(project).join("machine")
}

/// `<machine_dir>/<name>`.
pub fn machine_file(project: &Path, name: &str) -> PathBuf {
    machine_dir(project).join(name)
}

/// A record the engine's caller keeps for it, in the directory `--records-dir` names. `None` without the flag:
/// nothing outside the project is read.
pub fn record(name: &str) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_RECORDS.with(|dir| dir.borrow().clone()) {
        return Some(dir.join(name));
    }
    super::base::settings::get()
        .records_dir
        .map(|dir| dir.join(name))
}

#[cfg(test)]
thread_local! {
    static TEST_RECORDS: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// In a test, on this thread: the records directory, as `--records-dir` would name it.
#[cfg(test)]
pub fn test_records(dir: Option<&Path>) {
    TEST_RECORDS.with(|kept| *kept.borrow_mut() = dir.map(Path::to_path_buf));
}

/// `railway.<what>`.
pub fn kind(what: &str) -> String {
    format!("{KIND_PREFIX}{what}")
}

// ---- files of the state feed and the router ----

/// The stack's token for the full feed documents, beside the state (`S/feed-token`); the server reads it.
pub const FEED_TOKEN_FILE: &str = "feed-token";
/// Beside the token: the machine that made it (port-only; see compose.rs `feed_token_for`).
pub const FEED_TOKEN_OWNER_FILE: &str = "feed-token.owner";
/// The related machines' record, in the state directory (`S/related.json`), as `PUT /v1/machine/related` keeps it.
pub const RELATED_FILE: &str = "related.json";
/// The caller's records in `--records-dir`: the seed (`head`, `idleTimeoutMinutes`), the origin, the clone.
pub const SEED_RECORD: &str = "seed.json";
pub const ORIGIN_RECORD: &str = "origin.json";
pub const CLONE_RECORD: &str = "clone.json";
/// The router's file, beside the state (`S/router/Caddyfile`, compose.rs).
pub const CADDYFILE: &str = "router/Caddyfile";
/// `S/unhealthy.json`: each service of the live stack whose containers went bad after it was live
/// (exited non-zero, restarting, or running and failing its healthcheck), since when, the live generation, why and its
/// last lines, by service name; what `/state.unhealthy` says. Cleared for a service once it is well again.
pub const UNHEALTHY_FILE: &str = "unhealthy.json";

/// Whether a record's kind is `railway.<what>`.
pub fn is_kind(kind: Option<&str>, what: &str) -> bool {
    kind.and_then(|k| k.strip_prefix(KIND_PREFIX)) == Some(what)
}

/// The state feed's own record, `S/feed.json`: the plan as a document and what the runtime half needs. Written by
/// the bring-up (publish.rs) and read by the feed.
pub const PRIVATE_FILE: &str = "feed.json";

/// A name a request gives (a run's, a request id, a token) as a file key: ASCII letters, digits, `.`, `_`, `:` and
/// `-`, 1 to 120 of them, with `:` and `.` made `_`; `None` when it is not one.
pub fn safe_id(id: &str) -> Option<String> {
    let ok = !id.is_empty()
        && id.len() <= 120
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
    ok.then(|| id.replace([':', '.'], "_"))
}
