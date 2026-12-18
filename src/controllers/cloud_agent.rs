//! Cloud agent lifecycle, shared by `railway ca` and `railway code`.
//!
//! The launcher grew these operations as flags on a command whose job is
//! something else (`--new` creates, `--rm` destroys). Pulling them here gives
//! the flat `railway ca` verbs one implementation to call, and — more
//! importantly — one place where the local agent pointer is kept honest. A
//! delete that forgets to clear the pointer leaves `railway code` waking a
//! corpse.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};

use crate::client::post_graphql;
use crate::config::Configs;
use crate::gql::{mutations, queries};

/// How long to wait for a created or woken agent to reach RUNNING.
///
/// Matches the launcher's budget: a cold create boots a microVM and publishes
/// routes, a wake restores a checkpoint and is much quicker.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Gap between readiness polls. A fresh boot reaches running in single-digit
/// seconds, and every poll-width of delay is pure wait the user sees — so poll
/// fast while a normal boot is still plausible, then back off for the tail.
const POLL_INTERVAL_FAST: std::time::Duration = std::time::Duration::from_millis(400);
const POLL_FAST_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// An agent's lifecycle state, normalised across the four generated enums that
/// describe the same thing.
///
/// Worth the conversion boilerplate: without it every caller matches on a
/// per-operation enum, and the "is this thing usable" question gets answered
/// slightly differently in each place it is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Sleeping,
    Starting,
    Crashed,
    Failed,
    Deleting,
    /// A state this CLI predates. Treated as terminal — refusing to act on a
    /// state we cannot reason about beats guessing.
    Unknown(String),
}

impl Status {
    /// Lowercase label for tables and messages.
    pub fn label(&self) -> String {
        match self {
            Status::Running => "running".into(),
            Status::Sleeping => "sleeping".into(),
            Status::Starting => "starting".into(),
            Status::Crashed => "crashed".into(),
            Status::Failed => "failed".into(),
            Status::Deleting => "deleting".into(),
            Status::Unknown(s) => s.to_lowercase(),
        }
    }

    /// The observed state permits connecting or waiting for a boot. A false
    /// result says nothing about whether the agent exists or should be replaced.
    pub fn is_live(&self) -> bool {
        matches!(self, Status::Running | Status::Sleeping | Status::Starting)
    }

    /// Read a status label retained by the TUI through the same vocabulary as
    /// the lifecycle commands. Future states remain unknown, not a live state.
    pub fn from_label(label: &str) -> Self {
        match label {
            "running" => Self::Running,
            "sleeping" => Self::Sleeping,
            "starting" => Self::Starting,
            "crashed" => Self::Crashed,
            "failed" => Self::Failed,
            "deleting" => Self::Deleting,
            other => Self::Unknown(other.to_owned()),
        }
    }
}

/// Generate `From` impls for the per-operation status enums, which are
/// structurally identical and separately generated.
macro_rules! status_from {
    ($($path:path),+ $(,)?) => {
        $(
            impl From<$path> for Status {
                fn from(status: $path) -> Self {
                    use $path as S;
                    match status {
                        S::RUNNING => Status::Running,
                        S::SLEEPING => Status::Sleeping,
                        S::STARTING => Status::Starting,
                        S::CRASHED => Status::Crashed,
                        S::FAILED => Status::Failed,
                        S::DELETING => Status::Deleting,
                        S::Other(other) => Status::Unknown(other),
                    }
                }
            }
        )+
    };
}

status_from!(
    queries::cloud_agent::CloudAgentStatus,
    queries::cloud_agents::CloudAgentStatus,
    queries::my_cloud_agents::CloudAgentStatus,
    queries::my_cloud_agent_threads::CloudAgentStatus,
    queries::cloud_agent_threads_in_environment::CloudAgentStatus,
    mutations::cloud_agent_create::CloudAgentStatus,
);

/// One cloud agent, as every `railway ca` verb sees it.
#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub status: Status,
    pub project_id: String,
    pub environment_id: String,
    pub created_at: DateTime<Utc>,
    /// Where the agent's work stands. `None` when the read didn't ask.
    pub work_status: Option<crate::commands::cloud_agent::tui::work_status::WorkStatus>,
    pub archived: bool,
}

/// Read one agent by id, scoped to its environment. `None` means it is gone —
/// deleted, or it belongs to another environment — which is the caller's cue to
/// forget the stored pointer rather than to fail.
pub async fn get(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    id: &str,
) -> Result<Option<Agent>> {
    let res = post_graphql::<queries::CloudAgent, _>(
        client,
        backboard,
        queries::cloud_agent::Variables {
            id: id.to_owned(),
            environment_id: environment_id.to_owned(),
        },
    )
    .await?;
    Ok(res.cloud_agent.map(|a| Agent {
        id: a.id,
        name: a.name,
        status: a.status.into(),
        project_id: a.project_id,
        environment_id: a.environment_id,
        created_at: a.created_at,
        work_status: None,
        archived: false,
    }))
}

