//! The plan rendered as a Docker Compose project, and the router's Caddyfile.
//!
//! The output is plain Compose JSON in a fixed key order: `serde_json::to_string_pretty` of [`ComposeFile`] gives
//! the same bytes for the same plan. The plans the tests render are in `fixtures/compose/`.

use super::base::js;
use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    sync::LazyLock,
};

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::docker::RESTART_LABEL;
use super::names;
use super::startcommand::{Argv, ImageType, argv};

/// Percent-encodes every byte but ASCII letters, digits and `-_.!~*'()`, as a URL component.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte);
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// The plan, as far as rendering reads it.
// ---------------------------------------------------------------------------------------------------------------

pub const ROUTER_KEY: &str = "railway-router";
pub const STORAGE_KEY: &str = "railway-storage";

pub mod plan {
    //! The plan as rendering reads it: the engine's one plan model (types.rs), under the names rendering uses.
    pub use super::super::types::{DevSpec, LocalPlan, LocalService, ServiceVolume, Storage};
}

use super::types::{ServiceKind, ServiceMode};
use plan::{LocalPlan, LocalService};

// ---------------------------------------------------------------------------------------------------------------
// Constants.
// ---------------------------------------------------------------------------------------------------------------

/// The images the engine starts by itself, each pinned by its digest (read from the registry on 2026-12-12, the
/// multi-architecture index), so the code they run cannot change under the same tag.
pub const IMAGE_ROUTER: &str =
    "caddy:2-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0";
pub const IMAGE_STORAGE: &str = "versity/versitygw:v1.11.0@sha256:8319a530d08d537426e2f855bae5280709795dc73a3f0c347973ef915d6343c5";

pub const FULL_FEED_PREFIX: &str = "/_railway/full";
pub const FULL_FEED_DIR: &str = "router/full";
pub const HOLD_PORT_FILE: &str = "hold-port";
pub const MODE_LABEL: &str = "dev.railway.local.mode";
pub const GENERATION_DIR: &str = "router/gen";
pub const ROUTER_FILE_PATH: &str = "/_railway/router-file";
pub const ROUTER_FILE_UNSET: &str = "000000000000";
pub const ROUTER_TRY_INTERVAL: &str = "25ms";
pub const ROUTER_REFRESH: &str = "250ms";
const AGAIN_SERVICES: usize = 6;
pub const HEALTH_INTERVAL_SEC: u32 = 10;
pub const HEALTH_RETRIES: u32 = 3;
pub const PROBE_FIRST_MS: u64 = 100;
/// How often a dev command's port is asked for a connection at its address while it starts.
pub const CONNECT_PROBE_MS: u64 = 100;
pub const ROUTER_MARK_LOGGER: &str = "railway_mark";
pub const ROUTER_MARK_PATH: &str = "/_railway/mark/";
pub const PUBLIC_UNHELD_BROWSER: &str = "^Mozilla/";
pub const PUBLIC_UNHELD_FEED: &str = "railway-feed";
pub const BESIDE_LABEL: &str = "dev.railway.local.beside";
/// The header a request carries to get the app's own frame headers.
pub const AS_IS_HEADER: &str = "X-Railway-Headers";
pub const AS_IS_VALUE: &str = "app";
const FRAME_DIRECTIVE: &str = r"(^|[;,])(\s*)frame-ancestors(\s+[^;,\s]+)*";

pub fn predeploy_key(key: &str) -> String {
    format!("{key}-predeploy")
}

pub fn container_name(plan: &LocalPlan, key: &str, index: u32) -> String {
    format!("{}-{key}-{index}", plan.slug)
}

pub fn local_hold_host(key: &str) -> String {
    format!("{key}.localhost")
}

pub fn router_log_name(scope: &str, key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("railway_{scope}_{safe}")
}

pub fn service_generation_file(key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("s-{safe}")
}

pub fn beside_project(slug: &str) -> String {
    format!("{slug}-v")
}

/// Whether a request with this User-Agent is held on a public site: not a browser's, not the engine's own feed reader's.
pub fn public_held(agent: Option<&str>) -> bool {
    let agent_text = agent.unwrap_or("");
    !agent_text.starts_with("Mozilla/") && agent != Some(PUBLIC_UNHELD_FEED)
}

// ---------------------------------------------------------------------------------------------------------------
// The state directory's two files the render reads.
// ---------------------------------------------------------------------------------------------------------------

/// The daemon's hold port, from `S/hold-port`: an integer above 1023 and below 65536.
pub fn hold_port(state_dir: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(state_dir.join(HOLD_PORT_FILE)).ok()?;
    let port: u32 = text.trim().parse().ok()?;
    (port > 1023 && port < 65536).then_some(port)
}

/// Writes `S/<name>` atomically (a temporary name, then a rename) with `mode`, and skips the write when the file
/// already holds these bytes.
pub fn write_state_file(
    state_dir: &Path,
    name: &str,
    text: &str,
    mode: u32,
) -> std::io::Result<bool> {
    super::base::file::write_atomic_if_changed(&state_dir.join(name), text, mode)
}

// ---------------------------------------------------------------------------------------------------------------
// The Compose file.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Network {
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DependsOn {
    pub condition: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Deploy {
    pub replicas: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Logging {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    pub options: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComposeHealthcheck {
    pub test: Vec<String>,
    pub interval: String,
    pub timeout: String,
    pub retries: u32,
    pub start_period: String,
    pub start_interval: String,
}

/// One Compose service: its fields in this order, each one left out when it is not set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComposeService {
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub networks: Option<IndexMap<String, Network>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Logging>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Bytes of /dev/shm (RAILWAY_SHM_SIZE_BYTES).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<ComposeHealthcheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<IndexMap<String, DependsOn>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<Deploy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace_period: Option<String>,
    /// Docker's init as the container's first process: it passes a stop on to the command and reaps its children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_search: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_hosts: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComposeFile {
    pub name: String,
    pub services: IndexMap<String, ComposeService>,
    pub volumes: IndexMap<String, Map<String, Value>>,
}

impl ComposeFile {
    /// The file as `up` writes it: `JSON.stringify(compose, null, 2)` and a newline. An error names what could not be
    /// written as JSON.
    pub fn to_text(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self)
            .map(|text| format!("{text}\n"))
            .map_err(|e| format!("the compose file could not be written as JSON: {e}"))
    }
}

/// One cron service's schedule: the five fields (UTC), and the one container each run starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronJob {
    pub container: String,
    pub schedule: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rendered {
    pub compose: ComposeFile,
    pub caddyfile: String,
    /// The cron services' schedules: the engine starts each job's container at its times (docker.rs `CronRunner`).
    pub cron_jobs: Vec<CronJob>,
    /// Services `up` starts; cron services are created but left stopped.
    pub long_running: Vec<String>,
    pub one_shot: Vec<String>,
    pub cron: Vec<String>,
}

/// What the render reads of its surroundings (the state directory's `hold-port` and `feed-token`, the machine's
/// processor count), said outright so a test can give it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderEnv {
    /// As it is written into the file (`${stateDir}/router:/etc/caddy:ro`, `${stateDir}/cron:…`).
    pub state_dir: String,
    pub hold_port: Option<u32>,
    pub feed_token: Option<String>,
    pub cpus: usize,
    /// Whether the router publishes external routes on every address of the machine (in a machine: its caller
    /// reaches them from outside), or on its loopback only (a person's machine: nobody else on the network does).
    #[serde(default)]
    pub every_interface: bool,
}

impl RenderEnv {
    /// As the machine has them: the files of `state_dir` (the token is made there on first use) and the available
    /// parallelism.
    pub fn read(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_string_lossy().into_owned(),
            hold_port: hold_port(state_dir),
            // This machine's own token: one a disk carried from another machine is replaced ([`feed_token_for`]).
            feed_token: feed_token_for(
                state_dir,
                &super::base::settings::get().machine_id.unwrap_or_default(),
            )
            .map(|fate| fate.token().to_string()),
            cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            // Publishing the routes on every address opens the apps to the network: only a machine that is a
            // machine by its layout as well as by name does it, never one where the name was merely exported.
            every_interface: super::base::settings::get().listens_on_all(),
        }
    }
}

/// How containers resolve names.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerNetwork {
    #[serde(default)]
    pub dns: Option<Vec<String>>,
    #[serde(default)]
    pub extra_hosts: Option<Vec<String>>,
}

/// The resolvers every container is given while networks are blocked (`--block-network`): those named with `--dns`.
/// None named, or nothing blocked: `None`, and containers resolve as Docker does by default, through the machine's
/// own resolvers (which the block keeps open, stack/guard.rs).
pub fn isolated_dns(blocked: Option<&super::stack::guard::Blocked>) -> Option<Vec<String>> {
    dns_while_blocked(blocked, &super::base::settings::get().dns)
}

/// [`isolated_dns`] for the resolvers given.
fn dns_while_blocked(
    blocked: Option<&super::stack::guard::Blocked>,
    dns: &[String],
) -> Option<Vec<String>> {
    blocked.map(|_| dns.to_vec()).filter(|dns| !dns.is_empty())
}

/// One environment service a machine is attached to, with the addresses its private name had (stack/guard.rs).
pub use super::stack::guard::Attached;

/// How this machine's containers resolve names: the isolated resolvers, plus `name:address` for each attached name.
pub fn container_network(
    plan: &LocalPlan,
    attached: &[Attached],
    dns: Option<Vec<String>>,
) -> ContainerNetwork {
    let host_of = |name: &str| {
        plan.attached
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.host.clone())
    };
    let extra_hosts: Vec<String> = attached
        .iter()
        .filter_map(|entry| {
            let address = entry
                .addresses
                .iter()
                .find(|a| !a.contains(':'))
                .or_else(|| entry.addresses.first())?;
            let host = host_of(&entry.name)?;
            Some(if address.contains(':') {
                format!("{host}:[{address}]")
            } else {
                format!("{host}:{address}")
            })
        })
        .collect();
    ContainerNetwork {
        dns: dns.filter(|d| !d.is_empty()),
        extra_hosts: (!extra_hosts.is_empty()).then_some(extra_hosts),
    }
}

/// The mode each service of an applied Compose file was rendered in, by its labels.
pub fn applied_modes(applied: Option<&Map<String, Value>>) -> IndexMap<String, String> {
    let mut modes = IndexMap::new();
    for (key, service) in applied.into_iter().flatten() {
        let Some(labels) = service.get("labels").and_then(Value::as_object) else {
            continue;
        };
        if labels
            .get("dev.railway.local.service")
            .is_some_and(|v| js::truthy(Some(v)))
            && !labels
                .get("dev.railway.local.role")
                .is_some_and(|v| js::truthy(Some(v)))
        {
            let dev = labels.get(MODE_LABEL).and_then(Value::as_str) == Some("dev");
            modes.insert(
                key.clone(),
                if dev { "dev" } else { "production" }.to_string(),
            );
        }
    }
    modes
}

static EXEC_SPECIAL: LazyLock<Regex> =
    LazyLock::new(|| super::base::pattern::compile(r"[;&|<>()`\n]|\$\("));
static EXEC_ASSIGNMENTS: LazyLock<Regex> = LazyLock::new(|| {
    super::base::pattern::compile(
        r#"^((?:[A-Za-z_][A-Za-z0-9_]*=(?:"[^"]*"|'[^']*'|[^\s"']*)\s+)*)(.*)$"#,
    )
});
static EXEC_BUILTIN: LazyLock<Regex> = LazyLock::new(|| {
    super::base::pattern::compile(
        r"^(exec|cd|export|set|unset|source|\.|eval|if|for|while|until|case|\{|!|trap|ulimit|umask|wait|exit|return|test|\[|:|true|false|echo|printf|read|alias|command|time)$",
    )
});

/// A command as handed to `/bin/sh -c`, with `exec` before it when it is one simple command. Pure.
pub fn exec_form(command: &str) -> String {
    let text = command.trim();
    if text.is_empty() || EXEC_SPECIAL.is_match(text) {
        return command.to_string();
    }
    let Some(found) = EXEC_ASSIGNMENTS.captures(text) else {
        return command.to_string();
    };
    let before = found.get(1).map_or("", |m| m.as_str());
    let rest = found.get(2).map_or("", |m| m.as_str());
    let first = rest.split(char::is_whitespace).next().unwrap_or("");
    if first.is_empty() || EXEC_BUILTIN.is_match(first) {
        return command.to_string();
    }
    format!("{before}exec {rest}")
}

const PROBE_CACHE: &str = "/tmp/.railway-probe";

/// The command a health probe runs in the container. Pure.
pub fn probe_test(test: &str, path: Option<&str>) -> String {
    probe_test_with_cache(
        test,
        path,
        &format!("${{RAILWAY_PROBE_CACHE:-{PROBE_CACHE}}}"),
    )
}

pub fn probe_test_with_cache(test: &str, path: Option<&str>, cache: &str) -> String {
    static SAFE_PATH: LazyLock<Regex> =
        LazyLock::new(|| super::base::pattern::compile(r"^[A-Za-z0-9/_.~?&=%:@,+-]+$"));
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return test.to_string();
    };
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if !SAFE_PATH.is_match(&path) {
        return test.to_string();
    }
    let bash = format!(
        r#"exec 3<>/dev/tcp/127.0.0.1/$PORT || exit 1; printf "GET %s HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n" "{path}" >&3; read -r -t 4 l <&3 || exit 1; case "$l" in HTTP/*" 2"[0-9][0-9]*) exit 0;; esac; exit 1"#
    );
    [
        format!(r#"c="{cache}"; u="http://127.0.0.1:${{PORT}}{path}""#),
        r#"{ read -r t < "$c"; } 2>/dev/null || { t=none; for x in bash curl wget bun node python3; do if command -v "$x" >/dev/null 2>&1; then t=$x; break; fi; done; echo "$t" > "$c"; } 2>/dev/null"#.to_string(),
        r#"case "$t" in"#.to_string(),
        format!("bash) exec bash -c '{bash}' ;;"),
        r#"curl) exec curl -fsS -o /dev/null "$u" ;;"#.to_string(),
        r#"wget) exec wget -q -O /dev/null "$u" ;;"#.to_string(),
        r#"bun) exec bun -e 'const r=await fetch(process.argv[1]);process.exit(r.ok?0:1)' "$u" ;;"#.to_string(),
        r#"node) exec node -e 'fetch(process.argv[1]).then(r=>process.exit(r.ok?0:1),()=>process.exit(1))' "$u" ;;"#.to_string(),
        r#"python3) exec python3 -c 'import sys,urllib.request;urllib.request.urlopen(sys.argv[1],timeout=4)' "$u" ;;"#.to_string(),
        "none) exit 0 ;;".to_string(),
        r#"*) rm -f "$c"; exit 1 ;;"#.to_string(),
        "esac".to_string(),
    ]
    .join("\n")
}

/// While a container starts, Docker asks this often: 500 ms with four processors or more, 1 s with two or three,
/// 5 s with one.
pub fn health_start_interval_ms(cpus: usize) -> u32 {
    if cpus >= 4 {
        500
    } else if cpus >= 2 {
        1000
    } else {
        5000
    }
}

/// The follower's wait before it asks a starting container's health again. Pure.
pub fn next_probe_delay(asked: u32, delay: f64, took_ms: f64) -> f64 {
    let paced = if asked < 10 {
        PROBE_FIRST_MS as f64
    } else {
        1000f64.min((delay.max(PROBE_FIRST_MS as f64) * 1.5).round())
    };
    paced.max(5000f64.min((took_ms * 4.0).round()))
}

