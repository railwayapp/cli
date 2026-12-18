//! The stack against a scripted Docker: what it runs, in what order, and what it writes.

use super::*;
use crate::commands::stack_engine::plan::{PREDEPLOY_SUFFIX, PlanOptions, Router};
use crate::commands::stack_engine::up::{BringUpRequest, BringUps, JobState, Started};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A Docker that keeps containers in memory and records every command (`program args…`), in order.
/// One row of a scripted `docker ps`: id, service, name, state, status.
pub(crate) type PsRow = (String, String, String, String, String);

#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) calls: StdMutex<Vec<String>>,
    /// (id, service, name, state, status)
    pub(crate) rows: StdMutex<Vec<PsRow>>,
    pub(crate) healthchecked: HashSet<String>,
    pub(crate) slug: String,
    pub(crate) next: AtomicUsize,
    pub(crate) predeploy_exit: i32,
    /// Services whose containers exit at once, with this code.
    pub(crate) exits: HashMap<String, i32>,
    /// `image inspect <ref> --format {{.Architecture}}` answers for these only; `pull` works for `pullable`.
    pub(crate) present: Vec<String>,
    pub(crate) pullable: Vec<String>,
    pub(crate) arch: String,
}

impl Fake {
    pub(crate) fn for_plan(plan: &LocalPlan) -> Self {
        Self {
            healthchecked: plan
                .services
                .iter()
                .filter(|s| s.healthcheck.is_some())
                .map(|s| s.key.clone())
                .collect(),
            slug: plan.slug.clone(),
            arch: "arm64".into(),
            ..Default::default()
        }
    }
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub(crate) fn ps(&self) -> String {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .map(|(id, service, name, state, status)| json!({ "ID": id, "Names": name, "State": state, "Status": status, "Labels": format!("com.docker.compose.project={},com.docker.compose.service={service}", self.slug) }).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }
    /// `compose … up -d --no-deps --quiet-pull [--remove-orphans] --scale k=n … keys`: the containers it makes.
    pub(crate) fn up(&self, args: &[String]) {
        let mut scale: HashMap<String, usize> = HashMap::new();
        let mut keys = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--scale" {
                let (k, n) = it.next().unwrap().split_once('=').unwrap();
                scale.insert(k.into(), n.parse().unwrap());
            } else if !arg.starts_with('-') && arg != "up" {
                keys.push(arg.clone());
            }
        }
        let mut rows = self.rows.lock().unwrap();
        for key in keys {
            rows.retain(|r| r.1 != key);
            for i in 1..=*scale.get(&key).unwrap_or(&1) {
                let id = format!("c{}", self.next.fetch_add(1, Ordering::SeqCst));
                let (state, status) = if key.ends_with(PREDEPLOY_SUFFIX) {
                    (
                        "exited",
                        format!("Exited ({}) 1 second ago", self.predeploy_exit),
                    )
                } else if let Some(code) = self.exits.get(&key) {
                    ("exited", format!("Exited ({code}) 1 second ago"))
                } else if self.healthchecked.contains(&key) {
                    ("running", "Up 2 seconds (healthy)".to_string())
                } else {
                    ("running", "Up 2 seconds".to_string())
                };
                rows.push((
                    id,
                    key.clone(),
                    format!("{}-{key}-{i}", self.slug),
                    state.into(),
                    status,
                ));
            }
        }
    }
}

pub(crate) fn ok(stdout: &str) -> RunOut {
    RunOut {
        status: 0,
        stdout: stdout.into(),
        ..Default::default()
    }
}

pub(crate) fn no(stderr: &str) -> RunOut {
    RunOut {
        status: 1,
        stderr: stderr.into(),
        ..Default::default()
    }
}

#[async_trait]
impl Exec for Fake {
    async fn run(&self, cmd: Cmd) -> RunOut {
        self.calls.lock().unwrap().push(cmd.line());
        let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match (cmd.program.as_str(), a.as_slice()) {
            ("railpack", _) => ok("railpack 0.44.0"),
            ("docker", ["version", ..]) => ok(&format!("{}\n", self.arch)),
            ("docker", ["info", ..]) => {
                ok("[[Backing Filesystem extfs] [io.containerd.snapshotter.v1 true]]")
            }
            ("docker", ["buildx", ..]) => ok(""),
            (
                "docker",
                [
                    "image",
                    "inspect",
                    reference,
                    "--format",
                    "{{.Architecture}}",
                ],
            ) => {
                if self.present.iter().any(|p| p.as_str() == *reference) {
                    ok(&format!("{}\n", self.arch))
                } else {
                    no("No such image")
                }
            }
            ("docker", ["image", "inspect", _, "--format", format]) if *format == PIN_FORMAT => ok(
                "[\"sha256:aaa\",\"sha256:bbb\"]\n{\"Env\":[\"PATH=/bin\",\"RAILPACK_BUILT_AT=123\"],\"Cmd\":[\"bun\",\"run\",\"src/index.ts\"],\"WorkingDir\":\"/app\"}\n",
            ),
            ("docker", ["pull", "--quiet", reference]) => {
                if self.pullable.iter().any(|p| p.as_str() == *reference) {
                    ok("")
                } else {
                    no("Error response from daemon: manifest unknown")
                }
            }
            ("docker", ["tag", ..]) => ok(""),
            ("docker", ["ps", ..]) => ok(&self.ps()),
            ("docker", ["compose", _, _, _, _, _, _, rest @ ..]) => {
                if rest.first() == Some(&"up") {
                    self.up(&cmd.args[7..]);
                }
                ok("")
            }
            ("nft", _) => ok(""),
            _ => ok(""),
        }
    }
}

pub(crate) fn quick() -> StackOptions {
    StackOptions {
        poll: Duration::ZERO,
        settle: Duration::ZERO,
        blocked: None,
        railpack: None,
        railpack_fetch: Some(Arc::new(|| {
            Box::pin(async { Ok("/cache/railpack".to_string()) })
        })),
        start_timeout: None,
        start_scale: 1,
        pull_timeout: Duration::from_secs(5),
        direct: false,
        dead_reference_ms: follow::DEAD_REFERENCE_START_MS,
        events: Arc::new(|_: &str| Arc::new(NoEvents) as Arc<dyn docker::EventSource>),
        router_serving: Arc::new(|_| Box::pin(async { None })),
        router_wait: Duration::ZERO,
        early_timeout: Duration::from_secs(5),
        on_ready: None,
        guard_record: None,
        on_applied: None,
        fit: false,
        plugins: false,
        annotate: Some(Arc::new(
            crate::commands::stack_engine::devmode::dev_plan::annotate_plan,
        )),
        publish: Some(Arc::new(
            crate::commands::stack_engine::server::StatusPublish,
        )),
    }
}

/// One service built from the checkout (`api`, railpack, a pre-deploy step, two replicas), the environment's
/// Postgres (`db`, its data a clone's volume) and Redis (`cache`): the plan of
/// plan_fixtures/plans/demo-only-api.json, with the bucket store left out.
pub(crate) fn three(context: &Path) -> LocalPlan {
    let mut plan: LocalPlan =
        serde_json::from_str(include_str!("../plan_fixtures/plans/demo-only-api.json")).unwrap();
    plan.storage = None;
    plan.buckets.clear();
    plan.router = Router {
        routes: plan
            .router
            .routes
            .iter()
            .filter(|r| r.upstream != "railway-storage")
            .cloned()
            .collect(),
        ..plan.router.clone()
    };
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .build
        .as_mut()
        .unwrap()
        .context = context.to_string_lossy().into_owned();
    plan
}

pub(crate) async fn bring_up(
    state: &Path,
    stack: Arc<DockerStack>,
    plan: LocalPlan,
) -> crate::commands::stack_engine::up::BringUpJob {
    bring_up_as(state, stack, plan, false).await
}

pub(crate) async fn bring_up_as(
    state: &Path,
    stack: Arc<DockerStack>,
    plan: LocalPlan,
    reapply: bool,
) -> crate::commands::stack_engine::up::BringUpJob {
    let ups = BringUps::new(state, stack);
    let Started::Job { mut done, .. } = ups
        .start(BringUpRequest {
            plan,
            options: PlanOptions::default(),
            same_data: None,
            reapply,
        })
        .await
    else {
        panic!("busy")
    };
    tokio::time::timeout(Duration::from_secs(20), done.wait_for(|d| *d))
        .await
        .expect("the bring-up ended")
        .unwrap();
    ups.last().await.unwrap()
}

// The daemon's re-apply builds with the Railpack frontend by the digest an earlier build resolved; a caller's bring-up
// asks by tag, as does a re-apply with no digest known for this version.
#[tokio::test]
pub(crate) async fn a_reapply_builds_with_the_railpack_frontend_pinned_by_digest() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let syntax_of = |reapply: bool, version: &str| {
        let digest = digest.clone();
        let version = version.to_string();
        async move {
            let state = tempfile::tempdir().unwrap();
            let context = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(state.path().join("build")).unwrap();
            std::fs::write(
                state.path().join("build").join(reuse::FRONTEND_FILE),
                json!({ "version": version, "digest": digest }).to_string(),
            )
            .unwrap();
            let plan = three(context.path());
            let fake = Arc::new(Fake::for_plan(&plan));
            let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
            let job = bring_up_as(state.path(), stack, plan, reapply).await;
            assert_eq!(job.state, JobState::Done, "{job:?}");
            fake.calls()
                .into_iter()
                .find(|c| c.starts_with("docker buildx build"))
                .and_then(|c| {
                    c.split(' ')
                        .find_map(|w| w.strip_prefix("BUILDKIT_SYNTAX=").map(String::from))
                })
                .expect("a Railpack build")
        }
    };
    assert_eq!(
        syntax_of(true, RAILPACK_VERSION).await,
        format!("{RAILPACK_FRONTEND}@{digest}")
    );
    assert_eq!(syntax_of(false, RAILPACK_VERSION).await, RAILPACK_FRONTEND);
    assert_eq!(syntax_of(true, "0.1.0").await, RAILPACK_FRONTEND);
}

