//! The daemon's `SyncDeps` over Docker: what devmode's `sync_edit` asks while an edit is made live in the containers it
//! is already in. Every command goes through the daemon's [`Docker`] slot.
//!
//! Output is followed as it is printed (docker.rs `OutputWatch`). Health is asked at a Linux container's
//! address from this process first, Docker's own check when it cannot be reached. `behind` and `start` are given when
//! the daemon's state directory is (`with_state`): a service still running from an earlier start than the applied plan
//! is replaced, and one that is not running is started, after a pre-deploy step an edit made pass.

use crate::commands::stack_engine::base::lock::LockAnyway;
use crate::commands::stack_engine::base::pattern;
use std::collections::HashMap;

use async_trait::async_trait;

use std::path::PathBuf;

use serde_json::Value;
use std::sync::{Arc, Mutex};

use super::DevLoop;
use crate::commands::stack_engine::base::clock::now_ms;
use crate::commands::stack_engine::compose::{self, plan::LocalPlan};
use crate::commands::stack_engine::devmode::{
    classify::{
        PROGRAM_EXITED, WatcherWord, behind_plan, behind_said, env_against_running, keep_why,
        last_run_of, reads_as_broken, watcher_verdict,
    },
    plan::FailedSaid,
    plan::PlanView,
    state::record_failed,
    sync::{Bounced, Broken, OutputOptions, Ran, SyncDeps},
};
use crate::commands::stack_engine::docker::{self, Docker};

/// Who an install in a dev container runs as: the owner of the project's tree (`uid:gid`), so what it writes into
/// the mounted source (node_modules, a lockfile) is the person's, not root's; `None` when the tree is root's (a
/// machine) or cannot be read, and the install runs as the container's root, as before.
fn owner_of(root: &std::path::Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(root).ok()?;
        (meta.uid() != 0).then(|| format!("{}:{}", meta.uid(), meta.gid()))
    }
    #[cfg(not(unix))]
    {
        // No owner to read off unix: the container's root, as before.
        let _ = root;
        None
    }
}

/// `docker exec` of an install in one container, in the mounted source: as the tree's owner, with a home it may
/// write (`/tmp`), when that is not root.
fn install_args(
    owner: &Option<String>,
    mount: &str,
    container: &str,
    command: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into(), "-u".into()];
    match owner {
        Some(owner) => args.extend([owner.clone(), "-e".into(), "HOME=/tmp".into()]),
        None => args.push("0".into()),
    }
    args.extend([
        "-w".into(),
        mount.into(),
        container.into(),
        "sh".into(),
        "-c".into(),
        command.into(),
    ]);
    args
}

/// The lockfiles looked for in a service's source.
const LOCKFILES: [&str; 6] = [
    "pnpm-lock.yaml",
    "yarn.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "bun.lock",
    "bun.lockb",
];

pub struct DockerSync {
    pub docker: Docker,
    pub plan: Arc<LocalPlan>,
    pub view: PlanView,
    pub root: PathBuf,
    /// Each service's dev containers: listed once, kept across syncs when the daemon's own record is given
    /// (`with_containers`).
    containers: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Each container's address on the project's network, once asked; forgotten when it is restarted or replaced, or
    /// does not answer.
    addresses: Arc<Mutex<HashMap<String, String>>>,
    /// Whether health is asked at the container's address from this process first (Linux, where the address can be
    /// reached; a caller may ask for Docker's own check instead, [`DockerSync::with_direct`]).
    direct: bool,
    /// `S`: the last bring-up's record (`bring-up.json`) and the applied Compose file (`compose.json`). `None`: no
    /// `behind` and no `start`: a service behind the plan is not replaced, one not running is not started.
    state: Option<PathBuf>,
    /// The services found, or made, to be of the applied plan since the bring-up that stopped short (its id first).
    /// Kept across syncs.
    matches: Arc<Mutex<(String, std::collections::HashSet<String>)>>,
}

impl DockerSync {
    pub fn new(docker: Docker, plan: Arc<LocalPlan>, view: PlanView, root: PathBuf) -> Self {
        let direct = cfg!(target_os = "linux");
        Self {
            docker,
            plan,
            view,
            root,
            containers: Arc::default(),
            addresses: Arc::default(),
            direct,
            state: None,
            matches: Arc::default(),
        }
    }

