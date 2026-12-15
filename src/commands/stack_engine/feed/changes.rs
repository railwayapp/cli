//! The changes document: what the working tree changed against the commit it is compared with, per service, with
//! no secret and nothing git ignores.
//!
//! The documents are written by feed.rs `write_changes`: in full under `router/full/` (0600), its public summary in
//! the site (0644). [`refresh_changes_soon`] runs the work on a blocking thread, one at a time; a call while one runs
//! makes one more when it ends.
//!
//! Files this area reads (records, documents, logs, Docker's and git's output) are optional: one that is absent, cannot
//! be read or does not parse is read as none (`.ok()`), and what is said is what could be read.

use super::super::base::lock::LockAnyway;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::super::base::file::read_json;
use super::super::base::js::{len16, slice16};
use super::super::base::pattern::compile;
use super::{
    CHANGES_FILE, FULL_CHANGES_FILE, iso, now_ms, quiet_under_seal, write_atomic_if_changed,
};
use crate::commands::stack_engine::types::{LocalPlan, ServiceKind};

/// What the last `up` kept for a later refresh (never the secrets).
pub const CHANGES_INPUTS_FILE: &str = "changes-inputs.json";

/// `SECRET_PATH`: a changed file whose path looks like it holds a secret is listed without its content.
static SECRET_PATH: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?i)(^|/)(\.env(\..+)?|local\.env|\.npmrc|\.netrc|id_(rsa|ed25519|ecdsa)|[^/]*\.(pem|key|p12|pfx|keystore)|credentials[^/]*\.json|secrets?\.[^/]+)$",
    )
});

/// `CHANGES_LIMITS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub files: usize,
    pub file_bytes: usize,
    pub total_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 300,
            file_bytes: 96 * 1024,
            total_bytes: 768 * 1024,
        }
    }
}

/// One service as the document attributes paths to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceDir {
    pub name: String,
    /// Its source directory, absolute or relative to the root.
    pub dir: Option<String>,
    pub function: bool,
}

/// The changes document: what the working tree changed against the commit it is compared with. In full under
/// `router/full/` (with each file's diff); its public summary has no path, diff or subject.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangesDoc {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<Base>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<Head>,
    #[serde(default)]
    pub files: Vec<FileChange>,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub capped: bool,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub services: Vec<ServiceCount>,
    #[serde(default)]
    pub config: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

/// The commit the tree is compared with.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Base {
    #[serde(rename = "ref", default)]
    pub reference: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_files: Option<u64>,
}

/// The commit the workspace is at.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Head {
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub tree: String,
    #[serde(default)]
    pub subject: String,
}

/// One changed file, its diff withheld when it looks like a secret's, is too large or is past the budget.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_path: Option<String>,
    pub status: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

/// One service's share of the change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceCount {
    pub name: String,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
}

/// What was committed apart from what was not.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Work {
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub start: WorkStart,
    #[serde(default)]
    pub ahead: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_files: Option<Vec<String>>,
    #[serde(default)]
    pub committed_file_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_files: Option<Vec<String>>,
    #[serde(default)]
    pub uncommitted_file_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed: Option<bool>,
}

impl Work {
    /// Without its path lists: what the public summary and the state feed's `changes` block carry.
    pub fn counts(&self) -> Self {
        Work {
            committed_files: None,
            uncommitted_files: None,
            ..self.clone()
        }
    }
}

/// Where the work is counted from: the seed, the branch's first commit here, or HEAD.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkStart {
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub from: String,
}

/// What `changes-inputs.json` keeps of a project for a later refresh (never the secrets).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeptInputs {
    pub root: String,
    pub services: Vec<KeptService>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
}

/// One service as kept: its name, its source directory, and whether it is a function.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeptService {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub function: bool,
}

/// What the changes document is made from.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub root: String,
    pub services: Vec<ServiceDir>,
    pub config_file: Option<String>,
    pub base: Option<String>,
    pub secrets: Vec<String>,
    pub limits: Limits,
    pub now_ms: Option<i64>,
}

impl Inputs {
    /// What `changes-inputs.json` keeps.
    pub fn kept(&self) -> KeptInputs {
        KeptInputs {
            root: self.root.clone(),
            services: self
                .services
                .iter()
                .map(|s| KeptService {
                    name: s.name.clone(),
                    dir: s.dir.clone(),
                    function: s.function,
                })
                .collect(),
            config_file: self.config_file.clone(),
        }
    }

    /// Read back from `changes-inputs.json`; `None` when it does not say a root.
    pub fn from_kept(kept: KeptInputs) -> Option<Self> {
        if kept.root.is_empty() {
            return None;
        }
        Some(Self {
            root: kept.root,
            services: kept
                .services
                .into_iter()
                .map(|s| ServiceDir {
                    name: s.name,
                    dir: s.dir,
                    function: s.function,
                })
                .collect(),
            config_file: kept.config_file,
            ..Default::default()
        })
    }
}

/// `a` against `b` by UTF-16 code units (the order the documents' readers sort in).
fn cmp16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `basename`.
fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

/// `to` as a path relative to `from`, both absolute.
fn relative(from: &str, to: &str) -> String {
    let parts = |p: &str| {
        p.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let (a, b) = (parts(from), parts(to));
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: Vec<String> = std::iter::repeat_n("..".to_string(), a.len() - common).collect();
    out.extend(b.iter().skip(common).cloned());
    out.join("/")
}

/// Which services a path (relative to the project root) belongs to.
pub fn services_of_path(path: &str, services: &[ServiceDir]) -> Vec<String> {
    static LEADING: LazyLock<Regex> = LazyLock::new(|| compile(r"^\./+"));
    static TRAILING: LazyLock<Regex> = LazyLock::new(|| compile(r"/+$"));
    static FUNCTIONS: LazyLock<Regex> = LazyLock::new(|| compile(r"(^|/)\.railway/functions/"));
    static EXTENSION: LazyLock<Regex> = LazyLock::new(|| compile(r"\.[^.]+$"));
    let mut owners = Vec::new();
    for service in services {
        let dir = service
            .dir
            .as_ref()
            .map(|d| TRAILING.replace(&LEADING.replace(d, ""), "").into_owned());
        if let Some(dir) = dir.filter(|d| !d.is_empty() && d != ".")
            && (path == dir || path.starts_with(&format!("{dir}/")))
        {
            owners.push(service.name.clone());
            continue;
        }
        if service.function
            && FUNCTIONS.is_match(path)
            && EXTENSION.replace(&basename(path), "") == service.name
        {
            owners.push(service.name.clone());
        }
    }
    owners
}

/// `base.commitsSince`: the commits made since the machine was started (`seed..HEAD`), not
/// counting the one that carried the checkout's uncommitted work in at the seed.
fn commits_since(root: &str, seed: &str) -> u64 {
    let (_, out) = git(root, &["log", "--format=%s", &format!("{seed}..HEAD")]);
    let subjects: Vec<&str> = out.lines().collect();
    let carried = subjects
        .last()
        .is_some_and(|s| crate::commands::stack_engine::git::carried_at_seed(s));
    (subjects.len() - usize::from(carried)) as u64
}

fn uncommitted_files(root: &str) -> u64 {
    let (_, out) = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    porcelain_paths(&out).len() as u64
}

/// `git` in `root` with quoted paths off, no optional locks and the C locale; `true` on a zero exit, and its output.
/// Started as every git of the engine is: from a cleared environment (`base::launch`, keeping what git reads the
/// person's config from), with the neutral settings (`base::git_safe::GIT_NEUTRAL`) and no prompt.
fn git(root: &str, args: &[&str]) -> (bool, String) {
    let out = super::super::base::launch::std_command("git", &["XDG_CONFIG_HOME"], &[])
        .arg("-C")
        .arg(root)
        .args(super::super::base::git_safe::GIT_NEUTRAL)
        .args(["-c", "core.quotepath=off"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(out) => (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ),
        Err(_) => (false, String::new()),
    }
}

/// A file git does not track has no diff to ask for: it is all additions (`untrackedPatch`).
fn untracked_patch(root: &str, path: &str) -> std::io::Result<String> {
    let bytes = std::fs::read(Path::new(root).join(path))?;
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        return Ok(format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n"
        ));
    }
    let body = text.strip_suffix('\n').unwrap_or(&text);
    let lines: Vec<&str> = body.split('\n').collect();
    let added = lines
        .iter()
        .map(|l| format!("+{l}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tail = if text.ends_with('\n') {
        ""
    } else {
        "\\ No newline at end of file\n"
    };
    Ok(format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n{added}\n{tail}",
        lines.len()
    ))
}