// The router is up before the first wave; the data wave, then (while it waits) the services'
// containers created, then the pre-deploy, then the services wave, the only one with `--remove-orphans`. The service
// runs the image just built and pinned; the state and Compose files are the owner's only.
#[tokio::test]
pub(crate) async fn first_bring_up_starts_router_data_pre_deploy_then_services_in_order() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    let job = bring_up(state.path(), stack, plan).await;
    assert_eq!(job.state, JobState::Done, "{job:?}");

    let calls = fake.calls();
    let at = |found: fn(&str) -> bool| {
        calls
            .iter()
            .position(|c| found(c))
            .unwrap_or_else(|| panic!("{calls:#?}"))
    };
    let router = at(|c| c.contains("compose.early.json up ") && c.ends_with(" railway-router"));
    let build = at(|c| c.starts_with("docker buildx build"));
    let data = at(|c| c.contains(" up ") && c.ends_with(" db cache"));
    let create = at(|c| c.contains(" create ") && c.ends_with(" api railway-router"));
    let predeploy = at(|c| c.contains(" up ") && c.ends_with(" api-predeploy"));
    let services = at(|c| c.contains(" up ") && c.ends_with(" api railway-router"));
    assert!(router < data && build < data, "{calls:#?}");
    assert!(
        data < create && create < predeploy && predeploy < services,
        "{calls:#?}"
    );
    assert!(calls[services].contains("--remove-orphans --scale api=2"));
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.contains("--remove-orphans"))
            .count(),
        1,
        "{calls:#?}"
    );

    let read = |name: &str| std::fs::read_to_string(state.path().join(name)).unwrap();
    let composed: Value = serde_json::from_str(&read("compose.json")).unwrap();
    let pinned = pinned_tag(
        "local/sampleapp-api:latest",
        "[\"sha256:aaa\",\"sha256:bbb\"]\n{\"Env\":[\"PATH=/bin\",\"RAILPACK_BUILT_AT=123\"],\"Cmd\":[\"bun\",\"run\",\"src/index.ts\"],\"WorkingDir\":\"/app\"}",
    );
    assert_eq!(composed["services"]["api"]["image"], json!(pinned));
    assert!(read("router/Caddyfile").contains("api"));
    assert!(
        !state.path().join("cron/root").exists(),
        "no crontab: the engine runs the schedules"
    );
    assert!(state.path().join("router/site/index.html").exists());
    let saved: Value = serde_json::from_str(&read("state.json")).unwrap();
    assert_eq!(
        saved["applied"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        composed["services"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["state.json", "compose.json"] {
            let mode = std::fs::metadata(state.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }
}

#[tokio::test]
pub(crate) async fn a_second_bring_up_of_the_same_plan_leaves_what_is_settled() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    assert_eq!(
        bring_up(state.path(), stack.clone(), plan.clone())
            .await
            .state,
        JobState::Done
    );
    let first = fake.calls().len();
    let job = bring_up(state.path(), stack, plan).await;
    assert_eq!(job.state, JobState::Done, "{job:?}");
    let again: Vec<String> = fake.calls()[first..].to_vec();
    // Same definitions, every replica running and healthy: no wave is handed to Compose,
    // only the build and the looks.
    assert!(!again.iter().any(|c| c.contains(" up -d ")), "{again:#?}");
}

#[tokio::test]
pub(crate) async fn a_pre_deploy_that_exits_non_zero_fails_the_bring_up_before_the_services_wave() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Fake {
        predeploy_exit: 3,
        ..Fake::for_plan(&plan)
    });
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    let job = bring_up(state.path(), stack, plan).await;
    assert_eq!(job.state, JobState::Failed);
    let failure = job.failure.unwrap();
    assert_eq!(failure.step, "start");
    assert!(
        failure.reason.contains("pre-deploy exited 3"),
        "{}",
        failure.reason
    );
    assert!(
        !fake.calls().iter().any(|c| c.contains("--remove-orphans")),
        "the services wave is never started"
    );
    assert!(
        !state.path().join("state.json").exists()
            || !std::fs::read_to_string(state.path().join("state.json"))
                .unwrap()
                .contains("\"applied\"")
    );
}

/// A service's variables reach `railpack prepare` through its environment and by name only on its command line: a
/// value (a database password, an API key) is never in any process's argument list, where `ps` shows it to every
/// user of the machine.
#[tokio::test]
pub(crate) async fn no_variable_value_is_on_a_build_command_line() {
    struct Seen(Fake, StdMutex<Vec<Cmd>>);
    #[async_trait]
    impl Exec for Seen {
        async fn run(&self, cmd: Cmd) -> RunOut {
            self.1.lock().unwrap().push(cmd.clone());
            self.0.run(cmd).await
        }
    }
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let mut plan = three(context.path());
    let api = plan
        .services
        .iter_mut()
        .find(|s| s.build.is_some())
        .unwrap();
    api.build.as_mut().unwrap().builder = crate::commands::stack_engine::plan::Builder::Railpack;
    api.env.insert(
        "PROBE_SECRET".into(),
        crate::commands::stack_engine::plan::VarEntry {
            value: "value-that-must-not-be-seen".into(),
            origin: crate::commands::stack_engine::types::Origin::Environment,
            detail: None,
            masked: None,
        },
    );
    let seen = Arc::new(Seen(Fake::for_plan(&plan), StdMutex::new(Vec::new())));
    let stack = Arc::new(DockerStack::with(state.path(), seen.clone(), quick()));
    bring_up(state.path(), stack, plan).await;
    let cmds = seen.1.lock().unwrap().clone();
    let prepare = cmds
        .iter()
        .find(|c| c.args.first().map(String::as_str) == Some("prepare"))
        .expect("railpack prepare ran");
    assert!(
        prepare
            .args
            .windows(2)
            .any(|w| w == ["--env", "PROBE_SECRET"]),
        "{:?}",
        prepare.args
    );
    assert!(
        prepare
            .env
            .iter()
            .any(|(k, v)| k == "PROBE_SECRET" && v == "value-that-must-not-be-seen"),
        "the value reaches railpack through its environment"
    );
    for cmd in &cmds {
        assert!(
            !cmd.args
                .iter()
                .any(|a| a.contains("value-that-must-not-be-seen")),
            "a variable's value on a command line: {} {:?}",
            cmd.program,
            cmd.args
        );
    }
}

/// A build's log is readable by its owner only: what a build prints can carry a variable's value.
#[cfg(unix)]
#[tokio::test]
pub(crate) async fn a_build_log_is_its_owners_only() {
    use std::os::unix::fs::PermissionsExt;
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let key = plan
        .services
        .iter()
        .find(|s| s.build.is_some())
        .unwrap()
        .key
        .clone();
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake, quick()));
    bring_up(state.path(), stack, plan).await;
    let log = state.path().join("build").join(format!("{key}.log"));
    let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{}", log.display());
}

#[tokio::test]
pub(crate) async fn a_build_that_fails_starts_nothing() {
    struct Broken(Fake);
    #[async_trait]
    impl Exec for Broken {
        async fn run(&self, cmd: Cmd) -> RunOut {
            if cmd.args.first().map(String::as_str) == Some("buildx")
                && cmd.args.get(1).map(String::as_str) == Some("build")
            {
                self.0.calls.lock().unwrap().push(cmd.line());
                return no(
                    "ERROR: failed to solve: process \"bun install\" did not complete successfully",
                );
            }
            self.0.run(cmd).await
        }
    }
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Broken(Fake::for_plan(&plan)));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    let job = bring_up(state.path(), stack, plan).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.failure.as_ref().unwrap().step, "build");
    // Nothing started or replaced. Only the router, started early (before the builds).
    assert!(
        !fake
            .0
            .calls()
            .iter()
            .any(|c| c.starts_with("docker compose")
                && !c.contains("compose.early.json up -d --no-deps --quiet-pull railway-router")),
        "{:#?}",
        fake.0.calls()
    );
}

/// A clone's repository and directory come from a plan: after `--`, so a value that begins with `-` (such as
/// `--template=<dir with hooks>`) is a name and never an option of `git clone`.
#[tokio::test]
pub(crate) async fn a_clone_directory_is_never_read_as_an_option() {
    struct Clones(Fake);
    #[async_trait]
    impl Exec for Clones {
        async fn run(&self, cmd: Cmd) -> RunOut {
            if cmd.program == "git" {
                self.0.calls.lock().unwrap().push(cmd.args.join(" "));
                return no("fatal: repository not found");
            }
            self.0.run(cmd).await
        }
    }
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let mut plan = three(context.path());
    let built = plan
        .services
        .iter_mut()
        .find(|s| s.build.is_some())
        .unwrap();
    built.build.as_mut().unwrap().clone = Some(crate::commands::stack_engine::types::BuildClone {
        repo: "owner/app".into(),
        branch: None,
        directory: state
            .path()
            .join("sources/app")
            .to_string_lossy()
            .into_owned(),
    });
    let fake = Arc::new(Clones(Fake::for_plan(&plan)));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    let job = bring_up(state.path(), stack, plan).await;
    assert_eq!(job.state, JobState::Failed);
    let clone = fake
        .0
        .calls()
        .into_iter()
        .find(|c| c.starts_with("clone "))
        .expect("a clone was asked");
    assert_eq!(
        clone,
        format!(
            "clone --depth 1 -- https://github.com/owner/app.git {}",
            state.path().join("sources/app").display()
        )
    );
}

/// A caller's plan clones only into the stack's own `sources` directory and only an `owner/name` repository: any
/// other directory or repository fails the build before `git` is asked.
#[tokio::test]
pub(crate) async fn a_clone_outside_the_stacks_sources_is_refused() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let elsewhere = state.path().join("sources/../../elsewhere");
    for (repo, directory) in [
        ("owner/app", elsewhere.to_string_lossy().into_owned()),
        ("owner/app", "/tmp/app".to_string()),
        (
            "../app",
            state
                .path()
                .join("sources/app")
                .to_string_lossy()
                .into_owned(),
        ),
    ] {
        let mut plan = three(context.path());
        let built = plan
            .services
            .iter_mut()
            .find(|s| s.build.is_some())
            .unwrap();
        built.build.as_mut().unwrap().clone =
            Some(crate::commands::stack_engine::types::BuildClone {
                repo: repo.into(),
                branch: None,
                directory,
            });
        let fake = Arc::new(Fake::for_plan(&plan));
        let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
        let job = bring_up(state.path(), stack, plan).await;
        assert_eq!(job.state, JobState::Failed);
        assert!(
            !fake.calls().iter().any(|c| c.contains("clone --depth")),
            "{repo}"
        );
    }
}

#[tokio::test]
pub(crate) async fn a_missing_build_context_fails_the_build_naming_it_before_any_docker_work() {
    let state = tempfile::tempdir().unwrap();
    let plan = three(Path::new("/nowhere/at/all"));
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    let job = bring_up(state.path(), stack, plan).await;
    let lines = job.failure.unwrap().lines;
    assert!(
        lines.iter().any(|l| l.contains("/nowhere/at/all")),
        "{lines:?}"
    );
    // Nothing but the router's early start, which comes before the builds.
    let others: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|c| !c.starts_with("docker ps -a") && !c.contains("compose.early.json"))
        .collect();
    assert!(others.is_empty(), "{others:?}");
}

/// `nft` as a kernel would answer: `-f <file>` applies (or refuses with `refuse`), `list table` prints what was applied.
#[derive(Default)]
pub(crate) struct Kernel {
    pub(crate) calls: StdMutex<Vec<String>>,
    pub(crate) table: StdMutex<Option<String>>,
    pub(crate) refuse: Option<String>,
    /// Applied, but the kernel does not hold the rules when read back.
    pub(crate) loses: bool,
    pub(crate) getent: Vec<(String, String)>,
}

#[async_trait]
impl Exec for Kernel {
    async fn run(&self, cmd: Cmd) -> RunOut {
        let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        self.calls
            .lock()
            .unwrap()
            .push(if a.first() == Some(&"-f") {
                format!("{} -f <file>", cmd.program)
            } else {
                cmd.line()
            });
        match (cmd.program.as_str(), a.as_slice()) {
            ("nft", ["-f", file]) => {
                if let Some(refuse) = &self.refuse {
                    return no(refuse);
                }
                let rules = std::fs::read_to_string(file).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                        0o600,
                        "the rules are written 0600"
                    );
                }
                *self.table.lock().unwrap() = Some(if self.loses {
                    "table inet railway_stack_guard {}".into()
                } else {
                    rules
                });
                ok("")
            }
            ("nft", ["list", "table", "inet", "railway_stack_guard"]) => {
                match self.table.lock().unwrap().clone() {
                    Some(table) => ok(&table),
                    None => no("Error: No such file or directory"),
                }
            }
            ("getent", ["ahosts", name]) => ok(&self
                .getent
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, a)| format!("{a}      STREAM {name}\n{a}      DGRAM\n"))
                .collect::<String>()),
            _ => ok(""),
        }
    }
}

/// What an engine started with `--block-network fd12::/16 --block-network 10.0.0.0/8` blocks, on a machine whose
/// resolver is inside the first.
pub(crate) fn blocking() -> Option<guard::Blocked> {
    guard::blocked(
        &["fd12::/16".into(), "10.0.0.0/8".into()],
        Some("search example.internal\nnameserver\tfd12::10\n"),
    )
}

