//! The workspace tools' daemon side: `/read`, `/list`, `/search` and `/edit`.
//!
//! What the daemon around these routes owns (the watcher and its generation, the flush barrier, the lock, the
//! dev modes) is reached through [`FilesHost`].

pub use super::base::ignore::{Ignore, js_regex_error};
use super::base::js;
use super::base::workspace_path::inside_path;
#[cfg(test)]
use super::base::workspace_path::secret_file;
use crate::commands::stack_engine::base::pattern;
#[cfg(test)]
use std::path::PathBuf;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::Path,
    rc::Rc,
    sync::LazyLock,
    time::Instant,
};

use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
#[cfg(test)]
use sha2::{Digest, Sha256};

use anyhow::Result;

use super::{
    base::reply::Reply,
    types::{
        AfterRegion, EditResult, FirstDifferentLine, LineRange, ListEntry, Near, ReadError,
        ReadFile, Refusal, RefusalReason, SearchMatch,
    },
};

// ---- what the daemon around these routes supplies ------------------------------------------------------------

/// What `edit` asks of the daemon about the services an edit's paths concern (`rebuilds`, `modes`). Each
/// field is placed in the reply as is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditAnnotations {
    /// The services the changed paths rebuild (`options.rebuilds`).
    pub rebuilds: Vec<String>,
    /// Per service the edit touches: its mode, or [`NOT_REACHED`] (see [`modes_reached`]). Left out when empty.
    pub modes: Map<String, Value>,
}

/// The daemon's half of the file routes. The watcher (generation, flush barrier), the lock and the dev modes
/// belong to other parts of the daemon; this is the interface they are asked through.
#[async_trait]
pub trait FilesHost: Send + Sync {
    /// The repository's working tree (absolute).
    fn root(&self) -> &Path;
    /// The `where` every reply carries.
    fn where_(&self) -> Value;
    /// Resolves with the generation once every change written before the call is counted.
    async fn flush(&self) -> u64;
    /// Counts the tree as it is now (the daemon wrote the change itself) and returns the generation.
    async fn count(&self) -> u64;
    /// The services an edit of these paths reaches, and how.
    async fn edit_annotations(&self, _changed: &[String]) -> EditAnnotations {
        EditAnnotations::default()
    }
    /// For an edit asked with `confirm`/`wait`, how its generation went live.
    async fn edit_live(&self, _generation: u64, _bound_ms: u64) -> Map<String, Value> {
        Map::new()
    }
}

/// The most an edit asked with `confirm` waits to go live.
pub const EDIT_WAIT_MS: u64 = 30_000;
/// Said of a service whose image is not built from this workspace.
pub const NOT_REACHED: &str = "this edit does not reach it: it runs an image that is not built from this workspace, and nothing here rebuilds it";

/// The `modes` of an edit's reply: of the services `rebuilds` names, each one's mode, or
/// [`NOT_REACHED`] for one whose image is not built from this workspace. `said` is `options.modes()`: name to
/// `{ key?, mode, chosen, … }`.
pub fn modes_reached(said: &Map<String, Value>, rebuilds: &[String]) -> Map<String, Value> {
    static NOT_BUILT: LazyLock<Regex> =
        LazyLock::new(|| pattern::compile("not built from this workspace"));
    let mut out = Map::new();
    for (name, each) in said {
        let key = each.get("key").and_then(Value::as_str).unwrap_or(name);
        if !rebuilds.iter().any(|r| r == key) {
            continue;
        }
        let chosen = each
            .get("chosen")
            .map(|v| js::string(Some(v)))
            .unwrap_or_default();
        let mode = if NOT_BUILT.is_match(&chosen) {
            Value::String(NOT_REACHED.to_string())
        } else {
            each.get("mode").cloned().unwrap_or(Value::Null)
        };
        out.insert(name.clone(), mode);
    }
    out
}

// ---- requests ----------------------------------------------------------------------------------------------------

/// A route's body read into its request type: a field of the wrong type is a 400 that names it, in serde's words.
pub(crate) fn request<T: serde::de::DeserializeOwned>(
    where_: Value,
    body: &Value,
) -> Result<T, Reply> {
    serde_json::from_value(body.clone()).map_err(|error| {
        Reply::with_where(
            where_,
            400,
            json!({ "error": format!("the request does not read: {error}") }),
        )
    })
}

/// One file `/read` asks for, with an optional line range (1-based, inclusive).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileAsk {
    pub path: String,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

/// `/read`'s request.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ReadRequest {
    pub files: Vec<FileAsk>,
}

/// `/list`'s request: a glob over the workspace's files, or a directory to list (the top when absent).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListRequest {
    pub glob: Option<String>,
    pub path: Option<String>,
}

/// `/search`'s request.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SearchRequest {
    pub pattern: String,
    pub globs: Vec<String>,
    /// Lines around each match, 0 to 10.
    pub context: Option<f64>,
    /// The most matches, 1 to 500 (100 when absent or 0).
    pub max: Option<f64>,
}

/// `/edit`'s request. Each operation is read on its own, so one that does not read is refused at its index.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditRequest {
    pub operations: Vec<Value>,
    pub confirm: bool,
    pub wait: bool,
    pub wait_ms: Option<f64>,
}

// ---- JavaScript's coercions, where the wire format leans on them ---------------------------------------------

/// `value ?? undefined`: present and not null.
pub(crate) fn given(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

/// `String.prototype.trim`: Unicode white space and the byte-order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `Array.prototype.slice(start, end)` bounds for a list of `len`.
fn js_slice_bounds(len: usize, start: f64, end: f64) -> (usize, usize) {
    let clamp = |at: f64| -> usize {
        let at = if at.is_nan() { 0.0 } else { at.trunc() };
        if at < 0.0 {
            (len as f64 + at).max(0.0) as usize
        } else {
            (at as usize).min(len)
        }
    };
    let (from, to) = (clamp(start), clamp(end));
    (from, to.max(from))
}

// ---- names, paths, confinement -------------------------------------------------------------------------------

/// The hash `/read` and `/edit` carry: the first 16 hex characters of the SHA-256 of the whole content.
pub use super::base::hash::short_sha256 as hash_of;

/// A `/search` pattern that is not one, in V8's words where it has them.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PatternRefused(pub String);

/// The most of one file a read returns; an exact-string edit opens files up to 16 times this.
pub const READ_LIMIT: usize = 256 * 1024;

fn is_binary(content: &[u8]) -> bool {
    content[..content.len().min(8000)].contains(&0)
}

/// `path` is reached through no symbolic link that leaves `root`, so a write there stays inside.
fn stays_inside(root: &Path, path: &str) -> bool {
    let Ok(real_root) = fs::canonicalize(root) else {
        return false;
    };
    let target = root.join(path);
    let mut at = target.clone();
    // The file itself may not exist yet: the nearest thing that does decides.
    while !at.exists() && at != root {
        match at.parent() {
            Some(parent) => at = parent.to_path_buf(),
            None => break,
        }
    }
    if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    match fs::canonicalize(&at) {
        Ok(real) => real.starts_with(&real_root),
        Err(_) => false,
    }
}

/// Whether `/edit` may write `path` (inside the project already): never into a repository's own `.git` at any depth,
/// in any letter case (a case-insensitive disk takes `.GIT` for `.git`), nor into the engine's own state
/// (`.railway/local`), which the engine alone writes.
fn editable(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let under_state = parts.len() >= 2
        && parts[0].eq_ignore_ascii_case(".railway")
        && parts[1].eq_ignore_ascii_case("local");
    !under_state && !parts.iter().any(|part| part.eq_ignore_ascii_case(".git"))
}

/// For a read: a path that is not there at all is "missing", not "outside".
fn stays_inside_for_read(root: &Path, path: &str) -> bool {
    let Ok(real_root) = fs::canonicalize(root) else {
        return true;
    };
    match fs::canonicalize(root.join(path)) {
        Ok(real) => real.starts_with(&real_root),
        Err(_) => true,
    }
}

/// Every file of the workspace (what the watcher counts as part of it), sorted per directory. A .gitignore line git
/// cannot read is skipped, as git skips it.
pub fn workspace_files(root: &Path) -> Vec<String> {
    let ignore = Ignore::new(root);
    let mut found = Vec::new();
    fn walk(root: &Path, directory: &str, ignore: &Ignore, found: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(root.join(directory)) else {
            return;
        };
        let mut names: Vec<String> = entries
            // An entry that cannot be read while the directory is listed is not listed.
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let path = if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            };
            let Ok(meta) = fs::symlink_metadata(root.join(&path)) else {
                continue;
            };
            if meta.is_dir() {
                if !ignore.ignored(&path, true) {
                    walk(root, &path, ignore, found);
                }
            } else if !ignore.ignored(&path, false) {
                found.push(path);
            }
        }
    }
    walk(root, "", &ignore, &mut found);
    found
}

// ---- edit: compare-and-replace, all or none ------------------------------------------------------------------

/// The lines an edited region covers, before it is named by its path.
#[derive(Debug, Clone, PartialEq)]
pub struct Region {
    pub from: usize,
    pub to: usize,
    pub text: String,
    pub cut: Option<usize>,
}

#[derive(Default)]
struct Extra {
    current_hash: Option<String>,
    hash_required: Option<bool>,
    matches: Option<usize>,
    match_lines: Option<Vec<usize>>,
    near: Option<Near>,
}

