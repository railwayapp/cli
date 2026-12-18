//! The standing check. Docker's health is not enough: a service with no healthcheck is "running" whatever it answers.
//! Every service of the live plan with a port is asked, a few seconds apart, whether it still answers there. A dev
//! program that stays alive when its child crashes (nodemon's "app crashed - waiting for file changes") leaves its
//! container running and its port closed: found live, the feed and /state said api healthy while outside got 502. A
//! port that refuses for longer than the grace (a hot reload closes it for a second or two) is said not answering: the
//! refresher (feed.rs) marks the service unhealthy, /state.unhealthy carries why and the program's lines, and when it
//! answers again the outage is kept (`S/recovered.json`, /state.recovered).
//!
//! Only a refused connection counts: an address that cannot be reached from here (a machine whose containers are not
//! reachable, or no address) is not known, and says nothing.

use super::base::lock::LockAnyway;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use super::checks::daemon::Checks;

/// How often each service is asked.
pub const EVERY_MS: u64 = 2000;
/// How long a port must refuse before the service is said not answering (a hot reload is shorter).
pub const GRACE_MS: i64 = 5000;
/// How long a service that has not answered once since its start is given before it is said not answering.
pub const START_GRACE_MS: i64 = 90_000;
/// The start bound of a service with no healthcheck at the first start after a clone's hand-over.
pub const CLONE_START_S: u64 = 300;
/// The start bound of a service under a dev command: a day (it is starting until it first answers).
pub const DEV_START_BOUND_S: i64 = 86_400;
/// How long a connection is given.
const CONNECT_MS: u64 = 800;

/// One answer of a service's port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Answers,
    Refused(String),
    /// Not reachable from here, or not asked: says nothing.
    Unknown,
}

/// A change the tracker made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Not answering since `since`, for `why`.
    Down { since: i64, why: String },
    /// Answering again: the outage from `since` to `until`.
    Up { since: i64, until: i64, why: String },
}

#[derive(Debug, Default, Clone)]
struct Track {
    first_refused: Option<(i64, String)>,
    said: Option<(i64, String)>,
    /// The containers asked (their ids): another set is another start.
    run: Option<String>,
    /// Whether the service has answered once since its start: until it has, it is starting, given the start grace.
    answered: bool,
    /// Started again by this check in this outage (its dependencies came back): once per outage.
    kicked: bool,
}

/// The pure part: answers in, changes out, by a clock it is given.
#[derive(Debug, Default)]
pub struct Tracker {
    grace_ms: i64,
    tracks: HashMap<String, Track>,
}

impl Tracker {
    pub fn new(grace_ms: i64) -> Self {
        Self {
            grace_ms,
            tracks: HashMap::new(),
        }
    }

    pub fn observe(&mut self, key: &str, now: i64, answer: Answer) -> Option<Change> {
        self.observe_run(key, now, answer, None)
    }

    /// [`Self::observe`] of a given start (`run`: the containers' ids). A service that has not answered once since
    /// its start is starting: it is said not answering only after [`START_GRACE_MS`], never after the 5 s grace (a
    /// copy's api waiting for its db, a slow first compile).
    pub fn observe_run(
        &mut self,
        key: &str,
        now: i64,
        answer: Answer,
        run: Option<&str>,
    ) -> Option<Change> {
        self.observe_start(key, now, answer, run, START_GRACE_MS)
    }

    /// [`Self::observe_run`] with the service's own start bound (its start budget, up.rs `start_budget`).
    pub fn observe_start(
        &mut self,
        key: &str,
        now: i64,
        answer: Answer,
        run: Option<&str>,
        start_bound_ms: i64,
    ) -> Option<Change> {
        let track = self.tracks.entry(key.to_string()).or_default();
        match run {
            Some(run) if track.run.as_deref() != Some(run) => {
                track.run = Some(run.to_string());
                track.answered = false;
                track.first_refused = None;
            }
            None => track.answered = true,
            _ => {}
        }
        let grace = if track.answered {
            self.grace_ms
        } else {
            start_bound_ms
        };
        let starting = !track.answered;
        match answer {
            Answer::Unknown => None,
            Answer::Answers => {
                track.answered = true;
                track.kicked = false;
                track.first_refused = None;
                track.said.take().map(|(since, why)| Change::Up {
                    since,
                    until: now,
                    why,
                })
            }
            Answer::Refused(why) => {
                let (first, _) = track
                    .first_refused
                    .get_or_insert((now, why.clone()))
                    .clone();
                if track.said.is_none() && now - first >= grace {
                    let why = if starting {
                        format!(
                            "it has not answered since it started {} s ago (its start bound is {} s): {why}",
                            (now - first) / 1000,
                            grace / 1000
                        )
                    } else {
                        why
                    };
                    track.said = Some((first, why.clone()));
                    return Some(Change::Down { since: first, why });
                }
                None
            }
        }
    }

    /// Whether the service is said not answering, has not been started again by this check in this outage, and so
    /// may be (its dependencies came back).
    pub fn may_kick(&self, key: &str) -> bool {
        self.tracks
            .get(key)
            .is_some_and(|t| t.said.is_some() && !t.kicked)
    }

    /// Started again by this check: its start is a new one (the start grace again), once per outage.
    pub fn kicked(&mut self, key: &str) {
        if let Some(track) = self.tracks.get_mut(key) {
            track.kicked = true;
            track.answered = false;
            track.first_refused = None;
        }
    }

