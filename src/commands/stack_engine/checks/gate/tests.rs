//! Tests of the production gate and the record. The daemon is a stand-in (`Fake`): a generation the test moves, a
//! production set that is "up" by a counter, probes that say what they were asked. The record is the real one
//! (checks.rs `VerifiedStore`, in a temporary directory).

use super::*;
use crate::commands::stack_engine::base::lock::LockAnyway;
use crate::commands::stack_engine::git::Uncommitted;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

#[derive(Default)]
struct SetFake {
    up: AtomicU64,
    starts: AtomicU64,
    changed: Mutex<Option<String>>,
    did: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl BesideOps for SetFake {
    async fn down(&self) {
        self.did.lock_anyway().push("set down".into());
        self.up.store(0, Ordering::SeqCst);
    }
    async fn now(&self) -> Option<SetNow> {
        let up = self.up.load(Ordering::SeqCst);
        (up > 0).then(|| SetNow {
            containers: vec![format!("v-api-{up}")],
            stores: BTreeMap::from([("db".to_string(), "dev-db".to_string())]),
            images: BTreeMap::from([("api".to_string(), format!("local/p-api:prod{up}"))]),
        })
    }
    async fn changed(
        &self,
        _since_ms: u64,
        _recorded: &VerifiedProduction,
    ) -> Result<Option<String>, CheckError> {
        Ok(self.changed.lock_anyway().clone())
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Start {
    #[default]
    Ok,
    Fails,
    NotHealthy,
}

#[derive(Default)]
struct Fake {
    did: Arc<Mutex<Vec<String>>>,
    set: Arc<SetFake>,
    dev: Mutex<Vec<String>>,
    generation: AtomicU64,
    applied: AtomicU64,
    build_failed: Mutex<Option<Value>>,
    start: Mutex<Start>,
    promote_ms: AtomicU64,
    /// An edit arrives while the set is being started / while the probes run.
    edit_in_promote: AtomicBool,
    edit_in_check: AtomicBool,
    isolation: AtomicBool,
    probes: AtomicU64,
    failing: AtomicBool,
    throws: AtomicBool,
    store: Option<Arc<VerifiedStore>>,
    head: Mutex<String>,
    tree: Mutex<String>,
    uncommitted: Mutex<Vec<String>>,
    knows_workload: AtomicBool,
    workload: Mutex<Option<Vec<String>>>,
    /// `None`: no source; `Some(Err)`: it cannot say.
    workload_changed: Mutex<Option<Result<Option<String>, String>>>,
    host: AtomicBool,
    last_alive: AtomicU64,
    command: AtomicBool,
    plan_before: AtomicBool,
}

impl Fake {
    fn new(dir: &std::path::Path, machine_id: &str) -> Self {
        let did = Arc::new(Mutex::new(Vec::new()));
        let set = Arc::new(SetFake {
            did: did.clone(),
            ..SetFake::default()
        });
        let fake = Fake {
            did,
            set,
            store: Some(Arc::new(VerifiedStore::new(dir, machine_id))),
            ..Fake::default()
        };
        fake.generation.store(1, Ordering::SeqCst);
        fake.applied.store(1, Ordering::SeqCst);
        *fake.head.lock_anyway() = "h1".into();
        *fake.tree.lock_anyway() = "t1".into();
        fake
    }
    fn gated(dir: &std::path::Path) -> (Self, Arc<Gate>) {
        let fake = Self::new(dir, "machine");
        *fake.dev.lock_anyway() = vec!["api".into()];
        let gate = Gate::new(Some(fake.set.clone() as Arc<dyn BesideOps>));
        (fake, gate)
    }
    fn did(&self) -> Vec<String> {
        self.did.lock_anyway().clone()
    }
    fn count(&self, step: &str) -> usize {
        self.did().iter().filter(|d| *d == step).count()
    }
    /// An edit made live: a new generation, applied, then the settle's hooks (forget the check, end an older set).
    fn edit(&self, gate: &Arc<Gate>) {
        let g = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.did.lock_anyway().push("sync".into());
        self.applied.store(g, Ordering::SeqCst);
        self.store().forget_check();
        gate.settled(g);
    }
    /// An apply from outside of the same generation: the check's answer forgotten, then the gate settled.
    fn apply_again(&self, gate: &Arc<Gate>) {
        self.store().forget_check();
        gate.settled(self.generation.load(Ordering::SeqCst));
    }
}

#[async_trait]
impl GateHost for Fake {
    async fn barrier(&self, needs: u64) -> Barrier {
        let generation = self.generation.load(Ordering::SeqCst).max(needs);
        let build_failed = self.build_failed.lock_anyway().clone();
        if build_failed.is_none() {
            self.applied.store(generation, Ordering::SeqCst);
        }
        Barrier {
            generation,
            applied: self.applied.load(Ordering::SeqCst),
            build_failed,
            ..Barrier::default()
        }
    }
    async fn flush(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    fn applied(&self) -> u64 {
        self.applied.load(Ordering::SeqCst)
    }
    async fn until_not_building(&self) {}
    fn dev_services(&self) -> Vec<String> {
        self.dev.lock_anyway().clone()
    }
    async fn promote(&self, signal: Arc<AtomicBool>) -> Result<Promotion, CheckError> {
        self.did.lock_anyway().push("promote".into());
        let ms = self.promote_ms.load(Ordering::SeqCst);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if self.edit_in_promote.swap(false, Ordering::SeqCst) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        if signal.load(Ordering::SeqCst) {
            return Ok(Promotion {
                ok: false,
                ms: 5,
                superseded: Some(true),
                ..Promotion::default()
            });
        }
        let start = *self.start.lock_anyway();
        if start == Start::Fails {
            return Ok(Promotion {
                ok: false,
                ms: 5,
                service: Some("api".into()),
                lines: Some(vec!["error: build failed".into()]),
                ..Promotion::default()
            });
        }
        let up = self.set.starts.fetch_add(1, Ordering::SeqCst) + 1;
        self.set.up.store(up, Ordering::SeqCst);
        if start == Start::NotHealthy {
            return Ok(Promotion {
                ok: false,
                ms: 5,
                services: BTreeMap::from([(
                    "api".to_string(),
                    PromotedImage {
                        image: "local/p-api:prod1".into(),
                        built: true,
                    },
                )]),
                service: Some("api".into()),
                not_healthy: Some("api".into()),
                lines: Some(vec![
                    "api did not come up healthy on its production image in 300 s".into(),
                ]),
                ..Promotion::default()
            });
        }
        Ok(Promotion {
            ok: true,
            ms: 5,
            services: BTreeMap::from([(
                "api".to_string(),
                PromotedImage {
                    image: format!("local/p-api:prod{up}"),
                    built: true,
                },
            )]),
            set: Some(json!({ "project": "p-v", "shared": { "db": "p-db-1" } })),
            ..Promotion::default()
        })
    }
    async fn check(&self, groups: Option<Vec<CheckGroup>>) -> Result<CheckAnswer, CheckError> {
        if let Some(groups) = groups {
            let names: Vec<String> = groups.iter().map(|g| format!("{g:?}")).collect();
            self.did
                .lock_anyway()
                .push(format!("asked for {} alone", names.join(",")));
            if self.isolation.load(Ordering::SeqCst) {
                let row = CheckRow {
                    group: CheckGroup::Isolation,
                    ok: true,
                    subject: "api".into(),
                    what: "DATABASE_URL".into(),
                    target: "db.railway.internal".into(),
                    detail: "api references db, which is off in this slice".into(),
                    ms: None,
                };
                return Ok(CheckAnswer {
                    passed: 1,
                    failed: 0,
                    failures: None,
                    results: Some(vec![row]),
                    production: None,
                });
            }
            return Ok(CheckAnswer {
                passed: 0,
                failed: 0,
                failures: None,
                results: Some(vec![]),
                production: None,
            });
        }
        let on = if self.set.up.load(Ordering::SeqCst) > 0 {
            "the production set"
        } else {
            "the dev servers"
        };
        self.did.lock_anyway().push(format!("check on {on}"));
        self.probes.fetch_add(1, Ordering::SeqCst);
        if self.edit_in_check.swap(false, Ordering::SeqCst) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        if self.throws.load(Ordering::SeqCst) {
            return Err("the probe container could not be made".into());
        }
        let failing = self.failing.load(Ordering::SeqCst);
        let row = CheckRow {
            group: CheckGroup::Health,
            ok: !failing,
            subject: "api".into(),
            what: "answers".into(),
            target: "http://api:3000/health".into(),
            detail: "200".into(),
            ms: None,
        };
        let production = (self.set.up.load(Ordering::SeqCst) > 0).then(|| {
            BTreeMap::from([
                ("project".to_string(), json!("p-v")),
                (
                    "said".to_string(),
                    json!(["db: shared with the dev servers"]),
                ),
            ])
        });
        Ok(CheckAnswer {
            passed: if failing { 0 } else { 1 },
            failed: if failing { 1 } else { 0 },
            failures: failing.then(|| {
                vec![
                    "Health: api answers -> http://api:3000/health: connection refused".to_string(),
                ]
            }),
            results: Some(vec![row]),
            production,
        })
    }
    fn store(&self) -> Arc<VerifiedStore> {
        self.store.clone().expect("a store")
    }
    fn git_facts(&self) -> GitFacts {
        GitFacts {
            head: self.head.lock_anyway().clone(),
            tree: self.tree.lock_anyway().clone(),
            uncommitted: self
                .uncommitted
                .lock_anyway()
                .iter()
                .map(|p| Uncommitted {
                    code: "M".into(),
                    path: p.clone(),
                })
                .collect(),
            ..GitFacts::default()
        }
    }
    fn knows_workload(&self) -> bool {
        self.knows_workload.load(Ordering::SeqCst)
    }
    async fn workload(&self) -> Option<Vec<String>> {
        self.workload.lock_anyway().clone()
    }
    async fn workload_changed(
        &self,
        _since_ms: u64,
        recorded: Option<&[String]>,
    ) -> Option<Result<Option<String>, CheckError>> {
        let said = self.workload_changed.lock_anyway().clone()?;
        // As the daemon's own (docker.rs `workload_changed_since`): no container at all, and one the record named that is gone.
        if let (Ok(None), Some(now)) = (&said, self.workload.lock_anyway().clone()) {
            if now.is_empty() {
                return Some(Ok(Some("no workload container exists".into())));
            }
            if let Some(gone) = recorded.and_then(|r| r.iter().find(|id| !now.contains(id))) {
                return Some(Ok(Some(format!(
                    "a container that was there when the check passed is gone ({gone})"
                ))));
            }
            if let Some(made) = recorded.and_then(|r| now.iter().find(|id| !r.contains(id))) {
                return Some(Ok(Some(format!(
                    "a container has been made since the check passed ({made})"
                ))));
            }
        }
        Some(said.map_err(CheckError::from))
    }
    fn host_registered(&self) -> bool {
        self.host.load(Ordering::SeqCst)
    }
    fn host_last_alive_ms(&self) -> u64 {
        self.last_alive.load(Ordering::SeqCst)
    }
    fn command_since(&self, _since_ms: u64) -> bool {
        self.command.load(Ordering::SeqCst)
    }
    fn modes_images(&self) -> BTreeMap<String, String> {
        BTreeMap::from([("api".to_string(), "local/p-api:base".to_string())])
    }
    fn record_of_plan_before(&self) -> &AtomicBool {
        &self.plan_before
    }
    fn now_iso(&self) -> String {
        super::super::super::base::clock::now_iso()
    }
}

fn asked(after: u64) -> CheckAsked {
    CheckAsked {
        after,
        again: false,
        command: false,
        program_exited: None,
    }
}

async fn ask(gate: &Arc<Gate>, fake: &Fake) -> CheckDone {
    gate.run_check(fake, asked(0)).await.expect("a check")
}

async fn settle_tasks() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn state(fake: &Fake) -> Map<String, Value> {
    fake.store().verified_state()
}

fn failures(check: &Value) -> Vec<String> {
    check["failures"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

// ---- the production gate ----------------------------------------------------------------------------------------

/// "the production gate: a set whose service is not healthy is still checked (isolation and references are
/// reported beside it), the check fails with that sentence first, nothing is verified, and the set is taken down"
#[tokio::test]
async fn the_production_gate_a_set_whose_service_is_not_healthy_is_still_checked() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    *fake.start.lock_anyway() = Start::NotHealthy;
    fake.edit(&gate);
    let reply = ask(&gate, &fake).await;
    let promotion = reply.promotion.clone().unwrap();
    assert_eq!(
        (promotion["ok"].clone(), promotion["notHealthy"].clone()),
        (json!(false), json!("api"))
    );
    assert!(
        fake.did()
            .contains(&"check on the production set".to_string()),
        "the check's probes ran on the set that is up"
    );
    assert_eq!(
        (reply.check["passed"].clone(), reply.check["failed"].clone()),
        (json!(1), json!(1)),
        "what they found is reported, not dropped"
    );
    assert!(failures(&reply.check)[0].starts_with("api did not come up healthy on its production image: the rest of the production set was checked beside it"));
    let said = state(&fake);
    assert!(!said.contains_key("verified"), "nothing is verified by it");
    assert!(
        said["lastCheckFailed"]["failures"][0]
            .as_str()
            .unwrap()
            .contains("did not come up healthy")
    );
    settle_tasks().await;
    assert_eq!(
        fake.set.up.load(Ordering::SeqCst),
        0,
        "the set is taken down when the check ends"
    );
}

/// "the production gate: when the plan this daemon goes by changes (another slice was applied), the set of the
/// plan before is taken down and the next check starts one, at the same generation"
#[tokio::test]
async fn the_production_gate_when_the_plan_this_daemon_goes_by_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    fake.edit(&gate);
    ask(&gate, &fake).await;
    assert_eq!(fake.set.up.load(Ordering::SeqCst), 1);
    gate.plan_changed(&fake.plan_before);
    settle_tasks().await;
    assert_eq!(
        fake.set.up.load(Ordering::SeqCst),
        0,
        "the set of the plan before is gone"
    );
    let promotions = fake.count("promote");
    let again = ask(&gate, &fake).await;
    assert_eq!(
        again.check.get("fromRecord"),
        None,
        "the record of the plan before does not answer for this one"
    );
    assert_eq!(
        fake.count("promote"),
        promotions + 1,
        "a new set was started"
    );
    // With no set up, a changed plan ends nothing.
    let bare_dir = tempfile::tempdir().unwrap();
    let (bare, bare_gate) = Fake::gated(bare_dir.path());
    bare_gate.plan_changed(&bare.plan_before);
    settle_tasks().await;
    assert!(!bare.did().contains(&"set down".to_string()));
}

/// "the production gate: a check changes no mode: the production set is started beside the dev servers, the
/// check probes it, and verified names it"
#[tokio::test]
async fn the_production_gate_a_check_changes_no_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    fake.edit(&gate);
    assert!(
        !state(&fake).contains_key("verified"),
        "live is not verified"
    );
    let reply = ask(&gate, &fake).await;
    let did = fake.did();
    assert_eq!(
        did[did.len() - 2..],
        [
            "promote".to_string(),
            "check on the production set".to_string()
        ],
        "the check ran on the production set"
    );
    let promotion = reply.promotion.clone().unwrap();
    assert_eq!(
        (
            reply.check["passed"].clone(),
            promotion["ok"].clone(),
            promotion["services"].clone()
        ),
        (
            json!(1),
            json!(true),
            json!({ "api": { "image": "local/p-api:prod1", "built": true } })
        )
    );
    assert_eq!(
        reply.check["production"]["said"],
        json!(["db: shared with the dev servers"]),
        "the result says what was shared"
    );
    assert!(
        !fake.did().contains(&"build".to_string()),
        "nothing was applied"
    );
    let verified = state(&fake)["verified"].clone();
    let generation = fake.generation.load(Ordering::SeqCst);
    assert_eq!(
        (
            verified["generation"].clone(),
            verified["images"].clone(),
            verified["production"].clone()
        ),
        (
            json!(generation),
            json!({ "api": "local/p-api:prod1" }),
            json!({ "containers": ["v-api-1"], "stores": { "db": "dev-db" } })
        )
    );
    let production = gate.production_state(Map::new());
    assert_eq!(
        (
            production["generation"].clone(),
            production["lastPromotion"]["why"].clone(),
            production["set"]["generation"].clone(),
            production["set"]["shared"].clone()
        ),
        (
            json!(generation),
            json!("a check"),
            json!(generation),
            json!({ "db": "p-db-1" })
        )
    );
    assert_eq!(
        fake.set.up.load(Ordering::SeqCst),
        1,
        "the set stays up, so that a check asked again is answered from the record"
    );
}

/// "the production gate: the record repeats while the set is up and as it was; an edit after a check causes no
/// apply and takes the set down after its own sync, without waiting for it"
#[tokio::test]
async fn the_production_gate_the_record_repeats_while_the_set_is_up_and_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    ask(&gate, &fake).await;
    let again = ask(&gate, &fake).await;
    assert_eq!(
        (
            again.check["fromRecord"].clone(),
            again.promotion.clone(),
            fake.count("promote"),
            fake.probes.load(Ordering::SeqCst)
        ),
        (json!(true), None, 1, 1)
    );
    // A container of the set ended, or a store it shared is another container: a real run, on the set as it is.
    *fake.set.changed.lock_anyway() = Some("p-v-api-1 ended at 10:00:00".into());
    let changed = ask(&gate, &fake).await;
    assert_eq!(
        (
            changed.check.get("fromRecord").cloned(),
            fake.did().last().cloned()
        ),
        (None, Some("check on the production set".into()))
    );
    *fake.set.changed.lock_anyway() = None;
    // The next edit is an edit: a sync, never an apply. The set is of the generation before and is taken down.
    let before = fake.did().len();
    fake.edit(&gate);
    settle_tasks().await;
    assert_eq!(
        fake.did()[before..],
        ["sync".to_string(), "set down".to_string()]
    );
    let production = gate.production_state(Map::new());
    assert_eq!(
        (
            fake.set.up.load(Ordering::SeqCst),
            production.get("set").cloned(),
            production["setsEnded"].clone()
        ),
        (0, None, json!(1))
    );
    // And the record no longer answers: a check now starts the set of this generation.
    let after = ask(&gate, &fake).await;
    let did = fake.did();
    assert_eq!(
        (
            after.check.get("fromRecord").cloned(),
            after.promotion.as_ref().map(|p| p["ok"].clone()),
            did[did.len() - 2..].to_vec(),
            fake.set.up.load(Ordering::SeqCst)
        ),
        (
            None,
            Some(json!(true)),
            vec![
                "promote".to_string(),
                "check on the production set".to_string()
            ],
            2
        )
    );
    assert_eq!(
        state(&fake)["verified"]["images"]["api"],
        json!("local/p-api:prod2")
    );
}

/// "the production gate: a start that fails verifies nothing and leaves no set up; no probe ever runs on a dev
/// server in its place"
#[tokio::test]
async fn the_production_gate_a_start_that_fails_verifies_nothing_and_leaves_no_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    *fake.start.lock_anyway() = Start::Fails;
    let reply = ask(&gate, &fake).await;
    assert_eq!(
        (
            reply.check["passed"].clone(),
            reply.check["failed"].clone(),
            reply.promotion.unwrap()["ok"].clone()
        ),
        (json!(0), json!(1), json!(false))
    );
    assert_eq!(
        failures(&reply.check),
        [
            "the production image of this generation could not be built or started (api): nothing was checked",
            "error: build failed"
        ]
    );
    assert!(
        !fake.did().iter().any(|d| d.starts_with("check")),
        "no probe ran"
    );
    settle_tasks().await;
    assert_eq!(
        fake.did()
            .into_iter()
            .rfind(|d| !d.starts_with("asked for")),
        Some("set down".to_string()),
        "what was left of the set that failed is taken down"
    );
    let said = state(&fake);
    assert_eq!(
        (
            said.contains_key("verified"),
            said.contains_key("lastCheckFailed"),
            gate.production_state(Map::new()).get("set").cloned()
        ),
        (false, true, None)
    );
}

/// "the production gate: a set that could not be started still says what does not depend on it: the isolation
/// rows of what is running, after the failing start rows; the check fails and nothing is verified"
#[tokio::test]
async fn the_production_gate_a_set_that_could_not_be_started_still_says_what_does_not_depend_on_it()
{
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    *fake.start.lock_anyway() = Start::Fails;
    fake.isolation.store(true, Ordering::SeqCst);
    let reply = ask(&gate, &fake).await;
    assert_eq!(
        (reply.check["passed"].clone(), reply.check["failed"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        failures(&reply.check)[0],
        "the production image of this generation could not be built or started (api): its services were not checked (isolation was, on what is running)"
    );
    let rows: Vec<Value> = reply.check["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| json!([r["group"], r["ok"], r["subject"], r["target"]]))
        .collect();
    assert_eq!(
        rows,
        vec![
            json!(["Health", false, "production", "the production set"]),
            json!(["Health", false, "production", "the production set"]),
            json!(["Isolation", true, "api", "db.railway.internal"])
        ]
    );
    let asked: Vec<String> = fake
        .did()
        .into_iter()
        .filter(|d| d.contains("check") || d.contains("alone"))
        .collect();
    assert_eq!(
        asked,
        ["asked for Isolation alone"],
        "no service was probed on a dev server"
    );
    let said = state(&fake);
    assert_eq!(
        (
            said.contains_key("verified"),
            said.contains_key("lastCheckFailed")
        ),
        (false, true)
    );
}

/// "the production gate: a pass does not stand when the generation moved: an edit while the set is started
/// supersedes it, and an edit while the probes run withdraws the pass"
#[tokio::test]
async fn the_production_gate_a_pass_does_not_stand_when_the_generation_moved() {
    // While the set is started: stopped, nothing probed, "ask again".
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    fake.edit_in_promote.store(true, Ordering::SeqCst);
    let reply = ask(&gate, &fake).await;
    let promotion = reply.promotion.clone().unwrap();
    assert_eq!(
        (
            reply.check["failed"].clone(),
            promotion["ok"].clone(),
            promotion["superseded"].clone()
        ),
        (json!(1), json!(false), json!(true))
    );
    // The client matches this prefix: "nothing was checked", not a failed check.
    let first = &failures(&reply.check)[0];
    assert!(first.starts_with("superseded by an edit"), "{first}");
    assert!(!fake.did().iter().any(|d| d.starts_with("check")));
    settle_tasks().await;
    assert_eq!(
        (
            state(&fake).contains_key("verified"),
            fake.set.up.load(Ordering::SeqCst)
        ),
        (false, 0)
    );
    // Asked again: the set of the tree as it is now, and a pass.
    let again = ask(&gate, &fake).await;
    assert_eq!(
        (
            again.check["passed"].clone(),
            again.check["failed"].clone(),
            state(&fake)["verified"]["generation"].clone()
        ),
        (
            json!(1),
            json!(0),
            json!(fake.generation.load(Ordering::SeqCst))
        )
    );

    // While the probes run: they pass, of a tree that is no longer the tree.
    let dir = tempfile::tempdir().unwrap();
    let (probing, gate) = Fake::gated(dir.path());
    probing.edit_in_check.store(true, Ordering::SeqCst);
    let reply = ask(&gate, &probing).await;
    assert_eq!(reply.check["passed"], json!(1));
    let said = state(&probing);
    assert!(!said.contains_key("verified"));
    let withdrawn = said["lastCheckFailed"]["failures"][0].as_str().unwrap();
    assert!(withdrawn.contains("superseded"), "{withdrawn}");
    settle_tasks().await;
    assert_eq!(
        probing.set.up.load(Ordering::SeqCst),
        0,
        "the set never outlives its generation"
    );
}

/// "the production gate: a seal does not promote and does not build; a set that is up is taken down before
/// anything is stopped" (the gate's half: the seal's own steps are lifecycle's)
#[tokio::test]
async fn the_production_gate_a_seal_does_not_promote_and_does_not_build() {
    let dir = tempfile::tempdir().unwrap();
    let (bare, bare_gate) = Fake::gated(dir.path());
    assert!(!bare_gate.end_for_seal().await, "no set to take down");
    assert!(
        bare.did().is_empty(),
        "no promotion, no build, no set to take down"
    );
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    ask(&gate, &fake).await;
    assert!(gate.end_for_seal().await);
    assert_eq!(
        fake.did()
            .into_iter()
            .filter(|d| d == "promote" || d == "set down")
            .collect::<Vec<_>>(),
        ["promote", "set down"]
    );
    assert_eq!(
        (
            fake.set.up.load(Ordering::SeqCst),
            gate.production_state(Map::new()).get("set").cloned()
        ),
        (0, None)
    );
}

/// Two checks asked at once share one start.
#[tokio::test]
async fn two_checks_at_once_share_one_start() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    fake.promote_ms.store(50, Ordering::SeqCst);
    let (a, b) = tokio::join!(
        gate.promote(&fake, "a check"),
        gate.promote(&fake, "a check")
    );
    assert_eq!(fake.count("promote"), 1);
    assert_eq!(a, b);
}

// ---- the record ---------------------------------------------------------------------------------------------

/// "a check asked at a generation and tree already recorded as verified answers from the record, and no probe
/// runs; an edit, an apply, a commit, a failed check or again: true makes it a real run"
#[tokio::test]
async fn the_record_answers_a_repeated_check_until_something_could_have_changed() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path(), "");
    let gate = Gate::new(None);
    let probes = || fake.probes.load(Ordering::SeqCst);
    let first = ask(&gate, &fake).await;
    assert_eq!(
        (
            probes(),
            first.check.get("fromRecord").cloned(),
            first.check["passed"].clone()
        ),
        (1, None, json!(1))
    );
    let second = ask(&gate, &fake).await;
    assert_eq!(
        (
            probes(),
            second.check["fromRecord"].clone(),
            second.check["passed"].clone(),
            second.check["failed"].clone(),
            second.check["results"].clone()
        ),
        (
            1,
            json!(true),
            json!(1),
            json!(0),
            first.check["results"].clone()
        )
    );
    assert_eq!(second.check["verifiedAt"], state(&fake)["verified"]["at"]);
    // again: true runs the probes; so does a command in the same request.
    let again = gate
        .run_check(
            &fake,
            CheckAsked {
                again: true,
                ..asked(0)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (again.check.get("fromRecord").cloned(), probes()),
        (None, 2)
    );
    let command = gate
        .run_check(
            &fake,
            CheckAsked {
                command: true,
                ..asked(0)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (command.check.get("fromRecord").cloned(), probes()),
        (None, 3)
    );
    // An edit: a real run, and then its record answers.
    fake.edit(&gate);
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 4)
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 4)
    );
    // A commit with no change of files: a real run.
    *fake.head.lock_anyway() = "h2".into();
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 5)
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 5)
    );
    // An apply from outside of the same generation: a real run, and what was verified stays said.
    fake.apply_again(&gate);
    assert_eq!(
        state(&fake)["verified"]["generation"],
        json!(fake.generation.load(Ordering::SeqCst))
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 6)
    );
    // A successor daemon answers from the record on disk.
    let successor = Gate::new(None);
    assert_eq!(
        (
            ask(&successor, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 6)
    );
    // A check that fails is never answered from a record; nor is the one after it.
    fake.failing.store(true, Ordering::SeqCst);
    fake.edit(&successor);
    assert_eq!(
        (
            ask(&successor, &fake).await.check["failed"].clone(),
            probes()
        ),
        (json!(1), 7)
    );
    assert_eq!(
        (
            ask(&successor, &fake)
                .await
                .check
                .get("fromRecord")
                .cloned(),
            probes()
        ),
        (None, 8)
    );
}

