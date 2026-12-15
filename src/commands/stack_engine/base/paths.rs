//! Where a workspace's engine keeps everything: the project root, its state directory, the socket, and the quiet
//! directory used under a seal.

use std::path::{Component, Path, PathBuf};

use super::hash::short_sha256;
use anyhow::{Context, Result};

/// Where everything is. `S` = `state`, `W` = `work`.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The workspace root, absolute and lexically normalised.
    pub project: PathBuf,
    /// `S`: in a machine `<project>/.railway/local`; anywhere else under the person's own state home ([`state_dir`]).
    pub state: PathBuf,
    /// `W`: `S/workspace`.
    pub work: PathBuf,
    /// `<the user's socket dir>/<sha256(S)[..16]>.sock` ([`socket_path`]).
    pub socket: PathBuf,
    /// `/dev/shm/railway-stack-<uid>-<sha256(S)[..16]>` when a tmpfs exists: the quiet directory under a seal.
    pub quiet: Option<PathBuf>,
}

impl Paths {
    pub fn for_project(dir: &Path) -> Result<Self> {
        let project = project_root(&absolute_lexical(dir)?);
        let state = state_dir(&project);
        let work = state.join("workspace");
        let socket = socket_path(&state, uid());
        // Named by the user and the state directory, not the project's name: two projects of the same name, or two
        // users, never share it. Made private at the start (`private_dir`).
        let shm = Path::new("/dev/shm");
        let quiet = shm.is_dir().then(|| {
            shm.join(format!(
                "railway-stack-{}-{}",
                uid(),
                short_sha256(state.to_string_lossy().as_bytes())
            ))
        });
        Ok(Self {
            project,
            state,
            work,
            socket,
            quiet,
        })
    }
}

/// Where the engine keeps the state of the project at `project` (its records, logs, secrets, plan and workspace).
///
/// With `--state-in-project` ([`super::settings`]), `<project>/.railway/local`, exactly: the program that started the
/// engine reads files there by that path. Nothing else puts it there: a variable or a file can be put in place on any
/// machine, and that must not put a person's state back inside a checkout.
///
/// Otherwise outside the checkout, under the person's own state home ([`state_home`]), in a directory named by
/// the project's folder and a hash of its real path: nothing a repository holds (a zip, a tarball or a clone) is
/// ever read as the engine's state, and two checkouts of one project never share it.
pub fn state_dir(project: &Path) -> PathBuf {
    if super::settings::get().state_in_project {
        return in_checkout(project);
    }
    let own = own_state_dir(project);
    // A client (`relay`, `railway stack status`, `railway mcp` through the engine) goes where the engine was told to
    // keep its state: the engine leaves that note in this user's own state home, never in the project.
    if !super::settings::is_set() && kept_in_project(&own, project) {
        return in_checkout(project);
    }
    own
}

/// Leaves (or, with the state in this user's own home, removes) the note that tells clients where the engine of
/// `project` keeps its state. Best effort: a client that finds no note looks in this user's own state home.
pub fn note_state_place(project: &Path, in_project: bool) {
    let own = own_state_dir(project);
    let note = own.join(IN_PROJECT_NOTE);
    if in_project {
        if std::fs::create_dir_all(&own).is_ok() {
            let _ =
                super::file::write_private(&note, format!("{}\n", in_checkout(project).display()));
        }
    } else {
        // Absent is the aim.
        let _ = std::fs::remove_file(&note);
    }
}

/// The note an engine started with `--state-in-project` leaves in this user's own state home for its clients.
pub const IN_PROJECT_NOTE: &str = "state-in-project";

/// Whether the note in `own` (this user's state home for the project) says the state is in `project`'s checkout.
fn kept_in_project(own: &Path, project: &Path) -> bool {
    std::fs::read_to_string(own.join(IN_PROJECT_NOTE))
        .is_ok_and(|said| Path::new(said.trim()) == in_checkout(project))
}