#[derive(Debug, Clone)]
struct Changed {
    path: String,
    prev_path: Option<String>,
    status: &'static str,
    additions: u64,
    deletions: u64,
    binary: bool,
    services: Vec<String>,
    patch: Option<String>,
    withheld: Option<&'static str>,
}

impl Changed {
    fn said(&self) -> FileChange {
        FileChange {
            path: self.path.clone(),
            prev_path: self.prev_path.clone(),
            status: self.status.to_string(),
            additions: self.additions,
            deletions: self.deletions,
            binary: self.binary,
            services: self.services.clone(),
            withheld: self.withheld.map(str::to_string),
            patch: self.patch.clone(),
        }
    }
}

/// The working tree under `root` against its git HEAD, or against `inputs.base` when the repository holds that commit.
/// Never fails: what cannot be compared is said in `reason`.
pub fn changes_of(inputs: &Inputs) -> ChangesDoc {
    let root = inputs.root.as_str();
    let generated = iso(inputs.now_ms.unwrap_or_else(now_ms));
    let empty = |reason: &str| unavailable(&generated, root, reason);
    if !git(root, &["rev-parse", "--is-inside-work-tree"]).0 {
        return empty(
            "This project is not a git checkout, so there is no commit to compare the working tree against.",
        );
    }
    let against = compared_with(root, inputs.base.as_deref());
    let (ok, head) = git(root, &["log", "-1", "--format=%H%x00%s%x00%cI", &against]);
    if !ok {
        return empty(
            "This checkout has no commit yet, so there is nothing to compare the working tree against.",
        );
    }
    let rel = |path: &str| {
        if path.starts_with('/') {
            relative(root, path)
        } else {
            path.to_string()
        }
    };
    let services: Vec<ServiceDir> = inputs
        .services
        .iter()
        .map(|s| ServiceDir {
            dir: s.dir.as_deref().map(rel),
            ..s.clone()
        })
        .collect();
    let config_file = inputs.config_file.as_deref().map(rel);

    let kinds = tracked_kinds(root, &against);
    let mut files = tracked_changes(root, &against, &kinds, &services);
    files.extend(untracked_changes(root, &services));
    files.sort_by(|a, b| cmp16(&a.path, &b.path));

    let total_files = files.len();
    let listed_count = total_files.min(inputs.limits.files);
    let listed = files.get_mut(..listed_count).unwrap_or_default();
    if let Err(error) = attach_patches(
        root,
        &against,
        &kinds,
        &inputs.secrets,
        inputs.limits,
        listed,
    ) {
        return empty(&format!(
            "The working tree could not be compared with git: {error}"
        ));
    }

    let base = base_of(root, &against, &head);
    let head = head_of(root);
    let work = work_of(root, inputs.base.as_deref().filter(|_| against != "HEAD"));
    let additions: u64 = files.iter().map(|f| f.additions).sum();
    let deletions: u64 = files.iter().map(|f| f.deletions).sum();
    let config = config_file
        .as_ref()
        .is_some_and(|c| files.iter().any(|f| &f.path == c));
    ChangesDoc {
        version: 1,
        kind: super::CHANGES_KIND.into(),
        generated_at: Some(generated),
        available: true,
        root: basename(root),
        base: Some(base),
        head: Some(head),
        files: files.iter().take(listed_count).map(Changed::said).collect(),
        total_files: total_files as u64,
        capped: total_files > listed_count,
        additions,
        deletions,
        services: per_service(&files),
        config,
        work: Some(work),
        ..ChangesDoc::default()
    }
}

/// The document when the tree cannot be compared, saying why.
fn unavailable(generated: &str, root: &str, reason: &str) -> ChangesDoc {
    ChangesDoc {
        version: 1,
        kind: super::CHANGES_KIND.into(),
        generated_at: Some(generated.to_string()),
        available: false,
        reason: Some(reason.to_string()),
        root: basename(root),
        ..ChangesDoc::default()
    }
}

/// The commit the tree is compared with: `base` when it names a commit the repository holds, else `HEAD`.
fn compared_with(root: &str, base: Option<&str>) -> String {
    static COMMIT: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^[0-9a-f]{7,64}$"));
    match base {
        Some(base)
            if COMMIT.is_match(base)
                && git(root, &["cat-file", "-e", &format!("{base}^{{commit}}")]).0 =>
        {
            base.to_string()
        }
        _ => "HEAD".to_string(),
    }
}

