use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Healthcheck {
    /// An HTTP path to probe (e.g. "/health", "/up", "/actuator/health").
    Path(String),
    /// A shell command to execute inside the container (e.g. "pg_isready", "curl -f ...").
    Command(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Discovery {
    pub services: Vec<Service>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monorepo: Option<Monorepo>,
    /// Signals that failed during generation; non-empty means the result may be incomplete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub dir: String,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<Runtime>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_mode: Option<ExecMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,

    /// OCI build stages from the Dockerfile/Containerfile: each stage's name (if any),
    /// detected OS package manager, distro codename, and packages installed via RUN.
    /// Raw names, not normalized. Distinct from `system_deps`, which is inferred from
    /// application dependencies by language signals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oci_stages: Vec<OciStage>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub replicas: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart: Option<Restart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_by: Vec<String>,
}

impl Service {
    /// Primary language (first runtime).
    pub fn language(&self) -> Option<Language> {
        self.runtimes.first().map(|r| r.language)
    }

    /// Primary framework.
    pub fn framework(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.framework.as_deref())
    }

    /// First available start command across runtimes.
    pub fn start(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.start.as_deref())
    }

    /// First available install command across runtimes.
    pub fn install(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.install.as_deref())
    }

    /// First available build command across runtimes.
    pub fn build(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.build.as_deref())
    }

    /// First available dev command across runtimes.
    pub fn dev(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.dev.as_deref())
    }

    /// First deploy-profile start command across runtimes. A runtime with a
    /// deploy profile is authoritative for itself (profile absent → that
    /// runtime falls back to its dev start), so partially-ported providers
    /// degrade gracefully.
    pub fn deploy_start(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| match &r.deploy {
            Some(d) => d.start.as_deref(),
            None => r.start.as_deref(),
        })
    }

    /// Deploy-profile build commands of the first runtime that has any.
    /// Same per-runtime fallback semantics as [`Self::deploy_start`].
    pub fn deploy_build(&self) -> Vec<String> {
        self.runtimes
            .iter()
            .find_map(|r| match &r.deploy {
                Some(d) if !d.build.is_empty() => Some(d.build.clone()),
                Some(_) => None,
                None => r.build.clone().map(|b| vec![b]),
            })
            .unwrap_or_default()
    }

    /// Primary output directory.
    pub fn output_dir(&self) -> Option<&str> {
        self.runtimes.iter().find_map(|r| r.output_dir.as_deref())
    }

    /// Layer DirContexts onto this service, converting each to a Runtime.
    /// Service's existing runtimes win per language group.
    pub fn layer_contexts(&mut self, contexts: &[DirContext]) {
        for ctx in contexts {
            if let Some(rt) = Runtime::from_context(ctx) {
                if let Some(existing) = self
                    .runtimes
                    .iter_mut()
                    .find(|r| r.language.same_group(rt.language))
                {
                    existing.fill_from(&rt);
                } else {
                    self.runtimes.push(rt);
                }
            } else if !ctx.commands.is_empty()
                || ctx.framework.is_some()
                || ctx.output_dir.is_some()
            {
                // Language-less context with no inferrable language:
                // best-effort apply to first existing runtime.
                if let Some(first) = self.runtimes.first_mut() {
                    if first.install.is_none() {
                        first.install.clone_from(&ctx.commands.install);
                    }
                    if first.build.is_none() {
                        first.build.clone_from(&ctx.commands.build);
                    }
                    if first.start.is_none() {
                        first.start.clone_from(&ctx.commands.start);
                    }
                    if first.dev.is_none() {
                        first.dev.clone_from(&ctx.commands.dev);
                    }
                    if first.framework.is_none() {
                        first.framework.clone_from(&ctx.framework);
                    }
                    if first.output_dir.is_none() {
                        first.output_dir.clone_from(&ctx.output_dir);
                    }
                }
            }
            if self.healthcheck.is_none() {
                self.healthcheck.clone_from(&ctx.healthcheck);
            }
            merge_env_vars(&mut self.env, &ctx.env);
            merge_string_vecs(&mut self.system_deps, &ctx.system_deps);
        }
    }

    /// Sort runtimes: non-JS/TS backends first, JS/TS last.
    pub fn sort_runtimes(&mut self) {
        self.runtimes
            .sort_by_key(|r| if r.language.is_js_ts() { 1 } else { 0 });
    }
}