    /// Services starting: not yet answered since their start, refusing, not yet said: key -> since (first refusal).
    pub fn starting(&self) -> BTreeMap<String, i64> {
        self.tracks
            .iter()
            .filter(|(_, t)| !t.answered && t.said.is_none())
            .filter_map(|(key, t)| t.first_refused.as_ref().map(|(at, _)| (key.clone(), *at)))
            .collect()
    }

    /// Not a start: the service's last edit failed (its dev server printed an error and stopped answering after it),
    /// so a refusal now is that failure, said after the 5 s grace with its own words, not given the start bound.
    pub fn not_a_start(&mut self, key: &str) {
        let track = self.tracks.entry(key.to_string()).or_default();
        track.answered = true;
    }

    /// Whether the service has answered once since its start.
    pub fn answered_once(&self, key: &str) -> bool {
        self.tracks.get(key).is_some_and(|t| t.answered)
    }

    /// Whether the service answers now (said nothing against it, and answered since its start).
    pub fn answers(&self, key: &str) -> bool {
        self.tracks
            .get(key)
            .is_some_and(|t| t.answered && t.said.is_none() && t.first_refused.is_none())
    }

    /// Forgets every refusal not yet said (the engine paused the stack: the grace counts from the resume). A service
    /// already said not answering stays so until it answers.
    pub fn forget_refusals(&mut self) {
        for track in self.tracks.values_mut() {
            track.first_refused = None;
            // What the engine paused it starts again: a new start, given its start bound to answer again.
            track.answered = false;
        }
    }

    /// Forgets services no longer asked (gone from the plan, or not running): nothing is said of them here.
    pub fn keep_only(&mut self, keys: &[String]) {
        self.tracks.retain(|key, _| keys.contains(key));
    }

    /// Services said not answering now: key -> (since, why).
    pub fn down(&self) -> BTreeMap<String, (i64, String)> {
        self.tracks
            .iter()
            .filter_map(|(key, t)| t.said.clone().map(|s| (key.clone(), s)))
            .collect()
    }
}

