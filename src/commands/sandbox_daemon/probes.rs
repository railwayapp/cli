//! The check: `/run { check: true }`'s probes, and the record of what they proved.
//!
//! - The four groups, side by side. Reference (each variable that names another resource is connected to from the
//!   consumer's own network namespace, a database URL logged in with), Route (a GET through the router), Health (the
//!   healthcheck, Docker's word or the container's own check asked now), Isolation (in a sandbox: the environment
//!   cannot be reached). The pure halves are checks.rs's (`connect_script`, `connect_verdicts`, `isolation_script`,
//!   `isolation_results`, `accepts`, `last_word`).
//! - The record answers a check asked at a generation and tree it already verified; otherwise the probes run, and
//!   the answer is recorded as the last check's, as verified only when it stands. A program that exited under its
//!   watcher fails the check.
//! - The guard's state is read from the kernel's table (`nft list table inet railway_dev_guard`) and judged by
//!   stack/guard.rs `guard_read`, which also installs it (at the engine's start, ready step 2 and each apply).
//!
//! The gate around the probes (the production set beside the dev servers, the record, the rule that a pass stands)
//! is checks/gate.rs, given to the daemon by checks/daemon.rs; this file is the probes and the answer's shape.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared, join_all};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::checks::daemon::Checks;
use super::checks::{self, IsolationFacts, Probe};
use super::compose::IMAGE_ROUTER;
use super::docker::Container;
use super::run::{CheckAsked, CheckDone, RunHost};
use super::stack::guard::{GuardState, guard_read};
use super::types::{CheckAnswer, CheckGroup, CheckRow, LocalPlan};

/// The image the probes run in: the router's, which a project that is up always has.
pub const PROBE_IMAGE: &str = IMAGE_ROUTER;
const ROUTE_TIMEOUT: Duration = Duration::from_secs(8);

