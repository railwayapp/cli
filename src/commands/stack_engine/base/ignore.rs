//! Which paths of a project count as its own: what the engine never treats as part of a workspace, and
//! `.gitignore` with git's semantics, `.git/info/exclude` and the user's global excludes included. Used by the file
//! routes, the watcher and the build records.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use crate::commands::stack_engine::base::lock::LockAnyway;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::Regex;

use super::pattern;
use super::workspace_path::secret_file;

// ---- which files count ----------------------------------------------------------------------------------------

/// Directories never part of a project.
const NEVER_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".hg",
    ".svn",
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "dist",
    ".next",
    ".nuxt",
    ".output",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".cache",
    ".vercel",
    "coverage",
    ".idea",
];

static TEMP_FILE: LazyLock<Regex> = LazyLock::new(|| {
    pattern::compile(
        r"^(\.DS_Store|Thumbs\.db|4913|\.railway-edit-.*|.*~|.*\.sw[a-p]|.*\.swx|\.#.*|#.*#|.*\.tmp|.*\.tmp-[0-9]+(\.[0-9]+)?|.*\.tmp\.[0-9]+(\.[0-9]+)?|.*___jb_(tmp|old)___|\.goutputstream-.*|.*\.crswap|.*\.orig|.*\.rej)$",
    )
});

/// Never part of the project, whatever .gitignore says.
pub fn never_part(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    if path == ".railway/local" || path.starts_with(".railway/local/") {
        return true;
    }
    if parts.iter().any(|part| NEVER_DIRS.contains(part)) {
        return true;
    }
    TEMP_FILE.is_match(parts.last().copied().unwrap_or(""))
}

/// The rules of one .gitignore (or exclude file), as git reads them. A line git cannot use as a pattern (an unclosed
/// `[`, a reversed range) matches nothing and is skipped; the rest of the file still counts.
fn rules_of(text: &str) -> Gitignore {
    // Paths are always given relative to the file's own directory, so its root is only a name.
    let mut builder = GitignoreBuilder::new("/");
    for line in text.lines() {
        // A line that is not a pattern git can read is skipped, as git skips it.
        let _ = builder.add_line(None, line);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// The last rule of `rules` that matches `path` (relative to their file's directory) decides, if one does.
fn decide(ignored: &mut bool, rules: &Gitignore, path: &str, is_directory: bool) {
    match rules.matched(path, is_directory) {
        ignore::Match::Ignore(_) => *ignored = true,
        ignore::Match::Whitelist(_) => *ignored = false,
        ignore::Match::None => {}
    }
}

/// Reads a .gitignore by its path relative to the root.
pub type ReadGitignore = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// `IgnoreOptions`.
#[derive(Default)]
pub struct IgnoreOptions {
    /// Also leave out files that look like they hold secrets.
    pub secrets: bool,
    /// Leave .gitignore out of it.
    pub no_gitignore: bool,
    /// Tar-style patterns: `./x` anchored at the top, `x` or `x/y` at any depth.
    pub patterns: Vec<String>,
    /// Paths that count even when .gitignore lists them.
    pub keep: Vec<String>,
    /// Reads a .gitignore (a relative path); the default reads from disk.
    pub read: Option<ReadGitignore>,
}

/// Left out by a tar-style pattern list.
pub fn excluded_by(path: &str, patterns: &[String]) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    patterns.iter().any(|pattern| {
        if let Some(anchored) = pattern.strip_prefix("./") {
            return path == anchored || path.starts_with(&format!("{anchored}/"));
        }
        let want: Vec<&str> = pattern.split('/').collect();
        (0..parts.len()).any(|at| {
            at + want.len() <= parts.len()
                && want
                    .iter()
                    .enumerate()
                    .all(|(i, piece)| parts.get(at + i) == Some(piece))
        })
    })
}

/// Answers "is this path left out?" for one project root, with git's semantics (the last
/// matching rule wins, `!` re-includes, nothing inside an ignored directory can be re-included).
pub struct Ignore {
    root: PathBuf,
    options: IgnoreOptions,
    keep: HashSet<String>,
    // Send + Sync: the watcher (devmode) asks it from its own threads.
    files: Mutex<HashMap<String, Arc<Gitignore>>>,
    verdicts: Mutex<HashMap<String, bool>>,
    /// Git's whole rule, not only `.gitignore` files: the configured global excludes file
    /// (`core.excludesFile`, else `$XDG_CONFIG_HOME/git/ignore`), then the repository's `info/exclude`, read below
    /// every `.gitignore`; with the project root's path inside its repository. Found live: an agent's session log
    /// under /app/.agent-sessions, left out only by `.git/info/exclude`, raised a generation at every write.
    outer: Vec<Gitignore>,
    outer_prefix: String,
}

/// The files git reads `core.excludesFile` from for a project at `root`, each with its length and time: the system's,
/// the person's two, and every `.git/config` up from the root.
fn config_stamps(root: &Path) -> Vec<(PathBuf, Option<(u64, std::time::SystemTime)>)> {
    let mut files = vec![PathBuf::from("/etc/gitconfig")];
    if let Ok(home) = std::env::var("HOME") {
        files.push(Path::new(&home).join(".gitconfig"));
        files.push(Path::new(&home).join(".config/git/config"));
    }
    if let Some(xdg) = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|x| !x.is_empty())
    {
        files.push(Path::new(&xdg).join("git/config"));
    }
    files.extend(root.ancestors().map(|dir| dir.join(".git/config")));
    files
        .into_iter()
        .map(|file| {
            let stamp = fs::metadata(&file)
                .ok()
                .and_then(|m| Some((m.len(), m.modified().ok()?)));
            (file, stamp)
        })
        .collect()
}

