//! The `/dev` route and the `modes` part of `/state`.
//!
//! `/dev { service?, command?, forbid?, clear? }`:
//! - 404 `{ where, error: "this daemon has no dev mode" }` when the daemon was given none;
//! - 423 `{ where, ok: false, error, lock }` unless the workspace is open;
//! - no service: `{ where, ...modesState }`;
//! - else the request is kept in `S/dev.json` (so a clone, a save and a resume carry it), the service is
//!   started that way by an apply, and `{ where, ok, service, mode?, chosen?, command?, found?, fellBack?,
//!   lines?, ...modesState }` answers. A command set is tried as a found one is: one that does not come up
//!   healthy falls back, and the answer says so.
//!
//! The logic is over `DevHost`, so it is tested without a daemon; `devmode::dev` is the router's handler
//! and answers through the daemon's `Ctx`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Map, Value};

use super::live::LastLive;
use super::plan::{Doing, FailedSaid, Modes};
use super::state::{DevAsk, apply_dev_ask, read_dev_state, update_dev_state};
use crate::commands::stack_engine::base::reply::Reply;
use crate::commands::stack_engine::types::DevRequest;

/// An exception inside a route: the router answers 500 `{ where, error }`.
pub type DaemonError = anyhow::Error;

/// What `/dev` needs of the daemon.
#[async_trait]
pub trait DevHost: Send + Sync {
    /// `where`, as every reply carries it.
    fn where_(&self) -> Value;
    /// The lock state: "open", "sealed", ...
    fn lock(&self) -> String;
    /// Whether this daemon has dev mode at all.
    fn has_dev_mode(&self) -> bool;
    /// `/state`'s `plan?, modes?, lastLive?, production...` (see `modes_state_fields`).
    fn modes_state(&self) -> Map<String, Value>;
    /// A service of the slice by name or key: (name, key, built from this workspace).
    fn service(&self, asked: &str) -> Option<(String, String, bool)>;
    fn state_dir(&self) -> PathBuf;
    /// The apply that starts the services the way the record now says (a generation begun and settled
    /// around it): whether it went well, and its lines when not.
    async fn apply_dev(&self) -> (bool, Vec<String>);
    /// The modes as the plan says them now (planned again from the record).
    fn modes_now(&self) -> Modes;
    /// The time to stamp the request with (ISO 8601).
    fn now_iso(&self) -> String {
        crate::commands::stack_engine::base::clock::now_iso()
    }
}

/// The body read into `DevRequest` (a field of the wrong type is `Err`, serde's words): `service` a string, `command` a
/// non-blank string (trimmed), `forbid` and `clear` only when `true`.
pub fn dev_ask(body: &Value) -> Result<DevAsk, String> {
    let asked: DevRequest = serde_json::from_value(body.clone())
        .map_err(|error| format!("the request does not read: {error}"))?;
    Ok(DevAsk {
        service: asked.service.unwrap_or_default(),
        command: asked
            .command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty()),
        forbid: asked.forbid == Some(true),
        clear: asked.clear == Some(true),
    })
}

fn reply(status: u16, fields: Vec<(&str, Value)>) -> Reply {
    let mut map = Map::new();
    for (k, v) in fields {
        map.insert(k.to_string(), v);
    }
    Reply {
        status,
        body: Value::Object(map),
    }
}