/// A refusal in words, whole. Names no tool.
#[allow(clippy::too_many_arguments)]
pub fn refusal_message(
    index: i64,
    path: &str,
    reason: RefusalReason,
    hash_required: bool,
    matches: Option<usize>,
    match_lines: Option<&[usize]>,
    near: Option<&Near>,
    count: usize,
) -> String {
    let show = |text: &str| -> String {
        let cut = if js::len16(text) > 160 {
            format!("{}...", js::slice16(text, 157))
        } else {
            text.to_string()
        };
        serde_json::to_string(&cut).unwrap_or_default()
    };
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let why = match reason {
        RefusalReason::Stale => {
            if hash_required {
                "it carries no hash, and the file exists. Every change to a file that exists must carry the hash that a read of it gave, so that a request sent twice cannot be applied twice. If this is a repeat of a request already sent, the change may ALREADY BE APPLIED. Read the file, look, and send the change with the hash that read gives".to_string()
            } else {
                "the file is not what the hash names: it changed since the read that hash came from. If this is a repeat of a request already sent, the change may ALREADY BE APPLIED. Read the file and look before deciding; only a read gives the hash a change needs, and this refusal does not".to_string()
            }
        }
        RefusalReason::NoMatch => match near {
            None => "old was not found in the file, and nothing in the file resembles it. It must match exactly, whitespace included: check the path, or search for the text".to_string(),
            Some(near) => {
                let from = near.from as usize;
                let to = from + near.lines.len() - 1;
                let differs = match &near.first_different_line {
                    Some(d) => format!(
                        "{} at line {}: the file has {}, old has {}",
                        if near.whitespace_only { "It differs from old only in whitespace (indentation or line ends), first" } else { "First difference," },
                        d.line,
                        show(&d.has),
                        show(&d.wanted)
                    ),
                    None if near.whitespace_only => "It differs from old only in whitespace (indentation or line ends)".to_string(),
                    None => "old continues past what the file has there".to_string(),
                };
                let shown = near.lines.iter().enumerate().map(|(at, line)| format!("{}: {line}", from + at)).collect::<Vec<_>>().join("\n");
                let cut = near.cut.map(|cut| format!("\n({cut} more line{} not shown)", plural(cut as usize))).unwrap_or_default();
                format!(
                    "old was not found in the file; it must match exactly, whitespace included. The nearest text is at line{} {}{}, exactly as the file has it:\n{shown}{cut}\n{differs}. Copy old from the lines above",
                    plural(near.lines.len()),
                    from,
                    if to > from { format!("-{to}") } else { String::new() }
                )
            }
        },
        RefusalReason::ManyMatches => {
            let lines = match_lines.unwrap_or(&[]);
            let count_said = match matches {
                Some(n) if n > 0 => format!("{n} times"),
                Some(n) => format!("{n}"),
                None => "more than once".to_string(),
            };
            let at = if lines.is_empty() {
                String::new()
            } else {
                let listed = lines.iter().take(12).map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
                let more = if matches.unwrap_or(0) > lines.len().min(12) { ", …" } else { "" };
                format!(", at line{} {listed}{more}", plural(lines.len()))
            };
            format!("old occurs {count_said} in the file{at}. Extend old with the line before or after the one meant so that it occurs once, or ask for every occurrence (all)")
        }
        RefusalReason::Missing => "there is no such file".to_string(),
        RefusalReason::Exists => "a file is already there".to_string(),
        RefusalReason::Outside => "the path is outside the workspace".to_string(),
        RefusalReason::Binary => "the file is binary and cannot be changed as text".to_string(),
        RefusalReason::TooLarge => "the file is too large to be changed by replacing text in it; write it whole instead".to_string(),
        RefusalReason::Invalid => "the operation is not one of write, replace, delete or rename with the fields each needs, or its path is a directory".to_string(),
    };
    let others = count as i64 - 1;
    let tail = if others > 0 {
        format!(
            " The other {others} operation{} not applied either: send the whole request again with operation {} corrected.",
            if others == 1 { " was" } else { "s were" },
            index + 1
        )
    } else {
        String::new()
    };
    format!(
        "Nothing was changed (all or none): operation {} of {count} ({path}) was refused: {why}.{tail}",
        index + 1
    )
}

/// How many of a refused replace's occurrences are named by line.
pub const MATCH_LINES: usize = 50;
/// Lines per edited region shown.
pub const AFTER_LINES: usize = 40;
const AFTER_CONTEXT: usize = 3;
const AFTER_EDITS: usize = 20;

/// The 1-based line on which each (non-overlapping) occurrence of `old` begins.
pub fn occurrence_lines(content: &str, old: &str) -> Vec<usize> {
    if old.is_empty() {
        return Vec::new();
    }
    let bytes = content.as_bytes();
    let mut lines = Vec::new();
    let (mut line, mut counted) = (1, 0);
    for (at, _) in content.match_indices(old) {
        line += bytes[counted..at].iter().filter(|&&b| b == b'\n').count();
        counted = at;
        lines.push(line);
    }
    lines
}

/// The stretch of a file nearest to a text that was not found in it, or `None`.
pub fn nearest_to(content: &str, old: &str) -> Option<Near> {
    let file: Vec<&str> = content.split('\n').collect();
    let wanted: Vec<&str> = old.strip_suffix('\n').unwrap_or(old).split('\n').collect();
    let trimmed: Vec<&str> = wanted.iter().map(|l| js_trim(l)).collect();
    let (mut best_at, mut best_score) = (0usize, 0usize);
    // Only a line of the file that equals one of old's can begin or belong to a window that scores.
    let known: HashSet<&str> = trimmed.iter().copied().filter(|l| !l.is_empty()).collect();
    let file_trimmed: Vec<&str> = file.iter().map(|l| js_trim(l)).collect();
    let mut starts = BTreeSet::new();
    for (at, line) in file_trimmed.iter().enumerate() {
        if !known.contains(line) {
            continue;
        }
        for (offset, wanted_line) in trimmed.iter().enumerate().take(at + 1) {
            if wanted_line == line {
                starts.insert(at - offset);
            }
        }
    }
    for at in starts {
        let score = (0..trimmed.len())
            .filter(|&offset| {
                let wanted = trimmed.get(offset).copied().unwrap_or("");
                !wanted.is_empty() && file_trimmed.get(at + offset) == Some(&wanted)
            })
            .count();
        if score > best_score {
            (best_at, best_score) = (at, score);
        }
    }
    if best_score == 0 {
        static WORD_SPLIT: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"[^A-Za-z0-9_$]+"));
        let words = |line: &str| -> Vec<String> {
            WORD_SPLIT
                .split(line)
                .filter(|w| w.len() > 1)
                .map(str::to_string)
                .collect()
        };
        let first = wanted
            .iter()
            .copied()
            .find(|l| !words(l).is_empty())
            .unwrap_or("");
        let want: HashSet<String> = words(first).into_iter().collect();
        if want.is_empty() {
            return None;
        }
        let (mut shared_at, mut shared_count) = (0usize, 0usize);
        for (at, line) in file.iter().enumerate() {
            let count = words(line)
                .into_iter()
                .filter(|w| want.contains(w))
                .collect::<HashSet<_>>()
                .len();
            if count > shared_count {
                (shared_at, shared_count) = (at, count);
            }
        }
        if shared_count < 1.max(want.len().div_ceil(2)) {
            return None;
        }
        let first_at = wanted.iter().position(|l| *l == first).unwrap_or(0);
        best_at = shared_at.saturating_sub(first_at);
    }
    let stretch = &file[best_at.min(file.len())..(best_at + wanted.len()).min(file.len())];
    let lines: Vec<String> = stretch
        .iter()
        .take(AFTER_LINES)
        .map(|l| l.to_string())
        .collect();
    let differs = stretch
        .iter()
        .enumerate()
        .position(|(i, l)| *l != wanted.get(i).copied().unwrap_or(""))
        .or(if stretch.len() < wanted.len() {
            Some(stretch.len())
        } else {
            None
        });
    let whitespace_only = stretch.len() == wanted.len()
        && stretch
            .iter()
            .enumerate()
            .all(|(i, l)| trimmed.get(i) == Some(&js_trim(l)));
    Some(Near {
        from: (best_at + 1) as u32,
        cut: (stretch.len() > lines.len()).then(|| (stretch.len() - lines.len()) as u32),
        lines,
        whitespace_only,
        first_different_line: differs.map(|d| FirstDifferentLine {
            line: (best_at + 1 + d) as u32,
            has: js::slice16(stretch.get(d).copied().unwrap_or(""), 400).to_string(),
            wanted: js::slice16(wanted.get(d).copied().unwrap_or(""), 400).to_string(),
        }),
    })
}

/// The lines the byte range `[start, end)` of `text` covers, with context, bounded.
pub fn region_after(text: &str, start: usize, end: usize) -> Region {
    let bytes = text.as_bytes();
    let lines: Vec<&str> = text.split('\n').collect();
    let total = if text.ends_with('\n') {
        lines.len() - 1
    } else {
        lines.len()
    };
    let line_of = |offset: usize| {
        bytes[..offset.min(bytes.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    };
    let from = line_of(start).saturating_sub(AFTER_CONTEXT).max(1);
    // An edit that ends with a newline ends on the line before the one its end offset is on.
    let end_line = line_of(if end > start && bytes.get(end - 1) == Some(&b'\n') {
        end - 1
    } else {
        end
    });
    let last = total.max(1).min(end_line + AFTER_CONTEXT);
    let to = last.min(from + AFTER_LINES - 1);
    let shown = if from - 1 < lines.len() {
        lines[from - 1..to.min(lines.len()).max(from - 1)].join("\n")
    } else {
        String::new()
    };
    Region {
        from,
        to,
        text: shown,
        cut: (last > to).then(|| last - to),
    }
}

type Content = Option<Rc<Vec<u8>>>;

/// The paths an edit carries, in the order first met (a JavaScript `Map`).
#[derive(Default)]
struct Carried {
    order: Vec<(String, Content)>,
}

impl Carried {
    fn get(&self, path: &str) -> Option<&Content> {
        self.order.iter().find(|(p, _)| p == path).map(|(_, c)| c)
    }
    fn set(&mut self, path: &str, content: Content) {
        match self.order.iter_mut().find(|(p, _)| p == path) {
            Some(slot) => slot.1 = content,
            None => self.order.push((path.to_string(), content)),
        }
    }
}

#[cfg(unix)]
fn mode_of(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    // A file whose mode cannot be read gets the mode a new file gets.
    fs::metadata(path).ok().map(|m| m.permissions().mode())
}

#[cfg(not(unix))]
fn mode_of(_path: &Path) -> Option<u32> {
    None
}

/// An edit's writes inside the project, each relative to a directory opened component by component without following
/// a link: a directory swapped for a link between the edit's check and its write cannot send the write elsewhere.
#[cfg(unix)]
mod at {
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat, renameat};
    use nix::sys::stat::{Mode, mkdirat};
    use nix::unistd::{UnlinkatFlags, unlinkat};

    /// A new file written beside where it goes, not yet in place.
    pub struct Staged {
        dir: OwnedFd,
        temp: String,
        name: String,
    }

    impl Staged {
        /// Moves it into place, in the same directory it was written in.
        pub fn persist(self) -> std::io::Result<()> {
            renameat(&self.dir, self.temp.as_str(), &self.dir, self.name.as_str())
                .map_err(std::io::Error::from)
        }

        /// Removes it unplaced.
        pub fn discard(self) {
            // A temporary file that cannot be removed is left under its own name; it is never anyone's file.
            let _ = unlinkat(&self.dir, self.temp.as_str(), UnlinkatFlags::NoRemoveDir);
        }
    }

    /// The directory holding `path` (relative to `root`), opened one component at a time, never through a link;
    /// made where missing when `make`. With the file's own name in it.
    fn parent_of(root: &Path, path: &str, make: bool) -> std::io::Result<(OwnedFd, String)> {
        let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        let mut dir: OwnedFd = File::open(root)?.into();
        let parts: Vec<&str> = path.split('/').collect();
        let Some((name, dirs)) = parts.split_last() else {
            return Err(std::io::Error::other("an empty path"));
        };
        for part in dirs {
            let opened = match openat(&dir, *part, flags, Mode::empty()) {
                Err(Errno::ENOENT) if make => {
                    mkdirat(&dir, *part, Mode::from_bits_truncate(0o777))?;
                    openat(&dir, *part, flags, Mode::empty())
                }
                other => other,
            };
            dir = opened?;
        }
        Ok((dir, (*name).to_string()))
    }

    /// `contents` written to a new file beside `path`, with `mode` when one is given.
    pub fn stage(
        root: &Path,
        path: &str,
        contents: &[u8],
        mode: Option<u32>,
    ) -> std::io::Result<Staged> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let (dir, name) = parent_of(root, path, true)?;
        let temp = format!(
            ".railway-edit-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let flags =
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut file = File::from(openat(
            &dir,
            temp.as_str(),
            flags,
            Mode::from_bits_truncate(0o666),
        )?);
        let staged = Staged { dir, temp, name };
        let written = (|| {
            file.write_all(contents)?;
            if let Some(mode) = mode {
                file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
            }
            file.sync_all()
        })();
        match written {
            Ok(()) => Ok(staged),
            Err(error) => {
                staged.discard();
                Err(error)
            }
        }
    }

    /// Removes the file at `path`, reached as [`stage`] reaches it.
    pub fn remove(root: &Path, path: &str) -> std::io::Result<()> {
        let (dir, name) = parent_of(root, path, false)?;
        unlinkat(&dir, name.as_str(), UnlinkatFlags::NoRemoveDir)?;
        Ok(())
    }
}

/// Elsewhere, the same writes by path.
#[cfg(not(unix))]
mod at {
    use std::path::{Path, PathBuf};

    pub struct Staged {
        temp: tempfile::NamedTempFile,
        file: PathBuf,
    }

    impl Staged {
        pub fn persist(self) -> std::io::Result<()> {
            self.temp.persist(&self.file).map(drop).map_err(|e| e.error)
        }

        pub fn discard(self) {}
    }

    pub fn stage(
        root: &Path,
        path: &str,
        contents: &[u8],
        _mode: Option<u32>,
    ) -> std::io::Result<Staged> {
        let file = root.join(path);
        if let Some(directory) = file.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let mut temp = super::super::base::file::temp_beside(&file, Some(".railway-edit-"), None)?;
        std::io::Write::write_all(&mut temp, contents)?;
        temp.as_file().sync_all()?;
        Ok(Staged { temp, file })
    }

    pub fn remove(root: &Path, path: &str) -> std::io::Result<()> {
        std::fs::remove_file(root.join(path))
    }
}

/// Why an edit whose operations all held changed nothing, or failed part way.
#[derive(Debug)]
pub enum EditFailure {
    /// The new contents could not be written beside their files: nothing was touched.
    NotWritten,
    /// A rename into place failed (answered 500).
    Io(std::io::Error),
}

impl From<std::io::Error> for EditFailure {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

const NOT_WRITTEN: &str = "Nothing was changed (all or none): the new contents could not be written beside their files (the disk is full or a directory cannot be written). No file was touched.";

/// The answer when the new contents could not be written: `{ ok: false, refused: { index: -1, path:
/// "", reason: "invalid", message } }`. Built as JSON because `types::Refusal.index` is unsigned.
pub fn not_written() -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(false));
    out.insert(
        "refused".into(),
        json!({ "index": -1, "path": "", "reason": "invalid", "message": NOT_WRITTEN }),
    );
    out
}

