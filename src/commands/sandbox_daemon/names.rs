//! The names the engine keeps beside a workspace and on the machine.
//!
//! Every record beside a workspace is in Railway's spelling, and its kind is `railway.<what>`.

use std::path::{Path, PathBuf};

/// The directory beside the workspace (`/work/.railway-dev`).
pub const DIR: &str = ".railway-dev";
/// A record's kind prefix.
pub const KIND_PREFIX: &str = "railway.";

/// `<parent>/.railway-dev/<name>`.
pub fn own_in(parent: &Path, name: &str) -> PathBuf {
    parent.join(DIR).join(name)
}

/// `<dirname(root)>/.railway-dev/<name>`, for the workspace at `root`.
pub fn beside(root: &Path, name: &str) -> PathBuf {
    own_in(root.parent().unwrap_or(Path::new("/")), name)
}

/// `railway.<what>`.
pub fn kind(what: &str) -> String {
    format!("{KIND_PREFIX}{what}")
}

// ---- files of the state feed and the router ----

/// The stack's token for the full feed documents, beside the state (`S/feed-token`); the server reads it.
pub const FEED_TOKEN_FILE: &str = "feed-token";
/// Beside the token: the sandbox that made it (port-only; see compose.rs `feed_token_for`).
pub const FEED_TOKEN_OWNER_FILE: &str = "feed-token.owner";
/// The forks' record beside the workspace.
pub const FORKS_FILE: &str = ".railway-dev-forks.json";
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

/// An environment setting; an empty value counts as unset.
pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The network guard's switch: `RAILWAY_DEV_NETWORK_GUARD`.
pub const NETWORK_GUARD_ENV: &str = "RAILWAY_DEV_NETWORK_GUARD";

/// The guard's switch as set; an empty value counts as unset.
pub fn network_guard() -> Option<String> {
    std::env::var(NETWORK_GUARD_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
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
