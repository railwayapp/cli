//! The production gate: what a check probes when services run their dev servers, and how the last check's answer
//! is recorded (decisions checks-run-beside-the-dev-servers, set-follows-the-slice, verified-is-the-last-check).
//!
//! - The production set: started for a check, ended when the plan changes, when a settle ends a set of an older
//!   generation and at a seal, and its part of the production state.
//! - The record of a check, over checks.rs's [`VerifiedStore`], and a check answered from it.
//! - `run`'s check block: the promotion, the record, the Isolation group alone after a start that failed, the
//!   sentence of a set that came up not healthy, a program that exited, the rule that a pass stands.
//!
//! What the daemon gives the gate is [`GateHost`] (per request: the barrier, the flush, the probes, the workload)
//! and [`BesideOps`] (for the gate's life: taking the set down, describing it). The tests give stand-ins.
//!
//! Two checks that ask at once share one start: the second waits for the first and is answered with the same
//! promotion (`promotions` counts them).

use super::super::base::lock::LockAnyway;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::super::git::GitFacts;
use super::super::run::{Barrier, CheckAsked, CheckDone};
use super::super::types::{CheckAnswer, CheckGroup, CheckRow, VerifiedProduction};
use super::{CheckError, PASS_DOES_NOT_STAND, VerifiedStore};

/// One service's production image in a promotion: the image, and whether it was built for this start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedImage {
    pub image: String,
    pub built: bool,
}

/// What starting the production set beside the dev servers took.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Promotion {
    pub ok: bool,
    pub ms: u64,
    pub services: BTreeMap<String, PromotedImage>,
    /// A newer edit arrived while the image was built or the set started: nothing was checked.
    pub superseded: Option<bool>,
    /// On failure: which service, and the end of what was printed.
    pub service: Option<String>,
    /// Started, and this service did not come up healthy: the set is left up for the check that asked.
    pub not_healthy: Option<String>,
    pub lines: Option<Vec<String>>,
    /// The set that was started: its project, what it shares, where its router answers, what each step took.
    pub set: Option<Value>,
}

impl Promotion {
    /// A promotion that could not be run at all (`promote` threw).
    pub fn threw(ms: u64, error: &str) -> Self {
        Self {
            ok: false,
            ms,
            lines: Some(vec![error.to_string()]),
            ..Self::default()
        }
    }
}

/// The production set as a check's record names it (`ProductionSet`): its containers, the stores it shared, and
/// the production image of each service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetNow {
    pub containers: Vec<String>,
    pub stores: BTreeMap<String, String>,
    pub images: BTreeMap<String, String>,
}

/// What the gate asks of the set for as long as it lives.
#[async_trait]
pub trait BesideOps: Send + Sync + 'static {
    /// Takes the set down, whatever is left of it.
    async fn down(&self);
    /// The set that is up: its containers, the stores it shares, its images. `None`: none is up.
    async fn now(&self) -> Option<SetNow>;
    /// What changed in the set since `since_ms`, against what a record named. `Err`: it could not be told.
    async fn changed(
        &self,
        since_ms: u64,
        recorded: &VerifiedProduction,
    ) -> Result<Option<String>, CheckError>;
}

