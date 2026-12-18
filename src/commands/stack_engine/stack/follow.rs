//! One wave followed to its end, with when each key's container was first seen and its budget.
//!
//! What it does:
//! - `compose up` runs WHILE the wave is followed (its result is read when it ends), and a container left from before
//!   the wave counts only once `up` has ended and left it in place; a pre-deploy container only once `up` has ended.
//! - It looks when Docker says something happened (`docker events`, [`docker::EventSource`]), when `up` ends, when a
//!   probe of its own answers, and once a second regardless (`compose::list_again`).
//! - A NEW container with a healthcheck is asked its own check by the follower while Docker still says `starting`,
//!   quickly at first and then less often (`compose::next_probe_delay`): on Linux by a connection to its address
//!   (stack/probe.rs `direct_probe`) and, every 5 s beside that or where there is none, by `docker exec <name> /bin/sh -c
//!   <the check>`. A pass is health, before Docker's own word. Docker's `unhealthy` is checked again by the
//!   container's own check before it fails the wave.
//! - A new container that exits non-zero is a crash, known by its `die` event; on a first bring-up (crash limit 2) it
//!   is started again by its labelled policy (`docker::WaveRetries`, the workspace path renders `restart: no`), said
//!   once, and the wave fails at the second ("keeps crashing (exited 2 times)").
//! - A service whose plan holds a reference to a service that is off in the slice, whose health request has been
//!   ANSWERED and failed for 30 s without a break, is failed with that reference named as the likely cause.
//! - A new container with no healthcheck must have stayed up a moment (1 s) since it last started; one under a
//!   watching dev command is read for its watcher's word, and "its program exited under its dev command" fails it.
//! - The budget of each key is `start_budget`'s, counted from when its container was first seen.
//!
//! Not here, said plainly: the fall-back loop after a dev-command trial is stack/fallback.rs's; the `line` and
//! `track` output (the console and the events file) is up.rs's.

use super::super::base::lock::LockAnyway;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::mpsc;

use super::super::compose;
use super::super::docker::output_watch::{WatcherWord, watcher_verdict};
use super::super::docker::{self, Container, WaveRetries};
use super::super::plan::{Healthcheck, LocalPlan, LocalService};
use super::super::up::{HealthFailed, Seen, Wave, WaveOutcome, start_budget, wave_seen};
use super::probe::{self, ProbeAnswer, ProbeTarget};
use super::trial::{
    ENDED_BY_A_NEWER_REQUEST, TrialSeen, dev_trial_verdict, listens_only_on_loopback,
    loopback_only_verdict, newer_requests,
};
use super::{Cmd, DockerStack, compose_said};

/// How long a health request must have answered and failed before a dead reference is named as the cause.
pub const DEAD_REFERENCE_START_MS: i64 = 30_000;
/// No container at all for a key this long after the wave began.
pub const CREATE_SECONDS: i64 = 1800;
/// The bound of a check run in the container with `docker exec`.
const EXEC_PROBE_MS: u64 = 5000;
/// How often a dev server on trial that does not answer yet is looked at from inside (`listens_out_of_reach`).
const LISTENERS_EVERY_MS: i64 = 2000;

/// Where one new container's own asking stands.
#[derive(Debug, Clone)]
struct ProbeState {
    passed: bool,
    asking: bool,
    next_at: i64,
    delay: f64,
    asked: u32,
    since: Option<i64>,
    exec_at: Option<i64>,
    no_direct: bool,
    failing: Option<i64>,
}

impl ProbeState {
    fn new(now: i64) -> Self {
        Self {
            passed: false,
            asking: false,
            next_at: now,
            delay: compose::PROBE_FIRST_MS as f64,
            asked: 0,
            since: None,
            exec_at: None,
            no_direct: false,
            failing: None,
        }
    }
}

/// What a probe task or the address lookup sends back to the loop.
enum Told {
    Probe {
        id: String,
        answer: ProbeAnswer,
        answered: bool,
        inside: bool,
        /// It was a connection at its address (a dev command's port), which costs nothing to ask again soon.
        connected: bool,
        took_ms: f64,
    },
    Addresses {
        wanted: Vec<String>,
        found: HashMap<String, String>,
    },
}

fn fail(key: &str, reason: String, lines: Vec<String>) -> WaveOutcome {
    WaveOutcome {
        ok: false,
        key: Some(key.to_string()),
        reason: Some(reason),
        lines,
        health: None,
    }
}

/// [`fail`] for a service that was not healthy, and how.
fn fail_health(key: &str, reason: String, lines: Vec<String>, health: HealthFailed) -> WaveOutcome {
    WaveOutcome {
        health: Some(health),
        ..fail(key, reason, lines)
    }
}

/// What one wave is followed for: its plan, its keys, its Compose project, Docker's events about it, and the keys
/// whose dev command is on trial.
struct WaveAsk<'a> {
    plan: &'a LocalPlan,
    wave: &'a Wave,
    compose: &'a docker::Compose,
    events: &'a dyn docker::EventSource,
    trial: &'a HashSet<String>,
}

