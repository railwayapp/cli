//! The daemon's JSON shapes, on the wire and on disk:
//! - the workspace server's: `Where`, `LockState`, `DataIs`, `Manifest`, `RunRequest`,
//!   `VerifiedRecord`, `CheckAnswer`, `Take`, the route bodies.
//! - edits: `EditOperation`, `RefusalReason`, `EditResult`, `Near`, `ReadFile`.
//! - the plan: `LocalPlan`, `LocalService`, `VarEntry`, `Origin`, `BuildSpec`, `DevSpec`,
//!   `ServiceMode`, `Route`, `OffReference`, `Note`, `LocalBucket`, `Slice`.
//! - the applied plan: `PlanOptions`, `AppliedPlan`, `PlanInUse`.
//! - the state feed: `FeedDocument`, `FeedService` and parts, `ChangesDocument`.
//! - checks: `CheckResult["group"]`.
//! - the engine's own record: `ServerRecord`, the daemon lock, `/identity`.
//!
//! Routes: none. Every route's request and reply is built from these.
//!
//! Rules: optional fields are omitted, never `null` (`skip_serializing_none` on every
//! struct); enums are fixed strings; field names are camelCase. Unknown fields are ignored
//! on input.
//!
//! A change here is a change to the wire contract: it needs a fixture of the JSON.
//!
//! Acceptance: the round-trip tests at the bottom (fixtures in `fixtures/`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------------------
// Where, lock, data
// ---------------------------------------------------------------------------------------

/// What the daemon will do for a request (`LockState`, contract §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockState {
    Preparing,
    Failed,
    Open,
    Sealing,
    Sealed,
    Closing,
}

impl LockState {
    /// Every route below the guard answers 503 in these states.
    pub fn refuses(self) -> bool {
        matches!(self, LockState::Preparing | LockState::Failed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LockState::Preparing => "preparing",
            LockState::Failed => "failed",
            LockState::Open => "open",
            LockState::Sealing => "sealing",
            LockState::Sealed => "sealed",
            LockState::Closing => "closing",
        }
    }
}

/// What a clone's data is (`DataIs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DataIs {
    Same,
    Copy,
    Fresh,
    Unknown,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRef {
    pub id: String,
    pub name: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhereFailed {
    pub generation: u64,
    pub service: Option<String>,
    /// `"sync"` or `"build"` (lifecycle/generation.rs `Failure.how`). Absent when not known.
    #[serde(default)]
    pub how: Option<String>,
}

/// In every reply that says where it is from (`Where`).
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Where {
    pub machine: Option<MachineRef>,
    #[serde(rename = "clone")]
    pub clone_label: Option<String>,
    /// `"HEAD"` when detached, `""` when there is no repository.
    pub branch: String,
    pub generation: u64,
    pub applied: u64,
    pub failed: Option<WhereFailed>,
    /// Only ever `false`: present while the counted session is not running.
    pub session: Option<bool>,
}

// ---------------------------------------------------------------------------------------
// On-disk records
// ---------------------------------------------------------------------------------------

/// `W/replies/<key>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeptReply {
    pub status: u16,
    pub reply: Value,
}

/// `POST /identity`'s reply. No `where`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub pid: u32,
    pub stamp: String,
    /// The engine's `--machine-id`, or `""` when it was started without one.
    pub machine_id: String,
    pub started_at: String,
}

