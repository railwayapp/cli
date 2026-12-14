//! The planner: a [`Project`] (from a start document or from the workspace's Railway file) to the [`LocalPlan`] the
//! engine runs. Names, public services, buckets, each service's variables (still holding `${{...}}` templates), its
//! image or build, then the templates resolved, then the slice cut. Pure but for [`PlanEnv`], the machine it asks for
//! host ports, secrets, repositories and files.
//!
//! The two front ends still differ in a few readings of what they were given; [`Front`] names each one.

use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::commands::sandbox_daemon::base::git_safe;
use crate::commands::sandbox_daemon::base::pattern::compile;

use super::project::{Project, Resource, ResourceType, VariableValue};
use super::snapshot::{
    ALPHANUMERIC, CheckoutHead, DEFAULT_PORT, DEFAULT_REGION, DeployedFacts, FUNCTION_PORT,
    GitFacts, RecipeVariable, RunAsVariable, SetOnService, command_notes, container_user,
    database_recipe, follow_dockerfile_variable, follow_healthcheck_timeout_variable,
    git_variables, http_healthcheck, legacy_url_variable, node_join, parse_generator,
    shm_variable_note,
};
use super::{
    Attached, BuildClone, BuildSpec, Builder, CRON_KEY, CanvasSite, DeployedImage, Fallback,
    Healthcheck, IMAGE_PREFIX, LocalBucket, LocalPlan, LocalService, Note, OffReference, Origin,
    ROUTER_KEY, Route, Router, STORAGE_KEY, STORAGE_PORT, ServiceKind, ServiceVolume, Slice,
    Storage, TcpProxy, VarEntry, VarRef, attached_message, image_reference, off_reference_message,
    project_slug, slugify, stable_id,
};

// ---------------------------------------------------------------------------------------------------------------
// What the planner is given
// ---------------------------------------------------------------------------------------------------------------

/// Which front end made the project. The two read a few things differently; each difference is one method here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Front {
    /// A sandbox start document (`snapshot::to_project`).
    #[default]
    StartDocument,
    /// The workspace's Railway file (`planlocal::project_of`).
    RailwayFile,
}

impl Front {
    /// A service's own `PORT` variable as its port: the file reads it as JavaScript's `Number()` (hexadecimal and
    /// the like), a start document as a plain decimal.
    fn declared_port(self, text: &str) -> Option<u16> {
        match self {
            Front::RailwayFile => {
                let n = js_to_number(text);
                (n > 0.0).then(|| as_port(n)).flatten()
            }
            Front::StartDocument => {
                let trimmed = text.trim();
                let n: f64 = if trimmed.is_empty() {
                    0.0
                } else {
                    trimmed.parse().ok()?
                };
                (n.fract() == 0.0 && n > 0.0 && n <= 65535.0).then_some(n as u16)
            }
        }
    }

    /// The internal port a TCP proxy key names.
    fn proxy_port(self, key: &str) -> Option<u16> {
        match self {
            Front::RailwayFile => as_port(js_to_number(key)),
            Front::StartDocument => key.trim().parse().ok(),
        }
    }

    /// The router port a public domain's `@port` names (0 when it names none).
    fn listen_port(self, text: &str) -> u16 {
        match self {
            Front::RailwayFile => as_port(js_to_number(text)).unwrap_or(0),
            Front::StartDocument => text.parse().unwrap_or(0),
        }
    }

    /// A map's entries in the order the planner walks them: the file walks them as JavaScript does (integer-like
    /// keys first, ascending), a start document as given.
    fn in_order<V>(self, map: &IndexMap<String, V>) -> Vec<(&str, &V)> {
        match self {
            Front::RailwayFile => js_ordered(map),
            Front::StartDocument => map.iter().map(|(k, v)| (k.as_str(), v)).collect(),
        }
    }

    /// Whether a host path or domain is given: the file reads an empty one as none.
    fn given(self, value: Option<&str>) -> bool {
        match self {
            Front::RailwayFile => value.is_some_and(|v| !v.is_empty()),
            Front::StartDocument => value.is_some(),
        }
    }
}

