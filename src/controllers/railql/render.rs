//! Human output for RailQL results: tables with sparklines for series, a
//! table for event streams, and a number for a scalar. On a terminal the
//! tables fit its width and get a header line and colour; piped, they are
//! plain and complete.

use chrono::{DateTime, Local};
use colored::Colorize;
use serde_json::Value;

use super::{
    Column, QueryOutput, ResultType, RowsOutput, SeriesOutput, ValidateOutput,
    format::{Align, Table, display_unit, format_seconds, format_ucum, line, sparkline},
    tail::TailPage,
};
use crate::gql::queries::railql_schema::RailqlSchemaRailqlSchema;

/// How the output will be shown.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    /// Stdout is a terminal: colour, sparklines, a header line.
    pub tty: bool,
    /// Terminal width to fit tables into, when known.
    pub width: Option<usize>,
}

impl Style {
    #[cfg(test)]
    pub const PLAIN: Style = Style {
        tty: false,
        width: None,
    };
}

const SPARKLINE_WIDTH: usize = 24;

/// A result rendered for people: the text for stdout, and notes (paging,
/// what to try next) for stderr.
#[derive(Debug, Default)]
pub struct Rendered {
    pub stdout: String,
    pub notes: Vec<String>,
}

fn local(iso: &str) -> String {
    DateTime::parse_from_rfc3339(iso)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| iso.to_string())
}

fn header_style(style: Style) -> impl Fn(&str) -> String {
    move |s: &str| {
        if style.tty {
            s.dimmed().to_string()
        } else {
            s.to_string()
        }
    }
}

