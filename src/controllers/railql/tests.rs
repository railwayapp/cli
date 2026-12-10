use serde_json::{Value, json};

use super::render::{self, Style};
use super::*;
use crate::testkit::MockBackboard;

fn env() -> EnvironmentRef {
    EnvironmentRef {
        id: "env-1".into(),
        name: "production".into(),
    }
}

fn request(query: &str, page: Page, limit: i64) -> QueryRequest {
    QueryRequest {
        query: query.into(),
        start: "2026-12-01T13:00:00Z".parse().unwrap(),
        end: None,
        step_seconds: None,
        page,
        limit,
        columns: Vec::new(),
    }
}

/// A `railqlQuery` payload as backboard sends it, parsed the way the CLI
/// parses the real response.
fn result(payload: Value) -> railql_query::RailqlQueryRailqlQuery {
    serde_json::from_value::<railql_query::ResponseData>(json!({ "railqlQuery": payload }))
        .unwrap()
        .railql_query
}

fn series_payload() -> Value {
    json!({
        "__typename": "RailqlSeriesResult",
        "stepSeconds": 60,
        "kind": "UpDownCounter",
        "unit": "By",
        "windowSeconds": null,
        "liveTail": false,
        "rangeStart": "2026-12-01T13:00:00.000Z",
        "rangeEnd": "2026-12-01T13:04:00.000Z",
        "timestamps": [1796130000, 1796130060, 1796130120, 1796130180],
        "series": [
            {
                "labels": [
                    { "key": "service", "value": "svc-1", "display": "api" },
                    { "key": "region", "value": "us-west2", "display": null }
                ],
                "values": [1048576, 2097152, null, 3145728]
            },
            {
                "labels": [
                    { "key": "service", "value": "svc-2", "display": "worker" },
                    { "key": "region", "value": "us-west2", "display": null }
                ],
                "values": [512, 512, 512, 512]
            }
        ],
        "warnings": [{ "code": "W_RANGE_CLAMPED", "message": "Read from 13:00", "details": null }]
    })
}

fn rows_payload(newest: &str, rows: &[(&str, &str)]) -> Value {
    json!({
        "__typename": "RailqlRowsResult",
        "columns": [
            { "name": "timestamp", "type": "TEXT" },
            { "name": "service", "type": "TEXT" },
            { "name": "level", "type": "TEXT" },
            { "name": "message", "type": "TEXT" },
            { "name": "attributes", "type": "JSON" }
        ],
        "rows": rows.iter().map(|(ts, msg)| json!({
            "values": [ts, "svc-1", "error", msg, { "user": 42 }],
            "display": [null, "api", null, null, null]
        })).collect::<Vec<_>>(),
        "cursors": {
            "oldest": if rows.is_empty() { Value::Null } else { json!("c-oldest") },
            "newest": if rows.is_empty() { Value::Null } else { json!(newest) }
        },
        "hasMore": { "older": true, "newer": false },
        "rangeStart": "2026-12-01T13:00:00.000Z",
        "rangeEnd": "2026-12-01T14:00:00.000Z",
        "warnings": []
    })
}

#[test]
fn series_json_has_the_mcp_shape() {
    let req = request(
        "metric railway.memory.usage | sum by service, region",
        Page::Latest,
        100,
    );
    let out = query_output(&req, &env(), result(series_payload()));
    assert_eq!(
        serde_json::to_value(&out).unwrap(),
        json!({
            "query": "metric railway.memory.usage | sum by service, region",
            "environment": { "id": "env-1", "name": "production" },
            "range": { "start": "2026-12-01T13:00:00.000Z", "end": "2026-12-01T13:04:00.000Z" },
            "resultType": "series",
            "warnings": [{ "code": "W_RANGE_CLAMPED", "message": "Read from 13:00" }],
            "series": {
                "kind": "UpDownCounter",
                "unit": "By",
                "stepSeconds": 60,
                "windowSeconds": null,
                "timestamps": [1796130000, 1796130060, 1796130120, 1796130180],
                "series": [
                    {
                        "labels": { "service": "svc-1", "region": "us-west2" },
                        "names": { "service": "api" },
                        "values": [1048576, 2097152, null, 3145728]
                    },
                    {
                        "labels": { "service": "svc-2", "region": "us-west2" },
                        "names": { "service": "worker" },
                        "values": [512, 512, 512, 512]
                    }
                ]
            }
        })
    );
}