/// Applies several operations to the files under `root`, all or none.
///
/// Every operation is checked first against the files as they are; only if all hold is anything written, and then
/// each file is written beside itself and renamed into place, so no reader sees half a file. Later operations see
/// the result of earlier ones. `operations` are taken as the caller sent them (JSON), leniently: a field of the wrong type is `invalid`, a path that is not a string is `outside`.
///
/// `Err(NotWritten)`: every operation held but the new contents could not be written beside their files; nothing
/// was touched (the `index: -1` refusal, see [`not_written`]). `Err(Io)`: a rename into place failed after the
/// check passed, which the router answers 500.
pub fn apply_edit(root: &Path, operations: &[Value]) -> Result<EditResult, EditFailure> {
    let mut edit = Edit {
        root,
        count: operations.len(),
        next: Carried::default(),
        original: HashMap::new(),
        modes: HashMap::new(),
        shown: Vec::new(),
    };
    for (index, operation) in operations.iter().enumerate() {
        if let Err(refused) = edit.check(index, operation) {
            return Ok(*refused);
        }
    }
    edit.commit()
}

/// An edit being checked: what each path it carries will hold, against what it held when first read.
struct Edit<'a> {
    root: &'a Path,
    /// How many operations the edit has (its refusals say so).
    count: usize,
    next: Carried,
    original: HashMap<String, Content>,
    modes: HashMap<String, u32>,
    /// What to show of each write and replace once everything is applied: where in its file the new text went.
    shown: Vec<(String, usize, String)>,
}

/// An operation holds (`Ok`), or the edit is refused with this answer.
/// Boxed: a refusal carries its words and what it found, and the path that holds is the common one.
type Checked = Result<(), Box<EditResult>>;

impl Edit<'_> {
    fn refuse(
        &self,
        index: usize,
        path: &str,
        reason: RefusalReason,
        extra: Extra,
    ) -> Box<EditResult> {
        let message = refusal_message(
            index as i64,
            path,
            reason,
            extra.hash_required.unwrap_or(false),
            extra.matches,
            extra.match_lines.as_deref(),
            extra.near.as_ref(),
            self.count,
        );
        Box::new(EditResult {
            ok: false,
            hashes: None,
            refused: Some(Refusal {
                index: index as u32,
                path: path.to_string(),
                reason,
                message: Some(message),
                current_hash: extra.current_hash,
                hash_required: extra.hash_required,
                matches: extra.matches.map(|m| m as u32),
                match_lines: extra
                    .match_lines
                    .map(|lines| lines.into_iter().map(|l| l as u32).collect()),
                near: extra.near,
            }),
            after: None,
        })
    }

    /// A refusal with nothing more to say than its reason.
    fn refused(&self, index: usize, path: &str, reason: RefusalReason) -> Checked {
        Err(self.refuse(index, path, reason, Extra::default()))
    }

    /// What `path` holds as of the operations so far: read from disk the first time it is met.
    fn current(&mut self, path: &str) -> Content {
        if let Some(content) = self.next.get(path) {
            return content.clone();
        }
        let file = self.root.join(path);
        let content = match fs::metadata(&file) {
            // A file that cannot be read is taken as missing.
            Ok(meta) if meta.is_file() => fs::read(&file).ok().map(Rc::new),
            Ok(_) => Some(Rc::new(Vec::new())),
            Err(_) => None,
        };
        self.original.insert(path.to_string(), content.clone());
        self.next.set(path, content.clone());
        content
    }

    /// The caller must have seen this exact content, unless an earlier operation of this same request made it. No
    /// hash at all is refused like a stale one, and named; neither refusal gives the file's hash.
    fn seen(&self, index: usize, path: &str, op: &Map<String, Value>, have: &Content) -> Checked {
        let Some(have) = have.as_ref() else {
            return Ok(());
        };
        match self.original.get(path) {
            Some(Some(was)) if Rc::ptr_eq(was, have) => {}
            _ => return Ok(()),
        }
        if op.get("hash").and_then(Value::as_str) == Some(hash_of(have).as_str()) {
            return Ok(());
        }
        let hash_required = (!op.contains_key("hash")).then_some(true);
        Err(self.refuse(
            index,
            path,
            RefusalReason::Stale,
            Extra {
                hash_required,
                ..Extra::default()
            },
        ))
    }

    fn check(&mut self, index: usize, operation: &Value) -> Checked {
        let empty = Map::new();
        let op = operation.as_object().unwrap_or(&empty);
        let path_value = op.get("path");
        let path = match path_value.and_then(Value::as_str).and_then(inside_path) {
            Some(path) if stays_inside(self.root, &path) && editable(&path) => path,
            _ => return self.refused(index, &js::string(path_value), RefusalReason::Outside),
        };
        if fs::metadata(self.root.join(&path)).is_ok_and(|m| m.is_dir())
            && self.next.get(&path).is_none()
        {
            return self.refused(index, &path, RefusalReason::Invalid);
        }
        // A replace opens its file whole: one larger than a replace may open is refused by its size, unread.
        if op.get("op").and_then(Value::as_str) == Some("replace")
            && self.next.get(&path).is_none()
            && fs::metadata(self.root.join(&path)).is_ok_and(|m| m.len() > (READ_LIMIT * 16) as u64)
        {
            return self.refused(index, &path, RefusalReason::TooLarge);
        }
        let have = self.current(&path);
        match op.get("op").and_then(Value::as_str) {
            Some("write") => self.write(index, path, op, have),
            Some("replace") => self.replace(index, path, op, have),
            Some("delete") => {
                if have.is_none() {
                    return self.refused(index, &path, RefusalReason::Missing);
                }
                self.seen(index, &path, op, &have)?;
                self.next.set(&path, None);
                Ok(())
            }
            Some("rename") => self.rename(index, path, op, have),
            _ => self.refused(index, &path, RefusalReason::Invalid),
        }
    }

    fn write(
        &mut self,
        index: usize,
        path: String,
        op: &Map<String, Value>,
        have: Content,
    ) -> Checked {
        let Some(content) = op.get("content").and_then(Value::as_str) else {
            return self.refused(index, &path, RefusalReason::Invalid);
        };
        if have.is_some() {
            self.seen(index, &path, op, &have)?;
        } else if js::truthy(op.get("hash")) {
            return self.refused(index, &path, RefusalReason::Missing);
        }
        self.next
            .set(&path, Some(Rc::new(content.as_bytes().to_vec())));
        self.shown.push((path, 0, content.to_string()));
        Ok(())
    }

    fn replace(
        &mut self,
        index: usize,
        path: String,
        op: &Map<String, Value>,
        have: Content,
    ) -> Checked {
        let Some(had) = have.clone() else {
            return self.refused(index, &path, RefusalReason::Missing);
        };
        let (Some(old), Some(new)) = (
            op.get("old").and_then(Value::as_str),
            op.get("new").and_then(Value::as_str),
        ) else {
            return self.refused(index, &path, RefusalReason::Invalid);
        };
        if old.is_empty() {
            return self.refused(index, &path, RefusalReason::Invalid);
        }
        if had.len() > READ_LIMIT * 16 {
            return self.refused(index, &path, RefusalReason::TooLarge);
        }
        if is_binary(&had) {
            return self.refused(index, &path, RefusalReason::Binary);
        }
        self.seen(index, &path, op, &have)?;
        let text = String::from_utf8_lossy(&had).into_owned();
        let matches = text.matches(old).count();
        if matches == 0 {
            let near = nearest_to(&text, old);
            return Err(self.refuse(
                index,
                &path,
                RefusalReason::NoMatch,
                Extra {
                    current_hash: Some(hash_of(&had)),
                    near,
                    ..Extra::default()
                },
            ));
        }
        let all = js::truthy(op.get("all"));
        if matches > 1 && !all {
            let mut lines = occurrence_lines(&text, old);
            lines.truncate(MATCH_LINES);
            return Err(self.refuse(
                index,
                &path,
                RefusalReason::ManyMatches,
                Extra {
                    matches: Some(matches),
                    match_lines: Some(lines),
                    current_hash: Some(hash_of(&had)),
                    ..Extra::default()
                },
            ));
        }
        let replaced = if all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        self.next.set(&path, Some(Rc::new(replaced.into_bytes())));
        self.shown
            .push((path, text.find(old).unwrap_or(0), new.to_string()));
        Ok(())
    }

    fn rename(
        &mut self,
        index: usize,
        path: String,
        op: &Map<String, Value>,
        have: Content,
    ) -> Checked {
        let to_value = given(op.get("to"));
        let to = match to_value.and_then(Value::as_str).and_then(inside_path) {
            Some(to) if stays_inside(self.root, &to) && editable(&to) => to,
            _ => {
                let shown = to_value.map(|v| js::string(Some(v))).unwrap_or_default();
                return self.refused(index, &shown, RefusalReason::Outside);
            }
        };
        if have.is_none() {
            return self.refused(index, &path, RefusalReason::Missing);
        }
        self.seen(index, &path, op, &have)?;
        // A rename that only changes the case is the same file on a case-insensitive disk: not "exists".
        let same_file = to.to_lowercase() == path.to_lowercase();
        if !same_file && self.current(&to).is_some() {
            return self.refused(index, &to, RefusalReason::Exists);
        }
        if let Some(mode) =
            mode_of(&self.root.join(&path)).or_else(|| self.modes.get(&path).copied())
        {
            self.modes.insert(to.clone(), mode);
        }
        self.next.set(&path, None);
        self.next.set(&to, have);
        Ok(())
    }

    /// Everything holds. Writes what is new beside its place, then moves each into place; then removes what goes.
    fn commit(self) -> Result<EditResult, EditFailure> {
        // On a failure each temporary file written so far is removed.
        let written = self.write_beside().map_err(|_| EditFailure::NotWritten)?;
        // Removals first, so a rename that only changes a name's case lands as the new name.
        for (path, content) in &self.next.order {
            if content.is_none() && !matches!(self.original.get(path), Some(None)) {
                // A file already gone is what the edit wanted; one that cannot be removed stays for the next edit.
                let _ = at::remove(self.root, path);
            }
        }
        for staged in written {
            staged.persist()?;
        }
        let mut hashes = indexmap::IndexMap::new();
        for (path, content) in &self.next.order {
            hashes.insert(path.clone(), content.as_ref().map(|c| hash_of(c)));
        }
        let after = self.regions_after();
        Ok(EditResult {
            ok: true,
            hashes: Some(hashes),
            refused: None,
            after: (!after.is_empty()).then_some(after),
        })
    }

    /// Each changed file's new contents, written beside it, with where it goes.
    fn write_beside(&self) -> std::io::Result<Vec<at::Staged>> {
        let mut written: Vec<at::Staged> = Vec::new();
        for (path, content) in &self.next.order {
            let Some(content) = content else { continue };
            if let Some(Some(was)) = self.original.get(path)
                && was.as_slice() == content.as_slice()
                && self.root.join(path).exists()
            {
                continue;
            }
            let mode = self
                .modes
                .get(path)
                .copied()
                .or_else(|| mode_of(&self.root.join(path)));
            // A new file gets the mode any new file would; one that exists keeps its own.
            match at::stage(self.root, path, content.as_slice(), mode) {
                Ok(staged) => written.push(staged),
                Err(error) => {
                    for staged in written {
                        staged.discard();
                    }
                    return Err(error);
                }
            }
        }
        Ok(written)
    }

    /// The regions, from the files as they now are: looked for again where each went, then anywhere.
    fn regions_after(&self) -> Vec<AfterRegion> {
        let mut after = Vec::new();
        for (path, start, text) in self.shown.iter().take(AFTER_EDITS) {
            let Some(Some(content)) = self.next.get(path) else {
                continue;
            };
            if is_binary(content) {
                continue;
            }
            let now = String::from_utf8_lossy(content);
            let at = if now
                .as_bytes()
                .get(*start..)
                .is_some_and(|rest| rest.starts_with(text.as_bytes()))
            {
                Some(*start)
            } else {
                now.find(text.as_str())
            };
            let Some(at) = at else { continue };
            let region = region_after(&now, at, at + text.len());
            after.push(AfterRegion {
                path: path.clone(),
                from: region.from as u32,
                to: region.to as u32,
                text: region.text,
                cut: region.cut.map(|c| c as u32),
            });
        }
        after
    }
}

