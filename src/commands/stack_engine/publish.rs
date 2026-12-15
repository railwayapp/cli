//! The state feed's writer side: `S/feed.json` from the plan, and the documents rendered from it.
//!
//! The refresher (feed.rs `Refresher`, started by mod.rs `keep_feed` once `feed.json` is written) keeps the documents
//! fresh from here on.
//!
//! A service the slice leaves out is drawn from the resources of the Railway file the plan was made
//! from, in the file's order (railway_file.rs keeps them at each evaluation, `declared_resources`); a plan handed in
//! with no file draws it as a bare `service`. A mounted directory's filesystem and its
//! `usedBytes`/`sizeBytes` are read from `/proc/self/mountinfo` and statvfs (`mount_of`).
//!
//! - The slice is the request's `options.slice`.
//! - The router's file id is the one on disk.
//!
//! Files this area reads (records, documents, logs, Docker's and git's output) are optional: one that is absent, cannot
//! be read or does not parse is read as none (`.ok()`), and what is said is what could be read.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::base::clock::{iso, now_ms};
use super::base::file::read_json;
use super::base::json::Json;
use super::base::pattern::compile;
use super::docker::Container;
use super::feed;
use super::plan::ContainerRow;
use super::types::{LocalPlan, LocalService, ServiceKind, Slice};

/// Beside the project's directory: how the machine was started, and what it is a clone of.
pub const ORIGIN_FILE: &str = super::names::ORIGIN_RECORD;
pub const CLONE_FILE: &str = super::names::CLONE_RECORD;

/// What one `publish` is asked to say.
#[derive(Debug, Default, Clone)]
pub struct Publish<'a> {
    pub phase: Option<&'a str>,
    pub fresh: bool,
    pub containers: Vec<Container>,
    pub slice: Option<&'a Slice>,
}

/// A container as the stack lists it (plan.rs), as the feed reads it.
pub fn container_of(row: &ContainerRow) -> Container {
    Container {
        id: row.id.clone(),
        service: row.service.clone(),
        name: row.name.clone(),
        state: row.state.clone(),
        health: row.health.clone(),
        exit_code: row.exit_code,
        root: String::new(),
        config_hash: row.config_hash.clone(),
    }
}

/// `begin`: an `up` begins. The token for the full documents exists from here; the plan is
/// recorded as building (something is built from the tree) or starting, from this moment.
pub fn begin(
    state_dir: &Path,
    plan: &LocalPlan,
    containers: Vec<Container>,
    slice: Option<&Slice>,
) {
    // Only made here (its value is read where the router's file is written); a state directory it cannot be written
    // in fails the record's own write just after.
    let _ = super::compose::feed_token(state_dir);
    let builds = plan
        .services
        .iter()
        .any(|s| s.build.is_some() && s.prebuilt != Some(true));
    publish(
        state_dir,
        plan,
        Publish {
            phase: Some(if builds { "building" } else { "starting" }),
            fresh: true,
            containers,
            slice,
        },
    );
}

/// `phase`: the stack's phase now, said only for a stack this daemon has begun publishing.
pub fn phase(
    state_dir: &Path,
    plan: &LocalPlan,
    next: &str,
    containers: Option<Vec<Container>>,
    slice: Option<&Slice>,
) {
    let began =
        feed::Record::read(state_dir).is_some_and(|saved| saved.slug() == Some(plan.slug.as_str()));
    if began {
        // Not listed: the record only, the refresher renders it.
        let unlisted = containers.is_none();
        let options = Publish {
            phase: Some(next),
            fresh: false,
            containers: containers.unwrap_or_default(),
            slice,
        };
        if unlisted {
            publish_checked_unlisted(state_dir, plan, options, None);
        } else {
            publish(state_dir, plan, options);
        }
        // An `up` ended, well or not: the changes document from the working tree, its secrets the plan's and the stored
        // ones.
        if matches!(next, "up" | "failed") {
            feed::changes::publish_changes(
                state_dir,
                plan,
                secrets_of(plan, &stored_secrets(state_dir)),
            );
        }
    }
}

/// `publish`: the plan as a document, kept with what the runtime half needs, in `S/feed.json`
/// (0600), and the documents rendered from it. Never fails: a feed that cannot be written says
/// nothing new.
pub fn publish(state_dir: &Path, plan: &LocalPlan, options: Publish<'_>) {
    publish_checked(state_dir, plan, options, None);
}

/// [`publish`] with a whole check's results (`CheckResult`: `{ group, ok, subject, what, target, detail }`): they
/// replace the check on record (`publish(source, { checks })`, `withChecks`).
pub fn publish_checked(
    state_dir: &Path,
    plan: &LocalPlan,
    options: Publish<'_>,
    checks: Option<&[Value]>,
) {
    publish_with(state_dir, plan, options, checks, true);
}

/// [`publish_checked`] when the containers could not be listed: the record is written (a check's results kept) with the
/// phase it had, and nothing is rendered from it, so no document says the stack has no containers for want of a
/// listing. The refresher, which the write wakes, renders it with what it last read.
pub fn publish_checked_unlisted(
    state_dir: &Path,
    plan: &LocalPlan,
    options: Publish<'_>,
    checks: Option<&[Value]>,
) {
    publish_with(state_dir, plan, options, checks, false);
}

fn publish_with(
    state_dir: &Path,
    plan: &LocalPlan,
    options: Publish<'_>,
    checks: Option<&[Value]>,
    listed: bool,
) {
    let previous = feed::Record::read(state_dir);
    let same_stack = previous
        .as_ref()
        .is_some_and(|p| p.slug() == Some(plan.slug.as_str()));
    let starting_over = matches!(options.phase, Some("building" | "starting"));
    // A check describes the stack it ran against; a new `up` starts over.
    let kept_checks = previous
        .as_ref()
        .filter(|_| same_stack && !starting_over)
        .and_then(|p| p.doc.checks.as_ref())
        .filter(|c| !c.is_null());
    let Some(mut doc) = record_doc(plan, options.slice, kept_checks, checks) else {
        return;
    };
    let pid = std::process::id();
    let previous_up_pid = previous.as_ref().and_then(|p| p.up_pid);
    let previous_started = previous.as_ref().and_then(|p| p.doc.up_started_at.clone());
    let up_started_at = if starting_over
        && (options.fresh
            || !(same_stack
                && previous_up_pid == Some(u64::from(pid))
                && previous_started.is_some()))
    {
        Some(iso(now_ms()))
    } else if same_stack {
        previous_started
    } else {
        None
    };
    if let Some(at) = up_started_at {
        doc.up_started_at = Some(at);
    }
    let containers = options.containers;
    let previous_same = previous.as_ref().filter(|_| same_stack);
    let phase = match options.phase {
        Some(phase) => phase.to_string(),
        // Not listed: the phase as it was (no listing is "no containers").
        None if !listed => previous_same
            .map(|p| p.phase.clone())
            .unwrap_or_else(|| "up".into()),
        None => match previous_same {
            Some(previous) => feed::effective_phase(previous, &containers),
            None if containers.iter().any(|c| c.service != feed::ROUTER_KEY) => "up".into(),
            None => "stopped".into(),
        },
    };
    let up_pid = if starting_over {
        Some(u64::from(pid))
    } else if options.phase.is_some() {
        None
    } else if same_stack {
        previous_up_pid
    } else {
        None
    };
    let routes = routes_of(plan);
    let router_file = std::fs::read_to_string(state_dir.join(super::names::CADDYFILE))
        .ok()
        .and_then(|text| super::compose::router_file_id(&text));
    let saved = feed::Record {
        doc,
        phase: phase.clone(),
        facts: facts_of(plan),
        secrets: secrets_of(plan, &stored_secrets(state_dir)),
        up_pid,
        routes,
        router: router_file.clone().map(|file| feed::RouterRow {
            file,
            port: plan.router.port,
        }),
    };
    // Another router file than the one the answers on record were asked under: nothing is known
    // of a front page until it is asked under this one.
    let previous_file = previous
        .as_ref()
        .and_then(|p| p.router.as_ref())
        .map(|r| r.file.clone());
    if let (Some(file), Some(was)) = (&router_file, &previous_file)
        && file != was
    {
        feed::write_doc(&state_dir.join(feed::PROBES_FILE), "{}\n", 0o600);
    }
    if feed::write_private(state_dir, &saved).is_err() || !listed {
        return;
    }
    feed::render(
        &saved,
        &containers,
        &phase,
        state_dir,
        &HashMap::new(),
        &HashMap::new(),
        now_ms(),
    );
}