    /// The daemon's own record of its dev containers, kept across syncs (wire.rs `Core`).
    pub fn with_containers(mut self, containers: Arc<Mutex<HashMap<String, Vec<String>>>>) -> Self {
        self.containers = containers;
        self
    }

    /// The daemon's own record of its containers' addresses, kept across syncs (wire.rs `Core`).
    pub fn with_addresses(mut self, addresses: Arc<Mutex<HashMap<String, String>>>) -> Self {
        self.addresses = addresses;
        self
    }

    /// With the daemon's state directory: `behind` and `start` are given.
    pub fn with_state(
        mut self,
        state: PathBuf,
        matches: Arc<Mutex<(String, std::collections::HashSet<String>)>>,
    ) -> Self {
        self.state = Some(state);
        self.matches = matches;
        self
    }

    fn compose(&self) -> Option<docker::Compose> {
        let state = self.state.as_ref()?;
        Some(docker::Compose::with_run(
            self.plan.slug.clone(),
            state.join("compose.json").to_string_lossy().into_owned(),
            self.docker.run.clone(),
        ))
    }

    /// The last bring-up stopped short (set by an `up` that stopped before its end): its id.
    fn stopped_short(&self) -> Option<String> {
        let text = std::fs::read_to_string(
            self.state
                // No job record, or one that does not parse: no install is in hand.
                .as_ref()?
                .join(crate::commands::stack_engine::up::JOB_FILE),
        )
        .ok()?;
        let job: Value = serde_json::from_str(&text).ok()?;
        (job.get("stoppedShort").and_then(Value::as_bool) == Some(true)).then(|| {
            job.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
    }

    fn matched(&self, key: &str) {
        self.matches.lock_anyway().1.insert(key.to_string());
    }

    fn service(&self, key: &str) -> Option<&compose::plan::LocalService> {
        self.plan.services.iter().find(|service| service.key == key)
    }

    async fn ask(&self, args: Vec<String>) -> docker::RunOut {
        (self.docker.run)(args).await
    }

    /// The daemon's output watch for this project (docker.rs `output_watch_for`).
    fn watch(&self) -> Arc<docker::OutputWatch> {
        docker::output_watch_for(&self.plan.slug, &self.docker.run)
    }

    async fn last_lines_of(&self, name: &str, count: usize) -> Vec<String> {
        docker::container_logs(&self.docker.run, name, count)
            .await
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[async_trait]
impl SyncDeps for DockerSync {
    async fn containers(&self, key: &str) -> anyhow::Result<Vec<String>> {
        if let Some(names) = self.containers.lock_anyway().get(key) {
            return Ok(names.clone());
        }
        // A listing that failed is an error in words, and is not kept: the next ask lists again.
        let Some(rows) = docker::containers_listed(&self.docker.run, &self.plan.slug).await else {
            anyhow::bail!("{}: {key}'s containers are not known", docker::NOT_LISTED);
        };
        let names: Vec<String> = rows
            .into_iter()
            .filter(|c| c.service == key)
            .map(|c| c.name)
            .collect();
        self.containers
            .lock_anyway()
            .insert(key.to_string(), names.clone());
        Ok(names)
    }

    /// Each container's output followed as it is printed (docker.rs `OutputWatch`), not `docker logs` asked
    /// again and again.
    async fn output_since(
        &self,
        names: &[String],
        since_ms: i64,
        options: OutputOptions<'_>,
    ) -> anyhow::Result<Option<i64>> {
        let watch = self.watch();
        watch.arm(names, None).await;
        Ok(watch
            .since(
                names,
                since_ms,
                docker::output_watch::SinceOptions {
                    timeout_ms: options.timeout_ms,
                    settle_ms: options.settle_ms,
                    signal: options.signal,
                },
            )
            .await)
    }

    /// Where the container's address can be reached (Linux), a service whose check is a health path or its port taking
    /// a connection (a dev command's) is asked at that address from this process: a connection, not a `docker exec` (on one CPU each docker command is a tenth of a
    /// second or more, and a reload is under one). Every one healthy: healthy; any one answered and not healthy: not;
    /// one that cannot be reached (or has no address: it is not running) sends the asking to the container's own check,
    /// as before, and its address is asked again next time.
    async fn healthy(&self, key: &str, names: &[String]) -> anyhow::Result<bool> {
        let probed = self.service(key);
        let connect = probed.is_some_and(compose::checked_by_connection);
        let path = probed
            .and_then(compose::effective_healthcheck)
            .and_then(|h| h.path);
        if self.direct && (connect || path.is_some()) {
            let missing: Vec<String> = names
                .iter()
                .filter(|n| !self.addresses.lock_anyway().contains_key(*n))
                .cloned()
                .collect();
            if !missing.is_empty() {
                for (name, address) in docker::addresses_by_name(&self.docker.run, &missing).await {
                    self.addresses.lock_anyway().insert(name, address);
                }
            }
            let hosts: Vec<String> = names
                .iter()
                .filter_map(|n| self.addresses.lock_anyway().get(n).cloned())
                .collect();
            if hosts.len() == names.len() {
                let env: std::collections::BTreeMap<String, String> = probed
                    .map(|s| {
                        s.env
                            .iter()
                            .map(|(name, entry)| (name.to_string(), entry.value.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let asks = hosts.into_iter().map(|host| {
                    let target = crate::commands::stack_engine::stack::probe::ProbeTarget {
                        host,
                        engine: None,
                        env: env.clone(),
                        path: path.clone(),
                        connect,
                    };
                    async move {
                        match crate::commands::stack_engine::stack::probe::direct_probe(&target) {
                            Some(probe) => probe.ask(None).await,
                            None => {
                                crate::commands::stack_engine::stack::probe::ProbeAnswer::Unreachable
                            }
                        }
                    }
                });
                let answers = futures_util::future::join_all(asks).await;
                use crate::commands::stack_engine::stack::probe::ProbeAnswer;
                if answers.iter().all(|a| *a == ProbeAnswer::Healthy) {
                    return Ok(true);
                }
                if !answers.contains(&ProbeAnswer::Unreachable) {
                    return Ok(false);
                }
            }
            // Not reachable from here (or no address: it is not running): its own check, in the container.
            let mut addresses = self.addresses.lock_anyway();
            for name in names {
                addresses.remove(name);
            }
        }
        // Docker not answering is not known: not healthy yet, asked again on the next look.
        let Ok(rows) = docker::running_for(&self.docker.run, names).await else {
            return Ok(false);
        };
        if rows.iter().any(|row| !row.running) {
            return Ok(false);
        }
        if self
            .service(key)
            .and_then(compose::effective_healthcheck)
            .is_none()
        {
            return Ok(rows.iter().all(|row| row.for_ms >= 1000));
        }
        for name in names {
            if !docker::own_check_passes(&self.docker.run, name).await {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn restart(&self, names: &[String]) -> anyhow::Result<Bounced> {
        {
            let mut addresses = self.addresses.lock_anyway();
            for name in names {
                addresses.remove(name);
            }
        }
        let watch = self.watch();
        watch.forget(Some(names));
        let mut args: Vec<String> = vec!["restart".into(), "-t".into(), "3".into()];
        args.extend(names.iter().cloned());
        let ran = self.ask(args).await;
        if ran.status != 0 {
            let detail = ran
                .stderr
                .trim()
                .lines()
                .last()
                .unwrap_or("docker restart failed")
                .to_string();
            return Ok(Bounced {
                ok: false,
                detail: Some(detail),
                ..Bounced::default()
            });
        }
        // Followed from the moment Docker started each, in Docker's own words: all the new process prints, and nothing
        // of the old one.
        let mut asked: Vec<String> = vec![
            "inspect".into(),
            "--format".into(),
            "{{.State.StartedAt}}".into(),
        ];
        asked.extend(names.iter().cloned());
        let started: Vec<String> = self
            .ask(asked)
            .await
            .stdout
            .trim()
            .split('\n')
            .map(str::to_string)
            .collect();
        let at = now_ms();
        static DOCKER_TIME: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| pattern::compile(r"^\d{4}-\d{2}-\d{2}T\S+Z$"));
        for (index, name) in names.iter().enumerate() {
            let from = started
                .get(index)
                .filter(|s| DOCKER_TIME.is_match(s))
                .cloned();
            let (watch, name) = (watch.clone(), name.clone());
            tokio::spawn(async move { watch.arm(&[name], from.as_deref()).await });
        }
        Ok(Bounced {
            ok: true,
            at: Some(at),
            ..Bounced::default()
        })
    }

    fn has_behind(&self) -> bool {
        self.state.is_some()
    }

    /// Free unless the last bring-up stopped short, and asked once per service after it. By Compose's own hash of the
    /// service (`config --hash`) against the running containers' label when both are known; otherwise by the variables
    /// (`docker inspect` of the first container's environment). Names only.
    async fn behind(&self, key: &str) -> anyhow::Result<Option<String>> {
        let Some(job) = self.stopped_short() else {
            return Ok(None);
        };
        {
            let mut matches = self.matches.lock_anyway();
            if matches.0 != job {
                *matches = (job, Default::default());
            }
            if matches.1.contains(key) {
                return Ok(None);
            }
        }
        let Some(service) = self.service(key) else {
            return Ok(None);
        };
        // A listing that failed: not told this time (not marked matched, so the next edit asks again).
        let Some(rows) = docker::containers_listed(&self.docker.run, &self.plan.slug).await else {
            return Ok(None);
        };
        let rows: Vec<docker::Container> = rows
            .into_iter()
            .filter(|c| c.service == key && c.state == "running")
            .collect();
        if rows.is_empty() {
            return Ok(None);
        }
        let Some(compose) = self.compose() else {
            return Ok(None);
        };
        let (status, hashed) = compose
            .start(&["config".into(), "--hash".into(), key.into()])
            .await;
        static HASH: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| pattern::compile(r"([0-9a-f]{32,})\s*$"));
        let wanted = if status == 0 {
            HASH.captures(hashed.trim()).map(|c| c[1].to_string())
        } else {
            None
        };
        let inspected = self
            .ask(vec![
                "inspect".into(),
                "--format".into(),
                "{{json .Config.Env}}".into(),
                rows[0].name.clone(),
            ])
            .await;
        let held: Vec<String> = if inspected.status == 0 {
            serde_json::from_str(inspected.stdout.trim()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let differs = if inspected.status == 0 {
            let mut env: indexmap::IndexMap<String, String> = service
                .env
                .iter()
                .map(|(name, entry)| (name.to_string(), entry.value.clone()))
                .collect();
            // As the container was given them (compose.rs `render_service`).
            if service.dev.is_some() && service.build.is_some() {
                compose::with_dev_node_env(&mut env);
            }
            let env: Vec<(String, String)> = env.into_iter().collect();
            env_against_running(&env, &held)
        } else {
            Vec::new()
        };
        let hashes: Vec<Option<String>> = rows.iter().map(|row| row.config_hash.clone()).collect();
        if !behind_plan(&hashes, wanted.as_deref(), &differs) {
            self.matched(key);
            return Ok(None);
        }
        Ok(Some(behind_said(&differs)))
    }

    fn has_start(&self) -> bool {
        self.state.is_some()
    }

    /// The service started from the plan as last applied, by Compose's own comparison (a container whose configuration
    /// is the applied plan's is started, another is made anew). `replaced`: a container is new.
    async fn start(&self, key: &str) -> anyhow::Result<Bounced> {
        let Some(compose) = self.compose() else {
            anyhow::bail!("this daemon cannot start a service from the plan")
        };
        // What was followed of its containers is of containers that may be others now.
        let before: Vec<String> = self
            .containers
            .lock_anyway()
            .get(key)
            .cloned()
            .unwrap_or_default();
        {
            let mut addresses = self.addresses.lock_anyway();
            for name in &before {
                addresses.remove(name);
            }
        }
        self.watch().forget(Some(&before));
        // `None`: what ran before is not known (the listing failed), and so neither is whether it was replaced.
        let was: Option<std::collections::HashSet<String>> =
            docker::containers_listed(&self.docker.run, &self.plan.slug)
                .await
                .map(|rows| {
                    rows.into_iter()
                        .filter(|c| c.service == key)
                        .map(|c| c.id)
                        .collect()
                });
        let mut args: Vec<String> = vec!["up".into(), "-d".into(), "--no-deps".into()];
        if let Some(service) = self.service(key) {
            args.extend(["--scale".to_string(), format!("{key}={}", service.replicas)]);
        }
        args.push(key.into());
        let (status, output) = compose.start(&args).await;
        if status != 0 {
            let detail = output
                .trim()
                .lines()
                .last()
                .filter(|l| !l.is_empty())
                .unwrap_or("docker compose up failed")
                .to_string();
            return Ok(Bounced {
                ok: false,
                detail: Some(detail),
                ..Bounced::default()
            });
        }
        let Some(now) = docker::containers_listed(&self.docker.run, &self.plan.slug).await else {
            return Ok(Bounced {
                ok: false,
                detail: Some(format!("{} after the start", docker::NOT_LISTED)),
                ..Bounced::default()
            });
        };
        let now: Vec<docker::Container> = now.into_iter().filter(|c| c.service == key).collect();
        let names: Vec<String> = now.iter().map(|c| c.name.clone()).collect();
        self.containers
            .lock_anyway()
            .insert(key.to_string(), names.clone());
        self.matched(key);
        // Each new container followed from now.
        self.watch().arm(&names, None).await;
        Ok(Bounced {
            ok: true,
            at: Some(now_ms()),
            replaced: was.map(|was| now.iter().any(|c| !was.contains(&c.id))),
            ..Bounced::default()
        })
    }

    async fn pre_deploy(&self, key: &str) -> anyhow::Result<Ran> {
        let one_shot = format!("{key}-predeploy");
        let Some(rows) = docker::containers_listed(&self.docker.run, &self.plan.slug).await else {
            return Ok(Ran {
                ok: false,
                lines: vec![format!(
                    "{one_shot} could not be found: {}",
                    docker::NOT_LISTED
                )],
            });
        };
        let row = rows.into_iter().find(|c| c.service == one_shot);
        let Some(row) = row else {
            return Ok(Ran {
                ok: false,
                lines: vec![format!(
                    "{one_shot} has no container to start: the pre-deploy step is run by a build"
                )],
            });
        };
        let ran = (self.docker.bounded)(
            vec!["start".into(), "-a".into(), row.name.clone()],
            std::time::Duration::from_secs(600),
        )
        .await;
        Ok(Ran {
            ok: ran.status == 0,
            lines: self.last_lines_of(&row.name, 12).await,
        })
    }

    async fn last_lines(&self, name: &str) -> anyhow::Result<Vec<String>> {
        Ok(self.last_lines_of(name, 12).await)
    }

    async fn install(
        &self,
        key: &str,
        names: &[String],
        command: &str,
    ) -> Option<anyhow::Result<Ran>> {
        let mount = self
            .view
            .services
            .iter()
            .find(|s| s.key == key)
            .and_then(|s| s.dev.as_ref())
            .map(|d| d.mount.clone())
            .filter(|m| !m.is_empty());
        let Some(mount) = mount else {
            return Some(Ok(Ran {
                ok: false,
                lines: vec!["where the source is mounted is not known".into()],
            }));
        };
        let install_user = owner_of(&self.root);
        for name in names {
            // An install runs as long as a build may (an `exec`'s own bound is a minute): bounded as one.
            let ran = docker::within(
                docker::DOCKER_RUN,
                self.ask(install_args(&install_user, &mount, name, command)),
            )
            .await;
            // What it printed is not relayed (an installer may print a registry's credentials): its exit says enough.
            if ran.status != 0 {
                return Some(Ok(Ran {
                    ok: false,
                    lines: vec![format!("it exited {} in {name}", ran.status)],
                }));
            }
        }
        Some(Ok(Ran {
            ok: true,
            lines: Vec::new(),
        }))
    }

    async fn lockfile(&self, key: &str) -> anyhow::Result<Option<String>> {
        let Some(context) = self
            .service(key)
            .and_then(|s| s.build.as_ref())
            .map(|b| self.root.join(&b.context))
        else {
            return Ok(None);
        };
        Ok(LOCKFILES
            .iter()
            .find(|name| context.join(name).exists())
            .map(|name| name.to_string()))
    }

    async fn broken(&self, names: &[String], since_ms: i64) -> anyhow::Result<Option<Broken>> {
        // Docker not answering concludes nothing: no container is called dead for it.
        if let Some(dead) = docker::running_for(&self.docker.run, names)
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|row| !row.running)
        {
            return Ok(Some(Broken {
                why: "its container is not running".into(),
                lines: keep_why(&self.last_lines_of(&dead.name, 60).await, 12),
                exited: true,
            }));
        }
        // What reached this daemon since the edit, not a `docker logs` asked now.
        let watch = self.watch();
        watch.arm(names, None).await;
        let lines = watch.arrived_since(names, since_ms);
        if reads_as_broken(&lines) {
            let first = names.first().cloned().unwrap_or_default();
            return Ok(Some(Broken {
                why: "what it printed since the edit reads as an error".into(),
                lines: keep_why(&self.last_lines_of(&first, 60).await, 12),
                exited: false,
            }));
        }
        Ok(None)
    }

    fn has_exited(&self) -> bool {
        true
    }

    /// A container that is not running, or the watcher's own word that the program exited, with the lines of the
    /// program's last run only. The watcher's last word is read from the log when asked.
    async fn exited(&self, _key: &str, names: &[String]) -> anyhow::Result<Option<Broken>> {
        // Docker not answering concludes nothing: no container is called dead for it.
        if let Some(dead) = docker::running_for(&self.docker.run, names)
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|row| !row.running)
        {
            return Ok(Some(Broken {
                why: "its container is not running".into(),
                lines: self.last_lines_of(&dead.name, 12).await,
                exited: true,
            }));
        }
        for name in names {
            let stamped = docker::stamped_logs(&self.docker.run, name, 400).await;
            if let Some(line) = watcher_failed(&stamped) {
                return Ok(Some(Broken {
                    why: format!("its watcher says the program exited ({line})"),
                    lines: last_run_of(&stamped, 12),
                    exited: false,
                }));
            }
        }
        Ok(None)
    }

    fn now(&self) -> i64 {
        now_ms()
    }

    async fn sleep(&self, ms: i64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms.max(0) as u64)).await;
    }
}

/// The watcher's last word on a program, from its container's stamped lines (put in the order of their stamps):
/// the line when it says the program failed (`watcherVerdict(...).exited === "failed"`).
pub fn watcher_failed(stamped: &[String]) -> Option<String> {
    let ordered = last_run_of(stamped, usize::MAX);
    match watcher_verdict(&ordered) {
        Some((WatcherWord::Failed, line)) => Some(line),
        _ => None,
    }
}

/// The services (by name) whose last edit failed to go live.
pub fn dev_failed_names(dev: &DevLoop) -> Vec<String> {
    dev.core.dev_failed.lock_anyway().keys().cloned().collect()
}

pub fn say_dev_failed(dev: &DevLoop, name: &str, failed: Option<FailedSaid>) {
    {
        let mut said = dev.core.dev_failed.lock_anyway();
        match &failed {
            Some(failed) => {
                said.insert(name.to_string(), failed.clone());
            }
            None => {
                if said.remove(name).is_none() {
                    return;
                }
            }
        }
    }
    let key = dev
        .applied_plan
        .plan()
        .and_then(|plan| {
            plan.services
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.key.clone())
        })
        .unwrap_or_else(|| name.to_string());
    record_failed(
        &dev.paths.state,
        Some(name),
        &key,
        failed.map(|f| (f.at, f.lines)),
    );
}

/// Every failure said is taken back (an apply that went well: `build`'s `forEach(sayDevFailed)`).
pub fn clear_dev_failed(dev: &DevLoop) {
    let names: Vec<String> = dev.core.dev_failed.lock_anyway().keys().cloned().collect();
    for name in names {
        say_dev_failed(dev, &name, None);
    }
}

/// The failure of a program that exited under its watcher, in the daemon's words.
pub fn program_exited(name: &str, command: &str, line: &str, stamped: &[String]) -> FailedSaid {
    let mut lines = vec![format!("{name}'s {PROGRAM_EXITED} ({command}): {line}")];
    lines.extend(last_run_of(stamped, 12));
    FailedSaid {
        at: crate::commands::stack_engine::base::clock::now_iso(),
        lines,
    }
}

/// The daemon's output watch of the plan's Compose project (docker.rs `output_watch_for`): the one the syncs use.
fn watch_of(dev: &DevLoop) -> Option<Arc<docker::OutputWatch>> {
    let slug = dev.applied_plan.plan()?.slug.clone();
    Some(docker::output_watch_for(&slug, &dev.docker().run))
}

/// The services with no healthcheck under a watching dev command: `(key, name, command)`.
fn watched_programs(dev: &DevLoop) -> Vec<(String, String, String)> {
    let Some(view) = dev
        .dev_plan
        .lock_anyway()
        .clone()
        .and_then(|plan| plan.plan_view())
    else {
        return Vec::new();
    };
    view.services
        .iter()
        .filter(|s| !s.has_healthcheck && s.cron.is_none())
        .filter_map(|s| {
            Some((
                s.key.clone(),
                s.name.clone(),
                s.dev.as_ref()?.command.clone()?,
            ))
        })
        .collect()
}

/// The output of every running dev-mode container is followed from now on, before any edit, so a line printed after a
/// write is known by when it reached this process; and for a service with no healthcheck under a watcher, what the
/// watcher said before it was followed is read once from its log. Whether every dev service had a running container to
/// follow. At the builder's start, after every apply and after a failed sync.
pub async fn arm_dev(dev: &Arc<DevLoop>) -> bool {
    let Some(view) = dev
        .dev_plan
        .lock_anyway()
        .clone()
        .and_then(|plan| plan.plan_view())
    else {
        return true;
    };
    let Some(watch) = watch_of(dev) else {
        return true;
    };
    let dev_keys: Vec<String> = view
        .services
        .iter()
        .filter(|s| s.dev.is_some())
        .map(|s| s.key.clone())
        .collect();
    if dev_keys.is_empty() {
        return true;
    }
    let slug = dev
        .applied_plan
        .plan()
        .map(|plan| plan.slug.clone())
        .unwrap_or_default();
    // A listing that failed: nothing is armed this time, and not every one is (the caller tries again).
    let Some(rows) = docker::containers_listed(&dev.docker().run, &slug).await else {
        return false;
    };
    let rows: Vec<docker::Container> = rows.into_iter().filter(|c| c.state == "running").collect();
    let mut every = true;
    let mut probed: Vec<String> = Vec::new();
    for key in &dev_keys {
        let names: Vec<String> = rows
            .iter()
            .filter(|c| &c.service == key)
            .map(|c| c.name.clone())
            .collect();
        if names.is_empty() {
            every = false;
        } else {
            // Known before the first edit, so it does not list them again.
            dev.core
                .dev_containers
                .lock_anyway()
                .insert(key.clone(), names.clone());
            if view
                .services
                .iter()
                .any(|s| &s.key == key && s.has_healthcheck)
            {
                probed.extend(names.iter().cloned());
            }
        }
        watch.arm(&names, None).await;
    }
    // The addresses a health asked at the container's address needs, looked up now rather than at the first edit's
    // health check, so that check is not slowed. A cache: nothing is said from it.
    let missing: Vec<String> = probed
        .into_iter()
        .filter(|n| !dev.core.dev_addresses.lock_anyway().contains_key(n))
        .collect();
    if !missing.is_empty() {
        for (name, address) in docker::addresses_by_name(&dev.docker().run, &missing).await {
            dev.core.dev_addresses.lock_anyway().insert(name, address);
        }
    }
    look_at_programs(dev).await;
    every
}

/// A dev container replaced or restarted by someone else ends its follower; the one that took its place is followed
/// once it runs: asked every two seconds, `tries` times at most.
pub fn rearm(dev: &Arc<DevLoop>, tries: u32) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(dev);
    let epoch = dev
        .core
        .rearm_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    handle.spawn(async move {
        for _ in 0..tries {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Some(dev) = weak.upgrade() else { return };
            // A later rearm replaces this one (`clearTimeout(rearming)`).
            if dev
                .core
                .rearm_epoch
                .load(std::sync::atomic::Ordering::SeqCst)
                != epoch
            {
                return;
            }
            if arm_dev(&dev).await {
                return;
            }
        }
    });
}

/// A line a followed container printed, as it arrives. When it is its runtime's watcher saying the program failed, and
/// the container is one of a service with no healthcheck under a watcher, that service is said failed at once, with the
/// lines of the program's last run only.
pub fn watcher_line(dev: &Arc<DevLoop>, container: &str, text: &str) {
    if super::classify::watcher_word(text) != Some(WatcherWord::Failed) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (dev, container, line) = (dev.clone(), container.to_string(), text.trim().to_string());
    handle.spawn(async move {
        let watched = watched_programs(&dev);
        let Some(slug) = dev.applied_plan.plan().map(|plan| plan.slug.clone()) else {
            return;
        };
        let docker = dev.docker();
        // A listing that failed: this line is not judged (the watcher's next line is).
        let Some(rows) = docker::containers_listed(&docker.run, &slug).await else {
            return;
        };
        let Some(row) = rows.iter().find(|row| row.name == container) else {
            return;
        };
        let Some((_, name, command)) = watched.into_iter().find(|(key, _, _)| *key == row.service)
        else {
            return;
        };
        let stamped = docker::stamped_logs(&docker.run, &container, 400).await;
        let said = watcher_failed(&stamped).unwrap_or(line);
        say_dev_failed(
            &dev,
            &name,
            Some(program_exited(&name, &command, &said, &stamped)),
        );
    });
}

/// The follow of the dev containers' output, from the builder's start: each line to [`watcher_line`], a follower that
/// ends to [`rearm`].
pub fn follow_dev(dev: &Arc<DevLoop>) {
    let Some(watch) = watch_of(dev) else { return };
    let weak = Arc::downgrade(dev);
    *watch.on_line.lock_anyway() = Some(Arc::new(move |container: &str, text: &str| {
        if let Some(dev) = weak.upgrade() {
            watcher_line(&dev, container, text);
        }
    }));
    let weak = Arc::downgrade(dev);
    *watch.on_ended.lock_anyway() = Some(Arc::new(move |_container: &str| {
        if let Some(dev) = weak.upgrade() {
            rearm(&dev, 5);
        }
    }));
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let dev = dev.clone();
    handle.spawn(async move {
        arm_dev(&dev).await;
    });
}

/// After an apply: what was followed is of containers that may be others now; everything is forgotten and followed
/// anew. After a sync that failed the followers are kept (the same containers; the fix may be saved at once) and only
/// what is not followed is.
pub async fn refollow_dev(dev: &Arc<DevLoop>, forget: bool) {
    // The addresses learned are of containers that may be others now.
    dev.core.dev_addresses.lock_anyway().clear();
    dev.core.dev_containers.lock_anyway().clear();
    if forget && let Some(watch) = watch_of(dev) {
        watch.forget(None);
    }
    arm_dev(dev).await;
}

/// What the watcher of each service with no healthcheck said before it was followed, read once from its log (part of
/// [`arm_dev`]): a program it says failed is said failed, with the lines of its last run only.
pub async fn look_at_programs(dev: &Arc<DevLoop>) {
    let Some(view) = dev
        .dev_plan
        .lock_anyway()
        .clone()
        .and_then(|plan| plan.plan_view())
    else {
        return;
    };
    let watched: Vec<(String, String, String)> = view
        .services
        .iter()
        .filter(|s| !s.has_healthcheck && s.cron.is_none())
        .filter_map(|s| {
            Some((
                s.key.clone(),
                s.name.clone(),
                s.dev.as_ref()?.command.clone()?,
            ))
        })
        .collect();
    if watched.is_empty() {
        return;
    }
    let Some(slug) = dev.applied_plan.plan().map(|plan| plan.slug.clone()) else {
        return;
    };
    let docker = dev.docker();
    // A listing that failed: no look this time.
    let Some(rows) = docker::containers_listed(&docker.run, &slug).await else {
        return;
    };
    for (key, name, command) in watched {
        if dev.core.dev_failed.lock_anyway().contains_key(&name) {
            continue;
        }
        for row in rows
            .iter()
            .filter(|row| row.service == key && row.state == "running")
        {
            let stamped = docker::stamped_logs(&docker.run, &row.name, 400).await;
            if let Some(line) = watcher_failed(&stamped) {
                say_dev_failed(
                    dev,
                    &name,
                    Some(program_exited(&name, &command, &line, &stamped)),
                );
                break;
            }
        }
    }
}