// ---- read, list, search --------------------------------------------------------------------------------------

/// Each file whole or a range of lines, with the hash of the WHOLE file.
#[cfg(test)]
pub fn read_files(root: &Path, files: &[Value]) -> Vec<ReadFile> {
    let asked: Vec<FileAsk> = files
        .iter()
        .map(|file| serde_json::from_value(file.clone()).unwrap_or_default())
        .collect();
    read_asked(root, &asked)
}

/// Each file asked for, read (see [`ReadFile`]).
pub fn read_asked(root: &Path, files: &[FileAsk]) -> Vec<ReadFile> {
    let failed = |path: String, error: ReadError| ReadFile {
        path,
        content: None,
        hash: None,
        lines: None,
        error: Some(error),
        size: None,
    };
    files
        .iter()
        .map(|wanted| {
            let path = match inside_path(&wanted.path) {
                Some(path) if stays_inside_for_read(root, &path) => path,
                _ => return failed(wanted.path.clone(), ReadError::Outside),
            };
            let meta = match fs::metadata(root.join(&path)) {
                Ok(meta) => meta,
                Err(_) => return failed(path, ReadError::Missing),
            };
            if meta.is_dir() {
                return failed(path, ReadError::Directory);
            }
            // A FIFO or a device would hold the read for ever: said as a file that cannot be read.
            if !meta.is_file() {
                return failed(path, ReadError::Missing);
            }
            // A file larger than any edit may open is not read whole into memory to say it is too large.
            if meta.len() > (READ_LIMIT * 16) as u64 {
                return ReadFile {
                    path,
                    content: None,
                    hash: None,
                    lines: None,
                    error: Some(ReadError::TooLarge),
                    size: Some(meta.len()),
                };
            }
            let content = match fs::read(root.join(&path)) {
                Ok(content) => content,
                // A file that cannot be read is said as missing rather than a 500.
                Err(_) => return failed(path, ReadError::Missing),
            };
            let size = Some(meta.len());
            let hash = Some(hash_of(&content));
            if is_binary(&content) {
                return ReadFile {
                    path,
                    content: None,
                    hash,
                    lines: None,
                    error: Some(ReadError::Binary),
                    size,
                };
            }
            let text = String::from_utf8_lossy(&content);
            let all: Vec<&str> = text.split('\n').collect();
            let total = if content.last() == Some(&b'\n') {
                all.len() - 1
            } else {
                all.len()
            };
            let from = wanted.from.unwrap_or(1.0).max(1.0);
            let to = wanted.to.unwrap_or(total as f64).min(total as f64);
            let ranged = wanted.from.is_some() || wanted.to.is_some();
            let shown = if ranged {
                let (a, b) = js_slice_bounds(all.len(), from - 1.0, to);
                all[a..b].join("\n")
            } else {
                text.to_string()
            };
            let total = total as u32;
            if shown.len() > READ_LIMIT {
                return ReadFile {
                    path,
                    content: None,
                    hash,
                    lines: Some(LineRange {
                        from: 1,
                        to: total,
                        total,
                    }),
                    error: Some(ReadError::TooLarge),
                    size,
                };
            }
            // `LineRange` is unsigned: a fractional or negative `from`/`to` is truncated.
            let lines = if ranged {
                LineRange {
                    from: from as u32,
                    to: to.max(0.0) as u32,
                    total,
                }
            } else {
                LineRange {
                    from: 1,
                    to: total,
                    total,
                }
            };
            ReadFile {
                path,
                content: Some(shown),
                hash,
                lines: Some(lines),
                error: None,
                size: None,
            }
        })
        .collect()
}