// "the guard is installed and then read back from the kernel, by awaited processes: it resolves only
// when the rules were read back, throws when they were not, and runs nothing when nothing is blocked", over the
// stack the apply calls; and "the guard: …" (attached services pass, by name).
#[tokio::test]
pub(crate) async fn the_apply_installs_the_guard_and_reads_it_back_before_anything() {
    let state = tempfile::tempdir().unwrap();
    let mut plan = three(Path::new("/x"));
    let on = |exec: Arc<Kernel>| {
        DockerStack::with(
            state.path(),
            exec,
            StackOptions {
                blocked: blocking(),
                ..quick()
            },
        )
    };

    let kernel = Arc::new(Kernel::default());
    let said = on(kernel.clone()).ensure_guard(&plan).await.unwrap();
    assert_eq!(said.state, "on");
    assert_eq!(
        kernel.calls.lock().unwrap().clone(),
        vec![
            "nft -f <file>".to_string(),
            format!("nft list table inet {GUARD_TABLE}")
        ]
    );
    assert_eq!(
        kernel.table.lock().unwrap().clone().unwrap(),
        guard::guard_rules(&blocking().unwrap(), &[])
    );

    // An attached service: resolved on the machine's resolver, its addresses let through by name.
    plan.attached = vec![crate::commands::stack_engine::types::Attached {
        name: "cache".into(),
        host: "cache.example.internal".into(),
    }];
    let kernel = Arc::new(Kernel {
        getent: vec![("cache.example.internal".into(), "10.254.1.9".into())],
        ..Default::default()
    });
    let said = on(kernel.clone()).ensure_guard(&plan).await.unwrap();
    assert_eq!(
        (said.state.as_str(), said.attached.clone()),
        ("on", vec!["cache".to_string()])
    );
    assert!(
        kernel
            .table
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .contains("ip daddr 10.254.1.9 counter accept comment \"attached: cache\"")
    );
    assert_eq!(
        kernel.calls.lock().unwrap()[0],
        "getent ahosts cache.example.internal"
    );
    plan.attached.clear();

    // The rules were not applied: nothing is read back, and it fails with nft's word and what to do.
    let kernel = Arc::new(Kernel {
        refuse: Some("Error: Could not process rule: Operation not permitted\nmore".into()),
        ..Default::default()
    });
    let error = on(kernel.clone()).ensure_guard(&plan).await.unwrap_err();
    assert!(
        error.contains("Operation not permitted") && error.contains("without --block-network"),
        "nft's word and the way out: {error}"
    );
    assert_eq!(
        kernel.calls.lock().unwrap().clone(),
        vec!["nft -f <file>".to_string()]
    );
    // Applied, but the kernel does not hold the rules when read back: never `on`.
    let kernel = Arc::new(Kernel {
        loses: true,
        ..Default::default()
    });
    assert!(
        on(kernel)
            .ensure_guard(&plan)
            .await
            .unwrap_err()
            .contains("could not be installed")
    );
    // Nothing blocked: nothing runs.
    let kernel = Arc::new(Kernel::default());
    let none = DockerStack::with(state.path(), kernel.clone(), quick());
    assert_eq!(none.ensure_guard(&plan).await.unwrap().state, "none");
    assert!(kernel.calls.lock().unwrap().is_empty());
}

// "the isolation guard is installed by one module, and `up` installs it before it starts or
// builds anything": on a private network the bring-up's first commands are the guard's; one that cannot be installed
// fails the bring-up at its guard step with nothing pulled, built or started.
#[tokio::test]
pub(crate) async fn a_bring_up_on_a_private_network_guards_first_and_starts_nothing_unguarded() {
    struct Both {
        docker: Fake,
        kernel: Kernel,
        order: StdMutex<Vec<String>>,
    }
    #[async_trait]
    impl Exec for Both {
        async fn run(&self, cmd: Cmd) -> RunOut {
            self.order.lock().unwrap().push(cmd.program.clone());
            if cmd.program == "nft" || cmd.program == "getent" {
                self.kernel.run(cmd).await
            } else {
                self.docker.run(cmd).await
            }
        }
    }
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let both = Arc::new(Both {
        docker: Fake::for_plan(&plan),
        kernel: Kernel::default(),
        order: Default::default(),
    });
    let stack = Arc::new(DockerStack::with(
        state.path(),
        both.clone(),
        StackOptions {
            blocked: blocking(),
            ..quick()
        },
    ));
    let job = bring_up(state.path(), stack, plan.clone()).await;
    assert_eq!(job.state, JobState::Done, "{job:?}");
    let order = both.order.lock().unwrap().clone();
    assert_eq!(
        order[..2],
        ["nft".to_string(), "nft".to_string()],
        "the guard before anything: {order:?}"
    );
    assert!(!order[2..].iter().any(|p| p == "nft"));

    let refused = Arc::new(Both {
        docker: Fake::for_plan(&plan),
        kernel: Kernel {
            refuse: Some("Error: Operation not permitted".into()),
            ..Default::default()
        },
        order: Default::default(),
    });
    let stack = Arc::new(DockerStack::with(
        state.path(),
        refused.clone(),
        StackOptions {
            blocked: blocking(),
            ..quick()
        },
    ));
    let job = bring_up(state.path(), stack, plan).await;
    let failure = job.failure.unwrap();
    assert_eq!(failure.step, "guard");
    assert!(failure.reason.contains("guard"), "{}", failure.reason);
    assert!(
        refused.docker.calls().is_empty(),
        "nothing pulled, built or started: {:?}",
        refused.docker.calls()
    );
    assert_eq!(refused.order.lock().unwrap().clone(), vec!["nft"]);
}

// A deployed image whose pinned reference will not pull runs its tag, and says why;
// one already here, for this CPU, is not pulled.
#[tokio::test]
pub(crate) async fn a_deployed_image_falls_back_to_its_tag_and_is_not_pulled_when_here() {
    let state = tempfile::tempdir().unwrap();
    let mut plan = three(Path::new("/x"));
    let web = plan.services.iter_mut().find(|s| s.key == "cache").unwrap();
    web.deployed = Some(crate::commands::stack_engine::plan::DeployedImage {
        image: "reg/web:main".into(),
        reference: "reg/web:main@sha256:1".into(),
        digest: Some("sha256:1".into()),
        deployment_id: None,
    });
    web.image = "reg/web:main@sha256:1".into();
    let service = web.clone();
    let fake = Arc::new(Fake {
        pullable: vec!["reg/web:main".into()],
        ..Fake::for_plan(&plan)
    });
    let stack = DockerStack::with(state.path(), fake, quick());
    let check = stack.check_image(&service).await;
    assert!(
        matches!(&check, ImageCheck::Use { image, reason: Some(r) } if image == "reg/web:main" && r.contains("manifest unknown")),
        "{check:?}"
    );
    let fake = Arc::new(Fake {
        present: vec!["reg/web:main@sha256:1".into()],
        ..Fake::for_plan(&plan)
    });
    let stack = DockerStack::with(state.path(), fake.clone(), quick());
    assert_eq!(stack.check_image(&service).await, ImageCheck::Ready);
    assert!(!fake.calls().iter().any(|c| c.contains("pull")));
}

// ---------------------------------------------------------------------------------------------------------------
// One wave followed, against a Docker whose containers change as a test says.
// ---------------------------------------------------------------------------------------------------------------

/// Docker's events, pushed by the test.
#[derive(Default)]
pub(crate) struct PushedEvents {
    pub(crate) queue: StdMutex<Vec<docker::ContainerEvent>>,
}

impl docker::EventSource for PushedEvents {
    fn wait(&self, ms: u64) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms.min(5))))
    }
    fn drain(&self) -> Vec<docker::ContainerEvent> {
        std::mem::take(&mut *self.queue.lock().unwrap())
    }
    fn close(&self) {}
}

/// A Docker for one wave of one service: `up` makes its containers in `made` state; `exec` of the probe answers
/// `probe_ok`; `start <id>` runs a container again; `inspect` of the restart label says `on-failure`.
pub(crate) struct Live {
    pub(crate) calls: StdMutex<Vec<String>>,
    pub(crate) rows: StdMutex<Vec<PsRow>>,
    pub(crate) made: (&'static str, &'static str),
    pub(crate) probe_ok: std::sync::atomic::AtomicBool,
    pub(crate) own_check_ok: bool,
    pub(crate) events: Arc<PushedEvents>,
    /// Container ids `up` makes die at once (exit 1), as their `die` events.
    pub(crate) die_on_up: usize,
    /// How many times a `docker start` of a container makes it die again.
    pub(crate) die_on_start: AtomicUsize,
    pub(crate) address: String,
    /// `up` leaves the service's container as it is (Compose found nothing to replace).
    pub(crate) keep_on_up: bool,
}

impl Live {
    pub(crate) fn new(made: (&'static str, &'static str)) -> Self {
        Self {
            calls: Default::default(),
            rows: Default::default(),
            made,
            probe_ok: true.into(),
            own_check_ok: false,
            events: Default::default(),
            die_on_up: 0,
            die_on_start: AtomicUsize::new(0),
            address: String::new(),
            keep_on_up: false,
        }
    }
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub(crate) fn die(&self, id: &str) {
        let mut rows = self.rows.lock().unwrap();
        let row = rows.iter_mut().find(|r| r.0 == id).unwrap();
        row.3 = "exited".into();
        row.4 = "Exited (1) 1 second ago".into();
        self.events
            .queue
            .lock()
            .unwrap()
            .push(docker::ContainerEvent {
                action: "die".into(),
                service: row.1.clone(),
                name: row.2.clone(),
                id: id.into(),
                exit_code: Some(1),
                at: 0,
            });
    }
}

#[async_trait]
impl Exec for Live {
    async fn run(&self, cmd: Cmd) -> RunOut {
        self.calls.lock().unwrap().push(cmd.line());
        let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match a.as_slice() {
            ["ps", ..] => ok(&self.rows.lock().unwrap().iter().map(|(id, service, name, state, status)| json!({ "ID": id, "Names": name, "State": state, "Status": status, "Labels": format!("com.docker.compose.project=sampleapp,com.docker.compose.service={service}") }).to_string()).collect::<Vec<_>>().join("\n")),
            ["compose", _, _, _, _, _, _, "up", rest @ ..] => {
                let key = rest.last().unwrap().to_string();
                if self.keep_on_up {
                    return ok("");
                }
                let ids: Vec<String> = {
                    let mut rows = self.rows.lock().unwrap();
                    rows.retain(|r| r.1 != key);
                    rows.push(("c1".into(), key.clone(), format!("sampleapp-{key}-1"), self.made.0.into(), self.made.1.into()));
                    vec!["c1".into()]
                };
                for id in ids.iter().take(self.die_on_up) {
                    self.die(id);
                }
                ok("")
            }
            ["exec", _, "/bin/sh", "-c", _] => if self.probe_ok.load(Ordering::SeqCst) { ok("") } else { no("") },
            ["inspect", _, "--format", "{{json .Config.Healthcheck.Test}}"] => ok("[\"CMD-SHELL\",\"true\"]"),
            ["exec", _, "sh", "-c", _] => if self.own_check_ok { ok("") } else { no("") },
            ["inspect", "--format", label, _] if label.contains("dev.railway.local.restart") => ok("on-failure\n"),
            ["inspect", "--format", f, ids @ ..] if f.starts_with("{{.Id}}") => ok(&ids.iter().map(|id| format!("{id} {}", self.address)).collect::<Vec<_>>().join("\n")),
            ["start", id] => {
                let id = id.to_string();
                {
                    let mut rows = self.rows.lock().unwrap();
                    let row = rows.iter_mut().find(|r| r.0 == id).unwrap();
                    row.3 = self.made.0.into();
                    row.4 = self.made.1.into();
                }
                if self.die_on_start.load(Ordering::SeqCst) > 0 {
                    self.die_on_start.fetch_sub(1, Ordering::SeqCst);
                    self.die(&id);
                }
                ok("")
            }
            ["logs", ..] => ok("listening\nboom\n"),
            _ => ok(""),
        }
    }
}

