//! The output of dev-mode containers, followed for as long as they
//! run, one `docker logs --follow` per container, started at the first edit that concerns it and kept, so that an
//! edit starts no process to learn whether its reload was printed.
//!
//! What counts as a reload, after the write: the container's own startup line printed again, at once; or any other
//! output that is not a request's line, once it has been quiet for [`RELOAD_QUIET_MS`]. A follower that ends (its
//! container stopped or was replaced) is forgotten, and the next asking starts one anew.
//!
//! One clock: a follower is ARMED from a point of the log Docker itself names (the stamp of the container's last
//! line, or the time Docker started it), holds only what came after it, and a line is "after the write" when it
//! reached this process after the write: no time of Docker's is compared with one of this machine's.

use super::super::base::lock::LockAnyway;
use crate::commands::stack_engine::base::clock::now_ms;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use super::{
    DockerRun, LogFollower, last_log_stamp, line_shape, line_text, log_line_time, request_line,
    startup_line,
};

/// How long output that is not the startup line must have been quiet before it is taken as a reload that is over.
pub const RELOAD_QUIET_MS: i64 = 250;

/// Starts a follower of one container's output from `since` (a time as Docker writes it, or seconds): each line to
/// `on_line`, `on_end` when it ends by itself. The real one is [`super::follow_logs_since`].
pub type StartFollow = Arc<
    dyn Fn(&str, &str, Box<dyn FnMut(String) + Send>, Box<dyn FnOnce() + Send>) -> LogFollower
        + Send
        + Sync,
>;
/// A container's startup line in `line_shape`, or the stamp of its last line.
pub type Ask = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

struct Line {
    /// When it reached this process.
    seen: i64,
    shape: String,
    text: String,
}

struct Follower {
    id: u64,
    stop: Option<LogFollower>,
    armed: bool,
    /// When this follower began (this process's clock): one begun after a write cannot have read a line printed
    /// before it began.
    began: i64,
    lines: Vec<Line>,
}

#[derive(Default)]
struct Inner {
    followers: HashMap<String, Follower>,
    /// A position being read, by the token of whoever reads it.
    arming: HashMap<String, u64>,
    /// Each container's startup line once read (`None` inside: it printed none).
    startups: HashMap<String, Option<String>>,
    /// Startup lines being read.
    asking: std::collections::HashSet<String>,
}

/// Options of [`OutputWatch::since`].
pub struct SinceOptions<'a> {
    pub timeout_ms: i64,
    pub settle_ms: i64,
    pub signal: Option<&'a CancellationToken>,
}

type OnEnded = Arc<dyn Fn(&str) + Send + Sync>;
type OnLine = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct OutputWatch {
    me: Weak<OutputWatch>,
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
    next: AtomicU64,
    start: StartFollow,
    startup: Ask,
    position: Ask,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Told when a follower ended by itself (not when it was forgotten).
    pub on_ended: Mutex<Option<OnEnded>>,
    /// Told each line a followed container prints, as it arrives (its text, without Docker's stamp).
    pub on_line: Mutex<Option<OnLine>>,
    /// The quiet period other output must have before it is a reload: [`RELOAD_QUIET_MS`] (a test can set its own).
    reload_quiet_ms: std::sync::atomic::AtomicI64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock_anyway()
}

impl OutputWatch {
    /// Over the daemon's `docker`: followers are `docker logs --follow` children, startup lines and positions asked
    /// through `run`.
    pub fn over(run: DockerRun) -> Arc<Self> {
        let (a, b, c) = (run.clone(), run.clone(), run);
        // The real `docker`: one `docker logs --follow` per container. A test's scripted one: asked (it has no stream).
        let start: StartFollow = if super::is_real_docker(&c) {
            Arc::new(|name: &str, since: &str, on_line, on_end| {
                super::follow_logs_since(name, since, on_line, on_end)
            })
        } else {
            Arc::new(move |name: &str, since: &str, on_line, _on_end| {
                super::follow_by_asking(c.clone(), name, since, on_line)
            })
        };
        Self::with(
            start,
            Arc::new(move |name: String| {
                let run = a.clone();
                Box::pin(async move { startup_line(&run, &name).await })
            }),
            Arc::new(move |name: String| {
                let run = b.clone();
                Box::pin(async move { last_log_stamp(&run, &name).await })
            }),
            Arc::new(now_ms),
        )
    }

