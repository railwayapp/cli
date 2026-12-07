//! The event-stream explorer drawn into a buffer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::app::tests::{NOW, app_for, app_with, row, rows_output};
use super::app::{App, Live};
use super::ui;
use crate::controllers::railql::{Column, CountSeries, Counts, QueryOutput};
use crate::controllers::railql_tui::tests::{draw_with, insta_like};

fn draw(app: &App, width: u16, height: u16) -> String {
    draw_with(width, height, |f| ui::render(app, f))
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

/// An hour of counts at 1-minute steps: info every step, a warning every
/// third, errors in the last ten minutes.
fn counts() -> Counts {
    let timestamps: Vec<i64> = (0..60).map(|i| NOW - 3600 + i * 60).collect();
    let series = |name: &str, f: fn(i64) -> f64| CountSeries {
        name: name.into(),
        counts: (0..60).map(f).collect(),
    };
    Counts {
        step_seconds: 60,
        timestamps,
        series: vec![
            series("info", |i| (10 + i % 7) as f64),
            series("warn", |i| if i % 3 == 0 { 4.0 } else { 0.0 }),
            series("error", |i| if i >= 50 { 6.0 } else { 0.0 }),
        ],
    }
}

fn logs() -> QueryOutput {
    rows_output(
        vec![
            row(
                "12:59:41",
                "error",
                "upstream connect error: connection refused",
            ),
            row("12:59:12", "info", "GET /health 200 1ms"),
            row("12:58:30", "warn", "slow query took 2.1s"),
            row("12:57:02", "info", "worker started\nlistening on :8080"),
        ],
        Some("c-older"),
    )
}

#[test]
fn events_show_newest_first_under_their_counts() {
    let mut a = app_with(logs(), None);
    a.live = Live::On;
    a.counts = Some(counts());
    insta_like(
        &draw(&a, 80, 20),
        r#"
logs{service=api}                             production · since 12:00 PM ● live
914 events in range · 4 loaded  ■ info 774  ■ warn 80  ■ error 60

25┤       ▃       ▂      ▁▁          ▃      ▂▂      ▁          ▃▃  ▅▂▂▃▂▅  ▄▁▂▂
  │▂▃▄▄▄▅▆▇▂▂▃▄▄▅▅▆▇▂▂▃▄▄▅▅▆▇▂▃▃▄▄▅▆▆▇▂▃▃▄▄▅▆▆▇▂▃▄▄▄▅▆▇▇▂▃▄▄▄▅▆▇▇▂▃▄▄▄▅▆▇▂▂▃▄▄▄
 0┤████████████████████████████████████████████████████████████████████████████
  └┬──────────────────┬──────────────────┬──────────────────┬─────────────────┬
12:00 PM          12:15 PM           12:30 PM           12:45 PM         1:00 PM
  timestamp        service  message
▌ 12:59:41.000 PM  api      upstream connect error: connection refused
▌ 12:59:12.000 PM  api      GET /health 200 1ms
▌ 12:58:30.000 PM  api      slow query took 2.1s
▌ 12:57:02.000 PM  api      worker started ⏎ listening on :8080
  n load older events





j/k select  enter detail  n older  f pause  t range  y copy  ? help  q quit
"#,
    );
}

#[test]
fn the_detail_opens_beside_a_wide_table() {
    let mut a = app_with(logs(), None);
    a.live = Live::On;
    a.counts = Some(counts());
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Char('j'));
    press(&mut a, KeyCode::Enter);
    insta_like(
        &draw(&a, 120, 20),
        r#"
logs{service=api}                                                                     production · since 12:00 PM ● live
914 events in range · 4 loaded  ■ info 774  ■ warn 80  ■ error 60

25┤           ▃▃          ▂▂         ▁▁                ▃▃         ▂▂          ▁▁               ▃▃    ▅▅▂▂▃▃▂▂▅▅  ▄▄▁▁▂▂
  │▂▃▃▄▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▄▅▅▆▆▇▇▂▂▃▄▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▄▅▅▆▆▇▇▂▂▃▃▄▄▄▄
 0┤████████████████████████████████████████████████████████████████████████████████████████████████████████████████████
  └┬──────────────────┬──────────────────┬───────────────────┬──────────────────┬──────────────────┬──────────────────┬
12:00 PM          12:10 PM           12:20 PM            12:30 PM           12:40 PM           12:50 PM          1:00 PM
  timestamp        service  message                                     ┌ Event ───────────────────────────────────────┐
▌ 12:59:41.000 PM  api      upstream connect error: connection refused  │ timestamp                                    │
▌ 12:59:12.000 PM  api      GET /health 200 1ms                         │   Tue Dec 1 2026, 12:57:02.000 PM            │
▌ 12:58:30.000 PM  api      slow query took 2.1s                        │   2026-12-01 12:57:02.000 UTC                │
▌ 12:57:02.000 PM  api      worker started ⏎ listening on :8080         │ service                                      │
  n load older events                                                   │   api                                        │
                                                                        │   svc-1                                      │
                                                                        │ level                                        │
                                                                        │   info                                       │
                                                                        │ message                                      │
                                                                        └────────────────────────────────── J/K scroll ┘
j/k select  enter close  n older  f pause  t range  y copy  ? help  q quit
"#,
    );
}

