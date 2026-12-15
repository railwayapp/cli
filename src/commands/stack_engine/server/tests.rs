//! The engine as a whole, through `http::handle` with fakes (no Docker): the tests that need a whole `Ctx`.

use crate::commands::stack_engine::base::lock::LockAnyway;
use indexmap::IndexMap;
use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize};

use std::path::Path;

use crate::commands::stack_engine::compose::plan::LocalPlan;
use crate::commands::stack_engine::devmode::DevPlan;
use crate::commands::stack_engine::devmode::live::LastLive;
use crate::commands::stack_engine::docker::{Docker, DockerRun};

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use serde_json::{Map, Value, json};

use super::*;
use crate::commands::stack_engine::devmode::{
    builder, dev_plan, docker_sync as sync,
    rebuilds::{IAC, functions_of_code_files},
};
use crate::commands::stack_engine::files;

use crate::commands::stack_engine::{
    base::paths::Paths,
    devmode::{
        live::Outcome,
        plan::{ModeSaid, Modes},
    },
    docker::RunOut,
    server,
    types::ServiceMode,
};

/// A daemon over a canonical temporary project (the watcher canonicalises its root). No test reaches a real Docker:
/// the daemon's Docker slot answers every command with nothing (exit 0) until a test gives its own fake, and the
/// lifecycle's hooks (whose default is the real `docker`) ask that same slot at each command.
fn ctx() -> (tempfile::TempDir, Arc<Ctx>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut paths = Paths::for_project(&root).unwrap();
    paths.quiet = None;
    std::fs::create_dir_all(&paths.work).unwrap();
    let ctx = Ctx::new(paths);
    {
        let mut docker = ctx.docker.lock().unwrap();
        docker.program = "false".into();
        docker.run = Arc::new(|_args: Vec<String>| {
            Box::pin(async {
                RunOut {
                    status: 0,
                    ..RunOut::default()
                }
            })
        });
        docker.bounded = Arc::new(|_args: Vec<String>, _limit: Duration| {
            Box::pin(async {
                RunOut {
                    status: 0,
                    ..RunOut::default()
                }
            })
        });
    }
    let weak = Arc::downgrade(&ctx);
    let through_the_slot: DockerRun = Arc::new(move |args: Vec<String>| match weak.upgrade() {
        Some(ctx) => {
            let run = ctx.docker.lock().unwrap().run.clone();
            run(args)
        }
        None => Box::pin(async { RunOut::default() }),
    });
    let _ = ctx.lifecycle.set(server::hooks::lifecycle_for(
        &ctx,
        Arc::new(server::hooks::CtxHooks::new(&ctx, through_the_slot)),
    ));
    (dir, ctx)
}

/// The plan as `/plan/up` would leave it: `api` built from `<root>/api`, `cron` a cron service from `<root>/cron`,
/// `db` an image.
fn plan(root: &Path) -> LocalPlan {
    let service = |key: &str, context: Option<&str>, cron: Option<&str>| {
        let mut s = json!({ "key": key, "name": key, "kind": "code", "image": format!("{key}:latest"), "replicas": 1, "restart": "always", "privateDomain": format!("{key}.railway.internal") });
        if let Some(context) = context {
            s["build"] = json!({ "context": root.join(context).to_string_lossy() });
        }
        if let Some(cron) = cron {
            s["cron"] = json!(cron);
        }
        s
    };
    serde_json::from_value(crate::commands::stack_engine::compose::hand_plan(json!({
        "slug": "shop",
        "root": root.to_string_lossy(),
        "services": [service("api", Some("api"), None), service("cron", Some("cron"), Some("*/5 * * * *")), service("db", None, None)],
        "router": { "key": "router", "port": 8080, "routes": [{ "domain": "api.localhost", "host": "api", "upstream": "api", "port": 3000, "external": false, "listen": 3000 }], "canvasUrl": "", "canvasSites": [] }
    })))
    .unwrap()
}

struct FakeDev;

#[async_trait::async_trait]
impl DevPlan for FakeDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        let said = |key: &str, mode, chosen: &str| ModeSaid {
            key: key.into(),
            mode,
            chosen: chosen.into(),
            command: None,
            image: None,
            found: None,
            reload_seen_at: None,
            cron: None,
            runs_once: false,
            failed: None,
            doing: None,
        };
        Modes(vec![
            (
                "api".into(),
                said("api", ServiceMode::DevServer, "launch found bun --watch"),
            ),
            (
                "db".into(),
                said(
                    "db",
                    ServiceMode::ProductionImage,
                    "it is not built from this workspace",
                ),
            ),
        ])
    }
}

async fn post(ctx: &Arc<Ctx>, route: &str, body: Value) -> Value {
    let reply = http::handle(ctx, route.into(), body, None).await;
    assert_eq!(reply.status, 200, "{route}: {}", reply.body);
    reply.body
}

/// A fake `docker`: every command recorded, answered by `answer`.
fn fake_docker(
    answer: impl Fn(&[String]) -> RunOut + Send + Sync + 'static,
) -> (DockerRun, Arc<Mutex<Vec<Vec<String>>>>) {
    let asked: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let kept = asked.clone();
    let answer = Arc::new(answer);
    let run: DockerRun = Arc::new(move |args: Vec<String>| {
        kept.lock().unwrap().push(args.clone());
        let out = answer(&args);
        Box::pin(async move { out })
    });
    (run, asked)
}

fn ps_row(name: &str, service: &str, state: &str, status: &str) -> String {
    json!({ "ID": name, "Names": name, "State": state, "Status": status, "Labels": format!("com.docker.compose.project=shop,com.docker.compose.service={service}") }).to_string()
}

// An edit: the daemon counts its own write (one generation, in the reply and in
// `where`), `rebuilds` names the services built from the edited directory, and `modes` says what
// each of those runs (NOT_REACHED for an image not built here); an edit under a hold says `{ by, until }`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_on_a_watched_file_raises_the_generation_and_names_the_service() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api/src")).unwrap();
    std::fs::write(root.join("api/src/index.ts"), "one\n").unwrap();
    start_watcher(&ctx).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(&ctx.dev, Arc::new(FakeDev));
    let before = devmode::flush(&ctx.dev).await;
    let hash = files::hash_of(b"one\n");
    let edited = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": "api/src/index.ts", "content": "two\n", "hash": hash }] })).await;
    assert_eq!(edited["ok"], json!(true), "{edited}");
    assert_eq!(edited["generation"], json!(before + 1));
    assert_eq!(edited["where"]["generation"], json!(before + 1));
    assert_eq!(edited["rebuilds"], json!(["api"]));
    assert_eq!(edited["modes"], json!({ "api": "dev server" }));
    assert!(edited.get("hold").is_none());
    // Outside every service's source: a generation, and nothing rebuilt.
    let readme = post(
        &ctx,
        "/edit",
        json!({ "operations": [{ "op": "write", "path": "README.md", "content": "x\n" }] }),
    )
    .await;
    assert_eq!(
        (
            readme["generation"].clone(),
            readme["rebuilds"].clone(),
            readme.get("modes")
        ),
        (json!(before + 2), json!([]), None)
    );
    devmode::stop_workspace(&ctx.dev);
}

// With `confirm` the reply waits for a sync in hand and
// answers `lastLive` of its generation; a build in hand is `building: true` at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_waits_for_the_sync_and_says_last_live() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::write(root.join("a.txt"), "1\n").unwrap();
    start_watcher(&ctx).unwrap();
    let before = devmode::flush(&ctx.dev).await;
    let engine = server::hooks::core(&ctx);
    ctx.dev.core.set_sync(true);
    engine.begin_build(before);
    let syncer = {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            // The build loop: once the edit's generation is counted, the sync ends and makes it live.
            while ctx.dev.generation.load(Ordering::SeqCst) <= before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let generation = ctx.dev.generation.load(Ordering::SeqCst);
            ctx.dev.core.went_live(LastLive {
                generation,
                kind: "sync".into(),
                ms: 90,
                at: "t".into(),
                synced: None,
                why: None,
            });
            let engine = server::hooks::core(&ctx);
            engine.begin_build(generation);
            engine.settle(generation, &Outcome::ok());
        })
    };
    let hash = files::hash_of(b"1\n");
    let edited = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": "a.txt", "content": "2\n", "hash": hash }], "confirm": true })).await;
    syncer.await.unwrap();
    assert_eq!(edited["generation"], json!(before + 1));
    assert_eq!(
        edited["lastLive"]["generation"],
        json!(before + 1),
        "{edited}"
    );
    assert_eq!(edited["lastLive"]["kind"], json!("sync"));
    // A build in hand (not a sync): said at once.
    ctx.dev.core.set_sync(false);
    engine.begin_build(before + 2);
    let hash = files::hash_of(b"2\n");
    let building = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": "a.txt", "content": "3\n", "hash": hash }], "wait": true })).await;
    assert_eq!(building["building"], json!(true));
    assert!(building.get("lastLive").is_none());
    devmode::stop_workspace(&ctx.dev);
}

// The barrier, over the lifecycle's state: /wait asks for a build of the
// generation (`wanted`), holds while one is building, and answers the failure of that generation (with its lines)
// only once nothing is building; down after a seal is not passed.
#[tokio::test]
async fn wait_holds_while_building_then_answers_the_failure() {
    let (_dir, ctx) = ctx();
    let engine = server::hooks::core(&ctx);
    engine.on_generation(3, &[]);
    engine.settle(2, &Outcome::ok());
    engine.begin_build(3);
    let waiting = {
        let ctx = ctx.clone();
        tokio::spawn(async move { post(&ctx, "/wait", json!({ "timeoutSec": 30 })).await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!waiting.is_finished(), "held while building");
    assert_eq!(engine.st().wanted, 3, "a build of the generation is wanted");
    engine.settle(
        3,
        &Outcome {
            ok: false,
            service: Some("api".into()),
            lines: Some(vec!["boom".into()]),
            ..Outcome::ok()
        },
    );
    let waited = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        waited["buildFailed"],
        json!({ "generation": 3, "service": "api", "lines": ["boom"] })
    );
    assert_eq!(
        (waited["generation"].clone(), waited["applied"].clone()),
        (json!(3), json!(2))
    );
    // Once applied: the wait passes, and says how it went live.
    ctx.dev.core.went_live(LastLive {
        generation: 3,
        kind: "build".into(),
        ms: 5,
        at: "t".into(),
        synced: None,
        why: None,
    });
    engine.settle(3, &Outcome::ok());
    let passed = post(&ctx, "/wait", json!({ "timeoutSec": 1 })).await;
    assert_eq!(
        (
            passed.get("buildFailed"),
            passed["lastLive"]["kind"].clone()
        ),
        (None, json!("build"))
    );
    // /state says it too (the server reads `lastLive`).
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(state["lastLive"]["generation"], json!(3));
    // The production fields are always said.
    assert!(state["production"]["byItself"].is_boolean(), "{state}");
    assert_eq!(state["production"]["live"], json!(3));
    // Down after a seal: not passed though applied.
    engine.st().down = true;
    let down = post(&ctx, "/wait", json!({ "timeoutSec": 0.3 })).await;
    assert_eq!(down["timedOut"], json!(true));
}

// A command in a service runs as `docker exec <container> sh -c
// <command>` in its first running replica by name; a service with no running container is refused with Docker's
// word; one the slice does not have is refused by the runner.
#[tokio::test]
async fn a_run_in_a_service_goes_through_docker_exec() {
    let (dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    ctx.applied_plan.set_plan(plan(&root));
    // `docker` here is a script that prints the argv it was given.
    let bin = dir.path().join("fake-docker");
    std::fs::write(&bin, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state = Arc::new(Mutex::new("running"));
    let now = state.clone();
    let (run, asked) = fake_docker(move |args| {
        let st = *now.lock().unwrap();
        let status = if st == "running" {
            "Up 2 seconds"
        } else {
            "Exited (1) 3 seconds ago"
        };
        let stdout = if args.first().map(String::as_str) == Some("ps") {
            [
                ps_row("shop-api-2", "api", st, status),
                ps_row("shop-api-10", "api", st, status),
                ps_row("shop-db-1", "db", "running", "Up"),
            ]
            .join("\n")
        } else {
            String::new()
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    {
        let mut docker = ctx.docker.lock().unwrap();
        docker.program = bin.to_string_lossy().into_owned();
        docker.run = run;
    }
    let ran = post(
        &ctx,
        "/run",
        json!({ "command": "echo hi", "in": { "service": "api" } }),
    )
    .await;
    assert_eq!(ran["exitCode"], json!(0), "{ran}");
    // The first running replica by name in numeric order (shop-api-2 before shop-api-10).
    assert_eq!(
        ran["output"],
        json!("exec|shop-api-2|sh|-c|echo hi|"),
        "the runner's argv, then the command"
    );
    let ps = asked.lock().unwrap()[0].clone();
    assert_eq!(
        &ps[..4],
        &[
            "ps",
            "-a",
            "--filter",
            "label=com.docker.compose.project=shop"
        ]
    );
    // Not running: nothing is run, and why is Docker's, replicas in numeric order.
    *state.lock().unwrap() = "exited";
    let refused = post(
        &ctx,
        "/run",
        json!({ "command": "echo hi", "in": { "service": "api" } }),
    )
    .await;
    let said = refused["notRunning"]["said"].as_str().unwrap();
    assert!(
        said.contains("(shop-api-2 is exited, exit 1; shop-api-10 is exited, exit 1)"),
        "{said}"
    );
    assert_eq!(refused["output"], json!(""));
    // Not in the slice.
    let unknown = post(
        &ctx,
        "/run",
        json!({ "command": "true", "in": { "service": "nope" } }),
    )
    .await;
    assert_eq!(
        (unknown["exitCode"].clone(), unknown["output"].clone()),
        (json!(127), json!("no service named nope in this slice"))
    );
}

// A cron service's job is `docker start -a <slug>-<key>-1`, after a
// scheduled run that is going (`docker inspect`); its schedule is said. A service that is not cron is refused.
#[tokio::test]
async fn a_job_is_docker_start_of_its_container() {
    let (_dir, ctx) = ctx();
    ctx.applied_plan.set_plan(plan(&ctx.paths.project.clone()));
    *ctx.guard.verify.lock().unwrap() = Some(Arc::new(|| Ok(())));
    let inspects = Arc::new(AtomicUsize::new(0));
    let counted = inspects.clone();
    let (run, asked) = fake_docker(move |args| {
        assert_eq!(
            args,
            ["inspect", "--format", "{{.State.Running}}", "shop-cron-1"]
        );
        counted.fetch_add(1, Ordering::SeqCst);
        RunOut {
            status: 0,
            stdout: "false\n".into(),
            ..RunOut::default()
        }
    });
    // `docker` here is a script that keeps the argv it was given and prints as the job would.
    let bin = ctx.paths.project.join("fake-docker");
    let argv = ctx.paths.project.join("fake-docker.argv");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" > '{}'\necho 'swept 3 rows'\n",
            argv.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    {
        let mut docker = ctx.docker.lock().unwrap();
        docker.run = run;
        docker.program = bin.to_string_lossy().into_owned();
    }
    let ran = post(&ctx, "/run", json!({ "job": "cron" })).await;
    assert_eq!(
        (ran["exitCode"].clone(), ran["output"].clone()),
        (json!(0), json!("swept 3 rows\n")),
        "{ran}"
    );
    assert_eq!(ran["job"]["schedule"], json!("*/5 * * * *"));
    assert_eq!(
        std::fs::read_to_string(&argv).unwrap(),
        "start|-a|shop-cron-1|"
    );
    assert_eq!(
        (inspects.load(Ordering::SeqCst), asked.lock().unwrap().len()),
        (1, 1)
    );
    let not = post(&ctx, "/run", json!({ "job": "api" })).await;
    assert!(
        not["error"]
            .as_str()
            .unwrap()
            .starts_with("api is not a cron service"),
        "{not}"
    );
}

// A job asked while its schedule's run is going (`docker inspect` says
// running) waits for that run to end, then starts the job once more; the reply says it waited. A scheduled run that
// outlasts the call starts nothing (no `docker start`) and says that run goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_asked_while_its_scheduled_run_is_going() {
    let (_dir, ctx) = ctx();
    ctx.applied_plan.set_plan(plan(&ctx.paths.project.clone()));
    *ctx.guard.verify.lock().unwrap() = Some(Arc::new(|| Ok(())));
    // Running for the first two inspects, then ended; after `still` is set, running for good.
    let inspects = Arc::new(AtomicUsize::new(0));
    let still = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (counted, held) = (inspects.clone(), still.clone());
    let (run, _asked) = fake_docker(move |args| {
        assert_eq!(args[0], "inspect");
        let n = counted.fetch_add(1, Ordering::SeqCst);
        let going = held.load(Ordering::SeqCst) || n < 2;
        RunOut {
            status: 0,
            stdout: format!("{going}\n"),
            ..RunOut::default()
        }
    });
    let bin = ctx.paths.project.join("fake-docker");
    let argv = ctx.paths.project.join("fake-docker.argv");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho 'swept 0 rows'\n",
            argv.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    {
        let mut docker = ctx.docker.lock().unwrap();
        docker.run = run;
        docker.program = bin.to_string_lossy().into_owned();
    }
    let ran = post(&ctx, "/run", json!({ "job": "cron" })).await;
    assert_eq!(
        (ran["exitCode"].clone(), ran["output"].clone()),
        (json!(0), json!("swept 0 rows\n")),
        "{ran}"
    );
    assert_eq!(inspects.load(Ordering::SeqCst), 3);
    let waited = ran["job"]["waitedMs"].as_u64().expect("it waited");
    assert!(waited >= 500, "{ran}");
    // `waited` is shown to a person as is: it names the job, no more is asked of its words.
    assert!(
        ran["job"]["waited"].as_str().unwrap().contains("cron"),
        "{ran}"
    );
    assert!(ran["job"].get("scheduledStillRunning").is_none());
    assert_eq!(
        std::fs::read_to_string(&argv).unwrap(),
        "start|-a|shop-cron-1|"
    );

    still.store(true, Ordering::SeqCst);
    let ran = post(&ctx, "/run", json!({ "job": "cron", "timeoutSec": 1 })).await;
    assert_eq!(
        (
            ran["running"].clone(),
            ran.get("exitCode"),
            ran["output"].clone(),
            ran["job"]["scheduledStillRunning"].clone()
        ),
        (json!(true), None, json!(""), json!(true)),
        "{ran}"
    );
    assert!(ran["job"]["waited"].is_string(), "said: {ran}");
    assert_eq!(
        std::fs::read_to_string(&argv).unwrap(),
        "start|-a|shop-cron-1|",
        "no second docker start"
    );
}

// A job's stdout and stderr are one output in the order they arrived, and a job
// still going at its limit is left running with what it printed so far.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jobs_output_is_in_the_order_it_was_printed_and_kept_when_cut_at_its_limit() {
    let (_dir, ctx) = ctx();
    ctx.applied_plan.set_plan(plan(&ctx.paths.project.clone()));
    *ctx.guard.verify.lock().unwrap() = Some(Arc::new(|| Ok(())));
    let (run, _asked) = fake_docker(|_| RunOut {
        status: 0,
        stdout: "false\n".into(),
        ..RunOut::default()
    });
    let bin = ctx.paths.project.join("fake-docker");
    std::fs::write(&bin, "#!/bin/sh\necho out-1\nsleep 0.2\necho err-2 >&2\nsleep 0.2\necho out-3\nsleep 0.2\necho err-4 >&2\nexit 3\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    {
        let mut docker = ctx.docker.lock().unwrap();
        docker.run = run;
        docker.program = bin.to_string_lossy().into_owned();
    }
    let ran = post(&ctx, "/run", json!({ "job": "cron" })).await;
    assert_eq!(
        (ran["exitCode"].clone(), ran["output"].clone()),
        (json!(3), json!("out-1\nerr-2\nout-3\nerr-4\n")),
        "{ran}"
    );

    // Slow: cut at one second, it is running, and what it printed is there.
    std::fs::write(
        &bin,
        "#!/bin/sh\necho started\necho warming >&2\nsleep 30\necho never\n",
    )
    .unwrap();
    let ran = post(&ctx, "/run", json!({ "job": "cron", "timeoutSec": 1 })).await;
    assert_eq!(ran["running"], json!(true), "{ran}");
    let output = ran["output"].as_str().unwrap_or_default();
    assert!(
        output.contains("started\n") && output.contains("warming\n") && !output.contains("never"),
        "{ran}"
    );
}

// An edit's generation is built by the daemon itself; with no container of the project the build
// fails and is said, /wait answers it, and a command still runs beside the failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edits_generation_is_built_and_fails_with_nothing_running() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    let (run, asked) = fake_docker(|_| RunOut {
        status: 0,
        ..RunOut::default()
    });
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start(&ctx.dev);
    let applied = super::hosts::applied(&ctx);
    let hash = files::hash_of(b"one\n");
    let edited = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": "notes.txt", "content": "two\n", "hash": hash }] })).await;
    let generation = edited["generation"]
        .as_u64()
        .unwrap_or_else(|| panic!("{}", edited.to_string()));
    assert!(generation > applied, "{edited}");
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 10 })).await;
    assert_eq!(
        waited["buildFailed"]["generation"],
        json!(generation),
        "{waited}"
    );
    assert_eq!(
        waited["where"]["failed"]["generation"],
        json!(generation),
        "{waited}"
    );
    let slug = crate::commands::stack_engine::base::slug::slugify(
        &root.file_name().unwrap().to_string_lossy(),
    );
    let lines = waited["buildFailed"]["lines"].to_string();
    assert!(lines.contains(&builder::not_running(&slug)), "{lines}");
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.first().map(String::as_str) == Some("ps"))
    );
    // A command still runs, on what was applied, and says so first.
    let ran = post(&ctx, "/run", json!({ "command": "echo beside" })).await;
    assert_eq!(
        (ran["output"].clone(), ran["ranOn"].clone()),
        (json!("beside\n"), json!(applied)),
        "{ran}"
    );
    assert!(ran["ranBesideFailure"]["said"].is_string(), "{ran}");
    // Tried once per generation: no second build of the failed one.
    let builds = asked.lock().unwrap().len();
    post(&ctx, "/wait", json!({ "timeoutSec": 0.3 })).await;
    assert_eq!(asked.lock().unwrap().len(), builds);
    devmode::stop_workspace(&ctx.dev);
}

