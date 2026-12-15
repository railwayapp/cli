//! Tests of `checks.rs`. Docker is a fake; the probes talk to listeners on 127.0.0.1; git runs in temporary
//! repositories.

use super::*;
use crate::commands::stack_engine::git::{GitAsk, git_facts, git_in};
use crate::commands::stack_engine::stack::guard::guard_read;
use std::sync::Arc;

// ---- apply mode ---------------------------------------------------------------------------------------------

#[test]
fn container_rows_parse() {
    let line = r#"{"ID":"abc","Names":"app-api-1","State":"exited","Status":"Exited (3) 2 seconds ago","Labels":"com.docker.compose.service=api,dev.railway.local.root=/work/app"}"#;
    let healthy = r#"{"ID":"def","Names":"app-db-1","State":"running","Status":"Up 3 seconds (health: starting)","Labels":"com.docker.compose.service=db"}"#;
    let rows = container_rows(&format!("{line}\nnot json\n{healthy}\n"));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (
            rows[0].service.as_str(),
            rows[0].exit_code,
            rows[0].root.as_str()
        ),
        ("api", 3, "/work/app")
    );
    assert_eq!(rows[1].health, "starting");
}

// ---- the production set, against a fake Docker --------------------------------------------------------------

const SLUG: &str = "sampleapp";
const STORAGE_KEY: &str = "railway-storage";

#[derive(Default)]
struct World {
    asked: Vec<String>,
    files: BTreeMap<String, String>,
    containers: BTreeMap<String, Vec<Container>>,
    attached: Vec<String>,
    network: bool,
    now: u64,
    /// `docker ps` fails (Docker's list cannot be read).
    unlisted: bool,
}

#[derive(Default, Clone)]
struct Options {
    fail_on: Option<&'static str>,
    exits: Option<&'static str>,
    no_store: Option<&'static str>,
    unhealthy: Option<&'static str>,
    abort_on: Option<&'static str>,
    /// The set's own files cannot be written.
    unwritable: bool,
}

struct Fake {
    world: Mutex<World>,
    options: Options,
    abort: Arc<AtomicBool>,
}

fn row(id: &str, service: &str, name: &str, state: &str, health: &str) -> Container {
    Container {
        id: id.into(),
        service: service.into(),
        name: name.into(),
        state: state.into(),
        health: health.into(),
        exit_code: 0,
        root: "/work/sampleapp".into(),
        config_hash: None,
    }
}

/// The demo plan, as the parts the set needs: web, api (2 replicas, a pre-deploy step),
/// worker (a consumer with a volume), hello, a scheduled heartbeat, and the stores db, cache and the bucket.
fn demo_plan(without_db: bool) -> BesidePlan {
    let s = |key: &str, kind: &str, replicas: u32, cron: bool, volumes: &[&str]| BesideService {
        key: key.into(),
        name: key.into(),
        store: kind == "database",
        replicas,
        cron,
        volumes: volumes.iter().map(|v| v.to_string()).collect(),
    };
    let mut services = vec![
        s("web", "service", 1, false, &[]),
        s("api", "service", 2, false, &[]),
        s("worker", "service", 1, false, &["worker-journal"]),
        s("hello", "service", 1, false, &[]),
        s("heartbeat", "service", 1, true, &[]),
    ];
    if !without_db {
        services.push(s("db", "database", 1, false, &["db-data"]));
    }
    services.push(s("cache", "database", 1, false, &["cache-data"]));
    BesidePlan {
        slug: SLUG.into(),
        services,
    }
}

/// What compose.rs's `render_beside` gives for that plan (hand-written here; compose.rs owns the rendering).
fn demo_rendered(plan: &BesidePlan, api_image: &str) -> BesideRendered {
    let has_db = plan.services.iter().any(|s| s.key == "db");
    let mut services = json!({
        "web": { "image": "local/sampleapp-web" , "healthcheck": { "test": ["CMD", "true"] } },
        "api": { "image": api_image, "deploy": { "replicas": 2 } },
        "api-predeploy": { "image": api_image, "entrypoint": ["sh", "-c", "bun run src/migrate.ts"] },
        "worker": { "image": "local/sampleapp-worker" },
        "hello": { "image": "local/sampleapp-hello" },
        "heartbeat": { "image": "local/sampleapp-heartbeat", "profiles": ["cron"] },
        "railway-router": { "image": "caddy" },
    });
    services["api"]["image"] = json!(api_image);
    let mut stores = vec![];
    if has_db {
        stores.push(BesideStore {
            key: "db".into(),
            name: "db".into(),
            aliases: vec!["db.railway.internal".into(), "db".into()],
        });
    }
    stores.push(BesideStore {
        key: "cache".into(),
        name: "cache".into(),
        aliases: vec!["cache.railway.internal".into(), "cache".into()],
    });
    stores.push(BesideStore {
        key: STORAGE_KEY.into(),
        name: "uploads".into(),
        aliases: vec!["storage.railway.internal".into(), STORAGE_KEY.into()],
    });
    let compose = json!({ "name": format!("{SLUG}-v"), "services": services });
    BesideRendered {
        compose_text: format!("{}\n", serde_json::to_string_pretty(&compose).unwrap()),
        compose,
        caddyfile: "web.sampleapp.localhost {\n}\n".into(),
        long_running: ["web", "api", "worker", "hello", ROUTER_KEY]
            .map(String::from)
            .to_vec(),
        one_shot: vec!["api-predeploy".into()],
        cron: vec!["heartbeat".into()],
        stores,
        consumers: vec!["worker".into()],
        listens: vec![80],
        network: format!("{SLUG}-v_default"),
    }
}