impl DockerStack {
    /// A wave: `compose up` started and followed.
    /// The same, and `then` run in the background once `up` has returned (the data wave's early create of the
    /// services' containers): kept in `created`, which the next wave awaits.
    pub(super) async fn follow_wave_then(
        &self,
        plan: &LocalPlan,
        wave: &Wave,
        compose: &docker::Compose,
        args: Vec<String>,
        then: Option<Cmd>,
        trial: HashSet<String>,
    ) -> WaveOutcome {
        let mut all = compose.base();
        all.extend(args);
        let exec = self.exec.clone();
        let created = self.created.clone();
        let mut up = Box::pin(async move {
            let out = exec.run(Cmd::docker(all)).await;
            if let Some(then) = then {
                let exec = exec.clone();
                *created.lock().await = Some(tokio::spawn(async move {
                    let _ = exec.run(then).await;
                }));
            }
            (out.status, format!("{}{}", out.stdout, out.stderr))
        });
        // Started now, before anything is listed.
        let mut up_result = (&mut up).now_or_never();
        let events = (self.options.events)(&compose.project);
        let ask = WaveAsk {
            plan,
            wave,
            compose,
            events: events.as_ref(),
            trial: &trial,
        };
        let outcome = self.follow(ask, &mut up, &mut up_result).await;
        events.close();
        // Nothing else may touch the project until Compose has exited.
        if up_result.is_none() {
            let _ = up.await;
        }
        outcome
    }

    async fn follow(
        &self,
        ask: WaveAsk<'_>,
        up: &mut (impl std::future::Future<Output = (i32, String)> + Unpin),
        up_result: &mut Option<(i32, String)>,
    ) -> WaveOutcome {
        let WaveAsk {
            plan,
            wave,
            compose,
            events,
            trial,
        } = ask;
        let run = self.run_docker();
        let clock = tokio::time::Instant::now();
        let ms = move || clock.elapsed().as_millis() as i64;
        let before: HashSet<String> = self.before.lock_anyway().clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<Told>();
        let mut follow = WaveFollow {
            stack: self,
            plan,
            wave,
            trial,
            events,
            retrying: WaveRetries::new(run.clone()),
            run,
            before,
            tx,
            up_ended: false,
            soonest: i64::MAX,
            done: HashSet::new(),
            seen: HashMap::new(),
            healthy_said: HashSet::new(),
            probes: HashMap::new(),
            addresses: HashMap::new(),
            addressing: false,
            crashes: HashMap::new(),
            last_exit: HashMap::new(),
            said: HashSet::new(),
            last_start: HashMap::new(),
            last_inspect: 0,
            rows: Vec::new(),
            listed: None,
            listeners_at: HashMap::new(),
            requests_at_start: newer_requests(&self.state_dir),
        };
        let expected = &wave.keys;
        loop {
            let now = ms();
            // What the probe tasks said since the last turn.
            while let Ok(told) = rx.try_recv() {
                follow.take_told(told, ms());
            }
            let drained = events.drain();
            let restarted = follow.hear(&drained, now).await;
            follow.up_ended = up_result.is_some();
            follow
                .look(compose, drained.len(), restarted, now, ms)
                .await;
            follow.say_seen(now);
            follow.soonest = i64::MAX;
            for key in expected {
                if follow.done.contains(key) {
                    continue;
                }
                if let ControlFlow::Break(Some(failed)) = follow.judge(key, now, up_result).await {
                    return failed;
                }
            }
            if now - follow.last_inspect > 1000 {
                follow.last_inspect = now;
            }
            if follow.done.len() == expected.len() {
                // Every service looks ready, but Compose may still be working: nothing else may touch the project until
                // it exits.
                let finished = match up_result.take() {
                    Some(result) => result,
                    None => (&mut *up).await,
                };
                if finished.0 == 0 {
                    *up_result = Some(finished);
                    return WaveOutcome {
                        ok: true,
                        ..Default::default()
                    };
                }
                *up_result = Some(finished);
            }
            if let Some((_, output)) = up_result.as_ref().filter(|r| r.0 != 0) {
                return follow.up_failed(output).await;
            }
            if let Some(failed) = follow.overdue(now).await {
                return failed;
            }
            if let Some(failed) = follow.never_created(now) {
                return failed;
            }
            // Until Docker says something changed, `compose up` exits or a probe of ours is due; a look every second
            // regardless.
            if let Some(next) = follow.retrying.next(now) {
                follow.soonest = follow.soonest.min(next);
            }
            let wait = follow
                .soonest
                .clamp(20, 1000)
                .min(self.options.poll.as_millis() as i64)
                .max(0) as u64;
            let up_pending = up_result.is_none();
            tokio::select! {
                _ = events.wait(wait) => {}
                result = &mut *up, if up_pending => { *up_result = Some(result); }
                Some(told) = rx.recv() => { follow.take_told(told, ms()); }
            }
        }
    }