// A change to nothing any service is made from
// is applied as it stands, with no build; one under a service's source is built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_no_service_is_made_from_is_applied_without_a_build() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api")).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    let (run, asked) = fake_docker(|_| RunOut {
        status: 0,
        ..RunOut::default()
    });
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    let readme = post(
        &ctx,
        "/edit",
        json!({ "operations": [{ "op": "write", "path": "README.md", "content": "x\n" }] }),
    )
    .await;
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 10 })).await;
    assert_eq!(
        (waited["applied"].clone(), waited.get("buildFailed")),
        (readme["generation"].clone(), None),
        "{waited}"
    );
    assert!(
        asked.lock().unwrap().is_empty(),
        "no build: {:?}",
        asked.lock().unwrap()
    );
    let source = post(
        &ctx,
        "/edit",
        json!({ "operations": [{ "op": "write", "path": "api/index.js", "content": "x\n" }] }),
    )
    .await;
    let failed = post(&ctx, "/wait", json!({ "timeoutSec": 10 })).await;
    assert_eq!(
        failed["buildFailed"]["generation"], source["generation"],
        "{failed}"
    );
    assert!(
        failed["buildFailed"]["lines"]
            .to_string()
            .contains(&builder::not_running("shop")),
        "{failed}"
    );
    devmode::stop_workspace(&ctx.dev);
}

// ---- the builder: a sync, an abort, a re-apply, the guard -----------------------------------------------------

/// A dev plan whose `api` is a dev server built from `<root>/api` that serves each request from the files.
struct SyncDev(String);

#[async_trait::async_trait]
impl DevPlan for SyncDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        Modes(Vec::new())
    }
    fn plan_view(&self) -> Option<devmode::plan::PlanView> {
        use crate::commands::stack_engine::{
            devmode::plan::{BuildView, DevSpec, ServiceKind, ServiceView},
            types::Reload,
        };
        let mut api = ServiceView::new("api", "api", ServiceKind::Code);
        api.build = Some(BuildView {
            context: format!("{}/api", self.0),
            builder: "railpack".into(),
            start_command: Some("node server.js".into()),
            build_command: None,
            clone: false,
        });
        api.dev = Some(DevSpec {
            command: Some("node server.js".into()),
            reload: Reload::OnRequest,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        api.mode = Some(ServiceMode::DevServer);
        Some(devmode::plan::PlanView {
            root: self.0.clone(),
            services: vec![api],
        })
    }
}

/// A fake `docker` for a sync: `api`'s one container runs, started `started_ago_ms` ago (as `inspect` says it).
fn sync_docker(
    started_ago_ms: Arc<std::sync::atomic::AtomicI64>,
) -> (DockerRun, Arc<Mutex<Vec<Vec<String>>>>) {
    fake_docker(move |args| {
        let stdout = match args.first().map(String::as_str) {
            Some("ps") => ps_row("shop-api-1", "api", "running", "Up"),
            Some("inspect") => {
                let at = chrono::Utc::now()
                    - chrono::Duration::milliseconds(started_ago_ms.load(Ordering::SeqCst));
                format!(
                    "/shop-api-1 true {}\n",
                    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                )
            }
            _ => String::new(),
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    })
}

// An edit of a dev server's source goes live in the container it is already in, with no build; a newer edit stops
// the sync in hand, which ends superseded, and the latest is synced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dev_servers_edit_goes_live_by_a_sync_and_a_newer_edit_is_one_more_sync() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api")).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(SyncDev(root.to_string_lossy().into_owned())),
    );
    // Started a moment ago: not yet healthy for a service with no healthcheck (it must have run 1 s).
    let ago = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let (run, asked) = sync_docker(ago.clone());
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    let first = post(
        &ctx,
        "/edit",
        json!({ "operations": [{ "op": "write", "path": "api/server.js", "content": "one\n" }] }),
    )
    .await;
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(
        (
            state["builds"]["synced"].clone(),
            state["builds"]["building"].clone()
        ),
        (json!(1), first["generation"].clone()),
        "{state}"
    );
    let second = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": "api/server.js", "content": "two\n", "hash": files::hash_of(b"one\n") }] })).await;
    // Healthy now: the latest generation goes live by a sync.
    ago.store(5_000, Ordering::SeqCst);
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 20 })).await;
    assert_eq!(waited["applied"], second["generation"], "{waited}");
    assert_eq!(
        (
            waited["lastLive"]["kind"].clone(),
            waited["lastLive"]["generation"].clone()
        ),
        (json!("sync"), second["generation"].clone()),
        "{waited}"
    );
    assert_eq!(
        waited["lastLive"]["synced"]["api"]["how"],
        json!("served on request"),
        "{waited}"
    );
    let state = post(&ctx, "/state", json!({})).await;
    // A sync of a command that serves each request from the files waits only for health, which no newer edit stops
    // (that path has no abort): it ends, and the newer edit is a
    // second sync. The stop of a sync waiting for a reload is devmode/sync.rs's (the pre-deploy test's last half).
    assert_eq!(
        (
            state["builds"]["started"].clone(),
            state["builds"]["superseded"].clone(),
            state["builds"]["synced"].clone()
        ),
        (json!(0), json!(0), json!(2)),
        "{state}"
    );
    // No build: nothing was asked of Docker but listings, inspects and logs.
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .all(|args| matches!(args[0].as_str(), "ps" | "inspect" | "logs")),
        "{:?}",
        asked.lock().unwrap()
    );
    devmode::stop_workspace(&ctx.dev);
}

/// A stack whose every step works: its waves start each key's one container.
#[derive(Default)]
struct WorkingStack {
    rows: Mutex<Vec<shared_plan::ContainerRow>>,
    applied: Mutex<Option<IndexMap<String, Value>>>,
    waves: AtomicUsize,
    rendered: Mutex<Option<shared_plan::LocalPlan>>,
    /// Each build waits for a permit: a bring-up held in its build.
    build_gate: Option<Arc<tokio::sync::Semaphore>>,
}

use crate::commands::stack_engine::plan as shared_plan;
use crate::commands::stack_engine::up::{self as bring, Stack};

#[async_trait::async_trait]
impl Stack for WorkingStack {
    fn publisher(&self) -> Option<Arc<dyn crate::commands::stack_engine::up::Publish>> {
        Some(Arc::new(
            crate::commands::stack_engine::server::StatusPublish,
        ))
    }
    fn annotate(
        &self,
        state_dir: &std::path::Path,
        plan: &mut crate::commands::stack_engine::plan::LocalPlan,
        mode: crate::commands::stack_engine::types::PlanMode,
    ) {
        crate::commands::stack_engine::devmode::dev_plan::annotate_plan(state_dir, plan, mode);
    }
    async fn ensure_guard(
        &self,
        _plan: &shared_plan::LocalPlan,
    ) -> Result<bring::GuardOutcome, String> {
        Ok(bring::GuardOutcome {
            state: "none".into(),
            detail: String::new(),
            attached: vec![],
        })
    }
    async fn check_image(&self, _service: &shared_plan::LocalService) -> bring::ImageCheck {
        bring::ImageCheck::Ready
    }
    async fn build(
        &self,
        _service: &shared_plan::LocalService,
        build: &shared_plan::BuildSpec,
    ) -> bring::BuildOutcome {
        if let Some(gate) = &self.build_gate {
            let _ = gate.acquire().await;
        }
        bring::BuildOutcome {
            ok: true,
            image: Some(format!("{}-built", build.tag)),
            ..Default::default()
        }
    }
    async fn render(&self, plan: &shared_plan::LocalPlan) -> Result<bring::Rendered, String> {
        *self.rendered.lock().unwrap() = Some(plan.clone());
        let mut rendered = bring::Rendered::default();
        for service in &plan.services {
            rendered
                .services
                .insert(service.key.clone(), json!({ "image": service.image }));
            if service.cron.is_some() {
                rendered.cron.push(service.key.clone())
            } else {
                rendered.long_running.push(service.key.clone())
            }
        }
        Ok(rendered)
    }
    async fn containers(&self, _slug: &str) -> Result<Vec<shared_plan::ContainerRow>, String> {
        Ok(self.rows.lock().unwrap().clone())
    }
    async fn remove_containers(&self, ids: &[String]) -> Result<(), String> {
        self.rows.lock().unwrap().retain(|r| !ids.contains(&r.id));
        Ok(())
    }
    async fn run_wave(
        &self,
        plan: &shared_plan::LocalPlan,
        wave: &bring::Wave,
    ) -> bring::WaveOutcome {
        self.waves.fetch_add(1, Ordering::SeqCst);
        let mut rows = self.rows.lock().unwrap();
        for key in &wave.keys {
            rows.retain(|r| &r.service != key);
            let replicas = plan.service_by_key(key).map(|s| s.replicas).unwrap_or(1);
            for n in 1..=replicas {
                rows.push(shared_plan::ContainerRow {
                    id: format!("{key}-{n}"),
                    service: key.clone(),
                    name: format!("{}-{key}-{n}", plan.slug),
                    state: "running".into(),
                    ..Default::default()
                });
            }
        }
        bring::WaveOutcome {
            ok: true,
            ..Default::default()
        }
    }
    async fn create_cron(&self, _keys: &[String]) -> Result<(), String> {
        Ok(())
    }
    async fn config_hash(&self, key: &str) -> Option<String> {
        Some(format!("{key}-wanted"))
    }
    async fn container_env(&self, _container: &str) -> Option<Vec<String>> {
        None
    }
    async fn applied_services(&self) -> Option<IndexMap<String, Value>> {
        self.applied.lock().unwrap().clone()
    }
    async fn save_applied(&self, services: &IndexMap<String, Value>) -> Result<(), String> {
        *self.applied.lock().unwrap() = Some(services.clone());
        Ok(())
    }
}

// With the project running, an edit of a service's source is
// applied by a bring-up of the plan as last applied, and goes live as a build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_project_running_an_edit_is_reapplied_and_goes_live() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    let text = include_str!("../plan_fixtures/plans/demo.json")
        .replace("/project", &root.to_string_lossy());
    let applied: shared_plan::LocalPlan = serde_json::from_str(&text).unwrap();
    shared_plan::write_applied_document(&ctx.paths.state, &applied).unwrap();
    let context = applied
        .services
        .iter()
        .find_map(|s| s.build.as_ref().map(|b| b.context.clone()))
        .expect("a built service");
    let source = Path::new(&context)
        .strip_prefix(Path::new(&applied.root))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "apps/web".into());
    std::fs::create_dir_all(root.join(&source)).unwrap();
    let stack = Arc::new(WorkingStack::default());
    *ctx.dev.bring_ups.lock().unwrap() = Some(Arc::new(bring::BringUps::new(
        ctx.paths.state.clone(),
        stack.clone(),
    )));
    let slug = applied.slug.clone();
    let (run, _asked) = fake_docker(move |args| {
        let stdout = if args.first().map(String::as_str) == Some("ps") {
            json!({ "ID": "w1", "Names": format!("{slug}-web-1"), "State": "running", "Status": "Up", "Labels": format!("com.docker.compose.project={slug},com.docker.compose.service=web") }).to_string()
        } else {
            String::new()
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    let edited = post(&ctx, "/edit", json!({ "operations": [{ "op": "write", "path": format!("{source}/index.js"), "content": "x\n" }] })).await;
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 20 })).await;
    assert_eq!(
        (waited["applied"].clone(), waited.get("buildFailed")),
        (edited["generation"].clone(), None),
        "{waited}"
    );
    assert_eq!(waited["lastLive"]["kind"], json!("build"), "{waited}");
    assert!(
        stack.waves.load(Ordering::SeqCst) > 0,
        "the bring-up ran its waves"
    );
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(state["builds"]["started"], json!(1), "{state}");
    devmode::stop_workspace(&ctx.dev);
}

// A job's container is started only behind this machine's guard, verified once.
#[tokio::test]
async fn a_job_waits_for_the_guard() {
    let (_dir, ctx) = ctx();
    ctx.applied_plan.set_plan(plan(&ctx.paths.project.clone()));
    let (run, asked) = fake_docker(|_| RunOut {
        status: 0,
        stdout: "false\n".into(),
        ..RunOut::default()
    });
    ctx.docker.lock().unwrap().run = run;
    *ctx.guard.verify.lock().unwrap() = Some(Arc::new(|| Err("nft is missing".into())));
    let refused = post(&ctx, "/run", json!({ "job": "cron" })).await;
    let error = refused["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("nft is missing"),
        "refused with the guard's reason: {refused}"
    );
    assert!(asked.lock().unwrap().is_empty(), "nothing asked of Docker");
}

// The daemon's own dev plan is the plan
// last applied with the dev decision made on it, narrowed to what the applied Compose file runs; `/dev {}` reads its
// modes, and the builder classifies an edit against it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemons_dev_plan_is_the_applied_plan_decided_and_narrowed() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    let text = include_str!("../plan_fixtures/plans/demo.json")
        .replace("/project", &root.to_string_lossy());
    let applied: shared_plan::LocalPlan = serde_json::from_str(&text).unwrap();
    shared_plan::write_applied_document(&ctx.paths.state, &applied).unwrap();
    std::fs::create_dir_all(root.join("apps/web")).unwrap();
    std::fs::write(
        root.join("apps/web/server.js"),
        "require('http').createServer().listen(3000)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("apps/web/package.json"),
        "{\"name\":\"web\",\"scripts\":{\"start\":\"node server.js\"}}\n",
    )
    .unwrap();
    let labels = |key: &str, mode: Option<&str>| {
        let mut l = json!({ "dev.railway.local.service": key });
        if let Some(mode) = mode {
            l["dev.railway.local.mode"] = json!(mode);
        }
        json!({ "labels": l })
    };
    let compose = json!({ "services": { "web": labels("web", Some("dev")), "api": labels("api", None), "db": labels("db", None) } });
    std::fs::write(ctx.paths.state.join("compose.json"), compose.to_string()).unwrap();
    dev_plan::provide(&ctx.dev);
    let dev = post(&ctx, "/dev", json!({})).await;
    assert_eq!(
        dev["modes"]["api"]["mode"],
        json!("production image"),
        "{dev}"
    );
    assert!(
        dev["modes"].get("worker").is_none(),
        "not applied: not said: {dev}"
    );
    let view = ctx
        .dev
        .dev_plan
        .lock_anyway()
        .clone()
        .unwrap()
        .plan_view()
        .unwrap();
    let web = view.service("web").unwrap();
    assert_eq!(web.mode, Some(ServiceMode::DevServer), "{:?}", web);
    assert!(
        web.dev.as_ref().and_then(|d| d.command.clone()).is_some(),
        "{:?}",
        web
    );
    // An edit of web's source is a sync; one of the definition is a build.
    let edit = devmode::classify::classify_edit(&["apps/web/server.js".into()], &view, Some(IAC));
    assert_eq!(
        (
            edit.kind,
            edit.targets
                .iter()
                .map(|t| t.key.clone())
                .collect::<Vec<_>>()
        ),
        (devmode::classify::EditKind::Sync, vec!["web".to_string()])
    );
    // `/plan` forgets what was read: the Compose file says web runs its image now.
    std::fs::write(
        ctx.paths.state.join("compose.json"),
        json!({ "services": { "web": labels("web", None) } }).to_string(),
    )
    .unwrap();
    ctx.dev
        .dev_plan
        .lock_anyway()
        .clone()
        .unwrap()
        .plan_changed();
    let view = ctx
        .dev
        .dev_plan
        .lock_anyway()
        .clone()
        .unwrap()
        .plan_view()
        .unwrap();
    assert_eq!(
        view.service("web").unwrap().mode,
        Some(ServiceMode::ProductionImage)
    );
}

// The engine applies before it listens: with a project known from the
// definition in the tree and nothing of it running, the start-up apply fails generation 1 in the project's own name,
// kept in W/applied.json; applied stays 1, so nothing waits on it. /state says the build, the guard and the router.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_up_apply_fails_in_the_projects_name_with_nothing_running() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join(".railway")).unwrap();
    std::fs::write(
        root.join(".railway/railway.ts"),
        "export default defineRailway(() => project(\"dconf-0a1b2c3d\", { resources: [] }));\n",
    )
    .unwrap();
    let (run, _asked) = fake_docker(|_| RunOut {
        status: 0,
        ..RunOut::default()
    });
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    crate::commands::stack_engine::state::record_guard(&ctx.status);
    builder::start(&ctx.dev);
    let engine = server::hooks::core(&ctx);
    assert!(
        engine
            .until(10_000, |st| st.building.is_none() && st.failure.is_some())
            .await,
        "the start-up apply ended"
    );
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(ctx.paths.work.join("applied.json")).unwrap(),
    )
    .unwrap();
    let generation = engine.generation();
    assert_eq!(record["applied"], json!(generation), "{record}");
    assert_eq!(
        record["failure"]["generation"],
        json!(generation),
        "{record}"
    );
    assert_eq!(
        record["failure"]["lines"],
        json!([builder::not_running("dconf-0a1b2c3d")]),
        "{record}"
    );
    let state = post(&ctx, "/state", json!({})).await;
    assert!(state["where"].get("failed").is_none(), "{state}");
    assert_eq!(state["builds"]["started"], json!(1), "{state}");
    assert_eq!(
        (
            state["guard"]["verified"].clone(),
            state["guard"]["read"].clone()
        ),
        (json!(true), json!(true)),
        "{state}"
    );
    assert_eq!(state["router"]["errors"], json!(0), "{state}");
    // A run says what the router has seen since the live generation went live: nothing yet.
    let ran = post(&ctx, "/run", json!({ "command": "true" })).await;
    assert_eq!(
        ran["seen"],
        json!({ "generation": generation, "errors": [] }),
        "{ran}"
    );
    devmode::stop_workspace(&ctx.dev);
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

// ---- a dev server that breaks on an edit; a program that exits under its watcher; a dev command that falls back --

/// `api` a dev server that does not reload by itself (restarted on an edit): `RestartDev`'s view.
struct RestartDev(String);

#[async_trait::async_trait]
impl DevPlan for RestartDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        FakeDev.modes_now()
    }
    fn plan_view(&self) -> Option<devmode::plan::PlanView> {
        let mut view = SyncDev(self.0.clone()).plan_view()?;
        if let Some(dev) = view.services[0].dev.as_mut() {
            dev.reload = crate::commands::stack_engine::types::Reload::None;
        }
        view.services[0].mode = Some(ServiceMode::RestartsOnEdit);
        Some(view)
    }
}