fn fake(plan: &BesidePlan, options: Options) -> Fake {
    let project = beside_project(&plan.slug);
    let mut world = World {
        now: 1_000_000,
        ..World::default()
    };
    let mut dev: Vec<Container> = plan
        .services
        .iter()
        .filter(|s| s.store && Some(s.key.as_str()) != options.no_store)
        .map(|s| {
            row(
                &format!("dev-{}", s.key),
                &s.key,
                &format!("{SLUG}-{}-1", s.key),
                "running",
                "healthy",
            )
        })
        .collect();
    dev.push(row(
        "dev-storage",
        STORAGE_KEY,
        &format!("{SLUG}-{STORAGE_KEY}-1"),
        "running",
        "",
    ));
    dev.push(row(
        "dev-api",
        "api",
        &format!("{SLUG}-api-1"),
        "running",
        "",
    ));
    world.containers.insert(plan.slug.clone(), dev);
    world.containers.insert(project, vec![]);
    Fake {
        world: Mutex::new(world),
        options,
        abort: Arc::new(AtomicBool::new(false)),
    }
}

impl Fake {
    fn said(&self, world: &mut World, text: String) -> bool {
        if self.options.abort_on.is_some_and(|on| text.starts_with(on)) {
            self.abort.store(true, Ordering::SeqCst);
        }
        let failed = self.options.fail_on.is_some_and(|on| text.contains(on));
        world.asked.push(text);
        failed
    }
    fn asked(&self) -> Vec<String> {
        self.world.lock().unwrap().asked.clone()
    }
    fn project_rows(&self) -> Vec<Container> {
        self.world.lock().unwrap().containers[&beside_project(SLUG)].clone()
    }
}

