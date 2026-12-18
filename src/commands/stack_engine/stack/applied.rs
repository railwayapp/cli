//! The plan in use, as this engine knows it: the plan a caller handed in (`/plan/up`), the workspace's Railway file
//! when it is the newer source (its last plan kept while nothing it reads changed), or the document the last good
//! apply kept (`S/applied-plan.json`). One per engine (`ctx.applied_plan`).

use super::super::base::lock::LockAnyway;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::super::compose::plan::LocalPlan;
use super::super::docker;

tokio::task_local! {
    /// Set while `/state` is answered: a read never waits on the state directory's lock (plan.rs `StateDirLock`).
    pub static READING_STATE: bool;
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock_anyway()
}

/// The plan in use, and what it was made from.
pub struct AppliedPlan {
    project: PathBuf,
    state: PathBuf,
    /// The plan as last handed in, when given ([`AppliedPlan::set_plan`]).
    handed: Mutex<Option<Arc<LocalPlan>>>,
    /// The Railway file's last plan, with what it was made from.
    kept: Mutex<Option<(Stamps, Option<Planned>)>>,
    /// The running set each stack's listing last gave, by its slug.
    last_running: Mutex<HashMap<String, HashSet<String>>>,
    /// `S/applied-plan.json` as last read, with the file's size and modification time then.
    read: Mutex<Option<(FileStamp, Arc<LocalPlan>)>>,
}

/// A file's size and modification time: when both are as they were, the file is taken to say what it said.
type FileStamp = (u64, Option<std::time::SystemTime>);

impl AppliedPlan {
    /// The plan in use of the project at `project` whose state directory is `state`.
    pub fn new(project: PathBuf, state: PathBuf) -> Self {
        Self {
            project,
            state,
            handed: Mutex::new(None),
            kept: Mutex::new(None),
            last_running: Mutex::new(HashMap::new()),
            read: Mutex::new(None),
        }
    }