// Dev mode in the daemon: a broken save answers the wait with what the dev server said, and the fix clears it with no
// build (the hold's refusal is lifecycle's); the failure is said in the dev record until a sync makes the service live
// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_save_answers_the_wait_and_the_fix_clears_it_with_no_build() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api")).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(RestartDev(root.to_string_lossy().into_owned())),
    );
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let is_broken = broken.clone();
    let (run, asked) = fake_docker(move |args| {
        let stdout = match args.first().map(String::as_str) {
            Some("ps") => ps_row("shop-api-1", "api", "running", "Up"),
            Some("inspect") => {
                let at = chrono::Utc::now() - chrono::Duration::milliseconds(5_000);
                format!(
                    "/shop-api-1 {} {}\n",
                    !is_broken.load(Ordering::SeqCst),
                    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                )
            }
            Some("logs") => "SyntaxError: Unexpected token\n".into(),
            _ => String::new(),
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    std::fs::write(root.join("api/server.js"), "export const v = ;\n").unwrap();
    let failed = post(&ctx, "/wait", json!({ "timeoutSec": 20 })).await;
    assert_eq!(failed["buildFailed"]["service"], json!("api"), "{failed}");
    // The server matches this lead; the rest only has to say why.
    let first = failed["buildFailed"]["lines"][0]
        .as_str()
        .unwrap_or_default();
    assert!(
        first.starts_with("api failed after it was restarted on the edit")
            && first.contains("not running"),
        "{failed}"
    );
    // Said for /state and kept in the dev record.
    assert!(ctx.dev.core.dev_failed.lock().unwrap().contains_key("api"));
    let record = devmode::state::read_dev_state(&ctx.paths.state);
    assert_eq!(record.failed.unwrap_or_default()["api"].lines[0], first);
    // The fix: no build, the failure taken back.
    broken.store(false, Ordering::SeqCst);
    std::fs::write(root.join("api/server.js"), "export const v = 4;\n").unwrap();
    let fixed = post(&ctx, "/wait", json!({ "timeoutSec": 20 })).await;
    assert_eq!(fixed.get("buildFailed"), None, "{fixed}");
    assert_eq!(
        fixed["lastLive"]["synced"]["api"]["how"],
        json!("restarted"),
        "{fixed}"
    );
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(state["builds"]["started"], json!(0), "{state}");
    assert!(ctx.dev.core.dev_failed.lock().unwrap().is_empty());
    assert!(
        devmode::state::read_dev_state(&ctx.paths.state)
            .failed
            .is_none()
    );
    assert!(
        !asked
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.iter().any(|a| a == "build")),
        "no image build"
    );
    // The events file has a line for an edit made live with no build: sync, its generation, the services, how each
    // was confirmed, how long.
    let events = std::fs::read_to_string(ctx.paths.state.join("events.ndjson")).unwrap();
    let line: Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!(
        (
            line["stage"].clone(),
            line["kind"].clone(),
            line["generation"].clone(),
            line["services"].clone(),
            line["synced"]["api"]["how"].clone(),
            line["confirmed"].clone(),
            line["run"].clone()
        ),
        (
            json!("edit-live"),
            json!("sync"),
            fixed["applied"].clone(),
            json!(["api"]),
            json!("restarted"),
            json!(true),
            json!("")
        ),
        "{line}"
    );
    devmode::stop_workspace(&ctx.dev);
}

/// `worker`: no healthcheck, under `node --watch worker.js`.
struct WorkerDev(String);

#[async_trait::async_trait]
impl DevPlan for WorkerDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        Modes(Vec::new())
    }
    fn plan_view(&self) -> Option<devmode::plan::PlanView> {
        use crate::commands::stack_engine::{
            devmode::plan::{BuildView, DevSpec, ServiceKind, ServiceView},
            types::Reload,
        };
        let mut worker = ServiceView::new("worker", "worker", ServiceKind::Code);
        worker.build = Some(BuildView {
            context: self.0.clone(),
            builder: "railpack".into(),
            start_command: Some("node worker.js".into()),
            build_command: None,
            clone: false,
        });
        worker.dev = Some(DevSpec {
            command: Some("node --watch worker.js".into()),
            reload: Reload::Watches,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        worker.has_healthcheck = false;
        Some(devmode::plan::PlanView {
            root: self.0.clone(),
            services: vec![worker],
        })
    }
}

// A service with no healthcheck whose program exits under its watcher is a failure, not a reload, and the failure
// quotes the lines of the program's LAST run only.
#[tokio::test]
async fn a_program_that_exits_under_its_watcher_is_said_failed_with_its_last_run_only() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(WorkerDev(root.to_string_lossy().into_owned())),
    );
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_exited = exited.clone();
    let (run, _asked) = fake_docker(move |args| {
        let stdout = match args.first().map(String::as_str) {
            Some("ps") => ps_row("shop-worker-1", "worker", "running", "Up"),
            Some("inspect") => format!("/shop-worker-1 true {}\n", (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            Some("logs") if has_exited.load(Ordering::SeqCst) => [
                "2026-12-07T00:00:01.000000000Z worker waiting",
                "2026-12-07T00:00:02.000000000Z Error: the crash fixed two edits ago",
                "2026-12-07T00:00:03.000000000Z Restarting 'worker.js'",
                "2026-12-07T00:00:04.000000000Z Error: worker died on boom-1",
                "2026-12-07T00:00:05.000000000Z Failed running 'worker.js'. Waiting for file changes before restarting...",
            ]
            .join("\n"),
            Some("logs") => "2026-12-07T00:00:01.000000000Z worker waiting\n".into(),
            _ => String::new(),
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    ctx.docker.lock().unwrap().run = run;
    sync::look_at_programs(&ctx.dev).await;
    assert!(
        ctx.dev.core.dev_failed.lock().unwrap().is_empty(),
        "running: nothing said"
    );
    exited.store(true, Ordering::SeqCst);
    sync::look_at_programs(&ctx.dev).await;
    let said = ctx
        .dev
        .core
        .dev_failed
        .lock()
        .unwrap()
        .get("worker")
        .cloned()
        .expect("said failed");
    // Led by the words the server finds the failure by, then the lines of the program's last run, not an earlier run's.
    let lines = &said.lines;
    assert!(
        lines[0].contains("program exited under its dev command")
            && lines.iter().any(|l| l == "Error: worker died on boom-1")
            && !lines.iter().any(|l| l.contains("two edits ago")),
        "{lines:?}"
    );
    // The same word, asked by a sync after a reload (`SyncDeps.exited`).
    let deps = sync::DockerSync::new(
        ctx.docker(),
        plan(&root).into(),
        WorkerDev(root.to_string_lossy().into_owned())
            .plan_view()
            .unwrap(),
        root.clone(),
    );
    let gone = devmode::sync::SyncDeps::exited(&deps, "worker", &["shop-worker-1".to_string()])
        .await
        .unwrap()
        .expect("exited");
    assert_eq!(gone.lines.len(), 3, "the last run's lines: {}", gone.why);
}

/// A stack whose services wave fails for `web` `fails` times ("healthcheck failed"), then works.
struct FlakyStack {
    inner: WorkingStack,
    fails: AtomicUsize,
}

#[async_trait::async_trait]
impl Stack for FlakyStack {
    fn publisher(&self) -> Option<Arc<dyn crate::commands::stack_engine::up::Publish>> {
        Some(Arc::new(
            crate::commands::stack_engine::server::StatusPublish,
        ))
    }
    fn annotate(
        &self,
        state_dir: &std::path::Path,
        plan: &mut crate::commands::stack_engine::plan::LocalPlan,
        mode: crate::commands::stack_engine::types::PlanMode,
    ) {
        crate::commands::stack_engine::devmode::dev_plan::annotate_plan(state_dir, plan, mode);
    }
    async fn ensure_guard(
        &self,
        plan: &shared_plan::LocalPlan,
    ) -> Result<bring::GuardOutcome, String> {
        self.inner.ensure_guard(plan).await
    }
    async fn check_image(&self, service: &shared_plan::LocalService) -> bring::ImageCheck {
        self.inner.check_image(service).await
    }
    async fn build(
        &self,
        service: &shared_plan::LocalService,
        build: &shared_plan::BuildSpec,
    ) -> bring::BuildOutcome {
        self.inner.build(service, build).await
    }
    async fn render(&self, plan: &shared_plan::LocalPlan) -> Result<bring::Rendered, String> {
        self.inner.render(plan).await
    }
    async fn containers(&self, slug: &str) -> Result<Vec<shared_plan::ContainerRow>, String> {
        self.inner.containers(slug).await
    }
    async fn remove_containers(&self, ids: &[String]) -> Result<(), String> {
        self.inner.remove_containers(ids).await
    }
    async fn run_wave(
        &self,
        plan: &shared_plan::LocalPlan,
        wave: &bring::Wave,
    ) -> bring::WaveOutcome {
        let ran = self.inner.run_wave(plan, wave).await;
        if wave.keys.iter().any(|k| k == "web") && self.fails.load(Ordering::SeqCst) > 0 {
            self.fails.fetch_sub(1, Ordering::SeqCst);
            return bring::WaveOutcome {
                ok: false,
                key: Some("web".into()),
                reason: Some("healthcheck failed".into()),
                lines: vec!["error: Cannot find module".into()],
                health: Some(bring::HealthFailed::Check),
            };
        }
        ran
    }
    async fn create_cron(&self, keys: &[String]) -> Result<(), String> {
        self.inner.create_cron(keys).await
    }
    async fn config_hash(&self, key: &str) -> Option<String> {
        self.inner.config_hash(key).await
    }
    async fn container_env(&self, container: &str) -> Option<Vec<String>> {
        self.inner.container_env(container).await
    }
    async fn applied_services(&self) -> Option<IndexMap<String, Value>> {
        self.inner.applied_services().await
    }
    async fn save_applied(&self, services: &IndexMap<String, Value>) -> Result<(), String> {
        self.inner.save_applied(services).await
    }
}

/// The demo plan with `web` (`node server.js`, port 8080) built from `<root>/apps/web`, its source on the disk,
/// decided for dev mode.
fn dev_decided(root: &Path, state: &Path) -> shared_plan::LocalPlan {
    std::fs::create_dir_all(root.join("apps/web")).unwrap();
    std::fs::write(
        root.join("apps/web/package.json"),
        r#"{"scripts":{"start":"node server.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("apps/web/server.js"),
        "require('http').createServer().listen(8080)\n",
    )
    .unwrap();
    let text = include_str!("../plan_fixtures/plans/demo.json")
        .replace("/project", &root.to_string_lossy());
    let mut plan: shared_plan::LocalPlan = serde_json::from_str(&text).unwrap();
    dev_plan::annotate_plan(state, &mut plan, devmode::plan::PlanMode::Dev);
    plan
}

/// The services wave for `web` alone.
fn services_wave() -> bring::Wave {
    bring::Wave {
        index: 2,
        name: "services",
        keys: vec!["web".into()],
        scale: vec![],
        remove_orphans: false,
        one_shot: false,
        changed: Vec::new(),
    }
}

fn web(plan: &shared_plan::LocalPlan) -> &shared_plan::LocalService {
    plan.service_by_key("web").unwrap()
}

// Dev mode: a command that was tried and did not answer falls back to restarts on edit, and says why; a newly set
// command is tried again; /state's modes say, for each one tried, why it was given up.
#[tokio::test]
async fn a_dev_command_that_does_not_come_up_falls_back_and_is_recorded() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    let state = ctx.paths.state.clone();
    std::fs::create_dir_all(&state).unwrap();
    let mut plan = dev_decided(&root, &state);
    let command = web(&plan)
        .dev
        .as_ref()
        .and_then(|d| d.command.clone())
        .expect("a dev command was found");
    assert_eq!(web(&plan).mode, Some(ServiceMode::DevServer));
    let stack = FlakyStack {
        inner: WorkingStack::default(),
        fails: AtomicUsize::new(1),
    };
    let first = stack.run_wave(&plan, &services_wave()).await;
    assert!(!first.ok);
    let fell = crate::commands::stack_engine::stack::fallback::fall_back(
        &stack,
        &state,
        &mut plan,
        &services_wave(),
        first,
        "2026-12-08T00:00:00.000Z",
    )
    .await;
    assert!(fell.outcome.ok, "the wave ran again, on the start command");
    assert!(fell.rendered.is_some(), "rendered again");
    // The record keeps why (naming the command); the reply and the mode say that same reason.
    let record = devmode::state::read_dev_state(&state);
    let why = record
        .fell_back
        .as_ref()
        .and_then(|f| f.get("web"))
        .map(|f| f.why.clone())
        .unwrap_or_default();
    assert!(
        why.contains(&command) && why.contains("did not answer"),
        "{why}"
    );
    assert_eq!(fell.said, vec![format!("web: {why}")]);
    // The plan now runs web on its start command on the mounted tree, restarted on an edit, and says why.
    let decided = web(&plan);
    assert_eq!(
        (
            decided.mode,
            decided.dev.as_ref().map(|d| d.command.clone())
        ),
        (Some(ServiceMode::RestartsOnEdit), Some(None))
    );
    assert!(
        decided
            .mode_chosen
            .as_deref()
            .unwrap_or("")
            .starts_with(&why),
        "{:?}",
        decided.mode_chosen
    );
    let rejected = record
        .rejected
        .as_ref()
        .and_then(|r| r.get("web"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (
            rejected.len(),
            rejected[0].command.clone(),
            rejected[0].lines.clone()
        ),
        (
            1,
            command.clone(),
            Some(vec!["error: Cannot find module".to_string()])
        )
    );
    let found = decided.dev_found.clone().unwrap_or_default();
    assert!(
        found.to_string().contains("\"rejected\""),
        "/state's found says it was given up: {found}"
    );
    // A service with no dev command that fails is a failure: nothing is given up, nothing recorded.
    let mut plain = plan.clone();
    let stack = FlakyStack {
        inner: WorkingStack::default(),
        fails: AtomicUsize::new(1),
    };
    let failing = stack.run_wave(&plain, &services_wave()).await;
    let left = crate::commands::stack_engine::stack::fallback::fall_back(
        &stack,
        &state,
        &mut plain,
        &services_wave(),
        failing,
        "t",
    )
    .await;
    assert_eq!((left.outcome.ok, left.said.len()), (false, 0));
}

/// `api` a dev server that watches (`node --watch server.js`): its reload is waited for in its output.
struct WatchDev(String);

#[async_trait::async_trait]
impl DevPlan for WatchDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        FakeDev.modes_now()
    }
    fn plan_view(&self) -> Option<devmode::plan::PlanView> {
        let mut view = SyncDev(self.0.clone()).plan_view()?;
        if let Some(dev) = view.services[0].dev.as_mut() {
            dev.reload = crate::commands::stack_engine::types::Reload::Watches;
            dev.command = Some("npm run dev".into());
        }
        Some(view)
    }
}

// A newer edit supersedes a sync that is still waiting for a reload, and the next one is of every path since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_edit_supersedes_a_sync_still_waiting_for_a_reload() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api")).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(WatchDev(root.to_string_lossy().into_owned())),
    );
    // Running and healthy for a long while; it prints nothing (no reload is ever seen).
    let (run, _asked) = sync_docker(Arc::new(std::sync::atomic::AtomicI64::new(60_000)));
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    std::fs::write(root.join("api/server.js"), "one\n").unwrap();
    devmode::flush(&ctx.dev).await;
    // The first sync has begun (it waits for a reload), then a second file is written.
    let mut tries = 0;
    while post(&ctx, "/state", json!({})).await["builds"]["synced"] != json!(1) {
        tries += 1;
        assert!(tries < 3000, "the first sync never began");
        sleep_ms(10).await;
    }
    std::fs::write(root.join("api/other.js"), "two\n").unwrap();
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 30 })).await;
    assert_eq!(waited.get("buildFailed"), None, "{waited}");
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(
        (
            state["builds"]["superseded"].clone(),
            state["builds"]["synced"].clone(),
            state["builds"]["started"].clone()
        ),
        (json!(1), json!(2), json!(0)),
        "{state}"
    );
    // The one that went live: nothing printed and healthy, so not confirmed, and nothing restarted.
    assert_eq!(
        waited["lastLive"]["synced"]["api"]["how"],
        json!("not confirmed"),
        "{waited}"
    );
    devmode::stop_workspace(&ctx.dev);
}

// ---- what is kept from the image, the mode after a seal, and what /state says was found ----------------------

// The pre-deploy command runs first when the edit calls for it, and its failure is the edit's (the gate, both ways,
// through the daemon's Docker); a running service is behind the applied plan by Compose's own hash when both sides
// have one, the variables otherwise; names only. A service behind the plan is replaced and said.
#[tokio::test]
async fn after_a_bring_up_that_stopped_short_a_service_behind_the_plan_is_replaced_and_said() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    let mut planned = plan(&root);
    planned.services[0].env.insert(
        "LEDGER_SIGNING_KEY".into(),
        serde_json::from_value(json!({ "value": "v1:stand-in", "origin": "config" })).unwrap(),
    );
    let replaced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hash = Arc::new(Mutex::new("old".to_string()));
    let (is_replaced, label) = (replaced.clone(), hash.clone());
    let (run, asked) = fake_docker(move |args| {
        let joined = args.join(" ");
        let stdout = if args.first().map(String::as_str) == Some("ps") {
            let id = if is_replaced.load(Ordering::SeqCst) {
                "api-new"
            } else {
                "api-old"
            };
            let api = json!({ "ID": id, "Names": "shop-api-1", "State": "running", "Status": "Up", "Labels": format!("com.docker.compose.project=shop,com.docker.compose.service=api,com.docker.compose.config-hash={}", label.lock().unwrap()) });
            let pre = json!({ "ID": "pre", "Names": "shop-api-predeploy-1", "State": "exited", "Status": "Exited (0)", "Labels": "com.docker.compose.project=shop,com.docker.compose.service=api-predeploy" });
            format!("{api}\n{pre}")
        } else if joined.starts_with("inspect --format {{.Name}}") {
            format!(
                "/shop-api-1 true {}\n",
                (chrono::Utc::now() - chrono::Duration::seconds(5))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            )
        } else if joined.contains("config --hash api") {
            "api 0123456789abcdef0123456789abcdef\n".to_string()
        } else if joined.starts_with("inspect --format {{json .Config.Env}}") {
            r#"["PATH=/usr/bin","LEDGER_SIGNING_KEY="]"#.to_string()
        } else if joined.contains(" up -d --no-deps") {
            is_replaced.store(true, Ordering::SeqCst);
            String::new()
        } else {
            String::new()
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    let view = RestartDev(root.to_string_lossy().into_owned())
        .plan_view()
        .unwrap();
    let matches: Arc<Mutex<(String, std::collections::HashSet<String>)>> = Arc::default();
    let deps = sync::DockerSync::new(
        Docker {
            program: "false".into(),
            run: run.clone(),
            bounded: ctx.docker.lock().unwrap().bounded.clone(),
        },
        Arc::new(planned.clone()),
        view.clone(),
        root.clone(),
    )
    .with_state(ctx.paths.state.clone(), matches.clone());
    use devmode::sync::SyncDeps;
    // No bring-up stopped short: nothing is asked at all.
    assert_eq!(deps.behind("api").await.unwrap(), None);
    assert!(
        asked.lock().unwrap().is_empty(),
        "free when nothing says the containers could differ"
    );
    // The last bring-up stopped short: the hash differs, and the variable is said by name, never its value.
    std::fs::create_dir_all(&ctx.paths.state).unwrap();
    std::fs::write(
        ctx.paths.state.join("bring-up.json"),
        json!({ "id": "up-1", "stoppedShort": true }).to_string(),
    )
    .unwrap();
    let said = deps.behind("api").await.unwrap().expect("behind");
    assert!(
        said.contains("LEDGER_SIGNING_KEY") && !said.contains("stand-in"),
        "{said}"
    );
    // Started from the plan as last applied: Compose made a new container, so it was replaced.
    let started = deps.start("api").await.unwrap();
    assert_eq!((started.ok, started.replaced), (true, Some(true)));
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.join(" ").ends_with("up -d --no-deps --scale api=1 api")),
        "{:?}",
        asked.lock().unwrap()
    );
    // Made to be of the plan: not asked again after this bring-up.
    let before = asked.lock().unwrap().len();
    assert_eq!(deps.behind("api").await.unwrap(), None);
    assert_eq!(asked.lock().unwrap().len(), before);
    // The other way: a new bring-up stopped short, the running container's hash is the plan's: not behind, said once.
    std::fs::write(
        ctx.paths.state.join("bring-up.json"),
        json!({ "id": "up-2", "stoppedShort": true }).to_string(),
    )
    .unwrap();
    *hash.lock().unwrap() = "0123456789abcdef0123456789abcdef".into();
    assert_eq!(
        deps.behind("api").await.unwrap(),
        None,
        "the same hash: not behind, whatever the variables say"
    );
    // And through syncEdit: a pre-deploy that passes on the edit replaces the service that is behind, and says so.
    std::fs::write(
        ctx.paths.state.join("bring-up.json"),
        json!({ "id": "up-3", "stoppedShort": true }).to_string(),
    )
    .unwrap();
    *hash.lock().unwrap() = "old".into();
    replaced.store(false, Ordering::SeqCst);
    let target = devmode::classify::EditTarget {
        paths: vec!["migrate.js".into()],
        pre_deploy: true,
        only_pre_deploy: Some("migrate.js".into()),
        ..devmode::classify::EditTarget::new("api")
    };
    let outcome = devmode::sync::sync_edit(&[target], &deps, &devmode::sync::SyncOptions::since(0))
        .await
        .unwrap();
    assert!(outcome.ok, "{outcome:?}");
    let synced = &outcome.synced["api"];
    assert_eq!(
        serde_json::to_value(synced.how).unwrap(),
        json!("pre-deploy run")
    );
    // The server tells a replaced service by this ending.
    assert!(
        synced.said.ends_with(" replaced, healthy"),
        "{}",
        synced.said
    );
}
/// `api` a dev server served on request whose dependency changes install in place.
struct InstallDev(String);

#[async_trait::async_trait]
impl DevPlan for InstallDev {
    fn service(&self, _asked: &str) -> Option<(String, String, bool)> {
        None
    }
    fn modes_state(&self) -> Map<String, Value> {
        Map::new()
    }
    async fn apply_dev(&self) -> (bool, Vec<String>) {
        (true, vec![])
    }
    fn modes_now(&self) -> Modes {
        FakeDev.modes_now()
    }
    fn plan_view(&self) -> Option<devmode::plan::PlanView> {
        let mut view = SyncDev(self.0.clone()).plan_view()?;
        if let Some(dev) = view.services[0].dev.as_mut() {
            dev.install = Some("npm install --no-package-lock --no-audit --no-fund".into());
        }
        Some(view)
    }
}