/// The record's document: the plan described, the checks (a new check's results, else the ones kept), and what the
/// files beside the project say of the machine (its template, its start, what it is a clone of, its clones).
fn record_doc(
    plan: &LocalPlan,
    slice: Option<&Slice>,
    kept_checks: Option<&Value>,
    checks: Option<&[Value]>,
) -> Option<feed::StateDoc> {
    let project_slug = slug_of(&plan.project);
    let instance = plan
        .slug
        .strip_prefix(&format!("{project_slug}-"))
        .map(str::to_string);
    let mut doc = describe(plan, instance.as_deref(), slice);
    if let Some(kept) = kept_checks {
        doc.checks = Some(kept.clone());
    }
    if let Some(results) = checks {
        doc.checks = Some(with_checks(plan, results, now_ms()));
    }
    let root = PathBuf::from(&plan.root);
    if let Some(template) = template_of(&root) {
        doc.template = Some(template);
    }
    if let Some(start) = start_of(&root) {
        doc.start = Some(start);
    }
    if let Some(clone) = clone_of(&root) {
        doc.clone_of = Some(clone);
    }
    // A clone's disk carries its source's record of clones: only a machine that is not itself a clone lists them.
    Some(feed::with_related(&doc, &root))
}

/// The public services' routes the refresher asks the front pages of: `[{ key, host, port, framed? }]`.
fn routes_of(plan: &LocalPlan) -> Vec<feed::RouteRow> {
    let public: HashSet<&str> = plan
        .services
        .iter()
        .filter(|s| s.public_url.is_some())
        .map(|s| s.key.as_str())
        .collect();
    let frame_origins = plan.router.frame_origins.clone().unwrap_or_default();
    plan.router
        .routes
        .iter()
        .filter(|route| public.contains(route.upstream.as_str()))
        .map(|route| feed::RouteRow {
            key: route.upstream.clone(),
            host: route.host.clone(),
            port: route.listen,
            framed: if route.external {
                frame_origins.clone()
            } else {
                Vec::new()
            },
        })
        .collect()
}

/// A check's results as the document carries them, each tied to the resources it reached.
pub fn with_checks(plan: &LocalPlan, results: &[Value], now_ms: i64) -> Value {
    let mapped: Vec<Value> = results
        .iter()
        .map(|result| {
            let to = if result["group"] == json!("Reference") { reached(plan, result) } else { Vec::new() };
            json!({ "group": result["group"], "ok": result["ok"], "subject": result["subject"], "what": result["what"], "target": result["target"], "detail": result["detail"], "to": to })
        })
        .collect();
    let failed = mapped
        .iter()
        .filter(|r| !r["ok"].as_bool().unwrap_or(false))
        .count();
    json!({ "at": iso(now_ms), "passed": mapped.len() - failed, "failed": failed, "results": mapped })
}

fn reached(plan: &LocalPlan, result: &Value) -> Vec<String> {
    let Some(consumer) = plan
        .services
        .iter()
        .find(|s| Some(s.name.as_str()) == result["subject"].as_str())
    else {
        return Vec::new();
    };
    static PORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| compile(r":\d+$"));
    let host = PORT
        .replace(result["target"].as_str().unwrap_or(""), "")
        .into_owned();
    let mut targets: Vec<String> = Vec::new();
    for reference in &consumer.refs {
        let found = match plan.services.iter().find(|s| s.name == reference.target) {
            Some(target) => {
                let route = plan.router.routes.iter().find(|r| r.upstream == target.key);
                (target.private_domain == host || route.is_some_and(|r| r.host == host))
                    .then(|| target.name.clone())
            }
            None => (host == "storage.railway.internal"
                && plan.buckets.iter().any(|b| b.name == reference.target))
            .then(|| reference.target.clone()),
        };
        if let Some(name) = found.filter(|n| !targets.contains(n)) {
            targets.push(name);
        }
    }
    targets
}

/// What the machine says of a mounted directory (`MountFacts`): the filesystem it lives on, when that is not the
/// root, and its size when the machine can say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountFacts {
    pub mount_point: String,
    pub filesystem: String,
    pub used_bytes: Option<u64>,
    pub size_bytes: Option<u64>,
}

/// `describe`'s `mountOf` and `isMountPoint`: a test hands in its own.
pub struct Machine<'a> {
    pub mount_of: &'a dyn Fn(&str) -> Option<MountFacts>,
    pub is_mount_point: &'a dyn Fn(&str) -> bool,
}

/// The filesystem a directory lives on, from `/proc/self/mountinfo`, and its size (statvfs: `sizeBytes = blocks *
/// size`, `usedBytes = (blocks - free) * size`).
pub fn mount_of(path: &str) -> Option<MountFacts> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let (mount_point, filesystem) = feed::mount_point_of(&mountinfo, path)?;
    let sizes = fs2::total_space(&mount_point)
        .ok()
        .zip(fs2::free_space(&mount_point).ok());
    Some(MountFacts {
        used_bytes: sizes.map(|(total, free)| total.saturating_sub(free)),
        size_bytes: sizes.map(|(total, _)| total),
        mount_point,
        filesystem,
    })
}

/// The directory is on another device than its parent.
pub fn is_mount_point(path: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(path);
    match (
        std::fs::metadata(path),
        path.parent().map(std::fs::metadata),
    ) {
        (Ok(own), Some(Ok(parent))) => own.dev() != parent.dev(),
        _ => false,
    }
}