// -- Deploy profile --

/// Railpack-parity deploy commands and provisioning facts for one runtime.
///
/// Computed at detection time by the `deploy` module; never merged
/// field-by-field with the dev commands — a runtime either carries a deploy
/// profile (authoritative, empty vec = "no commands for this phase") or falls
/// back to its dev fields wholesale. The parity harness
/// (tests/railpack_parity) asserts these match `railpack prepare` output
/// exactly per fixture.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployProfile {
    /// Ordered install-phase commands, one shell command per entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install: Vec<String>,
    /// Ordered build-phase commands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// Tool → requested version (railpack-normalized, e.g. "node" → "22").
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, String>,
    /// Install the pinned package manager via the corepack bootstrap instead
    /// of mise (railpack does this when package.json pins `packageManager`).
    #[serde(default)]
    pub corepack: bool,
    /// Build + runtime apt packages, deduped union — the VM is one
    /// environment that both builds and runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apt_packages: Vec<String>,
    /// Runtime env vars (railpack `deploy.variables`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, String>,
    /// PATH entries railpack's plan prepends (path commands / deploy.paths) —
    /// behavioral, not just layer plumbing: e.g. /app/.venv/bin makes pip
    /// install into the venv. Prepended in list order (last ends up first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Execution-only env railpack sets on its install/build steps (tool
    /// behavior: VIRTUAL_ENV, POETRY_VIRTUALENVS_IN_PROJECT, GOPATH…). The VM
    /// is one environment, so these apply box-wide; not part of the
    /// deploy.variables parity surface.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vm_env: BTreeMap<String, String>,
    /// Railpack would serve this app as a static SPA (it uses caddy there;
    /// magicpack serves via SWS — provisioning installs it when set). The
    /// start command carries the SWS invocation.
    #[serde(default)]
    pub spa: bool,
}

impl DeployProfile {
    /// Field-wise merge: self (the earlier signal) wins per field. Composes
    /// partial profiles across signals the way railpack layers overrides —
    /// e.g. the Procfile signal supplies only `start`, the package signal
    /// fills everything else.
    pub fn fill_from(&mut self, other: &DeployProfile) {
        if self.install.is_empty() {
            self.install.clone_from(&other.install);
        }
        if self.build.is_empty() {
            self.build.clone_from(&other.build);
        }
        if self.start.is_none() {
            self.start.clone_from(&other.start);
        }
        for (tool, version) in &other.tools {
            self.tools
                .entry(tool.clone())
                .or_insert_with(|| version.clone());
        }
        self.corepack |= other.corepack;
        for pkg in &other.apt_packages {
            if !self.apt_packages.contains(pkg) {
                self.apt_packages.push(pkg.clone());
            }
        }
        for (k, v) in &other.variables {
            self.variables.entry(k.clone()).or_insert_with(|| v.clone());
        }
        for p in &other.paths {
            if !self.paths.contains(p) {
                self.paths.push(p.clone());
            }
        }
        for (k, v) in &other.vm_env {
            self.vm_env.entry(k.clone()).or_insert_with(|| v.clone());
        }
        self.spa |= other.spa;
    }
}

// -- Runtime --

/// One language runtime within a service.
/// A Rails+React service has two: one for Ruby, one for Node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Runtime {
    pub language: Language,
    /// Tool name for provisioning (e.g. "node", "ruby", "deno", "bun").
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<PackageManagerInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_config: Option<LanguageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
    /// Railpack-parity deploy profile (commands/tools/apt/env). None until the
    /// runtime's provider is ported; consumers fall back to the dev fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployProfile>,
}

