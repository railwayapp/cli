//! Seal and unseal, the seal's holders, the close, a take's manifest and its check, the quiet seal, and the start
//! after a seal.
//!
//! A seal, in order: wait for requests in flight and the build in hand; flush; wait for no git lock; take the
//! snapshot commit; freeze the workload (stores made durable first) or stop it; write the manifest; set `sealed`;
//! `sync` as the seal's last write of its own; then the take's manifest. Holders are counted by token. Under a seal
//! with a quiet directory (a tmpfs) kept replies and holder changes go there and reach the disk at the unseal.

use super::super::base::js;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::types::LockState;
use super::{
    Lifecycle, LifecycleError, Obj, Outcome, Reply, START_AGAIN_MS, StepTimer, body_obj,
    first_line, iso, now_ms, safe_id,
};
use crate::commands::stack_engine::base::file::write_private;

/// A seal's holder that named a token holds for this long unless it says otherwise (`SEAL_HOLDER_MS`)…
pub const SEAL_HOLDER_MS: u64 = 15 * 60_000;
/// …and never longer than this (`SEAL_HOLDER_MAX_MS`).
pub const SEAL_HOLDER_MAX_MS: u64 = 60 * 60_000;
/// How many replies are kept (`KEPT_REPLIES.count`).
pub const KEPT_REPLIES: usize = 400;

/// One take of this disk that seals: a clone's or a named save's (`Take`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Take {
    pub kind: String,
    pub token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stores: Option<Vec<String>>,
}

/// A take as a request gives it, or why it is not one.
pub fn take_of(body: &Value) -> Result<Take, LifecycleError> {
    let kind = body.get("kind").and_then(Value::as_str);
    if !matches!(kind, Some("clone") | Some("named")) {
        return Err("a take's kind is clone or named".into());
    }
    let token = body.get("token").and_then(Value::as_str).unwrap_or("");
    if token.is_empty() || token.len() > 80 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("a take's token is 1 to 80 letters and digits".into());
    }
    let stores = match body.get("stores") {
        None => None,
        Some(Value::Array(paths)) if paths.len() <= 50 => {
            let mut out = vec![];
            for path in paths {
                let ok = path.as_str().filter(|p| {
                    p.starts_with('/')
                        && (2..=401).contains(&p.chars().count())
                        && !p
                            .chars()
                            .any(|c| matches!(c, '\0' | '\n' | '\'' | '"' | '`' | '$' | '\\'))
                });
                match ok {
                    Some(p) => out.push(p.to_string()),
                    None => return Err("a take's stores are absolute paths".into()),
                }
            }
            Some(out)
        }
        Some(_) => return Err("a take's stores are absolute paths".into()),
    };
    Ok(Take {
        kind: kind.unwrap_or_default().to_string(),
        token: token.to_string(),
        stores,
    })
}

/// A holder of the seal: who, since when, until when (a holder with no token has no time).
#[derive(Debug, Clone, PartialEq)]
pub struct Holder {
    pub by: String,
    pub since: i64,
    pub until: Option<i64>,
}

/// A holder whose time ran out.
#[derive(Debug, Clone, PartialEq)]
pub struct Lapsed {
    pub token: String,
    pub by: String,
    pub at: i64,
}

/// `/seal`'s body as the route reads it.
#[derive(Debug, Clone, Default)]
pub struct SealAsk {
    pub wait_ms: Option<u64>,
    pub token: Option<String>,
    pub by: Option<String>,
    pub for_ms: Option<u64>,
    pub take: Option<Take>,
}

/// `/unseal`'s body as the route reads it; `lapse` is the daemon's own (the last holder's time ran out).
#[derive(Debug, Clone, Default)]
pub struct UnsealAsk {
    pub wait: bool,
    pub token: Option<String>,
    pub lapse: bool,
}

fn s(text: impl Into<String>) -> Value {
    Value::String(text.into())
}

impl Lifecycle {
    // ---- holders ---------------------------------------------------------------------------------------------

    fn hold_seal(self: &Arc<Self>, token: Option<&str>, by: Option<&str>, for_ms: Option<u64>) {
        let token = safe_id(token.unwrap_or("")).unwrap_or_default();
        let now = now_ms();
        let for_ms = for_ms
            .unwrap_or(SEAL_HOLDER_MS)
            .clamp(1000, SEAL_HOLDER_MAX_MS) as i64;
        {
            let mut st = self.st();
            let at = st.sealers.iter().position(|(t, _)| *t == token);
            let was = at.map(|i| st.sealers[i].1.clone());
            let holder = Holder {
                by: by
                    .map(str::to_string)
                    .or(was.as_ref().map(|w| w.by.clone()))
                    .unwrap_or_else(|| {
                        if token.is_empty() {
                            "an asker that named no token".into()
                        } else {
                            "a take".into()
                        }
                    }),
                since: was.as_ref().map(|w| w.since).unwrap_or(now),
                until: (!token.is_empty()).then_some(now + for_ms),
            };
            match at {
                Some(i) => st.sealers[i].1 = holder,
                None => st.sealers.push((token, holder)),
            }
            self.keep_lock(&mut st, false);
        }
        self.arm_sealers();
    }

    /// Each holder, its token cut to 12 characters.
    pub(crate) fn sealers_said(st: &super::State) -> Value {
        Value::Array(
            st.sealers
                .iter()
                .map(|(token, h)| {
                    let mut row = Obj::new();
                    row.insert("by".into(), s(h.by.clone()));
                    if !token.is_empty() {
                        row.insert(
                            "token".into(),
                            s(token.chars().take(12).collect::<String>()),
                        );
                    }
                    row.insert("since".into(), s(iso(h.since)));
                    if let Some(until) = h.until {
                        row.insert("until".into(), s(iso(until)));
                    }
                    Value::Object(row)
                })
                .collect(),
        )
    }

