//! The watcher, the generation and the flush barrier.
//!
//! The generation is a number that only goes up, raised once per burst of changes to the CONTENT of the
//! workspace, whoever made them. A burst ends when no event has come for the quiet period (100 ms); the
//! tree is then fingerprinted (each file `<octal mode>:<sha1>`, each link `link:<target>`, sorted, SHA-1 over
//! the JSON of the entries) and a generation is raised only when that digest differs. It is kept in
//! `W/workspace.json` as `{"generation":N,"digest":"..."}`, so the process that replaces this one carries on,
//! and a change made while nobody watched is one generation at start.
//!
//! The tree is watched one plain (non-recursive) watch per directory that is part of the workspace, added as
//! directories appear: an ignored directory (`node_modules`, `dist`) costs no watch.
//!
//! The flush barrier: a sentinel is written into a flush directory outside the repository and its own event
//! waited for (at most 5 s), the burst in hand is let settle, and then the tree itself is looked at, so the
//! answer counts every change written before the call whether or not its event has arrived.

use crate::commands::stack_engine::base::lock::{LockAnyway, RwLockAnyway};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{Notify, mpsc, oneshot};

pub use crate::commands::stack_engine::base::manifest::{StatCache, manifest_digest, manifest_of};

/// The quiet period that ends a burst.
pub const QUIET_MS: u64 = 100;
/// How long a flush waits for its sentinel's own event.
pub const FLUSH_EVENT_MS: u64 = 5000;

/// Whether a workspace-relative path (and whether it is a directory) is left out (owned by the files package). Made
/// anew when a `.gitignore` changes.
pub type Ignored = Arc<dyn Fn(&str, bool) -> bool + Send + Sync>;
pub type MakeIgnored = Arc<dyn Fn() -> Ignored + Send + Sync>;
/// Called when a generation is raised, with the paths whose content changed since the one before.
pub type OnGeneration = Arc<dyn Fn(u64, &[String]) + Send + Sync>;

// ---- the workspace -----------------------------------------------------------------------------------------

/// What a workspace watches, and where it keeps its generation.
pub struct WorkspaceOptions {
    /// The repository's working tree.
    pub root: PathBuf,
    /// Where the generation is kept (`workspace.json`): `W`, outside the repository.
    pub state_dir: PathBuf,
    /// Where the flush sentinels are written instead of `<state_dir>/flush` (a tmpfs under a seal).
    pub flush_dir: Option<PathBuf>,
    /// How long without an event ends a burst.
    pub quiet: Duration,
    pub make_ignored: MakeIgnored,
    pub on_generation: Option<OnGeneration>,
}

impl WorkspaceOptions {
    pub fn new(root: &Path, state_dir: &Path, make_ignored: MakeIgnored) -> Self {
        WorkspaceOptions {
            root: root.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
            flush_dir: None,
            quiet: Duration::from_millis(QUIET_MS),
            make_ignored,
            on_generation: None,
        }
    }
}

#[derive(Default)]
struct Counted {
    manifest: BTreeMap<String, String>,
    cache: StatCache,
    digest: String,
    generation: u64,
}

struct Inner {
    root: PathBuf,
    state_file: PathBuf,
    flush_dir: PathBuf,
    make_ignored: MakeIgnored,
    ignored: RwLock<Ignored>,
    on_generation: Option<OnGeneration>,
    counted: Mutex<Counted>,
    generation: AtomicU64,
    /// A burst is in hand: events came and the quiet period has not passed.
    pending: AtomicBool,
    /// Woken whenever a burst has settled.
    settled: Notify,
    sentinels: Mutex<HashMap<String, oneshot::Sender<()>>>,
    counter: AtomicU64,
    watcher: Mutex<Option<RecommendedWatcher>>,
    watched: Mutex<HashSet<String>>,
    /// A test holds the burst in hand open: no quiet period ends it until released ([`Workspace::hold_burst`]).
    #[cfg(test)]
    held: AtomicBool,
}

impl Inner {
    fn ignored_now(&self) -> Ignored {
        self.ignored.read_anyway().clone()
    }