#[test]
fn series_table_reads_names_and_units() {
    let req = request("q", Page::Latest, 100);
    let out = query_output(&req, &env(), result(series_payload()));
    let rendered = render::query(&out, Style::PLAIN);
    assert_eq!(
        rendered.stdout,
        "service  region     last    min    avg    max\n\
         api      us-west2  3 MiB  1 MiB  2 MiB  3 MiB\n\
         worker   us-west2  512 B  512 B  512 B  512 B"
    );
    assert!(rendered.notes.is_empty());
}

#[test]
fn series_on_a_terminal_get_a_header_and_sparklines() {
    let req = request("q", Page::Latest, 100);
    let out = query_output(&req, &env(), result(series_payload()));
    let rendered = render::query(
        &out,
        Style {
            tty: true,
            width: Some(120),
        },
    );
    let plain = console::strip_ansi_codes(&rendered.stdout).into_owned();
    let lines: Vec<&str> = plain.lines().collect();
    assert!(
        lines[0].starts_with("UpDownCounter · By · step 1min · "),
        "{plain}"
    );
    // The gap stays a gap.
    assert!(lines[2].contains("▁▅ █"), "{plain}");
}

#[test]
fn one_step_over_the_range_is_a_ranking() {
    let payload = json!({
        "__typename": "RailqlSeriesResult",
        "stepSeconds": 3600,
        "kind": "Counter",
        "unit": "{requests}",
        "windowSeconds": null,
        "liveTail": false,
        "rangeStart": "2026-12-01T13:00:00.000Z",
        "rangeEnd": "2026-12-01T14:00:00.000Z",
        "timestamps": [1796130000],
        "series": [
            { "labels": [{ "key": "service", "value": "a", "display": "small" }], "values": [3] },
            { "labels": [{ "key": "service", "value": "b", "display": "big" }], "values": [1234] }
        ],
        "warnings": []
    });
    let out = query_output(&request("q", Page::Latest, 100), &env(), result(payload));
    assert_eq!(
        render::query(&out, Style::PLAIN).stdout,
        "service           value\n\
         big      1.23k requests\n\
         small        3 requests"
    );
}

#[test]
fn histograms_show_counts_and_point_at_percentiles() {
    let dist = |count: i64| {
        json!({ "type": "exponential", "count": count, "sum": 1.0, "min": 0.1, "max": 0.9,
        "scale": 4, "factor": 1, "zeroThreshold": 0, "zeroCount": 0, "positive": [], "negative": [] })
    };
    let payload = json!({
        "__typename": "RailqlSeriesResult",
        "stepSeconds": 60,
        "kind": "Histogram",
        "unit": "s",
        "windowSeconds": null,
        "liveTail": false,
        "rangeStart": "2026-12-01T13:00:00.000Z",
        "rangeEnd": "2026-12-01T13:02:00.000Z",
        "timestamps": [1796130000, 1796130060],
        "series": [{ "labels": [], "values": [dist(10), dist(32)] }],
        "warnings": []
    });
    let out = query_output(&request("q", Page::Latest, 100), &env(), result(payload));
    let rendered = render::query(&out, Style::PLAIN);
    assert_eq!(rendered.stdout, "count\n   42");
    assert!(rendered.notes[0].contains("| p99"), "{:?}", rendered.notes);
}

#[test]
fn scalar_is_a_number_in_its_unit() {
    let payload =
        json!({ "__typename": "RailqlScalarResult", "value": 8589934592.0, "unit": "By" });
    let out = query_output(
        &request("8 GiB", Page::Latest, 100),
        &env(),
        result(payload),
    );
    assert_eq!(
        serde_json::to_value(&out).unwrap(),
        json!({
            "query": "8 GiB",
            "environment": { "id": "env-1", "name": "production" },
            "range": null,
            "resultType": "scalar",
            "warnings": [],
            "scalar": { "value": 8589934592.0, "unit": "By" }
        })
    );
    assert_eq!(render::query(&out, Style::PLAIN).stdout, "8 GiB");
}

