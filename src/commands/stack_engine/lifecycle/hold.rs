//! `GET /hold?service=<key>[&public=1]` on the router's port: the router asks before it passes a request to a
//! service, and a request for a service whose generation is pending is held until that service is up at it (60 s at
//! most), or refused in words on a failed build, or at once with `X-Railway-Wait: 0`.
//!
//! Also the `holds` counts of `/state`. The listener is http.rs's; the generation each
//! service is at is state.rs's labels; the paths not yet applied are the builder's.
//!
//! Each service is let go as ITS replicas are up: `lifecycle::service_ready`, which the apply in hand calls per
//! service, moves its label and, down after a seal, its place in `up_again`.
//! The router's own counts (`/state.router`, read from its access log) are state.rs's.

use std::sync::Arc;
use std::time::Duration;

use super::super::types::HoldCounts;
use super::{HoldSaid, Lifecycle};

/// How long a request is held at most before it is answered.
pub const HOLD_BOUND_MS: u64 = 60_000;

/// The query's `service` and `public=1`.
pub fn parse_query(query: &str) -> (String, bool) {
    let mut service = String::new();
    let mut public = false;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        // As a browser's `URLSearchParams` reads a value: `+` is a space, then each `%XX` its byte (a `%` not
        // followed by two hex digits is kept); bytes that are not UTF-8 are replaced.
        let value = percent_encoding::percent_decode_str(&value.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        match key {
            "service" => service = value,
            "public" => public = value == "1",
            _ => {}
        }
    }
    (service, public)
}

impl Lifecycle {
    pub(crate) fn hold_counts(&self) -> HoldCounts {
        self.holds.lock().map(|h| h.clone()).unwrap_or_default()
    }

    fn count(&self, f: impl FnOnce(&mut HoldCounts)) {
        if let Ok(mut holds) = self.holds.lock() {
            f(&mut holds);
        }
    }
}

/// What the hold reads of the daemon (seams, so the tests stand fakes in).
pub struct HoldDeps {
    /// The workspace's generation once every change written before the call is counted (`workspace.flush()`).
    pub flush: Box<dyn Fn() -> futures::future::BoxFuture<'static, u64> + Send + Sync>,
    /// `liveOf(service)`.
    pub live: Box<dyn Fn(&str) -> u64 + Send + Sync>,
    /// The workspace's generation now.
    pub generation: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The services the paths not yet applied rebuild; `None` without a plan.
    pub rebuilds: Box<dyn Fn() -> Option<Vec<String>> + Send + Sync>,
    pub bound: Duration,
    /// The router's generation files written from what is known now. Called before a request is let
    /// go, so the label the public site reads right after is never older than the hold's word.
    pub published: Box<dyn Fn() + Send + Sync>,
}

/// `GET /hold`: holds the request until its service is up at its generation, or says why not.
pub async fn hold(
    core: &Arc<Lifecycle>,
    deps: &HoldDeps,
    service: &str,
    wait: bool,
    public: bool,
) -> HoldSaid {
    if public {
        core.count(|h| h.public += 1);
    }
    let generation = (deps.flush)().await;
    let ask = Holding {
        core,
        deps,
        service,
        generation,
    };
    if !ask.touched() {
        core.count(|h| h.passed += 1);
        return ask.pass();
    }
    core.count(|h| h.held += 1);
    if !wait {
        core.count(|h| h.refused += 1);
        return ask.failed().unwrap_or_else(|| ask.refuse(format!("railway stack: generation {generation} is still building ({}); this is not your service answering", ask.building())));
    }
    {
        let mut st = core.st();
        st.wanted = st.wanted.max(generation);
    }
    core.hooks.pump();
    core.kick();
    let deadline = tokio::time::Instant::now() + deps.bound;
    while !ask.up() && ask.failed().is_none() && tokio::time::Instant::now() < deadline {
        let left = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(1000));
        let notified = core.changed.notified();
        // Woken or timed out, the loop looks again either way.
        let _ = tokio::time::timeout(left.max(Duration::from_millis(1)), notified).await;
        core.pull();
    }
    if ask.up() {
        return ask.pass();
    }
    core.count(|h| h.refused += 1);
    ask.failed().unwrap_or_else(|| {
        ask.refuse(format!(
            "railway stack: generation {generation} is still building ({}) after {} s; this is not your service answering",
            ask.building(),
            (deps.bound.as_millis() as f64 / 1000.0).round() as u64
        ))
    })
}

/// One held request: for `service`, at the generation flushed when it arrived.
struct Holding<'a> {
    core: &'a Arc<Lifecycle>,
    deps: &'a HoldDeps,
    service: &'a str,
    generation: u64,
}