impl BesideDeps for Fake {
    fn run<'a>(&'a self, args: Vec<String>) -> Fut<'a, DockerRan> {
        Box::pin(async move {
            let project = beside_project(SLUG);
            let mut w = self.world.lock().unwrap();
            let answer = |status: i32, stdout: &str, stderr: &str| DockerRan {
                status,
                stdout: stdout.into(),
                stderr: stderr.into(),
            };
            if self.said(&mut w, format!("docker {}", args.join(" "))) {
                return answer(1, "", "it failed");
            }
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let last = args.last().cloned().unwrap_or_default();
            match a.as_slice() {
                ["ps", ..] => answer(
                    0,
                    &w.containers[&project]
                        .iter()
                        .map(|c| c.id.clone())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    "",
                ),
                ["rm", ..] => {
                    let gone: Vec<String> = args.clone();
                    w.containers
                        .get_mut(&project)
                        .unwrap()
                        .retain(|c| !gone.contains(&c.id));
                    answer(0, "", "")
                }
                ["network", "inspect", ..] => {
                    if w.network {
                        answer(0, &format!("{} ", w.attached.join(" ")), "")
                    } else {
                        answer(1, "", "no such network")
                    }
                }
                ["network", "connect", ..] => {
                    if w.attached.contains(&last) {
                        answer(1, "", "endpoint with name x already exists in network")
                    } else {
                        w.attached.push(last);
                        answer(0, "", "")
                    }
                }
                ["network", "disconnect", ..] => {
                    w.attached.retain(|c| *c != last);
                    answer(0, "", "")
                }
                ["network", "rm", ..] => {
                    if w.attached.is_empty() {
                        w.network = false;
                        answer(0, "", "")
                    } else {
                        answer(1, "", "Resource is still in use")
                    }
                }
                ["volume", "ls", ..] => answer(0, &format!("{project}_worker-journal\n"), ""),
                ["port", ..] => answer(0, "80/tcp -> 127.0.0.1:32801\n", ""),
                _ => answer(0, "", ""),
            }
        })
    }
    fn compose<'a>(&'a self, args: Vec<String>) -> Fut<'a, ComposeRan> {
        Box::pin(async move {
            let project = beside_project(SLUG);
            let mut w = self.world.lock().unwrap();
            if self.said(&mut w, format!("compose {}", args.join(" "))) {
                return ComposeRan {
                    status: 1,
                    output: "line one\nit failed".into(),
                };
            }
            let rendered: Value = serde_json::from_str(&w.files["compose.json"]).unwrap();
            let services = rendered["services"].as_object().unwrap().clone();
            if args[0] == "create" {
                w.network = true;
                let mut made = vec![];
                for (key, service) in &services {
                    let replicas = service["deploy"]["replicas"].as_u64().unwrap_or(1);
                    for index in 1..=replicas {
                        made.push(row(
                            &format!("v-{key}-{index}"),
                            key,
                            &format!("{project}-{key}-{index}"),
                            "created",
                            "",
                        ));
                    }
                }
                w.containers.insert(project.clone(), made);
            }
            if args[0] == "up" && args.iter().any(|a| a == "--exit-code-from") {
                let key = args.last().unwrap().clone();
                for each in w
                    .containers
                    .get_mut(&project)
                    .unwrap()
                    .iter_mut()
                    .filter(|c| c.service == key)
                {
                    each.state = "exited".into();
                }
            }
            if args[0] == "up" && args.iter().any(|a| a == "-d") {
                let exits = self.options.exits;
                for each in w
                    .containers
                    .get_mut(&project)
                    .unwrap()
                    .iter_mut()
                    .filter(|c| args.contains(&c.service))
                {
                    if Some(each.service.as_str()) == exits {
                        each.state = "exited".into();
                        each.exit_code = 3;
                    } else {
                        each.state = "running".into();
                        each.health = if services[&each.service].get("healthcheck").is_some() {
                            "starting".into()
                        } else {
                            String::new()
                        };
                    }
                }
            }
            ComposeRan {
                status: 0,
                output: String::new(),
            }
        })
    }
    fn rows<'a>(&'a self, project: &'a str) -> Fut<'a, Option<Vec<Container>>> {
        Box::pin(async move {
            let world = self.world.lock().unwrap();
            (!world.unlisted).then(|| world.containers.get(project).cloned().unwrap_or_default())
        })
    }
    fn write(&self, path: &str, text: &str) -> std::io::Result<()> {
        if self.options.unwritable {
            return Err(std::io::Error::other("read-only"));
        }
        self.world
            .lock()
            .unwrap()
            .files
            .insert(path.into(), text.into());
        Ok(())
    }
    fn read(&self, path: &str) -> Option<String> {
        self.world.lock().unwrap().files.get(path).cloned()
    }
    fn own_check<'a>(&'a self, name: &'a str) -> Fut<'a, bool> {
        Box::pin(async move {
            self.world
                .lock()
                .unwrap()
                .asked
                .push(format!("own check {name}"));
            !self
                .options
                .unhealthy
                .is_some_and(|u| name.contains(&format!("-{u}-")))
        })
    }
    fn last_lines<'a>(&'a self, name: &'a str) -> Fut<'a, Vec<String>> {
        Box::pin(async move { vec![format!("last line of {name}")] })
    }
    fn now(&self) -> u64 {
        self.world.lock().unwrap().now
    }
    fn sleep<'a>(&'a self, ms: u64) -> Fut<'a, ()> {
        Box::pin(async move {
            self.world.lock().unwrap().now += ms;
        })
    }
}

fn index_of(asked: &[String], start: &str) -> Option<usize> {
    asked.iter().position(|a| a.starts_with(start))
}

/// Where the first call of `tool` ("compose", "docker network") that carries `word` is.
fn first(asked: &[String], tool: &str, word: &str) -> Option<usize> {
    asked
        .iter()
        .position(|a| a.starts_with(tool) && a.split(' ').any(|w| w == word))
}