/// The `/dev` handler.
pub async fn dev_route(host: &dyn DevHost, body: Value) -> Result<Reply, DaemonError> {
    if !host.has_dev_mode() {
        return Ok(reply(
            404,
            vec![
                ("where", host.where_()),
                ("error", "this daemon has no dev mode".into()),
            ],
        ));
    }
    let lock = host.lock();
    if lock != "open" {
        return Ok(reply(
            423,
            vec![
                ("where", host.where_()),
                ("ok", false.into()),
                (
                    "error",
                    format!("the workspace is {lock}: a dev command is set when it is open").into(),
                ),
                ("lock", lock.into()),
            ],
        ));
    }
    let asked = match dev_ask(&body) {
        Ok(asked) => asked,
        Err(error) => {
            return Ok(reply(
                400,
                vec![("where", host.where_()), ("error", error.into())],
            ));
        }
    };
    let mut map = Map::new();
    map.insert("where".into(), host.where_());
    if !asked.service.is_empty() {
        for (k, v) in set_dev(host, &asked).await {
            map.insert(k, v);
        }
    }
    for (k, v) in host.modes_state() {
        map.insert(k, v);
    }
    Ok(Reply {
        status: 200,
        body: Value::Object(map),
    })
}

/// Validate, keep the request, apply, and say what the service now runs.
pub async fn set_dev(host: &dyn DevHost, asked: &DevAsk) -> Map<String, Value> {
    let mut out = Map::new();
    let error = |text: String| {
        let mut m = Map::new();
        m.insert("ok".into(), false.into());
        m.insert("error".into(), text.into());
        m
    };
    let Some((name, _key, built)) = host.service(&asked.service) else {
        return error(format!("no service named {} in this slice", asked.service));
    };
    if !built {
        return error(format!(
            "{name} is not built from this workspace: it runs its image and has no dev mode"
        ));
    }
    if asked.command.is_none() && !asked.forbid && !asked.clear {
        return error("say one of: command (the dev command), forbid (run the image as built), clear (back to what the engine finds)".into());
    }
    let state_dir = host.state_dir();
    let at = host.now_iso();
    update_dev_state(&state_dir, |record| {
        apply_dev_ask(record, &name, asked, &at)
    });
    // A dev command still starting from an earlier request is not waited for: this one replaces it.
    crate::commands::stack_engine::stack::trial::newer_request(&state_dir);
    let (ok, lines) = host.apply_dev().await;
    let fell = read_dev_state(&state_dir)
        .fell_back
        .and_then(|f| f.get(&name).cloned());
    let modes = host.modes_now();
    out.insert("ok".into(), ok.into());
    out.insert("service".into(), name.clone().into());
    if let Some(said) = modes.get(&name) {
        out.insert(
            "mode".into(),
            serde_json::to_value(said.mode).unwrap_or(Value::Null),
        );
        out.insert("chosen".into(), said.chosen.clone().into());
        if let Some(command) = &said.command {
            out.insert("command".into(), command.clone().into());
        }
        if let Some(found) = &said.found {
            out.insert(
                "found".into(),
                serde_json::to_value(found).unwrap_or(Value::Null),
            );
        }
    }
    if let Some(fell) = fell {
        out.insert("fellBack".into(), fell.why.into());
    }
    if !ok {
        out.insert(
            "lines".into(),
            lines
                .into_iter()
                .map(Value::from)
                .collect::<Vec<_>>()
                .into(),
        );
    }
    out
}

/// `/state`'s modes part: `plan` when one is in use, `modes` when any,
/// `lastLive` when a generation has gone live, then the production fields (owned by the gate).
pub fn modes_state_fields(
    plan_in_use: Option<Value>,
    modes: &Modes,
    last_live: Option<&LastLive>,
    production: Map<String, Value>,
) -> Map<String, Value> {
    let mut map = Map::new();
    if let Some(plan) = plan_in_use {
        map.insert("plan".into(), plan);
    }
    if !modes.is_empty() {
        map.insert(
            "modes".into(),
            serde_json::to_value(modes).unwrap_or(Value::Null),
        );
    }
    if let Some(live) = last_live {
        map.insert(
            "lastLive".into(),
            serde_json::to_value(live).unwrap_or(Value::Null),
        );
    }
    map.extend(production);
    map
}