    /// The tree as it is now: raises a generation when its content differs. Blocking (one stat per file).
    fn settle(&self) -> u64 {
        let ignored = self.ignored_now();
        let mut counted = self.counted.lock_anyway();
        let mut cache = std::mem::take(&mut counted.cache);
        let now = manifest_of(&self.root, ignored.as_ref(), Some(&mut cache));
        counted.cache = cache;
        let digest = manifest_digest(&now);
        if digest != counted.digest {
            let mut changed: Vec<String> = now
                .keys()
                .chain(counted.manifest.keys())
                .filter(|path| now.get(*path) != counted.manifest.get(*path))
                .cloned()
                .collect();
            changed.sort();
            changed.dedup();
            counted.manifest = now;
            counted.digest = digest;
            self.raise(&mut counted, &changed);
        } else {
            counted.manifest = now;
        }
        counted.generation
    }

    fn raise(&self, counted: &mut Counted, changed: &[String]) {
        counted.generation += 1;
        self.generation.store(counted.generation, Ordering::SeqCst);
        if let Err(e) = write_kept(&self.state_file, counted.generation, &counted.digest) {
            eprintln!("railway stack serve: could not keep the generation: {e}");
        }
        if let Some(on) = &self.on_generation {
            on(counted.generation, changed);
        }
    }

    /// One plain watch on `directory` and every directory under it that is part of the workspace.
    fn add(&self, directory: &str) {
        let mut stack = vec![directory.to_string()];
        while let Some(directory) = stack.pop() {
            if self.watched.lock_anyway().contains(&directory) {
                continue;
            }
            if !directory.is_empty()
                && (directory == ".git" || self.ignored_now()(&directory, true))
            {
                continue;
            }
            let full = self.root.join(&directory);
            let added = match self.watcher.lock_anyway().as_mut() {
                Some(w) => match w.watch(&full, RecursiveMode::NonRecursive) {
                    Ok(()) => true,
                    Err(error) => {
                        // Said, never skipped in silence: an edit under it is not seen.
                        say_unwatched(&self.root, &directory, &error.to_string());
                        false
                    }
                },
                None => false,
            };
            if !added {
                continue;
            }
            self.watched.lock_anyway().insert(directory.clone());
            let Ok(read) = std::fs::read_dir(&full) else {
                continue;
            };
            for entry in read.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    stack.push(if directory.is_empty() {
                        name
                    } else {
                        format!("{directory}/{name}")
                    });
                }
            }
        }
    }

    /// Whether the path starts or prolongs a burst.
    fn seen(&self, path: &str) -> bool {
        if path.is_empty() || path == ".git" || path.starts_with(".git/") {
            return false;
        }
        // A path that is gone has no metadata: it is not watched.
        let meta = std::fs::symlink_metadata(self.root.join(path)).ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        if is_dir {
            // A directory that appeared: watch it; what was put in it before is counted by the scan.
            self.add(path);
        } else if meta.is_none()
            && self.watched.lock_anyway().remove(path)
            && let Some(w) = self.watcher.lock_anyway().as_mut()
        {
            // A directory already gone is not watched any more.
            let _ = w.unwatch(&self.root.join(path));
        }
        if path.ends_with(".gitignore") {
            let fresh = (self.make_ignored)();
            *self.ignored.write_anyway() = fresh;
            return true;
        }
        !self.ignored_now()(path, is_dir)
    }
}

fn write_kept(state_file: &Path, generation: u64, digest: &str) -> std::io::Result<()> {
    // Written by hand: `{"generation":N,"digest":"..."}` in that key order, the file's own.
    let digest = serde_json::to_string(digest).unwrap_or_else(|_| "\"\"".into());
    crate::commands::stack_engine::base::file::write_private(
        state_file,
        format!("{{\"generation\":{generation},\"digest\":{digest}}}\n"),
    )
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let text = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    (!text.is_empty()).then_some(text)
}