/// What a command said.
#[derive(Debug, Clone, Default)]
pub struct Ran {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The commands a check runs, so a test gives its own: `docker …` with extra environment, and `nft`.
#[async_trait]
pub trait ProbeDocker: Send + Sync {
    async fn docker(&self, args: Vec<String>, env: Vec<(String, String)>) -> Ran;
    /// `nft list table inet railway_dev_guard`.
    async fn guard_table(&self) -> Ran;
}

/// The machine's own `docker` and `nft`.
pub struct RealDocker;

/// `nft`, run to its end (it is not Docker and has no bound of its own here), from the cleared environment with only
/// the pairs given.
async fn spawn_out(program: &str, args: &[String], env: &[(String, String)]) -> Ran {
    let set: Vec<(&str, &std::ffi::OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_ref()))
        .collect();
    let mut command = super::base::launch::tokio_command(program, &[], &set);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match command.output().await {
        Ok(out) => Ran {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(error) => Ran {
            status: -1,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

/// A probe's `docker` call through the engine's one seam (docker/exec.rs), bounded by its kind (`docker run` of a
/// probe image may pull: long). A call that could not run or was cut is status -1 with why as its stderr.
async fn docker_out(args: Vec<String>, env: Vec<(String, String)>) -> Ran {
    use super::docker::exec::{Cmd, Exec as _, RealExec};
    let out = RealExec
        .run(Cmd {
            env,
            ..Cmd::docker(args)
        })
        .await;
    match out.error {
        Some(why) => Ran {
            status: -1,
            stdout: out.stdout,
            stderr: why,
        },
        None => Ran {
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
        },
    }
}

#[async_trait]
impl ProbeDocker for RealDocker {
    async fn docker(&self, args: Vec<String>, env: Vec<(String, String)>) -> Ran {
        docker_out(args, env).await
    }
    async fn guard_table(&self) -> Ran {
        spawn_out("nft", &list_guard(super::stack::GUARD_TABLE), &[]).await
    }
}

fn list_guard(table: &str) -> [String; 4] {
    ["list", "table", "inet", table].map(String::from)
}

use super::base::args::strings;

fn row(
    group: CheckGroup,
    ok: bool,
    subject: &str,
    what: &str,
    target: &str,
    detail: &str,
) -> CheckRow {
    CheckRow {
        group,
        ok,
        subject: subject.into(),
        what: what.into(),
        target: target.into(),
        detail: detail.into(),
        ms: None,
    }
}

/// A database URL is logged in with, using the client its own image ships.
struct Login {
    image: String,
    command: &'static str,
    url: String,
    success: &'static str,
}

fn login_for(engine: Option<&str>, image: &str, url: &str) -> Option<Login> {
    let postgres = url.starts_with("postgres://") || url.starts_with("postgresql://");
    let redis = url.starts_with("redis://") || url.starts_with("rediss://");
    // The value is the service's own, as it runs with it; the client asked to log in with it reads a URI, so a user
    // or password holding a space, `@`, `/`, `:`, `%` or `+` is percent-encoded first. Found live: psql refuses the
    // raw value ("unexpected spaces found").
    let url = &login_uri(url);
    match engine {
        Some("postgres") if postgres => Some(Login {
            image: image.into(),
            command: r#"psql "$TARGET_URL" -Atqc "select 1""#,
            url: url.into(),
            success: "logged in, select 1 returned",
        }),
        Some("redis") if redis => Some(Login {
            image: image.into(),
            command: r#"redis-cli -u "$TARGET_URL" --no-auth-warning ping | grep -q PONG"#,
            url: url.into(),
            success: "logged in, PING answered",
        }),
        _ => None,
    }
}

/// A database URL as a URI client reads it: its user and password percent-encoded (every character but the
/// unreserved ones, and a `%` that already begins an escape), the rest as it is. The userinfo ends at the last `@`
/// before the host (a password may hold `@`, `/` and `:`; the first `:` ends the user). Pure.
pub(crate) fn login_uri(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let Some(at) = rest.rfind('@') else {
        return url.to_string();
    };
    let (userinfo, host) = (&rest[..at], &rest[at + 1..]);
    let (user, password) = match userinfo.split_once(':') {
        Some((user, password)) => (user, Some(password)),
        None => (userinfo, None),
    };
    let encode = |text: &str| -> String {
        let bytes = text.as_bytes();
        let mut out = String::new();
        for (i, &b) in bytes.iter().enumerate() {
            let escape = b == b'%'
                && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit);
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || escape {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    };
    match password {
        Some(password) => format!("{scheme}://{}:{}@{host}", encode(user), encode(password)),
        None => format!("{scheme}://{}@{host}", encode(user)),
    }
}

type Verdicts = Arc<Vec<(bool, String)>>;
type Batch = Shared<BoxFuture<'static, Verdicts>>;

/// Every plain "does it connect" of one network, asked in one probe container.
#[derive(Default)]
struct Batches(Vec<(String, Vec<(String, u16)>)>);

impl Batches {
    fn ask(&mut self, network: &str, host: &str, port: u16) -> (String, usize) {
        let hosts = match self.0.iter().position(|(n, _)| n == network) {
            Some(at) => self.0.get_mut(at),
            None => {
                self.0.push((network.to_string(), Vec::new()));
                self.0.last_mut()
            }
        };
        // Found or just pushed: always there.
        let index = hosts.map_or(0, |(_, hosts)| {
            hosts.push((host.to_string(), port));
            hosts.len() - 1
        });
        (network.to_string(), index)
    }

    fn run(self, docker: Arc<dyn ProbeDocker>) -> HashMap<String, Batch> {
        self.0
            .into_iter()
            .map(|(network, targets)| {
                let docker = docker.clone();
                let net = network.clone();
                let batch = async move {
                    let script = checks::connect_script(&targets);
                    let args = vec![
                        "run".into(),
                        "--rm".into(),
                        "--network".into(),
                        net,
                        "--entrypoint".into(),
                        "sh".into(),
                        PROBE_IMAGE.into(),
                        "-c".into(),
                        script,
                    ];
                    let ran = docker.docker(args, Vec::new()).await;
                    let failure = if ran.status == -1 {
                        ran.stderr.clone()
                    } else {
                        checks::last_word(&ran.stderr)
                    };
                    Arc::new(checks::connect_verdicts(
                        targets.len(),
                        &ran.stdout,
                        &failure,
                    ))
                }
                .boxed()
                .shared();
                (network, batch)
            })
            .collect()
    }
}

async fn verdict(batches: &HashMap<String, Batch>, at: &(String, usize)) -> (bool, String) {
    match batches.get(&at.0) {
        Some(batch) => batch
            .clone()
            .await
            .get(at.1)
            .cloned()
            .unwrap_or((false, "could not connect".into())),
        None => (false, "could not connect".into()),
    }
}

/// A GET to the router on loopback with the Host header the route matches on.
async fn get(port: u16, host: &str, path: &str, listen: u16) -> (u16, u64, String) {
    let started = Instant::now();
    let header = if listen == 80 {
        host.to_string()
    } else {
        format!("{host}:{listen}")
    };
    let asked = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: {header}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await?;
        Ok::<_, std::io::Error>(answer)
    };
    match tokio::time::timeout(ROUTE_TIMEOUT, asked).await {
        Err(_) => (0, 0, "timed out".into()),
        Ok(Err(error)) => (0, 0, error.to_string()),
        Ok(Ok(answer)) => {
            let first = answer.split(|b| *b == b'\n').next().unwrap_or_default();
            let status = String::from_utf8_lossy(first)
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if status == 0 {
                (0, 0, "the router did not answer with HTTP".into())
            } else {
                (status, started.elapsed().as_millis() as u64, String::new())
            }
        }
    }
}

/// The container's own healthcheck, run now.
async fn own_check_passes(docker: &dyn ProbeDocker, name: &str) -> bool {
    healthcheck_passes(name, move |args| async move {
        let ran = docker.docker(args, Vec::new()).await;
        (ran.status, ran.stdout)
    })
    .await
}

/// A container's own healthcheck (`.Config.Healthcheck.Test`, CMD or CMD-SHELL) run now with `docker exec`. `docker`
/// runs one `docker` command and gives its exit status and stdout. A container with no healthcheck has not passed.
pub async fn healthcheck_passes<F, R>(name: &str, docker: F) -> bool
where
    F: Fn(Vec<String>) -> R,
    R: std::future::Future<Output = (i32, String)>,
{
    let (_, found) = docker(strings([
        "inspect",
        name,
        "--format",
        "{{json .Config.Healthcheck.Test}}",
    ]))
    .await;
    let Ok(Value::Array(test)) = serde_json::from_str::<Value>(found.trim()) else {
        return false;
    };
    let (Some(kind), Some(first)) = (test.first(), test.get(1)) else {
        return false;
    };
    let text = |v: &Value| {
        v.as_str()
            .map(String::from)
            .unwrap_or_else(|| v.to_string())
    };
    let argv: Vec<String> = match kind.as_str() {
        Some("CMD-SHELL") => vec!["sh".into(), "-c".into(), text(first)],
        Some("CMD") => test.iter().skip(1).map(text).collect(),
        _ => return false,
    };
    let mut args = vec!["exec".to_string(), name.to_string()];
    args.extend(argv);
    docker(args).await.0 == 0
}

/// The machine's resolver configuration (a Railway private network is said there).
fn resolv_conf() -> Option<String> {
    // None (a machine with no such file) says no private network.
    std::fs::read_to_string("/etc/resolv.conf").ok()
}

/// The guard, as the kernel's table says it: `guard_read` of `nft list table inet railway_dev_guard`.
async fn guard_now(docker: &dyn ProbeDocker) -> GuardState {
    let table = docker.guard_table().await;
    guard_read(table.status, &table.stdout)
}

async fn isolation(plan: &LocalPlan, network: &str, docker: &dyn ProbeDocker) -> Vec<CheckRow> {
    let attached: Vec<&str> = plan.attached.iter().map(|a| a.name.as_str()).collect();
    let mut wanted: Vec<(String, (String, u16))> = Vec::new();
    let mut want =
        |host: &str, name: &str, port: u16| match wanted.iter_mut().find(|(h, _)| h == host) {
            Some(entry) => entry.1 = (name.to_string(), port),
            None => wanted.push((host.to_string(), (name.to_string(), port))),
        };
    for service in &plan.services {
        if let Some(port) = service.port {
            want(&service.private_domain, &service.name, port);
        }
    }
    for reference in &plan.off_refs {
        if let Some(port) = reference.port
            && !attached.contains(&reference.target.as_str())
        {
            want(&reference.host, &reference.target, port);
        }
    }
    // Each host named on the machine's resolver (`getent`, up to 10 s a name, awaited).
    let run = super::stack::guard::real_run();
    let named = futures_util::future::join_all(
        wanted
            .iter()
            .map(|(host, _)| super::stack::guard::resolve_private(host, &run)),
    )
    .await;
    let probes: Vec<Probe> = wanted
        .iter()
        .zip(named)
        .flat_map(|((_, (name, port)), addresses)| {
            addresses.into_iter().map(|address| Probe {
                name: name.clone(),
                address,
                port: *port,
            })
        })
        .collect();
    let mut names: Vec<String> = Vec::new();
    for reference in plan.off_refs.iter().filter(|r| r.attached != Some(true)) {
        if !names.contains(&reference.host) {
            names.push(reference.host.clone());
        }
    }
    let from_machine = join_all(probes.iter().map(|p| async move {
        checks::accepts(&p.address, p.port)
            .await
            .then(|| format!("{}:{}", p.address, p.port))
    }))
    .await;
    let script = checks::isolation_script(&probes, &names);
    let mut args = vec![
        "run".to_string(),
        "--rm".into(),
        "--network".into(),
        network.to_string(),
    ];
    if !network.starts_with("container:") {
        for address in super::compose::isolated_dns(resolv_conf().as_deref()).unwrap_or_default() {
            args.extend(["--dns".to_string(), address]);
        }
    }
    args.extend([
        "--entrypoint".to_string(),
        "sh".into(),
        PROBE_IMAGE.into(),
        "-c".into(),
        script,
    ]);
    let ran = docker.docker(args, Vec::new()).await.stdout;
    let marked = |mark: &str| -> Vec<String> {
        ran.lines()
            .filter_map(|line| line.strip_prefix(mark).map(|rest| rest.trim().to_string()))
            .collect()
    };
    let facts = IsolationFacts {
        guard: guard_now(docker).await,
        probes,
        open_from_machine: from_machine.into_iter().flatten().collect(),
        open_from_container: marked("__open|"),
        names,
        resolved: marked("__resolves|"),
        asked: ran.contains("__isolation_done"),
    };
    checks::isolation_results(&plan.off_refs, &plan.attached, &facts)
}

/// Where a check looks when it is not the project's own containers (the production set beside the dev servers): the
/// network a probe joins when a service has no running container, and the loopback port each of the production router's
/// listen ports is published on. The rows are given with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckOn {
    pub network: String,
    pub ports: BTreeMap<u16, u16>,
}

/// Every group's probes, side by side, each row stamped with when its answer came in. `on`: the production set's
/// network and router ports, when `rows` are its containers.
pub async fn check(
    plan: &LocalPlan,
    rows: &[Container],
    groups: Option<&[CheckGroup]>,
    docker: Arc<dyn ProbeDocker>,
    on: Option<&CheckOn>,
) -> Vec<CheckRow> {
    let wanted = |group: CheckGroup| groups.is_none_or(|g| g.contains(&group));
    let project_network = on
        .map(|o| o.network.clone())
        .unwrap_or_else(|| format!("{}_default", plan.slug));
    let began = Instant::now();
    let mut jobs: Vec<BoxFuture<'_, Vec<CheckRow>>> = Vec::new();
    if wanted(CheckGroup::Reference) {
        jobs.extend(reference_jobs(plan, rows, &project_network, &docker, began));
    }
    if wanted(CheckGroup::Route) {
        jobs.extend(route_jobs(plan, on, began));
    }
    if wanted(CheckGroup::Health) {
        jobs.extend(health_jobs(plan, rows, on, &docker, began));
    }
    // In a sandbox: proof, from here, that the environment this sandbox was made in cannot be reached.
    if wanted(CheckGroup::Isolation)
        && super::stack::guard::private_network(resolv_conf().as_deref()).is_some()
    {
        let inside = plan.services.iter().find_map(|s| {
            rows.iter()
                .find(|r| r.service == s.key && r.state == "running")
        });
        let network = inside
            .map(|c| format!("container:{}", c.name))
            .unwrap_or_else(|| project_network.clone());
        let docker = docker.clone();
        jobs.push(
            async move { stamped(began, isolation(plan, &network, docker.as_ref()).await) }.boxed(),
        );
    }
    join_all(jobs).await.into_iter().flatten().collect()
}

/// Each row stamped with the milliseconds since the check began, unless it carries its own.
fn stamped(began: Instant, mut rows: Vec<CheckRow>) -> Vec<CheckRow> {
    let ms = began.elapsed().as_millis() as u64;
    for row in &mut rows {
        row.ms.get_or_insert(ms);
    }
    rows
}

/// One endpoint a service's variables name: probed once, however many variables name it.
struct Endpoint {
    subject: String,
    network: String,
    key: String,
    what: String,
    direct: Option<(String, usize)>,
    login: Option<Login>,
    behind: Option<(u16, (String, usize))>,
}

/// Where one of a service's variables points: `host:port` (the key), the variables that name it, how it is logged in
/// with (a database), and the router's listen port behind a real domain's edge.
struct Reached {
    key: String,
    host: String,
    port: u16,
    variables: Vec<String>,
    login: Option<Login>,
    edge: Option<u16>,
}

/// The Reference group: endpoints first (so every plain connect of one network shares a probe container), then the
/// jobs that wait on their verdicts.
fn reference_jobs<'a>(
    plan: &'a LocalPlan,
    rows: &[Container],
    project_network: &str,
    docker: &Arc<dyn ProbeDocker>,
    began: Instant,
) -> Vec<BoxFuture<'a, Vec<CheckRow>>> {
    let mut batches = Batches::default();
    let mut endpoints: Vec<Endpoint> = Vec::new();
    for service in &plan.services {
        let running = rows
            .iter()
            .find(|r| r.service == service.key && r.state == "running");
        // A cron service has no running container between runs: probed from the project's network.
        let network = running
            .map(|c| format!("container:{}", c.name))
            .unwrap_or_else(|| project_network.to_string());
        for reached in reached_by(plan, service) {
            let Reached {
                key,
                host,
                port,
                variables,
                login,
                edge,
            } = reached;
            let what = if variables.len() > 2 {
                format!(
                    "{} +{} more",
                    variables.first().map(String::as_str).unwrap_or_default(),
                    variables.len() - 1
                )
            } else {
                variables.join(", ")
            };
            let direct = login.is_none().then(|| batches.ask(&network, &host, port));
            let behind =
                edge.map(|listen| (listen, batches.ask(&network, "railway-router", listen)));
            endpoints.push(Endpoint {
                subject: service.name.clone(),
                network: network.clone(),
                key,
                what,
                direct,
                login,
                behind,
            });
        }
    }
    let batches = Arc::new(batches.run(docker.clone()));
    endpoints
        .into_iter()
        .map(|endpoint| {
            let (batches, docker) = (batches.clone(), docker.clone());
            async move {
                stamped(
                    began,
                    vec![endpoint_row(&endpoint, &batches, docker.as_ref()).await],
                )
            }
            .boxed()
        })
        .collect()
}

/// The endpoints a service's variables name, one per `host:port`.
fn reached_by(plan: &LocalPlan, service: &super::types::LocalService) -> Vec<Reached> {
    let mut found: Vec<Reached> = Vec::new();
    for reference in &service.refs {
        // The last of a name or an upstream, as a map built from the lists would hold it.
        let target = plan
            .services
            .iter()
            .rev()
            .find(|s| s.name == reference.target);
        let (mut host, mut port, mut login, mut edge) =
            (None::<String>, None::<u16>, None, None::<u16>);
        if let Some(target) = target {
            let via_public = reference.output == "RAILWAY_PUBLIC_DOMAIN";
            let route = plan
                .router
                .routes
                .iter()
                .rev()
                .find(|r| r.upstream == target.key);
            host = if via_public {
                route.map(|r| r.host.clone())
            } else {
                Some(target.private_domain.clone())
            };
            port = if via_public {
                route.map(|r| if r.external { 443 } else { plan.router.port })
            } else {
                target.port
            };
            let url = service
                .env
                .get(&reference.variable)
                .map(|e| e.value.as_str())
                .unwrap_or("");
            login = login_for(target.engine.as_deref(), &target.image, url);
            // A real domain is served by an edge in front of the router; the router behind it is what this stack owns.
            if via_public && let Some(route) = route.filter(|r| r.external) {
                edge = Some(route.listen);
            }
        } else if plan.buckets.iter().any(|b| b.name == reference.target) {
            host = Some("storage.railway.internal".into());
            port = plan.storage.as_ref().map(|s| s.port);
        }
        let (Some(host), Some(port)) = (host.filter(|h| !h.is_empty()), port.filter(|p| *p != 0))
        else {
            continue;
        };
        let key = format!("{host}:{port}");
        match found.iter_mut().find(|f| f.key == key) {
            Some(entry) => {
                entry.variables.push(reference.variable.clone());
                if entry.login.is_none() {
                    entry.login = login;
                }
                if edge.is_some() {
                    entry.edge = edge;
                }
            }
            None => found.push(Reached {
                key,
                host,
                port,
                variables: vec![reference.variable.clone()],
                login,
                edge,
            }),
        }
    }
    found
}

/// One endpoint's row: logged in with (a database), or its connect's verdict; behind a real domain's edge that
/// cannot be reached from inside, the router behind it connecting is a pass.
async fn endpoint_row(
    endpoint: &Endpoint,
    batches: &HashMap<String, Batch>,
    docker: &dyn ProbeDocker,
) -> CheckRow {
    let mut result = match (&endpoint.login, &endpoint.direct) {
        (Some(login), _) => {
            let args = strings([
                "run",
                "--rm",
                "--network",
                &endpoint.network,
                "-e",
                "TARGET_URL",
                "--entrypoint",
                "sh",
                &login.image,
                "-c",
                login.command,
            ]);
            let ran = docker
                .docker(args, vec![("TARGET_URL".into(), login.url.clone())])
                .await;
            let ok = ran.status == 0;
            let detail = if ok {
                login.success.to_string()
            } else if ran.status == -1 {
                ran.stderr
            } else {
                checks::last_word(&ran.stderr)
            };
            (ok, detail)
        }
        (None, Some(at)) => verdict(batches, at).await,
        (None, None) => (false, "could not connect".into()),
    };
    if let Some((listen, at)) = &endpoint.behind
        && !result.0
        && verdict(batches, at).await.0
    {
        result = (
            true,
            format!(
                "the edge is not reachable from inside this network; the router behind it (port {listen}) connected"
            ),
        );
    }
    row(
        CheckGroup::Reference,
        result.0,
        &endpoint.subject,
        &endpoint.what,
        &endpoint.key,
        &result.1,
    )
}

/// The Route group: a GET through the router for each route, on the production set's published port when `on`.
fn route_jobs<'a>(
    plan: &'a LocalPlan,
    on: Option<&CheckOn>,
    began: Instant,
) -> Vec<BoxFuture<'a, Vec<CheckRow>>> {
    let mut jobs: Vec<BoxFuture<'a, Vec<CheckRow>>> = Vec::new();
    for route in &plan.router.routes {
        let service = plan.services.iter().find(|s| s.key == route.upstream);
        let path = service
            .and_then(|s| s.healthcheck.as_ref())
            .and_then(|h| h.path.clone())
            .unwrap_or_else(|| "/".into());
        let subject = service.map(|s| s.name.clone()).unwrap_or_else(|| {
            plan.buckets
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        });
        let target = format!(
            "{}://{}",
            if route.external { "https" } else { "http" },
            route.domain
        );
        let bucket = service.is_none();
        let port = on
            .and_then(|o| o.ports.get(&route.listen).copied())
            .unwrap_or(route.listen);
        jobs.push(
            async move {
                let (status, ms, error) = get(port, &route.host, &path, route.listen).await;
                // Any answer from the service proves the route; 5xx means the router could not reach it.
                let detail = if status > 0 {
                    format!(
                        "HTTP {status}{} in {ms}ms",
                        if bucket && status == 403 {
                            " (S3 asks for a signature)"
                        } else {
                            ""
                        }
                    )
                } else {
                    error
                };
                stamped(
                    began,
                    vec![row(
                        CheckGroup::Route,
                        status > 0 && status < 500,
                        &subject,
                        &format!("GET {path}"),
                        &target,
                        &detail,
                    )],
                )
            }
            .boxed(),
        );
    }
    jobs
}