/// `S/engine.json`: the engine serving this workspace, written
/// by it at its start and read by the next engine, the relay and the CLI to find it.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerRecord {
    pub pid: i64,
    pub socket: String,
    pub stamp: String,
    pub started_at: String,
    pub args: Vec<String>,
    pub instance: String,
    /// `"workspace"`.
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub machine_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DataBy {
    Caller,
    Disk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSaid {
    pub is: DataIs,
    pub by: DataBy,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFailed {
    pub n: u32,
    pub what: String,
    pub reason: String,
}

/// `W/manifest.json`: the copy detector (`Manifest`).
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub machine_id: Option<String>,
    pub data: Option<DataSaid>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub generation: Option<u64>,
    pub sealed_at: Option<String>,
    pub preparing: Option<bool>,
    pub failed: Option<StepFailed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckGroup {
    Reference,
    Route,
    Health,
    Isolation,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRow {
    pub group: CheckGroup,
    pub ok: bool,
    pub subject: String,
    pub what: String,
    pub target: String,
    pub detail: String,
    pub ms: Option<u64>,
}

/// `CheckAnswer`.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckAnswer {
    pub passed: u32,
    pub failed: u32,
    pub failures: Option<Vec<String>>,
    pub results: Option<Vec<CheckRow>>,
    pub production: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedProduction {
    pub containers: Vec<String>,
    pub stores: BTreeMap<String, String>,
}

/// `W/verified.json`: the last check's answer, pass or fail (`VerifiedRecord`, §2.11).
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedRecord {
    #[serde(rename = "machineId")]
    pub machine_id: Option<String>,
    pub generation: u64,
    pub head: String,
    pub tree: String,
    pub clean: bool,
    pub uncommitted: Vec<String>,
    pub at: String,
    pub check: Option<CheckAnswer>,
    pub containers: Option<Vec<String>>,
    pub images: Option<BTreeMap<String, String>>,
    pub production: Option<VerifiedProduction>,
    /// Only ever `true`.
    pub failed: Option<bool>,
    pub failures: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------------------
// The plan in force
// ---------------------------------------------------------------------------------------

/// `Slice`.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Slice {
    pub only: Option<Vec<String>>,
    pub without: Option<Vec<String>>,
    pub images: Option<BTreeMap<String, String>>,
    pub mounts: Option<BTreeMap<String, String>>,
    pub own_mounts: Option<BTreeMap<String, String>>,
    pub tree: Option<Vec<String>>,
    pub attach: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Truth {
    Environment,
    File,
}

/// `PlanOptions`: the keys of `Options` an `up` hands over. Only keys that are defined
/// are carried, so `environment` and `maxReplicas` are optional here.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanOptions {
    pub file: Option<String>,
    pub environment: Option<String>,
    pub max_replicas: Option<u32>,
    pub public_domains: Option<BTreeMap<String, String>>,
    /// addresses not yet any service's, "host@port" in order (planlocal.rs `bind_spares`).
    pub spare_domains: Option<Vec<String>>,
    pub slice: Option<Slice>,
    pub tree_dirs: Option<BTreeMap<String, String>>,
    pub from_environment: Option<String>,
    pub truth: Option<Truth>,
    pub start_timeout: Option<u64>,
    pub frame_origins: Option<Vec<String>>,
}

/// `S/applied-up.json` (`AppliedPlan`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedUp {
    pub at: String,
    pub options: PlanOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanHow {
    Start,
    Up,
}

/// `PlanInUse`: what `/state.plan` and `/plan` say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanInUse {
    pub applied_at: String,
    pub adopted_at: String,
    pub how: PlanHow,
    pub options: PlanOptions,
}

// ---------------------------------------------------------------------------------------
// The plan (`LocalPlan`)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Railway,
    Database,
    Bucket,
    Config,
    Generated,
    Override,
    Environment,
    Missing,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VarEntry {
    pub value: String,
    pub origin: Origin,
    pub detail: Option<String>,
    pub masked: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Builder {
    Railpack,
    Dockerfile,
}

impl Builder {
    /// Its name as the plan's JSON writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Builder::Railpack => "railpack",
            Builder::Dockerfile => "dockerfile",
        }
    }
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildClone {
    pub repo: String,
    pub branch: Option<String>,
    pub directory: String,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSpec {
    pub context: String,
    pub builder: Builder,
    pub dockerfile: Option<String>,
    pub build_command: Option<String>,
    pub start_command: Option<String>,
    pub tag: String,
    pub clone: Option<BuildClone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    Database,
    Code,
    Image,
    Function,
}

impl ServiceKind {
    /// Its name as the plan's JSON writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceKind::Database => "database",
            ServiceKind::Code => "code",
            ServiceKind::Image => "image",
            ServiceKind::Function => "function",
        }
    }
}

/// A test reads a kind by its name, as the plan's JSON writes it.
#[cfg(test)]
impl PartialEq<&str> for ServiceKind {
    fn eq(&self, name: &&str) -> bool {
        self.as_str() == *name
    }
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Healthcheck {
    pub test: String,
    pub timeout_sec: u64,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpProxy {
    pub internal: u16,
    pub host: u16,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceVolume {
    pub volume: String,
    pub mount_path: String,
    pub host_path: Option<String>,
    /// Only ever `true`.
    pub own: Option<bool>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployedImage {
    pub image: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub digest: Option<String>,
    pub deployment_id: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fallback {
    pub build: BuildSpec,
    pub image: String,
    pub start: Option<String>,
    pub pre_deploy: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VarRef {
    pub variable: String,
    pub target: String,
    pub output: String,
}

/// Which image a plan is decided for: dev mode (an edit reaches a service without a build where it can), or the
/// production image of the generation (a check, a clone or a save runs on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMode {
    Dev,
    Production,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reload {
    Watches,
    OnRequest,
    None,
}

/// `DevSpec`.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevSpec {
    pub command: Option<String>,
    pub reload: Reload,
    pub mount: String,
    pub keep: Vec<String>,
    pub install: Option<String>,
}

/// What a service is running, in the words `/state` and the feed use (`ServiceMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceMode {
    #[serde(rename = "dev server")]
    DevServer,
    #[serde(rename = "restarts on edit")]
    RestartsOnEdit,
    #[serde(rename = "production image")]
    ProductionImage,
    #[serde(rename = "runs on schedule")]
    RunsOnSchedule,
}

/// `LocalService`. `devFound` is kept as JSON.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalService {
    pub key: String,
    pub name: String,
    pub address: String,
    pub kind: ServiceKind,
    pub engine: Option<String>,
    pub image: String,
    pub build: Option<BuildSpec>,
    pub start: Option<String>,
    pub pre_deploy: Vec<String>,
    pub cron: Option<String>,
    pub port: Option<u16>,
    pub healthcheck: Option<Healthcheck>,
    pub replicas: u32,
    pub declared_replicas: u32,
    pub restart: String,
    pub user: Option<String>,
    pub env: BTreeMap<String, VarEntry>,
    pub private_domain: String,
    pub public_domain: Option<String>,
    pub public_url: Option<String>,
    pub tcp: Vec<TcpProxy>,
    pub volumes: Vec<ServiceVolume>,
    pub prebuilt: Option<bool>,
    pub deployed: Option<DeployedImage>,
    pub fallback: Option<Fallback>,
    pub tree: Option<bool>,
    pub depends_on: Vec<String>,
    pub refs: Vec<VarRef>,
    pub dev: Option<DevSpec>,
    pub mode: Option<ServiceMode>,
    pub mode_chosen: Option<String>,
    pub dev_found: Option<Value>,
}

impl LocalService {
    /// Whether an exit 0 is its work done, not a failure: every policy but always. Production's default (ON_FAILURE,
    /// podman `on-failure`) and NEVER (`no`) leave an exit 0 alone and call the deployment a success; ALWAYS restarts it.
    pub fn exit_0_is_done(&self) -> bool {
        self.restart != "always"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBucket {
    pub name: String,
    pub bucket: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Storage {
    pub key: String,
    pub port: u16,
    pub access_key: String,
    pub secret_key: String,
    pub endpoint: String,
    pub host_endpoint: String,
}

/// `Route`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub domain: String,
    pub host: String,
    pub upstream: String,
    pub port: u16,
    pub external: bool,
    pub listen: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasSite {
    pub host: String,
    pub listen: u16,
    pub external: bool,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Router {
    pub key: String,
    pub port: u16,
    pub routes: Vec<Route>,
    pub canvas_url: String,
    pub canvas_sites: Vec<CanvasSite>,
    pub frame_origins: Option<Vec<String>>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffReference {
    pub service: String,
    pub target: String,
    pub variables: Vec<String>,
    pub host: String,
    pub port: Option<u16>,
    pub attached: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attached {
    pub name: String,
    pub host: String,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub subject: String,
    pub message: String,
    pub preserve: Option<String>,
}

/// `LocalPlan`: the plan `/plan/up` takes and the daemon classifies edits against.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPlan {
    pub project: String,
    pub slug: String,
    pub root: String,
    pub environment: String,
    pub services: Vec<LocalService>,
    pub buckets: Vec<LocalBucket>,
    pub storage: Option<Storage>,
    pub router: Router,
    pub volumes: Vec<String>,
    pub off: Vec<String>,
    pub off_refs: Vec<OffReference>,
    pub attached: Vec<Attached>,
    pub not_emulated: Vec<Note>,
    pub warnings: Vec<Note>,
    pub blocked: Option<Vec<Note>>,
}

// ---------------------------------------------------------------------------------------
// Files: read, edit, list, search
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefusalReason {
    Stale,
    NoMatch,
    ManyMatches,
    Missing,
    Exists,
    Outside,
    Binary,
    TooLarge,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstDifferentLine {
    pub line: u32,
    pub has: String,
    pub wanted: String,
}

/// `Near`.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Near {
    pub from: u32,
    pub lines: Vec<String>,
    pub cut: Option<u32>,
    pub whitespace_only: bool,
    pub first_different_line: Option<FirstDifferentLine>,
}

/// `EditResult.refused`. `currentHash` only for `no-match` and `many-matches`; a
/// `stale` refusal never carries it.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub index: u32,
    pub path: String,
    pub reason: RefusalReason,
    pub message: Option<String>,
    pub current_hash: Option<String>,
    pub hash_required: Option<bool>,
    pub matches: Option<u32>,
    pub match_lines: Option<Vec<u32>>,
    pub near: Option<Near>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterRegion {
    pub path: String,
    pub from: u32,
    pub to: u32,
    pub text: String,
    pub cut: Option<u32>,
}

/// `EditResult`. `hashes` values are `null` for a removed path: that is the one place
/// a `null` is written, so it is `Option<String>` inside the map.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditResult {
    pub ok: bool,
    /// In the order the edit touched the paths, as callers read the object's keys.
    pub hashes: Option<indexmap::IndexMap<String, Option<String>>>,
    pub refused: Option<Refusal>,
    pub after: Option<Vec<AfterRegion>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadError {
    Missing,
    Binary,
    TooLarge,
    Outside,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub from: u32,
    pub to: u32,
    pub total: u32,
}

/// `ReadFile`: `hash` is of the WHOLE file, even for a range.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFile {
    // Field order is the wire's key order: `{ path, content, hash, lines }`,
    // `{ path, error, size, hash }`, `{ path, error: "too-large", size, hash, lines }`.
    pub path: String,
    pub content: Option<String>,
    pub error: Option<ReadError>,
    pub size: Option<u64>,
    pub hash: Option<String>,
    pub lines: Option<LineRange>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntry {
    pub path: String,
    /// `"file"`, `"dir"` or `"symlink"`, as `list` writes them.
    #[serde(rename = "type")]
    pub kind: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: String,
    pub line: u32,
    pub text: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

// ---------------------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------------------

/// What a look returns (`lookNamed`, `runLook`).
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LookAnswer {
    pub output: String,
    pub exit_code: Option<i32>,
    pub ms: u64,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------------------
// Route requests (lenient: a field of the wrong type is treated as absent, so handlers
// parse with `lenient` below)
// ---------------------------------------------------------------------------------------

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DevRequest {
    pub service: Option<String>,
    pub command: Option<String>,
    pub forbid: Option<bool>,
    pub clear: Option<bool>,
}

/// Parse a request body leniently: a field of the wrong type is
/// treated as absent, never as a 400. Field by field: a field that fails to parse is
/// dropped and the parse is tried again; a body that is not an object is `{}`.
pub fn lenient<T: serde::de::DeserializeOwned + Default>(body: &Value) -> T {
    let Value::Object(map) = body else {
        return T::default();
    };
    let mut map = map.clone();
    loop {
        match serde_json::from_value::<T>(Value::Object(map.clone())) {
            Ok(parsed) => return parsed,
            Err(_) => {
                // Drop the first field (sorted, not the map's order) that fails on its own; stop if none can be
                // blamed.
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let bad = keys.into_iter().find(|key| {
                    let mut probe = map.clone();
                    probe.remove(*key);
                    serde_json::from_value::<T>(Value::Object(probe)).is_ok()
                });
                match bad.cloned() {
                    Some(key) => {
                        map.remove(&key);
                    }
                    None => return T::default(),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// /state
// ---------------------------------------------------------------------------------------

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopLag {
    pub worst_ms: u64,
    pub worst_while_building_ms: u64,
    pub samples: u64,
    /// Always said (0 before the first snapshot).
    pub snapshot_ms: u64,
    pub blocks: Option<Value>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Builds {
    pub started: u64,
    pub superseded: u64,
    pub unbuilt: u64,
    pub synced: u64,
    pub building: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoldCounts {
    pub passed: u64,
    pub held: u64,
    pub refused: u64,
    pub stale: u64,
    pub public: u64,
    pub reloaded: u64,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyStep {
    pub n: u32,
    pub what: String,
    pub reason: Option<String>,
    pub damaged: Option<bool>,
    /// when the step in hand began, and, for one waiting on what does not answer, its try and words.
    pub since: Option<String>,
    pub tries: Option<u32>,
    pub said: Option<String>,
}

/// One service's mode in `/state.modes`.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeRow {
    pub key: Option<String>,
    pub mode: ServiceMode,
    pub chosen: String,
    pub command: Option<String>,
    pub image: Option<String>,
    pub reload_seen_at: Option<String>,
    pub failed: Option<Value>,
    pub doing: Option<Value>,
    pub found: Option<Value>,
}

/// The fields `WorkspaceCore.state()` spreads into `/state` and into a 503 of the guard.
/// The always-present fields are typed. Fields the contract only names are JSON until a
/// fixture pins them (README §7).
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateFields {
    pub lock: LockState,
    pub data: Option<DataSaid>,
    pub down: Option<bool>,
    pub services_stopped: Option<Value>,
    pub awaiting_up: Option<Value>,
    pub bring_up_failed: Option<Value>,
    pub not_ready: Option<Value>,
    pub frozen: Option<Value>,
    pub seal_holders: Option<Value>,
    pub seal_lapsed: Option<Value>,
    pub seal_fell_back: Option<Value>,
    pub not_started: Option<Value>,
    /// `stateRestarts`: by service, `{ restarts, limit, gaveUp, why, at }` (docker.rs `RestartsSaid`).
    pub restarts: Option<Value>,
    pub manifest_unnamed: Option<Value>,
    pub check_record_lost: Option<Value>,
    pub guard: Option<Value>,
    pub sealing: Option<Value>,
    pub start_failed: Option<Value>,
    pub services: Option<BTreeMap<String, u64>>,
    pub addresses: Option<Value>,
    pub hold: Option<Value>,
    pub interrupted: Option<String>,
    pub carried: Option<Value>,
    #[serde(rename = "loop")]
    pub loop_: LoopLag,
    pub alive: Option<Value>,
    pub clients: u32,
    pub session_asks: Option<Value>,
    pub plan: Option<PlanInUse>,
    pub modes: Option<BTreeMap<String, ModeRow>>,
    pub last_live: Option<Value>,
    pub production: Option<Value>,
    pub builds: Builds,
    pub machine: Option<Value>,
    pub orphaned_turns: Option<Value>,
    pub home_fit: Option<Value>,
    pub holds: HoldCounts,
    pub router: Option<Value>,
    pub step: Option<ReadyStep>,
    pub manifest: Manifest,
    pub snapshot_failed: Option<Value>,
    pub verified: Option<Value>,
    pub last_check_failed: Option<Value>,
    pub verified_in_source: Option<Value>,
    pub teardown: Option<Value>,
    pub head_moved: Option<Value>,
    pub changed_while_sealed: Option<Vec<String>>,
    pub health: Option<Value>,
    /// Any field the lifecycle publishes that this type does not name, carried through as it is (a
    /// field the type did not declare was dropped without a word, which is how `/state.restarts` was lost).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl StateFields {
    /// The least a state can say: the always-present fields, nothing else.
    pub fn minimal(lock: LockState, manifest: Manifest) -> Self {
        Self {
            lock,
            data: None,
            down: None,
            services_stopped: None,
            awaiting_up: None,
            bring_up_failed: None,
            not_ready: None,
            frozen: None,
            seal_holders: None,
            seal_lapsed: None,
            seal_fell_back: None,
            not_started: None,
            restarts: None,
            manifest_unnamed: None,
            check_record_lost: None,
            guard: None,
            sealing: None,
            start_failed: None,
            services: None,
            addresses: None,
            hold: None,
            interrupted: None,
            carried: None,
            loop_: LoopLag::default(),
            alive: None,
            clients: 0,
            session_asks: None,
            plan: None,
            modes: None,
            last_live: None,
            production: None,
            builds: Builds::default(),
            machine: None,
            orphaned_turns: None,
            home_fit: None,
            holds: HoldCounts::default(),
            router: None,
            step: None,
            manifest,
            snapshot_failed: None,
            verified: None,
            last_check_failed: None,
            verified_in_source: None,
            teardown: None,
            head_moved: None,
            changed_while_sealed: None,
            health: None,
            extra: serde_json::Map::new(),
        }
    }
}
