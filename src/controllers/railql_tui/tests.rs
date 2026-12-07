//! The explorer drawn into a buffer, one snapshot per kind of chart.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, Terminal, backend::TestBackend};
use serde_json::{Value, json};

use super::app::App;
use super::app::tests::{app, series_output};
use super::ui;
use crate::controllers::railql::{QueryOutput, ResultType, ScalarOutput, SeriesEntry};

/// 2026-12-01 13:00 UTC.
const NOW: i64 = 1_796_130_000;

fn draw(app: &App, width: u16, height: u16) -> String {
    draw_with(width, height, |f| ui::render(app, f))
}

/// What `render` draws on a `width` by `height` terminal, as text with no
/// trailing spaces.
pub(crate) fn draw_with(width: u16, height: u16, render: impl FnOnce(&mut Frame)) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(render).unwrap();
    let buf = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn named(service: &str, name: &str, values: Vec<Value>) -> SeriesEntry {
    SeriesEntry {
        labels: BTreeMap::from([("service".to_string(), service.to_string())]),
        names: BTreeMap::from([("service".to_string(), name.to_string())]),
        values,
    }
}

fn set_unit(a: &mut App, unit: &str) {
    a.result.as_mut().unwrap().series.as_mut().unwrap().unit = unit.to_string();
}

/// An app over the last `span` seconds showing `out`, as of `NOW`.
fn showing(query: &str, span: i64, out: QueryOutput) -> App {
    let mut a = app(NOW - span, None);
    a.query = query.to_string();
    a.utc = true;
    let f = a.fetch();
    a.apply(f.id, None, Ok(out));
    a
}

#[test]
fn gauges_draw_as_lines() {
    let timestamps: Vec<i64> = (0..30).map(|i| NOW - 1800 + i * 60).collect();
    let mut out = series_output(
        "Gauge",
        60,
        timestamps,
        vec![
            named(
                "svc-1",
                "api",
                (0..30).map(|i| json!(i * 1024 * 1024)).collect(),
            ),
            named(
                "svc-2",
                "worker",
                (0..30)
                    .map(|i| {
                        if i < 10 {
                            Value::Null
                        } else {
                            json!(20 * 1024 * 1024)
                        }
                    })
                    .collect(),
            ),
        ],
    );
    out.series.as_mut().unwrap().unit = "By".into();
    let a = showing("metric railway.memory.usage | sum by service", 1800, out);
    insta_like(
        &draw(&a, 72, 20),
        r#"
metric railway.memory.usage | sum by ser… production · last 30min ● live
Gauge · By · step 1min                                updated 1:00:00 PM

30 MiB┤                                                          ⢀⣀⡠⠔
      │                                                     ⣀⡠⠤⠒⠉⠁
      │                                              ⢀⣀⠤⠤⠒⠒⠉
20 MiB┤                     ⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⣤⠤⠤⠶⠮⠥⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤
      │                                   ⢀⣀⠤⠒⠊⠉
      │                             ⣀⣀⠤⠤⠒⠉⠁
      │                       ⣀⣀⠤⠔⠊⠉
10 MiB┤                  ⣀⠤⠔⠒⠉
      │           ⢀⡠⠤⠒⠒⠊⠉
      │     ⢀⣀⡠⠔⠒⠉⠁
     0┤⣀⡠⠤⠒⠉⠁
      └┬────────────────────┬────────────────────┬────────────────────┬
   12:30 PM             12:40 PM             12:50 PM            1:00 PM
   service                              last    min     avg       max
●  api                                  29 MiB  0 B     14.5 MiB  29 MiB
●  worker                               20 MiB  20 MiB  20 MiB    20 MiB
t range  +/- zoom  ←/→ pan  f live  space hide  s solo  ? help  q quit
"#,
    );
}

/// Prints the drawing so a failing snapshot shows what is drawn now.
pub(crate) fn insta_like(actual: &str, expected: &str) {
    let expected = expected.trim_matches('\n');
    if actual != expected {
        panic!("drawn:\n{actual}\n\nexpected:\n{expected}");
    }
}