// A sync that could not be abandoned (an install) is not done again with the edit that arrived meanwhile: the next
// sync is of the paths changed since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_install_sync_is_not_done_again_for_the_edit_that_arrived_meanwhile() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("api/src")).unwrap();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(InstallDev(root.to_string_lossy().into_owned())),
    );
    // Just restarted (not yet healthy: it must have run 1 s): the install's sync waits on its health.
    let ago = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let (run, asked) = sync_docker(ago.clone());
    ctx.docker.lock().unwrap().run = run;
    start_watcher(&ctx).unwrap();
    server::start::counted_at_start(&ctx);
    builder::start_without_apply(&ctx.dev);
    std::fs::write(root.join("api/package.json"), "{\"name\":\"z\"}\n").unwrap();
    devmode::flush(&ctx.dev).await;
    // The install is in hand before the next edit is made, however slow the machine (the service stays unhealthy
    // until `ago` moves, so the sync cannot end first).
    let mut tries = 0;
    while !asked
        .lock()
        .unwrap()
        .iter()
        .any(|a| a.first().map(String::as_str) == Some("exec"))
    {
        tries += 1;
        assert!(tries < 6000, "the install's sync never ran its install");
        sleep_ms(10).await;
    }
    // An edit while the install's sync is in hand; then the service answers.
    std::fs::write(root.join("api/src/other.ts"), "export const o = 1;\n").unwrap();
    devmode::flush(&ctx.dev).await;
    ago.store(5_000, Ordering::SeqCst);
    let waited = post(&ctx, "/wait", json!({ "timeoutSec": 30 })).await;
    assert_eq!(waited.get("buildFailed"), None, "{waited}");
    let installs = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.first().map(String::as_str) == Some("exec"))
        .count();
    let restarts = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.first().map(String::as_str) == Some("restart"))
        .count();
    assert_eq!(
        (installs, restarts),
        (1, 1),
        "the install was not run again, nor its restart"
    );
    let state = post(&ctx, "/state", json!({})).await;
    assert_eq!(
        (
            state["builds"]["synced"].clone(),
            state["builds"]["superseded"].clone(),
            state["builds"]["started"].clone()
        ),
        (json!(2), json!(0), json!(0)),
        "{state}"
    );
    // The second sync was of the edit since alone: served on request, nothing installed.
    assert_eq!(
        waited["lastLive"]["synced"]["api"]["how"],
        json!("served on request"),
        "{waited}"
    );
    devmode::stop_workspace(&ctx.dev);
}

// The dev containers' output is followed from the builder's start; a line in which a service's runtime watcher says its
// program failed makes that service failed as it arrives, with the lines of the program's last run only. (Docker is
// a script: its followers are asked, docker.rs `follow_by_asking`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watcher_saying_its_program_failed_is_heard_as_the_line_arrives() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    ctx.applied_plan.set_plan(plan(&root));
    devmode::provide(
        &ctx.dev,
        Arc::new(WorkerDev(root.to_string_lossy().into_owned())),
    );
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_exited = exited.clone();
    let (run, asked) = fake_docker(move |args| {
        let joined = args.join(" ");
        let lines = if has_exited.load(Ordering::SeqCst) {
            vec![
                "2026-12-07T00:00:01.000000000Z worker waiting",
                "2026-12-07T00:00:02.000000000Z Error: the crash fixed two edits ago",
                "2026-12-07T00:00:03.000000000Z Restarting 'worker.js'",
                "2026-12-07T00:00:04.000000000Z Error: worker died on boom-1",
                "2026-12-07T00:00:05.000000000Z Failed running 'worker.js'. Waiting for file changes before restarting...",
            ]
        } else {
            vec!["2026-12-07T00:00:01.000000000Z worker waiting"]
        };
        let stdout = if args.first().map(String::as_str) == Some("ps") {
            ps_row("shop-worker-1", "worker", "running", "Up")
        } else if joined.starts_with("logs --timestamps --tail 1 ") {
            "2026-12-07T00:00:01.000000000Z worker waiting\n".to_string()
        } else if args.first().map(String::as_str) == Some("logs") {
            lines.join("\n")
        } else {
            String::new()
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    ctx.docker.lock().unwrap().run = run;
    sync::follow_dev(&ctx.dev);
    // Followed (its position read), and nothing said while it runs.
    let mut tries = 0;
    while !asked.lock().unwrap().iter().any(|a| {
        a.join(" ")
            .starts_with("logs --timestamps --since 2026-12-07T00:00:01")
    }) && tries < 3000
    {
        tries += 1;
        sleep_ms(10).await;
    }
    assert!(
        tries < 3000,
        "the worker's output is followed from its last line: {:?}",
        asked.lock().unwrap()
    );
    assert!(ctx.dev.core.dev_failed.lock().unwrap().is_empty());
    // The program exits under its watcher: heard as the line arrives.
    exited.store(true, Ordering::SeqCst);
    let mut tries = 0;
    while !ctx
        .dev
        .core
        .dev_failed
        .lock()
        .unwrap()
        .contains_key("worker")
        && tries < 3000
    {
        tries += 1;
        sleep_ms(10).await;
    }
    let said = ctx
        .dev
        .core
        .dev_failed
        .lock()
        .unwrap()
        .get("worker")
        .cloned()
        .expect("said failed as the line arrived");
    let lines = &said.lines;
    assert!(
        lines.iter().any(|l| l == "Error: worker died on boom-1")
            && !lines.iter().any(|l| l.contains("two edits ago")),
        "its last run only: {lines:?}"
    );
}

// ---- an example project's api: a service under edit in a linked environment, with the workspace's Railway file ------

/// A machine for the snapshot planner over a real temporary checkout (no Railway API, no Docker), its Railway file as
/// given (`Ok(None)`: none).
struct CheckoutEnv(Result<Option<Value>, String>);

impl crate::commands::stack_engine::plan::snapshot::PlanEnv for CheckoutEnv {
    fn railway_file(&self, _root: &str, _environment: &str) -> Result<Option<Value>, String> {
        self.0.clone()
    }
    fn host_port(&mut self, _key: &str, internal: u16) -> u16 {
        internal
    }
    fn secret(&mut self, _key: &str, length: usize, _alphabet: &str) -> String {
        "x".repeat(length)
    }
    fn resolve_repo(&self, _repo: &str) -> (String, bool) {
        (String::new(), false)
    }
    fn holds_data(&self, _directory: &str) -> bool {
        false
    }
    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
    fn list(&self, directory: &str) -> Vec<String> {
        std::fs::read_dir(directory)
            .map(|r| {
                r.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn is_dir(&self, path: &str) -> bool {
        Path::new(path).is_dir()
    }
}

/// A demo monorepo's api, cut to what detection and the plan read: `apps/api` with its
/// package.json (no dev script; `start` runs bun), `src/index.ts`, `migrations/`.
fn sampleapp_api(root: &Path) {
    std::fs::create_dir_all(root.join("apps/api/src")).unwrap();
    std::fs::create_dir_all(root.join("apps/api/migrations")).unwrap();
    std::fs::write(
        root.join("apps/api/package.json"),
        r#"{
  "name": "sampleapp-api",
  "private": true,
  "type": "module",
  "scripts": {
    "start": "bun run src/index.ts",
    "migrate": "bun run src/migrate.ts"
  }
}
"#,
    )
    .unwrap();
    std::fs::write(root.join("apps/api/src/index.ts"), "Bun.serve({ port: Number(process.env.PORT ?? 8080), fetch: () => new Response(\"ok\") });\n").unwrap();
    std::fs::write(
        root.join("apps/api/src/migrate.ts"),
        "console.log(\"migrated\");\n",
    )
    .unwrap();
}

/// The live environment's api as the snapshot planner converts it: run as the image the environment deployed, its
/// commands those of that image.
fn sampleapp_live() -> crate::commands::stack_engine::plan::snapshot::Project {
    use crate::commands::stack_engine::plan::snapshot::{
        Deploy, Networking, Project, Resource, ResourceType, Source,
    };
    Project {
        name: "sampleapp".into(),
        resources: vec![Resource {
            address: "service.api".into(),
            kind_of: ResourceType::Service,
            name: "api".into(),
            kind: Some("image".into()),
            engine: None,
            image: Some("ghcr.io/sampleapp/api:8d23b5a".into()),
            source: Some(Source {
                kind: "image".into(),
                image: Some("ghcr.io/sampleapp/api:8d23b5a".into()),
                ..Source::default()
            }),
            build: None,
            deploy: Some(Deploy {
                start_command: Some("node dist/index.js".into()),
                ..Deploy::default()
            }),
            networking: Networking::default(),
            variables: IndexMap::new(),
            volume_mounts: IndexMap::new(),
            ..Resource::default()
        }],
        shared_variables: IndexMap::new(),
    }
}

/// `.railway/railway.ts` of an example project evaluated, its api: kind, source, deploy.
fn sampleapp_file() -> Value {
    json!({ "name": "sampleapp", "resources": [{
        "type": "service", "name": "api", "kind": "empty",
        "source": { "type": "empty", "rootDirectory": "apps/api" },
        "deploy": { "startCommand": "bun run src/index.ts", "preDeployCommand": ["bun run src/migrate.ts"], "healthcheckPath": "/health" }
    }] })
}

/// The api planned from the environment with `tree: [api]`, with or without the workspace's Railway file, then
/// decided for dev mode with its image's facts (as the live record had them) and the engine's detection.
fn sampleapp_api_decided(ctx: &Arc<Ctx>, file: Option<&Value>) -> devmode::plan::ServiceView {
    use crate::commands::stack_engine::plan::snapshot as snap;
    let root = ctx.paths.project.clone();
    sampleapp_api(&root);
    let tree = vec!["api".to_string()];
    let live = snap::with_tree(&sampleapp_live(), file, &tree);
    let (project, _notes) = snap::map_trees_described(
        &live,
        &root.to_string_lossy(),
        &tree,
        &snap::described_by(file),
        &std::collections::BTreeMap::new(),
        &CheckoutEnv(Ok(None)),
    )
    .unwrap();
    let inputs = snap::PlanInputs {
        root: root.to_string_lossy().into_owned(),
        environment: "local".into(),
        router_port: 8080,
        max_replicas: 2,
        slice: serde_json::from_value(json!({ "tree": ["api"] })).unwrap(),
        ..snap::PlanInputs::default()
    };
    let plan = snap::plan_local(&project, &inputs, &mut CheckoutEnv(Ok(None))).unwrap();
    std::fs::create_dir_all(ctx.paths.state.join("build")).unwrap();
    std::fs::write(ctx.paths.state.join("build/api.inputs.json"), json!({ "fingerprint": "f", "image": "local/sampleapp-api:1", "service": "api", "context": root.join("apps/api").to_string_lossy(), "app": { "dir": "/app", "entries": ["migrations/", "node_modules/", "package-lock.json", "package.json", "src/"] } }).to_string()).unwrap();
    let mut view = dev_plan::view_of(&plan);
    dev_plan::annotate(&ctx.paths.state, &mut view, devmode::plan::PlanMode::Dev);
    view.services.into_iter().find(|s| s.key == "api").unwrap()
}

// Found live (the api said "restarts on edit" where it should say "dev server"). With the environment deciding what runs and the workspace's Railway file
// describing the api, the api under edit is built from the file's root (apps/api) and STARTED AS THE FILE SAYS
// (`bun run src/index.ts`), so the dev command is that start's own watch form, kept from the image its node_modules.
// Without the tree the image's start command was dropped and no start was known: detection
// (launch v0.3.2 and magicpack alike: node, npm, `npm run start`, no `dev`) gave no candidate.
#[tokio::test]
async fn sampleapp_api_under_edit_runs_the_files_start_under_bun_watch() {
    let (_dir, ctx) = ctx();
    let file = sampleapp_file();
    let api = sampleapp_api_decided(&ctx, Some(&file));
    assert_eq!(
        api.build
            .as_ref()
            .map(|b| (b.context.ends_with("apps/api"), b.start_command.clone())),
        Some((true, Some("bun run src/index.ts".to_string())))
    );
    assert_eq!(
        api.pre_deploy,
        vec!["bun run src/migrate.ts".to_string()],
        "the file's pre-deploy command too"
    );
    let dev = api.dev.clone().expect("a dev server");
    assert_eq!(
        (api.mode, dev.command.as_deref(), dev.keep.clone()),
        (
            Some(ServiceMode::DevServer),
            Some("bun --watch run src/index.ts"),
            vec!["node_modules".to_string()]
        ),
        "{:?}",
        api.mode_chosen
    );
    let found = serde_json::to_value(api.dev_found.as_ref().unwrap()).unwrap();
    assert_eq!(
        (
            found["start"].clone(),
            found["candidates"][0]["by"].clone(),
            found["candidates"][0]["chosen"].clone()
        ),
        (json!("bun run src/index.ts"), json!("ours"), json!(true)),
        "{found}"
    );
    // As the live run had it: no Railway file read, no start known, no candidate; the start command restarted on an edit.
    let (_other, bare) = self::ctx();
    let without = sampleapp_api_decided(&bare, None);
    assert_eq!(
        (
            without.mode,
            without.build.as_ref().and_then(|b| b.start_command.clone()),
            without.dev.as_ref().and_then(|d| d.command.clone())
        ),
        (Some(ServiceMode::RestartsOnEdit), None, None),
        "no dev command: {:?}",
        without.mode_chosen
    );
    // A directory given for a service the file describes is refused, in the words the server matches.
    let given: std::collections::BTreeMap<String, String> =
        [("api".to_string(), "apps".to_string())]
            .into_iter()
            .collect();
    let refused = crate::commands::stack_engine::plan::snapshot::map_trees_described(
        &sampleapp_live(),
        &ctx.paths.project.to_string_lossy(),
        &["api".to_string()],
        &["api".to_string()],
        &given,
        &CheckoutEnv(Ok(None)),
    )
    .unwrap_err();
    assert!(
        refused.contains("the IaC file already says where api's code is"),
        "{refused}"
    );
}

// Through the start document Railway's API sends (`derive_plan`, a recorded document with `tree: [api]`): the Railway file in the checkout decides how the api under edit starts; and a file that
// does not evaluate stops the plan with its error, never read as no file.
#[test]
fn a_start_document_with_a_tree_plans_the_files_start_and_a_file_that_does_not_evaluate_stops_it() {
    use crate::commands::stack_engine::plan::snapshot as snap;
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_string_lossy().into_owned();
    sampleapp_api(root.path());
    let document: Value = serde_json::from_str(include_str!(
        "../plan_fixtures/snapshots/sampleapp-api-tree.json"
    ))
    .unwrap();
    let start = format!("{root_text}/.railway/local/start.environment.json");
    let file = json!({ "name": "sampleapp", "resources": [{ "type": "service", "name": "api", "kind": "empty",
        "source": { "type": "empty", "rootDirectory": "apps/api" },
        "deploy": { "startCommand": "bun run src/server.ts", "preDeployCommand": ["bun run src/migrate.ts --all"] } }] });
    let derived = snap::derive_plan_in_order(
        &document,
        &crate::commands::stack_engine::base::json::Json::from(&document),
        &root_text,
        80,
        IndexMap::new(),
        &start,
        &mut CheckoutEnv(Ok(Some(file))),
    )
    .unwrap();
    let api = derived
        .plan
        .services
        .iter()
        .find(|s| s.name == "api")
        .unwrap();
    assert_eq!(
        api.build
            .as_ref()
            .and_then(|b| b.start_command.clone())
            .as_deref(),
        Some("bun run src/server.ts"),
        "the file's start, not the environment's"
    );
    assert_eq!(
        api.pre_deploy,
        vec!["bun run src/migrate.ts --all".to_string()]
    );
    assert!(api.build.as_ref().unwrap().context.ends_with("apps/api"));
    // With no file the environment's start stands.
    let derived = snap::derive_plan_in_order(
        &document,
        &crate::commands::stack_engine::base::json::Json::from(&document),
        &root_text,
        80,
        IndexMap::new(),
        &start,
        &mut CheckoutEnv(Ok(None)),
    )
    .unwrap();
    let api = derived
        .plan
        .services
        .iter()
        .find(|s| s.name == "api")
        .unwrap();
    assert_eq!(
        api.build
            .as_ref()
            .and_then(|b| b.start_command.clone())
            .as_deref(),
        Some("bun run src/index.ts")
    );
    // A file that does not evaluate: the plan stops, with its words.
    let broken = format!(
        "Could not evaluate {root_text}/.railway/railway.ts:\nSyntaxError: Unexpected token"
    );
    let refused = snap::derive_plan_in_order(
        &document,
        &crate::commands::stack_engine::base::json::Json::from(&document),
        &root_text,
        80,
        IndexMap::new(),
        &start,
        &mut CheckoutEnv(Err(broken.clone())),
    )
    .unwrap_err();
    assert_eq!(
        refused
            .0
            .iter()
            .map(|e| (e.field.clone(), e.message.clone()))
            .collect::<Vec<_>>(),
        vec![("railwayFile".to_string(), broken)]
    );
}

// A start document is planned in the order it was written, whatever order serde_json's maps keep: the router targets
// the first domain written that says a port, and the first volume written is the service's volume. TCP proxies are
// keyed by port, and integer keys come in numeric order as a JavaScript object reads them, whatever order they were
// written in. The snapshot is kept as written, so the plan made again from the kept file is the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_document_is_planned_in_the_order_it_was_written() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    let stack = Arc::new(WorkingStack::default());
    let ups = Arc::new(bring::BringUps::new(ctx.paths.state.clone(), stack.clone()));
    *ctx.dev.bring_ups.lock().unwrap() = Some(ups.clone());
    // Written in an order that is not sorted order: zeta before alpha, 6000 before 5000.
    let text = r#"{"version": 1, "wait": true,
        "options": { "environment": "production", "truth": "environment", "slice": { "only": ["box"] } },
        "snapshot": {
            "version": 1, "fetchedAt": "2026-12-09T00:00:00.000Z", "endpoint": "railway",
            "project": { "id": "p-1", "name": "ordered-app" }, "environment": { "id": "e-1", "name": "production" },
            "services": [{
                "id": "svc-box", "name": "box",
                "config": {
                    "source": { "image": "busybox:1.36" },
                    "deploy": { "startCommand": "sleep 3600" },
                    "networking": {
                        "serviceDomains": { "zeta-production.up.railway.app": { "port": 4000 }, "alpha-production.up.railway.app": { "port": 3000 } },
                        "tcpProxies": { "6000": {}, "5000": {} }
                    },
                    "volumeMounts": { "vol-zeta": { "mountPath": "/zeta" }, "vol-alpha": { "mountPath": "/alpha" } }
                }
            }],
            "volumes": [
                { "id": "vol-zeta", "name": "zeta", "mountPath": "/zeta", "serviceId": "svc-box" },
                { "id": "vol-alpha", "name": "alpha", "mountPath": "/alpha", "serviceId": "svc-box" }
            ],
            "buckets": [], "sharedVariables": {}
        }
    }"#;
    let body: Value = serde_json::from_str(text).unwrap();
    let order = crate::commands::stack_engine::base::json::Json::parse(text).unwrap();
    let (status, reply) = bring::answer_in_order(&ups, body, Some(&order), &root).await;
    assert_eq!(
        (status, reply["job"]["state"].clone()),
        (200, json!("done")),
        "{reply}"
    );
    let said = |plan: &shared_plan::LocalPlan| {
        let service = plan.services.iter().find(|s| s.name == "box").unwrap();
        (
            service.port,
            service.volumes.first().map(|v| v.volume.clone()),
            service.tcp.first().map(|t| t.internal),
        )
    };
    let planned = said(stack.rendered.lock().unwrap().as_ref().unwrap());
    assert_eq!(planned, (Some(4000), Some("zeta".to_string()), Some(5000)));
    let kept = std::fs::read_to_string(ctx.paths.state.join(snap_file())).unwrap();
    assert!(
        kept.find("zeta-production").unwrap() < kept.find("alpha-production").unwrap(),
        "{kept}"
    );
    let (again, _) = bring::plan_again_from_snapshot(&ups, &root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(said(&again), planned);
}

fn snap_file() -> &'static str {
    crate::commands::stack_engine::plan::snapshot::START_SNAPSHOT_FILE
}

// Every apply loads afresh: the apply of an
// edit's new generation of a plan that came from an environment's snapshot is planned again from that snapshot, so a
// stand-in written to `.railway/local.env` after the `up` reaches the service (builder `reapply_with` over up.rs
// `plan_again_from_snapshot`), where it once re-applied the stored plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edits_apply_plans_afresh_from_the_snapshot_and_reads_local_env_again() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    std::fs::create_dir_all(root.join("apps/api")).unwrap();
    std::fs::write(root.join("apps/api/package.json"), "{}").unwrap();
    let stack = Arc::new(WorkingStack::default());
    let ups = Arc::new(bring::BringUps::new(ctx.paths.state.clone(), stack.clone()));
    *ctx.dev.bring_ups.lock().unwrap() = Some(ups.clone());
    let mut body: Value = serde_json::from_str(include_str!(
        "../plan_fixtures/snapshots/sampleapp-api-tree.json"
    ))
    .unwrap();
    body["wait"] = json!(true);
    let (status, reply) = bring::answer(&ups, body, &root).await;
    assert_eq!(
        (status, reply["job"]["state"].clone()),
        (200, json!("done")),
        "{reply}"
    );
    let env_of = |plan: &shared_plan::LocalPlan| {
        serde_json::to_value(plan).unwrap()["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "api")
            .unwrap()["env"]["PAYMENTS_API_KEY"]["value"]
            .clone()
    };
    let slug = stack.rendered.lock().unwrap().clone().unwrap().slug;
    assert_ne!(
        env_of(stack.rendered.lock().unwrap().as_ref().unwrap()),
        json!("stand-in-for-the-withheld-key")
    );
    std::fs::create_dir_all(root.join(".railway")).unwrap();
    std::fs::write(
        root.join(".railway/local.env"),
        "api.PAYMENTS_API_KEY=stand-in-for-the-withheld-key\n",
    )
    .unwrap();
    let (run, _asked) = fake_docker(move |args| {
        let stdout = if args.first().map(String::as_str) == Some("ps") {
            json!({ "ID": "a1", "Names": format!("{slug}-api-1"), "State": "running", "Status": "Up", "Labels": format!("com.docker.compose.project={slug},com.docker.compose.service=api") }).to_string()
        } else {
            String::new()
        };
        RunOut {
            status: 0,
            stdout,
            ..RunOut::default()
        }
    });
    ctx.docker.lock().unwrap().run = run;
    let outcome = builder::reapply(&ctx.dev, &tokio_util::sync::CancellationToken::new()).await;
    assert!(outcome.ok, "{:?}", outcome.lines);
    assert_eq!(
        env_of(stack.rendered.lock().unwrap().as_ref().unwrap()),
        json!("stand-in-for-the-withheld-key"),
        "planned again: local.env read again"
    );
}

// ---- health after an edit: the container's address first (a4) ------------------------------------------------

// The plan in force's notes of what runs here other than on Railway reach `/state` (`notEmulated`), so a server can say
// each one: a service with a volume that asks for 4 replicas runs as 1. Absent with a plan that has none.
#[tokio::test]
async fn state_carries_the_plans_not_emulated_notes() {
    let (_dir, ctx) = ctx();
    let state = post(&ctx, "/state", json!({})).await;
    assert!(state.get("notEmulated").is_none(), "{state}");
    let shared: shared_plan::LocalPlan = serde_json::from_str(include_str!(
        "../plan_fixtures/snapshots/sampleapp-replicas.plan.json"
    ))
    .unwrap();
    ctx.applied_plan.set_plan(shared.clone());
    let state = post(&ctx, "/state", json!({})).await;
    let notes = state["notEmulated"].as_array().expect("the notes");
    assert!(
        notes.iter().any(|n| n["subject"] == json!("worker")
            && n["message"]
                == json!("4 replicas: running 1 here, behind the same load-balanced route")),
        "{state}"
    );
    assert_eq!(notes.len(), shared.not_emulated.len());
}

/// Each mode carries the plan's own facts a server reads to say a row
/// that has nothing running by design: `cron` (the schedule) for a cron service, `runsOnce: true` for one whose
/// restart is "no" and has no schedule; neither for any other. The plan is a recorded planner snapshot.
#[test]
fn modes_say_a_cron_services_schedule_and_a_service_that_runs_once() {
    use crate::commands::stack_engine::devmode::plan::{ServiceMode, modes_of};
    let mut plan: crate::commands::stack_engine::types::LocalPlan = serde_json::from_str(
        include_str!("../plan_fixtures/snapshots/sampleapp-jobs.plan.json"),
    )
    .unwrap();
    // A one-off beside them: restart "no", no schedule.
    let hello = plan
        .services
        .iter_mut()
        .find(|s| s.name == "hello")
        .unwrap();
    hello.restart = "no".into();
    let mut view = dev_plan::view_of(&plan);
    for service in &mut view.services {
        service.mode = Some(ServiceMode::ProductionImage);
    }
    let modes = serde_json::to_value(modes_of(&view, &Default::default())).unwrap();
    let facts = |name: &str| {
        (
            modes[name].get("cron").cloned(),
            modes[name].get("runsOnce").cloned(),
        )
    };
    assert_eq!(
        facts("heartbeat"),
        (Some(json!("*/5 * * * *")), None),
        "{modes}"
    );
    assert_eq!(facts("worker"), (Some(json!("0 * * * *")), None));
    assert_eq!(facts("report"), (Some(json!("30 6 * * 1-5")), None));
    assert_eq!(facts("hello"), (None, Some(json!(true))));
    assert!(modes.get("db").is_none(), "a database has no mode");
}

/// A plan with databases beside code services
/// says the databases under `databases` (by name, with key and image), never in `services` (the routed upstreams) nor
/// `modes` (how an edit reaches a service).
#[tokio::test]
async fn state_says_a_plans_databases_apart_from_its_services() {
    let (_dir, ctx) = ctx();
    let shared: shared_plan::LocalPlan = serde_json::from_str(include_str!(
        "../plan_fixtures/snapshots/sampleapp-replicas.plan.json"
    ))
    .unwrap();
    ctx.applied_plan.set_plan(shared.clone());
    let state = post(&ctx, "/state", json!({})).await;
    let databases = state["databases"].as_object().expect("databases");
    let mut names: Vec<&String> = databases.keys().collect();
    names.sort();
    assert_eq!(names, ["cache", "db"], "{state}");
    for (name, row) in databases {
        assert_eq!(row["key"], json!(name), "{state}");
        assert!(
            row["image"].as_str().is_some_and(|i| !i.is_empty()),
            "{state}"
        );
    }
    let services = state["services"].as_object().expect("services");
    assert!(
        !services.contains_key("db") && !services.contains_key("cache"),
        "{state}"
    );
    assert!(
        services.contains_key("api") && services.contains_key("web"),
        "{state}"
    );
    if let Some(modes) = state.get("modes") {
        assert!(
            modes.get("db").is_none() && modes.get("cache").is_none(),
            "{state}"
        );
    }
}

/// A failed `docker ps` is not "no containers": a change's apply whose listing of the
/// project fails twice is not applied, and its words say Docker could not be asked, never "is not running here".
#[tokio::test]
async fn a_reapply_whose_listing_fails_is_not_called_not_running() {
    let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
    let (run, asked) = fake_docker(|_args| RunOut {
        status: 1,
        stderr: "Cannot connect to the Docker daemon".into(),
        ..RunOut::default()
    });
    ctx.docker.lock().unwrap().run = run;
    let outcome = builder::reapply(&ctx.dev, &tokio_util::sync::CancellationToken::new()).await;
    assert!(!outcome.ok);
    let lines = outcome.lines.unwrap_or_default().join("\n");
    assert!(lines.contains("could not say whether"), "{lines}");
    assert!(!lines.contains("is not running here"), "{lines}");
    let listings = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.first().map(String::as_str) == Some("ps"))
        .count();
    assert_eq!(listings, 2, "asked once more before saying so");
}

// The router's generation files are written the moment a service of the apply in hand is ready, before the held requests
// are let go, and say what is pending until the build settles. The public site labels a held answer from them right
// after the hold passes it; written only by a later poll, the first answers of the new
// replicas carried the generation before (router.stale 70 on an api build).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_router_s_generation_files_are_written_at_once_when_a_service_of_the_apply_is_ready() {
    let (_dir, ctx) = ctx();
    let root = ctx.paths.project.clone();
    ctx.applied_plan.set_plan(plan(&root));
    let core = server::hooks::core(&ctx);
    {
        let mut st = core.st();
        st.applied = 4;
        st.generation = 5;
        st.building = Some(5);
    }
    let gen_dir = ctx.paths.state.join("router/gen");
    let read = |name: &str| std::fs::read_to_string(gen_dir.join(name)).ok();
    crate::commands::stack_engine::router_log::publish_now(&ctx.status);
    assert_eq!(
        (read("applied"), read("pending"), read("s-api")),
        (Some("4".into()), Some("5".into()), Some("4".into()))
    );
    // api's replicas of 5 are ready: its label says 5 when service_ready returns, while 4 is still what is applied.
    server::hooks::service_ready(&ctx, "api");
    assert_eq!(
        (read("applied"), read("pending"), read("s-api")),
        (Some("4".into()), Some("5".into()), Some("5".into()))
    );
    // The build settles: nothing pending.
    {
        let mut st = core.st();
        st.applied = 5;
        st.building = None;
    }
    crate::commands::stack_engine::router_log::publish_now(&ctx.status);
    assert_eq!(
        (read("applied"), read("pending"), read("s-api")),
        (Some("5".into()), None, Some("5".into()))
    );
}

