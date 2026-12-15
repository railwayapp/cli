//! The project the planner plans: its services, databases and buckets with what each says about its source, build,
//! deployment, networking, volumes and variables. Two front ends build it: a machine start document
//! (`snapshot::to_project`) and the workspace's Railway file (`planlocal::project_of`). The planner
//! (`plan::local::plan_local`) reads nothing else of either.

use indexmap::IndexMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResourceType {
    #[default]
    Service,
    Database,
    Bucket,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Source {
    /// "image", "github", "empty" or "template".
    pub kind: String,
    pub image: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub root_directory: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BuildConfig {
    pub builder: Option<String>,
    pub build_command: Option<String>,
    pub dockerfile_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Deploy {
    pub start_command: Option<String>,
    pub pre_deploy: Option<Vec<String>>,
    pub healthcheck_path: Option<String>,
    pub healthcheck_timeout: Option<u64>,
    pub restart_policy_type: Option<String>,
    pub restart_policy_max_retries: Option<u64>,
    pub cron_schedule: Option<String>,
    /// Region -> its `numReplicas`.
    pub multi_region: Option<Vec<(String, Option<u64>)>>,
    pub num_replicas: Option<u64>,
    pub sleep_application: bool,
}

impl Deploy {
    pub fn is_empty(&self) -> bool {
        *self == Deploy::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Networking {
    /// Domain -> the port it routes to. A port that is said but is no port reads as `u64::MAX` (no port).
    pub service_domains: Vec<(String, Option<u64>)>,
    pub custom_domains: Vec<(String, Option<u64>)>,
    /// The internal ports a TCP proxy reaches, as written.
    pub tcp_proxies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VariableValue {
    /// A sealed variable: its value never leaves Railway.
    Preserve,
    Literal {
        /// The value as written; `default_value` stands in when there is none.
        value: Option<String>,
        default_value: Option<String>,
        /// The value is the environment's own (not the file's).
        environment: bool,
        /// A generator such as `secret(32)`: the value is generated once, here.
        generator: Option<String>,
        secret: bool,
    },
    /// `${{target.output}}` of another resource, named by its address; `target` is its name, None when the project
    /// has no resource at that address.
    Reference {
        address: String,
        target: Option<String>,
        output: String,
    },
    /// `${{shared.name}}`.
    SharedReference { name: String },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resource {
    pub address: String,
    pub kind_of: ResourceType,
    pub name: String,
    /// "database", "function", "image", "github", "empty" or "template".
    pub kind: Option<String>,
    pub engine: Option<String>,
    pub image: Option<String>,
    pub source: Option<Source>,
    pub build: Option<BuildConfig>,
    pub deploy: Option<Deploy>,
    pub networking: Networking,
    pub variables: IndexMap<String, VariableValue>,
    /// Volume name -> mount path.
    pub volume_mounts: IndexMap<String, String>,
    /// Volumes attached by their own resource: (volume name, mount path), in order, each mounted as given.
    pub volume_attachments: Vec<(String, String)>,
    /// Where a database keeps its data when nothing mounts a volume for it.
    pub default_mount_path: Option<String>,
    /// Platform features that have no local equivalent (said, then ignored).
    pub cdn: bool,
    pub tracing: bool,
    /// The image follows its registry's new tags.
    pub image_auto_updates: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Project {
    pub name: String,
    pub resources: Vec<Resource>,
    pub shared_variables: IndexMap<String, VariableValue>,
}