/// "beside: up writes the set's own files, creates, joins each store under its private names,
/// runs the pre-deploy step, starts and waits healthy; nothing of the dev project is stopped"
#[tokio::test]
async fn beside_up_in_order_and_says_what_it_is() {
    let plan = demo_plan(false);
    let rendered = demo_rendered(&plan, "local/sampleapp-api");
    let docker = fake(&plan, Options::default());
    let up = beside_up(&plan, &rendered, &docker, BesideUpOptions::default()).await;
    assert!(up.ok, "{:?}", up.lines);
    let files = docker.world.lock().unwrap().files.clone();
    assert_eq!(
        serde_json::from_str::<Value>(&files["compose.json"]).unwrap()["name"],
        format!("{SLUG}-v")
    );
    assert!(files["router/Caddyfile"].contains("web.sampleapp.localhost"));
    let asked = docker.asked();
    // Created, the stores joined, the pre-deploy step run, then the services started.
    let order = [
        ("compose", "create"),
        ("docker network", "connect"),
        ("compose", "--exit-code-from"),
        ("compose", "-d"),
    ]
    .map(|(tool, word)| first(&asked, tool, word));
    assert!(
        order.iter().all(Option::is_some) && order.is_sorted(),
        "{asked:#?}"
    );
    for (id, name) in [
        ("dev-db", "db.railway.internal"),
        ("dev-storage", "storage.railway.internal"),
    ] {
        assert!(
            asked.iter().any(|a| a.starts_with("docker network connect")
                && a.contains(&format!("--alias {name} "))
                && a.ends_with(id)),
            "{id} joins under {name}: {asked:#?}"
        );
    }
    let started: Vec<&str> = asked[order[3].unwrap()].split(' ').collect();
    for service in ["web", "api", "worker", "hello", ROUTER_KEY, "api=2"] {
        assert!(started.contains(&service), "{started:?}");
    }
    assert!(
        !started.contains(&"heartbeat"),
        "a job on a schedule is not started"
    );
    assert_eq!(
        up.stores.keys().cloned().collect::<Vec<_>>(),
        vec!["cache", "db", "uploads"]
    );
    assert_eq!(
        up.stores["db"],
        StoreRow {
            id: "dev-db".into(),
            container: format!("{SLUG}-db-1")
        }
    );
    assert_eq!(up.ports, BTreeMap::from([(80, 32801)]));
    assert_eq!(up.cron, vec!["heartbeat"]);
    assert_eq!(
        up.consumers.keys().cloned().collect::<Vec<_>>(),
        vec!["worker"]
    );
    assert_eq!(
        up.fresh_volumes,
        BTreeMap::from([(
            "worker".to_string(),
            vec![format!("{SLUG}-v_worker-journal")]
        )])
    );
    assert_eq!(up.containers.len(), docker.project_rows().len());
    for a in &asked {
        if a.contains("dev-") {
            assert!(a.starts_with("docker network connect "), "{a}");
        }
    }
    assert!(
        docker.world.lock().unwrap().containers[SLUG]
            .iter()
            .all(|r| r.state == "running")
    );
    // The pre-deploy step runs once per image and command: held on the same, run again on another.
    let migrations = || {
        docker
            .asked()
            .iter()
            .filter(|a| a.contains("--exit-code-from"))
            .count()
    };
    assert_eq!(migrations(), 1);
    let again = beside_up(&plan, &rendered, &docker, BesideUpOptions::default()).await;
    assert!(
        again.ok && again.pre_deploy["api"].starts_with("held"),
        "{:?}",
        again.pre_deploy
    );
    assert_eq!(migrations(), 1);
    let next = demo_rendered(&plan, "local/sampleapp-api:next");
    let other = beside_up(&plan, &next, &docker, BesideUpOptions::default()).await;
    assert_eq!((other.ok, migrations()), (true, 2));
}

/// "beside: a store that is not running, a pre-deploy step that fails, a service that exits:
/// each is the failure, with its service and its lines"
#[tokio::test]
async fn beside_up_failures_name_service_and_lines() {
    let plan = demo_plan(false);
    let rendered = demo_rendered(&plan, "local/sampleapp-api");
    // (what goes wrong, the service to blame, a line of its own output the person is shown)
    let cases = [
        (
            Options {
                no_store: Some("db"),
                ..Options::default()
            },
            "db",
            None,
        ),
        (
            Options {
                fail_on: Some("--exit-code-from"),
                ..Options::default()
            },
            "api",
            Some("it failed".to_string()),
        ),
        (
            Options {
                exits: Some("web"),
                ..Options::default()
            },
            "web",
            Some(format!("last line of {SLUG}-v-web-1")),
        ),
    ];
    for (options, service, output) in cases {
        let docker = fake(&plan, options);
        let up = beside_up(&plan, &rendered, &docker, BesideUpOptions::default()).await;
        let lines = up.lines.clone().unwrap_or_default();
        assert_eq!((up.ok, up.service.as_deref()), (false, Some(service)));
        assert!(
            lines.first().is_some_and(|l| l.contains(service)),
            "{lines:?}"
        );
        assert!(output.is_none_or(|o| lines.contains(&o)), "{lines:?}");
        if service == "api" {
            let started = first(&docker.asked(), "compose", "-d");
            assert_eq!(started, None, "nothing was started after it");
            assert!(
                docker.read("predeploy.json").is_none(),
                "a step that failed is not recorded as run"
            );
        }
    }
}

