//! The checkout the daemon owns: work out (the snapshot, `/git`) and a take's manifest.
//!
//! The take's manifest is written and checked by shell (run by `sh -c`) inside the machine: its file, first line,
//! verdict and words are a format a clone's own check (`whole_copy`) reads back byte for byte.
//!
//! The seed import, the adoption of a clone and the export listing are the client's half; they are not in the
//! daemon.
//!
//! Routes served from here: `/git`. Library for others: the take manifest and its after-check
//! (`/seal`, `/adopt-check`, owned by lifecycle).
//!
//! # Refs the daemon writes in the workspace's own repository (names kept byte-compatible)
//!
//! | Ref | Written by | When |
//! |---|---|---|
//! | `refs/railway/wip/<branch>` | [`take_snapshot`] | every generation, a seal, the teardown prepare; deleted when the tree equals HEAD's or the branch is gone |

use super::base::js;
use super::base::workspace_path::{inside_path, secret_file};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use anyhow::Result;

// ---- names -------------------------------------------------------------------------------------------------

/// Where a branch's work-in-progress commit is kept. No branch name can enter this namespace.
pub const WIP_PREFIX: &str = "refs/railway/wip/";
/// The message of the commit that carries what was uncommitted in the user's tree at seed.
pub const UNCOMMITTED_AT_SEED: &str = "railway: uncommitted at seed";
/// A commit subject that is the seed's carried uncommitted work.
pub fn carried_at_seed(subject: &str) -> bool {
    subject.ends_with(UNCOMMITTED_AT_SEED)
}
/// The snapshot's own identity.
pub const SNAPSHOT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "railway stack"),
    ("GIT_AUTHOR_EMAIL", "dev@railway.invalid"),
    ("GIT_COMMITTER_NAME", "railway stack"),
    ("GIT_COMMITTER_EMAIL", "dev@railway.invalid"),
];

// ---- running git --------------------------------------------------------------------------------------------

/// How one `git` process ended. `out` and `err` are trimmed.
#[derive(Debug, Clone, Default)]
pub struct Ran {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

/// One `git` command in `cwd`, never through a shell, hooks off, `GIT_TERMINAL_PROMPT=0`.
pub struct GitCmd<'a> {
    cwd: &'a Path,
    args: Vec<String>,
    env: Vec<(String, String)>,
    input: Option<Vec<u8>>,
    hooks_off: bool,
    trim: bool,
}

thread_local! {
    static DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with every git command it starts on this thread killed at `deadline` (lifecycle/teardown.rs: the prepare's
/// snapshot, whose git processes are killed at the step's limit).
pub fn with_deadline<T>(deadline: std::time::Instant, f: impl FnOnce() -> T) -> T {
    DEADLINE.with(|d| d.set(Some(deadline)));
    let out = f();
    DEADLINE.with(|d| d.set(None));
    out
}

pub fn git_in<'a>(cwd: &'a Path, args: &[&str]) -> GitCmd<'a> {
    GitCmd {
        cwd,
        args: args.iter().map(|a| a.to_string()).collect(),
        env: Vec::new(),
        input: None,
        hooks_off: true,
        trim: true,
    }
}

impl GitCmd<'_> {
    pub fn env(mut self, key: &str, value: impl AsRef<str>) -> Self {
        self.env.push((key.to_string(), value.as_ref().to_string()));
        self
    }
    pub fn envs<'k>(mut self, pairs: impl IntoIterator<Item = (&'k str, &'k str)>) -> Self {
        for (k, v) in pairs {
            self.env.push((k.to_string(), v.to_string()));
        }
        self
    }
    /// Keep stdout as git printed it (paths with `-z`, a diff's trailing space).
    pub fn raw(mut self) -> Self {
        self.trim = false;
        self
    }
    pub fn run(self) -> Ran {
        use super::base::launch::{Ended, RunOptions, run_with};
        // From a cleared environment (base/launch.rs): git reads the person's config from HOME (and XDG's), and
        // needs nothing else of the engine's.
        let mut command = super::base::launch::std_command("git", &["XDG_CONFIG_HOME"], &[]);
        command.current_dir(self.cwd);
        if self.hooks_off {
            command.args(["-c", "core.hooksPath=/dev/null"]);
        }
        // A diff's own `--no-ext-diff --no-textconv` turn off the rest.
        command.args(super::base::git_safe::GIT_NEUTRAL);
        command.args(&self.args);
        command.env("GIT_TERMINAL_PROMPT", "0");
        for (k, v) in &self.env {
            command.env(k, v);
        }
        // Under a deadline (`with_deadline`, the teardown prepare's snapshot): a git still running at it is killed with
        // whatever it started (a hook, an alias), so a snapshot cut short writes no ref.
        let limit = DEADLINE
            .with(|d| d.get())
            .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        let options = RunOptions {
            input: self.input,
            kill_group: true,
        };
        match run_with(command, limit, options) {
            Ended::Exited {
                status,
                stdout,
                stderr,
            } => Ran {
                ok: status == 0,
                out: if self.trim {
                    stdout.trim().to_string()
                } else {
                    stdout
                },
                err: stderr.trim().to_string(),
            },
            Ended::Failed(error) => Ran {
                ok: false,
                out: String::new(),
                err: error.to_string(),
            },
            Ended::OutOfTime => Ran {
                ok: false,
                out: String::new(),
                err: "not finished in its time (killed at the deadline)".into(),
            },
        }
    }
}

// ---- secrets ------------------------------------------------------------------------------------------------

/// True for an untracked file a seed or snapshot leaves out as a secret: by name, except that a `*.pem`
/// or `*.key` counts only if it holds a private key.
pub fn secret_untracked(root: &Path, path: &str) -> bool {
    if !secret_file(path) {
        return false;
    }
    let lower = path.to_lowercase();
    if !(lower.ends_with(".pem") || lower.ends_with(".key")) {
        return true;
    }
    match std::fs::read(root.join(path)) {
        Ok(bytes) => holds_private_key(&String::from_utf8_lossy(&bytes)),
        Err(_) => true,
    }
}