/// The Health group: each service with a healthcheck (not a job on a schedule), its replicas counted healthy.
fn health_jobs<'a>(
    plan: &'a LocalPlan,
    rows: &[Container],
    on: Option<&CheckOn>,
    docker: &Arc<dyn ProbeDocker>,
    began: Instant,
) -> Vec<BoxFuture<'a, Vec<CheckRow>>> {
    let mut jobs: Vec<BoxFuture<'a, Vec<CheckRow>>> = Vec::new();
    for service in &plan.services {
        let Some(healthcheck) = &service.healthcheck else {
            continue;
        };
        if service.cron.as_ref().is_some_and(|c| !c.is_empty()) {
            continue;
        }
        let mine: Vec<Container> = rows
            .iter()
            .filter(|r| r.service == service.key)
            .cloned()
            .collect();
        let docker = docker.clone();
        let what = healthcheck
            .path
            .as_ref()
            .map(|p| format!("GET {p}"))
            .unwrap_or_else(|| "ready probe".into());
        let replicas = service.replicas;
        // On the production set: its own container's name.
        let first = on
            .and_then(|_| mine.first().map(|c| c.name.clone()))
            .unwrap_or_else(|| format!("{}-{}-1", plan.slug, service.key));
        let target = format!(
            "{first}{}",
            if replicas > 1 {
                format!(" ×{replicas}")
            } else {
                String::new()
            }
        );
        let subject = service.name.clone();
        jobs.push(
            async move {
                // Docker's word is as old as its last check: a running container it does not call healthy has its own check run now.
                let asked = mine
                    .iter()
                    .filter(|r| r.state == "running" && r.health != "healthy");
                let passes =
                    join_all(asked.map(|r| own_check_passes(docker.as_ref(), &r.name))).await;
                let fresh = passes.iter().filter(|p| **p).count();
                let healthy = mine.iter().filter(|r| r.health == "healthy").count() + fresh;
                let detail = format!(
                    "{healthy}/{replicas} healthy{}",
                    if fresh > 0 {
                        " (asked now: Docker's last check is older)"
                    } else {
                        ""
                    }
                );
                stamped(
                    began,
                    vec![row(
                        CheckGroup::Health,
                        healthy == replicas as usize,
                        &subject,
                        &what,
                        &target,
                        &detail,
                    )],
                )
            }
            .boxed(),
        );
    }
    jobs
}