/// A glob (`**`, `*`, `?`) over workspace-relative paths.
pub fn glob_to_regexp(glob: &str) -> Regex {
    static LEAD: LazyLock<Regex> = LazyLock::new(|| pattern::compile(r"^\.?/+"));
    let stripped = LEAD.replace(glob, "");
    let source = stripped
        .split('/')
        .map(|part| {
            if part == "**" {
                return "\u{0}".to_string();
            }
            let mut out = String::new();
            for ch in part.chars() {
                match ch {
                    '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                        out.push('\\');
                        out.push(ch);
                    }
                    '*' => out.push_str("[^/]*"),
                    '?' => out.push_str("[^/]"),
                    _ => out.push_str(&regex::escape(&ch.to_string())),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
        .replace("\u{0}/", "(?:.*/)?")
        .replace("/\u{0}", "(?:/.*)?")
        .replace('\u{0}', ".*");
    Regex::new(&format!("^{source}$")).unwrap_or_else(|_| pattern::compile("^\u{0}never\u{0}$"))
}

/// How long one `/search` may run over the whole tree.
pub const SEARCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// The most entries `/list` returns.
pub const LIST_MAX: usize = 2000;

fn size_of(root: &Path, path: &str) -> u64 {
    fs::metadata(root.join(path)).map(|m| m.len()).unwrap_or(0)
}

/// `/list`'s answer: `{ entries, truncated? }`.
#[cfg(test)]
pub fn list_entries(root: &Path, body: &Value) -> Map<String, Value> {
    list_of(
        root,
        workspace_files(root),
        &serde_json::from_value(body.clone()).unwrap_or_default(),
    )
}

/// `/list`'s answer from the workspace's files.
fn list_of(root: &Path, files: Vec<String>, asked: &ListRequest) -> Map<String, Value> {
    let mut entries: Vec<ListEntry> = Vec::new();
    if let Some(glob) = asked.glob.as_deref() {
        let matcher = glob_to_regexp(glob);
        for path in &files {
            if matcher.is_match(path) {
                entries.push(ListEntry {
                    path: path.clone(),
                    kind: "file".into(),
                    size: Some(size_of(root, path)),
                });
            }
        }
    } else {
        let directory = match asked.path.as_deref() {
            None | Some("" | ".") => Some(String::new()),
            Some(path) => inside_path(path),
        };
        let Some(directory) = directory else {
            let mut out = Map::new();
            out.insert("entries".into(), json!([]));
            return out;
        };
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let mut seen = HashSet::new();
        for path in &files {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let (first, deeper) = match rest.split_once('/') {
                Some((first, _)) => (first, true),
                None => (rest, false),
            };
            if !seen.insert(first.to_string()) {
                continue;
            }
            entries.push(if deeper {
                ListEntry {
                    path: format!("{prefix}{first}"),
                    kind: "directory".into(),
                    size: None,
                }
            } else {
                ListEntry {
                    path: path.clone(),
                    kind: "file".into(),
                    size: Some(size_of(root, path)),
                }
            });
        }
    }
    let truncated = entries.len() > LIST_MAX;
    entries.truncate(LIST_MAX);
    let mut out = Map::new();
    out.insert(
        "entries".into(),
        serde_json::to_value(entries).unwrap_or_else(|_| json!([])),
    );
    if truncated {
        out.insert("truncated".into(), Value::Bool(true));
    }
    out
}

/// A search's pattern, as `new RegExp(pattern)` takes it: the `regex` crate's engine when it compiles there (no
/// backtracking), else `fancy-regex`'s, which adds look-around and back-references (it hands every part without them
/// to the same `regex` crate, so a pattern both accept means the same in both).
pub enum SearchPattern {
    Plain(Regex),
    Fancy(fancy_regex::Regex),
}

impl SearchPattern {
    /// `new RegExp(source)`, or the words of its refusal: V8's where the error has a V8 counterpart.
    pub fn compile(source: &str) -> Result<Self, PatternRefused> {
        let plain = match Regex::new(source) {
            Ok(pattern) => return Ok(SearchPattern::Plain(pattern)),
            Err(error) => error.to_string(),
        };
        let fancy = match fancy_regex::Regex::new(source) {
            Ok(pattern) => return Ok(SearchPattern::Fancy(pattern)),
            Err(error) => error,
        };
        let words = js_regex_error(source, &plain);
        if words.starts_with("Invalid regular expression: ") {
            return Err(PatternRefused(words));
        }
        // The `regex` crate refused it for look-around or a back-reference: fancy-regex's error, in V8's words
        // where it has them.
        let v8 = match &fancy {
            fancy_regex::Error::ParseError(_, fancy_regex::ParseError::UnclosedOpenParen) => {
                Some("Unterminated group".to_string())
            }
            fancy_regex::Error::ParseError(_, fancy_regex::ParseError::TrailingBackslash) => {
                Some("\\ at end of pattern".to_string())
            }
            fancy_regex::Error::CompileError(fancy_regex::CompileError::InnerError(inner)) => {
                let words = js_regex_error(source, &inner.to_string());
                return Err(PatternRefused(
                    if words.starts_with("Invalid regular expression: ") {
                        words
                    } else {
                        fancy.to_string()
                    },
                ));
            }
            _ => None,
        };
        Err(PatternRefused(match v8 {
            Some(reason) => format!("Invalid regular expression: /{source}/: {reason}"),
            None => fancy.to_string(),
        }))
    }

    /// `pattern.test(line)`. fancy-regex gives up on a line after its backtracking bound (1,000,000 steps), where V8
    /// has none and would go on: that line is taken as no match.
    pub fn is_match(&self, line: &str) -> bool {
        match self {
            SearchPattern::Plain(pattern) => pattern.is_match(line),
            SearchPattern::Fancy(pattern) => pattern.is_match(line).unwrap_or(false),
        }
    }
}

/// `/search`'s answer: `{ matches, truncated?, error? }`.
///
/// `pattern` is compiled as `new RegExp` would be: look-around and back-references are accepted. Where it
/// differs from JavaScript: a look-behind must have a fixed length (V8's need not), and the syntax is the
/// `regex` crate's where it differs from JavaScript's (`\d` and `\w` are Unicode-aware here).
#[cfg(test)]
pub fn search_files(root: &Path, body: &Value) -> Map<String, Value> {
    search_in(
        root,
        &serde_json::from_value(body.clone()).unwrap_or_default(),
    )
}

/// `/search` over the workspace's files, listed after the pattern compiled, so a bad pattern is said before the
/// listing is read.
fn search_in(root: &Path, asked: &SearchRequest) -> Map<String, Value> {
    let mut out = Map::new();
    let pattern = match SearchPattern::compile(&asked.pattern) {
        Ok(p) => p,
        Err(words) => {
            out.insert("matches".into(), json!([]));
            out.insert(
                "error".into(),
                Value::String(format!("not a pattern: {words}")),
            );
            return out;
        }
    };
    let globs: Option<Vec<Regex>> =
        (!asked.globs.is_empty()).then(|| asked.globs.iter().map(|g| glob_to_regexp(g)).collect());
    let context = asked
        .context
        .filter(|c| !c.is_nan())
        .unwrap_or(0.0)
        .clamp(0.0, 10.0)
        .trunc() as usize;
    let max = asked
        .max
        .filter(|m| *m != 0.0 && !m.is_nan())
        .unwrap_or(100.0)
        .clamp(1.0, 500.0);
    let mut matches: Vec<SearchMatch> = Vec::new();
    let to_value =
        |matches: Vec<SearchMatch>| serde_json::to_value(matches).unwrap_or_else(|_| json!([]));
    // A pattern runs at most this long over the whole tree: a backtracking pattern on many files is cut short, said as
    // truncated, as a capped search is.
    let began = Instant::now();
    for path in workspace_files(root) {
        if began.elapsed() > SEARCH_BUDGET {
            out.insert("matches".into(), to_value(matches));
            out.insert("truncated".into(), Value::Bool(true));
            return out;
        }
        if let Some(globs) = &globs
            && !globs.iter().any(|g| g.is_match(&path))
        {
            continue;
        }
        // Never read through a symbolic link that leaves the project: what it points at is not the workspace's.
        if !stays_inside_for_read(root, &path) {
            continue;
        }
        let full = root.join(&path);
        // Only a regular file: a FIFO or a device would hold the read for ever.
        match fs::metadata(&full) {
            Ok(meta) if meta.is_file() && meta.len() <= (READ_LIMIT * 16) as u64 => {}
            _ => continue,
        }
        let Ok(content) = fs::read(&full) else {
            continue;
        };
        if is_binary(&content) {
            continue;
        }
        let text = String::from_utf8_lossy(&content);
        let lines: Vec<&str> = text.split('\n').collect();
        for (index, line) in lines.iter().enumerate() {
            if !pattern.is_match(line) {
                continue;
            }
            if matches.len() as f64 >= max {
                out.insert("matches".into(), to_value(matches));
                out.insert("truncated".into(), Value::Bool(true));
                return out;
            }
            matches.push(SearchMatch {
                path: path.clone(),
                line: (index + 1) as u32,
                text: js::slice16(line, 400).to_string(),
                before: lines[index.saturating_sub(context)..index]
                    .iter()
                    .map(|l| l.to_string())
                    .collect(),
                after: lines[index + 1..(index + 1 + context).min(lines.len())]
                    .iter()
                    .map(|l| l.to_string())
                    .collect(),
            });
        }
    }
    out.insert("matches".into(), to_value(matches));
    out
}

// ---- the routes, for any host ----------------------------------------------------------------------------------------------

fn with_where<H: FilesHost + ?Sized>(host: &H, rest: Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert("where".into(), host.where_());
    out.extend(rest);
    Value::Object(out)
}

/// `/read` for any host: `{ where, files }`. The files are read, then the barrier is flushed.
pub async fn read_with<H: FilesHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    let asked: ReadRequest = match request(host.where_(), body) {
        Ok(asked) => asked,
        Err(refused) => return Ok(refused),
    };
    let root = host.root().to_path_buf();
    let files = off_runtime(move || read_asked(&root, &asked.files)).await?;
    host.flush().await;
    let mut rest = Map::new();
    rest.insert("files".into(), serde_json::to_value(files)?);
    Ok(Reply::ok(with_where(host, rest)))
}

/// Runs the file routes' blocking work (a walk of the tree, its reads, an edit's writes) off the runtime's own
/// threads, so a large workspace does not hold up the daemon's other routes.
async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    Ok(tokio::task::spawn_blocking(work).await?)
}

/// `/list` for any host: `{ where, entries, truncated? }`.
pub async fn list_with<H: FilesHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    let asked: ListRequest = match request(host.where_(), body) {
        Ok(asked) => asked,
        Err(refused) => return Ok(refused),
    };
    host.flush().await;
    let root = host.root().to_path_buf();
    let listed = off_runtime(move || list_of(&root, workspace_files(&root), &asked));
    Ok(Reply::ok(with_where(host, listed.await?)))
}

/// `/search` for any host: `{ where, matches, truncated?, error? }`.
pub async fn search_with<H: FilesHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    let asked: SearchRequest = match request(host.where_(), body) {
        Ok(asked) => asked,
        Err(refused) => return Ok(refused),
    };
    host.flush().await;
    let root = host.root().to_path_buf();
    let found = off_runtime(move || search_in(&root, &asked)).await?;
    Ok(Reply::ok(with_where(host, found)))
}

/// The edit applied, and when it held, its generation and what it reaches. Shared by `/edit`
/// and by `/run`'s `edit`. The operations are taken one by one from the raw JSON, so a bad one is refused
/// `invalid` (or `outside`) at its index.
pub async fn edit_ops<H: FilesHost + ?Sized>(
    host: &H,
    operations: &[Value],
) -> Result<Map<String, Value>> {
    let mut steps = Vec::new();
    let mut at = Instant::now();
    let mut did = |step: &str| {
        let now = Instant::now();
        steps.push(json!({ "step": step, "ms": (now - at).as_millis() as u64 }));
        at = now;
    };
    let (root, owned) = (host.root().to_path_buf(), operations.to_vec());
    let result = match off_runtime(move || apply_edit(&root, &owned)).await? {
        Ok(result) => result,
        Err(EditFailure::NotWritten) => {
            did("check and write the files");
            let mut out = not_written();
            out.insert("steps".into(), Value::Array(steps));
            return Ok(out);
        }
        Err(EditFailure::Io(error)) => return Err(error.into()),
    };
    did("check and write the files");
    let Value::Object(mut out) = serde_json::to_value(&result)? else {
        anyhow::bail!("an edit's result is not an object");
    };
    if !result.ok {
        out.insert("steps".into(), Value::Array(steps));
        return Ok(out);
    }
    // The daemon wrote the files itself and they are whole: the tree is counted now, with no wait for the watcher.
    let generation = host.count().await;
    did("count the change");
    let changed: Vec<String> = result
        .hashes
        .as_ref()
        .map(|h| h.keys().cloned().collect())
        .unwrap_or_default();
    let annotations = host.edit_annotations(&changed).await;
    did("which services it rebuilds");
    out.insert("generation".into(), json!(generation));
    out.insert("rebuilds".into(), json!(annotations.rebuilds));
    if !annotations.modes.is_empty() {
        out.insert("modes".into(), Value::Object(annotations.modes));
    }
    out.insert("steps".into(), Value::Array(steps));
    Ok(out)
}