/// "verified is the last check's answer: a failed check withdraws an earlier pass; the record
/// does not answer after a command ended or a container died, started or restarted; on a clone it is the source's and
/// neither verifies nor answers"
#[tokio::test]
async fn verified_is_the_last_checks_answer_through_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::new(dir.path(), "machine-source");
    *fake.workload_changed.lock_anyway() = Some(Ok(None));
    let gate = Gate::new(None);
    let probes = |fake: &Fake| fake.probes.load(Ordering::SeqCst);
    // (1) Pass, then fail: the pass is withdrawn.
    assert_eq!(ask(&gate, &fake).await.check["failed"], json!(0));
    assert_eq!(
        (
            state(&fake)["verified"]["head"].clone(),
            state(&fake).contains_key("lastCheckFailed")
        ),
        (json!("h1"), false)
    );
    fake.failing.store(true, Ordering::SeqCst);
    assert_eq!(
        gate.run_check(
            &fake,
            CheckAsked {
                again: true,
                ..asked(0)
            }
        )
        .await
        .unwrap()
        .check["failed"],
        json!(1)
    );
    let said = state(&fake);
    assert!(
        !said.contains_key("verified"),
        "what a ship reads: no verified record"
    );
    assert_eq!(
        (
            said["lastCheckFailed"]["head"].clone(),
            said["lastCheckFailed"]["tree"].clone(),
            said["lastCheckFailed"]["failures"]
                .as_array()
                .map(|f| f.len())
        ),
        (json!("h1"), json!("t1"), Some(1))
    );
    assert!(fake.store().verified().is_none());
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(&fake)
        ),
        (None, 3)
    );
    fake.failing.store(false, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check["failed"].clone(),
            probes(&fake)
        ),
        (json!(0), 4)
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes(&fake)
        ),
        (json!(true), 4)
    );
    // (2) A container died: a real run, which says what is so now.
    *fake.workload_changed.lock_anyway() =
        Some(Ok(Some("sampleapp-api-1 ended at 12:00:00".into())));
    fake.failing.store(true, Ordering::SeqCst);
    let after_death = ask(&gate, &fake).await;
    assert_eq!(
        (
            after_death.check.get("fromRecord").cloned(),
            after_death.check["failed"].clone(),
            probes(&fake)
        ),
        (None, json!(1), 5)
    );
    *fake.workload_changed.lock_anyway() = Some(Ok(None));
    fake.failing.store(false, Ordering::SeqCst);
    ask(&gate, &fake).await;
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes(&fake)
        ),
        (json!(true), 6)
    );
    // A source that cannot say is a real run too.
    *fake.workload_changed.lock_anyway() = Some(Err("docker".into()));
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(&fake)
        ),
        (None, 7)
    );
    *fake.workload_changed.lock_anyway() = Some(Ok(None));
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes(&fake)
        ),
        (json!(true), 7)
    );
    // A command that ended since: a real run.
    fake.command.store(true, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(&fake)
        ),
        (None, 8)
    );
    fake.command.store(false, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes(&fake)
        ),
        (json!(true), 8)
    );
    // An agent host registered in this machine: always a real run; gone, the record answers again.
    fake.host.store(true, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(&fake)
        ),
        (None, 9)
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(&fake)
        ),
        (None, 10)
    );
    fake.host.store(false, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes(&fake)
        ),
        (json!(true), 10)
    );
    // (3) The same disk under another machine's daemon: the record is its source's.
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("verified.json")).unwrap())
            .unwrap();
    assert_eq!(record["machineId"], json!("machine-source"));
    fake.store = Some(Arc::new(VerifiedStore::new(dir.path(), "machine-copy")));
    let said = state(&fake);
    assert_eq!(
        (
            said.contains_key("verified"),
            said.contains_key("lastCheckFailed")
        ),
        (false, false)
    );
    assert_eq!(
        said["verifiedInSource"],
        json!({ "machineId": "machine-source", "at": record["at"], "generation": record["generation"], "head": "h1", "tree": "t1" })
    );
    assert!(fake.store().verified().is_none());
    let copy = Gate::new(None);
    assert_eq!(
        ask(&copy, &fake).await.check.get("fromRecord"),
        None,
        "a clone's record never answers"
    );
}