impl Runtime {
    /// Convert a DirContext into a Runtime.
    /// Returns None if the context has no language and no recognizable runtime name.
    pub fn from_context(ctx: &DirContext) -> Option<Self> {
        let language = ctx.language.or_else(|| {
            ctx.runtime
                .as_ref()
                .and_then(|ri| language_from_runtime_name(&ri.name))
        })?;
        let (name, version, version_source) = match &ctx.runtime {
            Some(ri) => (ri.name.clone(), ri.version.clone(), ri.source.clone()),
            None => (default_runtime_name(language).into(), None, None),
        };
        Some(Runtime {
            language,
            name,
            version,
            version_source,
            package_manager: ctx.package_manager.clone(),
            framework: ctx.framework.clone(),
            language_config: ctx.language_config.clone(),
            output_dir: ctx.output_dir.clone(),
            install: ctx.commands.install.clone(),
            build: ctx.commands.build.clone(),
            start: ctx.commands.start.clone(),
            dev: ctx.commands.dev.clone(),
            deploy: ctx.deploy.clone(),
        })
    }

    /// Fill None fields from another Runtime. Self wins.
    pub fn fill_from(&mut self, other: &Runtime) {
        if self.version.is_none() {
            self.version.clone_from(&other.version);
        }
        if self.version_source.is_none() {
            self.version_source.clone_from(&other.version_source);
        }
        if self.package_manager.is_none() {
            self.package_manager.clone_from(&other.package_manager);
        }
        if self.framework.is_none() {
            self.framework.clone_from(&other.framework);
        }
        if self.language_config.is_none() {
            self.language_config.clone_from(&other.language_config);
        }
        if self.output_dir.is_none() {
            self.output_dir.clone_from(&other.output_dir);
        }
        if self.install.is_none() {
            self.install.clone_from(&other.install);
        }
        if self.build.is_none() {
            self.build.clone_from(&other.build);
        }
        if self.start.is_none() {
            self.start.clone_from(&other.start);
        }
        if self.dev.is_none() {
            self.dev.clone_from(&other.dev);
        }
        // Field-wise: earlier signal wins per field (Procfile start composes
        // with a package signal's full profile).
        match (&mut self.deploy, &other.deploy) {
            (Some(mine), Some(theirs)) => mine.fill_from(theirs),
            (None, Some(theirs)) => self.deploy = Some(theirs.clone()),
            _ => {}
        }
    }

    /// Convert back to a DirContext (for layering derived services onto explicit ones).
    pub fn to_context(&self, dir: &str) -> DirContext {
        DirContext {
            dir: dir.to_string(),
            language: Some(self.language),
            runtime: Some(RuntimeInfo {
                name: self.name.clone(),
                version: self.version.clone(),
                source: self.version_source.clone(),
            }),
            framework: self.framework.clone(),
            package_manager: self.package_manager.clone(),
            language_config: self.language_config.clone(),
            output_dir: self.output_dir.clone(),
            commands: Commands {
                install: self.install.clone(),
                build: self.build.clone(),
                start: self.start.clone(),
                dev: self.dev.clone(),
            },
            deploy: self.deploy.clone(),
            healthcheck: None,
            env: Vec::new(),
            system_deps: Vec::new(),
        }
    }
}

/// Infer language from a runtime tool name (reverse of `default_runtime_name`).
fn language_from_runtime_name(name: &str) -> Option<Language> {
    match name {
        "node" | "deno" | "bun" => Some(Language::JavaScript),
        "python" | "python3" => Some(Language::Python),
        "go" => Some(Language::Go),
        "rust" | "cargo" => Some(Language::Rust),
        "ruby" => Some(Language::Ruby),
        "php" => Some(Language::Php),
        "java" => Some(Language::Java),
        "elixir" => Some(Language::Elixir),
        "static" => Some(Language::Html),
        _ => None,
    }
}

