//! `POST /down {}` and `POST /services-up { wait? }`: the stack's services stopped because the caller asked, and kept
//! stopped (on the disk too, `stopped.json`, so a daemon that replaces this one leaves them so) until the caller starts
//! them again, by `/services-up` (the daemon's own start, on the same data) or its own up (`/started { ok: true }`).
//!
//! While stopped: nothing is started by an edit, an unseal or the daemon's own retries ([`Lifecycle::may_build`]),
//! and `/wait` and `/run` are 503 ([`Lifecycle::stopped_gate`]). The daemon, its router, the workspace and the
//! sandbox are kept, and edits are still taken.
//!
//! A second `/down` asked while the first stops is answered after it, as `already`, not with the first's reply.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::types::LockState;
use super::{Lifecycle, Obj, Reply, iso, now_ms};

/// `stopped.json`, in the daemon's state directory.
pub const STOPPED_FILE: &str = "stopped.json";

/// The services were stopped because the caller asked: since when, and which had a container then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stopped {
    pub since: i64,
    #[serde(default)]
    pub services: Vec<String>,
}

const KEPT: [&str; 4] = [
    "the workspace daemon",
    "its router",
    "the workspace and its volumes",
    "the sandbox",
];

impl Lifecycle {
    /// In memory and on the disk.
    pub(crate) fn set_stopped(&self, value: Option<Stopped>) {
        let file = self.opts.state_dir.join(STOPPED_FILE);
        match &value {
            Some(stopped) => {
                // Best effort: the stop holds in memory; only a successor would not know of it.
                let _ = crate::commands::sandbox_daemon::base::file::write_private(
                    &file,
                    format!("{}\n", json!(stopped)),
                );
            }
            None => {
                // Absent is the aim; a file that cannot be removed would keep a successor stopped, as asked before.
                let _ = std::fs::remove_file(&file);
            }
        }
        self.st().stopped = value;
    }