/// "the record's limits narrowed: a host that was alive
/// since the record, a recorded container gone, no container at all, a record that cannot be written, a check that
/// throws"
#[tokio::test]
async fn the_records_limits() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path(), "machine-1");
    fake.knows_workload.store(true, Ordering::SeqCst);
    *fake.workload.lock_anyway() = Some(vec!["aaa".into(), "bbb".into()]);
    *fake.workload_changed.lock_anyway() = Some(Ok(None));
    let gate = Gate::new(None);
    let probes = || fake.probes.load(Ordering::SeqCst);
    let record = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("verified.json")).unwrap())
            .unwrap()
    };
    ask(&gate, &fake).await;
    assert_eq!(
        (
            record()["containers"].clone(),
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(["aaa", "bbb"]), json!(true), 1)
    );
    assert!(
        state(&fake)["verified"].get("containers").is_none(),
        "the record's container ids are not said in /state or /git"
    );
    // e2 (1): a host that was alive since the record (it has exited since).
    fake.last_alive.store(
        u64::try_from(crate::commands::stack_engine::base::clock::now_ms()).unwrap() + 1000,
        Ordering::SeqCst,
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 2)
    );
    fake.last_alive.store(1, Ordering::SeqCst);
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 2)
    );
    // e2 (3): a container the record named is gone.
    *fake.workload.lock_anyway() = Some(vec!["aaa".into()]);
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes(),
            record()["containers"].clone()
        ),
        (None, 3, json!(["aaa"]))
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 3)
    );
    // No container at all is not "no change".
    *fake.workload.lock_anyway() = Some(vec![]);
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 4)
    );
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 5)
    );
    *fake.workload.lock_anyway() = Some(vec!["aaa".into(), "ccc".into()]);
    ask(&gate, &fake).await;
    assert_eq!(
        (
            ask(&gate, &fake).await.check["fromRecord"].clone(),
            probes()
        ),
        (json!(true), 6)
    );
    // A record that named no containers is not answered from by a daemon that knows its workload.
    let mut older = record();
    older.as_object_mut().unwrap().remove("containers");
    std::fs::write(dir.path().join("verified.json"), older.to_string()).unwrap();
    assert_eq!(
        (
            ask(&gate, &fake).await.check.get("fromRecord").cloned(),
            probes()
        ),
        (None, 7)
    );
    // e3: a check that throws leaves no earlier pass standing.
    assert!(state(&fake).contains_key("verified"));
    fake.throws.store(true, Ordering::SeqCst);
    assert!(
        gate.run_check(
            &fake,
            CheckAsked {
                again: true,
                ..asked(0)
            }
        )
        .await
        .is_err(),
        "a check that throws answers no check"
    );
    fake.throws.store(false, Ordering::SeqCst);
    let after = state(&fake);
    let thrown = after["lastCheckFailed"]["failures"].as_array().unwrap();
    assert!(!after.contains_key("verified"));
    assert_eq!(thrown.len(), 1);
    let cause = thrown[0].as_str().unwrap();
    assert!(
        cause.contains("probe container could not be made"),
        "{cause}"
    );
    assert_eq!(ask(&gate, &fake).await.check["failed"], json!(0));
    assert!(state(&fake).contains_key("verified"));
    // e3: a failure that cannot be written removes the record, and says so.
    // The write's temporary file, named for this test, made a directory: the write fails.
    crate::commands::stack_engine::base::file::testing::fix_temp_suffix(Some("blocked"));
    let blocked = dir.path().join("verified.json.tmp-blocked");
    std::fs::create_dir_all(&blocked).unwrap();
    fake.throws.store(true, Ordering::SeqCst);
    assert!(
        gate.run_check(
            &fake,
            CheckAsked {
                again: true,
                ..asked(0)
            }
        )
        .await
        .is_err()
    );
    fake.throws.store(false, Ordering::SeqCst);
    let lost = state(&fake);
    assert_eq!(
        (
            lost.contains_key("verified"),
            lost.contains_key("lastCheckFailed"),
            dir.path().join("verified.json").exists()
        ),
        (false, false, false)
    );
    let why = fake.store().record_lost().unwrap();
    assert!(why.contains("it failed"), "{why}");
    // A pass that cannot be written is no record either, and is never answered from.
    let a = ask(&gate, &fake).await;
    let b = ask(&gate, &fake).await;
    assert_eq!(
        (
            a.check["failed"].clone(),
            b.check.get("fromRecord").cloned(),
            dir.path().join("verified.json").exists()
        ),
        (json!(0), None, false)
    );
    assert!(fake.store().record_lost().unwrap().contains("it passed"));
    // Written again: said no more.
    std::fs::remove_dir_all(&blocked).unwrap();
    crate::commands::stack_engine::base::file::testing::fix_temp_suffix(None);
    ask(&gate, &fake).await;
    assert_eq!(
        (
            fake.store().record_lost(),
            state(&fake).contains_key("verified")
        ),
        (None, true)
    );
}