#[test]
fn the_detail_opens_under_a_narrow_table() {
    let mut a = app_with(logs(), Some(NOW));
    press(&mut a, KeyCode::Enter);
    insta_like(
        &draw(&a, 72, 24),
        r#"
logs{service=api}                        production · 12:00 PM → 1:00 PM
4 events loaded


                          Counting the events…



  timestamp        service  message
▌ 12:59:41.000 PM  api      upstream connect error: connection refused
▌ 12:59:12.000 PM  api      GET /health 200 1ms
▌ 12:58:30.000 PM  api      slow query took 2.1s
▌ 12:57:02.000 PM  api      worker started ⏎ listening on :8080
  n load older events


┌ Event ───────────────────────────────────────────────────────────────┐
│ timestamp                                                            │
│   Tue Dec 1 2026, 12:59:41.000 PM                                    │
│   2026-12-01 12:59:41.000 UTC                                        │
│ service                                                              │
│   api                                                                │
└────────────────────────────────────────────────────────── J/K scroll ┘
j/k select  enter close  n older  t range  y copy  ? help  q quit
"#,
    );
}

#[test]
fn http_events_read_like_the_dashboards() {
    let names = [
        "timestamp",
        "method",
        "host",
        "path",
        "http_status",
        "total_duration",
        "service",
    ];
    let mut out = rows_output(Vec::new(), None);
    let rows = out.rows.as_mut().unwrap();
    rows.columns = names
        .iter()
        .map(|n| Column {
            name: n.to_string(),
            kind: if *n == "total_duration" {
                "number".into()
            } else {
                "text".into()
            },
        })
        .collect();
    for (time, method, path, status, ms) in [
        ("12:59:58", "GET", "/api/users/42", 200, 12),
        ("12:59:40", "POST", "/api/checkout", 502, 30_412),
        ("12:59:02", "GET", "/favicon.ico", 404, 1),
    ] {
        rows.rows.push(vec![
            json!(format!("2026-12-01 {time}.000")),
            json!(method),
            json!("shop.example.com"),
            json!(path),
            json!(status.to_string()),
            json!(ms),
            json!("svc-1"),
        ]);
        rows.display
            .push(vec![None, None, None, None, None, None, Some("api".into())]);
    }
    let a = app_for("http{service=api}", out, Some(NOW));
    insta_like(
        &draw(&a, 80, 14),
        r#"
http{service=api}                                production · 12:00 PM → 1:00 PM
3 events loaded

timestamp        method  host              path           http_…  total_duration
12:59:58.000 PM  GET     shop.example.com  /api/users/42  200              12 ms
12:59:40.000 PM  POST    shop.example.com  /api/checkout  502             30.4 s
12:59:02.000 PM  GET     shop.example.com  /favicon.ico   404               1 ms
oldest in range · 12:00 PM





j/k select  enter detail  t range  y copy  ? help  q quit
"#,
    );
}

#[test]
fn an_empty_live_range_waits_for_events() {
    let mut a = app_with(rows_output(Vec::new(), None), None);
    a.live = Live::On;
    a.counts = Some(Counts {
        step_seconds: 120,
        timestamps: Vec::new(),
        series: Vec::new(),
    });
    insta_like(
        &draw(&a, 72, 16),
        r#"
logs{service=api}                     production · since 12:00 PM ● live
0 events in range · 0 loaded







   No events in this range yet. New ones show up here as they arrive.





f pause  t range  ? help  q quit
"#,
    );
}

#[test]
fn the_help_lists_the_keys() {
    let mut a = app_with(logs(), Some(NOW));
    press(&mut a, KeyCode::Char('?'));
    let drawn = draw(&a, 80, 24);
    assert!(drawn.contains("load older events"), "{drawn}");
    assert!(drawn.contains("copy the event as JSON"), "{drawn}");
}