/// The agent machine's live preview domain: what it serves on its HTTP port.
/// `None` while the machine sleeps or before it serves anything.
pub async fn preview_domain(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    id: &str,
) -> Result<Option<String>> {
    let res = post_graphql::<queries::CloudAgentPreview, _>(
        client,
        backboard,
        queries::cloud_agent_preview::Variables {
            id: id.to_owned(),
            environment_id: environment_id.to_owned(),
        },
    )
    .await?;
    Ok(res.cloud_agent.and_then(|agent| agent.domain))
}

/// One public domain on an agent's machine.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Domain {
    pub prefix: String,
    pub port: i64,
    pub domain: String,
}

/// Where an agent runs and what it publishes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    /// `None` until the machine is placed, briefly after create.
    pub region: Option<String>,
    pub domains: Vec<Domain>,
}

/// Read an agent's region and public domains. `None` means it is gone.
pub async fn placement(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    id: &str,
) -> Result<Option<Placement>> {
    let res = post_graphql::<queries::CloudAgentPlacement, _>(
        client,
        backboard,
        queries::cloud_agent_placement::Variables {
            id: id.to_owned(),
            environment_id: environment_id.to_owned(),
        },
    )
    .await?;
    Ok(res.cloud_agent.map(|a| Placement {
        region: a.region,
        domains: a
            .domains
            .into_iter()
            .map(|d| Domain {
                prefix: d.prefix,
                port: d.port,
                domain: d.domain,
            })
            .collect(),
    }))
}

/// Every agent the caller owns, across the whole account, in one request.
///
/// This is what makes the flat verbs work without a linked directory: agents
/// are addressed by name, and the name has to be looked up somewhere.
pub async fn list_mine(client: &reqwest::Client, backboard: &str) -> Result<Vec<Agent>> {
    let res = post_graphql::<queries::MyCloudAgents, _>(
        client,
        backboard,
        queries::my_cloud_agents::Variables {},
    )
    .await?;
    Ok(res
        .my_cloud_agents
        .into_iter()
        .map(|a| Agent {
            id: a.id,
            name: a.name,
            status: a.status.into(),
            project_id: a.project_id,
            environment_id: a.environment_id,
            created_at: a.created_at,
            work_status: None,
            archived: false,
        })
        .collect())
}

/// Agents in one environment. `mine` is load-bearing rather than tidiness:
/// agents authorize per environment, so an unfiltered list includes teammates'
/// — and connecting to one would put this user's credentials on a box someone
/// else is working in.
pub async fn list_in_environment(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    mine: bool,
) -> Result<Vec<Agent>> {
    let res = post_graphql::<queries::CloudAgents, _>(
        client,
        backboard,
        queries::cloud_agents::Variables {
            environment_id: environment_id.to_owned(),
            mine: Some(mine),
        },
    )
    .await?;
    Ok(res
        .cloud_agents
        .into_iter()
        .map(|a| Agent {
            id: a.id,
            name: a.name,
            status: a.status.into(),
            project_id: a.project_id,
            environment_id: a.environment_id,
            created_at: a.created_at,
            work_status: None,
            archived: false,
        })
        .collect())
}

/// [`list_mine`], with where each agent's work stands and whether it is
/// archived — for `railway ca list`, which shows both.
pub async fn list_mine_with_work(client: &reqwest::Client, backboard: &str) -> Result<Vec<Agent>> {
    let res = post_graphql::<queries::MyCloudAgentThreads, _>(
        client,
        backboard,
        queries::my_cloud_agent_threads::Variables { archived: None },
    )
    .await?;
    Ok(res
        .my_cloud_agents
        .into_iter()
        .map(|a| Agent {
            id: a.id,
            name: a.name,
            status: a.status.into(),
            project_id: a.project_id,
            environment_id: a.environment_id,
            created_at: a.created_at,
            work_status: Some(
                crate::commands::cloud_agent::tui::work_status::work_status_from!(a.work_status),
            ),
            archived: a.archived_at.is_some(),
        })
        .collect())
}

/// [`list_in_environment`], with work status and archive state.
pub async fn list_in_environment_with_work(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    mine: bool,
) -> Result<Vec<Agent>> {
    let res = post_graphql::<queries::CloudAgentThreadsInEnvironment, _>(
        client,
        backboard,
        queries::cloud_agent_threads_in_environment::Variables {
            environment_id: environment_id.to_owned(),
            mine: Some(mine),
            archived: None,
        },
    )
    .await?;
    Ok(res
        .cloud_agents
        .into_iter()
        .map(|a| Agent {
            id: a.id,
            name: a.name,
            status: a.status.into(),
            project_id: a.project_id,
            environment_id: a.environment_id,
            created_at: a.created_at,
            work_status: Some(
                crate::commands::cloud_agent::tui::work_status::work_status_from!(a.work_status),
            ),
            archived: a.archived_at.is_some(),
        })
        .collect())
}