/// The answer of a check's rows: passed, failed, the failures in words, every row.
pub fn answer_of(results: &[CheckRow]) -> CheckAnswer {
    let failures: Vec<String> = results
        .iter()
        .filter(|r| !r.ok)
        .map(|r| {
            format!(
                "{}: {} {} -> {}: {}",
                group_name(&r.group),
                r.subject,
                r.what,
                r.target,
                r.detail
            )
        })
        .collect();
    CheckAnswer {
        passed: (results.len() - failures.len()) as u32,
        failed: failures.len() as u32,
        failures: (!failures.is_empty()).then_some(failures),
        results: Some(checks::check_rows(results)),
        production: None,
    }
}

/// A failure on record that is a service's program failing after an edit, with no build in it ("<service>'s program
/// failed after the edit: …", "<service> failed after it was restarted on the edit: …", "<service>'s program exited
/// under its dev command …"): `{ service, said }`. `None` for any other failure (a build, a pre-deploy, a dev server
/// that answers and broke). Pure.
pub fn program_exited_only(failed: &Value) -> Option<Value> {
    // Constant patterns: each compiles (the test of this function reads all three).
    static NAMED: std::sync::LazyLock<Vec<regex::Regex>> = std::sync::LazyLock::new(|| {
        [
            r"^(.+?)'s program failed after the edit\b",
            r"^(\S+) failed after it was restarted on the edit\b",
            r"^(\S+?)(?:'s)? program exited under its dev command\b",
        ]
        .into_iter()
        .filter_map(|pattern| regex::Regex::new(pattern).ok())
        .collect()
    });
    let first = failed
        .get("lines")
        .and_then(Value::as_array)
        .and_then(|l| l.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let named = NAMED.iter().find_map(|re| re.captures(first))?;
    let service = failed
        .get("service")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| named[1].to_string());
    Some(json!({ "service": service, "said": super::base::js::slice16(first, 300) }))
}