/// The tree's events: the paths of one burst (events with no quiet period between them) are looked at as they come, and
/// the burst is settled once quiet.
///
/// A settle can count a file between an in-place write's truncate and its data: that gives one extra generation, which
/// the next one supersedes. The engine's own writes are staged and renamed, so an edit's reply is never affected.
async fn follow_bursts(
    task_inner: std::sync::Weak<Inner>,
    mut rx: mpsc::UnboundedReceiver<PathBuf>,
    quiet: Duration,
) {
    loop {
        let first = rx.recv().await;
        let Some(first) = first else { break };
        let mut next = Some(first);
        // A burst: events with no quiet period between them.
        loop {
            if let Some(path) = next.take() {
                let Some(inner) = task_inner.upgrade() else {
                    return;
                };
                if let Some(rel) = relative(&inner.root, &path) {
                    let looked = {
                        let inner = inner.clone();
                        tokio::task::spawn_blocking(move || inner.seen(&rel))
                            .await
                            .unwrap_or(false)
                    };
                    if looked {
                        inner.pending.store(true, Ordering::SeqCst);
                    }
                }
            }
            let pending = task_inner
                .upgrade()
                .is_some_and(|i| i.pending.load(Ordering::SeqCst));
            if !pending {
                break;
            }
            match tokio::time::timeout(quiet, rx.recv()).await {
                Ok(Some(path)) => next = Some(path),
                Ok(None) => return,
                Err(_) => {
                    let Some(inner) = task_inner.upgrade() else {
                        return;
                    };
                    #[cfg(test)]
                    if inner.held.load(Ordering::SeqCst) {
                        continue;
                    }
                    let settling = inner.clone();
                    // A count that panicked leaves the generation as it was; the next flush counts again.
                    let _ = tokio::task::spawn_blocking(move || settling.settle()).await;
                    inner.pending.store(false, Ordering::SeqCst);
                    inner.settled.notify_waiters();
                    break;
                }
            }
        }
    }
}

/// `Number(kept.generation) || 0` of the kept `workspace.json`.
fn kept_generation(kept: &serde_json::Value) -> u64 {
    kept.get("generation")
        .and_then(|g| {
            g.as_u64()
                .or_else(|| g.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
        })
        .unwrap_or(0)
}

/// Whether an event only says a file or directory was opened or read, not changed. Looking at the tree (adding a
/// directory's watch, reading a `.gitignore`, the fingerprint) makes these, so counting them would have the watcher
/// wake itself without end on a quiet workspace.
pub fn only_read(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode, EventKind};
    matches!(kind, EventKind::Access(access) if !matches!(access, AccessKind::Close(AccessMode::Write)))
}

/// The sentinels' directory watched: a sentinel's own event wakes the flush that wrote it.
fn watch_sentinels(inner: &Arc<Inner>, flush_dir: &Path) -> notify::Result<RecommendedWatcher> {
    let flush_inner = Arc::downgrade(inner);
    let mut flush_watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let (Ok(event), Some(inner)) = (event, flush_inner.upgrade()) else {
                return;
            };
            for path in &event.paths {
                let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                    continue;
                };
                if let Some(waiting) = inner.sentinels.lock_anyway().remove(&name) {
                    // The flush that waited for it may have given up: nobody to wake.
                    let _ = waiting.send(());
                }
            }
        })?;
    flush_watcher.watch(flush_dir, RecursiveMode::NonRecursive)?;
    Ok(flush_watcher)
}

/// A watched workspace. Started inside a Tokio runtime; `close` (or dropping the last handle and the
/// runtime) stops it.
pub struct Workspace {
    inner: Arc<Inner>,
    flush_watcher: Mutex<Option<RecommendedWatcher>>,
    burst: tokio::task::JoinHandle<()>,
}