    /// `S/applied-plan.json` (plan.rs `read_applied_document`), parsed again only when the file changed: the router's
    /// generation publisher and the standing check ask for the plan many times a second on a quiet stack.
    fn applied_document(&self) -> Option<Arc<LocalPlan>> {
        let path = self.state.join(super::super::plan::APPLIED_DOCUMENT_FILE);
        let stamp: Option<FileStamp> = std::fs::metadata(&path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        if let Some(stamp) = stamp
            && let Some((was, plan)) = lock(&self.read).as_ref()
            && *was == stamp
        {
            return Some(plan.clone());
        }
        let applied = Arc::new(super::super::plan::read_applied_document(&self.state).ok()??);
        match stamp {
            Some(stamp) => *lock(&self.read) = Some((stamp, applied.clone())),
            None => *lock(&self.read) = None,
        }
        Some(applied)
    }

    /// The plan as last applied, for `rebuilds`, the runner and the cron jobs (`/plan/up` sets it).
    pub fn set_plan(&self, plan: LocalPlan) {
        *lock(&self.handed) = Some(Arc::new(plan));
    }

    /// The plan in use: the workspace's Railway file when it is the newer source ([`Self::file_plan`]), else the slot when
    /// set, else the document `/plan/up` keeps after a good apply (`S/applied-plan.json`, plan.rs
    /// `read_applied_document`), read when asked so a later apply is seen.
    pub fn plan(&self) -> Option<Arc<LocalPlan>> {
        if let Some(Ok(plan)) = self.file_plan() {
            return Some(plan);
        }
        if let Some(plan) = lock(&self.handed).clone() {
            return Some(plan);
        }
        self.applied_document()
    }

    /// Whether a caller handed a plan in (`/plan/up`): the slot is set or `S/applied-plan.json` is there. The
    /// `/state` fields for the hosted tools (`addresses`, `databases`) are said only then.
    pub fn handed_in(&self) -> bool {
        lock(&self.handed).is_some()
            || self
                .state
                .join(super::super::plan::APPLIED_DOCUMENT_FILE)
                .exists()
    }

    /// The plan document to apply: the Railway file's when it is the newer source, else the one `/plan/up` handed
    /// in. `Ok(None)`: neither.
    pub fn plan_document(&self) -> Result<Option<super::super::types::LocalPlan>, String> {
        match self.file_plan() {
            Some(Ok(plan)) => Ok(Some((*plan).clone())),
            Some(Err(error)) => Err(error),
            None => super::super::plan::read_applied_document(&self.state),
        }
    }

    /// The workspace's Railway file (`.railway/railway.{ts,mts,js,mjs}` in the project itself), evaluated in the engine
    /// by the CLI's own evaluator and planned (planlocal.rs), when it is the source to plan from: there is no plan
    /// handed in by `/plan/up`, or the file was changed after it (an edit to the file in the workspace takes effect at
    /// the next apply). `None`: no file, or a plan was handed in. Kept per file and modification time, so `/state`
    /// does not run node each time.
    pub fn file_plan(&self) -> Option<Result<Arc<super::super::types::LocalPlan>, String>> {
        self.file_planned()
            .map(|planned| planned.map(|(plan, _)| plan))
    }

    /// The options the file's plan is applied with (`applied-up.json` keeps them, `file` named): `None` when the plan in
    /// force is not the file's.
    pub fn file_options(&self) -> Option<super::super::plan::PlanOptions> {
        self.file_planned()
            .and_then(|planned| planned.ok())
            .map(|(_, options)| options)
    }

    /// The plan in use as last made, never made again here: for a path every request or every raise takes (the router's
    /// hold, its label, `rebuilds`), which must answer in milliseconds on a quiet stack (seen in testing:
    /// every public request waited ~5.3 s). The Railway file's last plan when there is a file, else [`Self::plan`]'s other
    /// sources (a slot, a file read). Made again only where a plan is applied or asked for (`plan`, `plan_document`).
    pub fn plan_cached(&self) -> Option<Arc<LocalPlan>> {
        let has_file = super::super::planlocal::CONFIG_FILES
            .iter()
            .any(|name| self.project.join(".railway").join(name).is_file());
        if has_file {
            let kept = lock(&self.kept)
                .as_ref()
                .and_then(|(_, planned)| planned.clone());
            if let Some(Ok((plan, _))) = kept {
                return Some(plan);
            }
        }
        if let Some(plan) = lock(&self.handed).clone() {
            return Some(plan);
        }
        self.applied_document()
    }

    /// The workspace's Railway file, when it has one.
    fn railway_file(&self) -> Option<PathBuf> {
        super::super::planlocal::CONFIG_FILES
            .iter()
            .map(|name| self.project.join(".railway").join(name))
            .find(|file| file.is_file())
    }

    /// Everything a plan from the file reads, all of it again at every apply: the file, `applied-up.json`, the
    /// environment's snapshot by their times; `.railway/local.env` (stand-ins, `service.NAME=value`) and `state.json`
    /// (the remembered slice, public domains, secrets, ports) by their bytes, since the plan itself writes `state.json`
    /// again each time; the code files the file names.
    fn stamps_of(&self, file: &Path) -> Stamps {
        let modified =
            |path: &std::path::Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let bytes = |path: std::path::PathBuf| std::fs::read(path).ok();
        (
            (
                modified(file),
                modified(&self.state.join(super::super::plan::APPLIED_PLAN_FILE)),
                modified(&self.state.join(super::super::plan::snapshot::SNAPSHOT_FILE)),
            ),
            (
                bytes(self.project.join(".railway").join("local.env")),
                bytes(self.state.join("state.json")),
            ),
            code_file_stamps(&self.project.join(".railway"), file),
        )
    }

    /// An apply of the file's plan went well: what the apply itself wrote (`applied-up.json`, `state.json`) does not
    /// make the plan it applied stale. The plan kept stays the one in force while the file and what is written beside
    /// it by hand (`.railway/local.env`, the code files, the environment's snapshot) are as they were; any of those
    /// changed, the next asking plans again as before. Without it, the first asking after every apply ran node on the
    /// file again (found live: 1.2 s of every `/dev` answer on one CPU, after its apply had ended).
    pub fn applied_from_file(&self) {
        let Some(file) = self.railway_file() else {
            return;
        };
        let now = self.stamps_of(&file);
        if let Some((kept, Some(Ok(_)))) = lock(&self.kept).as_mut()
            && kept_by_hand(kept) == kept_by_hand(&now)
        {
            *kept = now;
        }
    }

    /// railway_file.rs's one rule (`source`), its plan kept while the file, `applied-up.json` and the
    /// environment's snapshot are as they were, so `/state` does not run node each time.
    fn file_planned(
        &self,
    ) -> Option<
        Result<
            (
                Arc<super::super::types::LocalPlan>,
                super::super::plan::PlanOptions,
            ),
            String,
        >,
    > {
        let file = self.railway_file()?;
        let stamps = self.stamps_of(&file);
        if let Some((at, planned)) = lock(&self.kept).as_ref() {
            if *at == stamps {
                return planned.clone();
            }
            // `/state` while another plan of this directory holds it (it is being planned again now): the last plan made
            // is said rather than waited for. With no last plan, the read waits as any other.
            let reading = READING_STATE.try_with(|reading| *reading).unwrap_or(false);
            if reading && super::super::plan::StateDirLock::is_held(&self.state) {
                return planned.clone();
            }
        }
        // Evaluated with the lend (railway_file.rs), so a workspace without the `railway` package plans too. With the
        // services that run now: their host ports stay theirs (planlocal.rs `settle_ports`, `router_port`). Planned with
        // none running, every port a running service holds read as taken by something else and moved: db's, cache's and
        // the router's definitions changed, and an edit to the api alone recreated them (found live: db and cache started
        // again on an edit to api's pre-deploy line).
        // The stack's name: the plan this file made last, else the one handed in (never `plan()`: it asks this).
        let slug = lock(&self.kept)
            .as_ref()
            .and_then(|(_, planned)| planned.as_ref()?.as_ref().ok().map(|(p, _)| p.slug.clone()))
            .or_else(|| lock(&self.handed).as_ref().map(|p| p.slug.clone()))
            .or_else(|| {
                super::super::plan::read_applied_document(&self.state)
                    .ok()
                    .flatten()
                    .map(|p| p.slug)
            });
        let planned = super::super::railway_file::plan_for_reapply(
            &self.project,
            &self.state,
            slug.as_deref()
                .map(|slug| self.running_keys(slug))
                .unwrap_or_default(),
        )
        .map(|planned| planned.map(|(plan, options)| (Arc::new(plan), options)));
        // `state.json` is the plan's own write: kept as the plan left it, so a plan that writes it does not make itself
        // stale for the next asking.
        let mut stamps = stamps;
        stamps.1.1 = std::fs::read(self.state.join("state.json")).ok();
        *lock(&self.kept) = Some((stamps, planned.clone()));
        planned
    }

    /// The keys of the services with a running container in the stack named `slug` (its Compose project), the router's
    /// included. Bounded (5 s); not known gives none.
    fn running_keys(&self, slug: &str) -> HashSet<String> {
        // Tests run no stack (and must not wait on a `docker` that may not answer here).
        if cfg!(test) {
            return Default::default();
        }
        let listed = docker::exec::run_blocking(&docker::exec::Cmd {
            timeout: Some(std::time::Duration::from_secs(5)),
            ..docker::exec::Cmd::docker(
                [
                    "ps",
                    "--filter",
                    &format!("label=com.docker.compose.project={slug}"),
                    "--filter",
                    "status=running",
                    "--format",
                    "{{.Label \"com.docker.compose.service\"}}",
                ]
                .map(String::from)
                .to_vec(),
            )
        });
        running_keys_of(slug, &listed, &self.last_running)
    }
}

type Planned = Result<
    (
        Arc<super::super::types::LocalPlan>,
        super::super::plan::PlanOptions,
    ),
    String,
>;

/// What of [`Stamps`] is written by hand, never by an apply: the file's time, the snapshot's time, `local.env` and the
/// code files.
type ByHand<'a> = (
    &'a Option<std::time::SystemTime>,
    &'a Option<std::time::SystemTime>,
    &'a Option<Vec<u8>>,
    &'a Vec<(std::path::PathBuf, Option<std::time::SystemTime>)>,
);