/// A program that exited under its watcher fails the check in so many words.
pub fn program_check(ran: CheckAnswer, exited: &Value) -> CheckAnswer {
    let service = exited["service"].as_str().unwrap_or_default().to_string();
    let said = exited["said"].as_str().unwrap_or_default().to_string();
    let rows = ran.results.clone().unwrap_or_default();
    let own = |r: &CheckRow| {
        !r.ok && r.subject == service && r.group == CheckGroup::Health && r.what == "program"
    };
    let results: Vec<CheckRow> = if rows.iter().any(own) {
        rows.iter()
            .map(|r| {
                if own(r) && !(r.detail.contains("program") || r.detail.contains("failed after")) {
                    CheckRow {
                        detail: said.clone(),
                        ..r.clone()
                    }
                } else {
                    r.clone()
                }
            })
            .collect()
    } else {
        let mut rows = rows.clone();
        rows.push(row(
            CheckGroup::Health,
            false,
            &service,
            "program",
            "its dev server",
            &said,
        ));
        rows
    };
    let prefix: String = said.chars().take(60).collect();
    let mut failures = ran.failures.clone().unwrap_or_default();
    if !failures.iter().any(|line| line.contains(&prefix)) {
        failures.insert(0, said.clone());
    }
    let ok = results.iter().filter(|r| r.ok).count() as u32;
    let not = results.iter().filter(|r| !r.ok).count() as u32;
    CheckAnswer {
        passed: if ok > 0 {
            ok
        } else if ran.results.is_some() {
            0
        } else {
            ran.passed
        },
        failed: not.max(1),
        failures: Some(failures),
        results: Some(results),
        production: ran.production,
    }
}

