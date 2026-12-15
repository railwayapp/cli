//! `/down` and `/services-up` are the lifecycle's (lifecycle/down.rs); `/rebind` itself is lifecycle/ready.rs,
//! and a clone's own addresses and its `--rebind` start are lifecycle/rebind.rs.
//!
//! Files this area reads (records, documents, logs, Docker's and git's output) are optional: one that is absent, cannot
//! be read or does not parse is read as none (`.ok()`), and what is said is what could be read.

use std::{collections::BTreeMap, sync::LazyLock};

use anyhow::Result;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::base::pattern::compile;
use super::state::Status;
use super::{base::reply::Reply, docker};

type Obj = Map<String, Value>;

// ---- /logs ---------------------------------------------------------------------------------------------------

/// The most lines `/logs` gives of one container, and how many when the asker does not say (`LOGS_LINES`).
pub const LOGS_MOST: usize = 400;
pub const LOGS_UNSAID: usize = 60;

/// `/logs { since }` as Docker takes it (`LOGS_SINCE`): a duration (`90s`, `10m`, `2h`) or an RFC 3339 time.
static LOGS_SINCE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:\d{1,6}[smh]|\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2}))$",
    )
});

static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"(?i)([a-z][a-z0-9+.-]*://[^\s:/@"']*):([^\s@/"']{3,})@"#));

/// The password of any URL in free text, masked (a log line may print a connection string).
pub fn mask_url_passwords(text: &str) -> String {
    URL_PASSWORD.replace_all(text, "${1}:•••••@").into_owned()
}

/// The first `n` characters (`.slice(0, n)`).
fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The plan's services as `(name, key)`, and the Compose project they run under.
fn known_services(status: &Status) -> (Vec<(String, String)>, String) {
    match status.applied_plan.plan() {
        Some(plan) => (
            plan.services
                .iter()
                .map(|s| (s.name.clone(), s.key.clone()))
                .collect(),
            plan.slug.clone(),
        ),
        None => (
            vec![],
            status
                .paths
                .project
                .file_name()
                .map(|n| super::base::slug::slugify(&n.to_string_lossy()))
                .unwrap_or_default(),
        ),
    }
}

/// `POST /logs { service, lines?, since? }`: the last lines of each container of one service, named by its name or
/// its compose key, with the container's state; with no container, the last lines of its build log. No service of
/// that name with a container: `found: false` and the services that have one. A read: no command is run in any
/// container, no run record is written, no reply is kept, and it waits for no build or seal. Passwords in URLs
/// are masked by shape.
pub async fn logs(status: &Status, body: Value) -> Result<Reply> {
    logs_with(status, body, status.docker().run).await
}

pub async fn logs_with(status: &Status, body: Value, run: docker::DockerRun) -> Result<Reply> {
    let service = body
        .get("service")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if service.is_empty() || super::base::js::len16(&service) > 200 {
        return Ok(Reply::with_where(
            status.where_value(),
            400,
            json!({ "error": "service is the name of a service, or its compose key" }),
        ));
    }
    let asked = body
        .get("lines")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(LOGS_UNSAID as f64);
    let lines = asked.round().clamp(1.0, LOGS_MOST as f64) as usize;
    let since = match body.get("since") {
        None => None,
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(_) => Some(String::new()),
    };
    if since.as_deref().is_some_and(|s| !LOGS_SINCE.is_match(s)) {
        return Ok(Reply::with_where(
            status.where_value(),
            400,
            json!({ "error": "since is a duration (90s, 10m, 2h) or an RFC 3339 time (2026-01-02T03:04:05Z)" }),
        ));
    }
    let since = since.filter(|s| !s.is_empty());
    let lock = status.host.lock_now();
    let (known, project) = known_services(status);
    let mut found =
        match docker::service_logs(&run, &project, &known, &service, lines, since.as_deref()).await
        {
            Ok(found) => found,
            Err(error) => {
                let said = mask_url_passwords(&cut(error.split('\n').next().unwrap_or(""), 300));
                return Ok(Reply::with_where(
                    status.where_value(),
                    502,
                    json!({ "lock": lock, "error": said }),
                ));
            }
        };
    // With no container: the service's build log, when the plan knows it and one was written.
    if found.containers.is_empty()
        && let Some(of) = found.service.as_ref().filter(|s| s.name.is_some())
        && let Ok(text) = std::fs::read_to_string(
            status
                .paths
                .state
                .join("build")
                .join(format!("{}.log", of.key)),
        )
    {
        let all: Vec<String> = text.trim_end().split('\n').map(str::to_string).collect();
        found.build_log = Some(
            all.iter()
                .skip(all.len().saturating_sub(lines))
                .cloned()
                .collect(),
        );
    }
    let masked = |rows: &[String]| -> Vec<String> {
        rows.iter()
            .skip(rows.len().saturating_sub(lines))
            .map(|row| mask_url_passwords(row))
            .collect()
    };
    let containers: Vec<docker::LogsContainer> = found
        .containers
        .iter()
        .map(|each| docker::LogsContainer {
            container: each.container.clone(),
            state: each.state.clone(),
            lines: masked(&each.lines),
        })
        .collect();
    let is_found = found.service.is_some() && (!containers.is_empty() || found.build_log.is_some());
    let mut services = found.services.clone();
    services.sort();
    let error = (!is_found).then(|| match &found.service {
        Some(of) => format!(
            "{} has no container here, and no build log",
            of.name.as_deref().unwrap_or(&of.key)
        ),
        None => format!(
            "no service named {} has a container here",
            cut(&service, 80)
        ),
    });
    let answer = LogsAnswer {
        lock,
        found: is_found,
        asked: LogsAsked {
            service,
            lines,
            since,
        },
        service: found.service,
        containers: is_found.then_some(containers),
        build_log: found.build_log.as_deref().filter(|_| is_found).map(masked),
        services,
        error,
    };
    Ok(Reply::with_where(
        status.where_value(),
        200,
        serde_json::to_value(answer)?,
    ))
}