impl Holding<'_> {
    fn live(&self) -> u64 {
        (self.deps.live)(self.service)
    }

    /// Whether the service serves this generation. Down after a seal: every service is on its way up, whatever
    /// changed; each is let go as it comes up.
    fn up(&self) -> bool {
        let st = self.core.st();
        if st.down {
            st.up_again.contains(self.service)
        } else {
            drop(st);
            self.live() >= self.generation
        }
    }

    /// Whether this request waits at all: the service is behind and this generation rebuilds it.
    fn touched(&self) -> bool {
        if self.core.st().down {
            !self.up()
        } else {
            self.generation > self.live()
                && (self.deps.rebuilds)()
                    .is_none_or(|services| services.iter().any(|s| s == self.service))
        }
    }

    fn pass(&self) -> HoldSaid {
        (self.deps.published)();
        let at = self.live();
        let mut headers = vec![("X-Railway-Generation".to_string(), at.to_string())];
        let now = (self.deps.generation)();
        if now > at {
            headers.push(("X-Railway-Pending".into(), now.to_string()));
        }
        HoldSaid {
            status: 200,
            headers,
            body: String::new(),
        }
    }

    fn refuse(&self, body: String) -> HoldSaid {
        HoldSaid {
            status: 503,
            headers: vec![
                ("Retry-After".into(), "2".into()),
                ("X-Railway-Hold".into(), "refused".into()),
                ("X-Railway-Generation".into(), self.live().to_string()),
                (
                    "X-Railway-Pending".into(),
                    self.generation.max((self.deps.generation)()).to_string(),
                ),
                ("Content-Type".into(), "text/plain; charset=utf-8".into()),
            ],
            body: format!("{body}\n"),
        }
    }

    /// The refusal of a request whose generation failed to build, when one did and nothing is building.
    fn failed(&self) -> Option<HoldSaid> {
        let st = self.core.st();
        let failure = st
            .failure
            .clone()
            .filter(|f| f.generation >= self.generation && st.building.is_none())?;
        drop(st);
        let tail: Vec<String> = failure.lines.iter().rev().take(3).rev().cloned().collect();
        let said = if tail.is_empty() {
            "see railway_status".to_string()
        } else {
            tail.join(" | ")
        };
        Some(self.refuse(format!(
            "railway stack: generation {} failed to build: {said}; this is not your service answering",
            failure.generation
        )))
    }

    fn building(&self) -> &'static str {
        if self.core.st().building.is_some() {
            "building"
        } else {
            "queued"
        }
    }
}

#[cfg(test)]
mod tests {
    //! A request from inside the machine never gets the previous build's answer without being told: held until its
    //! generation is applied, or refused in words (the daemon's half).
    use super::super::generation::Failure;
    use super::super::testkit::*;
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    fn deps(
        generation: Arc<AtomicU64>,
        live: Arc<AtomicU64>,
        rebuilds: Option<Vec<String>>,
        bound_ms: u64,
    ) -> HoldDeps {
        let (g1, g2) = (generation.clone(), generation);
        HoldDeps {
            flush: Box::new(move || {
                let g = g1.load(Ordering::SeqCst);
                Box::pin(async move { g })
            }),
            live: Box::new(move |_| live.load(Ordering::SeqCst)),
            generation: Arc::new(move || g2.load(Ordering::SeqCst)),
            rebuilds: Box::new(move || rebuilds.clone()),
            bound: Duration::from_millis(bound_ms),
            published: Box::new(|| {}),
        }
    }