/// Where this user's own state home keeps the project's state (and, for an engine told to keep it in the project,
/// only the note saying so).
pub fn own_state_dir(project: &Path) -> PathBuf {
    let real = real_path(project);
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    let hex = short_sha256(real.to_string_lossy().as_bytes());
    state_home().join(format!("{name}-{hex}"))
}

/// `path` with its links resolved, as far as it exists: the deepest existing directory resolved, the rest joined as
/// given. A project's state is found by the same name before and after its folder is made.
fn real_path(path: &Path) -> PathBuf {
    for (depth, existing) in path.ancestors().enumerate() {
        if let Ok(real) = std::fs::canonicalize(existing) {
            let rest: Vec<_> = path.components().rev().take(depth).collect();
            return rest.into_iter().rev().fold(real, |at, part| at.join(part));
        }
    }
    path.to_path_buf()
}

/// The state directory a machine keeps, and engines before this one kept everywhere: `<project>/.railway/local`.
pub fn in_checkout(project: &Path) -> PathBuf {
    project.join(".railway").join("local")
}

/// Where the engine's state directories live off a machine: `$XDG_STATE_HOME/railway/stacks` when it is set; else on
/// macOS `~/.railway/stacks`, beside the CLI's own per-user files (`~/.railway/config.json`); else
/// `~/.local/state/railway/stacks` (the XDG default); with no home at all, `<temp dir>/railway-stacks-<uid>`, made
/// private at the start like every state directory. A test's state lives in a temporary directory of its own process.
pub fn state_home() -> PathBuf {
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("railway-stack-test-state-{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        let set = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        if let Some(state) = set("XDG_STATE_HOME") {
            return state.join("railway").join("stacks");
        }
        match set("HOME") {
            Some(home) if cfg!(target_os = "macos") => home.join(".railway").join("stacks"),
            Some(home) => home
                .join(".local")
                .join("state")
                .join("railway")
                .join("stacks"),
            None => std::env::temp_dir().join(format!("railway-stacks-{}", uid())),
        }
    }
}

/// The project a directory belongs to: the nearest directory up holding `.railway/railway.{ts,mts,js,mjs}`, else
/// the nearest whose state directory ([`state_dir`]) keeps an environment's source (`environment.json`: a project
/// started from an environment and no Railway file), else `dir` itself. The socket's path is a hash of the state
/// directory, so an engine or client started in a subdirectory must root here or miss the socket.
///
/// The walk stops at the checkout's top (a directory holding `.git`) and at the home directory. A Railway file is
/// taken only from a `.railway` this user owns: a file someone else left above the project (in `/tmp`, say) never
/// becomes its root. A state directory is this user's own already (in the checkout on a machine, under the person's
/// state home elsewhere).
pub fn project_root(dir: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let mut walk: Vec<&Path> = Vec::new();
    for d in dir.ancestors() {
        walk.push(d);
        if d.join(".git").exists() || home.as_deref() == Some(d) {
            break;
        }
    }
    let up = |found: &dyn Fn(&Path) -> bool| {
        walk.iter()
            .copied()
            .find(|d| found(d))
            .map(Path::to_path_buf)
    };
    let config = |d: &Path| {
        owned_by_this_user(&d.join(".railway"))
            && ["railway.ts", "railway.mts", "railway.js", "railway.mjs"]
                .iter()
                .any(|name| d.join(".railway").join(name).exists())
    };
    let kept = |d: &Path| state_dir(d).join("environment.json").exists();
    up(&config)
        .or_else(|| up(&kept))
        .unwrap_or_else(|| dir.to_path_buf())
}

/// Whether `path` (not followed if it is a link) belongs to the user this process runs as.
fn owned_by_this_user(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() == uid())
    }
    #[cfg(not(unix))]
    {
        path.exists()
    }
}