    /// A key ready: said to whoever listens for it (the daemon's hold lets go of that service then).
    fn ready_said(&self, key: &str, recovered_after: Option<u32>) {
        if let Some(listen) = &self.options.on_ready {
            listen(key, recovered_after);
        }
    }
}

/// What one check of a key's turn decided: go on to the next check (`Continue`), leave the key for the next turn
/// (`Break(None)`), or fail the wave (`Break(Some(outcome))`).
/// How many times a new container may exit non-zero before its wave fails.
const CRASH_LIMIT: u32 = 2;

type KeyTurn = ControlFlow<Option<WaveOutcome>>;

/// The key is not ready this turn; it is looked at again on the next.
const WAIT: KeyTurn = ControlFlow::Break(None);

fn failed(outcome: WaveOutcome) -> KeyTurn {
    ControlFlow::Break(Some(outcome))
}

/// One wave being followed: what it is of, and what the follower has learned so far, turn after turn.
struct WaveFollow<'a> {
    stack: &'a DockerStack,
    plan: &'a LocalPlan,
    wave: &'a Wave,
    /// The keys whose dev command is on trial.
    trial: &'a HashSet<String>,
    events: &'a dyn docker::EventSource,
    run: docker::DockerRun,
    /// The containers that were there before the wave.
    before: HashSet<String>,
    tx: mpsc::UnboundedSender<Told>,
    /// Whether `compose up` has ended, as of this turn.
    up_ended: bool,
    /// The soonest a look is due again this turn, in ms.
    soonest: i64,
    done: HashSet<String>,
    /// When each key's container was first seen.
    seen: HashMap<String, i64>,
    healthy_said: HashSet<String>,
    probes: HashMap<String, ProbeState>,
    addresses: HashMap<String, String>,
    addressing: bool,
    crashes: HashMap<String, u32>,
    last_exit: HashMap<String, i64>,
    retrying: WaveRetries,
    /// The keys that crashed once and were let try again (said when they come up).
    said: HashSet<String>,
    last_start: HashMap<String, i64>,
    last_inspect: i64,
    rows: Vec<Container>,
    /// When the rows were last read, and whether `up` had ended then.
    listed: Option<(i64, bool)>,
    /// When each dev server on trial was last looked at from inside (`listens_out_of_reach`).
    listeners_at: HashMap<String, i64>,
    /// How many `/dev` requests had been taken when the wave began (`trial::dev_asks`).
    requests_at_start: u64,
}

