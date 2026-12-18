//! The real [`Stack`]: what `/plan/up` (up.rs) asks of Docker, Compose, the builders and `state.json`: the guard, the
//! deployed images, the builds, the render and its writes, the listing, the three waves, cron, `state.applied`. The
//! order of those steps is up.rs's `bring_up`; each step's commands are here.
//!
//! The guard is installed through stack/guard.rs before anything is pulled, built or started: the plan's attached
//! services resolved, the rules installed with `nft -f` and read back.
//!
//! Every command goes through [`Exec`], so a test scripts Docker and reads back the exact commands.
//!
//! - A bring-up builds nothing when nothing its build reads changed (the build records: stack/reuse.rs). The Railpack
//!   frontend is asked for by tag on a bring-up (a re-apply's digest pin is the builder's). Railpack itself is
//!   `--railpack`, else on PATH, else fetched once (tools.rs).
//! - A wave is followed by stack/follow.rs until each key is ready or one fails (events, the container's own check
//!   before Docker's word, crash retries by the labelled policy, the dead-reference cut, the dev-command trial); its
//!   console lines and the events file's stages are up.rs's.
//! - The canvas page is stack/site.rs.
//! - `--env`/`--secret` arguments of a build come in name order (the plan's variables are a sorted map).

use super::base::lock::LockAnyway;
use indexmap::IndexMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use super::compose;
use super::docker::{self, Container, DockerRun, RunOut};
use super::plan::{BuildClone, BuildSpec, Builder, ContainerRow, LocalPlan, LocalService, pretty};
use super::up::{BuildOutcome, GuardOutcome, ImageCheck, Rendered, Stack, Wave, WaveOutcome};

/// The Railpack release the engine builds with, and its frontend image.
pub const RAILPACK_VERSION: &str = "0.44.0";
pub const RAILPACK_FRONTEND: &str = "ghcr.io/railwayapp/railpack-frontend:v0.44.0";
/// What a built image is fingerprinted by: its layers and its run configuration.
pub const PIN_FORMAT: &str = "{{json .RootFS.Layers}}\n{{json .Config}}";
/// The guard's nft table (stack/guard.rs owns it).
pub use guard::GUARD_TABLE;
/// A new container with no healthcheck must stay up this long to be ready.
pub const UNPROBED_SETTLE_MS: u64 = 1000;
/// How long pulling an image the environment deployed may take: ten minutes.
pub const PULL_TIMEOUT_MS: u64 = 600_000;

/// The seam to the machine (docker/exec.rs): every command of a bring-up goes through [`Exec`], so a test scripts
/// Docker and reads back the exact commands.
pub use super::docker::exec::{Cmd, Exec, RealExec};

use super::base::args::strings;

// ---------------------------------------------------------------------------------------------------------------
// Pure helpers.
// ---------------------------------------------------------------------------------------------------------------

/// What pulling or inspecting one image reference found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub reference: String,
    pub ok: bool,
    pub arch: Option<String>,
    pub error: Option<String>,
}

/// Docker's cause, without the reference and URL it repeats first.
pub fn first_line(text: Option<&str>) -> String {
    static DAEMON: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(r"(?i)^Error response from daemon:\s*")
    });
    static RESOLVE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(r#"failed to resolve reference "[^"]*":\s*"#)
    });
    static REQUEST: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| super::base::pattern::compile(r"failed to do request:\s*"));
    static URL: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| super::base::pattern::compile(r#""(https?://[^/"]+)/[^"]*""#));
    static CAUSE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(
            r"(?i)denied|unauthorized|not found|no such host|refused|timeout|manifest|bad (request|gateway)|certificate|no basic auth",
        )
    });
    let tidy = |line: &str| {
        let line = DAEMON.replace(line, "");
        let line = RESOLVE.replace_all(&line, "");
        let line = REQUEST.replace_all(&line, "");
        URL.replace_all(&line, "$1").trim().to_string()
    };
    let mut lines: Vec<String> = text
        .unwrap_or("")
        .trim()
        .split('\n')
        .map(tidy)
        .filter(|l| !l.is_empty())
        .collect();
    let line = match lines.iter().position(|l| CAUSE.is_match(l)) {
        Some(i) => lines.swap_remove(i),
        None => lines.pop().unwrap_or_default(),
    };
    if line.chars().count() > 180 {
        format!("{}…", line.chars().take(177).collect::<String>())
    } else {
        line
    }
}

/// The image a service runs, as an [`ImageCheck`]. `probes` holds the deployed reference first and, when that
/// was not enough, the plain tag. Pure.
pub fn choose_image(
    deployed_ref: &str,
    deployed_image: &str,
    probes: &[Probe],
    host_arch: &str,
    can_build: bool,
) -> ImageCheck {
    let pinned = probes.iter().find(|p| p.reference == deployed_ref);
    let tag = if deployed_ref == deployed_image {
        None
    } else {
        probes.iter().find(|p| p.reference == deployed_image)
    };
    let fits = |p: Option<&Probe>| {
        p.is_some_and(|p| p.ok && p.arch.as_deref().is_none_or(|a| a == host_arch))
    };
    if fits(pinned) {
        return ImageCheck::Use {
            image: deployed_ref.into(),
            reason: None,
        };
    }
    if let Some(pinned) = pinned.filter(|p| p.ok) {
        let arch = pinned.arch.clone().unwrap_or_default();
        if fits(tag) {
            return ImageCheck::Use {
                image: deployed_image.into(),
                reason: Some(format!(
                    "the deployed image is built for linux/{arch} and this machine is linux/{host_arch}; running {deployed_image}, the same tag built for this machine"
                )),
            };
        }
        return ImageCheck::Use {
            image: deployed_ref.into(),
            reason: Some(format!(
                "the deployed image is built for linux/{arch}; it runs emulated on this linux/{host_arch} machine"
            )),
        };
    }
    let why = Some(first_line(pinned.and_then(|p| p.error.as_deref())))
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "docker could not pull it".into());
    if tag.is_some_and(|t| t.ok) {
        return ImageCheck::Use {
            image: deployed_image.into(),
            reason: Some(format!(
                "the deployed image {deployed_ref} cannot be pulled here ({why}); running the tag {deployed_image}, which may be newer than what is deployed"
            )),
        };
    }
    if can_build {
        return ImageCheck::UseFallback(format!(
            "the image its deployment ran ({deployed_ref}) cannot be pulled here: {why}. Built from the working tree instead"
        ));
    }
    ImageCheck::Failed(format!(
        "the image its deployment ran ({deployed_ref}) cannot be pulled here: {why}. There is no code for it in this directory to build instead; name an image that can be pulled with --image"
    ))
}

/// The tag with a fingerprint of what the image is (its layers and run configuration, not
/// its build time) in place of its version.
pub fn pinned_tag(tag: &str, inspected: &str) -> String {
    let mut parts = inspected.splitn(2, '\n');
    let layers = parts.next().unwrap_or("").to_string();
    let config: Value =
        serde_json::from_str(parts.next().unwrap_or("{}").trim()).unwrap_or(json!({}));
    let env: Vec<Value> = config
        .get("Env")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| !e.as_str().unwrap_or("").starts_with("RAILPACK_BUILT_AT="))
        .collect();
    let field = |name: &str| config.get(name).cloned().unwrap_or(Value::Null);
    let text = Value::Array(vec![
        Value::String(layers),
        Value::Array(env),
        field("Entrypoint"),
        field("Cmd"),
        field("WorkingDir"),
        field("User"),
    ])
    .to_string();
    let fingerprint = super::base::hash::sha256_hex_n(text.as_bytes(), 12);
    static VERSION: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| super::base::pattern::compile(r":[^:/]+$"));
    format!("{}:{}", VERSION.replace(tag, ""), fingerprint)
}

/// Whether a build failed because its builder went away, not because of the code.
pub fn builder_went_away(output: &str) -> bool {
    static GONE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(
            r"(?i)frontend grpc server closed unexpectedly|rpc error: code = Unavailable|error reading from server: EOF|buildkit.*connection (refused|reset)",
        )
    });
    let tail: String = {
        let chars: Vec<char> = output.chars().collect();
        chars[chars.len().saturating_sub(4000)..].iter().collect()
    };
    GONE.is_match(&tail)
}