/// `/edit` for any host, after the router's gate: `{ where, ok, hashes?, refused?, after?, generation?, rebuilds?,
/// modes?, steps, …live }`. With `confirm` (or `wait`) the reply waits up to `waitMs` (default 30 s) for
/// the edit to go live (devmode's `edit_live`).
pub async fn edit_with<H: FilesHost + ?Sized>(host: &H, body: &Value) -> Result<Reply> {
    let asked: EditRequest = match request(host.where_(), body) {
        Ok(asked) => asked,
        Err(refused) => return Ok(refused),
    };
    let edited = edit_ops(host, &asked.operations).await?;
    let written_at = super::base::clock::now_ms();
    let confirm = asked.confirm || asked.wait;
    let generation = edited.get("generation").and_then(Value::as_u64);
    let ok = edited.get("ok") == Some(&Value::Bool(true));
    let live = if let (true, true, Some(generation)) = (ok, confirm, generation) {
        let bound = match asked.wait_ms {
            Some(wait_ms) if wait_ms > 0.0 => wait_ms as u64,
            _ => EDIT_WAIT_MS,
        };
        host.edit_live(generation, bound).await
    } else {
        Map::new()
    };
    // `where` is taken after the wait, so an edit that went live says its generation is live.
    let mut out = Map::new();
    out.insert("where".into(), host.where_());
    out.extend(edited);
    if let Some(Value::Array(steps)) = out.get_mut("steps") {
        steps.extend(live_steps(&live, written_at, super::base::clock::now_ms()));
    }
    out.extend(live);
    Ok(Reply::ok(Value::Object(out)))
}