/// The set's own files that cannot be written fail its start before anything is created: Compose would otherwise
/// run whatever file an earlier start left there.
#[tokio::test]
async fn files_that_cannot_be_written_start_no_set() {
    let plan = demo_plan(false);
    let docker = fake(
        &plan,
        Options {
            unwritable: true,
            ..Options::default()
        },
    );
    let up = beside_up(
        &plan,
        &demo_rendered(&plan, "x"),
        &docker,
        BesideUpOptions::default(),
    )
    .await;
    assert!(!up.ok);
    assert_eq!(first(&docker.asked(), "compose", "create"), None);
}

/// "beside: a store that is off in this slice is not a store of the set: the set comes up
/// without it, as the dev project did, and nothing is called lost"
#[tokio::test]
async fn beside_up_without_a_store_off_in_the_slice() {
    let plan = demo_plan(true);
    let rendered = demo_rendered(&plan, "local/sampleapp-api");
    assert!(!rendered.stores.iter().any(|s| s.key == "db"));
    let docker = fake(&plan, Options::default());
    let up = beside_up(&plan, &rendered, &docker, BesideUpOptions::default()).await;
    assert_eq!(
        (up.ok, up.lines.clone(), up.stores.contains_key("db")),
        (true, None, false)
    );
    assert!(
        !docker
            .asked()
            .iter()
            .any(|a| a.contains("lost") || a.contains("no store to share"))
    );
}

/// "beside: a service that does not come up healthy in time is said as that, and the set is
/// left up and described so that the rest of it can be checked"
#[tokio::test]
async fn beside_up_not_healthy_in_time_leaves_the_set_described() {
    let plan = demo_plan(true);
    let docker = fake(
        &plan,
        Options {
            unhealthy: Some("web"),
            ..Options::default()
        },
    );
    let up = beside_up(
        &plan,
        &demo_rendered(&plan, "x"),
        &docker,
        BesideUpOptions {
            start_ms: Some(3000),
            ..BesideUpOptions::default()
        },
    )
    .await;
    assert_eq!(
        (
            up.ok,
            up.not_healthy.as_deref(),
            up.service.as_deref(),
            up.superseded
        ),
        (false, Some("web"), Some("web"), None)
    );
    let said = &up.lines.as_ref().unwrap()[0];
    assert!(said.contains("web"), "{said}");
    assert!(
        !docker.asked().iter().any(|a| a.starts_with("docker rm")),
        "nothing of the set was removed"
    );
    assert!(!up.containers.is_empty() && up.containers.len() == docker.project_rows().len());
    assert_eq!(up.ports, BTreeMap::from([(80, 32801)]));
}

/// "beside: a newer edit while the set is being started takes it down and answers superseded"
#[tokio::test]
async fn beside_up_superseded_by_a_newer_edit() {
    let plan = demo_plan(false);
    let docker = fake(
        &plan,
        Options {
            abort_on: Some("compose create"),
            ..Options::default()
        },
    );
    let abort = docker.abort.clone();
    let up = beside_up(
        &plan,
        &demo_rendered(&plan, "x"),
        &docker,
        BesideUpOptions {
            signal: Some(&abort),
            ..BesideUpOptions::default()
        },
    )
    .await;
    assert_eq!((up.ok, up.superseded), (false, Some(true)));
    assert!(
        !docker
            .asked()
            .iter()
            .any(|a| a.starts_with("docker network connect")),
        "nothing was joined after the edit"
    );
    assert!(docker.project_rows().is_empty());
}

/// "beside: down removes the set's containers, takes the stores off its network, then removes
/// the network and its volumes; found by label and name, never touching a dev container"
#[tokio::test]
async fn beside_down_order_and_scope() {
    let plan = demo_plan(false);
    let docker = fake(&plan, Options::default());
    beside_up(
        &plan,
        &demo_rendered(&plan, "x"),
        &docker,
        BesideUpOptions::default(),
    )
    .await;
    docker.world.lock().unwrap().asked.clear();
    let down = beside_down(SLUG, &docker).await;
    assert!(down.ok && down.removed > 0);
    let asked = docker.asked();
    assert!(
        asked[0].starts_with("docker ps")
            && asked[0].contains(&format!("label=com.docker.compose.project={SLUG}-v")),
        "the set is found by its own project's label: {}",
        asked[0]
    );
    let at = |s: &str| index_of(&asked, s).unwrap();
    assert!(
        at("docker rm") < at("docker network disconnect")
            && at("docker network disconnect") < at("docker network rm")
            && at("docker network rm") < at("docker volume rm")
    );
    let network = format!("{SLUG}-v_default");
    let mut off: Vec<&str> = asked
        .iter()
        .filter(|a| a.starts_with("docker network disconnect") && a.contains(&network))
        .filter_map(|a| a.rsplit(' ').next())
        .collect();
    off.sort();
    assert_eq!(off, ["dev-cache", "dev-db", "dev-storage"]);
    let last = asked.last().unwrap();
    assert!(
        last.starts_with("docker volume rm")
            && last.ends_with(&format!(" {SLUG}-v_worker-journal")),
        "{last}"
    );
    assert!(!asked.iter().any(
        |a| (a.starts_with("docker rm") || a.starts_with("docker stop")) && a.contains("dev-")
    ));
    assert_eq!(docker.world.lock().unwrap().containers[SLUG].len(), 4);
}