/// Compose's last line that names a failure, else its last line.
pub fn compose_said(output: &str) -> String {
    static FAILED: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        super::base::pattern::compile(r"(?i)error|failed|denied|not found|already")
    });
    let lines: Vec<&str> = output.trim().split('\n').collect();
    lines
        .iter()
        .rev()
        .find(|l| FAILED.is_match(l))
        .or(lines.last())
        .map(|l| l.to_string())
        .unwrap_or_default()
}

/// The arguments of one wave's `up`.
pub fn wave_args(wave: &Wave) -> Vec<String> {
    let mut args = strings(["up", "-d", "--no-deps", "--quiet-pull"]);
    if wave.remove_orphans {
        args.push("--remove-orphans".into());
    }
    for (key, n) in &wave.scale {
        args.push("--scale".into());
        args.push(format!("{key}={n}"));
    }
    args.extend(wave.keys.iter().cloned());
    args
}

fn row_of(c: &Container) -> ContainerRow {
    ContainerRow {
        id: c.id.clone(),
        service: c.service.clone(),
        name: c.name.clone(),
        state: c.state.clone(),
        health: c.health.clone(),
        exit_code: c.exit_code,
        config_hash: c.config_hash.clone(),
    }
}

fn tail_lines(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<String> = text.trim_end().split('\n').map(str::to_string).collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

// ---------------------------------------------------------------------------------------------------------------
// The stack.
// ---------------------------------------------------------------------------------------------------------------

/// Where a wave's container events come from: Docker's own stream for the project.
pub type EventsFor = Arc<dyn Fn(&str) -> Arc<dyn docker::EventSource> + Send + Sync>;
/// The id of the file the router serves, asked on its own port.
pub type RouterServing =
    Arc<dyn Fn(u32) -> futures_util::future::BoxFuture<'static, Option<String>> + Send + Sync>;
/// Told each time a wave has one service ready, and after how many crashes it came up.
pub type OnReady = Arc<dyn Fn(&str, Option<u32>) + Send + Sync>;
/// Told what each apply's guard install found (the daemon's guard record).
/// Fetches railpack and says where it put it (tools.rs `ensure_railpack`), or why it could not.
pub type RailpackFetch =
    Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, Result<String, String>> + Send + Sync>;
/// Told each apply that ended well: its Compose project and its cron services' schedules.
pub type OnApplied = Arc<dyn Fn(&str, &[compose::CronJob]) + Send + Sync>;
pub type GuardRecord = Arc<dyn Fn(&Result<guard::GuardState, String>) + Send + Sync>;

/// How the stack waits and what it reads of its surroundings; a test sets them outright.
#[derive(Clone)]
pub struct StackOptions {
    /// The longest a follower waits between two looks.
    pub poll: Duration,
    /// [`UNPROBED_SETTLE_MS`].
    pub settle: Duration,
    /// What the engine was started to block (`--block-network`, stack/guard.rs `blocked_here`): `None`, nothing.
    pub blocked: Option<guard::Blocked>,
    /// `--railpack`.
    pub railpack: Option<String>,
    /// Where railpack comes from when neither `--railpack` nor PATH has it: tools.rs `ensure_railpack` unless a
    /// test says otherwise.
    pub railpack_fetch: Option<RailpackFetch>,
    /// `--start-timeout` and `--start-timeout-scale`.
    pub start_timeout: Option<u64>,
    pub start_scale: u64,
    pub pull_timeout: Duration,
    /// Health asked by a connection to the container's address (Linux), not only in the container.
    pub direct: bool,
    /// How long a set is given where a dead reference can be why it never comes up.
    pub dead_reference_ms: i64,
    pub events: EventsFor,
    pub router_serving: RouterServing,
    /// How long the router is waited for to serve this render's file (15 s).
    pub router_wait: Duration,
    /// How long the router started early may take (a minute).
    pub early_timeout: Duration,
    pub on_ready: Option<OnReady>,
    pub guard_record: Option<GuardRecord>,
    /// Told the Compose project of each apply that ended well (the daemon's restart supervisor follows it).
    pub on_applied: Option<OnApplied>,
    /// Whether a build that is due first reads the machine's size and warns when it may not fit (machine.rs): on in
    /// the daemon, off in a test that scripts its commands.
    pub fit: bool,
    /// Whether the apply first asks Docker for its buildx and Compose plugins ([`plugins_missing`]): on in the
    /// daemon, off in a test that scripts its commands.
    pub plugins: bool,
    /// How an edit reaches each service, written on the plan before it is rendered (the dev loop's, handed in by
    /// the server). `None`: nothing is written.
    pub annotate: Option<super::up::Annotate>,
    /// Where bring-ups are said (Status's documents, handed in by the server). `None`: nowhere.
    pub publish: Option<Arc<dyn super::up::Publish>>,
}

/// No events at all: the follower lists every turn and reads restart counts without Docker's events.
#[cfg(test)]
pub struct NoEvents;

#[cfg(test)]
impl docker::EventSource for NoEvents {
    fn wait(&self, ms: u64) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
    fn drain(&self) -> Vec<docker::ContainerEvent> {
        Vec::new()
    }
    fn close(&self) {}
    fn live(&self) -> bool {
        false
    }
}

impl StackOptions {
    /// As the engine was started (`railway stack serve`'s flags).
    pub fn from_env() -> Self {
        let settings = super::base::settings::get();
        Self {
            poll: Duration::from_millis(1000),
            settle: Duration::from_millis(UNPROBED_SETTLE_MS),
            blocked: guard::blocked_here(),
            railpack: settings.railpack,
            railpack_fetch: None,
            start_timeout: settings.start_timeout,
            start_scale: settings.start_timeout_scale.unwrap_or(1),
            pull_timeout: Duration::from_millis(PULL_TIMEOUT_MS),
            direct: cfg!(target_os = "linux"),
            dead_reference_ms: follow::DEAD_REFERENCE_START_MS,
            events: Arc::new(|project: &str| {
                Arc::new(docker::ContainerEvents::new(project)) as Arc<dyn docker::EventSource>
            }),
            router_serving: Arc::new(|port: u32| {
                Box::pin(router_serving(port, ROUTER_ASK_TIMEOUT))
            }),
            router_wait: Duration::from_millis(15_000),
            early_timeout: Duration::from_secs(60),
            on_ready: None,
            guard_record: None,
            on_applied: None,
            fit: true,
            plugins: true,
            annotate: None,
            publish: None,
        }
    }
}

/// Everything the runtime keeps for one stack beyond its own handles, let go when that stack stops (`/down`, the
/// daemon's shutdown): its output watches (by the slug of its applied plan), its machine notes and its bring-ups.
pub fn forget(state_dir: &Path) {
    if let Ok(Some(plan)) = super::plan::read_applied_document(state_dir) {
        docker::forget_output_watches(&plan.slug);
    }
    super::machine::forget(state_dir);
    super::up::forget_jobs(state_dir);
}

/// How long the router is given to say which file it serves.
pub const ROUTER_ASK_TIMEOUT: Duration = Duration::from_millis(1500);
/// The most of the router's answer read: its head and a file id fit in a fraction of it.
const ROUTER_ANSWER_MOST: u64 = 64 * 1024;

/// The containers' network for `plan`: while networks are blocked (`--block-network`), the isolated resolvers and
/// the attached names resolved now through `run` (`getent`, up to 10 s a name, awaited).
pub async fn container_network(
    plan: &compose::plan::LocalPlan,
    run: &guard::GuardRun,
) -> compose::ContainerNetwork {
    let blocked = guard::blocked_here();
    let domains: Vec<(String, String)> = plan
        .attached
        .iter()
        .map(|a| (a.name.clone(), a.host.clone()))
        .collect();
    let attached = guard::resolve_attached(&domains, blocked.as_ref(), run).await;
    compose::container_network(plan, &attached, compose::isolated_dns(blocked.as_ref()))
}

/// `GET /_railway/router-file` on the router's own loopback port, as the feed asks it.
pub async fn router_serving(port: u32, timeout: Duration) -> Option<String> {
    let port = u16::try_from(port).ok()?;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let ask = async {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: {}\r\nConnection: close\r\n\r\n",
            compose::ROUTER_FILE_PATH,
            compose::PUBLIC_UNHELD_FEED
        );
        socket.write_all(request.as_bytes()).await.ok()?;
        let mut read = Vec::new();
        // The answer is a short file id: a router that sends more is cut at the cap, never held whole.
        (&mut socket)
            .take(ROUTER_ANSWER_MOST)
            .read_to_end(&mut read)
            .await
            .ok()?;
        Some(String::from_utf8_lossy(&read).into_owned())
    };
    let text = tokio::time::timeout(timeout, ask).await.ok()??;
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head
        .lines()
        .next()
        .is_some_and(|l| l.split_whitespace().nth(1) == Some("200"))
    {
        return None;
    }
    // A chunked body is the id between its size line and its end.
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body.lines().nth(1).unwrap_or("")
    } else {
        body
    };
    let id = body.trim();
    (id.len() == 12
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    .then(|| id.to_string())
}