// An edit to a function's code file names that function alone in `rebuilds`, not every
// routed service; a path that is no function's code file, or a function running the deployed copy, keeps the rule
// for a change beside the Railway file.
#[test]
fn a_function_code_file_edit_reaches_that_function_alone() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::fs::create_dir_all(project.join(".railway/functions")).unwrap();
    let code = "console.log(\"trending ran\");\n";
    std::fs::write(project.join(".railway/functions/trending.ts"), code).unwrap();
    std::fs::write(
        project.join(".railway/railway.ts"),
        "fn(\"trending\", { codeFile: \"./functions/trending.ts\" });\nfn(\"old\", { codeFile: \"./functions/trending.ts\" });\n",
    )
    .unwrap();
    let encoded = {
        use base64::prelude::*;
        format!("./run.sh {}", BASE64_STANDARD.encode(code))
    };
    let plan: LocalPlan = serde_json::from_value(crate::commands::stack_engine::compose::hand_plan(json!({
        "slug": "sampleapp",
        "root": project.to_string_lossy(),
        "services": [
            { "key": "trending", "name": "trending", "kind": "function", "image": "ghcr.io/railwayapp/function-bun:1.4.0", "start": encoded, "cron": "*/5 * * * *", "replicas": 1, "restart": "no", "privateDomain": "trending.railway.internal" },
            { "key": "old", "name": "old", "kind": "function", "image": "ghcr.io/railwayapp/function-bun:1.4.0", "start": encoded, "deployed": { "image": "x", "ref": "x" }, "replicas": 1, "restart": "no", "privateDomain": "old.railway.internal" }
        ],
        "router": { "key": "router", "port": 8080, "routes": [], "canvasUrl": "", "canvasSites": [] }
    })))
    .unwrap();
    assert_eq!(
        functions_of_code_files(
            project,
            &plan,
            &[".railway/functions/trending.ts".to_string()]
        ),
        Some(vec!["trending".to_string()])
    );
    assert_eq!(
        functions_of_code_files(project, &plan, &[".railway/railway.ts".to_string()]),
        None
    );
    assert_eq!(
        functions_of_code_files(
            project,
            &plan,
            &[
                ".railway/functions/trending.ts".to_string(),
                ".railway/railway.ts".to_string()
            ]
        ),
        None
    );
}

// Off a machine, a closed terminal (SIGHUP) stops the engine as Ctrl-C does, rather than killing it where it stands
// and leaving its socket and its workspace's work behind.
#[cfg(unix)]
#[tokio::test]
async fn a_hangup_without_a_machine_id_stops_the_engine() {
    let stops = StopSignals::listen(true);
    nix::sys::signal::raise(nix::sys::signal::Signal::SIGHUP).unwrap();
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), stops.wait()).await;
    assert!(ended.is_ok(), "SIGHUP stops the engine");
}

// The quiet directory sits in /dev/shm, which every user shares. One another user made first
// (a link to the victim's files, or forged replies) is refused, not used.
#[cfg(unix)]
#[test]
fn a_quiet_directory_another_user_could_have_made_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut paths = Paths::for_project(dir.path()).unwrap();
    let planted = dir.path().join("shm");
    std::fs::create_dir(&planted).unwrap();
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o777)).unwrap();
    paths.quiet = Some(planted.clone());
    assert!(prepare_state(&paths).is_err());
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(prepare_state(&paths).is_ok());
}

/// Moved up from hosted.rs: these build a whole `Ctx` or name an area above it.
mod from_hosted {
    use super::*;
    use crate::commands::stack_engine::hosted::*;

    // `/logs` over a scripted Docker: the reply's shape, the bounds, and a refusal of a `since` that is not one.
    #[tokio::test]
    async fn logs_answers_and_bounds() {
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let listing = r#"{"ID":"a1","Names":"p-api-1","State":"running","Status":"Up","Labels":"com.docker.compose.service=api"}"#.to_string();
        let run: docker::DockerRun = Arc::new(move |args: Vec<String>| {
            let listing = listing.clone();
            Box::pin(async move {
                if args[0] == "ps" {
                    docker::RunOut {
                        status: 0,
                        stdout: listing,
                        ..Default::default()
                    }
                } else {
                    docker::RunOut {
                        status: 0,
                        stdout: "2026-01-01T00:00:01Z DATABASE_URL=postgres://u:sekrit@db/x\n"
                            .into(),
                        ..Default::default()
                    }
                }
            })
        });
        let reply = logs_with(
            &ctx.status,
            json!({ "service": "api", "lines": 9999 }),
            run.clone(),
        )
        .await
        .unwrap();
        assert_eq!(reply.status, 200);
        let keys: std::collections::BTreeSet<&str> = reply
            .body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "where",
                "lock",
                "found",
                "asked",
                "service",
                "containers",
                "services"
            ])
        );
        assert_eq!(
            reply.body["asked"],
            json!({ "service": "api", "lines": 400 })
        );
        assert_eq!(
            reply.body["containers"][0]["lines"],
            json!(["DATABASE_URL=postgres://u:•••••@db/x"])
        );
        let none = logs_with(&ctx.status, json!({ "service": "nope" }), run.clone())
            .await
            .unwrap();
        assert_eq!(
            (
                none.body["found"].clone(),
                none.body["error"].clone(),
                none.body["services"].clone()
            ),
            (
                json!(false),
                json!("no service named nope has a container here"),
                json!(["api"])
            )
        );
        assert_eq!(
            logs_with(
                &ctx.status,
                json!({ "service": "api", "since": "yesterday" }),
                run.clone()
            )
            .await
            .unwrap()
            .status,
            400
        );
        assert_eq!(
            logs_with(
                &ctx.status,
                json!({ "service": "api", "since": 5 }),
                run.clone()
            )
            .await
            .unwrap()
            .status,
            400
        );
        assert_eq!(
            logs_with(&ctx.status, json!({ "service": " " }), run.clone())
                .await
                .unwrap()
                .status,
            400
        );
        let ok = logs_with(
            &ctx.status,
            json!({ "service": "api", "since": "10m", "lines": 0 }),
            run,
        )
        .await
        .unwrap();
        assert_eq!(
            ok.body["asked"],
            json!({ "service": "api", "lines": 1, "since": "10m" })
        );
    }
}

/// Moved up from docker.rs: these build a whole `Ctx` or name an area above it.
mod from_docker {
    use super::*;
    use crate::commands::stack_engine::base::clock::now_ms;
    use crate::commands::stack_engine::docker::tests::*;
    use crate::commands::stack_engine::docker::*;

    /// A supervisor of the test's own in the daemon's slot, its gate as the test sets it; its own retry loop slow.
    /// A supervisor in the daemon's slot, the events it follows, and the Docker commands it ran.
    type Supervised = (
        RestartSupervisor,
        Arc<FakeEvents>,
        Arc<Mutex<Vec<Vec<String>>>>,
    );

    fn supervisor_in(
        ctx: &Arc<crate::commands::stack_engine::server::Ctx>,
        allowed: Arc<Mutex<Allowed>>,
    ) -> Supervised {
        let (run, calls) = scripted(vec![
            (vec!["inspect"], ok("always|/p-api-1\n")),
            (vec!["start"], ok("")),
        ]);
        let may: MayStart = Arc::new(move || {
            let answer = allowed.lock().unwrap().clone();
            Box::pin(async move { Ok(answer) })
        });
        let events = Arc::new(FakeEvents {
            queue: Mutex::new(vec![]),
            notify: Notify::new(),
        });
        let supervisor = RestartSupervisor::with(
            "p",
            may,
            SupervisorOptions {
                run,
                events: events.clone(),
                held_file: Some(ctx.paths.work.join("not-started.json")),
                owner: "machine".into(),
                retry_ms: 600_000,
            },
        );
        *ctx.supervisor.lock().unwrap() = Some(("p".into(), supervisor.clone()));
        (supervisor, events, calls)
    }

    // What the supervisor held while the guard was not verified is
    // said in /state's `notStarted`, and the guard's first asking that holds starts it at once (not at the
    // supervisor's own next retry).
    #[tokio::test]
    async fn the_guard_verified_retries_what_the_supervisor_held_and_state_says_it_meanwhile() {
        use crate::commands::stack_engine::{server, stack::guard};
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let allowed = Arc::new(Mutex::new(Allowed::Because(
            "the guard is not verified".into(),
        )));
        let (supervisor, events, calls) = supervisor_in(&ctx, allowed.clone());
        events.push(die("c1", 1));
        assert!(until(|| !supervisor.not_started().is_empty()).await);
        let state = server::hooks::core(&ctx).state();
        assert_eq!(
            (
                state["notStarted"][0]["container"].clone(),
                state["notStarted"][0]["why"].clone()
            ),
            (
                serde_json::json!("p-api-1"),
                serde_json::json!("the guard is not verified")
            ),
            "{state:?}"
        );
        let verify: guard::Verify =
            Arc::new(|| Box::pin(async { Err("nft: not yet".to_string()) }));
        let record = guard::GuardAtStart::start(verify, Some(server::start::retry_held(&ctx)));
        assert!(until(|| record.said().is_some_and(|said| !said.verified)).await);
        *allowed.lock().unwrap() = Allowed::Yes;
        assert!(!calls.lock().unwrap().iter().any(|c| c[0] == "start"));
        record.took(&guard::GuardState {
            state: "on".into(),
            attached: vec![],
            detail: "held".into(),
        });
        assert!(
            until(|| calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == &vec!["start".to_string(), "c1".to_string()]))
            .await
        );
        record.close();
        supervisor.close();
    }

    // A check's record
    // is not answered from when the supervisor saw a workload container die since, before Docker is asked.
    #[tokio::test]
    async fn a_check_record_is_not_reused_after_the_supervisor_saw_a_container_die() {
        use crate::commands::stack_engine::checks::{daemon::DaemonHost, gate::GateHost};
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let since = now_ms() as u64;
        let allowed = Arc::new(Mutex::new(Allowed::NotOpen));
        let (supervisor, events, _) = supervisor_in(&ctx, allowed);
        events.push(die("c1234567890abc", 1));
        assert!(until(|| supervisor.changed_since(since as i64).is_some()).await);
        let host = crate::commands::stack_engine::server::hosts::CtxHost(&ctx);
        let daemon = DaemonHost {
            checks: &ctx.checks,
            host: &host,
            docker: Arc::new(crate::commands::stack_engine::probes::RealDocker),
        };
        let said = daemon.workload_changed(since, None).await;
        assert_eq!(
            said,
            Some(Ok(supervisor.changed_since(since as i64))),
            "the supervisor's own word, no plan read"
        );
        supervisor.close();
    }
}

/// Moved up from checks/daemon.rs: these build a whole `Ctx` or name an area above it.
mod from_checks_daemon {
    use super::*;
    use crate::commands::stack_engine::checks::daemon::tests::*;
    use crate::commands::stack_engine::checks::daemon::*;
    use futures_util::future::BoxFuture;