pub(crate) fn services_wave(key: &str) -> Wave {
    Wave {
        index: 2,
        name: "services",
        keys: vec![key.into()],
        scale: vec![(key.into(), 1)],
        remove_orphans: false,
        one_shot: false,
        changed: Vec::new(),
    }
}

/// The plan of `three`, `api` as one replica.
pub(crate) fn one_api() -> LocalPlan {
    let mut plan = three(Path::new("/x"));
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .replicas = 1;
    plan
}

pub(crate) async fn live_stack(
    state: &Path,
    live: Arc<Live>,
    options: StackOptions,
    plan: &LocalPlan,
) -> DockerStack {
    let events = live.events.clone();
    let stack = DockerStack::with(
        state,
        live,
        StackOptions {
            events: Arc::new(move |_: &str| events.clone() as Arc<dyn docker::EventSource>),
            ..options
        },
    );
    stack.render(plan).await.unwrap();
    stack
}

// A new container is asked its own healthcheck while Docker still says "starting"; its pass is
// health, before Docker's word.
#[tokio::test]
pub(crate) async fn a_new_container_is_ready_on_its_own_check_before_dockers_word() {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    let stack = live_stack(state.path(), live.clone(), quick(), &plan).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert!(outcome.ok, "{outcome:?}");
    let check = plan
        .service_by_key("api")
        .unwrap()
        .healthcheck
        .clone()
        .unwrap();
    let asked = format!(
        "docker exec sampleapp-api-1 /bin/sh -c {}",
        compose::probe_test(&check.test, check.path.as_deref())
    );
    assert!(live.calls().contains(&asked), "{:#?}", live.calls());
    // Started first, then listed.
    let calls = live.calls();
    assert!(
        calls[0].starts_with("docker compose -p sampleapp")
            && calls[0].ends_with("up -d --no-deps --quiet-pull --scale api=1 api"),
        "{calls:#?}"
    );
}

// The same container whose own check never passes: the wave fails at its budget with its last log line. The hosted
// tools strip the advice to one running it by hand by matching it (the server's `RUN_BY_HAND`,
// /\s*Give it longer with --start-timeout\b[^.]*\./): that sentence is pinned, up to its full stop.
#[tokio::test]
pub(crate) async fn a_container_that_never_passes_fails_at_its_budget_in_the_words_the_client_matches()
 {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    live.probe_ok.store(false, Ordering::SeqCst);
    let stack = live_stack(
        state.path(),
        live.clone(),
        StackOptions {
            start_timeout: Some(1),
            ..quick()
        },
        &plan,
    )
    .await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert!(!outcome.ok);
    let reason = outcome.reason.unwrap();
    assert!(
        reason.contains(" Give it longer with --start-timeout <seconds>."),
        "{reason}"
    );
    assert!(
        reason.ends_with("boom"),
        "the last thing it logged: {reason}"
    );
    assert_eq!(outcome.lines, vec!["listening", "boom"]);
}

// Docker's "unhealthy" is checked again by the container's own check before it fails a wave.
#[tokio::test]
pub(crate) async fn dockers_unhealthy_is_asked_again_before_it_fails_the_wave() {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    let well = Arc::new(Live {
        own_check_ok: true,
        ..Live::new(("running", "Up 9 seconds (unhealthy)"))
    });
    let stack = live_stack(state.path(), well.clone(), quick(), &plan).await;
    assert!(stack.run_wave(&plan, &services_wave("api")).await.ok);
    assert!(
        well.calls()
            .contains(&"docker exec sampleapp-api-1 sh -c true".to_string())
    );
    let sick = Arc::new(Live::new(("running", "Up 9 seconds (unhealthy)")));
    let stack = live_stack(state.path(), sick.clone(), quick(), &plan).await;
    let outcome = stack.run_wave(&plan, &services_wave("api")).await;
    assert_eq!(
        (outcome.ok, outcome.reason.as_deref()),
        (false, Some("healthcheck failed"))
    );
}

// `docker::WaveRetries`: on a first bring-up a new container that exits on
// start is started again by its labelled policy and the wave goes on; at the second exit it fails, in those words.
#[tokio::test]
pub(crate) async fn a_first_crash_is_retried_by_its_policy_and_a_second_fails_the_wave() {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    // Each key said ready, with the crashes it recovered from.
    type Heard = Arc<StdMutex<Vec<(String, Option<u32>)>>>;
    let ready: Heard = Default::default();
    let heard = ready.clone();
    let on_ready: OnReady =
        Arc::new(move |key: &str, crashed| heard.lock().unwrap().push((key.into(), crashed)));
    let once = Arc::new(Live {
        die_on_up: 1,
        ..Live::new(("running", "Up 1 second (health: starting)"))
    });
    let stack = live_stack(
        state.path(),
        once.clone(),
        StackOptions {
            on_ready: Some(on_ready),
            ..quick()
        },
        &plan,
    )
    .await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert!(outcome.ok, "{outcome:?}");
    let calls = once.calls();
    assert!(
        calls.contains(
            &"docker inspect --format {{index .Config.Labels \"dev.railway.local.restart\"}} c1"
                .to_string()
        ),
        "{calls:#?}"
    );
    assert!(calls.contains(&"docker start c1".to_string()), "{calls:#?}");
    assert_eq!(
        *ready.lock().unwrap(),
        vec![("api".to_string(), Some(1))],
        "ready, and said to have recovered from one crash"
    );

    let twice = Arc::new(Live {
        die_on_up: 1,
        die_on_start: AtomicUsize::new(1),
        ..Live::new(("running", "Up 1 second (health: starting)"))
    });
    let stack = live_stack(state.path(), twice.clone(), quick(), &plan).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert_eq!(
        (outcome.ok, outcome.reason.as_deref()),
        (false, Some("keeps crashing (exited 2 times)"))
    );
    assert_eq!(
        twice
            .calls()
            .iter()
            .filter(|c| *c == "docker start c1")
            .count(),
        1,
        "started again once, not twice"
    );
}

/// An HTTP server on loopback that answers every request with `status`.
pub(crate) async fn answering(status: u16) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(format!("HTTP/1.1 {status} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            });
        }
    });
    port
}

// A service whose plan holds a dead reference, whose health request has been ANSWERED and failed for the bound, is
// failed with the reference named as the likely cause.
#[tokio::test]
pub(crate) async fn a_dead_reference_cuts_a_start_short_only_where_it_can_be_the_cause() {
    let port = answering(500).await;
    let mut plan = one_api();
    let api = plan.services.iter_mut().find(|s| s.key == "api").unwrap();
    api.env.get_mut("PORT").unwrap().value = port.to_string();
    let dead = crate::commands::stack_engine::plan::dead_references(&plan, "api");
    assert_eq!(
        dead.len(),
        2,
        "the fixture's api references web and hello, off in this slice"
    );
    let options = StackOptions {
        direct: true,
        dead_reference_ms: 300,
        ..quick()
    };

    let state = tempfile::tempdir().unwrap();
    let live = Arc::new(Live {
        address: "127.0.0.1".into(),
        ..Live::new(("running", "Up 1 second (health: starting)"))
    });
    live.probe_ok.store(false, Ordering::SeqCst);
    let stack = live_stack(state.path(), live.clone(), options.clone(), &plan).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert!(!outcome.ok);
    let reason = outcome.reason.unwrap();
    for each in &dead {
        assert!(reason.contains(each.as_str()), "names {each}: {reason}");
    }
    assert!(
        live.calls()
            .iter()
            .any(|c| c.starts_with("docker inspect --format {{.Id}}")),
        "its address was asked of Docker once"
    );
}

// A new container with no healthcheck must have stayed up a moment since it last started.
#[tokio::test]
pub(crate) async fn a_container_without_a_healthcheck_must_stay_up_a_moment() {
    let state = tempfile::tempdir().unwrap();
    let mut plan = one_api();
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .healthcheck = None;
    let live = Arc::new(Live::new(("running", "Up 1 second")));
    let stack = live_stack(
        state.path(),
        live,
        StackOptions {
            settle: Duration::from_millis(300),
            ..quick()
        },
        &plan,
    )
    .await;
    let began = Instant::now();
    assert!(stack.run_wave(&plan, &services_wave("api")).await.ok);
    assert!(
        began.elapsed() >= Duration::from_millis(300),
        "{:?}",
        began.elapsed()
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The router early, its file's id, and the canvas page.
// ---------------------------------------------------------------------------------------------------------------

// The router's own Compose file and its `up`, before anything is built.
#[tokio::test]
pub(crate) async fn the_router_is_started_early_from_its_own_file() {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = DockerStack::with(state.path(), fake.clone(), quick());
    stack.serve_early(&plan).await;
    if let Some(early) = stack.early.lock().await.take() {
        assert!(early.await.unwrap());
    }
    let ups: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|c| c.contains(" up "))
        .collect();
    assert_eq!(ups.len(), 1, "{ups:#?}");
    assert!(
        ups[0].contains("compose.early.json up ") && ups[0].ends_with(" railway-router"),
        "{ups:#?}"
    );
    let early: Value = serde_json::from_str(
        &std::fs::read_to_string(state.path().join("compose.early.json")).unwrap(),
    )
    .unwrap();
    let full: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("compose.json")).unwrap())
            .unwrap();
    assert_eq!(
        early["services"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["railway-router"]
    );
    assert_eq!(
        early["services"]["railway-router"], full["services"]["railway-router"],
        "the same definition: the services wave leaves the container alone"
    );
    assert!(early.get("volumes").is_none());
    assert!(
        state.path().join("router/Caddyfile").exists()
            && state.path().join("router/site/index.html").exists()
    );
    // A router that runs already is left alone.
    fake.up(&["up".into(), "railway-router".into()]);
    let before = fake.calls().len();
    stack.serve_early(&plan).await;
    assert_eq!(
        fake.calls().len(),
        before + 1,
        "one listing and nothing else"
    );
}