/// The group a row is said under, by name.
fn group_name(group: &CheckGroup) -> &'static str {
    match group {
        CheckGroup::Reference => "Reference",
        CheckGroup::Route => "Route",
        CheckGroup::Health => "Health",
        CheckGroup::Isolation => "Isolation",
    }
}

/// `RunHost::check` for the daemon: `run`'s check block, through the production gate (checks/gate.rs, as the daemon
/// gives it in checks/daemon.rs).
pub async fn host_check<H: RunHost + ?Sized>(
    checks: &Checks,
    host: &H,
    asked: CheckAsked,
    docker: Arc<dyn ProbeDocker>,
) -> Option<Result<CheckDone>> {
    checks::daemon::host_check(checks, host, asked, docker).await
}

/// `{ ...gitFacts(), ...verifiedState() }`: the reply's `git` after a check.
pub fn git_and_verified(checks: &Checks) -> Map<String, Value> {
    let mut said = match serde_json::to_value(checks::daemon::git_facts_of(checks)) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    said.extend(checks.verified.verified_state());
    said
}

/// `unchangedMs`: since this generation went live, the last promotion ended (the production set came up), or this
/// daemon started, whichever is latest.
pub fn unchanged_ms(checks: &Checks) -> u64 {
    let ms_of = |iso: &str| {
        chrono::DateTime::parse_from_rfc3339(iso)
            .ok()
            .map(|t| t.timestamp_millis())
    };
    let live = checks
        .host()
        .last_live()
        .and_then(|l| l.get("at")?.as_str().and_then(ms_of));
    let started = ms_of(&checks.started_at);
    let promoted = checks::daemon::last_promotion_ms(checks);
    let since = live
        .into_iter()
        .chain(started)
        .chain(promoted)
        .max()
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    (chrono::Utc::now().timestamp_millis() - since).max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database password holding characters a URI reserves (space, `@`, `/`, `:`, `%`, `+`): the client asked to
    /// log in is given the URL with its user and password percent-encoded, and decodes them back to the service's
    /// own. An escape already in it is kept; a URL with no password, or none at all, is as it was.
    #[test]
    fn a_password_a_uri_reserves_characters_of_is_percent_encoded_for_the_login() {
        let decode = |text: &str| -> String {
            let bytes = text.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        };
        let password = "a b@c/d:e%f+g";
        let url = format!(
            "postgresql://postgres:{password}@db.railway.internal:5432/railway?sslmode=disable"
        );
        let said = login_uri(&url);
        let (scheme, rest) = said.split_once("://").unwrap();
        assert_eq!(scheme, "postgresql");
        // Exactly one `@`, one `:` in the userinfo, no space anywhere: as libpq reads a URI.
        assert_eq!(rest.matches('@').count(), 1);
        assert!(!said.contains(' '));
        let (userinfo, host) = rest.split_once('@').unwrap();
        assert_eq!(host, "db.railway.internal:5432/railway?sslmode=disable");
        let (user, encoded) = userinfo.split_once(':').unwrap();
        assert_eq!(user, "postgres");
        assert!(!encoded.contains(['/', ':', '@', '+', ' ']));
        assert_eq!(
            decode(encoded),
            password,
            "decodes back to the service's own"
        );
        // Already encoded: kept as it is. No password, or not a URL: as it was.
        let encoded_already = "postgresql://postgres:a%20b@db:5432/railway";
        assert_eq!(login_uri(encoded_already), encoded_already);
        assert_eq!(
            login_uri("redis://default@cache:6379"),
            "redis://default@cache:6379"
        );
        assert_eq!(login_uri("redis://cache:6379"), "redis://cache:6379");
        // The login is made with the encoded one.
        let login = login_for(Some("postgres"), "postgres:17", &url).unwrap();
        assert_eq!(login.url, said);
    }
    use std::sync::Mutex;

    /// One call the fake was asked: its arguments, and its environment.
    type Call = (Vec<String>, Vec<(String, String)>);

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<Call>>,
        answer: Mutex<HashMap<String, Ran>>,
    }

    #[async_trait]
    impl ProbeDocker for Fake {
        async fn docker(&self, args: Vec<String>, env: Vec<(String, String)>) -> Ran {
            self.calls.lock().unwrap().push((args.clone(), env));
            let first = args.first().cloned().unwrap_or_default();
            self.answer
                .lock()
                .unwrap()
                .get(&first)
                .cloned()
                .unwrap_or_default()
        }
        async fn guard_table(&self) -> Ran {
            Ran {
                status: 1,
                stdout: String::new(),
                stderr: "no such table".into(),
            }
        }
    }

    fn demo() -> LocalPlan {
        serde_json::from_str(include_str!("plan_fixtures/plans/demo.json")).unwrap()
    }

    fn running(plan: &LocalPlan, key: &str, health: &str) -> Container {
        Container {
            id: format!("{key}-id"),
            service: key.into(),
            name: format!("{}-{key}-1", plan.slug),
            state: "running".into(),
            health: health.into(),
            exit_code: 0,
            root: String::new(),
            config_hash: None,
        }
    }

    #[tokio::test]
    async fn every_plain_connect_of_one_network_shares_one_probe_container_and_urls_go_by_environment()
     {
        let plan = demo();
        let rows: Vec<Container> = plan
            .services
            .iter()
            .map(|s| running(&plan, &s.key, "healthy"))
            .collect();
        let fake = Arc::new(Fake::default());
        let results = check(
            &plan,
            &rows,
            Some(&[CheckGroup::Reference]),
            fake.clone(),
            None,
        )
        .await;
        let calls = fake.calls.lock().unwrap().clone();
        let networks: Vec<&String> = calls
            .iter()
            .filter(|(a, e)| a[0] == "run" && e.is_empty())
            .map(|(a, _)| &a[3])
            .collect();
        let mut unique = networks.clone();
        unique.dedup();
        assert_eq!(
            networks.len(),
            unique.len(),
            "one probe container per network: {calls:?}"
        );
        for (args, env) in calls.iter().filter(|(_, e)| !e.is_empty()) {
            assert_eq!(env[0].0, "TARGET_URL");
            assert!(
                !args.iter().any(|a| a.contains("://")),
                "a URL is never on the command line: {args:?}"
            );
        }
        assert!(
            results
                .iter()
                .all(|r| r.group == CheckGroup::Reference && r.ms.is_some())
        );
    }

    /// "a check of a generation whose only failure is a program that exited is run, …" (pure: which failure is a
    /// program that exited, and what a check's answer becomes)
    #[test]
    fn which_failure_is_a_program_that_exited_and_what_the_check_becomes() {
        let said = "worker's program failed after the edit: its watcher says the program exited (Failed running 'worker.js'. Waiting for file changes before restarting...)";
        assert_eq!(
            program_exited_only(&json!({ "service": "worker", "lines": [said, "Error: no"] })),
            Some(json!({ "service": "worker", "said": said }))
        );
        assert_eq!(
            program_exited_only(
                &json!({ "service": "api", "lines": ["npm error 404", "ERROR: failed to build"] })
            ),
            None
        );
        assert_eq!(
            program_exited_only(
                &json!({ "service": "web", "lines": ["web's dev server failed after the edit: it does not answer"] })
            ),
            None
        );
        assert_eq!(program_exited_only(&Value::Null), None);
        assert_eq!(program_exited_only(&json!({ "service": "worker", "lines": ["worker failed after it was restarted on the edit: what it printed since the edit reads as an error"] })).unwrap()["service"], json!("worker"));
        assert_eq!(program_exited_only(&json!({ "lines": ["worker's program exited under its dev command (node --watch worker.js): Failed running 'worker.js'"] })).unwrap()["service"], json!("worker"));
        assert_eq!(
            program_exited_only(
                &json!({ "service": "api", "lines": ["api's pre-deploy command failed on this edit"] })
            ),
            None
        );
        let web = row(CheckGroup::Health, true, "web", "http", "/health", "200");
        let exited = json!({ "service": "worker", "said": said });
        let added = program_check(
            CheckAnswer {
                passed: 1,
                failed: 0,
                failures: None,
                results: Some(vec![web.clone()]),
                production: None,
            },
            &exited,
        );
        let rows: Vec<String> = added
            .results
            .as_ref()
            .unwrap()
            .iter()
            .map(|r| format!("{}:{}:{}", r.subject, r.what, r.ok))
            .collect();
        assert_eq!(
            (
                added.passed,
                added.failed,
                added.failures.clone().unwrap(),
                rows
            ),
            (
                1,
                1,
                vec![said.to_string()],
                vec![
                    "web:http:true".to_string(),
                    "worker:program:false".to_string()
                ]
            )
        );
        // The client's own failing row for the service is not doubled.
        let own = row(
            CheckGroup::Health,
            false,
            "worker",
            "program",
            "node --watch worker.js",
            said,
        );
        let kept = program_check(
            CheckAnswer {
                passed: 1,
                failed: 1,
                failures: Some(vec![format!("Health: worker: {said}")]),
                results: Some(vec![web.clone(), own.clone()]),
                production: None,
            },
            &exited,
        );
        assert_eq!(
            (
                kept.passed,
                kept.failed,
                kept.failures.unwrap().len(),
                kept.results.unwrap().len()
            ),
            (1, 1, 1, 2)
        );
        // A row that carries a line of the program's output says the daemon's sentence instead.
        let noisy = CheckRow {
            detail: "Restarting 'worker.js'".into(),
            ..own
        };
        let fixed = program_check(
            CheckAnswer {
                passed: 1,
                failed: 1,
                failures: None,
                results: Some(vec![web, noisy]),
                production: None,
            },
            &exited,
        );
        assert_eq!(fixed.results.unwrap()[1].detail, said);
    }
}