    /// A check on a ready stack whose container listing fails. The check is recorded, and no document
    /// is rendered from a listing that was not read: the stack reads as it did (up, ready), never stopped.
    #[tokio::test]
    async fn a_check_whose_listing_fails_leaves_a_ready_stack_ready() {
        use crate::commands::stack_engine::{feed, publish, server::testing};
        let (_dir, ctx) = testing::ctx();
        let plan = demo();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &plan)
            .unwrap();
        // Ready: every service running and healthy.
        let healthy: Vec<docker::Container> = plan
            .services
            .iter()
            .filter(|s| s.cron.is_none())
            .map(|s| docker::Container {
                id: format!("{}-id", s.key),
                service: s.key.clone(),
                name: format!("{}-{}-1", plan.slug, s.key),
                state: "running".into(),
                health: if s.healthcheck.is_some() {
                    "healthy".into()
                } else {
                    String::new()
                },
                ..Default::default()
            })
            .collect();
        publish::publish(
            &ctx.paths.state,
            &plan,
            publish::Publish {
                phase: Some("up"),
                fresh: false,
                containers: healthy,
                slice: None,
            },
        );
        let full = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(ctx.paths.state.join(feed::FULL_FEED_FILE)).unwrap(),
            )
            .unwrap()
        };
        let before = full();
        assert!(
            before["overall"] != json!("stopped") && before["phase"] == json!("up"),
            "{before}"
        );
        // Every listing fails from here.
        ctx.docker.lock().unwrap().run = Arc::new(|_args: Vec<String>| {
            Box::pin(async {
                docker::RunOut {
                    status: 1,
                    stdout: String::new(),
                    stderr: "Cannot connect to the Docker daemon".into(),
                    error: None,
                }
            }) as BoxFuture<'static, docker::RunOut>
        });
        let row = json!({ "group": "Reference", "ok": true, "subject": "api", "what": "REDIS_URL", "target": "cache.railway.internal:6379", "detail": "logged in, PING answered" });
        publish_check(
            &ctx.checks,
            &json!({ "passed": 1, "failed": 0, "results": [row] }),
        )
        .await;
        let after = full();
        assert_eq!(
            (after["overall"].clone(), after["phase"].clone()),
            (before["overall"].clone(), before["phase"].clone()),
            "{after}"
        );
        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(ctx.paths.state.join(feed::PRIVATE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (
                record["phase"].clone(),
                record["doc"]["checks"]["passed"].clone()
            ),
            (json!("up"), json!(1)),
            "the check is recorded, the phase as it was"
        );
    }

    /// A check survives later writes to the published file, and a new up drops it (a whole check's answer is what is
    /// published).
    #[tokio::test]
    async fn commands_record_the_published_file_is_rendered_a_check_survives_later_writes_a_new_up_drops_it()
     {
        use crate::commands::stack_engine::{feed, publish, server::testing};
        let (_dir, ctx) = testing::ctx();
        // No Docker: the containers are listed through the daemon's own slot.
        ctx.docker.lock().unwrap().run = Arc::new(|_args: Vec<String>| {
            Box::pin(async {
                docker::RunOut {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    error: None,
                }
            }) as BoxFuture<'static, docker::RunOut>
        });
        let plan = demo();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &plan)
            .unwrap();
        let read = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(ctx.paths.state.join(feed::PRIVATE_FILE)).unwrap(),
            )
            .unwrap()
        };
        let row = |ok: bool| json!({ "group": "Reference", "ok": ok, "subject": "api", "what": "REDIS_URL", "target": "cache.railway.internal:6379", "detail": if ok { "logged in, PING answered" } else { "could not connect" } });
        publish_check(
            &ctx.checks,
            &json!({ "passed": 0, "failed": 1, "results": [row(false)] }),
        )
        .await;
        assert_eq!(read()["doc"]["checks"]["failed"], json!(1));
        // A plan in force with no modes (the Railway file's): the check's write says each service's mode all the same.
        assert!(plan.services.iter().all(|s| s.mode.is_none()));
        assert!(
            read()["doc"]["services"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["mode"].is_string()),
            "{}",
            read()["doc"]["services"]
        );
        // Every later write keeps it; a later check replaces it.
        publish::publish(
            &ctx.paths.state,
            &plan,
            publish::Publish {
                phase: None,
                fresh: false,
                containers: vec![],
                slice: None,
            },
        );
        assert_eq!(read()["doc"]["checks"]["failed"], json!(1));
        publish_check(
            &ctx.checks,
            &json!({ "passed": 1, "failed": 0, "results": [row(true)], "fromRecord": true }),
        )
        .await;
        assert_eq!(
            (
                read()["doc"]["checks"]["passed"].clone(),
                read()["doc"]["checks"]["failed"].clone()
            ),
            (json!(1), json!(0))
        );
        // A new up is a new stack to check.
        publish::publish(
            &ctx.paths.state,
            &plan,
            publish::Publish {
                phase: Some("starting"),
                fresh: false,
                containers: vec![],
                slice: None,
            },
        );
        assert!(read()["doc"].get("checks").is_none_or(Value::is_null));
        // An answer with no rows of its own (a set that could not start): its failures as failing Health rows.
        let rows = feed_rows(
            &json!({ "passed": 0, "failed": 1, "failures": ["the production image of this generation could not be built or started: nothing was checked", "error: build failed"] }),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (
                rows[0]["group"].clone(),
                rows[0]["subject"].clone(),
                rows[0]["target"].clone(),
                rows[1]["detail"].clone()
            ),
            (
                json!("Health"),
                json!("production"),
                json!("the production set"),
                json!("error: build failed")
            )
        );
    }
}

/// Moved up from lifecycle/rebind.rs: these build a whole `Ctx` or name an area above it.
mod from_rebind {
    use std::collections::BTreeMap;

    use super::*;
    use crate::commands::stack_engine::lifecycle::Addresses;
    type Obj = serde_json::Map<String, Value>;
    use crate::commands::stack_engine::lifecycle::rebind::tests::*;
    use crate::commands::stack_engine::lifecycle::rebind::*;

    fn with_plan(ctx: &Ctx, name: &str, public: Option<BTreeMap<String, String>>) {
        let document = planned(name.trim_end_matches(".json"));
        std::fs::create_dir_all(&ctx.paths.state).unwrap();
        plan::write_applied_document(&ctx.paths.state, &plan::parse_plan(&document).unwrap())
            .unwrap();
        let options = crate::commands::stack_engine::types::PlanOptions {
            public_domains: public,
            ..Default::default()
        };
        plan::write_applied_up(
            &ctx.paths.state,
            &options,
            Some("2026-01-01T00:00:00.000Z".into()),
        )
        .unwrap();
    }

    // `setAddresses`: a clone whose plan holds its source's addresses is refused without domains, named; given its
    // own, they are written into the plan (by name or key) and the plan is taken up.
    #[tokio::test]
    async fn a_clone_is_given_its_own_addresses() {
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        assert!(
            crate::commands::stack_engine::server::hooks::set_addresses(&ctx, None)
                .await
                .is_none()
        );
        let source: BTreeMap<String, String> =
            [("web".to_string(), "web-src.up.railway.app@8101".to_string())].into();
        with_plan(&ctx, "demo.json", Some(source));
        match crate::commands::stack_engine::server::hooks::set_addresses(&ctx, None)
            .await
            .unwrap()
            .unwrap()
        {
            Addresses::Refused { reason, needs } => {
                assert_eq!(needs, Some(vec!["web".to_string()]));
                assert!(
                    reason.starts_with(
                        "the plan this clone holds gives its SOURCE's public addresses to web:"
                    ),
                    "{reason}"
                );
            }
            other => panic!("{other:?}"),
        }
        let own: BTreeMap<String, String> = [(
            "web".to_string(),
            "web-clone.up.railway.app@8101".to_string(),
        )]
        .into();
        let set = crate::commands::stack_engine::server::hooks::set_addresses(&ctx, Some(&own))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            set,
            Addresses::Set {
                domains: own.clone()
            }
        );
        let applied = plan::read_applied_up(&ctx.paths.state).unwrap();
        assert_eq!(
            (applied.options.public_domains, applied.at),
            (Some(own), "2026-01-01T00:00:00.000Z".to_string())
        );
        let document = plan::read_applied_document(&ctx.paths.state)
            .unwrap()
            .unwrap();
        let document = serde_json::to_value(document).unwrap();
        assert_eq!(
            document["services"][0]["publicUrl"],
            json!("https://web-clone.up.railway.app")
        );
        // Taken up: the plan in use is the new one, and /state says the address.
        assert_eq!(
            crate::commands::stack_engine::hosted::addresses(&ctx.status).unwrap()["web"],
            json!({ "name": "web", "url": "https://web-clone.up.railway.app", "external": true })
        );
        assert!(ctx.plan_in_use.lock().unwrap().as_ref().is_some_and(|p| {
            p.options
                .public_domains
                .as_ref()
                .is_some_and(|d| d.contains_key("web"))
        }));
        // `domains: {}`: started with none, every address local again.
        assert_eq!(
            crate::commands::stack_engine::server::hooks::set_addresses(
                &ctx,
                Some(&BTreeMap::new())
            )
            .await
            .unwrap()
            .unwrap(),
            Addresses::Set {
                domains: BTreeMap::new()
            }
        );
        assert_eq!(
            crate::commands::stack_engine::hosted::addresses(&ctx.status).unwrap()["web"]["external"],
            json!(false)
        );
    }

    // The `--rebind` start: `/rebind` asked of the daemon itself, the record kept outside the project.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebind_document_is_handed_to_the_engine_already_serving() {
        // The race seen live: a plain serve took the workspace first; `serve --rebind` hands its document over the
        // socket to that engine's /rebind instead of dying with it, and keeps the same record.
        // An engine started with a machine id: `/v1/machine/rebind` is served only by one.
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        let mut paths = Paths::for_project(&project).unwrap();
        paths.quiet = Some(dir.path().join("shm"));
        std::fs::create_dir_all(&paths.work).unwrap();
        let ctx = Ctx::new_as(paths, Some("machine-1".into()));
        assert!(ctx.machine.is_some());
        let socket = dir.path().join("s.sock");
        let listener = crate::commands::stack_engine::server::http::bind_unix(&socket).unwrap();
        tokio::spawn(crate::commands::stack_engine::server::http::serve_unix(
            ctx.clone(),
            listener,
        ));
        let record = dir.path().join("rebind.json");
        rebind_hand_over(&socket, &ctx.paths.project, Obj::new(), Some(&record)).await;
        let said: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        assert_eq!(said["status"], json!(200), "{said}");
        assert_eq!(said["reply"]["already"], json!(true), "{said}");
        assert!(said["endedAt"].is_string());
        // No engine on the socket: said in the record, not lost.
        let gone = dir.path().join("gone.json");
        rebind_hand_over(
            &dir.path().join("none.sock"),
            &ctx.paths.project,
            Obj::new(),
            Some(&gone),
        )
        .await;
        let said: Value = serde_json::from_str(&std::fs::read_to_string(&gone).unwrap()).unwrap();
        assert_eq!(said["state"], json!("failed"), "{said}");
    }
}

/// Moved up from railway_file/tests.rs: these build a whole `Ctx` or name an area above it.
mod from_railway_file {
    use super::*;
    use crate::commands::stack_engine::plan::{LocalPlan, PlanOptions, Truth};
    use crate::commands::stack_engine::railway_file::tests::*;
    use crate::commands::stack_engine::railway_file::*;

    /// `POST /railway-file {}` through the daemon's own dispatch: the evaluated file and the remote; and the words when
    /// there is no file.
    #[tokio::test]
    async fn the_route_answers_the_evaluated_file() {
        crate::commands::stack_engine::railway_file::stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let (dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let case = golden()["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "minimal")
            .unwrap()
            .clone();
        let none = route(
            &ctx.paths,
            crate::commands::stack_engine::server::http::where_value(&ctx),
            json!({}),
            None,
        )
        .await
        .unwrap();
        let said = serde_json::to_value(&none.body).unwrap();
        assert!(
            said["error"]
                .as_str()
                .unwrap()
                .starts_with("No .railway/railway.ts found"),
            "{said}"
        );
        for file in case["files"].as_array().unwrap() {
            let path = dir.path().join(file["path"].as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file["text"].as_str().unwrap()).unwrap();
        }
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args([
                "remote",
                "add",
                "origin",
                "https://user:secret@github.com/acme/minimal-web.git",
            ])
            .status()
            .unwrap();
        let reply = route(
            &ctx.paths,
            crate::commands::stack_engine::server::http::where_value(&ctx),
            json!({}),
            None,
        )
        .await
        .unwrap();
        let body = serde_json::to_value(&reply.body).unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(body["project"], case["project"], "{body}");
        assert_eq!(
            body["remote"],
            json!("https://github.com/acme/minimal-web.git")
        );
        assert!(
            body["file"]
                .as_str()
                .unwrap()
                .ends_with(".railway/railway.ts")
        );
        assert!(body.get("where").is_some(), "every reply carries where");
    }

    /// Every apply loads afresh, and a start after a stop
    /// is an apply: a stand-in written to `.railway/local.env` between a stop and a start reaches the service's
    /// environment. File case: the file's plan is not kept past a change to `.railway/local.env` (wire.rs `file_planned`).
    #[test]
    fn a_stand_in_written_to_local_env_between_a_stop_and_a_start_reaches_the_service_file_case() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        std::fs::write(
            railway.join("railway.ts"),
            "import { defineRailway, image, preserve, project, service } from \"railway/iac\";\nexport default defineRailway(() => project(\"stand-in\", { resources: [service(\"api\", { source: image(\"busybox:1.36\"), env: { PAYMENTS_API_KEY: preserve() } })] }));\n",
        )
        .unwrap();
        let value_of = || {
            let plan = ctx
                .applied_plan
                .file_plan()
                .expect("the file is the truth")
                .unwrap();
            plan.services
                .iter()
                .find(|s| s.name == "api")
                .unwrap()
                .env
                .get("PAYMENTS_API_KEY")
                .map(|entry| entry.value.clone())
        };
        assert_ne!(
            value_of(),
            Some("stand-in-for-the-withheld-key".to_string())
        );
        std::fs::write(
            railway.join("local.env"),
            "api.PAYMENTS_API_KEY=stand-in-for-the-withheld-key\n",
        )
        .unwrap();
        assert_eq!(
            value_of(),
            Some("stand-in-for-the-withheld-key".to_string()),
            "planned again: local.env is read at every apply"
        );
    }

    /// Found live: after an edit to the Railway file (a variable, an image, a start command), the engine's own
    /// apply runs the file's plan, but the check's production set, its check and the background production build read
    /// `S/applied-plan.json`, which only a handed-in plan rewrites: the set ran the plan before the edit ("HANDLE_SALT is
    /// not set"). They are built from the plan in force.
    #[test]
    fn the_production_set_runs_the_plan_in_force_after_a_file_edit() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        let file = |image: &str, start: &str, env: &str| {
            format!(
                "import {{ defineRailway, image, project, service }} from \"railway/iac\";\nexport default defineRailway(() => project(\"salted\", {{ resources: [service(\"api\", {{ source: image(\"{image}\"), start: \"{start}\", env: {{ {env} }} }})] }}));\n"
            )
        };
        std::fs::write(
            railway.join("railway.ts"),
            file("busybox:1.36", "sleep 100", ""),
        )
        .unwrap();
        // Brought up from the file: its plan recorded as applied, the file named as the plan in force.
        let first = ctx
            .applied_plan
            .file_plan()
            .expect("the file is the truth")
            .unwrap();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &first)
            .unwrap();
        crate::commands::stack_engine::plan::write_applied_up(
            &ctx.paths.state,
            &PlanOptions {
                file: Some(railway.join("railway.ts").to_string_lossy().into_owned()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        // The person's edit: a new variable, another image, another start command.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            railway.join("railway.ts"),
            file(
                "busybox:1.37",
                "sleep 200",
                "HANDLE_SALT: \"salt-for-the-test\"",
            ),
        )
        .unwrap();
        let production = crate::commands::stack_engine::checks::daemon::plan_in_force(&ctx.checks)
            .unwrap()
            .expect("a plan");
        let api = production
            .services
            .iter()
            .find(|s| s.name == "api")
            .unwrap();
        assert_eq!(
            api.env.get("HANDLE_SALT").map(|e| e.value.as_str()),
            Some("salt-for-the-test")
        );
        assert!(api.image.contains("busybox:1.37"), "{}", api.image);
        assert_eq!(api.start.as_deref(), Some("sleep 200"));
        // The record applied is still the plan before the edit: what the check must not read.
        let recorded = crate::commands::stack_engine::plan::read_applied_document(&ctx.paths.state)
            .unwrap()
            .unwrap();
        assert!(!recorded.services[0].env.contains_key("HANDLE_SALT"));
    }

    /// An empty machine handed in by a caller (`/plan/up` with no service), planning from its own Railway file, with
    /// these spare addresses.
    fn hand_in_empty(ctx: &Ctx, spares: Vec<String>) {
        let mut empty: LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        empty.services.clear();
        empty.volumes.clear();
        empty.router.routes.clear();
        empty.router.canvas_sites.clear();
        empty.storage = None;
        empty.buckets.clear();
        empty.off.clear();
        empty.off_refs.clear();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &empty)
            .unwrap();
        let options = PlanOptions {
            truth: Some(Truth::File),
            spare_domains: Some(spares),
            ..Default::default()
        };
        crate::commands::stack_engine::plan::write_applied_up(&ctx.paths.state, &options, None)
            .unwrap();
    }

    /// A service's address in `/state.addresses`, found by name as the server finds it.
    fn address_of(ctx: &Ctx, name: &str) -> Option<String> {
        let addresses = crate::commands::stack_engine::hosted::addresses(&ctx.status)?;
        let entry = addresses
            .as_object()?
            .values()
            .find(|e| e["name"] == name)?;
        entry["url"].as_str().map(str::to_string)
    }

