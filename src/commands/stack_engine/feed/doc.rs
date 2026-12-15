//! The state document's shape: what `publish` describes from the plan, what the refresher adds of what runs, and the
//! public copy anyone may read. the server, the dashboard panel and the MCP app read these by key: a field's name and
//! value are the contract, its place in the object is not.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::changes::Work;
use super::{Build, FrontPage, Machine, Timing};

/// The state document (`router/full/state.json`, and the record's `doc`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateDoc {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub overall: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice: Option<DocSlice>,
    #[serde(default)]
    pub services: Vec<ServiceRow>,
    #[serde(default)]
    pub buckets: Vec<Bucket>,
    #[serde(default)]
    pub canvas_url: String,
    #[serde(default)]
    pub warnings: Vec<Warning>,
    /// The last check's results: the caller's own words, passed through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Value>,
    /// What another program wrote beside the project (the template the machine began from, how it started, what it
    /// is a clone of), passed through as said there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "clone")]
    pub clone_of: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related: Option<Vec<RelatedRow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unhealthy: Option<Outages>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered: Option<Outages>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<Outages>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<ChangesSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<Machine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<Unread>,
    /// What a newer engine wrote that this one does not know: kept in the full document (blanked like the rest),
    /// never public.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Which services this slice runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocSlice {
    #[serde(default)]
    pub running: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub off: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without: Option<Vec<String>>,
}

/// One service as the document says it: what the plan describes, and what runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRow {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default)]
    pub source: String,
    /// How an edit reaches the service, as the plan says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub replicas: Replicas,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default)]
    pub volumes: Vec<Volume>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub refs: Vec<Ref>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<Build>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<Timing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<FrontPage>,
    /// What a newer engine wrote of the service that this one does not know: kept in the full document, never
    /// public.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// How many of a service's replicas are wanted, declared, running and healthy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Replicas {
    #[serde(default)]
    pub wanted: u64,
    /// As the Railway file declares it (a number, as written there).
    #[serde(default)]
    pub declared: Value,
    #[serde(default)]
    pub running: u64,
    #[serde(default)]
    pub healthy: u64,
}

/// A variable of one service that names another's output.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ref {
    #[serde(default)]
    pub variable: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub output: String,
}

/// A volume mounted into a service.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mount_path: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// A bucket of the plan's object store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub state: String,
}

/// A note of the plan for one subject.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Warning {
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub message: String,
}

/// A clone of this workspace as the clones record says it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedRow {
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub parent_label: String,
    #[serde(default)]
    pub at: String,
}

/// Services gone bad, back, or held still, by service name.
pub type Outages = std::collections::BTreeMap<String, Outage>;

/// One service's outage (or pause): since when, until when, how long, why, and, while it lasts, its last lines and
/// the generation it was said of.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Outage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<Value>,
    #[serde(default)]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// The state feed's `changes` block: what the full changes document adds up to, with its `work` counts and no path.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangesSummary {
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
}

/// Docker's list of the containers could not be read for a while: since when, and why that matters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Unread {
    #[serde(default)]
    pub since: String,
    #[serde(default)]
    pub why: String,
}

/// The public copy (`router/site/_railway/state.json`): only what its readers read, free text masked.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicDoc {
    pub version: u64,
    pub kind: String,
    pub updated_at: String,
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub slug: String,
    pub environment: String,
    pub phase: String,
    pub overall: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slice: Option<DocSlice>,
    pub services: Vec<ServiceRow>,
    pub buckets: Vec<Bucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<ChangesSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related: Option<Vec<RelatedRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "clone")]
    pub clone_of: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unhealthy: Option<Outages>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered: Option<Outages>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<Outages>,
    pub redacted: bool,
}

/// `value`'s fields named in `keys`, in the order of `keys`; anything that is not an object stays as it is.
pub(super) fn only_keys(value: &Value, keys: &[&str]) -> Value {
    match value.as_object() {
        Some(o) => Value::Object(
            keys.iter()
                .filter_map(|k| Some((k.to_string(), o.get(*k)?.clone())))
                .collect::<Map<String, Value>>(),
        ),
        None => value.clone(),
    }
}