    fn header<'a>(said: &'a HoldSaid, name: &str) -> Option<&'a str> {
        said.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    #[tokio::test]
    async fn held_until_its_generation_is_live_or_refused_in_words() {
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        let generation = Arc::new(AtomicU64::new(1));
        let live = Arc::new(AtomicU64::new(1));
        // Nothing pending: passed, labelled.
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                2000,
            ),
            "api",
            true,
            false,
        )
        .await;
        assert_eq!(
            (
                said.status,
                header(&said, "X-Railway-Generation"),
                header(&said, "X-Railway-Pending")
            ),
            (200, Some("1"), None)
        );
        // Generation 2 rebuilds web, not api: api is passed with the pending generation said.
        generation.store(2, Ordering::SeqCst);
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["web".into()]),
                2000,
            ),
            "api",
            true,
            false,
        )
        .await;
        assert_eq!(
            (said.status, header(&said, "X-Railway-Pending")),
            (200, Some("2"))
        );
        // It rebuilds api: X-Railway-Wait: 0 is refused at once, in words.
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                2000,
            ),
            "api",
            false,
            false,
        )
        .await;
        assert_eq!(
            (
                said.status,
                header(&said, "X-Railway-Hold"),
                header(&said, "Retry-After")
            ),
            (503, Some("refused"), Some("2"))
        );
        assert_eq!(
            said.body,
            "railway stack: generation 2 is still building (queued); this is not your service answering\n"
        );
        // Held, and let go when api is live at 2.
        let l = live.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            l.store(2, Ordering::SeqCst);
        });
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                5000,
            ),
            "api",
            true,
            true,
        )
        .await;
        assert_eq!(
            (said.status, header(&said, "X-Railway-Generation")),
            (200, Some("2"))
        );
        // A failed build of the generation: refused with its last lines.
        generation.store(3, Ordering::SeqCst);
        core.st().failure = Some(Failure {
            generation: 3,
            service: Some("api".into()),
            lines: vec!["a".into(), "b".into(), "error: x".into(), "exit 1".into()],
            how: None,
        });
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                5000,
            ),
            "api",
            true,
            false,
        )
        .await;
        assert_eq!(
            said.body,
            "railway stack: generation 3 failed to build: b | error: x | exit 1; this is not your service answering\n"
        );
        // The bound runs out.
        core.st().failure = None;
        let said = hold(
            &core,
            &deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                120,
            ),
            "api",
            true,
            false,
        )
        .await;
        assert!(
            said.body
                .starts_with("railway stack: generation 3 is still building (")
                && said.body.contains(") after 0 s;"),
            "{}",
            said.body
        );
        let counts = core.hold_counts();
        assert_eq!(
            (counts.passed, counts.held, counts.refused, counts.public),
            (2, 4, 3, 1)
        );
        // Down after a seal: held whatever changed, and let go as THIS service comes up.
        {
            // A start after a seal in hand (so the hold's own kick starts nothing beside it).
            let mut st = core.st();
            st.down = true;
            st.building = Some(3);
        }
        let c = core.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            c.st().up_again.insert("api".into());
            c.wake();
        });
        let said = hold(
            &core,
            &deps(generation.clone(), live.clone(), Some(vec![]), 5000),
            "api",
            true,
            false,
        )
        .await;
        assert_eq!(said.status, 200);
        core.st().down = false;
        core.st().building = None;
        assert_eq!(
            parse_query("service=api&public=1"),
            ("api".to_string(), true)
        );
        assert_eq!(
            parse_query("service=my%2Dapi"),
            ("my-api".to_string(), false)
        );
    }

    // A held request is labelled with the generation it waited for: the service's generation is published for the
    // router before the held request is let go, so the router's files say the service's own generation. A run
    // once counted 70 held answers labelled with the generation before (router.stale) when the files were
    // written only by a 50 ms poll after the hold had let the requests go.
    #[tokio::test]
    async fn the_service_s_generation_is_published_for_the_router_before_a_held_request_is_let_go()
    {
        let s = scratch();
        let core = make(options(&s, None), &Arc::new(Fake::default()));
        let generation = Arc::new(AtomicU64::new(3));
        let live = Arc::new(AtomicU64::new(2));
        // The router's label file: what `published` wrote last, read the moment the hold answers.
        let file = Arc::new(AtomicU64::new(2));
        let (l, f) = (live.clone(), file.clone());
        let deps = HoldDeps {
            published: Box::new(move || f.store(l.load(Ordering::SeqCst), Ordering::SeqCst)),
            ..deps(
                generation.clone(),
                live.clone(),
                Some(vec!["api".into()]),
                5000,
            )
        };
        // Several requests held through one apply, let go together when api's replicas of 3 are ready.
        let core2 = core.clone();
        let l = live.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            l.store(3, Ordering::SeqCst);
            core2.wake();
        });
        let deps = Arc::new(deps);
        let asks: Vec<_> = (0..5)
            .map(|_| {
                let (core, deps, file) = (core.clone(), deps.clone(), file.clone());
                tokio::spawn(async move {
                    let said = hold(&core, &deps, "api", true, true).await;
                    let label = file.load(Ordering::SeqCst);
                    (
                        said.status,
                        header(&said, "X-Railway-Generation").map(str::to_string),
                        label,
                    )
                })
            })
            .collect();
        for ask in asks {
            let (status, said, label) = ask.await.unwrap();
            assert_eq!(status, 200);
            assert_eq!(said.as_deref(), Some("3"));
            // What the public site would read right after: the generation the request waited for, never 2.
            assert_eq!(label, 3, "the label file was older than the hold's word");
        }
        // A service the generation does not touch is passed at once, and its label is written first too.
        file.store(0, Ordering::SeqCst);
        let said = hold(&core, &deps, "api", true, false).await;
        assert_eq!((said.status, file.load(Ordering::SeqCst)), (200, 3));
    }
}
