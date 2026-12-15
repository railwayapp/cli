//! [`OutputWatch`]'s cases, over a stand-in follower that the test writes lines into: no `docker`.

use super::*;
use tokio::sync::mpsc;

#[derive(Default)]
struct Feeds {
    /// Each container's line sender, by name, the newest follower's; and the `since` each follower was started from.
    senders: Mutex<HashMap<String, mpsc::UnboundedSender<Option<String>>>>,
    started: Mutex<Vec<(String, String)>>,
}

impl Feeds {
    fn say(&self, name: &str, line: &str) {
        let sender = lock(&self.senders)
            .get(name)
            .cloned()
            .expect("a follower of that container");
        sender.send(Some(line.to_string())).unwrap();
    }
    fn end(&self, name: &str) {
        if let Some(sender) = lock(&self.senders).get(name).cloned() {
            let _ = sender.send(None);
        }
    }
}

fn watch(
    feeds: &Arc<Feeds>,
    startup: Option<&'static str>,
    stamp: Option<&'static str>,
) -> Arc<OutputWatch> {
    let f = feeds.clone();
    OutputWatch::with(
        Arc::new(
            move |name: &str,
                  since: &str,
                  mut on_line: Box<dyn FnMut(String) + Send>,
                  on_end: Box<dyn FnOnce() + Send>| {
                let (tx, mut rx) = mpsc::unbounded_channel::<Option<String>>();
                lock(&f.senders).insert(name.to_string(), tx);
                lock(&f.started).push((name.to_string(), since.to_string()));
                let task = tokio::spawn(async move {
                    while let Some(Some(line)) = rx.recv().await {
                        on_line(line);
                    }
                    on_end();
                });
                LogFollower { task }
            },
        ),
        Arc::new(move |_| Box::pin(async move { startup.map(String::from) })),
        Arc::new(move |_| Box::pin(async move { stamp.map(String::from) })),
        Arc::new(now_ms),
    )
}

fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S%.9fZ")
        .to_string()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(30)).await;
}

#[tokio::test]
async fn the_startup_line_printed_again_is_the_reload_at_once() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(
        &feeds,
        Some("listening on port #"),
        Some("2026-12-09T00:00:00.000000000Z"),
    );
    // A quiet period past the asking's timeout: an answer can only be the startup line, taken at once.
    watch.set_reload_quiet(60_000);
    let api = names(&["api-1"]);
    watch.arm(&api, None).await;
    assert_eq!(
        lock(&feeds.started)[0],
        (
            "api-1".to_string(),
            "2026-12-09T00:00:00.000000000Z".to_string()
        ),
        "armed from the stamp of its last line"
    );
    let write = now_ms();
    let waiting = {
        let (watch, api) = (watch.clone(), api.clone());
        tokio::spawn(async move {
            watch
                .since(
                    &api,
                    write,
                    SinceOptions {
                        timeout_ms: 5000,
                        settle_ms: 0,
                        signal: None,
                    },
                )
                .await
        })
    };
    settle().await;
    feeds.say(
        "api-1",
        &format!("{} listening on port 3000", stamp(write - 52)),
    );
    // Taken at once: with the quiet period past the timeout, a reload taken after quiet could not have answered.
    let at = waiting.await.unwrap().expect("a reload");
    assert!(
        at >= write,
        "when the line ARRIVED, not Docker's stamp 52 ms before the write"
    );
}

#[tokio::test]
async fn other_output_is_a_reload_once_quiet_and_a_request_line_never_is() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(&feeds, None, None);
    let api = names(&["api-1"]);
    watch.arm(&api, None).await;
    assert_eq!(
        lock(&feeds.started)[0].1,
        "0",
        "no last line: from the start"
    );
    let write = now_ms();
    let waiting = {
        let (watch, api) = (watch.clone(), api.clone());
        tokio::spawn(async move {
            watch
                .since(
                    &api,
                    write,
                    SinceOptions {
                        timeout_ms: 1500,
                        settle_ms: 0,
                        signal: None,
                    },
                )
                .await
        })
    };
    settle().await;
    feeds.say("api-1", &format!("{} GET /health 200 1ms", stamp(write)));
    settle().await;
    assert!(
        !waiting.is_finished(),
        "a request's line says nothing of a reload"
    );
    let said = now_ms();
    feeds.say(
        "api-1",
        &format!("{} [vite] page reload src/App.tsx", stamp(write)),
    );
    let at = waiting.await.unwrap().expect("a reload");
    assert!(
        now_ms() - said >= RELOAD_QUIET_MS,
        "quiet for {RELOAD_QUIET_MS} ms first"
    );
    assert!(at >= said);
    assert_eq!(
        watch.arrived_since(&api, write),
        vec!["[vite] page reload src/App.tsx".to_string()],
        "requests left out"
    );
}