/// `dir` made absolute, `.` and `..` folded, symlinks NOT followed.
fn absolute_lexical(dir: &Path) -> Result<PathBuf> {
    let joined = std::path::absolute(dir).context("could not make the workspace path absolute")?;
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// The engine's socket for a state directory: `<runtime dir>/<16 hex>.sock`, the hex being SHA-256 of the state
/// directory's path as a string. The runtime directory is the user's own ([`socket_dir`]), so nobody else can bind
/// the name first or reach the socket. Clients read the path from `S/engine.json` (`socket`); see
/// [`live_socket`].
pub fn socket_path(state_dir: &Path, uid: u32) -> PathBuf {
    socket_dir(uid).join(format!(
        "{}.sock",
        short_sha256(state_dir.to_string_lossy().as_bytes())
    ))
}

/// The directory the engine's sockets live in, one per user: `$XDG_RUNTIME_DIR/railway-stack` where the session has a
/// runtime directory, else `<temp dir>/railway-stack-<uid>`. It is made private by [`private_dir`] before a socket is
/// bound in it.
pub fn socket_dir(uid: u32) -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(runtime) if runtime.is_absolute() && runtime.is_dir() => runtime.join("railway-stack"),
        _ => std::env::temp_dir().join(format!("railway-stack-{uid}")),
    }
}

/// Makes `dir` (its parent must exist) a directory only this user may change, or says why it cannot be one: it is
/// made 0700 (one there already is made 0700 too), and one that is there already must be a real directory (not a link), owned by this user, that nobody
/// else may write (so nobody else can put, swap or remove what is in it).
pub fn private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not create {}", dir.display()));
            }
        }
        let found = std::fs::symlink_metadata(dir)
            .with_context(|| format!("could not read {}", dir.display()))?;
        if !found.file_type().is_dir() {
            anyhow::bail!(
                "{} is not a directory of this user's: it is a link or a file",
                dir.display()
            );
        }
        if found.uid() != uid() {
            anyhow::bail!("{} belongs to another user", dir.display());
        }
        if found.mode() & 0o022 != 0 {
            anyhow::bail!("{} may be written by other users", dir.display());
        }
        // Made by an earlier start at the umask: only this user reads it now.
        if found.mode() & 0o077 != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("could not make {} private", dir.display()))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))
    }
}

/// The socket of the engine serving this workspace now: the one its record names (`S/engine.json`), when that
/// file is there (an engine of older code serves on its own name), else this code's own name.
///
/// The record is followed only when it and the socket it names are this user's (or root's, as a machine's engine
/// is): a record the project carried in, or one another user wrote, could otherwise send this user's requests to a
/// socket of theirs.
pub fn live_socket(paths: &Paths) -> PathBuf {
    let record = record_file(&paths.state);
    recorded_socket(&paths.state)
        .filter(|socket| owned_here(&record) && owned_here(socket))
        .unwrap_or_else(|| paths.socket.clone())
}

/// Whether `path` is there (not followed if it is a link) and belongs to this user or to root.
fn owned_here(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).is_ok_and(|found| found.uid() == uid() || found.uid() == 0)
    }
    #[cfg(not(unix))]
    {
        path.exists()
    }
}

/// The engine's record beside its state.
pub const SERVER_FILE: &str = "engine.json";
/// The record: `S/engine.json`.
pub fn record_file(state_dir: &Path) -> PathBuf {
    state_dir.join(SERVER_FILE)
}

/// The record's text, when there is one.
pub fn record_text(state_dir: &Path) -> Option<String> {
    std::fs::read_to_string(record_file(state_dir)).ok()
}

/// The socket the record names, when the record reads whole (the fields every engine writes).
fn recorded_socket(state_dir: &Path) -> Option<PathBuf> {
    let record: crate::commands::stack_engine::types::ServerRecord =
        serde_json::from_str(&record_text(state_dir)?).ok()?;
    Some(PathBuf::from(record.socket))
}

#[cfg(unix)]
fn uid() -> u32 {
    nix::unistd::getuid().as_raw()
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}
