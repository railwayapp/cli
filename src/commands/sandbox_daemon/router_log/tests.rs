//! The router's access log as the core reads it.

use super::*;

fn line(
    logger: &str,
    ts: f64,
    method: &str,
    uri: &str,
    status: u16,
    ua: &str,
    headers: Value,
) -> String {
    format!(
        "{{\"level\":\"info\",\"ts\":{ts},\"logger\":\"http.log.access.{logger}\",\"msg\":\"handled request\",\"request\":{{\"method\":\"{method}\",\"uri\":\"{uri}\",\"headers\":{{\"User-Agent\":[\"{ua}\"]}}}},\"duration\":0.01,\"status\":{status},\"resp_headers\":{headers}}}"
    )
}

#[test]
fn the_router_s_lines_are_counted_as_the_core_counts_them() {
    let routes = vec!["api".to_string(), "web".to_string()];
    let loggers = loggers(&routes);
    let log = RouterLog::default();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let take = |text: String| match read_line(&text, &loggers) {
        Some(Ok(seen)) => log.observe_with(&seen, None),
        Some(Err(token)) => log.marked(&token),
        None => {}
    };
    // The machine's own shell (held), a curl on the public site (held), a browser (not held, while one is pending).
    take(line(
        "railway_local_api",
        now,
        "GET",
        "/health",
        200,
        "curl/8",
        json!({ "X-Railway-Generation": ["2"] }),
    ));
    take(line(
        "railway_public_api",
        now,
        "GET",
        "/x?y=1",
        503,
        "curl/8",
        json!({ "X-Railway-Generation": ["2"] }),
    ));
    take(line(
        "railway_public_web",
        now,
        "GET",
        "/",
        200,
        "Mozilla/5.0",
        json!({ "X-Railway-Pending": ["3"] }),
    ));
    // The hold's own refusal is not the service's answer: not counted at all.
    take(line(
        "railway_public_api",
        now,
        "GET",
        "/",
        503,
        "curl/8",
        json!({ "X-Railway-Hold": ["refused"] }),
    ));
    // A daemon that could not be reached: passed on unheld.
    take(line(
        "railway_local_web",
        now,
        "GET",
        "/",
        502,
        "curl/8",
        json!({ "X-Railway-Engine": ["gone"] }),
    ));
    // Another logger is not a route of ours.
    take(line(
        "railway_public_db",
        now,
        "GET",
        "/",
        500,
        "curl/8",
        json!({}),
    ));
    let counts = log.counts();
    assert_eq!(
        counts,
        json!({ "local": 2, "publicHeld": 1, "publicUnheld": 1, "stale": 0, "unheldWhilePending": 1, "daemonGone": 1, "errors": 2 })
    );
    let seen = log.seen(None, false);
    let rows = seen["errors"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().any(|r| r["service"] == "api"
            && r["path"] == "/x"
            && r["status"] == 503
            && r["count"] == 1),
        "{seen}"
    );
    assert!(
        seen.get("readyAt").is_none(),
        "a daemon that never saw the stack come up says no readyAt"
    );
}

#[test]
fn errors_are_this_generation_s_and_marked_before_ready_and_before_the_last_pass() {
    let loggers = loggers(&["api".to_string()]);
    let log = RouterLog::default();
    let t = |offset_ms: i64| (chrono::Utc::now().timestamp_millis() + offset_ms) as f64 / 1000.0;
    let take = |text: String| {
        if let Some(Ok(seen)) = read_line(&text, &loggers) {
            log.observe_with(&seen, None)
        }
    };
    take(line(
        "railway_public_api",
        t(-5000),
        "GET",
        "/old",
        500,
        "curl/8",
        json!({}),
    ));
    // A newer generation goes live: what the router saw of the version before is not this version's.
    log.applied(2);
    assert_eq!(log.counts()["errors"], json!(0));
    take(line(
        "railway_public_api",
        t(100),
        "GET",
        "/boot",
        502,
        "curl/8",
        json!({}),
    ));
    std::thread::sleep(std::time::Duration::from_millis(300));
    log.stack_up();
    take(line(
        "railway_public_api",
        t(1000),
        "GET",
        "/after",
        500,
        "curl/8",
        json!({}),
    ));
    let passed = chrono::Utc::now().timestamp_millis() + 500;
    let seen = log.seen(Some(passed), false);
    assert_eq!(seen["generation"], json!(2));
    assert!(seen["readyAt"].is_string());
    let row = |path: &str| {
        seen["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["path"] == path)
            .cloned()
            .unwrap()
    };
    assert_eq!(row("/boot")["beforeReady"], json!(true));
    assert!(
        row("/after").get("beforeReady").is_none(),
        "a 5xx after ready is the workload's"
    );
    assert_eq!(row("/boot")["beforeLastPass"], json!(true));
    assert!(row("/after").get("beforeLastPass").is_none());
    // While the workload is down there is no readyAt and nothing is before it.
    let down = log.seen(None, true);
    assert!(
        down.get("readyAt").is_none()
            && down["errors"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r.get("beforeReady").is_none())
    );
}

#[test]
fn the_router_s_generation_files_say_applied_pending_and_each_service() {
    let dir = tempfile::tempdir().unwrap();
    // api is live in 4 already (its replicas of the pending generation are ready); my web is at the applied one.
    publish(
        dir.path(),
        3,
        Some(4),
        &[("api".to_string(), 4), ("my web".to_string(), 0)],
    );
    let read = |name: &str| std::fs::read_to_string(dir.path().join("router/gen").join(name)).ok();
    assert_eq!(
        (
            read("applied"),
            read("pending"),
            read("s-api"),
            read("s-my_web")
        ),
        (
            Some("3".into()),
            Some("4".into()),
            Some("4".into()),
            Some("3".into())
        )
    );
    publish(dir.path(), 4, None, &[("api".to_string(), 4)]);
    assert_eq!((read("applied"), read("pending")), (Some("4".into()), None));
}