    pub fn with(
        start: StartFollow,
        startup: Ask,
        position: Ask,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            inner: Mutex::default(),
            notify: tokio::sync::Notify::new(),
            next: AtomicU64::new(1),
            start,
            startup,
            position,
            now,
            on_ended: Mutex::new(None),
            on_line: Mutex::new(None),
            reload_quiet_ms: std::sync::atomic::AtomicI64::new(RELOAD_QUIET_MS),
        })
    }

    /// How long other output must have been quiet to be taken as a reload.
    fn reload_quiet(&self) -> i64 {
        self.reload_quiet_ms
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A test's quiet period: set past an asking's timeout, a reload taken after the quiet period cannot answer, so
    /// one that answers was taken at once, however slowly the machine runs.
    #[cfg(test)]
    pub fn set_reload_quiet(&self, ms: i64) {
        self.reload_quiet_ms
            .store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    /// Follows each container from a point of its log Docker names: `from` (such as the container's StartedAt after a
    /// restart: started before this returns), else the stamp of its last line now. One armed already is left alone.
    pub async fn arm(&self, names: &[String], from: Option<&str>) {
        let mut pending = Vec::new();
        for name in names {
            // The startup line is read as the container is armed, not at the first edit's wait. At the edit it is
            // then known, and the new process's startup line is the reload at once; read at the edit instead (two
            // `docker` calls, slower on a busy machine), a reload printed before the read ended was taken only after
            // RELOAD_QUIET_MS of quiet (web's reload
            // printed 234 ms after the write, taken at 472 ms).
            self.ask_startup(name, false);
            if let Some(from) = from {
                self.follow(name, 0, Some(from.to_string()));
                continue;
            }
            let mut inner = lock(&self.inner);
            if inner.followers.get(name).is_some_and(|f| f.armed) {
                continue;
            }
            if inner.arming.contains_key(name) {
                drop(inner);
                pending.push(Box::pin(self.armed_by_another(name.clone())) as BoxFuture<'_, ()>);
                continue;
            }
            let token = self.next.fetch_add(1, Ordering::SeqCst);
            inner.arming.insert(name.clone(), token);
            drop(inner);
            let name = name.clone();
            pending.push(Box::pin(async move {
                let stamp = (self.position)(name.clone()).await;
                {
                    let mut inner = lock(&self.inner);
                    // Forgotten meanwhile (its container was restarted or replaced): whoever forgot it arms it anew.
                    if inner.arming.get(&name) != Some(&token) {
                        return;
                    }
                    inner.arming.remove(&name);
                }
                if !cfg!(test) {
                    eprintln!("railway stack serve: {name}'s output is followed (a dev program's exit is heard as it happens)");
                }
                self.follow(&name, 0, Some(stamp.unwrap_or_else(|| "0".into())));
            }));
        }
        futures_util::future::join_all(pending).await;
    }

    /// Reads a container's startup line once (kept in `startups`), unless it is known or being read. `keep_none`: a
    /// container that printed none is kept as such; a read ahead of any edit keeps
    /// only a line found, so a server that had printed nothing yet is asked again at the edit.
    fn ask_startup(&self, name: &str, keep_none: bool) {
        let ask = {
            let mut inner = lock(&self.inner);
            !inner.startups.contains_key(name) && inner.asking.insert(name.to_string())
        };
        if !ask {
            return;
        }
        let (me, name) = (self.me.clone(), name.to_string());
        let read = (self.startup)(name.clone());
        tokio::spawn(async move {
            let shape = read.await;
            let Some(watch) = me.upgrade() else { return };
            {
                let mut inner = lock(&watch.inner);
                // Forgotten meanwhile (restarted or replaced): what was read is the old container's.
                if inner.asking.remove(&name) && (keep_none || shape.is_some()) {
                    inner.startups.insert(name, shape);
                }
            }
            watch.notify.notify_waiters();
        });
    }

    /// Waits while another asking reads this container's position.
    async fn armed_by_another(&self, name: String) {
        loop {
            let notified = self.notify.notified();
            if !lock(&self.inner).arming.contains_key(&name) {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
        }
    }

    /// What armed followers of these containers were sent at or after `since_ms` (this process's clock), a request's
    /// lines left out: for reading whether an edit broke the service.
    pub fn arrived_since(&self, names: &[String], since_ms: i64) -> Vec<String> {
        let inner = lock(&self.inner);
        names
            .iter()
            .flat_map(|name| {
                inner
                    .followers
                    .get(name)
                    .map(|f| {
                        f.lines
                            .iter()
                            .filter(|l| l.seen >= since_ms)
                            .map(|l| l.text.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    fn follow(&self, name: &str, since_ms: i64, armed_from: Option<String>) {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        {
            let mut inner = lock(&self.inner);
            if let Some(old) = inner.followers.remove(name)
                && let Some(stop) = old.stop
            {
                stop.stop();
            }
            inner.arming.remove(name);
            inner.followers.insert(
                name.to_string(),
                Follower {
                    id,
                    stop: None,
                    armed: armed_from.is_some(),
                    began: (self.now)(),
                    lines: Vec::new(),
                },
            );
        }
        let since = armed_from
            .clone()
            .unwrap_or_else(|| format!("{:.3}", since_ms as f64 / 1000.0));
        let (me, me_end, owned, owned_end) = (
            self.me.clone(),
            self.me.clone(),
            name.to_string(),
            name.to_string(),
        );
        let on_line = Box::new(move |line: String| {
            let Some(watch) = me.upgrade() else { return };
            watch.line_of(&owned, id, armed_from.as_deref(), &line);
        });
        let on_end = Box::new(move || {
            let Some(watch) = me_end.upgrade() else {
                return;
            };
            let own = {
                let mut inner = lock(&watch.inner);
                let own = inner.followers.get(&owned_end).is_some_and(|f| f.id == id);
                if own {
                    inner.followers.remove(&owned_end);
                }
                own
            };
            watch.notify.notify_waiters();
            if own {
                // Said: an output no longer followed is a program's exit no longer heard.
                if !cfg!(test) {
                    eprintln!(
                        "railway stack serve: {owned_end}'s output is no longer followed (its follower ended); followed again when it runs"
                    );
                }
                let told = lock(&watch.on_ended).clone();
                if let Some(told) = told {
                    told(&owned_end);
                }
            }
        });
        let stop = (self.start)(name, &since, on_line, on_end);
        let mut inner = lock(&self.inner);
        match inner.followers.get_mut(name).filter(|f| f.id == id) {
            Some(follower) => follower.stop = Some(stop),
            None => stop.stop(),
        }
    }

    fn line_of(&self, name: &str, id: u64, armed_from: Option<&str>, line: &str) {
        // A line without Docker's time is not one of its log lines.
        if log_line_time(line).is_none() {
            return;
        }
        // The line the position was read from: Docker gives it again, and it was there before.
        if armed_from.is_some_and(|from| line.starts_with(&format!("{from} "))) {
            return;
        }
        let text = line
            .split_once(' ')
            .map_or("", |(_, rest)| rest)
            .trim_end()
            .to_string();
        let told = lock(&self.on_line).clone();
        if let Some(told) = told {
            told(name, &text);
        }
        let shape = line_shape(line);
        if shape.is_empty() || request_line(&line_text(line)) {
            return;
        }
        let seen = (self.now)();
        {
            let mut inner = lock(&self.inner);
            let Some(follower) = inner.followers.get_mut(name).filter(|f| f.id == id) else {
                return;
            };
            follower.lines.push(Line { seen, shape, text });
            if follower.lines.len() > 200 {
                follower.lines.drain(0..100);
            }
        }
        self.notify.notify_waiters();
    }

    /// The time of the reload of every container named, once each has one after `since_ms` (see the module); with
    /// `settle_ms`, the startup line too must have been quiet that long. `None` at the timeout or when cancelled.
    /// `since_ms` is this process's clock (a write's), the followers are armed ones, and the answer is when the
    /// reload's line arrived.
    pub async fn since(
        &self,
        names: &[String],
        since_ms: i64,
        options: SinceOptions<'_>,
    ) -> Option<i64> {
        let when = |line: &Line| line.seen;
        let deadline = (self.now)() + options.timeout_ms;
        let mut started: HashMap<String, u32> = HashMap::new();
        for name in names {
            self.ask_startup(name, true);
        }
        while !options.signal.is_some_and(CancellationToken::is_cancelled) {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let now = (self.now)();
            let mut wake = deadline - now;
            let mut reloads: Vec<i64> = Vec::new();
            let mut reported: Vec<&String> = Vec::new();
            for name in names {
                let start_one = {
                    let inner = lock(&self.inner);
                    let known = inner.followers.get(name);
                    let tries = started.get(name).copied().unwrap_or(0);
                    !known.is_some_and(|f| f.armed) && !inner.arming.contains_key(name) && tries < 2
                };
                if start_one {
                    *started.entry(name.clone()).or_default() += 1;
                    if let Some(me) = self.me.upgrade() {
                        let name = name.clone();
                        tokio::spawn(async move { me.arm(&[name], None).await });
                    }
                }
                let inner = lock(&self.inner);
                let lines: Vec<&Line> = inner
                    .followers
                    .get(name)
                    .map(|f| f.lines.iter().filter(|l| when(l) >= since_ms).collect())
                    .unwrap_or_default();
                let Some(last) = lines.last().copied() else {
                    continue;
                };
                let startup = inner.startups.get(name).cloned().flatten();
                let again = startup
                    .as_ref()
                    .and_then(|shape| lines.iter().rev().find(|l| &l.shape == shape).copied());
                // The startup line again: the new process is up, whatever it prints after. With `settle_ms` (edits
                // close together) everything must have gone quiet: the line may be the edit before's.
                let basis = match again {
                    Some(again) if options.settle_ms == 0 => again,
                    _ => last,
                };
                let quiet = if again.is_some() {
                    options.settle_ms
                } else {
                    options.settle_ms.max(self.reload_quiet())
                };
                if now - basis.seen >= quiet {
                    reloads.push(when(again.unwrap_or(last)));
                    reported.push(name);
                } else {
                    wake = wake.min(quiet - (now - basis.seen));
                }
            }
            if reloads.len() == names.len() {
                return reloads.into_iter().max();
            }
            // Replicas of one dev service: the replicas followed since before the
            // write are the ones whose reload can be read. One whose follower ended, or began again after the write
            // (its line, printed before, is behind the point it reads from), is not waited for when every replica
            // followed throughout has printed its reload. A replica's reload line printed and never read once made a two-replica service wait the whole reload bound: a line printed and never read is not waited for.
            if !reloads.is_empty() {
                let inner = lock(&self.inner);
                let throughout: Vec<&String> = names
                    .iter()
                    .filter(|name| {
                        inner
                            .followers
                            .get(*name)
                            .is_some_and(|f| f.armed && f.began <= since_ms)
                    })
                    .collect();
                if !throughout.is_empty()
                    && throughout.len() < names.len()
                    && throughout.iter().all(|name| reported.contains(name))
                {
                    return reloads.into_iter().max();
                }
            }
            if deadline - now <= 0 {
                return None;
            }
            let cancelled = async {
                match options.signal {
                    Some(signal) => signal.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(wake.max(1) as u64)) => {}
                _ = cancelled => {}
            }
        }
        None
    }

    /// Ends the followers of these containers (all of them when none is named): they were restarted or replaced.
    pub fn forget(&self, names: Option<&[String]>) {
        let mut inner = lock(&self.inner);
        let names: Vec<String> = match names {
            Some(names) => names.to_vec(),
            None => inner.followers.keys().cloned().collect(),
        };
        for name in names {
            if let Some(follower) = inner.followers.remove(&name)
                && let Some(stop) = follower.stop
            {
                stop.stop();
            }
            inner.arming.remove(&name);
            inner.startups.remove(&name);
            inner.asking.remove(&name);
        }
    }
}

// ---- what a dev server's output says --------------------------------------------------------------------------
// Verdicts on lines a container printed: pure, no engine state. The dev loop and the followers read them.

static ANSI: LazyLock<regex::Regex> =
    LazyLock::new(|| super::super::base::pattern::compile(r"\x1b\[[0-9;]*m"));
static W_FAILED: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(r"^Failed running '.*'|^Watcher Process failed\b")
});
static W_COMPLETED: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(r"^Completed running '.*'|^Watcher Process finished\b")
});
static W_RESTARTED: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(r"^Restarting '.*'|^Watcher File change detected\b")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WatcherWord {
    Failed,
    Completed,
    Restarted,
}

fn clean(raw: &str) -> String {
    ANSI.replace_all(raw, "").trim().to_string()
}

/// One line of a runtime's own watcher about its program. Pure.
pub fn watcher_word(raw: &str) -> Option<WatcherWord> {
    let line = clean(raw);
    if W_FAILED.is_match(&line) {
        Some(WatcherWord::Failed)
    } else if W_COMPLETED.is_match(&line) {
        Some(WatcherWord::Completed)
    } else if W_RESTARTED.is_match(&line) {
        Some(WatcherWord::Restarted)
    } else {
        None
    }
}

/// What a runtime's own watcher last said of its program: exited (`failed`/`completed`) and the line, or
/// None when it restarted it since or said neither. Pure.
pub fn watcher_verdict(lines: &[String]) -> Option<(WatcherWord, String)> {
    let mut last = None;
    for raw in lines {
        match watcher_word(raw) {
            Some(WatcherWord::Restarted) => last = None,
            Some(word) => last = Some((word, clean(raw))),
            None => {}
        }
    }
    last
}

static STAMP: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(
        r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d+))?Z ?(.*)$",
    )
});

/// What a program printed in its LAST run under a watcher, from its container's lines as Docker stamped them:
/// put in the order of their stamps, then only those from the watcher's last restart on, blank ones dropped,
/// the last `count`. Pure.
pub fn last_run_of(stamped: &[String], count: usize) -> Vec<String> {
    let mut last = String::new();
    let mut rows: Vec<(String, usize, String)> = stamped
        .iter()
        .enumerate()
        .map(|(at, raw)| match STAMP.captures(raw) {
            Some(found) => {
                let fraction = found.get(2).map(|m| m.as_str()).unwrap_or("");
                let mut padded = format!("{fraction:0<9}");
                padded.truncate(9);
                last = format!("{}.{padded}", &found[1]);
                (last.clone(), at, found[3].trim_end().to_string())
            }
            None => (last.clone(), at, raw.trim_end().to_string()),
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let from = rows
        .iter()
        .rposition(|row| watcher_word(&row.2) == Some(WatcherWord::Restarted))
        .unwrap_or(0);
    let kept: Vec<String> = rows[from..]
        .iter()
        .map(|r| r.2.clone())
        .filter(|t| !t.trim().is_empty())
        .collect();
    let skip = kept.len().saturating_sub(count);
    kept[skip..].to_vec()
}

static WHY_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(
        r"(?i)\b(?:error|exception|traceback|panic|fatal|cannot find|could not resolve|failed to (?:compile|load|resolve|start)|unhandled|segmentation fault)\b|(?:Syntax|Type|Reference|Range|Module|Import|Name)Error\b|\berror\[",
    )
});

/// A line that names an error, as runtimes print it: `SyntaxError: ...`, `Error: ...`, `ModuleNotFoundError: ...`.
static NAMES_ERROR: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(
        r"^\s*(?:Uncaught\s+)?\w*(?:Error|Exception)\b[^:\n]{0,80}:",
    )
});