#[test]
fn rows_json_has_the_mcp_shape_plus_names() {
    let payload = rows_payload(
        "c-newest",
        &[
            ("2026-12-01 13:59:00.000", "boom"),
            ("2026-12-01 13:58:00.000", "bang"),
        ],
    );
    let out = query_output(
        &request("logs{level=error}", Page::Latest, 100),
        &env(),
        result(payload),
    );
    let json = serde_json::to_value(&out).unwrap();
    assert_eq!(json["resultType"], "rows");
    assert_eq!(
        json["rows"],
        json!({
            "columns": [
                { "name": "timestamp", "type": "text" },
                { "name": "service", "type": "text" },
                { "name": "level", "type": "text" },
                { "name": "message", "type": "text" },
                { "name": "attributes", "type": "json" }
            ],
            "rows": [
                ["2026-12-01 13:59:00.000", "svc-1", "error", "boom", { "user": 42 }],
                ["2026-12-01 13:58:00.000", "svc-1", "error", "bang", { "user": 42 }]
            ],
            "display": [
                [null, "api", null, null, null],
                [null, "api", null, null, null]
            ],
            "olderCursor": "c-oldest",
            "newerCursor": "c-newest",
            "hasMore": { "older": true, "newer": false }
        })
    );
}

#[test]
fn rows_table_names_ids_and_keeps_one_line_per_event() {
    let payload = rows_payload("c-newest", &[("2026-12-01 13:59:00.000", "two\nlines")]);
    let out = query_output(&request("logs", Page::Latest, 100), &env(), result(payload));
    let rendered = render::query(&out, Style::PLAIN);
    assert_eq!(
        rendered.stdout,
        "timestamp                service  level  message      attributes\n\
         2026-12-01 13:59:00.000  api      error  two ⏎ lines  {\"user\":42}"
    );
    assert_eq!(
        rendered.notes,
        vec!["Older events: add `--before c-oldest --since 2026-12-01T13:00:00.000Z`".to_string()]
    );
}

#[test]
fn tabs_and_colour_codes_keep_the_columns_in_place() {
    // An OpenTelemetry Collector's log line, as it reached a table on 2026-12-07.
    let message = "2026-12-07T08:51:38.239Z\tinfo\t\u{1b}[32mMetricsExporter\u{1b}[0m\r\n{}";
    let payload = rows_payload("c-newest", &[("2026-12-01 13:59:00.000", message)]);
    let out = query_output(&request("logs", Page::Latest, 100), &env(), result(payload));
    let rendered = render::query(&out, Style::PLAIN);
    assert_eq!(
        rendered.stdout.lines().nth(1).unwrap(),
        "2026-12-01 13:59:00.000  api      error  \
         2026-12-07T08:51:38.239Z  info  MetricsExporter ⏎ {}  {\"user\":42}"
    );
    // The JSON keeps the message as it is.
    let json = serde_json::to_value(&out).unwrap();
    assert_eq!(json["rows"]["rows"][0][3], message);
}

#[test]
fn a_page_before_a_cursor_drops_the_cursor_row() {
    // At-or-before the cursor: backboard sends the cursor's own row first.
    let payload = rows_payload(
        "c-prev",
        &[("13:59", "seen"), ("13:58", "new 1"), ("13:57", "new 2")],
    );
    let out = query_output(
        &request("logs", Page::Before("c-prev".into()), 1),
        &env(),
        result(payload),
    );
    let rows = out.rows.unwrap();
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][3], "new 1");
    assert_eq!(rows.newer_cursor, None);
    assert_eq!(
        rows.has_more,
        HasMore {
            older: true,
            newer: true
        }
    );
}

#[test]
fn a_page_after_a_cursor_with_nothing_new_keeps_the_cursor() {
    let payload = rows_payload("", &[]);
    let out = query_output(
        &request("logs", Page::After("c-last".into()), 100),
        &env(),
        result(payload),
    );
    let rows = out.rows.unwrap();
    assert_eq!(rows.older_cursor, None);
    assert_eq!(rows.newer_cursor.as_deref(), Some("c-last"));
    assert_eq!(
        rows.has_more,
        HasMore {
            older: true,
            newer: false
        }
    );
}