    /// A timer for the next holder to lapse.
    pub(crate) fn arm_sealers(self: &Arc<Self>) {
        let (epoch, next) = {
            let mut st = self.st();
            st.sealer_epoch += 1;
            (
                st.sealer_epoch,
                st.sealers.iter().filter_map(|(_, h)| h.until).min(),
            )
        };
        let Some(next) = next else { return };
        let me = Arc::downgrade(self);
        let wait = (next - now_ms()).max(0) as u64 + 5;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            if let Some(core) = me.upgrade()
                && core.st().sealer_epoch == epoch
            {
                core.lapse_sealers().await;
            }
        });
    }

    /// Holders whose time ran out go and are said; the last one gone opens the base.
    async fn lapse_sealers(self: &Arc<Self>) {
        let now = now_ms();
        let (gone, open) = {
            let mut st = self.st();
            let mut gone = 0;
            let mut kept = vec![];
            for (token, holder) in std::mem::take(&mut st.sealers) {
                if holder.until.is_some_and(|until| until <= now) {
                    st.lapsed.push(Lapsed {
                        token,
                        by: holder.by,
                        at: now,
                    });
                    if st.lapsed.len() > 10 {
                        st.lapsed.remove(0);
                    }
                    gone += 1;
                } else {
                    kept.push((token, holder));
                }
            }
            st.sealers = kept;
            if gone > 0 {
                self.keep_lock(&mut st, false);
            }
            (gone, st.sealers.is_empty() && st.lock == LockState::Sealed)
        };
        self.arm_sealers();
        if gone > 0 && open {
            Box::pin(self.unseal(UnsealAsk {
                lapse: true,
                ..Default::default()
            }))
            .await;
        }
    }

    // ---- the seal --------------------------------------------------------------------------------------------

    async fn take_manifest(&self, take: &Take, frozen: bool) -> Value {
        match self.hooks.write_take(take, frozen).await {
            None => {
                json!({ "ok": false, "file": "", "reason": "this daemon cannot write a take's manifest: run the shell as before", "totalMs": 0, "stillLookS": 1 })
            }
            Some(Ok(written)) => written,
            Some(Err(error)) => {
                json!({ "ok": false, "file": "", "reason": first_line(&error.0, 200), "totalMs": 0, "stillLookS": 1 })
            }
        }
    }

    fn take_ms(written: &Value) -> Value {
        let mut out = Obj::new();
        for key in ["stillMs", "wholeMs"] {
            if let Some(v) = written.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        out.insert(
            "totalMs".into(),
            written.get("totalMs").cloned().unwrap_or(json!(0)),
        );
        if let Some(v) = written.get("split") {
            out.insert("split".into(), v.clone());
        }
        Value::Object(out)
    }

    fn reopen(&self, reason: String, container: Option<String>, timer: &StepTimer) -> Obj {
        self.set_lock(LockState::Open);
        let mut out = Obj::new();
        out.insert("ok".into(), json!(false));
        // `error` too: a client that reads `error` of a refused answer sees why (the take-check
        // route says both).
        out.insert("error".into(), s(reason.clone()));
        out.insert("reason".into(), s(reason));
        if let Some(container) = container {
            out.insert("container".into(), s(container));
        }
        out.insert("steps".into(), timer.json());
        out
    }

    /// `seal`. Never refuses by status: the answer's `ok` says.
    pub async fn seal(self: &Arc<Self>, ask: SealAsk) -> Obj {
        let entered_at = now_ms();
        let wait_ms = ask.wait_ms.unwrap_or(10 * 60_000);
        if self.lock() == LockState::Sealing {
            self.until(wait_ms, |st| st.lock != LockState::Sealing)
                .await;
        }
        let sealing_wait_ms = now_ms() - entered_at;
        if self.lock() == LockState::Sealed {
            return self.join_seal(&ask, entered_at, sealing_wait_ms).await;
        }
        // The check and the switch to sealing in one hold of the state: two pauses that arrive together cannot both
        // begin one (found reading the code after a four-way fan-out raced on one engine). The one that finds a
        // pause begun waits for it and joins, as one that arrives during a pause does.
        match self.begin_seal() {
            Ok(()) => {}
            Err(LockState::Sealing | LockState::Sealed) => {
                return Box::pin(self.seal(ask)).await;
            }
            Err(lock) => {
                let reason = format!("the workspace is {lock}");
                let mut out = Obj::new();
                out.insert("ok".into(), json!(false));
                out.insert("reason".into(), s(reason.clone()));
                out.insert("error".into(), s(reason));
                return out;
            }
        }
        let mut timer = StepTimer::new();
        let sealed = self.seal_steps(&ask, wait_ms, &mut timer).await;
        let (taken, manifest, freeze, stopped) = match sealed {
            Ok(sealed) => sealed,
            Err(refused) => return refused,
        };
        let written = match &ask.take {
            Some(take) => Some(self.write_take_timed(take, freeze, &mut timer).await),
            None => None,
        };
        let st = self.st();
        let mut out = Obj::new();
        out.insert("ok".into(), json!(true));
        out.insert(
            "manifest".into(),
            serde_json::to_value(&manifest).unwrap_or(Value::Null),
        );
        out.insert("snapshot".into(), taken);
        if freeze {
            out.insert("frozen".into(), json!({ "durable": st.durable }));
        }
        if let Some(fell) = &st.fell_back {
            out.insert("fellBack".into(), s(fell.clone()));
        }
        out.insert("steps".into(), timer.json());
        out.insert("holders".into(), Self::sealers_said(&st));
        let mut parts = Obj::new();
        if freeze && let Some(ms) = &stopped.ms {
            parts.insert("freeze".into(), ms.clone());
        }
        if let Some(written) = written {
            parts.insert("take".into(), Self::take_ms(&written));
            out.insert("take".into(), written);
        }
        parts.insert("seal".into(), json!({ "enteredAt": entered_at, "sealingWaitMs": sealing_wait_ms, "stepsMs": timer.total_ms(), "returnedAt": now_ms() }));
        out.insert("parts".into(), Value::Object(parts));
        out
    }

    /// A seal asked while the workspace is already sealed joins it as another holder.
    async fn join_seal(
        self: &Arc<Self>,
        ask: &SealAsk,
        entered_at: i64,
        sealing_wait_ms: i64,
    ) -> Obj {
        self.hold_seal(ask.token.as_deref(), ask.by.as_deref(), ask.for_ms);
        let frozen = self.st().frozen;
        let written = match &ask.take {
            Some(take) => Some(self.take_manifest(take, frozen).await),
            None => None,
        };
        let st = self.st();
        let mut out = Obj::new();
        out.insert("ok".into(), json!(true));
        out.insert(
            "manifest".into(),
            serde_json::to_value(self.manifest()).unwrap_or(Value::Null),
        );
        out.insert("joined".into(), json!(true));
        if st.frozen {
            out.insert("frozen".into(), json!({ "durable": st.durable }));
        }
        if let Some(fell) = &st.fell_back {
            out.insert("fellBack".into(), s(fell.clone()));
        }
        out.insert("holders".into(), Self::sealers_said(&st));
        let mut parts = Obj::new();
        if let Some(written) = written {
            parts.insert("take".into(), Self::take_ms(&written));
            out.insert("take".into(), written);
        }
        parts.insert("seal".into(), json!({ "enteredAt": entered_at, "sealingWaitMs": sealing_wait_ms, "stepsMs": 0, "returnedAt": now_ms() }));
        out.insert("parts".into(), Value::Object(parts));
        out
    }

    /// The seal's steps once it has begun, up to its sync. `Err` is the answer of a seal given up (the workspace
    /// open again); `Ok` holds the snapshot, the manifest written, whether it froze, and what the stop or freeze said.
    async fn seal_steps(
        self: &Arc<Self>,
        ask: &SealAsk,
        wait_ms: u64,
        timer: &mut StepTimer,
    ) -> Result<(Value, super::ready::Manifest, bool, super::FreezeResult), Obj> {
        self.wait_for_in_hand(wait_ms, timer).await?;
        let taken = self.quiet_and_snapshot(timer).await?;
        let (freeze, stopped) = self.stop_or_freeze(timer).await?;
        let manifest = self.write_sealed_manifest(&taken, timer).await?;
        {
            let mut st = self.st();
            if freeze {
                self.set_frozen(&mut st, true);
            } else {
                self.set_down(&mut st, true);
            }
            st.restarted = None;
        }
        self.hooks.forget_check();
        self.set_lock(LockState::Sealed);
        self.hold_seal(ask.token.as_deref(), ask.by.as_deref(), ask.for_ms);
        // The sync is the seal's LAST write of its own: the lock file, its kind and holder are on the disk first.
        self.hooks.sync();
        timer.did("sync");
        Ok((taken, manifest, freeze, stopped))
    }

    /// Waits for the requests in flight, the build in hand and a production run to end.
    async fn wait_for_in_hand(&self, wait_ms: u64, timer: &mut StepTimer) -> Result<(), Obj> {
        // What is in hand as counted now (http.rs's requests, the generation), not as last pulled.
        self.pull();
        let waited_for = {
            let mut st = self.st();
            st.seal_wait_since = Some(now_ms());
            Self::in_hand(&st)
        };
        self.hooks.pause_production();
        let free = self
            .until(wait_ms, |st| {
                st.in_flight == 0 && st.building.is_none() && st.production_run.is_none()
            })
            .await;
        let still = {
            let mut st = self.st();
            st.seal_wait_since = None;
            Self::in_hand(&st)
        };
        if !free {
            let reason = format!(
                "{} did not finish in {} s: the seal was given up and the workspace is open",
                still.unwrap_or_else(|| "a request".into()),
                (wait_ms as f64 / 1000.0).round() as u64
            );
            return Err(self.reopen(reason, None, timer));
        }
        timer.did(match &waited_for {
            Some(w) => format!("requests in flight and the build in hand (waited for: {w})"),
            None => "requests in flight and the build in hand".into(),
        });
        Ok(())
    }

    /// Ends the production set beside the dev servers, flushes, waits out git's locks and takes the snapshot.
    async fn quiet_and_snapshot(&self, timer: &mut StepTimer) -> Result<Value, Obj> {
        // A seal builds nothing and changes no mode; a production set that is up beside the dev servers is taken
        // down first: Docker's state is not vouched for in a clone, and the stores it shares are about to stop.
        if self.hooks.end_beside().await {
            timer.did("the production set beside the dev servers taken down");
        }
        if let Some(g) = self.hooks.flush().await {
            let mut st = self.st();
            st.generation = st.generation.max(g);
        }
        timer.did("flush");
        let root = self.opts.root.clone();
        let unlocked = self
            .until(10_000, |_| super::ready::git_locks(&root).is_empty())
            .await;
        if !unlocked {
            let first = super::ready::git_locks(&root)
                .into_iter()
                .next()
                .unwrap_or_default();
            let prefix = format!("{}/", root.display());
            return Err(self.reopen(
                format!("a git process holds {}", first.replace(&prefix, "")),
                None,
                timer,
            ));
        }
        let taken = self.hooks.take_snapshot().await;
        let generation = self.st().generation;
        self.snapshot_taken(&taken, generation);
        timer.did("snapshot");
        if let Some(error) = taken.get("error").and_then(Value::as_str) {
            return Err(self.reopen(
                format!("the work in progress could not be committed ({error})"),
                None,
                timer,
            ));
        }
        self.st().since_seal.clear();
        Ok(taken)
    }

    /// Freezes the workload when it can, else stops it; a freeze that cannot make every store durable falls back to
    /// a stop. `Ok` says whether it froze.
    async fn stop_or_freeze(
        &self,
        timer: &mut StepTimer,
    ) -> Result<(bool, super::FreezeResult), Obj> {
        let mut freeze = self.hooks.can_freeze();
        let mut stopped = if freeze {
            match self.hooks.freeze_services().await {
                Ok(f) => f,
                Err(e) => super::FreezeResult {
                    ok: false,
                    container: Some(e.into()),
                    ..Default::default()
                },
            }
        } else {
            self.stop_now().await
        };
        let fell_back = if freeze && !stopped.not_durable.is_empty() {
            let said = format!(
                "not frozen: {}. The workload was stopped and removed instead, as a stop seal does",
                stopped.not_durable.join("; ")
            );
            timer.did(format!("freeze: {said}"));
            // The stop that follows removes these containers whatever the thaw did.
            let _ = self.hooks.thaw_services().await;
            freeze = false;
            stopped = self.stop_now().await;
            Some(said)
        } else {
            None
        };
        self.st().fell_back = fell_back;
        timer.did(if freeze {
            let durable = stopped.durable.join("; ");
            format!(
                "freeze the workload containers (the stores made durable first: {})",
                if durable.is_empty() { "none" } else { &durable }
            )
        } else {
            "stop and remove the workload containers".into()
        });
        if !stopped.ok {
            if freeze {
                // Best effort: the seal is given up either way, and the unfreeze's failure shows in the next state.
                let _ = self.hooks.thaw_services().await;
            }
            let reason = format!(
                "{} would not {}{}",
                stopped
                    .container
                    .clone()
                    .unwrap_or_else(|| "a container".into()),
                if freeze { "freeze" } else { "stop" },
                stopped
                    .detail
                    .as_ref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            );
            return Err(self.reopen(reason, stopped.container.clone(), timer));
        }
        self.st().durable = if freeze {
            stopped.durable.clone()
        } else {
            vec![]
        };
        Ok((freeze, stopped))
    }

    /// Writes the sealed workspace's manifest: this machine, the branch and HEAD, the generation, the time.
    async fn write_sealed_manifest(
        &self,
        taken: &Value,
        timer: &mut StepTimer,
    ) -> Result<super::ready::Manifest, Obj> {
        let head =
            super::ready::git(&self.opts.root, &["rev-parse", "-q", "--verify", "HEAD"]).await;
        let mut manifest = self.manifest();
        if let Some(machine) = &self.opts.machine {
            manifest.machine_id = Some(machine.id.clone());
        }
        manifest.branch = taken
            .get("branch")
            .and_then(Value::as_str)
            .map(str::to_string);
        if head.ok {
            manifest.head = Some(head.out.clone());
        }
        manifest.generation = Some(self.st().generation);
        manifest.sealed_at = Some(iso(now_ms()));
        if let Err(error) = self.write_manifest(&manifest) {
            return Err(self.reopen(
                format!("the manifest could not be written ({error})"),
                None,
                timer,
            ));
        }
        if let Some(machine) = &self.opts.machine {
            self.hooks.record_turns_at_save(&machine.id);
        }
        timer.did("manifest");
        Ok(manifest)
    }

    /// The take's manifest, written after the seal, and the step said with its times.
    async fn write_take_timed(&self, take: &Take, freeze: bool, timer: &mut StepTimer) -> Value {
        let written = self.take_manifest(take, freeze).await;
        let ok = written.get("ok").and_then(Value::as_bool).unwrap_or(false);
        timer.did(if ok {
            format!(
                "the take's manifest ({}: still {} ms, syncs and manifest {} ms)",
                written
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .rsplit('/')
                    .next()
                    .unwrap_or(""),
                written
                    .get("stillMs")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "?".into()),
                written
                    .get("wholeMs")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "?".into()),
            )
        } else {
            format!(
                "the take's manifest (NOT written: {})",
                written.get("reason").and_then(Value::as_str).unwrap_or("")
            )
        });
        written
    }

    async fn stop_now(&self) -> super::FreezeResult {
        match self.hooks.stop_services().await {
            None => super::FreezeResult {
                ok: true,
                ..Default::default()
            },
            Some(Ok(r)) => super::FreezeResult {
                ok: r.ok,
                container: r.container,
                detail: r.detail,
                ..Default::default()
            },
            Some(Err(e)) => super::FreezeResult {
                ok: false,
                container: Some(e.into()),
                ..Default::default()
            },
        }
    }

    // ---- the unseal ------------------------------------------------------------------------------------------

    /// `unseal`: open at once; the services are started again behind the answer unless `wait`.
    pub async fn unseal(self: &Arc<Self>, ask: UnsealAsk) -> Obj {
        let token = safe_id(ask.token.as_deref().unwrap_or("")).unwrap_or_default();
        if let Some(refused) = self.release_seal(&ask, &token) {
            return refused;
        }
        self.arm_sealers();
        {
            let mut st = self.st();
            if !st.sealers.is_empty() {
                self.keep_lock(&mut st, false);
                let mut out = Obj::new();
                out.insert("ok".into(), json!(true));
                out.insert("stillSealed".into(), json!(true));
                out.insert("holders".into(), Self::sealers_said(&st));
                return out;
            }
        }
        let mut timer = StepTimer::new();
        if self.st().frozen {
            self.thaw_on_unseal(&mut timer).await;
        }
        let changed: Vec<String> = {
            let mut st = self.st();
            let changed = st.since_seal.iter().cloned().collect();
            st.since_seal.clear();
            changed
        };
        self.set_lock(LockState::Open);
        let healing = {
            let mut st = self.st();
            st.last_work = now_ms();
            st.wanted = st.wanted.max(st.generation);
            st.start_tries = 0;
            st.start_failed = None;
            if st.down
                && st
                    .failure
                    .as_ref()
                    .is_some_and(|f| f.generation <= st.generation)
            {
                self.clear_failure(&mut st);
            }
            st.thawed
        };
        self.kick();
        self.write_related_owed();
        self.wake();
        timer.did("open");
        let mut started = json!({ "ok": false, "pending": true });
        if ask.wait {
            self.until(30 * 60_000, |st| {
                st.building.is_none() && (!st.down || st.failure.is_some())
            })
            .await;
            let st = self.st();
            started = match &st.restarted {
                Some(outcome) => serde_json::to_value(outcome).unwrap_or(Value::Null),
                None => json!({ "ok": !st.down }),
            };
            drop(st);
            timer.did(if healing {
                "wait for the thawed containers' health"
            } else {
                "start services"
            });
        }
        let mut out = Obj::new();
        out.insert("ok".into(), json!(true));
        out.insert("started".into(), started);
        if !changed.is_empty() {
            out.insert("changedWhileSealed".into(), json!(changed));
        }
        out.insert("steps".into(), timer.json());
        out
    }

    /// Lets go of the asker's hold on the seal (none for a lapse). `Some` is the refusal:
    /// a holder whose time ran out, a workspace not sealed, or a seal held by others.
    fn release_seal(&self, ask: &UnsealAsk, token: &str) -> Option<Obj> {
        let mut st = self.st();
        if !token.is_empty()
            && let Some(ran_out) = st.lapsed.iter().find(|row| row.token == token)
        {
            let mut out = Obj::new();
            out.insert("ok".into(), json!(false));
            out.insert("lapsed".into(), json!(true));
            out.insert("reason".into(), s(format!("this holder's time ran out at {} and it was released then: the base may have been opened under its take since, which is not vouched for by this seal", iso(ran_out.at))));
            out.insert("holders".into(), Self::sealers_said(&st));
            return Some(out);
        }
        if st.lock != LockState::Sealed {
            let mut out = Obj::new();
            out.insert("ok".into(), json!(false));
            out.insert(
                "reason".into(),
                s(format!("the workspace is {}, not sealed", st.lock)),
            );
            return Some(out);
        }
        if !ask.lapse && !st.sealers.is_empty() {
            match st.sealers.iter().position(|(t, _)| *t == token) {
                None => {
                    let n = st.sealers.len();
                    let names: Vec<String> = st.sealers.iter().map(|(_, h)| h.by.clone()).collect();
                    let mut out = Obj::new();
                    out.insert("ok".into(), json!(false));
                    out.insert("reason".into(), s(format!(
                        "the seal is held by {} ({}): it is not this asker's to lift; each lifts its own, or its time runs out",
                        if n == 1 { "another take".to_string() } else { format!("{n} other takes") },
                        names.join(", ")
                    )));
                    out.insert("holders".into(), Self::sealers_said(&st));
                    return Some(out);
                }
                Some(i) => {
                    st.sealers.remove(i);
                }
            }
        }
        None
    }

    /// Unfreezes the workload of a freeze seal; a failed or partial thaw leaves the services to be started again.
    async fn thaw_on_unseal(&self, timer: &mut StepTimer) {
        let thawed = match self.hooks.thaw_services().await {
            None => super::ThawResult {
                ok: true,
                ..Default::default()
            },
            Some(Ok(t)) => t,
            Some(Err(e)) => super::ThawResult {
                ok: false,
                missing: vec![],
                detail: Some(e.into()),
            },
        };
        timer.did(format!(
            "unfreeze the workload containers{}{}",
            if thawed.missing.is_empty() {
                String::new()
            } else {
                format!(
                    " (not running afterwards: {}: the services are started again)",
                    thawed.missing.join(", ")
                )
            },
            if thawed.ok {
                String::new()
            } else {
                format!(
                    " (FAILED: {}: the services are started again)",
                    thawed.detail.clone().unwrap_or_else(|| "unknown".into())
                )
            }
        ));
        let mut st = self.st();
        st.thawed = thawed.ok && thawed.missing.is_empty() && self.hooks.can_heal();
        if !thawed.ok || !thawed.missing.is_empty() || st.thawed {
            self.set_down(&mut st, true);
        }
        self.set_frozen(&mut st, false);
    }

    // ---- the start after a seal (the restart branch of `pump`) -----------------------------------------------

    /// Starts the services again when the workspace is open and down with no failure on record; otherwise hands
    /// the pump to the builder.
    pub(crate) fn kick(self: &Arc<Self>) {
        let start = {
            let mut st = self.st();
            if !Self::may_build(&st) || st.building.is_some() {
                None
            } else if st.down && st.failure.is_none() {
                let generation = st.generation;
                st.building = Some(generation);
                // Anything but the wait for health after a thaw makes or replaces containers: what was probed then
                // is not these.
                st.thaw_probed = None;
                st.lag_read = None;
                let healing = st.thawed && self.hooks.can_heal();
                Some((generation, healing, st.starting_copy))
            } else {
                None
            }
        };
        let Some((generation, healing, copy)) = start else {
            self.hooks.pump();
            return;
        };
        // Counted as a build: every start that is not a sync is one (`/state`'s `builds.started`).
        self.hooks.count_build();
        let core = self.clone();
        tokio::spawn(async move {
            let outcome = core.start_outcome(healing, copy).await;
            if healing && !outcome.ok {
                {
                    let mut st = core.st();
                    st.building = None;
                    st.thawed = false;
                }
                core.kick();
                return;
            }
            {
                // One turn: a waiter that sees the start ended also sees how (`restarted`).
                let mut st = core.st();
                st.building = None;
                st.thawed = false;
                // The health came back after a thaw: which containers the daemon's own probes passed, and when,
                // for `/state.health`.
                if healing
                    && outcome.ok
                    && let Some(checked) = outcome.checked.clone().filter(|c| !c.is_empty())
                {
                    st.thaw_probed = Some((now_ms(), checked));
                }
                if !outcome.superseded {
                    st.restarted = Some(outcome.clone());
                    if st.starting_copy {
                        st.rebind_start_tries += 1;
                    }
                }
                if outcome.ok {
                    core.set_down(&mut st, false);
                    st.start_failed = None;
                    st.start_tries = 0;
                    st.starting_copy = false;
                    st.last_work = now_ms();
                }
            }
            core.settle(generation, &outcome);
            if !outcome.ok {
                let again = {
                    let mut st = core.st();
                    st.start_tries += 1;
                    let again = START_AGAIN_MS.get(st.start_tries - 1).copied();
                    let lines = outcome.lines.clone().unwrap_or_default();
                    let cut = lines.len().saturating_sub(6);
                    let mut said = Obj::new();
                    said.insert("generation".into(), json!(generation));
                    said.insert("at".into(), s(iso(now_ms())));
                    said.insert("tries".into(), json!(st.start_tries));
                    if let Some(service) = &outcome.service {
                        said.insert("service".into(), s(service.clone()));
                    }
                    said.insert("lines".into(), json!(lines[cut..].to_vec()));
                    // What kind of failure (`failure_kind`), for a server to word it.
                    said.insert("kind".into(), json!(super::failure_kind(&lines)));
                    if let Some(again) = again {
                        said.insert("againInMs".into(), json!(again));
                    }
                    st.start_failed = Some(Value::Object(said));
                    st.start_epoch += 1;
                    again.map(|ms| (ms, st.start_epoch))
                };
                if let Some((ms, epoch)) = again {
                    let me = Arc::downgrade(&core);
                    tokio::spawn(async move {
                        // A test waits a hundredth of it (the said `againInMs` is the real one).
                        let ms = if cfg!(test) { ms / 100 } else { ms };
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        if let Some(core) = me.upgrade()
                            && core.st().start_epoch == epoch
                        {
                            core.retry_start(generation);
                        }
                    });
                }
            }
            core.wake();
            core.kick();
        });
    }

    /// The retry of a start that failed.
    pub(crate) fn retry_start(self: &Arc<Self>, generation: u64) {
        {
            let mut st = self.st();
            if !st.down || st.lock != LockState::Open || st.building.is_some() {
                return;
            }
            if st
                .failure
                .as_ref()
                .is_some_and(|f| f.generation <= generation)
            {
                self.clear_failure(&mut st);
            }
        }
        self.kick();
    }

    async fn start_outcome(&self, healing: bool, copy: bool) -> Outcome {
        let flat = |r: Result<Outcome, LifecycleError>| r.unwrap_or_else(Outcome::failed);
        if healing {
            return flat(self.hooks.health_back().await);
        }
        if copy && let Some(r) = self.hooks.start_copy().await {
            return flat(r);
        }
        // `None`: no start is hooked in (a daemon that is shutting down), and there is nothing to start.
        flat(
            self.hooks
                .restart_services()
                .await
                .unwrap_or_else(|| Ok(Outcome::ok())),
        )
    }

    // ---- replies under a quiet seal --------------------------------------------------------------------------

    fn replies_dir(&self) -> PathBuf {
        self.opts.state_dir.join("replies")
    }

    fn keep_on_disk(&self, key: &str, answer: &Value) {
        let dir = self.replies_dir();
        if write_private(&dir.join(format!("{key}.json")), answer.to_string()).is_err() {
            return;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut names: Vec<(std::time::SystemTime, PathBuf)> = read
            .flatten()
            .map(|e| {
                (
                    e.metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH),
                    e.path(),
                )
            })
            .collect();
        if names.len() <= KEPT_REPLIES {
            return;
        }
        names.sort();
        let extra = names.len() - KEPT_REPLIES;
        for (_, path) in names.into_iter().take(extra) {
            // Kept replies past the limit: one that cannot be removed is only an old reply kept longer.
            let _ = std::fs::remove_file(path);
        }
    }

    /// At the unseal, what was answered under the quiet seal reaches the disk.
    pub(crate) fn write_held_replies(&self) {
        let aside = self.opts.quiet_dir.as_ref().map(|d| d.join("replies"));
        let mut held = std::mem::take(&mut self.st().held_replies);
        if let Some(aside) = &aside
            && let Ok(read) = std::fs::read_dir(aside)
        {
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(key) = name.strip_suffix(".json") else {
                    continue;
                };
                if held.iter().any(|(k, _)| k == key) {
                    continue;
                }
                if let Some(answer) = std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                {
                    held.push((key.to_string(), answer));
                }
            }
        }
        for (key, answer) in &held {
            self.keep_on_disk(key, answer);
        }
        if let Some(aside) = aside {
            // The quiet directory is a scratch copy; what it held was written to the disk just above.
            let _ = std::fs::remove_dir_all(aside);
        }
    }
}