/// Layer the CLI's default variables under the caller's, for a new agent.
///
/// `SHELL` is a stopgap: the VM's session runner wraps every command in
/// `bash -c`, and bash self-assigns `$SHELL` without exporting it — so the
/// variable reads as set from a shell prompt but is invisible to child
/// processes. Codex desktop's remote bootstrap probes it from a `sh -c`
/// wrapper and refuses to start when it's empty, which a GUI surfaces as a
/// bare "SSH connection failed". A create-time variable lands in the VM's
/// real environment, so it is exported everywhere. Only at create: variables
/// don't reach an agent that already exists. A caller-supplied SHELL wins.
/// Remove once vm-init exports SHELL itself.
pub fn with_default_variables(variables: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let mut map = match variables {
        None => serde_json::Map::new(),
        Some(serde_json::Value::Object(map)) => map,
        // Never produced by our callers (variables come from string maps);
        // reshaping someone else's value is worse than leaving it alone.
        Some(other) => return Some(other),
    };
    map.entry("SHELL")
        .or_insert_with(|| serde_json::Value::String("/bin/bash".to_owned()));
    Some(serde_json::Value::Object(map))
}

/// `cloudAgentCreate` takes checkpoint and code-endpoint input only on
/// Backboard's internal schema.
pub use crate::client::internal_graphql_url as internal_url;

/// Create an agent. The VM only — no harness, no credential, no session.
/// Provisioning belongs to whatever opens a session on it, so an agent created
/// here works with any of them.
pub async fn create(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    name: Option<String>,
    variables: Option<serde_json::Value>,
    options: CreateOptions,
) -> Result<Agent> {
    let res = post_graphql::<mutations::CloudAgentCreate, _>(
        client,
        internal_url(backboard),
        mutations::cloud_agent_create::Variables {
            input: mutations::cloud_agent_create::CloudAgentCreateInput {
                environment_id: environment_id.to_owned(),
                name,
                variables: with_default_variables(variables),
                code_endpoint: options.code_port.map(|port| {
                    mutations::cloud_agent_create::CloudAgentCodeEndpointInput {
                        port: Some(i64::from(port)),
                    }
                }),
                cloud_agent_checkpoint_id: options.checkpoint_id,
                // Backboard picks the bootstrap; the CLI never configures one.
                agent_bootstrap_id: None,
                identity: identity(options.as_railway),
            },
        },
    )
    .await?
    .cloud_agent_create;
    Ok(Agent {
        id: res.id,
        name: res.name,
        status: res.status.into(),
        project_id: res.project_id,
        environment_id: res.environment_id,
        created_at: res.created_at,
        work_status: None,
        archived: false,
    })
}

#[derive(Default)]
pub struct CreateOptions {
    pub code_port: Option<u16>,
    pub checkpoint_id: Option<String>,
    pub as_railway: bool,
}

/// `identity` for a create: RAILWAY when asked, otherwise omitted so the
/// server's default (the caller) applies.
pub fn identity(as_railway: bool) -> Option<mutations::cloud_agent_create::CloudAgentIdentity> {
    as_railway.then_some(mutations::cloud_agent_create::CloudAgentIdentity::RAILWAY)
}

/// Printed once an agent created with `--as-railway` exists.
pub const AS_RAILWAY_NOTE: &str =
    "Runs as Railway: no tokens of yours, and everyone in this project can open it";

pub fn parse_code_port(value: &str) -> std::result::Result<u16, String> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port >= 1024 && ![8080, 8790].contains(port))
        .ok_or_else(|| "Code port must be 1024-65535, excluding 8080 and 8790".into())
}

pub async fn wake(client: &reqwest::Client, backboard: &str, id: &str) -> Result<()> {
    post_graphql::<mutations::CloudAgentWake, _>(
        client,
        backboard,
        mutations::cloud_agent_wake::Variables { id: id.to_owned() },
    )
    .await?;
    Ok(())
}

/// What [`sleep`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepOutcome {
    /// The sleep mutation was sent.
    Requested,
    /// The agent was already asleep, or on its way there; nothing was sent.
    AlreadyAsleep,
}

/// How [`sleep`] treats an agent in a given state.
#[derive(Debug, PartialEq, Eq)]
enum SleepPlan {
    FlushThenSleep,
    AlreadyAsleep,
    SleepWithoutFlush,
}

/// Only a RUNNING agent is flushed: any SSH connection wakes a sleeping agent,
/// and a sleep request that lands while it is starting is refused, so flushing
/// anything else either wakes it and leaves it running or reaches nothing.
/// Backboard reports the orchestrator's STOPPING as SLEEPING, so both count as
/// already asleep. Every other state (including an agent the read did not
/// find) still sends the mutation, so the API reports what it makes of it.
fn sleep_plan(status: Option<&Status>) -> SleepPlan {
    match status {
        Some(Status::Running) => SleepPlan::FlushThenSleep,
        Some(Status::Sleeping) => SleepPlan::AlreadyAsleep,
        _ => SleepPlan::SleepWithoutFlush,
    }
}