/// What a check asks of the daemon, per request: the barrier, the flush, the probes, the workload, the modes and the
/// promotion.
#[async_trait]
pub trait GateHost: Send + Sync {
    /// Waits until a generation at least `needs` (and the current one) is applied.
    async fn barrier(&self, needs: u64) -> Barrier;
    /// The workspace flushed: the generation once every change written before the call is counted.
    async fn flush(&self) -> u64;
    /// The newest generation that is live.
    fn applied(&self) -> u64;
    /// Waits until no build is in hand (at most 15 min), before a promotion.
    async fn until_not_building(&self);
    /// The services that run with their source mounted.
    fn dev_services(&self) -> Vec<String>;
    /// The production set of the tree as it is, started beside the dev servers. `signal` is set when a newer edit
    /// arrives. `Err`: the start failed.
    async fn promote(&self, signal: Arc<AtomicBool>) -> Result<Promotion, CheckError>;
    /// The probes, for `groups` (all when `None`). `Err` is a check that could not be run.
    async fn check(&self, groups: Option<Vec<CheckGroup>>) -> Result<CheckAnswer, CheckError>;
    /// The record of this daemon's machine.
    fn store(&self) -> Arc<VerifiedStore>;
    /// The workspace's git facts now: branch, head, tree and the commits since its base.
    fn git_facts(&self) -> GitFacts;
    /// The daemon knows its workload (a daemon that knows its workload answers only from a record that named it).
    fn knows_workload(&self) -> bool;
    /// The workload's containers now; `None` when not known.
    async fn workload(&self) -> Option<Vec<String>>;
    /// What in the workload changed since `since_ms` against the `recorded` containers: `None` when the daemon has
    /// no such source; `Some(Err)` when it could not say (a real run then).
    async fn workload_changed(
        &self,
        since_ms: u64,
        recorded: Option<&[String]>,
    ) -> Option<Result<Option<String>, CheckError>>;
    /// An agent host registered in this machine now, and when one was last alive (epoch ms).
    fn host_registered(&self) -> bool;
    fn host_last_alive_ms(&self) -> u64;
    /// A `/run` command running now or ended at or after `since_ms` (checks.rs `command_since`).
    fn command_since(&self, since_ms: u64) -> bool;
    /// The image each service in a mode runs, for a record with no set.
    fn modes_images(&self) -> BTreeMap<String, String>;
    /// The last check's record is of the plan before, kept by the daemon (`/plan` sets it).
    fn record_of_plan_before(&self) -> &AtomicBool;
    /// Now, as an ISO 8601 UTC time.
    fn now_iso(&self) -> String;
}

#[derive(Default)]
struct St {
    /// The generation the set that is up is of, and when it came up.
    beside_of: Option<(u64, String)>,
    /// `production`: the generation whose production image was last started, and when.
    production: Option<(u64, String)>,
    /// `lastPromotion`: the promotion, with `at`, `generation` and `why`.
    last_promotion: Option<Value>,
    last_promoted: Option<Promotion>,
    /// How many sets have ended (`setsEnded`).
    sets_ended: u64,
}

type Ending = Shared<BoxFuture<'static, ()>>;

/// The gate of one daemon.
pub struct Gate {
    beside: Option<Arc<dyn BesideOps>>,
    st: Mutex<St>,
    ending: Mutex<Option<(u64, Ending)>>,
    endings: AtomicU64,
    promoting: tokio::sync::Mutex<()>,
    promotions: AtomicU64,
    promote_abort: Mutex<Option<Arc<AtomicBool>>>,
}

impl Gate {
    /// `beside`: what the gate asks of the set; `None` for a daemon that starts no set.
    pub fn new(beside: Option<Arc<dyn BesideOps>>) -> Arc<Self> {
        Arc::new(Self {
            beside,
            st: Mutex::new(St::default()),
            ending: Mutex::new(None),
            endings: AtomicU64::new(0),
            promoting: tokio::sync::Mutex::new(()),
            promotions: AtomicU64::new(0),
            promote_abort: Mutex::new(None),
        })
    }

    /// The generation the set that is up is of.
    pub fn beside_of(&self) -> Option<u64> {
        self.st.lock_anyway().beside_of.as_ref().map(|(g, _)| *g)
    }

    /// A set is being taken down now.
    pub fn ending(&self) -> bool {
        self.ending.lock_anyway().is_some()
    }

    /// What a check of `generation` probes is its production image: no service is in
    /// dev mode, or the set that is up is of it.
    pub fn on_production(&self, generation: u64, dev_services: &[String]) -> bool {
        dev_services.is_empty() || self.beside_of() == Some(generation)
    }