pub(crate) fn default_runtime_name(language: Language) -> &'static str {
    match language {
        Language::JavaScript | Language::TypeScript => "node",
        Language::Python => "python",
        Language::Go => "go",
        Language::Rust => "rust",
        Language::Ruby => "ruby",
        Language::Php => "php",
        Language::Java => "java",
        Language::Elixir => "elixir",
        Language::Html => "static",
    }
}

// -- RuntimeInfo & PackageManagerInfo --

/// What runtime to install and how to get the right version.
/// Used internally in DirContext; flattened into Runtime for the public API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Which package manager the project uses and its pinned version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageManagerInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Which OS-level package manager the container's base image uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsPackageManager {
    Apt, // debian / ubuntu
    Apk, // alpine
    Yum, // centos / rhel 7
    Dnf, // fedora / amazonlinux / rhel 8+
}

/// One stage from an OCI (Dockerfile/Containerfile) image build.
/// Captures the OS environment and packages installed in that stage.
/// Package names are raw — exactly as written (e.g. `vips-dev` on alpine,
/// `libvips-dev` on debian). The `distro` field gives consumers enough information to
/// handle distro-specific package name differences (e.g. Ubuntu 24.04 Noble's `t64`
/// suffix renaming of some system libraries).
/// See also `system_deps`, which is the inferred counterpart produced by language signals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciStage {
    /// Stage alias from `FROM ... AS name`. `None` for unnamed stages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The detected OS package manager.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manager: Option<OsPackageManager>,
    /// Distro codename or version as detected from the image tag. Raw, not normalized.
    /// Examples: "noble", "bookworm", "3.19" (alpine), "al2023" (amazon linux).
    /// `None` when the tag contains no distro keyword (e.g. `node:22`, `node:lts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro: Option<String>,
    /// Packages explicitly installed via RUN in this stage, raw as written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
}