/// Sleep an agent, flushing its filesystem first when it is running.
///
/// The flush is paired with the mutation here, rather than left to each caller,
/// because forgetting it loses the user's most recent work silently — see
/// [`crate::commands::code::flush_disk`]. Every path that suspends an agent goes
/// through this function for that reason; there is deliberately no way to reach
/// the bare mutation from outside this module.
///
/// The agent's status is read first so the flush never wakes an agent that is
/// already asleep — see [`sleep_plan`].
pub async fn sleep(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    id: &str,
) -> Result<SleepOutcome> {
    let status = get(client, backboard, environment_id, id)
        .await?
        .map(|agent| agent.status);
    match sleep_plan(status.as_ref()) {
        SleepPlan::AlreadyAsleep => return Ok(SleepOutcome::AlreadyAsleep),
        SleepPlan::FlushThenSleep => crate::commands::code::flush_disk(environment_id, id).await,
        SleepPlan::SleepWithoutFlush => {}
    }
    sleep_without_flush(client, backboard, id).await?;
    Ok(SleepOutcome::Requested)
}

async fn sleep_without_flush(client: &reqwest::Client, backboard: &str, id: &str) -> Result<()> {
    post_graphql::<mutations::CloudAgentSleep, _>(
        client,
        backboard,
        mutations::cloud_agent_sleep::Variables { id: id.to_owned() },
    )
    .await?;
    Ok(())
}

pub async fn delete(client: &reqwest::Client, backboard: &str, id: &str) -> Result<()> {
    post_graphql::<mutations::CloudAgentDelete, _>(
        client,
        backboard,
        mutations::cloud_agent_delete::Variables { id: id.to_owned() },
    )
    .await?;
    Ok(())
}

/// Poll until the agent is RUNNING. A terminal state is reported immediately
/// rather than burning the whole timeout on a box that will never come up.
pub async fn wait_until_running(
    client: &reqwest::Client,
    backboard: &str,
    environment_id: &str,
    id: &str,
) -> Result<Agent> {
    let started = std::time::Instant::now();
    let deadline = started + READY_TIMEOUT;
    loop {
        let agent = match get(client, backboard, environment_id, id).await? {
            Some(agent) => agent,
            None => bail!("Agent {id} disappeared while starting."),
        };
        match agent.status {
            Status::Running => return Ok(agent),
            Status::Starting | Status::Sleeping => {}
            Status::Crashed => bail!("Agent {} crashed while starting.", agent.name),
            Status::Failed => bail!("Agent {} failed to start.", agent.name),
            Status::Deleting => bail!("Agent {} is being deleted.", agent.name),
            Status::Unknown(ref s) => bail!("Agent {} is in an unknown state ({s}).", agent.name),
        }
        if std::time::Instant::now() >= deadline {
            bail!(
                "Agent {} did not reach running within {}s (last state: {}).",
                agent.name,
                READY_TIMEOUT.as_secs(),
                agent.status.label()
            );
        }
        let interval = if started.elapsed() < POLL_FAST_WINDOW {
            POLL_INTERVAL_FAST
        } else {
            POLL_INTERVAL
        };
        tokio::time::sleep(interval).await;
    }
}

/// A durable console session on an agent.
///
/// Sessions outlive the ssh that started them — that is the point of them — so
/// reconnecting means finding the session by name rather than starting a second
/// copy of the work alongside the first.
pub struct ConsoleSession {
    pub name: String,
    pub command: String,
    pub running: bool,
    pub attached: bool,
}

pub async fn list_sessions(
    client: &reqwest::Client,
    backboard: &str,
    agent_id: &str,
) -> Result<Vec<ConsoleSession>> {
    let res = post_graphql::<queries::CloudAgentConsoleSessions, _>(
        client,
        backboard,
        queries::cloud_agent_console_sessions::Variables {
            cloud_agent_id: agent_id.to_owned(),
        },
    )
    .await?;
    Ok(res
        .cloud_agent_console_sessions
        .map(|conn| {
            conn.edges
                .into_iter()
                .map(|edge| ConsoleSession {
                    name: edge.node.name,
                    command: edge.node.command,
                    running: edge.node.run_state.running,
                    attached: edge.node.attached,
                })
                .collect()
        })
        .unwrap_or_default())
}

/// A harness conversation the platform heard about through hook reports.
///
/// Unlike a console session, a thread outlives the VM stopping: the
/// transcript sits on the agent's disk, so a resume-capable harness can
/// reopen it by id after a sleep or reboot ended every terminal.
#[derive(Clone)]
pub struct SessionThread {
    pub harness: String,
    pub session_id: String,
    pub state: String,
    pub prompt: Option<String>,
    pub updated_at: String,
}

/// Reported harness threads for an agent, newest first, one per conversation
/// (a thread reports repeatedly as its turns land; the newest report wins).
pub async fn list_session_threads(
    client: &reqwest::Client,
    backboard: &str,
    agent_id: &str,
    environment_id: &str,
) -> Result<Vec<SessionThread>> {
    let res = post_graphql::<queries::CloudAgentSessionThreads, _>(
        client,
        backboard,
        queries::cloud_agent_session_threads::Variables {
            cloud_agent_id: agent_id.to_owned(),
            environment_id: environment_id.to_owned(),
        },
    )
    .await?;
    let mut newest: std::collections::HashMap<String, SessionThread> =
        std::collections::HashMap::new();
    for snapshot in res
        .cloud_agent
        .map(|agent| agent.sessions)
        .unwrap_or_default()
    {
        let thread = SessionThread {
            harness: snapshot.harness,
            session_id: snapshot.session_id,
            state: snapshot.state,
            prompt: snapshot.latest_prompt.or(snapshot.prompt),
            updated_at: snapshot.updated_at,
        };
        match newest.get(&thread.session_id) {
            Some(existing) if existing.updated_at >= thread.updated_at => {}
            _ => {
                newest.insert(thread.session_id.clone(), thread);
            }
        }
    }
    let mut threads: Vec<_> = newest.into_values().collect();
    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(threads)
}

