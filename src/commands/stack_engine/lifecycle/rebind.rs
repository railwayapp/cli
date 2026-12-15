//! A clone of a machine (a copy of its disk): its own public addresses and spares, written into the plan it holds
//! (`/rebind`'s steps; lifecycle/ready.rs runs them), and the `serve --rebind <file>` start that asks for it.
//! Clones exist only in machines.
//!
//! A plan from the Railway file gets a clone's addresses in `applied-up.json` and the file is planned again; for a plan
//! handed in, the engine keeps the plan document (`applied-plan.json`), so [`rebind_plan`] writes the addresses into
//! that document as the evaluation would have put them (each service's `publicDomain` and `publicUrl`, its route, the
//! canvas, and every variable that held the address before).

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::super::base::paths::Paths;
use super::super::base::reply::Reply;
use super::super::plan;
use super::super::stack::applied::AppliedPlan;
use super::Addresses;

type Obj = Map<String, Value>;

/// The public addresses the plan in use was made with (`publicDomains`), by service name: those of the plan in use
/// (`in_use`), else those `applied-up.json` under `state_dir` keeps.
pub fn public_domains(
    in_use: Option<BTreeMap<String, String>>,
    state_dir: &Path,
) -> BTreeMap<String, String> {
    in_use
        .or_else(|| plan::read_applied_up(state_dir).and_then(|a| a.options.public_domains))
        .unwrap_or_default()
}

// ---- /rebind: this clone's own addresses ------------------------------------------------------------------

/// `host` without a `:<port>` at its end.
fn without_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((bare, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => bare,
        _ => host,
    }
}

/// Every occurrence of `old` as a whole host in `text` (not inside a longer name), with its scheme, made `new`:
/// a URL's scheme follows the address (`https` for a real domain, `http` for a local route), as planning
/// writes it.
fn swap_host(text: &str, old: &str, new: &str, external: bool) -> String {
    let scheme = if external { "https" } else { "http" };
    let pattern = format!(
        r"(^|[^A-Za-z0-9.-])(https?://)?{}($|[^A-Za-z0-9-])",
        regex::escape(old)
    );
    let Ok(re) = Regex::new(&pattern) else {
        return text.to_string();
    };
    // Twice: a match takes the character after it, which may begin the next one.
    let mut out = text.to_string();
    for _ in 0..2 {
        out = re
            .replace_all(&out, |c: &regex::Captures| {
                let lead = if c.get(2).is_some() {
                    format!("{scheme}://")
                } else {
                    String::new()
                };
                format!("{}{lead}{new}{}", &c[1], &c[3])
            })
            .into_owned();
    }
    out
}