fn kept_by_hand(stamps: &Stamps) -> ByHand<'_> {
    (&stamps.0.0, &stamps.0.2, &stamps.1.0, &stamps.2)
}

type Stamps = (
    (
        Option<std::time::SystemTime>,
        Option<std::time::SystemTime>,
        Option<std::time::SystemTime>,
    ),
    (Option<Vec<u8>>, Option<Vec<u8>>),
    Vec<(std::path::PathBuf, Option<std::time::SystemTime>)>,
);

/// The code files the Railway file names (`codeFile: "./functions/x.ts"`, `code_file="..."`), relative to its
/// directory, each with the function's name when the file says it (`fn("name", { ... codeFile ... })`). Read from the
/// file's text: what the evaluation reads besides the file itself.
pub fn code_files_named(railway_dir: &Path, file: &Path) -> Vec<(Option<String>, PathBuf)> {
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        super::super::base::pattern::compile(
            r#"(?s)\bfn\(\s*["'`]([^"'`]+)["'`][^;]*?\bcode_?[Ff]ile\s*[:=]\s*["'`]([^"'`]+)["'`]"#,
        )
    });
    static ANY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        super::super::base::pattern::compile(r#"\bcode_?[Ff]ile\s*[:=]\s*["'`]([^"'`]+)["'`]"#)
    });
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let resolve = |given: &str| railway_dir.join(given.trim_start_matches("./"));
    let mut out: Vec<(Option<String>, PathBuf)> = NAMED
        .captures_iter(&text)
        .map(|c| (Some(c[1].to_string()), resolve(&c[2])))
        .collect();
    for c in ANY.captures_iter(&text) {
        let path = resolve(&c[1]);
        if !out.iter().any(|(_, p)| *p == path) {
            out.push((None, path));
        }
    }
    out
}