/// One tracked path's change as `git diff --name-status` says it: path, status, and the path it was renamed from.
type Kind = (String, &'static str, Option<String>);

/// Tracked files that differ from `against` (staged or not), renames followed.
fn tracked_kinds(root: &str, against: &str) -> Vec<Kind> {
    let status_out = git(
        root,
        &[
            "diff",
            against,
            "--relative",
            "-M",
            "--name-status",
            "-z",
            "--",
            ".",
        ],
    )
    .1;
    let status: Vec<&str> = status_out.split('\0').collect();
    let mut kinds: Vec<Kind> = Vec::new();
    let mut index = 0;
    while let Some(&letter) = status.get(index).filter(|_| index + 1 < status.len()) {
        if letter.starts_with('R') || letter.starts_with('C') {
            let from = status.get(index + 1).copied().unwrap_or("");
            let to = status.get(index + 2).copied().unwrap_or("");
            index += 2;
            if letter.starts_with('R') {
                kinds.push((to.to_string(), "renamed", Some(from.to_string())));
            } else {
                kinds.push((to.to_string(), "added", None));
            }
        } else {
            let path = status.get(index + 1).copied().unwrap_or("");
            index += 1;
            let kind = match letter {
                "A" => "added",
                "D" => "deleted",
                _ => "modified",
            };
            kinds.push((path.to_string(), kind, None));
        }
        index += 1;
    }
    kinds
}

/// The tracked files' line counts (`git diff --numstat`), each with its status from `kinds`.
fn tracked_changes(
    root: &str,
    against: &str,
    kinds: &[Kind],
    services: &[ServiceDir],
) -> Vec<Changed> {
    static NUMSTAT: LazyLock<Regex> = LazyLock::new(|| compile(r"(?s)^(-|\d+)\t(-|\d+)\t(.*)$"));
    let kind_of = |path: &str| {
        kinds
            .iter()
            .rev()
            .find(|(p, _, _)| p == path)
            .map(|(_, s, prev)| (*s, prev.clone()))
    };
    let numstat_out = git(
        root,
        &[
            "diff",
            against,
            "--relative",
            "-M",
            "--numstat",
            "-z",
            "--",
            ".",
        ],
    )
    .1;
    let numstat: Vec<&str> = numstat_out.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while let Some(&line) = numstat.get(index) {
        if let Some(found) = NUMSTAT.captures(line) {
            let group = |n: usize| found.get(n).map_or("", |m| m.as_str());
            let mut path = group(3).to_string();
            if path.is_empty() {
                index += 2;
                path = numstat.get(index).copied().unwrap_or("").to_string();
            }
            let (status, prev_path) = kind_of(&path).unwrap_or(("modified", None));
            let number = |text: &str| text.parse::<u64>().unwrap_or(0);
            files.push(Changed {
                services: services_of_path(&path, services),
                path,
                prev_path,
                status,
                additions: number(group(1)),
                deletions: number(group(2)),
                binary: group(1) == "-",
                patch: None,
                withheld: None,
            });
        }
        index += 1;
    }
    files
}

/// New files git does not track yet, minus whatever .gitignore leaves out.
fn untracked_changes(root: &str, services: &[ServiceDir]) -> Vec<Changed> {
    let others = git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )
    .1;
    let mut files = Vec::new();
    for path in others.split('\0').filter(|p| !p.is_empty()) {
        let full = Path::new(root).join(path);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mut additions = 0u64;
        let binary = if meta.len() > 4 * 1024 * 1024 {
            true
        } else {
            let Ok(content) = std::fs::read(&full) else {
                continue;
            };
            let binary = content.iter().take(8000).any(|b| *b == 0);
            if !binary && !content.is_empty() {
                let text = String::from_utf8_lossy(&content);
                additions = text.strip_suffix('\n').unwrap_or(&text).split('\n').count() as u64;
            }
            binary
        };
        files.push(Changed {
            path: path.to_string(),
            prev_path: None,
            status: "added",
            additions,
            deletions: 0,
            binary,
            services: services_of_path(path, services),
            patch: None,
            withheld: None,
        });
    }
    files
}

/// Each listed text file's diff, secrets blanked, within the limits; a file whose path looks like a secret's, too
/// large, or past the budget is withheld and says why. Fails only when an untracked file cannot be read.
fn attach_patches(
    root: &str,
    against: &str,
    kinds: &[Kind],
    secrets: &[String],
    limits: Limits,
    files: &mut [Changed],
) -> std::io::Result<()> {
    let mut secrets: Vec<&String> = secrets.iter().filter(|s| len16(s) >= 4).collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(len16(s)));
    let mut budget = limits.total_bytes;
    for file in files.iter_mut() {
        if file.binary {
            continue;
        }
        if SECRET_PATH.is_match(&file.path)
            || file
                .prev_path
                .as_deref()
                .is_some_and(|p| SECRET_PATH.is_match(p))
        {
            file.withheld = Some("secret");
            continue;
        }
        let tracked = kinds.iter().any(|(p, _, _)| p == &file.path);
        let mut patch = if tracked {
            let mut args = vec![
                "diff",
                against,
                "--relative",
                "-M",
                "--no-color",
                "--no-ext-diff",
                "--unified=3",
                "--",
                file.path.as_str(),
            ];
            if let Some(prev) = &file.prev_path {
                args.push(prev.as_str());
            }
            git(root, &args).1
        } else {
            untracked_patch(root, &file.path)?
        };
        for secret in &secrets {
            patch = patch.replace(secret.as_str(), "•••");
        }
        let bytes = patch.len();
        if bytes > limits.file_bytes {
            file.withheld = Some("large");
        } else if bytes > budget {
            file.withheld = Some("budget");
        } else if !patch.is_empty() {
            file.patch = Some(patch);
            budget -= bytes;
        }
    }
    Ok(())
}

/// Per service, in the order first seen, then by name: `[{ name, files, additions, deletions }]`.
fn per_service(files: &[Changed]) -> Vec<ServiceCount> {
    let mut per_service: Vec<ServiceCount> = Vec::new();
    for file in files {
        for name in &file.services {
            match per_service.iter_mut().find(|s| &s.name == name) {
                Some(entry) => {
                    entry.files += 1;
                    entry.additions += file.additions;
                    entry.deletions += file.deletions;
                }
                None => per_service.push(ServiceCount {
                    name: name.clone(),
                    files: 1,
                    additions: file.additions,
                    deletions: file.deletions,
                }),
            }
        }
    }
    per_service.sort_by(|a, b| cmp16(&a.name, &b.name));
    per_service
}

/// The `base` block: the commit compared with (`head` is `git log`'s `%H\0%s\0%cI` of it), its branch and age, and
/// the work counted since.
fn base_of(root: &str, against: &str, head: &str) -> Base {
    let mut parts = head.trim().split('\0');
    let (commit, subject, committed_at) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    let branch = git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .1
        .trim()
        .to_string();
    Base {
        reference: if against == "HEAD" { "HEAD" } else { "seed" }.into(),
        commit: commit.to_string(),
        subject: slice16(subject, 200).to_string(),
        branch: Some(branch).filter(|b| !b.is_empty()),
        committed_at: Some(committed_at.to_string()).filter(|c| !c.is_empty()),
        commits_since: (against != "HEAD").then(|| commits_since(root, against)),
        uncommitted_files: Some(uncommitted_files(root)),
    }
}

/// `head`: the commit the workspace is at (a clone's code against its base's, read from the feed).
fn head_of(root: &str) -> Head {
    let (_, at) = git(root, &["log", "-1", "--format=%H%x00%T%x00%s", "HEAD"]);
    let mut at = at.trim().split('\0');
    Head {
        commit: at.next().unwrap_or("").to_string(),
        tree: at.next().unwrap_or("").to_string(),
        subject: slice16(at.next().unwrap_or(""), 200).to_string(),
    }
}

/// At most this many paths in each of `work.committedFiles` and `work.uncommittedFiles` (the counts are whole).
pub const WORK_PATHS: usize = 300;