/// `describe`: the plan as a feed document, with nothing running yet, on this machine, with the resources of the
/// Railway file the plan was made from.
pub fn describe(plan: &LocalPlan, instance: Option<&str>, slice: Option<&Slice>) -> feed::StateDoc {
    let declared_in_order = super::railway_file::declared_resources(&plan.root);
    let resources: Vec<Value> = declared_in_order.iter().map(Json::to_value).collect();
    let mut doc = describe_with(
        plan,
        instance,
        slice,
        &resources,
        &Machine {
            mount_of: &mount_of,
            is_mount_point: &is_mount_point,
        },
    );
    declared(&mut doc, &declared_in_order);
    doc
}

/// Completion of `describe_with`, for a host that has only the feed: a row the slice leaves out says the references its
/// resource's variables make (`refs`, as a running row's), and the rows stand in the order the file declares the
/// resources.
fn declared(doc: &mut feed::StateDoc, resources: &[Json]) {
    if resources.is_empty() {
        return;
    }
    let resource_named = |name: &str| {
        resources
            .iter()
            .position(|r| r.get("name").and_then(Json::as_str) == Some(name))
    };
    for row in doc.services.iter_mut().filter(|row| row.state == "off") {
        let Some(resource) = resource_named(&row.name).and_then(|at| resources.get(at)) else {
            continue;
        };
        row.refs = super::planlocal::declared_refs_in(resource, resources)
            .into_iter()
            .map(|r| feed::Ref {
                variable: r.variable,
                target: r.target,
                output: r.output,
            })
            .collect();
    }
    // Stable: a row the file does not name (none today) goes after the named ones, in its own order.
    doc.services
        .sort_by_key(|row| resource_named(&row.name).unwrap_or(usize::MAX));
}

/// The replicas a resource declares, across its regions when it names them.
fn declared_replicas(resource: Option<&Value>) -> Value {
    let deploy = resource.and_then(|r| r.get("deploy"));
    let regions: Vec<&Value> = deploy
        .and_then(|d| d.get("multiRegionConfig"))
        .and_then(Value::as_object)
        .map(|m| m.values().collect())
        .unwrap_or_default();
    if !regions.is_empty() {
        let sum: f64 = regions
            .iter()
            .map(|r| r.get("numReplicas").and_then(Value::as_f64).unwrap_or(0.0))
            .sum();
        return json!(sum as i64);
    }
    deploy
        .and_then(|d| d.get("numReplicas"))
        .filter(|n| !n.is_null())
        .cloned()
        .unwrap_or(json!(1))
}