/// git's `core.excludesFile` for `root`, asked of git again only when a config file it reads has changed: the file
/// routes make an [`Ignore`] for every request, and a git run for each was most of an idle engine's work.
fn configured_excludes_file(root: &Path) -> Option<String> {
    type Asked = (
        Vec<(PathBuf, Option<(u64, std::time::SystemTime)>)>,
        Option<String>,
    );
    static ASKED: LazyLock<Mutex<HashMap<PathBuf, Asked>>> = LazyLock::new(Mutex::default);
    let stamps = config_stamps(root);
    if let Some((was, answer)) = ASKED.lock_anyway().get(root)
        && *was == stamps
    {
        return answer.clone();
    }
    let answer = super::git_safe::read(
        root,
        &["config", "--get", "core.excludesFile"],
        std::time::Duration::from_secs(10),
    )
    .map(|out| out.trim().to_string());
    ASKED
        .lock_anyway()
        .insert(root.to_path_buf(), (stamps, answer.clone()));
    answer
}

/// The excludes git reads besides `.gitignore` files, for the project at `root`: (rule sets, lowest first; the
/// project's path inside its repository, `""` at the top or outside one).
fn outer_excludes(root: &Path) -> (Vec<Gitignore>, String) {
    let mut sets = Vec::new();
    // A missing or unreadable exclude file excludes nothing, as git reads it.
    let read = |path: &Path| fs::read_to_string(path).ok().filter(|t| !t.is_empty());
    // No git, or not a repository: there are no repository-wide excludes.
    let global = configured_excludes_file(root)
        .filter(|p| !p.is_empty())
        .map(|p| match p.strip_prefix("~/") {
            Some(rest) => std::env::var("HOME")
                .map(|h| Path::new(&h).join(rest))
                .unwrap_or_else(|_| PathBuf::from(&p)),
            None => PathBuf::from(p),
        })
        .or_else(|| {
            std::env::var("XDG_CONFIG_HOME")
                // XDG_CONFIG_HOME not set: git's default place is used.
                .ok()
                .filter(|x| !x.is_empty())
                .map(|x| Path::new(&x).join("git/ignore"))
                .or_else(|| {
                    std::env::var("HOME")
                        .ok()
                        .map(|h| Path::new(&h).join(".config/git/ignore"))
                })
        });
    if let Some(text) = global.as_deref().and_then(read) {
        sets.push(rules_of(&text));
    }
    // The repository's top: the nearest directory up from the root that holds `.git`.
    let mut top = Some(root);
    while let Some(dir) = top {
        if dir.join(".git").exists() {
            break;
        }
        top = dir.parent();
    }
    let Some(top) = top else {
        return (sets, String::new());
    };
    let dot_git = top.join(".git");
    let git_dir = if dot_git.is_dir() {
        Some(dot_git)
    } else {
        // A worktree: `gitdir: <path>`, whose `commondir` names the repository's own git directory.
        read(&dot_git)
            .and_then(|t| {
                t.trim()
                    .strip_prefix("gitdir:")
                    .map(|p| PathBuf::from(p.trim()))
            })
            .map(|g| match read(&g.join("commondir")) {
                Some(common) => g.join(common.trim()),
                None => g,
            })
    };
    if let Some(text) = git_dir.and_then(|g| read(&g.join("info").join("exclude"))) {
        sets.push(rules_of(&text));
    }
    let prefix = root
        .strip_prefix(top)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    (sets, prefix)
}