    /// The set taken down, one at a time, a start waiting for the last one. Runs whether or not the
    /// returned future is awaited.
    pub fn end_beside(self: &Arc<Self>) -> Ending {
        let Some(beside) = self.beside.clone() else {
            return async {}.boxed().shared();
        };
        {
            let mut st = self.st.lock_anyway();
            st.beside_of = None;
            st.sets_ended += 1;
        }
        let before = self.ending.lock_anyway().as_ref().map(|(_, e)| e.clone());
        let epoch = self.endings.fetch_add(1, Ordering::SeqCst) + 1;
        let ending: Ending = async move {
            if let Some(before) = before {
                before.await;
            }
            beside.down().await;
        }
        .boxed()
        .shared();
        *self.ending.lock_anyway() = Some((epoch, ending.clone()));
        let me = Arc::downgrade(self);
        let run = ending.clone();
        let task = async move {
            run.await;
            if let Some(me) = me.upgrade() {
                let mut ending = me.ending.lock_anyway();
                if ending.as_ref().is_some_and(|(e, _)| *e == epoch) {
                    *ending = None;
                }
            }
        };
        // Off a runtime (never in the daemon) the set is taken down when the answer is awaited.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task);
        }
        ending
    }

    /// The plan changed: a set that is up is of the plan before; the record answers no check until one has run on
    /// the plan in force.
    pub fn plan_changed(self: &Arc<Self>, record_of_plan_before: &AtomicBool) {
        record_of_plan_before.store(true, Ordering::SeqCst);
        if self.beside_of().is_some() || self.ending() {
            drop(self.end_beside()); // it ends by itself (spawned); the handle is for those who wait
        }
    }

    /// `settle`'s part: a newer generation has been made live, or has failed; the set never outlives its own.
    pub fn settled(self: &Arc<Self>, generation: u64) {
        if self.beside_of().is_some_and(|of| generation > of) {
            drop(self.end_beside()); // it ends by itself (spawned); the handle is for those who wait
        }
    }

    /// The seal's part: whatever start is in hand is waited for, then a set that is up is taken down. True when
    /// one was (the seal says the step).
    pub async fn end_for_seal(self: &Arc<Self>) -> bool {
        drop(self.promoting.lock().await);
        if self.beside.is_some() && (self.beside_of().is_some() || self.ending()) {
            self.end_beside().await;
            return true;
        }
        false
    }

    /// A newer edit: a start in hand is of a tree that is no longer the tree (the gate's part of
    /// [`super::production::supersede`]).
    pub fn supersede(&self) {
        if let Some(abort) = self.promote_abort.lock_anyway().as_ref() {
            abort.store(true, Ordering::SeqCst);
        }
    }

    /// `promote(why)`: the production set of the tree as it is, started beside the dev servers. `None`: nothing to
    /// do (no service in dev mode, or the set that is up is of this generation).
    pub async fn promote(self: &Arc<Self>, host: &dyn GateHost, why: &str) -> Option<Promotion> {
        if host.dev_services().is_empty() {
            return None;
        }
        let asked_at = self.promotions.load(Ordering::SeqCst);
        let _one = self.promoting.lock().await;
        // Asked while another was in hand: that one's answer.
        if self.promotions.load(Ordering::SeqCst) != asked_at {
            return self.st.lock_anyway().last_promoted.clone();
        }
        host.until_not_building().await;
        let generation = host.flush().await;
        if self.beside_of() == Some(generation) {
            return None;
        }
        let ending = self.ending.lock_anyway().as_ref().map(|(_, e)| e.clone());
        if let Some(ending) = ending {
            ending.await;
        }
        let abort = Arc::new(AtomicBool::new(false));
        *self.promote_abort.lock_anyway() = Some(abort.clone());
        let began = Instant::now();
        let mut promoted = match host.promote(abort.clone()).await {
            Ok(promoted) => promoted,
            Err(error) => Promotion::threw(began.elapsed().as_millis() as u64, &error.to_string()),
        };
        *self.promote_abort.lock_anyway() = None;
        // An edit on the disk the watcher has not counted yet is counted first: the set is of the tree as it was.
        let now = host.flush().await;
        if promoted.superseded == Some(true) || abort.load(Ordering::SeqCst) || now != generation {
            promoted = Promotion {
                ok: false,
                superseded: Some(true),
                lines: Some(vec![format!(
                    "superseded by an edit: generation {now} arrived while the production image of generation {generation} was being built or started. Ask again"
                )]),
                ..promoted
            };
        }
        let at = host.now_iso();
        if promoted.ok {
            let mut st = self.st.lock_anyway();
            st.production = Some((generation, at.clone()));
            st.beside_of = Some((generation, at.clone()));
        } else if promoted.not_healthy.is_none() || promoted.superseded == Some(true) {
            drop(self.end_beside()); // it ends by itself (spawned); the handle is for those who wait
        }
        // (A set with a service that is not healthy is left for the check that asked, which takes it down.)
        let mut said = match serde_json::to_value(&promoted) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        said.insert("at".into(), json!(at));
        said.insert("generation".into(), json!(generation));
        said.insert("why".into(), json!(why));
        {
            let mut st = self.st.lock_anyway();
            st.last_promotion = Some(Value::Object(said));
            st.last_promoted = Some(promoted.clone());
        }
        self.promotions.fetch_add(1, Ordering::SeqCst);
        Some(promoted)
    }

    /// A start of the production set is in hand.
    pub fn promoting(&self) -> bool {
        self.promoting.try_lock().is_err()
    }

    /// When the last promotion ended, epoch ms (for `unchangedMs`).
    pub fn last_promotion_ms(&self) -> Option<i64> {
        let st = self.st.lock_anyway();
        let at = st.last_promotion.as_ref()?.get("at")?.as_str()?.to_string();
        // Written by this gate as RFC 3339; anything else is no time.
        super::super::base::clock::ms_of(&at)
    }

    /// `/state`'s `production`, with the gate's fields in their places: `generation` and `at` first,
    /// `lastPromotion`, `set` and `setsEnded` last. `base` is the rest (`live`, `byItself`, `builds`, …).
    pub fn production_state(&self, base: Map<String, Value>) -> Map<String, Value> {
        let st = self.st.lock_anyway();
        // `production`: whichever started a production image of the newer generation, the background build (`base`)
        // or a promotion.
        let built = base.get("generation").and_then(Value::as_u64);
        let promoted = st
            .production
            .as_ref()
            .filter(|(g, _)| built.is_none_or(|b| *g > b));
        let mut out = Map::new();
        if let Some((generation, at)) = promoted {
            out.insert("generation".into(), json!(generation));
            out.insert("at".into(), json!(at));
        }
        for (key, value) in base {
            if key == "setsEnded" || (promoted.is_some() && (key == "generation" || key == "at")) {
                continue;
            }
            out.insert(key, value);
        }
        if let Some(last) = &st.last_promotion {
            out.insert("lastPromotion".into(), last.clone());
        }
        if let Some((generation, at)) = &st.beside_of {
            let mut set = Map::new();
            set.insert("generation".into(), json!(generation));
            set.insert("at".into(), json!(at));
            if let Some(last) = st
                .last_promotion
                .as_ref()
                .filter(|l| l.get("generation") == Some(&json!(generation)))
                && let Some(Value::Object(of)) = last.get("set")
            {
                set.extend(of.clone());
            }
            out.insert("set".into(), Value::Object(set));
        }
        if self.beside.is_some() {
            out.insert("setsEnded".into(), json!(st.sets_ended));
        }
        out
    }

    /// A check of `generation` answered from the record: the record's answer with `fromRecord` and `verifiedAt`, only
    /// while nothing a probe could see has happened since it was written, as far as this daemon can know. Otherwise a
    /// real run.
    pub async fn answer_from_record(&self, host: &dyn GateHost, generation: u64) -> Option<Value> {
        let store = host.store();
        let kept = store.read()?;
        let check = kept.check.clone()?;
        if kept.failed == Some(true)
            || host.record_of_plan_before().load(Ordering::SeqCst)
            || !store.own(&kept)
            || kept.generation != generation
            || host.applied() != generation
        {
            return None;
        }
        // A record answers only for the production image: only while the set it ran on is up and of this generation.
        let dev = host.dev_services();
        if !self.on_production(generation, &dev) {
            return None;
        }
        let facts = host.git_facts();
        if facts.head.is_empty() || facts.head != kept.head || facts.tree != kept.tree {
            return None;
        }
        let written = store.written_ms()?;
        // An agent host alive now, or at any time since the record.
        if host.command_since(written)
            || host.host_registered()
            || host.host_last_alive_ms() >= written
        {
            return None;
        }
        if host.knows_workload() && kept.containers.is_none() {
            return None;
        }
        match host
            .workload_changed(written, kept.containers.as_deref())
            .await
        {
            None | Some(Ok(None)) => {}
            Some(_) => return None,
        }
        // The production set is as the record names it: the same containers, none ended or started since.
        if self.beside_of().is_some() && !dev.is_empty() {
            let (Some(production), Some(beside)) = (kept.production.as_ref(), self.beside.as_ref())
            else {
                return None;
            };
            if !matches!(beside.changed(written, production).await, Ok(None)) {
                return None;
            }
        }
        let mut answer = match serde_json::to_value(&check) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        answer.insert("fromRecord".into(), Value::Bool(true));
        answer.insert("verifiedAt".into(), Value::String(kept.at));
        Some(Value::Object(answer))
    }

    /// Records the last check's answer, whichever it was. A pass names the
    /// workload's containers, the production image of each service, and the set it ran on when it ran on one.
    pub async fn record_check(
        &self,
        host: &dyn GateHost,
        generation: u64,
        check: &CheckAnswer,
        passed: bool,
    ) {
        host.record_of_plan_before().store(false, Ordering::SeqCst);
        let store = host.store();
        let facts = host.git_facts();
        if !passed || facts.head.is_empty() {
            store.record_check(
                &facts,
                generation,
                check,
                false,
                None,
                BTreeMap::new(),
                None,
                host.now_iso(),
            );
            return;
        }
        let containers = host.workload().await;
        let set = match (&self.beside, self.beside_of() == Some(generation)) {
            (Some(beside), true) => beside.now().await,
            _ => None,
        };
        let images = match &set {
            Some(set) => set.images.clone(),
            None => host.modes_images(),
        };
        let production = set.map(|set| VerifiedProduction {
            containers: set.containers,
            stores: set.stores,
        });
        store.record_check(
            &facts,
            generation,
            check,
            true,
            containers,
            images,
            production,
            host.now_iso(),
        );
    }

    /// `run`'s check block, once the command (if any) has run and the tree is
    /// flushed. `Err` is a check that could not be run: it was recorded as the last check, a failure.
    pub async fn run_check(
        self: &Arc<Self>,
        host: &dyn GateHost,
        asked: CheckAsked,
    ) -> Result<CheckDone, CheckError> {
        let at = host.barrier(asked.after).await;
        let failed_or_late = at.build_failed.is_some() || at.timed_out;
        // A check runs on the production image of this generation, started beside the dev servers first.
        let promotion = if failed_or_late {
            None
        } else {
            self.promote(host, "a check").await
        };
        // Already verified at this generation and tree, and nothing run by this request: the record answers.
        let kept = if !asked.again && !asked.command && !failed_or_late {
            self.answer_from_record(host, at.generation).await
        } else {
            None
        };
        // A promotion is plain data: it always serializes.
        let promotion_value = promotion
            .as_ref()
            .and_then(|p| serde_json::to_value(p).ok());
        if let Some(kept) = kept {
            return Ok(CheckDone {
                check: kept,
                promotion: promotion_value,
                check_ms: None,
            });
        }
        let not_started = promotion
            .as_ref()
            .filter(|p| !p.ok && !(p.not_healthy.is_some() && p.superseded != Some(true)));
        if let Some(promotion) = not_started {
            let check = self.not_started(host, promotion).await;
            self.record_check(host, at.generation, &check, false).await;
            return Ok(CheckDone {
                check: to_value(&check),
                promotion: promotion_value,
                check_ms: None,
            });
        }
        let not_healthy = promotion.as_ref().and_then(|p| p.not_healthy.clone());
        let began = Instant::now();
        let mut ran = match host.check(None).await {
            Ok(ran) => ran,
            Err(error) => {
                if not_healthy.is_some() {
                    drop(self.end_beside()); // it ends by itself (spawned); the handle is for those who wait
                }
                self.record_check(host, at.generation, &could_not_run(&error), false)
                    .await;
                return Err(error);
            }
        };
        let check_ms = began.elapsed().as_millis() as u64;
        if let Some(exited) = &asked.program_exited {
            ran = super::super::probes::program_check(ran, exited);
        }
        // The set came up with a service that is not healthy: the check fails, and its first failure says so.
        if let Some(name) = &not_healthy {
            ran = not_healthy_first(ran, name, promotion.as_ref());
        }
        // The record is the LAST check's answer: a pass stands only on the tree that passed, of the production image.
        let stands = ran.failed == 0
            && at.build_failed.is_none()
            && !at.timed_out
            && host.flush().await == at.generation
            && self.on_production(at.generation, &host.dev_services());
        let recorded = if ran.failed == 0 && !stands {
            CheckAnswer {
                failures: Some(vec![PASS_DOES_NOT_STAND.into()]),
                ..ran.clone()
            }
        } else {
            ran.clone()
        };
        self.record_check(host, at.generation, &recorded, stands)
            .await;
        // A set a check failed on is not kept: the next check starts one afresh.
        if !stands && (self.beside_of().is_some() || not_healthy.is_some()) {
            drop(self.end_beside()); // it ends by itself (spawned); the handle is for those who wait
        }
        Ok(CheckDone {
            check: to_value(&ran),
            promotion: promotion_value,
            check_ms: Some(check_ms),
        })
    }

    /// A set that could not be started has nothing of its own to probe: what does not depend on it is asked of
    /// what is running (the Isolation group), after the rows of the failed start. Superseded: nothing at all.
    async fn not_started(&self, host: &dyn GateHost, promotion: &Promotion) -> CheckAnswer {
        let lines = promotion.lines.clone().unwrap_or_default();
        if promotion.superseded == Some(true) {
            let mut failures = lines;
            failures.push("nothing was checked".into());
            return CheckAnswer {
                passed: 0,
                failed: 1,
                failures: Some(failures),
                results: None,
                production: None,
            };
        }
        // Isolation is asked as what does not depend on the set; when it cannot be run either, the answer says that
        // nothing was checked (the start's own failure is the check's).
        let beside = host.check(Some(vec![CheckGroup::Isolation])).await.ok();
        let rows = beside
            .as_ref()
            .and_then(|b| b.results.clone())
            .unwrap_or_default();
        let service = promotion
            .service
            .as_ref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let mut said = vec![format!(
            "the production image of this generation could not be built or started{service}: {}",
            if rows.is_empty() {
                "nothing was checked"
            } else {
                "its services were not checked (isolation was, on what is running)"
            }
        )];
        said.extend(lines.iter().skip(lines.len().saturating_sub(6)).cloned());
        let mut failures = said.clone();
        failures.extend(
            beside
                .as_ref()
                .and_then(|b| b.failures.clone())
                .unwrap_or_default(),
        );
        let results = (!rows.is_empty()).then(|| {
            let mut all: Vec<CheckRow> = said
                .iter()
                .map(|detail| CheckRow {
                    group: CheckGroup::Health,
                    ok: false,
                    subject: "production".into(),
                    what: "start".into(),
                    target: "the production set".into(),
                    detail: detail.clone(),
                    ms: None,
                })
                .collect();
            all.extend(rows.iter().cloned());
            all
        });
        CheckAnswer {
            passed: rows.iter().filter(|r| r.ok).count() as u32,
            failed: 1 + beside.as_ref().map(|b| b.failed).unwrap_or(0),
            failures: Some(failures),
            results,
            production: None,
        }
    }
}

/// The record of a check that could not be run: a failure, its first line of why.
fn could_not_run(error: &CheckError) -> CheckAnswer {
    let first: String = error
        .to_string()
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    CheckAnswer {
        passed: 0,
        failed: 1,
        failures: Some(vec![format!("the check could not be run ({first})")]),
        results: None,
        production: None,
    }
}

/// A check on a set that came up with `name` not healthy fails, and its first failure says so.
fn not_healthy_first(
    mut ran: CheckAnswer,
    name: &str,
    promotion: Option<&Promotion>,
) -> CheckAnswer {
    let first = promotion
        .and_then(|p| p.lines.as_ref())
        .and_then(|l| l.first())
        .map(|l| format!(" ({l})"))
        .unwrap_or_default();
    let said = format!(
        "{name} did not come up healthy on its production image: the rest of the production set was checked beside it{first}"
    );
    let mut failures = vec![said];
    failures.extend(ran.failures.take().unwrap_or_default());
    CheckAnswer {
        failed: ran.failed.max(1),
        failures: Some(failures),
        ..ran
    }
}

fn to_value(check: &CheckAnswer) -> Value {
    serde_json::to_value(check).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests;