/// `/-----BEGIN [A-Z ]*PRIVATE KEY-----/`.
fn holds_private_key(text: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find("-----BEGIN ") {
        let after = &rest[at + "-----BEGIN ".len()..];
        let middle: String = after
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || *c == ' ')
            .collect();
        if middle.ends_with("PRIVATE KEY") && after[middle.len()..].starts_with("-----") {
            return true;
        }
        rest = after;
    }
    false
}

// ---- the snapshot (refs/railway/wip/<branch>) ---------------------------------------------------------------

/// What a snapshot came to. Field order is part of the reply's shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotResult {
    /// The branch checked out ("" when HEAD is detached or there is no repository: nothing is snapshotted).
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Untracked files left out because their names say they hold secrets. Named, never read.
    pub left_out: Vec<String>,
    /// Snapshot refs removed because their branch no longer exists.
    pub dropped: Vec<String>,
    /// Every branch of the repository.
    pub branches: Vec<String>,
    /// Which git step failed, and what git said. The work is then in no commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Options of one snapshot. `index` is the index file's name under `state_dir` (`snapshot.index`; the
/// teardown prepare names `teardown.index`).
#[derive(Debug, Clone)]
pub struct SnapshotOptions<'a> {
    pub state_dir: &'a Path,
    pub generation: Option<u64>,
    pub index: &'a str,
    /// Fixed author and committer date (tests).
    pub date: Option<String>,
}

impl<'a> SnapshotOptions<'a> {
    pub fn new(state_dir: &'a Path) -> Self {
        Self {
            state_dir,
            generation: None,
            index: "snapshot.index",
            date: None,
        }
    }
}