/// What Docker lacks of the plugins the engine runs, in plain words, from the answers of `docker buildx version` and
/// `docker compose version`; `None` when both answered. Pure.
pub fn plugins_missing(buildx: &RunOut, compose: &RunOut) -> Option<String> {
    if let Some(error) = buildx.error.as_ref().filter(|_| buildx.status != 0) {
        return Some(format!("Docker could not be run: {error}"));
    }
    let mut said = Vec::new();
    if buildx.status != 0 {
        said.push("Docker's buildx plugin is missing; install docker-buildx-plugin.");
    }
    if compose.status != 0 {
        said.push("Docker's Compose plugin is missing; install docker-compose-plugin.");
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// The last render's Compose services, in order, and its long-running keys.
type LastRender = (IndexMap<String, Value>, Vec<String>);

pub struct DockerStack {
    exec: Arc<dyn Exec>,
    state_dir: PathBuf,
    options: StackOptions,
    /// The project the last render was of (`-p <slug>`).
    slug: StdMutex<Option<String>>,
    /// The ids of the project's containers at the last listing before the waves.
    before: StdMutex<HashSet<String>>,
    /// Whether that listing was read: a failed one is "not known", never "nothing was there", and
    /// every container of a changed service then needs a check newer than the change (stack/follow.rs).
    before_known: std::sync::atomic::AtomicBool,
    host_arch: tokio::sync::OnceCell<String>,
    builder: tokio::sync::OnceCell<Vec<String>>,
    /// Set once Docker was found with its buildx and Compose plugins: asked once a serve, and again only after a miss.
    plugins: tokio::sync::OnceCell<()>,
    railpack: tokio::sync::OnceCell<Result<String, String>>,
    /// The router started before the builds: awaited before the first wave.
    early: tokio::sync::Mutex<Option<tokio::task::JoinHandle<bool>>>,
    /// The id of the router's file as last rendered.
    router_file: StdMutex<Option<String>>,
    /// The project's containers at the listing before the waves.
    existing: StdMutex<Vec<Container>>,
    /// The last render: its services and its long-running keys (what the services wave starts).
    /// The cron services' schedules of the last render, told to `on_applied` when its apply ends well.
    cron_jobs: StdMutex<Vec<compose::CronJob>>,
    /// The last render's Compose services and its long-running keys.
    rendered: StdMutex<Option<LastRender>>,
    /// The services' containers created while the data wave waits for its health.
    created: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// The images this apply built or kept, by repository: pruned after the records.
    built: StdMutex<Vec<(String, String)>>,
    /// The prune of the last apply: the next build waits for it.
    tidying: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DockerStack {
    pub fn with(state_dir: impl Into<PathBuf>, exec: Arc<dyn Exec>, options: StackOptions) -> Self {
        Self {
            exec,
            state_dir: state_dir.into(),
            options,
            slug: StdMutex::new(None),
            before: StdMutex::new(HashSet::new()),
            before_known: std::sync::atomic::AtomicBool::new(true),
            host_arch: Default::default(),
            builder: Default::default(),
            plugins: Default::default(),
            railpack: Default::default(),
            early: Default::default(),
            router_file: StdMutex::new(None),
            existing: StdMutex::new(Vec::new()),
            rendered: StdMutex::new(None),
            cron_jobs: StdMutex::new(Vec::new()),
            created: Default::default(),
            built: StdMutex::new(Vec::new()),
            tidying: Default::default(),
        }
    }

    /// stack/guard.rs `GuardRun` over this stack's [`Exec`].
    fn guard_run(&self) -> guard::GuardRun {
        let exec = self.exec.clone();
        Arc::new(move |program: String, args: Vec<String>| {
            let exec = exec.clone();
            Box::pin(async move {
                let out = exec.run(Cmd::new(&program, args)).await;
                guard::Ran {
                    status: out.status,
                    stdout: out.stdout,
                    stderr: out.stderr,
                }
            })
        })
    }

    fn run_docker(&self) -> DockerRun {
        docker::over(self.exec.clone())
    }

    async fn docker(&self, args: Vec<String>) -> RunOut {
        self.exec.run(Cmd::docker(args)).await
    }

    fn compose_file(&self) -> PathBuf {
        self.state_dir.join("compose.json")
    }

    fn compose_for(&self, slug: &str) -> docker::Compose {
        docker::Compose::with_run(
            slug,
            self.compose_file().to_string_lossy(),
            self.run_docker(),
        )
    }

    fn compose(&self) -> Result<docker::Compose, String> {
        let slug = self
            .slug
            .lock_anyway()
            .clone()
            .ok_or("nothing has been rendered yet")?;
        Ok(self.compose_for(&slug))
    }

    /// Docker's CPU architecture, asked once.
    async fn host_arch(&self) -> String {
        self.host_arch
            .get_or_init(|| async {
                let out = self
                    .docker(strings(["version", "--format", "{{.Server.Arch}}"]))
                    .await;
                Some(out.stdout.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| {
                        if cfg!(target_arch = "aarch64") {
                            "arm64".into()
                        } else {
                            "amd64".into()
                        }
                    })
            })
            .await
            .clone()
    }

    /// Pulls `reference` unless it is here already, and says what it is.
    async fn probe(&self, reference: &str) -> Probe {
        let here = self
            .docker(vec![
                "image".into(),
                "inspect".into(),
                reference.into(),
                "--format".into(),
                "{{.Architecture}}".into(),
            ])
            .await;
        if here.status == 0 {
            return Probe {
                reference: reference.into(),
                ok: true,
                arch: Some(here.stdout.trim().to_string()),
                error: None,
            };
        }
        let mut pull = Cmd::docker(vec!["pull".into(), "--quiet".into(), reference.into()]);
        pull.timeout = Some(self.options.pull_timeout);
        let pulled = self.exec.run(pull).await;
        if pulled.status != 0 {
            return Probe {
                reference: reference.into(),
                ok: false,
                arch: None,
                error: Some(format!("{}{}", pulled.stdout, pulled.stderr)),
            };
        }
        let arch = self
            .docker(vec![
                "image".into(),
                "inspect".into(),
                reference.into(),
                "--format".into(),
                "{{.Architecture}}".into(),
            ])
            .await;
        Probe {
            reference: reference.into(),
            ok: true,
            arch: (arch.status == 0).then(|| arch.stdout.trim().to_string()),
            error: None,
        }
    }

    /// `--railpack`, else `railpack` on PATH, else the pinned release, fetched
    /// once into `~/.cache/railway/bin/v<version>` by tools.rs `ensure_railpack`.
    async fn railpack(&self) -> Result<String, String> {
        self.railpack
            .get_or_init(|| async {
                if let Some(path) = &self.options.railpack {
                    return Ok(path.clone());
                }
                let found = self.exec.run(Cmd::new("railpack", strings(["--version"]))).await;
                if found.status == 0 {
                    // Kept as the absolute path it was found at (never from a relative PATH entry).
                    return Ok(super::base::launch::find_program("railpack")
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "railpack".to_string()));
                }
                let fetched = match &self.options.railpack_fetch {
                    Some(fetch) => fetch().await,
                    None => super::tools::ensure_railpack()
                        .await
                        .map(|p| p.to_string_lossy().into_owned()),
                };
                fetched.map_err(|why| format!("railpack {RAILPACK_VERSION} is not on PATH (and --railpack names none), and it could not be fetched: {why}"))
            })
            .await
            .clone()
    }

    /// Docker's own builder when it has the containerd image store, else the engine's own buildx builder.
    async fn builder(&self) -> Vec<String> {
        self.builder
            .get_or_init(|| async {
                let driver = self
                    .docker(strings(["info", "--format", "{{.DriverStatus}}"]))
                    .await
                    .stdout;
                if driver.contains("io.containerd.snapshotter") {
                    return Vec::new();
                }
                if self
                    .docker(strings(["buildx", "inspect", super::plan::BUILDER_NAME]))
                    .await
                    .status
                    != 0
                {
                    self.docker(strings([
                        "buildx",
                        "create",
                        "--name",
                        super::plan::BUILDER_NAME,
                        "--driver",
                        "docker-container",
                    ]))
                    .await;
                }
                strings(["--builder", super::plan::BUILDER_NAME])
            })
            .await
            .clone()
    }

    /// The tag with the built image's fingerprint, pinned to it.
    async fn pin(&self, tag: &str) -> Option<String> {
        let inspect = self
            .docker(vec![
                "image".into(),
                "inspect".into(),
                tag.into(),
                "--format".into(),
                PIN_FORMAT.into(),
            ])
            .await;
        if inspect.status != 0 {
            return None;
        }
        let pinned = pinned_tag(tag, inspect.stdout.trim_end());
        (self
            .docker(vec!["tag".into(), tag.into(), pinned.clone()])
            .await
            .status
            == 0)
            .then_some(pinned)
    }

    /// The services that are deployed anew by this render.
    async fn changed(&self) -> HashSet<String> {
        let Some((services, _)) = self.rendered.lock_anyway().clone() else {
            return HashSet::new();
        };
        let applied = self.applied_services().await;
        super::plan::diff_applied(applied.as_ref(), &services)
            .iter()
            .filter(|c| super::plan::redeploys(c))
            .map(|c| c.service.clone())
            .collect()
    }

    /// Compose hands a replaced container the volumes of the one before it, and the directories a
    /// dev-mode service keeps from its image (its dependencies) are volumes of the container's own: one that is being
    /// redeployed is removed with them first (`docker stop -t 3` in the services wave, then `docker rm -f -v`), so
    /// they are filled from the image it now runs.
    async fn renew_kept_volumes(&self, plan: &LocalPlan, wave: &Wave) {
        let changed = self.changed().await;
        let owner_of = |key: &str| -> String {
            if wave.index == 1 {
                super::plan::predeploy_owner(key).to_string()
            } else {
                key.to_string()
            }
        };
        let stale: Vec<String> = self
            .existing
            .lock_anyway()
            .iter()
            .filter(|row| wave.keys.contains(&row.service))
            .filter(|row| {
                plan.service_by_key(&owner_of(&row.service))
                    .and_then(|s| s.dev.as_ref())
                    .is_some_and(|d| !d.keep.is_empty())
            })
            .filter(|row| {
                changed.contains(&row.service)
                    || (wave.index == 1 && changed.contains(&owner_of(&row.service)))
            })
            .map(|row| row.id.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        let services: Vec<String> = self
            .existing
            .lock_anyway()
            .iter()
            .filter(|row| stale.contains(&row.id))
            .map(|row| owner_of(&row.service))
            .collect();
        if wave.index == 2 {
            let mut stop = strings(["stop", "-t", "3"]);
            stop.extend(stale.iter().cloned());
            self.docker(stop).await;
        }
        let mut remove = strings(["rm", "-f", "-v"]);
        remove.extend(stale);
        self.docker(remove).await;
        self.remove_old_kept_volumes(plan, &services).await;
    }

    /// The kept volumes of an image a service no longer runs (compose.rs `kept_volumes` names them for it): removed
    /// once its containers are, so a dependency change leaves no volume behind. One still in use stays.
    async fn remove_old_kept_volumes(&self, plan: &LocalPlan, services: &[String]) {
        let mut current: HashSet<String> = HashSet::new();
        let mut keys: Vec<&str> = Vec::new();
        for service in services.iter().filter_map(|k| plan.service_by_key(k)) {
            if keys.contains(&service.key.as_str()) {
                continue;
            }
            keys.push(&service.key);
            current.extend(
                compose::kept_volumes(service)
                    .into_iter()
                    .map(|(v, _)| format!("{}_{v}", plan.slug)),
            );
        }
        for key in keys {
            let listed = self
                .docker(vec![
                    "volume".into(),
                    "ls".into(),
                    "-q".into(),
                    "--filter".into(),
                    format!("label=com.docker.compose.project={}", plan.slug),
                    "--filter".into(),
                    format!("label={}={key}", compose::KEPT_LABEL),
                ])
                .await;
            if listed.status != 0 {
                continue;
            }
            let old: Vec<String> = listed
                .stdout
                .split('\n')
                .map(str::trim)
                .filter(|v| !v.is_empty() && !current.contains(*v))
                .map(String::from)
                .collect();
            if !old.is_empty() {
                let mut remove = strings(["volume", "rm"]);
                remove.extend(old);
                self.docker(remove).await;
            }
        }
    }

    /// The services' containers are CREATED (not started) while the data wave waits for its
    /// health, for each service of the services wave that has no container at all.
    fn early_create(&self, plan: &LocalPlan) -> Option<Cmd> {
        let (_, long_running) = self.rendered.lock_anyway().clone()?;
        let existing = self.existing.lock_anyway().clone();
        let keys: Vec<String> = long_running
            .into_iter()
            .filter(|k| !plan.is_data(k) && !existing.iter().any(|r| &r.service == k))
            .collect();
        if keys.is_empty() {
            return None;
        }
        let compose = self.compose().ok()?;
        let mut args = compose.base();
        args.extend(strings(["create", "--quiet-pull"]));
        for key in &keys {
            if let Some(service) = plan.service_by_key(key).filter(|s| s.cron.is_none()) {
                args.extend(["--scale".to_string(), format!("{key}={}", service.replicas)]);
            }
        }
        args.extend(keys);
        Some(Cmd::docker(args))
    }

    /// The image's working directory and its entries (one short container, no network).
    async fn read_image_facts(&self, image: &str) -> Option<reuse::App> {
        let inspected = self
            .docker(vec![
                "image".into(),
                "inspect".into(),
                image.into(),
                "--format".into(),
                "{{.Config.WorkingDir}}".into(),
            ])
            .await;
        let dir = if inspected.status == 0 {
            inspected.stdout.trim().to_string()
        } else {
            String::new()
        };
        if dir.is_empty() || dir == "/" {
            return None;
        }
        let listed = self
            .docker(strings([
                "run",
                "--rm",
                "--network",
                "none",
                "--entrypoint",
                "/bin/sh",
                image,
                "-c",
                "ls -A1p",
            ]))
            .await;
        (listed.status == 0).then(|| reuse::App {
            dir,
            entries: listed
                .stdout
                .split('\n')
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect(),
        })
    }

    /// The image this service already has when nothing its build reads has changed since
    /// it was built (in dev mode, nothing that forces a build); a new start command on a Railpack image restamped on
    /// the same layers. `None`: a build is due. Writes nothing to the build log.
    async fn reuse_build(
        &self,
        service: &LocalService,
        build: &BuildSpec,
        started: Instant,
    ) -> Option<BuildOutcome> {
        if !Path::new(&build.context).exists() {
            return None;
        }
        let record = reuse::read_record(&self.state_dir, &service.key)?;
        let inputs = reuse::build_inputs(service, build);
        let verdict =
            reuse::reuse_verdict(Some(&record), Some(&inputs), build, service.dev.is_some());
        let image = match &verdict {
            reuse::Reuse::Build => return None,
            reuse::Reuse::Image(image) | reuse::Reuse::Restamp { image, .. } => image.clone(),
        };
        if self
            .docker(vec![
                "image".into(),
                "inspect".into(),
                image.clone(),
                "--format".into(),
                "{{.Id}}".into(),
            ])
            .await
            .status
            != 0
        {
            return None;
        }
        let ms = || started.elapsed().as_millis() as u64;
        match verdict {
            reuse::Reuse::Restamp { image, start } => {
                let mut stamp = Cmd::docker(strings([
                    "buildx",
                    "build",
                    "--load",
                    "--provenance=false",
                    "-t",
                    build.tag.as_str(),
                    "-",
                ]));
                stamp.stdin = Some(reuse::restamp_dockerfile(&image, &start));
                if self.exec.run(stamp).await.status != 0 {
                    return None;
                }
                let pinned = self.pin(&build.tag).await?;
                // The layers are the recorded image's: the record keeps the fingerprint of the tree they were built
                // from. A dev service is restamped while
                // only what forces a build is the same; with the tree's fingerprint on old layers, a check's production
                // copy would reuse an image older than the source.
                let kept = reuse::BuildInputs {
                    fingerprint: record.fingerprint.clone(),
                    dev_fingerprint: inputs.dev_fingerprint.clone(),
                    variables: inputs.variables.clone(),
                };
                reuse::remember_build(&self.state_dir, service, build, &kept, &pinned, record.app);
                Some(BuildOutcome {
                    ok: true,
                    image: Some(pinned),
                    cached: false,
                    ms: ms(),
                    lines: Vec::new(),
                })
            }
            _ => {
                // The image's facts, asked for every built service in dev mode after the builds: a record written
                // before it kept the image's facts has none, and without them
                // nothing is kept from the image over the mounted source (its node_modules hidden, the dev command
                // falls back). They are read from the image once and kept in its record.
                if record.app.is_none()
                    && service.dev.is_some()
                    && let Some(app) = self.read_image_facts(&image).await
                {
                    reuse::keep_image_facts(&self.state_dir, &service.key, &image, app);
                }
                Some(BuildOutcome {
                    ok: true,
                    image: Some(image),
                    cached: true,
                    ms: ms(),
                    lines: Vec::new(),
                })
            }
        }
    }

    fn read_state(&self) -> serde_json::Map<String, Value> {
        super::base::file::read_json(&self.state_dir.join("state.json")).unwrap_or_default()
    }

    async fn last_lines(&self, run: &DockerRun, name: &str) -> Vec<String> {
        // A crash loop repeats itself; each distinct line once, the last 12.
        static STAMP: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| super::base::pattern::compile(r#""t":\{[^}]*\},?"#));
        let text = docker::container_logs(run, name, 40).await;
        let mut seen: Vec<String> = Vec::new();
        for line in text
            .split('\n')
            .map(|l| STAMP.replace(l, "").to_string())
            .filter(|l| !l.is_empty())
        {
            if !seen.contains(&line) {
                seen.push(line);
            }
        }
        seen[seen.len().saturating_sub(12)..].to_vec()
    }
}

#[async_trait]
impl Stack for DockerStack {
    fn publisher(&self) -> Option<Arc<dyn super::up::Publish>> {
        self.options.publish.clone()
    }

    fn annotate(&self, state_dir: &Path, plan: &mut LocalPlan, mode: super::types::PlanMode) {
        if let Some(annotate) = &self.options.annotate {
            annotate(state_dir, plan, mode);
        }
    }

    /// The guard for the plan's attached services, through stack/guard.rs: with nothing blocked nothing is run
    /// (`none`); else the rules are installed from a file (`nft -f`) and read back (`nft list table inet
    /// railway_stack_guard`), `on` only when the kernel holds them, and an `Err` that says so when it does not. Every
    /// `nft` and `getent` goes through [`Exec`].
    async fn ensure_guard(&self, plan: &LocalPlan) -> Result<GuardOutcome, String> {
        let run = self.guard_run();
        let blocked = self.options.blocked.as_ref();
        let domains: Vec<(String, String)> = plan
            .attached
            .iter()
            .map(|a| (a.name.clone(), a.host.clone()))
            .collect();
        let attached = guard::resolve_attached(&domains, blocked, &run).await;
        let answer = guard::ensure_guard(&attached, blocked, &run)
            .await
            .map_err(|error| error.to_string());
        if let Some(record) = &self.options.guard_record {
            record(&answer);
        }
        let state = answer?;
        Ok(GuardOutcome {
            state: state.state,
            detail: state.detail,
            attached: state.attached,
        })
    }

    /// `docker buildx version` and `docker compose version`, side by side, until both answer: one ask a serve.
    async fn docker_ready(&self) -> Result<(), String> {
        if !self.options.plugins {
            return Ok(());
        }
        self.plugins
            .get_or_try_init(|| async {
                let (buildx, compose) = tokio::join!(
                    self.docker(strings(["buildx", "version"])),
                    self.docker(strings(["compose", "version"]))
                );
                match plugins_missing(&buildx, &compose) {
                    Some(missing) => Err(missing),
                    None => Ok(()),
                }
            })
            .await
            .map(|_| ())
    }

    /// The deployed image of one service, probed. A service with no deployed image is not probed: Compose pulls it in
    /// its wave (`--quiet-pull`).
    async fn check_image(&self, service: &LocalService) -> ImageCheck {
        let Some(deployed) = &service.deployed else {
            return ImageCheck::Ready;
        };
        let host = self.host_arch().await;
        let mut probes = vec![self.probe(&deployed.reference).await];
        let first = probes[0].clone();
        if deployed.reference != deployed.image
            && (!first.ok || first.arch.as_deref().is_some_and(|a| a != host))
        {
            probes.push(self.probe(&deployed.image).await);
        }
        match choose_image(
            &deployed.reference,
            &deployed.image,
            &probes,
            &host,
            service.fallback.is_some(),
        ) {
            ImageCheck::Use {
                image,
                reason: None,
            } if image == service.image => ImageCheck::Ready,
            other => other,
        }
    }

    /// The image already built when nothing its build reads changed; else, when a build is due, the build and its pin.
    async fn build(&self, service: &LocalService, build: &BuildSpec) -> BuildOutcome {
        self.build_pinned(service, build, false).await
    }

    async fn build_pinned(
        &self,
        service: &LocalService,
        build: &BuildSpec,
        pin_frontend: bool,
    ) -> BuildOutcome {
        // A prune that lists a repository's tags after this build pinned its new one would remove
        // that tag before Compose used it, so a build waits for the last apply's prune to end.
        if let Some(tidying) = self.tidying.lock().await.take() {
            let _ = tidying.await;
        }
        let outcome = self.build_now(service, build, pin_frontend).await;
        if let Some(image) = outcome.image.clone().filter(|_| outcome.ok) {
            static VERSION: std::sync::LazyLock<Regex> =
                std::sync::LazyLock::new(|| super::base::pattern::compile(r":[^:/]+$"));
            self.built
                .lock_anyway()
                .push((VERSION.replace(&build.tag, "").into_owned(), image));
        }
        outcome
    }

    /// `state.json` saved, then the tidy: each built repository's older tags dropped ([`prune_images`]), in the
    /// background; the next build waits for it.
    async fn save_applied(&self, services: &IndexMap<String, Value>) -> Result<(), String> {
        let mut state = self.read_state();
        state.insert(
            "applied".into(),
            serde_json::to_value(services).map_err(|e| e.to_string())?,
        );
        compose::write_state_file(
            &self.state_dir,
            "state.json",
            &pretty(&Value::Object(state)),
            0o600,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())?;
        if let (Some(on_applied), Some(slug)) =
            (&self.options.on_applied, self.slug.lock_anyway().clone())
        {
            let jobs = self.cron_jobs.lock_anyway().clone();
            on_applied(&slug, &jobs);
        }
        let built = std::mem::take(&mut *self.built.lock_anyway());
        if !built.is_empty() {
            let exec = self.exec.clone();
            *self.tidying.lock().await = Some(tokio::spawn(async move {
                for (repository, keep) in built {
                    prune_images(exec.as_ref(), &repository, &[keep]).await;
                }
            }));
        }
        Ok(())
    }
    /// The render, and apply's writes.
    async fn render(&self, plan: &LocalPlan) -> Result<Rendered, String> {
        std::fs::create_dir_all(&self.state_dir).map_err(|e| e.to_string())?;
        let env = compose::RenderEnv::read(&self.state_dir);
        let network = container_network(plan, &self.guard_run()).await;
        let rendered = compose::render(plan, &env, &network);
        let write = |name: &str, text: &str, mode: u32| {
            compose::write_state_file(&self.state_dir, name, text, mode)
                .map_err(|e| format!("{name}: {e}"))
        };
        write("compose.json", &rendered.compose.to_text()?, 0o600)?;
        write("router/Caddyfile", &rendered.caddyfile, 0o600)?;
        write("router/site/index.html", &site::render_site(plan), 0o644)?;
        std::fs::create_dir_all(self.state_dir.join("cron")).map_err(|e| e.to_string())?;
        *self.cron_jobs.lock_anyway() = rendered.cron_jobs.clone();
        *self.router_file.lock_anyway() = compose::router_file_id(&rendered.caddyfile);
        *self.slug.lock_anyway() = Some(plan.slug.clone());
        let services: IndexMap<String, Value> = rendered
            .compose
            .services
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    serde_json::to_value(v).unwrap_or(Value::Null),
                )
            })
            .collect();
        *self.rendered.lock_anyway() = Some((services.clone(), rendered.long_running.clone()));
        Ok(Rendered {
            services,
            long_running: rendered.long_running,
            one_shot: rendered.one_shot,
            cron: rendered.cron,
        })
    }

    /// By label, so it works before the file is written. A listing that failed is
    /// an error in words (not known), never an empty list: `before` is then not known either.
    async fn containers(&self, slug: &str) -> Result<Vec<ContainerRow>, String> {
        let listed = docker::containers_listed(&self.run_docker(), slug).await;
        self.before_known
            .store(listed.is_some(), std::sync::atomic::Ordering::SeqCst);
        let Some(rows) = listed else {
            return Err(docker::NOT_LISTED.into());
        };
        *self.before.lock_anyway() = rows.iter().map(|r| r.id.clone()).collect();
        *self.existing.lock_anyway() = rows.clone();
        Ok(rows.iter().map(row_of).collect())
    }

    /// `docker rm -f <ids>`.
    async fn remove_containers(&self, ids: &[String]) -> Result<(), String> {
        let mut args = strings(["rm", "-f"]);
        args.extend(ids.iter().cloned());
        let out = self.docker(args).await;
        if out.status == 0 {
            Ok(())
        } else {
            Err(out.stderr.trim().to_string())
        }
    }

    /// `compose up -d --no-deps --quiet-pull [--remove-orphans] --scale k=n … keys`, then
    /// `follow`. The `up` is awaited before the wave is followed (`up -d` returns once its containers are started;
    /// it does not wait for health).
    async fn run_wave(&self, plan: &LocalPlan, wave: &Wave) -> WaveOutcome {
        let compose = match self.compose() {
            Ok(compose) => compose,
            Err(error) => {
                return WaveOutcome {
                    ok: false,
                    key: wave.keys.first().cloned(),
                    reason: Some(error),
                    lines: vec![],
                    health: None,
                };
            }
        };
        // The router started early is up (or its attempt over) before anything is started.
        if let Some(early) = self.early.lock().await.take() {
            let _ = early.await;
        }
        // One Compose command at a time on the project: a later wave waits for the early create.
        if wave.index > 0 {
            if let Some(created) = self.created.lock().await.take() {
                let _ = created.await;
            }
            self.renew_kept_volumes(plan, wave).await;
        }
        let create = if wave.index == 0 {
            self.early_create(plan)
        } else {
            None
        };
        // In the services wave, each service whose dev command has not come up healthy
        // before (`S/dev.json` `proven` says which have).
        let trial: HashSet<String> = if wave.index == 2 {
            let proven = dev_state::read_dev_state(&self.state_dir)
                .proven
                .unwrap_or_default();
            plan.services
                .iter()
                .filter_map(|s| {
                    s.dev
                        .as_ref()
                        .and_then(|d| d.command.as_ref())
                        .filter(|c| proven.get(&s.name).map(String::as_str) != Some(c.as_str()))
                        .map(|_| s.key.clone())
                })
                .collect()
        } else {
            HashSet::new()
        };
        self.follow_wave_then(plan, wave, &compose, wave_args(wave), create, trial)
            .await
    }

    /// Started in the background: the router before anything is built, so the feed it serves is reachable from the
    /// first moment of a first bring-up. The Caddyfile, the canvas page (if there is none) and `compose.json` (if there
    /// is none) are written, then `docker compose -p <slug> -f compose.early.json up -d --no-deps --quiet-pull
    /// railway-router`, bounded at a minute. Nothing when the router runs already.
    async fn serve_early(&self, plan: &LocalPlan) {
        let shared = plan.clone();
        let _ = std::fs::create_dir_all(&self.state_dir);
        let key = shared.router.key.clone();
        // A listing that failed is not known: no early router this time (the apply's own waves start it).
        let Some(rows) = docker::containers_listed(&self.run_docker(), &plan.slug).await else {
            return;
        };
        if rows
            .iter()
            .any(|r| r.service == key && r.state == "running")
        {
            return;
        }
        let env = compose::RenderEnv::read(&self.state_dir);
        // Rendered before the apply has decided any dev mode, so a compose.json written now says what runs is the
        // production image, never the dev servers the apply has not started (seen in testing: /state.modes
        // said the final modes from 36 s, before the apply had written its own file).
        let mut shared = shared;
        for service in shared.services.iter_mut() {
            service.dev = None;
        }
        let network = container_network(&shared, &self.guard_run()).await;
        let rendered = compose::render(&shared, &env, &network);
        let Some(router) = rendered.compose.services.get(&key).cloned() else {
            return;
        };
        let write = |name: &str, text: &str, mode: u32| {
            compose::write_state_file(&self.state_dir, name, text, mode).is_ok()
        };
        if !write("router/Caddyfile", &rendered.caddyfile, 0o600) {
            return;
        }
        if !self.state_dir.join("router/site/index.html").exists() {
            write("router/site/index.html", &site::render_site(&shared), 0o644);
        }
        if !self.state_dir.join("compose.json").exists()
            && let Ok(text) = rendered.compose.to_text()
        {
            write("compose.json", &text, 0o600);
        }
        // `{ name, services: { <router key>: … } }`, as JSON.stringify(…, null, 2) writes it.
        #[derive(serde::Serialize)]
        struct Early<'a> {
            name: &'a str,
            services: IndexMap<String, compose::ComposeService>,
        }
        let early = Early {
            name: &rendered.compose.name,
            services: [(key.clone(), router)].into_iter().collect(),
        };
        let Ok(early_text) = serde_json::to_string_pretty(&early).map(|t| format!("{t}\n")) else {
            return;
        };
        if !write("compose.early.json", &early_text, 0o600) {
            return;
        }
        let file = self
            .state_dir
            .join("compose.early.json")
            .to_string_lossy()
            .into_owned();
        let mut cmd = Cmd::docker(vec![
            "compose".into(),
            "-p".into(),
            plan.slug.clone(),
            "-f".into(),
            file,
            "up".into(),
            "-d".into(),
            "--no-deps".into(),
            "--quiet-pull".into(),
            key,
        ]);
        cmd.timeout = Some(self.options.early_timeout);
        let exec = self.exec.clone();
        *self.early.lock().await =
            Some(tokio::spawn(async move { exec.run(cmd).await.status == 0 }));
    }

    /// Nothing is called ready before the router serves
    /// the file of this render; asked every 150 ms for 15 s at most, then said and gone on.
    async fn router_took_up(&self, plan: &LocalPlan) -> Option<String> {
        let file = self.router_file.lock_anyway().clone()?;
        let began = Instant::now();
        loop {
            let serving = (self.options.router_serving)(plan.router.port as u32).await;
            if serving.as_deref() == Some(file.as_str()) {
                return None;
            }
            let ms = began.elapsed();
            if ms >= self.options.router_wait {
                let what = if serving.is_some() {
                    "it still serves the one before"
                } else {
                    "it does not say which it serves"
                };
                return Some(format!(
                    "router has not taken up its new file after {} s ({what}): for a moment its addresses may answer as before this up",
                    (ms.as_millis() as f64 / 1000.0).round() as i64
                ));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// `compose create <cron keys>`.
    async fn create_cron(&self, keys: &[String]) -> Result<(), String> {
        let compose = self.compose()?;
        let mut args: Vec<&str> = vec!["create"];
        args.extend(keys.iter().map(String::as_str));
        let out = compose.run(&args).await;
        if out.status == 0 {
            Ok(())
        } else {
            Err(out.stderr.trim().to_string())
        }
    }

    /// `compose config --hash <key>`: `<key> <hash>`.
    async fn config_hash(&self, key: &str) -> Option<String> {
        let out = self.compose().ok()?.run(&["config", "--hash", key]).await;
        if out.status != 0 {
            return None;
        }
        out.stdout
            .lines()
            .find_map(|l| {
                l.split_once(' ')
                    .filter(|(k, _)| *k == key)
                    .map(|(_, h)| h.trim().to_string())
            })
            .filter(|h| !h.is_empty())
    }

    async fn container_env(&self, container: &str) -> Option<Vec<String>> {
        let out = self
            .docker(vec![
                "inspect".into(),
                "--format".into(),
                "{{json .Config.Env}}".into(),
                container.into(),
            ])
            .await;
        if out.status != 0 {
            return None;
        }
        serde_json::from_str(out.stdout.trim()).ok()
    }

    /// `state.json`'s `applied`.
    async fn applied_services(&self) -> Option<IndexMap<String, Value>> {
        let applied = self.read_state().remove("applied")?;
        serde_json::from_value(applied).ok()
    }
}

/// This repository's tags from earlier builds dropped, but for `keep`, `:latest` and
/// `:<none>`.
pub async fn prune_images(exec: &dyn Exec, repository: &str, keep: &[String]) {
    let listed = exec
        .run(Cmd::docker(vec![
            "images".into(),
            repository.into(),
            "--format".into(),
            "{{.Repository}}:{{.Tag}}".into(),
        ]))
        .await;
    for tag in listed.stdout.split('\n') {
        if !tag.is_empty()
            && !keep.iter().any(|k| k == tag)
            && !tag.ends_with(":latest")
            && !tag.ends_with(":<none>")
        {
            exec.run(Cmd::docker(vec!["rmi".into(), tag.into()])).await;
        }
    }
}

impl DockerStack {
    /// A build is due; said BEFORE it starts when it may not fit (machine.rs `build_fit_warning`):
    /// a machine reporting under 3,000 MB with services already running, or carrying an agent's host. Never a
    /// refusal. Kept for `/state.machine.warning` while the build is in hand.
    async fn fit_warning(&self) {
        if super::machine::elsewhere_due() {
            let ask = Cmd {
                timeout: Some(Duration::from_secs(5)),
                ..Cmd::docker(
                    super::machine::DOCKER_INFO_ARGS
                        .iter()
                        .map(|a| a.to_string())
                        .collect(),
                )
            };
            let said = self.exec.run(ask).await;
            super::machine::remember_elsewhere(if said.status == 0 { &said.stdout } else { "" });
        }
        let mut warning = None;
        if let Some(machine) = super::machine::machine_facts()
            .filter(|m| m.memory_mb < super::machine::SMALL_MACHINE_MB)
        {
            let slug = self.slug.lock_anyway().clone();
            let running = match slug {
                Some(slug) => match docker::containers_listed(&self.run_docker(), &slug).await {
                    Some(rows) => rows
                        .iter()
                        .filter(|c| c.state == "running" && c.service != compose::ROUTER_KEY)
                        .map(|c| c.service.clone())
                        .collect::<HashSet<_>>()
                        .len(),
                    // Not known (the listing failed): the warning on record is left as it is this time.
                    None => return,
                },
                None => 0,
            };
            // The engine keeps no record of an agent host in the machine.
            let host = false;
            warning = super::machine::build_fit_warning(
                Some(machine.memory_mb),
                running,
                super::machine::where_default(),
                host,
            );
            if let Some(warning) = &warning {
                eprintln!("  memory  {warning}");
            }
        }
        super::machine::set_fit_warning(&self.state_dir, warning);
    }

    /// The build itself: the image reused, else built.
    async fn build_now(
        &self,
        service: &LocalService,
        build: &BuildSpec,
        pin_frontend: bool,
    ) -> BuildOutcome {
        let started = Instant::now();
        // Nothing the build reads changed since its image was built: no build, and the log is not touched.
        if let Some(kept) = self.reuse_build(service, build, started).await {
            return kept;
        }
        // What the build reads, fingerprinted as it is when the build starts (computed once per build and
        // kept for its record): an edit made while the build runs is not in the image, so the record
        // must not say it is. Taken after the build, the record would call an image of the older tree current, and a
        // check's production copy would reuse it ("already built, reused") without the edit.
        let inputs = reuse::build_inputs(service, build);
        if self.options.fit {
            self.fit_warning().await;
        }
        let dir = self.state_dir.join("build");
        let _ = std::fs::create_dir_all(&dir);
        let log = BuildLog::start(dir.join(format!("{}.log", service.key)));
        if let Some(clone) = &build.clone
            && self.clone_source(clone, &log).await.is_err()
        {
            return log.failed(started);
        }
        if !Path::new(&build.context).exists() {
            log.note(&format!(
                "Build directory does not exist: {}\n",
                build.context
            ));
            return log.failed(started);
        }
        // Railway makes a service's variables available to its build.
        let env: Vec<(String, String)> = service
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect();
        let context = PathBuf::from(&build.context);
        let code = match build.builder {
            Builder::Dockerfile => self.dockerfile_build(build, &context, &env, &log).await,
            _ => match self
                .railpack_build(service, build, &env, &inputs, pin_frontend, &dir, &log)
                .await
            {
                Ok(code) => code,
                Err(()) => return log.failed(started),
            },
        };
        if code != 0 {
            return log.failed(started);
        }
        let Some(image) = self.pin(&build.tag).await else {
            log.note(&format!(
                "\nthe image {} was built but could not be tagged by what it is\n",
                build.tag
            ));
            return log.failed(started);
        };
        // The record of this image, its working directory read once per image.
        let record = reuse::read_record(&self.state_dir, &service.key);
        let cached = record.as_ref().map(|r| r.image.as_str()) == Some(image.as_str());
        let app = match record.and_then(|r| if cached { r.app } else { None }) {
            Some(app) => Some(app),
            None => self.read_image_facts(&image).await,
        };
        reuse::remember_build(&self.state_dir, service, build, &inputs, &image, app);
        BuildOutcome {
            ok: true,
            image: Some(image),
            cached,
            ms: started.elapsed().as_millis() as u64,
            lines: Vec::new(),
        }
    }

    /// Clones a service's repository where it is not checked out yet (`github("owner/repo")`). `Err`: said in the
    /// log.
    async fn clone_source(&self, clone: &BuildClone, log: &BuildLog) -> Result<(), ()> {
        // The plan may come from a caller: its clone lands only in this stack's own `sources` directory, one plain
        // name deep, and names a GitHub repository as `owner/name`.
        if !self.clone_is_ours(clone) {
            log.note(&format!(
                "\ngithub(\"{}\") cannot be cloned to {}: a clone goes to {} under a plain name, from an owner/name repository.\n",
                clone.repo,
                clone.directory,
                self.state_dir.join("sources").display()
            ));
            return Err(());
        }
        if Path::new(&clone.directory).exists() {
            return Ok(());
        }
        if let Some(parent) = Path::new(&clone.directory).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut args = strings(["clone", "--depth", "1"]);
        if let Some(branch) = &clone.branch {
            args.extend(["--branch".to_string(), branch.clone()]);
        }
        // `--` ends the options: a repository or directory that begins with `-` is a name, never an option.
        args.extend([
            "--".to_string(),
            format!("https://github.com/{}.git", clone.repo),
            clone.directory.clone(),
        ]);
        if self
            .exec
            .run(log.cmd(
                "git",
                args,
                vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
            ))
            .await
            .status
            != 0
        {
            log.note(&format!(
                "\ngithub(\"{}\") is not this checkout and could not be cloned. Run railway stack from a checkout of it.\n",
                clone.repo
            ));
            return Err(());
        }
        Ok(())
    }

    /// Whether `clone` goes to `<state>/sources/<plain name>` from an `owner/name` repository.
    fn clone_is_ours(&self, clone: &BuildClone) -> bool {
        fn plain(part: &str) -> bool {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }
        let directory = Path::new(&clone.directory);
        let in_sources = directory.parent() == Some(self.state_dir.join("sources").as_path())
            && directory
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(plain);
        let repo = clone
            .repo
            .split_once('/')
            .is_some_and(|(owner, name)| plain(owner) && plain(name));
        in_sources && repo
    }

    /// `docker buildx build` of a Dockerfile; the service's variables reach it as build arguments, by name.
    async fn dockerfile_build(
        &self,
        build: &BuildSpec,
        context: &Path,
        env: &[(String, String)],
        log: &BuildLog,
    ) -> i32 {
        let mut args = strings([
            "buildx",
            "build",
            "--load",
            "--provenance=false",
            "--progress",
            "plain",
            "-t",
        ]);
        args.push(build.tag.clone());
        args.push("-f".into());
        args.push(
            context
                .join(build.dockerfile.as_deref().unwrap_or("Dockerfile"))
                .to_string_lossy()
                .into_owned(),
        );
        for (name, _) in env {
            args.extend(["--build-arg".to_string(), name.clone()]);
        }
        args.push(build.context.clone());
        self.exec
            .run(log.cmd("docker", args, env.to_vec()))
            .await
            .status
    }

    /// `railpack prepare`, then `docker buildx build` of its plan with the Railpack frontend. `Err`: Railpack could
    /// not be had or could not plan the build (said in the log).
    #[allow(clippy::too_many_arguments)]
    async fn railpack_build(
        &self,
        service: &LocalService,
        build: &BuildSpec,
        env: &[(String, String)],
        inputs: &reuse::BuildInputs,
        pin_frontend: bool,
        dir: &Path,
        log: &BuildLog,
    ) -> Result<i32, ()> {
        let railpack = match self.railpack().await {
            Ok(path) => path,
            Err(why) => {
                log.note(&format!("{why}\n"));
                return Err(());
            }
        };
        let plan_file = dir
            .join(format!("{}.railpack-plan.json", service.key))
            .to_string_lossy()
            .into_owned();
        let info_file = dir
            .join(format!("{}.railpack-info.json", service.key))
            .to_string_lossy()
            .into_owned();
        let mut prepare = vec![
            "prepare".to_string(),
            build.context.clone(),
            "--plan-out".into(),
            plan_file.clone(),
            "--info-out".into(),
            info_file,
            "--hide-pretty-plan".into(),
        ];
        if let Some(command) = &build.build_command {
            prepare.extend(["--build-cmd".to_string(), command.clone()]);
        }
        if let Some(command) = &build.start_command {
            prepare.extend(["--start-cmd".to_string(), command.clone()]);
        }
        // Each variable by name only: railpack reads a bare `--env NAME` from its own environment (railpack 0.44.0: the
        // same plan as `--env NAME=VALUE`), so no value, a secret included, is ever in a process's argument list.
        for (name, _) in env {
            prepare.extend(["--env".to_string(), name.clone()]);
        }
        if self
            .exec
            .run(log.cmd(&railpack, prepare, env.to_vec()))
            .await
            .status
            != 0
        {
            return Err(());
        }
        // Variables reach the build as BuildKit secrets; the hash covers the variables the build reads, so a new
        // runtime variable does not redo the install.
        let secrets_hash = reuse::secrets_hash(service, &inputs.variables);
        // The frontend by the digest an earlier build resolved, on a re-apply.
        let known = reuse::known_frontend(dir);
        let frontend = reuse::frontend_ref(
            known.as_ref().map(|(v, d)| (v.as_str(), d.as_str())),
            pin_frontend,
        );
        let builder = self.builder().await;
        let args_with = |syntax: &str| {
            let mut args = strings(["buildx", "build"]);
            args.extend(builder.clone());
            args.extend(strings([
                "--load",
                "--provenance=false",
                "--progress",
                "plain",
                "--build-arg",
            ]));
            args.push(format!("BUILDKIT_SYNTAX={syntax}"));
            args.push("--build-arg".into());
            args.push(format!("secrets-hash={secrets_hash}"));
            args.push("--build-arg".into());
            args.push(format!("cache-key={}", build.tag));
            args.extend([
                "-f".to_string(),
                plan_file.clone(),
                "-t".into(),
                build.tag.clone(),
            ]);
            for (name, _) in env {
                args.extend(["--secret".to_string(), format!("id={name},env={name}")]);
            }
            args.push(build.context.clone());
            args
        };
        Ok(self
            .railpack_buildx(args_with, &frontend, env, dir, log)
            .await)
    }

    /// The Railpack build itself: asked again by the frontend's tag when its digest cannot be had, and once more
    /// when the builder went away before it built anything. The digest a build by tag resolved is kept.
    async fn railpack_buildx(
        &self,
        args_with: impl Fn(&str) -> Vec<String>,
        frontend: &str,
        env: &[(String, String)],
        dir: &Path,
        log: &BuildLog,
    ) -> i32 {
        let mut args = args_with(frontend);
        let mut first = self
            .exec
            .run(log.cmd("docker", args.clone(), env.to_vec()))
            .await;
        let mut resolved = reuse::frontend_digest(&format!("{}{}", first.stdout, first.stderr));
        // A digest this machine no longer has and cannot fetch says nothing about the code: asked by tag
        if first.status != 0 && frontend != RAILPACK_FRONTEND && {
            let out = format!("{}{}", first.stdout, first.stderr);
            let tail: String = out
                .chars()
                .rev()
                .take(4000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            tail.contains("railpack-frontend")
        } {
            log.note(
                "\nThe frontend could not be had by its digest. Building once more, asking for it by tag.\n\n",
            );
            args = args_with(RAILPACK_FRONTEND);
            first = self
                .exec
                .run(log.cmd("docker", args.clone(), env.to_vec()))
                .await;
            resolved = resolved
                .or_else(|| reuse::frontend_digest(&format!("{}{}", first.stdout, first.stderr)));
        }
        // The digest the frontend's tag resolved to, kept for a re-apply: only from a
        // build that asked by tag.
        if let (Some(digest), true) = (resolved, frontend == RAILPACK_FRONTEND) {
            let _ = std::fs::write(
                dir.join(reuse::FRONTEND_FILE),
                format!(
                    "{{\"version\":{},\"digest\":{}}}\n",
                    json!(RAILPACK_VERSION),
                    json!(digest)
                ),
            );
        }
        if first.status != 0 && builder_went_away(&format!("{}{}", first.stdout, first.stderr)) {
            log.note(
                "\nThe builder stopped answering before it built anything (not an error in this service). Building once more.\n\n",
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
            self.exec
                .run(log.cmd("docker", args, env.to_vec()))
                .await
                .status
        } else {
            first.status
        }
    }
}

/// A build's log (`S/build/<key>.log`): emptied when the build starts, the commands' output and the engine's notes
/// appended, its last lines the failure's.
struct BuildLog {
    path: PathBuf,
}

impl BuildLog {
    fn start(path: PathBuf) -> Self {
        // Emptied by replacing it with a new file readable by its owner only (a build's output can print a variable's
        // value), never through a link planted at its name. A log that cannot be emptied keeps older lines; the
        // build's own outcome does not depend on it.
        let _ = super::base::file::write_private(&path, "");
        Self { path }
    }

    /// Appends the engine's own words to the log (a log that cannot be written loses them, nothing else).
    fn note(&self, text: &str) {
        let _ = super::base::file::append_private_capped(
            &self.path,
            text,
            docker::exec::COMMAND_LOG_CAP,
        );
    }

    /// A command whose output goes to this log.
    fn cmd(&self, program: &str, args: Vec<String>, env: Vec<(String, String)>) -> Cmd {
        Cmd {
            program: program.into(),
            args,
            env,
            timeout: None,
            log: Some(self.path.clone()),
            stdin: None,
        }
    }

    /// The build failed: its log's last lines say why.
    fn failed(&self, started: Instant) -> BuildOutcome {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        BuildOutcome {
            ok: false,
            image: None,
            cached: false,
            ms: started.elapsed().as_millis() as u64,
            lines: tail_lines(&text, 25),
        }
    }
}

pub mod applied;
pub mod dev_plan;
pub mod dev_state;
pub mod fallback;
mod follow;
pub mod guard;
pub mod probe;
pub mod reuse;
pub mod site;
pub mod trial;

#[cfg(test)]
pub(crate) mod tests;