#[test]
fn rows_input_follows_the_page() {
    let input = |page, limit| serde_json::to_value(rows_input(&request("q", page, limit))).unwrap();
    assert_eq!(
        input(Page::Latest, 100),
        json!({ "older": 100, "newer": 0 })
    );
    assert_eq!(
        input(Page::Before("c".into()), 100),
        json!({ "cursor": "c", "older": 101, "newer": 0 })
    );
    assert_eq!(
        input(Page::Before("c".into()), MAX_ROWS),
        json!({ "cursor": "c", "older": MAX_ROWS, "newer": 0 })
    );
    assert_eq!(
        input(Page::After("c".into()), 50),
        json!({ "cursor": "c", "older": 0, "newer": 50 })
    );
}

#[test]
fn queries_go_to_the_internal_endpoint() {
    let target = Target::new(
        reqwest::Client::new(),
        "https://backboard.railway.com/graphql/v2",
        env(),
    );
    assert_eq!(target.url, "https://backboard.railway.com/graphql/internal");
}

#[tokio::test]
async fn query_sends_the_request_backboard_expects() {
    let server = MockBackboard::spawn();
    server.stub("RailqlQuery", json!({ "railqlQuery": series_payload() }));
    let target = Target::new(reqwest::Client::new(), &server.url(), env());

    let mut req = request(
        "metric railway.memory.usage | sum by service",
        Page::Latest,
        100,
    );
    req.step_seconds = Some(0);
    req.columns = vec!["message".into()];
    let out = query(&target, &req).await.unwrap();
    assert_eq!(out.result_type, ResultType::Series);

    assert_eq!(
        server.variables_for("RailqlQuery"),
        vec![json!({
            "environmentId": "env-1",
            "query": "metric railway.memory.usage | sum by service",
            "startDate": "2026-12-01T13:00:00Z",
            // Null is "until now" to backboard.
            "endDate": null,
            "stepSeconds": 0,
            "rows": { "older": 100, "newer": 0, "columns": ["message"] }
        })]
    );
}

#[tokio::test]
async fn counts_ask_for_the_histogram_and_no_events() {
    let server = MockBackboard::spawn();
    server.stub(
        "RailqlHistogram",
        json!({ "railqlQuery": {
            "__typename": "RailqlRowsResult",
            "histogram": {
                "stepSeconds": 60,
                "timestamps": [1796130000, 1796130060],
                "series": [
                    { "labels": [{ "key": "level", "value": "error", "display": null }], "values": [2, null] },
                    { "labels": [{ "key": "service", "value": "svc-1", "display": "api" },
                                 { "key": "level", "value": "info", "display": null }], "values": [5, 7] },
                    { "labels": [], "values": [1, 1] }
                ]
            }
        }}),
    );
    let target = Target::new(reqwest::Client::new(), &server.url(), env());
    let start = "2026-12-01T13:00:00Z".parse().unwrap();
    let counts = counts(&target, "logs{level=error}", start, None, 4000)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        counts,
        Counts {
            step_seconds: 60,
            timestamps: vec![1796130000, 1796130060],
            series: vec![
                CountSeries {
                    name: "error".into(),
                    counts: vec![2.0, 0.0],
                },
                CountSeries {
                    name: "api · info".into(),
                    counts: vec![5.0, 7.0],
                },
                CountSeries {
                    name: "events".into(),
                    counts: vec![1.0, 1.0],
                },
            ],
        }
    );
    assert_eq!(counts.total(), 16.0);
    assert_eq!(
        server.variables_for("RailqlHistogram"),
        vec![json!({
            "environmentId": "env-1",
            "query": "logs{level=error}",
            "startDate": "2026-12-01T13:00:00Z",
            "endDate": null,
            // Backboard's cap.
            "histogram": { "maxBuckets": 1000 }
        })]
    );
}

#[test]
fn counts_of_a_query_that_isnt_an_event_stream_are_none() {
    let result: railql_histogram::ResponseData = serde_json::from_value(json!({
        "railqlQuery": { "__typename": "RailqlScalarResult" }
    }))
    .unwrap();
    assert_eq!(counts_output(result.railql_query), None);
}