// The apply waits for the router to serve the id of the file it wrote; past the
// bound it says so, naming the file it still serves.
#[tokio::test]
pub(crate) async fn the_bring_up_waits_for_the_router_to_serve_its_file() {
    let state = tempfile::tempdir().unwrap();
    let plan = one_api();
    let fake = Arc::new(Fake::for_plan(&plan));
    let asked = Arc::new(AtomicUsize::new(0));
    let serving: Arc<StdMutex<Option<String>>> = Default::default();
    let (count, now) = (asked.clone(), serving.clone());
    let options = StackOptions {
        router_wait: Duration::from_millis(400),
        router_serving: Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            let id = now.lock().unwrap().clone();
            Box::pin(async move { id })
        }),
        ..quick()
    };
    let stack = DockerStack::with(state.path(), fake, options);
    stack.render(&plan).await.unwrap();
    let id = compose::router_file_id(
        &std::fs::read_to_string(state.path().join("router/Caddyfile")).unwrap(),
    )
    .unwrap();
    *serving.lock().unwrap() = Some(id);
    assert_eq!(stack.router_took_up(&plan).await, None);
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "a file that did not change is served already"
    );
    *serving.lock().unwrap() = Some("000000000001".into());
    let note = stack.router_took_up(&plan).await.unwrap();
    assert!(note.contains("still serves the one before"), "{note}");
    *serving.lock().unwrap() = None;
    assert!(
        stack
            .router_took_up(&plan)
            .await
            .unwrap()
            .contains("(it does not say which it serves)")
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The apply's rules, as command lines.
// ---------------------------------------------------------------------------------------------------------------

pub(crate) async fn bring_up_with(
    state: &Path,
    stack: Arc<DockerStack>,
    plan: LocalPlan,
    same_data: Option<&str>,
) -> crate::commands::stack_engine::up::BringUpJob {
    let ups = BringUps::new(state, stack);
    let Started::Job { mut done, .. } = ups
        .start(BringUpRequest {
            plan,
            options: PlanOptions::default(),
            same_data: same_data.map(String::from),
            reapply: false,
        })
        .await
    else {
        panic!("busy")
    };
    tokio::time::timeout(Duration::from_secs(20), done.wait_for(|d| *d))
        .await
        .expect("the bring-up ended")
        .unwrap();
    ups.last().await.unwrap()
}

// On a machine that boots with nothing running (a clone, the start
// after a seal), a pre-deploy step is NOT run again when the caller says the data is the very data it ran on and its
// image and command are unchanged; told nothing, it runs.
#[tokio::test]
pub(crate) async fn a_pre_deploy_is_not_run_again_on_the_same_data_from_the_same_image() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    assert_eq!(
        bring_up_with(state.path(), stack.clone(), plan.clone(), None)
            .await
            .state,
        JobState::Done
    );
    let predeploy = |calls: &[String]| {
        calls
            .iter()
            .any(|c| c.ends_with("up -d --no-deps --quiet-pull api-predeploy"))
    };
    assert!(predeploy(&fake.calls()), "a first bring-up runs it");

    // A clone boots with nothing running; the caller names the data's source.
    fake.rows.lock().unwrap().clear();
    let from = fake.calls().len();
    let job = bring_up_with(
        state.path(),
        stack.clone(),
        plan.clone(),
        Some("machine-source"),
    )
    .await;
    assert_eq!(job.state, JobState::Done, "{job:?}");
    let again = fake.calls()[from..].to_vec();
    assert!(!predeploy(&again), "held: {again:#?}");
    assert!(
        again.iter().any(|c| c.contains("--scale api=2 api")),
        "the service itself is started: {again:#?}"
    );

    // Told nothing (a template, a resume): it runs.
    fake.rows.lock().unwrap().clear();
    let from = fake.calls().len();
    bring_up_with(state.path(), stack, plan, None).await;
    assert!(
        predeploy(&fake.calls()[from..]),
        "not told the data: it runs"
    );
}

// A carried container that exited non-zero, of a service with
// nothing left standing, is removed (`docker rm -f <id>`) before the first wave and made again by its wave.
#[tokio::test]
pub(crate) async fn a_carried_container_that_is_down_is_removed_and_made_again() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
    assert_eq!(
        bring_up_with(state.path(), stack.clone(), plan.clone(), None)
            .await
            .state,
        JobState::Done
    );
    let db = {
        let mut rows = fake.rows.lock().unwrap();
        let row = rows.iter_mut().find(|r| r.1 == "db").unwrap();
        row.3 = "exited".into();
        row.4 = "Exited (255) 3 minutes ago".into();
        row.0.clone()
    };
    let from = fake.calls().len();
    let job = bring_up_with(state.path(), stack, plan, None).await;
    assert_eq!(job.state, JobState::Done, "{job:?}");
    let again = fake.calls()[from..].to_vec();
    let removed = again
        .iter()
        .position(|c| *c == format!("docker rm -f {db}"))
        .unwrap_or_else(|| panic!("{again:#?}"));
    let data = again
        .iter()
        .position(|c| c.contains("up -d --no-deps --quiet-pull --scale db=1 db"))
        .unwrap_or_else(|| panic!("{again:#?}"));
    assert!(
        removed < data,
        "removed before the data wave, which makes it again"
    );
}

// A cron service is created, never started by a wave; no scheduler container is made (none holds the Docker socket):
// the apply hands its schedule to whoever runs it (the engine's `CronRunner`, through `on_applied`).
#[tokio::test]
pub(crate) async fn a_cron_service_is_created_and_scheduled_never_started_by_a_wave() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let mut plan = three(context.path());
    let mut nightly = plan.service_by_key("cache").unwrap().clone();
    nightly.key = "nightly".into();
    nightly.name = "nightly".into();
    nightly.kind = crate::commands::stack_engine::plan::ServiceKind::Image;
    nightly.engine = None;
    nightly.cron = Some("0 2 * * *".into());
    nightly.restart = "no".into();
    nightly.healthcheck = None;
    nightly.tcp.clear();
    nightly.volumes.clear();
    nightly.private_domain = "reports.railway.internal".into();
    plan.services.push(nightly);
    let told: Arc<StdMutex<Vec<compose::CronJob>>> = Arc::default();
    let heard = told.clone();
    let fake = Arc::new(Fake::for_plan(&plan));
    let options = StackOptions {
        on_applied: Some(Arc::new(move |_slug: &str, jobs: &[compose::CronJob]| {
            *heard.lock().unwrap() = jobs.to_vec();
        })),
        ..quick()
    };
    let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), options));
    let job = bring_up_with(state.path(), stack, plan, None).await;
    assert_eq!(job.state, JobState::Done, "{job:?}");
    let s = state.path().to_string_lossy().into_owned();
    let compose_line = format!("docker compose -p sampleapp -f {s}/compose.json --profile cron");
    let calls = fake.calls();
    assert!(
        calls.contains(&format!("{compose_line} create nightly")),
        "{calls:#?}"
    );
    assert!(
        calls
            .iter()
            .filter(|c| c.contains(" up -d "))
            .all(|c| !c.split(' ').any(|w| w == "nightly" || w == "railway-cron")),
        "never in a wave, and no scheduler: {calls:#?}"
    );
    assert_eq!(
        *told.lock().unwrap(),
        [compose::CronJob {
            container: "sampleapp-nightly-1".into(),
            schedule: "0 2 * * *".into()
        }]
    );
    let composed: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("compose.json")).unwrap())
            .unwrap();
    assert_eq!(composed["services"]["nightly"]["profiles"], json!(["cron"]));
    assert!(composed["services"].get("railway-cron").is_none());
}

// RAILWAY_DEV_RAILPACK, else on PATH, else the pinned download (tools.rs).
#[tokio::test]
pub(crate) async fn railpack_is_named_found_on_path_or_fetched() {
    struct NoRailpack;
    #[async_trait]
    impl Exec for NoRailpack {
        async fn run(&self, cmd: Cmd) -> RunOut {
            if cmd.program == "railpack" {
                RunOut {
                    status: 127,
                    ..Default::default()
                }
            } else {
                ok("")
            }
        }
    }
    let state = tempfile::tempdir().unwrap();
    let fetched = DockerStack::with(state.path(), Arc::new(NoRailpack), quick());
    assert_eq!(fetched.railpack().await.unwrap(), "/cache/railpack");
    let named = DockerStack::with(
        state.path(),
        Arc::new(NoRailpack),
        StackOptions {
            railpack: Some("/opt/railpack".into()),
            ..quick()
        },
    );
    assert_eq!(named.railpack().await.unwrap(), "/opt/railpack");
    let failing = DockerStack::with(
        state.path(),
        Arc::new(NoRailpack),
        StackOptions {
            railpack_fetch: Some(Arc::new(|| {
                Box::pin(async { Err("download x: HTTP 404".to_string()) })
            })),
            ..quick()
        },
    );
    assert!(
        failing
            .railpack()
            .await
            .unwrap_err()
            .ends_with("it could not be fetched: download x: HTTP 404")
    );
    let fake = Arc::new(Fake::default());
    let on_path = DockerStack::with(state.path(), fake, quick());
    assert_eq!(on_path.railpack().await.unwrap(), "railpack");
}

// ---------------------------------------------------------------------------------------------------------------
// Build reuse: a bring-up builds nothing when nothing its build reads changed. The tree built
// is fixtures/build/golden.json's `files`, over a stand-in docker.
// ---------------------------------------------------------------------------------------------------------------

/// A stand-in docker that answers a build as a real one would.
#[derive(Default)]
pub(crate) struct StandIn {
    pub(crate) calls: StdMutex<Vec<String>>,
    pub(crate) stdin: StdMutex<Vec<String>>,
}

#[async_trait]
impl Exec for StandIn {
    async fn run(&self, cmd: Cmd) -> RunOut {
        self.calls.lock().unwrap().push(cmd.line());
        if let Some(input) = &cmd.stdin {
            self.stdin.lock().unwrap().push(input.clone());
        }
        let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match (cmd.program.as_str(), a.as_slice()) {
            ("docker", ["info", ..]) => ok("[[io.containerd.snapshotter.v1 true]]\n"),
            ("docker", ["image", "inspect", _, "--format", f]) if *f == PIN_FORMAT => ok(
                "[\"sha256:aaa\"]\n{\"Env\":[\"PATH=/bin\",\"RAILPACK_BUILT_AT=1\"],\"Cmd\":[\"bun\",\"run\",\"src/index.ts\"],\"WorkingDir\":\"/app\"}\n",
            ),
            ("docker", ["image", "inspect", _, "--format", "{{.Config.WorkingDir}}"]) => {
                ok("/app\n")
            }
            ("docker", ["image", "inspect", ..]) => ok("sha256:feed\n"),
            ("docker", ["run", "--rm", ..]) => ok("node_modules/\npackage.json\nsrc/\n"),
            _ => ok(""),
        }
    }
}

pub(crate) struct BuildCase {
    pub(crate) scratch: tempfile::TempDir,
    pub(crate) state: tempfile::TempDir,
    pub(crate) golden: Value,
}

impl BuildCase {
    pub(crate) fn new() -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/commands/stack_engine/fixtures/build/golden.json");
        let golden: Value = serde_json::from_str(&std::fs::read_to_string(base).unwrap()).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let context = scratch.path().join("context");
        for file in golden["files"].as_array().unwrap() {
            let path = context.join(file["path"].as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, file["text"].as_str().unwrap()).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    &path,
                    std::fs::Permissions::from_mode(file["mode"].as_u64().unwrap() as u32),
                )
                .unwrap();
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            golden["link"]["target"].as_str().unwrap(),
            context.join(golden["link"]["path"].as_str().unwrap()),
        )
        .unwrap();
        Self {
            scratch,
            state: tempfile::tempdir().unwrap(),
            golden,
        }
    }
    pub(crate) fn context(&self) -> PathBuf {
        self.scratch.path().join("context")
    }
    pub(crate) fn service(&self, start: &str, extra: &[(&str, &str)]) -> LocalService {
        let mut service = three(&self.context())
            .service_by_key("api")
            .unwrap()
            .clone();
        let entry = service.env.values().next().unwrap().clone();
        service.env.clear();
        for (name, value) in [
            ("PORT", "8080"),
            ("DATABASE_URL", "postgres://x"),
            ("VITE_API_URL", "http://api"),
            ("NODE_ENV", "production"),
            ("SESSION_SECRET", "s"),
        ]
        .iter()
        .chain(extra.iter())
        {
            service.env.insert(
                name.to_string(),
                crate::commands::stack_engine::plan::VarEntry {
                    value: value.to_string(),
                    ..entry.clone()
                },
            );
        }
        service.dev = None;
        let build = service.build.as_mut().unwrap();
        build.context = self.context().to_string_lossy().into_owned();
        build.builder = crate::commands::stack_engine::plan::Builder::Railpack;
        build.start_command = Some(start.into());
        build.build_command = None;
        build.dockerfile = None;
        build.tag = "local/demo-api:latest".into();
        build.clone = None;
        service
    }
}