/// The plan document with these public addresses (`publicDomains`: service name to `host` or `host@port`) in place
/// of the ones it was made with, as planning would make it: every public service's `publicDomain` and
/// `publicUrl`, its route (`domain`, `host`, `external`, `listen`), the canvas's external site, every variable that
/// held an address before. Pure.
pub fn rebind_plan(plan: &mut Value, domains: &BTreeMap<String, String>) {
    let external: BTreeMap<String, (String, Option<u64>)> = domains
        .iter()
        .map(|(name, value)| {
            let mut parts = value.splitn(2, '@');
            let host = parts.next().unwrap_or("").to_string();
            (
                name.clone(),
                (host, parts.next().and_then(|p| p.parse().ok())),
            )
        })
        .collect();
    let local = plan["router"]["canvasSites"]
        .as_array()
        .and_then(|sites| sites.iter().find(|s| s["external"] != json!(true)))
        .cloned()
        .unwrap_or(Value::Null);
    let base = local["host"].as_str().unwrap_or("localhost").to_string();
    let router_port = local["listen"]
        .as_u64()
        .or_else(|| plan["router"]["port"].as_u64())
        .unwrap_or(80);
    let suffix = if router_port == 80 {
        String::new()
    } else {
        format!(":{router_port}")
    };
    let mut swaps: Vec<(String, String, bool)> = vec![];
    let mut routes: Vec<(String, String, bool, u64)> = vec![];
    if let Some(services) = plan.get_mut("services").and_then(Value::as_array_mut) {
        for service in services.iter_mut() {
            let Some(old) = service["publicDomain"].as_str().map(str::to_string) else {
                continue;
            };
            let name = service["name"].as_str().unwrap_or("").to_string();
            let key = service["key"].as_str().unwrap_or("").to_string();
            let (new, ext, listen) = match external.get(&name) {
                Some((host, port)) => (host.clone(), true, port.unwrap_or(router_port)),
                None => (format!("{key}.{base}{suffix}"), false, router_port),
            };
            service["publicDomain"] = json!(new);
            service["publicUrl"] = json!(format!("{}://{new}", if ext { "https" } else { "http" }));
            if old != new {
                swaps.push((old, new.clone(), ext));
            }
            routes.push((key, new, ext, listen));
        }
        for service in services.iter_mut() {
            let Some(env) = service.get_mut("env").and_then(Value::as_object_mut) else {
                continue;
            };
            for entry in env.values_mut() {
                for field in ["value", "masked"] {
                    let Some(text) = entry.get(field).and_then(Value::as_str) else {
                        continue;
                    };
                    let mut next = text.to_string();
                    for (old, new, ext) in &swaps {
                        next = swap_host(&next, old, new, *ext);
                    }
                    if next != text {
                        entry[field] = json!(next);
                    }
                }
            }
        }
    }
    let list = plan
        .get_mut("router")
        .and_then(|router| router.get_mut("routes"))
        .and_then(Value::as_array_mut);
    for route in list.into_iter().flatten().filter_map(Value::as_object_mut) {
        let upstream = route.get("upstream").and_then(Value::as_str);
        let Some((_, new, ext, listen)) = routes.iter().find(|(key, ..)| upstream == Some(key))
        else {
            continue;
        };
        route.insert("domain".into(), json!(new));
        route.insert("host".into(), json!(without_port(new)));
        route.insert("external".into(), json!(ext));
        route.insert("listen".into(), json!(listen));
    }
    let mut sites = vec![json!({ "host": base, "listen": router_port, "external": false })];
    let canvas = external.get("canvas");
    if let Some((host, port)) = canvas {
        sites
            .push(json!({ "host": host, "listen": port.unwrap_or(router_port), "external": true }));
    }
    if let Some(router) = plan.get_mut("router").and_then(Value::as_object_mut) {
        router.insert("canvasSites".into(), json!(sites));
        router.insert(
            "canvasUrl".into(),
            json!(match canvas {
                Some((host, _)) => format!("https://{host}"),
                None => format!("http://{base}{suffix}"),
            }),
        );
    }
}