#[test]
fn the_detail_scrolls_to_a_long_message() {
    let mut a = app_with(logs(), None);
    a.live = Live::On;
    press(&mut a, KeyCode::Char('G'));
    press(&mut a, KeyCode::Enter);
    let drawn = draw(&a, 120, 20);
    assert!(!drawn.contains("│   listening on :8080 "), "{drawn}");
    for _ in 0..10 {
        press(&mut a, KeyCode::Char('J'));
        draw(&a, 120, 20);
    }
    let drawn = draw(&a, 120, 20);
    // Every line of the message, on a line of its own.
    assert!(drawn.contains("│   worker started "), "{drawn}");
    assert!(drawn.contains("│   listening on :8080 "), "{drawn}");
    assert!(a.detail_scroll > 0 && a.detail_scroll == a.detail_max.get());
}

#[test]
fn the_line_under_the_events_says_what_is_older() {
    let mut a = app_with(logs(), Some(NOW));
    a.older_fetch().unwrap();
    assert!(draw(&a, 80, 20).contains("loading older events…"));

    let a = app_with(
        rows_output(vec![row("12:59:00", "info", "x")], None),
        Some(NOW),
    );
    assert!(draw(&a, 80, 20).contains("oldest in range · 12:00 PM"));
}

#[test]
fn a_failed_tail_says_so_and_how_to_retry() {
    let mut a = app_with(logs(), None);
    let (tail, _) = a.start_tail();
    a.tail_ended(tail, "5 live tails are already open on your account".into());
    let drawn = draw(&a, 140, 20);
    let header: Vec<&str> = drawn.lines().take(2).collect();
    assert!(header[0].ends_with("● stopped"), "{drawn}");
    assert!(
        header[1].ends_with("5 live tails are already open on your account · f to retry"),
        "{drawn}"
    );
    assert!(drawn.lines().last().unwrap().contains("f retry"), "{drawn}");
}

#[test]
fn a_long_failure_keeps_the_way_to_retry() {
    let mut a = app_with(logs(), None);
    let (tail, _) = a.start_tail();
    a.tail_ended(tail, "x".repeat(200));
    let drawn = draw(&a, 80, 20);
    let status = drawn.lines().nth(1).unwrap();
    assert!(status.ends_with("x… · f to retry"), "{drawn}");
}

#[test]
fn the_message_keeps_a_fair_share_of_the_line() {
    // timestamp, service, message: a long message doesn't squeeze the rest.
    let headers = [9, 7, 7];
    let cells = [14, 23, 300];
    assert_eq!(ui::fit(&headers, &cells, 2, Some(0), 108), vec![14, 23, 67]);
    // Tight, the service gives way to leave the message a third.
    assert_eq!(ui::fit(&headers, &cells, 2, Some(0), 60), vec![14, 22, 20]);
    // A header wider than its values goes first.
    assert_eq!(
        ui::fit(
            &[9, 6, 4, 4, 11, 14],
            &[15, 4, 16, 13, 3, 6],
            3,
            Some(0),
            80
        ),
        vec![15, 6, 16, 13, 6, 14]
    );
    // Still tight, a long host gives way to leave the path its width.
    assert_eq!(
        ui::fit(
            &[9, 6, 4, 4, 11, 14],
            &[14, 3, 40, 11, 3, 6],
            3,
            Some(0),
            80
        ),
        vec![14, 6, 27, 11, 6, 6]
    );
}

#[test]
fn statuses_take_their_class_colour() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut out = rows_output(Vec::new(), None);
    let rows = out.rows.as_mut().unwrap();
    rows.columns = ["timestamp", "path", "http_status"]
        .iter()
        .map(|n| Column {
            name: n.to_string(),
            kind: "text".into(),
        })
        .collect();
    for (path, status) in [("/a", "502"), ("/b", "404"), ("/c", "200")] {
        rows.rows.push(vec![
            json!("2026-12-01 12:59:00.000"),
            json!(path),
            json!(status),
        ]);
        rows.display.push(vec![None; 3]);
    }
    let a = app_for("http", out, Some(NOW));
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
    terminal.draw(|f| ui::render(&a, f)).unwrap();
    let buf = terminal.backend().buffer();
    let colour_of = |text: &str| {
        let (y, line) = (0..14u16)
            .map(|y| {
                let line: String = (0..80u16).map(|x| buf[(x, y)].symbol()).collect();
                (y, line)
            })
            .find(|(_, line)| line.contains(text))
            .unwrap();
        let x = line[..line.find(text).unwrap()].chars().count() as u16;
        buf[(x, y)].fg
    };
    assert_eq!(colour_of("502"), a.theme.danger);
    assert_eq!(colour_of("404"), a.theme.pending);
    assert_eq!(colour_of("200"), a.theme.running);
}