/// For an /edit that waited and went live with no build: where the time after the write went, as
/// more `{ step, ms }` after the write's own steps: until the sync began (the apply queue), each service's own parts
/// (its containers, the wait for its reload to be seen, its health, a settle), the sync in all, and from live to
/// this answer. Nothing when it did not go live by a sync.
fn live_steps(live: &Map<String, Value>, written_at: i64, answered_at: i64) -> Vec<Value> {
    let Some(last) = live.get("lastLive") else {
        return Vec::new();
    };
    if last.get("kind").and_then(Value::as_str) != Some("sync") {
        return Vec::new();
    }
    let ms = last.get("ms").and_then(Value::as_i64).unwrap_or(0);
    let Some(at) = last
        .get("at")
        .and_then(Value::as_str)
        // A time that does not parse is no time.
        .and_then(super::base::clock::ms_of)
    else {
        return Vec::new();
    };
    let step = |step: String, ms: i64| json!({ "step": step, "ms": ms.max(0) });
    let mut steps = vec![step("until the sync began".into(), at - ms - written_at)];
    if let Some(synced) = last.get("synced").and_then(Value::as_object) {
        for (service, row) in synced {
            for phase in row
                .get("phases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(what), Some(took)) = (
                    phase.get("step").and_then(Value::as_str),
                    phase.get("ms").and_then(Value::as_i64),
                ) {
                    steps.push(step(format!("{service}: {what}"), took));
                }
            }
        }
    }
    steps.push(step("the sync, in all".into(), ms));
    steps.push(step("from live to this answer".into(), answered_at - at));
    steps
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    /// `scratch()`: a repo with `.gitignore` and twenty small source files.
    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(base.path()).unwrap().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "node_modules\ndist\n").unwrap();
        for index in 0..20 {
            fs::write(
                root.join("src").join(format!("f{index}.ts")),
                format!("export const v{index} = 0;\n"),
            )
            .unwrap();
        }
        (base, root)
    }

    fn sha(root: &Path, path: &str) -> String {
        hash_of(&fs::read(root.join(path)).unwrap())
    }

    fn file(root: &Path, path: &str) -> String {
        fs::read_to_string(root.join(path)).unwrap()
    }

    fn ed(root: &Path, ops: Value) -> EditResult {
        apply_edit(root, ops.as_array().unwrap()).unwrap()
    }

    fn reason(result: &EditResult) -> Option<RefusalReason> {
        result.refused.as_ref().map(|r| r.reason)
    }

    /// The refusal as it goes on the wire, less its sentence: the client reads `index`, `path`, `reason` and
    /// `matches`, never `message`.
    fn refusal(result: &EditResult) -> Value {
        let mut refused = serde_json::to_value(&result.refused).unwrap();
        refused.as_object_mut().unwrap().remove("message");
        refused
    }

    // A stale edit is refused, never merged; several operations are all or none; no reader sees half a file.
    #[test]
    fn stale_writes_are_refused_all_or_none() {
        let (_tmp, root) = scratch();
        let base = sha(&root, "src/f0.ts");
        let first = serde_json::to_value(ed(
            &root,
            json!([{ "op": "write", "path": "src/f0.ts", "content": "first\n", "hash": base }]),
        ))
        .unwrap();
        assert_eq!(first["ok"], true);
        assert_eq!(first["hashes"]["src/f0.ts"], hash_of(b"first\n"));
        let second = ed(
            &root,
            json!([{ "op": "write", "path": "src/f0.ts", "content": "second\n", "hash": base }]),
        );
        assert_eq!(
            refusal(&second),
            json!({ "index": 0, "path": "src/f0.ts", "reason": "stale" })
        );
        assert_eq!(file(&root, "src/f0.ts"), "first\n");

        // A native write between the read and the edit: refused.
        let seen = sha(&root, "src/f1.ts");
        fs::write(root.join("src/f1.ts"), "someone else was here\n").unwrap();
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "replace", "path": "src/f1.ts", "old": "v1 = 0", "new": "v1 = 5", "hash": seen }])
            )),
            Some(RefusalReason::Stale)
        );
        // A whole-file write over a file the caller never read.
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "write", "path": "src/f2.ts", "content": "clobber\n" }])
            )),
            Some(RefusalReason::Stale)
        );
        assert_eq!(file(&root, "src/f2.ts"), "export const v2 = 0;\n");
        // An exact-string replace must match exactly once.
        let none = ed(
            &root,
            json!([{ "op": "replace", "path": "src/f2.ts", "hash": sha(&root, "src/f2.ts"), "old": "nowhere", "new": "x" }]),
        );
        let none_hash = sha(&root, "src/f2.ts");
        assert_eq!(
            refusal(&none),
            json!({ "index": 0, "path": "src/f2.ts", "reason": "no-match", "currentHash": none_hash })
        );
        fs::write(root.join("src/twice.ts"), "a\na\n").unwrap();
        let hash = sha(&root, "src/twice.ts");
        let twice = refusal(&ed(
            &root,
            json!([{ "op": "replace", "path": "src/twice.ts", "hash": hash, "old": "a", "new": "b" }]),
        ));
        assert_eq!(twice["reason"], "many-matches");
        assert_eq!(twice["matches"], 2);
        assert!(ed(&root, json!([{ "op": "replace", "path": "src/twice.ts", "hash": sha(&root, "src/twice.ts"), "old": "a", "new": "b", "all": true }])).ok);
        assert_eq!(file(&root, "src/twice.ts"), "b\nb\n");
        assert!(ed(&root, json!([{ "op": "replace", "path": "src/f2.ts", "hash": sha(&root, "src/f2.ts"), "old": "v2 = 0", "new": "v2 = $& $1 7" }])).ok);
        assert_eq!(
            file(&root, "src/f2.ts"),
            "export const v2 = $& $1 7;\n",
            "the replacement is text, not a pattern"
        );

        // All or none: the third operation fails, so the first two are not applied either.
        let before = (file(&root, "src/f3.ts"), file(&root, "src/f4.ts"));
        let mixed = ed(
            &root,
            json!([
                { "op": "replace", "path": "src/f3.ts", "hash": sha(&root, "src/f3.ts"), "old": "v3 = 0", "new": "v3 = 1" },
                { "op": "write", "path": "src/brand-new.ts", "content": "export {};\n" },
                { "op": "delete", "path": "src/f4.ts", "hash": "0000000000000000" },
            ]),
        );
        assert_eq!(mixed.refused.unwrap().index, 2);
        assert_eq!((file(&root, "src/f3.ts"), file(&root, "src/f4.ts")), before);
        assert!(!root.join("src/brand-new.ts").exists());
        let temps: Vec<_> = fs::read_dir(root.join("src"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".railway-edit-"))
            .collect();
        assert!(temps.is_empty(), "no temporary file is left behind");

        // Several files in one request; a later operation sees an earlier one's result.
        let many = ed(
            &root,
            json!([
                { "op": "write", "path": "src/made.ts", "content": "one\n" },
                { "op": "replace", "path": "src/made.ts", "old": "one", "new": "two" },
                { "op": "rename", "path": "src/f5.ts", "to": "src/renamed/f5.ts", "hash": sha(&root, "src/f5.ts") },
                { "op": "delete", "path": "src/f6.ts", "hash": sha(&root, "src/f6.ts") },
            ]),
        );
        assert_eq!(
            serde_json::to_value(many.hashes.unwrap()).unwrap(),
            json!({ "src/made.ts": hash_of(b"two\n"), "src/f5.ts": null, "src/renamed/f5.ts": hash_of(b"export const v5 = 0;\n"), "src/f6.ts": null })
        );
        assert_eq!(file(&root, "src/made.ts"), "two\n");
        assert!(!root.join("src/f5.ts").exists() && !root.join("src/f6.ts").exists());

        // CRLF line endings survive an edit elsewhere in the file.
        fs::write(root.join("src/crlf.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
        assert!(ed(&root, json!([{ "op": "replace", "path": "src/crlf.txt", "hash": sha(&root, "src/crlf.txt"), "old": "two", "new": "2" }])).ok);
        assert_eq!(file(&root, "src/crlf.txt"), "one\r\n2\r\nthree\r\n");
        // Modes: an executable stays executable through an edit and through a rename.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(root.join("src/run.sh"), "#!/bin/sh\necho one\n").unwrap();
            fs::set_permissions(root.join("src/run.sh"), fs::Permissions::from_mode(0o755))
                .unwrap();
            let h = sha(&root, "src/run.sh");
            assert!(ed(&root, json!([{ "op": "replace", "path": "src/run.sh", "hash": h, "old": "one", "new": "two" }, { "op": "rename", "path": "src/run.sh", "hash": h, "to": "src/go.sh" }])).ok);
            assert_eq!(
                fs::metadata(root.join("src/go.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        // A deleted file: "missing", with or without a hash.
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "replace", "path": "src/f6.ts", "hash": "abc", "old": "a", "new": "b" }])
            )),
            Some(RefusalReason::Missing)
        );
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "write", "path": "src/f6.ts", "content": "back\n", "hash": "1111111111111111" }])
            )),
            Some(RefusalReason::Missing)
        );
        // A rename onto a file that exists is refused; one that only changes the case is a rename.
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "rename", "path": "src/f7.ts", "hash": sha(&root, "src/f7.ts"), "to": "src/f8.ts" }])
            )),
            Some(RefusalReason::Exists)
        );
        assert!(ed(&root, json!([{ "op": "rename", "path": "src/f7.ts", "hash": sha(&root, "src/f7.ts"), "to": "src/F7.ts" }])).ok);
        let names: Vec<String> = fs::read_dir(root.join("src"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"F7.ts".to_string()) && !names.contains(&"f7.ts".to_string()));
        // Outside the workspace, by any spelling, through a symbolic link that leaves it, and never into .git.
        #[cfg(unix)]
        {
            let outside = root.parent().unwrap().join("outside.txt");
            fs::write(&outside, "not yours\n").unwrap();
            std::os::unix::fs::symlink(root.parent().unwrap(), root.join("up")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("src/link.txt")).unwrap();
            for path in [
                "../outside.txt",
                "/etc/passwd",
                "src/../../outside.txt",
                "up/outside.txt",
                "src/link.txt",
                ".git/config",
                "",
            ] {
                assert_eq!(
                    reason(&ed(
                        &root,
                        json!([{ "op": "write", "path": path, "content": "x" }])
                    )),
                    Some(RefusalReason::Outside),
                    "{path}"
                );
                assert!(
                    inside_path(path).is_none()
                        || path.starts_with("up/")
                        || path == "src/link.txt"
                );
            }
            assert_eq!(fs::read_to_string(&outside).unwrap(), "not yours\n");
        }
        // A binary file is not opened for an exact-string edit; a file over the cap is not either.
        fs::write(root.join("src/blob.bin"), [1u8, 2, 0, 3]).unwrap();
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "replace", "path": "src/blob.bin", "hash": sha(&root, "src/blob.bin"), "old": "\u{1}", "new": "x" }])
            )),
            Some(RefusalReason::Binary)
        );
        fs::write(root.join("src/huge.txt"), "a".repeat(READ_LIMIT * 16 + 1)).unwrap();
        assert_eq!(
            reason(&ed(
                &root,
                json!([{ "op": "replace", "path": "src/huge.txt", "hash": sha(&root, "src/huge.txt"), "old": "a", "new": "b" }])
            )),
            Some(RefusalReason::TooLarge)
        );
    }

    // A reader in a loop never sees half a file while edits land.
    #[test]
    fn a_reader_never_sees_half_a_file() {
        let (_tmp, root) = scratch();
        let path = root.join("src/big.txt");
        let body = |round: usize| format!("{round:06}\n").repeat(20_000);
        fs::write(&path, body(0)).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (stop, path) = (stop.clone(), path.clone());
            std::thread::spawn(move || {
                let (mut reads, mut torn) = (0, 0);
                while !stop.load(Ordering::Relaxed) {
                    let text = fs::read_to_string(&path).unwrap();
                    reads += 1;
                    let lines: Vec<&str> = text.split('\n').collect();
                    if lines.len() != 20_001
                        || lines[..20_000].iter().collect::<HashSet<_>>().len() != 1
                    {
                        torn += 1;
                    }
                }
                (reads, torn)
            })
        };
        let mut hash = hash_of(body(0).as_bytes());
        for round in 1..=200 {
            let result = ed(
                &root,
                json!([{ "op": "write", "path": "src/big.txt", "content": body(round), "hash": hash }]),
            );
            assert!(result.ok);
            hash = result.hashes.unwrap()["src/big.txt"].clone().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let (reads, torn) = reader.join().unwrap();
        assert!(reads > 0);
        assert_eq!(torn, 0, "every read was one whole version");
    }

    // Read gives the hash an edit is checked against (the whole file's, even for a range), and says why not
    // otherwise.
    #[test]
    fn read_gives_the_whole_files_hash() {
        let (_tmp, root) = scratch();
        fs::write(root.join("src/lines.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        fs::write(root.join("src/blob.bin"), [0u8, 1, 2]).unwrap();
        let got = serde_json::to_value(read_files(&root, json!([{ "path": "src/lines.txt" }, { "path": "src/lines.txt", "from": 2, "to": 3 }, { "path": "src/nope.txt" }, { "path": "src/blob.bin" }, { "path": "src" }, { "path": "../x" }]).as_array().unwrap())).unwrap();
        let whole_hash = hash_of(b"one\ntwo\nthree\nfour\n");
        assert_eq!(
            got[0],
            json!({ "path": "src/lines.txt", "content": "one\ntwo\nthree\nfour\n", "hash": whole_hash, "lines": { "from": 1, "to": 4, "total": 4 } })
        );
        assert_eq!(
            got[1],
            json!({ "path": "src/lines.txt", "content": "two\nthree", "hash": whole_hash, "lines": { "from": 2, "to": 3, "total": 4 } })
        );
        let errors: Vec<&str> = (2..6).map(|i| got[i]["error"].as_str().unwrap()).collect();
        assert_eq!(errors, ["missing", "binary", "directory", "outside"]);
        assert_eq!(got[3]["size"], json!(3));
        assert!(
            Regex::new("^[0-9a-f]{16}$")
                .unwrap()
                .is_match(&hash_of(b"x"))
        );
        assert!(ed(&root, json!([{ "op": "replace", "path": "src/lines.txt", "old": "two", "new": "2", "hash": whole_hash }])).ok);
        fs::create_dir_all(root.join("node_modules/dep")).unwrap();
        fs::write(root.join("node_modules/dep/index.js"), "x").unwrap();
        let files = workspace_files(&root);
        assert!(
            !files.iter().any(|p| p.starts_with("node_modules"))
                && files.contains(&"src/lines.txt".to_string())
        );
    }

    // /edit shows what it did: each write and replace comes back as the edited region. Each region is the file as it
    // now stands at those lines (the client numbers them); how
    // many lines around a change it shows is tuning.
    #[test]
    fn edit_shows_what_it_did() {
        let (_tmp, root) = scratch();
        let lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        fs::write(root.join("src/long.ts"), format!("{}\n", lines.join("\n"))).unwrap();
        // A replace in src/long.ts, against the file as it is when the request is made.
        let replace = |old: &str, new: &str| {
            let hash = sha(&root, "src/long.ts");
            json!({ "op": "replace", "path": "src/long.ts", "hash": hash, "old": old, "new": new })
        };
        let stands = |r: &AfterRegion| {
            let now = file(&root, &r.path);
            let lines: Vec<&str> = now.split('\n').collect();
            assert_eq!(
                lines[r.from as usize - 1..r.to as usize].join("\n"),
                r.text,
                "{r:?}"
            );
        };
        let one = ed(
            &root,
            json!([replace("line 15\n", "line fifteen\nand a new one\n")]),
        )
        .after
        .unwrap();
        assert!(one[0].from <= 15 && one[0].to >= 16, "{one:?}");
        assert!(one[0].text.contains("line fifteen\nand a new one"));
        stands(&one[0]);
        // At the file's edges, and two changes in one request: each region as the file stands after both.
        let edges = ed(
            &root,
            json!([replace("line 1\n", "first\n"), replace("line 30", "last")]),
        )
        .after
        .unwrap();
        assert_eq!((edges[0].from, edges[1].to), (1, 31));
        edges.iter().for_each(stands);
        let inserted = "first\ninserted a\ninserted b\n";
        let two = ed(
            &root,
            json!([replace("line 20", "twenty"), replace("first\n", inserted)]),
        )
        .after
        .unwrap();
        assert!(two[0].text.contains("twenty") && two[1].text.contains("inserted b"));
        two.iter().for_each(stands);
        // A long write is cut past AFTER_LINES, and says how much was left out.
        let content: String = (1..=100).map(|i| format!("n{i}\n")).collect();
        let big = ed(
            &root,
            json!([{ "op": "write", "path": "src/new.ts", "content": content }]),
        )
        .after
        .unwrap();
        assert_eq!(
            (big[0].from, big[0].to, big[0].cut),
            (1, AFTER_LINES as u32, Some(100 - AFTER_LINES as u32))
        );
        stands(&big[0]);
        // Nothing to show: a file written then deleted, and a refused edit.
        let gone = ed(
            &root,
            json!([{ "op": "write", "path": "src/tmp.ts", "content": "x\n" }, { "op": "delete", "path": "src/tmp.ts" }]),
        );
        assert_eq!((gone.ok, gone.after), (true, None));
        assert_eq!(ed(&root, json!([replace("not there", "y")])).after, None);
        // A deleted line shows the lines it joined.
        let cut = ed(&root, json!([replace("line 10\n", "")]));
        assert!(cut.ok);
        assert!(cut.after.unwrap()[0].text.contains("line 9\nline 11"));
    }

    // Every operation on a file that exists must carry the hash the caller read.
    #[test]
    fn edit_hash_required() {
        let (_tmp, root) = scratch();
        fs::write(
            root.join("src/imports.ts"),
            "import a\nexport const x = 1;\n",
        )
        .unwrap();
        let hash = sha(&root, "src/imports.ts");
        let blind = ed(
            &root,
            json!([{ "op": "replace", "path": "src/imports.ts", "old": "import a", "new": "import a\nimport b" }]),
        );
        let refused = blind.refused.clone().unwrap();
        assert_eq!(
            (
                blind.ok,
                refused.reason,
                refused.hash_required,
                refused.current_hash.is_some()
            ),
            (false, RefusalReason::Stale, Some(true), false)
        );
        assert!(
            !serde_json::to_value(&refused)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("currentHash")
        );
        assert_eq!(
            file(&root, "src/imports.ts"),
            "import a\nexport const x = 1;\n"
        );
        let once = ed(
            &root,
            json!([{ "op": "replace", "path": "src/imports.ts", "old": "import a", "new": "import a\nimport b", "hash": hash }]),
        );
        assert!(once.ok);
        let twice = ed(
            &root,
            json!([{ "op": "replace", "path": "src/imports.ts", "old": "import a", "new": "import a\nimport b", "hash": hash }]),
        );
        let mut value = serde_json::to_value(&twice).unwrap();
        let message = value["refused"]["message"].as_str().unwrap().to_string();
        value["refused"]["message"] = json!("");
        assert_eq!(
            value,
            json!({ "ok": false, "refused": { "index": 0, "path": "src/imports.ts", "reason": "stale", "message": "" } }),
            "and it is not told the hash: only a read gives one"
        );
        assert!(!Regex::new("[0-9a-f]{16}").unwrap().is_match(&message));
        assert_eq!(
            file(&root, "src/imports.ts"),
            "import a\nimport b\nexport const x = 1;\n"
        );
        let chained = ed(
            &root,
            json!([{ "op": "replace", "path": "src/imports.ts", "old": "import b", "new": "import c", "hash": once.hashes.unwrap()["src/imports.ts"] }]),
        );
        assert!(chained.ok);
        let now = chained.hashes.unwrap()["src/imports.ts"].clone().unwrap();
        assert_eq!(now, sha(&root, "src/imports.ts"));
        for operation in [
            json!({ "op": "rename", "path": "src/imports.ts", "to": "src/moved.ts" }),
            json!({ "op": "delete", "path": "src/imports.ts" }),
            json!({ "op": "write", "path": "src/imports.ts", "content": "gone\n" }),
        ] {
            let refused = ed(&root, json!([operation])).refused.unwrap();
            assert_eq!(
                (refused.reason, refused.hash_required, refused.current_hash),
                (RefusalReason::Stale, Some(true), None)
            );
        }
        let several = ed(
            &root,
            json!([{ "op": "replace", "path": "src/imports.ts", "old": "import a", "new": "import A", "hash": now }, { "op": "replace", "path": "src/imports.ts", "old": "import c", "new": "import C", "hash": now }, { "op": "rename", "path": "src/imports.ts", "to": "src/moved.ts", "hash": now }]),
        );
        assert!(several.ok);
        assert_eq!(
            file(&root, "src/moved.ts"),
            "import A\nimport C\nexport const x = 1;\n"
        );
        assert!(
            ed(
                &root,
                json!([{ "op": "write", "path": "src/fresh.ts", "content": "one\n" }])
            )
            .ok
        );
        let there = ed(
            &root,
            json!([{ "op": "write", "path": "src/fresh.ts", "content": "two\n" }]),
        );
        assert_eq!(
            (there.ok, there.refused.unwrap().hash_required),
            (false, Some(true))
        );
        assert_eq!(file(&root, "src/fresh.ts"), "one\n");
        assert!(ed(&root, json!([{ "op": "write", "path": "src/both.ts", "content": "a b\n" }, { "op": "replace", "path": "src/both.ts", "old": "b", "new": "c" }])).ok);
    }

    // Files that hold secrets by name are recognised, and committed templates are not.
    #[test]
    fn secret_files_by_name() {
        for path in [
            ".env",
            ".env.local",
            ".env.production",
            "apps/api/.env",
            "apps/api/.env.development.local",
            ".railway/local.env",
            "prod.env",
            ".envrc",
            "certs/server.pem",
            "certs/server.key",
            "id_rsa",
            "deploy/id_ed25519",
            ".netrc",
            ".pgpass",
            "gcp/service-account-prod.json",
            "credentials.json",
            "home/.aws/credentials",
            "keys/store.p12",
        ] {
            assert!(secret_file(path), "{path}");
        }
        for path in [
            ".env.example",
            "apps/api/.env.sample",
            ".env.template",
            "environment.ts",
            "src/env.ts",
            "src/keyboard.ts",
            "docs/keys.md",
            "package.json",
            "apps/api/src/index.ts",
        ] {
            assert!(!secret_file(path), "{path}");
        }
    }

    #[test]
    fn list_and_search() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("node_modules/x")).unwrap();
        fs::write(root.join("node_modules/x/i.js"), "export const v0 = 0;\n").unwrap();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/deep/a.md"), "hello\nworld\n").unwrap();
        let top = list_entries(&root, &json!({}));
        assert_eq!(
            top["entries"],
            json!([{ "path": ".gitignore", "type": "file", "size": 18 }, { "path": "src", "type": "directory" }])
        );
        let src = list_entries(&root, &json!({ "path": "src" }));
        let entries = src["entries"].as_array().unwrap();
        assert_eq!(
            entries[0],
            json!({ "path": "src/deep", "type": "directory" })
        );
        assert_eq!(entries.len(), 21);
        assert_eq!(
            list_entries(&root, &json!({ "path": "../" }))["entries"],
            json!([])
        );
        let md = list_entries(&root, &json!({ "glob": "**/*.md" }));
        assert_eq!(
            md["entries"],
            json!([{ "path": "src/deep/a.md", "type": "file", "size": 12 }])
        );
        assert_eq!(
            list_entries(&root, &json!({ "glob": "src/f1?.ts" }))["entries"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        assert!(glob_to_regexp("./src/**").is_match("src/a/b"));
        assert!(glob_to_regexp("src/**").is_match("src"));

        let found = search_files(&root, &json!({ "pattern": "v1[0-2] =", "context": 1 }));
        let matches = found["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 3);
        assert_eq!(
            matches[0],
            json!({ "path": "src/f10.ts", "line": 1, "text": "export const v10 = 0;", "before": [], "after": [""] })
        );
        let capped = search_files(&root, &json!({ "pattern": "export", "max": 2 }));
        assert_eq!(
            (
                capped["matches"].as_array().unwrap().len(),
                capped.get("truncated")
            ),
            (2, Some(&json!(true)))
        );
        let globbed = search_files(
            &root,
            &json!({ "pattern": "world", "globs": ["**/*.md"], "context": 5 }),
        );
        assert_eq!(
            globbed["matches"],
            json!([{ "path": "src/deep/a.md", "line": 2, "text": "world", "before": ["hello"], "after": [""] }])
        );
        let bad = search_files(&root, &json!({ "pattern": "(" }));
        assert!(
            bad["error"]
                .as_str()
                .unwrap()
                .starts_with("not a pattern: ")
        );
        assert_eq!(bad["matches"], json!([]));
        assert!(
            search_files(&root, &json!({ "pattern": "export const v0" }))["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["path"] != "node_modules/x/i.js")
        );
    }

    /// A host whose generation is the count of distinct workspace digests seen.
    pub(crate) struct TestHost {
        pub root: PathBuf,
        pub generation: AtomicU64,
        pub digest: std::sync::Mutex<String>,
    }

    impl TestHost {
        pub fn new(root: &Path) -> Self {
            let host = Self {
                root: root.to_path_buf(),
                generation: AtomicU64::new(0),
                digest: Default::default(),
            };
            host.count_now();
            host
        }
    }

    #[async_trait]
    impl FilesHost for TestHost {
        fn root(&self) -> &Path {
            &self.root
        }
        fn where_(&self) -> Value {
            json!({ "branch": "", "generation": self.generation.load(Ordering::SeqCst), "applied": self.generation.load(Ordering::SeqCst) })
        }
        async fn flush(&self) -> u64 {
            self.count_now()
        }
        async fn count(&self) -> u64 {
            self.count_now()
        }
    }

    impl TestHost {
        pub fn count_now(&self) -> u64 {
            let mut hasher = Sha256::new();
            for path in workspace_files(&self.root) {
                hasher.update(path.as_bytes());
                hasher.update(fs::read(self.root.join(&path)).unwrap_or_default());
            }
            let now = format!("{:x}", hasher.finalize());
            let mut digest = self.digest.lock().unwrap();
            if *digest != now {
                *digest = now;
                self.generation.fetch_add(1, Ordering::SeqCst);
            }
            self.generation.load(Ordering::SeqCst)
        }
    }

    /// An /edit that waits says `where` as it is after the wait, so an edit that
    /// went live says its generation is live (not "building", as it was when the write ended).
    #[tokio::test]
    async fn an_edit_that_waits_says_where_after_its_wait() {
        struct LiveHost {
            inner: TestHost,
            applied: AtomicU64,
        }
        #[async_trait]
        impl FilesHost for LiveHost {
            fn root(&self) -> &Path {
                self.inner.root()
            }
            fn where_(&self) -> Value {
                json!({ "generation": self.inner.generation.load(Ordering::SeqCst), "applied": self.applied.load(Ordering::SeqCst) })
            }
            async fn flush(&self) -> u64 {
                self.inner.count_now()
            }
            async fn count(&self) -> u64 {
                self.inner.count_now()
            }
            async fn edit_live(&self, generation: u64, _bound_ms: u64) -> Map<String, Value> {
                self.applied.store(generation, Ordering::SeqCst);
                let mut said = Map::new();
                said.insert(
                    "lastLive".into(),
                    json!({ "generation": generation, "kind": "sync" }),
                );
                said
            }
        }
        let (_tmp, root) = scratch();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        let host = LiveHost {
            inner: TestHost::new(&root),
            applied: AtomicU64::new(1),
        };
        let body = json!({ "operations": [{ "op": "write", "path": "b.txt", "content": "two\n" }], "wait": true });
        let reply = edit_with(&host, &body).await.unwrap();
        let said = reply.body;
        assert_eq!(said["ok"], json!(true), "{said}");
        assert_eq!(said["generation"], said["where"]["applied"], "{said}");
        assert_eq!(
            said["where"]["generation"], said["where"]["applied"],
            "{said}"
        );
        assert_eq!(said["lastLive"]["generation"], said["generation"]);
    }

    // An edit is one generation, returned in its reply.
    #[tokio::test]
    async fn an_edit_is_one_generation() {
        let (_tmp, root) = scratch();
        let host = TestHost::new(&root);
        let before = host.generation.load(Ordering::SeqCst);
        let reply = edit_with(
            &host,
            &json!({ "operations": [{ "op": "write", "path": "src/new.ts", "content": "x\n" }] }),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body["generation"], json!(before + 1));
        assert_eq!(reply.body["ok"], json!(true));
        assert_eq!(reply.body["rebuilds"], json!([]));
        let refused = edit_with(
            &host,
            &json!({ "operations": [{ "op": "write", "path": "src/new.ts", "content": "y\n" }] }),
        )
        .await
        .unwrap();
        assert_eq!(
            (refused.body["ok"].clone(), refused.body.get("generation")),
            (json!(false), None)
        );
        // A bad operation is refused at its index, not dropped.
        let bad = edit_with(&host, &json!({ "operations": [{ "op": "write", "path": "src/a.ts", "content": "a" }, { "op": "write", "path": "src/b.ts", "content": 7 }, "nonsense"] })).await.unwrap();
        assert_eq!(
            (
                bad.body["refused"]["index"].clone(),
                bad.body["refused"]["reason"].clone()
            ),
            (json!(1), json!("invalid"))
        );
        assert!(!root.join("src/a.ts").exists());
        let read = read_with(&host, &json!({ "files": [{ "path": "src/new.ts" }] }))
            .await
            .unwrap();
        assert_eq!(read.body["files"][0]["content"], json!("x\n"));
        assert!(read.body["where"].is_object());
    }
}

#[cfg(all(test, unix))]
mod safety_tests {
    use super::*;

    // A file of the project that is a symbolic link to one outside it is never read by /search.
    #[test]
    fn search_never_reads_through_a_link_that_leaves_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(base.join("id_key"), "secret-key-material\n").unwrap();
        std::os::unix::fs::symlink(base.join("id_key"), root.join("notes.txt")).unwrap();
        fs::write(root.join("own.txt"), "secret-key-material is a phrase\n").unwrap();
        let found = search_files(&root, &json!({ "pattern": "secret-key-material" }));
        let paths: Vec<&str> = found["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert_eq!(paths, ["own.txt"]);
    }

    // A FIFO in the workspace holds neither /read nor /search (each used to block for ever on it).
    #[test]
    fn a_fifo_in_the_workspace_holds_no_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("pipe"))
            .status()
            .unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let read = read_files(&root, &[json!({ "path": "pipe" })]);
            let found = search_files(&root, &json!({ "pattern": "hello" }));
            let _ = tx.send((serde_json::to_value(read).unwrap(), found));
        });
        let (read, found) = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("neither /read nor /search waits on a FIFO");
        assert_eq!(read[0]["error"], json!("missing"), "{read}");
        assert_eq!(found["matches"][0]["path"], json!("a.txt"));
    }

    // /edit writes no repository's .git (any depth, any case) and not the engine's own state.
    #[test]
    fn an_edit_never_writes_git_or_the_engines_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for path in [
            ".GIT/hooks/pre-commit",
            "sub/.git/hooks/pre-commit",
            ".railway/local/applied-up.json",
        ] {
            let said = apply_edit(
                &root,
                &[json!({ "op": "write", "path": path, "content": "x" })],
            )
            .unwrap();
            assert_eq!(
                said.refused.map(|r| r.reason),
                Some(RefusalReason::Outside),
                "{path}"
            );
            assert!(!root.join(path).exists(), "{path}");
        }
    }
}