    /// At the start: stopped by its caller before this daemon began, it stays stopped (only on an open workspace).
    pub(crate) fn read_stopped(&self) {
        let Some(kept) = std::fs::read_to_string(self.opts.state_dir.join(STOPPED_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            return;
        };
        let since = kept.get("since").and_then(Value::as_f64).unwrap_or(0.0);
        let mut st = self.st();
        if st.lock != LockState::Open || since <= 0.0 {
            return;
        }
        let services = kept
            .get("services")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .map(|s| {
                        s.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| s.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        st.stopped = Some(Stopped {
            since: since as i64,
            services,
        });
        self.set_down(&mut st, true);
    }

    /// `/state`'s `servicesStopped`.
    pub(crate) fn stopped_state(st: &super::State) -> Option<Value> {
        st.stopped
            .as_ref()
            .map(|s| json!({ "since": iso(s.since), "services": s.services, "by": "/down" }))
    }

    /// `/wait` and `/run` while the services are stopped by `/down`: 503.
    pub fn stopped_gate(&self) -> Option<Reply> {
        self.st().stopped.as_ref()?;
        let mut out = Obj::new();
        out.insert("error".into(), json!("the services were stopped by /down: start them again (/services-up, or an up) before waiting on or running against them"));
        out.insert("stopped".into(), json!(true));
        Some(Reply::new(503, Value::Object(self.with_where(out))))
    }

    fn refused(&self, status: u16, error: String) -> Reply {
        let mut out = Obj::new();
        out.insert("ok".into(), json!(false));
        out.insert("error".into(), json!(error));
        out.insert("lock".into(), json!(self.lock()));
        Reply::new(status, Value::Object(self.with_where(out)))
    }

    /// Only on an open workspace; asked while stopped, it stops nothing and says so.
    pub async fn stop_down(self: &Arc<Self>) -> Reply {
        let _one = self.down_lock.lock().await;
        let (lock, stopped) = {
            let st = self.st();
            (st.lock, st.stopped.clone())
        };
        if lock != LockState::Open {
            return self.refused(
                423,
                format!("the workspace is {lock}: its services are stopped when it is open"),
            );
        }
        if let Some(stopped) = stopped {
            let mut out = Obj::new();
            out.insert("ok".into(), json!(true));
            out.insert("already".into(), json!(true));
            out.insert("stopped".into(), json!([]));
            out.insert("stoppedBefore".into(), json!(stopped.services));
            out.insert("since".into(), json!(iso(stopped.since)));
            out.insert("kept".into(), json!(KEPT));
            out.extend(self.state());
            return Reply::ok(Value::Object(self.with_where(out)));
        }
        // From here nothing new is started; what is in hand is ended before the containers are removed under it.
        let began = now_ms();
        self.set_stopped(Some(Stopped {
            since: began,
            services: vec![],
        }));
        // The build in hand is stopped, not waited out: a down is asked to stop now, and the build would only start
        // what the down then stops.
        self.hooks.abort_build();
        // The background production build too: it has no place beside a down (found live: it ran through a fork, a
        // down and an up on a 2 GB machine).
        self.hooks.pause_production();
        self.until(30 * 60_000, |st| st.building.is_none()).await;
        let mut running = self.hooks.running_services().await.unwrap_or_default();
        running.sort();
        running.dedup();
        let done = match self.hooks.stop_services().await {
            Some(Ok(done)) => Some(done),
            Some(Err(error)) => Some(super::StopResult {
                ok: false,
                detail: Some(error.into()),
                ..Default::default()
            }),
            None => None,
        };
        let Some(done) = done else {
            self.set_stopped(None);
            self.kick();
            let mut out = Obj::new();
            out.insert("ok".into(), json!(false));
            out.insert(
                "error".into(),
                json!("this daemon has no way to stop the services"),
            );
            return Reply::new(404, Value::Object(self.with_where(out)));
        };
        if !done.ok {
            // Not stopped: the daemon is as it was, and starts what it owes.
            self.set_stopped(None);
            self.kick();
            let mut out = Obj::new();
            out.insert("ok".into(), json!(false));
            out.insert(
                "error".into(),
                json!(format!(
                    "{} would not stop{}",
                    done.container.as_deref().unwrap_or("a container"),
                    done.detail
                        .as_ref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default()
                )),
            );
            out.extend(self.state());
            return Reply::new(500, Value::Object(self.with_where(out)));
        }
        self.set_stopped(Some(Stopped {
            since: began,
            services: running.clone(),
        }));
        {
            let mut st = self.st();
            st.awaiting_up = None;
            st.await_epoch += 1;
            self.clear_failure(&mut st);
            st.start_failed = None;
            st.start_epoch += 1;
            self.set_down(&mut st, true);
        }
        self.hooks.forget_check();
        self.wake();
        let mut out = Obj::new();
        out.insert("ok".into(), json!(true));
        out.insert("stopped".into(), json!(running));
        out.insert("kept".into(), json!(KEPT));
        out.insert("ms".into(), json!(now_ms() - began));
        out.insert(
            "startAgain".into(),
            json!("POST /services-up {} (the daemon's own start), or the caller's own up"),
        );
        out.extend(self.state());
        Reply::ok(Value::Object(self.with_where(out)))
    }

    /// What `/down` stopped is started again by the daemon's own start, on the same data. Not
    /// stopped: nothing is done. `wait`: the reply is the start's end.
    pub async fn services_up(self: &Arc<Self>, wait: bool) -> Reply {
        let _one = self.down_lock.lock().await;
        let (lock, stopped, down) = {
            let st = self.st();
            (st.lock, st.stopped.is_some(), st.down)
        };
        if !stopped {
            let mut out = Obj::new();
            out.insert("ok".into(), json!(!down));
            out.insert("already".into(), json!(true));
            out.extend(self.state());
            return Reply::ok(Value::Object(self.with_where(out)));
        }
        if lock != LockState::Open {
            return self.refused(
                423,
                format!("the workspace is {lock}: its services are started when it is open"),
            );
        }
        self.set_stopped(None);
        {
            let mut st = self.st();
            st.restarted = None;
            self.clear_failure(&mut st);
            st.start_tries = 0;
            self.set_down(&mut st, true);
        }
        self.kick();
        let started = if !wait {
            json!({ "ok": false, "pending": true })
        } else {
            self.until(30 * 60_000, |st| st.building.is_none()).await;
            match self.st().restarted.clone() {
                Some(outcome) => serde_json::to_value(outcome).unwrap_or(Value::Null),
                None => {
                    json!({ "ok": false, "lines": ["the start did not run: the workspace was sealed, held or stopped before it began"] })
                }
            }
        };
        let mut out = Obj::new();
        out.insert(
            "ok".into(),
            json!(if wait {
                started.get("ok") == Some(&json!(true))
            } else {
                true
            }),
        );
        out.insert("started".into(), started);
        out.extend(self.state());
        Reply::ok(Value::Object(self.with_where(out)))
    }
}

/// `POST /down {}`.
pub async fn down_route(core: &Arc<Lifecycle>, _body: Value) -> Reply {
    core.stop_down().await
}

/// `POST /services-up { wait? }`: only `wait: true` waits.
pub async fn services_up_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    core.services_up(body.get("wait") == Some(&json!(true)))
        .await
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;

    // `/down` during a build stops the build instead of waiting it out; the services are then stopped and kept stopped.
    #[tokio::test]
    async fn down_during_a_build_stops_the_build_first() {
        use super::super::testkit::*;
        use std::sync::atomic::Ordering;
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, None), &fake);
        core.st().building = Some(2);
        let (c, f) = (core.clone(), fake.clone());
        tokio::spawn(async move {
            // The builder's own end, once it was asked to stop: superseded, nothing settled.
            while !f.aborted.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            c.st().building = None;
            c.wake();
        });
        let began = std::time::Instant::now();
        let said = down_route(&core, serde_json::json!({})).await;
        assert!(
            fake.aborted.load(Ordering::SeqCst),
            "the build in hand was asked to stop"
        );
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            (said.status, said.body["ok"].clone()),
            (200, serde_json::json!(true)),
            "{}",
            said.body
        );
        assert!(fake.did().contains(&"stop".to_string()));
    }
    use super::super::*;
    use super::*;

    fn open_core() -> (Scratch, Arc<Lifecycle>, Arc<Fake>) {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, Some(BASE)), &fake);
        (s, core, fake)
    }

    // `/down` stops the services and they stay stopped; `/services-up` starts them again.
    #[tokio::test]
    async fn down_stops_and_keeps_stopped_until_services_up() {
        let (_s, core, fake) = open_core();
        *fake.running.lock().unwrap() = Some(vec!["web".into(), "api".into(), "api".into()]);
        let down = route(&core, "/down", json!({})).await.unwrap();
        assert_eq!(down.status, 200, "{}", down.body);
        assert_eq!(
            (down.body["ok"].clone(), down.body["stopped"].clone()),
            (json!(true), json!(["api", "web"]))
        );
        assert_eq!(
            down.body["servicesStopped"]["services"],
            json!(["api", "web"])
        );
        assert_eq!(down.body["servicesStopped"]["by"], json!("/down"));
        assert_eq!(down.body["down"], json!(true));
        assert!(fake.did().contains(&"stop".to_string()));
        assert!(core.options().state_dir.join(STOPPED_FILE).exists());
        // Kept stopped: nothing is started, /wait and /run are refused, a second /down stops nothing.
        core.kick();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !fake.did().iter().any(|d| d == "restart" || d == "start"),
            "{:?}",
            fake.did()
        );
        let gate = core.stopped_gate().unwrap();
        assert_eq!(
            (gate.status, gate.body["stopped"].clone()),
            (503, json!(true))
        );
        let again = route(&core, "/down", json!({})).await.unwrap();
        assert_eq!(
            (
                again.body["already"].clone(),
                again.body["stoppedBefore"].clone()
            ),
            (json!(true), json!(["api", "web"]))
        );
        // A daemon that replaces this one leaves them stopped too.
        let next = make(core.options().clone(), &fake);
        assert!(next.st().stopped.is_some() && next.st().down);
        // Started again, waited for.
        let up = route(&core, "/services-up", json!({ "wait": true }))
            .await
            .unwrap();
        assert_eq!(
            (
                up.status,
                up.body["ok"].clone(),
                up.body["started"]["ok"].clone()
            ),
            (200, json!(true), json!(true)),
            "{}",
            up.body
        );
        assert!(up.body.get("servicesStopped").is_none() && up.body.get("down").is_none());
        assert!(!core.options().state_dir.join(STOPPED_FILE).exists());
        assert!(core.stopped_gate().is_none());
        // Not stopped: nothing is done.
        let none = route(&core, "/services-up", json!({})).await.unwrap();
        assert_eq!(
            (none.body["already"].clone(), none.body["ok"].clone()),
            (json!(true), json!(true))
        );
    }

    // A stop that fails leaves the daemon as it was; a caller's own up after /down ends the stop.
    #[tokio::test]
    async fn a_failed_stop_is_undone_and_a_callers_up_ends_the_stop() {
        let (_s, core, fake) = open_core();
        *fake.stop_fails.lock().unwrap() = Some("api-1".into());
        let failed = route(&core, "/down", json!({})).await.unwrap();
        assert_eq!(failed.status, 500);
        assert!(
            failed.body["error"]
                .as_str()
                .unwrap()
                .starts_with("api-1 would not stop"),
            "{}",
            failed.body
        );
        assert!(core.st().stopped.is_none());
        *fake.stop_fails.lock().unwrap() = None;
        assert_eq!(route(&core, "/down", json!({})).await.unwrap().status, 200);
        let said = core.callers_up(true, None);
        assert_eq!(
            (said["awaited"].clone(), said["ready"].clone()),
            (json!(false), json!(true))
        );
        assert!(core.st().stopped.is_none() && !core.st().down);
    }

    // Only on an open workspace.
    // An up asked while a down is still stopping the services waits for it and then starts them: both complete, in
    // order (found live: the up arrived during a slow down and api was never started again).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_up_during_a_down_in_flight_runs_after_it() {
        let (_s, core, fake) = open_core();
        let down = {
            let core = core.clone();
            tokio::spawn(async move { core.stop_down().await })
        };
        let up = {
            let core = core.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                core.services_up(true).await
            })
        };
        let (down, up) = (down.await.unwrap(), up.await.unwrap());
        assert_eq!(down.status, 200);
        assert_eq!(up.status, 200);
        let did = fake.did();
        let stopped = did.iter().position(|d| d == "stop").expect("stopped");
        let started = did
            .iter()
            .rposition(|d| d == "restart" || d == "start")
            .expect("started again");
        assert!(stopped < started, "{did:?}");
        assert!(core.st().stopped.is_none(), "not left stopped");
    }
}