/// `/rebind` step 3: this machine's own public addresses into the plan the copied disk
/// holds, and that plan taken up, as when an `up` hands one over. Named by service name or compose key. `None`:
/// this daemon holds no plan to write them into. `in_use` is the public addresses of the plan in use; `take_plan`
/// takes the plan written up (`true`: the Railway file's, planned again; `false`: the plan document) and answers as
/// the route that does it.
pub async fn set_addresses<F, Fut>(
    paths: &Paths,
    applied_plan: &AppliedPlan,
    in_use: Option<BTreeMap<String, String>>,
    domains: Option<&BTreeMap<String, String>>,
    take_plan: F,
) -> Option<Result<Addresses, String>>
where
    F: FnOnce(bool) -> Fut,
    Fut: std::future::Future<Output = Reply>,
{
    // A machine planned from its Railway file (made empty, the file committed): the plan in force is the file's,
    // planned with applied-up.json's options; the addresses go into those options alone, and the file is planned
    // again with them (only applied-up.json is written, and services are named by the plan in force).
    let from_file = applied_plan.file_plan().and_then(Result::ok);
    let file = paths.state.join(plan::APPLIED_DOCUMENT_FILE);
    let mut document: Value = match &from_file {
        Some(planned) => serde_json::to_value(&**planned).ok()?,
        None => super::super::base::file::read_json(&file)?,
    };
    let applied = plan::read_applied_up(&paths.state);
    let was = applied
        .as_ref()
        .and_then(|a| a.options.public_domains.clone())
        .unwrap_or_else(|| public_domains(in_use, &paths.state));
    if domains.is_none() {
        let needs: Vec<String> = was.keys().cloned().collect();
        if !needs.is_empty() {
            let reason = format!(
                "the plan this clone holds gives its SOURCE's public addresses to {}: started so, this clone's services would be told the source's addresses and its own would reach nothing. Say this clone's own (domains: {{ \"<service>\": \"<host>\" or \"<host>@<router port>\" }}), or domains: {{}} to start it with none.",
                needs.join(", ")
            );
            return Some(Ok(Addresses::Refused {
                reason,
                needs: Some(needs),
            }));
        }
        return Some(Ok(Addresses::Set {
            domains: BTreeMap::new(),
        }));
    }
    let names: BTreeMap<String, String> = document["services"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|s| {
                    Some((
                        s["key"].as_str()?.to_string(),
                        s["name"].as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let bound: BTreeMap<String, String> = match domains {
        Some(given) => given
            .iter()
            .map(|(name, host)| {
                (
                    names.get(name).cloned().unwrap_or_else(|| name.clone()),
                    host.clone(),
                )
            })
            .collect(),
        None => was,
    };
    let written = (|| -> Result<()> {
        if from_file.is_none() {
            rebind_plan(&mut document, &bound);
            let parsed = plan::parse_plan(&document).map_err(|e| anyhow::anyhow!("{e}"))?;
            plan::write_applied_document(&paths.state, &parsed)?;
        }
        let mut options = applied
            .as_ref()
            .map(|a| a.options.clone())
            .unwrap_or_default();
        options.public_domains = Some(bound.clone());
        plan::write_applied_up(
            &paths.state,
            &options,
            applied.as_ref().map(|a| a.at.clone()),
        )?;
        Ok(())
    })();
    if let Err(error) = written {
        return Some(Ok(Addresses::Refused {
            reason: format!(
                "this clone's addresses could not be written into its plan: {}",
                super::first_line(&error.to_string(), 240)
            ),
            needs: None,
        }));
    }
    let taken = take_plan(from_file.is_some()).await;
    if taken.status != 200 {
        let error = taken.body["error"]
            .as_str()
            .unwrap_or("the plan was not taken up")
            .to_string();
        return Some(Ok(Addresses::Refused {
            reason: format!(
                "this clone's addresses could not be written into its plan: {}",
                super::cut(&error, 240)
            ),
            needs: None,
        }));
    }
    Some(Ok(Addresses::Set { domains: bound }))
}

// ---- the `--rebind <file>` start ------------------------------------------------------------------------------

/// The clone start's record: OUTSIDE the project, so nothing is written to the copied disk before its check; the server
/// reads it here from its own shell. A fixed name in the shared /tmp is sound because it is written only on a machine
/// its caller states is dedicated (`--dedicated-machine`, [`super::super::base::settings::dedicated`]): single-tenant, the engine
/// root, so no other user can make the name first.
pub const REBIND_RECORD: &str = "/tmp/railway-dev-rebind.json";

/// `/rebind`'s `spareDomains`: the clone's own spare addresses replace the ones its source's
/// state names, and each spare the source had bound is the clone's spare in the same place (the source's n-th spare
/// is the clone's n-th); a binding past the clone's list is dropped (its service takes a free one at the next plan).
/// Kept where the file's planner reads them: `S/state.json` (`spareDomains`, `spareBound`) and `applied-up.json`'s
/// options.
pub fn set_spares(paths: &Paths, spares: &[String]) -> Result<(), String> {
    write_spares(paths, spares).map_err(|e| e.to_string())
}

/// [`set_spares`]'s work, its error said with the file it could not write.
fn write_spares(paths: &Paths, spares: &[String]) -> Result<()> {
    // One read-change-write of state.json at a time (plan.rs `StateDirLock`).
    let _held = plan::StateDirLock::take(&paths.state);
    let file = paths.state.join("state.json");
    let mut state: serde_json::Map<String, Value> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let old: Vec<String> = state
        .get("spareDomains")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let bound: BTreeMap<String, String> = state
        .get("spareBound")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let rebound: BTreeMap<String, String> = bound
        .into_iter()
        .filter_map(|(service, host)| {
            let at = old.iter().position(|o| *o == host)?;
            Some((service, spares.get(at)?.clone()))
        })
        .collect();
    if spares.is_empty() {
        state.remove("spareDomains");
    } else {
        state.insert("spareDomains".into(), json!(spares));
    }
    if rebound.is_empty() {
        state.remove("spareBound");
    } else {
        state.insert("spareBound".into(), json!(rebound));
    }
    plan::write_private_atomic(
        &paths.state,
        "state.json",
        &format!("{}\n", serde_json::to_string_pretty(&Value::Object(state))?),
    )
    .map_err(|e| anyhow::anyhow!("state.json: {e}"))?;
    if let Some(applied) = plan::read_applied_up(&paths.state) {
        let mut options = applied.options;
        options.spare_domains = Some(spares.to_vec());
        plan::write_applied_up(&paths.state, &options, Some(applied.at))
            .map_err(|e| anyhow::anyhow!("applied-up.json: {e}"))?;
    }
    Ok(())
}

/// How long `/rebind` with its start is waited for.
pub(crate) const REBIND_WAIT: Duration = Duration::from_secs(30 * 60);

/// Only what `/rebind` takes, and nothing else, goes to the daemon.
pub fn check_rebind(given: &Value) -> Result<Obj> {
    let Some(doc) = given.as_object() else {
        anyhow::bail!(
            "the rebind document is a JSON object: {{ take?, domains?, spareDomains?, id? }}"
        );
    };
    let mut unknown: Vec<&str> = doc
        .keys()
        .map(String::as_str)
        .filter(|k| !["take", "domains", "spareDomains", "id"].contains(k))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        anyhow::bail!(
            "the rebind document has a field /rebind does not take: {}",
            unknown.join(", ")
        );
    }
    for key in ["take", "id"] {
        if doc.get(key).is_some_and(|v| !v.is_string()) {
            anyhow::bail!("{key} is a string");
        }
    }
    if doc.get("domains").is_some_and(|d| {
        !d.as_object()
            .is_some_and(|d| d.values().all(Value::is_string))
    }) {
        anyhow::bail!(
            "domains is an object: service (its name or compose key) to host, or host@port"
        );
    }
    Ok(doc.clone())
}

/// `serve --rebind <file>`, before anything is started: the document checked, and the project a copy of a workspace
/// that was brought up, in a machine. Clones exist only in machines; refused elsewhere, so a laptop's engine never
/// writes the clone record at its fixed place in the shared /tmp ([`REBIND_RECORD`]).
pub fn read_rebind(file: &Path, state_dir: &Path, project: &Path) -> Result<Obj> {
    let machine_id = super::super::base::machine_id::machine_id_for(project);
    let dedicated = super::super::base::settings::get().dedicated;
    if machine_id.is_some() && !dedicated {
        anyhow::bail!(
            "rebind refused: --rebind is for a machine dedicated to the engine: start it with --dedicated-machine"
        );
    }
    read_rebind_in(file, state_dir, project, machine_id.as_deref())
}

/// [`read_rebind`], with the machine the platform says this engine is in (`None`: none).
fn read_rebind_in(
    file: &Path,
    state_dir: &Path,
    project: &Path,
    machine_id: Option<&str>,
) -> Result<Obj> {
    if machine_id.is_none() {
        anyhow::bail!("rebind refused: --rebind needs the engine started with --machine-id");
    }
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("rebind refused: could not read {}", file.display()))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("rebind refused: {e}"))?;
    let body = check_rebind(&value).map_err(|e| anyhow::anyhow!("rebind refused: {e}"))?;
    if !state_dir.exists() {
        anyhow::bail!(
            "rebind refused: {} holds no .railway/local: this is not a clone of a workspace that was brought up",
            project.display()
        );
    }
    Ok(body)
}

/// Why a ready procedure that answered `ok: false` failed: its `reason`, with the step it failed at when the answer
/// names one (`at step N (what): reason`). `None` when the answer says neither.
pub fn ready_failed_reason(body: &Value) -> Option<String> {
    let reason = body["reason"]
        .as_str()
        .or_else(|| body["step"]["reason"].as_str())?;
    Some(
        match (body["step"]["n"].as_u64(), body["step"]["what"].as_str()) {
            (Some(n), Some(what)) => format!("at step {n} ({what}): {reason}"),
            _ => reason.to_string(),
        },
    )
}

/// The record at `file`, in Railway's spelling only (the server reads it first, then the older name;
/// nothing writes the older name any more).
fn write_record(file: &Path, record: &Obj) {
    // The shared place is written only on a machine by its layout (see REBIND_RECORD).
    if file == Path::new(REBIND_RECORD) && !super::super::base::settings::get().dedicated {
        eprintln!(
            "the rebind record is not written to {REBIND_RECORD}: this machine is not dedicated to the engine (--dedicated-machine)"
        );
        return;
    }
    let text = plan::pretty(record);
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return;
    };
    if let Err(error) = plan::write_private_atomic(dir, &name.to_string_lossy(), &text) {
        eprintln!(
            "the rebind record could not be written to {}: {error}",
            file.display()
        );
    }
}