/// Asks `host:port` once: a refused connection is `Refused`; one made is `Answers`; anything else `Unknown`.
pub async fn ask(host: &str, port: u16) -> Answer {
    match tokio::time::timeout(
        Duration::from_millis(CONNECT_MS),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    {
        Ok(Ok(_)) => Answer::Answers,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => Answer::Refused(
            format!("it does not answer on port {port} (connection refused)"),
        ),
        _ => Answer::Unknown,
    }
}

/// The services not answering on their port: key -> (since, why).
pub type Down = BTreeMap<String, (i64, String)>;

/// What each state directory's standing check says now (read by its feed refresher): key -> (since, why).
static DOWN: LazyLock<Mutex<HashMap<PathBuf, Down>>> = LazyLock::new(Default::default);
/// Whether the engine holds each state directory's stack now, and when it last let go (ms).
static HOLDS: LazyLock<Mutex<HashMap<PathBuf, (bool, i64)>>> = LazyLock::new(Default::default);

fn set_holds(state_dir: &Path, held: bool, now: i64) {
    let mut all = HOLDS.lock_anyway();
    let entry = all.entry(state_dir.to_path_buf()).or_insert((false, 0));
    if entry.0 && !held {
        entry.1 = now;
    }
    entry.0 = held;
}

/// While the engine holds the stack, or within the grace after it let go: what Docker says of the containers then is
/// the engine's own doing (the feed's refresher says nothing unhealthy of it).
pub fn engine_quiet(state_dir: &Path) -> bool {
    let now = super::base::clock::now_ms();
    HOLDS
        .lock_anyway()
        .get(state_dir)
        .is_some_and(|(held, let_go)| *held || now - let_go < GRACE_MS)
}

/// The services still starting: key -> (since, start bound in s).
pub type Starting = BTreeMap<String, (i64, i64)>;

/// What each state directory's standing check says is still starting (not answered once since its start):
/// key -> (since, its start bound in s).
static STARTING: LazyLock<Mutex<HashMap<PathBuf, Starting>>> = LazyLock::new(Default::default);

/// Services of this state directory still starting: key -> (since, start bound in s).
pub fn starting_of(state_dir: &Path) -> Starting {
    STARTING
        .lock_anyway()
        .get(state_dir)
        .cloned()
        .unwrap_or_default()
}

fn set_starting(state_dir: &Path, starting: BTreeMap<String, (i64, i64)>) {
    let changed = {
        let mut all = STARTING.lock_anyway();
        let was = all.get(state_dir).cloned().unwrap_or_default();
        all.insert(state_dir.to_path_buf(), starting.clone());
        was.keys().ne(starting.keys())
    };
    if changed {
        CHANGED.notify_waiters();
    }
}

/// Told when what is said changes.
pub static CHANGED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Services an edit's sync saw answer healthy (its own probe, after the reload), by key and by name: when.
static CONFIRMED: LazyLock<Mutex<HashMap<PathBuf, HashMap<String, i64>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// The same keys, for the standing check's next round to take as an answer.
static TO_TAKE: LazyLock<Mutex<HashMap<PathBuf, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// An edit's sync confirmed `key` (`name`) answering healthy at `at`: it is no longer said down, at once, so the next
/// status agrees with the edit's "live" (seen in testing: a fix said live, and /state still said web
/// "does not answer" for 13 s, until the standing check's next round and the feed's next look).
pub fn confirmed_answering(state_dir: &Path, key: &str, name: &str, at: i64) {
    {
        let mut all = CONFIRMED.lock_anyway();
        let mine = all.entry(state_dir.to_path_buf()).or_default();
        mine.insert(key.to_string(), at);
        mine.insert(name.to_string(), at);
    }
    TO_TAKE
        .lock_anyway()
        .entry(state_dir.to_path_buf())
        .or_default()
        .push(key.to_string());
    let mut down = down_of(state_dir);
    if down.remove(key).is_some() {
        set_down(state_dir, down);
    }
    let mut starting = starting_of(state_dir);
    if starting.remove(key).is_some() {
        set_starting(state_dir, starting);
    }
    CHANGED.notify_waiters();
}

/// An edit's sync found the service broken: nothing it saw before outweighs Docker's word any more.
pub fn forget_confirmed(state_dir: &Path, key: &str, name: &str) {
    if let Some(mine) = CONFIRMED.lock_anyway().get_mut(state_dir) {
        mine.remove(key);
        mine.remove(name);
    }
}

/// When an edit's sync last saw this service (by key or name) answer healthy.
pub fn confirmed_at(state_dir: &Path, key_or_name: &str) -> Option<i64> {
    CONFIRMED
        .lock_anyway()
        .get(state_dir)
        .and_then(|m| m.get(key_or_name).copied())
}

fn take_confirmed(state_dir: &Path) -> Vec<String> {
    TO_TAKE.lock_anyway().remove(state_dir).unwrap_or_default()
}

/// Services of this state directory not answering on their port now.
pub fn down_of(state_dir: &Path) -> Down {
    DOWN.lock_anyway()
        .get(state_dir)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn set_down(state_dir: &Path, down: BTreeMap<String, (i64, String)>) {
    let changed = {
        let mut all = DOWN.lock_anyway();
        let was = all.get(state_dir).cloned().unwrap_or_default();
        all.insert(state_dir.to_path_buf(), down.clone());
        was != down
    };
    if changed {
        CHANGED.notify_waiters();
    }
}

/// Starts the standing check of this daemon (serve).
pub fn start(checks: &Arc<Checks>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(checks);
    handle.spawn(async move {
        let mut tracker = Tracker::new(GRACE_MS);
        let mut addresses: HashMap<String, String> = HashMap::new();
        let mut listing = Listing::default();
        let mut paused: Option<(i64, String)> = None;
        // The first start after a clone's hand-over (the clone's own start of its whole stack): a cold start on a host
        // starting several clones is slow (173 s measured), so a service with no healthcheck is given CLONE_START_S.
        let mut clone_first = false;
        loop {
            tokio::time::sleep(Duration::from_millis(EVERY_MS)).await;
            let Some(checks) = weak.upgrade() else { return };
            let now = super::base::clock::now_ms();
            // The engine's own pause (a seal for a copy or a save, a hold over a capture, the start after a seal, a
            // build): nothing is asked, and what was refused before it is forgotten, so the grace counts from the
            // resume. When it ends, it is kept as what it is (`S/paused.json`), never as an outage.
            if checks.host().starting_copy() {
                clone_first = true;
            }
            let holds = engine_holds(&checks);
            set_holds(&checks.paths.state, holds.is_some(), now);
            if let Some(why) = holds {
                tracker.forget_refusals();
                paused.get_or_insert((now, why.to_string()));
                continue;
            }
            if let Some((since, why)) = paused.take() {
                // Kept only for the engine's own pause of the stack (a seal, a hold, a freeze, the start after a seal):
                // a build or a lock not open is not a pause of the services.
                if !matches!(why.as_str(), "being built" | "not open") {
                    record_paused(&checks, since, now, &why);
                }
            }
            if round(
                &checks,
                &mut tracker,
                &mut addresses,
                &mut listing,
                clone_first,
            )
            .await
            {
                clone_first = false;
            }
        }
    });
}

/// The services the standing check asks, with their port: those the router serves (a public address and a port),
/// never a cron's. Pure.
pub fn asked_of(services: &[super::compose::plan::LocalService]) -> Vec<(String, u16)> {
    services
        .iter()
        .filter(|s| s.cron.is_none() && s.public_domain.is_some())
        .filter_map(|s| Some((s.key.clone(), s.port?)))
        .collect()
}

/// Why the engine itself has the stack not serving now, if it does: then the standing check asks nothing.
fn engine_holds(checks: &Arc<Checks>) -> Option<&'static str> {
    use super::types::LockState;
    match checks.host().lock_now() {
        LockState::Open => {}
        LockState::Sealing | LockState::Sealed => {
            return Some("paused by the engine (a seal: a copy or a save)");
        }
        _ => return Some("not open"),
    }
    if checks.host().building() {
        return Some("being built");
    }
    checks.host().engine_holds()
}

/// `S/paused.json`: the engine's last pause of the stack, by service (every one but a cron's):
/// `{ since, until, ms, why }`. Not an outage: nothing of it is unhealthy or recovered.
pub const PAUSED_FILE: &str = "paused.json";

fn record_paused(checks: &Arc<Checks>, since: i64, until: i64, why: &str) {
    let Some(plan) = checks.applied_plan.plan() else {
        return;
    };
    let row = serde_json::json!({
        "since": super::base::clock::iso(since),
        "until": super::base::clock::iso(until),
        "ms": until - since,
        "why": why,
    });
    let all: serde_json::Map<String, serde_json::Value> = plan
        .services
        .iter()
        .filter(|s| s.cron.is_none())
        .map(|s| (s.name.clone(), row.clone()))
        .collect();
    if all.is_empty() {
        return;
    }
    // Best effort: /state says the pause when the file is there; nothing else depends on it.
    let _ = super::base::file::write_atomic_if_changed(
        &checks.paths.state.join(PAUSED_FILE),
        serde_json::Value::Object(all).to_string(),
        0o600,
    );
    CHANGED.notify_waiters();
}

/// One round of asking. `true` when every service asked has answered once since its start (the clone's first start,
/// if it was one, is over).
async fn round(
    checks: &Arc<Checks>,
    tracker: &mut Tracker,
    addresses: &mut HashMap<String, String>,
    listing: &mut Listing,
    clone_first: bool,
) -> bool {
    let Some(plan) = checks.applied_plan.plan() else {
        return false;
    };
    // Only a service the router serves (it has a public address): a worker or a store that opens no public port is
    // judged by Docker's state and health alone (found live: a worker with no healthcheck said unhealthy for a port
    // 8080 it never opens).
    let ported = asked_of(&plan.services);
    if ported.is_empty() {
        tracker.keep_only(&[]);
        set_down(&checks.paths.state, tracker.down());
        return false;
    }
    let run = checks.docker().run;
    let mark = checks.host().container_events_mark();
    let Some(rows) = listing.rows(&run, &plan.slug, mark).await else {
        return false;
    };
    let mut asked: Vec<String> = Vec::new();
    let mut bounds: BTreeMap<String, i64> = BTreeMap::new();
    let now = super::base::clock::now_ms();
    // What an edit's sync saw answer since the last round is an answer here too.
    for key in take_confirmed(&checks.paths.state) {
        if let Some(Change::Up { since, until, why }) = tracker.observe(&key, now, Answer::Answers)
        {
            record_recovered(&checks.paths.state, &key, since, until, &why);
        }
    }
    // Services whose last edit failed: their refusal is that failure, not a start (web's dev server printed a syntax error and stopped answering after the edit, and /state
    // said it "starting" with a bound of 360 s while the feed said it crashed; the edit's own sync had made the
    // check count a new start).
    let failed_edits: Vec<String> = checks.host().dev_failed_names();
    for (key, port) in &ported {
        let mine: Vec<&super::docker::Container> = rows
            .iter()
            .filter(|r| &r.service == key && r.state == "running")
            .collect();
        // Kept by name and container id: a container recreated under the same name has another address.
        let names: Vec<String> = mine
            .iter()
            .map(|r| format!("{}@{}", r.name, r.id))
            .collect();
        if names.is_empty() {
            continue;
        }
        let mut ids: Vec<&str> = mine.iter().map(|r| r.id.as_str()).collect();
        ids.sort();
        let run_id = ids.join(",");
        asked.push(key.clone());
        look_up_addresses(&run, &names, addresses).await;
        let answer = ask_replicas(&names, *port, addresses).await;
        let bound_s = start_bound_s(&plan, key, clone_first);
        bounds.insert(key.clone(), bound_s);
        let edit_failed = plan
            .services
            .iter()
            .find(|s| &s.key == key)
            .is_some_and(|s| failed_edits.contains(&s.name));
        if edit_failed && matches!(answer, Answer::Refused(_)) {
            tracker.observe_start(key, now, Answer::Unknown, Some(&run_id), bound_s * 1000);
            tracker.not_a_start(key);
        }
        if let Some(change) = tracker.observe_start(key, now, answer, Some(&run_id), bound_s * 1000)
        {
            if let Change::Up { since, until, why } = &change {
                record_recovered(&checks.paths.state, key, *since, *until, why);
            }
            eprintln!("railway stack serve: {key}: {}", said(&change));
        }
    }
    restart_where_dependencies_are_up(
        &plan,
        &rows,
        &ported,
        &failed_edits,
        tracker,
        addresses,
        &run,
    )
    .await;
    tracker.keep_only(&asked);
    set_down(&checks.paths.state, tracker.down());
    set_starting(
        &checks.paths.state,
        tracker
            .starting()
            .into_iter()
            .map(|(key, since)| {
                let bound = bounds.get(&key).copied().unwrap_or(START_GRACE_MS / 1000);
                (key, (since, bound))
            })
            .collect(),
    );
    !asked.is_empty() && asked.iter().all(|key| tracker.answered_once(key))
}

/// The project's containers as last listed, and the mark of Docker's events they were listed under.
#[derive(Default)]
pub struct Listing {
    rows: Option<Vec<super::docker::Container>>,
    mark: Option<(String, u64, u64)>,
}

impl Listing {
    /// The containers of `slug`: listed again only when Docker's events of the project said something since the last
    /// listing (`mark` moved), or are not being had (`mark` is `None`). A round on a quiet stack asks Docker nothing.
    pub async fn rows(
        &mut self,
        run: &super::docker::DockerRun,
        slug: &str,
        mark: Option<(String, u64, u64)>,
    ) -> Option<Vec<super::docker::Container>> {
        let same = mark.is_some()
            && self.mark == mark
            && mark.as_ref().is_some_and(|(project, _, _)| project == slug);
        if same && let Some(rows) = &self.rows {
            return Some(rows.clone());
        }
        let rows = super::docker::containers_listed(run, slug).await;
        self.mark = rows.as_ref().and(mark);
        self.rows = rows.clone();
        rows
    }
}

/// Looks up the address of each container (`name@id`) not yet known.
async fn look_up_addresses(
    run: &super::docker::DockerRun,
    names: &[String],
    addresses: &mut HashMap<String, String>,
) {
    let missing: Vec<String> = names
        .iter()
        .filter(|n| !addresses.contains_key(*n))
        .cloned()
        .collect();
    if missing.is_empty() {
        return;
    }
    let by_name: Vec<String> = missing
        .iter()
        .map(|k| k.split('@').next().unwrap_or(k).to_string())
        .collect();
    let found = super::docker::addresses_by_name(run, &by_name).await;
    for key in &missing {
        let name = key.split('@').next().unwrap_or(key);
        if let Some((_, address)) = found.iter().find(|(n, _)| n.as_str() == name) {
            addresses.insert(key.clone(), address.clone());
        }
    }
}

/// Asks each replica's address: every replica must answer; one that refuses is the service's word. An address that
/// refused or could not be told is looked up again next round (it may no longer be this container's).
async fn ask_replicas(
    names: &[String],
    port: u16,
    addresses: &mut HashMap<String, String>,
) -> Answer {
    let mut answer = Answer::Unknown;
    for name in names {
        let Some(host) = addresses.get(name).cloned() else {
            continue;
        };
        match ask(&host, port).await {
            Answer::Refused(why) => {
                addresses.remove(name);
                answer = Answer::Refused(why);
                break;
            }
            Answer::Answers => answer = Answer::Answers,
            Answer::Unknown => {
                addresses.remove(name);
            }
        }
    }
    answer
}

/// A service's start budget in seconds, as the bring-up counts it (up.rs `start_budget`): a healthcheck's timeout
/// and a grace, or the allowance for a service with none (longer at a clone's first start).
fn start_bound_s(plan: &super::compose::plan::LocalPlan, key: &str, clone_first: bool) -> i64 {
    let service = plan.services.iter().find(|s| s.key == key);
    // A dev server is never said not answering for taking long to start: it is starting until it first answers.
    if service.is_some_and(super::compose::runs_dev_command) {
        return DEV_START_BOUND_S;
    }
    service
        .and_then(|s| s.healthcheck.as_ref())
        .map(|h| h.timeout_sec + super::up::GRACE_SECONDS)
        .unwrap_or(if clone_first {
            CLONE_START_S
        } else {
            super::up::NO_HEALTHCHECK_SECONDS
        }) as i64
}

/// A service not answering whose dependencies are all up again (a clone's api that died while its db recovered;
/// a db the engine or Docker started again under it) is started again once in this outage, as a developer would.
/// Not one whose last edit failed (its code is broken: a restart would change nothing).
async fn restart_where_dependencies_are_up(
    plan: &super::compose::plan::LocalPlan,
    rows: &[super::docker::Container],
    ported: &[(String, u16)],
    failed_edits: &[String],
    tracker: &mut Tracker,
    addresses: &mut HashMap<String, String>,
    run: &super::docker::DockerRun,
) {
    for service in plan.services.iter().filter(|s| !s.depends_on.is_empty()) {
        let key = &service.key;
        if !tracker.may_kick(key) || failed_edits.contains(&service.name) {
            continue;
        }
        let deps_up = service.depends_on.iter().all(|dep| {
            let running: Vec<&super::docker::Container> = rows
                .iter()
                .filter(|r| &r.service == dep && r.state == "running")
                .collect();
            !running.is_empty()
                && running
                    .iter()
                    .all(|r| r.health != "unhealthy" && r.health != "starting")
                && (!ported.iter().any(|(k, _)| k == dep) || tracker.answers(dep))
        });
        if !deps_up {
            continue;
        }
        let names: Vec<String> = rows
            .iter()
            .filter(|r| &r.service == key && r.state == "running")
            .map(|r| r.name.clone())
            .collect();
        if names.is_empty() {
            continue;
        }
        let mut args = vec!["restart".to_string(), "-t".into(), "3".into()];
        args.extend(names.iter().cloned());
        let restarted = run(args).await;
        tracker.kicked(key);
        for name in &names {
            addresses.remove(name);
        }
        eprintln!(
            "railway stack serve: {key}: started again: it did not answer and {} {} up (restart {})",
            service.depends_on.join(", "),
            if service.depends_on.len() > 1 {
                "are"
            } else {
                "is"
            },
            if restarted.status == 0 {
                "done"
            } else {
                "refused"
            }
        );
    }
}

fn said(change: &Change) -> String {
    match change {
        Change::Down { why, .. } => format!("{why}; said unhealthy"),
        Change::Up { since, until, .. } => {
            format!(
                "answers again after {} s not answering",
                (until - since) / 1000
            )
        }
    }
}

/// `S/recovered.json`: the last outage of each service that answers again, for /state.recovered.
pub const RECOVERED_FILE: &str = "recovered.json";

fn record_recovered(state_dir: &Path, key: &str, since: i64, until: i64, why: &str) {
    let file = state_dir.join(RECOVERED_FILE);
    // None yet, or one that does not parse: started afresh.
    let mut all: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    all.insert(
        key.to_string(),
        serde_json::json!({
            "since": super::base::clock::iso(since),
            "until": super::base::clock::iso(until),
            "ms": until - since,
            "why": why,
        }),
    );
    // Best effort: /state says the last outage when the file is there; nothing else depends on it.
    let _ = super::base::file::write_atomic_if_changed(
        &file,
        serde_json::Value::Object(all).to_string(),
        0o600,
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // "a round on a quiet stack asks Docker nothing": the project is listed again only when Docker's events of it
    // moved, or are not being had.
    #[tokio::test]
    async fn the_project_is_listed_again_only_when_its_events_moved() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let asked = Arc::new(AtomicU32::new(0));
        let counted = asked.clone();
        let run: super::super::docker::DockerRun = Arc::new(move |_args: Vec<String>| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                super::super::docker::RunOut {
                    status: 0,
                    ..Default::default()
                }
            })
        });
        let mut listing = Listing::default();
        let mark = |heard: u64| Some(("s".to_string(), 1, heard));
        assert!(listing.rows(&run, "s", mark(0)).await.is_some());
        assert!(listing.rows(&run, "s", mark(0)).await.is_some());
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "nothing happened: not listed again"
        );
        listing.rows(&run, "s", mark(1)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 2, "an event: listed again");
        listing.rows(&run, "s", None).await;
        listing.rows(&run, "s", None).await;
        assert_eq!(
            asked.load(Ordering::SeqCst),
            4,
            "no events had: listed every round"
        );
        listing.rows(&run, "s", mark(1)).await;
        listing.rows(&run, "other", mark(1)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 6, "another project: listed");
    }

    // "a dev server is starting until it first answers": its start bound is not the service's budget.
    #[test]
    fn a_dev_server_has_no_start_bound_of_minutes() {
        let mut plan: super::super::compose::plan::LocalPlan =
            serde_json::from_str(include_str!("plan_fixtures/plans/demo.json")).unwrap();
        let at = plan
            .services
            .iter()
            .position(|s| s.build.is_some() && s.cron.is_none())
            .unwrap();
        let key = plan.services[at].key.clone();
        let before = start_bound_s(&plan, &key, false);
        assert!(before < DEV_START_BOUND_S);
        plan.services[at].dev = Some(super::super::compose::plan::DevSpec {
            command: Some("vite".into()),
            reload: super::super::types::Reload::Watches,
            mount: "/app".into(),
            keep: vec![],
            install: None,
        });
        assert_eq!(start_bound_s(&plan, &key, false), DEV_START_BOUND_S);
    }

    // A hot reload (the port closed for two seconds) is not called a failure; a crash that leaves the dev program
    // running and the port closed is, after the grace; answering again is said up, with the outage.
    #[test]
    pub(crate) fn a_closed_port_is_said_after_the_grace_and_a_reload_is_not() {
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 3333 (connection refused)".into());
        assert_eq!(t.observe("api", 0, Answer::Answers), None);
        assert_eq!(t.observe("api", 2000, refused()), None);
        assert_eq!(
            t.observe("api", 4000, Answer::Answers),
            None,
            "a reload of two seconds"
        );
        assert!(t.down().is_empty());
        assert_eq!(t.observe("api", 10_000, refused()), None);
        assert_eq!(t.observe("api", 12_000, refused()), None);
        assert_eq!(
            t.observe("api", 13_000, Answer::Unknown),
            None,
            "not known says nothing"
        );
        assert_eq!(
            t.observe("api", 15_000, refused()),
            Some(Change::Down {
                since: 10_000,
                why: "it does not answer on port 3333 (connection refused)".into()
            })
        );
        assert_eq!(t.down()["api"].0, 10_000);
        assert_eq!(t.observe("api", 17_000, refused()), None, "said once");
        assert_eq!(
            t.observe("api", 20_000, Answer::Answers),
            Some(Change::Up {
                since: 10_000,
                until: 20_000,
                why: "it does not answer on port 3333 (connection refused)".into()
            })
        );
        assert!(t.down().is_empty());
    }

    // The engine's own pause: refusals before it are forgotten, so a service that does not answer for a few
    // seconds after the resume is not said down; one that still does not answer 5 s after the resume is.
    #[test]
    pub(crate) fn a_pause_of_the_engine_is_not_an_outage_and_a_failure_after_it_is_caught() {
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 5432 (connection refused)".into());
        assert_eq!(t.observe("db", 0, Answer::Answers), None);
        assert_eq!(t.observe("db", 2000, refused()), None, "the pause begins");
        // Paused from 3000 to 12000: nothing asked, the refusal forgotten.
        t.forget_refusals();
        assert_eq!(
            t.observe("db", 12_000, refused()),
            None,
            "resumed, coming up"
        );
        assert_eq!(
            t.observe("db", 14_000, Answer::Answers),
            None,
            "up: no outage said"
        );
        assert!(t.down().is_empty());
        // A real failure right after the next resume is still caught, 5 s after its first refusal.
        t.forget_refusals();
        assert_eq!(t.observe("db", 20_000, refused()), None);
        assert!(matches!(
            t.observe("db", 25_000, refused()),
            Some(Change::Down { since: 20_000, .. })
        ));
    }

    // Said, recovered, and the same reason again (look h on 939fb5a4: a slow start said api down once, then the break
    // went unsaid): said again after the grace. A pause in between leaves nothing said behind it.
    #[test]
    pub(crate) fn the_same_reason_after_a_recovery_is_said_again() {
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 3333 (connection refused)".into());
        // The slow start: said, then up.
        t.observe("api", 0, refused());
        assert!(matches!(
            t.observe("api", 6000, refused()),
            Some(Change::Down { .. })
        ));
        assert!(matches!(
            t.observe("api", 8000, Answer::Answers),
            Some(Change::Up { .. })
        ));
        assert!(t.down().is_empty());
        // The break, same port, same words: said again 5 s after its first refusal.
        assert_eq!(t.observe("api", 100_000, refused()), None);
        assert!(matches!(
            t.observe("api", 105_000, refused()),
            Some(Change::Down { since: 100_000, .. })
        ));
        // Up, then a pause of the engine's own, then the same break after the resume: said again, from the resume.
        assert!(matches!(
            t.observe("api", 110_000, Answer::Answers),
            Some(Change::Up { .. })
        ));
        t.observe("api", 111_000, refused());
        t.forget_refusals();
        assert!(t.down().is_empty(), "a pause leaves nothing said");
        assert_eq!(t.observe("api", 130_000, refused()), None);
        assert!(matches!(
            t.observe("api", 135_000, refused()),
            Some(Change::Down { since: 130_000, .. })
        ));
    }

    // The lines said of a service gone bad are of its current run: never an error its previous run printed (found
    // live: a TypeScript error at a line that no longer existed, said after a reload).
    #[test]
    pub(crate) fn unhealthy_lines_are_of_the_current_run() {
        let lines: Vec<String> = [
            "src/index.ts(34,6): error TS2304: Cannot find name 'is'.",
            "[nodemon] app crashed - waiting for file changes before starting...",
            "[nodemon] restarting due to changes...",
            "[nodemon] starting `ts-node src/index.ts`",
            "listening on 3333",
        ]
        .map(String::from)
        .to_vec();
        let run = crate::commands::stack_engine::docker::output_watch::this_run(&lines);
        assert_eq!(
            run.first().map(String::as_str),
            Some("[nodemon] starting `ts-node src/index.ts`")
        );
        assert!(!run.iter().any(|l| l.contains("TS2304")));
        let plain = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            crate::commands::stack_engine::docker::output_watch::this_run(&plain),
            plain
        );
    }

    // A service that has not answered once since its start is starting: not said down after 5 s, only after the start
    // grace; once it has answered, the 5 s grace again. A new start (other containers) starts over.
    #[test]
    pub(crate) fn a_start_is_given_the_start_grace_and_a_dependant_is_started_again_once() {
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 3333 (connection refused)".into());
        assert_eq!(t.observe_run("api", 0, refused(), Some("c1")), None);
        assert_eq!(
            t.observe_run("api", 30_000, refused(), Some("c1")),
            None,
            "starting"
        );
        assert!(matches!(
            t.observe_run("api", START_GRACE_MS, refused(), Some("c1")),
            Some(Change::Down { .. })
        ));
        // Said down: may be started again once; after that, not again in this outage.
        assert!(t.may_kick("api"));
        t.kicked("api");
        assert!(!t.may_kick("api"));
        // Its new start answers: up, and the 5 s grace from now on.
        assert!(matches!(
            t.observe_run("api", 100_000, Answer::Answers, Some("c1")),
            Some(Change::Up { .. })
        ));
        assert_eq!(t.observe_run("api", 101_000, refused(), Some("c1")), None);
        assert!(matches!(
            t.observe_run("api", 106_000, refused(), Some("c1")),
            Some(Change::Down { .. })
        ));
        assert!(t.may_kick("api"), "a new outage may be started again once");
        // Other containers: a new start, starting again.
        assert!(matches!(
            t.observe_run("api", 107_000, Answer::Answers, Some("c2")),
            Some(Change::Up { .. })
        ));
        assert_eq!(t.observe_run("db", 0, Answer::Answers, Some("d1")), None);
        assert!(t.answers("db"));
    }

    // A fix said live by the edit's own probe, and /state still said web "does not answer" for
    // 13 s. A sync's confirmation ends the outage at once: not down, not starting, and the next round takes it as an
    // answer (the recovery is recorded once).
    #[test]
    pub(crate) fn a_sync_that_saw_the_service_answer_ends_its_outage_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let mut down = BTreeMap::new();
        down.insert(
            "web".to_string(),
            (1_000, "it does not answer on port 8080".to_string()),
        );
        set_down(state, down);
        assert!(down_of(state).contains_key("web"));
        confirmed_answering(state, "web", "web", 5_000);
        assert!(down_of(state).is_empty());
        assert_eq!(confirmed_at(state, "web"), Some(5_000));
        let mut t = Tracker::new(5000);
        t.observe("web", 0, Answer::Answers);
        t.observe("web", 1_000, Answer::Refused("refused".into()));
        assert!(matches!(
            t.observe("web", 6_000, Answer::Refused("refused".into())),
            Some(Change::Down { .. })
        ));
        let taken = take_confirmed(state);
        assert_eq!(taken, ["web"]);
        assert!(matches!(
            t.observe(&taken[0], 7_000, Answer::Answers),
            Some(Change::Up { .. })
        ));
        assert!(t.down().is_empty());
        assert!(take_confirmed(state).is_empty(), "taken once");
    }

    #[test]
    pub(crate) fn a_failed_edit_is_not_a_start() {
        // An edit's sync is a pause of the engine's, after which every
        // service is starting again; web's dev server, broken by the edit, then said "starting, bound 360 s" for its
        // whole outage while the feed said crashed. A service whose last edit failed is not starting: its refusal is
        // said after the 5 s grace, in its own words.
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 8080 (connection refused)".into());
        t.observe_start("web", 0, Answer::Answers, Some("w1"), 360_000);
        t.forget_refusals();
        t.observe_start("web", 1_000, Answer::Unknown, Some("w1"), 360_000);
        t.not_a_start("web");
        assert_eq!(
            t.observe_start("web", 1_000, refused(), Some("w1"), 360_000),
            None
        );
        assert!(t.starting().is_empty(), "not starting");
        t.not_a_start("web");
        match t.observe_start("web", 6_000, refused(), Some("w1"), 360_000) {
            Some(Change::Down { why, .. }) => {
                assert_eq!(why, "it does not answer on port 8080 (connection refused)")
            }
            other => panic!("{other:?}"),
        }
    }

    // A service started again under a new run (its containers replaced) is starting again: refused within its start
    // bound it is not said down, though it answered under its run before.
    #[test]
    pub(crate) fn a_new_run_after_an_answer_is_starting_again() {
        let mut t = Tracker::new(5000);
        let refused = || Answer::Refused("connection refused".into());
        assert_eq!(
            t.observe_start("api", 0, Answer::Answers, Some("a"), 60_000),
            None
        );
        assert_eq!(
            t.observe_start("api", 1_000, refused(), Some("b"), 60_000),
            None
        );
        assert_eq!(
            t.observe_start("api", 10_000, refused(), Some("b"), 60_000),
            None
        );
        assert_eq!(t.starting().get("api"), Some(&1_000));
        assert!(t.down().is_empty());
        assert!(matches!(
            t.observe_start("api", 61_000, refused(), Some("b"), 60_000),
            Some(Change::Down { since: 1_000, .. })
        ));
    }

    // A clone's api, slow to answer after its start (173 s measured): starting until its start bound, then said with the
    // bound; after an engine's pause, the same (a new start).
    #[test]
    pub(crate) fn a_slow_start_is_starting_until_its_bound() {
        let mut t = Tracker::new(5000);
        let refused =
            || Answer::Refused("it does not answer on port 3333 (connection refused)".into());
        assert_eq!(
            t.observe_start("api", 0, refused(), Some("c1"), 120_000),
            None
        );
        assert_eq!(t.starting().get("api"), Some(&0));
        assert_eq!(
            t.observe_start("api", 60_000, refused(), Some("c1"), 120_000),
            None
        );
        assert!(t.down().is_empty(), "starting, not down");
        match t.observe_start("api", 121_000, refused(), Some("c1"), 120_000) {
            Some(Change::Down { why, .. }) => assert!(
                why.starts_with(
                    "it has not answered since it started 121 s ago (its start bound is 120 s)"
                ),
                "{why}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(t.starting().is_empty());
        assert!(matches!(
            t.observe_start("api", 125_000, Answer::Answers, Some("c1"), 120_000),
            Some(Change::Up { .. })
        ));
        // An answered service that refuses: 5 s.
        t.observe_start("api", 130_000, refused(), Some("c1"), 120_000);
        assert!(matches!(
            t.observe_start("api", 135_000, refused(), Some("c1"), 120_000),
            Some(Change::Down { .. })
        ));
        assert!(matches!(
            t.observe_start("api", 136_000, Answer::Answers, Some("c1"), 120_000),
            Some(Change::Up { .. })
        ));
        // A pause of the engine's own: its start again is given the bound.
        t.forget_refusals();
        assert_eq!(
            t.observe_start("api", 140_000, refused(), Some("c1"), 120_000),
            None
        );
        assert_eq!(
            t.observe_start("api", 150_000, refused(), Some("c1"), 120_000),
            None,
            "starting after the pause"
        );
    }

    // The nine's down-then-up (b9921fd5): a worker with a declared port it never opens held startPhase "starting"
    // for its whole start bound after a pause, though api answered. Only a service the router serves is asked; after
    // a pause and api's first answer nothing is said starting.
    #[test]
    pub(crate) fn after_a_down_and_up_only_a_routed_service_must_answer() {
        let service = |key: &str, public: bool| {
            let mut s: super::super::compose::plan::LocalService =
                serde_json::from_value(super::super::compose::hand_service(serde_json::json!({ "key": key, "name": key, "address": key, "kind": "code", "image": "x", "port": 8080, "replicas": 1, "declaredReplicas": 1, "restart": "always", "env": {}, "privateDomain": format!("{key}.railway.internal") })))
                    .expect("a service");
            if public {
                s.public_domain = Some(format!("{key}.example.app"));
            }
            s
        };
        let asked = asked_of(&[service("api", true), service("worker", false)]);
        assert_eq!(asked, vec![("api".to_string(), 8080)]);
        let mut t = Tracker::new(5000);
        t.observe_start("api", 0, Answer::Answers, Some("a1"), 120_000);
        // The down and up: the engine's own pause, then api starts again and answers.
        t.forget_refusals();
        t.observe_start(
            "api",
            10_000,
            Answer::Refused("x".into()),
            Some("a1"),
            120_000,
        );
        assert!(!t.starting().is_empty(), "starting until it answers");
        t.observe_start("api", 15_000, Answer::Answers, Some("a1"), 120_000);
        assert!(
            t.starting().is_empty(),
            "ready once the routed service answers"
        );
    }
}