fn first_lines(err: &str) -> String {
    let joined = err
        .lines()
        .filter(|l| !l.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ");
    let cut: String = joined.chars().take(400).collect();
    if cut.is_empty() {
        "no reason given".into()
    } else {
        cut
    }
}

/// Takes the snapshot of the workspace as it is: one commit of everything git would track (tracked files as
/// they are, untracked files that are not ignored and not secret-named), parent HEAD, at
/// `refs/railway/wip/<branch>`, built in an index of its own with `commit-tree`: the user's index and tree are
/// not touched, no hook runs. Snapshots of branches that are gone are dropped FIRST. With nothing in progress
/// the branch has no snapshot. Never panics; a git failure is `error`.
pub fn take_snapshot(root: &Path, options: &SnapshotOptions) -> SnapshotResult {
    let mut result = SnapshotResult::default();
    let index = absolute(options.state_dir).join(options.index);
    let git = SnapshotGit {
        root,
        index: index.to_string_lossy().to_string(),
        date: options.date.as_deref(),
    };
    if !git.read(&["rev-parse", "--is-inside-work-tree"]).ok {
        return result;
    }
    result.branches = lines(
        &git.read(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
            .out,
    );
    result.dropped = git.drop_snapshots_of_gone_branches(&result.branches);
    result.branch = git.read(&["symbolic-ref", "--short", "-q", "HEAD"]).out;
    if result.branch.is_empty() {
        return result;
    }
    let head = git.read(&["rev-parse", "-q", "--verify", "HEAD^{commit}"]);
    // The state directory is there and the index left by an earlier snapshot is gone, or the steps below fail
    // and say so.
    let _ = std::fs::create_dir_all(absolute(options.state_dir));
    let _ = std::fs::remove_file(&index);
    let tree = match git.index_the_work(&head, &mut result.left_out, &index) {
        Ok(tree) => tree,
        Err(failed) => return failed.of(result),
    };
    match git.commit_the_tree(&result.branch, &head, &tree, options.generation) {
        Ok(None) => result,
        Ok(Some((commit, reference))) => SnapshotResult {
            commit: Some(commit),
            reference: Some(reference),
            ..result
        },
        Err(failed) => failed.of(result),
    }
}

/// The git step of a snapshot that failed, and how it ended.
struct StepFailed(String, Ran);

impl StepFailed {
    fn of(self, result: SnapshotResult) -> SnapshotResult {
        SnapshotResult {
            error: Some(format!("{} failed: {}", self.0, first_lines(&self.1.err))),
            ..result
        }
    }
}

/// Git as a snapshot runs it: reading the repository with no optional locks, writing in an index of its own.
struct SnapshotGit<'a> {
    root: &'a Path,
    index: String,
    /// Fixed author and committer date.
    date: Option<&'a str>,
}

impl SnapshotGit<'_> {
    /// Git that reads the repository (or moves a ref of its own).
    fn read(&self, args: &[&str]) -> Ran {
        git_in(self.root, args).env("GIT_OPTIONAL_LOCKS", "0").run()
    }

    /// Git that writes the snapshot: its own index and identity.
    fn own(&self, args: &[String]) -> Ran {
        let mut cmd = git_in(
            self.root,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_INDEX_FILE", &self.index)
        .envs(SNAPSHOT_IDENTITY);
        if let Some(date) = self.date {
            cmd = cmd
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        cmd.run()
    }

    fn step(&self, what: &str, ran: Ran) -> Result<Ran, StepFailed> {
        if ran.ok {
            Ok(ran)
        } else {
            Err(StepFailed(what.to_string(), ran))
        }
    }

    /// Removes the snapshot refs whose branch no longer exists; says which.
    fn drop_snapshots_of_gone_branches(&self, branches: &[String]) -> Vec<String> {
        let branches: BTreeSet<&str> = branches.iter().map(String::as_str).collect();
        let mut dropped = Vec::new();
        for reference in lines(
            &self
                .read(&["for-each-ref", "--format=%(refname)", WIP_PREFIX])
                .out,
        ) {
            let name = &reference[WIP_PREFIX.len()..];
            if !branches.contains(name) && self.read(&["update-ref", "-d", &reference]).ok {
                dropped.push(reference);
            }
        }
        dropped
    }

    /// Everything git would track, in the snapshot's own index, less untracked secret-named files (named in
    /// `left_out`) and the daemon's own state: the tree it makes.
    fn index_the_work(
        &self,
        head: &Ran,
        left_out: &mut Vec<String>,
        index: &Path,
    ) -> Result<String, StepFailed> {
        if head.ok {
            self.step(
                "git read-tree HEAD",
                self.own(&["read-tree".into(), "HEAD".into()]),
            )?;
        }
        let untracked = git_in(
            self.root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .raw()
        .run();
        *left_out = untracked
            .out
            .split('\0')
            .filter(|p| !p.is_empty() && secret_untracked(self.root, p))
            .map(String::from)
            .collect();
        left_out.sort();
        let mut add: Vec<String> = vec!["add".into(), "-A".into(), "--".into(), ".".into()];
        add.extend(left_out.iter().map(|p| format!(":(exclude,literal){p}")));
        self.step("git add", self.own(&add))?;
        // The daemon's own state is never part of the work: taken out of this index after the add (a pathspec
        // that names an ignored path is refused by git).
        let rm = [
            "rm",
            "-r",
            "-q",
            "-f",
            "--cached",
            "--ignore-unmatch",
            "--",
            ".railway/local",
        ];
        self.step(
            "git rm --cached .railway/local",
            self.own(&rm.map(String::from)),
        )?;
        let tree = self.own(&["write-tree".into()]);
        // The index is this snapshot's alone: a failure to remove it is overwritten by the next snapshot.
        let _ = std::fs::remove_file(index);
        Ok(self.step("git write-tree", tree)?.out)
    }

    /// Commits `tree` at the branch's snapshot ref, unless it is HEAD's tree (then the branch has no snapshot) or
    /// the ref already holds it. The commit and its ref, when there is one.
    fn commit_the_tree(
        &self,
        branch: &str,
        head: &Ran,
        tree: &str,
        generation: Option<u64>,
    ) -> Result<Option<(String, String)>, StepFailed> {
        let reference = format!("{WIP_PREFIX}{branch}");
        if head.ok && self.read(&["rev-parse", "HEAD^{tree}"]).out == tree {
            if self.read(&["rev-parse", "-q", "--verify", &reference]).ok {
                self.read(&["update-ref", "-d", &reference]);
            }
            return Ok(None);
        }
        let was = self.read(&[
            "rev-parse",
            "-q",
            "--verify",
            &format!("{reference}^{{tree}}"),
        ]);
        let was_parent = self.read(&["rev-parse", "-q", "--verify", &format!("{reference}^")]);
        if was.ok && was.out == tree && (!head.ok || was_parent.out == head.out) {
            let commit = self.read(&["rev-parse", &reference]).out;
            return Ok(Some((commit, reference)));
        }
        let message = match generation {
            Some(g) if g > 0 => format!("railway: work in progress on {branch} (generation {g})"),
            _ => format!("railway: work in progress on {branch}"),
        };
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        if head.ok {
            args.extend(["-p".to_string(), head.out.clone()]);
        }
        args.extend(["-m".to_string(), message]);
        let commit = self.step("git commit-tree", self.own(&args))?;
        self.step(
            &format!("git update-ref {reference}"),
            self.read(&["update-ref", &reference, &commit.out]),
        )?;
        Ok(Some((commit.out, reference)))
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

// ---- /git: what the repository says of itself ----------------------------------------------------------------

/// `/git`'s request: whether to include the diff, which paths it covers, and its most bytes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitAsk {
    pub diff: Option<bool>,
    pub paths: Option<Vec<String>>,
    /// Held between 1,000 and 400,000 (60,000 when absent or 0).
    pub diff_bytes: Option<f64>,
}

/// One entry of `git status --porcelain=v1`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Uncommitted {
    pub code: String,
    pub path: String,
}

/// `/git`'s answer. Field order is part of the reply's shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GitFacts {
    pub branch: String,
    pub head: String,
    pub tree: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeded_uncommitted: Option<bool>,
    pub commits: Vec<String>,
    pub uncommitted: Vec<Uncommitted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncommitted_cut: Option<usize>,
    pub stat: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_cut: Option<bool>,
    /// Only when there is no repository: `"this workspace holds no git repository"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What the repository says of itself: branch, HEAD and its tree, the base it was seeded from, the commits
/// since, what is uncommitted, the stat (and, asked, the diff) against the base, or HEAD when no base is
/// known. Nothing is written: no index refresh (`GIT_OPTIONAL_LOCKS=0`), no lock.
/// `base` is the seed record's `head` (`seed_head`).
pub fn git_facts(root: &Path, base: Option<&str>, ask: &GitAsk) -> GitFacts {
    let run = |args: &[&str]| {
        let mut all = vec!["-c", "core.quotePath=false"];
        all.extend_from_slice(args);
        git_in(root, &all)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .raw()
            .run()
    };
    if run(&["rev-parse", "--is-inside-work-tree"]).out.trim() != "true" {
        return GitFacts {
            error: Some("this workspace holds no git repository".into()),
            ..GitFacts::default()
        };
    }
    let head = run(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])
        .out
        .trim()
        .to_string();
    let wanted = base.unwrap_or("");
    let looks_like_sha = (7..=64).contains(&wanted.len())
        && wanted
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let base = if looks_like_sha && run(&["cat-file", "-e", &format!("{wanted}^{{commit}}")]).ok {
        wanted.to_string()
    } else {
        String::new()
    };
    let commits = if !base.is_empty() && !head.is_empty() {
        lines(
            &run(&[
                "log",
                "--format=%h %s",
                "-n",
                "50",
                &format!("{base}..HEAD"),
            ])
            .out,
        )
    } else {
        Vec::new()
    };
    let uncommitted =
        porcelain_entries(&run(&["status", "--porcelain=v1", "-z", "--untracked-files=all"]).out);
    let paths: Vec<String> = ask
        .paths
        .clone()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| inside_path(p))
        .collect();
    let against = if !base.is_empty() {
        base.clone()
    } else if !head.is_empty() {
        "HEAD".into()
    } else {
        String::new()
    };
    let with_paths = |mut args: Vec<String>| {
        args.push("--".into());
        args.extend(paths.iter().cloned());
        args
    };
    let stat = if against.is_empty() {
        String::new()
    } else {
        let args = with_paths(vec![
            "diff".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--stat=100".into(),
            against.clone(),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&refs).out;
        let all: Vec<&str> = out.trim_end().split('\n').collect();
        all[all.len().saturating_sub(60)..].join("\n")
    };
    let diff = if ask.diff == Some(true) && !against.is_empty() {
        let args = with_paths(vec![
            "diff".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            against.clone(),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&refs).out;
        Some(out.strip_suffix('\n').unwrap_or(&out).to_string())
    } else {
        None
    };
    let branch = run(&["symbolic-ref", "--short", "-q", "HEAD"])
        .out
        .trim()
        .to_string();
    let tree = if head.is_empty() {
        String::new()
    } else {
        run(&["rev-parse", "HEAD^{tree}"]).out.trim().to_string()
    };
    let total = uncommitted.len();
    let (diff, diff_cut) = match diff {
        Some(d) => cut_diff(d, diff_limit(ask)),
        None => (None, None),
    };
    GitFacts {
        branch: if !branch.is_empty() {
            branch
        } else if !head.is_empty() {
            "HEAD".into()
        } else {
            String::new()
        },
        seeded_uncommitted: commits.last().filter(|c| carried_at_seed(c)).map(|_| true),
        head,
        tree,
        base: if base.is_empty() { None } else { Some(base) },
        commits,
        uncommitted: uncommitted.into_iter().take(300).collect(),
        uncommitted_cut: if total > 300 { Some(total) } else { None },
        stat,
        diff,
        diff_cut,
        error: None,
    }
}

/// `git status --porcelain=v1 -z`'s entries; a rename's or copy's source is not an entry of its own.
fn porcelain_entries(status: &str) -> Vec<Uncommitted> {
    let fields: Vec<&str> = status.split('\0').collect();
    let mut uncommitted = Vec::new();
    let mut at = 0;
    while at < fields.len() {
        let field = fields[at];
        at += 1;
        if field.len() < 4 {
            continue;
        }
        let code = &field[..2];
        uncommitted.push(Uncommitted {
            code: code.to_string(),
            path: field[3..].to_string(),
        });
        if code.contains('R') || code.contains('C') {
            at += 1;
        }
    }
    uncommitted
}

/// The most of a diff `/git` answers with: `diffBytes`, held between 1,000 and 400,000 (60,000 when not asked).
fn diff_limit(ask: &GitAsk) -> usize {
    ask.diff_bytes
        .filter(|n| *n != 0.0 && !n.is_nan())
        .unwrap_or(60_000.0)
        .clamp(1000.0, 400_000.0) as usize
}

/// The diff cut at `limit` UTF-16 units (as the client counts), and whether it was.
fn cut_diff(diff: String, limit: usize) -> (Option<String>, Option<bool>) {
    if js::len16(&diff) > limit {
        (Some(js::slice16(&diff, limit).to_string()), Some(true))
    } else {
        (Some(diff), None)
    }
}

/// The diff base: the seed record's `head` (`<--records-dir>/seed.json`), when it has one.
pub fn seed_head(seed_file: &Path) -> Option<String> {
    // No seed record, or one that does not parse: no base.
    let value: Value = super::base::file::read_json(seed_file)?;
    value.get("head")?.as_str().map(String::from)
}

// ---- a take's manifest and its after-check ---------------------------------------------------------------------

/// Every take's manifest is beside this name, in the project's state (`<project>/.railway/local/machine`, names.rs).
pub fn whole_file(project: &Path) -> String {
    super::names::machine_file(project, "template-whole")
        .to_string_lossy()
        .into_owned()
}

/// The name every manifest of `file`'s family begins with: `file` without its `.<kind>.<token>`.
fn whole_of(file: &str) -> String {
    for kind in [".save.", ".clone.", ".capture."] {
        if let Some(at) = file.rfind(kind) {
            return file[..at].to_string();
        }
    }
    file.to_string()
}

/// Where Docker keeps its volumes on this machine, as Docker says (`docker info`, its root directory's `volumes`):
/// asked once, 5 s at most. `None`: Docker did not say.
pub fn docker_volumes() -> Option<String> {
    static ASKED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ASKED
        .get_or_init(|| {
            let mut docker = super::base::launch::std_command("docker", &[], &[]);
            docker.args(["info", "--format", "{{.DockerRootDir}}"]);
            match super::base::launch::run_within(docker, Some(Duration::from_secs(5))) {
                super::base::launch::Ended::Exited {
                    status: 0, stdout, ..
                } => {
                    let root = stdout.trim();
                    (root.starts_with('/') && !root.contains('\n'))
                        .then(|| format!("{}/volumes", root.trim_end_matches('/')))
                }
                _ => None,
            }
        })
        .clone()
}
/// The length of one look for a still disk under a seal, in seconds.
pub const TAKE_STILL_S: f64 = 0.2;

/// The user's home directory, as the operating system says it. `None`: there is none.
fn home() -> Option<PathBuf> {
    dirs::home_dir().filter(|h| h.is_absolute())
}

/// The login files of the user's home vouched as files, and each file the engine was started to vouch for too
/// (`--snapshot-file`).
pub fn home_files(_project: &Path) -> Vec<String> {
    let mut files: Vec<String> = home()
        .map(|home| {
            [".profile", ".bash_profile", ".bash_login"]
                .iter()
                .map(|name| home.join(name).to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    files.extend(
        super::base::settings::get()
            .snapshot_files
            .iter()
            .map(|f| f.to_string_lossy().into_owned()),
    );
    files
}

/// The live-writer class, named in the manifest as checked at start: the home's cache.
pub fn home_live() -> Vec<String> {
    home()
        .map(|home| vec![home.join(".cache").to_string_lossy().into_owned()])
        .unwrap_or_default()
}

/// One take of this disk that seals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Take {
    pub kind: TakeKind,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stores: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TakeKind {
    Clone,
    Named,
}

/// A take's own manifest file: `<whole_file>.<save|clone|capture>.<token, letters and digits only>`.
pub fn manifest_file(project: &Path, kind: &str, token: &str) -> String {
    let clean: String = token.chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}.{kind}.{clean}", whole_file(project))
}

/// The clone take's manifest a clone is checked against.
pub fn copy_manifest_file(project: &Path, token: &str) -> String {
    manifest_file(project, "clone", token)
}

/// The manifest file of a take: `clone` for a clone, `save` for a named save.
pub fn take_manifest_file(project: &Path, take: &Take) -> String {
    manifest_file(
        project,
        if take.kind == TakeKind::Clone {
            "clone"
        } else {
            "save"
        },
        &take.token,
    )
}

/// What a save vouches for (`Vouched`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vouched {
    pub trees: Vec<String>,
    pub stores: Vec<String>,
}

/// The vouched trees of a take, by kind: the home's files, and for any
/// kind but `automatic` the project at `project` and the stores given.
pub fn vouched_for(project: &Path, kind: &str, stores: &[String]) -> Vouched {
    let own = kind != "automatic";
    let mut trees: Vec<String> = home_files(project);
    if own {
        trees.push(project.to_string_lossy().into_owned());
    }
    Vouched {
        trees,
        stores: if own { stores.to_vec() } else { Vec::new() },
    }
}

fn kind_word(kind: TakeKind) -> &'static str {
    match kind {
        TakeKind::Clone => "clone",
        TakeKind::Named => "named",
    }
}

/// `'…'` with `'` as `'\''` (`quote`).
pub fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `value` as one shell word: as it is when it holds nothing the shell reads specially (so the usual script is the
/// same text), else quoted.
fn sh_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-:@+,=".contains(&b));
    if plain {
        value.to_string()
    } else {
        sh_quote(value)
    }
}

fn quoted(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| sh_quote(p))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shell functions both the save and the check use.
fn whole_lib(file: &str) -> String {
    [
        // A value, never shell: the path of a project may hold a space or `$`.
        format!("M={}", sh_word(file)),
        // Portable: GNU's sha256sum or the BSDs' shasum, and GNU find's -printf or stat -f.
        r#"if command -v sha256sum >/dev/null 2>&1; then WSUM=sha256sum; else WSUM="shasum -a 256"; fi"#.to_string(),
        r#"if find / -maxdepth 0 -printf '' >/dev/null 2>&1; then WGNU=1; else WGNU=; fi"#.to_string(),
        r#"wf() { t=$1; shift; find "$t" -xdev -type f ! -path '*/.railway/local/*' "$@" 2>/dev/null; }"#.to_string(),
        r#"wnew() { wf "$1" \( -newer "$2" -o -cnewer "$2" \) -print -quit; }"#.to_string(),
        r#"wimg() { docker images -q --no-trunc 2>/dev/null | sort -u; }"#.to_string(),
        r#"wls() { if [ -n "$WGNU" ]; then wf "$1" -printf '%s %T@ %p\n'; else wf "$1" -exec stat -f '%z %m %N' {} +; fi; }"#.to_string(),
        r#"wimgline() { i=$(docker images -q --no-trunc 2>/dev/null) || return 1; if [ -z "$i" ]; then echo "images 0 $(printf '' | $WSUM | cut -d' ' -f1)"; else i=$(printf '%s\n' "$i" | sort -u); echo "images $(printf '%s\n' "$i" | wc -l | tr -d ' ') $(printf '%s\n' "$i" | $WSUM | cut -d' ' -f1)"; fi; }"#.to_string(),
        r#"whash() { tr '\n' '\0' | xargs -0 -r $WSUM 2>/dev/null | sed -e '/^\\/{s/^\\//;s/\\\\/\\/g;}' -e 's/^\([0-9a-f]*\)  /hash \1 /'; }"#.to_string(),
        r#"wdiff() { grep '^hash ' "$M" | cut -d' ' -f3- | whash | awk -v m="$M" 'BEGIN { while ((getline l) > 0) now[substr(l, 71)] = substr(l, 6, 64); while ((getline l < m) > 0) if (l ~ /^hash /) { p = substr(l, 71); if (now[p] != substr(l, 6, 64)) print p } }'; }"#.to_string(),
        r#"wt() { date +%s%N | tr -d N; }"#.to_string(),
        r#"wms() { n=$(wt); if [ "${#n}" -gt 12 ]; then echo $(( (n - $1) / 1000000 )); else echo $(( (n - $1) * 1000 )); fi; }"#.to_string(),
    ]
    .join("\n")
}

/// JS `String(number)` for the look's length (`0.2`, `1`).
/// Shell for a take, run last before the platform's capture: wait for the vouched trees
/// and stores to stand still, mark, `sync`, write the manifest (first line `save <machine id> <kind>`), close it
/// with its own SHA-256, `sync` again. Prints `waited_s=`, `<step>_ms=`, `whole_ms=`; `whole=moving <file>`
/// and exit 47 when the disk never stood still within `wait_s`.
pub fn whole_write_shell(
    machine_id: &str,
    kind: &str,
    vouched: &Vouched,
    wait_s: u64,
    file: &str,
    still_s: f64,
) -> String {
    let mut all = vouched.trees.clone();
    all.extend(vouched.stores.iter().cloned());
    let all = quoted(&all);
    let still = if still_s.is_finite() && (0.05..=60.0).contains(&still_s) {
        still_s
    } else {
        1.0
    };
    let still = js::number_string(still);
    let mut parts = vec![
        whole_lib(file),
        r#"mkdir -p "$(dirname "$M")"; W0=$(date +%s)"#.to_string(),
        format!(
            r#"while :; do touch "$M.mark"; sleep {still}; moved=$(for t in {all}; do wnew "$t" "$M.mark"; done | head -1); [ -z "$moved" ] && break; [ $(( $(date +%s) - W0 )) -ge {wait_s} ] && {{ rm -f "$M.mark"; echo "whole=moving $moved"; exit 47; }}; done"#
        ),
        r#"mv "$M.mark" "$M.at"; echo "waited_s=$(( $(date +%s) - W0 ))"; T0=$(wt); T=$T0"#
            .to_string(),
        "sync".to_string(),
        r#"echo "sync_ms=$(wms $T)"; T=$(wt); exec 3>&1"#.to_string(),
        // The machine id is read from a file the engine does not own: quoted when it needs it, so it is printed and
        // never run.
        if sh_word(machine_id) == machine_id {
            format!(r#"{{ echo "save {machine_id} {kind}""#)
        } else {
            format!(r#"{{ echo "save "{}" {kind}""#, sh_quote(machine_id))
        },
        format!(
            r#"  : > "$M.walk"; for t in {}; do wls "$t" > "$M.w"; echo "tree $(wc -l < "$M.w" | tr -d ' ') $t"; cat "$M.w" >> "$M.walk"; done; rm -f "$M.w""#,
            quoted(&vouched.trees)
        ),
        r#"  echo "walk_ms=$(wms $T)" >&3; T=$(wt)"#.to_string(),
        "  wimgline".to_string(),
        r#"  echo "images_ms=$(wms $T)" >&3; T=$(wt)"#.to_string(),
    ];
    if !vouched.stores.is_empty() {
        parts.push(format!(
            r#"  for s in {}; do echo "store $s"; done"#,
            quoted(&vouched.stores)
        ));
    }
    for path in home_live() {
        parts.push(format!(r#"  echo "checked-at-start {path}""#));
    }
    parts.extend([
        r#"  awk '$1 <= 2096128 { sub(/^[0-9]+ /, ""); print }' "$M.walk" | sort -rn | head -200 | cut -d' ' -f2- | whash; rm -f "$M.walk""#.to_string(),
        r#"  echo "hash_ms=$(wms $T)" >&3; T=$(wt)"#.to_string(),
        r#"} > "$M.tmp""#.to_string(),
        r#"echo "end $($WSUM < "$M.tmp" | cut -d' ' -f1)" >> "$M.tmp" && mv "$M.tmp" "$M" || exit 1"#.to_string(),
        "sync".to_string(),
        r#"echo "sync2_ms=$(wms $T)""#.to_string(),
        r#"echo "whole_ms=$(wms $T0)""#.to_string(),
    ]);
    parts.join("\n")
}

/// The check both sides share.
fn whole_test(file: &str) -> String {
    let w = sh_word(&whole_of(file));
    [
        whole_lib(file),
        format!(r#"wothers() {{ o=$(ls {w} {w}.save.* {w}.clone.* {w}.capture.* 2>/dev/null | grep -vxF -- "$M" | grep -v '\.at$' | sed 's|.*/||' | head -3 | tr '\n' ' '); [ -z "$o" ] || printf '; another take is on it (%s), which vouches for nothing here' "${{o% }}"; }}"#),
        "whole_closed() {".to_string(),
        format!(r#"  [ -s "$M" ] && [ -e "$M.at" ] || {{ if [ "$M" = {w} ]; then echo "it holds no manifest of a save"; else echo "the manifest of this take is not on the disk ($(basename "$M"))$(wothers)"; fi; return 1; }}"#),
        r#"  [ "$(tail -n 1 "$M")" = "end $(sed '$d' "$M" | $WSUM | cut -d' ' -f1)" ] || { echo "the save's manifest is itself cut short"; return 1; }"#.to_string(),
        "}".to_string(),
        "whole_trees() {".to_string(),
        r#"  grep '^tree ' "$M" | while read -r _ n t; do now=$(wf "$t" | wc -l | tr -d ' '); [ "$now" = "$n" ] || { echo "$t held $n files at the save and holds $now"; exit 1; }; new=$(wnew "$t" "$M.at"); [ -z "$new" ] || { echo "$new was written after the disk was synced for the save"; exit 1; }; done || return 1"#.to_string(),
        "}".to_string(),
        r#"whole_hashes() { wdiff | while IFS= read -r p; do echo "$p is not what was saved"; exit 1; done || return 1; }"#.to_string(),
        "whole_stores() {".to_string(),
        r#"  grep '^store ' "$M" | while read -r _ s; do new=$(find "$s" \( -newer "$M.at" -o -cnewer "$M.at" \) -print -quit 2>/dev/null); [ -z "$new" ] || { echo "the data store at $s was written after the disk was synced for the save ($new)"; exit 1; }; done || return 1"#.to_string(),
        "}".to_string(),
        "whole() { whole_closed && whole_trees && whole_hashes && whole_stores; }".to_string(),
        "whole_copy() {".to_string(),
        "  whole_closed || return 1".to_string(),
        "  wdiff | while IFS= read -r p; do".to_string(),
        r#"    if [ -e "$p" ]; then own=$(find "$p" -maxdepth 0 \( -newer "$M.at" -o -cnewer "$M.at" \) -print 2>/dev/null); else own=$(find "$(dirname "$p")" -maxdepth 0 \( -newer "$M.at" -o -cnewer "$M.at" \) -print 2>/dev/null); [ -e "$(dirname "$p")" ] || own=gone; fi"#.to_string(),
        r#"    [ -n "$own" ] || { echo "$p is not what was saved, and nothing wrote it since the save"; exit 1; }"#.to_string(),
        "  done || return 1".to_string(),
        "}".to_string(),
        r#"whole_images() { line=$(grep '^images ' "$M" 2>/dev/null); [ -z "$line" ] || [ "$line" = "$(wimgline)" ] || { echo "Docker's images are not the ones that were saved"; return 1; }; }"#.to_string(),
    ]
    .join("\n")
}

/// Shell run in the SOURCE once the platform acknowledged the capture: `whole=ok`, or
/// `whole=<why>` and exit 48. The take's manifest and mark are removed whatever the answer.
pub fn whole_after_shell(slug: &str, vouched: &Vouched, file: &str) -> String {
    let ran = if vouched.stores.is_empty() {
        String::new()
    } else {
        format!(
            "ran=$(docker ps --filter status=running --filter label=com.docker.compose.project={slug} --format '{{{{.Names}}}}' 2>/dev/null | grep -v -- '-railway-router-' | head -1); [ -z \"$ran\" ] || why=\"the container $ran was running while a disk with data was taken\"\n"
        )
    };
    let steps = r#"[ -n "$why" ] || for s in closed trees hashes stores images; do T=$(wt); if why=$(whole_$s); then why=; echo "${s}_ms=$(wms $T)" >&2; else echo "${s}_ms=$(wms $T)" >&2; [ -n "$why" ] || why="the check of the disk ($s) failed without saying why"; break; fi; done"#;
    format!(
        "{}\nwhy=\nT=$(wt)\n{ran}echo \"ran_ms=$(wms $T)\" >&2\n{steps}\nrm -f \"$M\" \"$M.at\"\n[ -z \"$why\" ] && echo \"whole=ok\" || {{ echo \"whole=$why\"; exit 48; }}",
        whole_test(file)
    )
}

/// Every take's manifest on the disk but this one's: a clone that is vouched for keeps none of
/// its source's other takes, which vouch for nothing here.
fn others_removed(file: &str) -> String {
    let w = sh_word(&whole_of(file));
    format!(
        r#"for o in {w} {w}.at {w}.save.* {w}.clone.* {w}.capture.*; do case "$o" in "$M"|"$M.at") ;; *) rm -f "$o" ;; esac; done"#
    )
}

/// Shell run in a CLONE by `/rebind`: its own disk against the manifest its source wrote under
/// the take's seal. `whole=ok`, or `whole=<why>` and exit 48.
pub fn whole_copy_shell(file: &str) -> String {
    format!(
        "{}\nif why=$(whole_copy); then {}; echo \"whole=ok\"; else echo \"whole=$why\"; exit 48; fi",
        whole_test(file),
        others_removed(file)
    )
}

/// `/rebind`'s check of this clone's own disk: the clone take's manifest, 120 s at most.
pub async fn check_copy(project: &Path, take: &Take) -> TakeChecked {
    let shell = whole_copy_shell(&copy_manifest_file(project, &take.token));
    take_checked(&run_take_shell(&shell, Duration::from_secs(120)).await)
}

/// How a take's shell ended.
#[derive(Debug, Clone, Default)]
pub struct ShellRan {
    pub status: i32,
    pub out: String,
    pub ms: u64,
    pub timed_out: bool,
}

/// Runs one shell, awaited, bounded: stdout and stderr together, killed at the bound.
pub async fn run_take_shell(script: &str, timeout: Duration) -> ShellRan {
    use tokio::io::AsyncReadExt;
    let began = Instant::now();
    let child = tokio::process::Command::new("sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            return ShellRan {
                status: 127,
                out: error.to_string(),
                ms: began.elapsed().as_millis() as u64,
                timed_out: false,
            };
        }
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    // Both streams into one text, in the order each arrives in its own stream.
    let read = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let a = async {
            if let Some(s) = stdout.as_mut() {
                // What the pipe gave before it failed is what the shell said.
                let _ = s.read_to_end(&mut out).await;
            }
        };
        let b = async {
            if let Some(s) = stderr.as_mut() {
                // What the pipe gave before it failed is what the shell said.
                let _ = s.read_to_end(&mut err).await;
            }
        };
        tokio::join!(a, b);
        // A wait that fails is a failed run (exit 1).
        let status = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
        let mut text = String::from_utf8_lossy(&out).to_string();
        text.push_str(&String::from_utf8_lossy(&err));
        (status, text)
    };
    match tokio::time::timeout(timeout, read).await {
        Ok((status, out)) => ShellRan {
            status,
            out,
            ms: began.elapsed().as_millis() as u64,
            timed_out: false,
        },
        // The child is dropped and killed (`kill_on_drop`).
        Err(_) => ShellRan {
            status: 1,
            out: String::new(),
            ms: began.elapsed().as_millis() as u64,
            timed_out: true,
        },
    }
}

/// What writing a take's manifest came to. Field order is part of the reply's shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TakeWritten {
    pub ok: bool,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub total_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_ms: Option<u64>,
    pub still_look_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<BTreeMap<String, u64>>,
}

/// `<name>_ms=<n>` lines, each whole on its own line.
fn timed_lines(out: &str) -> Vec<(String, u64)> {
    out.split('\n')
        .filter_map(|line| {
            let (name, ms) = line.split_once("_ms=")?;
            let first = name.chars().next()?;
            let named = first.is_ascii_lowercase()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !named || ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // A step whose time does not parse is left out.
            Some((name.to_string(), ms.parse().ok()?))
        })
        .collect()
}

fn last_line(out: &str) -> String {
    out.trim()
        .split('\n')
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `takeWritten`: the manifest shell's run, and the manifest's first line read back from `file`.
pub fn take_written(ran: &ShellRan, file: &str, still_look_s: f64) -> TakeWritten {
    let timed = timed_lines(&ran.out);
    let whole_ms = timed.iter().find(|(n, _)| n == "whole").map(|(_, ms)| *ms);
    let moving = ran
        .out
        .split('\n')
        .find_map(|l| l.strip_prefix("whole=moving "))
        .map(String::from);
    let split: BTreeMap<String, u64> = timed.into_iter().filter(|(n, _)| n != "whole").collect();
    // A manifest that is missing or unreadable is no manifest: the take is not ok.
    let first_line = std::fs::read_to_string(file)
        .ok()
        .map(|t| t.split('\n').next().unwrap_or("").to_string());
    let ok = ran.status == 0
        && whole_ms.is_some()
        && first_line.as_deref().is_some_and(|l| !l.is_empty())
        && Path::new(&format!("{file}.at")).exists();
    let last = last_line(&ran.out);
    let reason = if ok {
        None
    } else if ran.timed_out {
        Some("not finished in its time".to_string())
    } else if ran.status == 47 {
        Some(format!(
            "the disk was still being written ({})",
            moving.unwrap_or(last)
        ))
    } else if ran.status == 0 {
        Some("the shell ended well and the manifest is not there".to_string())
    } else if last.is_empty() {
        Some(format!("exit {}", ran.status))
    } else {
        Some(format!("exit {} ({})", ran.status, chars(&last, 200)))
    };
    TakeWritten {
        ok,
        file: file.to_string(),
        first_line: if ok { first_line } else { None },
        reason,
        total_ms: ran.ms,
        still_ms: whole_ms.map(|w| ran.ms.saturating_sub(w)),
        whole_ms,
        still_look_s,
        split: if split.is_empty() { None } else { Some(split) },
    }
}

/// What the source's after-check of a take said (`TakeChecked`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TakeChecked {
    pub ok: bool,
    pub said: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub ms: u64,
}

/// `takeChecked`: the shell's last `whole=` line is the verdict, word for word.
pub fn take_checked(ran: &ShellRan) -> TakeChecked {
    let said = ran
        .out
        .trim()
        .split('\n')
        .rfind(|l| l.starts_with("whole="))
        .unwrap_or("")
        .to_string();
    if ran.status == 0 && said == "whole=ok" {
        return TakeChecked {
            ok: true,
            said,
            why: None,
            ms: ran.ms,
        };
    }
    let why = if said.starts_with("whole=") && said != "whole=ok" {
        said["whole=".len()..].to_string()
    } else if ran.timed_out {
        "the check did not finish in its time".to_string()
    } else {
        let last = ran.out.trim().split('\n').next_back().unwrap_or("");
        if ran.out.trim().is_empty() {
            format!("the check ended with {} and no verdict", ran.status)
        } else {
            format!(
                "the check ended with {} and no verdict ({})",
                ran.status,
                chars(last, 200)
            )
        }
    };
    let said = if !said.is_empty() && said != "whole=ok" {
        said
    } else {
        format!("whole={why}")
    };
    TakeChecked {
        ok: false,
        said,
        why: Some(why),
        ms: ran.ms,
    }
}

/// Writes a take's manifest under the seal in force: the take's own file, the
/// stores asked or the daemon's own (`default_stores`), the short look of a sealed take.
pub async fn write_take(
    machine_id: &str,
    project: &Path,
    take: &Take,
    default_stores: &[String],
) -> TakeWritten {
    let file = take_manifest_file(project, take);
    let stores = take
        .stores
        .clone()
        .unwrap_or_else(|| default_stores.to_vec());
    let shell = whole_write_shell(
        machine_id,
        kind_word(take.kind),
        &vouched_for(project, kind_word(take.kind), &stores),
        120,
        &file,
        TAKE_STILL_S,
    );
    take_written(
        &run_take_shell(&shell, Duration::from_secs(300)).await,
        &file,
        TAKE_STILL_S,
    )
}

/// The after-check of one take (served by `/adopt-check`).
pub async fn check_take(
    slug: &str,
    project: &Path,
    take: &Take,
    default_stores: &[String],
) -> TakeChecked {
    let stores = take
        .stores
        .clone()
        .unwrap_or_else(|| default_stores.to_vec());
    let shell = whole_after_shell(
        slug,
        &vouched_for(project, kind_word(take.kind), &stores),
        &take_manifest_file(project, take),
    );
    take_checked(&run_take_shell(&shell, Duration::from_secs(120)).await)
}

/// The stores a take vouches for when the asker names none: every mounted directory of the plan's volumes,
/// then Docker's volume directory, as Docker says it ([`docker_volumes`]).
pub fn take_stores(host_paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = Vec::new();
    for path in host_paths {
        if !seen.contains(&path) {
            seen.push(path);
        }
    }
    seen.extend(docker_volumes());
    seen
}

// ---- routes ------------------------------------------------------------------------------------------------

/// The caller's seed record (`<--records-dir>/seed.json`, names.rs); `None` without the flag.
pub fn seed_file_of(_root: &Path) -> Option<PathBuf> {
    super::names::record(super::names::SEED_RECORD)
}

/// `branchNow`: the branch HEAD names, `"HEAD"` when detached, `""` with no repository.
/// Read from `.git/HEAD` with no child process: every reply carries it. (The scaffold's.)
pub fn branch_now(root: &Path) -> String {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_file() {
        // A worktree or submodule: `gitdir: <path>`.
        match std::fs::read_to_string(&dot_git) {
            Ok(text) => match text.trim().strip_prefix("gitdir: ") {
                Some(dir) => root.join(dir),
                None => return String::new(),
            },
            Err(_) => return String::new(),
        }
    } else {
        dot_git
    };
    match std::fs::read_to_string(git_dir.join("HEAD")) {
        Ok(head) => match head.trim().strip_prefix("ref: refs/heads/") {
            Some(branch) => branch.to_string(),
            None => "HEAD".to_string(),
        },
        Err(_) => String::new(),
    }
}

/// `/git { diff?, paths?, diffBytes? }`: the facts, and the verified state spread after them. `where` is put
/// first by the caller. Read only. `Err`: the request does not read (serde's words).
pub async fn git_route(
    root: PathBuf,
    base: Option<String>,
    body: Value,
    verified_state: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let ask: GitAsk = serde_json::from_value(body)
        .map_err(|error| format!("the request does not read: {error}"))?;
    let facts = tokio::task::spawn_blocking(move || git_facts(&root, base.as_deref(), &ask))
        .await
        .unwrap_or_default();
    let mut reply = match serde_json::to_value(facts) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    reply.extend(verified_state);
    Ok(reply)
}

#[cfg(test)]
mod tests;