/// "a check that passes records what it proved (the generation, the commit and tree, and whether the tree was
/// clean), and /state and /git return it after the daemon is replaced"
#[tokio::test]
async fn a_pass_records_what_it_proved() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path(), "");
    let gate = Gate::new(None);
    ask(&gate, &fake).await;
    let verified = state(&fake)["verified"].clone();
    assert_eq!(
        (
            verified["generation"].clone(),
            verified["head"].clone(),
            verified["tree"].clone(),
            verified["clean"].clone()
        ),
        (json!(1), json!("h1"), json!("t1"), json!(true))
    );
    // An uncommitted change, checked: the record says the tree proved was not a commit, and names the paths.
    *fake.uncommitted.lock_anyway() = vec!["src/f1.ts".into()];
    fake.edit(&gate);
    ask(&gate, &fake).await;
    let dirty = state(&fake)["verified"].clone();
    assert_eq!(
        (
            dirty["generation"].clone(),
            dirty["clean"].clone(),
            dirty["uncommitted"].clone()
        ),
        (json!(2), json!(false), json!(["src/f1.ts"]))
    );
    // Another daemon on the same disk reads it; the record's own answer is not carried by /git or /state.
    let replaced = VerifiedStore::new(dir.path(), "");
    assert_eq!(
        replaced.verified_state()["verified"]["generation"],
        json!(2)
    );
    assert!(replaced.verified_state()["verified"].get("check").is_none());
}