    /// A machine made empty (the server's machine-new): its handed-in plan has no service and its options carry
    /// `spareDomains`; the Railway file written later is planned by the engine itself, and the public service it declares
    /// takes the first spare: `/state.addresses` (hosted.rs) and the plan's public URL say it. "Handed in" stays true (the
    /// applied record is there), so the addresses are said.
    #[test]
    fn an_empty_machines_spare_address_reaches_state_addresses_after_its_own_replan() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        hand_in_empty(
            &ctx,
            vec![
                "app-1.up.railway.app@8101".into(),
                "app-2.up.railway.app@8102".into(),
            ],
        );
        assert!(ctx.applied_plan.handed_in());
        // The file the agent writes: one public service.
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        std::fs::write(
            railway.join("railway.ts"),
            "export default { name: \"guestbook\", resources: [ { type: \"service\", name: \"web\", source: { type: \"image\", image: \"nginx\" }, networking: { serviceDomains: { web: {} } } } ] };\n",
        )
        .unwrap();
        let plan = ctx.applied_plan.plan().expect("the file's plan");
        let web = plan.services.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(
            web.public_url.as_deref(),
            Some("https://app-1.up.railway.app")
        );
        assert_eq!(
            address_of(&ctx, "web").as_deref(),
            Some("https://app-1.up.railway.app")
        );
    }

    /// A clone of a machine made empty: `/rebind`'s `spareDomains` puts the clone's own spares in place of the
    /// source's, each binding pointed at the clone's spare in the same place; a service the clone's file adds later takes
    /// the clone's next free spare. `/state.addresses` names the clone's.
    #[test]
    fn a_clone_takes_its_own_spares_in_place_of_its_sources() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let source: Vec<String> = (1..=4)
            .map(|n| format!("app-{n}.src.up.railway.app@810{n}"))
            .collect();
        let copy: Vec<String> = (1..=4)
            .map(|n| format!("app-{n}.copy.up.railway.app@810{n}"))
            .collect();
        hand_in_empty(&ctx, source);
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        let public = |name: &str| {
            format!(
                "{{ type: \"service\", name: \"{name}\", source: {{ type: \"image\", image: \"nginx\" }}, networking: {{ serviceDomains: {{ {name}: {{}} }} }} }}"
            )
        };
        std::fs::write(
            railway.join("railway.ts"),
            format!(
                "export default {{ name: \"guestbook\", resources: [ {} ] }};\n",
                public("web")
            ),
        )
        .unwrap();
        // The source: web bound to its first spare.
        let plan = ctx.applied_plan.plan().unwrap();
        assert_eq!(
            plan.services[0].public_url.as_deref(),
            Some("https://app-1.src.up.railway.app")
        );
        // The clone's /rebind: its own spares.
        crate::commands::stack_engine::lifecycle::rebind::set_spares(&ctx.paths, &copy).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The clone's file adds a second public service.
        std::fs::write(
            railway.join("railway.ts"),
            format!(
                "export default {{ name: \"guestbook\", resources: [ {}, {} ] }};\n",
                public("web"),
                public("admin")
            ),
        )
        .unwrap();
        let plan = ctx.applied_plan.plan().unwrap();
        let url = |name: &str| {
            plan.services
                .iter()
                .find(|s| s.name == name)
                .and_then(|s| s.public_url.clone())
        };
        assert_eq!(
            url("web").as_deref(),
            Some("https://app-1.copy.up.railway.app")
        );
        assert_eq!(
            url("admin").as_deref(),
            Some("https://app-2.copy.up.railway.app")
        );
        assert_eq!(
            address_of(&ctx, "web").as_deref(),
            Some("https://app-1.copy.up.railway.app")
        );
        assert_eq!(
            address_of(&ctx, "admin").as_deref(),
            Some("https://app-2.copy.up.railway.app")
        );
    }

    /// Found live (a machine made empty, then planned from its Railway file, one service `flaky` on failure with 2
    /// retries): the engine gave up after two restarts, but `/state` carried no `restarts`, so the server said nothing.
    /// What `/state` answers (state.rs, the lifecycle's part through `StateFields`) says it, keyed by the service's name,
    /// with the give-up and why.
    #[tokio::test]
    async fn a_file_planned_services_give_up_is_said_in_state_restarts() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let mut empty: crate::commands::stack_engine::types::LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        empty.services.clear();
        empty.volumes.clear();
        empty.router.routes.clear();
        empty.router.canvas_sites.clear();
        empty.storage = None;
        empty.buckets.clear();
        empty.off.clear();
        empty.off_refs.clear();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &empty)
            .unwrap();
        crate::commands::stack_engine::plan::write_applied_up(
            &ctx.paths.state,
            &PlanOptions {
                truth: Some(Truth::File),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        std::fs::write(
            railway.join("railway.ts"),
            "export default { name: \"machines\", resources: [ { type: \"service\", name: \"flaky\", source: { type: \"image\", image: \"busybox\" } } ] };\n",
        )
        .unwrap();
        let plan = ctx.applied_plan.plan().expect("the file's plan");
        assert!(plan.services.iter().any(|s| s.name == "flaky"));
        let supervisor =
            crate::commands::stack_engine::docker::RestartSupervisor::quiet(&plan.slug);
        *ctx.supervisor.lock().unwrap() = Some((plan.slug.clone(), supervisor.clone()));
        supervisor.gave_up(
            &format!("{}-flaky-1", plan.slug),
            "on-failure:2",
            2,
            "it has been restarted 2 times, its limit",
        );
        let _ = crate::commands::stack_engine::server::hooks::core(&ctx);
        let reply = crate::commands::stack_engine::state::state(&ctx.status, serde_json::json!({}))
            .await
            .unwrap();
        let flaky = &reply.body["restarts"]["flaky"];
        assert_eq!(
            (
                flaky["restarts"].clone(),
                flaky["limit"].clone(),
                flaky["gaveUp"].clone(),
                flaky["why"].clone()
            ),
            (
                serde_json::json!(2),
                serde_json::json!(2),
                serde_json::json!(true),
                serde_json::json!("it has been restarted 2 times, its limit")
            ),
            "{}",
            reply.body
        );
        supervisor.close();
    }

    /// A `/state` never waits on the state directory's lock (plan.rs `StateDirLock`): while another plan of the directory
    /// holds it, `/state` answers at once from the last plan made; the next plan once it is let go sees the change.
    #[tokio::test]
    async fn state_answers_at_once_from_the_last_plan_while_the_state_directory_is_held() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        crate::commands::stack_engine::plan::write_applied_up(
            &ctx.paths.state,
            &PlanOptions {
                truth: Some(Truth::File),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        let write = |names: &[&str]| {
            let resources: Vec<String> = names
                .iter()
                .map(|n| format!("{{ type: \"service\", name: \"{n}\", source: {{ type: \"image\", image: \"nginx\" }} }}"))
                .collect();
            std::fs::write(
                railway.join("railway.ts"),
                format!(
                    "export default {{ name: \"held\", resources: [ {} ] }};\n",
                    resources.join(", ")
                ),
            )
            .unwrap();
        };
        write(&["web"]);
        let names =
            |ctx: &std::sync::Arc<crate::commands::stack_engine::server::Ctx>| -> Vec<String> {
                ctx.applied_plan
                    .plan()
                    .map(|p| p.services.iter().map(|s| s.name.clone()).collect())
                    .unwrap_or_default()
            };
        assert_eq!(names(&ctx), vec!["web".to_string()], "the last plan made");
        // The file changes; another plan of the directory holds it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&["web", "api"]);
        let held = crate::commands::stack_engine::plan::StateDirLock::take(&ctx.paths.state);
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::commands::stack_engine::server::http::handle(
                &ctx,
                "/state".into(),
                serde_json::json!({}),
                None,
            ),
        )
        .await
        .expect("/state answered while the state directory is held");
        assert_eq!(reply.status, 200);
        drop(held);
        // Let go: the next plan is of the file as it is.
        let mut now = names(&ctx);
        now.sort();
        assert_eq!(now, vec!["api".to_string(), "web".to_string()]);
    }

    /// Found live (a machine made empty, then planned from its own Railway file): /state.modes was empty, because the dev
    /// plan read only the plan handed in (applied-plan.json, the empty one). It reads the plan in force now: the file's.
    #[tokio::test]
    async fn a_file_planned_machines_state_says_each_services_mode() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let mut empty: crate::commands::stack_engine::types::LocalPlan =
            serde_json::from_str(include_str!("../plan_fixtures/plans/demo.json")).unwrap();
        empty.services.clear();
        empty.volumes.clear();
        empty.router.routes.clear();
        empty.router.canvas_sites.clear();
        empty.storage = None;
        empty.buckets.clear();
        empty.off.clear();
        empty.off_refs.clear();
        crate::commands::stack_engine::plan::write_applied_document(&ctx.paths.state, &empty)
            .unwrap();
        crate::commands::stack_engine::plan::write_applied_up(
            &ctx.paths.state,
            &PlanOptions {
                truth: Some(Truth::File),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        std::fs::write(
            railway.join("railway.ts"),
            "export default { name: \"jobs\", resources: [ { type: \"service\", name: \"web\", source: { type: \"image\", image: \"nginx\" } } ] };\n",
        )
        .unwrap();
        crate::commands::stack_engine::devmode::dev_plan::provide(&ctx.dev);
        let reply = crate::commands::stack_engine::server::http::handle(
            &ctx,
            "/state".into(),
            serde_json::json!({}),
            None,
        )
        .await;
        let modes = &reply.body["modes"];
        assert!(modes["web"]["mode"].is_string(), "{}", reply.body);
    }

    /// A clone of a machine made empty and planned from its own Railway file (live, three times): its handed document is
    /// empty (or absent), and `/rebind`'s addresses were written into THAT, refused with "services: is empty". They
    /// go into applied-up.json's options alone, and the file is planned again with
    /// them; the plan taken up is the file's, with its services.
    #[tokio::test]
    async fn a_clone_of_a_file_planned_machine_takes_its_addresses_into_the_file_plan() {
        stand_in_cli();
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no node on PATH");
            return;
        }
        let (_dir, ctx) = crate::commands::stack_engine::server::testing::ctx();
        let railway = ctx.paths.project.join(".railway");
        std::fs::create_dir_all(&railway).unwrap();
        std::fs::write(
            railway.join("railway.ts"),
            "import { defineRailway, image, project, service } from \"railway/iac\";\nexport default defineRailway(() => project(\"cloned\", { resources: [service(\"web\", { source: image(\"busybox:1.36\") })] }));\n",
        )
        .unwrap();
        std::fs::create_dir_all(&ctx.paths.state).unwrap();
        let source: std::collections::BTreeMap<String, String> =
            [("web".to_string(), "web-src.up.railway.app@8101".to_string())].into();
        super::super::plan::write_applied_up(
            &ctx.paths.state,
            &super::super::plan::PlanOptions {
                file: Some(".railway/railway.ts".into()),
                public_domains: Some(source),
                ..Default::default()
            },
            Some("2026-12-10T00:00:00.000Z".into()),
        )
        .unwrap();
        assert!(
            ctx.applied_plan.file_plan().is_some(),
            "the file is the plan in force"
        );
        let own: std::collections::BTreeMap<String, String> = [(
            "web".to_string(),
            "web-clone.up.railway.app@8101".to_string(),
        )]
        .into();
        let set = crate::commands::stack_engine::server::hooks::set_addresses(&ctx, Some(&own))
            .await
            .expect("a plan to write them into: the file's")
            .unwrap();
        assert_eq!(
            set,
            crate::commands::stack_engine::lifecycle::Addresses::Set {
                domains: own.clone()
            }
        );
        let applied = super::super::plan::read_applied_up(&ctx.paths.state).unwrap();
        assert_eq!(applied.options.public_domains, Some(own));
        assert_eq!(applied.options.file.as_deref(), Some(".railway/railway.ts"));
        let taken = ctx.applied_plan.plan().expect("the plan taken up");
        assert!(
            taken.services.iter().any(|s| s.name == "web"),
            "the file's services, not an empty document's"
        );
    }
}

/// Moved up from lifecycle/lifetime.rs: these build a whole `Ctx` or name an area above it.
mod from_lifetime {
    use super::*;
    use crate::commands::stack_engine::base::clock::{iso, now_ms};
    use crate::commands::stack_engine::lifecycle::testkit::*;
    use crate::commands::stack_engine::lifecycle::*;

    // The clones' record is written by the daemon alone: at once when the workspace is open, never under a seal or a
    // hold, and the last one handed is written when that ends.
    #[tokio::test]
    async fn the_related_record() {
        let s = scratch();
        let core = make(options(&s, Some(BASE)), &Arc::new(Fake::default()));
        let file = crate::commands::stack_engine::base::paths::state_dir(&s.root)
            .join(crate::commands::stack_engine::names::RELATED_FILE);
        let on_disk = || -> Option<Value> {
            serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()
        };
        let row = |label: &str, state: &str| json!({ "label": label, "state": state, "parentLabel": "base", "at": iso(now_ms()) });
        let states = |v: Option<Value>| {
            v.unwrap()["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["state"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            Value::Object(core.record_related(Some(&json!([row("a", "cloning")])))),
            json!({ "written": true })
        );
        assert_eq!(on_disk().unwrap()["kind"], json!("railway.related"));
        assert_eq!(states(on_disk()), vec!["cloning"]);
        assert!(!file.with_extension("json.tmp").exists());
        // The feed reads it.
        let labels = || -> Vec<String> {
            crate::commands::stack_engine::feed::related_of(&s.root)
                .unwrap_or_default()
                .iter()
                .map(|r| r.label.clone())
                .collect()
        };
        assert_eq!(labels(), vec!["a"]);
        core.set_lock(LockState::Sealed);
        let first = core.record_related(Some(&json!([row("a", "starting")])));
        assert_eq!(
            (first["written"].clone(), first["queued"].clone()),
            (json!(false), json!(true))
        );
        assert_eq!(
            first["until"],
            json!("the workspace is sealed: written when it is open again")
        );
        core.record_related(Some(&json!([row("a", "ready")])));
        assert_eq!(
            states(on_disk()),
            vec!["cloning"],
            "the disk is not written under the seal"
        );
        core.set_lock(LockState::Open);
        core.write_related_owed();
        assert_eq!(
            states(on_disk()),
            vec!["ready"],
            "the last one handed, at the unseal"
        );
        let bad = route(&core, "/related", json!({ "rows": "x" }))
            .await
            .unwrap();
        assert_eq!(
            (bad.status, body(&bad)["error"].clone()),
            (400, json!("rows: an array of at most 64 related machines"))
        );
        let many: Vec<Value> = (0..65).map(|at| row(&format!("f{at}"), "ready")).collect();
        assert!(
            core.record_related(Some(&json!(many)))["error"]
                .as_str()
                .unwrap()
                .contains("64")
        );
    }
}

/// Moved up from lifecycle/ready.rs: these build a whole `Ctx` or name an area above it.
mod from_ready {
    use super::*;
    use crate::commands::stack_engine::lifecycle::ready::tests::*;
    use crate::commands::stack_engine::lifecycle::ready::*;
    use crate::commands::stack_engine::lifecycle::testkit::*;
    use crate::commands::stack_engine::lifecycle::*;

    // `/rebind`: one call makes a clone ready and starts its services from the plan it holds.
    // The server reads `already`, `ok` and `rebindFailed`.
    #[tokio::test]
    async fn rebind_makes_a_clone_ready_in_one_call() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        sealed_base(&s, &fake).await;
        // Sent to the source by mistake: nothing changes there.
        let source = make(options(&s, Some(BASE)), &fake);
        let was = source.lock();
        let mistaken = route(&source, "/rebind", json!({})).await.unwrap();
        assert_eq!(
            (body(&mistaken)["already"].clone(), source.lock()),
            (json!(true), was)
        );
        fake.did.lock().unwrap().clear();
        let copy = make(options(&s, Some(COPY)), &fake);
        // A request that is not one (or domains with no plan to write them into) is refused and changes nothing.
        for bad in [
            json!({ "domains": { "web": "not a host!" } }),
            json!({ "domains": { "web": "web-x.up.railway.app" } }),
        ] {
            assert_eq!(
                route(&copy, "/rebind", bad.clone()).await.unwrap().status,
                400,
                "{bad}"
            );
        }
        assert_eq!(copy.lock(), LockState::Preparing);
        assert!(fake.did().is_empty());
        // A try that failed (the live fault: addresses into an empty plan): still preparing, so it can be asked
        // again, but /state says it failed and why, and startPhase is "failed", never "waiting".
        *fake.addresses_fail.lock().unwrap() =
            Some("addresses not written: services: is empty".into());
        let failed = route(&copy, "/rebind", json!({ "domains": {} }))
            .await
            .unwrap();
        assert_eq!(
            (failed.status, body(&failed)["lock"].clone()),
            (500, json!("preparing"))
        );
        let said = copy.state();
        let kept = &said["rebindFailed"];
        assert_eq!(kept["status"], json!(500));
        assert!(
            kept["reason"]
                .as_str()
                .unwrap()
                .ends_with("services: is empty"),
            "{kept}"
        );
        assert_eq!(
            crate::commands::stack_engine::state::start_phase(&said),
            "failed"
        );
        *fake.addresses_fail.lock().unwrap() = None;
        let made = route(&copy, "/rebind", json!({})).await.unwrap();
        let reply = body(&made);
        assert_eq!(
            (
                made.status,
                reply["ok"].clone(),
                reply["lock"].clone(),
                reply["started"]["ok"].clone()
            ),
            (200, json!(true), json!("open"), json!(true))
        );
        assert_eq!(reply["disk"]["checked"], json!(false));
        let now = copy.state();
        assert!(
            now.get("rebindFailed").is_none() && now.get("down").is_none(),
            "{now:?}"
        );
        assert_eq!(fake.did(), vec!["remove", "guard", "restart"]);
        assert_eq!(copy.manifest().data.unwrap().is, DataIs::Copy);
        let again = route(&copy, "/rebind", json!({})).await.unwrap();
        assert_eq!(
            (body(&again)["already"].clone(), body(&again)["ok"].clone()),
            (json!(true), json!(true))
        );
    }
}

/// Moved up from plan/snapshot.rs: these build a whole `Ctx` or name an area above it.
mod from_snapshot {
    use std::collections::BTreeMap;

    use super::*;
    use crate::commands::stack_engine::plan::Builder;
    use crate::commands::stack_engine::plan::Note;
    use crate::commands::stack_engine::plan::snapshot::tests::*;
    use crate::commands::stack_engine::plan::snapshot::*;

    /// A service that runs as root on Railway only because a run-as variable says so runs as root here, and its
    /// Compose service says it; without the variable the image's USER stands; redis keeps its recipe's "0:0"
    /// unless a variable says otherwise; a negative uid blocks the service.
    #[test]
    fn run_as_variables_reach_the_compose_user() {
        fn users(document: &Value) -> (BTreeMap<String, Option<String>>, Option<Vec<Note>>) {
            let derived = derive(document).unwrap();
            let shared = derived.plan.clone();
            let env = crate::commands::stack_engine::compose::RenderEnv {
                state_dir: "/state".into(),
                hold_port: None,
                feed_token: None,
                cpus: 2,
                every_interface: true,
            };
            let network = crate::commands::stack_engine::compose::container_network(
                &shared,
                &[],
                crate::commands::stack_engine::compose::isolated_dns(
                    crate::commands::stack_engine::stack::guard::blocked_here().as_ref(),
                ),
            );
            let rendered = crate::commands::stack_engine::compose::render(&shared, &env, &network);
            let mut out = BTreeMap::new();
            for service in &derived.plan.services {
                let compose =
                    serde_json::to_value(rendered.compose.services.get(&service.key).unwrap())
                        .unwrap();
                out.insert(
                    service.name.clone(),
                    compose
                        .get("user")
                        .and_then(|u| u.as_str())
                        .map(str::to_string),
                );
                // Its pre-deploy steps, by "<name> pre-deploy <n>".
                for (index, _) in service.pre_deploy.iter().enumerate() {
                    let key = crate::commands::stack_engine::plan::predeploy_step_key(
                        &service.key,
                        index,
                    );
                    let Some(step) = rendered.compose.services.get(&key) else {
                        continue;
                    };
                    out.insert(
                        format!("{} pre-deploy {}", service.name, index + 1),
                        serde_json::to_value(step)
                            .unwrap()
                            .get("user")
                            .and_then(|u| u.as_str())
                            .map(str::to_string),
                    );
                }
            }
            (out, derived.plan.blocked.clone())
        }
        let mut document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        document["snapshot"]["services"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "svc-files",
                "name": "files",
                "config": {
                    "source": { "image": "ghcr.io/acme/files:1" },
                    "deploy": { "startCommand": "files serve", "preDeployCommand": ["id -u", "files migrate"] },
                    "variables": { "RAILWAY_RUN_UID": { "value": "0" } },
                    "volumeMounts": { "vol-files": { "mountPath": "/srv/files" } }
                },
                "instance": {},
                "serviceDomains": [],
                "customDomains": [],
                "tcpProxies": [],
                "rendered": {},
                "sealed": []
            }));
        document["snapshot"]["volumes"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "vol-files",
                "name": "files-data",
                "instanceId": "44444444-4444-4444-8444-444444444444",
                "externalId": "rbsv_dddddddddddddddddddddddddddddddd",
                "mountPath": "/srv/files",
                "serviceId": "svc-files",
                "sizeMB": 500,
                "region": "us-west1",
                "state": "READY"
            }));
        document["options"]["slice"] = json!({ "only": ["files", "cache"] });
        fn named<'a>(d: &'a mut Value, name: &str) -> &'a mut Value {
            d["snapshot"]["services"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["name"] == name)
                .unwrap()
        }

        let (users_of, blocked) = users(&document);
        assert_eq!(users_of["files"].as_deref(), Some("0"));
        // Every pre-deploy container runs as the service does (seen live: production's printed uid=0).
        assert_eq!(users_of["files pre-deploy 1"].as_deref(), Some("0"));
        assert_eq!(users_of["files pre-deploy 2"].as_deref(), Some("0"));
        assert_eq!(users_of["cache"].as_deref(), Some("0:0"));
        assert!(blocked.is_none());
        let derived = derive(&document).unwrap();
        assert_eq!(
            derived.plan.service_by_name("files").unwrap().volumes[0].mount_path,
            "/srv/files"
        );

        // Without the variable: no user, the image's USER applies.
        named(&mut document, "files")["config"]["variables"] = json!({});
        let (users_of, _) = users(&document);
        assert_eq!(users_of["files"], None);
        assert_eq!(users_of["files pre-deploy 1"], None);
        assert_eq!(users_of["files pre-deploy 2"], None);
        assert_eq!(users_of["cache"].as_deref(), Some("0:0"));

        // RAILWAY_RUN_AS_ROOT present with any value runs as root.
        named(&mut document, "files")["config"]["variables"] =
            json!({ "RAILWAY_RUN_AS_ROOT": { "value": "false" } });
        assert_eq!(users(&document).0["files"].as_deref(), Some("0"));

        // Redis with RAILWAY_RUN_UID=999 runs as 999, not its recipe's 0:0.
        named(&mut document, "cache")["config"]["variables"]["RAILWAY_RUN_UID"] =
            json!({ "value": "999" });
        assert_eq!(users(&document).0["cache"].as_deref(), Some("999"));

        // A negative uid: production fails the deploy; the plan blocks the service.
        named(&mut document, "files")["config"]["variables"] =
            json!({ "RAILWAY_RUN_UID": { "value": "-5" } });
        let derived = derive(&document).unwrap();
        let blocked = derived.plan.blocked.clone().unwrap();
        assert_eq!(blocked[0].subject, "files");
        assert!(
            blocked[0]
                .message
                .starts_with("RAILWAY_RUN_UID is \"-5\", which is not a valid uid")
        );
        assert_eq!(
            crate::commands::stack_engine::plan::blocked_error(&derived.plan).unwrap(),
            "files: RAILWAY_RUN_UID is \"-5\", which is not a valid uid: Railway fails this service's deploy. Set it to a uid from 0 to 2147483647, or remove it."
        );

        // Sealed (withheld from the machine, no local value): the image's USER, said as a warning.
        named(&mut document, "files")["config"]["variables"] = json!({});
        named(&mut document, "files")["sealed"] = json!(["RAILWAY_RUN_UID"]);
        let derived = derive(&document).unwrap();
        assert_eq!(derived.plan.service_by_name("files").unwrap().user, None);
        assert!(
            derived.plan.warnings.iter().any(|w| w.subject == "files"
                && w.message.starts_with("RAILWAY_RUN_UID has no value here"))
        );
    }

    /// A plan's services rendered: each one's Compose definition as JSON, by service name.
    fn rendered_of(derived: &Derived) -> BTreeMap<String, Value> {
        use crate::commands::stack_engine::compose;
        let shared = derived.plan.clone();
        let env = compose::RenderEnv {
            state_dir: "/state".into(),
            hold_port: None,
            feed_token: None,
            cpus: 2,
            every_interface: true,
        };
        let network = compose::container_network(
            &shared,
            &[],
            compose::isolated_dns(
                crate::commands::stack_engine::stack::guard::blocked_here().as_ref(),
            ),
        );
        let rendered = compose::render(&shared, &env, &network);
        rendered
            .compose
            .services
            .iter()
            .map(|(key, service)| (key.to_string(), serde_json::to_value(service).unwrap()))
            .collect()
    }

    /// The start command runs as production runs it (startcommand.go `Argv`), for each kind of service a plan knows:
    /// a plain image and a Dockerfile build run its words with no shell (a variable stays as written, `&&` ends the
    /// command, and the plan says so); a Railpack build from the checkout keeps the start command baked into its
    /// image; a deployed image a Railpack build made keeps its own entrypoint and is handed the whole string; one a
    /// Dockerfile build made runs the words. A start command that does not split blocks the service.
    #[test]
    fn the_start_command_runs_as_production_runs_it() {
        let mut document: Value = serde_json::from_str(SNAPSHOTS[0].1).unwrap();
        document["snapshot"]["services"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": "svc-files",
                "name": "files",
                "config": {
                    "source": { "image": "ghcr.io/acme/files:1" },
                    "deploy": { "startCommand": "files serve --port $PORT && echo done" },
                },
                "instance": {},
                "serviceDomains": [],
                "customDomains": [],
                "tcpProxies": [],
                "rendered": {},
                "sealed": []
            }));
        document["options"]["slice"]["only"] = json!(["api", "files"]);
        let derived = derive(&document).unwrap();
        let rendered = rendered_of(&derived);
        // A plain image: the words, each kept from Compose's interpolation; nothing after `&&`.
        assert_eq!(
            rendered["files"]["entrypoint"],
            json!(["files", "serve", "--port", "$$PORT"])
        );
        assert!(rendered["files"].get("command").is_none());
        assert!(derived.plan.warnings.iter().any(|w| w.subject == "files"
            && w.message
                == "Railway runs only `files serve --port $PORT` of this start command: `&& echo done` is dropped. Railway runs it without a shell; wrap it in sh -c '...' to use one."));
        // A Railpack build from the checkout: the image's own entrypoint and command (railpack bakes the start in).
        let api = derived.plan.service_by_name("api").unwrap();
        assert_eq!(api.build.as_ref().unwrap().builder, Builder::Railpack);
        let api_key = api.key.clone();
        assert!(rendered[&api_key].get("entrypoint").is_none());
        assert!(rendered[&api_key].get("command").is_none());

        // A Dockerfile build from the checkout: the words.
        service_named(&mut document, "api")["config"]["build"] = json!({ "builder": "DOCKERFILE" });
        let derived = derive(&document).unwrap();
        let rendered = rendered_of(&derived);
        assert_eq!(
            rendered[&api_key]["entrypoint"],
            json!(["bun", "run", "src/index.ts"])
        );
        assert!(rendered[&api_key].get("command").is_none());

        // The deployed image run as is: built by Railpack (the service's builder), its entrypoint stays and the whole
        // string is its command; built from a Dockerfile, the words.
        let mut deployed: Value = serde_json::from_str(SNAPSHOTS[1].1).unwrap();
        let derived = derive(&deployed).unwrap();
        let api = derived.plan.service_by_name("api").unwrap();
        assert!(api.deployed.is_some() && api.build.is_none());
        let rendered = rendered_of(&derived);
        assert!(rendered[&api.key].get("entrypoint").is_none());
        assert_eq!(
            rendered[&api.key]["command"],
            json!(["bun run src/index.ts"])
        );
        service_named(&mut deployed, "api")["config"]["build"] = json!({ "builder": "DOCKERFILE" });
        let derived = derive(&deployed).unwrap();
        let api = derived.plan.service_by_name("api").unwrap();
        assert_eq!(
            rendered_of(&derived)[&api.key]["entrypoint"],
            json!(["bun", "run", "src/index.ts"])
        );

        // A start command that does not split: Railway fails the deploy; the plan blocks the service.
        service_named(&mut document, "files")["config"]["deploy"]["startCommand"] =
            json!("files serve \"--port");
        let derived = derive(&document).unwrap();
        let blocked = derived.plan.blocked.clone().unwrap();
        assert_eq!(blocked[0].subject, "files");
        assert!(
            blocked[0]
                .message
                .starts_with("the start command `files serve \"--port` does not split into words")
        );
    }
}