impl Ignore {
    pub fn new(root: &Path) -> Self {
        Self::with_options(root, IgnoreOptions::default())
    }

    pub fn with_options(root: &Path, options: IgnoreOptions) -> Self {
        let keep = options.keep.iter().cloned().collect();
        let (outer, outer_prefix) = if options.no_gitignore || options.read.is_some() {
            (Vec::new(), String::new())
        } else {
            outer_excludes(root)
        };
        Self {
            root: root.to_path_buf(),
            options,
            keep,
            files: Mutex::default(),
            verdicts: Mutex::default(),
            outer,
            outer_prefix,
        }
    }

    fn rules_in(&self, directory: &str) -> Arc<Gitignore> {
        if let Some(rules) = self.files.lock_anyway().get(directory) {
            return rules.clone();
        }
        let file = if directory.is_empty() {
            ".gitignore".to_string()
        } else {
            format!("{directory}/.gitignore")
        };
        let text = if self.options.no_gitignore {
            None
        } else if let Some(read) = &self.options.read {
            read(&file)
        } else {
            fs::read(self.root.join(&file))
                // A .gitignore that cannot be read ignores nothing, as git reads it.
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        };
        let rules = Arc::new(rules_of(text.as_deref().unwrap_or_default()));
        self.files
            .lock_anyway()
            .insert(directory.to_string(), rules.clone());
        rules
    }

    fn git_ignored(&self, path: &str, is_directory: bool) -> bool {
        let mut ignored = false;
        // Below every `.gitignore`: the global excludes, then `info/exclude`, at the repository's top.
        if !self.outer.is_empty() {
            let full = if self.outer_prefix.is_empty() {
                path.to_string()
            } else {
                format!("{}/{path}", self.outer_prefix)
            };
            for rules in &self.outer {
                decide(&mut ignored, rules, &full, is_directory);
            }
        }
        let parts: Vec<&str> = path.split('/').collect();
        for depth in 0..parts.len() {
            let Some((base, relative)) = parts.split_at_checked(depth) else {
                continue;
            };
            let (base, relative) = (base.join("/"), relative.join("/"));
            decide(&mut ignored, &self.rules_in(&base), &relative, is_directory);
        }
        ignored
    }

    /// True when `path` (relative, `/`-separated; it need not exist) is left out.
    pub fn ignored(&self, path: &str, is_directory: bool) -> bool {
        if path.is_empty() || path == "." {
            return false;
        }
        if never_part(path) {
            return true;
        }
        if !self.options.patterns.is_empty() && excluded_by(path, &self.options.patterns) {
            return true;
        }
        if self.keep.contains(path) {
            return self.options.secrets && secret_file(path);
        }
        if self.options.secrets && !is_directory && secret_file(path) {
            return true;
        }
        // An ignored directory hides everything below it.
        let parts: Vec<&str> = path.split('/').collect();
        for depth in 1..=parts.len() {
            let prefix = parts.get(..depth).unwrap_or_default().join("/");
            let as_directory = depth < parts.len() || is_directory;
            let key = format!("{}:{prefix}", if as_directory { "d" } else { "f" });
            let cached = self.verdicts.lock_anyway().get(&key).copied();
            let verdict = match cached {
                Some(v) => v,
                None => {
                    let v = self.git_ignored(&prefix, as_directory);
                    self.verdicts.lock_anyway().insert(key, v);
                    v
                }
            };
            if verdict {
                return !(depth == parts.len() && self.keep.contains(path));
            }
        }
        false
    }
}