/// What `/rebind` answered, from this process or from the engine already serving the workspace.
pub struct RebindAnswer {
    pub status: u16,
    pub body: Value,
}

/// `serve --rebind` that finds another engine already serving this workspace (a plain session started first in the
/// copy): the document is not dropped. It is handed to that engine on its socket, as the same `/rebind` this
/// process would have run itself (which does nothing twice), and the same record is kept, as an
/// `up` that finds the workspace `preparing` asks for the ready procedure itself.
pub async fn rebind_hand_over(socket: &Path, project: &Path, body: Obj, record: &Path) {
    let socket = socket.to_string_lossy().into_owned();
    rebind_asking(project, body, record, |asked| async move {
        let text = asked.to_string();
        // The serving engine takes the workspace's lock before it binds its socket: in that window the socket refuses.
        // Asked again every half second for up to HAND_OVER_WAIT before the hand-over is said to have failed.
        let began = std::time::Instant::now();
        // One key for every asking of this hand-over: an engine that took one already answers the rest from it.
        let key = format!("rebind-{}", std::process::id());
        loop {
            match tokio::time::timeout(
                REBIND_WAIT,
                super::ask_engine(
                    &socket,
                    "POST",
                    "/v1/machine/rebind",
                    Some(&key),
                    Some(&text),
                ),
            )
            .await
            {
                Ok(Ok((status, raw))) => {
                    return Some(RebindAnswer {
                        status,
                        body: serde_json::from_str(&raw).unwrap_or(Value::Null),
                    });
                }
                Ok(Err(_)) if began.elapsed() < HAND_OVER_WAIT => {
                    tokio::time::sleep(Duration::from_millis(500)).await
                }
                _ => return None,
            }
        }
    })
    .await
}