/// Moved up from stack/tests.rs: these build a whole `Ctx` or name an area above it.
mod from_stack_checks {
    use std::collections::HashMap;

    use super::*;
    use crate::commands::stack_engine::stack::tests::*;
    use crate::commands::stack_engine::stack::*;
    use crate::commands::stack_engine::up::JobState;

    /// Production's default restart policy (ON_FAILURE, podman `on-failure`) and NEVER leave an exit 0 alone and call the
    /// deployment a success: a service that prints a line and exits 0 has run to completion. It does not fail the
    /// bring-up (the wave, nor the verify step after it, which counted only running containers: a restart "no" service
    /// failed there too), and the feed says it completed. ALWAYS restarts an exit 0: not finished. A non-zero exit fails.
    #[tokio::test]
    async fn a_service_that_exits_0_has_finished_unless_its_policy_is_always() {
        let run = |restart: &'static str, code: i32, every: bool| async move {
            let state = tempfile::tempdir().unwrap();
            let context = tempfile::tempdir().unwrap();
            let mut plan = three(context.path());
            let mut seed = plan.service_by_key("cache").unwrap().clone();
            seed.key = "seed".into();
            seed.name = "seed".into();
            seed.kind = crate::commands::stack_engine::plan::ServiceKind::Image;
            seed.engine = None;
            seed.restart = restart.into();
            seed.healthcheck = None;
            seed.tcp.clear();
            seed.volumes.clear();
            seed.user = None;
            seed.private_domain = "seed.railway.internal".into();
            plan.services.push(seed);
            let mut exits = HashMap::from([("seed".to_string(), code)]);
            if every {
                for service in &plan.services {
                    exits.insert(service.key.clone(), code);
                }
            }
            let facts = crate::commands::stack_engine::publish::facts_of(&plan);
            let runs_once = facts.get("seed").map(|f| f.runs_once);
            let fake = Arc::new(Fake {
                exits,
                ..Fake::for_plan(&plan)
            });
            let stack = Arc::new(DockerStack::with(state.path(), fake.clone(), quick()));
            let job = bring_up_with(state.path(), stack, plan, None).await;
            (job, runs_once)
        };
        for restart in ["no", "on-failure", "on-failure:10"] {
            let (job, runs_once) = run(restart, 0, false).await;
            assert_eq!(job.state, JobState::Done, "{restart}: {job:?}");
            assert_eq!(
                job.services.get("seed").map(|s| s.phase),
                Some(crate::commands::stack_engine::up::Phase::Ready),
                "{restart}"
            );
            // The feed reads it as completed ("exited 0"), not stopped.
            assert_eq!(runs_once, Some(true), "{restart}");
            let (job, _) = run(restart, 1, false).await;
            assert_eq!(job.state, JobState::Failed, "{restart}: {job:?}");
            assert!(
                job.failure.unwrap().reason.contains("exited 1"),
                "{restart}"
            );
        }
        let (job, runs_once) = run("always", 0, false).await;
        assert_eq!(job.state, JobState::Failed, "always: {job:?}");
        assert_eq!(runs_once, Some(false));
        // Every service of the slice ran and finished: still not a failure.
        let (job, _) = run("on-failure", 0, true).await;
        assert_eq!(job.state, JobState::Done, "all finished: {job:?}");
    }

    /// A build's inputs are computed once per build, the record written with it: the record says the tree as it
    /// was when the build began. Found live: an edit made while the production image built was recorded as built, and the
    /// check's production copy reused that image ("already built, reused") without the edit. Build, edit a source file
    /// only, check again: the production image is due, built again, and its record is of the edited tree.
    #[tokio::test]
    async fn an_edit_made_while_an_image_builds_leaves_that_image_not_current_and_the_next_check_builds_it()
     {
        use crate::commands::stack_engine::checks::daemon::{
            image_is_current, production_due, production_service,
        };
        let case = BuildCase::new();
        let file = case.context().join("src/index.ts");
        let exec = Arc::new(EditedMidBuild {
            inner: StandIn::default(),
            file: file.clone(),
            edited: std::sync::atomic::AtomicBool::new(false),
        });
        let stack = DockerStack::with(case.state.path(), exec.clone(), quick());
        let service = case.service("bun run src/index.ts", &[]);
        let dev = vec![service.name.clone()];
        let first = stack
            .build(
                &production_service(&service),
                service.build.as_ref().unwrap(),
            )
            .await;
        assert!(first.ok);
        assert!(
            std::fs::read_to_string(&file).unwrap().contains("/digest"),
            "the edit landed during the build"
        );
        assert!(
            !image_is_current(case.state.path(), &service),
            "the image was built from the tree before the edit: its record must not call it current"
        );
        assert!(
            production_due(case.state.path(), &service, &dev),
            "the next check's production image is due"
        );
        // The next check builds it again, from the tree with the edit, and its record now says so.
        exec.inner.calls.lock().unwrap().clear();
        let again = stack
            .build(
                &production_service(&service),
                service.build.as_ref().unwrap(),
            )
            .await;
        assert!(again.ok);
        assert!(
            exec.inner
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("docker buildx build")),
            "built again, not reused: {:?}",
            exec.inner.calls.lock().unwrap()
        );
        assert!(image_is_current(case.state.path(), &service));
        assert!(
            !production_due(case.state.path(), &service, &dev),
            "a repeat check builds nothing"
        );
    }

    /// Found live, a check passed on an api image that did not hold the agent's edit. A dev service
    /// built; its source edited and its start changed (an entrypoint), so it is restamped on the old layers; then a check.
    /// The production image is due (the restamp keeps the old layers' fingerprint), is built (not reused) from the edited
    /// tree, and is then current; and a recorded image Docker no longer has is due again.
    #[tokio::test]
    async fn story_3_the_check_after_a_start_change_builds_the_production_image_of_the_edited_tree()
    {
        use crate::commands::stack_engine::checks::daemon::{
            image_is_current, production_due_now, production_service,
        };
        let case = BuildCase::new();
        let exec = Arc::new(StandIn::default());
        let stack = DockerStack::with(case.state.path(), exec.clone(), quick());
        let dev_service = |start: &str| {
            let mut service = case.service(start, &[]);
            service.dev = Some(crate::commands::stack_engine::types::DevSpec {
                command: None,
                reload: crate::commands::stack_engine::types::Reload::None,
                mount: "/app".into(),
                keep: vec![],
                install: None,
            });
            service
        };
        let image_here = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let run: crate::commands::stack_engine::docker::DockerRun = {
            let here = image_here.clone();
            Arc::new(move |args: Vec<String>| {
                let status = if args.first().map(String::as_str) == Some("image")
                    && !here.load(std::sync::atomic::Ordering::SeqCst)
                {
                    1
                } else {
                    0
                };
                Box::pin(async move {
                    crate::commands::stack_engine::docker::RunOut {
                        status,
                        stdout: String::new(),
                        stderr: String::new(),
                        error: None,
                    }
                })
                    as futures_util::future::BoxFuture<
                        'static,
                        crate::commands::stack_engine::docker::RunOut,
                    >
            })
        };
        // Built, then the source edited and the start changed: restamped on the old layers.
        let first = dev_service("bun run src/index.ts");
        assert!(stack.build(&first, first.build.as_ref().unwrap()).await.ok);
        let file = case.context().join("src/index.ts");
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str("\n// GET /api/users/:handle/digest\n");
        std::fs::write(&file, text).unwrap();
        let second = dev_service("bun run src/server.ts");
        exec.stdin.lock().unwrap().clear();
        assert!(
            stack
                .build(&second, second.build.as_ref().unwrap())
                .await
                .ok
        );
        assert_eq!(exec.stdin.lock().unwrap().len(), 1, "restamped, not built");
        let dev = vec![second.name.clone()];
        // The check: due, and built from the edited tree (not reused).
        assert!(production_due_now(&run, case.state.path(), &second, &dev).await);
        exec.calls.lock().unwrap().clear();
        let production = production_service(&second);
        assert!(
            stack
                .build(&production, second.build.as_ref().unwrap())
                .await
                .ok
        );
        assert!(
            exec.calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("docker buildx build")),
            "built, not reused: {:?}",
            exec.calls.lock().unwrap()
        );
        assert!(
            image_is_current(case.state.path(), &second),
            "of the edited tree"
        );
        assert!(!production_due_now(&run, case.state.path(), &second, &dev).await);
        // Its image gone from Docker (a tidying prune): due again, never pulled.
        image_here.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(production_due_now(&run, case.state.path(), &second, &dev).await);
    }

    /// On a dev-server service: built; a source edit the dev
    /// server takes by sync (its stack image is reused, no build); then a check. The check's production image is due, is
    /// built (never reused), and that build saw the edited source; its record is then of the edited tree, so the answer
    /// names an image no older than the newest source it was asked about.
    #[tokio::test]
    async fn a_check_after_a_synced_source_edit_builds_the_production_image_from_the_edited_source()
    {
        use crate::commands::stack_engine::checks::daemon::{
            image_is_current, production_due_now, production_service,
        };
        let case = BuildCase::new();
        let file = case.context().join("src/index.ts");
        let exec = Arc::new(SeenAtBuild {
            inner: StandIn::default(),
            file: file.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let stack = DockerStack::with(case.state.path(), exec.clone(), quick());
        let mut dev = case.service("bun run src/index.ts", &[]);
        dev.dev = Some(crate::commands::stack_engine::types::DevSpec {
            command: None,
            reload: crate::commands::stack_engine::types::Reload::None,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        let build = dev.build.clone().unwrap();
        assert!(stack.build(&dev, &build).await.ok);
        // The edit, taken by the dev server: the stack's image is reused, no build.
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str("\n// GET /api/users/:handle/digest (the edit)\n");
        std::fs::write(&file, &text).unwrap();
        let builds = exec.seen.lock().unwrap().len();
        assert!(stack.build(&dev, &build).await.ok);
        assert_eq!(
            exec.seen.lock().unwrap().len(),
            builds,
            "a synced edit builds nothing"
        );
        // The check.
        let run: crate::commands::stack_engine::docker::DockerRun =
            Arc::new(|_args: Vec<String>| {
                Box::pin(async { crate::commands::stack_engine::docker::RunOut::default() })
            });
        let names = vec![dev.name.clone()];
        assert!(
            production_due_now(&run, case.state.path(), &dev, &names).await,
            "due after the edit"
        );
        let built = stack.build(&production_service(&dev), &build).await;
        assert!(built.ok);
        let seen = exec.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), builds + 1, "built, not reused");
        assert!(
            seen.last().unwrap().contains("(the edit)"),
            "the build saw the edited source"
        );
        assert!(image_is_current(case.state.path(), &dev));
        assert!(!production_due_now(&run, case.state.path(), &dev, &names).await);
    }
}

/// Moved up from up.rs: these build a whole `Ctx` or name an area above it.
mod from_up {
    use super::*;
    use crate::commands::stack_engine::up::tests::*;
    use crate::commands::stack_engine::up::*;
    use crate::commands::stack_engine::{
        plan::{APPLIED_DOCUMENT_FILE, APPLIED_PLAN_FILE},
        types::BuildSpec,
    };

    #[tokio::test]
    async fn a_first_bring_up_guards_builds_once_starts_in_waves_and_writes_its_records() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let mut plan = demo();
        // web and api share one build (same source and settings, another tag): built once.
        let web = plan.service_by_name("web").unwrap().build.clone().unwrap();
        let api = plan.services.iter().position(|s| s.name == "api").unwrap();
        plan.services[api].build = Some(BuildSpec {
            tag: "local/sampleapp-api:latest".into(),
            ..web
        });
        let job = run(fake.clone(), dir.path(), plan.clone()).await;
        assert_eq!(job.state, JobState::Done, "{:?}", job.failure);
        let calls = fake.calls();
        let at = |prefix: &str| {
            calls
                .iter()
                .position(|c| c.starts_with(prefix))
                .unwrap_or_else(|| panic!("{prefix} in {calls:?}"))
        };
        assert!(
            at("guard") < at("build") && at("guard") < at("wave"),
            "W12: the guard before any build or start"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("build web") || c.starts_with("build api"))
                .count(),
            1,
            "{calls:?}"
        );
        assert!(
            at("wave data") < at("wave pre-deploy") && at("wave pre-deploy") < at("wave services")
        );
        assert!(at("cron heartbeat") > at("wave services"));
        assert!(
            job.services.iter().all(|(_, s)| s.phase == Phase::Ready),
            "{:?}",
            job.services
        );
        assert!(
            dir.path().join(APPLIED_PLAN_FILE).exists()
                && dir.path().join(APPLIED_DOCUMENT_FILE).exists()
        );
        // The state feed was begun with the plan and says how it ended (publish.rs).
        let feed: Value = serde_json::from_str(
            &std::fs::read_to_string(
                dir.path()
                    .join(crate::commands::stack_engine::names::PRIVATE_FILE),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (feed["phase"].clone(), feed["doc"]["slug"].clone()),
            (json!("up"), json!(plan.slug))
        );
        // A plan handed in with no modes (one made from the Railway file): the feed at "up" says each service's mode
        // as the bring-up decided it, as it did while starting, a cron service's schedule beside it.
        let modes: Vec<(String, Value)> = feed["doc"]["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["key"].as_str().unwrap().to_string(), s["mode"].clone()))
            .collect();
        assert!(
            plan.services.iter().all(|s| s.mode.is_none())
                && modes.len() == plan.services.len()
                && modes.iter().all(|(_, mode)| mode.is_string()),
            "{modes:?}"
        );
        let heartbeat = feed["doc"]["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "heartbeat")
            .unwrap();
        assert_eq!(heartbeat["cron"], json!("*/5 * * * *"));
        // At the end of the up the phase is recorded and no document is rendered from an empty listing (found live: one
        // read "stopped", "Nothing running", between "starting" and "ready"); the refresher renders it. The last
        // document here is the start's, and nothing in it is stopped.
        let rendered: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(super::super::feed::FULL_FEED_FILE)).unwrap(),
        )
        .unwrap();
        assert_ne!(rendered["overall"], json!("stopped"), "{rendered}");
        assert!(
            rendered["services"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["state"] != json!("stopped")),
            "{rendered}"
        );
        assert!(fake.applied.lock().unwrap().is_some());
        let events = std::fs::read_to_string(dir.path().join(EVENTS_FILE)).unwrap();
        let first: Value = serde_json::from_str(events.lines().next().unwrap()).unwrap();
        assert_eq!(
            (
                first["v"].as_u64(),
                first["stage"].as_str(),
                first["seq"].as_u64()
            ),
            (Some(1), Some("up-start"), Some(1))
        );
        assert!(events.lines().last().unwrap().contains("\"up-end\""));
        let on_disk: BringUpJob =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(JOB_FILE)).unwrap())
                .unwrap();
        assert_eq!(on_disk.state, JobState::Done);
    }
}

// With a machine id, the machine's files go under `<project>/.railway/local/machine`: a `.railway/local` that is a link
// (a repository could carry one) refuses the start, and otherwise `.railway/local` is kept out of git.
#[test]
fn the_machine_files_never_follow_a_link_and_stay_out_of_git() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("app");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(project.join(".railway")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, project.join(".railway/local")).unwrap();
    let refused = machine_dir_is_the_users(&project).unwrap_err();
    assert!(format!("{refused:#}").contains("is a link"), "{refused:#}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    std::fs::remove_file(project.join(".railway/local")).unwrap();
    machine_dir_is_the_users(&project).unwrap();
    assert_eq!(
        std::fs::read_to_string(project.join(".railway/local/.gitignore")).unwrap(),
        "*\n"
    );
    assert!(project.join(".railway/local/machine").is_dir());
}

// `railway stack down` with no engine running finds this workspace's containers by the directory of their Compose
// file (its own state directory), not by a project name two checkouts could share; and it keeps Docker's settings.
// A state directory reached through a link has two paths, and Compose may have labelled its containers with either:
// each is asked in its own `docker ps` (Docker requires every label filter of one call to match), and no other.
#[test]
fn down_without_an_engine_finds_only_this_workspaces_containers() {
    let label = |dir: &Path| {
        vec![
            "--filter".to_string(),
            format!(
                "label=com.docker.compose.project.working_dir={}",
                dir.display()
            ),
        ]
    };
    let plain = Path::new("/state/app-1a2b");
    assert_eq!(workspace_filters(plain), [label(plain)]);

    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir_all(real.join("app-1a2b")).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
    let given = dir.path().join("link").join("app-1a2b");
    let resolved = given.canonicalize().unwrap();
    assert_ne!(given, resolved, "the state directory has two paths");
    assert_eq!(
        workspace_filters(&given),
        [label(&given), label(&resolved)],
        "one `docker ps` per path, each with a single working-directory filter"
    );
    let given = [
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_CONFIG",
        "RAILWAY_TOKEN",
    ]
    .map(|name| (name.into(), "x".into()));
    let kept: Vec<String> = base::launch::kept_env(given, DOCKER_EXTRA, false)
        .into_iter()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    assert_eq!(kept, ["DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG"]);
}

// `railway stack down` never acts behind an engine that holds the workspace: it names the engine and how to stop it,
// and asks Docker nothing.
#[test]
fn down_without_an_engine_never_acts_behind_one_that_holds_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let _held = crate::commands::stack_engine::lifecycle::identity::hold_workspace(dir.path())
        .unwrap()
        .unwrap();
    let me = std::process::id();
    let refused = stop_left_containers(dir.path()).unwrap_err();
    assert!(refused.contains(&format!("process id {me}")), "{refused}");
    assert!(refused.contains(&format!("kill {me}")), "{refused}");
}

// An engine's start takes the workspace's lock and keeps it: while it holds it, no other process can take it.
#[tokio::test]
async fn an_engine_start_takes_the_workspace_lock() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let paths = Paths::for_project(&project).unwrap();
    let ctx = Ctx::new_as(paths, None);
    let me = crate::commands::stack_engine::lifecycle::identity::Identity {
        pid: i64::from(ctx.pid),
        stamp: ctx.stamp.clone(),
        machine_id: String::new(),
        started_at: ctx.started_at.clone(),
    };
    start::take_workspace(&ctx, &me).await.unwrap();
    assert!(ctx.workspace_hold.lock_anyway().is_some());
    assert!(
        crate::commands::stack_engine::lifecycle::identity::hold_workspace(&ctx.paths.state)
            .unwrap()
            .is_none(),
        "the lock is held"
    );
    assert_eq!(
        crate::commands::stack_engine::lifecycle::identity::workspace_holder(&ctx.paths.state),
        Some(i64::from(ctx.pid))
    );
    start::stop(&ctx).await;
    assert!(
        crate::commands::stack_engine::lifecycle::identity::hold_workspace(&ctx.paths.state)
            .unwrap()
            .is_some(),
        "let go at the stop"
    );
}