impl Workspace {
    /// Starts: the generation kept on disk, the tree counted (a change made while nothing watched is one generation),
    /// the flush directory emptied and watched, the tree watched.
    pub fn start(options: WorkspaceOptions) -> anyhow::Result<Arc<Workspace>> {
        let root = std::path::absolute(&options.root)?;
        let root = root.canonicalize().unwrap_or(root);
        let flush_dir = options
            .flush_dir
            .clone()
            .unwrap_or_else(|| options.state_dir.join("flush"));
        std::fs::create_dir_all(&flush_dir)?;
        for entry in std::fs::read_dir(&flush_dir)?.flatten() {
            // A stale sentinel that cannot be removed is never waited for again (names are unique).
            let _ = std::fs::remove_file(entry.path());
        }
        let state_file = options.state_dir.join("workspace.json");
        // No kept record, or one that does not parse: generation 0, and the tree is counted.
        let kept: serde_json::Value =
            crate::commands::stack_engine::base::file::read_json(&state_file).unwrap_or_default();
        let generation = kept_generation(&kept);
        let inner = Arc::new(Inner {
            ignored: RwLock::new((options.make_ignored)()),
            make_ignored: options.make_ignored,
            on_generation: options.on_generation,
            counted: Mutex::new(Counted {
                generation,
                ..Default::default()
            }),
            generation: AtomicU64::new(generation),
            pending: AtomicBool::new(false),
            settled: Notify::new(),
            sentinels: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            watcher: Mutex::new(None),
            watched: Mutex::new(HashSet::new()),
            #[cfg(test)]
            held: AtomicBool::new(false),
            root,
            state_file,
            flush_dir: flush_dir.clone(),
        });
        {
            let ignored = inner.ignored_now();
            let mut counted = inner.counted.lock_anyway();
            let mut cache = StatCache::new();
            counted.manifest = manifest_of(&inner.root, ignored.as_ref(), Some(&mut cache));
            counted.cache = cache;
            counted.digest = manifest_digest(&counted.manifest);
            if kept.get("digest").and_then(|d| d.as_str()) != Some(counted.digest.as_str()) {
                inner.raise(&mut counted, &[]);
            }
        }

        let flush_watcher = watch_sentinels(&inner, &flush_dir)?;

        // The tree: its events go to the burst task (the watcher's own thread only sends).
        let (tx, rx) = mpsc::unbounded_channel::<PathBuf>();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if let Ok(event) = event
                && !only_read(&event.kind)
            {
                for path in event.paths {
                    // The burst task has ended (the workspace closed): nobody to tell.
                    let _ = tx.send(path);
                }
            }
        })?;
        *inner.watcher.lock_anyway() = Some(watcher);
        inner.add("");

        let burst = tokio::spawn(follow_bursts(Arc::downgrade(&inner), rx, options.quiet));

        Ok(Arc::new(Workspace {
            inner,
            flush_watcher: Mutex::new(Some(flush_watcher)),
            burst,
        }))
    }

    /// Holds the burst in hand open (`true`) or lets it end at its next quiet period (`false`): a test's way to make
    /// several writes one burst however slowly the machine runs them.
    #[cfg(test)]
    fn hold_burst(&self, held: bool) {
        self.inner.held.store(held, Ordering::SeqCst);
    }

    /// The generation now.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// The flush barrier: resolves, with the generation, once every change written before this call has been
    /// counted. Raises no generation itself, and writes nothing into the repository.
    pub async fn flush(&self) -> u64 {
        let n = self.inner.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let name = format!("s-{}-{n}", std::process::id());
        let (seen_tx, seen_rx) = oneshot::channel();
        self.inner
            .sentinels
            .lock_anyway()
            .insert(name.clone(), seen_tx);
        let file = self.inner.flush_dir.join(&name);
        if std::fs::write(&file, "").is_ok() {
            // The sentinel's own event; a watcher that never delivers it must not hold a caller for ever.
            let _ = tokio::time::timeout(Duration::from_millis(FLUSH_EVENT_MS), seen_rx).await;
        }
        self.inner.sentinels.lock_anyway().remove(&name);
        // A sentinel that cannot be removed is left; its name is never used again.
        let _ = std::fs::remove_file(&file);
        // Changes delivered before the sentinel are in a burst that may not have settled: wait for it.
        let settled = self.inner.settled.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        if self.inner.pending.load(Ordering::SeqCst) {
            // The bound ended the wait: the tree is counted below.
            let _ = tokio::time::timeout(Duration::from_millis(FLUSH_EVENT_MS), settled).await;
        }
        // The order of events across two directories was measured to fail now and then on macOS: the tree
        // itself is looked at, and a change whose event has not arrived yet is counted.
        self.count().await
    }

    /// Counts the tree as it is now and returns the generation: for a caller that made its change itself and
    /// knows it is complete. One stat per file; raises a generation if anything differs.
    pub async fn count(&self) -> u64 {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.settle())
            .await
            .unwrap_or_else(|_| self.generation())
    }

    /// Stops watching.
    pub fn close(&self) {
        self.burst.abort();
        self.inner.watcher.lock_anyway().take();
        self.flush_watcher.lock_anyway().take();
        self.inner.settled.notify_waiters();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.close();
    }
}

/// Directories of a workspace that could not be watched, and why (by the workspace's root): an edit under one is not
/// seen, so it is not made live. Said once each in the engine's log and in `/state.unwatched`.
static UNWATCHED: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, std::collections::BTreeMap<String, String>>,
    >,
> = std::sync::LazyLock::new(Default::default);