#[tokio::test]
pub(crate) async fn a_bring_up_builds_nothing_when_nothing_its_build_reads_changed() {
    let case = BuildCase::new();
    let exec = Arc::new(StandIn::default());
    let stack = DockerStack::with(case.state.path(), exec.clone(), quick());
    let built = |s: LocalService| {
        let stack = &stack;
        async move { stack.build(&s, s.build.as_ref().unwrap()).await }
    };
    let image = built(case.service("bun run src/index.ts", &[]))
        .await
        .image
        .unwrap();
    let log = case.state.path().join("build/api.log");
    std::fs::write(&log, "the last build's log\n").unwrap();

    // The same tree: reused, one look at the image, the log untouched.
    exec.calls.lock().unwrap().clear();
    let same = built(case.service("bun run src/index.ts", &[])).await;
    assert_eq!(
        (same.ok, same.cached, same.image.as_deref()),
        (true, true, Some(image.as_str()))
    );
    let calls = exec.calls.lock().unwrap().clone();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("railpack ") || c.starts_with("docker buildx build")),
        "{calls:#?}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "the last build's log\n",
        "an untouched log is the proof that no build ran"
    );

    let reused = |s: LocalService| {
        let stack = &stack;
        async move {
            stack
                .reuse_build(&s, s.build.as_ref().unwrap(), Instant::now())
                .await
                .is_some()
        }
    };
    assert!(
        reused(case.service("bun run src/index.ts", &[("NEW_RUNTIME", "1")])).await,
        "a runtime variable: reused"
    );
    assert!(
        !reused(case.service("bun run src/index.ts", &[("VITE_API_URL", "http://other")])).await,
        "a variable the build reads: built"
    );
    std::fs::write(case.context().join("README.md"), "# api, changed\n").unwrap();
    assert!(
        reused(case.service("bun run src/index.ts", &[])).await,
        "a file .dockerignore keeps out: reused"
    );
    std::fs::write(case.context().join("src/index.ts"), "console.log(1);\n").unwrap();
    assert!(
        !reused(case.service("bun run src/index.ts", &[])).await,
        "a source file: built"
    );
    let mut dev = case.service("bun run src/index.ts", &[]);
    dev.dev = Some(crate::commands::stack_engine::types::DevSpec {
        command: None,
        reload: crate::commands::stack_engine::types::Reload::None,
        mount: "/app".into(),
        keep: vec![],
        install: None,
    });
    assert!(
        !reused(dev.clone()).await,
        "dev mode, a source file whose change drops a variable name: built"
    );
    std::fs::write(case.context().join("bun.lock"), "lock v2\n").unwrap();
    assert!(!reused(dev).await, "dev mode, a lockfile: built");

    // The tree put back, then a new start command: restamped on the same layers, no build.
    for file in case.golden["files"].as_array().unwrap() {
        std::fs::write(
            case.context().join(file["path"].as_str().unwrap()),
            file["text"].as_str().unwrap(),
        )
        .unwrap();
    }
    exec.calls.lock().unwrap().clear();
    let restamped = built(case.service("bun run src/other.ts", &[])).await;
    assert_eq!((restamped.ok, restamped.cached), (true, false));
    assert!(restamped.image.is_some());
    let calls = exec.calls.lock().unwrap().clone();
    assert!(
        !calls.iter().any(|c| c.starts_with("railpack ")),
        "{calls:#?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("docker buildx build") && c.ends_with(" -"))
            .count(),
        1,
        "one build of a Dockerfile on stdin: {calls:#?}"
    );
    assert_eq!(
        exec.stdin.lock().unwrap().clone(),
        vec![format!("FROM {image}\nCMD [\"bun run src/other.ts\"]\n")]
    );
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(case.state.path().join("build/api.inputs.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["start"], json!("bun run src/other.ts"));
    assert_eq!(
        record["app"],
        json!({ "dir": "/app", "entries": ["node_modules/", "package.json", "src/"] }),
        "the image's facts carried over"
    );
}

// The same, by behaviour: a clone's start (same_data) installs the guard first, as every start does.
#[tokio::test]
pub(crate) async fn a_copy_s_start_installs_the_guard_first() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let kernel = Arc::new(Kernel::default());
    let seen: Arc<StdMutex<Vec<String>>> = Default::default();
    let heard = seen.clone();
    let record: GuardRecord = Arc::new(move |answer: &Result<guard::GuardState, String>| {
        heard.lock().unwrap().push(match answer {
            Ok(s) => s.state.clone(),
            Err(e) => e.clone(),
        })
    });
    let stack = Arc::new(DockerStack::with(
        state.path(),
        kernel.clone(),
        StackOptions {
            blocked: blocking(),
            guard_record: Some(record),
            ..quick()
        },
    ));
    let _ = bring_up_with(state.path(), stack, plan, Some("machine-source")).await;
    let calls = kernel.calls.lock().unwrap().clone();
    assert_eq!(
        calls[..2],
        [
            "nft -f <file>".to_string(),
            format!("nft list table inet {GUARD_TABLE}")
        ],
        "{calls:?}"
    );
    // The daemon's record is told what the apply found.
    assert_eq!(seen.lock().unwrap().clone(), vec!["on".to_string()]);
}

// A dev-mode service being redeployed has its kept directories (volumes of the container's own)
// renewed: its pre-deploy step's container removed with its volumes, its own stopped then removed with them. Driven
// at the stack (the bring-up's dev-mode annotation decides `keep` from the image; here it is given).
#[tokio::test]
pub(crate) async fn a_redeployed_dev_service_gets_its_kept_volumes_renewed() {
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let mut plan = three(context.path());
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .dev = Some(crate::commands::stack_engine::types::DevSpec {
        command: None,
        reload: crate::commands::stack_engine::types::Reload::None,
        mount: "/app".into(),
        keep: vec!["node_modules".into()],
        install: None,
    });
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = DockerStack::with(state.path(), fake.clone(), quick());
    let first = stack.render(&plan).await.unwrap();
    stack.save_applied(&first.services).await.unwrap();
    fake.up(&[
        "up".into(),
        "--scale".into(),
        "api=2".into(),
        "api".into(),
        "api-predeploy".into(),
    ]);
    let ids = |service: &str| {
        fake.rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.1 == service)
            .map(|r| r.0.clone())
            .collect::<Vec<_>>()
    };
    let (api, pre) = (ids("api"), ids("api-predeploy"));
    assert_eq!((api.len(), pre.len()), (2, 1));
    // A new runtime variable: api is deployed anew.
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .env
        .get_mut("PORT")
        .unwrap()
        .value = "8081".into();
    stack.render(&plan).await.unwrap();
    stack.containers(&plan.slug).await.unwrap();
    let from = fake.calls().len();
    let wave = |index: usize, keys: Vec<String>| Wave {
        index,
        name: if index == 1 { "pre-deploy" } else { "services" },
        scale: if index == 2 {
            vec![("api".to_string(), 2)]
        } else {
            vec![]
        },
        remove_orphans: false,
        one_shot: index == 1,
        changed: Vec::new(),
        keys,
    };
    assert!(
        stack
            .run_wave(&plan, &wave(1, vec!["api-predeploy".into()]))
            .await
            .ok
    );
    assert!(stack.run_wave(&plan, &wave(2, vec!["api".into()])).await.ok);
    let again = fake.calls()[from..].to_vec();
    let at = |line: &str| {
        again
            .iter()
            .position(|c| c == line)
            .unwrap_or_else(|| panic!("{line}: {again:#?}"))
    };
    let pre_rm = at(&format!("docker rm -f -v {}", pre[0]));
    let pre_up = again
        .iter()
        .position(|c| c.ends_with("up -d --no-deps --quiet-pull api-predeploy"))
        .unwrap();
    let stop = at(&format!("docker stop -t 3 {}", api.join(" ")));
    let rm = at(&format!("docker rm -f -v {}", api.join(" ")));
    let up = again
        .iter()
        .position(|c| c.ends_with("up -d --no-deps --quiet-pull --scale api=2 api"))
        .unwrap();
    assert!(
        pre_rm < pre_up && pre_up < stop && stop < rm && rm < up,
        "{again:#?}"
    );
    // Nothing is renewed for a service that is not redeployed.
    let from = fake.calls().len();
    stack
        .save_applied(&stack.render(&plan).await.unwrap().services)
        .await
        .unwrap();
    stack.containers(&plan.slug).await.unwrap();
    assert!(stack.run_wave(&plan, &wave(2, vec!["api".into()])).await.ok);
    assert!(
        !fake.calls()[from..]
            .iter()
            .any(|c| c.starts_with("docker rm") || c.starts_with("docker stop"))
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The dev-command trial in the services wave. The fall-back that follows
// a verdict is stack/fallback.rs's.
// ---------------------------------------------------------------------------------------------------------------

pub(crate) fn on_dev_command(mut plan: LocalPlan) -> LocalPlan {
    plan.services
        .iter_mut()
        .find(|s| s.key == "api")
        .unwrap()
        .dev = Some(crate::commands::stack_engine::types::DevSpec {
        command: Some("bun --watch run src/index.ts".into()),
        reload: crate::commands::stack_engine::types::Reload::Watches,
        mount: "/app".into(),
        keep: vec![],
        install: None,
    });
    plan
}

// "a dev command on trial is given up when it exits; never for taking long, never at the service's start bound", in
// the wave itself.
#[tokio::test]
pub(crate) async fn a_dev_command_on_trial_is_given_up_at_its_first_exit_not_retried() {
    let state = tempfile::tempdir().unwrap();
    let plan = on_dev_command(one_api());
    let live = Arc::new(Live {
        die_on_up: 1,
        ..Live::new(("running", "Up 1 second (health: starting)"))
    });
    let stack = live_stack(state.path(), live.clone(), quick(), &plan).await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            outcome.ok,
            outcome.key.as_deref(),
            outcome.reason.as_deref()
        ),
        (false, Some("api"), Some("its dev command exited 1"))
    );
    assert!(
        !live.calls().contains(&"docker start c1".to_string()),
        "a dev command on trial is not retried by its policy: the fall-back runs the start command instead"
    );
}