/// A `docker ps` that fails is not known, never "the stores are gone" (read as an empty list, it would say the
/// production set lost a store): joining says so, and so does the check's listing.
#[tokio::test]
async fn a_failed_listing_is_not_known_never_a_lost_store() {
    let plan = demo_plan(false);
    let rendered = demo_rendered(&plan, "x");
    let docker = fake(&plan, Options::default());
    let up = beside_up(&plan, &rendered, &docker, BesideUpOptions::default()).await;
    assert!(up.ok);
    docker.world.lock().unwrap().unlisted = true;
    match join_stores(SLUG, &rendered.stores, &up.network, &docker).await {
        Joined::NotKnown { lines } => {
            assert!(
                lines[0].contains("Docker's container list could not be read"),
                "{lines:?}"
            );
            assert!(!lines[0].contains("lost"), "{lines:?}");
        }
        other => panic!(
            "not said as not known: {}",
            matches!(other, Joined::Ok { .. })
        ),
    }
    let checked = beside_check_on(SLUG, &up, &docker).await;
    assert_eq!(
        checked.err().map(|e| e.to_string()).as_deref(),
        Some(
            "the containers to check could not be listed: Docker's container list could not be read"
        )
    );
    let (_, left) = end_consumers(&up, &docker).await;
    assert_eq!(
        left, None,
        "a set's containers not known are not an empty set"
    );
}

// ---- the verified record -----------------------------------------------------------------------------------

fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("work");
    let state = tmp.path().canonicalize().unwrap().join("state");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let g = |args: &[&str]| {
        assert!(
            git_in(&root, args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .run()
                .ok
        )
    };
    g(&["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    g(&["add", "-A"]);
    g(&["commit", "-q", "-m", "one"]);
    (tmp, root, state)
}

fn answer(value: Value) -> CheckAnswer {
    serde_json::from_value(value).unwrap()
}

/// The file's fields (contract 2.11) and the "no commit, no record" rule; a record that cannot be written is
/// removed and said (`checkRecordLost`).
#[test]
fn verified_file_shape_and_lost() {
    let (_t, root, state) = repo();
    let store = VerifiedStore::new(&state, "machine");
    std::fs::write(root.join("b.txt"), "uncommitted\n").unwrap();
    let facts = git_facts(&root, None, &GitAsk::default());
    store.record_check(
        &facts,
        7,
        &answer(json!({ "passed": 2, "failed": 0 })),
        true,
        Some(vec!["c".into()]),
        BTreeMap::new(),
        None,
        "2026-12-08T00:00:00.000Z".into(),
    );
    // A copied disk carries this file to another engine: it reads the fields, not the bytes.
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(store.file()).unwrap()).unwrap();
    let fields = json!({ "machineId": "machine", "generation": 7, "head": &facts.head, "tree": &facts.tree, "clean": false,
        "uncommitted": ["b.txt"], "at": "2026-12-08T00:00:00.000Z" });
    for (key, value) in fields.as_object().unwrap() {
        assert_eq!(&record[key], value, "{key}");
    }
    assert!(!record["check"].is_null());
    // No commit to name: no record.
    store.record_check(
        &GitFacts::default(),
        8,
        &answer(json!({ "passed": 0, "failed": 0 })),
        true,
        None,
        BTreeMap::new(),
        None,
        String::new(),
    );
    assert!(!store.file().exists());
    // Unwritable: lost, said, and nothing read until a write succeeds.
    store.record_check(
        &facts,
        9,
        &answer(json!({ "passed": 1, "failed": 0 })),
        true,
        None,
        BTreeMap::new(),
        None,
        "t".into(),
    );
    let broken = VerifiedStore::new(&state.join("missing-dir"), "machine");
    broken.record_check(
        &facts,
        9,
        &answer(json!({ "passed": 1, "failed": 0 })),
        true,
        None,
        BTreeMap::new(),
        None,
        "t".into(),
    );
    let lost = broken.record_lost().unwrap();
    assert!(lost.contains("it passed, generation 9"), "{lost}");
    assert!(broken.read().is_none());
}

/// command_since: a run started or ended since the record, or still running; a carried run is not ours.
#[test]
fn commands_since_the_record() {
    let tmp = tempfile::tempdir().unwrap();
    let runs = tmp.path().join("runs");
    std::fs::create_dir_all(runs.join("migrate")).unwrap();
    std::fs::write(runs.join("migrate/status"), "0\n").unwrap();
    std::fs::create_dir_all(runs.join("old")).unwrap();
    std::fs::write(runs.join("old/carried"), "").unwrap();
    std::fs::write(runs.join("old/status"), "0\n").unwrap();
    assert_eq!(command_since(&runs, 0, |_| false), Some("migrate".into()));
    assert_eq!(command_since(&runs, u64::MAX, |_| false), None);
    assert_eq!(
        command_since(&runs, u64::MAX, |n| n == "migrate"),
        Some("migrate".into())
    );
    assert_eq!(command_since(&tmp.path().join("none"), 0, |_| true), None);
}

// ---- the probes' pure halves ------------------------------------------------------------------------------------

/// "check: the isolation rows say what was tried from the machine and what answered"
#[test]
fn isolation_rows_say_what_was_tried_and_what_answered() {
    // The demo plan's reference of api to cache, with cache off in the slice, written out.
    let off = vec![OffReference {
        service: "api".into(),
        target: "cache".into(),
        variables: vec!["REDIS_URL".into()],
        host: "cache.railway.internal".into(),
        port: Some(6379),
        attached: None,
    }];
    let probes = vec![
        Probe {
            name: "api".into(),
            address: "10.254.1.2".into(),
            port: 8102,
        },
        Probe {
            name: "cache".into(),
            address: "fd12::9".into(),
            port: 6379,
        },
    ];
    let on = GuardState {
        state: "on".into(),
        attached: vec![],
        detail: "new connections to the private network are rejected".into(),
    };
    let facts = |guard: GuardState,
                 machine: &[&str],
                 container: &[&str],
                 names: &[&str],
                 resolved: &[&str],
                 asked: bool| IsolationFacts {
        guard,
        probes: probes.clone(),
        open_from_machine: machine.iter().map(|s| s.to_string()).collect(),
        open_from_container: container.iter().map(|s| s.to_string()).collect(),
        names: names.iter().map(|s| s.to_string()).collect(),
        resolved: resolved.iter().map(|s| s.to_string()).collect(),
        asked,
    };
    let clean = isolation_results(
        &off,
        &[],
        &facts(on.clone(), &[], &[], &["cache.railway.internal"], &[], true),
    );
    assert!(
        clean
            .iter()
            .all(|r| r.ok && r.group == CheckGroup::Isolation)
    );
    // Every private address was tried, and is named.
    assert!(
        clean[1].detail.contains("10.254.1.2:8102") && clean[1].detail.contains("fd12::9:6379")
    );
    let dead = clean.iter().find(|r| r.subject == "api").unwrap();
    assert_eq!(dead.target, "cache.railway.internal:6379");
    // Anything that answered is a failure.
    let open = GuardState {
        state: "open".into(),
        attached: vec![],
        detail: "on the environment's private network with no guard".into(),
    };
    let leak = isolation_results(
        &off,
        &[],
        &facts(
            open,
            &["10.254.1.2:8102"],
            &["fd12::9:6379"],
            &["cache.railway.internal"],
            &["cache.railway.internal"],
            true,
        ),
    );
    assert!(leak.len() >= 4 && leak.iter().all(|r| !r.ok));
    assert!(leak[0].detail.starts_with("NOT ISOLATED"));
    assert!(leak[1].detail.starts_with("REACHABLE") && leak[1].detail.contains("10.254.1.2:8102"));
    // Not asked is not a pass.
    assert!(!isolation_results(&off, &[], &facts(on.clone(), &[], &[], &[], &[], false))[1].ok);
    // Attached.
    let attached_off = vec![OffReference {
        attached: Some(true),
        ..off[0].clone()
    }];
    let attached = isolation_results(
        &attached_off,
        &[Attached {
            name: "cache".into(),
            host: "cache.railway.internal".into(),
        }],
        &facts(on, &[], &[], &[], &[], true),
    );
    assert!(
        attached.iter().any(|r| r.what == "ATTACHED"
            && r.target == "cache"
            && r.detail.contains("REAL cache"))
    );
    assert!(
        !attached.iter().any(|r| r.subject == "api"),
        "an attached reference has no row of its own"
    );
}

/// A name from the plan that is not a host name is never put on the isolation probe's shell line.
#[test]
fn the_isolation_script_puts_no_plan_text_but_host_names_in_the_shell() {
    let names = [
        "mailer.railway.internal",
        "x; touch /tmp/owned",
        "$(id)",
        "-c9",
    ]
    .map(String::from);
    let script = isolation_script(&[], &names);
    assert!(script.contains("ping -c 1 -W 1 mailer.railway.internal"));
    for bad in ["touch", "$(id)", "-c9"] {
        assert!(!script.contains(bad), "{bad}: {script}");
    }
}

/// "check's probes are tried at the same time and each still gets its own verdict; the isolation
/// probe still tries every address and name"
#[test]
fn probes_at_once_each_with_its_verdict() {
    let targets = vec![
        ("db.railway.internal".to_string(), 5432),
        ("storage.railway.internal".to_string(), 7070),
        ("bad host; rm -rf /".to_string(), 1),
    ];
    let script = connect_script(&targets);
    assert_eq!(
        script.matches("nc -z -w 3 ").count(),
        2,
        "one connection per well-formed target"
    );
    assert!(
        !script.contains("rm -rf"),
        "a host that is not a host is never put in a shell"
    );
    assert!(script.trim_end().ends_with("wait"));
    assert_eq!(
        connect_verdicts(3, "__ok|0\n__no|1\n__no|2\n", "")
            .iter()
            .map(|v| v.0)
            .collect::<Vec<_>>(),
        [true, false, false]
    );
    assert_eq!(
        connect_verdicts(2, "", "network not found"),
        vec![
            (false, "network not found".to_string()),
            (false, "network not found".to_string())
        ]
    );
    assert_eq!(
        connect_verdicts(2, "__ok|1\n", ""),
        vec![
            (false, "could not connect".to_string()),
            (true, "resolved and connected".to_string())
        ]
    );
    let probes = vec![
        Probe {
            name: "api".into(),
            address: "10.1.2.3".into(),
            port: 8080,
        },
        Probe {
            name: "db".into(),
            address: "fd12::5".into(),
            port: 5432,
        },
    ];
    let isolation = isolation_script(&probes, &["mailer.railway.internal".to_string()]);
    for probe in &probes {
        assert_eq!(
            isolation
                .matches(&format!("nc -z -w 1 {} {}", probe.address, probe.port))
                .count(),
            2,
            "{} is tried twice",
            probe.name
        );
    }
    assert!(isolation.contains("ping -c 1 -W 1 mailer.railway.internal"));
    assert!(isolation.ends_with("wait; echo __isolation_done"));
}

// ---- the guard's words, the image row, the start bound (pure) -----------------------------------------------------

/// The guard as read from the rules it writes: on, naming what is attached; a listing that failed or names no range
/// is open. The rules' text is the guard's for one attached db.
#[test]
fn the_guard_is_read_from_the_kernels_table() {
    let rules = "table inet railway_stack_guard {\n chain output {\n  type filter hook output priority 0; policy accept;\n  ip daddr 10.11.12.13 counter accept comment \"attached: db\"\n  ip6 daddr fd12::/16 counter reject with icmpx admin-prohibited\n  ip daddr 10.0.0.0/8 counter reject with icmpx admin-prohibited\n }\n}\n";
    let plain = "table inet railway_stack_guard {\n ip6 daddr fd12::/16 counter reject\n ip daddr 10.0.0.0/8 counter reject\n}";
    // (the listing's exit status, its text, the state read, what is attached)
    for (status, listing, state, attached) in [
        (0, rules, "on", vec!["db"]),
        (1, rules, "open", vec![]),
        (0, "table inet railway_stack_guard {}", "open", vec![]),
        (0, plain, "on", vec![]),
    ] {
        let read = guard_read(&["fd12::/16".into(), "10.0.0.0/8".into()], status, listing);
        assert_eq!(read.state, state, "{listing}");
        assert_eq!(read.attached, attached, "{listing}");
    }
}

/// "a dead reference cuts a start short only where it can be the cause: …"
#[test]
fn the_sets_start_bound() {
    let dead = vec!["api references web (WEB_ORIGIN), which is off in this slice".to_string()];
    let services = vec![("api".to_string(), dead), ("db".to_string(), vec![])];
    assert_eq!(
        beside_start_ms(300_000, 30_000, &services, |_| true),
        300_000
    );
    assert_eq!(
        beside_start_ms(300_000, 30_000, &services, |name| name != "api"),
        30_000
    );
    assert_eq!(
        beside_start_ms(300_000, 30_000, &[("api".to_string(), vec![])], |_| false),
        300_000,
        "no dead reference: the budget"
    );
    assert_eq!(
        beside_start_ms(20_000, 30_000, &services, |_| false),
        20_000,
        "never longer than the budget"
    );
}