/// `work`: what was committed apart from what was not, so a reader can say "1 commit, nothing uncommitted" after the
/// agent commits. Paths are from the repository's top. Nothing here asks the network: `pushed` is read from this
/// repository's own remote-tracking ref of the branch (as of its last fetch or push) and is absent when the branch has
/// none.
///
/// `{ head, start: { commit, from }, ahead, committedFiles: [path], committedFileCount, uncommittedFiles: [path],
///    uncommittedFileCount, upstream?, pushed? }`. `start.from`: "seed" (the commit the machine's workspace was
/// seeded from), "branch" (the commit this branch was at when it was made or cloned here: the oldest entry of its
/// reflog), or "head" (neither is known: the work is counted from HEAD).
fn work_of(root: &str, seed: Option<&str>) -> Work {
    let head = git(root, &["rev-parse", "HEAD"]).1.trim().to_string();
    let branch = git(root, &["symbolic-ref", "--quiet", "HEAD"])
        .1
        .trim()
        .to_string();
    let first_of_branch = || {
        let refname = if branch.is_empty() {
            "HEAD"
        } else {
            branch.as_str()
        };
        git(root, &["reflog", "show", "--format=%H", refname])
            .1
            .lines()
            .rev()
            .map(str::trim)
            .find(|c| !c.is_empty())
            .map(str::to_string)
            // Only a start HEAD still descends from: a reset below it says nothing of where the work began.
            .filter(|c| git(root, &["merge-base", "--is-ancestor", c, "HEAD"]).0)
    };
    let (start, from) = match seed {
        Some(seed) => (seed.to_string(), "seed"),
        None => match first_of_branch() {
            Some(first) => (first, "branch"),
            None => (head.clone(), "head"),
        },
    };
    let ahead = if from == "seed" {
        commits_since(root, &start)
    } else {
        git(root, &["rev-list", "--count", &format!("{start}..HEAD")])
            .1
            .trim()
            .parse()
            .unwrap_or(0)
    };
    let committed: Vec<String> = git(
        root,
        &["diff", "--name-only", "-z", "--no-renames", &start, "HEAD"],
    )
    .1
    .split('\0')
    .filter(|p| !p.is_empty())
    .map(str::to_string)
    .collect();
    let uncommitted = uncommitted_paths(root);
    let listed =
        |paths: &[String]| Some(paths.iter().take(WORK_PATHS).cloned().collect::<Vec<_>>());
    let mut out = Work {
        head: head.clone(),
        start: WorkStart {
            commit: start.clone(),
            from: from.into(),
        },
        ahead,
        committed_files: listed(&committed),
        committed_file_count: committed.len() as u64,
        uncommitted_files: listed(&uncommitted),
        uncommitted_file_count: uncommitted.len() as u64,
        upstream: None,
        pushed: None,
    };
    let (has_upstream, upstream) = git(
        root,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    );
    let upstream = upstream.trim();
    if has_upstream && !upstream.is_empty() {
        out.upstream = Some(upstream.to_string());
        out.pushed = Some(
            git(
                root,
                &["merge-base", "--is-ancestor", "HEAD", "@{upstream}"],
            )
            .0,
        );
    }
    out
}

/// The paths `git status` lists (untracked included), a rename by its new path.
fn uncommitted_paths(root: &str) -> Vec<String> {
    let (_, out) = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    porcelain_paths(&out)
}

/// The paths of `git status --porcelain=v1 -z` output: each entry is `XY path`, and a rename or copy is followed by its
/// old path, which is skipped. An entry too short or cut mid-character to read is left out.
fn porcelain_paths(out: &str) -> Vec<String> {
    let mut fields = out.split('\0');
    let mut paths = Vec::new();
    while let Some(field) = fields.next() {
        let (Some(code), Some(path)) = (field.get(..2), field.get(3..)) else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        paths.push(path.to_string());
        if code.contains('R') || code.contains('C') {
            fields.next();
        }
    }
    paths
}

/// The Railway file the plan's root is evaluated from.
fn config_file_of(root: &str) -> Option<String> {
    crate::commands::stack_engine::planlocal::find_config_file(Path::new(root))
        .ok()
        .map(|file| file.to_string_lossy().into_owned())
}

/// Each code service's source directory (not a clone's) and whether it is a function.
pub fn changes_inputs(plan: &LocalPlan, secrets: Vec<String>) -> Inputs {
    Inputs {
        root: plan.root.clone(),
        services: plan
            .services
            .iter()
            .map(|s| ServiceDir {
                name: s.name.clone(),
                dir: s
                    .build
                    .as_ref()
                    .filter(|b| b.clone.is_none())
                    .map(|b| b.context.clone()),
                function: s.kind == ServiceKind::Function,
            })
            .collect(),
        config_file: config_file_of(&plan.root),
        secrets,
        ..Default::default()
    }
}

/// The commit a machine's workspace was seeded from (`<--records-dir>/seed.json`); `None` without the flag.
pub fn seed_head(_root: &str) -> Option<String> {
    let file = crate::commands::stack_engine::names::record(
        crate::commands::stack_engine::names::SEED_RECORD,
    )?;
    #[derive(Deserialize)]
    struct Seed {
        #[serde(default)]
        head: Option<String>,
    }
    let seed: Seed = read_json(&file)?;
    seed.head.filter(|h| !h.is_empty())
}

/// `writeChanges(stateDir, doc)`: the full document (0600) and its public summary (0644).
pub fn write_changes_doc(state_dir: &Path, doc: &ChangesDoc) {
    if !super::is_changes_kind(Some(&doc.kind)) {
        return;
    }
    let (Ok(full), Ok(public)) = (
        serde_json::to_string(doc),
        serde_json::to_string(&super::public_changes(doc)),
    ) else {
        return;
    };
    super::write_doc(
        &state_dir.join(FULL_CHANGES_FILE),
        format!("{full}\n"),
        0o600,
    );
    super::write_doc(&state_dir.join(CHANGES_FILE), format!("{public}\n"), 0o644);
}

/// The document for a project whose working tree is here, compared with the commit a machine's workspace was seeded
/// from when there is one; what it was made from (never the secrets) is kept for [`refresh_changes`]. Nothing outside a
/// git checkout. Never fails.
pub fn publish_changes(state_dir: &Path, plan: &LocalPlan, secrets: Vec<String>) {
    let mut inputs = changes_inputs(plan, secrets);
    if !git(&inputs.root, &["rev-parse", "--is-inside-work-tree"]).0 {
        return;
    }
    let Ok(kept) = serde_json::to_string(&inputs.kept()) else {
        return;
    };
    if write_atomic_if_changed(
        &state_dir.join(CHANGES_INPUTS_FILE),
        format!("{kept}\n"),
        0o600,
    )
    .is_err()
    {
        return;
    }
    inputs.base = seed_head(&inputs.root);
    write_changes_doc(state_dir, &changes_of(&inputs));
}

/// The document again from the repository as it is now, from what the last `up` kept and the feed's own secrets.
/// Nothing under a seal (asked before the work and again before the write), nothing when it would say what it says
/// already (`generatedAt` aside). The milliseconds it took when it wrote.
pub fn refresh_changes(state_dir: &Path, now: Option<i64>) -> Option<u64> {
    let began = std::time::Instant::now();
    let kept = read_json(&state_dir.join(CHANGES_INPUTS_FILE))?;
    let mut inputs = Inputs::from_kept(kept)?;
    if quiet_under_seal(state_dir) {
        return None;
    }
    inputs.secrets = super::Record::read(state_dir)
        .map(|saved| saved.secrets)
        .unwrap_or_default();
    inputs.base = seed_head(&inputs.root);
    inputs.now_ms = now;
    let doc = changes_of(&inputs);
    let without_time = |doc: &ChangesDoc| ChangesDoc {
        generated_at: None,
        ..doc.clone()
    };
    let before =
        read_json::<ChangesDoc>(&state_dir.join(FULL_CHANGES_FILE)).map(|d| without_time(&d));
    if before.as_ref() == Some(&without_time(&doc)) || quiet_under_seal(state_dir) {
        return None;
    }
    write_changes_doc(state_dir, &doc);
    Some(began.elapsed().as_millis() as u64)
}

#[derive(Default)]
struct Soon {
    timer: bool,
    running: bool,
    again: bool,
}