// "a dev server is never failed for taking long to start": one that runs and does not answer yet is waited for, past
// the old 30 s trial bound's place and past the service's start budget.
#[tokio::test]
pub(crate) async fn a_dev_command_on_trial_that_does_not_answer_yet_is_waited_for_not_given_up_on_a_timer()
 {
    let state = tempfile::tempdir().unwrap();
    let plan = on_dev_command(one_api());
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    live.probe_ok.store(false, Ordering::SeqCst);
    let stack = live_stack(
        state.path(),
        live.clone(),
        StackOptions {
            start_timeout: Some(1),
            ..quick()
        },
        &plan,
    )
    .await;
    let waited = tokio::time::timeout(
        Duration::from_secs(3),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await;
    assert!(
        waited.is_err(),
        "still waiting for its port after 3 s, never failed for the time: {waited:?}"
    );
}

// The wait for a dev server that does not answer yet ends when a newer dev request comes, said as that and held
// against nothing: the newer request runs next instead of queueing behind an unbounded wait.
#[tokio::test]
pub(crate) async fn a_newer_dev_request_ends_the_wait_for_a_dev_server_that_does_not_answer_yet() {
    let state = tempfile::tempdir().unwrap();
    let plan = on_dev_command(one_api());
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    live.probe_ok.store(false, Ordering::SeqCst);
    let stack = live_stack(state.path(), live.clone(), quick(), &plan).await;
    let dir = state.path().to_path_buf();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        crate::commands::stack_engine::stack::trial::newer_request(&dir);
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .expect("the newer request ended the wait");
    assert!(!outcome.ok);
    assert_eq!(
        outcome.reason.as_deref(),
        Some(crate::commands::stack_engine::stack::trial::ENDED_BY_A_NEWER_REQUEST)
    );
    let record = crate::commands::stack_engine::stack::dev_state::read_dev_state(state.path());
    assert!(
        record.rejected.is_none() && record.fell_back.is_none(),
        "{record:?}"
    );
}

#[tokio::test]
pub(crate) async fn a_dev_command_that_comes_up_healthy_is_kept_and_a_proven_one_is_not_on_trial() {
    let state = tempfile::tempdir().unwrap();
    let plan = on_dev_command(one_api());
    // Healthy on its own check: the trial ends with the wave, as it does for any service.
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    let stack = live_stack(state.path(), live, quick(), &plan).await;
    assert!(
        tokio::time::timeout(
            Duration::from_secs(10),
            stack.run_wave(&plan, &services_wave("api"))
        )
        .await
        .unwrap()
        .ok
    );
    // Proven at an earlier start (S/dev.json): not on trial. A dev server is still never failed for taking long to
    // start: the service's start budget (1 s here) does not end its wait.
    crate::commands::stack_engine::stack::dev_state::mark_proven(
        state.path(),
        &[(
            "api".to_string(),
            "bun --watch run src/index.ts".to_string(),
        )],
    );
    let live = Arc::new(Live::new(("running", "Up 1 second (health: starting)")));
    live.probe_ok.store(false, Ordering::SeqCst);
    let stack = live_stack(
        state.path(),
        live,
        StackOptions {
            start_timeout: Some(1),
            ..quick()
        },
        &plan,
    )
    .await;
    let waited = tokio::time::timeout(
        Duration::from_secs(3),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await;
    assert!(waited.is_err(), "{waited:?}");
}

// A built repository's older tags are dropped after the apply's
// records; the one in use, `:latest` and `:<none>` stay; the next build waits for the prune.
#[tokio::test]
pub(crate) async fn older_image_tags_are_pruned_after_the_records_and_the_next_build_waits() {
    struct Images(Fake);
    #[async_trait]
    impl Exec for Images {
        async fn run(&self, cmd: Cmd) -> RunOut {
            if cmd.args.first().map(String::as_str) == Some("images") {
                self.0.calls.lock().unwrap().push(cmd.line());
                return ok(
                    "local/sampleapp-api:latest\nlocal/sampleapp-api:aaaaaaaaaaaa\nlocal/sampleapp-api:<none>\nlocal/sampleapp-api:bbbbbbbbbbbb\n",
                );
            }
            self.0.run(cmd).await
        }
    }
    let state = tempfile::tempdir().unwrap();
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    let exec = Arc::new(Images(Fake::for_plan(&plan)));
    let stack = Arc::new(DockerStack::with(state.path(), exec.clone(), quick()));
    assert_eq!(
        bring_up(state.path(), stack.clone(), plan.clone())
            .await
            .state,
        JobState::Done
    );
    if let Some(tidy) = stack.tidying.lock().await.take() {
        tidy.await.unwrap();
    }
    let image = serde_json::from_str::<Value>(
        &std::fs::read_to_string(state.path().join("compose.json")).unwrap(),
    )
    .unwrap()["services"]["api"]["image"]
        .as_str()
        .unwrap()
        .to_string();
    let calls = exec.0.calls();
    assert!(
        calls.contains(
            &"docker images local/sampleapp-api --format {{.Repository}}:{{.Tag}}".to_string()
        ),
        "{calls:#?}"
    );
    let removed: Vec<&String> = calls
        .iter()
        .filter(|c| c.starts_with("docker rmi "))
        .collect();
    let mut want: Vec<String> = [
        "local/sampleapp-api:aaaaaaaaaaaa",
        "local/sampleapp-api:bbbbbbbbbbbb",
    ]
    .iter()
    .filter(|t| **t != image)
    .map(|t| format!("docker rmi {t}"))
    .collect();
    want.sort();
    assert_eq!(removed.into_iter().cloned().collect::<Vec<_>>(), want);
}

// ---------------------------------------------------------------------------------------------------------------
// An empty workspace (a new repository, one empty commit, no Railway file) comes up on an empty plan; once a
// Railway file is written, the file's plan brings its services up. And `--truth file` beside a snapshot.
// ---------------------------------------------------------------------------------------------------------------

/// machine-new's document: no service, `only: []`, truth environment.
pub(crate) fn empty_document() -> Value {
    json!({
        "version": 1,
        "source": { "repo": "", "commit": "0000000000000000000000000000000000000000" },
        "options": { "environment": "production", "truth": "environment", "publicDomains": { "canvas": "canvas-x.up.railway.app@8105" }, "slice": { "only": [] } },
        "snapshot": {
            "version": 1, "fetchedAt": "2026-12-09T00:00:00.000Z", "endpoint": "railway",
            "project": { "id": "p-1", "name": "empty-app" }, "environment": { "id": "e-1", "name": "production" },
            "services": [], "volumes": [], "buckets": [], "sharedVariables": {}
        }
    })
}

pub(crate) const ONE_IMAGE_SERVICE: &str = "import { defineRailway, image, project, service } from \"railway/iac\";\n\nexport default defineRailway(() =>\n  project(\"hello\", {\n    resources: [service(\"web\", { source: image(\"busybox:1.36\"), start: \"sleep 3600\" })],\n  }),\n);\n";

pub(crate) fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .status()
        .unwrap();
    assert!(ok.success(), "git {args:?}");
}

#[tokio::test]
pub(crate) async fn an_empty_workspace_comes_up_on_an_empty_plan_and_then_on_its_railway_file() {
    crate::commands::stack_engine::railway_file::stand_in_cli();
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: no node on PATH");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q"]);
    git(
        root.path(),
        &["commit", "-q", "--allow-empty", "-m", "start"],
    );
    let state = root.path().join(".railway/local");
    std::fs::create_dir_all(&state).unwrap();
    let fake = Arc::new(Fake {
        slug: "empty-app".into(),
        ..Fake::default()
    });
    let stack = Arc::new(DockerStack::with(&state, fake.clone(), quick()));
    let ups = BringUps::new(&state, stack.clone());

    // The empty start: accepted, answered plainly, and it ends done with nothing but the router.
    let (status, reply) =
        crate::commands::stack_engine::up::answer(&ups, empty_document(), root.path()).await;
    assert_eq!(status, 200, "{reply}");
    let mut job = ups.last().await.unwrap();
    for _ in 0..200 {
        if job.state != JobState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        job = ups.last().await.unwrap();
    }
    assert_eq!(job.state, JobState::Done, "{job:?}");
    assert!(job.services.is_empty());
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.contains(" up -d ") && c.contains("railway-router")),
        "the router serves the canvas: {:#?}",
        fake.calls()
    );
    // Nothing to plan from a file yet.
    assert!(
        crate::commands::stack_engine::railway_file::plan_for_reapply(
            root.path(),
            &state,
            HashSet::new()
        )
        .is_none()
    );

    // The agent writes a Railway file: the engine's next apply plans from it (the empty environment decides nothing).
    std::fs::create_dir_all(root.path().join(".railway")).unwrap();
    std::fs::write(root.path().join(".railway/railway.ts"), ONE_IMAGE_SERVICE).unwrap();
    let (plan, options) = crate::commands::stack_engine::railway_file::plan_for_reapply(
        root.path(),
        &state,
        HashSet::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        plan.services
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["web"]
    );
    assert!(
        options
            .file
            .as_deref()
            .is_some_and(|f| f.ends_with(".railway/railway.ts"))
    );
    assert_eq!(
        options.truth, None,
        "an empty environment's snapshot is not the truth beside the file"
    );
    assert!(
        !root.path().join("node_modules").exists(),
        "the railway package is lent, not installed"
    );
    let mut plan = plan;
    plan.slug = "empty-app".into();
    let Started::Job { mut done, .. } = ups
        .start(BringUpRequest {
            plan,
            options,
            same_data: None,
            reapply: false,
        })
        .await
    else {
        panic!("busy")
    };
    tokio::time::timeout(Duration::from_secs(20), done.wait_for(|d| *d))
        .await
        .unwrap()
        .unwrap();
    let job = ups.last().await.unwrap();
    assert_eq!(job.state, JobState::Done, "{job:?}");
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.contains(" up -d ") && c.contains("--scale web=1 web")),
        "{:#?}",
        fake.calls()
    );
    // From here the plan in force is the file's: an edit to the file is planned again at the next apply.
    std::fs::write(
        root.path().join(".railway/railway.ts"),
        ONE_IMAGE_SERVICE.replace("sleep 3600", "sleep 7200"),
    )
    .unwrap();
    let (again, _) = crate::commands::stack_engine::railway_file::plan_for_reapply(
        root.path(),
        &state,
        HashSet::new(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(again.services[0].start.as_deref(), Some("sleep 7200"));
}

// `truth: "file"` beside a snapshot: the file decides what runs (a service only the environment has is not run),
// the snapshot what the deployment ran and the values preserve() takes; --tree for a service the file describes is
// said, one it does not is refused.
#[tokio::test]
pub(crate) async fn with_the_file_s_truth_the_file_decides_beside_the_snapshot() {
    crate::commands::stack_engine::railway_file::stand_in_cli();
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join(".railway/local");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(root.path().join(".railway/railway.ts"), ONE_IMAGE_SERVICE).unwrap();
    let fake = Arc::new(Fake {
        slug: "hello".into(),
        ..Fake::default()
    });
    let stack = Arc::new(DockerStack::with(&state, fake.clone(), quick()));
    let ups = BringUps::new(&state, stack);
    let mut document = empty_document();
    document["options"] = json!({ "environment": "production", "truth": "file", "slice": { "only": ["web"] }, "treeDirs": { "nope": "apps/nope" } });
    document["snapshot"]["services"] = json!([{ "id": "s-1", "name": "web", "variables": {}, "source": { "image": "busybox:1.36" } }, { "id": "s-2", "name": "worker", "variables": {}, "source": { "image": "busybox:1.36" } }]);
    let (status, reply) =
        crate::commands::stack_engine::up::answer(&ups, document.clone(), root.path()).await;
    assert_eq!(status, 422, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("it describes no service named nope"),
        "{reply}"
    );
    document["options"]["treeDirs"] = json!({ "web": "." });
    let (status, reply) =
        crate::commands::stack_engine::up::answer(&ups, document, root.path()).await;
    assert_eq!(status, 200, "{reply}");
    let applied: Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("environment.json")).unwrap())
            .unwrap();
    assert_eq!(
        applied["project"]["name"],
        json!("empty-app"),
        "the snapshot is kept beside the plan"
    );
    let job = reply["job"].clone();
    assert_eq!(
        job["services"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["web"],
        "the file's services, not the environment's worker"
    );
}

/// A stand-in whose image build sees the tree as it was: a source file is edited while `buildx build` runs (a dev
/// server's hot-reloaded edit made during a long production build).
pub(crate) struct EditedMidBuild {
    pub(crate) inner: StandIn,
    pub(crate) file: PathBuf,
    pub(crate) edited: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Exec for EditedMidBuild {
    async fn run(&self, cmd: Cmd) -> RunOut {
        let building =
            cmd.program == "docker" && cmd.args.first().map(String::as_str) == Some("buildx");
        if building && !self.edited.swap(true, std::sync::atomic::Ordering::SeqCst) {
            std::fs::write(&self.file, "export const digest = '/digest';\n").unwrap();
        }
        self.inner.run(cmd).await
    }
}

/// A stand-in that keeps what a source file said each time an image was built (the build's view of the tree).
pub(crate) struct SeenAtBuild {
    pub(crate) inner: StandIn,
    pub(crate) file: PathBuf,
    pub(crate) seen: StdMutex<Vec<String>>,
}

#[async_trait]
impl Exec for SeenAtBuild {
    async fn run(&self, cmd: Cmd) -> RunOut {
        if cmd.program == "docker" && cmd.args.first().map(String::as_str) == Some("buildx") {
            self.seen
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(&self.file).unwrap_or_default());
        }
        self.inner.run(cmd).await
    }
}