#[test]
fn counters_draw_as_stacked_bars() {
    let timestamps: Vec<i64> = (0..15).map(|i| NOW - 900 + i * 60).collect();
    let out = series_output(
        "Counter",
        60,
        timestamps,
        vec![
            named("svc-1", "api", (0..15).map(|i| json!(10 + i * 2)).collect()),
            named(
                "svc-2",
                "worker",
                (0..15)
                    .map(|i| json!(if i % 3 == 0 { 12 } else { 4 }))
                    .collect(),
            ),
        ],
    );
    let mut a = showing("http rollup count by service", 900, out);
    set_unit(&mut a, "{requests}");
    insta_like(
        &draw(&a, 72, 20),
        r#"
http rollup count by service              production · last 15min ● live
Counter · bars: requests per 1min                     updated 1:00:00 PM

50┤                                                      ▁▁▁
  │                                                      ███      ▂▂▂▂
  │                                        ▆▆▆▆          ███ ▆▆▆▆ ▃▃▃▃
  │                           ▄▄▄          ████ ▄▄▄ ▇▇▇▇ ▄▄▄ ▇▇▇▇ ████
  │             ▁▁▁▁          ███ ▁▁▁▁ ▅▅▅ ▁▁▁▁ ▅▅▅ ████ ███ ████ ████
25┤             ████     ▂▂▂▂ ███ ▂▂▂▂ ▆▆▆ ████ ███ ████ ███ ████ ████
  │▇▇▇          ████ ▇▇▇ ▃▃▃▃ ▇▇▇ ████ ███ ████ ███ ████ ███ ████ ████
  │███ ▄▄▄▄ ▁▁▁ ▄▄▄▄ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ████
  │▂▂▂ ▅▅▅▅ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ████
  │███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ████
 0┤███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ███ ████ ████
  └┬─────────────────────┬──────────────────────┬─────────────────────┬
12:45 PM             12:50 PM               12:55 PM             1:00 PM
   service                        last         total         max
●  api                            38 requests  360 requests  38 requests
●  worker                         4 requests   100 requests  12 requests
v lines  t range  +/- zoom  ←/→ pan  f live  s solo  ? help  q quit
"#,
    );

    // Hidden, a series leaves the stack and the axis; the legend keeps it, hollow.
    a.selected = 1;
    a.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let drawn = draw(&a, 72, 20);
    assert!(drawn.contains("○  worker"), "{drawn}");
    assert!(drawn.lines().nth(3).unwrap().starts_with("40┤"), "{drawn}");
}

#[test]
fn one_step_draws_a_ranking() {
    let out = series_output(
        "Counter",
        3600,
        vec![NOW - 3600],
        vec![
            named("svc-1", "api", vec![json!(1200)]),
            named("svc-2", "worker", vec![json!(300)]),
            named("svc-3", "cron", vec![json!(2400)]),
        ],
    );
    let mut a = showing("http rollup count by service", 3600, out);
    set_unit(&mut a, "{requests}");
    insta_like(
        &draw(&a, 72, 16),
        r#"
http rollup count by service                 production · last 1h ● live
Counter · requests · one step over the range          updated 1:00:00 PM


 cron   █████████████████████████████████████████████████ 2.4k requests
 api    ████████████████████████▌ 1.2k requests
 worker ██████▏ 300 requests




   service                                                 value
●  api                                                     1.2k requests
●  worker                                                  300 requests
●  cron                                                    2.4k requests
t range  +/- zoom  ←/→ pan  f live  space hide  s solo  ? help  q quit
"#,
    );
}

#[test]
fn a_scalar_is_a_big_number() {
    let out = QueryOutput {
        result_type: ResultType::Scalar,
        range: None,
        series: None,
        scalar: Some(ScalarOutput {
            value: 1234.5,
            unit: "{requests}".into(),
        }),
        ..series_output("Gauge", 60, vec![], vec![])
    };
    let a = showing("http | count", 3600, out);
    insta_like(
        &draw(&a, 60, 14),
        r#"
http | count                     production · last 1h ● live
number                                    updated 1:00:00 PM




                  ▀█    ▀▀█ ▀▀█
                   █    █▀▀  ▀█ k requests
                  ▀▀▀ ▀ ▀▀▀ ▀▀▀




t range  +/- zoom  ←/→ pan  f live  ? help  q quit
"#,
    );
}

#[test]
fn a_distribution_offers_percentiles() {
    let timestamps: Vec<i64> = (0..10).map(|i| NOW - 600 + i * 60).collect();
    let out = series_output(
        "Histogram",
        60,
        timestamps,
        vec![named(
            "svc-1",
            "api",
            (0..10)
                .map(|i| json!({ "count": i % 4 + 1, "sum": 1.0 }))
                .collect(),
        )],
    );
    let mut a = showing("spans rollup histogram(duration) by service", 600, out);
    set_unit(&mut a, "s");
    assert!(a.distribution);
    insta_like(
        &draw(&a, 72, 16),
        r#"
spans rollup histogram(duration) by serv… production · last 10min ● live
Histogram of duration (s) · bars: spans per 1min · p… updated 1:00:00 PM

4┤                    ██████                      ██████
 │                    ██████                      ██████
 │             ██████ ██████               ██████ ██████
2┤             ██████ ██████               ██████ ██████
 │      ██████ ██████ ██████        ██████ ██████ ██████        ██████
 │      ██████ ██████ ██████        ██████ ██████ ██████        ██████
 │█████ ██████ ██████ ██████ ██████ ██████ ██████ ██████ ██████ ██████
0┤█████ ██████ ██████ ██████ ██████ ██████ ██████ ██████ ██████ ██████
 └┬─────────────────────────────────┬─────────────────────────────────┬
12:50 PM                        12:55 PM                         1:00 PM
   service                                             last     total
●  api                                                 2 spans  23 spans
t range  +/- zoom  ←/→ pan  f live  p p50/p99/avg  ? help  q quit
"#,
    );
}