pub fn query(out: &QueryOutput, style: Style) -> Rendered {
    match out.result_type {
        ResultType::Scalar => Rendered {
            stdout: out
                .scalar
                .as_ref()
                .map(|s| format_ucum(Some(s.value), &s.unit))
                .unwrap_or_default(),
            notes: Vec::new(),
        },
        ResultType::Series => match &out.series {
            Some(series) => self::series(out, series, style),
            None => Rendered::default(),
        },
        ResultType::Rows => match &out.rows {
            Some(rows) => self::rows(out, rows, style),
            None => Rendered::default(),
        },
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// A histogram cell's event count, whatever its bucket encoding.
fn dist_count(v: &Value) -> Option<f64> {
    v.get("count").and_then(Value::as_f64)
}

fn series(out: &QueryOutput, s: &SeriesOutput, style: Style) -> Rendered {
    let mut notes = Vec::new();
    let histogram = s.kind == "Histogram";
    let single = s.timestamps.len() == 1;
    let mut lines = Vec::new();

    if style.tty {
        let step = if single {
            "over the range".to_string()
        } else {
            format!("step {}", format_seconds(s.step_seconds))
        };
        let window = s
            .window_seconds
            .map(|w| format!(" · window {}", format_seconds(w)))
            .unwrap_or_default();
        let range = out
            .range
            .as_ref()
            .map(|r| format!(" · {} → {}", local(&r.start), local(&r.end)))
            .unwrap_or_default();
        let unit = display_unit(&s.unit);
        let unit = if unit.is_empty() {
            String::new()
        } else {
            format!(" · {unit}")
        };
        lines.push(
            format!("{}{unit} · {step}{window}{range}", s.kind)
                .dimmed()
                .to_string(),
        );
    }

    if s.series.is_empty() {
        lines.push("(no data in range)".to_string());
        return Rendered {
            stdout: lines.join("\n"),
            notes,
        };
    }

    let mut headers: Vec<String> = s.label_order.clone();
    let mut align = vec![Align::Left; headers.len()];
    let value_columns: Vec<&str> = if histogram {
        vec!["count"]
    } else if single {
        vec!["value"]
    } else {
        vec!["last", "min", "avg", "max"]
    };
    if style.tty && !single {
        headers.push(String::new());
        align.push(Align::Left);
    }
    for c in &value_columns {
        headers.push(c.to_string());
        align.push(Align::Right);
    }
    let mut table = Table::new(headers, align);

    let mut entries: Vec<_> = s.series.iter().collect();
    if single && !histogram {
        // One value per series is a ranking: biggest first.
        entries.sort_by(|a, b| {
            let v = |e: &&super::SeriesEntry| e.values.first().and_then(as_f64);
            v(b).partial_cmp(&v(a)).unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    for entry in entries {
        let mut row: Vec<String> = s
            .label_order
            .iter()
            .map(|k| {
                entry
                    .names
                    .get(k)
                    .or_else(|| entry.labels.get(k))
                    .map(|v| clean(v).replace('\n', " ⏎ "))
                    .unwrap_or_default()
            })
            .collect();
        let points: Vec<Option<f64>> = entry
            .values
            .iter()
            .map(|v| if histogram { dist_count(v) } else { as_f64(v) })
            .collect();
        if style.tty && !single {
            row.push(sparkline(&points, SPARKLINE_WIDTH));
        }
        let present: Vec<f64> = points.iter().flatten().copied().collect();
        if histogram {
            let total: f64 = present.iter().sum();
            row.push(format_ucum(Some(total), "{count}"));
        } else if single {
            row.push(format_ucum(present.first().copied(), &s.unit));
        } else {
            let last = points.iter().rev().flatten().next().copied();
            let min = present.iter().copied().reduce(f64::min);
            let max = present.iter().copied().reduce(f64::max);
            let avg =
                (!present.is_empty()).then(|| present.iter().sum::<f64>() / present.len() as f64);
            for v in [last, min, avg, max] {
                row.push(format_ucum(v, &s.unit));
            }
        }
        table.rows.push(row);
    }

    let width = if style.tty { style.width } else { None };
    lines.push(table.render(width, header_style(style), |_, _, s| s));

    if histogram {
        notes.push(
            "These are distributions. Add `| p50`, `| p99` or `| avg` to the query for a number per step."
                .to_string(),
        );
    }
    Rendered {
        stdout: lines.join("\n"),
        notes,
    }
}

/// Text a terminal draws as it is: no colour codes, tabs as two spaces and
/// no control characters but newlines, so a table's columns stay put.
pub fn clean(text: &str) -> String {
    console::strip_ansi_codes(text)
        .replace('\t', "  ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// A row value as text: its human name when it has one, JSON compactly.
pub fn cell(value: &Value, display: Option<&String>) -> String {
    if let Some(name) = display {
        return clean(name);
    }
    let text = match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    };
    // One row per line, whatever the message holds.
    clean(&text).replace('\n', " ⏎ ")
}

fn level_colour(level: &str, padded: String) -> String {
    match level {
        "error" | "fatal" | "critical" => padded.red().to_string(),
        "warn" | "warning" => padded.yellow().to_string(),
        "debug" | "trace" => padded.dimmed().to_string(),
        _ => padded,
    }
}

fn rows(out: &QueryOutput, r: &RowsOutput, style: Style) -> Rendered {
    let mut notes = Vec::new();
    let mut lines = Vec::new();
    if style.tty {
        let range = out
            .range
            .as_ref()
            .map(|r| format!(" · {} → {}", local(&r.start), local(&r.end)))
            .unwrap_or_default();
        let n = r.rows.len();
        lines.push(
            format!(
                "{n} event{}, newest first{range}",
                if n == 1 { "" } else { "s" }
            )
            .dimmed()
            .to_string(),
        );
    }
    if r.rows.is_empty() {
        lines.push("(no events in range)".to_string());
    } else {
        let mut table = Table::new(
            r.columns.iter().map(|c| c.name.clone()).collect(),
            r.columns
                .iter()
                .map(|c| {
                    if c.kind == "number" {
                        Align::Right
                    } else {
                        Align::Left
                    }
                })
                .collect(),
        );
        for (values, display) in r.rows.iter().zip(&r.display) {
            table.rows.push(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| cell(v, display.get(i).and_then(Option::as_ref)))
                    .collect(),
            );
        }
        table.keep = r
            .columns
            .iter()
            .position(|c| c.name == "timestamp")
            .into_iter()
            .collect();
        let level = r.columns.iter().position(|c| c.name == "level");
        let width = if style.tty { style.width } else { None };
        lines.push(table.render(width, header_style(style), |i, raw, padded| {
            if style.tty && Some(i) == level {
                level_colour(raw, padded)
            } else {
                padded
            }
        }));
    }

    if r.has_more.older {
        if let (Some(cursor), Some(range)) = (&r.older_cursor, &out.range) {
            notes.push(format!(
                "Older events: add `--before {cursor} --since {}`",
                range.start
            ));
        }
    }
    Rendered {
        stdout: lines.join("\n"),
        notes,
    }
}

pub fn validate(v: &ValidateOutput) -> String {
    if !v.valid {
        return "invalid".to_string();
    }
    let what = match v.result_type {
        Some(ResultType::Series) => {
            let mut parts = vec!["series".to_string()];
            parts.extend(v.kind.clone());
            if let Some(unit) = v
                .unit
                .as_deref()
                .map(display_unit)
                .filter(|u| !u.is_empty())
            {
                parts.push(unit);
            }
            if let Some(keys) = v.keys.as_ref().filter(|k| !k.is_empty()) {
                parts.push(format!("by {}", keys.join(", ")));
            }
            if let Some(w) = v.window_seconds {
                parts.push(format!("over {}", format_seconds(w)));
            }
            parts.join(" · ")
        }
        Some(ResultType::Rows) => {
            let mut s = match &v.source {
                Some(source) => format!("event stream of {source}"),
                None => "event stream".to_string(),
            };
            if let Some(cols) = v.columns.as_ref().filter(|c| !c.is_empty()) {
                s.push_str(&format!(
                    " · columns: {}",
                    cols.iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            s
        }
        Some(ResultType::Scalar) => match v.unit.as_deref().map(display_unit) {
            Some(unit) if !unit.is_empty() => format!("number · {unit}"),
            _ => "number".to_string(),
        },
        None => "valid".to_string(),
    };
    let mut out = format!("{} {what}", "✓".green());
    if let Some(canonical) = &v.canonical {
        out.push_str(&format!("\n  {} {canonical}", "canonical:".dimmed()));
    }
    out
}

pub fn schema(s: &RailqlSchemaRailqlSchema, style: Style) -> String {
    let width = if style.tty { style.width } else { None };
    let title = |t: &str| {
        if style.tty {
            t.bold().to_string()
        } else {
            t.to_string()
        }
    };

    let mut metrics = Table::new(
        vec!["name".into(), "kind".into(), "unit".into(), "labels".into()],
        vec![Align::Left; 4],
    );
    for m in &s.metrics {
        let labels: Vec<&str> = m
            .resource_labels
            .iter()
            .chain(&m.point_labels)
            .map(String::as_str)
            .collect();
        metrics.rows.push(vec![
            m.name.clone(),
            super::enum_name(&m.kind),
            m.unit.clone(),
            labels.join(" "),
        ]);
    }

    // Event sources carry long label lists, so each is a block whose lists
    // wrap, rather than a table row cut to fit.
    let wrap = |label: &str, text: &str| {
        let initial = format!("  {label:<7} ");
        match width {
            Some(w) if w > initial.len() + 20 => textwrap::fill(
                text,
                textwrap::Options::new(w)
                    .initial_indent(&initial)
                    .subsequent_indent(&" ".repeat(initial.len())),
            ),
            _ => format!("{initial}{text}"),
        }
    };
    let mut events = Vec::new();
    for e in &s.events {
        let mut block = vec![format!(
            "{} {}",
            title(&e.source),
            format!("· kept {}d · {}", e.retention_days, e.description)
        )];
        let labels: Vec<&str> = e.labels.iter().map(|l| l.name.as_str()).collect();
        block.push(wrap("labels", &labels.join(" ")));
        let fields: Vec<String> = e
            .fields
            .iter()
            .filter(|f| super::enum_name(&f.type_) == "NUMBER")
            .map(|f| {
                if f.unit.is_empty() || f.unit == "1" {
                    f.name.clone()
                } else {
                    format!("{} ({})", f.name, f.unit)
                }
            })
            .collect();
        if !fields.is_empty() {
            block.push(wrap("fields", &fields.join(" ")));
        }
        events.push(block.join("\n"));
    }

    [
        title("Metrics"),
        metrics.render(width, header_style(style), |_, _, s| s),
        String::new(),
        title("Event sources"),
        events.join("\n\n"),
    ]
    .join("\n")
}

/// An event stream printed as it arrives (`--follow`): oldest first, under one
/// header, in the columns its first rows set. A later value wider than its
/// column is cut on a terminal and runs over when piped.
pub struct Tail {
    style: Style,
    started: bool,
    layout: Option<Layout>,
}

struct Layout {
    widths: Vec<usize>,
    align: Vec<Align>,
    level: Option<usize>,
}

impl Tail {
    pub fn new(style: Style) -> Self {
        Self {
            style,
            started: false,
            layout: None,
        }
    }

    /// The lines for a page, or None when it has nothing to show.
    pub fn page(&mut self, page: &TailPage) -> Option<String> {
        let style = self.style;
        let mut lines = Vec::new();
        if !self.started && style.tty {
            lines.push(
                format!(
                    "Following since {}, oldest first · Ctrl+C to stop",
                    local(&page.range_start)
                )
                .dimmed()
                .to_string(),
            );
        }
        self.started = true;

        if !page.rows.is_empty() {
            let cells: Vec<Vec<String>> = page
                .rows
                .iter()
                .zip(&page.display)
                .map(|(values, display)| {
                    values
                        .iter()
                        .enumerate()
                        .map(|(i, v)| cell(v, display.get(i).and_then(Option::as_ref)))
                        .collect()
                })
                .collect();
            let layout = self.layout.get_or_insert_with(|| {
                let layout = Layout::new(&page.columns, &cells, style);
                let headers: Vec<String> = page.columns.iter().map(|c| c.name.clone()).collect();
                lines.push(line(
                    &layout.widths,
                    &layout.align,
                    &headers,
                    style.tty,
                    |_, _, padded| header_style(style)(&padded),
                ));
                layout
            });
            for row in &cells {
                lines.push(line(
                    &layout.widths,
                    &layout.align,
                    row,
                    style.tty,
                    |i, raw, padded| {
                        if style.tty && Some(i) == layout.level {
                            level_colour(raw, padded)
                        } else {
                            padded
                        }
                    },
                ));
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

impl Layout {
    /// Widths from the first rows. On a terminal they fit its width the way
    /// a result's table does, and the last column (the message) then takes
    /// the rest of the line rather than what the first rows needed.
    fn new(columns: &[Column], cells: &[Vec<String>], style: Style) -> Self {
        let align: Vec<Align> = columns
            .iter()
            .map(|c| {
                if c.kind == "number" {
                    Align::Right
                } else {
                    Align::Left
                }
            })
            .collect();
        let mut table = Table::new(columns.iter().map(|c| c.name.clone()).collect(), align);
        table.rows = cells.to_vec();
        table.keep = columns
            .iter()
            .position(|c| c.name == "timestamp")
            .into_iter()
            .collect();
        let max_width = if style.tty { style.width } else { None };
        let mut widths = table.widths(max_width);
        if let (Some(max_width), Some(last)) = (max_width, widths.len().checked_sub(1)) {
            let used = widths[..last].iter().sum::<usize>() + 2 * last;
            widths[last] = widths[last].max(max_width.saturating_sub(used));
        }
        Self {
            widths,
            align: table.align,
            level: columns.iter().position(|c| c.name == "level"),
        }
    }
}