#[tokio::test]
async fn every_container_must_have_reloaded_and_the_timeout_says_none() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(&feeds, Some("ready"), None);
    let both = names(&["api-1", "api-2"]);
    watch.arm(&both, None).await;
    let write = now_ms();
    let waiting = {
        let (watch, both) = (watch.clone(), both.clone());
        tokio::spawn(async move {
            watch
                .since(
                    &both,
                    write,
                    SinceOptions {
                        timeout_ms: 400,
                        settle_ms: 0,
                        signal: None,
                    },
                )
                .await
        })
    };
    settle().await;
    feeds.say("api-1", &format!("{} ready", stamp(write)));
    assert_eq!(waiting.await.unwrap(), None, "api-2 printed nothing");
}

#[tokio::test]
async fn the_line_the_position_was_read_from_is_not_taken_again() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(&feeds, Some("ready"), Some("2026-12-09T00:00:00.5Z"));
    let api = names(&["api-1"]);
    watch.arm(&api, None).await;
    let write = now_ms();
    feeds.say("api-1", "2026-12-09T00:00:00.5Z ready");
    settle().await;
    assert!(watch.arrived_since(&api, write).is_empty());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let told = seen.clone();
    *lock(&watch.on_line) = Some(Arc::new(move |name: &str, text: &str| {
        lock(&told).push(format!("{name}: {text}"))
    }));
    feeds.say("api-1", "2026-12-09T00:00:01.5Z Error: boom");
    settle().await;
    assert_eq!(
        watch.arrived_since(&api, write),
        vec!["Error: boom".to_string()]
    );
    assert_eq!(
        *lock(&seen),
        vec!["api-1: Error: boom".to_string()],
        "onLine is told each line"
    );
}

#[tokio::test]
async fn a_follower_that_ends_is_forgotten_and_said_and_one_forgotten_is_not() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(&feeds, None, None);
    let ended = Arc::new(Mutex::new(Vec::new()));
    let told = ended.clone();
    *lock(&watch.on_ended) = Some(Arc::new(move |name: &str| {
        lock(&told).push(name.to_string())
    }));
    let api = names(&["api-1", "api-2"]);
    watch.arm(&api, None).await;
    feeds.end("api-1");
    settle().await;
    assert_eq!(*lock(&ended), vec!["api-1".to_string()]);
    watch.forget(Some(&names(&["api-2"])));
    settle().await;
    assert_eq!(
        *lock(&ended),
        vec!["api-1".to_string()],
        "forgotten: not said ended"
    );
    // Armed again from a time Docker names (a restart's StartedAt): started before arm returns.
    watch
        .arm(&names(&["api-2"]), Some("2026-12-09T00:00:05Z"))
        .await;
    assert_eq!(
        lock(&feeds.started).last().unwrap(),
        &("api-2".to_string(), "2026-12-09T00:00:05Z".to_string())
    );
}

/// Replicas of one dev service: both followed before the write and both printing at once is a
/// reload at once; one whose follower ended (and began again after the write) is not waited for.
#[tokio::test]
async fn replicas_both_printing_answer_at_once_and_an_ended_follower_is_not_waited_for() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(
        &feeds,
        Some("listening on port #"),
        Some("2026-12-09T00:00:00.000000000Z"),
    );
    // A quiet period past the asking's timeout: an answer is only ever a startup line taken at once, never one
    // taken after quiet, and a replica waited for until the timeout answers none.
    watch.set_reload_quiet(60_000);
    let api = names(&["api-1", "api-2"]);
    watch.arm(&api, None).await;
    settle().await;
    let since = |write: i64| {
        let (watch, api) = (watch.clone(), api.clone());
        tokio::spawn(async move {
            watch
                .since(
                    &api,
                    write,
                    SinceOptions {
                        timeout_ms: 5000,
                        settle_ms: 0,
                        signal: None,
                    },
                )
                .await
        })
    };
    // Both print at t: answered by t + a moment, never at the bound.
    let write = now_ms();
    let waiting = since(write);
    settle().await;
    feeds.say("api-1", &format!("{} listening on port 3000", stamp(write)));
    feeds.say("api-2", &format!("{} listening on port 3000", stamp(write)));
    waiting
        .await
        .unwrap()
        .expect("both replicas' lines are read");

    // api-2's follower ends; it is followed again only after the write, so its line is behind it.
    settle().await;
    feeds.end("api-2");
    settle().await;
    let write = now_ms();
    settle().await;
    let waiting = since(write);
    settle().await;
    feeds.say(
        "api-1",
        &format!("{} listening on port 3000", stamp(write + 5)),
    );
    let at = waiting.await.unwrap().expect(
        "a reload of the replica followed throughout: the replica whose follower ended is not waited for",
    );
    assert!(at >= write);
}