static SOON: LazyLock<Mutex<std::collections::HashMap<PathBuf, Soon>>> =
    LazyLock::new(Default::default);

/// [`refresh_changes`] a moment from now (250 ms), once for any number of calls in that moment, off the caller's way;
/// one at a time, and a call while one runs makes one more when it ends. Called when a generation has gone live. Does
/// nothing outside a tokio runtime.
pub fn refresh_changes_soon(state_dir: &Path) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let key = state_dir.to_path_buf();
    {
        let mut all = SOON.lock_anyway();
        let state = all.entry(key.clone()).or_default();
        if state.running {
            state.again = true;
            return;
        }
        if state.timer {
            return;
        }
        state.timer = true;
    }
    handle.spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        {
            let mut all = SOON.lock_anyway();
            let state = all.entry(key.clone()).or_default();
            state.timer = false;
            state.running = true;
        }
        let dir = key.clone();
        // A refresh that failed leaves the last document; the next edit or commit makes it again.
        let _ = tokio::task::spawn_blocking(move || refresh_changes(&dir, None)).await;
        let again = {
            let mut all = SOON.lock_anyway();
            let state = all.entry(key.clone()).or_default();
            state.running = false;
            std::mem::take(&mut state.again)
        };
        if again {
            refresh_changes_soon(&key);
        }
    });
}

/// How often the repository's HEAD is looked at (four `stat`s), for [`watch_repository`].
pub const HEAD_EVERY_MS: u64 = 2000;

/// What says the repository's HEAD moved: the modification time and size of `HEAD`, `logs/HEAD`, `packed-refs` and
/// the branch's own ref under the git directory (`None` for one that is not there).
pub fn head_stamp(git_dir: &Path) -> Vec<Option<(std::time::SystemTime, u64)>> {
    let stat = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())))
    };
    let mut files = vec![
        git_dir.join("HEAD"),
        git_dir.join("logs/HEAD"),
        git_dir.join("packed-refs"),
    ];
    if let Some(branch) = std::fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|head| head.trim().strip_prefix("ref: ").map(str::to_string))
    {
        files.push(git_dir.join(branch));
    }
    files.iter().map(|f| stat(f)).collect()
}

