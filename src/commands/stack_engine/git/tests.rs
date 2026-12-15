//! Tests of `git.rs`, in temporary repositories only.

use super::*;
use std::fs;

const T_ENV: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@t"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@t"),
];

fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("engine-test-")
        .tempdir()
        .unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

/// git as a person runs it, with an identity; panics with git's words.
fn g(cwd: &Path, args: &[&str]) -> String {
    let ran = git_in(cwd, args).envs(T_ENV).run();
    assert!(ran.ok, "git {args:?} in {}: {}", cwd.display(), ran.err);
    ran.out
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A checkout with two commits, a hook that fails, on `main`.
fn checkout(dir: &Path) -> PathBuf {
    let root = dir.join("checkout");
    fs::create_dir_all(&root).unwrap();
    g(&root, &["init", "-q", "-b", "main"]);
    write(&root.join(".gitignore"), "node_modules\ndist/\n");
    write(&root.join("app.js"), "console.log(1)\n");
    write(&root.join("gone.js"), "to be deleted\n");
    g(&root, &["add", "-A"]);
    g(&root, &["commit", "-q", "-m", "first"]);
    write(&root.join("lib.js"), "export const a = 1\n");
    g(&root, &["add", "-A"]);
    g(&root, &["commit", "-q", "-m", "second"]);
    root
}

// ---- secrets ------------------------------------------------------------------------------------------------

/// Files that hold secrets by name are recognised, and committed templates are not (the rule the snapshot and
/// the seed share); an untracked key file counts only if it holds a private key.
#[test]
fn secret_names() {
    for yes in [
        ".env",
        ".env.local",
        "prod.env",
        ".envrc",
        "a/b/.env.production",
        "x.pem",
        "id_rsa",
        ".netrc",
        "credentials.json",
        "service-account-1.json",
        ".aws/credentials",
        "k/.aws/credentials",
        "Cert.KEY",
    ] {
        assert!(secret_file(yes), "{yes}");
    }
    for no in [
        ".env.example",
        ".env.sample",
        "x.env.template",
        ".env.dist",
        ".env.defaults",
        "app.js",
        "env",
        ".env.",
        "README.md",
    ] {
        assert!(!secret_file(no), "{no}");
    }
    let (_t, dir) = scratch();
    write(&dir.join("cert.pem"), "-----BEGIN CERTIFICATE-----\n");
    // A private key's first line, spelled in parts so the source holds no key-shaped literal.
    write(
        &dir.join("rsa.key"),
        concat!("-----BEGIN RSA ", "PRIVATE", " KEY-----\n"),
    );
    assert!(!secret_untracked(&dir, "cert.pem"));
    assert!(secret_untracked(&dir, "rsa.key"));
    assert!(
        secret_untracked(&dir, "missing.key"),
        "unreadable counts as a secret"
    );
}

// ---- snapshot -------------------------------------------------------------------------------------------------

/// A workspace as a machine has it: a clone of the user's checkout, on `branch`.
fn seeded(dir: &Path, branch: &str) -> PathBuf {
    let root = checkout(dir);
    let project = dir.join("box/work/app");
    fs::create_dir_all(project.parent().unwrap()).unwrap();
    g(
        dir,
        &[
            "clone",
            "-q",
            &root.to_string_lossy(),
            &project.to_string_lossy(),
        ],
    );
    g(&project, &["checkout", "-q", "-B", branch]);
    g(&project, &["config", "user.name", "agent"]);
    g(&project, &["config", "user.email", "agent@example.invalid"]);
    project
}

/// An untracked secret-named file is in no snapshot, and is named; the commit has HEAD as parent, the
/// generation in its message, the engine's own identity, never `.railway/local`; the user's index is untouched and
/// no hook runs.
#[test]
fn a_snapshot_and_its_commit() {
    let (_t, dir) = scratch();
    let project = seeded(&dir, "main");
    write(
        &project.join(".git/hooks/pre-commit"),
        "#!/bin/sh\necho ran > hook-ran\nexit 1\n",
    );
    write(&project.join(".env"), "TOKEN=not-a-real-secret\n");
    write(&project.join("code.js"), "ok\n");
    write(&project.join(".railway/local/state.json"), "{}\n");
    let index_before = fs::read(project.join(".git/index")).unwrap();
    let state = dir.join("state");
    let mut options = SnapshotOptions::new(&state);
    options.generation = Some(3);
    let taken = take_snapshot(&project, &options);
    assert_eq!(taken.error, None);
    assert_eq!(taken.left_out, vec![".env".to_string()]);
    assert_eq!(taken.reference.as_deref(), Some("refs/railway/wip/main"));
    let commit = taken.commit.clone().unwrap();
    assert_eq!(
        g(&project, &["rev-parse", &format!("{commit}^")]),
        g(&project, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        g(
            &project,
            &["log", "-1", "--format=%s|%an <%ae>|%cn", &commit]
        ),
        "railway: work in progress on main (generation 3)|railway stack <dev@railway.invalid>|railway stack"
    );
    let files = g(&project, &["ls-tree", "-r", "--name-only", &commit]);
    assert!(files.contains("code.js") && !files.contains(".env") && !files.contains(".railway"));
    assert_eq!(
        fs::read(project.join(".git/index")).unwrap(),
        index_before,
        "the user's index is not touched"
    );
    assert!(!project.join("hook-ran").exists() && !state.join("snapshot.index").exists());
    // Asked again with nothing changed: the same commit, no new one.
    assert_eq!(take_snapshot(&project, &options).commit, Some(commit));
}

/// The wip ref is deleted when the tree equals HEAD's; gone branches' snapshots are
/// dropped first (`wip` and `wip/main` never collide); a detached HEAD gets no snapshot.
#[test]
fn snapshot_drops_and_deletes() {
    let (_t, dir) = scratch();
    let project = seeded(&dir, "main");
    let state = dir.join("state");
    let options = SnapshotOptions::new(&state);
    g(&project, &["checkout", "-q", "-b", "wip/main"]);
    write(&project.join("a.txt"), "in progress\n");
    assert!(take_snapshot(&project, &options).commit.is_some());
    g(&project, &["stash", "-q", "-u"]);
    g(&project, &["checkout", "-q", "main"]);
    g(&project, &["branch", "-q", "-D", "wip/main"]);
    g(&project, &["checkout", "-q", "-b", "wip"]);
    write(&project.join("b.txt"), "on wip\n");
    let taken = take_snapshot(&project, &options);
    assert_eq!(taken.error, None);
    assert_eq!(taken.dropped, vec!["refs/railway/wip/wip/main".to_string()]);
    assert_eq!(taken.reference.as_deref(), Some("refs/railway/wip/wip"));
    // Committed: nothing in progress, the snapshot goes.
    g(&project, &["add", "-A"]);
    g(&project, &["commit", "-q", "-m", "done"]);
    let clean = take_snapshot(&project, &options);
    assert_eq!((clean.commit.clone(), clean.error.clone()), (None, None));
    assert!(
        !git_in(
            &project,
            &["rev-parse", "-q", "--verify", "refs/railway/wip/wip"]
        )
        .run()
        .ok
    );
    // Detached: no snapshot.
    g(&project, &["checkout", "-q", "--detach"]);
    write(&project.join("c.txt"), "x\n");
    let detached = take_snapshot(&project, &options);
    assert_eq!(
        (detached.branch.as_str(), detached.commit.is_none()),
        ("", true)
    );
    // No repository.
    assert_eq!(take_snapshot(&dir, &options), SnapshotResult::default());
}

// ---- /git ----------------------------------------------------------------------------------------------------

#[test]
fn git_facts_read_only_and_cut() {
    let (_t, dir) = scratch();
    let project = seeded(&dir, "main");
    let base = g(&project, &["rev-parse", "HEAD"]);
    write(&project.join("one.js"), "1\n");
    g(&project, &["add", "-A"]);
    g(&project, &["commit", "-q", "-m", "one"]);
    g(&project, &["mv", "lib.js", "lib2.js"]);
    write(&project.join("app.js"), &"x".repeat(5000));
    let facts = git_facts(
        &project,
        Some(&base),
        &GitAsk {
            diff: Some(true),
            paths: None,
            diff_bytes: Some(1000.0),
        },
    );
    assert_eq!(facts.branch, "main");
    assert_eq!(facts.base.as_deref(), Some(base.as_str()));
    assert_eq!(facts.commits.len(), 1);
    assert!(facts.commits[0].ends_with(" one"));
    assert!(
        facts.uncommitted.contains(&Uncommitted {
            code: "R ".into(),
            path: "lib2.js".into()
        }),
        "{:?}",
        facts.uncommitted
    );
    assert!(facts.uncommitted.contains(&Uncommitted {
        code: " M".into(),
        path: "app.js".into()
    }));
    assert_eq!(
        facts.uncommitted.len(),
        2,
        "a rename's source is not its own entry"
    );
    assert_eq!(facts.diff_cut, Some(true));
    assert_eq!(facts.diff.as_ref().unwrap().len(), 1000);
    assert!(facts.stat.contains("one.js"));
    // A base that is not a commit here is no base; paths that leave the workspace are dropped.
    let no_base = git_facts(
        &project,
        Some("zzz"),
        &GitAsk {
            paths: Some(vec!["../x".into(), "one.js".into()]),
            ..GitAsk::default()
        },
    );
    assert_eq!(no_base.base, None);
    assert!(no_base.commits.is_empty());
    let empty = git_facts(&dir, None, &GitAsk::default());
    assert_eq!(
        empty.error.as_deref(),
        Some("this workspace holds no git repository")
    );
    let shown = serde_json::to_value(&facts).unwrap();
    let keys: Vec<&String> = shown.as_object().unwrap().keys().collect();
    assert!(keys.iter().any(|k| *k == "diffCut") && !keys.iter().any(|k| *k == "error"));
}

#[test]
fn inside_path_rules() {
    assert_eq!(inside_path("a/./b//c"), Some("a/b/c".into()));
    for bad in ["", "../x", "/abs", "\\abs", ".git/config", "C:/x", "a/../b"] {
        assert_eq!(inside_path(bad), None, "{bad}");
    }
}

// ---- takes ----------------------------------------------------------------------------------------------------

/// The take shells run end to end with GNU or BSD tools (`find -printf` or `stat -f`, `sha256sum` or `shasum`).
/// Without Docker, `wimgline` fails and the manifest has no images line.
#[cfg(unix)]
#[tokio::test]
async fn take_shells_run_and_catch_a_write() {
    let (_t, dir) = scratch();
    let tree = dir.join("tree");
    write(&tree.join("a.txt"), "a\n");
    let file = dir.join("manifest.clone.t1").to_string_lossy().to_string();
    let vouched = Vouched {
        trees: vec![tree.to_string_lossy().to_string()],
        stores: vec![],
    };
    let ran = run_take_shell(
        &whole_write_shell("machine", "clone", &vouched, 10, &file, 0.2),
        Duration::from_secs(60),
    )
    .await;
    let written = take_written(&ran, &file, 0.2);
    assert!(written.ok, "{:?} {}", written.reason, ran.out);
    assert_eq!(written.first_line.as_deref(), Some("save machine clone"));
    let checked = take_checked(
        &run_take_shell(
            &whole_after_shell("app", &vouched, &file),
            Duration::from_secs(60),
        )
        .await,
    );
    assert!(checked.ok, "{}", checked.said);
    assert!(
        !Path::new(&file).exists(),
        "the take's manifest is removed after its check"
    );
    // Again, with a write after the mark: refused, and named.
    let ran = run_take_shell(
        &whole_write_shell("machine", "clone", &vouched, 10, &file, 0.2),
        Duration::from_secs(60),
    )
    .await;
    assert!(take_written(&ran, &file, 0.2).ok);
    std::thread::sleep(Duration::from_millis(1100));
    write(&tree.join("a.txt"), "changed\n");
    let checked = take_checked(
        &run_take_shell(
            &whole_after_shell("app", &vouched, &file),
            Duration::from_secs(60),
        )
        .await,
    );
    assert!(
        !checked.ok && checked.said.contains("a.txt"),
        "{}",
        checked.said
    );
}

/// `/rebind`'s copy check: the clone's own test, other takes removed only when it passes; a
/// copy whose take left no manifest is refused, and says so.
#[tokio::test]
async fn the_copy_check_refuses_a_disk_without_its_manifest() {
    let shell = whole_copy_shell("/w/template-whole.clone.t1");
    assert!(
        shell.contains("if why=$(whole_copy); then for o in"),
        "{shell}"
    );
    assert!(
        shell.ends_with(r#"echo "whole=ok"; else echo "whole=$why"; exit 48; fi"#),
        "{shell}"
    );
    let (_t, dir) = scratch();
    let file = dir
        .join("template-whole.clone.t1")
        .to_string_lossy()
        .to_string();
    let checked =
        take_checked(&run_take_shell(&whole_copy_shell(&file), Duration::from_secs(60)).await);
    assert!(!checked.ok);
    assert!(
        checked.why.as_deref().is_some_and(|why| why
            .starts_with("the manifest of this take is not on the disk (template-whole.clone.t1)")),
        "{:?}",
        checked.why
    );
}

// A clone's clean-up of other takes removes only the engine's own manifests beside its own: a project under a
// directory whose name holds `.save.` (or `.clone.`) never has files outside it removed.
#[test]
fn a_clone_removes_no_file_outside_its_own_manifests() {
    let (_t, root) = scratch();
    let project = root.join("site.save.d").join("app");
    let file = copy_manifest_file(&project, "t1");
    let machine = Path::new(&file).parent().unwrap().to_path_buf();
    fs::create_dir_all(&machine).unwrap();
    let outside = [
        root.join("site"),
        root.join("site.save.bak"),
        root.join("site.clone.x"),
        root.join("site.at"),
    ];
    for path in &outside {
        write(path, "the person's\n");
    }
    let other_take = machine.join("template-whole.save.old");
    write(&other_take, "another take\n");
    write(Path::new(&file), "this take\n");
    let shell = format!("M={}\n{}", sh_quote(&file), others_removed(&file));
    let ran = std::process::Command::new("sh")
        .arg("-c")
        .arg(&shell)
        .output()
        .unwrap();
    assert!(
        ran.status.success() || ran.status.code() == Some(1),
        "{ran:?}"
    );
    for path in &outside {
        assert!(path.exists(), "{} was removed", path.display());
    }
    assert!(!other_take.exists(), "the source's other take stays");
    assert!(
        Path::new(&file).exists(),
        "the clone's own manifest is kept"
    );
    // A name that is not one of the engine's own manifests removes nothing at all.
    assert_eq!(others_removed("/w/site.save.d/notes.clone.t1"), ":");
    assert_eq!(others_removed("/w/template-whole.clone.t-1"), ":");
}

// A take never writes through a link where its manifest goes (`.railway/local` planted as a link by a repository):
// it fails, and nothing is written where the link points.
#[tokio::test]
async fn a_take_never_writes_through_a_linked_state_directory() {
    let (_t, root) = scratch();
    let project = root.join("app");
    let elsewhere = root.join("elsewhere");
    fs::create_dir_all(project.join(".railway")).unwrap();
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, project.join(".railway/local")).unwrap();
    let file = copy_manifest_file(&project, "t1");
    let vouched = Vouched {
        trees: vec![project.join("src").to_string_lossy().into_owned()],
        stores: vec![],
    };
    let ran = run_take_shell(
        &whole_write_shell("m-1", "clone", &vouched, 5, &file, 0.2),
        Duration::from_secs(60),
    )
    .await;
    assert!(!take_written(&ran, &file, 0.2).ok, "{}", ran.out);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{}", ran.out);
}

// A machine id or a manifest's path is a value in the take's shell, never shell: `$(…)` in either is
// printed as it is, not run.
#[test]
fn the_take_shell_runs_nothing_it_is_given() {
    let vouched = Vouched {
        trees: Vec::new(),
        stores: Vec::new(),
    };
    let shell = whole_write_shell(
        "x$(echo ran)y",
        "clone",
        &vouched,
        1,
        "/tmp/a b/$(echo ran)",
        1.0,
    );
    let set_m = shell.lines().next().unwrap();
    let save = shell.lines().find(|l| l.contains("echo \"save ")).unwrap();
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{set_m}\nprintf '%s\\n' \"$M\"\n{save}\n}}"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "/tmp/a b/$(echo ran)\nsave x$(echo ran)y clone\n"
    );
}

// What a take vouches for comes from where the project is and from the user's home as the system says it: the
// project's own directory (not a fixed place named after its slug), the home's login files and cache.
#[test]
fn a_take_vouches_for_the_project_where_it_is_and_the_users_home() {
    let project = std::path::Path::new("/srv/checkouts/app");
    let vouched = vouched_for(project, "named", &["/srv/data".to_string()]);
    assert!(vouched.trees.contains(&"/srv/checkouts/app".to_string()));
    // Nothing beside the project is vouched for unless named with --snapshot-file.
    assert!(
        !vouched
            .trees
            .iter()
            .any(|t| t.starts_with("/srv/checkouts/."))
    );
    assert_eq!(vouched.stores, vec!["/srv/data".to_string()]);
    // Nothing of the user's home is read: no login file, unless a flag names it.
    if let Some(home) = dirs::home_dir() {
        assert!(
            !vouched
                .trees
                .iter()
                .any(|t| t.starts_with(&*home.to_string_lossy())),
            "{:?}",
            vouched.trees
        );
    }
    // Docker's volume directory is no store of a take unless a flag names it.
    assert_eq!(
        take_stores(["/srv/data".to_string()]),
        vec!["/srv/data".to_string()]
    );
    let automatic = vouched_for(project, "automatic", &["/srv/data".to_string()]);
    assert!(
        !automatic.trees.contains(&"/srv/checkouts/app".to_string()) && automatic.stores.is_empty()
    );
}