/// A source location as a runtime prints it above the error: `file:///app/web.js:5`, `/app/x.py:3`, `src/a.ts:4:2`.
static LOCATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(r"^\s*(?:file://)?[\w./@-]+\.\w+:\d+(?::\d+)?\s*$")
});

/// The `limit` lines that say why a program failed (not the tail, which for a long stack is only its frames): from the
/// first line that names an error (a stack frame does not), with up to three lines before it (where a runtime prints
/// the file, the line and the caret), then what follows; with none, the last `limit`. Pure.
pub fn keep_why(lines: &[String], limit: usize) -> Vec<String> {
    if lines.len() <= limit {
        return lines.to_vec();
    }
    // The line that names the error (`SyntaxError: ...`) first, wherever it is; else any line that reads as one.
    let names_it = lines.iter().position(|l| NAMES_ERROR.is_match(l));
    let reads_as = || {
        lines
            .iter()
            .position(|l| WHY_LINE.is_match(l) && !l.trim_start().starts_with("at "))
    };
    match names_it.or_else(reads_as) {
        Some(at) => {
            // From the source location the runtime printed before it (`file:///app/web.js:5`, within five lines:
            // the line, the caret and a blank between), else three lines before.
            let back = (1..=5.min(at))
                .find(|n| LOCATION.is_match(&lines[at - n]))
                .unwrap_or(3.min(at));
            let start = (at - back).min(lines.len() - limit);
            lines[start..start + limit].to_vec()
        }
        None => lines[lines.len() - limit..].to_vec(),
    }
}

static ERROR_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(
        r"(?i)\b(?:error|exception|traceback|panic|fatal|cannot find|could not resolve|failed to (?:compile|load|resolve|start)|unhandled|segmentation fault)\b|(?:Syntax|Type|Reference|Range|Module|Import|Name)Error\b|\berror\[|^\s+at .+:\d+:\d+",
    )
});
/// Whether lines a container printed since an edit read as the code failing to load or crashing. Pure.
pub fn reads_as_broken(lines: &[String]) -> bool {
    lines.iter().any(|l| ERROR_LINE.is_match(l))
}

/// A watcher's restart of its program that `last_run_of` does not know (nodemon's `[nodemon] restarting due to
/// changes...`, `[nodemon] starting ...`): the lines from the last one on.
static RUN_BEGINS: LazyLock<regex::Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(r"^\s*\[nodemon\] (restarting|starting)\b")
});

/// What the program printed in its current run: from the last line that begins one. Pure.
pub fn this_run(lines: &[String]) -> Vec<String> {
    let from = lines
        .iter()
        .rposition(|l| RUN_BEGINS.is_match(l))
        .unwrap_or(0);
    lines[from..].to_vec()
}

#[cfg(test)]
mod tests;