/// V8's words for a pattern that does not compile, where the `regex` crate's error has a counterpart
/// (`Invalid regular expression: /<source>/: <reason>`); the crate's own words otherwise (look-around and
/// back-references, which V8 accepts and this crate does not).
pub fn js_regex_error(source: &str, error: &str) -> String {
    const V8: [(&str, &str); 6] = [
        ("unclosed group", "Unterminated group"),
        ("unopened group", "Unmatched ')'"),
        ("unclosed character class", "Unterminated character class"),
        (
            "repetition operator missing expression",
            "Nothing to repeat",
        ),
        (
            "incomplete escape sequence, reached end of pattern prematurely",
            "\\ at end of pattern",
        ),
        (
            "invalid character class range",
            "Range out of order in character class",
        ),
    ];
    match V8
        .iter()
        .find(|(rust, _)| error.contains(&format!("error: {rust}")))
    {
        Some((_, v8)) => format!("Invalid regular expression: /{source}/: {v8}"),
        None => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The engine's state, dependencies, build output and editor droppings are never part of the project.
    #[test]
    fn never_part_of_the_project() {
        for path in [
            ".railway/local",
            ".railway/local/state.json",
            "node_modules/x/index.js",
            "apps/api/node_modules/y.js",
            ".git/HEAD",
            "apps/web/.next/cache/a",
            "apps/web/dist/app.js",
            "__pycache__/m.pyc",
            ".venv/bin/python",
            "apps/api/src/index.ts~",
            "apps/api/src/.index.ts.swp",
            "apps/api/src/4913",
            "apps/api/.#index.ts",
            "apps/api/#index.ts#",
            ".DS_Store",
            "apps/api/src/index.ts.tmp-4242",
            "apps/api/src/index.ts.tmp-4242.7",
            "apps/api/src/.railway-edit-4242-7",
        ] {
            assert!(never_part(path), "{path}");
        }
        for path in [
            ".railway/railway.ts",
            ".railway/local.env",
            ".railway/functions/hello.ts",
            "apps/api/src/index.ts",
            "apps/api/package.json",
            "distribution/readme.md",
            "localfile",
            "apps/api/src/build/x.ts",
        ] {
            assert!(!never_part(path), "{path}");
        }
    }

    fn reading(files: &'static [(&'static str, &'static str)]) -> IgnoreOptions {
        IgnoreOptions {
            read: Some(Box::new(move |path: &str| {
                files
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, t)| t.to_string())
            })),
            ..IgnoreOptions::default()
        }
    }

    // .gitignore: basenames, anchors, directories, globs, double stars and negation, with git's semantics.
    #[test]
    fn gitignore_semantics() {
        let ignore = Ignore::with_options(
            Path::new("/x"),
            reading(&[
                (
                    ".gitignore",
                    "# comment\n*.log\n/build\ntmp/\ndocs/**/*.pdf\n!keep.log\n**/generated\nfoo/bar.txt\nsecret-[0-9].txt\n",
                ),
                (
                    "apps/api/.gitignore",
                    "local-only.ts\n!important.log\n/out\n",
                ),
            ]),
        );
        let i = |path: &str| ignore.ignored(path, false);
        assert!(i("a.log"));
        assert!(i("deep/down/a.log"));
        assert!(!i("keep.log"), "negated");
        assert!(ignore.ignored("build", true));
        assert!(i("build/x.js"), "below an ignored directory");
        assert!(!i("src/build/x.js"), "/build is anchored at the top");
        assert!(!i("tmp"), "tmp/ names a directory, not a file");
        assert!(ignore.ignored("tmp", true));
        assert!(i("a/tmp/file"));
        assert!(i("docs/a/b/c.pdf"));
        assert!(i("docs/c.pdf"), "**/ matches zero directories");
        assert!(!i("other/c.pdf"));
        assert!(i("x/y/generated/z.ts"));
        assert!(i("foo/bar.txt"));
        assert!(!i("a/foo/bar.txt"), "a pattern with a slash is anchored");
        assert!(i("secret-7.txt"));
        assert!(!i("secret-x.txt"));
        assert!(i("apps/api/local-only.ts"));
        assert!(!i("apps/web/local-only.ts"));
        assert!(
            !i("apps/api/important.log"),
            "re-included by the nested file"
        );
        assert!(i("apps/api/out/x"));
        assert!(!i("apps/api/src/out/x"));
    }

    // A watcher never loops on its own output: state, dependencies and ignored files are left out however they are
    // asked about.
    #[test]
    fn ignored_however_asked() {
        let mut options = reading(&[(".gitignore", "generated/\n*.sqlite\n.railway/local.env\n")]);
        options.keep = vec![".railway/local.env".into()];
        let ignore = Ignore::with_options(Path::new("/x"), options);
        for path in [
            ".railway/local/events.ndjson",
            ".railway/local/router/site/_railway/state.json",
            ".railway/local/build/api.log",
            "node_modules/.package-lock.json",
            "generated/client.ts",
            "data/dev.sqlite",
            "apps/api/src/index.ts~",
        ] {
            assert!(ignore.ignored(path, false), "{path}");
        }
        assert!(!ignore.ignored(".railway/railway.ts", false));
        assert!(!ignore.ignored("apps/api/src/index.ts", false));
        assert!(!ignore.ignored(".railway/local.env", false));
    }
}

#[cfg(test)]
mod outer_excludes_tests {
    use super::*;