/// A container's startup line is read when it is armed (web's reload was taken 238 ms
/// after it was printed), so a slow read (two `docker` calls on a busy machine) is over before the
/// first edit, and that edit's reload is the startup line printed again, taken at once. A read ahead that finds no
/// line keeps nothing, and the edit asks again.
#[tokio::test]
async fn the_startup_line_is_read_when_armed_so_the_first_edit_s_reload_is_taken_at_once() {
    let feeds = Arc::new(Feeds::default());
    let reads = Arc::new(AtomicU64::new(0));
    let f = feeds.clone();
    let r = reads.clone();
    let watch = OutputWatch::with(
        Arc::new(
            move |name: &str,
                  since: &str,
                  mut on_line: Box<dyn FnMut(String) + Send>,
                  on_end: Box<dyn FnOnce() + Send>| {
                let (tx, mut rx) = mpsc::unbounded_channel::<Option<String>>();
                lock(&f.senders).insert(name.to_string(), tx);
                lock(&f.started).push((name.to_string(), since.to_string()));
                let task = tokio::spawn(async move {
                    while let Some(Some(line)) = rx.recv().await {
                        on_line(line);
                    }
                    on_end();
                });
                LogFollower { task }
            },
        ),
        // Slow, as `docker inspect` and `docker logs` are on a loaded machine.
        Arc::new(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                Some("web listening on #".to_string())
            })
        }),
        Arc::new(|_| Box::pin(async { Some("2026-12-09T00:00:00.000000000Z".to_string()) })),
        Arc::new(now_ms),
    );
    // A quiet period past the asking's timeout: an answer can only be the startup line, taken at once.
    watch.set_reload_quiet(60_000);
    let web = names(&["web-1"]);
    watch.arm(&web, None).await;
    // The bring-up's own time passes, the arming's slow read with it; then the edit.
    for _ in 0..1000 {
        if lock(&watch.inner)
            .startups
            .get("web-1")
            .cloned()
            .flatten()
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let write = now_ms();
    let waiting = {
        let (watch, web) = (watch.clone(), web.clone());
        tokio::spawn(async move {
            watch
                .since(
                    &web,
                    write,
                    SinceOptions {
                        timeout_ms: 5000,
                        settle_ms: 0,
                        signal: None,
                    },
                )
                .await
        })
    };
    settle().await;
    feeds.say("web-1", &format!("{} Restarting 'server.js'", stamp(write)));
    feeds.say("web-1", &format!("{} web listening on 3000", stamp(write)));
    waiting
        .await
        .unwrap()
        .expect("taken at once (the quiet period is past the timeout)");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "read once, at the arming");

    // A read ahead that found nothing (a server that had printed nothing yet) is not kept: the edit asks again.
    let quiet = OutputWatch::with(
        Arc::new(
            |_: &str,
             _: &str,
             _: Box<dyn FnMut(String) + Send>,
             on_end: Box<dyn FnOnce() + Send>| LogFollower {
                task: tokio::spawn(async move {
                    let _kept = on_end;
                    std::future::pending::<()>().await
                }),
            },
        ),
        {
            let asked = Arc::new(AtomicU64::new(0));
            Arc::new(move |_| {
                let n = asked.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move { (n > 0).then(|| "up #".to_string()) })
            })
        },
        Arc::new(|_| Box::pin(async { Some("2026-12-09T00:00:00.000000000Z".to_string()) })),
        Arc::new(now_ms),
    );
    let one = names(&["one-1"]);
    quiet.arm(&one, None).await;
    settle().await;
    assert!(!lock(&quiet.inner).startups.contains_key("one-1"));
    let _ = quiet
        .since(
            &one,
            now_ms(),
            SinceOptions {
                timeout_ms: 50,
                settle_ms: 0,
                signal: None,
            },
        )
        .await;
    settle().await;
    assert_eq!(
        lock(&quiet.inner).startups.get("one-1").cloned(),
        Some(Some("up #".to_string()))
    );
}

#[tokio::test]
async fn a_cancelled_asking_answers_none() {
    let feeds = Arc::new(Feeds::default());
    let watch = watch(&feeds, None, None);
    let api = names(&["api-1"]);
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let began = std::time::Instant::now();
    assert_eq!(
        watch
            .since(
                &api,
                now_ms(),
                SinceOptions {
                    // Far past the assertion below: only the cancel can end it in time.
                    timeout_ms: 600_000,
                    settle_ms: 0,
                    signal: Some(&token),
                }
            )
            .await,
        None
    );
    assert!(began.elapsed() < Duration::from_secs(60));
}