/// The daemon's modes: only services of the applied slice; the image as it was pinned
/// when built; a dev server that failed after an edit; what a sync in flight is doing there.
pub fn decorate_modes(
    mut modes: Modes,
    applied_keys: &HashSet<String>,
    // By service key: `S/build/<key>.inputs.json`.
    recorded_image: impl Fn(&str) -> Option<String>,
    failed: &BTreeMap<String, FailedSaid>,
    doing: &HashMap<String, Doing>,
) -> Modes {
    modes.0.retain(|(_, said)| applied_keys.contains(&said.key));
    for (name, said) in &mut modes.0 {
        if said.image.is_some()
            && let Some(image) = recorded_image(&said.key)
        {
            said.image = Some(image);
        }
        if let Some(f) = failed.get(name) {
            said.failed = Some(f.clone());
        }
        if let Some(d) = doing.get(&said.key) {
            said.doing = Some(d.clone());
        }
    }
    modes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::stack_engine::devmode::plan::tests::{dev, plan};
    use crate::commands::stack_engine::devmode::plan::{ModeSaid, ServiceMode, modes_of};
    use crate::commands::stack_engine::devmode::state::DevState;
    use std::sync::Mutex;

    struct Host {
        dir: tempfile::TempDir,
        lock: String,
        dev_mode: bool,
        applied: Mutex<Vec<DevState>>,
        ok: bool,
    }

    #[async_trait]
    impl DevHost for Host {
        fn where_(&self) -> Value {
            serde_json::json!({ "branch": "main", "generation": 1, "applied": 1 })
        }
        fn lock(&self) -> String {
            self.lock.clone()
        }
        fn has_dev_mode(&self) -> bool {
            self.dev_mode
        }
        fn modes_state(&self) -> Map<String, Value> {
            let modes = Modes(vec![(
                "api".into(),
                ModeSaid {
                    key: "api".into(),
                    mode: ServiceMode::RestartsOnEdit,
                    chosen: "no dev command was found for it".into(),
                    command: None,
                    image: None,
                    found: None,
                    reload_seen_at: None,
                    cron: None,
                    runs_once: false,
                    failed: None,
                    doing: None,
                },
            )]);
            modes_state_fields(None, &modes, None, Map::new())
        }
        fn service(&self, asked: &str) -> Option<(String, String, bool)> {
            match asked {
                "api" => Some(("api".into(), "api".into(), true)),
                "db" => Some(("db".into(), "db".into(), false)),
                _ => None,
            }
        }
        fn state_dir(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }
        async fn apply_dev(&self) -> (bool, Vec<String>) {
            self.applied
                .lock()
                .unwrap()
                .push(read_dev_state(self.dir.path()));
            (
                self.ok,
                if self.ok {
                    vec![]
                } else {
                    vec!["error: build failed".into()]
                },
            )
        }
        fn modes_now(&self) -> Modes {
            let state = read_dev_state(self.dir.path());
            modes_of(&dev(plan(), &state), &state)
        }
        fn now_iso(&self) -> String {
            "2026-12-08T00:00:00.000Z".into()
        }
    }

    fn host(lock: &str, dev_mode: bool, ok: bool) -> Host {
        Host {
            dir: tempfile::tempdir().unwrap(),
            lock: lock.into(),
            dev_mode,
            applied: Mutex::new(vec![]),
            ok,
        }
    }

    // The daemon's /dev: asked with no service it says the modes; a daemon given no dev mode says so; nothing is set under a seal.
    #[tokio::test]
    async fn the_dev_route() {
        let none = host("open", false, true);
        let r = dev_route(
            &none,
            serde_json::json!({ "service": "api", "command": "bun dev" }),
        )
        .await
        .unwrap();
        assert_eq!(
            (r.status, &r.body["error"]),
            (404, &Value::from("this daemon has no dev mode"))
        );

        let h = host("open", true, true);
        let listed = dev_route(&h, serde_json::json!({})).await.unwrap();
        assert_eq!(
            (listed.status, &listed.body["modes"]["api"]["mode"]),
            (200, &Value::from("restarts on edit"))
        );
        assert!(listed.body.get("where").is_some());

        let set = dev_route(
            &h,
            serde_json::json!({ "service": "api", "command": " bun dev " }),
        )
        .await
        .unwrap();
        assert_eq!(
            (set.status, &set.body["ok"], &set.body["service"]),
            (200, &Value::Bool(true), &Value::from("api"))
        );
        // What the apply saw: the request kept, trimmed, before it ran.
        let seen = h.applied.lock().unwrap()[0].clone();
        assert_eq!(seen.set.unwrap()["api"].command.as_deref(), Some("bun dev"));
        assert_eq!(
            (&set.body["mode"], &set.body["command"], &set.body["chosen"]),
            (
                &Value::from("dev server"),
                &Value::from("bun dev"),
                &Value::from("set by a request: bun dev")
            )
        );
        assert!(set.body["modes"].is_object(), "the modes are spread after");

        dev_route(&h, serde_json::json!({ "service": "api", "forbid": true }))
            .await
            .unwrap();
        assert!(read_dev_state(h.dir.path()).set.unwrap()["api"].forbid);
        let cleared = dev_route(&h, serde_json::json!({ "service": "api", "clear": true }))
            .await
            .unwrap();
        assert!(
            !read_dev_state(h.dir.path())
                .set
                .unwrap()
                .contains_key("api")
        );
        assert_eq!(
            cleared.body["chosen"]
                .as_str()
                .map(|c| c.starts_with("found: ")),
            Some(true)
        );
        assert_eq!(h.applied.lock().unwrap().len(), 3);

        // Nothing is set under a seal; 423 with the lock.
        let sealed = host("sealed", true, true);
        let r = dev_route(
            &sealed,
            serde_json::json!({ "service": "api", "command": "bun dev" }),
        )
        .await
        .unwrap();
        assert_eq!(r.status, 423);
        assert_eq!(
            r.body["error"],
            Value::from("the workspace is sealed: a dev command is set when it is open")
        );
        assert_eq!(
            (&r.body["ok"], &r.body["lock"]),
            (&Value::Bool(false), &Value::from("sealed"))
        );
        assert_eq!(read_dev_state(sealed.dir.path()), DevState::default());
    }

    // A command set through the route reloads by the engine's rule: one that does not watch its own files is
    // restarted on an edit; one that does keeps its own reload.
    #[tokio::test]
    async fn a_command_set_reloads_by_the_engines_rule() {
        let h = host("open", true, true);
        let worker = r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#;
        for (command, mode) in [
            (worker, "restarts on edit"),
            ("node --watch src/index.ts", "dev server"),
        ] {
            let set = dev_route(
                &h,
                serde_json::json!({ "service": "api", "command": command }),
            )
            .await
            .unwrap();
            assert_eq!(
                (&set.body["ok"], &set.body["mode"], &set.body["command"]),
                (
                    &Value::Bool(true),
                    &Value::from(mode),
                    &Value::from(command)
                ),
                "{command}"
            );
        }
    }

    // A command set through the route is kept on disk in the state directory: an engine started again over it plans
    // the service the same way.
    #[tokio::test]
    async fn a_command_set_survives_an_engine_restart() {
        let h = host("open", true, true);
        let worker = r#"node -e "setInterval(() => console.log('worker alive'), 5000)""#;
        dev_route(
            &h,
            serde_json::json!({ "service": "api", "command": worker }),
        )
        .await
        .unwrap();
        let Host { dir, .. } = h;
        let mut view = plan();
        super::super::dev_plan::annotate(
            dir.path(),
            &mut view,
            crate::commands::stack_engine::types::PlanMode::Dev,
        );
        let api = view.service("api").unwrap();
        assert_eq!(
            (
                api.mode,
                api.dev.as_ref().and_then(|d| d.command.as_deref())
            ),
            (Some(ServiceMode::RestartsOnEdit), Some(worker))
        );
    }
}