fn say_unwatched(root: &std::path::Path, directory: &str, why: &str) {
    let mut all = UNWATCHED.lock_anyway();
    let here = all.entry(root.to_path_buf()).or_default();
    let shown = if directory.is_empty() { "." } else { directory };
    if here.insert(shown.to_string(), why.to_string()).is_none() {
        eprintln!(
            "railway stack serve: {shown} (and what is under it) cannot be watched ({why}): an edit there is not seen, so it is not made live"
        );
    }
}

/// `/state.unwatched`: `{ "<directory>": "<why>" }` of this workspace, or `None` when every directory is watched.
pub fn unwatched(root: &std::path::Path) -> Option<serde_json::Value> {
    let all = UNWATCHED.lock_anyway();
    all.get(root)
        .filter(|dirs| !dirs.is_empty())
        .and_then(|dirs| serde_json::to_value(dirs).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_opened_or_read_is_not_a_change_but_one_written_and_closed_is() {
        use notify::event::{
            AccessKind, AccessMode, CreateKind, DataChange, EventKind, ModifyKind,
        };
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Any),
        ] {
            assert!(only_read(&kind), "{kind:?}");
        }
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Create(CreateKind::File),
            EventKind::Any,
        ] {
            assert!(!only_read(&kind), "{kind:?}");
        }
    }

    fn rules() -> MakeIgnored {
        // The scratch tree's `.gitignore` (node_modules, dist), as createIgnore reads it.
        Arc::new(|| {
            Arc::new(|path: &str, _| {
                path.split('/')
                    .any(|part| part == "node_modules" || part == "dist")
                    || path == ".git"
            })
        })
    }

    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules\ndist\n").unwrap();
        for i in 0..20 {
            std::fs::write(
                root.join(format!("src/f{i}.ts")),
                format!("export const v{i} = 0;\n"),
            )
            .unwrap();
        }
        let state = base.path().canonicalize().unwrap().join("state");
        (base, root, state)
    }

    fn start(
        root: &Path,
        state: &Path,
        quiet_ms: u64,
        seen: Option<Arc<Mutex<Vec<u64>>>>,
    ) -> Arc<Workspace> {
        let mut options = WorkspaceOptions::new(root, state, rules());
        options.quiet = Duration::from_millis(quiet_ms);
        options.on_generation = seen.map(|seen| -> OnGeneration {
            Arc::new(move |generation, _: &[String]| seen.lock().unwrap().push(generation))
        });
        Workspace::start(options).unwrap()
    }

    /// What a change did to the generation, between two flushes (the test's `raised`).
    async fn raised(workspace: &Workspace, act: impl FnOnce()) -> u64 {
        let before = workspace.flush().await;
        act();
        let after = workspace.flush().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            workspace.generation(),
            after,
            "nothing arrives after the barrier has answered"
        );
        after - before
    }

    // A flush right after a change answers with a generation that counts the change, every time (the sentinel's
    // ordering); 40 rounds. Each change is staged outside the tree and renamed into place, as the engine's own writes are: an in-place
    // write can be counted between its truncate and its data by a burst settling from the last round's late events,
    // which is one extra generation (see `follow_bursts`), not what this test measures.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_right_after_a_change_counts_it() {
        let (_base, root, state) = scratch();
        let workspace = start(&root, &state, 20, None);
        workspace.flush().await;
        for round in 0..40 {
            let before = workspace.generation();
            let staged = state.join("staged.ts");
            std::fs::write(&staged, format!("export const v = {};\n", round + 1)).unwrap();
            std::fs::rename(&staged, root.join(format!("src/f{}.ts", round % 20))).unwrap();
            let after = workspace.flush().await;
            assert_eq!(
                after,
                before + 1,
                "round {round}: the change written just before the flush is in its generation"
            );
        }
        workspace.close();
    }

    // A flush raises no generation, writes nothing into the repository, and what it writes is in no digest.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_raises_nothing_and_writes_nothing_in_the_repository() {
        let (_base, root, state) = scratch();
        let workspace = start(&root, &state, 20, None);
        let first = workspace.flush().await;
        let none = |_: &str, _: bool| false;
        let digest = manifest_digest(&manifest_of(&root, &none, None));
        for _ in 0..20 {
            assert_eq!(workspace.flush().await, first);
        }
        assert_eq!(manifest_digest(&manifest_of(&root, &none, None)), digest);
        assert!(
            !state.starts_with(&root),
            "the flush directory is outside the repository"
        );
        assert_eq!(
            std::fs::read_dir(state.join("flush")).unwrap().count(),
            0,
            "a sentinel is removed once it has been seen"
        );
        workspace.close();
    }

    // One generation per change of content, whoever made it: a save by rename, a git checkout, a burst; none for a
    // rewrite of the same bytes, a commit, or a build's output (without git: no git is run by these tests; the
    // checkout's part is the many-files burst below).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_generation_per_change_of_content() {
        let (_base, root, state) = scratch();
        let seen = Arc::new(Mutex::new(Vec::new()));
        // A quiet period well above a loaded CI runner's scheduling stalls: a pause that long between two of the
        // burst's writes below would end the burst there and count it twice.
        let workspace = start(&root, &state, 300, Some(seen.clone()));
        let w = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
        assert_eq!(
            raised(&workspace, || w("src/f0.ts", "export const v0 = 10;\n")).await,
            1,
            "a plain write"
        );
        assert_eq!(
            raised(&workspace, || {
                w("src/.f1.ts.swp", "export const v1 = 11;\n");
                std::fs::rename(root.join("src/.f1.ts.swp"), root.join("src/f1.ts")).unwrap();
            })
            .await,
            1,
            "an editor's save: a temporary file renamed over the file"
        );
        assert_eq!(
            raised(&workspace, || w("src/f0.ts", "export const v0 = 10;\n")).await,
            0,
            "the same bytes written again"
        );
        assert_eq!(
            raised(&workspace, || {
                std::fs::create_dir_all(root.join(".git/objects")).unwrap();
                w(".git/objects/x", "commit");
            })
            .await,
            0,
            "a write under .git is not the workspace"
        );
        assert_eq!(
            raised(&workspace, || {
                std::fs::create_dir_all(root.join("dist")).unwrap();
                std::fs::create_dir_all(root.join("node_modules/dep")).unwrap();
                for i in 0..60 {
                    w(
                        &format!(
                            "{}/o{i}.js",
                            if i % 2 == 1 {
                                "dist"
                            } else {
                                "node_modules/dep"
                            }
                        ),
                        "x",
                    );
                }
            })
            .await,
            0,
            "a build writing into ignored directories"
        );
        assert_eq!(
            raised(&workspace, || {
                std::fs::create_dir_all(root.join("src/deep/er")).unwrap();
                w("src/deep/er/new.ts", "export {};\n");
            })
            .await,
            1,
            "a new directory with a file in it"
        );
        assert_eq!(
            raised(&workspace, || w(
                "src/deep/er/new.ts",
                "export const later = 1;\n"
            ))
            .await,
            1,
            "an edit inside a directory that appeared after the watcher started"
        );
        // Held open while it is written, so a pause of the machine between two writes cannot end the burst early
        // (an early end is a second generation, which this test does not measure).
        assert_eq!(
            raised(&workspace, || {
                workspace.hold_burst(true);
                for i in 0..20 {
                    w(
                        &format!("src/f{i}.ts"),
                        &format!("export const burst = {i};\n"),
                    );
                }
                workspace.hold_burst(false);
            })
            .await,
            1,
            "twenty files written one after another are one burst"
        );
        let seen = seen.lock().unwrap().clone();
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(seen, sorted, "the generation only goes up");
        let generation = workspace.generation();
        workspace.close();
        drop(workspace);

        // It is on disk: the process that replaces this one carries on from it, and counts a change made while
        // nobody watched.
        let kept: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("workspace.json")).unwrap())
                .unwrap();
        assert_eq!(kept["generation"], serde_json::json!(generation));
        let text = std::fs::read_to_string(state.join("workspace.json")).unwrap();
        assert!(
            text.starts_with(&format!("{{\"generation\":{generation},\"digest\":\""))
                && text.ends_with("\"}\n"),
            "{text}"
        );
        let again = start(&root, &state, 20, None);
        assert_eq!(
            again.generation(),
            generation,
            "nothing changed while nobody watched: the same generation"
        );
        again.close();
        drop(again);
        w("src/f3.ts", "export const offline = true;\n");
        let third = start(&root, &state, 20, None);
        assert_eq!(
            third.generation(),
            generation + 1,
            "a change made while nobody watched is one generation"
        );
        third.close();
    }
}