/// The answer of `/logs`, after its `where`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogsAnswer {
    lock: super::types::LockState,
    found: bool,
    asked: LogsAsked,
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<docker::LogsService>,
    #[serde(skip_serializing_if = "Option::is_none")]
    containers: Option<Vec<docker::LogsContainer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_log: Option<Vec<String>>,
    services: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// What `/logs` was asked, as it read it.
#[derive(Serialize)]
struct LogsAsked {
    service: String,
    lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<String>,
}

// ---- /state: addresses and databases -------------------------------------------------------------------------

/// `/state.addresses`: each service's address by the plan in use, by compose key, with the service's name.
/// `external`: the plan was handed a real domain for it; false for a `*.localhost` route. `None`: no plan, or none.
pub fn addresses(status: &Status) -> Option<Value> {
    if !status.applied_plan.handed_in() {
        return None;
    }
    let plan = status.applied_plan.plan()?;
    let domains = super::lifecycle::rebind::public_domains(
        status
            .host
            .plan_in_use()
            .and_then(|p| p.options.public_domains),
        &status.paths.state,
    );
    let mut out = BTreeMap::new();
    for service in &plan.services {
        let Some(url) = &service.public_url else {
            continue;
        };
        let external = domains.contains_key(&service.name) || url.starts_with("https://");
        out.insert(
            service.key.clone(),
            json!({ "name": service.name, "url": url, "external": external }),
        );
    }
    (!out.is_empty()).then(|| json!(out))
}

/// `/state.databases`: the plan's database services, by name, in the plan's order (they are not in `modes`, which says
/// how an edit reaches a service). `None`: no plan, or none.
pub fn databases(status: &Status) -> Option<Value> {
    let plan = status.applied_plan.plan()?;
    let mut out = serde_json::Map::new();
    for service in plan
        .services
        .iter()
        .filter(|s| s.kind == super::types::ServiceKind::Database)
    {
        let mut row = Obj::new();
        row.insert("key".into(), json!(service.key));
        if let Some(engine) = &service.engine {
            row.insert("engine".into(), json!(engine));
        }
        row.insert("image".into(), json!(service.image));
        out.insert(service.name.clone(), Value::Object(row));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    pub(crate) fn passwords_in_urls_are_masked() {
        assert_eq!(
            mask_url_passwords("connect postgresql://postgres:hunter22@db:5432/railway ok"),
            "connect postgresql://postgres:•••••@db:5432/railway ok"
        );
        assert_eq!(
            mask_url_passwords("REDIS redis://default:ab@x"),
            "REDIS redis://default:ab@x"
        );
        assert_eq!(
            mask_url_passwords("no url here: a:b@c"),
            "no url here: a:b@c"
        );
    }
}