/// How an agent was picked, so callers can say so.
pub enum Resolution {
    /// The caller named it.
    Named,
    /// It is the agent this machine last used in its environment.
    Remembered,
    /// It is the caller's only agent in scope.
    Sole,
}

/// Find the agent a command should act on.
///
/// One order for every verb, and no interactive prompt anywhere in it — a
/// lifecycle command that stops to ask which agent it meant is unusable in a
/// script, and the ambiguous case has a better answer anyway: print the
/// candidates and let the next invocation name one.
///
/// Scope is the whole account unless `--project`/`--environment` narrows it,
/// because agents are cross-project and the directory you happen to be in is
/// about deploys.
pub async fn resolve(
    configs: &Configs,
    client: &reqwest::Client,
    selector: Option<&str>,
    environment_id: Option<&str>,
) -> Result<(Agent, Resolution)> {
    match resolve_or_none(configs, client, selector, environment_id).await? {
        Some(found) => Ok(found),
        None => bail!(
            "You have no cloud agents{}. Create one with `railway ca create`.",
            match environment_id {
                Some(_) => " in this environment",
                None => "",
            }
        ),
    }
}

/// [`resolve`], with the empty account handed back instead of an error.
///
/// `None` means exactly "no agents or remembered targets in scope, and no name was given" —
/// the one case where a caller can reasonably do something other than fail,
/// e.g. a connect command creating the first agent. Every other outcome
/// (a named agent missing, more than one candidate) is still an error here,
/// because acting on a guess would touch the wrong machine.
pub async fn resolve_or_none(
    configs: &Configs,
    client: &reqwest::Client,
    selector: Option<&str>,
    environment_id: Option<&str>,
) -> Result<Option<(Agent, Resolution)>> {
    let backboard = configs.get_backboard();
    let candidates = match environment_id {
        Some(env) => list_in_environment(client, &backboard, env, true).await?,
        None => list_mine(client, &backboard).await?,
    };

    if let Some(selector) = selector {
        return match_selector(candidates, selector).map(|agent| Some((agent, Resolution::Named)));
    }

    // Missing from inventory is not permission to forget a selected VM or
    // redirect a bare command to somebody else. Naming a target above is an
    // explicit override; scoping to another environment also excludes this pointer.
    for env in configs.code_agent_environments() {
        if environment_id.is_some_and(|scope| scope != env) {
            continue;
        }
        if let Some(id) = configs.get_code_agent(&env)
            && !candidates
                .iter()
                .any(|a| a.environment_id == env && a.id == id)
        {
            bail!(
                "Remembered agent {id} is unavailable in this scope. Check `railway ca list` and name an agent explicitly, or use `railway ca create` to create a separate agent."
            );
        }
    }

    // The pointer is what makes bare `railway ca ssh` mean "the agent I was
    // just working in" rather than "whichever one sorts first". Observed status
    // must not erase that identity: FAILED can also mean the VM lookup failed.
    let mut remembered: Vec<Agent> = candidates
        .iter()
        .filter(|a| configs.get_code_agent(&a.environment_id).as_deref() == Some(a.id.as_str()))
        .cloned()
        .collect();
    if remembered.len() == 1 {
        return Ok(Some((remembered.remove(0), Resolution::Remembered)));
    }

    match candidates.len() {
        0 => Ok(None),
        1 => Ok(Some((
            candidates.into_iter().next().expect("len checked"),
            Resolution::Sole,
        ))),
        _ => bail!(
            "You have {} cloud agents and none is this directory's. Name one:\n{}",
            candidates.len(),
            describe(&candidates)
        ),
    }
}

/// Match a user-supplied selector against candidates: an exact id first, then
/// an exact name. Ambiguity is reported rather than broken by picking one —
/// names are not unique across projects, and guessing here would act on the
/// wrong machine.
fn match_selector(candidates: Vec<Agent>, selector: &str) -> Result<Agent> {
    if let Some(agent) = candidates.iter().find(|a| a.id == selector) {
        return Ok(agent.clone());
    }
    let mut by_name: Vec<Agent> = candidates
        .into_iter()
        .filter(|a| a.name == selector)
        .collect();
    match by_name.len() {
        0 => bail!("No cloud agent named {selector:?}. `railway ca list` shows yours."),
        1 => Ok(by_name.remove(0)),
        _ => bail!(
            "{} cloud agents are named {selector:?}. Use an id:\n{}",
            by_name.len(),
            describe(&by_name)
        ),
    }
}