/// Every fact the planner reads from outside the project.
pub trait PlanEnv {
    /// A stable host port for a TCP proxy.
    fn host_port(&mut self, key: &str, internal: u16) -> u16;
    /// A secret, generated once per key, then kept.
    fn secret(&mut self, key: &str, length: usize, alphabet: &str) -> String;
    /// The local directory of a repository, and whether it is a clone to fetch.
    fn resolve_repo(&self, repo: &str) -> (String, bool);
    /// Whether a directory holds data (anything but `lost+found`).
    fn holds_data(&self, directory: &str) -> bool {
        std::fs::read_dir(directory)
            .map(|entries| entries.flatten().any(|e| e.file_name() != "lost+found"))
            .unwrap_or(false)
    }
    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
    /// Names in a directory, empty when it is none.
    fn list(&self, directory: &str) -> Vec<String> {
        std::fs::read_dir(directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn is_dir(&self, path: &str) -> bool {
        Path::new(path).is_dir()
    }
    /// After a plan, move any host port something else holds. True when one moved (plan again).
    fn settle_ports(&mut self) -> bool {
        false
    }
    /// The workspace's Railway file (`.railway/railway.{ts,mts,js,mjs}` under `root`), evaluated for `environment`
    /// (`{ name, resources }`); `Ok(None)` when there is none. A file that does not evaluate is the plan's error
    /// (`Could not evaluate <file>:` and why): it never reads as no file.
    fn railway_file(
        &self,
        _root: &str,
        _environment: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        Ok(None)
    }
    /// The checkout in `directory`; None where there is none to read.
    fn checkout_head(&self, _directory: &str) -> Option<CheckoutHead> {
        None
    }
}

/// What the planner is given besides the project and the machine.
#[derive(Debug, Clone, Default)]
pub struct PlanInputs {
    pub root: String,
    pub environment: String,
    /// First port the router may bind, already known to be free (or ours).
    pub router_port: u16,
    /// `.railway/local.env`, in its order.
    pub overrides: IndexMap<String, String>,
    /// Local replicas to run when a service declares more than one.
    pub max_replicas: u32,
    pub instance: Option<String>,
    /// Real domains that already reach the router, by service name (and "canvas"); `domain@port` names the port.
    pub public_domains: Option<BTreeMap<String, String>>,
    pub slice: Slice,
    /// What each service's running deployment ran, by service name.
    pub deployed: BTreeMap<String, DeployedFacts>,
    /// The mounted data's own credentials, by service name.
    pub credentials: BTreeMap<String, IndexMap<String, String>>,
    /// Name -> (value, secret), by service name: what the environment says of a `preserve()` variable.
    pub preserved: BTreeMap<String, IndexMap<String, (String, bool)>>,
    pub front: Front,
}

// ---------------------------------------------------------------------------------------------------------------
// JavaScript's reading of numbers and key order (the Railway file is read as the SDK's JavaScript reads it)
// ---------------------------------------------------------------------------------------------------------------

/// `Number(text)`: trimmed, empty is 0, hexadecimal/octal/binary prefixes, `Infinity`; anything else NaN.
pub fn js_to_number(text: &str) -> f64 {
    static DECIMAL: LazyLock<Regex> =
        LazyLock::new(|| compile(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$"));
    let t = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = t.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if DECIMAL.is_match(t) {
        t.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// The directory name a repository's clone gets under the state directory's `sources`: `owner/name` with every
/// run of anything but letters, digits, `.`, `_` and `-` made one `-`. A name of dots alone (`.`, `..`) would name
/// `sources` itself or a directory above it: its dots become dashes.
pub fn clone_dir_name(repo: &str) -> String {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| compile(r"[^a-zA-Z0-9._-]+"));
    let name = UNSAFE.replace_all(repo, "-").into_owned();
    if name.trim_matches('.').is_empty() {
        name.replace('.', "-")
    } else {
        name
    }
}

/// How long a git read of a checkout may take (a hung credential helper or file system, say) before it is stopped.
pub const GIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Where a repository's code is: this checkout (`root`) when its origin is that repository, else a clone to make
/// under the state directory's `sources`. (directory, whether it is a clone)
pub fn resolve_repo(repo: &str, root: &Path, state_dir: &Path) -> (String, bool) {
    let git = |args: &[&str]| {
        git_safe::read(root, args, GIT_LIMIT)
            .map(|out| out.trim().to_string())
            .unwrap_or_default()
    };
    let origin = git(&["config", "--get", "remote.origin.url"]);
    let normalized = origin
        .strip_suffix(".git")
        .unwrap_or(&origin)
        .to_lowercase();
    let wanted = repo.to_lowercase();
    if normalized.ends_with(&format!("/{wanted}")) || normalized.ends_with(&format!(":{wanted}")) {
        let top = git(&["rev-parse", "--show-toplevel"]);
        let directory = if top.is_empty() {
            root.to_string_lossy().into_owned()
        } else {
            top
        };
        return (directory, false);
    }
    let clone = state_dir.join("sources").join(clone_dir_name(repo));
    (clone.to_string_lossy().into_owned(), true)
}

/// A whole number that fits a port.
pub fn as_port(n: f64) -> Option<u16> {
    (n.is_finite() && n.fract() == 0.0 && (0.0..=65535.0).contains(&n)).then_some(n as u16)
}

/// Whether a key is an array index: JavaScript iterates those first, ascending.
pub fn is_index(key: &str) -> bool {
    key == "0"
        || (!key.starts_with('0')
            && !key.is_empty()
            && key.len() <= 10
            && key.bytes().all(|b| b.is_ascii_digit())
            && key.parse::<u64>().is_ok_and(|n| n < u64::from(u32::MAX)))
}

/// A map in JavaScript's object order.
pub fn js_ordered<V>(map: &IndexMap<String, V>) -> Vec<(&str, &V)> {
    let mut indexes: Vec<(&str, &V)> = map
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .filter(|(k, _)| is_index(k))
        .collect();
    indexes.sort_by_key(|(k, _)| k.parse::<u64>().unwrap_or(0));
    indexes.extend(
        map.iter()
            .map(|(k, v)| (k.as_str(), v))
            .filter(|(k, _)| !is_index(k)),
    );
    indexes
}

// ---------------------------------------------------------------------------------------------------------------
// Variables before they are resolved
// ---------------------------------------------------------------------------------------------------------------

/// `${{ name }}` or `${{ namespace.name }}`.
pub(crate) static TEMPLATE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\$\{\{\s*([^}]+?)\s*\}\}"));
/// A variable name that says it holds a secret: its value is masked wherever the plan shows it.
static SECRET_NAME: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(PASSWORD|SECRET|TOKEN|PRIVATE_KEY|ACCESS_KEY|API_KEY)"));
static PORT_TAIL: LazyLock<Regex> = LazyLock::new(|| compile(r":\d+$"));

/// A variable as the project says it, still holding its `${{...}}` templates.
#[derive(Debug, Clone)]
struct RawVar {
    template: String,
    origin: Origin,
    detail: Option<String>,
    secret: bool,
}

impl RawVar {
    fn new(template: impl Into<String>, origin: Origin) -> Self {
        Self {
            template: template.into(),
            origin,
            detail: None,
            secret: false,
        }
    }
    fn secret_if(mut self, secret: bool) -> Self {
        self.secret = secret;
        self
    }
    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Every namespace's variables (a service's, a bucket's, `shared`), by namespace.
type RawVars = IndexMap<String, IndexMap<String, RawVar>>;

fn note(subject: impl Into<String>, message: impl Into<String>) -> Note {
    Note {
        subject: subject.into(),
        message: message.into(),
        preserve: None,
    }
}

/// `ns.NAME` as (Some(ns), NAME); `NAME` as (None, NAME).
pub(crate) fn split_reference(inner: &str) -> (Option<String>, String) {
    match inner.rfind('.') {
        None => (None, inner.trim().to_string()),
        Some(dot) => (
            Some(inner[..dot].trim().to_string()),
            inner[dot + 1..].trim().to_string(),
        ),
    }
}

/// The text a variable is written with, when it is a literal.
fn literal_text(value: Option<&VariableValue>) -> String {
    match value {
        Some(VariableValue::Literal { value, .. }) => value.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

/// A generated secret: `secret(length, "alphabet")`, 32 alphanumerics when the generator says neither.
fn generate(env: &mut dyn PlanEnv, key: &str, generator: &str) -> String {
    let (length, alphabet) = parse_generator(generator).unwrap_or((32, ALPHANUMERIC.into()));
    env.secret(key, length, &alphabet)
}

/// The port a service's first domain that says one routes to (service domains before custom ones).
fn first_domain_port(resource: &Resource) -> Option<u16> {
    let networking = &resource.networking;
    let port = networking
        .service_domains
        .iter()
        .find_map(|(_, p)| *p)
        .or_else(|| networking.custom_domains.iter().find_map(|(_, p)| *p))?;
    u16::try_from(port).ok()
}

/// Notes without repeats, in their first order.
fn dedupe(notes: Vec<Note>) -> Vec<Note> {
    let mut seen = HashSet::new();
    notes
        .into_iter()
        .filter(|n| seen.insert(format!("{}\0{}", n.subject, n.message)))
        .collect()
}

/// One of a resource's own variables, as a raw variable of its namespace.
fn translate_variable(
    value: &VariableValue,
    name: &str,
    resource_name: &str,
    inputs: &PlanInputs,
    env: &mut dyn PlanEnv,
    warnings: &mut Vec<Note>,
) -> RawVar {
    match value {
        VariableValue::Reference {
            address,
            target,
            output,
        } => match target {
            None => {
                warnings.push(note(
                    resource_name,
                    format!("{name} references {address}, which is not in the project"),
                ));
                RawVar::new("", Origin::Missing)
            }
            Some(target) => RawVar::new(format!("${{{{{target}.{output}}}}}"), Origin::Config),
        },
        VariableValue::SharedReference { name: shared } => {
            RawVar::new(format!("${{{{shared.{shared}}}}}"), Origin::Config)
                .detail(format!("shared.{shared}"))
        }
        VariableValue::Preserve => {
            if let Some(local) = inputs
                .overrides
                .get(&format!("{resource_name}.{name}"))
                .or_else(|| inputs.overrides.get(name))
            {
                return RawVar::new(local.clone(), Origin::Override).secret_if(true);
            }
            if let Some((theirs, secret)) = inputs
                .preserved
                .get(resource_name)
                .and_then(|p| p.get(name))
            {
                return RawVar::new(theirs.clone(), Origin::Environment)
                    .detail("set on Railway")
                    .secret_if(*secret);
            }
            warnings.push(Note {
                subject: resource_name.into(),
                message: format!(
                    "{name} is preserve(): its value lives on Railway. Set {name}=... in .railway/local.env (empty for now)"
                ),
                preserve: Some(name.into()),
            });
            RawVar::new("", Origin::Missing)
        }
        VariableValue::Literal {
            value,
            default_value,
            environment,
            generator,
            secret,
        } => {
            if let Some(generator) = generator.as_deref().filter(|g| !g.is_empty())
                && !(*environment && value.as_deref().is_some_and(|v| !v.is_empty()))
            {
                return RawVar::new(
                    generate(env, &format!("{resource_name}.{name}"), generator),
                    Origin::Generated,
                )
                .secret_if(true);
            }
            let template = value
                .clone()
                .or_else(|| default_value.clone())
                .unwrap_or_default();
            let origin = if *environment {
                Origin::Environment
            } else {
                Origin::Config
            };
            RawVar::new(template, origin).secret_if(*secret)
        }
    }
}

/// A run-as variable of a resolved service: its resolved value, or Unknown when the plan has none for it.
fn run_as_variable(raw: &RawVars, service: &LocalService, name: &str) -> RunAsVariable {
    let Some(entry) = service.env.get(name) else {
        return RunAsVariable::Absent;
    };
    let mut unresolved = Vec::new();
    resolve(raw, &mut unresolved, &service.name, name, &[]);
    if entry.origin == Origin::Missing || !unresolved.is_empty() {
        RunAsVariable::Unknown
    } else {
        RunAsVariable::Known(entry.value.clone())
    }
}

/// A variable's value with its templates filled in: `${{NAME}}` reads the namespace's own variable, `${{ns.NAME}}`
/// another's. A template that does not resolve is left empty and said.
fn resolve(
    raw: &RawVars,
    warnings: &mut Vec<Note>,
    namespace: &str,
    name: &str,
    stack: &[String],
) -> Option<String> {
    let entry = raw.get(namespace)?.get(name)?;
    let id = format!("{namespace}.{name}");
    if stack.contains(&id) {
        warnings.push(note(
            namespace,
            format!("{name} references itself through {}", stack.join(" -> ")),
        ));
        return Some(String::new());
    }
    let mut out = String::new();
    let mut last = 0;
    for caps in TEMPLATE.captures_iter(&entry.template) {
        let Some(whole) = caps.get(0) else { continue };
        out.push_str(&entry.template[last..whole.start()]);
        last = whole.end();
        let inner = &caps[1];
        let (reference_namespace, reference_name) = split_reference(inner);
        let target = reference_namespace.unwrap_or_else(|| namespace.to_string());
        let mut next = stack.to_vec();
        next.push(id.clone());
        match resolve(raw, warnings, &target, &reference_name, &next) {
            Some(value) => out.push_str(&value),
            None => {
                let subject = stack
                    .first()
                    .and_then(|s| s.split('.').next())
                    .unwrap_or(namespace)
                    .to_string();
                let message = if target == "shared" {
                    format!(
                        "shared variable {reference_name} has no local value; add {reference_name}=... to .railway/local.env"
                    )
                } else if raw.contains_key(&target) {
                    format!(
                        "${{{{{inner}}}}} does not resolve: {target} has no variable {reference_name}"
                    )
                } else {
                    format!("${{{{{inner}}}}} does not resolve: no resource named {target}")
                };
                warnings.push(note(subject, message));
            }
        }
    }
    out.push_str(&entry.template[last..]);
    Some(out)
}

// ---------------------------------------------------------------------------------------------------------------
// The planner
// ---------------------------------------------------------------------------------------------------------------

/// Where services are reached: `<key>.<slug>.localhost[:port]`, or a real domain the caller gave.
struct Domains {
    base_domain: String,
    /// `:<router port>`, empty on port 80.
    port_suffix: String,
    external: HashMap<String, String>,
    external_port: HashMap<String, u16>,
}

impl Domains {
    fn new(inputs: &PlanInputs, slug: &str) -> Self {
        let mut external = HashMap::new();
        let mut external_port = HashMap::new();
        for (name, value) in inputs.public_domains.iter().flatten() {
            let mut parts = value.split('@');
            external.insert(name.clone(), parts.next().unwrap_or("").to_string());
            if let Some(port) = parts.next().filter(|p| !p.is_empty()) {
                external_port.insert(name.clone(), inputs.front.listen_port(port));
            }
        }
        Self {
            base_domain: format!("{slug}.localhost"),
            port_suffix: if inputs.router_port == 80 {
                String::new()
            } else {
                format!(":{}", inputs.router_port)
            },
            external,
            external_port,
        }
    }

    fn domain_for(&self, name: &str, key: &str) -> String {
        self.external
            .get(name)
            .cloned()
            .unwrap_or_else(|| format!("{key}.{}{}", self.base_domain, self.port_suffix))
    }
}

/// What the plan of one service needs of the others.
struct Peer {
    key: String,
    kind: ServiceKind,
    public_domain: Option<String>,
    private_domain: String,
    port: Option<u16>,
}

/// The planner's state while it walks the project: what it is given, and what it has said so far.
struct Planner<'a> {
    project: &'a Project,
    inputs: &'a PlanInputs,
    env: &'a mut dyn PlanEnv,
    slug: String,
    domains: Domains,
    warnings: Vec<Note>,
    not_emulated: Vec<Note>,
    blocked: Vec<Note>,
    raw: RawVars,
    /// Slice mounts some volume took.
    mounts_used: HashSet<String>,
}

/// The project to the local plan. An error is a slice that cannot be planned.
pub fn plan_local(
    project: &Project,
    inputs: &PlanInputs,
    env: &mut dyn PlanEnv,
) -> Result<LocalPlan, String> {
    let slug = project_slug(&project.name, inputs.instance.as_deref());
    let domains = Domains::new(inputs, &slug);
    let mut planner = Planner {
        project,
        inputs,
        env,
        slug,
        domains,
        warnings: Vec::new(),
        not_emulated: Vec::new(),
        blocked: Vec::new(),
        raw: IndexMap::new(),
        mounts_used: HashSet::new(),
    };
    let service_resources: Vec<&Resource> = project
        .resources
        .iter()
        .filter(|r| matches!(r.kind_of, ResourceType::Service | ResourceType::Database))
        .collect();
    let keys = service_keys(&service_resources);
    let public_names = public_names(&service_resources);
    let buckets: Vec<LocalBucket> = project
        .resources
        .iter()
        .filter(|r| r.kind_of == ResourceType::Bucket)
        .map(|r| LocalBucket {
            name: r.name.clone(),
            bucket: format!("{}-local", slugify(&r.name)),
        })
        .collect();
    let storage = planner.storage(&buckets);
    check_slice(&inputs.slice, &service_resources)?;
    let legacy_urls: Vec<(String, String)> = service_resources
        .iter()
        .filter(|r| public_names.contains(&r.name))
        .filter_map(|r| {
            Some((
                legacy_url_variable(&r.name),
                planner.domains.domain_for(&r.name, keys.get(&r.address)?),
            ))
        })
        .collect();
    let set_on: HashMap<String, SetOnService> = service_resources
        .iter()
        .map(|r| (r.name.clone(), set_on_service(r)))
        .collect();

    let mut services = Vec::new();
    for resource in &service_resources {
        // Every service has a key (`service_keys` names them all).
        let Some(key) = keys.get(&resource.address) else {
            continue;
        };
        let is_public = public_names.contains(&resource.name);
        if let Some(service) = planner.service(resource, key, is_public, &legacy_urls)? {
            services.push(service);
        }
    }
    planner.bucket_variables(&buckets, storage.as_ref());
    planner.shared_variables();
    let by_name = peers(&services);
    planner.resolve_services(&mut services, &buckets, &by_name, &set_on);
    planner.unused_mounts();
    let sliced = planner.cut_to_slice(services, &by_name)?;
    Ok(planner.finish(sliced, buckets, storage))
}

/// Each service's key: its name's slug, made unique (`-2`, `-3`, ...) and never one of the engine's own.
fn service_keys(service_resources: &[&Resource]) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    let mut used: HashSet<String> = [ROUTER_KEY, STORAGE_KEY, CRON_KEY]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for resource in service_resources {
        let mut key = slugify(&resource.name);
        let mut suffix = 2;
        while used.contains(&key) {
            key = format!("{}-{suffix}", slugify(&resource.name));
            suffix += 1;
        }
        used.insert(key.clone());
        keys.insert(resource.address.clone(), key);
    }
    keys
}

/// The services that get a public route: those with a domain, a web service with a healthcheck path, a function
/// (unless it is a cron job), and any service another's variables read the public domain of.
fn public_names(service_resources: &[&Resource]) -> HashSet<String> {
    let mut public = HashSet::new();
    for resource in service_resources {
        let networking = &resource.networking;
        if !networking.custom_domains.is_empty() || !networking.service_domains.is_empty() {
            public.insert(resource.name.clone());
        }
        let deploy = resource.deploy.as_ref();
        let cron = deploy.is_some_and(|d| d.cron_schedule.is_some());
        if resource.kind_of == ResourceType::Service
            && deploy.is_some_and(|d| d.healthcheck_path.as_deref().is_some_and(|p| !p.is_empty()))
            && !cron
        {
            public.insert(resource.name.clone());
        }
        if resource.kind.as_deref() == Some("function") && !cron {
            public.insert(resource.name.clone());
        }
        for (_, value) in resource.variables.iter() {
            if let VariableValue::Reference {
                target: Some(target),
                output,
                ..
            } = value
                && output == "RAILWAY_PUBLIC_DOMAIN"
            {
                public.insert(target.clone());
            }
            for caps in TEMPLATE.captures_iter(&literal_text(Some(value))) {
                let (namespace, reference) = split_reference(&caps[1]);
                if reference == "RAILWAY_PUBLIC_DOMAIN" {
                    public.insert(namespace.unwrap_or_else(|| resource.name.clone()));
                }
            }
        }
    }
    public
}

/// The slice names only services the project has, and no service both as built from the tree and as an image.
fn check_slice(slice: &Slice, service_resources: &[&Resource]) -> Result<(), String> {
    let mut names: Vec<String> = Vec::new();
    for resource in service_resources {
        if !names.contains(&resource.name) {
            names.push(resource.name.clone());
        }
    }
    let images = slice.images.clone().unwrap_or_default();
    let tree = slice.tree.clone().unwrap_or_default();
    for (option, listed) in [
        ("only", slice.only.clone().unwrap_or_default()),
        ("without", slice.without.clone().unwrap_or_default()),
        ("image", images.keys().cloned().collect()),
        ("tree", tree.clone()),
        (
            "attach-private-network",
            slice.attach.clone().unwrap_or_default(),
        ),
    ] {
        let unknown: Vec<String> = listed.into_iter().filter(|n| !names.contains(n)).collect();
        if !unknown.is_empty() {
            return Err(format!(
                "Slice names {} ({option}), but the project has no such service. It has: {}.",
                unknown.join(", "),
                names.join(", ")
            ));
        }
    }
    let both: Vec<String> = tree
        .iter()
        .filter(|n| images.get(*n).is_some_and(|i| !i.is_empty()))
        .cloned()
        .collect();
    if !both.is_empty() {
        return Err(format!(
            "Slice names {} as both tree and image. A service is built from the working tree or runs an image, not both.",
            both.join(", ")
        ));
    }
    Ok(())
}

/// What the service itself sets that a `RAILWAY_*` variable would otherwise set.
fn set_on_service(resource: &Resource) -> SetOnService {
    SetOnService {
        dockerfile_path: resource
            .build
            .as_ref()
            .is_some_and(|b| b.dockerfile_path.as_deref().is_some_and(|p| !p.is_empty())),
        healthcheck_timeout: resource
            .deploy
            .as_ref()
            .is_some_and(|d| d.healthcheck_timeout.is_some()),
    }
}

/// What each planned service is to the others, by name.
fn peers(services: &[LocalService]) -> HashMap<String, Peer> {
    services
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                Peer {
                    key: s.key.clone(),
                    kind: s.kind,
                    public_domain: s.public_domain.clone(),
                    private_domain: s.private_domain.clone(),
                    port: s.port,
                },
            )
        })
        .collect()
}

fn kind_of(resource: &Resource) -> ServiceKind {
    if resource.kind_of == ResourceType::Database {
        ServiceKind::Database
    } else if resource.kind.as_deref() == Some("function") {
        ServiceKind::Function
    } else if resource
        .source
        .as_ref()
        .is_some_and(|s| s.kind == "image" || s.image.as_deref().is_some_and(|i| !i.is_empty()))
    {
        ServiceKind::Image
    } else {
        ServiceKind::Code
    }
}

/// What the slice keeps: the services that run, the names left out, the references to them, and the services
/// attached to the environment's real ones.
struct Sliced {
    services: Vec<LocalService>,
    off: Vec<String>,
    off_refs: Vec<OffReference>,
    attached: Vec<Attached>,
}

/// A service's image or build, and its commands, before and after what its environment deployed.
struct Running {
    image: String,
    build: Option<BuildSpec>,
    start: Option<String>,
    pre_deploy: Vec<String>,
    prebuilt: bool,
    deployed: Option<DeployedImage>,
    fallback: Option<Fallback>,
    tree: bool,
}

impl Planner<'_> {
    /// The one S3-compatible server every bucket shares, when there is a bucket.
    fn storage(&mut self, buckets: &[LocalBucket]) -> Option<Storage> {
        if buckets.is_empty() {
            return None;
        }
        let Domains {
            base_domain,
            port_suffix,
            ..
        } = &self.domains;
        Some(Storage {
            key: STORAGE_KEY.into(),
            port: STORAGE_PORT,
            access_key: self.env.secret(
                "storage.ACCESS_KEY_ID",
                20,
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567",
            ),
            secret_key: self
                .env
                .secret("storage.SECRET_ACCESS_KEY", 40, ALPHANUMERIC),
            endpoint: format!("http://storage.railway.internal:{STORAGE_PORT}"),
            host_endpoint: format!("http://storage.{base_domain}{port_suffix}"),
        })
    }

    /// One service or database of the project, its variables kept raw in `self.raw`. None for a template source.
    fn service(
        &mut self,
        resource: &Resource,
        key: &str,
        is_public: bool,
        legacy_urls: &[(String, String)],
    ) -> Result<Option<LocalService>, String> {
        let name = resource.name.as_str();
        let deploy = resource.deploy.clone().unwrap_or_default();
        let is_database = resource.kind_of == ResourceType::Database;
        let recipe = if is_database {
            database_recipe(resource.engine.as_deref().unwrap_or(""))
        } else {
            None
        };
        let kind = kind_of(resource);
        if resource.kind.as_deref() == Some("template")
            || resource
                .source
                .as_ref()
                .is_some_and(|s| s.kind == "template")
        {
            self.warnings.push(note(
                name,
                "template sources have no local equivalent; skipped",
            ));
            return Ok(None);
        }
        if is_database && recipe.is_none() {
            self.warnings.push(note(name, format!("database engine \"{}\" has no variable recipe; it runs with the variables in the file only", resource.engine.as_deref().unwrap_or("undefined"))));
        }
        let private_domain = format!("{key}.railway.internal");
        let cron = deploy.cron_schedule.clone();
        let port: Option<u16> = if is_database {
            recipe.as_ref().map(|r| r.port)
        } else if let Some(p) = self
            .inputs
            .front
            .declared_port(&literal_text(resource.variables.get("PORT")))
        {
            Some(p)
        } else if kind == ServiceKind::Function {
            Some(FUNCTION_PORT)
        } else {
            Some(first_domain_port(resource).unwrap_or(DEFAULT_PORT))
        };
        let tcp = self.tcp_proxies(resource, key, recipe.as_ref().map(|r| r.port));
        let volumes = self.volumes(resource, key, kind);

        let mut vars: IndexMap<String, RawVar> = IndexMap::new();
        let provided = self.provided_variables(
            resource,
            key,
            is_public,
            &private_domain,
            port,
            &tcp,
            &volumes,
        );
        if self.inputs.front == Front::RailwayFile {
            for (var, value) in legacy_urls {
                vars.insert(var.clone(), RawVar::new(value.clone(), Origin::Railway));
            }
        }
        for (var, value) in provided {
            if let Some(value) = value {
                vars.insert(var.to_string(), RawVar::new(value, Origin::Railway));
            }
        }
        if self.inputs.front == Front::StartDocument {
            for (var, value) in legacy_urls {
                vars.insert(var.clone(), RawVar::new(value.clone(), Origin::Railway));
            }
        }
        self.own_variables(
            resource,
            recipe.as_ref().map(|r| r.variables.as_slice()),
            &volumes,
            &mut vars,
        );
        if kind == ServiceKind::Code {
            for (var, value) in git_variables(&self.git_facts(resource)) {
                vars.insert(var.to_string(), RawVar::new(value, Origin::Railway));
            }
        }
        // `service.NAME=value` in .railway/local.env wins over everything.
        let prefix = format!("{name}.");
        for (var, value) in self.inputs.front.in_order(&self.inputs.overrides) {
            if let Some(rest) = var.strip_prefix(&prefix) {
                vars.insert(
                    rest.to_string(),
                    RawVar::new(value.clone(), Origin::Override).secret_if(true),
                );
            }
        }
        self.raw.insert(name.to_string(), vars);

        let (replicas, declared_replicas) = self.replicas(
            resource,
            &deploy,
            is_database || cron.is_some() || !volumes.is_empty(),
        );
        let running = self.running(resource, key, kind, &deploy)?;
        let health_path = if is_database {
            None
        } else {
            deploy.healthcheck_path.clone().filter(|p| !p.is_empty())
        };
        let healthcheck = match (&recipe, &health_path) {
            (Some(recipe), _) => Some(Healthcheck {
                test: recipe.healthcheck.into(),
                timeout_sec: 120,
                path: None,
            }),
            (None, Some(path)) if cron.is_none() => Some(Healthcheck {
                test: http_healthcheck(path),
                timeout_sec: deploy.healthcheck_timeout.unwrap_or(300),
                path: Some(path.clone()),
            }),
            _ => None,
        };
        let policy = deploy.restart_policy_type.as_deref();
        let restart = if cron.is_some() || policy == Some("NEVER") {
            "no".to_string()
        } else if policy == Some("ALWAYS") {
            "always".to_string()
        } else {
            let retries = deploy
                .restart_policy_max_retries
                .map(|n| format!(":{n}"))
                .unwrap_or_default();
            format!("on-failure{retries}")
        };
        self.platform_notes(resource, &deploy, key);

        let public_domain = is_public.then(|| self.domains.domain_for(name, key));
        let scheme = if self.domains.external.contains_key(name) {
            "https"
        } else {
            "http"
        };
        Ok(Some(LocalService {
            key: key.to_string(),
            name: name.to_string(),
            address: resource.address.clone(),
            kind,
            engine: resource.engine.clone().filter(|e| !e.is_empty()),
            image: running.image,
            build: running.build,
            start: running.start.filter(|s| !s.is_empty()),
            pre_deploy: running.pre_deploy,
            cron,
            port: port.filter(|p| *p != 0),
            healthcheck,
            replicas,
            declared_replicas,
            restart,
            user: recipe.as_ref().and_then(|r| r.user.map(str::to_string)),
            env: BTreeMap::new(),
            private_domain,
            public_url: public_domain.as_ref().map(|d| format!("{scheme}://{d}")),
            public_domain,
            tcp,
            volumes,
            prebuilt: running.prebuilt.then_some(true),
            deployed: running.deployed,
            fallback: running.fallback,
            tree: running.tree.then_some(true),
            depends_on: Vec::new(),
            refs: Vec::new(),
            dev: None,
            mode: None,
            mode_chosen: None,
            dev_found: None,
        }))
    }

    /// The service's TCP proxies (a database always has one to its own port), each on a stable host port.
    fn tcp_proxies(
        &mut self,
        resource: &Resource,
        key: &str,
        recipe_port: Option<u16>,
    ) -> Vec<TcpProxy> {
        let mut ports: Vec<u16> = Vec::new();
        for proxy in &resource.networking.tcp_proxies {
            if let Some(p) = self.inputs.front.proxy_port(proxy)
                && !ports.contains(&p)
            {
                ports.push(p);
            }
        }
        if let Some(p) = recipe_port
            && !ports.contains(&p)
        {
            ports.push(p);
        }
        ports
            .into_iter()
            .map(|internal| TcpProxy {
                internal,
                host: self.env.host_port(key, internal),
            })
            .collect()
    }

    /// The service's volumes: where each mounts (where the environment's deployment has it, when that runs), and
    /// the host directory the slice mounts for it.
    fn volumes(&mut self, resource: &Resource, key: &str, kind: ServiceKind) -> Vec<ServiceVolume> {
        let name = resource.name.as_str();
        let volume = |name: &str, path: &str| ServiceVolume {
            volume: slugify(name),
            mount_path: path.to_string(),
            host_path: None,
            own: None,
        };
        let mut volumes: Vec<ServiceVolume> = resource
            .volume_attachments
            .iter()
            .map(|(n, p)| volume(n, p))
            .collect();
        volumes.extend(
            resource
                .volume_mounts
                .iter()
                .filter(|(_, p)| !p.is_empty())
                .map(|(n, p)| volume(n, p)),
        );
        if let Some(path) = resource
            .default_mount_path
            .as_ref()
            .filter(|_| volumes.is_empty())
            && resource.kind_of == ResourceType::Database
        {
            volumes.push(ServiceVolume {
                volume: format!("{key}-data"),
                ..volume("", path)
            });
        }
        let slice = &self.inputs.slice;
        let tree = slice
            .tree
            .as_ref()
            .is_some_and(|t| t.iter().any(|n| n == name));
        let own_image = tree
            || (kind == ServiceKind::Code
                && slice.images.as_ref().is_some_and(|i| i.contains_key(name)));
        let ran = if own_image {
            None
        } else {
            self.inputs.deployed.get(name)
        };
        if let Some(paths) = ran
            .filter(|r| !r.image.is_empty())
            .and_then(|r| r.mounts.as_ref())
        {
            let count = volumes.len();
            let paths = self.inputs.front.in_order(paths);
            for volume in &mut volumes {
                let path = paths
                    .iter()
                    .find(|(n, _)| slugify(n) == volume.volume)
                    .map(|(_, p)| p.to_string())
                    .or_else(|| {
                        paths
                            .first()
                            .filter(|_| count == 1 && paths.len() == 1)
                            .map(|(_, p)| p.to_string())
                    });
                let Some(path) = path.filter(|p| !p.is_empty() && *p != volume.mount_path) else {
                    continue;
                };
                self.not_emulated.push(note(name, format!("the file mounts its volume at {}; mounted at {path}, where the environment's deployment has it", volume.mount_path)));
                volume.mount_path = path;
            }
        }
        let front = self.inputs.front;
        let mounts = slice.mounts.clone().unwrap_or_default();
        let own_mounts = slice.own_mounts.clone().unwrap_or_default();
        let count = volumes.len();
        let named = |volume: &ServiceVolume, given: &BTreeMap<String, String>| {
            if given.contains_key(&volume.volume) {
                Some(volume.volume.clone())
            } else if count == 1 && given.contains_key(name) {
                Some(name.to_string())
            } else {
                None
            }
        };
        for volume in &mut volumes {
            let Some(named) = named(volume, &mounts) else {
                continue;
            };
            volume.host_path = mounts.get(&named).cloned();
            self.mounts_used.insert(named);
        }
        for volume in &mut volumes {
            if front.given(volume.host_path.as_deref()) {
                continue;
            }
            let Some(named) = named(volume, &own_mounts) else {
                continue;
            };
            volume.host_path = own_mounts.get(&named).cloned();
            volume.own = Some(true);
            self.mounts_used.insert(named);
        }
        volumes
    }

    /// The variables Railway gives every deployment (`RAILWAY_*`, `PORT`).
    #[allow(clippy::too_many_arguments)]
    fn provided_variables(
        &self,
        resource: &Resource,
        key: &str,
        is_public: bool,
        private_domain: &str,
        port: Option<u16>,
        tcp: &[TcpProxy],
        volumes: &[ServiceVolume],
    ) -> Vec<(&'static str, Option<String>)> {
        let slug = self.slug.as_str();
        let name = resource.name.as_str();
        let environment = &self.inputs.environment;
        let public = || is_public.then(|| self.domains.domain_for(name, key));
        let region = resource
            .deploy
            .as_ref()
            .and_then(|d| d.multi_region.as_ref())
            .and_then(|r| r.first())
            .map_or_else(|| DEFAULT_REGION.to_string(), |(region, _)| region.clone());
        vec![
            ("RAILWAY_ENVIRONMENT", Some(environment.clone())),
            ("RAILWAY_ENVIRONMENT_NAME", Some(environment.clone())),
            (
                "RAILWAY_ENVIRONMENT_ID",
                Some(stable_id(&[slug, "environment", environment])),
            ),
            ("RAILWAY_PROJECT_NAME", Some(self.project.name.clone())),
            ("RAILWAY_PROJECT_ID", Some(stable_id(&[slug, "project"]))),
            ("RAILWAY_SERVICE_NAME", Some(name.to_string())),
            (
                "RAILWAY_SERVICE_ID",
                Some(stable_id(&[slug, "service", name])),
            ),
            (
                "RAILWAY_DEPLOYMENT_ID",
                Some(stable_id(&[slug, "deployment", name])),
            ),
            ("RAILWAY_PRIVATE_DOMAIN", Some(private_domain.to_string())),
            ("RAILWAY_PUBLIC_DOMAIN", public()),
            (
                "RAILWAY_TCP_PROXY_DOMAIN",
                (!tcp.is_empty()).then(|| "localhost".to_string()),
            ),
            (
                "RAILWAY_TCP_PROXY_PORT",
                tcp.first().map(|t| t.host.to_string()),
            ),
            (
                "RAILWAY_TCP_APPLICATION_PORT",
                tcp.first().map(|t| t.internal.to_string()),
            ),
            (
                "RAILWAY_VOLUME_NAME",
                volumes.first().map(|v| v.volume.clone()),
            ),
            (
                "RAILWAY_VOLUME_MOUNT_PATH",
                volumes.first().map(|v| v.mount_path.clone()),
            ),
            (
                "RAILWAY_VOLUME_ID",
                volumes
                    .first()
                    .map(|v| stable_id(&[slug, "volume", &v.volume])),
            ),
            ("RAILWAY_STATIC_URL", public()),
            (
                "RAILWAY_REPLICA_ID",
                Some(stable_id(&[slug, "replica", name])),
            ),
            ("RAILWAY_REPLICA_REGION", Some(region)),
            (
                "PORT",
                if resource.kind_of == ResourceType::Database {
                    None
                } else {
                    port.filter(|p| *p != 0).map(|p| p.to_string())
                },
            ),
        ]
    }

    /// A database's recipe variables (a mounted fork's own credentials over generated ones), then the service's own
    /// declared variables. A database whose mounted data already holds credentials nothing names is blocked.
    fn own_variables(
        &mut self,
        resource: &Resource,
        recipe: Option<&[(&'static str, RecipeVariable)]>,
        volumes: &[ServiceVolume],
        vars: &mut IndexMap<String, RawVar>,
    ) {
        let name = resource.name.as_str();
        let declared = &resource.variables;
        // Data brings its own credentials (a mounted fork); an own, empty volume brings none.
        let mounted = volumes
            .iter()
            .find(|v| self.inputs.front.given(v.host_path.as_deref()) && v.own.is_none());
        let credentials = mounted.and_then(|_| self.inputs.credentials.get(name));
        let mut unknown: Vec<String> = Vec::new();
        for (var, entry) in recipe.unwrap_or(&[]) {
            let generator = match entry {
                RecipeVariable::Generator(g) => Some(g.as_str()),
                RecipeVariable::Value(_) => None,
            };
            if generator.is_some()
                && let Some(VariableValue::Literal {
                    environment: true,
                    value: Some(value),
                    ..
                }) = declared.get(*var)
                && !value.is_empty()
            {
                continue;
            }
            let own = match entry {
                RecipeVariable::Generator(_) => true,
                RecipeVariable::Value(v) => !v.contains("${{"),
            };
            if let Some(value) = credentials.and_then(|c| c.get(*var)).filter(|_| own) {
                vars.insert(
                    var.to_string(),
                    RawVar::new(value.clone(), Origin::Environment)
                        .detail("the mounted data's own")
                        .secret_if(generator.is_some()),
                );
                continue;
            }
            if mounted.is_some() && generator.is_some() {
                unknown.push(var.to_string());
            }
            let raw = match entry {
                RecipeVariable::Generator(g) => RawVar::new(
                    generate(self.env, &format!("{name}.{var}"), g),
                    Origin::Generated,
                )
                .secret_if(true),
                RecipeVariable::Value(v) => RawVar::new(*v, Origin::Database),
            };
            vars.insert(var.to_string(), raw);
        }
        for (var, value) in declared.iter() {
            // The source environment's credential stands, whatever the project generates.
            if vars
                .get(var)
                .is_some_and(|v| v.origin == Origin::Environment)
            {
                continue;
            }
            let translated =
                translate_variable(value, var, name, self.inputs, self.env, &mut self.warnings);
            let generated = translated.origin == Origin::Generated;
            vars.insert(var.clone(), translated);
            if let Some(at) = unknown.iter().position(|u| u == var)
                && !generated
            {
                unknown.remove(at);
            }
        }
        let still_unknown: Vec<String> = unknown
            .into_iter()
            .filter(|n| self.inputs.overrides.get(&format!("{name}.{n}")).is_none())
            .collect();
        if let Some(mounted) = mounted {
            let host = mounted.host_path.clone().unwrap_or_default();
            if !still_unknown.is_empty() && self.env.holds_data(&host) {
                self.blocked.push(note(
                    name,
                    format!(
                        "{host} already holds this database's data, but nothing says which credentials it was initialised with: {} would be generated here and never accepted. Plan from the environment the data came from (--from-environment), or set {name}.{}=... in .railway/local.env",
                        still_unknown.join(", "),
                        still_unknown[0]
                    ),
                ));
            }
        }
    }

    /// What a code service's git variables say: nothing for a prebuilt image, the deployed commit when the deployed
    /// image runs as is, else the checkout's HEAD it is built from.
    fn git_facts(&self, resource: &Resource) -> GitFacts {
        let name = resource.name.as_str();
        let slice = &self.inputs.slice;
        let source_repo = resource
            .source
            .as_ref()
            .filter(|s| s.kind == "github")
            .and_then(|s| s.repo.clone())
            .filter(|r| !r.is_empty());
        let prebuilt = slice
            .images
            .as_ref()
            .and_then(|i| i.get(name))
            .is_some_and(|i| !i.is_empty());
        let tree = slice
            .tree
            .as_ref()
            .is_some_and(|t| t.iter().any(|n| n == name));
        let live = (!tree && !prebuilt)
            .then(|| self.inputs.deployed.get(name))
            .flatten()
            .filter(|l| !l.image.is_empty());
        if prebuilt {
            return GitFacts::default();
        }
        if let Some(live) = live {
            return GitFacts {
                repo: live.git.repo.clone().or(source_repo),
                ..live.git.clone()
            };
        }
        let directory = match &source_repo {
            Some(repo) => self.env.resolve_repo(repo).0,
            None => self.inputs.root.clone(),
        };
        let head = self.env.checkout_head(&directory);
        GitFacts {
            commit: head.as_ref().map(|h| h.commit.clone()),
            author: head.as_ref().map(|h| h.author.clone()),
            branch: head.as_ref().and_then(|h| h.branch.clone()),
            message: head.as_ref().map(|h| h.message.clone()),
            repo: source_repo.or_else(|| head.as_ref().and_then(|h| h.origin.clone())),
        }
    }

    /// (replicas run here, replicas declared): regions collapse into one count; more than one is capped, and a
    /// database, a cron job or a service with a volume runs one.
    fn replicas(
        &mut self,
        resource: &Resource,
        deploy: &super::project::Deploy,
        single: bool,
    ) -> (u32, u32) {
        let regions = deploy.multi_region.clone().unwrap_or_default();
        let regional: u64 = regions.iter().map(|(_, n)| n.unwrap_or(0)).sum();
        let declared = (if regional > 0 {
            regional
        } else {
            deploy.num_replicas.filter(|n| *n > 0).unwrap_or(1)
        })
        .max(1);
        let declared = u32::try_from(declared).unwrap_or(u32::MAX);
        let replicas = if single {
            1
        } else {
            declared
                .min(self.inputs.max_replicas)
                .min(super::MAX_LOCAL_REPLICAS)
        };
        if declared > replicas || regions.len() > 1 {
            let across = if regions.len() > 1 {
                let names: Vec<&str> = regions.iter().map(|(r, _)| r.as_str()).collect();
                format!(" across {}", names.join(", "))
            } else {
                String::new()
            };
            self.not_emulated.push(note(&resource.name, format!("{declared} replicas{across}: running {replicas} here, behind the same load-balanced route")));
        }
        (replicas, declared)
    }

    /// What the service runs: a prebuilt image the slice names, a build of its code, or the image the environment
    /// deployed (with the build kept as its fallback).
    fn running(
        &mut self,
        resource: &Resource,
        key: &str,
        kind: ServiceKind,
        deploy: &super::project::Deploy,
    ) -> Result<Running, String> {
        let name = resource.name.as_str();
        let slice = &self.inputs.slice;
        let named_image = slice
            .images
            .as_ref()
            .and_then(|i| i.get(name))
            .filter(|i| !i.is_empty());
        let mut image = resource
            .image
            .clone()
            .or_else(|| resource.source.as_ref().and_then(|s| s.image.clone()))
            .unwrap_or_default();
        let mut start = deploy.start_command.clone();
        let mut pre_deploy = deploy.pre_deploy.clone().unwrap_or_default();
        let prebuilt = named_image.filter(|_| kind == ServiceKind::Code).cloned();
        if named_image.is_some() && kind != ServiceKind::Code {
            self.warnings.push(note(
                name,
                format!(
                    "the slice names an image for {name}, but it is not built from source; ignored"
                ),
            ));
        }
        let tree = slice
            .tree
            .as_ref()
            .is_some_and(|t| t.iter().any(|n| n == name));
        if tree && kind != ServiceKind::Code {
            return Err(crate::commands::sandbox_daemon::planlocal::tree_refused(
                name, kind, &image,
            ));
        }
        // A function the Railway file declares with its code file (the evaluator carries the code in the start
        // command, `./run.sh <base64>`) and that the slice names runs that code, not the environment's deployed copy
        //.
        let checkout_code = self.inputs.front == Front::RailwayFile
            && kind == ServiceKind::Function
            && slice
                .only
                .as_ref()
                .is_some_and(|only| only.iter().any(|n| n == name))
            && start
                .as_deref()
                .is_some_and(|s| crate::iac::functions::decode_function_code(s).is_some());
        let live = if !tree && prebuilt.is_none() && !checkout_code {
            self.inputs.deployed.get(name)
        } else {
            None
        };
        let mut build = None;
        if let Some(prebuilt) = &prebuilt {
            image = prebuilt.clone();
        } else if kind == ServiceKind::Code {
            let spec = self.build_spec(resource, key, start.clone());
            // railpack bakes the start command into the image; a Dockerfile build keeps it as an override.
            if spec.builder == Builder::Railpack {
                start = None;
            }
            image = spec.tag.clone();
            build = Some(spec);
        }
        let mut deployed = None;
        let mut fallback = None;
        if let Some(live) = live.filter(|l| !l.image.is_empty()) {
            let live_start = live.start_command.clone();
            let live_pre_deploy = live.pre_deploy_command.clone().unwrap_or_default();
            if let Some(build) = &build {
                fallback = Some(Fallback {
                    build: build.clone(),
                    image: image.clone(),
                    start: start.clone().filter(|s| !s.is_empty()),
                    pre_deploy: pre_deploy.clone(),
                });
            } else if !image.is_empty() && image != live.image {
                self.not_emulated.push(note(
                    name,
                    format!(
                        "the file says {image}; running {}, which is what the environment deployed",
                        live.image
                    ),
                ));
            }
            let reference = image_reference(&live.image, live.digest.as_deref());
            deployed = Some(DeployedImage {
                image: live.image.clone(),
                reference: reference.clone(),
                digest: live.digest.clone().filter(|d| !d.is_empty()),
                deployment_id: live.deployment_id.clone().filter(|d| !d.is_empty()),
            });
            image = reference;
            build = None;
            start = live_start;
            pre_deploy = live_pre_deploy;
        }
        Ok(Running {
            image,
            build,
            start,
            pre_deploy,
            prebuilt: prebuilt.is_some(),
            deployed,
            fallback,
            tree,
        })
    }

    /// The build of a code service: from this checkout, or a clone of its repository; with its Dockerfile when it
    /// names one or its directory has one, else with Railpack.
    fn build_spec(&mut self, resource: &Resource, key: &str, start: Option<String>) -> BuildSpec {
        let source = resource.source.clone().unwrap_or_default();
        let repo = (source.kind == "github")
            .then_some(source.repo)
            .flatten()
            .filter(|r| !r.is_empty());
        let (directory, clone) = match &repo {
            Some(repo) => self.env.resolve_repo(repo),
            None => (self.inputs.root.clone(), false),
        };
        let root_directory = source.root_directory.unwrap_or_default();
        let context = node_join(&[&directory, root_directory.trim_start_matches('/')]);
        let config = resource.build.clone().unwrap_or_default();
        let builder = if config.builder.as_deref() == Some("DOCKERFILE")
            || config
                .dockerfile_path
                .as_deref()
                .is_some_and(|p| !p.is_empty())
            || self.env.exists(&node_join(&[&context, "Dockerfile"]))
        {
            Builder::Dockerfile
        } else {
            Builder::Railpack
        };
        let tag = format!("{IMAGE_PREFIX}{}-{key}:latest", self.slug);
        BuildSpec {
            context,
            builder,
            dockerfile: (builder == Builder::Dockerfile).then(|| {
                config
                    .dockerfile_path
                    .clone()
                    .unwrap_or_else(|| "Dockerfile".into())
            }),
            build_command: config.build_command.filter(|c| !c.is_empty()),
            start_command: start.filter(|s| !s.is_empty()),
            tag,
            clone: repo.filter(|_| clone).map(|repo| BuildClone {
                repo,
                branch: source.branch.filter(|b| !b.is_empty()),
                directory: directory.clone(),
            }),
        }
    }

    /// What the service asks of the platform that is not run here: said, then ignored.
    fn platform_notes(&mut self, resource: &Resource, deploy: &super::project::Deploy, key: &str) {
        let name = resource.name.as_str();
        for (feature, present) in [
            ("CDN caching", resource.cdn),
            ("tracing", resource.tracing),
            ("serverless sleep", deploy.sleep_application),
            ("image auto-updates", resource.image_auto_updates),
        ] {
            if present {
                self.not_emulated.push(note(
                    name,
                    format!("{feature} is a platform feature; ignored locally"),
                ));
            }
        }
        let custom: Vec<&str> = resource
            .networking
            .custom_domains
            .iter()
            .map(|(d, _)| d.as_str())
            .collect();
        if !custom.is_empty() {
            self.not_emulated.push(note(
                name,
                format!(
                    "custom domain {} is served at {} here",
                    custom.join(", "),
                    self.domains.domain_for(name, key)
                ),
            ));
        }
    }

    /// Each bucket's variables: its name and the shared storage server's endpoint and keys.
    fn bucket_variables(&mut self, buckets: &[LocalBucket], storage: Option<&Storage>) {
        let Some(storage) = storage else { return };
        for bucket in buckets {
            let mut vars = IndexMap::new();
            vars.insert(
                "BUCKET".to_string(),
                RawVar::new(bucket.bucket.clone(), Origin::Bucket),
            );
            vars.insert(
                "ENDPOINT".to_string(),
                RawVar::new(storage.endpoint.clone(), Origin::Bucket),
            );
            vars.insert("REGION".to_string(), RawVar::new("auto", Origin::Bucket));
            vars.insert(
                "ACCESS_KEY_ID".to_string(),
                RawVar::new(storage.access_key.clone(), Origin::Bucket).secret_if(true),
            );
            vars.insert(
                "SECRET_ACCESS_KEY".to_string(),
                RawVar::new(storage.secret_key.clone(), Origin::Bucket).secret_if(true),
            );
            self.raw.insert(bucket.name.clone(), vars);
        }
    }

    /// The project's shared variables, then `NAME=value` from `.railway/local.env` over them.
    fn shared_variables(&mut self) {
        let mut shared: IndexMap<String, RawVar> = IndexMap::new();
        for (name, value) in self.project.shared_variables.iter() {
            if let VariableValue::Literal {
                value,
                environment,
                secret,
                ..
            } = value
            {
                let origin = if *environment {
                    Origin::Environment
                } else {
                    Origin::Config
                };
                shared.insert(
                    name.clone(),
                    RawVar::new(value.clone().unwrap_or_default(), origin).secret_if(*secret),
                );
            }
        }
        for (name, value) in self.inputs.front.in_order(&self.inputs.overrides) {
            if !name.contains('.') {
                shared.insert(
                    name.to_string(),
                    RawVar::new(value.clone(), Origin::Override).secret_if(true),
                );
            }
        }
        self.raw.insert("shared".to_string(), shared);
    }

    /// Every service's variables resolved (local routes are plain HTTP; a real domain keeps the scheme written),
    /// masked where they hold a secret, with what each refers to; then who the service runs as, what its variables
    /// say of its build, and what it waits for.
    fn resolve_services(
        &mut self,
        services: &mut [LocalService],
        buckets: &[LocalBucket],
        by_name: &HashMap<String, Peer>,
        set_on: &HashMap<String, SetOnService>,
    ) {
        let front = self.inputs.front;
        let external = self.domains.external.clone();
        let local_domains: Vec<String> = services
            .iter()
            .filter(|s| !external.contains_key(&s.name))
            .filter_map(|s| s.public_domain.clone())
            .collect();
        let mut secrets: Vec<String> = Vec::new();
        for (_, vars) in self.raw.iter() {
            for (_, entry) in vars.iter() {
                if entry.secret
                    && super::super::base::js::len16(&entry.template) >= 6
                    && !entry.template.contains("${{")
                    && !secrets.contains(&entry.template)
                {
                    secrets.push(entry.template.clone());
                }
            }
        }
        let mut public_reads: Vec<String> = Vec::new();
        for service in services.iter_mut() {
            let vars = self.raw.get(&service.name).cloned().unwrap_or_default();
            for (var, entry) in front.in_order(&vars) {
                let mut value = resolve(&self.raw, &mut self.warnings, &service.name, var, &[])
                    .unwrap_or_default();
                for domain in &local_domains {
                    value = value
                        .replace(&format!("https://{domain}"), &format!("http://{domain}"))
                        .replace(&format!("wss://{domain}"), &format!("ws://{domain}"));
                }
                let mut targets: IndexMap<String, (String, String)> = IndexMap::new();
                for caps in TEMPLATE.captures_iter(&entry.template) {
                    let (namespace, reference) = split_reference(&caps[1]);
                    if let Some(namespace) = namespace.filter(|n| *n != service.name) {
                        targets.insert(format!("{namespace}.{reference}"), (namespace, reference));
                    }
                }
                for (_, (target, output)) in targets.iter() {
                    service.refs.push(VarRef {
                        variable: var.to_string(),
                        target: target.clone(),
                        output: output.clone(),
                    });
                }
                let joined = targets
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                let detail = entry
                    .detail
                    .clone()
                    .or_else(|| (!joined.is_empty()).then_some(joined));
                // What to print: the value with every known secret inside it hidden.
                let mut masked = value.clone();
                for candidate in &secrets {
                    masked = masked.replace(candidate.as_str(), "•••");
                }
                if masked == value
                    && !value.is_empty()
                    && (entry.secret || SECRET_NAME.is_match(var))
                {
                    masked = "•••".into();
                }
                let masked = (masked != value).then_some(masked);
                service.env.insert(
                    var.to_string(),
                    VarEntry {
                        value,
                        origin: entry.origin,
                        detail,
                        masked,
                    },
                );
            }
            self.follow_variables(
                service,
                set_on.get(&service.name).copied().unwrap_or_default(),
            );
            for reference in &service.refs {
                if reference.output == "RAILWAY_PUBLIC_DOMAIN"
                    && by_name
                        .get(&reference.target)
                        .is_some_and(|p| front.given(p.public_domain.as_deref()))
                    && !external.contains_key(&reference.target)
                {
                    public_reads.push(format!("{}.{}", service.name, reference.variable));
                }
            }
            service.depends_on = depends_on(service, buckets, by_name);
        }
        if !public_reads.is_empty() {
            self.not_emulated.push(note(
                "public URLs",
                format!(
                    "{} point at local routes: plain http on *.localhost. Browsers, Node and Python reach them. Bun's fetch and curl resolve *.localhost to the container itself, so server code should call RAILWAY_PRIVATE_DOMAIN, as it should on Railway",
                    public_reads.join(", ")
                ),
            ));
        }
    }

    /// What a resolved service's `RAILWAY_*` variables say of how it runs: its user, Dockerfile, healthcheck
    /// timeout, shared memory; and what its commands say.
    fn follow_variables(&mut self, service: &mut LocalService, set: SetOnService) {
        let name = service.name.clone();
        let raw = &self.raw;
        match container_user(
            &run_as_variable(raw, service, "RAILWAY_RUN_AS_ROOT"),
            &run_as_variable(raw, service, "RAILWAY_RUN_UID"),
            service.user.as_deref(),
        ) {
            Ok((user, why)) => {
                service.user = user;
                if let Some(why) = why {
                    self.warnings.push(note(&name, why));
                }
            }
            Err(refused) => self.blocked.push(note(&name, refused)),
        }
        let dockerfile = run_as_variable(raw, service, "RAILWAY_DOCKERFILE_PATH");
        if let Some(why) = follow_dockerfile_variable(service, &dockerfile, set) {
            self.warnings.push(note(&name, why));
        }
        let timeout = run_as_variable(raw, service, "RAILWAY_HEALTHCHECK_TIMEOUT_SEC");
        if let Some(why) = follow_healthcheck_timeout_variable(service, &timeout, set) {
            self.warnings.push(note(&name, why));
        }
        if let Some(why) =
            shm_variable_note(&run_as_variable(raw, service, "RAILWAY_SHM_SIZE_BYTES"))
        {
            self.warnings.push(note(&name, why));
        }
        match command_notes(service) {
            Ok(said) => self
                .warnings
                .extend(said.into_iter().map(|s| note(&name, s))),
            Err(refused) => self.blocked.push(note(&name, refused)),
        }
    }

    /// A slice mount that no volume took is said.
    fn unused_mounts(&mut self) {
        let slice = &self.inputs.slice;
        let mut all: IndexMap<String, String> = slice
            .own_mounts
            .iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, v) in slice.mounts.iter().flatten() {
            all.insert(k.clone(), v.clone());
        }
        for (mount, directory) in self.inputs.front.in_order(&all) {
            if !self.mounts_used.contains(mount) {
                self.warnings.push(note(mount, format!("the slice mounts {directory} for \"{mount}\", but no volume or single-volume service has that name")));
            }
        }
    }

    /// The slice: chosen services bring the databases they read, and nothing else. Returns the services kept, the
    /// names left out, the references to them, and the services attached to the environment's real ones.
    fn cut_to_slice(
        &mut self,
        mut services: Vec<LocalService>,
        by_name: &HashMap<String, Peer>,
    ) -> Result<Sliced, String> {
        let slice = &self.inputs.slice;
        let keep = kept(&services, slice, by_name);
        let off: Vec<String> = services
            .iter()
            .filter(|s| !keep.contains(&s.name))
            .map(|s| s.name.clone())
            .collect();
        let attach = slice.attach.clone().unwrap_or_default();
        let attached_here: Vec<String> = attach
            .iter()
            .filter(|n| keep.contains(n))
            .cloned()
            .collect();
        if !attached_here.is_empty() {
            return Err(format!(
                "--attach-private-network names {}, which {} in this slice. A sandbox attaches to the environment's real service only in place of one it leaves out: add --without {}, or drop the option.",
                attached_here.join(", "),
                if attached_here.len() == 1 {
                    "runs"
                } else {
                    "run"
                },
                attached_here.join(",")
            ));
        }
        let mut attached: Vec<Attached> = Vec::new();
        for name in &attach {
            if attached.iter().any(|a| a.name == *name) {
                continue;
            }
            let Some(peer) = by_name.get(name) else {
                return Err(format!(
                    "--attach-private-network names {name}, which this plan does not run (a template source)."
                ));
            };
            attached.push(Attached {
                name: name.clone(),
                host: peer.private_domain.clone(),
            });
        }
        for entry in &attached {
            self.warnings
                .push(note(&entry.name, attached_message(&entry.name)));
        }
        let mut off_refs: Vec<OffReference> = Vec::new();
        if !off.is_empty() {
            let off_keys: HashSet<String> = services
                .iter()
                .filter(|s| off.contains(&s.name))
                .map(|s| s.key.clone())
                .collect();
            services.retain(|s| keep.contains(&s.name));
            for service in &mut services {
                service.depends_on.retain(|k| !off_keys.contains(k));
                // A reference to a service that is off fails closed: said per target.
                let mut dead: IndexMap<String, Vec<String>> = IndexMap::new();
                for reference in &service.refs {
                    if keep.contains(&reference.target) || !by_name.contains_key(&reference.target)
                    {
                        continue;
                    }
                    let mut variables = dead.get(&reference.target).cloned().unwrap_or_default();
                    if !variables.contains(&reference.variable) {
                        variables.push(reference.variable.clone());
                    }
                    dead.insert(reference.target.clone(), variables);
                }
                for (target, variables) in dead.iter() {
                    let peer = &by_name[target];
                    let real = attached.iter().any(|a| a.name == *target);
                    off_refs.push(OffReference {
                        service: service.name.clone(),
                        target: target.to_string(),
                        variables: variables.clone(),
                        host: peer.private_domain.clone(),
                        port: peer.port,
                        attached: real.then_some(true),
                    });
                    if !real {
                        self.warnings.push(note(
                            &service.name,
                            off_reference_message(&service.name, target, variables),
                        ));
                    }
                }
            }
        }
        Ok(Sliced {
            services,
            off,
            off_refs,
            attached,
        })
    }

    /// The plan: the services with their volumes, routes and the canvas, and every note said on the way.
    fn finish(
        self,
        sliced: Sliced,
        buckets: Vec<LocalBucket>,
        storage: Option<Storage>,
    ) -> LocalPlan {
        let Sliced {
            services,
            off,
            off_refs,
            attached,
        } = sliced;
        let front = self.inputs.front;
        let router_port = self.inputs.router_port;
        let Domains {
            base_domain,
            port_suffix,
            external,
            external_port,
        } = &self.domains;
        let mut volumes: Vec<String> = services
            .iter()
            .flat_map(|s| {
                s.volumes
                    .iter()
                    .filter(|v| !front.given(v.host_path.as_deref()))
                    .map(|v| v.volume.clone())
            })
            .collect();
        // Volume names are slugs (ASCII), so byte order is JavaScript's UTF-16 order.
        volumes.sort();
        volumes.dedup();
        let route =
            |domain: String, upstream: &str, port: u16, external: bool, listen: u16| Route {
                host: PORT_TAIL.replace(&domain, "").into_owned(),
                domain,
                upstream: upstream.to_string(),
                port,
                external,
                listen,
            };
        let mut routes: Vec<Route> = services
            .iter()
            .filter_map(|s| {
                let domain = s.public_domain.clone().filter(|d| front.given(Some(d)))?;
                Some(route(
                    domain,
                    &s.key,
                    s.port?,
                    front.given(external.get(&s.name).map(String::as_str)),
                    external_port.get(&s.name).copied().unwrap_or(router_port),
                ))
            })
            .collect();
        if let Some(storage) = &storage {
            let domain = storage
                .host_endpoint
                .strip_prefix("http://")
                .unwrap_or(&storage.host_endpoint);
            routes.push(route(
                domain.to_string(),
                STORAGE_KEY,
                STORAGE_PORT,
                false,
                router_port,
            ));
        }
        let canvas = external.get("canvas").filter(|c| front.given(Some(c)));
        let mut canvas_sites = vec![CanvasSite {
            host: base_domain.clone(),
            listen: router_port,
            external: false,
        }];
        if let Some(canvas) = canvas {
            canvas_sites.push(CanvasSite {
                host: canvas.clone(),
                listen: external_port.get("canvas").copied().unwrap_or(router_port),
                external: true,
            });
        }
        let canvas_url = match canvas {
            Some(canvas) => format!("https://{canvas}"),
            None => format!("http://{base_domain}{port_suffix}"),
        };
        let blocked: Vec<Note> = self
            .blocked
            .into_iter()
            .filter(|n| services.iter().any(|s| s.name == n.subject))
            .collect();
        let mut warnings = blocked.clone();
        warnings.extend(self.warnings);
        LocalPlan {
            project: self.project.name.clone(),
            slug: self.slug,
            root: self.inputs.root.clone(),
            environment: self.inputs.environment.clone(),
            router: Router {
                key: ROUTER_KEY.into(),
                port: router_port,
                routes,
                canvas_url,
                canvas_sites,
                frame_origins: None,
            },
            services,
            buckets,
            storage,
            volumes,
            off,
            off_refs,
            attached,
            not_emulated: dedupe(self.not_emulated),
            warnings: dedupe(warnings),
            blocked: (!blocked.is_empty()).then_some(blocked),
        }
    }
}

/// What a service waits for before it starts: the databases and the storage it reads, not its peers.
fn depends_on(
    service: &LocalService,
    buckets: &[LocalBucket],
    by_name: &HashMap<String, Peer>,
) -> Vec<String> {
    let mut deps: Vec<String> = Vec::new();
    for reference in &service.refs {
        if let Some(target) = by_name
            .get(&reference.target)
            .filter(|p| p.kind == ServiceKind::Database)
            && !deps.contains(&target.key)
        {
            deps.push(target.key.clone());
        }
        if buckets.iter().any(|b| b.name == reference.target)
            && !deps.iter().any(|d| d == STORAGE_KEY)
        {
            deps.push(STORAGE_KEY.into());
        }
    }
    deps
}

/// The services the slice keeps, by name: `only` (and the databases they read, transitively), less `without`.
fn kept(services: &[LocalService], slice: &Slice, by_name: &HashMap<String, Peer>) -> Vec<String> {
    let mut keep: Vec<String> = Vec::new();
    let chosen = slice.only.as_ref().filter(|o| !o.is_empty());
    for name in chosen
        .cloned()
        .unwrap_or_else(|| services.iter().map(|s| s.name.clone()).collect())
    {
        if !keep.contains(&name) {
            keep.push(name);
        }
    }
    if chosen.is_some() {
        let mut grew = true;
        while grew {
            grew = false;
            for service in services {
                if !keep.contains(&service.name) {
                    continue;
                }
                for reference in &service.refs {
                    if by_name
                        .get(&reference.target)
                        .is_some_and(|p| p.kind == ServiceKind::Database)
                        && !keep.contains(&reference.target)
                    {
                        keep.push(reference.target.clone());
                        grew = true;
                    }
                }
            }
        }
    }
    let without = slice.without.clone().unwrap_or_default();
    keep.retain(|n| !without.contains(n));
    keep
}