/// Whether a follower lists the project's containers again this turn. Pure.
pub fn list_again(
    listed: bool,
    since_ms: f64,
    events: usize,
    started: usize,
    compose_ended: bool,
    live: bool,
) -> bool {
    !listed || !live || events > 0 || started > 0 || compose_ended || since_ms >= 1000.0
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Patience {
    pub retries: u32,
    pub start_period_sec: f64,
    pub unhealthy_after_sec: f64,
}

/// What Docker is told of a service's patience, from its healthcheck timeout. Pure.
pub fn health_patience(timeout_sec: f64) -> Patience {
    let retries = HEALTH_RETRIES as f64;
    let interval = HEALTH_INTERVAL_SEC as f64;
    let before = retries.max((timeout_sec / interval).ceil());
    let start_period_sec = timeout_sec.min(120.0) + (before - retries) * interval;
    Patience {
        retries: HEALTH_RETRIES,
        start_period_sec,
        unhealthy_after_sec: start_period_sec + (retries - 1.0) * interval,
    }
}

/// Whether a service runs a dev command here (its own build, mounted, under a command that serves it).
pub fn runs_dev_command(service: &LocalService) -> bool {
    service.build.is_some()
        && service
            .dev
            .as_ref()
            .is_some_and(|dev| dev.command.is_some())
}

/// Whether a service's check is its port taking a connection (a dev command's, [`effective_healthcheck`]): asked at
/// its address where it can be reached, with no `docker exec`.
pub fn checked_by_connection(service: &LocalService) -> bool {
    service.port.is_some() && runs_dev_command(service)
}

/// The check a service is asked with. A dev command's is its port taking a connection, with nothing sent: a dev
/// server is up once its port answers, whatever its first page costs (a first compile can take many seconds), and it
/// never sees a request cut off by the check. Any other service keeps its own.
pub fn effective_healthcheck(service: &LocalService) -> Option<super::types::Healthcheck> {
    match service.port.filter(|_| runs_dev_command(service)) {
        Some(port) => Some(super::types::Healthcheck {
            test: port_test(port),
            timeout_sec: service.healthcheck.as_ref().map_or(0, |c| c.timeout_sec),
            path: None,
        }),
        None => service.healthcheck.clone(),
    }
}

const PORT_PROBE_CACHE: &str = "/tmp/.railway-port-probe";

/// The command that says whether something in the container takes connections on `port`: it connects and closes,
/// sending nothing. Pure.
pub fn port_test(port: u16) -> String {
    [
        format!(r#"c="${{RAILWAY_PORT_PROBE_CACHE:-{PORT_PROBE_CACHE}}}""#),
        r#"{ read -r t < "$c"; } 2>/dev/null || { t=none; for x in bash nc node bun python3; do if command -v "$x" >/dev/null 2>&1; then t=$x; break; fi; done; echo "$t" > "$c"; } 2>/dev/null"#.to_string(),
        r#"case "$t" in"#.to_string(),
        format!("bash) exec bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}' ;;"),
        format!("nc) exec nc -z -w 4 127.0.0.1 {port} ;;"),
        format!(r#"node) exec node -e 'require("net").connect({port},"127.0.0.1").on("connect",()=>process.exit(0)).on("error",()=>process.exit(1))' ;;"#),
        format!(r#"bun) exec bun -e 'require("net").connect({port},"127.0.0.1").on("connect",()=>process.exit(0)).on("error",()=>process.exit(1))' ;;"#),
        format!(r#"python3) exec python3 -c 'import socket;socket.create_connection(("127.0.0.1",{port}),4).close()' ;;"#),
        "none) exit 0 ;;".to_string(),
        r#"*) rm -f "$c"; exit 1 ;;"#.to_string(),
        "esac".to_string(),
    ]
    .join("\n")
}

/// How long Docker waits, at most, for a dev server's first answer before it counts failed checks: a day. A dev server is
/// never failed for taking long to start; once it answered, a port that stops answering counts as for any service.
const DEV_START_PERIOD_SEC: u64 = 86_400;

fn service_healthcheck(service: &LocalService, cpus: usize) -> Option<ComposeHealthcheck> {
    let check = effective_healthcheck(service)?;
    let dev = runs_dev_command(service) && service.port.is_some();
    let patience = health_patience(check.timeout_sec as f64);
    Some(ComposeHealthcheck {
        test: vec![
            "CMD-SHELL".into(),
            escape(&probe_test(&check.test, check.path.as_deref())),
        ],
        interval: format!("{HEALTH_INTERVAL_SEC}s"),
        timeout: "5s".into(),
        retries: patience.retries,
        start_period: if dev {
            format!("{DEV_START_PERIOD_SEC}s")
        } else {
            format!(
                "{}s",
                super::base::js::number_string(patience.start_period_sec)
            )
        },
        start_interval: format!("{}ms", health_start_interval_ms(cpus)),
    })
}

/// The stacker image type of what a service runs (startcommand.rs `ImageType::of`).
pub fn image_type_of(service: &LocalService) -> ImageType {
    let built = service.build.as_ref().map(|b| b.builder.as_str());
    let fallback = service.fallback.as_ref().map(|f| f.build.builder.as_str());
    ImageType::of(built, fallback)
}

/// A command as production hands it to the container (startcommand.go `Argv`), as Compose's entrypoint and
/// command, each word escaped from Compose's interpolation. A Railpack image keeps its own entrypoint. A command that
/// does not split is refused by the plan (plan.blocked); should one reach here, the image's own is left.
pub fn production_argv(command: &str, image_type: ImageType) -> Argv {
    let escaped = |words: Vec<String>| words.iter().map(|w| escape(w)).collect::<Vec<_>>();
    match argv(command, image_type, None) {
        Ok((entrypoint, cmd)) => (entrypoint.map(escaped), cmd.map(escaped)),
        Err(_) => (None, None),
    }
}

/// The container's /dev/shm size when it is not the default: RAILWAY_SHM_SIZE_BYTES read as a number above 0,
/// capped at 4 GB and truncated to whole bytes. None where the default stands (a value that is not a number leaves
/// Docker's own 64 MB).
pub fn shm_size_bytes(value: Option<&str>) -> Option<i64> {
    let parsed: f64 = value?.trim().parse().ok()?;
    (parsed > 0.0).then(|| parsed.min(4e9) as i64)
}

/// Compose interpolates `$VAR` in every string; `$$` is a literal dollar.
pub fn escape(value: &str) -> String {
    value.replace('$', "$$")
}

/// The `NODE_ENV` a dev-mode service runs with when its variables leave it unset, empty or `production`.
pub const DEV_NODE_ENV: &str = "development";

/// A dev-mode service's variables as its container gets them: `NODE_ENV` is `development` unless the variables give
/// it some other value than `production`. A built image carries `NODE_ENV=production` for deploys (Railpack bakes it
/// in), and a dev server run under it (Vite, Astro) watches no files and sends no live reload. On a laptop
/// `npm run dev` runs with it unset, and `next dev` and Vite take that as `development`.
pub fn with_dev_node_env(environment: &mut IndexMap<String, String>) {
    if matches!(
        environment.get("NODE_ENV").map(String::as_str),
        None | Some("") | Some("production")
    ) {
        environment.insert("NODE_ENV".into(), DEV_NODE_ENV.into());
    }
}

/// The label on each volume a dev-mode service keeps from its image: the service's key.
pub const KEPT_LABEL: &str = "dev.railway.local.kept";

/// The volumes a dev-mode service keeps from its image (its dependencies, its build output) over the mounted
/// source, as `(volume, path in the container)`. Each is named for the image it is filled from: Docker fills an
/// empty volume from the image once, so a container made again from the same image (a new dev command, a stop and a
/// start) finds the volume filled and copies nothing; a new image is a new volume, filled from it.
pub fn kept_volumes(service: &LocalService) -> Vec<(String, String)> {
    let Some(dev) = service.dev.as_ref() else {
        return Vec::new();
    };
    let base = dev.mount.trim_end_matches('/');
    dev.keep
        .iter()
        .map(|name| {
            let path = format!("{base}/{name}");
            let id = format!("{}\n{}", service.image, path);
            let hash = super::base::hash::sha256_hex_n(id.as_bytes(), 12);
            (format!("kept-{}-{hash}", service.key), path)
        })
        .collect()
}

fn labels(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn unique<T: Clone + PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// The plan as a Compose project, the router's Caddyfile and the cron schedules. Pure but
/// for what `env` says.
pub fn render(plan: &LocalPlan, env: &RenderEnv, options: &ContainerNetwork) -> Rendered {
    let mut services: IndexMap<String, ComposeService> = IndexMap::new();
    let mut keys = Keys::default();
    for service in &plan.services {
        render_service(plan, env, service, &mut services, &mut keys);
    }
    if let Some(storage) = &plan.storage {
        services.insert(STORAGE_KEY.into(), storage_service(plan, env, storage));
        keys.long_running.push(STORAGE_KEY.to_string());
    }
    services.insert(ROUTER_KEY.into(), router_service(plan, env));
    keys.long_running.push(ROUTER_KEY.to_string());

    // The workspace path: Docker restarts nothing by itself; each container's own policy travels in a label and the
    // daemon applies it (docker.rs `RestartSupervisor`), so nothing restarts while the workspace is not open.
    if env.hold_port.is_some() {
        restart_by_label(&mut services);
    }
    with_network_options(&mut services, options);

    let mut volumes: IndexMap<String, Map<String, Value>> = IndexMap::new();
    for volume in &plan.volumes {
        volumes.insert(volume.clone(), Map::new());
    }
    if plan.storage.is_some() {
        volumes.insert("railway-storage".into(), Map::new());
    }
    for service in plan.services.iter().filter(|s| s.build.is_some()) {
        for (volume, _) in kept_volumes(service) {
            let mut labels = Map::new();
            labels.insert(KEPT_LABEL.into(), Value::String(service.key.clone()));
            let mut spec = Map::new();
            spec.insert("labels".into(), Value::Object(labels));
            volumes.insert(volume, spec);
        }
    }

    Rendered {
        compose: ComposeFile {
            name: plan.slug.clone(),
            services,
            volumes,
        },
        caddyfile: caddyfile(plan, env.feed_token.as_deref(), env.hold_port),
        cron_jobs: cron_jobs(plan),
        long_running: keys.long_running,
        one_shot: keys.one_shot,
        cron: keys.cron,
    }
}

/// The keys of a render by how they run: started and kept up, run once (pre-deploy steps), created for cron.
#[derive(Default)]
struct Keys {
    long_running: Vec<String>,
    one_shot: Vec<String>,
    cron: Vec<String>,
}

/// One service of the plan: its pre-deploy steps (each a container that runs once) and its own container.
fn render_service(
    plan: &LocalPlan,
    env: &RenderEnv,
    service: &LocalService,
    services: &mut IndexMap<String, ComposeService>,
    keys: &mut Keys,
) {
    let mut environment: IndexMap<String, String> = service
        .env
        .iter()
        .map(|(name, entry)| (name.to_string(), escape(&entry.value)))
        .collect();
    let mut depends_on: IndexMap<String, DependsOn> = IndexMap::new();
    for dependency in &service.depends_on {
        depends_on.insert(
            dependency.clone(),
            DependsOn {
                condition: "service_healthy".into(),
            },
        );
    }
    let dev = if service.build.is_some() {
        service.dev.as_ref()
    } else {
        None
    };
    if dev.is_some() {
        with_dev_node_env(&mut environment);
    }
    let mut mounted = Vec::new();
    if let (Some(dev), Some(build)) = (dev, service.build.as_ref()) {
        // Writable, as the checkout is to a dev server on a laptop: Astro (`.astro`), Next (`.next`) and others write
        // generated files into the project as they start, and fail on a read-only one. The kept directories stay the
        // container's own volumes over it.
        mounted.push(format!("{}:{}", build.context, dev.mount));
        mounted.extend(
            kept_volumes(service)
                .into_iter()
                .map(|(volume, path)| format!("{volume}:{path}")),
        );
    }
    let mut volumes: Vec<String> = service
        .volumes
        .iter()
        .map(|volume| {
            format!(
                "{}:{}",
                volume.host_path.as_deref().unwrap_or(&volume.volume),
                volume.mount_path
            )
        })
        .collect();
    volumes.extend(mounted);
    let mut base_labels = labels(&[
        ("dev.railway.local.root", plan.root.as_str()),
        ("dev.railway.local.service", service.name.as_str()),
        ("dev.railway.local.kind", service.kind.as_str()),
    ]);
    if dev.is_some() {
        base_labels.insert(MODE_LABEL.into(), "dev".to_string());
    }
    let image_type = image_type_of(service);
    let shm_size = shm_size_bytes(
        service
            .env
            .get("RAILWAY_SHM_SIZE_BYTES")
            .map(|v| v.value.as_str()),
    );

    // The user the service runs as (snapshot.rs `container_user`): its pre-deploy steps run as it too, as
    // production gives every pre-deploy container the service's run-as uid.
    let user = service.user.clone().filter(|u| !u.is_empty());

    if !service.pre_deploy.is_empty() && service.cron.is_none() {
        let steps = PreDeploy {
            service,
            dev: dev.is_some(),
            image_type,
            user: &user,
            shm_size,
            environment: &environment,
            volumes: &volumes,
            labels: &base_labels,
        };
        steps.render(&mut depends_on, services, &mut keys.one_shot);
    }

    let (entrypoint, command) = start_argv(service, dev, image_type);
    let mut own_labels = base_labels;
    if let Some(schedule) = &service.cron {
        own_labels.insert("dev.railway.local.cron".into(), schedule.clone());
    }
    services.insert(
        service.key.clone(),
        ComposeService {
            image: service.image.clone(),
            command,
            entrypoint,
            environment: Some(environment),
            networks: Some(
                [(
                    "default".to_string(),
                    Network {
                        aliases: vec![service.private_domain.clone()],
                    },
                )]
                .into_iter()
                .collect(),
            ),
            ports: (!service.tcp.is_empty()).then(|| {
                service
                    .tcp
                    .iter()
                    .map(|port| format!("127.0.0.1:{}:{}", port.host, port.internal))
                    .collect()
            }),
            volumes: (!volumes.is_empty()).then_some(volumes),
            restart: Some(service.restart.clone()),
            user: service.user.clone().filter(|u| !u.is_empty()),
            shm_size,
            healthcheck: service_healthcheck(service, env.cpus),
            depends_on: (!depends_on.is_empty()).then_some(depends_on),
            deploy: (service.replicas > 1).then_some(Deploy {
                replicas: service.replicas,
            }),
            profiles: service.cron.as_ref().map(|_| vec!["cron".to_string()]),
            labels: Some(own_labels),
            stop_grace_period: Some("3s".into()),
            // A dev command runs under a shell or a package manager as the container's first process, which ignores
            // a stop: each stop or restart then waited out its 3 s grace (found live: every edit and every new dev
            // command on a Vite app). Under Docker's init the stop reaches it at once.
            init: dev.is_some().then_some(true),
            ..Default::default()
        },
    );
    if service.cron.is_some() {
        keys.cron.push(service.key.clone());
    } else {
        keys.long_running.push(service.key.clone());
    }
}

/// What a service's pre-deploy steps are made from.
struct PreDeploy<'a> {
    service: &'a LocalService,
    dev: bool,
    image_type: ImageType,
    user: &'a Option<String>,
    shm_size: Option<i64>,
    environment: &'a IndexMap<String, String>,
    volumes: &'a Vec<String>,
    labels: &'a IndexMap<String, String>,
}

impl PreDeploy<'_> {
    /// The pre-deploy containers, each a key that runs once; the service then depends on the last one's success.
    fn render(
        &self,
        depends_on: &mut IndexMap<String, DependsOn>,
        services: &mut IndexMap<String, ComposeService>,
        one_shot: &mut Vec<String>,
    ) {
        let PreDeploy {
            service,
            dev,
            image_type,
            user,
            shm_size,
            environment,
            volumes,
            labels: base_labels,
        } = *self;
        let mut step_labels = base_labels.clone();
        step_labels.insert("dev.railway.local.role".into(), "pre-deploy".to_string());
        if dev {
            // Dev mode: the engine's own one step, the commands joined in a shell, the checkout mounted.
            let key = predeploy_key(&service.key);
            let command = if service.pre_deploy.len() == 1 {
                exec_form(&service.pre_deploy[0])
            } else {
                service.pre_deploy.join(" && ")
            };
            services.insert(
                key.clone(),
                ComposeService {
                    image: service.image.clone(),
                    entrypoint: Some(vec!["/bin/sh".into(), "-c".into(), escape(&command)]),
                    environment: Some(environment.clone()),
                    volumes: (!volumes.is_empty()).then(|| volumes.clone()),
                    restart: Some("no".into()),
                    user: user.clone(),
                    depends_on: (!depends_on.is_empty()).then(|| depends_on.clone()),
                    labels: Some(step_labels),
                    ..Default::default()
                },
            );
            one_shot.push(key.clone());
            depends_on.insert(
                key,
                DependsOn {
                    condition: "service_completed_successfully".into(),
                },
            );
        } else {
            // As production runs them: one container per command, in order, each of the
            // service's new image and variables, no volumes, never restarted, the command read as a start command
            // is; one that exits non-zero fails the deploy, so the next and the service wait on each one's success.
            let mut last: Option<String> = None;
            let commands = super::plan::predeploy_commands(&service.pre_deploy, false);
            for (index, command) in commands.iter().enumerate() {
                let key = super::plan::predeploy_step_key(&service.key, index);
                let (entrypoint, command) = production_argv(command, image_type);
                let mut step_depends = depends_on.clone();
                if let Some(before) = &last {
                    step_depends.insert(
                        before.clone(),
                        DependsOn {
                            condition: "service_completed_successfully".into(),
                        },
                    );
                }
                services.insert(
                    key.clone(),
                    ComposeService {
                        image: service.image.clone(),
                        command,
                        entrypoint,
                        environment: Some(environment.clone()),
                        restart: Some("no".into()),
                        user: user.clone(),
                        shm_size,
                        depends_on: (!step_depends.is_empty()).then_some(step_depends),
                        labels: Some(step_labels.clone()),
                        ..Default::default()
                    },
                );
                one_shot.push(key.clone());
                last = Some(key);
            }
            if let Some(last) = last {
                depends_on.insert(
                    last,
                    DependsOn {
                        condition: "service_completed_successfully".into(),
                    },
                );
            }
        }
    }
}

/// The service's own command. A dev-mode service runs its command in a shell, against the mounted checkout (the
/// engine's own form). Any other runs its start command as production does (startcommand.go `Argv`): words with no
/// shell for a plain image or a Dockerfile build, the whole string handed to the image's own entrypoint for a
/// Railpack build.
fn start_argv(service: &LocalService, dev: Option<&plan::DevSpec>, image_type: ImageType) -> Argv {
    if dev.is_some() {
        (
            match (
                dev.and_then(|d| d.command.as_deref()),
                service.start.as_deref(),
            ) {
                (Some(command), _) if !command.is_empty() => Some(command),
                (_, Some(start)) if !start.is_empty() => Some(start),
                _ => None,
            }
            .map(|command| vec!["/bin/sh".into(), "-c".into(), escape(&exec_form(command))]),
            None,
        )
    } else {
        match service.start.as_deref().filter(|s| !s.is_empty()) {
            Some(start) => production_argv(start, image_type),
            None => (None, None),
        }
    }
}

/// The bucket store (versitygw), when the plan has buckets.
fn storage_service(plan: &LocalPlan, env: &RenderEnv, storage: &plan::Storage) -> ComposeService {
    let directories = plan
        .buckets
        .iter()
        .map(|bucket| format!("/data/{}", bucket.bucket))
        .collect::<Vec<_>>()
        .join(" ");
    ComposeService {
        image: IMAGE_STORAGE.into(),
        entrypoint: Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "mkdir -p {directories} && exec versitygw --port :{} --region auto posix /data",
                storage.port
            ),
        ]),
        environment: Some(labels(&[
            ("ROOT_ACCESS_KEY", storage.access_key.as_str()),
            ("ROOT_SECRET_KEY", storage.secret_key.as_str()),
        ])),
        networks: Some(
            [(
                "default".to_string(),
                Network {
                    aliases: vec!["storage.railway.internal".into()],
                },
            )]
            .into_iter()
            .collect(),
        ),
        volumes: Some(vec!["railway-storage:/data".into()]),
        restart: Some("on-failure".into()),
        healthcheck: Some(ComposeHealthcheck {
            test: vec![
                "CMD-SHELL".into(),
                format!("nc -z 127.0.0.1 {}", storage.port),
            ],
            interval: format!("{HEALTH_INTERVAL_SEC}s"),
            timeout: "3s".into(),
            retries: 30,
            start_period: "20s".into(),
            start_interval: format!("{}ms", health_start_interval_ms(env.cpus)),
        }),
        labels: Some(labels(&[
            ("dev.railway.local.root", plan.root.as_str()),
            ("dev.railway.local.kind", "storage"),
        ])),
        stop_grace_period: Some("3s".into()),
        ..Default::default()
    }
}

/// The router (Caddy): every route's host on the project's network, its main port on the loopback, each external
/// listen published.
fn router_service(plan: &LocalPlan, env: &RenderEnv) -> ComposeService {
    let router = &plan.router;
    let aliases = unique(
        router
            .routes
            .iter()
            .filter(|route| !route.external)
            .map(|route| route.host.clone()),
    );
    let mut ports = vec![format!("127.0.0.1:{}:{}", router.port, router.port)];
    let external_listens = unique(
        router
            .routes
            .iter()
            .map(|route| (route.external, route.listen))
            .chain(
                router
                    .canvas_sites
                    .iter()
                    .map(|site| (site.external, site.listen)),
            )
            .filter(|(external, listen)| *external && *listen != router.port)
            .map(|(_, listen)| listen),
    );
    // In a machine every address (the machine's caller reaches them from outside); on a person's machine its loopback only.
    ports.extend(external_listens.iter().map(|port| {
        if env.every_interface {
            format!("{port}:{port}")
        } else {
            format!("127.0.0.1:{port}:{port}")
        }
    }));
    let held = env.hold_port.is_some();
    ComposeService {
        image: IMAGE_ROUTER.into(),
        command: Some(
            [
                "caddy",
                "run",
                "--config",
                "/etc/caddy/Caddyfile",
                "--adapter",
                "caddyfile",
                "--watch",
            ]
            .map(String::from)
            .to_vec(),
        ),
        networks: Some(
            [("default".to_string(), Network { aliases })]
                .into_iter()
                .collect(),
        ),
        ports: Some(ports),
        volumes: Some(vec![format!("{}/router:/etc/caddy:ro", env.state_dir)]),
        extra_hosts: held.then(|| vec!["host.docker.internal:host-gateway".to_string()]),
        logging: held.then(|| Logging {
            driver: Some("json-file".into()),
            options: labels(&[("max-size", "5m"), ("max-file", "2")]),
        }),
        restart: Some("on-failure".into()),
        labels: Some(labels(&[
            ("dev.railway.local.root", plan.root.as_str()),
            ("dev.railway.local.kind", "router"),
        ])),
        stop_grace_period: Some("1s".into()),
        ..Default::default()
    }
}

/// Each container but the router keeps its restart policy in a label and is never restarted by Docker itself.
fn restart_by_label(services: &mut IndexMap<String, ComposeService>) {
    for (key, service) in services.iter_mut() {
        if key == ROUTER_KEY {
            continue;
        }
        let Some(policy) = service.restart.clone() else {
            continue;
        };
        service
            .labels
            .get_or_insert_with(IndexMap::new)
            .insert(RESTART_LABEL.into(), policy);
        service.restart = Some("no".into());
    }
}

/// The container network's own DNS servers and extra hosts, given to every container, and no search domains.
///
/// With the machine's search domains (`railway.internal` on Railway), a name Docker's resolver does not hold, such as
/// a service whose container is stopped, is asked again as `<name>.railway.internal` and answered by the environment's
/// own service. `.` is Docker's way of saying none.
fn with_network_options(
    services: &mut IndexMap<String, ComposeService>,
    options: &ContainerNetwork,
) {
    for service in services.values_mut() {
        service.dns_search = Some(vec![".".into()]);
    }
    if let Some(dns) = options.dns.as_ref().filter(|d| !d.is_empty()) {
        for service in services.values_mut() {
            service.dns = Some(dns.clone());
        }
    }
    if let Some(extra) = options.extra_hosts.as_ref().filter(|e| !e.is_empty()) {
        for service in services.values_mut() {
            service
                .extra_hosts
                .get_or_insert_with(Vec::new)
                .extend(extra.iter().cloned());
        }
    }
}

/// Each cron service's schedule and the one container its runs start.
pub fn cron_jobs(plan: &LocalPlan) -> Vec<CronJob> {
    plan.services
        .iter()
        .filter_map(|service| {
            service.cron.as_ref().map(|schedule| CronJob {
                container: container_name(plan, &service.key, 1),
                schedule: schedule.clone(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// The router's Caddyfile.
// ---------------------------------------------------------------------------------------------------------------

fn router_log(name: &str) -> Vec<String> {
    vec![
        format!("\tlog {name} {{"),
        "\t\toutput stderr".into(),
        "\t\tformat json".into(),
        "\t}".into(),
    ]
}

const HOLD_STAGE_BEFORE: &str = "\t\tvars railway_stage hold";
const HOLD_STAGE_AFTER: &str = "\t\tvars railway_stage service";

fn fail_open(proxy: &[String]) -> Vec<String> {
    let mut out: Vec<String> = [
        "\thandle_errors {",
        "\t\t@railwayHoldGone vars railway_stage hold",
        "\t\thandle @railwayHoldGone {",
        "\t\t\theader X-Railway-Engine gone",
        "\t\t\treverse_proxy {",
    ]
    .map(String::from)
    .to_vec();
    out.extend(proxy.iter().map(|text| format!("\t\t{text}")));
    out.extend(["\t\t\t}", "\t\t}", "\t}"].map(String::from));
    out
}

/// A gateway answer (502, 503, 504) to a GET or HEAD is asked once more, after the daemon is asked whether one of
/// `others` is mid-reload. Applied to every `reverse_proxy` block in `lines`. Pure.
pub fn asked_again(lines: &[String], hold: u32, others: &[String]) -> Vec<String> {
    static OPEN: LazyLock<Regex> =
        LazyLock::new(|| super::base::pattern::compile(r"^(\t*)reverse_proxy \{$"));
    let asked: Vec<&String> = others.iter().take(AGAIN_SERVICES).collect();
    if asked.is_empty() {
        return lines.to_vec();
    }
    let mut out = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let open = OPEN.captures(&lines[at]);
        let tab = open
            .as_ref()
            .map(|c| c.get(1).map_or("", |m| m.as_str()).to_string());
        let end = tab.as_ref().and_then(|tab| {
            let closing = format!("{tab}}}");
            lines[at..]
                .iter()
                .position(|line| *line == closing)
                .map(|offset| at + offset)
        });
        let (Some(tab), Some(end)) = (tab, end) else {
            out.push(lines[at].clone());
            at += 1;
            continue;
        };
        let body = &lines[at + 1..end];
        out.push(lines[at].clone());
        out.extend(body.iter().cloned());
        out.push(format!("{tab}\t@railwayGateway status 502 503 504"));
        out.push(format!("{tab}\thandle_response @railwayGateway {{"));
        out.push(format!("{tab}\t\t@railwayAgain method GET HEAD"));
        out.push(format!("{tab}\t\thandle @railwayAgain {{"));
        for service in &asked {
            out.push(format!(
                "{tab}\t\t\tforward_auth host.docker.internal:{hold} {{"
            ));
            out.push(format!(
                "{tab}\t\t\t\turi /hold?service={}&public=1",
                encode_uri_component(service)
            ));
            out.push(format!("{tab}\t\t\t}}"));
        }
        out.push(format!("{tab}\t\t\treverse_proxy {{"));
        out.extend(body.iter().map(|text| format!("\t\t\t{text}")));
        out.push(format!("{tab}\t\t\t}}"));
        out.push(format!("{tab}\t\t}}"));
        out.push(format!("{tab}\t\thandle {{"));
        out.push(format!("{tab}\t\t\tcopy_response"));
        out.push(format!("{tab}\t\t}}"));
        out.push(format!("{tab}\t}}"));
        out.push(format!("{tab}}}"));
        at = end + 1;
    }
    out
}

/// The Caddy lines, inside a site block, that proxy with the frame headers relaxed for `origins`, and as the app
/// sent them for a request that asks so.
///
/// On this framed path the answer also says `Cache-Control: no-cache`, so a preview revalidates and shows an edited
/// stylesheet at once instead of the app's `max-age` later. No other header is touched. The `@asis` branch (the app's
/// own headers, as the feed asks them) and every site without frame origins keep the app's headers untouched.
pub fn caddy_framed_proxy(proxy: &[String], origins: &[String]) -> Vec<String> {
    let body: Vec<String> = proxy.iter().map(|line| format!("\t{line}")).collect();
    let replace = format!(
        "\t\t\theader_down Content-Security-Policy \"(?i){FRAME_DIRECTIVE}\" \"${{1}}${{2}}frame-ancestors {}\"",
        origins.join(" ")
    );
    let mut out = vec![
        format!("\t@asis header {AS_IS_HEADER} {AS_IS_VALUE}"),
        "\thandle @asis {".into(),
        "\t\treverse_proxy {".into(),
    ];
    out.extend(body.iter().cloned());
    out.extend(["\t\t}", "\t}", "\thandle {", "\t\treverse_proxy {"].map(String::from));
    out.extend(body);
    out.push(replace);
    out.extend(
        [
            "\t\t\theader_down -X-Frame-Options",
            PREVIEW_NO_CACHE,
            "\t\t}",
            "\t}",
        ]
        .map(String::from),
    );
    out
}

/// The framed path's cache header (see [`caddy_framed_proxy`]).
pub const PREVIEW_NO_CACHE: &str = "\t\t\theader_down Cache-Control \"no-cache\"";

fn held_site(
    address: &str,
    upstream: &str,
    proxy: &[String],
    hold: u32,
    others: &[String],
) -> Vec<String> {
    let mut out = vec![format!("{address} {{")];
    out.extend(router_log(&router_log_name("local", upstream)));
    out.extend([
        "\troute {".to_string(),
        "\t\trequest_header -X-Railway-Generation".into(),
        HOLD_STAGE_BEFORE.into(),
        format!("\t\tforward_auth host.docker.internal:{hold} {{"),
        format!("\t\t\turi /hold?service={}", encode_uri_component(upstream)),
        "\t\t\tcopy_headers X-Railway-Generation".into(),
        "\t\t}".into(),
        HOLD_STAGE_AFTER.into(),
    ]);
    let mut proxied = vec!["\t\treverse_proxy {".to_string()];
    proxied.extend(proxy.iter().map(|text| format!("\t{text}")));
    proxied.push(
        "\t\t\theader_down X-Railway-Generation {http.request.header.X-Railway-Generation}".into(),
    );
    proxied.push("\t\t}".into());
    out.extend(asked_again(&proxied, hold, others));
    out.push("\t}".into());
    out.extend(fail_open(proxy));
    out.push("}".into());
    out.push(String::new());
    out
}

/// The id a router's file carries (the hash of the rest of it). Pure.
pub fn router_file_id(caddyfile: &str) -> Option<String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        super::base::pattern::compile(r#"respond /_railway/router-file "([0-9a-f]{12})" 200"#)
    });
    ID.captures(caddyfile).map(|c| c[1].to_string())
}

/// The router's Caddyfile, carrying its own id (the first 12 hex of the SHA-256 of the rest of it).
pub fn caddyfile(plan: &LocalPlan, token: Option<&str>, hold: Option<u32>) -> String {
    stamp_id(caddyfile_of(plan, token, hold))
}

/// A router file whose id is still [`ROUTER_FILE_UNSET`], with its id made: the hash of the rest of it.
fn stamp_id(unset: String) -> String {
    let hex = super::base::hash::sha256_hex_n(unset.as_bytes(), 12);
    unset.replacen(
        &format!("\"{ROUTER_FILE_UNSET}\""),
        &format!("\"{hex}\""),
        1,
    )
}

fn caddyfile_of(plan: &LocalPlan, token: Option<&str>, hold: Option<u32>) -> String {
    let mut lines: Vec<String> = ["{", "\tauto_https off", "\tadmin off", "}", ""]
        .map(String::from)
        .to_vec();
    let router = &plan.router;
    let canvas_sites: Vec<String> = router
        .canvas_sites
        .iter()
        .map(|site| format!("http://{}:{}", site.host, site.listen))
        .collect();
    for route in &router.routes {
        let proxy: Vec<String> = vec![
            "\t\tdynamic a {".into(),
            format!("\t\t\tname {}", route.upstream),
            format!("\t\t\tport {}", route.port),
            format!("\t\t\trefresh {ROUTER_REFRESH}"),
            "\t\t}".into(),
            "\t\tlb_policy round_robin".into(),
            "\t\tlb_try_duration 5s".into(),
            format!("\t\tlb_try_interval {ROUTER_TRY_INTERVAL}"),
        ];
        let others: Vec<String> = plan
            .services
            .iter()
            .filter(|s| s.kind == ServiceKind::Code && s.dev.is_some() && s.key != route.upstream)
            .map(|s| s.key.clone())
            .collect();
        let framed: Option<&Vec<String>> = if route.external {
            router.frame_origins.as_ref().filter(|o| !o.is_empty())
        } else {
            None
        };
        let framed_or_plain = |origins: Option<&Vec<String>>| -> Vec<String> {
            match origins {
                Some(origins) => caddy_framed_proxy(&proxy, origins),
                None => {
                    let mut out = vec!["\treverse_proxy {".to_string()];
                    out.extend(proxy.iter().cloned());
                    out.push("\t}".into());
                    out
                }
            }
        };
        if let (Some(hold), true) = (hold, route.external) {
            let gen_dir = format!(
                "/etc/caddy/{}",
                GENERATION_DIR.trim_start_matches("router/")
            );
            lines.push(format!("http://{}:{} {{", route.host, route.listen));
            lines.extend(router_log(&router_log_name("public", &route.upstream)));
            lines.extend([
                "\t@railwayPending file {".to_string(),
                format!("\t\troot {gen_dir}"),
                "\t\ttry_files pending".into(),
                "\t}".into(),
                "\t@railwayHeld {".into(),
                format!("\t\tnot header_regexp User-Agent {PUBLIC_UNHELD_BROWSER}"),
                format!("\t\tnot header User-Agent {PUBLIC_UNHELD_FEED}"),
                "\t}".into(),
                "\troute {".into(),
                "\t\trequest_header -X-Railway-Generation".into(),
                "\t\tvars @railwayHeld railway_stage hold".into(),
                format!("\t\tforward_auth @railwayHeld host.docker.internal:{hold} {{"),
                format!(
                    "\t\t\turi /hold?service={}&public=1",
                    encode_uri_component(&route.upstream)
                ),
                "\t\t}".into(),
                HOLD_STAGE_AFTER.into(),
                format!(
                    "\t\theader X-Railway-Generation {{file.{gen_dir}/{}}}",
                    service_generation_file(&route.upstream)
                ),
                format!("\t\theader @railwayPending X-Railway-Pending {{file.{gen_dir}/pending}}"),
            ]);
            let inner: Vec<String> = framed_or_plain(framed)
                .into_iter()
                .map(|text| format!("\t{text}"))
                .collect();
            lines.extend(asked_again(&inner, hold, &others));
            lines.push("\t}".into());
            lines.extend(fail_open(&proxy));
            lines.push("}".into());
            lines.push(String::new());
            let local = format!(
                "http://{}:{}",
                local_hold_host(&route.upstream),
                router.port
            );
            // A service keyed like the project's slug would claim the canvas's `<slug>.localhost`; the canvas keeps it.
            if !canvas_sites.contains(&local) {
                lines.extend(held_site(&local, &route.upstream, &proxy, hold, &others));
            }
            continue;
        }
        if let (Some(hold), false) = (hold, route.external) {
            lines.extend(held_site(
                &format!("http://{}:{}", route.host, route.listen),
                &route.upstream,
                &proxy,
                hold,
                &others,
            ));
            continue;
        }
        lines.push(format!("http://{}:{} {{", route.host, route.listen));
        lines.extend(framed_or_plain(framed));
        lines.push("}".into());
        lines.push(String::new());
    }
    lines.push(format!("{} {{", canvas_sites.join(", ")));
    let mut hosts: Vec<String> = Vec::new();
    for site in &router.canvas_sites {
        if !hosts.contains(&site.host) {
            hosts.push(site.host.clone());
        }
    }
    lines.extend(feed_access(
        &hosts,
        router.frame_origins.as_deref().unwrap_or_default(),
    ));
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        lines.extend([
            "\t@fullAllowed {".to_string(),
            "\t\tmethod GET".into(),
            format!("\t\tpath {FULL_FEED_PREFIX}/*"),
            format!("\t\theader Authorization \"Bearer {token}\""),
            "\t}".into(),
            "\thandle @fullAllowed {".into(),
            format!("\t\turi strip_prefix {FULL_FEED_PREFIX}"),
            format!(
                "\t\troot * /etc/caddy/{}",
                FULL_FEED_DIR.trim_start_matches("router/")
            ),
            "\t\tfile_server".into(),
            "\t}".into(),
        ]);
    }
    lines.extend([
        "\t@fullRefused {".to_string(),
        format!("\t\tpath {FULL_FEED_PREFIX} {FULL_FEED_PREFIX}/*"),
        "\t\tnot method OPTIONS".into(),
        "\t}".into(),
        "\trespond @fullRefused 401".into(),
        "\tfile_server".into(),
        "}".into(),
        String::new(),
    ]);
    lines.push(format!(":{} {{", router.port));
    if hold.is_some() {
        lines.extend(router_log(ROUTER_MARK_LOGGER));
    }
    lines.push(format!(
        "\trespond {ROUTER_FILE_PATH} \"{ROUTER_FILE_UNSET}\" 200"
    ));
    lines.push(format!(
        "\trespond \"No local route for {{host}}. Routes are listed at {}\" 404",
        router.canvas_url
    ));
    lines.push("}".into());
    lines.push(String::new());
    lines.join("\n")
}

/// Who may read the feed at `/_railway/`: the router's own pages (same origin, which needs no header), and only the
/// origins the caller names as allowed to frame the apps (`frameOrigins`), each by name; never any page at all. A
/// request that names another host (a page that pointed a name of its own at this address) is refused, so the feed is
/// not read through a rebound name either.
fn feed_access(hosts: &[String], origins: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = [
        "\troot * /etc/caddy/site",
        // The feed is at /_railway/.
        "\t@feed path /_railway/*",
        "\theader @feed Cache-Control \"no-store\"",
        "\theader @feed Vary \"Origin\"",
    ]
    .map(String::from)
    .to_vec();
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '/' | '*'))
    };
    let hosts: Vec<&String> = hosts.iter().filter(|h| plain(h)).collect();
    if !hosts.is_empty() {
        lines.extend([
            "\t@feedForeign {".to_string(),
            "\t\tpath /_railway/*".into(),
            format!(
                "\t\tnot host {}",
                hosts
                    .iter()
                    .map(|h| h.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            "\t}".into(),
            "\trespond @feedForeign 403".into(),
        ]);
    }
    for (n, origin) in origins
        .iter()
        .filter(|o| plain(o) && !o.contains('*'))
        .enumerate()
    {
        lines.extend([
            format!("\t@feedFrom{n} {{"),
            "\t\tpath /_railway/*".into(),
            format!("\t\theader Origin {origin}"),
            "\t}".into(),
            format!("\theader @feedFrom{n} Access-Control-Allow-Origin \"{origin}\""),
            format!("\theader @feedFrom{n} Access-Control-Allow-Methods \"GET, OPTIONS\""),
            format!("\theader @feedFrom{n} Access-Control-Allow-Headers \"Authorization\""),
        ]);
    }
    lines.extend(
        [
            "\t@feedPreflight {",
            "\t\tmethod OPTIONS",
            "\t\tpath /_railway/*",
            "\t}",
            "\theader @feedPreflight Access-Control-Max-Age \"600\"",
            "\trespond @feedPreflight 204",
        ]
        .map(String::from),
    );
    lines
}

// ---------------------------------------------------------------------------------------------------------------
// The router's access log.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouterLogEntry {
    pub logger: String,
    pub arrived: i64,
    pub answered: i64,
    pub method: String,
    pub path: String,
    pub status: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_gone: Option<bool>,
}

/// One line of the router's output, if it is an access line of one of the engine's loggers. Pure.
pub fn parse_router_log(line: &str) -> Option<RouterLogEntry> {
    let from = line.find("{\"")?;
    if !line.contains("\"http.log.access.railway_") {
        return None;
    }
    let row: Value = serde_json::from_str(&line[from..]).ok()?;
    // Caddy writes these typed: `logger` a string, `ts` and `duration` numbers, `status` an integer, each header a
    // list of strings.
    let logger = row.get("logger").and_then(Value::as_str).unwrap_or("");
    let logger = logger
        .strip_prefix("http.log.access.")
        .unwrap_or(logger)
        .to_string();
    let ts = row.get("ts").and_then(Value::as_f64)?;
    if !logger.starts_with("railway_") {
        return None;
    }
    let first_of = |headers: Option<&Value>, name: &str| -> Option<String> {
        headers?
            .as_object()?
            .iter()
            .find(|(key, _)| key.to_lowercase() == name)?
            .1
            .get(0)?
            .as_str()
            .map(String::from)
    };
    let header = |name: &str| first_of(row.get("resp_headers"), name);
    let duration = row.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let request = row.get("request");
    let method = request
        .and_then(|r| r.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let uri = request
        .and_then(|r| r.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = row.get("status").and_then(Value::as_i64).unwrap_or(0);
    let number = |text: String| text.trim().parse::<i64>().ok();
    let generation = header("x-railway-generation").and_then(number);
    let pending = header("x-railway-pending").and_then(number);
    Some(RouterLogEntry {
        arrived: ((ts - duration) * 1000.0).round() as i64,
        answered: (ts * 1000.0).round() as i64,
        method,
        path: uri.split('?').next().unwrap_or("").to_string(),
        status,
        generation,
        refused: (header("x-railway-hold").as_deref() == Some("refused")).then_some(true),
        held: logger.starts_with("railway_public_").then(|| {
            public_held(first_of(request.and_then(|r| r.get("headers")), "user-agent").as_deref())
        }),
        pending,
        daemon_gone: (header("x-railway-engine").as_deref() == Some("gone")).then_some(true),
        logger,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// The production set, beside the dev servers.
// ---------------------------------------------------------------------------------------------------------------

/// A store: a database, or the bucket storage.
pub fn is_store_key(plan: &LocalPlan, key: &str) -> bool {
    key == STORAGE_KEY
        || plan
            .services
            .iter()
            .any(|service| service.key == key && service.kind == ServiceKind::Database)
}

/// The plan of the production set. Pure.
pub fn beside_plan(plan: &LocalPlan, image: impl Fn(&LocalService) -> Option<String>) -> LocalPlan {
    let services: Vec<LocalService> = plan
        .services
        .iter()
        .filter(|service| service.kind != ServiceKind::Database)
        .map(|service| {
            let mut next = service.clone();
            next.dev = None;
            next.dev_found = None;
            next.image = image(service).unwrap_or_else(|| service.image.clone());
            next.mode = Some(ServiceMode::ProductionImage);
            next.mode_chosen =
                Some("the production set: its image as built, beside the dev servers".into());
            next.tcp = Vec::new();
            next.restart = "no".into();
            next.depends_on = service
                .depends_on
                .iter()
                .filter(|key| !is_store_key(plan, key))
                .cloned()
                .collect();
            next.volumes = service
                .volumes
                .iter()
                .map(|volume| plan::ServiceVolume {
                    volume: volume.volume.clone(),
                    mount_path: volume.mount_path.clone(),
                    host_path: None,
                    own: None,
                })
                .collect();
            next
        })
        .collect();
    let volumes: Vec<String> = services
        .iter()
        .flat_map(|service| service.volumes.iter().map(|v| v.volume.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    LocalPlan {
        slug: beside_project(&plan.slug),
        services,
        storage: None,
        volumes,
        ..plan.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BesideStore {
    pub key: String,
    pub name: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BesideRendered {
    pub rendered: Rendered,
    pub stores: Vec<BesideStore>,
    pub consumers: Vec<String>,
    pub listens: Vec<u16>,
    pub network: String,
}

/// The production set as its own Compose project `<slug>-v`. `env` is the dev
/// project's (`RenderEnv::read(S)`); the render itself reads `<state>/beside`, which holds neither a hold port nor a
/// feed token.
pub fn render_beside(
    plan: &LocalPlan,
    env: &RenderEnv,
    options: &ContainerNetwork,
    image: impl Fn(&LocalService) -> Option<String>,
) -> BesideRendered {
    let beside = beside_plan(plan, image);
    let beside_env = RenderEnv {
        state_dir: format!("{}/beside", env.state_dir),
        hold_port: None,
        feed_token: None,
        cpus: env.cpus,
        every_interface: env.every_interface,
    };
    let mut rendered = render(&beside, &beside_env, options);
    let listens: Vec<u16> = std::iter::once(plan.router.port)
        .chain(plan.router.routes.iter().map(|r| r.listen))
        .chain(plan.router.canvas_sites.iter().map(|s| s.listen))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if let Some(router) = rendered.compose.services.get_mut(ROUTER_KEY) {
        router.ports = Some(listens.iter().map(|p| format!("127.0.0.1:0:{p}")).collect());
        router
            .labels
            .get_or_insert_with(IndexMap::new)
            .insert("dev.railway.local.kind".into(), "beside-router".to_string());
    }
    for service in rendered.compose.services.values_mut() {
        service.restart = Some("no".into());
        let labels = service.labels.get_or_insert_with(IndexMap::new);
        labels.shift_remove(RESTART_LABEL);
        labels.insert(BESIDE_LABEL.into(), plan.slug.clone());
    }
    let mut stores: Vec<BesideStore> = plan
        .services
        .iter()
        .filter(|service| service.kind == ServiceKind::Database)
        .map(|service| BesideStore {
            key: service.key.clone(),
            name: service.name.clone(),
            aliases: unique([service.private_domain.clone(), service.key.clone()]),
        })
        .collect();
    if plan.storage.is_some() {
        let names = plan
            .buckets
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        stores.push(BesideStore {
            key: STORAGE_KEY.into(),
            name: if names.is_empty() {
                "storage".into()
            } else {
                names
            },
            aliases: vec!["storage.railway.internal".into(), STORAGE_KEY.into()],
        });
    }
    let routed: HashSet<&str> = plan
        .router
        .routes
        .iter()
        .map(|r| r.upstream.as_str())
        .collect();
    let named: HashSet<&str> = plan
        .services
        .iter()
        .flat_map(|s| s.refs.iter().map(|r| r.target.as_str()))
        .collect();
    let consumers = beside
        .services
        .iter()
        .filter(|s| {
            s.cron.is_none()
                && !routed.contains(s.key.as_str())
                && s.healthcheck.is_none()
                && !named.contains(s.name.as_str())
        })
        .map(|s| s.key.clone())
        .collect();
    rendered.cron_jobs.clear();
    BesideRendered {
        network: format!("{}_default", beside.slug),
        rendered,
        stores,
        consumers,
        listens,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The daemon's seams: the shared plan type (`/plan/up` is up.rs's).
// ---------------------------------------------------------------------------------------------------------------

/// A plan written by hand in a test, with every field the plan model requires and the test leaves out filled as an
/// empty or zero value: a build's builder is `dockerfile` (run as words, as a build that names none), a variable's
/// origin `config`, a dev spec keeps nothing.
#[cfg(test)]
pub(crate) fn hand_plan(mut plan: Value) -> Value {
    fn fill(object: &mut Value, defaults: Value) {
        if let (Some(object), Value::Object(defaults)) = (object.as_object_mut(), defaults) {
            for (key, value) in defaults {
                object.entry(key).or_insert(value);
            }
        }
    }
    fill(
        &mut plan,
        serde_json::json!({ "project": "", "environment": "", "buckets": [], "volumes": [], "off": [], "offRefs": [],
            "attached": [], "notEmulated": [], "warnings": [] }),
    );
    if let Some(services) = plan.get_mut("services").and_then(Value::as_array_mut) {
        for service in services {
            *service = hand_service(service.take());
        }
    }
    plan
}

/// [`hand_plan`] for one service.
#[cfg(test)]
pub(crate) fn hand_service(mut service: Value) -> Value {
    fn fill(object: &mut Value, defaults: Value) {
        if let (Some(object), Value::Object(defaults)) = (object.as_object_mut(), defaults) {
            for (key, value) in defaults {
                object.entry(key).or_insert(value);
            }
        }
    }
    fill(
        &mut service,
        serde_json::json!({ "address": "", "preDeploy": [], "declaredReplicas": 0, "env": {}, "tcp": [], "volumes": [],
            "dependsOn": [], "refs": [] }),
    );
    if let Some(build) = service.get_mut("build") {
        fill(
            build,
            serde_json::json!({ "builder": "dockerfile", "tag": "" }),
        );
    }
    if let Some(dev) = service.get_mut("dev") {
        fill(dev, serde_json::json!({ "keep": [] }));
    }
    if let Some(env) = service.get_mut("env").and_then(Value::as_object_mut) {
        for entry in env.values_mut() {
            fill(entry, serde_json::json!({ "origin": "config" }));
        }
    }
    service
}

// ---- the feed token and the router file's rewrites -------------------------------------

/// A token as one is written: at least 32 of `A-Za-z0-9_-`.
fn is_token(text: &str) -> bool {
    text.len() >= 32
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The stack's token for the full documents, read, or made on first use (32 random
/// bytes as hex, `<token>\n`, 0600). `None` only where there is no state directory, or it cannot
/// be written. The router's file is rendered with it.
pub fn feed_token(state_dir: &Path) -> Option<String> {
    let file = state_dir.join(names::FEED_TOKEN_FILE);
    if let Ok(have) = std::fs::read_to_string(&file) {
        let have = have.trim();
        if is_token(have) {
            return Some(have.to_string());
        }
    }
    mint_token(state_dir)
}

fn mint_token(state_dir: &Path) -> Option<String> {
    if !state_dir.exists() {
        return None;
    }
    let bytes: [u8; 32] = rand::random();
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let file = state_dir.join(names::FEED_TOKEN_FILE);
    super::base::file::write_private(&file, format!("{token}\n")).ok()?;
    Some(token)
}

/// What `feed_token_for` did.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenFate {
    /// This machine's own token, as it was.
    Kept(String),
    /// None was there: made now.
    Made(String),
    /// The token on disk was another machine's (a clone, a template start, a resume carries its
    /// source's disk) or nobody's: a new one replaced it. The router's file must be rendered
    /// again with it (`compose.rs`), or the full documents answer 401.
    Replaced(String),
}

impl TokenFate {
    pub fn token(&self) -> &str {
        match self {
            TokenFate::Kept(t) | TokenFate::Made(t) | TokenFate::Replaced(t) => t,
        }
    }
}

/// The feed token as THIS machine's own (a copy of the disk keeps its source's token, so without this
/// whoever was given the source's token would read every copy's build output, logs and diffs). The
/// machine that made the token is written beside it in `feed-token.owner`; a token whose owner is not
/// `here` (or not recorded) is replaced. Outside a machine (`here` empty) this is `feed_token`. The
/// token file itself keeps its format: the server reads it.
pub fn feed_token_for(state_dir: &Path, here: &str) -> Option<TokenFate> {
    if here.is_empty() {
        let had = std::fs::read_to_string(state_dir.join(names::FEED_TOKEN_FILE))
            .ok()
            .is_some_and(|t| is_token(t.trim()));
        let token = feed_token(state_dir)?;
        return Some(if had {
            TokenFate::Kept(token)
        } else {
            TokenFate::Made(token)
        });
    }
    let owner_file = state_dir.join(names::FEED_TOKEN_OWNER_FILE);
    let have = std::fs::read_to_string(state_dir.join(names::FEED_TOKEN_FILE))
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| is_token(t));
    let owner = std::fs::read_to_string(&owner_file)
        .ok()
        .map(|o| o.trim().to_string());
    let fate = match (have, owner.as_deref() == Some(here)) {
        (Some(token), true) => return Some(TokenFate::Kept(token)),
        (Some(_), false) => TokenFate::Replaced(mint_token(state_dir)?),
        (None, _) => TokenFate::Made(mint_token(state_dir)?),
    };
    super::base::file::write_atomic_if_changed(&owner_file, format!("{here}\n"), 0o600).ok()?;
    Some(fate)
}

/// `feed_token_for` at the daemon's start, with the router told. When the token on disk was
/// another machine's, the router's file a cloned disk carried still asks for the old one, so the
/// full documents would answer 401 to this machine's holder and 200 to the source's. The file is
/// rewritten with the new token and its id made again (the router runs with `--watch`, so it
/// reloads). A file that does not carry the old token is left alone: the next render writes it.
pub fn rotate_feed_token(state_dir: &Path, here: &str) -> Option<TokenFate> {
    let old = std::fs::read_to_string(state_dir.join(names::FEED_TOKEN_FILE))
        .ok()
        .map(|t| t.trim().to_string());
    let fate = feed_token_for(state_dir, here)?;
    if let (TokenFate::Replaced(new), Some(old)) = (&fate, old) {
        let file = state_dir.join(names::CADDYFILE);
        if let Ok(text) = std::fs::read_to_string(&file)
            && let Some(rekeyed) = rekey_caddyfile(&text, &old, new)
        {
            let mode = std::fs::metadata(&file)
                .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
                .unwrap_or(0o644);
            // Not written: the router keeps the old token until the next render writes its file with the new one.
            let _ = super::base::file::write_atomic_if_changed(&file, &rekeyed, mode);
        }
    }
    Some(fate)
}

/// The router's file with `old` token replaced by `new`, its id (the first 12 hex of the SHA-256
/// of the file with the id unset, compose.rs `caddyfile`) made again. `None` when the file does not
/// carry `old`.
pub fn rekey_caddyfile(text: &str, old: &str, new: &str) -> Option<String> {
    let bearer = |t: &str| format!("\"Bearer {t}\"");
    if old.is_empty() || !text.contains(&bearer(old)) {
        return None;
    }
    let out = text.replace(&bearer(old), &bearer(new));
    Some(with_id_made_again(out))
}

/// The router's file with its id (the first 12 hex of the SHA-256 of the file with the id unset) made again.
fn with_id_made_again(mut out: String) -> String {
    if let Some(id) = router_file_id(&out) {
        let line = |id: &str| format!("respond {ROUTER_FILE_PATH} \"{id}\" 200");
        out = stamp_id(out.replacen(&line(&id), &line(ROUTER_FILE_UNSET), 1));
    }
    out
}

/// The router's file with every hold asked at `old` asked at `new` (compose.rs: `forward_auth …
/// host.docker.internal:<hold port> {`), its id made again. `None` when the file asks no hold at `old`.
pub fn rehold_caddyfile(text: &str, old: u16, new: u16) -> Option<String> {
    let at = |port: u16| format!("host.docker.internal:{port} {{");
    if !text.contains(&at(old)) {
        return None;
    }
    Some(with_id_made_again(text.replace(&at(old), &at(new))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::stack_engine::plan::CRON_KEY;
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/commands/stack_engine/fixtures")
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Golden {
        plan: LocalPlan,
        env: RenderEnv,
        options: ContainerNetwork,
    }

    fn golden_names() -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(fixtures().join("compose"))
            .expect("fixtures/compose")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect();
        names.sort();
        names
    }

    fn load(name: &str) -> Golden {
        let text = std::fs::read_to_string(fixtures().join("compose").join(name)).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn demo() -> Golden {
        load("demo.json")
    }

    // A change to one service's own definition (api's pre-deploy command, its start command, its image) renders the
    // other services exactly as before: Compose's hash of db, cache and the router must not move, or an edit to the
    // api recreates them (found live: db and cache started again on an edit to api's pre-deploy line).
    #[test]
    fn a_change_to_one_service_renders_the_others_the_same() {
        for name in golden_names() {
            let golden = load(&name);
            let Some(api) = golden
                .plan
                .services
                .iter()
                .position(|s| !s.pre_deploy.is_empty())
            else {
                continue;
            };
            let before = render(&golden.plan, &golden.env, &golden.options);
            type Change = Box<dyn Fn(&mut LocalPlan)>;
            let changes: Vec<Change> = vec![
                Box::new(move |p: &mut LocalPlan| {
                    p.services[api].pre_deploy = vec!["echo other".into()]
                }),
                Box::new(move |p: &mut LocalPlan| {
                    p.services[api].start = Some("node other.js".into())
                }),
                Box::new(move |p: &mut LocalPlan| p.services[api].image = "other:tag".into()),
            ];
            let key = golden.plan.services[api].key.clone();
            for change in changes {
                let mut plan = golden.plan.clone();
                change(&mut plan);
                let after = render(&plan, &golden.env, &golden.options);
                for (other, definition) in before.compose.services.iter() {
                    if *other == key || other.starts_with(&format!("{key}-")) {
                        continue;
                    }
                    let now = after.compose.services.get(other);
                    assert_eq!(
                        serde_json::to_value(now).unwrap(),
                        serde_json::to_value(Some(definition)).unwrap(),
                        "{name}: {other} rendered differently after a change to {key} alone"
                    );
                }
            }
        }
    }

    // "compose: pre-deploy, cron, replicas, aliases and routes"
    #[test]
    fn predeploy_cron_replicas_aliases_and_routes() {
        let golden = demo();
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let services = &rendered.compose.services;
        assert_eq!(rendered.one_shot, vec!["api-predeploy"]);
        assert_eq!(rendered.cron, vec!["heartbeat"]);
        assert!(!rendered.long_running.contains(&"heartbeat".to_string()));
        // The api is a Railpack build: its image keeps its own entrypoint and is handed the whole command (as
        // production runs a pre-deploy command, startcommand.go `Argv`).
        let step = services.get("api-predeploy").unwrap();
        assert!(step.entrypoint.is_none());
        assert_eq!(
            step.command.as_ref().unwrap(),
            &vec!["bun run src/migrate.ts"]
        );
        let api = services.get("api").unwrap();
        let depends = api.depends_on.as_ref().unwrap();
        assert_eq!(
            depends.get("api-predeploy").unwrap().condition,
            "service_completed_successfully"
        );
        assert_eq!(depends.get("db").unwrap().condition, "service_healthy");
        assert_eq!(api.deploy.as_ref().unwrap().replicas, 2);
        assert_eq!(
            api.networks
                .as_ref()
                .unwrap()
                .get("default")
                .unwrap()
                .aliases,
            vec!["api.railway.internal"]
        );
        assert_eq!(
            services
                .get("heartbeat")
                .unwrap()
                .profiles
                .as_ref()
                .unwrap(),
            &vec!["cron"]
        );
        assert_eq!(
            rendered.cron_jobs,
            [CronJob {
                container: "sampleapp-heartbeat-1".into(),
                schedule: "*/5 * * * *".into()
            }]
        );
        assert_eq!(
            services.get("db").unwrap().ports.as_ref().unwrap(),
            &vec!["127.0.0.1:5432:5432"]
        );
        assert!(
            rendered
                .caddyfile
                .contains("http://api.sampleapp.localhost:80 {")
        );
        let mut aliases = services
            .get(ROUTER_KEY)
            .unwrap()
            .networks
            .as_ref()
            .unwrap()
            .get("default")
            .unwrap()
            .aliases
            .clone();
        aliases.sort();
        assert_eq!(
            aliases,
            vec![
                "api.sampleapp.localhost",
                "hello.sampleapp.localhost",
                "storage.sampleapp.localhost",
                "web.sampleapp.localhost"
            ]
        );
    }

    /// Production runs each pre-deploy command in a container of its own, in order, of the service's image and
    /// variables, with none of its volumes and never restarted, the command read as a start
    /// command is: here one Compose service per command, each waiting on the one before, the service on the last.
    #[test]
    fn each_pre_deploy_command_runs_alone_in_order_with_no_volumes() {
        let mut golden = load("demo.json");
        let api = golden
            .plan
            .services
            .iter_mut()
            .find(|s| s.name == "api")
            .unwrap();
        api.pre_deploy = vec![
            "bun run src/migrate.ts".into(),
            "  ".into(),
            "bun run src/seed.ts --env $RAILWAY_ENVIRONMENT".into(),
        ];
        api.volumes = vec![
            serde_json::from_value(
                serde_json::json!({ "volume": "api-data", "mountPath": "/data" }),
            )
            .unwrap(),
        ];
        let key = api.key.clone();
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let (first, second) = (format!("{key}-predeploy"), format!("{key}-predeploy-2"));
        assert_eq!(rendered.one_shot, vec![first.clone(), second.clone()]);
        let services = &rendered.compose.services;
        assert!(
            services.get(&format!("{key}-predeploy-3")).is_none(),
            "an empty command is left out"
        );
        for step in [&first, &second] {
            let step = services.get(step).unwrap();
            assert!(step.volumes.is_none(), "a pre-deploy step mounts no volume");
            assert_eq!(step.restart.as_deref(), Some("no"));
            assert_eq!(step.image, services.get(&key).unwrap().image);
        }
        assert!(services.get(&key).unwrap().volumes.is_some());
        // The api is built by Railpack: its image's own entrypoint is kept and the whole command is handed to it.
        assert!(services.get(&first).unwrap().entrypoint.is_none());
        assert_eq!(
            services.get(&second).unwrap().command,
            Some(vec![
                "bun run src/seed.ts --env $$RAILWAY_ENVIRONMENT".to_string()
            ])
        );
        let after = services.get(&second).unwrap().depends_on.as_ref().unwrap();
        assert_eq!(
            after.get(&first).unwrap().condition,
            "service_completed_successfully"
        );
        let main = services.get(&key).unwrap().depends_on.as_ref().unwrap();
        assert_eq!(
            main.get(&second).unwrap().condition,
            "service_completed_successfully"
        );
        assert!(main.get(&first).is_none());
    }

    // "compose: dollar signs in values are not interpolated"
    #[test]
    fn dollar_signs_are_not_interpolated() {
        let golden = load("dollars.json");
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let shop = rendered.compose.services.get("shop").unwrap();
        assert_eq!(
            shop.environment.as_ref().unwrap().get("PRICE").unwrap(),
            "costs $$5"
        );
        // A plain image runs its start command's words with no shell (startcommand.go `Argv`): `$HOME` reaches the
        // program as written, so Compose must not read it either.
        assert_eq!(shop.entrypoint.as_ref().unwrap(), &vec!["echo", "$$HOME"]);
        assert!(shop.command.is_none());
    }

    // "restart policy, run-once and cron map to compose restart and profiles"
    #[test]
    fn restart_policies_map_to_compose() {
        let golden = load("policies.json");
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let restart = |k: &str| {
            rendered
                .compose
                .services
                .get(k)
                .unwrap()
                .restart
                .clone()
                .unwrap()
        };
        assert_eq!(restart("default"), "on-failure");
        assert_eq!(restart("always"), "always");
        assert_eq!(restart("capped"), "on-failure:4");
        assert_eq!(restart("once"), "no");
        assert_eq!(restart("nightly"), "no");
        assert_eq!(rendered.cron, vec!["nightly"]);
        assert!(rendered.one_shot.is_empty());
        assert!(
            rendered
                .compose
                .services
                .get("nightly")
                .unwrap()
                .deploy
                .is_none()
        );
        assert!(!rendered.long_running.contains(&CRON_KEY.to_string()));
        assert!(!rendered.compose.services.contains_key(CRON_KEY));
    }

    /// On the workspace path (a hold port), every workload container's Docker restart is `no` and its real policy is
    /// the label; the router keeps its own.
    #[test]
    fn workspace_path_moves_the_restart_policy_into_a_label() {
        let mut golden = load("policies.json");
        golden.env.hold_port = Some(45678);
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        for (key, service) in rendered.compose.services.iter() {
            if key == ROUTER_KEY {
                assert_eq!(service.restart.as_deref(), Some("on-failure"));
                assert!(
                    service
                        .labels
                        .as_ref()
                        .unwrap()
                        .get(RESTART_LABEL)
                        .is_none()
                );
                continue;
            }
            assert_eq!(service.restart.as_deref(), Some("no"), "{key}");
        }
        let label = |k: &str| {
            rendered
                .compose
                .services
                .get(k)
                .unwrap()
                .labels
                .as_ref()
                .unwrap()
                .get(RESTART_LABEL)
                .cloned()
        };
        assert_eq!(label("capped").as_deref(), Some("on-failure:4"));
        assert_eq!(label("always").as_deref(), Some("always"));
    }

    // The images the engine starts by itself run the code their digest names, whatever their tag says later.
    #[test]
    fn the_engines_own_images_are_pinned_by_digest() {
        for image in [IMAGE_ROUTER, IMAGE_STORAGE] {
            assert!(image.contains("@sha256:"), "{image}");
        }
    }

    // On a person's machine the router's external routes are published on its loopback only: nobody else on the
    // network reaches the apps or the public state document; in a machine they stay on every address.
    #[test]
    fn without_listen_all_external_routes_are_published_on_the_loopback_only() {
        let mut golden = load("demo-public.json");
        golden.env.every_interface = false;
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let ports = rendered
            .compose
            .services
            .get(ROUTER_KEY)
            .unwrap()
            .ports
            .clone()
            .unwrap();
        assert_eq!(
            ports,
            [
                "127.0.0.1:80:80",
                "127.0.0.1:8101:8101",
                "127.0.0.1:8102:8102",
                "127.0.0.1:8104:8104"
            ]
        );
    }

    // "a real public domain keeps https and gets its own router port"
    #[test]
    fn real_public_domain_gets_its_own_router_port() {
        let golden = load("demo-public.json");
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        let router = rendered.compose.services.get(ROUTER_KEY).unwrap();
        assert_eq!(
            router.ports.as_ref().unwrap(),
            &vec!["127.0.0.1:80:80", "8101:8101", "8102:8102", "8104:8104"]
        );
        assert!(
            rendered
                .caddyfile
                .contains("http://web-abc.up.railway.app:8101 {")
        );
        assert!(
            rendered
                .caddyfile
                .contains("http://sampleapp.localhost:80, http://canvas-abc.up.railway.app:8104 {")
        );
    }

    // "attaching a machine to a real service of the environment …"
    #[test]
    fn attached_names_get_an_address_and_every_container_the_isolated_resolvers() {
        let golden = load("attach.json");
        let network = container_network(
            &golden.plan,
            &[Attached {
                name: "cache".into(),
                addresses: vec!["fd12::1:2".into(), "10.254.1.9".into()],
            }],
            Some(vec!["8.8.8.8".into(), "1.1.1.1".into()]),
        );
        assert_eq!(network, golden.options);
        let rendered = render(&golden.plan, &golden.env, &network);
        for (name, service) in rendered.compose.services.iter() {
            assert_eq!(
                service.extra_hosts.as_ref().unwrap(),
                &vec!["cache.railway.internal:10.254.1.9"],
                "{name}"
            );
            assert_eq!(
                service.dns.as_ref().unwrap(),
                &vec!["8.8.8.8", "1.1.1.1"],
                "{name}"
            );
        }
        let none = container_network(
            &golden.plan,
            &[Attached {
                name: "cache".into(),
                addresses: vec![],
            }],
            None,
        );
        assert_eq!(none, ContainerNetwork::default());
        let other = container_network(
            &golden.plan,
            &[Attached {
                name: "db".into(),
                addresses: vec!["10.0.0.1".into()],
            }],
            None,
        );
        assert_eq!(other, ContainerNetwork::default());
    }

    // While networks are blocked, containers get the resolvers the caller named (`--dns`); none named, or nothing
    // blocked, containers resolve as Docker does by default.
    #[test]
    fn isolated_resolvers_while_networks_are_blocked() {
        let blocked = crate::commands::stack_engine::stack::guard::blocked(
            &["fd12::/16".into()],
            Some("search example.internal\nnameserver fd12::10\n"),
        );
        // No resolver is chosen for the caller: with none named (`--dns`), containers keep the machine's own.
        assert_eq!(isolated_dns(blocked.as_ref()), None);
        assert_eq!(isolated_dns(None), None);
        let named = vec!["192.0.2.53".to_string(), "2001:db8::53".to_string()];
        assert_eq!(
            dns_while_blocked(blocked.as_ref(), &named),
            Some(named.clone())
        );
        assert_eq!(dns_while_blocked(None, &named), None);
        let golden = demo();
        let isolated = render(
            &golden.plan,
            &golden.env,
            &ContainerNetwork {
                dns: dns_while_blocked(blocked.as_ref(), &named),
                extra_hosts: None,
            },
        );
        assert!(isolated.compose.services.len() > 5);
        for (name, service) in isolated.compose.services.iter() {
            assert_eq!(service.dns.as_ref().unwrap(), &named, "{name}");
        }
    }

    // A stopped service's short name must not resolve through the machine's search domains to the environment's own
    // service: the router and every other container resolve names on the project's network only.
    #[test]
    fn no_container_resolves_through_the_machines_search_domains() {
        for name in golden_names() {
            let golden = load(&name);
            let rendered = render(&golden.plan, &golden.env, &golden.options);
            assert!(rendered.compose.services.contains_key(ROUTER_KEY), "{name}");
            for (key, service) in rendered.compose.services.iter() {
                assert_eq!(
                    service.dns_search.as_deref(),
                    Some(&[".".to_string()][..]),
                    "{name}: {key}"
                );
            }
        }
    }

    // "every command the engine renders is exec'd when it is one simple command …"
    #[test]
    fn exec_form_of_simple_commands_only() {
        assert_eq!(exec_form("node server.js"), "exec node server.js");
        assert_eq!(
            exec_form("  bun run src/index.ts "),
            "exec bun run src/index.ts"
        );
        assert_eq!(
            exec_form("NODE_ENV=production PORT=3000 node server.js"),
            "NODE_ENV=production PORT=3000 exec node server.js"
        );
        assert_eq!(
            exec_form("GREETING=\"hello there\" ./run.sh"),
            "GREETING=\"hello there\" exec ./run.sh"
        );
        assert_eq!(
            exec_form("uvicorn main:app --port ${PORT:-8000}"),
            "exec uvicorn main:app --port ${PORT:-8000}"
        );
        for left in [
            "npm run migrate && node server.js",
            "a; b",
            "a | b",
            "node server.js > out.log",
            "node server.js &",
            "echo $(date)",
            "echo `date`",
            "(cd app; node x)",
            "exec node server.js",
            "cd app",
            "echo $HOME",
            "if true",
            "a\nb",
            "",
        ] {
            assert_eq!(exec_form(left), left, "{left:?}");
        }
    }

    /// The demo plan with public addresses published (`demo-public.json`).
    fn sites(caddyfile: &str) -> Vec<String> {
        static SITE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n(?:http://|:)").unwrap());
        // `split(/\n(?=http:\/\/|:)/)`: the lookahead's text stays with the next site.
        let mut out = Vec::new();
        let mut from = 0;
        for m in SITE.find_iter(caddyfile) {
            out.push(caddyfile[from..m.start()].to_string());
            from = m.start() + 1;
        }
        out.push(caddyfile[from..].to_string());
        out
    }

    // "the router rewrites only a machine's published addresses, only when told whose
    // dashboard it is, and answers a request for the app's own headers as they are"
    #[test]
    fn the_router_rewrites_frame_headers_only_on_published_addresses_when_told() {
        let dash = vec!["https://dashboard.example.com".to_string()];
        let mut local = demo();
        local.plan.router.frame_origins = Some(dash.clone());
        assert!(
            !render(&local.plan, &local.env, &local.options)
                .caddyfile
                .contains("header_down"),
            "a local route is served as the app sends it"
        );
        let published = load("demo-public.json");
        assert!(
            !render(&published.plan, &published.env, &published.options)
                .caddyfile
                .contains("header_down")
        );
        let mut hosted = load("demo-public.json");
        hosted.plan.router.frame_origins = Some(dash.clone());
        let caddyfile = render(&hosted.plan, &hosted.env, &hosted.options).caddyfile;
        let all = sites(&caddyfile);
        let web = all
            .iter()
            .find(|s| s.starts_with("http://web-abc.up.railway.app:8101"))
            .unwrap();
        assert!(web.contains(r#"header_down Content-Security-Policy "(?i)(^|[;,])(\s*)frame-ancestors(\s+[^;,\s]+)*" "${1}${2}frame-ancestors https://dashboard.example.com""#), "{web}");
        assert!(web.contains("header_down -X-Frame-Options"));
        assert!(web.contains(&format!("@asis header {AS_IS_HEADER} app")));
        // Two header operations, and `Cache-Control: no-cache` on the framed path, so a preview shows an edited
        // stylesheet at once.
        assert!(
            web.contains(r#"header_down Cache-Control "no-cache""#),
            "{web}"
        );
        assert_eq!(
            web.matches("header_down").count(),
            3,
            "two header operations for the framed site, one for the no-cache path, and no more"
        );
        assert_eq!(
            web.matches("reverse_proxy {").count(),
            2,
            "one proxy that rewrites, one that does not"
        );
        let canvas = all
            .iter()
            .find(|s| s.contains("canvas-abc.up.railway.app"))
            .unwrap();
        assert!(
            !canvas.contains("header_down"),
            "the canvas site is the engine's own"
        );
        let proxied = caddy_framed_proxy(&["\t\tto x:1".to_string()], &dash);
        assert_eq!(
            proxied
                .iter()
                .filter(|l| l.contains("to x:1"))
                .cloned()
                .collect::<Vec<_>>(),
            vec!["\t\t\tto x:1", "\t\t\tto x:1"]
        );
    }

    // A cron service's schedule is the engine's to run (docker.rs `CronRunner`): no container of the project holds the
    // Docker socket, and no scheduler container is made. The job is created, never started by `up` (profile), runs as
    // one container, and its schedule names that container.
    #[test]
    fn no_container_holds_the_docker_socket_and_each_cron_service_is_a_scheduled_job() {
        let plain = load("sdk-minimal.json");
        let rendered = render(&plain.plan, &plain.env, &plain.options);
        assert!(rendered.cron_jobs.is_empty());
        let workers = load("sdk-workers.json");
        let rendered = render(&workers.plan, &workers.env, &workers.options);
        assert!(!rendered.compose.services.contains_key(CRON_KEY));
        assert!(!rendered.long_running.contains(&CRON_KEY.to_string()));
        for (key, service) in rendered.compose.services.iter() {
            assert!(
                !service
                    .volumes
                    .iter()
                    .flatten()
                    .any(|v| v.contains("docker.sock")),
                "{key} holds the Docker socket"
            );
        }
        let job = rendered.compose.services.get("scheduler").unwrap();
        assert_eq!(job.profiles.as_ref().unwrap(), &vec!["cron"]);
        assert!(job.deploy.is_none());
        assert_eq!(
            rendered.cron_jobs,
            [CronJob {
                container: "background-workers-scheduler-1".into(),
                schedule: "0 2 * * *".into()
            }]
        );
    }

    // "a slice mounts a directory that already holds a volume's data" (its compose half).
    #[test]
    fn a_slice_mount_is_the_directory_and_not_a_volume() {
        let golden = load("slice-mounts.json");
        let db = golden.plan.services.iter().find(|s| s.key == "db").unwrap();
        assert_eq!(db.volumes[0].host_path.as_deref(), Some("/data/postgres"));
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        assert_eq!(
            rendered
                .compose
                .services
                .get("db")
                .unwrap()
                .volumes
                .as_ref()
                .unwrap(),
            &vec![format!("/data/postgres:{}", db.volumes[0].mount_path)]
        );
        assert!(
            rendered
                .compose
                .volumes
                .get(&db.volumes[0].volume)
                .is_none()
        );
    }

    // "a dev server is up once its port answers": a service under a dev command is checked by its port taking a
    // connection (nothing sent, so no request is cut off), with no start period that ends in failure; its production
    // check is left as it was for everything else.
    #[test]
    fn a_dev_command_is_checked_by_its_port_and_never_timed_out_at_start() {
        let golden = demo();
        let mut made = golden.plan.clone();
        let at = made
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none() && s.kind != "database")
            .unwrap();
        made.services[at].port = Some(3000);
        made.services[at].healthcheck = Some(crate::commands::stack_engine::types::Healthcheck {
            test: "curl".into(),
            timeout_sec: 30,
            path: Some("/health".into()),
        });
        let own = effective_healthcheck(&made.services[at]).unwrap();
        assert_eq!(
            own.path.as_deref(),
            Some("/health"),
            "no dev command: its own"
        );
        made.services[at].dev = Some(plan::DevSpec {
            command: Some("vite dev".into()),
            reload: crate::commands::stack_engine::types::Reload::Watches,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        let dev = effective_healthcheck(&made.services[at]).unwrap();
        assert_eq!(dev.path, None);
        assert_eq!(dev.test, port_test(3000));
        assert!(dev.test.contains("/dev/tcp/127.0.0.1/3000"));
        assert!(!dev.test.contains("GET"), "nothing is sent");
        let key = made.services[at].key.clone();
        let rendered = render(&made, &golden.env, &golden.options).compose.services;
        let check = rendered.get(&key).unwrap().healthcheck.clone().unwrap();
        assert_eq!(check.start_period, "86400s");
        assert!(check.test[1].contains("3000"));
        // The restart floor (no dev command): the service's own check again.
        made.services[at].dev.as_mut().unwrap().command = None;
        assert_eq!(
            effective_healthcheck(&made.services[at])
                .unwrap()
                .path
                .as_deref(),
            Some("/health")
        );
    }

    // "a dev container stops at once": a service in dev mode runs under Docker's init, which passes the stop on to the
    // command a shell or package manager started; a service running its image as built is left as it was.
    #[test]
    fn a_dev_container_runs_under_dockers_init() {
        let golden = demo();
        let mut made = golden.plan.clone();
        let at = made
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none() && s.kind != "database")
            .unwrap();
        let key = made.services[at].key.clone();
        made.services[at].dev = None;
        let rendered = render(&made, &golden.env, &golden.options).compose.services;
        assert_eq!(
            rendered.get(&key).unwrap().init,
            None,
            "as built: as it was"
        );
        made.services[at].dev = Some(plan::DevSpec {
            command: Some("sh -c 'exec bun run dev'".into()),
            reload: crate::commands::stack_engine::types::Reload::OnRequest,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        let rendered = render(&made, &golden.env, &golden.options);
        assert_eq!(
            rendered.compose.services.get(&key).unwrap().init,
            Some(true)
        );
        assert!(
            rendered
                .compose
                .to_text()
                .unwrap()
                .contains("\"init\": true")
        );
    }

    // "a kept directory's volume is named for the image it is filled from: the same image (a new dev command, a
    // stop and a start) finds it filled, a new image gets a new one"
    #[test]
    fn kept_volumes_are_named_for_their_image() {
        let golden = demo();
        let mut made = golden.plan.clone();
        let at = made
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none() && s.kind != "database")
            .unwrap();
        let spec = |command: &str| plan::DevSpec {
            command: Some(command.into()),
            reload: crate::commands::stack_engine::types::Reload::Watches,
            mount: "/app/".into(),
            keep: vec!["node_modules".into()],
            install: None,
        };
        made.services[at].dev = Some(spec("vite"));
        let first = kept_volumes(&made.services[at]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, "/app/node_modules");
        assert!(
            first[0]
                .0
                .starts_with(&format!("kept-{}-", made.services[at].key))
        );
        made.services[at].dev = Some(spec("vite --host 0.0.0.0"));
        assert_eq!(
            kept_volumes(&made.services[at]),
            first,
            "a new command, the same volume"
        );
        made.services[at].image = format!("{}-next", made.services[at].image);
        assert_ne!(
            kept_volumes(&made.services[at])[0].0,
            first[0].0,
            "a new image, a new volume"
        );
        made.services[at].dev = None;
        assert!(kept_volumes(&made.services[at]).is_empty());
    }

    // "dev mode: render mounts the source writable over the image's, keeps the image's
    // directories as the container's own volumes, runs the dev command exec'd, and labels the mode"
    #[test]
    fn dev_mode_render_mounts_keeps_execs_and_labels() {
        let golden = demo();
        let mut made = golden.plan.clone();
        let at = made
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none() && s.kind != "database")
            .unwrap();
        let key = made.services[at].key.clone();
        let context = made.services[at].build.as_ref().unwrap().context.clone();
        let before = render(&made, &golden.env, &golden.options).compose.services;
        assert!(
            before
                .get(&key)
                .unwrap()
                .labels
                .as_ref()
                .unwrap()
                .get(MODE_LABEL)
                .is_none()
        );
        made.services[at].dev = Some(plan::DevSpec {
            command: Some("node --watch server.js".into()),
            reload: crate::commands::stack_engine::types::Reload::Watches,
            mount: "/app".into(),
            keep: vec!["node_modules".into(), "dist".into()],
            install: None,
        });
        let rendered = render(&made, &golden.env, &golden.options).compose;
        let after = rendered.services.clone();
        let mine = after.get(&key).unwrap();
        let volumes = mine.volumes.clone().unwrap();
        let kept = kept_volumes(&made.services[at]);
        assert_eq!(
            volumes[volumes.len() - 3..].to_vec(),
            vec![
                format!("{context}:/app"),
                format!("{}:/app/node_modules", kept[0].0),
                format!("{}:/app/dist", kept[1].0)
            ]
        );
        for (volume, _) in &kept {
            assert_eq!(
                rendered.volumes.get(volume).unwrap()["labels"][KEPT_LABEL],
                serde_json::json!(key)
            );
        }
        assert_eq!(
            mine.entrypoint.as_ref().unwrap(),
            &vec!["/bin/sh", "-c", "exec node --watch server.js"]
        );
        assert_eq!(
            mine.labels
                .as_ref()
                .unwrap()
                .get(MODE_LABEL)
                .map(String::as_str),
            Some("dev")
        );
        if let Some(pre) = after.get(&predeploy_key(&key)) {
            assert!(
                pre.volumes
                    .as_ref()
                    .unwrap()
                    .contains(&format!("{context}:/app"))
            );
        }
        // No dev command (the restart floor): the mount, and the production start command.
        made.services[at].dev = Some(plan::DevSpec {
            command: None,
            reload: crate::commands::stack_engine::types::Reload::None,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        let floor = render(&made, &golden.env, &golden.options).compose.services;
        let f = floor.get(&key).unwrap();
        assert_eq!(
            f.volumes.as_ref().unwrap().last().unwrap(),
            &format!("{context}:/app")
        );
        assert_eq!(f.entrypoint, before.get(&key).unwrap().entrypoint);
        assert_eq!(
            f.labels
                .as_ref()
                .unwrap()
                .get(MODE_LABEL)
                .map(String::as_str),
            Some("dev")
        );
        let applied: Map<String, Value> = after
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::to_value(v).unwrap()))
            .collect();
        let modes = applied_modes(Some(&applied));
        assert_eq!(modes.get(&key).map(String::as_str), Some("dev"));
        assert!(
            modes
                .iter()
                .all(|(k, m)| *k == key || m.as_str() == "production")
        );
        assert!(
            modes.get(&predeploy_key(&key)).is_none(),
            "a pre-deploy step is not a service"
        );
    }

    // A dev-mode service runs its dev command as on a laptop: NODE_ENV is `development` unless the variables give
    // another value than `production`, overriding the `production` a built image carries (under which a Vite or
    // Astro dev server sends no live reload). A service run from its image keeps its variables as given.
    #[test]
    fn dev_mode_runs_with_node_env_development() {
        let golden = demo();
        let mut made = golden.plan.clone();
        let at = made
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none() && s.kind != "database")
            .unwrap();
        let key = made.services[at].key.clone();
        let entry = |value: &str| crate::commands::stack_engine::types::VarEntry {
            value: value.into(),
            origin: crate::commands::stack_engine::types::Origin::Config,
            detail: None,
            masked: None,
        };
        let node_env = |made: &LocalPlan| -> Option<String> {
            render(made, &golden.env, &golden.options)
                .compose
                .services
                .get(&key)
                .unwrap()
                .environment
                .as_ref()
                .unwrap()
                .get("NODE_ENV")
                .cloned()
        };

        // Run from the image: as the variables say, nothing added.
        made.services[at].env.remove("NODE_ENV");
        assert_eq!(node_env(&made), None);
        made.services[at]
            .env
            .insert("NODE_ENV".into(), entry("production"));
        assert_eq!(node_env(&made).as_deref(), Some("production"));

        made.services[at].dev = Some(plan::DevSpec {
            command: Some("astro dev --host 0.0.0.0".into()),
            reload: crate::commands::stack_engine::types::Reload::Watches,
            mount: "/app".into(),
            keep: vec!["node_modules".into()],
            install: None,
        });
        assert_eq!(node_env(&made).as_deref(), Some(DEV_NODE_ENV));
        made.services[at].env.remove("NODE_ENV");
        assert_eq!(node_env(&made).as_deref(), Some(DEV_NODE_ENV));
        made.services[at].env.insert("NODE_ENV".into(), entry(""));
        assert_eq!(node_env(&made).as_deref(), Some(DEV_NODE_ENV));
        made.services[at]
            .env
            .insert("NODE_ENV".into(), entry("test"));
        assert_eq!(node_env(&made).as_deref(), Some("test"));
    }

    fn v<T: Serialize>(x: &T) -> Value {
        serde_json::to_value(x).unwrap()
    }

    // "beside: the production set is a second project <slug>-v with the same keys, variables and
    // private names, and no store, host port, mount, scheduler or restart policy"
    #[test]
    fn the_production_set_is_a_second_project_beside_the_dev_one() {
        let golden = demo();
        let mut plan = golden.plan.clone();
        for service in plan
            .services
            .iter_mut()
            .filter(|s| s.build.is_some() && s.cron.is_none())
        {
            service.dev = Some(plan::DevSpec {
                command: Some("node --watch server.js".into()),
                reload: crate::commands::stack_engine::types::Reload::Watches,
                mount: "/app".into(),
                keep: vec!["node_modules".into()],
                install: None,
            });
        }
        let env = RenderEnv {
            state_dir: "/state".into(),
            hold_port: None,
            feed_token: None,
            cpus: golden.env.cpus,
            every_interface: true,
        };
        let none = ContainerNetwork::default();
        let dev = render(&plan, &env, &none);
        let set = render_beside(&plan, &env, &none, |s| {
            s.build.as_ref().map(|_| format!("{}-production", s.image))
        });
        let services = &set.rendered.compose.services;
        assert_eq!(set.rendered.compose.name, format!("{}-v", plan.slug));
        assert_eq!(beside_project(&plan.slug), format!("{}-v", plan.slug));
        assert_eq!(set.network, format!("{}-v_default", plan.slug));
        let stores: Vec<String> = plan
            .services
            .iter()
            .filter(|s| s.kind == "database")
            .map(|s| s.key.clone())
            .collect();
        assert!(stores.len() >= 2 && plan.storage.is_some());
        let mut mine: Vec<String> = services.iter().map(|(k, _)| k.to_string()).collect();
        mine.sort();
        let mut want: Vec<String> = dev
            .compose
            .services
            .iter()
            .map(|(k, _)| k.to_string())
            .filter(|k| !stores.contains(k) && k != STORAGE_KEY && k != CRON_KEY)
            .collect();
        want.sort();
        assert_eq!(mine, want);
        assert!(
            !dev.compose.services.contains_key(CRON_KEY) && !services.contains_key(CRON_KEY),
            "no cron scheduler container"
        );
        assert!(set.rendered.cron_jobs.is_empty());
        assert!(!set.rendered.long_running.contains(&CRON_KEY.to_string()));
        assert_eq!(set.rendered.cron, dev.cron);
        for key in &set.rendered.cron {
            assert_eq!(
                services.get(key).unwrap().profiles.as_ref().unwrap(),
                &vec!["cron"]
            );
        }
        for service in plan.services.iter().filter(|s| s.kind != "database") {
            let mine = services.get(&service.key).unwrap();
            let theirs = dev.compose.services.get(&service.key).unwrap();
            // The same variables, but the dev command's NODE_ENV (see `with_dev_node_env`).
            let mut given = theirs.environment.clone().unwrap();
            if service.dev.is_some() && service.build.is_some() {
                match service.env.get("NODE_ENV") {
                    Some(entry) => given.insert("NODE_ENV".into(), escape(&entry.value)),
                    None => given.shift_remove("NODE_ENV"),
                };
            }
            assert_eq!(
                v(&mine.environment),
                v(&Some(given)),
                "{}: the same variables",
                service.key
            );
            assert_eq!(
                v(&mine.networks),
                serde_json::json!({ "default": { "aliases": [service.private_domain] } })
            );
            assert_eq!(
                mine.image,
                if service.build.is_some() {
                    format!("{}-production", service.image)
                } else {
                    service.image.clone()
                }
            );
            assert!(mine.labels.as_ref().unwrap().get(MODE_LABEL).is_none());
            assert!(
                !mine
                    .volumes
                    .clone()
                    .unwrap_or_default()
                    .iter()
                    .any(|v| v.contains(":ro") || v.starts_with('/')),
                "{}: nothing of the tree is mounted",
                service.key
            );
            if service.dev.is_some() {
                assert_ne!(mine.entrypoint, theirs.entrypoint);
            }
            assert!(mine.ports.is_none());
            assert_eq!(mine.restart.as_deref(), Some("no"));
            for dependency in mine
                .depends_on
                .as_ref()
                .map(|d| d.iter().map(|(k, _)| k.to_string()).collect::<Vec<_>>())
                .unwrap_or_default()
            {
                assert!(
                    services.contains_key(&dependency),
                    "{} waits on {dependency}, which is in the set",
                    service.key
                );
            }
            assert_eq!(
                mine.labels
                    .as_ref()
                    .unwrap()
                    .get(BESIDE_LABEL)
                    .map(String::as_str),
                Some(plan.slug.as_str())
            );
        }
        let stepped = plan
            .services
            .iter()
            .find(|s| !s.pre_deploy.is_empty() && s.cron.is_none())
            .unwrap();
        assert_eq!(
            services.get(&predeploy_key(&stepped.key)).unwrap().image,
            format!("{}-production", stepped.image)
        );
        assert_eq!(
            v(&services.get(&stepped.key).unwrap().depends_on),
            serde_json::json!({ predeploy_key(&stepped.key): { "condition": "service_completed_successfully" } })
        );
        assert_eq!(set.rendered.one_shot, vec![predeploy_key(&stepped.key)]);
        let mut keys: Vec<String> = set.stores.iter().map(|s| s.key.clone()).collect();
        keys.sort();
        let mut want = stores.clone();
        want.push(STORAGE_KEY.into());
        want.sort();
        assert_eq!(keys, want);
        for store in set.stores.iter().filter(|s| s.key != STORAGE_KEY) {
            let private = plan
                .services
                .iter()
                .find(|s| s.key == store.key)
                .unwrap()
                .private_domain
                .clone();
            assert_eq!(store.aliases, vec![private, store.key.clone()]);
        }
        assert_eq!(
            set.stores
                .iter()
                .find(|s| s.key == STORAGE_KEY)
                .unwrap()
                .aliases,
            vec!["storage.railway.internal", STORAGE_KEY]
        );
        // A service that is not a store gets a fresh volume: a named one of this project, never a directory.
        let at = plan
            .services
            .iter()
            .position(|s| s.kind != "database" && !s.volumes.is_empty())
            .unwrap();
        plan.services[at].volumes[0].host_path = Some("/mnt/dev-data".into());
        let again = render_beside(&plan, &env, &none, |_| None);
        let volume = &plan.services[at].volumes[0];
        assert_eq!(
            again
                .rendered
                .compose
                .services
                .get(&plan.services[at].key)
                .unwrap()
                .volumes
                .as_ref()
                .unwrap(),
            &vec![format!("{}:{}", volume.volume, volume.mount_path)]
        );
        assert_eq!(
            again
                .rendered
                .compose
                .volumes
                .iter()
                .map(|(k, _)| k.to_string())
                .collect::<Vec<_>>(),
            vec![volume.volume.clone()],
            "only its own volumes"
        );
        // Its own router: the same sites with no hold, each listen port on a free loopback port, its files its own.
        let router = services.get(ROUTER_KEY).unwrap();
        assert_eq!(
            router.ports.as_ref().unwrap(),
            &set.listens
                .iter()
                .map(|p| format!("127.0.0.1:0:{p}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(set.listens, vec![80]);
        assert_eq!(
            router.volumes.as_ref().unwrap(),
            &vec!["/state/beside/router:/etc/caddy:ro"]
        );
        assert_eq!(
            router
                .labels
                .as_ref()
                .unwrap()
                .get("dev.railway.local.kind")
                .map(String::as_str),
            Some("beside-router")
        );
        assert!(router.extra_hosts.is_none());
        assert!(!set.rendered.caddyfile.contains("forward_auth"));
        for route in &plan.router.routes {
            assert!(
                set.rendered
                    .caddyfile
                    .contains(&format!("http://{}:{} {{", route.host, route.listen))
            );
        }
        assert_eq!(
            v(&router.networks),
            v(&dev.compose.services.get(ROUTER_KEY).unwrap().networks)
        );
        assert_eq!(set.consumers, vec!["worker"]);
    }

    // "beside: on the workspace path (a hold port in the state directory) the set still has no hold
    // and no restart label"
    #[test]
    fn the_production_set_on_the_workspace_path_has_no_hold_and_no_restart_label() {
        let golden = demo();
        let env = RenderEnv {
            state_dir: "/state".into(),
            hold_port: Some(45678),
            feed_token: None,
            cpus: golden.env.cpus,
            every_interface: true,
        };
        assert!(
            render(&golden.plan, &env, &golden.options)
                .caddyfile
                .contains("forward_auth"),
            "the dev router holds"
        );
        let set = render_beside(&golden.plan, &env, &golden.options, |_| None);
        assert!(!set.rendered.caddyfile.contains("forward_auth"));
        for (key, service) in set.rendered.compose.services.iter() {
            assert_eq!(service.restart.as_deref(), Some("no"), "{key}");
            assert!(
                service
                    .labels
                    .as_ref()
                    .unwrap()
                    .get(RESTART_LABEL)
                    .is_none(),
                "{key}"
            );
        }
    }

    // "the router: a replica that does not answer yet is asked again every 25 ms, and a gateway
    // answer from a service to a GET is asked again once the reloads of the other dev services are over"
    // The feed is never readable by any page: no wildcard origin; the router's own pages read it as same origin, a
    // page under another name (a rebound one) is refused, and only the origins the caller names may read it across.
    #[test]
    fn the_feed_is_read_only_by_the_routers_pages_and_named_origins() {
        let alone = feed_access(&["canvas.localhost".into()], &[]).join("\n");
        assert!(!alone.contains("Access-Control-Allow-Origin"), "{alone}");
        assert!(alone.contains("\t@feedForeign {\n\t\tpath /_railway/*\n\t\tnot host canvas.localhost\n\t}\n\trespond @feedForeign 403"));
        let framed = feed_access(
            &["canvas-x.up.example.app".into(), "p.localhost".into()],
            &[
                "https://dash.example".into(),
                "*".into(),
                "https://x\" *".into(),
            ],
        )
        .join("\n");
        assert!(framed.contains("not host canvas-x.up.example.app p.localhost"));
        assert!(framed.contains("\t\theader Origin https://dash.example\n"));
        assert!(framed.contains("Access-Control-Allow-Origin \"https://dash.example\""));
        assert_eq!(
            framed.matches("Access-Control-Allow-Origin").count(),
            1,
            "{framed}"
        );
        assert!(!framed.contains("\"*\""));
    }

    #[test]
    fn the_router_asks_again_after_the_other_dev_services_reload() {
        assert_eq!((ROUTER_TRY_INTERVAL, ROUTER_REFRESH), ("25ms", "250ms"));
        let code = |key: &str, dev: bool| {
            let mut s = serde_json::json!({ "key": key, "name": key, "kind": "code", "image": "x", "replicas": 1, "restart": "no", "privateDomain": format!("{key}.railway.internal") });
            if dev {
                s["dev"] = serde_json::json!({ "reload": "watches", "mount": "/app" });
            }
            s
        };
        let route = |key: &str, listen: u32, external: bool| serde_json::json!({ "domain": "", "upstream": key, "port": 8080, "host": if external { format!("{key}-x.up.example.app") } else { format!("{key}.localhost") }, "listen": listen, "external": external });
        let make = |services: Vec<Value>, routes: Vec<Value>| -> LocalPlan {
            serde_json::from_value(super::hand_plan(serde_json::json!({ "slug": "p", "root": "/p", "services": services, "router": { "key": "railway-router", "port": 80, "routes": routes, "canvasUrl": "http://p.localhost", "frameOrigins": ["https://dash.example"], "canvasSites": [{ "host": "canvas-x.up.example.app", "listen": 8104, "external": true }] } }))).unwrap()
        };
        let db = serde_json::json!({ "key": "db", "name": "db", "kind": "database", "image": "pg", "replicas": 1, "restart": "no", "privateDomain": "db.railway.internal" });
        let plan = make(
            vec![
                code("web", true),
                code("api", true),
                code("worker", true),
                code("built", false),
                db,
            ],
            vec![
                route("web", 8101, true),
                route("api", 8102, true),
                route("worker", 80, false),
            ],
        );
        let held = caddyfile(&plan, Some("token"), Some(41763));
        assert!(!held.contains("lb_try_interval 250ms") && !held.contains("refresh 1s"));
        let site = |address: &str| -> String {
            let from = held.find(&format!("{address} {{")).unwrap();
            let to = from + held[from..].find("\n}\n").unwrap();
            held[from..to].to_string()
        };
        static ASKED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"handle @railwayAgain \{\n((?:\t+forward_auth [^\n]+\n\t+uri [^\n]+\n\t+\}\n)+)",
            )
            .unwrap()
        });
        static SERVICE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"uri /hold\?service=(\w+)&public=1").unwrap());
        let asked_of = |text: &str| -> Vec<Vec<String>> {
            ASKED
                .captures_iter(text)
                .map(|m| {
                    SERVICE
                        .captures_iter(&m[1])
                        .map(|c| c[1].to_string())
                        .collect()
                })
                .collect()
        };
        let web = site("http://web-x.up.example.app:8101");
        assert_eq!(
            asked_of(&web),
            vec![vec!["api", "worker"], vec!["api", "worker"]]
        );
        assert_eq!(
            asked_of(&site("http://api-x.up.example.app:8102")),
            vec![vec!["web", "worker"], vec!["web", "worker"]]
        );
        assert_eq!(
            asked_of(&site("http://worker.localhost:80")),
            vec![vec!["web", "api"]]
        );
        assert!(Regex::new(r"@railwayGateway status 502 503 504\n\t+handle_response @railwayGateway \{\n\t+@railwayAgain method GET HEAD\n").unwrap().is_match(&web));
        assert!(
            Regex::new(r"handle \{\n\t+copy_response\n\t+\}")
                .unwrap()
                .is_match(&web)
        );
        let framed = &web[web.rfind("@railwayGateway").unwrap()..];
        assert!(Regex::new(r#"reverse_proxy \{\n\t+dynamic a \{\n\t+name web\n\t+port 8080\n\t+refresh 250ms\n\t+\}\n\t+lb_policy round_robin\n\t+lb_try_duration 5s\n\t+lb_try_interval 25ms\n\t+header_down Content-Security-Policy [^\n]+frame-ancestors https://dash\.example"\n\t+header_down -X-Frame-Options\n"#).unwrap().is_match(framed), "{framed}");
        let errors = held.find("handle_errors {").unwrap();
        assert!(!held[errors..errors + 400].contains("handle_response"));
        assert!(!caddyfile(&plan, Some("token"), None).contains("handle_response"));
        let alone = make(
            vec![code("web", true), code("built", false)],
            vec![route("web", 8101, true)],
        );
        assert!(!caddyfile(&alone, Some("token"), Some(41763)).contains("handle_response"));
        let one = vec![
            "\treverse_proxy {".to_string(),
            "\t\tto x".into(),
            "\t}".into(),
        ];
        assert_eq!(asked_again(&one, 1, &[]), one);
        let many: Vec<String> = ["a", "b", "c", "d", "e", "f", "g", "h"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            asked_again(&one, 1, &many)
                .join("\n")
                .matches("forward_auth")
                .count(),
            6
        );
    }

    // Caddy refuses a file that declares a site twice, so a service keyed like the project's slug leaves
    // `<slug>.localhost` to the canvas; every other public service keeps its `<key>.localhost`.
    #[test]
    fn a_service_keyed_like_the_project_leaves_its_localhost_to_the_canvas() {
        let code = |key: &str| serde_json::json!({ "key": key, "name": key, "kind": "code", "image": "x", "replicas": 1, "restart": "no", "privateDomain": format!("{key}.railway.internal") });
        let route = |key: &str, listen: u32| serde_json::json!({ "domain": "", "upstream": key, "port": 8080, "host": format!("{key}-x.up.example.app"), "listen": listen, "external": true });
        let plan: LocalPlan = serde_json::from_value(super::hand_plan(serde_json::json!({
            "slug": "cookie-clicker",
            "root": "/p",
            "services": [code("cookie-clicker"), code("api")],
            "router": {
                "key": "railway-router",
                "port": 80,
                "routes": [route("cookie-clicker", 8101), route("api", 8102)],
                "canvasUrl": "https://canvas-x.up.example.app",
                "canvasSites": [
                    { "host": "cookie-clicker.localhost", "listen": 80, "external": false },
                    { "host": "canvas-x.up.example.app", "listen": 8104, "external": true }
                ]
            }
        })))
        .unwrap();
        let held = caddyfile(&plan, Some("token"), Some(41763));
        let addresses: Vec<&str> = held
            .lines()
            .filter_map(|line| line.strip_suffix(" {"))
            .filter(|line| !line.starts_with('\t'))
            .flat_map(|line| line.split(", "))
            .collect();
        let mut unique = addresses.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), addresses.len(), "{addresses:?}");
        for address in [
            "http://cookie-clicker-x.up.example.app:8101",
            "http://api-x.up.example.app:8102",
            "http://api.localhost:80",
            "http://cookie-clicker.localhost:80",
            "http://canvas-x.up.example.app:8104",
        ] {
            assert!(addresses.contains(&address), "{address} in {addresses:?}");
        }
        assert!(
            held.contains(
                "http://cookie-clicker.localhost:80, http://canvas-x.up.example.app:8104 {"
            )
        );
    }

    /// A state directory under a temporary project, as the engine lays it out.
    fn state_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("proj/.railway/local");
        std::fs::create_dir_all(&dir).unwrap();
        (tmp, dir)
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_feed_token_is_made_once_kept_and_its_own_per_machine() {
        let (_tmp, dir) = state_dir();
        let token = feed_token(&dir).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            std::fs::read_to_string(dir.join(names::FEED_TOKEN_FILE)).unwrap(),
            format!("{token}\n")
        );
        assert_eq!(mode(&dir.join(names::FEED_TOKEN_FILE)), 0o600);
        assert_eq!(feed_token(&dir).unwrap(), token);
        assert_eq!(feed_token(&dir.join("absent")), None);

        // In a machine: a token nobody owns (an older daemon's, or a cloned disk's) is replaced once,
        // then kept by its owner.
        let replaced = feed_token_for(&dir, "machine-a").unwrap();
        assert!(matches!(replaced, TokenFate::Replaced(_)));
        assert_ne!(replaced.token(), token);
        assert_eq!(
            feed_token_for(&dir, "machine-a").unwrap(),
            TokenFate::Kept(replaced.token().to_string())
        );
        // A clone of it (another machine on the copied disk) gets its own.
        let cloned = feed_token_for(&dir, "machine-b").unwrap();
        assert!(matches!(cloned, TokenFate::Replaced(_)));
        assert_ne!(cloned.token(), replaced.token());
        assert_eq!(
            std::fs::read_to_string(dir.join(names::FEED_TOKEN_OWNER_FILE)).unwrap(),
            "machine-b\n"
        );
        // None at all: made.
        let (_tmp2, fresh) = state_dir();
        assert!(matches!(
            feed_token_for(&fresh, "machine-c").unwrap(),
            TokenFate::Made(_)
        ));
        // Outside a machine it is the plain feed_token.
        assert!(matches!(
            feed_token_for(&fresh, "").unwrap(),
            TokenFate::Kept(_)
        ));
    }

    // The router's file a cloned disk carried is told the new token, and is then the file a render
    // with that token writes, id and all.
    #[test]
    fn a_rotated_token_is_written_into_the_routers_file() {
        use super::plan::LocalPlan;
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/compose/demo.json")).unwrap();
        let plan: LocalPlan = serde_json::from_value(golden["plan"].clone()).unwrap();
        let old = "a".repeat(64);
        let carried = caddyfile(&plan, Some(&old), Some(40123));
        let (_tmp, dir) = state_dir();
        std::fs::write(dir.join(names::FEED_TOKEN_FILE), format!("{old}\n")).unwrap();
        std::fs::write(dir.join(names::FEED_TOKEN_OWNER_FILE), "machine-source\n").unwrap();
        std::fs::create_dir_all(dir.join("router")).unwrap();
        std::fs::write(dir.join(names::CADDYFILE), &carried).unwrap();
        let fate = rotate_feed_token(&dir, "machine-clone").unwrap();
        let TokenFate::Replaced(new) = &fate else {
            panic!("{fate:?}")
        };
        let now = std::fs::read_to_string(dir.join(names::CADDYFILE)).unwrap();
        assert_eq!(now, caddyfile(&plan, Some(new), Some(40123)));
        assert!(!now.contains(&old));
        assert_ne!(router_file_id(&now), router_file_id(&carried));
        // Its own token, next start: the file is not touched.
        assert_eq!(
            rotate_feed_token(&dir, "machine-clone").unwrap(),
            TokenFate::Kept(new.clone())
        );
        assert_eq!(rekey_caddyfile(&now, &old, new), None);
    }

    // "every database engine gets its … readiness probe" (its compose half): each store's own check,
    // run as it is (no path), with its intervals.
    #[test]
    fn every_store_has_its_readiness_probe_with_the_reference_intervals() {
        let golden = load("engines.json");
        let rendered = render(&golden.plan, &golden.env, &golden.options);
        for key in ["postgres", "redis", "mysql", "mongo"] {
            let service = rendered.compose.services.get(key).unwrap();
            let check = service.healthcheck.as_ref().unwrap();
            let planned = golden
                .plan
                .services
                .iter()
                .find(|s| s.key == key)
                .unwrap()
                .healthcheck
                .clone()
                .unwrap();
            assert_eq!(
                check.test,
                vec!["CMD-SHELL".to_string(), escape(&planned.test)],
                "{key}"
            );
            assert_eq!(
                (
                    check.interval.as_str(),
                    check.timeout.as_str(),
                    check.retries
                ),
                ("10s", "5s", 3),
                "{key}"
            );
            assert_eq!(
                check.start_period,
                format!(
                    "{}s",
                    crate::commands::stack_engine::base::js::number_string(
                        health_patience(planned.timeout_sec as f64).start_period_sec
                    )
                ),
                "{key}"
            );
            assert_eq!(service.ports.as_ref().unwrap().len(), 1, "{key}");
        }
    }
}