/// A service the slice leaves out, drawn from its resource (`describe`'s `plan.off` loop).
fn off_service(name: &str, resource: Option<&Value>) -> feed::ServiceRow {
    let field = |path: &[&str]| -> Option<&Value> {
        let mut at = resource?;
        for key in path {
            at = at.get(*key)?;
        }
        (!at.is_null()).then_some(at)
    };
    let text = |path: &[&str]| {
        field(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let kind = if text(&["type"]) == Some("database") {
        "database"
    } else if text(&["kind"]) == Some("function") {
        "function"
    } else {
        "service"
    };
    feed::ServiceRow {
        name: name.to_string(),
        key: name.to_string(),
        kind: kind.into(),
        engine: text(&["engine"]).map(str::to_string),
        source: text(&["source", "image"])
            .or_else(|| text(&["image"]))
            .unwrap_or("")
            .to_string(),
        cron: text(&["deploy", "cronSchedule"]).map(str::to_string),
        state: "off".into(),
        replicas: feed::Replicas {
            wanted: 0,
            declared: declared_replicas(resource),
            running: 0,
            healthy: 0,
        },
        ..feed::ServiceRow::default()
    }
}

/// [`describe`] with the file's resources and the machine given.
pub fn describe_with(
    plan: &LocalPlan,
    instance: Option<&str>,
    slice: Option<&Slice>,
    resources: &[Value],
    machine: &Machine<'_>,
) -> feed::StateDoc {
    let names: HashMap<&str, &str> = plan
        .services
        .iter()
        .map(|s| (s.key.as_str(), s.name.as_str()))
        .collect();
    let mut services: Vec<feed::ServiceRow> = plan
        .services
        .iter()
        .map(|service| describe_service(service, plan, &names, machine))
        .collect();
    for name in &plan.off {
        let resource = resources
            .iter()
            .find(|r| r.get("name").and_then(Value::as_str) == Some(name.as_str()));
        services.push(off_service(name, resource));
    }
    let only = slice.and_then(|s| s.only.clone()).filter(|o| !o.is_empty());
    let without = slice
        .and_then(|s| s.without.clone())
        .filter(|w| !w.is_empty());
    feed::StateDoc {
        version: 1,
        kind: feed::STATE_KIND.into(),
        updated_at: "1970-01-01T00:00:00.000Z".into(),
        project: plan.project.clone(),
        instance: instance.map(str::to_string),
        slug: plan.slug.clone(),
        environment: plan.environment.clone(),
        phase: "stopped".into(),
        overall: "stopped".into(),
        slice: Some(feed::DocSlice {
            running: plan.services.len() as u64,
            total: (plan.services.len() + plan.off.len()) as u64,
            off: plan.off.clone(),
            only,
            without,
        }),
        services,
        buckets: plan
            .buckets
            .iter()
            .map(|b| feed::Bucket {
                name: b.name.clone(),
                bucket: b.bucket.clone(),
                state: "stopped".into(),
            })
            .collect(),
        canvas_url: plan.router.canvas_url.clone(),
        warnings: plan
            .warnings
            .iter()
            .map(|n| feed::Warning {
                subject: n.subject.clone(),
                message: n.message.clone(),
            })
            .collect(),
        ..feed::StateDoc::default()
    }
}

fn describe_service(
    service: &LocalService,
    plan: &LocalPlan,
    names: &HashMap<&str, &str>,
    machine: &Machine<'_>,
) -> feed::ServiceRow {
    let cron = service.cron.clone().filter(|c| !c.is_empty());
    let wanted = if cron.is_some() {
        1
    } else {
        u64::from(service.replicas)
    };
    let volumes = service
        .volumes
        .iter()
        .map(|volume| {
            let own = volume.own == Some(true);
            let mount = volume
                .host_path
                .as_deref()
                .and_then(|path| (machine.mount_of)(path));
            let source = if own {
                "volume"
            } else if let Some(path) = &volume.host_path {
                if mount.is_some() || (machine.is_mount_point)(path) {
                    "clone"
                } else {
                    "directory"
                }
            } else {
                "volume"
            };
            let sized = mount.as_ref().and_then(|m| m.used_bytes.zip(m.size_bytes));
            feed::Volume {
                name: volume.volume.clone(),
                mount_path: volume.mount_path.clone(),
                source: source.into(),
                own: own.then_some(true),
                host_path: volume.host_path.clone(),
                machine_mount_path: mount.as_ref().map(|m| m.mount_point.clone()),
                filesystem: mount
                    .as_ref()
                    .map(|m| m.filesystem.clone())
                    .filter(|f| !f.is_empty()),
                used_bytes: sized.map(|(used, _)| used),
                size_bytes: sized.map(|(_, size)| size),
            }
        })
        .collect();
    feed::ServiceRow {
        name: service.name.clone(),
        key: service.key.clone(),
        kind: feed_kind(&service.kind).into(),
        engine: service.engine.clone().filter(|e| !e.is_empty()),
        source: source_line(service, &plan.root),
        mode: service
            .mode
            .as_ref()
            .map(|mode| serde_json::to_value(mode).unwrap_or(Value::Null)),
        image: service.build.is_none().then(|| service.image.clone()),
        cron,
        state: "stopped".into(),
        replicas: feed::Replicas {
            wanted,
            declared: json!(service.declared_replicas),
            running: 0,
            healthy: 0,
        },
        healthcheck: service
            .healthcheck
            .as_ref()
            .map(|h| h.path.clone().unwrap_or_else(|| "ready probe".into())),
        public_url: service.public_url.clone().filter(|u| !u.is_empty()),
        private_domain: Some(service.private_domain.clone()),
        address: address(service),
        volumes,
        // Internal helpers (bucket storage) are not resources a reader knows by name.
        depends_on: service
            .depends_on
            .iter()
            .filter_map(|key| names.get(key.as_str()).map(|n| n.to_string()))
            .collect(),
        refs: service
            .refs
            .iter()
            .map(|r| feed::Ref {
                variable: r.variable.clone(),
                target: r.target.clone(),
                output: r.output.clone(),
            })
            .collect(),
        ..feed::ServiceRow::default()
    }
}

fn feed_kind(kind: &ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Database => "database",
        ServiceKind::Function => "function",
        ServiceKind::Code | ServiceKind::Image => "service",
    }
}

fn builder_name(service: &LocalService) -> String {
    service
        .build
        .as_ref()
        .and_then(|b| serde_json::to_value(b.builder).ok())
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// How a reader is told where a service comes from.
fn source_line(service: &LocalService, root: &str) -> String {
    let Some(build) = &service.build else {
        return service.image.clone();
    };
    let builder = builder_name(service);
    if let Some(clone) = &build.clone {
        return format!("{builder} github.com/{}", clone.repo);
    }
    let relative = match build.context.strip_prefix(root) {
        Some(rest) => rest.trim_start_matches('/').to_string(),
        None => build.context.clone(),
    };
    format!(
        "{builder} ./{}",
        if relative.is_empty() { "." } else { &relative }
    )
}

/// `address`: a database's public URL with its secret masked, or the first host port.
fn address(service: &LocalService) -> Option<String> {
    if matches!(service.kind, ServiceKind::Database)
        && let Some((_, entry)) = service
            .env
            .iter()
            .find(|(name, _)| name.ends_with("_PUBLIC_URL"))
    {
        return Some(entry.masked.clone().unwrap_or_else(|| entry.value.clone()));
    }
    service
        .tcp
        .first()
        .map(|tcp| format!("localhost:{}", tcp.host))
}

/// What the runtime half reads and a reader does not.
pub fn facts_of(plan: &LocalPlan) -> std::collections::BTreeMap<String, feed::Facts> {
    plan.services
        .iter()
        .map(|service| {
            let facts = feed::Facts {
                cron: service.cron.as_ref().is_some_and(|c| !c.is_empty()),
                builds: service.build.is_some() && service.prebuilt != Some(true),
                runs_once: service.exit_0_is_done(),
            };
            (service.key.clone(), facts)
        })
        .collect()
}

/// The values the documents never carry: the stored secrets, the bucket store's keys and every value the plan masks;
/// four characters or more, longest first.
pub fn secrets_of(plan: &LocalPlan, stored: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut values: Vec<String> = Vec::new();
    let mut add = |value: &str| {
        if seen.insert(value.to_string()) {
            values.push(value.to_string());
        }
    };
    for value in stored {
        add(value);
    }
    if let Some(storage) = &plan.storage {
        add(&storage.access_key);
        add(&storage.secret_key);
    }
    for service in &plan.services {
        for entry in service.env.values() {
            if entry.masked.is_some() {
                add(&entry.value);
            }
        }
    }
    let mut kept: Vec<String> = values
        .into_iter()
        .filter(|v| v.chars().count() >= 4)
        .collect();
    kept.sort_by_key(|v| std::cmp::Reverse(v.chars().count()));
    kept
}

/// `state.json`'s `secrets`, as values.
fn stored_secrets(state_dir: &Path) -> Vec<String> {
    read_json::<Value>(&state_dir.join("state.json"))
        .and_then(|state| {
            state.get("secrets")?.as_object().map(|secrets| {
                secrets
                    .values()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn read_beside(root: &Path, name: &str) -> Option<Value> {
    read_beside_as(root, name)
}

/// The caller's record `name` (in `--records-dir`), read as a `T`; `None` without the flag. Nothing beside the project
/// is read.
fn read_beside_as<T: serde::de::DeserializeOwned>(_root: &Path, name: &str) -> Option<T> {
    read_json(&super::names::record(name)?)
}

/// The origin file's template volumes, by service, in the file's order (the array `template_of` makes keeps it).
#[derive(serde::Deserialize)]
struct OriginVolumes {
    template: TemplateVolumes,
}

#[derive(serde::Deserialize)]
struct TemplateVolumes {
    #[serde(default)]
    volumes: Option<InFileOrder>,
}

/// An object in the file's order; anything else reads as none.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum InFileOrder {
    Object(indexmap::IndexMap<String, Value>),
    Other(serde::de::IgnoredAny),
}

fn clip(text: &str, n: usize) -> String {
    super::base::js::slice16(text, n).to_string()
}

fn text_of(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

/// `value`'s field `key`, or null when it is not an object or has no such field (what reading a record another
/// program wrote needs: a field that is not there is no answer, never a crash).
fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

/// The template the machine was started from, when it was.
pub fn template_of(root: &Path) -> Option<Value> {
    let parsed = read_beside(root, ORIGIN_FILE)?;
    if !super::names::is_kind(field(&parsed, "kind").as_str(), "origin") {
        return None;
    }
    let template = field(&parsed, "template");
    let name = text_of(field(template, "name"))?;
    let mut row = Map::new();
    row.insert("name".into(), json!(clip(name, 64)));
    if let Some(automatic) = field(template, "automatic").as_bool() {
        row.insert("automatic".into(), json!(automatic));
    }
    if let Some(data) = field(template, "data")
        .as_str()
        .filter(|d| *d == "template" || *d == "environment")
    {
        row.insert("data".into(), json!(data));
    }
    if let Some(saved) = field(template, "savedAt")
        .as_str()
        .filter(|s| feed::parse_date(s).is_some())
    {
        row.insert("savedAt".into(), json!(saved));
    }
    if let Some(from) = text_of(field(template, "from")) {
        row.insert("from".into(), json!(clip(from, 64)));
    }
    let in_order =
        read_beside_as::<OriginVolumes>(root, ORIGIN_FILE).and_then(|origin| {
            match origin.template.volumes {
                Some(InFileOrder::Object(volumes)) => Some(volumes),
                _ => None,
            }
        });
    let volumes: Vec<Value> = in_order
        .map(|volumes| {
            volumes
                .iter()
                .filter_map(|(service, volume)| {
                    let mount = field(volume, "mountPath").as_str()?;
                    let mut row = Map::new();
                    row.insert("service".into(), json!(service));
                    row.insert("mountPath".into(), json!(mount));
                    if let Some(source) = text_of(field(volume, "source")) {
                        row.insert("sourceVolumeInstanceId".into(), json!(source));
                    }
                    Some(Value::Object(row))
                })
                .take(16)
                .collect()
        })
        .unwrap_or_default();
    row.insert("volumes".into(), Value::Array(volumes));
    Some(Value::Object(row))
}

/// How the machine was first brought up, when the origin file says.
pub fn start_of(root: &Path) -> Option<Value> {
    let parsed = read_beside(root, ORIGIN_FILE)?;
    if !super::names::is_kind(field(&parsed, "kind").as_str(), "origin") {
        return None;
    }
    let how = field(&parsed, "start")
        .as_str()
        .filter(|s| matches!(*s, "cold" | "automatic-template" | "template"))?;
    let mut row = Map::new();
    row.insert("how".into(), json!(how));
    if let Some(reason) = text_of(field(&parsed, "reason")) {
        row.insert("reason".into(), json!(clip(reason, 200)));
    }
    Some(Value::Object(row))
}

/// Where this machine stands as a clone. A record written for another machine (a clone not yet given its own) says
/// nothing.
pub fn clone_of(root: &Path) -> Option<Value> {
    clone_of_as(root, super::base::settings::get().machine_id.as_deref())
}

/// [`clone_of`] for the machine named `own`.
fn clone_of_as(root: &Path, own: Option<&str>) -> Option<Value> {
    let parsed = read_beside(root, CLONE_FILE)?;
    if !super::names::is_kind(field(&parsed, "kind").as_str(), "clone") {
        return None;
    }
    let label = text_of(field(&parsed, "label"))?;
    let parent = text_of(field(&parsed, "parent"))?;

    // A recorded `machineId` that is a string names a machine: an empty one is a machine's too, and not this one.
    if let (Some(own), Some(recorded)) = (own, field(&parsed, "machineId").as_str())
        && recorded != own
    {
        return None;
    }
    let depth = field(&parsed, "depth")
        .as_f64()
        .filter(|d| d.fract() == 0.0 && (1.0..=64.0).contains(d))
        .map(|d| d as u64)
        .unwrap_or(1);
    Some(json!({
        "label": clip(label, 64),
        "parent": clip(parent, 64),
        "parentLabel": clip(text_of(field(&parsed, "parentLabel")).unwrap_or("base"), 64),
        "base": clip(text_of(field(&parsed, "base")).unwrap_or(parent), 64),
        "depth": depth,
    }))
}

/// A name as a slug.
fn slug_of(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    if out.is_empty() {
        "service".into()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> LocalPlan {
        serde_json::from_str(include_str!("plan_fixtures/plans/demo.json")).unwrap()
    }

    #[test]
    fn secrets_are_four_characters_or_more_longest_first_once() {
        let mut plan = plan();
        plan.storage = None;
        for service in &mut plan.services {
            service.env.clear();
        }
        let stored = vec![
            "abc".into(),
            "abcdef".into(),
            "wxyz".into(),
            "abcdef".into(),
        ];
        assert_eq!(secrets_of(&plan, &stored), ["abcdef", "wxyz"]);
    }

    #[test]
    fn a_machine_started_from_a_template_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sampleapp");
        let origin = r#"{ "kind": "railway.origin", "template": { "name": "unique-handles-fixed", "savedAt": "2026-12-05T04:31:10.000Z", "from": "3d434f00-aaaa-4bbb-8ccc-000000000001", "volumes": { "db": { "mountPath": "/data/db", "source": "vol-inst-production-db", "service": "db", "credentials": ["POSTGRES_PASSWORD"] }, "cache": { "mountPath": "/data/cache" } } } }"#;
        std::fs::write(dir.path().join(ORIGIN_FILE), origin).unwrap();
        // Without --records-dir nothing is read, even a record in place.
        super::super::names::test_records(None);
        assert_eq!(template_of(&root), None);
        super::super::names::test_records(Some(dir.path()));
        let expected = json!({ "name": "unique-handles-fixed", "savedAt": "2026-12-05T04:31:10.000Z", "from": "3d434f00-aaaa-4bbb-8ccc-000000000001", "volumes": [{ "service": "db", "mountPath": "/data/db", "sourceVolumeInstanceId": "vol-inst-production-db" }, { "service": "cache", "mountPath": "/data/cache" }] });
        let said = template_of(&root).unwrap();
        assert_eq!(
            serde_json::to_string(&said).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        let empty = tempfile::tempdir().unwrap();
        super::super::names::test_records(Some(empty.path()));
        assert_eq!(template_of(&root), None, "no file, no template");
        super::super::names::test_records(Some(dir.path()));
        for (text, want) in [
            (
                json!({ "kind": "something.else", "template": { "name": "x" } }).to_string(),
                None,
            ),
            ("not json".to_string(), None),
            (
                json!({ "kind": "railway.origin", "template": { "name": "bare" } }).to_string(),
                Some(json!({ "name": "bare", "volumes": [] })),
            ),
        ] {
            std::fs::write(dir.path().join(ORIGIN_FILE), text).unwrap();
            assert_eq!(template_of(&root), want);
        }
    }

    #[test]
    fn a_clones_feed_says_where_it_stands() {
        assert_eq!(CLONE_FILE, "clone.json");
        let dir = tempfile::tempdir().unwrap();
        super::super::names::test_records(Some(dir.path()));
        let root = dir.path().join("sampleapp");
        // `own`: the machine's identity, as the engine was started with it.
        let at = |record: Option<Value>, own: Option<&str>| {
            let _ = std::fs::remove_file(dir.path().join(CLONE_FILE));
            if let Some(record) = record {
                std::fs::write(dir.path().join(CLONE_FILE), record.to_string()).unwrap();
            }
            clone_of_as(&root, own)
        };
        let record = json!({ "kind": "railway.clone", "machineId": "id-a1", "label": "a1", "parent": "id-a", "parentLabel": "a", "base": "id-base", "depth": 2 });
        let expected = json!({ "label": "a1", "parent": "id-a", "parentLabel": "a", "base": "id-base", "depth": 2 });
        assert_eq!(
            at(Some(record.clone()), Some("id-a1")),
            Some(expected.clone())
        );
        assert_eq!(
            at(Some(record.clone()), None),
            Some(expected),
            "no machine identity to compare with: the clone's record stands"
        );
        assert_eq!(
            at(Some(record), Some("id-other")),
            None,
            "the record is another machine's"
        );
        assert_eq!(at(None, None), None, "the base has no record and no field");
        assert_eq!(
            at(
                Some(json!({ "kind": "something.else", "label": "a", "parent": "x" })),
                None
            ),
            None
        );
        std::fs::write(dir.path().join(CLONE_FILE), "not json").unwrap();
        assert_eq!(clone_of(&root), None);
        assert_eq!(
            at(
                Some(json!({ "kind": "railway.clone", "label": "a", "parent": "id-base" })),
                None
            ),
            Some(
                json!({ "label": "a", "parent": "id-base", "parentLabel": "base", "base": "id-base", "depth": 1 })
            ),
            "a clone of the base, by a record with the least in it"
        );
    }

    fn check(
        group: &str,
        ok: bool,
        subject: &str,
        what: &str,
        target: &str,
        detail: &str,
    ) -> Value {
        json!({ "group": group, "ok": ok, "subject": subject, "what": what, "target": target, "detail": detail })
    }

    #[test]
    fn check_results_are_kept_counted_and_tied_to_what_they_reached() {
        let plan = plan();
        let results = [
            check(
                "Reference",
                true,
                "api",
                "DATABASE_URL",
                "db.railway.internal:5432",
                "logged in, select 1 returned",
            ),
            check(
                "Reference",
                false,
                "api",
                "BUCKET_NAME +3 more",
                "storage.railway.internal:9000",
                "could not connect",
            ),
            check(
                "Reference",
                true,
                "api",
                "WEB_ORIGIN",
                "web.sampleapp.localhost:80",
                "resolved and connected",
            ),
            check(
                "Route",
                true,
                "api",
                "GET /health",
                "http://api.sampleapp.localhost",
                "HTTP 200 in 12ms",
            ),
            check(
                "Health",
                true,
                "api",
                "GET /health",
                "sampleapp-api-1 ×2",
                "2/2 healthy",
            ),
        ];
        let checks = with_checks(&plan, &results, 0);
        assert_eq!(
            (
                checks["passed"].clone(),
                checks["failed"].clone(),
                checks["at"].clone()
            ),
            (json!(4), json!(1), json!("1970-01-01T00:00:00.000Z"))
        );
        let to: Vec<Value> = checks["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to"].clone())
            .collect();
        assert_eq!(
            to,
            [
                json!(["db"]),
                json!(["uploads"]),
                json!(["web"]),
                json!([]),
                json!([])
            ]
        );
    }

    #[test]
    fn a_check_survives_later_writes_and_a_new_up_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan();
        let read = || read_json::<Value>(&dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let healthy = |except: &str| -> Vec<Container> {
            plan.services
                .iter()
                .filter(|s| s.cron.is_none() && s.key != except)
                .map(|s| Container {
                    id: format!("{}-id", s.key),
                    service: s.key.clone(),
                    name: format!("sampleapp-{}-1", s.key),
                    state: "running".into(),
                    health: if s.healthcheck.is_some() {
                        "healthy".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                })
                .collect()
        };
        let up = |phase: Option<&str>, containers: Vec<Container>, checks: Option<&[Value]>| {
            publish_checked(
                dir.path(),
                &plan,
                Publish {
                    phase,
                    fresh: false,
                    containers,
                    slice: None,
                },
                checks,
            );
        };
        up(Some("up"), healthy(""), None);
        assert!(read().get("checks").is_none());
        up(
            None,
            healthy(""),
            Some(&[check(
                "Reference",
                false,
                "api",
                "REDIS_URL",
                "cache.railway.internal:6379",
                "could not connect",
            )]),
        );
        assert_eq!(read()["checks"]["failed"], json!(1));
        assert_eq!(
            read()["phase"],
            json!("up"),
            "a command that sets no phase keeps the one recorded"
        );
        // Every later write renders from the record: the check is still there.
        up(None, healthy("cache"), None);
        assert_eq!(read()["checks"]["failed"], json!(1));
        let cache = read()["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == json!("cache"))
            .cloned()
            .unwrap();
        assert_eq!(cache["state"], json!("stopped"));
        // A later check replaces it.
        up(
            None,
            healthy(""),
            Some(&[check(
                "Reference",
                true,
                "api",
                "REDIS_URL",
                "cache.railway.internal:6379",
                "logged in, PING answered",
            )]),
        );
        assert_eq!(
            (
                read()["checks"]["passed"].clone(),
                read()["checks"]["failed"].clone()
            ),
            (json!(1), json!(0))
        );
        // A new `up` is a new stack to check.
        up(Some("starting"), Vec::new(), None);
        assert!(read().get("checks").is_none());
        assert_eq!(read()["overall"], json!("starting"));
        let served = std::fs::read_to_string(dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        assert!(
            !served.contains("secret-for-"),
            "the served file holds no secret"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(
                dir.path()
                    .join(crate::commands::stack_engine::names::PRIVATE_FILE)
            )
            .unwrap()
            .permissions()
            .mode()
                & 0o077,
            0
        );
    }

    fn all_healthy(plan: &LocalPlan) -> Vec<Container> {
        let row = |service: &str, id: String, health: &str| Container {
            id,
            service: service.into(),
            name: format!("sampleapp-{service}-1"),
            state: "running".into(),
            health: health.into(),
            ..Default::default()
        };
        let mut rows: Vec<Container> = plan
            .services
            .iter()
            .filter(|s| s.cron.is_none())
            .flat_map(|s| (0..s.replicas).map(move |i| (s.key.clone(), i, s.healthcheck.is_some())))
            .map(|(key, i, checked)| {
                row(
                    &key,
                    format!("{key}-{i}"),
                    if checked { "healthy" } else { "" },
                )
            })
            .collect();
        rows.push(row(
            "railway-storage",
            "railway-storage-id".into(),
            "healthy",
        ));
        rows.push(row("railway-router", "railway-router-id".into(), ""));
        rows
    }

    fn named_in(doc: &Value, name: &str) -> Value {
        doc["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == json!(name))
            .cloned()
            .unwrap_or_else(|| panic!("service {name}"))
    }

    #[test]
    fn a_dev_server_that_failed_on_an_edit_is_crashed_in_the_feed() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan();
        let read = || read_json::<Value>(&dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let publish_now = |phase: Option<&str>| {
            publish(
                dir.path(),
                &plan,
                Publish {
                    phase,
                    fresh: false,
                    containers: all_healthy(&plan),
                    slice: None,
                },
            )
        };
        publish_now(Some("up"));
        assert_eq!(
            (
                read()["overall"].clone(),
                named_in(&read(), "api")["state"].clone()
            ),
            (json!("ready"), json!("healthy"))
        );
        let lines = [
            "api's dev server failed after the edit: what it printed since the edit reads as an error",
            "error: Cannot find module './handle.ts' from '/app/src/index.ts'",
        ];
        let at = iso(now_ms());
        std::fs::write(dir.path().join("dev.json"), json!({ "proven": { "api": "bun --watch run src/index.ts" }, "failed": { "api": { "key": "api", "at": at, "lines": lines } } }).to_string()).unwrap();
        publish_now(None);
        let broke = named_in(&read(), "api");
        assert_eq!(
            (
                broke["state"].clone(),
                broke["detail"].clone(),
                read()["overall"].clone()
            ),
            (
                json!("crashed"),
                json!(
                    "its dev server failed on the last edit: error: Cannot find module './handle.ts' from '/app/src/index.ts'"
                ),
                json!("degraded")
            )
        );
        assert_eq!(broke["lastLines"], json!(lines));
        assert_eq!(
            named_in(&read(), "web")["state"],
            json!("healthy"),
            "only the service that failed"
        );
        std::fs::write(
            dir.path().join("dev.json"),
            json!({ "proven": { "api": "bun --watch run src/index.ts" } }).to_string(),
        )
        .unwrap();
        publish_now(None);
        let mended = named_in(&read(), "api");
        assert_eq!(
            (
                mended["state"].clone(),
                mended.get("lastLines").is_none(),
                read()["overall"].clone()
            ),
            (json!("healthy"), true, json!("ready"))
        );
    }

    fn router_only() -> Vec<Container> {
        vec![Container {
            id: "railway-router-id".into(),
            service: "railway-router".into(),
            name: "sampleapp-railway-router-1".into(),
            state: "running".into(),
            ..Default::default()
        }]
    }

    /// The engine's half: the document.
    #[test]
    fn the_router_alone_is_not_the_project_running() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan();
        let read = || read_json::<Value>(&dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let publish_as = |phase: Option<&str>, fresh: bool| {
            publish(
                dir.path(),
                &plan,
                Publish {
                    phase,
                    fresh,
                    containers: router_only(),
                    slice: None,
                },
            )
        };
        publish_as(Some("building"), true);
        std::fs::write(
            dir.path().join(feed::EVENTS_FILE),
            format!(
                "{}\n{}\n",
                json!({ "v": 1, "run": "r", "seq": 1, "stage": "up-start" }),
                json!({ "v": 1, "run": "r", "seq": 2, "stage": "build-failed", "service": "api", "lastLines": ["ERROR: the build is broken on purpose"] })
            ),
        )
        .unwrap();
        publish_as(Some("failed"), false);
        assert_eq!(
            (read()["phase"].clone(), read()["overall"].clone()),
            (json!("failed"), json!("degraded"))
        );
        let api = named_in(&read(), "api");
        assert_eq!(
            (
                api["state"].clone(),
                api["detail"].clone(),
                api["build"]["error"].clone()
            ),
            (
                json!("crashed"),
                json!("build failed"),
                json!("ERROR: the build is broken on purpose")
            )
        );
        // A later write keeps "failed": the router does not make it "up".
        publish_as(None, false);
        assert_eq!(read()["phase"], json!("failed"));
    }

    #[test]
    fn the_front_page_answer_rides_only_on_a_public_service_that_runs() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan();
        let read = || read_json::<Value>(&dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let publish_with = |rows: Vec<Container>| {
            publish(
                dir.path(),
                &plan,
                Publish {
                    phase: Some("up"),
                    fresh: false,
                    containers: rows,
                    slice: None,
                },
            )
        };
        let web = plan
            .services
            .iter()
            .find(|s| s.name == "web")
            .unwrap()
            .clone();
        assert!(web.public_url.is_some());
        // Nobody is asking (no refresher): nothing is said.
        publish_with(all_healthy(&plan));
        assert!(
            !read()["services"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s.get("http").is_some())
        );
        // A refresher is alive and has not asked yet: pending.
        std::fs::write(
            dir.path().join(feed::PID_FILE),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        publish_with(all_healthy(&plan));
        assert_eq!(
            named_in(&read(), "web")["http"],
            json!({ "state": "pending" })
        );
        assert!(
            named_in(&read(), "db").get("http").is_none(),
            "only a service with a public address"
        );
        // It asked: the answer rides on the service.
        let heard = json!({ "state": "answered", "at": iso(now_ms()), "status": 200, "ms": 41, "frameable": false, "frameBlockedBy": "content-security-policy", "frameAncestors": ["'none'"] });
        std::fs::write(
            dir.path().join(feed::PROBES_FILE),
            json!({ web.key.clone(): heard }).to_string(),
        )
        .unwrap();
        publish_with(all_healthy(&plan));
        assert_eq!(named_in(&read(), "web")["http"], heard);
        // An old answer is not passed on as news.
        let mut old = heard.clone();
        old["at"] = json!(iso(now_ms() - 5 * 60_000));
        std::fs::write(
            dir.path().join(feed::PROBES_FILE),
            json!({ web.key.clone(): old }).to_string(),
        )
        .unwrap();
        publish_with(all_healthy(&plan));
        assert_eq!(
            named_in(&read(), "web")["http"],
            json!({ "state": "pending" })
        );
        // A service that is not running has no front page to speak of.
        std::fs::write(
            dir.path().join(feed::PROBES_FILE),
            json!({ web.key.clone(): heard }).to_string(),
        )
        .unwrap();
        publish_with(
            all_healthy(&plan)
                .into_iter()
                .filter(|r| r.service != web.key)
                .collect(),
        );
        assert!(named_in(&read(), "web").get("http").is_none());
    }

    #[test]
    fn a_real_failures_own_lines_reach_the_feed() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan();
        // `state.json`'s secrets are what the documents blank.
        let secret = "secret-for-api.SESSION_SECRET";
        std::fs::write(
            dir.path().join("state.json"),
            json!({ "secrets": { "api.SESSION_SECRET": secret } }).to_string(),
        )
        .unwrap();
        let read = || read_json::<Value>(&dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let text = || std::fs::read_to_string(dir.path().join(feed::FULL_FEED_FILE)).unwrap();
        let event = |fields: Value| {
            let mut line = json!({ "v": 1, "run": "r" });
            line.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            line.to_string()
        };
        let events = |lines: &[String]| {
            std::fs::write(
                dir.path().join(feed::EVENTS_FILE),
                format!("{}\n", lines.join("\n")),
            )
            .unwrap()
        };
        let router = || {
            vec![Container {
                id: "r".into(),
                service: "railway-router".into(),
                name: "sampleapp-railway-router-1".into(),
                state: "running".into(),
                ..Default::default()
            }]
        };
        let go = |phase: &str, fresh: bool, containers: Vec<Container>| {
            publish(
                dir.path(),
                &plan,
                Publish {
                    phase: Some(phase),
                    fresh,
                    containers,
                    slice: None,
                },
            )
        };

        let build_log = [
            "#11 [build 3/3] RUN bun build src/server.ts",
            "#11 0.412 error: Could not resolve: \"./handle.ts\"",
            "#11 0.412     at /app/src/server.ts:4:43",
            &format!("#11 0.500 SESSION_SECRET={secret}"),
            "ERROR: failed to build: failed to solve: exit code: 1",
        ];
        go("building", true, router());
        events(&[
            event(json!({ "seq": 1, "stage": "up-start" })),
            event(
                json!({ "seq": 2, "stage": "build-failed", "service": "api", "lastLines": build_log }),
            ),
        ]);
        go("failed", false, router());
        let api = named_in(&read(), "api");
        assert_eq!(api["build"]["state"], json!("failed"));
        assert_eq!(
            api["build"]["lastLines"],
            json!(
                build_log
                    .iter()
                    .map(|l| l.replace(secret, "•••"))
                    .collect::<Vec<_>>()
            )
        );
        assert!(
            api.get("lastLines").is_none(),
            "a build failure is the build's, not the container's"
        );
        assert!(
            !text().contains(secret),
            "a secret in the builder's log is blanked"
        );

        let crash_log = [
            "Sampleapp api starting".to_string(),
            format!("using session secret {secret}"),
            "error: HANDLE_SALT is not set; refusing to start".to_string(),
        ];
        go("starting", true, router());
        events(&[
            event(json!({ "seq": 1, "stage": "up-start" })),
            event(json!({ "seq": 2, "stage": "built", "service": "api" })),
            event(
                json!({ "seq": 3, "stage": "crashed", "service": "api", "reason": "exited 1", "exitCode": 1, "lastLines": crash_log }),
            ),
            event(
                json!({ "seq": 4, "stage": "ready", "service": "web", "lastLines": ["not a failure"] }),
            ),
        ]);
        let mut rows = router();
        for (service, state, health, code) in [
            ("db", "running", "healthy", 0),
            ("web", "running", "healthy", 0),
            ("api", "exited", "", 1),
        ] {
            rows.push(Container {
                id: format!("{service}-id"),
                service: service.into(),
                name: format!("sampleapp-{service}-1"),
                state: state.into(),
                health: health.into(),
                exit_code: code,
                ..Default::default()
            });
        }
        go("failed", false, rows.clone());
        let crashed = named_in(&read(), "api");
        assert_eq!(
            (crashed["state"].clone(), crashed["detail"].clone()),
            (json!("crashed"), json!("exited 1"))
        );
        assert_eq!(
            crashed["lastLines"],
            json!([
                "Sampleapp api starting",
                "using session secret •••",
                "error: HANDLE_SALT is not set; refusing to start"
            ])
        );
        assert!(crashed.get("build").is_none());
        assert!(
            named_in(&read(), "web").get("lastLines").is_none(),
            "only a failure carries lines"
        );
        assert!(!text().contains(secret));

        // Capped: the last 60 lines, 400 characters each.
        let long: Vec<String> = (0..90)
            .map(|i| format!("{i} {}", "x".repeat(if i == 89 { 900 } else { 5 })))
            .collect();
        events(&[
            event(json!({ "seq": 1, "stage": "up-start" })),
            event(
                json!({ "seq": 2, "stage": "crashed", "service": "api", "reason": "exited 1", "lastLines": long }),
            ),
        ]);
        go("failed", false, rows.clone());
        let capped = named_in(&read(), "api")["lastLines"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(capped.len(), feed::LAST_LINES_COUNT);
        assert_eq!(capped[0], json!(long[30]));
        assert_eq!(
            capped
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .encode_utf16()
                .count(),
            feed::LAST_LINES_CHARS
        );

        // Once it runs again the lines are gone.
        let rows: Vec<Container> = rows
            .into_iter()
            .map(|r| {
                if r.service == "api" {
                    Container {
                        state: "running".into(),
                        health: "healthy".into(),
                        exit_code: 0,
                        ..r
                    }
                } else {
                    r
                }
            })
            .collect();
        go("up", false, rows);
        assert!(named_in(&read(), "api").get("lastLines").is_none());
    }

    /// For a host that has only the feed: a left-out row says its references (drawn from its resource the way a running
    /// row's are planned: the same list for every service that runs), and rows stand in the file's order.
    #[test]
    fn left_out_rows_say_their_references_and_rows_keep_the_files_order() {
        let text = super::feed::tests::with_payments_key(include_str!(
            "feed_fixtures/describe-cases.json"
        ));
        let text = text.as_str();
        let all: Value = serde_json::from_str(text).unwrap();
        // The resources as the file wrote them: their variables' order is the references' order.
        let written = Json::parse(text).unwrap();
        let resources = written
            .get("resources")
            .and_then(Json::as_array)
            .unwrap()
            .clone();
        let case = |name: &str| {
            all["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == json!(name))
                .unwrap()
                .clone()
        };
        // Drawn the same way as the planner's: for every service of the whole demo, what its resource says is what
        // its running row says.
        let demo = case("demo");
        let mut checked = 0;
        for row in demo["doc"]["services"].as_array().unwrap() {
            let resource = resources
                .iter()
                .find(|r| r.get("name").and_then(Json::as_str) == row["name"].as_str())
                .unwrap();
            let drawn: Vec<Value> = crate::commands::stack_engine::planlocal::declared_refs_in(
                resource, &resources,
            )
            .into_iter()
            .map(|r| json!({ "variable": r.variable, "target": r.target, "output": r.output }))
            .collect();
            assert_eq!(Value::Array(drawn), row["refs"], "{}", row["name"]);
            checked += 1;
        }
        assert!(checked >= 5);

        let only_api = case("only-api");
        let mut plan: LocalPlan = serde_json::from_value(only_api["plan"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        plan.root = dir.path().to_string_lossy().into_owned();
        let slice: Slice = serde_json::from_value(only_api["slice"].clone()).unwrap();
        let bare = serde_json::to_value(describe(&plan, None, Some(&slice))).unwrap();
        let names = |doc: &Value| -> Vec<String> {
            doc["services"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            names(&bare),
            ["api", "db", "cache", "web", "worker", "hello", "heartbeat"]
        );
        assert_eq!(named_in(&bare, "worker")["refs"], json!([]));
        crate::commands::stack_engine::railway_file::remember_resources(
            dir.path(),
            &Json::Object(
                [
                    ("name".to_string(), Json::String("sampleapp".into())),
                    ("resources".to_string(), Json::Array(resources)),
                ]
                .into_iter()
                .collect(),
            ),
        );
        let doc = serde_json::to_value(describe(&plan, None, Some(&slice))).unwrap();
        assert_eq!(
            names(&doc),
            ["web", "api", "worker", "hello", "heartbeat", "db", "cache"]
        );
        assert_eq!(
            named_in(&doc, "worker")["refs"],
            json!([
                { "variable": "DATABASE_URL", "target": "db", "output": "DATABASE_URL" },
                { "variable": "REDIS_URL", "target": "cache", "output": "REDIS_URL" }
            ])
        );
        assert_eq!(
            named_in(&doc, "web")["refs"],
            json!([{ "variable": "API_URL", "target": "api", "output": "RAILWAY_PUBLIC_DOMAIN" }])
        );
        assert_eq!(named_in(&doc, "hello")["refs"], json!([]));
        assert_eq!(named_in(&doc, "worker")["state"], json!("off"));
        assert_eq!(named_in(&doc, "api"), named_in(&bare, "api"));
    }
}