// ---- routes --------------------------------------------------------------------------------------------------

/// `POST /seal`. A take that is not one is refused before anything is sealed.
pub async fn seal_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    let b = body_obj(&body);
    let take = match b.get("take") {
        None => None,
        Some(given) => match take_of(given) {
            Ok(take) => Some(take),
            Err(error) => {
                let mut rest = Obj::new();
                rest.insert("ok".into(), json!(false));
                rest.insert("reason".into(), s(error));
                return Reply::ok(Value::Object(core.with_where(rest)));
            }
        },
    };
    let wait = js::number(b.get("waitSec"));
    let for_sec = js::number(b.get("forSec"));
    let ask = SealAsk {
        wait_ms: (wait > 0.0).then_some((wait * 1000.0) as u64),
        token: b
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        by: b
            .get("by")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(|t| t.chars().take(80).collect()),
        for_ms: (for_sec > 0.0).then_some((for_sec * 1000.0) as u64),
        take,
    };
    let at = core.where_obj();
    let sealed = core.seal(ask).await;
    Reply::ok(Value::Object(Lifecycle::with_where_at(at, sealed)))
}

/// `POST /unseal`.
pub async fn unseal_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    let b = body_obj(&body);
    let ask = UnsealAsk {
        wait: b.get("wait") == Some(&json!(true)),
        token: b
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        lapse: false,
    };
    let at = core.where_obj();
    let lifted = core.unseal(ask).await;
    Reply::ok(Value::Object(Lifecycle::with_where_at(at, lifted)))
}