/// Found live: a generation called live, and a service healthy, on code that could not run, because a container
/// Compose left in place counted on Docker's word from before the change. For a service the generation changed, that
/// container is ready only once its own check passes now; a service the generation did not change is
/// as before.
#[tokio::test]
pub(crate) async fn a_container_left_in_place_for_a_changed_service_needs_a_check_newer_than_the_change()
 {
    let plan = one_api();
    let in_place = |own_check_ok: bool| {
        let mut live = Live::new(("running", "Up 1 second (health: starting)"));
        live.keep_on_up = true;
        live.own_check_ok = own_check_ok;
        live.rows.lock().unwrap().push((
            "c0".into(),
            "api".into(),
            "sampleapp-api-1".into(),
            "running".into(),
            "Up 5 minutes (healthy)".into(),
        ));
        Arc::new(live)
    };
    let changed = |key: &str| Wave {
        changed: vec![key.into()],
        ..services_wave(key)
    };
    // Changed, its own check failing now: not ready on Docker's old "healthy"; the wave fails at its bound.
    let state = tempfile::tempdir().unwrap();
    let live = in_place(false);
    let stack = live_stack(
        state.path(),
        live.clone(),
        StackOptions {
            start_timeout: Some(1),
            ..quick()
        },
        &plan,
    )
    .await;
    stack.containers("sampleapp").await.unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        stack.run_wave(&plan, &changed("api")),
    )
    .await
    .unwrap();
    assert!(!outcome.ok, "{outcome:?}");
    assert!(
        live.calls()
            .iter()
            .any(|c| c.starts_with("docker exec sampleapp-api-1 sh -c")),
        "{:#?}",
        live.calls()
    );
    // Changed, its own check passing now: ready.
    let state = tempfile::tempdir().unwrap();
    let live = in_place(true);
    let stack = live_stack(state.path(), live.clone(), quick(), &plan).await;
    stack.containers("sampleapp").await.unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &changed("api")),
    )
    .await
    .unwrap();
    assert!(outcome.ok, "{outcome:?}");
    // Not changed by the generation: as before, on Docker's word.
    let state = tempfile::tempdir().unwrap();
    let live = in_place(false);
    let stack = live_stack(state.path(), live.clone(), quick(), &plan).await;
    stack.containers("sampleapp").await.unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        stack.run_wave(&plan, &services_wave("api")),
    )
    .await
    .unwrap();
    assert!(outcome.ok, "{outcome:?}");
}

/// A Docker whose listing fails (`docker ps` exits 1); everything else answers.
pub(crate) struct Unlisted;

#[async_trait]
impl Exec for Unlisted {
    async fn run(&self, cmd: Cmd) -> RunOut {
        if cmd.program == "docker" && cmd.args.first().map(String::as_str) == Some("ps") {
            return no("Cannot connect to the Docker daemon");
        }
        ok("")
    }
}

/// The stack's listing that failed is an error in words (not known), never an empty list; and what
/// ran before the apply is then not known either (`before_known` false), so no container is taken for a new one.
#[tokio::test]
pub(crate) async fn a_failed_listing_is_an_error_in_words_never_an_empty_list() {
    let state = tempfile::tempdir().unwrap();
    let stack = DockerStack::with(state.path(), Arc::new(Unlisted), quick());
    assert_eq!(
        stack.containers("sampleapp").await,
        Err("Docker's container list could not be read".to_string())
    );
    assert!(!stack.before_known.load(Ordering::SeqCst));
}

// "which variables a build reads …" and "a file .dockerignore keeps out …", plus more expected answers
// (fixtures/build/golden.json).
#[test]
pub(crate) fn build_variables_and_context_excludes_answer_as_the_reference() {
    use crate::commands::stack_engine::plan::Builder;
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/commands/stack_engine/fixtures/build/golden.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(base).unwrap()).unwrap();
    for row in golden["buildVariables"].as_array().unwrap() {
        let b = &row["input"][0];
        let builder = if b["builder"] == "dockerfile" {
            Builder::Dockerfile
        } else {
            Builder::Railpack
        };
        let names: Vec<String> = serde_json::from_value(row["input"][1].clone()).unwrap();
        let files: std::collections::BTreeMap<String, String> =
            serde_json::from_value(row["input"][2].clone()).unwrap();
        assert_eq!(
            reuse::build_variables(
                builder,
                b["dockerfile"].as_str(),
                b["buildCommand"].as_str(),
                &names,
                &files
            ),
            serde_json::from_value::<Vec<String>>(row["out"].clone()).unwrap(),
            "{row}"
        );
    }
    for row in golden["contextExcludes"].as_array().unwrap() {
        let left = reuse::context_excludes(row["ignore"].as_str(), &["Dockerfile"]);
        assert_eq!(
            left(row["path"].as_str().unwrap()),
            row["out"].as_bool().unwrap(),
            "{row}"
        );
    }
    // Five more assertions.
    let all: Vec<String> = [
        "DATABASE_URL",
        "SYNC_PROBE",
        "NODE_ENV",
        "RAILPACK_NODE_VERSION",
        "NPM_TOKEN",
        "VITE_API_URL",
        "API_KEY",
        "GIT_SHA",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let files = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(
        reuse::build_variables(
            Builder::Dockerfile,
            None,
            None,
            &all,
            &files(&[(
                "Dockerfile",
                "FROM node\nARG GIT_SHA\n  arg API_KEY=default\nRUN echo $DATABASE_URL\n"
            )])
        ),
        vec!["API_KEY", "GIT_SHA"]
    );
    assert_eq!(
        reuse::build_variables(
            Builder::Railpack,
            None,
            None,
            &all,
            &files(&[
                (
                    "package.json",
                    "{\"scripts\":{\"start\":\"bun run src/index.ts\"}}"
                ),
                (
                    "src/index.ts",
                    "process.env.DATABASE_URL; process.env.SYNC_PROBE; import.meta.env.VITE_API_URL"
                )
            ])
        ),
        vec!["NODE_ENV", "NPM_TOKEN", "RAILPACK_NODE_VERSION"]
    );
    assert_eq!(
        reuse::build_variables(
            Builder::Railpack,
            None,
            None,
            &all,
            &files(&[
                ("package.json", "{\"scripts\":{\"build\":\"vite build\"}}"),
                ("src/main.ts", "fetch(import.meta.env.VITE_API_URL)")
            ])
        ),
        vec![
            "NODE_ENV",
            "NPM_TOKEN",
            "RAILPACK_NODE_VERSION",
            "VITE_API_URL"
        ]
    );
    assert_eq!(
        reuse::build_variables(
            Builder::Railpack,
            None,
            Some("echo $GIT_SHA > version.txt"),
            &["GIT_SHA".to_string(), "SYNC_PROBE".to_string()],
            &files(&[])
        ),
        vec!["GIT_SHA"]
    );
    assert_eq!(
        reuse::build_variables(
            Builder::Railpack,
            None,
            None,
            &["API_KEY".to_string(), "API_KEY_2".to_string()],
            &files(&[(
                "package.json",
                "{\"scripts\":{\"postinstall\":\"node setup.js --key $API_KEY_2\"}}"
            )])
        ),
        vec!["API_KEY_2"],
        "whole names only"
    );
    let left = reuse::context_excludes(
        Some("# comment\nmigrations/pending\n*.md\ndocs/**/*.txt\n/tmp/\nsrc/*.test.ts\n"),
        &["Dockerfile"],
    );
    for path in [
        "migrations/pending/x.sql",
        "migrations/pending",
        "README.md",
        "docs/a/b/notes.txt",
        "docs/notes.txt",
        "tmp/cache/blob",
        "src/a.test.ts",
    ] {
        assert!(left(path), "{path}");
    }
    for path in [
        "migrations/001_init.sql",
        "src/index.ts",
        "src/deep/a.test.ts",
        "src/README.md",
        "docs/readme",
        "package.json",
        ".dockerignore",
        "Dockerfile",
        "tmpfile",
        "migrations/pending2/x.sql",
        "apps/README.md",
    ] {
        assert!(!left(path), "{path}");
    }
    assert!(!reuse::context_excludes(
        Some("migrations\n!migrations/001_init.sql\n"),
        &[]
    )("migrations/pending/x.sql"));
    assert!(!reuse::context_excludes(None, &[])("anything"));
    assert!(!reuse::context_excludes(Some(""), &[])("anything"));
}

// A Docker without its buildx or Compose plugin: the bring-up fails at its `docker` step, after the guard, in plain
// words that name the plugin, with nothing built or started (not Docker's raw "unknown command"). With both, the
// plugins are asked once a serve, never again by a later bring-up.
#[tokio::test]
pub(crate) async fn a_docker_without_buildx_or_compose_is_said_plainly_and_asked_once() {
    struct Plugins {
        docker: Fake,
        missing: Vec<&'static str>,
    }
    #[async_trait]
    impl Exec for Plugins {
        async fn run(&self, cmd: Cmd) -> RunOut {
            let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
            if cmd.program == "docker"
                && let [plugin, "version"] = a.as_slice()
                && self.missing.contains(plugin)
            {
                self.docker.calls.lock().unwrap().push(cmd.line());
                return no(&format!("docker: unknown command: docker {plugin}"));
            }
            self.docker.run(cmd).await
        }
    }
    let asks_plugins = || StackOptions {
        plugins: true,
        ..quick()
    };
    let context = tempfile::tempdir().unwrap();
    let plan = three(context.path());
    for (missing, said) in [
        (
            vec!["buildx"],
            "Docker's buildx plugin is missing; install docker-buildx-plugin.",
        ),
        (
            vec!["compose"],
            "Docker's Compose plugin is missing; install docker-compose-plugin.",
        ),
        (
            vec!["buildx", "compose"],
            "Docker's buildx plugin is missing; install docker-buildx-plugin. Docker's Compose plugin is missing; install docker-compose-plugin.",
        ),
    ] {
        let state = tempfile::tempdir().unwrap();
        let exec = Arc::new(Plugins {
            docker: Fake::for_plan(&plan),
            missing,
        });
        let stack = Arc::new(DockerStack::with(
            state.path(),
            exec.clone(),
            asks_plugins(),
        ));
        let job = bring_up(state.path(), stack, plan.clone()).await;
        let failure = job.failure.expect("refused");
        assert_eq!(
            (failure.step.as_str(), failure.reason.as_str()),
            ("docker", said)
        );
        let calls = exec.docker.calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("docker buildx build") || c.contains(" up ")),
            "nothing built or started: {calls:#?}"
        );
    }

    let state = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::for_plan(&plan));
    let stack = Arc::new(DockerStack::with(
        state.path(),
        fake.clone(),
        asks_plugins(),
    ));
    for _ in 0..2 {
        let job = bring_up(state.path(), stack.clone(), plan.clone()).await;
        assert_eq!(job.state, JobState::Done, "{job:?}");
    }
    let asked = |line: &str| fake.calls().iter().filter(|c| *c == line).count();
    assert_eq!(
        (
            asked("docker buildx version"),
            asked("docker compose version")
        ),
        (1, 1)
    );
}

#[test]
pub(crate) fn a_docker_that_cannot_be_run_is_not_called_a_missing_plugin() {
    let gone = RunOut {
        status: -1,
        error: Some("No such file or directory (os error 2)".into()),
        ..Default::default()
    };
    assert_eq!(
        plugins_missing(&gone, &gone).as_deref(),
        Some("Docker could not be run: No such file or directory (os error 2)")
    );
    assert_eq!(plugins_missing(&ok(""), &ok("")), None);
}