#[test]
fn the_cursor_shows_its_values_in_the_legend() {
    let timestamps: Vec<i64> = (0..10).map(|i| NOW - 600 + i * 60).collect();
    let out = series_output(
        "Gauge",
        60,
        timestamps,
        vec![named("svc-1", "api", (0..10).map(|i| json!(i)).collect())],
    );
    let mut a = showing("metric railway.cpu.usage | avg by service", 600, out);
    set_unit(&mut a, "1");
    a.cursor = Some(NOW - 600 + 3 * 60 + 30);
    insta_like(
        &draw(&a, 72, 16),
        r#"
metric railway.cpu.usage | avg by service production · last 10min ● live
Gauge · ratio · step 1min                             updated 1:00:00 PM

10┤                       │                                    ⣀⡀
  │                       │                           ⣀⣀⠤⠤⠔⠒⠒⠉⠉
  │                       │                  ⣀⣀⡠⠤⠔⠒⠒⠉⠉
 5┤                       │           ⣀⡠⠤⠔⠒⠉⠉
  │                       │  ⣀⣀⡠⠤⠤⠒⠒⠉⠉
  │                 ⢀⣀⡠⠤⠤⠒⠒⠉⠉
  │        ⢀⣀⡠⠤⠔⠒⠒⠉⠉⠁     │
 0┤⣀⡠⠤⠤⠒⠒⠉⠉⠁              │
  └┬─────────────────────────────────┬────────────────────────────────┬
12:50 PM                         12:55 PM                        1:00 PM
   service                                       12:53 PM  min  avg  max
●  api                                           3         0    4.5  9
t range  +/- zoom  ←/→ pan  f live  space hide  s solo  ? help  q quit
"#,
    );
}

#[test]
fn a_distribution_says_what_its_bars_count() {
    // `http rollup histogram(total_duration)`: one series with no labels.
    let timestamps: Vec<i64> = (0..10).map(|i| NOW - 300 + i * 30).collect();
    let out = series_output(
        "Histogram",
        30,
        timestamps,
        vec![SeriesEntry {
            labels: BTreeMap::new(),
            names: BTreeMap::new(),
            values: (0..10)
                .map(|i| json!({ "count": 900 + i, "sum": 1.0 }))
                .collect(),
        }],
    );
    let mut a = showing("http rollup histogram(total_duration)", 300, out);
    set_unit(&mut a, "ms");
    a.result
        .as_mut()
        .unwrap()
        .series
        .as_mut()
        .unwrap()
        .label_order
        .clear();
    let drawn = draw(&a, 100, 16);
    let lines: Vec<&str> = drawn.lines().collect();
    assert!(
        lines[1].starts_with(
            "Histogram of total_duration (ms) · bars: requests per 30s · p for p50, p99 or avg"
        ),
        "{drawn}"
    );
    assert!(drawn.contains("●  all requests"), "{drawn}");
    assert!(drawn.contains("909 requests"), "{drawn}");
}

#[test]
fn v_draws_a_rate_as_stacked_bars() {
    // `http{service=api} rollup count by region | rate`: an UpDownCounter.
    let timestamps: Vec<i64> = (0..10).map(|i| NOW - 600 + i * 60).collect();
    let out = series_output(
        "UpDownCounter",
        60,
        timestamps,
        vec![
            named(
                "us-west2",
                "us-west2",
                (0..10).map(|i| json!(2 + i % 3)).collect(),
            ),
            named(
                "europe-west4",
                "europe-west4",
                (0..10).map(|_| json!(1.5)).collect(),
            ),
        ],
    );
    let mut a = showing("http{service=api} rollup count by region | rate", 600, out);
    set_unit(&mut a, "{requests}/s");
    let drawn = draw(&a, 100, 16);
    assert!(
        drawn
            .lines()
            .last()
            .unwrap()
            .starts_with("v stacked bars  t range"),
        "{drawn}"
    );
    assert!(!drawn.contains('█'), "{drawn}");

    a.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
    let drawn = draw(&a, 100, 16);
    let lines: Vec<&str> = drawn.lines().collect();
    assert!(
        lines[1].starts_with("UpDownCounter · requests/s · stacked bars · step 1min"),
        "{drawn}"
    );
    assert!(drawn.contains('█'), "{drawn}");
    assert!(
        lines.last().unwrap().starts_with("v lines  t range"),
        "{drawn}"
    );
}