// -- Language-specific config --

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LanguageConfig {
    Node(NodeConfig),
    Python(PythonConfig),
    Go(GoConfig),
    Rust(RustConfig),
    Ruby(RubyConfig),
    Php(PhpConfig),
    Java(JavaConfig),
    Elixir(ElixirConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub corepack: bool,
    pub has_puppeteer: bool,
    pub has_playwright: bool,
    pub has_prisma: bool,
    pub has_sharp: bool,
    /// Framework builds to static output (Vite SPA, Astro static, CRA, Gatsby, Angular SPA)
    pub is_spa: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PythonConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wsgi_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asgi_app: Option<String>,
    pub has_manage_py: bool,
    /// Detected entry file: main.py, app.py, wsgi.py, asgi.py
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_file: Option<String>,
    /// Celery task queue detected — needs a separate worker process
    pub has_celery: bool,
    /// Django whitenoise detected — app serves its own static files
    pub has_whitenoise: bool,
    /// Build backend from pyproject.toml [build-system] (e.g. "setuptools", "hatchling", "maturin")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_backend: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoConfig {
    pub cgo: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_target: Option<String>,
    pub workspace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_name: Option<String>,
    /// [workspace] section detected in Cargo.toml
    pub workspace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RubyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_pipeline: Option<String>,
    pub needs_node: bool,
    pub has_bootsnap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_server: Option<String>,
    pub has_sidekiq: bool,
    pub has_good_job: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElixirConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub erlang_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub erlang_version_source: Option<String>,
    /// app name from `app: :my_app` in mix.exs — binary name for mix release
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// mix assets.deploy alias detected
    pub has_assets_deploy: bool,
    /// ecto dependency detected — needs mix ecto.migrate
    pub has_ecto: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhpConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JavaConfig {
    pub build_tool_wrapper: bool,
    pub has_flyway: bool,
    pub has_liquibase: bool,
}

// -- Commands --

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Commands {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
}

impl Commands {
    pub fn is_empty(&self) -> bool {
        self.install.is_none() && self.build.is_none() && self.start.is_none() && self.dev.is_none()
    }

    /// Fill None fields from another Commands. Self wins.
    pub fn fill_from(&mut self, other: &Commands) {
        if self.install.is_none() {
            self.install.clone_from(&other.install);
        }
        if self.build.is_none() {
            self.build.clone_from(&other.build);
        }
        if self.start.is_none() {
            self.start.clone_from(&other.start);
        }
        if self.dev.is_none() {
            self.dev.clone_from(&other.dev);
        }
    }
}

// -- EnvVar --

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvVar {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_by: Vec<String>,
}

/// Merge env vars from `other` into `base`.
/// For duplicate keys: base wins for value/default, but detected_by is collected from both.
/// New keys from other are appended.
pub fn merge_env_vars(base: &mut Vec<EnvVar>, other: &[EnvVar]) {
    for var in other {
        if let Some(existing) = base.iter_mut().find(|e| e.key == var.key) {
            // Key already exists — collect provenance
            for d in &var.detected_by {
                if !existing.detected_by.contains(d) {
                    existing.detected_by.push(d.clone());
                }
            }
        } else {
            base.push(var.clone());
        }
    }
}

/// Merge string vecs with dedup. Items from `other` are appended if not already in `base`.
pub fn merge_string_vecs(base: &mut Vec<String>, other: &[String]) {
    for item in other {
        if !base.contains(item) {
            base.push(item.clone());
        }
    }
}

// -- Enums --

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[serde(rename = "javascript")]
    JavaScript,
    #[serde(rename = "typescript")]
    TypeScript,
    Python,
    Go,
    Rust,
    Ruby,
    Php,
    Java,
    Elixir,
    Html,
}

impl Language {
    /// JS and TS are the same language group (both run on Node/Deno/Bun).
    pub fn is_js_ts(self) -> bool {
        matches!(self, Language::JavaScript | Language::TypeScript)
    }

    /// Whether two languages belong to the same runtime group.
    /// JS/TS share a group; everything else is its own group.
    pub fn same_group(self, other: Language) -> bool {
        if self.is_js_ts() && other.is_js_ts() {
            return true;
        }
        self == other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    Private,
    Public,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecMode {
    Daemon,
    Scheduled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
    Never,
    Always,
    OnFailure,
}

// -- Infrastructure types --

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Monorepo {
    #[serde(rename = "type")]
    pub monorepo_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub packages: HashMap<String, MonorepoPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonorepoPackage {
    pub name: String,
    pub dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub mount: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_mb: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resources {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
}

// -- DirContext --

/// Directory-level context emitted by context signals.
/// Describes a directory's language, runtime, framework, commands, and env vars
/// without knowing how many services live there.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirContext {
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<Language>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<PackageManagerInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_config: Option<LanguageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    pub commands: Commands,
    /// Railpack-parity deploy profile from the signal that detected this dir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_deps: Vec<String>,
}

impl DirContext {
    /// Merge another context into self. First non-None wins per field.
    /// Env vars are extended: self's keys take priority.
    pub fn merge(&mut self, other: &DirContext) {
        if self.language.is_none() {
            self.language = other.language;
        }
        if self.runtime.is_none() {
            self.runtime.clone_from(&other.runtime);
        }
        if self.framework.is_none() {
            self.framework.clone_from(&other.framework);
        }
        if self.package_manager.is_none() {
            self.package_manager.clone_from(&other.package_manager);
        }
        if self.language_config.is_none() {
            self.language_config.clone_from(&other.language_config);
        }
        if self.output_dir.is_none() {
            self.output_dir.clone_from(&other.output_dir);
        }
        self.commands.fill_from(&other.commands);
        match (&mut self.deploy, &other.deploy) {
            (Some(mine), Some(theirs)) => mine.fill_from(theirs),
            (None, Some(theirs)) => self.deploy = Some(theirs.clone()),
            _ => {}
        }
        if self.healthcheck.is_none() {
            self.healthcheck.clone_from(&other.healthcheck);
        }
        merge_env_vars(&mut self.env, &other.env);
        merge_string_vecs(&mut self.system_deps, &other.system_deps);
    }
}