/// Candidate list for an ambiguity error: the id is what disambiguates, so it
/// is what this prints.
fn describe(agents: &[Agent]) -> String {
    agents
        .iter()
        .map(|a| format!("  {} ({}) — {}", a.name, a.status.label(), a.id))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remember this agent as the environment's, and persist.
pub fn remember(configs: &mut Configs, agent: &Agent) -> Result<()> {
    configs.set_code_agent(&agent.environment_id, &agent.id);
    configs.write()
}

/// Forget an environment's agent pointer, and persist.
///
/// Called on delete whether or not the delete reported success: a mutation that
/// fails on an already-gone agent must not leave the CLI reaching for it
/// forever.
pub fn forget(configs: &mut Configs, environment_id: &str) -> Result<()> {
    configs.remove_code_agent(environment_id);
    configs.write()
}

/// Compact age for list output — the column answers "is this one stale", which
/// needs one unit, not a timestamp.
pub fn humanize_age(created_at: DateTime<Utc>) -> String {
    let seconds = Utc::now().signed_duration_since(created_at).num_seconds();
    if seconds < 0 {
        return "just now".into();
    }
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// When cloud agents began sleeping themselves when idle: the deploy of idle
/// sleep (monorepo #41923). An agent keeps the spec it was created with, so one
/// created before this never sleeps unless someone runs `railway ca sleep`.
///
/// A heuristic. The CLI can't read an agent's idle-sleep spec, only its age,
/// so an agent created within minutes of the deploy may land on either side.
const IDLE_SLEEP_DEPLOYED_AT: &str = "2026-10-08T00:37:00Z";

/// Whether an agent created at `created_at` sleeps on its own when idle. See
/// [`IDLE_SLEEP_DEPLOYED_AT`].
pub fn sleeps_when_idle(created_at: DateTime<Utc>) -> bool {
    let deployed: DateTime<Utc> = IDLE_SLEEP_DEPLOYED_AT
        .parse()
        .expect("IDLE_SLEEP_DEPLOYED_AT is RFC 3339");
    created_at >= deployed
}

/// Minutes of inactivity before an agent created since
/// [`IDLE_SLEEP_DEPLOYED_AT`] sleeps (`CLOUD_AGENT_IDLE_SLEEP_SECONDS` in
/// monorepo `controllers/cloudAgent/create.ts`).
pub const IDLE_SLEEP_MINUTES: i64 = 5;

/// What counts as idle, and what sleeping does, completing "It …" or
/// "agent X …".
pub const IDLE_SLEEP_CONDITIONS: &str = "sleeps after 5 minutes with no SSH client, network traffic or agent turn, which ends its processes";

/// What to say once someone leaves an agent, after "Disconnected — " or
/// "Session ended — ". `shown` is the name as displayed (possibly colored),
/// `name` the plain one for the command. An unknown `created_at` reads as a new
/// agent, which is what nearly every agent is by now.
///
/// The new-agent note says sleeping ends processes on purpose: a command left
/// running in a detached session does not keep the agent awake.
pub fn leave_note(shown: &str, name: &str, created_at: Option<DateTime<Utc>>) -> String {
    if created_at.is_none_or(sleeps_when_idle) {
        format!("agent {shown} {IDLE_SLEEP_CONDITIONS}.")
    } else {
        format!("agent {shown} is still running. `railway ca sleep {name}` stops the compute bill.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::MockBackboard;
    use serde_json::json;

    #[test]
    fn idle_sleep_follows_the_deploy_cutoff() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert!(!sleeps_when_idle(at("2026-10-07T12:00:00Z")));
        assert!(!sleeps_when_idle(at("2026-10-08T00:36:59Z")));
        assert!(sleeps_when_idle(at("2026-10-08T00:37:00Z")));
        assert!(sleeps_when_idle(at("2026-11-01T00:00:00Z")));

        let old = leave_note("box", "box", Some(at("2026-09-01T00:00:00Z")));
        assert!(old.contains("still running"), "{old}");
        assert!(old.contains("`railway ca sleep box`"), "{old}");
        let new = leave_note("box", "box", Some(at("2026-11-01T00:00:00Z")));
        assert!(new.contains("sleeps after 5 minutes"), "{new}");
        assert!(new.contains("ends its processes"), "{new}");
        assert_eq!(leave_note("box", "box", None), new);
    }

    #[tokio::test]
    async fn create_serializes_endpoint_and_checkpoint_only_when_requested() {
        for code_port in [None, Some(4096), Some(5000)] {
            let server = MockBackboard::spawn();
            server.stub("CloudAgentCreate", serde_json::json!({"cloudAgentCreate": {
                "id": "created", "name": "restored", "status": "STARTING",
                "projectId": "project", "environmentId": "env", "createdAt": "2026-09-10T00:00:00Z"
            }}));
            let checkpoint_id = code_port.map(|_| "checkpoint".to_owned());
            create(
                &reqwest::Client::new(),
                &server.url(),
                "env",
                Some("restored".into()),
                None,
                CreateOptions {
                    code_port,
                    checkpoint_id,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let requests = server.variables_for("CloudAgentCreate");
            let input = &requests[0]["input"];
            assert_eq!(input["variables"]["SHELL"], "/bin/bash");
            if let Some(port) = code_port {
                assert_eq!(input["codeEndpoint"], serde_json::json!({"port": port}));
                assert_eq!(input["cloudAgentCheckpointId"], "checkpoint");
            } else {
                // Old Backboards must not see unknown null input fields.
                assert!(input.get("codeEndpoint").is_none());
                assert!(input.get("cloudAgentCheckpointId").is_none());
            }
            assert!(input.get("identity").is_none());
        }
    }

    #[tokio::test]
    async fn a_missing_remembered_target_never_redirects_or_permits_creation() {
        for scoped in [None, Some("env")] {
            for has_other in [false, true] {
                let server = MockBackboard::spawn();
                let dir = tempfile::tempdir().unwrap();
                let mut configs = server.configs(&dir);
                configs.set_code_agent("env", "remembered");
                let nodes = if has_other {
                    json!([{
                        "id": "other", "name": "other-agent", "status": "RUNNING",
                        "projectId": "project", "environmentId": "env",
                        "createdAt": "2026-09-10T00:00:00Z"
                    }])
                } else {
                    json!([])
                };
                server.stub("MyCloudAgents", json!({"myCloudAgents": nodes}));
                server.stub("CloudAgents", json!({"cloudAgents": nodes}));
                let result = resolve_or_none(&configs, &reqwest::Client::new(), None, scoped).await;
                assert!(
                    result.is_err(),
                    "missing identity must not select another VM or allow creation"
                );
                assert_eq!(configs.get_code_agent("env").as_deref(), Some("remembered"));
                if has_other {
                    let (agent, _) =
                        resolve_or_none(&configs, &reqwest::Client::new(), Some("other"), scoped)
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(
                        agent.id, "other",
                        "an explicit target can override a missing pointer"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn remembered_targets_outside_the_requested_scope_do_not_block_selection() {
        let server = MockBackboard::spawn();
        let dir = tempfile::tempdir().unwrap();
        let mut configs = server.configs(&dir);
        configs.set_code_agent("other-env", "old-target");
        server.stub(
            "CloudAgents",
            json!({"cloudAgents": [{
                "id": "in-scope", "name": "my-agent", "status": "RUNNING",
                "projectId": "project", "environmentId": "env",
                "createdAt": "2026-09-10T00:00:00Z"
            }]}),
        );
        let (agent, _) = resolve_or_none(&configs, &reqwest::Client::new(), None, Some("env"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(agent.id, "in-scope");
    }

    #[tokio::test]
    async fn failed_observations_remain_candidates_and_keep_the_remembered_target() {
        for status in ["FAILED", "CRASHED", "DELETING", "FUTURE_STATE"] {
            let server = MockBackboard::spawn();
            let dir = tempfile::tempdir().unwrap();
            let mut configs = server.configs(&dir);
            let node = json!({
                "id": "existing", "name": "my-agent", "status": status,
                "projectId": "project", "environmentId": "env",
                "createdAt": "2026-09-10T00:00:00Z"
            });
            server.stub("MyCloudAgents", json!({"myCloudAgents": [node.clone()]}));
            let client = reqwest::Client::new();
            let (agent, how) = resolve_or_none(&configs, &client, None, None)
                .await
                .unwrap()
                .expect("an observation must not erase a VM");
            assert_eq!(agent.id, "existing");
            assert!(matches!(how, Resolution::Sole));

            configs.set_code_agent("env", "existing");
            let mut other = node.clone();
            other["id"] = json!("other");
            other["status"] = json!("RUNNING");
            server.stub("CloudAgents", json!({"cloudAgents": [node, other]}));
            let (agent, how) = resolve_or_none(&configs, &client, None, Some("env"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                agent.id, "existing",
                "{status} must not redirect to the running VM"
            );
            assert!(matches!(how, Resolution::Remembered));
            assert_eq!(
                server.variables_for("CloudAgents"),
                vec![json!({"environmentId": "env", "mine": true})]
            );
        }
    }

    #[tokio::test]
    async fn only_an_empty_inventory_permits_automatic_creation() {
        let server = MockBackboard::spawn();
        let dir = tempfile::tempdir().unwrap();
        let configs = server.configs(&dir);
        let client = reqwest::Client::new();
        server.stub("MyCloudAgents", json!({"myCloudAgents": []}));
        assert!(
            resolve_or_none(&configs, &client, None, None)
                .await
                .unwrap()
                .is_none()
        );

        server.stub_graphql_error("CloudAgents", "temporarily unavailable");
        assert!(
            resolve_or_none(&configs, &client, None, Some("env"))
                .await
                .is_err()
        );
        assert!(
            resolve_or_none(&configs, &client, Some("missing"), None)
                .await
                .is_err()
        );
    }

    fn agent(id: &str, name: &str, status: Status) -> Agent {
        Agent {
            id: id.into(),
            name: name.into(),
            status,
            project_id: "project".into(),
            environment_id: "env".into(),
            created_at: Utc::now(),
            work_status: None,
            archived: false,
        }
    }

    #[test]
    fn selector_matches_id_before_name() {
        // A name that happens to equal another agent's id must not win over the
        // agent that actually has that id.
        let candidates = vec![
            agent("abc", "first", Status::Running),
            agent("def", "abc", Status::Running),
        ];
        let found = match_selector(candidates, "abc").unwrap();
        assert_eq!(found.name, "first");
    }

    #[test]
    fn selector_matches_name() {
        let candidates = vec![agent("abc", "sunny-cloud", Status::Sleeping)];
        assert_eq!(match_selector(candidates, "sunny-cloud").unwrap().id, "abc");
    }

    #[test]
    fn duplicate_names_are_ambiguous_rather_than_guessed() {
        let candidates = vec![
            agent("abc", "dev", Status::Running),
            agent("def", "dev", Status::Running),
        ];
        let err = match_selector(candidates, "dev").unwrap_err().to_string();
        assert!(err.contains("abc"), "error should list ids: {err}");
        assert!(err.contains("def"), "error should list ids: {err}");
    }

    #[test]
    fn unknown_selector_points_at_list() {
        let err = match_selector(vec![agent("abc", "dev", Status::Running)], "nope")
            .unwrap_err()
            .to_string();
        assert!(err.contains("railway ca list"), "{err}");
    }

    #[test]
    fn terminal_states_are_not_live() {
        assert!(Status::Running.is_live());
        assert!(Status::Sleeping.is_live());
        assert!(Status::Starting.is_live());
        assert!(!Status::Crashed.is_live());
        assert!(!Status::Failed.is_live());
        assert!(!Status::Deleting.is_live());
        assert!(!Status::Unknown("wat".into()).is_live());
    }

    #[test]
    fn shell_is_seeded_when_absent() {
        // No variables at all still yields SHELL — Codex's remote bootstrap
        // dies without it, and this is the only moment it can be set.
        let vars = with_default_variables(None).unwrap();
        assert_eq!(vars["SHELL"], "/bin/bash");

        let vars = with_default_variables(Some(serde_json::json!({ "FOO": "bar" }))).unwrap();
        assert_eq!(vars["SHELL"], "/bin/bash");
        assert_eq!(vars["FOO"], "bar");
    }

    #[test]
    fn a_callers_shell_wins_over_the_default() {
        let vars =
            with_default_variables(Some(serde_json::json!({ "SHELL": "/bin/zsh" }))).unwrap();
        assert_eq!(vars["SHELL"], "/bin/zsh");
    }

    #[test]
    fn age_uses_one_unit() {
        assert_eq!(
            humanize_age(Utc::now() - chrono::Duration::seconds(30)),
            "30s"
        );
        assert_eq!(
            humanize_age(Utc::now() - chrono::Duration::minutes(5)),
            "5m"
        );
        assert_eq!(humanize_age(Utc::now() - chrono::Duration::hours(3)), "3h");
        assert_eq!(humanize_age(Utc::now() - chrono::Duration::days(9)), "9d");
    }

    #[test]
    fn only_a_running_agent_is_flushed_before_sleeping() {
        assert_eq!(
            sleep_plan(Some(&Status::Running)),
            SleepPlan::FlushThenSleep
        );
        assert_eq!(
            sleep_plan(Some(&Status::Sleeping)),
            SleepPlan::AlreadyAsleep
        );
        for status in [
            Status::Starting,
            Status::Crashed,
            Status::Failed,
            Status::Deleting,
            Status::Unknown("NEW_STATE".into()),
        ] {
            assert_eq!(
                sleep_plan(Some(&status)),
                SleepPlan::SleepWithoutFlush,
                "{status:?}"
            );
        }
        assert_eq!(sleep_plan(None), SleepPlan::SleepWithoutFlush);
    }

    fn agent_node(status: &str) -> serde_json::Value {
        json!({"cloudAgent": {
            "id": "agent", "name": "agent", "status": status,
            "projectId": "project", "environmentId": "env",
            "createdAt": "2026-09-10T00:00:00Z"
        }})
    }

    #[tokio::test]
    async fn sleeping_an_asleep_agent_sends_nothing() {
        let server = MockBackboard::spawn();
        server.stub("CloudAgent", agent_node("SLEEPING"));
        let outcome = sleep(&reqwest::Client::new(), &server.url(), "env", "agent")
            .await
            .unwrap();
        assert_eq!(outcome, SleepOutcome::AlreadyAsleep);
        assert!(server.variables_for("CloudAgentSleep").is_empty());
    }

    #[tokio::test]
    async fn sleeping_a_starting_agent_still_requests_sleep() {
        // Not RUNNING, so no flush: the request goes straight to the API.
        let server = MockBackboard::spawn();
        server.stub("CloudAgent", agent_node("STARTING"));
        server.stub(
            "CloudAgentSleep",
            json!({"cloudAgentSleep": {"id": "agent", "status": "STARTING"}}),
        );
        let outcome = sleep(&reqwest::Client::new(), &server.url(), "env", "agent")
            .await
            .unwrap();
        assert_eq!(outcome, SleepOutcome::Requested);
        assert_eq!(
            server.variables_for("CloudAgentSleep"),
            vec![json!({"id": "agent"})]
        );
    }
}