    // Ignored as git ignores it: `.git/info/exclude` too (found live: an agent's session log under
    // /app/.agent-sessions, excluded only there, raised a generation at every write), at the repository's top and for
    // a project in a subdirectory of it; a `.gitignore` still re-includes over it.
    #[test]
    fn info_exclude_is_read_as_git_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        std::fs::create_dir_all(top.join(".git/info")).unwrap();
        std::fs::write(top.join(".git/info/exclude"), "# git ls-files --others --exclude-from=.git/info/exclude\n.agent-sessions/\n*.scratch\n").unwrap();
        let ignore = Ignore::new(top);
        assert!(ignore.ignored(".agent-sessions", true));
        assert!(ignore.ignored("notes.scratch", false));
        assert!(ignore.ignored("src/deep/notes.scratch", false));
        assert!(!ignore.ignored("src/index.ts", false));
        // A project in a subdirectory of the repository: the rules are the repository's.
        std::fs::create_dir_all(top.join("app/src")).unwrap();
        std::fs::write(top.join(".git/info/exclude"), "app/.agent-sessions/\n").unwrap();
        let sub = Ignore::new(&top.join("app"));
        assert!(sub.ignored(".agent-sessions", true));
        assert!(!sub.ignored("src", true));
        // A .gitignore re-includes over info/exclude (it is read later).
        std::fs::write(top.join(".git/info/exclude"), "*.scratch\n").unwrap();
        std::fs::write(top.join(".gitignore"), "!keep.scratch\n").unwrap();
        let later = Ignore::new(top);
        assert!(later.ignored("other.scratch", false));
        assert!(!later.ignored("keep.scratch", false));
    }

    // git is asked for `core.excludesFile` again only when a config file it reads changed, and its new answer counts:
    // the file routes make the rules for every request.
    #[test]
    fn the_excludes_file_setting_is_asked_again_only_when_a_config_changed() {
        let dir = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&top)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        // No git here: nothing to ask.
        if !git(&["init", "-q"]) {
            return;
        }
        std::fs::write(top.join("first.ignore"), "*.one\n").unwrap();
        std::fs::write(top.join("second-longer.ignore"), "*.two\n").unwrap();
        let first = top.join("first.ignore");
        assert!(git(&[
            "config",
            "core.excludesFile",
            first.to_str().unwrap()
        ]));
        assert!(Ignore::new(&top).ignored("a.one", false));
        let stamps = config_stamps(&top);
        assert_eq!(
            config_stamps(&top),
            stamps,
            "nothing changed: the same stamps"
        );
        // A config of a different length: asked again, and the new file is the one read.
        let second = top.join("second-longer.ignore");
        assert!(git(&[
            "config",
            "core.excludesFile",
            second.to_str().unwrap()
        ]));
        let now = Ignore::new(&top);
        assert!(now.ignored("a.two", false));
        assert!(!now.ignored("a.one", false));
    }

    // Nested .gitignore files, a re-include across files and a file under an ignored directory, as git says: the
    // table holds git's answers, and when git is on this machine they are asked of it too.
    #[test]
    fn nested_files_negation_and_an_ignored_parent_as_git_says() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let write = |path: &str, text: &str| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write(".gitignore", "*.log\nbuild/\na-b\nx\\/y\n");
        write("app/.gitignore", "!keep.log\nlocal.txt\n");
        write("app/deep/.gitignore", "!local.txt\n");
        let table: &[(&str, bool, bool)] = &[
            ("a.log", false, true),
            ("app/keep.log", false, false),
            ("app/other.log", false, true),
            ("app/local.txt", false, true),
            ("app/deep/local.txt", false, false),
            ("build", true, true),
            ("build/out.js", false, true),
            ("src/a-b", false, true),
            ("x/y", false, true),
            ("src/index.ts", false, false),
        ];
        for (path, is_directory, _) in table {
            if !is_directory {
                write(path, "");
            }
        }
        let on_disk = root.clone();
        let ignore = Ignore::with_options(
            &root,
            IgnoreOptions {
                read: Some(Box::new(move |path: &str| {
                    std::fs::read_to_string(on_disk.join(path)).ok()
                })),
                ..IgnoreOptions::default()
            },
        );
        for (path, is_directory, git_says) in table {
            assert_eq!(ignore.ignored(path, *is_directory), *git_says, "{path}");
        }
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
        };
        // No git here: the table stands on its own.
        if !git(&["init", "-q"]).is_ok_and(|o| o.status.success()) {
            return;
        }
        for (path, _, git_says) in table {
            let asked = git(&["check-ignore", "-q", path]).unwrap();
            assert_eq!(asked.status.success(), *git_says, "git check-ignore {path}");
        }
    }
}