impl WaveFollow<'_> {
    fn one_shot(&self) -> bool {
        self.wave.one_shot
    }

    fn healthy(&self, row: &Container) -> bool {
        row.health == "healthy" || self.probes.get(&row.id).is_some_and(|p| p.passed)
    }

    fn since_seen(&self, key: &str, now: i64) -> i64 {
        now - self.seen.get(key).copied().unwrap_or(now)
    }

    async fn last_lines(&self, name: &str) -> Vec<String> {
        self.stack.last_lines(&self.run, name).await
    }

    /// Docker's events since the last turn: a new container of this wave exiting non-zero is a crash, known the moment
    /// it happens, and retried by its policy. The containers started again by their policy now.
    async fn hear(&mut self, drained: &[docker::ContainerEvent], now: i64) -> usize {
        for event in drained {
            if event.action == "die" {
                self.retrying.exited(&event.id);
            }
            let code = event.exit_code.unwrap_or(0);
            if event.action == "die"
                && !self.one_shot()
                && self.wave.keys.contains(&event.service)
                && !self.before.contains(&event.id)
                && code != 0
            {
                let crashed = self.crashes.entry(event.service.clone()).or_insert(0);
                *crashed += 1;
                let crashed = *crashed;
                self.last_exit.insert(event.service.clone(), code);
                self.retrying
                    .died(&event.id, code, crashed, CRASH_LIMIT, now)
                    .await;
            }
            if event.action == "start" || event.action == "die" {
                self.last_start.insert(event.id.clone(), now);
            }
        }
        let restarted = self.retrying.run(now).await;
        for id in &restarted {
            self.last_start.insert(id.clone(), now);
        }
        restarted.len()
    }

    /// The project's containers, read again when something may have changed (`compose::list_again`).
    async fn look(
        &mut self,
        compose: &docker::Compose,
        drained: usize,
        restarted: usize,
        now: i64,
        ms: impl Fn() -> i64,
    ) {
        if compose::list_again(
            self.listed.is_some(),
            (now - self.listed.map_or(0, |l| l.0)) as f64,
            drained,
            restarted,
            self.listed.map(|l| l.1) != Some(self.up_ended),
            self.events.live(),
        ) {
            // A listing that failed: the rows seen last stand this turn, and it is asked again the next.
            if let Some(now_rows) = compose.ps().await {
                self.rows = now_rows;
                self.listed = Some((ms(), self.up_ended));
            }
        }
    }

    /// When each key's container was first seen (one left from before counts once `up`
    /// ended). Each key's `starting` the first time its container is seen, and `healthy` the first time all of its
    /// containers are, told to the bring-up as they happen.
    fn say_seen(&mut self, now: i64) {
        let one_shot = self.one_shot();
        for key in &self.wave.keys {
            let current: Vec<&Container> = self
                .rows
                .iter()
                .filter(|r| &r.service == key)
                .filter(|r| self.up_ended || one_shot || !self.before.contains(&r.id))
                .collect();
            if current.is_empty() {
                continue;
            }
            if !self.seen.contains_key(key) {
                self.seen.insert(key.clone(), now);
                if !one_shot {
                    let unchanged = self
                        .rows
                        .iter()
                        .filter(|r| &r.service == key)
                        .all(|r| self.before.contains(&r.id));
                    wave_seen(Seen::Starting {
                        key: key.clone(),
                        unchanged,
                    });
                }
            }
            if !one_shot
                && !self.healthy_said.contains(key)
                && current.iter().all(|r| r.health == "healthy")
            {
                self.healthy_said.insert(key.clone());
                wave_seen(Seen::Healthy {
                    key: key.clone(),
                    ms: self.since_seen(key, now),
                });
            }
        }
    }

    /// One key's turn: each check in order, until one leaves it for later or fails the wave; ready when none did.
    async fn judge(&mut self, key: &str, now: i64, up_result: &Option<(i32, String)>) -> KeyTurn {
        let mine: Vec<Container> = self
            .rows
            .iter()
            .filter(|r| r.service == key)
            .cloned()
            .collect();
        if mine.is_empty() {
            return WAIT;
        }
        // A container from the previous run may be about to be replaced; it counts once `up` has left it in place.
        if !self.up_ended && mine.iter().any(|r| self.before.contains(&r.id)) {
            return WAIT;
        }
        if self.one_shot() {
            return self.judge_pre_deploy(key, &mine).await;
        }
        let service = self.plan.service_by_key(key);
        let wanted = service.map_or(1, |s| s.replicas) as usize;
        // A service that exits 0 and is not restarted for it (any policy but always) has finished its work: a
        // result, not a failure, as production calls the deployment a success.
        let runs_once = service.is_some_and(|s| s.exit_0_is_done());
        if runs_once
            && self.up_ended
            && mine.len() >= wanted
            && mine.iter().all(|r| r.state == "exited" && r.exit_code == 0)
        {
            self.done.insert(key.to_string());
            wave_seen(Seen::Ready {
                key: key.to_string(),
                ms: self.since_seen(key, now),
                ran_to_completion: true,
            });
            return WAIT;
        }
        self.judge_dead(key, &mine, up_result).await?;
        self.recheck_unhealthy(key, &mine, now).await?;
        self.recheck_changed(key, &mine, now).await?;
        // A dev server is waited for until it answers; a newer `/dev` request ends that wait.
        if service.is_some_and(compose::runs_dev_command)
            && !mine.iter().any(|r| self.healthy(r))
            && newer_requests(&self.stack.state_dir) != self.requests_at_start
        {
            return failed(fail(key, ENDED_BY_A_NEWER_REQUEST.into(), Vec::new()));
        }
        if self.trial.contains(key) {
            self.judge_trial(key, &mine).await?;
        }
        self.judge_crashes(key, &mine, now).await?;
        if let Some(service) = service
            && let Some(check) = compose::effective_healthcheck(service)
        {
            self.ask_probes(key, service, &check, &mine, now).await?;
        }
        let ready = mine
            .iter()
            .filter(|r| r.state == "running" && (r.health.is_empty() || self.healthy(r)))
            .count();
        if ready < wanted
            || mine
                .iter()
                .any(|r| r.health == "starting" && !self.healthy(r))
        {
            return WAIT;
        }
        if mine.iter().any(|r| r.health.is_empty()) {
            self.judge_unprobed(key, &mine, now).await?;
        }
        self.done.insert(key.to_string());
        wave_seen(Seen::Ready {
            key: key.to_string(),
            ms: self.since_seen(key, now),
            ran_to_completion: false,
        });
        self.stack.ready_said(
            key,
            self.said
                .contains(key)
                .then(|| self.crashes.get(key).copied().unwrap_or(0)),
        );
        ControlFlow::Continue(())
    }

    /// A pre-deploy container is reused, so this run must have finished: done when it exited 0.
    async fn judge_pre_deploy(&mut self, key: &str, mine: &[Container]) -> KeyTurn {
        if !self.up_ended {
            return WAIT;
        }
        // Its container gone between the listing and this turn (removed by hand): waited for again, as one not yet made.
        let Some(container) = mine.first() else {
            return WAIT;
        };
        if container.state != "exited" {
            return WAIT;
        }
        if container.exit_code != 0 {
            let lines = self.last_lines(&container.name).await;
            return failed(fail(
                key,
                format!("pre-deploy exited {}", container.exit_code),
                lines,
            ));
        }
        self.done.insert(key.to_string());
        WAIT
    }

    /// A container that exited (and is not being started again) once `up` ended fails the wave, unless its crashes
    /// already spent the retries (then the crash count says it).
    async fn judge_dead(
        &self,
        key: &str,
        mine: &[Container],
        up_result: &Option<(i32, String)>,
    ) -> KeyTurn {
        let dead = mine
            .iter()
            .find(|r| (r.state == "exited" || r.state == "dead") && !self.retrying.has(&r.id));
        let crashed = self.crashes.get(key).copied().unwrap_or(0);
        let spent = crashed >= CRASH_LIMIT;
        if let (Some(dead), Some((status, output))) = (dead, up_result.as_ref())
            && !spent
        {
            let reason = if *status != 0 {
                format!(
                    "exited {}; docker compose up said: {}",
                    dead.exit_code,
                    compose_said(output)
                )
            } else {
                format!("exited {}", dead.exit_code)
            };
            let lines = self.last_lines(&dead.name).await;
            return failed(fail(key, reason, lines));
        }
        ControlFlow::Continue(())
    }

    /// Docker's "unhealthy" is as old as its last check: the container's own check is run now.
    async fn recheck_unhealthy(&mut self, key: &str, mine: &[Container], now: i64) -> KeyTurn {
        let Some(sick) = mine
            .iter()
            .find(|r| r.health == "unhealthy" && !self.probes.get(&r.id).is_some_and(|p| p.passed))
        else {
            return ControlFlow::Continue(());
        };
        match docker::own_check(&self.run, &sick.name).await {
            Some(false) => {
                let lines = self.last_lines(&sick.name).await;
                return failed(fail_health(
                    key,
                    "healthcheck failed".into(),
                    lines,
                    HealthFailed::Check,
                ));
            }
            // Not known (its check did not answer in its bound): asked again next turn.
            None => {
                self.soonest = self.soonest.min(1000);
                return WAIT;
            }
            Some(true) => {}
        }
        self.passed(&sick.id, now);
        ControlFlow::Continue(())
    }

    /// A container's own check passed: it is healthy from now, whatever Docker last said.
    fn passed(&mut self, id: &str, now: i64) {
        let mut passed = ProbeState::new(now);
        passed.passed = true;
        passed.asked = 1;
        self.probes.insert(id.to_string(), passed);
    }

    /// A container Compose left in place for a service this generation changed is not counted on Docker's word:
    /// that word is from before the change, so the container's own check is run now, and the
    /// service is ready only once it passes for each (asked again each turn, within the wave's bound). Found live: a
    /// generation called live, and a service healthy, on code that could not run, for as long as Docker's last word
    /// stayed "healthy".
    async fn recheck_changed(&mut self, key: &str, mine: &[Container], now: i64) -> KeyTurn {
        if !(self.up_ended && self.wave.changed.iter().any(|k| k == key)) {
            return ControlFlow::Continue(());
        }
        let known = self
            .stack
            .before_known
            .load(std::sync::atomic::Ordering::SeqCst);
        let stale: Vec<&Container> = mine
            .iter()
            .filter(|r| {
                (self.before.contains(&r.id) || !known)
                    && r.state == "running"
                    && !r.health.is_empty()
                    && !self.probes.get(&r.id).is_some_and(|p| p.passed)
            })
            .collect();
        let mut all_passed = true;
        for row in stale {
            if docker::own_check_passes(&self.run, &row.name).await {
                self.passed(&row.id, now);
            } else {
                all_passed = false;
            }
        }
        if !all_passed {
            self.soonest = self.soonest.min(1000);
            return WAIT;
        }
        ControlFlow::Continue(())
    }

    /// A dev command on trial (it has not come up healthy before) is given up when its container exits; never for
    /// how long it takes to answer (it is up once its port answers), never for what it prints, never at the service's
    /// whole start budget. The fall-back (devmode) then runs the start command on the mounted tree.
    async fn judge_trial(&mut self, key: &str, mine: &[Container]) -> KeyTurn {
        let seen = TrialSeen {
            crashed: self.crashes.get(key).copied().unwrap_or(0),
            exit_code: self.last_exit.get(key).copied(),
        };
        let verdict = match dev_trial_verdict(seen) {
            Some(verdict) => Some(verdict),
            None => self.listens_out_of_reach(key, mine).await,
        };
        if let Some(verdict) = verdict {
            let row = mine
                .iter()
                .find(|r| !self.before.contains(&r.id))
                .or(mine.first());
            let lines = match row {
                Some(row) => self.last_lines(&row.name).await,
                None => Vec::new(),
            };
            return failed(fail(key, verdict, lines));
        }
        ControlFlow::Continue(())
    }

    /// A running dev server on trial that does not answer yet, looked at from inside: listening on its port only on
    /// its container's loopback is a server that is up and out of reach, so waiting longer cannot help. Looked at no
    /// more often than the rows are read; a server not listening yet is still starting, and is waited for.
    async fn listens_out_of_reach(&mut self, key: &str, mine: &[Container]) -> Option<String> {
        let port = self.plan.service_by_key(key)?.port?;
        let row = mine
            .iter()
            .find(|r| !self.before.contains(&r.id) && r.state == "running" && !self.healthy(r))?;
        let now = super::super::base::clock::now_ms();
        if self
            .listeners_at
            .get(key)
            .is_some_and(|at| now - at < LISTENERS_EVERY_MS)
        {
            return None;
        }
        self.listeners_at.insert(key.to_string(), now);
        let args = [
            "exec",
            row.name.as_str(),
            "cat",
            "/proc/net/tcp",
            "/proc/net/tcp6",
        ];
        let out = (self.run)(args.iter().map(|a| a.to_string()).collect()).await;
        listens_only_on_loopback(&out.stdout, port).then(|| loopback_only_verdict(port))
    }

    /// A first bring-up lets a service that exits once try again under its restart policy; at the crash limit the
    /// wave fails. Without Docker's events, its restart count says the same, a little later.
    async fn judge_crashes(&mut self, key: &str, mine: &[Container], now: i64) -> KeyTurn {
        let crashed = self.crashes.get(key).copied().unwrap_or(0);
        if (1..CRASH_LIMIT).contains(&crashed) && !self.said.contains(key) {
            self.said.insert(key.to_string());
        }
        if crashed >= CRASH_LIMIT {
            let row = mine
                .iter()
                .find(|r| !self.before.contains(&r.id))
                .or(mine.first());
            // Its containers gone (removed by hand): the crash is still said, without their last lines.
            let lines = match row {
                Some(row) => self.last_lines(&row.name).await,
                None => Vec::new(),
            };
            return failed(fail(
                key,
                format!("keeps crashing (exited {crashed} times)"),
                lines,
            ));
        }
        if !self.events.live() && now - self.last_inspect > 1000 {
            for row in mine {
                if docker::restart_count(&self.run, &row.name).await >= 3 {
                    let lines = self.last_lines(&row.name).await;
                    return failed(fail(
                        key,
                        "keeps crashing (restarted 3 times)".into(),
                        lines,
                    ));
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Asks a new container's healthcheck ourselves while Docker still calls it starting: by a connection to its
    /// address where there is one, and by `docker exec` of the check where there is none and every few seconds beside
    /// it. A health request answered and failed for 30 s with a reference that does not resolve here fails the wave.
    async fn ask_probes(
        &mut self,
        key: &str,
        service: &LocalService,
        check: &Healthcheck,
        mine: &[Container],
        now: i64,
    ) -> KeyTurn {
        let test = compose::probe_test(&check.test, check.path.as_deref());
        for row in mine {
            if self.before.contains(&row.id) || row.state != "running" || row.health != "starting" {
                continue;
            }
            let probe = self
                .probes
                .entry(row.id.clone())
                .or_insert_with(|| ProbeState::new(now))
                .clone();
            if probe.passed {
                continue;
            }
            // A reference that does not resolve here, and a health request answered and failed for 30 s.
            if let Some(failing) = probe.failing {
                let dead_ms = self.stack.options.dead_reference_ms;
                if now - failing >= dead_ms {
                    let dead = super::super::plan::dead_references(self.plan, &service.name);
                    if super::super::plan::dead_reference_cuts_short(&dead, false) {
                        let lines = self.last_lines(&row.name).await;
                        return failed(fail_health(
                            key,
                            format!(
                                "healthcheck failed: it answered, and not with success, for {} s; the likely cause is a reference that does not resolve here: {}",
                                (dead_ms as f64 / 1000.0).round() as i64,
                                dead.join("; ")
                            ),
                            lines,
                            HealthFailed::DeadReference,
                        ));
                    }
                }
            }
            if !probe.asking && now >= probe.next_at {
                self.ask_one(row, service, check, &test, now);
            } else if !probe.asking {
                self.soonest = self.soonest.min(probe.next_at - now);
            }
        }
        ControlFlow::Continue(())
    }

    /// Starts one asking of a new container's check (its answer comes back as [`Told::Probe`]); first its address,
    /// asked of Docker once for every new container that has none yet.
    fn ask_one(
        &mut self,
        row: &Container,
        service: &LocalService,
        check: &Healthcheck,
        test: &str,
        now: i64,
    ) {
        let direct_wanted = self.stack.options.direct;
        let Some(probe) = self.probes.get_mut(&row.id) else {
            return;
        };
        let since = *probe.since.get_or_insert(now);
        if direct_wanted && !probe.no_direct && !self.addresses.contains_key(&row.id) {
            if !self.addressing {
                self.addressing = true;
                let wanted: Vec<String> = self
                    .rows
                    .iter()
                    .filter(|r| {
                        !self.before.contains(&r.id)
                            && r.state == "running"
                            && !self.addresses.contains_key(&r.id)
                    })
                    .map(|r| r.id.clone())
                    .collect();
                let (run, tx) = (self.run.clone(), self.tx.clone());
                tokio::spawn(async move {
                    let found = docker::container_addresses(&run, &wanted)
                        .await
                        .into_iter()
                        .collect();
                    let _ = tx.send(Told::Addresses { wanted, found });
                });
            }
            return;
        }
        let target = ProbeTarget {
            host: self.addresses.get(&row.id).cloned().unwrap_or_default(),
            engine: service.engine.clone(),
            env: service
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.value.clone()))
                .collect(),
            path: check.path.clone(),
            connect: compose::checked_by_connection(service),
        };
        let direct = if direct_wanted && !probe.no_direct {
            probe::direct_probe(&target)
        } else {
            None
        };
        // The check in the container where there is no asking of our own, and every few seconds beside it.
        let inside = direct.is_none()
            || (now - since >= probe::DIRECT_GIVE_UP_MS as i64
                && now - probe.exec_at.unwrap_or(since) >= probe::DIRECT_GIVE_UP_MS as i64);
        if inside {
            probe.exec_at = Some(now);
        }
        probe.asking = true;
        let (exec, tx, id, name, test) = (
            self.stack.exec.clone(),
            self.tx.clone(),
            row.id.clone(),
            row.name.clone(),
            test.to_string(),
        );
        let connected = !inside && matches!(direct, Some(probe::DirectProbe::Connect { .. }));
        tokio::spawn(async move {
            let asked = std::time::Instant::now();
            let answered = AtomicBool::new(false);
            let answer = match direct {
                Some(direct) if !inside => direct.ask(Some(&answered)).await,
                _ => {
                    let mut cmd = Cmd::docker(vec![
                        "exec".into(),
                        name,
                        "/bin/sh".into(),
                        "-c".into(),
                        test,
                    ]);
                    cmd.timeout = Some(Duration::from_millis(EXEC_PROBE_MS));
                    if exec.run(cmd).await.status == 0 {
                        ProbeAnswer::Healthy
                    } else {
                        ProbeAnswer::NotYet
                    }
                }
            };
            let _ = tx.send(Told::Probe {
                id,
                answer,
                answered: answered.load(std::sync::atomic::Ordering::SeqCst),
                inside,
                connected,
                took_ms: asked.elapsed().as_secs_f64() * 1000.0,
            });
        });
    }

    /// A container with no healthcheck has only "running" to say for itself: a new one must have stayed up a moment
    /// since it (last) started; under a watching dev command the watcher's own word is read once that moment passed.
    async fn judge_unprobed(&mut self, key: &str, mine: &[Container], now: i64) -> KeyTurn {
        if !self.up_ended {
            return WAIT;
        }
        // A container left in place for a changed service has no word newer than the change either: it must stay up
        // the same moment, counted from now.
        let changed_here = self.wave.changed.iter().any(|k| k == key);
        let fresh: Vec<&Container> = mine
            .iter()
            .filter(|r| r.health.is_empty() && (!self.before.contains(&r.id) || changed_here))
            .collect();
        let since = fresh
            .iter()
            .map(|r| *self.last_start.entry(r.id.clone()).or_insert(now))
            .max()
            .unwrap_or(0)
            .max(0);
        let settle = self.stack.options.settle.as_millis() as i64;
        if !fresh.is_empty() && now - since < settle {
            self.soonest = self.soonest.min(settle - (now - since));
            return WAIT;
        }
        let watched = self
            .plan
            .service_by_key(key)
            .filter(|s| s.dev.as_ref().is_some_and(|d| d.command.is_some()) && s.cron.is_none());
        if let (Some(watched), Some(first)) = (watched, fresh.first()) {
            let names: Vec<String> = fresh.iter().map(|r| r.name.clone()).collect();
            let wall = super::super::base::clock::now_ms() - (now - since);
            let lines = docker::lines_since(&self.run, &names, wall - 2000, 400).await;
            if let Some((WatcherWord::Failed, line)) = watcher_verdict(&lines) {
                let command = watched
                    .dev
                    .as_ref()
                    .and_then(|d| d.command.clone())
                    .unwrap_or_default();
                let last = self.last_lines(&first.name).await;
                return failed(fail(
                    key,
                    format!("its program exited under its dev command ({command}): {line}"),
                    last,
                ));
            }
        }
        ControlFlow::Continue(())
    }

    /// `compose up` ended in failure with keys not ready: the wave fails on the first of them that has a container
    /// (or on one that exited non-zero), with Compose's own words.
    async fn up_failed(&self, output: &str) -> WaveOutcome {
        let expected = &self.wave.keys;
        let pending = expected
            .iter()
            .find(|k| !self.done.contains(*k))
            .or_else(|| expected.first())
            .cloned()
            .unwrap_or_default();
        let container = self.rows.iter().find(|r| r.service == pending).or_else(|| {
            self.rows
                .iter()
                .find(|r| r.state == "exited" && r.exit_code != 0)
        });
        let said = compose_said(output);
        let (key, lines) = match container {
            Some(c) => (c.service.clone(), self.last_lines(&c.name).await),
            None => (pending, super::tail_lines(output, 12)),
        };
        fail(
            &key,
            if said.is_empty() {
                "docker compose up failed".into()
            } else {
                said
            },
            lines,
        )
    }

    /// A key seen but not ready within its start budget fails the wave.
    async fn overdue(&self, now: i64) -> Option<WaveOutcome> {
        let one_shot = self.one_shot();
        for key in self.wave.keys.iter().filter(|k| !self.done.contains(*k)) {
            let Some(since) = self.seen.get(key) else {
                continue;
            };
            let owner = super::super::plan::predeploy_owner(key);
            // A dev server is never failed for taking long to start: it is up once its port answers, and given up only
            // when its process fails (`judge_trial`, `judge_crashes`, `judge_dead`).
            if !one_shot
                && self
                    .plan
                    .service_by_key(owner)
                    .is_some_and(compose::runs_dev_command)
            {
                continue;
            }
            let options = &self.stack.options;
            let budget = start_budget(
                self.plan.service_by_key(owner),
                one_shot,
                options.start_timeout,
                options.start_scale,
            );
            if now - since <= budget.seconds as i64 * 1000 {
                continue;
            }
            let container = self.rows.iter().find(|r| &r.service == key);
            let lines = match container {
                Some(c) => self.last_lines(&c.name).await,
                None => Vec::new(),
            };
            let what = if one_shot {
                format!(
                    "{}'s pre-deploy command did not finish",
                    self.plan
                        .service_by_key(owner)
                        .map_or(owner, |s| s.name.as_str())
                )
            } else {
                "did not become ready".to_string()
            };
            let logged = match lines.last() {
                Some(last) if last.chars().count() > 160 => format!(
                    "Last thing it logged: {}…",
                    last.chars().take(157).collect::<String>()
                ),
                Some(last) => format!("Last thing it logged: {last}"),
                None => "It logged nothing.".into(),
            };
            return Some(fail(
                key,
                format!(
                    "{what} within {}s ({}). Give it longer with --start-timeout <seconds>. {logged}",
                    budget.seconds, budget.why
                ),
                lines,
            ));
        }
        None
    }

    /// A key with no container at all: after `CREATE_SECONDS` while `up` runs, or at once when `up` ended well and
    /// made nothing for it.
    fn never_created(&self, now: i64) -> Option<WaveOutcome> {
        let scale = self.stack.options.start_scale.max(1) as i64;
        let pending = self
            .wave
            .keys
            .iter()
            .find(|k| !self.done.contains(*k) && !self.seen.contains_key(*k))?;
        if !self.up_ended && now > CREATE_SECONDS * scale * 1000 {
            return Some(fail(
                pending,
                format!(
                    "docker compose has not created its container after {}s (still pulling its image?)",
                    CREATE_SECONDS * scale
                ),
                Vec::new(),
            ));
        }
        if self.up_ended {
            return Some(fail(
                pending,
                format!("{pending} has not created a container after docker compose up ended"),
                Vec::new(),
            ));
        }
        None
    }

    /// What a probe task or the address lookup said.
    fn take_told(&mut self, told: Told, now: i64) {
        match told {
            Told::Addresses { wanted, found } => {
                for id in wanted {
                    let address = found.get(&id).cloned().unwrap_or_default();
                    self.addresses.insert(id, address);
                }
                self.addressing = false;
            }
            Told::Probe {
                id,
                answer,
                answered,
                inside,
                connected,
                took_ms,
            } => {
                let Some(probe) = self.probes.get_mut(&id) else {
                    return;
                };
                probe.asking = false;
                if answer == ProbeAnswer::Unreachable {
                    probe.no_direct = true;
                }
                probe.failing = probe::failing_since(
                    probe.failing.map(|f| f as u64),
                    !inside,
                    answer,
                    answered,
                    now as u64,
                )
                .map(|f| f as i64);
                probe.passed = answer == ProbeAnswer::Healthy;
                probe.asked += 1;
                // A connection is asked again at a steady short pace: the port's first answer is the moment the dev
                // server is up, and a refused connection costs no process (a `docker exec` does).
                probe.delay = if connected {
                    compose::CONNECT_PROBE_MS as f64
                } else {
                    compose::next_probe_delay(probe.asked, probe.delay, took_ms)
                };
                probe.next_at = now + probe.delay as i64;
            }
        }
    }
}