/// A commit is no edit, so the document said "3 files not committed" after the agent had committed them, until the next
/// edit (seen in testing). Every [`HEAD_EVERY_MS`] the repository's HEAD is looked at ([`head_stamp`]);
/// when it moved, [`refresh_changes_soon`] (which writes only what changed).
pub fn watch_repository(state_dir: PathBuf, project: PathBuf) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let mut git_dir: Option<PathBuf> = None;
        let mut last: Option<Vec<Option<(std::time::SystemTime, u64)>>> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(HEAD_EVERY_MS)).await;
            if git_dir.as_ref().is_none_or(|d| !d.exists()) {
                let root = project.to_string_lossy().into_owned();
                let found = tokio::task::spawn_blocking(move || {
                    git(&root, &["rev-parse", "--absolute-git-dir"])
                })
                .await
                .ok()
                .filter(|(ok, _)| *ok)
                .map(|(_, out)| PathBuf::from(out.trim()));
                git_dir = found;
                last = None;
            }
            let Some(dir) = git_dir.clone() else { continue };
            let now = head_stamp(&dir);
            if last.as_ref().is_some_and(|was| *was != now) {
                refresh_changes_soon(&state_dir);
            }
            last = Some(now);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Fields, Values};
    use super::super::{Json, Obj};
    use super::*;
    use std::process::Command;

    /// The changes document as its readers read it: by field.
    fn changes_of(inputs: &Inputs) -> Obj {
        serde_json::to_value(super::changes_of(inputs))
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }
    use std::os::unix::fs::PermissionsExt;

    fn svc(name: &str, dir: Option<&str>, function: bool) -> ServiceDir {
        ServiceDir {
            name: name.into(),
            dir: dir.map(str::to_string),
            function,
        }
    }

    fn run(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    // A commit was once not seen until the next edit: the repository's HEAD stamp moves with a commit, and not with a
    // write to the working tree or a `git status`.
    #[test]
    fn the_head_stamp_moves_with_a_commit_and_not_with_a_write() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        run(root, &["init", "-q", "-b", "main"]);
        write(root, "a.txt", "one\n");
        run(root, &["add", "-A"]);
        run(root, &["commit", "-q", "-m", "one"]);
        let dir = PathBuf::from(
            git(
                &root.to_string_lossy(),
                &["rev-parse", "--absolute-git-dir"],
            )
            .1
            .trim(),
        );
        let first = head_stamp(&dir);
        assert!(first.iter().take(2).all(Option::is_some), "{first:?}");
        write(root, "a.txt", "two\n");
        let _ = git(&root.to_string_lossy(), &["status", "--porcelain"]);
        assert_eq!(
            head_stamp(&dir),
            first,
            "an edit and a status leave HEAD alone"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        run(root, &["commit", "-q", "-am", "two"]);
        assert_ne!(head_stamp(&dir), first, "a commit moves it");
    }

    /// A live Stripe-shaped key, spelled in parts so the source holds no provider-shaped literal.
    fn live_key(rest: &str) -> String {
        format!("{}_{}_{rest}", "sk", "live")
    }

    fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }

    fn files_of(doc: &Obj) -> Vec<Obj> {
        doc.arr("files")
            .unwrap()
            .iter()
            .filter_map(|f| f.as_obj().cloned())
            .collect()
    }

    fn by_path<'a>(files: &'a [Obj], path: &str) -> &'a Obj {
        files
            .iter()
            .find(|f| f.str("path") == Some(path))
            .unwrap_or_else(|| panic!("{path} listed"))
    }

    fn strings(json: Option<&Json>) -> Vec<String> {
        json.and_then(Json::as_arr)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn commits_since_leaves_out_the_commit_that_carried_the_uncommitted_work_in() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "a.txt", "a\n");
        run(root, &["init", "-q", "-b", "main"]);
        run(root, &["add", "-A"]);
        run(root, &["commit", "-q", "-m", "the user's HEAD"]);
        let at = |r: &str| {
            git(&root.to_string_lossy(), &["rev-parse", r])
                .1
                .trim()
                .to_string()
        };
        let seed = at("HEAD");
        let here = root.to_string_lossy().to_string();
        assert_eq!(commits_since(&here, &seed), 0);
        // The seed's own commit of what was uncommitted then is not a commit made since.
        write(root, "b.txt", "b\n");
        run(root, &["add", "-A"]);
        run(
            root,
            &[
                "commit",
                "-q",
                "-m",
                crate::commands::stack_engine::git::UNCOMMITTED_AT_SEED,
            ],
        );
        assert_eq!(commits_since(&here, &seed), 0);
        for n in 0..3 {
            write(root, "c.txt", format!("{n}\n"));
            run(root, &["add", "-A"]);
            run(root, &["commit", "-q", "-m", &format!("work {n}")]);
        }
        assert_eq!(commits_since(&here, &seed), 3);
        // A rename counts once; an untracked file counts.
        run(root, &["mv", "a.txt", "renamed.txt"]);
        write(root, "new.txt", "n\n");
        assert_eq!(uncommitted_files(&here), 2);
    }

    #[test]
    fn paths_belong_to_the_services_built_from_the_directory_that_holds_them() {
        let services = [
            svc("api", Some("apps/api"), false),
            svc("web", Some("./apps/web/"), false),
            svc("hello", None, true),
            svc("db", None, false),
        ];
        assert_eq!(
            services_of_path("apps/api/src/index.ts", &services),
            ["api"]
        );
        assert_eq!(services_of_path("apps/web/index.html", &services), ["web"]);
        assert!(services_of_path("apps/apiary/x.ts", &services).is_empty());
        assert_eq!(
            services_of_path(".railway/functions/hello.ts", &services),
            ["hello"]
        );
        assert!(services_of_path(".railway/railway.ts", &services).is_empty());
        // changesInputs: a code service's own directory; a clone's is not the tree's.
        let mut plan: LocalPlan =
            serde_json::from_str(include_str!("../fixtures/plan.json")).unwrap();
        plan.services[0].build.as_mut().unwrap().clone = None;
        let inputs = changes_inputs(&plan, vec![]);
        assert_eq!(
            inputs
                .services
                .iter()
                .filter(|s| s.dir.is_some())
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["api"]
        );
    }

    #[test]
    fn changes_the_working_tree_against_head_per_service_with_no_secret_and_nothing_git_ignores() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sampleapp");
        std::fs::create_dir_all(&root).unwrap();
        let r = root.to_string_lossy().to_string();
        let inputs = |services: Vec<ServiceDir>| Inputs {
            root: r.clone(),
            services,
            ..Default::default()
        };
        let empty = changes_of(&inputs(vec![]));
        assert_eq!(empty.get("available"), Some(&Json::Bool(false)));
        assert!(empty.str("reason").unwrap().contains("not a git checkout"));
        run(&root, &["init", "-q", "-b", "main"]);
        assert!(
            changes_of(&inputs(vec![]))
                .str("reason")
                .unwrap()
                .contains("no commit yet")
        );
        write(
            &root,
            ".gitignore",
            "node_modules\n.railway/local.env\nignored.txt\n",
        );
        write(
            &root,
            "apps/api/src/index.ts",
            "export const a = 1;\nexport const key = process.env.KEY;\n",
        );
        write(
            &root,
            "apps/api/src/old.ts",
            "export const old = true;\nexport const kept = 1;\nexport const more = 2;\n",
        );
        write(&root, "apps/web/index.html", "<h1>Sampleapp</h1>\n");
        write(&root, "apps/web/gone.txt", "bye\n");
        write(&root, ".railway/railway.ts", "export default {};\n");
        write(&root, "apps/api/.env", "TOKEN=committed-by-mistake-0001\n");
        run(&root, &["add", "-A"]);
        run(&root, &["commit", "-qm", "Sampleapp as production runs it"]);
        let clean = changes_of(&inputs(vec![]));
        let base = clean.obj("base").unwrap();
        assert_eq!(
            (
                clean.get("available").cloned(),
                clean.num("totalFiles"),
                base.str("subject"),
                base.str("branch")
            ),
            (
                Some(Json::Bool(true)),
                Some(0.0),
                Some("Sampleapp as production runs it"),
                Some("main")
            )
        );

        write(
            &root,
            "apps/api/src/index.ts",
            format!(
                "export const a = 2;\nexport const key = process.env.KEY;\nexport const pay = \"{}\";\n",
                live_key("SUPERSECRETVALUE")
            ),
        );
        run(
            &root,
            &["mv", "apps/api/src/old.ts", "apps/api/src/renamed.ts"],
        );
        std::fs::remove_file(root.join("apps/web/gone.txt")).unwrap();
        write(
            &root,
            "apps/web/new.js",
            "console.log(1);\nconsole.log(2);\n",
        );
        write(&root, "apps/web/logo.bin", [0u8, 1, 2, 3, 0, 255]);
        write(&root, "apps/api/.env", "TOKEN=hunter2-do-not-ship\n");
        write(&root, "apps/api/.env.local", "OTHER=also-secret-value\n");
        write(
            &root,
            ".railway/local.env",
            "PAYMENTS_API_KEY=ignored-by-git-secret\n",
        );
        write(&root, "ignored.txt", "never listed\n");
        write(&root, "node_modules/x/index.js", "ignored\n");
        write(
            &root,
            ".railway/railway.ts",
            "export default { changed: true };\n",
        );
        write(&root, "apps/web/huge.txt", "line\n".repeat(40_000));

        let doc = changes_of(&Inputs {
            root: r.clone(),
            services: vec![
                svc("api", Some(&root.join("apps/api").to_string_lossy()), false),
                svc("web", Some("apps/web"), false),
            ],
            config_file: Some(
                root.join(".railway/railway.ts")
                    .to_string_lossy()
                    .to_string(),
            ),
            secrets: vec![live_key("SUPERSECRETVALUE")],
            limits: Limits {
                file_bytes: 64 * 1024,
                ..Limits::default()
            },
            ..Default::default()
        });
        let text = Json::Object(doc.clone()).stringify();
        let files = files_of(&doc);
        let mut paths: Vec<&str> = files.iter().filter_map(|f| f.str("path")).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                ".railway/railway.ts",
                "apps/api/.env",
                "apps/api/.env.local",
                "apps/api/src/index.ts",
                "apps/api/src/renamed.ts",
                "apps/web/gone.txt",
                "apps/web/huge.txt",
                "apps/web/logo.bin",
                "apps/web/new.js"
            ]
        );
        // git decides what is ignored
        assert!(
            !Regex::new(r#"ignored\.txt|node_modules|local\.env""#)
                .unwrap()
                .is_match(&text)
        );
        // dotenv-style files are listed without their content, tracked or not
        assert_eq!(
            by_path(&files, "apps/api/.env").str("withheld"),
            Some("secret")
        );
        assert!(by_path(&files, "apps/api/.env").get("patch").is_none());
        assert_eq!(
            by_path(&files, "apps/api/.env.local").str("withheld"),
            Some("secret")
        );
        assert!(
            !Regex::new("hunter2|also-secret-value|ignored-by-git-secret|committed-by-mistake")
                .unwrap()
                .is_match(&text)
        );
        // a known secret value is blanked wherever it appears
        assert!(!text.contains(&live_key("SUPERSECRETVALUE")));
        let index = by_path(&files, "apps/api/src/index.ts");
        assert!(
            index
                .str("patch")
                .unwrap()
                .contains("+export const pay = \"•••\";")
        );
        assert!(
            index
                .str("patch")
                .unwrap()
                .starts_with("diff --git a/apps/api/src/index.ts")
        );
        assert_eq!(
            (
                index.str("status"),
                index.num("additions"),
                index.num("deletions"),
                strings(index.get("services"))
            ),
            (
                Some("modified"),
                Some(2.0),
                Some(1.0),
                vec!["api".to_string()]
            )
        );
        let renamed = by_path(&files, "apps/api/src/renamed.ts");
        assert_eq!(
            (renamed.str("status"), renamed.str("prevPath")),
            (Some("renamed"), Some("apps/api/src/old.ts"))
        );
        assert_eq!(
            by_path(&files, "apps/web/gone.txt").str("status"),
            Some("deleted")
        );
        let new = by_path(&files, "apps/web/new.js");
        assert_eq!(
            (new.str("status"), new.num("additions")),
            (Some("added"), Some(2.0))
        );
        assert!(
            new.str("patch")
                .unwrap()
                .contains("@@ -0,0 +1,2 @@\n+console.log(1);")
        );
        let logo = by_path(&files, "apps/web/logo.bin");
        assert_eq!(
            (logo.get("binary").cloned(), logo.get("patch").is_none()),
            (Some(Json::Bool(true)), true)
        );
        let huge = by_path(&files, "apps/web/huge.txt");
        assert_eq!(
            (
                huge.str("withheld"),
                huge.get("patch").is_none(),
                huge.num("additions")
            ),
            (Some("large"), true, Some(40_000.0))
        );
        let per: Vec<(String, f64)> = doc
            .arr("services")
            .unwrap()
            .iter()
            .filter_map(Json::as_obj)
            .map(|s| (s.str("name").unwrap().to_string(), s.num("files").unwrap()))
            .collect();
        assert_eq!(per, [("api".to_string(), 4.0), ("web".to_string(), 4.0)]);
        assert_eq!(doc.get("config"), Some(&Json::Bool(true)));
        assert!(strings(by_path(&files, ".railway/railway.ts").get("services")).is_empty());
        // never the directory's full path
        assert!(!text.contains(&r));
        assert!(text.len() < 200 * 1024);
        // a total budget: later files go without their diff rather than the document growing
        let tight = changes_of(&Inputs {
            root: r.clone(),
            limits: Limits {
                total_bytes: 300,
                ..Limits::default()
            },
            ..Default::default()
        });
        assert!(
            files_of(&tight)
                .iter()
                .any(|f| f.str("withheld") == Some("budget"))
        );
        let capped = changes_of(&Inputs {
            root: r.clone(),
            limits: Limits {
                files: 2,
                ..Limits::default()
            },
            ..Default::default()
        });
        assert_eq!(capped.get("capped"), Some(&Json::Bool(true)));
    }

    #[test]
    fn the_changes_document_after_an_edit_in_a_machines_workspace() {
        // As in a machine: the workspace is <work>/sampleapp, its seed record in the records directory
        // (`--records-dir <work>/.railway-stack`).
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let root = work.join("sampleapp");
        let dir = root.join(".railway").join("local");
        std::fs::create_dir_all(dir.join("workspace")).unwrap();
        write(&root, ".gitignore", ".railway/local\n");
        write(
            &root,
            "apps/api/src/index.ts",
            "export const answer = 41;\n",
        );
        write(
            &root,
            "apps/web/views.js",
            "export const title = 'Sampleapp';\n",
        );
        run(&root, &["init", "-q", "-b", "main"]);
        run(&root, &["add", "-A"]);
        run(
            &root,
            &["commit", "-q", "-m", "what the user had committed"],
        );
        let seed = git(&root.to_string_lossy(), &["rev-parse", "HEAD"])
            .1
            .trim()
            .to_string();
        write(
            work,
            ".railway-stack/seed.json",
            format!("{{\"head\":\"{seed}\"}}"),
        );
        crate::commands::stack_engine::names::test_records(Some(&work.join(".railway-stack")));
        let mut plan: LocalPlan =
            serde_json::from_str(include_str!("../fixtures/plan.json")).unwrap();
        plan.root = root.to_string_lossy().to_string();
        let mut api = plan.services[0].clone();
        api.build.as_mut().unwrap().clone = None;
        let mut web = api.clone();
        (api.name, api.key) = ("api".into(), "api".into());
        api.build.as_mut().unwrap().context = root.join("apps/api").to_string_lossy().to_string();
        (web.name, web.key) = ("web".into(), "web".into());
        web.build.as_mut().unwrap().context = root.join("apps/web").to_string_lossy().to_string();
        plan.services = vec![api, web];
        let secret = live_key("51NotARealKeyButShapedLikeOne");
        let secret = secret.as_str();
        let full = || read_json::<Obj>(&dir.join(FULL_CHANGES_FILE)).unwrap();

        // Before any `up` has published here there is nothing to make the document from: nothing is written.
        assert_eq!(refresh_changes(&dir, None), None);
        // The start's `up`: a clean workspace, no changed file.
        publish_changes(&dir, &plan, vec![secret.into()]);
        assert_eq!(full().num("totalFiles"), Some(0.0));
        assert_eq!(full().obj("base").unwrap().str("ref"), Some("seed"));
        // What it keeps for a later refresh holds no secret, and is the owner's alone.
        let kept = dir.join(CHANGES_INPUTS_FILE);
        assert!(!std::fs::read_to_string(&kept).unwrap().contains(secret));
        assert_eq!(
            std::fs::metadata(&kept).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(
            std::fs::metadata(dir.join(FULL_CHANGES_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(dir.join(CHANGES_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );

        // An edit made live with no build runs no `up`: the daemon's refresh makes the document again.
        write(
            &root,
            "apps/api/src/index.ts",
            "export const answer = 42; // edited in the machine\n",
        );
        write(
            &root,
            "apps/web/views.js",
            "export const title = 'Sampleapp, edited';\n",
        );
        assert!(refresh_changes(&dir, None).is_some());
        let doc = full();
        let rows: Vec<(String, String, String)> = files_of(&doc)
            .iter()
            .map(|f| {
                (
                    f.str("path").unwrap().into(),
                    f.str("status").unwrap().into(),
                    strings(f.get("services")).join(","),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "apps/api/src/index.ts".into(),
                    "modified".into(),
                    "api".into()
                ),
                ("apps/web/views.js".into(), "modified".into(), "web".into())
            ]
        );
        let per: Vec<(String, f64)> = doc
            .arr("services")
            .unwrap()
            .iter()
            .filter_map(Json::as_obj)
            .map(|s| (s.str("name").unwrap().to_string(), s.num("files").unwrap()))
            .collect();
        assert_eq!(per, [("api".to_string(), 1.0), ("web".to_string(), 1.0)]);
        assert!(
            files_of(&doc)[0]
                .str("patch")
                .unwrap()
                .contains("+export const answer = 42; // edited in the machine")
        );
        let served = read_json::<Obj>(&dir.join(CHANGES_FILE)).unwrap();
        assert_eq!(served.get("redacted"), Some(&Json::Bool(true)));
        assert!(
            !Json::Object(served)
                .stringify()
                .contains("edited in the machine"),
            "the site serves the summary, never the diff"
        );
        // Asked again with nothing changed: nothing is written.
        assert_eq!(refresh_changes(&dir, None), None);
        // The strip's numbers: no commit since the seed yet, two files not committed (in both documents).
        assert_eq!(full().obj("base").unwrap().num("commitsSince"), Some(0.0));
        assert_eq!(
            full().obj("base").unwrap().num("uncommittedFiles"),
            Some(2.0)
        );
        let served = read_json::<Obj>(&dir.join(CHANGES_FILE)).unwrap();
        assert_eq!(served.obj("base").unwrap().num("commitsSince"), Some(0.0));
        assert_eq!(
            served.obj("base").unwrap().num("uncommittedFiles"),
            Some(2.0)
        );

        // A commit made in the machine moves HEAD, not the base: what changed since the seed is still the change.
        run(&root, &["add", "-A"]);
        run(&root, &["commit", "-q", "-m", "committed in the machine"]);
        write(
            &root,
            "apps/api/src/extra.ts",
            "export const extra = true;\n",
        );
        assert!(refresh_changes(&dir, None).is_some());
        let doc = full();
        assert_eq!(doc.obj("base").unwrap().str("commit"), Some(seed.as_str()));
        // The head is the machine's commit, the base still the seed; the served summary has its commit and tree only.
        let now = git(
            &root.to_string_lossy(),
            &["rev-parse", "HEAD", "HEAD^{tree}"],
        )
        .1;
        let (now_commit, now_tree) = now.trim().split_once('\n').unwrap();
        let head = doc.obj("head").unwrap();
        assert_eq!(
            (head.str("commit"), head.str("tree"), head.str("subject")),
            (
                Some(now_commit),
                Some(now_tree),
                Some("committed in the machine")
            )
        );
        assert_ne!(now_commit, seed);
        let served = read_json::<Obj>(&dir.join(CHANGES_FILE)).unwrap();
        let served_head = served.obj("head").unwrap();
        assert_eq!(
            (
                served_head.str("commit"),
                served_head.str("tree"),
                served_head.str("subject")
            ),
            (Some(now_commit), Some(now_tree), Some(""))
        );
        // One commit since the machine was started; one file (the new, untracked one) not committed.
        assert_eq!(doc.obj("base").unwrap().num("commitsSince"), Some(1.0));
        assert_eq!(doc.obj("base").unwrap().num("uncommittedFiles"), Some(1.0));
        let said: Vec<String> = files_of(&doc)
            .iter()
            .map(|f| format!("{} {}", f.str("status").unwrap(), f.str("path").unwrap()))
            .collect();
        assert_eq!(
            said,
            [
                "added apps/api/src/extra.ts",
                "modified apps/api/src/index.ts",
                "modified apps/web/views.js"
            ]
        );
        // `work`: what was committed apart from what was not.
        let w = doc.obj("work").unwrap();
        assert_eq!(w.str("head"), Some(now_commit));
        let start = w.obj("start").unwrap();
        assert_eq!(
            (start.str("commit"), start.str("from")),
            (Some(seed.as_str()), Some("seed"))
        );
        assert_eq!(w.num("ahead"), Some(1.0));
        assert_eq!(
            strings(w.get("committedFiles")),
            ["apps/api/src/index.ts", "apps/web/views.js"]
        );
        assert_eq!(w.num("committedFileCount"), Some(2.0));
        assert_eq!(
            strings(w.get("uncommittedFiles")),
            ["apps/api/src/extra.ts"]
        );
        assert_eq!(w.num("uncommittedFileCount"), Some(1.0));
        // No remote here: whether it was pushed is not known, so it is not said.
        assert_eq!((w.get("upstream"), w.get("pushed")), (None, None));
        // The served summary: the counts and commits, no path.
        let served_work = served.obj("work").unwrap();
        assert_eq!(served_work.num("ahead"), Some(1.0));
        assert_eq!(served_work.num("committedFileCount"), Some(2.0));
        assert_eq!(served_work.num("uncommittedFileCount"), Some(1.0));
        assert_eq!(served_work.get("committedFiles"), None);
        assert_eq!(served_work.get("uncommittedFiles"), None);

        // Under a seal nothing is written (the refresher's rule), and the first refresh after it catches up.
        for lock in ["sealing", "sealed"] {
            std::fs::write(
                dir.join("workspace/lock.json"),
                format!("{{\"lock\":\"{lock}\"}}"),
            )
            .unwrap();
            let _ = std::fs::remove_file(root.join("apps/api/src/extra.ts"));
            let before = std::fs::read_to_string(dir.join(FULL_CHANGES_FILE)).unwrap();
            assert_eq!(refresh_changes(&dir, None), None, "{lock}");
            assert_eq!(
                std::fs::read_to_string(dir.join(FULL_CHANGES_FILE)).unwrap(),
                before,
                "{lock}"
            );
        }
        std::fs::remove_file(dir.join("workspace/lock.json")).unwrap();
        assert!(refresh_changes(&dir, None).is_some());
        assert_eq!(full().num("totalFiles"), Some(2.0));

        // With no seed record (a project on this machine) the base is HEAD.
        std::fs::remove_dir_all(work.join(".railway-stack")).unwrap();
        assert!(refresh_changes(&dir, None).is_some());
        assert_eq!(full().obj("base").unwrap().str("ref"), Some("HEAD"));
        assert_eq!(full().num("totalFiles"), Some(0.0));
        // No seed, no start to count from: no commitsSince.
        assert_eq!(full().obj("base").unwrap().get("commitsSince"), None);
        // `work` counts from where this branch began here (its reflog's oldest entry): the first commit of the test.
        let work = full().obj("work").unwrap().clone();
        let start = work.obj("start").unwrap();
        assert_eq!(start.str("from"), Some("branch"));
        assert_eq!(start.str("commit"), Some(seed.as_str()));
        assert_eq!(work.num("ahead"), Some(1.0));
        assert_eq!(work.num("uncommittedFileCount"), Some(0.0));
        // A branch that tracks a ref of this repository's own: pushed is said, from that ref alone.
        let r = root.to_string_lossy().to_string();
        let branch = git(&r, &["symbolic-ref", "--short", "HEAD"])
            .1
            .trim()
            .to_string();
        run(
            &root,
            &["update-ref", "refs/remotes/origin/main", seed.as_str()],
        );
        run(
            &root,
            &["config", &format!("branch.{branch}.remote"), "origin"],
        );
        run(
            &root,
            &[
                "config",
                &format!("branch.{branch}.merge"),
                "refs/heads/main",
            ],
        );
        run(&root, &["config", "remote.origin.url", "/nonexistent"]);
        run(
            &root,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        assert!(refresh_changes(&dir, None).is_some());
        let work = full().obj("work").unwrap().clone();
        assert_eq!(
            (work.str("upstream"), work.get("pushed")),
            (Some("origin/main"), Some(&Json::Bool(false)))
        );
        run(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(refresh_changes(&dir, None).is_some());
        assert_eq!(
            full().obj("work").unwrap().get("pushed"),
            Some(&Json::Bool(true))
        );
    }

    #[tokio::test]
    async fn the_changes_document_is_made_again_a_moment_after_a_generation_is_live() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("sampleapp");
        let dir = root.join(".railway").join("local");
        std::fs::create_dir_all(root.join("api").join("src")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join(".gitignore"), ".railway/local\n").unwrap();
        std::fs::write(root.join("api/src/index.ts"), "export const v = 0;\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args([
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "user.name=t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        std::fs::write(dir.join(CHANGES_INPUTS_FILE), serde_json::json!({ "root": root, "services": [{ "name": "api", "dir": root.join("api") }] }).to_string()).unwrap();
        std::fs::write(
            root.join("api/src/index.ts"),
            "export const v = 1; // through the daemon\n",
        )
        .unwrap();
        refresh_changes_soon(&dir);
        let full = dir.join(crate::commands::stack_engine::feed::FULL_CHANGES_FILE);
        assert!(!full.exists(), "not on the edit's way");
        let by = std::time::Instant::now() + Duration::from_secs(5);
        while !full.exists() && std::time::Instant::now() < by {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&full).expect("the changes document"))
                .unwrap();
        let files: Vec<(String, String)> = doc["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_string(),
                    f["services"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join(","),
                )
            })
            .collect();
        assert_eq!(
            files,
            vec![("api/src/index.ts".to_string(), "api".to_string())]
        );
        assert!(
            doc["files"][0]["patch"]
                .as_str()
                .unwrap()
                .contains("+export const v = 1; // through the daemon")
        );
    }
}