/// "a check of a generation whose only failure is a program that exited is run, on what is running, with a failing
/// row for that service; a build that failed keeps its refusal" (the gate's half: the check runs and verifies nothing)
#[tokio::test]
async fn a_check_beside_a_program_that_exited_fails_and_verifies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    let said = "worker's program failed after the edit: its watcher says the program exited (Failed running 'worker.js'. Waiting for file changes before restarting...)";
    *fake.build_failed.lock_anyway() =
        Some(json!({ "generation": 1, "service": "worker", "lines": [said] }));
    let exited = crate::commands::stack_engine::probes::program_exited_only(
        &json!({ "service": "worker", "lines": [said, "Error: no"] }),
    );
    let reply = gate
        .run_check(
            &fake,
            CheckAsked {
                program_exited: exited,
                ..asked(0)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fake.count("promote"),
        0,
        "no production set for a generation that failed"
    );
    assert_eq!(
        fake.did().last().cloned(),
        Some("check on the dev servers".into()),
        "run on what runs"
    );
    let rows: Vec<String> = reply.check["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            format!(
                "{}:{}:{}",
                r["subject"].as_str().unwrap(),
                r["what"].as_str().unwrap(),
                r["ok"]
            )
        })
        .collect();
    assert_eq!(
        (
            reply.check["passed"].clone(),
            reply.check["failed"].clone(),
            rows
        ),
        (
            json!(1),
            json!(1),
            vec![
                "api:answers:true".to_string(),
                "worker:program:false".to_string()
            ]
        )
    );
    assert!(failures(&reply.check)[0].contains("program failed after the edit"));
    let health = reply.check["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["what"] == json!("program"))
        .unwrap()
        .clone();
    assert_eq!(
        (health["group"].clone(), health["detail"].clone()),
        (json!("Health"), json!(said)),
        "the Health row carries the engine's sentence"
    );
    assert!(
        !state(&fake).contains_key("verified"),
        "it does not stand as a verification"
    );
}

/// The rule of `run`'s check block: a check of a generation that failed to build, with no program that exited, is not
/// the gate's to run (run.rs refuses it first); asked, it starts no set.
#[tokio::test]
async fn a_build_that_failed_starts_no_set() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gate) = Fake::gated(dir.path());
    *fake.build_failed.lock_anyway() =
        Some(json!({ "generation": 1, "lines": ["ERROR: failed to build"] }));
    let reply = ask(&gate, &fake).await;
    assert_eq!((fake.count("promote"), reply.promotion), (0, None));
    assert!(!state(&fake).contains_key("verified"));
}