/// How long `serve --rebind` asks an engine that holds the workspace but does not answer on its socket yet.
#[cfg(not(test))]
pub const HAND_OVER_WAIT: Duration = Duration::from_secs(120);
#[cfg(test)]
pub const HAND_OVER_WAIT: Duration = Duration::from_millis(1500);

pub(crate) async fn rebind_asking<F, Fut>(project: &Path, body: Obj, record: &Path, ask: F)
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Option<RebindAnswer>>,
{
    let record = record.to_path_buf();
    let began = super::super::base::clock::now_ms();
    let mut said = Obj::new();
    said.insert("state".into(), json!("starting"));
    said.insert("pid".into(), json!(std::process::id()));
    said.insert("at".into(), json!(super::super::base::clock::iso(began)));
    said.insert("projectDir".into(), json!(project.to_string_lossy()));
    said.insert("body".into(), Value::Object(body.clone()));
    said.insert("daemonAnsweredMs".into(), json!(0));
    write_record(&record, &said);
    let mut asked = body.clone();
    asked.insert("wait".into(), json!(true));
    let answer = ask(Value::Object(asked)).await;
    let ok = answer
        .as_ref()
        .is_some_and(|a| a.status == 200 && a.body["ok"] == json!(true));
    let reason = match &answer {
        _ if ok => None,
        None => Some("the daemon gave no answer to /rebind".to_string()),
        Some(a) => Some(
            ready_failed_reason(&a.body)
                .or_else(|| a.body["error"].as_str().map(str::to_string))
                .or_else(|| a.body["said"].as_str().map(str::to_string))
                .or_else(|| {
                    let started = &a.body["started"];
                    (started.is_object() && started["ok"] != json!(true)).then(|| {
                        let lines: Vec<&str> = started["lines"]
                            .as_array()
                            .map(|l| l.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        let tries = started["tries"].as_u64().unwrap_or(1);
                        format!(
                            "the services did not start{}: {}",
                            if tries > 1 {
                                format!(" ({tries} tries)")
                            } else {
                                String::new()
                            },
                            lines[lines.len().saturating_sub(3)..].join(" | ")
                        )
                    })
                })
                .unwrap_or_else(|| format!("/rebind answered {}", a.status)),
        ),
    };
    said.insert("state".into(), json!(if ok { "ready" } else { "failed" }));
    if let Some(a) = &answer {
        said.insert("status".into(), json!(a.status));
        said.insert("reply".into(), a.body.clone());
        // How many tries the clone's start took, and on a failure its kind (lifecycle.rs `failure_kind`): for the
        // server to word it.
        if let Some(tries) = a.body["started"].get("tries") {
            said.insert("tries".into(), tries.clone());
        }
        if let Some(kind) = a.body["started"].get("kind").filter(|_| !ok) {
            said.insert("kind".into(), kind.clone());
        }
    }
    if let Some(reason) = &reason {
        said.insert("reason".into(), json!(reason));
        eprintln!("railway stack serve: /rebind: not ready: {reason}");
    } else {
        eprintln!(
            "railway stack serve: /rebind: ready after {} ms",
            super::super::base::clock::now_ms() - began
        );
    }
    said.insert(
        "endedAt".into(),
        json!(super::super::base::clock::iso(
            super::super::base::clock::now_ms()
        )),
    );
    write_record(&record, &said);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The planner's own plan of one of its cases (planlocal/tests.rs).
    pub(crate) fn planned(name: &str) -> Value {
        crate::commands::stack_engine::planlocal::tests::planned(name)
    }

    // The planner's plan with `publicDomains` (case demo-public-domains): the rebind of the demo's plan with the same
    // addresses makes the same plan (but `notEmulated`, an informational note).
    #[test]
    pub(crate) fn rebind_makes_the_plan_the_evaluation_makes() {
        let mut plan = planned("demo");
        let mut wanted = planned("demo-public-domains");
        let domains: BTreeMap<String, String> = [
            ("web", "web-abc.up.railway.app@8101"),
            ("api", "api-abc.up.railway.app@8102"),
            ("canvas", "canvas-abc.up.railway.app@8104"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        rebind_plan(&mut plan, &domains);
        plan.as_object_mut().unwrap().remove("notEmulated");
        wanted.as_object_mut().unwrap().remove("notEmulated");
        assert_eq!(plan, wanted);
        // And back: none given, every address is its local route again.
        rebind_plan(&mut plan, &BTreeMap::new());
        let mut local = planned("demo");
        local.as_object_mut().unwrap().remove("notEmulated");
        assert_eq!(plan, local);
    }

    // Without a machine id `--rebind` is refused before the document is even read, so no clone record is written in /tmp.
    #[test]
    pub(crate) fn a_rebind_start_without_a_machine_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        let state_dir = project.join(".railway/local");
        std::fs::create_dir_all(&state_dir).unwrap();
        let file = dir.path().join("rebind.json");
        std::fs::write(&file, "{}").unwrap();
        let refused = read_rebind_in(&file, &state_dir, &project, None).unwrap_err();
        assert!(
            format!("{refused}").contains("needs the engine started with --machine-id"),
            "{refused}"
        );
        assert!(read_rebind_in(&file, &state_dir, &project, Some("sbx-1")).is_ok());
    }
}