#[tokio::test]
async fn a_refused_query_carries_its_diagnostics_and_the_query() {
    let server = MockBackboard::spawn();
    // The error backboard returned for this query on 2026-12-01.
    server.stub_raw(
        "RailqlQuery",
        200,
        json!({
            "errors": [{
                "message": "`sum` of a Gauge adds values that are not additive: three replicas' limits are not three times the limit. Use `max`, `avg` or `min`.",
                "path": ["railqlQuery"],
                "extensions": {
                    "code": "RAILQL_QUERY_ERROR",
                    "diagnostics": [{
                        "code": "E_SUM_OF_GAUGE",
                        "message": "`sum` of a Gauge adds values that are not additive: three replicas' limits are not three times the limit. Use `max`, `avg` or `min`.",
                        "start": 27,
                        "end": 30,
                        "severity": "error",
                        "fix": { "title": "Use max", "query": "metric railway.cpu.limit | max" }
                    }]
                }
            }],
            "data": null
        })
        .to_string(),
    );
    let target = Target::new(reqwest::Client::new(), &server.url(), env());

    let err = query(
        &target,
        &request("metric railway.cpu.limit | sum", Page::Latest, 100),
    )
    .await
    .unwrap_err();
    let RailwayError::RailqlQuery { query, diagnostics } = &err else {
        panic!("not a RailQL error: {err:?}");
    };
    assert_eq!(query.as_deref(), Some("metric railway.cpu.limit | sum"));
    assert_eq!(diagnostics[0].code, "E_SUM_OF_GAUGE");
    assert_eq!(err.code(), "RAILQL_QUERY_ERROR");
    let shown = console::strip_ansi_codes(&err.to_string()).into_owned();
    assert!(
        shown.contains("│                            ^^^"),
        "{shown}"
    );
}

#[tokio::test]
async fn check_reports_the_type() {
    let server = MockBackboard::spawn();
    server.stub(
        "RailqlValidate",
        json!({ "railqlValidate": {
            "valid": true,
            "resultType": "SERIES",
            "kind": "UpDownCounter",
            "unit": "By",
            "keys": ["service"],
            "windowSeconds": null,
            "source": null,
            "columns": null,
            "canonical": "metric railway.memory.usage | sum by service",
            "diagnostics": []
        }}),
    );
    let target = Target::new(reqwest::Client::new(), &server.url(), env());

    let v = validate(&target, "metric railway.memory.usage|sum by service")
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&v).unwrap(),
        json!({
            "valid": true,
            "resultType": "series",
            "kind": "UpDownCounter",
            "unit": "By",
            "keys": ["service"],
            "windowSeconds": null,
            "source": null,
            "columns": null,
            "canonical": "metric railway.memory.usage | sum by service",
            "diagnostics": []
        })
    );
    assert_eq!(
        console::strip_ansi_codes(&render::validate(&v)),
        "✓ series · UpDownCounter · By · by service\n  canonical: metric railway.memory.usage | sum by service"
    );
}

#[test]
fn series_labels_are_cleaned() {
    let label = |key: &str, value: &str, display: Option<&str>| json!({ "key": key, "value": value, "display": display });
    let payload = json!({
        "__typename": "RailqlSeriesResult",
        "stepSeconds": 3600,
        "kind": "Counter",
        "unit": "{requests}",
        "windowSeconds": null,
        "liveTail": false,
        "rangeStart": "2026-12-01T13:00:00.000Z",
        "rangeEnd": "2026-12-01T14:00:00.000Z",
        "timestamps": [1796130000],
        "series": [
            { "labels": [label("path", "/a-\u{1b}]0;T\u{7}-b", None)], "values": [5] },
            { "labels": [label("path", "/c-\r\u{1b}[2KX", None)], "values": [4] },
            { "labels": [label("path", "/d-\u{9b}31m", None)], "values": [3] },
            { "labels": [label("path", "/e-\nrow", None)], "values": [2] },
            { "labels": [label("path", "/f", Some("n-\u{1b}[2J\u{7}"))], "values": [1] }
        ],
        "warnings": []
    });
    let out = query_output(&request("q", Page::Latest, 100), &env(), result(payload));
    for style in [
        Style::PLAIN,
        Style {
            tty: true,
            width: Some(80),
        },
    ] {
        let stdout = render::query(&out, style).stdout;
        // Everything above the rows is the table's own title and header.
        let lines: Vec<&str> = stdout.lines().collect();
        let header = lines.iter().position(|l| l.contains("value")).unwrap();
        let body = &lines[header + 1..];
        assert_eq!(body.len(), 5, "{stdout:?}");
        let stray: Vec<char> = body
            .iter()
            .flat_map(|l| l.chars())
            .filter(|c| c.is_control())
            .collect();
        assert!(stray.is_empty(), "control characters in rows: {stray:?}");
    }
}