/// The code files the Railway file names, by their times: an edit to `.railway/functions/x.ts` alone plans again
/// (seen in testing: the edit did not reach the function). Only those files: a walk of the whole directory made the
/// plan stale on every asking somewhere live.
fn code_file_stamps(
    railway_dir: &Path,
    file: &Path,
) -> Vec<(std::path::PathBuf, Option<std::time::SystemTime>)> {
    code_files_named(railway_dir, file)
        .into_iter()
        .map(|(_, path)| {
            let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            (path, modified)
        })
        .collect()
}

/// The running keys a listing gives. A listing that failed or was cut is not "none running" (every port a running
/// service holds would then read as taken and be moved, recreating the data services): the set last known for the
/// stack stands, and none only when it was never known.
fn running_keys_of(
    slug: &str,
    listed: &docker::RunOut,
    last: &Mutex<HashMap<String, HashSet<String>>>,
) -> HashSet<String> {
    if listed.status != 0 || listed.error.is_some() {
        return lock(last).get(slug).cloned().unwrap_or_default();
    }
    let keys: HashSet<String> = listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    lock(last).insert(slug.to_string(), keys.clone());
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    // The code files the Railway file names are in the file plan's cache key, with their functions' names; nothing else
    // under .railway is (a walk of the whole directory made every request plan again somewhere live).
    #[test]
    fn the_code_files_named_by_the_railway_file_are_read_from_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let railway = dir.path().join(".railway");
        std::fs::create_dir_all(railway.join("functions")).unwrap();
        let file = railway.join("railway.ts");
        std::fs::write(
            &file,
            "const trending = fn(\"trending\", {\n  codeFile: \"./functions/trending.ts\",\n  cron: \"*/5 * * * *\",\n});\nconst hello = fn('hello', { codeFile: './functions/hello.ts' });\n",
        )
        .unwrap();
        let named = code_files_named(&railway, &file);
        assert_eq!(
            named,
            vec![
                (
                    Some("trending".to_string()),
                    railway.join("functions/trending.ts")
                ),
                (
                    Some("hello".to_string()),
                    railway.join("functions/hello.ts")
                ),
            ]
        );
    }

    /// A `docker ps` that failed or was cut is not "no service is running": the running set last known for the stack
    /// stands (none running would move every held port and recreate the data services on an edit).
    #[test]
    fn a_failed_running_listing_keeps_the_running_set_last_known() {
        let last = Mutex::new(std::collections::HashMap::new());
        let listed = docker::RunOut {
            status: 0,
            stdout: "db\nrailway-router\n".into(),
            ..Default::default()
        };
        let known = running_keys_of("demo", &listed, &last);
        assert_eq!(known.len(), 2);
        assert_eq!(running_keys_of("demo", &docker::timed_out(), &last), known);
        let failed = docker::RunOut {
            status: 1,
            stderr: "Cannot connect to the Docker daemon".into(),
            ..Default::default()
        };
        assert_eq!(running_keys_of("demo", &failed, &last), known);
        assert!(running_keys_of("other", &failed, &last).is_empty());
    }

    // "the plan on record is read again only when its file changed": the same Arc while the file is as it was, a
    // new plan once an apply wrote another.
    #[test]
    fn the_applied_document_is_parsed_again_only_when_it_changed() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let applied = AppliedPlan::new(project.path().to_path_buf(), state.path().to_path_buf());
        assert!(applied.plan_cached().is_none());
        let mut plan: LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        super::super::super::plan::write_applied_document(state.path(), &plan).unwrap();
        let first = applied.plan_cached().unwrap();
        assert!(Arc::ptr_eq(&first, &applied.plan_cached().unwrap()));
        assert!(Arc::ptr_eq(&first, &applied.plan().unwrap()));
        plan.slug = format!("{}-next", plan.slug);
        super::super::super::plan::write_applied_document(state.path(), &plan).unwrap();
        assert_eq!(applied.plan_cached().unwrap().slug, plan.slug);
    }

    // "an apply's own writes do not make the plan it applied stale": after a good apply the file's plan is kept under
    // the files as the apply left them; a change by hand (local.env, the file itself) still plans again.
    #[test]
    fn the_files_plan_stays_in_force_after_its_own_apply_and_not_after_a_change_by_hand() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let railway = project.path().join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        let file = railway.join("railway.ts");
        std::fs::write(&file, "export default {};\n").unwrap();
        let applied = AppliedPlan::new(project.path().to_path_buf(), state.path().to_path_buf());
        let plan: LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        let planned: Planned = Ok((Arc::new(plan), Default::default()));
        *lock(&applied.kept) = Some((applied.stamps_of(&file), Some(planned)));
        let kept_now = || lock(&applied.kept).as_ref().unwrap().0.clone();
        // The apply writes its record and state.json.
        std::fs::write(
            state
                .path()
                .join(super::super::super::plan::APPLIED_PLAN_FILE),
            "{}",
        )
        .unwrap();
        std::fs::write(state.path().join("state.json"), "{\"ports\":{}}").unwrap();
        assert_ne!(kept_now(), applied.stamps_of(&file), "stale before");
        applied.applied_from_file();
        assert_eq!(
            kept_now(),
            applied.stamps_of(&file),
            "kept after its own apply"
        );
        // A change by hand beside it: not taken for the apply's own.
        std::fs::write(railway.join("local.env"), "service.web.X=1\n").unwrap();
        std::fs::write(state.path().join("state.json"), "{\"ports\":{\"a\":1}}").unwrap();
        applied.applied_from_file();
        assert_ne!(
            kept_now(),
            applied.stamps_of(&file),
            "planned again after a change by hand"
        );
    }
}