/// `POST /adopt-check { kind, token, stores? }`: the source's after-check of one take.
pub async fn take_check_route(core: &Arc<Lifecycle>, body: Value) -> Reply {
    let at = core.where_obj();
    let answer = match take_of(&body) {
        Err(error) => json!({ "ok": false, "error": error }),
        Ok(take) => match core.hooks.check_take(&take).await {
            None => {
                json!({ "ok": false, "error": "this daemon cannot check a take: run the shell as before" })
            }
            Some(Ok(checked)) => {
                let mut out = checked.reply.clone();
                out.entry("ok").or_insert(json!(checked.ok));
                Value::Object(out)
            }
            Some(Err(error)) => json!({ "ok": false, "error": first_line(&error.0, 200) }),
        },
    };
    Reply::ok(Value::Object(Lifecycle::with_where_at(
        at,
        answer.as_object().cloned().unwrap_or_default(),
    )))
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::super::*;
    use super::*;
    use std::sync::atomic::Ordering;

    fn holders(core: &Arc<Lifecycle>) -> Vec<String> {
        let st = core.st();
        st.sealers
            .iter()
            .map(|(t, h)| format!("{}:{}", h.by, t))
            .collect()
    }

    // "seal: a container that will not stop reopens the lock and is named; …".
    #[tokio::test]
    async fn a_container_that_will_not_stop_reopens_the_lock() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        *fake.stop_fails.lock().unwrap() = Some("sampleapp-db-1".into());
        let core = make(options(&s, Some(BASE)), &fake);
        let refused = core.seal(Default::default()).await;
        assert_eq!(
            (
                refused["ok"].clone(),
                refused["container"].clone(),
                core.lock()
            ),
            (json!(false), json!("sampleapp-db-1"), LockState::Open)
        );
        assert!(
            refused["reason"]
                .as_str()
                .unwrap()
                .contains("sampleapp-db-1 would not stop")
        );
        assert!(core.gate_edit_or_run(false).await.is_ok(), "open again");
    }

    // "a seal that has to wait says what it waits for …; a wait that runs out reopens with the reason".
    #[tokio::test]
    async fn a_seal_waits_for_what_is_in_hand_and_says_so() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, Some(BASE)), &fake);
        core.begin_build(1);
        let sealing = {
            let core = core.clone();
            tokio::spawn(async move { core.seal(Default::default()).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let during = core.state();
        assert_eq!(during["lock"], json!("sealing"));
        let waiting = during["sealing"]["waitingFor"].as_str().unwrap();
        assert!(
            waiting.contains("generation 1"),
            "names the build it waits for: {waiting}"
        );
        assert!(
            during["sealing"]["forMs"]
                .as_i64()
                .is_some_and(|ms| ms >= 0)
        );
        core.settle(1, &Outcome::ok());
        assert_eq!(sealing.await.unwrap()["ok"], json!(true));
        assert_eq!(
            (core.lock(), core.state().get("sealing")),
            (LockState::Sealed, None)
        );
        core.unseal(UnsealAsk {
            wait: true,
            ..Default::default()
        })
        .await;
        // A command through /run: named, and the caller's bound ends the wait and reopens.
        let flight = core.gate_edit_or_run(true).await.ok().unwrap();
        let gave_up = core
            .seal(SealAsk {
                wait_ms: Some(400),
                ..Default::default()
            })
            .await;
        assert_eq!(
            (gave_up["ok"].clone(), core.lock()),
            (json!(false), LockState::Open)
        );
        assert!(
            gave_up["reason"].as_str().unwrap().contains("/run"),
            "{gave_up:?}"
        );
        drop(flight);
        assert_eq!(core.seal(Default::default()).await["ok"], json!(true));
    }

    // The freezing seal (the daemon's default): the stores are made durable before the
    // freeze, a successor keeps the frozen state and only thaws, a container that died frozen is started again, a
    // freeze that does not take reopens, and a store that cannot be made durable falls back to the stop.
    #[tokio::test]
    async fn the_freezing_seal() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        fake.freeze.store(true, Ordering::SeqCst);
        let opts = options(&s, Some("the-base"));
        let durable = json!({ "durable": ["db: postgres: CHECKPOINT", "cache: redis: SAVE"] });
        let first = make(opts.clone(), &fake);
        let sealed = first.seal(Default::default()).await;
        assert_eq!(sealed["frozen"], durable);
        let lock = json_at(&s.state.join("lock.json"));
        assert_eq!(
            (
                lock["lock"].clone(),
                lock["kind"].clone(),
                lock["frozen"].clone(),
                lock["down"].clone()
            ),
            (json!("sealed"), json!("freeze"), json!(true), json!(false))
        );
        // A successor comes back frozen, with what was made durable; its unseal thaws and starts nothing.
        let third = make(opts.clone(), &fake);
        assert_eq!(third.lock(), LockState::Sealed);
        assert_eq!(
            (third.state()["frozen"].clone(), third.state().get("down")),
            (durable, None)
        );
        let wait = || UnsealAsk {
            wait: true,
            ..Default::default()
        };
        third.unseal(wait()).await;
        assert_eq!(
            (third.lock(), fake.did()),
            (
                LockState::Open,
                vec!["freeze".to_string(), "thaw".to_string()]
            )
        );
        assert!(!s.state.join("lock.json").exists());
        let last3 = || fake.did()[fake.did().len() - 3..].to_vec();
        // A container that died while frozen: the services are started again.
        third.seal(Default::default()).await;
        *fake.missing.lock().unwrap() = vec!["cache-1".into()];
        third.unseal(wait()).await;
        assert_eq!(last3(), ["freeze", "thaw", "restart"]);
        fake.missing.lock().unwrap().clear();
        // A freeze that does not take: thawed again, open, the container named.
        fake.fail_freeze.store(true, Ordering::SeqCst);
        let refused = third.seal(Default::default()).await;
        assert_eq!(
            (
                refused["ok"].clone(),
                refused["container"].clone(),
                third.lock()
            ),
            (json!(false), json!("api-1"), LockState::Open)
        );
        fake.fail_freeze.store(false, Ordering::SeqCst);
        // A store that cannot be made durable: the whole workload falls back to the stop, and that is said.
        *fake.not_durable.lock().unwrap() = vec!["cache could not be made durable".into()];
        let fell = third.seal(Default::default()).await;
        assert_eq!(
            (fell["ok"].clone(), fell.get("frozen")),
            (json!(true), None)
        );
        assert_eq!(last3(), ["freeze", "thaw", "stop"]);
        assert!(
            fell["fellBack"].as_str().unwrap().contains("cache"),
            "{fell:?}"
        );
        assert!(third.state()["sealFellBack"].is_string());
        fake.not_durable.lock().unwrap().clear();
        assert_eq!(third.unseal(wait()).await["ok"], json!(true));
        assert_eq!(fake.did().last().unwrap(), "restart");
        // The stop kind: stopped, down.
        fake.freeze.store(false, Ordering::SeqCst);
        let stopped = third.seal(SealAsk::default()).await;
        assert_eq!(
            (stopped.get("frozen"), fake.did().last().unwrap().as_str()),
            (None, "stop")
        );
    }

    // "an unseal's start is finished by somebody: one that fails is said in /state (startFailed) and tried again
    // by itself; a failure on record does not keep an unseal or a new daemon from making the start".
    #[tokio::test]
    async fn an_unseals_start_is_finished_by_somebody() {
        assert_eq!(START_AGAIN_MS, [10_000, 60_000]);
        let s = scratch();
        let fake = Arc::new(Fake::default());
        fake.restart_fails.store(true, Ordering::SeqCst);
        let core = make(options(&s, Some(BASE)), &fake);
        core.seal(Default::default()).await;
        let lifted = core.unseal(Default::default()).await;
        assert_eq!(lifted["started"], json!({ "ok": false, "pending": true }));
        assert!(core.until(2000, |st| st.start_failed.is_some()).await);
        let failed = core.state()["startFailed"].clone();
        assert_eq!(
            (
                failed["tries"].clone(),
                failed["againInMs"].clone(),
                failed["lines"].clone()
            ),
            (
                json!(1),
                json!(10_000),
                json!(["sampleapp is not running here any more: not applying the change."])
            )
        );
        assert_eq!(core.state()["down"], json!(true));
        // The retry, asked for now rather than in ten seconds.
        fake.restart_fails.store(false, Ordering::SeqCst);
        core.retry_start(core.generation());
        assert!(core.until(2000, |st| !st.down).await);
        assert_eq!(core.state().get("startFailed"), None);
        // A failure on record from before the seal does not keep the unseal's start from being made.
        core.settle(core.generation(), &Outcome::failed("an earlier failure"));
        core.seal(Default::default()).await;
        assert_eq!(
            core.unseal(UnsealAsk {
                wait: true,
                ..Default::default()
            })
            .await["started"]["ok"],
            json!(true)
        );
        // A new daemon on a disk whose lock says open and down: it makes the start.
        fake.restart_fails.store(true, Ordering::SeqCst);
        core.seal(Default::default()).await;
        core.unseal(UnsealAsk {
            wait: true,
            ..Default::default()
        })
        .await;
        assert_eq!(core.state()["down"], json!(true));
        fake.restart_fails.store(false, Ordering::SeqCst);
        let successor = make(options(&s, Some(BASE)), &fake);
        assert!(
            successor.until(2000, |st| !st.down).await,
            "the successor finished the start"
        );
    }

    // Two pauses that arrive together: the check and the switch to sealing are one hold of the state, so only one
    // begins a seal and the other joins it; a refused pause says `error` as well as `reason`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_pauses_at_once_begin_one_seal_and_a_refusal_says_error() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, Some(BASE)), &fake);
        assert_eq!(core.begin_seal(), Ok(()));
        assert_eq!(
            core.begin_seal(),
            Err(LockState::Sealing),
            "a second begin finds the first"
        );
        core.set_lock(LockState::Open);
        let (a, b) = (core.clone(), core.clone());
        let one = tokio::spawn(async move {
            a.seal(SealAsk {
                token: Some("one".into()),
                ..Default::default()
            })
            .await
        });
        let two = tokio::spawn(async move {
            b.seal(SealAsk {
                token: Some("two".into()),
                ..Default::default()
            })
            .await
        });
        let (one, two) = (one.await.unwrap(), two.await.unwrap());
        assert_eq!(
            (one["ok"].clone(), two["ok"].clone()),
            (json!(true), json!(true)),
            "{one:?} {two:?}"
        );
        let joined = [&one, &two]
            .iter()
            .filter(|o| o.get("joined") == Some(&json!(true)))
            .count();
        assert_eq!(joined, 1, "one began the seal, the other joined it");
        assert_eq!(core.lock(), LockState::Sealed);
        assert_eq!(holders(&core).len(), 2);
        // Refused: `ok: false` with both `reason` and `error`.
        let s2 = scratch();
        let other = make(options(&s2, Some(BASE)), &fake);
        other.set_lock(LockState::Closing);
        let refused = other.seal(SealAsk::default()).await;
        assert_eq!(refused["ok"], json!(false));
        assert_eq!(refused["error"], refused["reason"]);
        assert_eq!(refused["error"], json!("the workspace is closing"));
    }

    fn json_at(file: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    fn tokens(holders: &Value) -> Vec<Value> {
        holders
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["token"].clone())
            .collect()
    }

    // "seal-quiet: … with a directory aside (a tmpfs) the daemon's lock goes there under a seal and to the disk at
    // the unseal, and a successor loses no holder; with none, the disk as before". (Replies under a quiet seal are
    // the reply cache's: http.rs, under_a_quiet_seal_replies_stay_off_the_disk_until_the_unseal.)
    #[tokio::test]
    async fn seal_quiet() {
        let seal = |token: &str, for_ms: Option<u64>| SealAsk {
            token: Some(token.into()),
            for_ms,
            ..Default::default()
        };
        // No directory aside: the disk, as always; a joiner rewrites the lock file.
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, Some(BASE)), &fake);
        core.seal(seal("one", None)).await;
        core.seal(seal("two", None)).await;
        let lock = json_at(&s.state.join("lock.json"));
        assert_eq!(tokens(&lock["holders"]), vec![json!("one"), json!("two")]);

        // With a directory aside: nothing more reaches the disk under the seal, and a successor loses nothing.
        let q = scratch();
        let aside = q.dir.join("quiet");
        let mut opts = options(&q, Some(BASE));
        opts.quiet_dir = Some(aside.clone());
        let before = make(opts.clone(), &fake);
        before.seal(seal("first", Some(600_000))).await;
        let on_disk = std::fs::read_to_string(q.state.join("lock.json")).unwrap();
        before.seal(seal("joiner", Some(1000))).await;
        let now_on_disk = std::fs::read_to_string(q.state.join("lock.json")).unwrap();
        assert_eq!(now_on_disk, on_disk, "the disk's lock is not written again");
        let aside_lock = json_at(&aside.join("lock.json"));
        assert_eq!(
            tokens(&aside_lock["holders"]),
            vec![json!("first"), json!("joiner")]
        );
        let after = make(opts.clone(), &fake);
        assert_eq!(after.lock(), LockState::Sealed);
        let held: Vec<String> = after.st().sealers.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(held, vec!["first", "joiner"]);
        // The joiner lapses in the successor and is told so; the seal stays for the first.
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        let joiner = UnsealAsk {
            token: Some("joiner".into()),
            ..Default::default()
        };
        assert_eq!(after.unseal(joiner).await["lapsed"], json!(true));
        assert_eq!(after.lock(), LockState::Sealed);
        let first = UnsealAsk {
            token: Some("first".into()),
            wait: true,
            ..Default::default()
        };
        assert_eq!(after.unseal(first).await["ok"], json!(true));
        assert!(!aside.join("lock.json").exists());

        // The order: when the seal's sync runs, the lock file already says sealed with its kind and holder.
        let o = scratch();
        let ordered = Arc::new(Fake::default());
        ordered.freeze.store(true, Ordering::SeqCst);
        *ordered.lock_file.lock().unwrap() = Some(o.state.join("lock.json"));
        let opts = options(&o, Some(BASE));
        let core = make(opts, &ordered);
        core.seal(seal("order", None)).await;
        let seen: Value = serde_json::from_str(&ordered.synced.lock().unwrap()[0]).unwrap();
        assert_eq!(
            (
                seen["lock"].clone(),
                seen["kind"].clone(),
                seen["frozen"].clone(),
                seen["holders"][0]["token"].clone()
            ),
            (
                json!("sealed"),
                json!("freeze"),
                json!(true),
                json!("order")
            )
        );
    }

    // A sealing take's manifest is written by the daemon as part of /seal: a bad take (the client sends
    // `take { kind, token }`) is refused, answered ok false, before anything is sealed.
    #[tokio::test]
    async fn a_bad_take_is_refused_before_anything_is_sealed() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        let core = make(options(&s, Some(BASE)), &fake);
        let refused = seal_route(
            &core,
            json!({ "take": { "kind": "clone", "token": "not a token!" } }),
        )
        .await;
        assert_eq!(
            (refused.status, body(&refused)["ok"].clone()),
            (200, json!(false))
        );
        assert_eq!(core.lock(), LockState::Open);
        assert!(take_of(&json!({ "kind": "x", "token": "a" })).is_err());
        assert!(
            take_of(&json!({ "kind": "named", "token": "abc", "stores": ["relative"] })).is_err()
        );
        let good = take_of(&json!({ "kind": "named", "token": "abc", "stores": ["/data/db"] }));
        assert_eq!(good.unwrap().stores, Some(vec!["/data/db".into()]));
    }

    // A snapshot that fails reopens: no seal over work that is files only.
    #[tokio::test]
    async fn a_failed_snapshot_reopens() {
        let s = scratch();
        let fake = Arc::new(Fake::default());
        *fake.snapshot_error.lock().unwrap() = Some("fatal: bad object".into());
        let core = make(options(&s, Some(BASE)), &fake);
        let refused = core.seal(Default::default()).await;
        assert_eq!(
            (refused["ok"].clone(), core.lock()),
            (json!(false), LockState::Open)
        );
    }
}
