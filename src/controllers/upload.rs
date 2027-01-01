use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use gzp::{ZBuilder, deflate::Gzip};
use ignore::WalkBuilder;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use synchronized_writer::SynchronizedWriter;
use tar::Builder;
use url::Url;

use crate::errors::RailwayError;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpResponse {
    pub deployment_id: String,
    pub url: String,
    pub logs_url: String,
    pub deployment_domain: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UpErrorResponse {
    pub message: String,
}

/// A project directory bundled for upload.
pub struct DeployTarball {
    /// The gzipped tar archive.
    pub bytes: Vec<u8>,
    /// Symlinks left out of the archive because they resolve outside the
    /// archive root or into `.git` or `node_modules`, relative to that root.
    pub skipped_symlinks: Vec<PathBuf>,
}

/// Create a gzipped tarball from a project directory, respecting .railwayignore and .gitignore.
///
/// Symlinks are followed, so a link to a sibling package in a monorepo is
/// bundled as the files it points to. A link whose resolved target lies
/// outside `archive_prefix_path`, or inside `.git` or `node_modules`, is left
/// out of the archive; such links are listed in
/// [`DeployTarball::skipped_symlinks`] so the user can see what was omitted.
///
/// `on_progress` is called with `(current, total)` after each entry is processed.
/// The first call is `(0, total)` once indexing is complete (before compression begins).
pub fn create_deploy_tarball(
    project_path: &Path,
    archive_prefix_path: &Path,
    no_gitignore: bool,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<DeployTarball> {
    let bytes = Vec::<u8>::new();
    let arc = Arc::new(Mutex::new(bytes));
    let mut parz = ZBuilder::<Gzip, _>::new()
        .num_threads(num_cpus::get())
        .from_writer(SynchronizedWriter::new(arc.clone()));

    let ignore_paths: Vec<&std::ffi::OsStr> =
        EXCLUDED_DIRS.iter().map(std::ffi::OsStr::new).collect();

    // The boundary symlink targets are checked against. Canonical, so that
    // `/tmp` vs `/private/tmp` style aliases of the root compare equal to
    // the canonical targets below.
    let archive_root = archive_prefix_path.canonicalize().with_context(|| {
        format!(
            "Failed to resolve project directory {}",
            archive_prefix_path.display()
        )
    })?;
    let project_root = if project_path == archive_prefix_path {
        archive_root.clone()
    } else {
        project_path.canonicalize().with_context(|| {
            format!(
                "Failed to resolve project directory {}",
                project_path.display()
            )
        })?
    };
    let in_git_repo = is_in_git_repo(&project_root);
    let skipped_symlinks = Arc::new(Mutex::new(Vec::<PathBuf>::new()));

    {
        let mut archive = Builder::new(&mut parz);
        let mut builder = WalkBuilder::new(project_path);
        builder.add_custom_ignore_filename(".railwayignore");
        if no_gitignore {
            builder.git_ignore(false);
        } else if !in_git_repo {
            // `ignore` defaults to `require_git(true)`, which silently skips
            // `.gitignore` when no `.git` exists in the tree. Only relax that
            // outside a git repository so real repos keep `.git` boundaries
            // and linked-worktree `info/exclude` resolution. Without a `.git`
            // boundary, also avoid activating global gitignore or reading
            // unrelated ancestor `.gitignore` files above the project root.
            builder
                .require_git(false)
                .git_global(false)
                .git_exclude(false);
            if project_root == archive_root {
                builder.parents(false);
            }
        }

        // Applied to every entry before the walker descends into it and
        // before the tar builder opens it. The tar entry name is derived from
        // the lexical path, so the project-root check has to be made on the
        // resolved target instead.
        let skipped = Arc::clone(&skipped_symlinks);
        let prefix = archive_prefix_path.to_path_buf();
        builder.filter_entry(move |entry| {
            if EXCLUDED_DIRS.iter().any(|d| entry.file_name() == *d) {
                return false;
            }
            if !entry.path_is_symlink() || symlink_stays_within(entry.path(), &archive_root) {
                return true;
            }
            let relative = entry
                .path()
                .strip_prefix(&prefix)
                .unwrap_or(entry.path())
                .to_path_buf();
            skipped
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(relative);
            false
        });

        let walker = builder.follow_links(true).hidden(false);
        let walked = walker.build().collect::<Vec<_>>();
        let total = walked.len();
        on_progress(0, total);

        for (i, entry) in walked.into_iter().enumerate() {
            let entry = entry?;
            let path = entry.path();
            if path
                .components()
                .any(|c| ignore_paths.contains(&c.as_os_str()))
            {
                continue;
            }
            let stripped =
                std::path::PathBuf::from(".").join(path.strip_prefix(archive_prefix_path)?);
            archive.append_path_with_name(path, stripped)?;
            on_progress(i + 1, total);
        }
    }
    parz.finish()?;

    let bytes = Arc::try_unwrap(arc)
        .map_err(|_| {
            anyhow::anyhow!("internal error: tarball buffer still has references after compression")
        })?
        .into_inner()
        .map_err(|e| anyhow::anyhow!("internal error: failed to unwrap tarball buffer: {e}"))?;
    let skipped_symlinks = Arc::try_unwrap(skipped_symlinks)
        .map_err(|_| {
            anyhow::anyhow!("internal error: walker still holds the skipped-symlink list")
        })?
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(DeployTarball {
        bytes,
        skipped_symlinks,
    })
}

/// Folders never bundled, whether reached directly or through a link.
const EXCLUDED_DIRS: [&str; 2] = [".git", "node_modules"];

/// Whether `dir` or any of its ancestors contains a `.git` entry (directory or
/// worktree/submodule file), matching `ignore`'s git repository detection.
fn is_in_git_repo(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| ancestor.join(".git").exists())
}

/// Whether the symlink at `link` ultimately resolves to a path under
/// `archive_root` (itself canonical) and outside [`EXCLUDED_DIRS`]. A
/// dangling link resolves nowhere and so is treated as outside.
fn symlink_stays_within(link: &Path, archive_root: &Path) -> bool {
    let Ok(target) = link.canonicalize() else {
        return false;
    };
    let Ok(relative) = target.strip_prefix(archive_root) else {
        return false;
    };
    !relative
        .components()
        .any(|c| EXCLUDED_DIRS.iter().any(|dir| c.as_os_str() == *dir))
}

/// Upload a deploy tarball to Railway's backboard API.
pub async fn upload_deploy_tarball(
    client: &Client,
    hostname: &str,
    project_id: &str,
    environment_id: &str,
    service_id: Option<&str>,
    message: Option<&str>,
    body: Vec<u8>,
) -> Result<UpResponse> {
    let mut url = Url::parse(&format!(
        "https://backboard.{hostname}/project/{project_id}/environment/{environment_id}/up",
    ))?;

    url.query_pairs_mut()
        .append_pair("serviceId", service_id.unwrap_or_default());

    if let Some(message) = message {
        url.query_pairs_mut().append_pair("message", message);
    }

    let body_len = body.len();
    let mut request = client
        .post(url.to_string())
        .header("Content-Type", "application/gzip");

    // Agent attribution: present only when an agent harness is driving the
    // CLI. Backboard threads these into the deployment-create event so an
    // agentic `up` deploy is distinguishable from a human CLI deploy
    // (`source = "CLI Agent"`), closing the signup → deploy funnel.
    if let Some((caller, agent_session_id)) = crate::telemetry::deploy_attribution() {
        request = request.header("x-railway-caller", caller);
        if let Some(agent_session_id) = agent_session_id {
            request = request.header("x-railway-agent-session", agent_session_id);
        }
    }

    let res = request.body(body).send().await?;

    let status = res.status();
    if status != 200 {
        if status == 400 {
            let body = res.json::<UpErrorResponse>().await?;
            return Err(RailwayError::FailedToUpload(body.message).into());
        }

        if status == 413 {
            let err = res.text().await?;
            return Err(RailwayError::FailedToUpload(format!(
                "Failed to upload code. File too large ({body_len} bytes): {err}",
            ))
            .into());
        }

        return Err(RailwayError::FailedToUpload(format!(
            "Failed to upload code with status code {status}"
        ))
        .into());
    }

    let mut response = res.json::<UpResponse>().await?;
    // Backboard can leave an empty query parameter at the end of these URLs.
    for url in [&mut response.url, &mut response.logs_url] {
        *url = url.trim_end_matches('&').to_owned();
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use super::create_deploy_tarball;

    /// Entry name → contents for every entry in the gzipped tarball. The tar
    /// reader normalises the `./` prefix the builder writes away.
    fn entries(tarball: &[u8]) -> BTreeMap<String, Vec<u8>> {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
        let mut out = BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().replace('\\', "/");
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            out.insert(name, contents);
        }
        out
    }

    fn bundle_with_options(
        project: &Path,
        root: &Path,
        no_gitignore: bool,
    ) -> (BTreeMap<String, Vec<u8>>, Vec<String>) {
        let tarball = create_deploy_tarball(project, root, no_gitignore, |_, _| {}).unwrap();
        let skipped = tarball
            .skipped_symlinks
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        (entries(&tarball.bytes), skipped)
    }

    fn bundle(project: &Path, root: &Path) -> (BTreeMap<String, Vec<u8>>, Vec<String>) {
        bundle_with_options(project, root, false)
    }

    #[test]
    fn gitignore_is_respected_without_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join(".gitignore"), ".env\ndist/\n").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        fs::write(root.join("app.js"), "console.log('ok')").unwrap();
        fs::write(root.join("dist").join("bundle.js"), "bundled").unwrap();

        let (files, _) = bundle(&root, &root);

        assert_eq!(files.get("app.js").unwrap(), b"console.log('ok')");
        assert!(files.contains_key(".gitignore"), "{files:?}");
        assert!(!files.contains_key(".env"), "{files:?}");
        assert!(files.keys().all(|k| !k.starts_with("dist")), "{files:?}");
    }

    #[test]
    fn nested_gitignore_is_respected_without_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join(".gitignore"), ".env\n*.log\n").unwrap();
        fs::write(
            root.join("sub").join(".gitignore"),
            "local.secret\n!keep.log\n",
        )
        .unwrap();
        fs::write(root.join("app.js"), "app").unwrap();
        fs::write(root.join(".env"), "root-secret").unwrap();
        fs::write(root.join("root.log"), "root-log").unwrap();
        fs::write(root.join("local.secret"), "root-not-ignored").unwrap();
        fs::write(root.join("sub").join("ok.txt"), "ok").unwrap();
        fs::write(root.join("sub").join(".env"), "sub-secret").unwrap();
        fs::write(root.join("sub").join("local.secret"), "sub-local-secret").unwrap();
        fs::write(root.join("sub").join("debug.log"), "sub-debug").unwrap();
        fs::write(root.join("sub").join("keep.log"), "sub-keep").unwrap();

        let (files, _) = bundle(&root, &root);

        assert_eq!(files.get("app.js").unwrap(), b"app");
        assert_eq!(files.get("local.secret").unwrap(), b"root-not-ignored");
        assert_eq!(files.get("sub/ok.txt").unwrap(), b"ok");
        assert_eq!(files.get("sub/keep.log").unwrap(), b"sub-keep");
        assert!(!files.contains_key(".env"), "{files:?}");
        assert!(!files.contains_key("root.log"), "{files:?}");
        assert!(!files.contains_key("sub/.env"), "{files:?}");
        assert!(!files.contains_key("sub/local.secret"), "{files:?}");
        assert!(!files.contains_key("sub/debug.log"), "{files:?}");
    }

    #[test]
    fn no_gitignore_includes_gitignored_files_without_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".gitignore"), ".env\n").unwrap();
        fs::write(root.join(".railwayignore"), "excluded.bak\n").unwrap();
        fs::write(root.join("app.js"), "app").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        fs::write(root.join("excluded.bak"), "backup").unwrap();

        let (files, _) = bundle_with_options(&root, &root, true);

        assert_eq!(files.get("app.js").unwrap(), b"app");
        assert_eq!(files.get(".env").unwrap(), b"SECRET=1");
        assert!(!files.contains_key("excluded.bak"), "{files:?}");
    }

    #[test]
    fn railwayignore_overrides_gitignore_without_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join(".gitignore"), ".env\ngenerated.txt\ndist/\n").unwrap();
        fs::write(
            root.join(".railwayignore"),
            "!generated.txt\n!dist/\n*.bak\n",
        )
        .unwrap();
        fs::write(root.join("app.js"), "app").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        fs::write(root.join("generated.txt"), "generated").unwrap();
        fs::write(root.join("dist").join("bundle.js"), "bundled").unwrap();
        fs::write(root.join("notes.bak"), "backup").unwrap();

        let (files, _) = bundle(&root, &root);

        assert_eq!(files.get("app.js").unwrap(), b"app");
        assert_eq!(files.get("generated.txt").unwrap(), b"generated");
        assert_eq!(files.get("dist/bundle.js").unwrap(), b"bundled");
        assert!(!files.contains_key(".env"), "{files:?}");
        assert!(!files.contains_key("notes.bak"), "{files:?}");
    }

    #[test]
    fn git_repository_respects_gitignore_and_no_gitignore_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join(".git").join("info")).unwrap();
        fs::write(
            root.join(".git").join("info").join("exclude"),
            "private-exclude.txt\n",
        )
        .unwrap();
        fs::write(
            root.join(".gitignore"),
            ".env\ngitignored-secret.txt\nunignored-by-railway.txt\n",
        )
        .unwrap();
        fs::write(
            root.join(".railwayignore"),
            "!unignored-by-railway.txt\nrailway-only.bak\n",
        )
        .unwrap();
        fs::write(root.join("app.js"), "app").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        fs::write(root.join("gitignored-secret.txt"), "secret").unwrap();
        fs::write(root.join("unignored-by-railway.txt"), "keep").unwrap();
        fs::write(root.join("private-exclude.txt"), "private").unwrap();
        fs::write(root.join("railway-only.bak"), "bak").unwrap();

        let (files, _) = bundle(&root, &root);
        assert_eq!(files.get("app.js").unwrap(), b"app");
        assert_eq!(files.get("unignored-by-railway.txt").unwrap(), b"keep");
        assert!(!files.contains_key(".env"), "{files:?}");
        assert!(!files.contains_key("gitignored-secret.txt"), "{files:?}");
        assert!(!files.contains_key("private-exclude.txt"), "{files:?}");
        assert!(!files.contains_key("railway-only.bak"), "{files:?}");
        assert!(
            files.keys().all(|k| k != ".git" && !k.starts_with(".git/")),
            "{files:?}"
        );

        let (files_no_gi, _) = bundle_with_options(&root, &root, true);
        assert_eq!(files_no_gi.get("gitignored-secret.txt").unwrap(), b"secret");
        assert!(
            !files_no_gi.contains_key("railway-only.bak"),
            "{files_no_gi:?}"
        );
    }

    #[test]
    fn ancestor_gitignore_outside_project_does_not_leak() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let non_git = outer.join("non_git_app");
        let git_repo = outer.join("git_app");
        fs::create_dir_all(&non_git).unwrap();
        fs::create_dir_all(git_repo.join(".git")).unwrap();

        // Simulate an unrelated `.gitignore` in a parent directory (e.g. `~/` or `/tmp`).
        fs::write(outer.join(".gitignore"), "app.js\n*.txt\n").unwrap();

        for dir in [&non_git, &git_repo] {
            fs::write(dir.join(".gitignore"), ".env\n").unwrap();
            fs::write(dir.join("app.js"), "app").unwrap();
            fs::write(dir.join("notes.txt"), "notes").unwrap();
            fs::write(dir.join(".env"), "SECRET=1").unwrap();

            let (files, _) = bundle(dir, dir);
            assert_eq!(
                files.get("app.js").unwrap(),
                b"app",
                "dir={}",
                dir.display()
            );
            assert_eq!(
                files.get("notes.txt").unwrap(),
                b"notes",
                "dir={}",
                dir.display()
            );
            assert!(
                !files.contains_key(".env"),
                "dir={}: {files:?}",
                dir.display()
            );
        }
    }

    #[test]
    fn non_git_monorepo_subdir_respects_root_and_service_ignores() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("monorepo");
        let api = root.join("apps").join("api");
        fs::create_dir_all(&api).unwrap();
        fs::write(root.join(".gitignore"), ".env\n").unwrap();
        fs::write(root.join(".railwayignore"), "*.bak\n").unwrap();
        fs::write(api.join(".gitignore"), "local.secret\n").unwrap();
        fs::write(api.join("app.js"), "api").unwrap();
        fs::write(api.join(".env"), "SECRET=1").unwrap();
        fs::write(api.join("local.secret"), "local").unwrap();
        fs::write(api.join("temp.bak"), "bak").unwrap();

        let (files, _) = bundle(&api, &root);

        assert_eq!(files.get("apps/api/app.js").unwrap(), b"api");
        assert!(!files.contains_key("apps/api/.env"), "{files:?}");
        assert!(!files.contains_key("apps/api/local.secret"), "{files:?}");
        assert!(!files.contains_key("apps/api/temp.bak"), "{files:?}");
    }

    #[test]
    fn linked_git_worktree_respects_info_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let main_git = tmp.path().join("main-repo").join(".git");
        let wt_meta = main_git.join("worktrees").join("wt");
        let wt = tmp.path().join("wt");
        fs::create_dir_all(main_git.join("info")).unwrap();
        fs::create_dir_all(&wt_meta).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(
            main_git.join("info").join("exclude"),
            "worktree-private.txt\n",
        )
        .unwrap();
        fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_meta.display())).unwrap();
        fs::write(wt.join("app.js"), "app").unwrap();
        fs::write(wt.join("worktree-private.txt"), "private").unwrap();

        let (files, _) = bundle(&wt, &wt);

        assert_eq!(files.get("app.js").unwrap(), b"app");
        assert!(!files.contains_key("worktree-private.txt"), "{files:?}");
    }

    #[cfg(unix)]
    #[test]
    fn file_symlink_outside_root_is_not_bundled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("app.txt"), "app").unwrap();
        fs::write(outside.join("other.txt"), "outside").unwrap();
        symlink(outside.join("other.txt"), root.join("link.txt")).unwrap();

        let (files, skipped) = bundle(&root, &root);

        assert_eq!(files.get("app.txt").unwrap(), b"app");
        assert!(!files.contains_key("link.txt"), "{files:?}");
        assert!(files.values().all(|c| c != b"outside"), "{files:?}");
        assert_eq!(skipped, vec!["link.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlink_outside_root_is_not_descended() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(outside.join("nested")).unwrap();
        fs::write(outside.join("nested").join("other.txt"), "outside").unwrap();
        symlink(&outside, root.join("linkdir")).unwrap();

        let (files, skipped) = bundle(&root, &root);

        assert!(files.keys().all(|k| !k.starts_with("linkdir")), "{files:?}");
        assert_eq!(skipped, vec!["linkdir"]);
    }

    /// A link to a link is judged on the final target.
    #[cfg(unix)]
    #[test]
    fn chained_symlink_is_judged_on_its_final_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("other.txt"), "outside").unwrap();
        symlink(outside.join("other.txt"), root.join("inner")).unwrap();
        symlink("inner", root.join("hop")).unwrap();

        let (files, mut skipped) = bundle(&root, &root);

        assert!(files.values().all(|c| c != b"outside"), "{files:?}");
        skipped.sort();
        assert_eq!(skipped, vec!["hop", "inner"]);
    }

    /// Links that stay inside the project keep working as they always have:
    /// dereferenced into the archive.
    #[cfg(unix)]
    #[test]
    fn symlink_within_root_is_still_bundled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib").join("real.txt"), "real").unwrap();
        symlink("lib/real.txt", root.join("alias.txt")).unwrap();
        symlink("lib", root.join("libdir")).unwrap();

        let (files, skipped) = bundle(&root, &root);

        assert_eq!(files.get("alias.txt").unwrap(), b"real");
        assert_eq!(files.get("libdir/real.txt").unwrap(), b"real");
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    /// A link inside the project that points into `.git` or `node_modules`
    /// is left out, the same as those folders themselves.
    #[cfg(unix)]
    #[test]
    fn symlink_into_excluded_folder_is_not_bundled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("node_modules").join("pkg")).unwrap();
        fs::write(root.join(".git").join("config"), "git-config").unwrap();
        fs::write(
            root.join("node_modules").join("pkg").join("index.js"),
            "pkg",
        )
        .unwrap();
        fs::write(root.join("app.txt"), "app").unwrap();
        symlink(".git/config", root.join("config.txt")).unwrap();
        symlink(".git", root.join("gitdir")).unwrap();
        symlink("node_modules/pkg", root.join("pkg")).unwrap();

        let (files, mut skipped) = bundle(&root, &root);

        assert_eq!(files.get("app.txt").unwrap(), b"app");
        assert!(files.values().all(|c| c != b"git-config"), "{files:?}");
        assert!(files.values().all(|c| c != b"pkg"), "{files:?}");
        skipped.sort();
        assert_eq!(skipped, vec!["config.txt", "gitdir", "pkg"]);
    }

    /// pnpm fills node_modules with links into node_modules/.pnpm. The walk
    /// stops at node_modules, so none of them are listed.
    #[cfg(unix)]
    #[test]
    fn pnpm_links_inside_node_modules_are_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let store = root.join("node_modules/.pnpm/react@18/node_modules/react");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.js"), "react").unwrap();
        fs::write(root.join("app.txt"), "app").unwrap();
        symlink(
            ".pnpm/react@18/node_modules/react",
            root.join("node_modules/react"),
        )
        .unwrap();

        let (files, skipped) = bundle(&root, &root);

        assert_eq!(files.get("app.txt").unwrap(), b"app");
        assert!(
            files.keys().all(|k| !k.starts_with("node_modules")),
            "{files:?}"
        );
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    /// `railway up --path app` in a monorepo: a link from the service
    /// directory to a sibling package is inside the archive root even
    /// though it leaves the walked directory.
    #[cfg(unix)]
    #[test]
    fn symlink_to_sibling_under_archive_root_is_bundled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(root.join("shared").join("lib.txt"), "lib").unwrap();
        symlink("../shared", root.join("app").join("shared")).unwrap();
        // ...but a link from the same place to outside the root is not.
        fs::write(tmp.path().join("other.txt"), "outside").unwrap();
        symlink("../../other.txt", root.join("app").join("other.txt")).unwrap();

        let (files, skipped) = bundle(&root.join("app"), &root);

        assert_eq!(files.get("app/shared/lib.txt").unwrap(), b"lib");
        assert!(files.values().all(|c| c != b"outside"), "{files:?}");
        assert_eq!(skipped, vec!["app/other.txt"]);
    }

    /// The root may itself be reached through a symlink (macOS `/tmp` is
    /// `/private/tmp`); in-root links must still compare as in-root.
    #[cfg(unix)]
    #[test]
    fn archive_root_given_through_symlink_compares_canonically() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let alias = tmp.path().join("alias");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("real.txt"), "real").unwrap();
        symlink("real.txt", root.join("link.txt")).unwrap();
        symlink(&root, &alias).unwrap();

        let (files, skipped) = bundle(&alias, &alias);

        assert_eq!(files.get("link.txt").unwrap(), b"real");
        assert!(skipped.is_empty(), "{skipped:?}");
    }
}
