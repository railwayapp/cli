//! Drawing the event-stream explorer: the query and range on top, a strip
//! of how many events each step holds, the events newest first, the selected
//! one's every column beside or under them, and the keys at the bottom.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};
use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, Event, Live, MAX_EVENTS};
use crate::controllers::railql::{
    Counts,
    format::{format_ucum, truncate},
    render,
};
use crate::controllers::railql_tui::bars::StackedBars;
use crate::controllers::railql_tui::ui::{
    Axes, clock_at, nice_ceiling, palette, plot_layout, render_help, render_keys, split_line,
};
use crate::tui_theme::Theme;

/// Columns that carry an event's content: the one that takes the room left,
/// and reads brightest.
const PRIMARY_COLUMNS: &[&str] = &["message", "path", "name", "qname", "peer"];
/// Ids shortened in the table, whole in the detail.
const ID_COLUMNS: &[&str] = &["deployment", "replica", "snapshot"];
const MS_COLUMNS: &[&str] = &[
    "total_duration",
    "upstream_req_duration",
    "duration",
    "l4_latency_ms",
];
const BYTE_COLUMNS: &[&str] = &["byte_count", "tx_bytes", "rx_bytes"];
/// The widest a column other than the primary one gets.
const MAX_COLUMN: usize = 32;
/// How many events, from the newest, the column widths are measured on, so
/// paging down doesn't move the columns about.
const MEASURED: usize = 500;

/// The colour of a level, a status class or a strip's category, as the
/// dashboard colours them; None for one it has no colour for.
fn known_colour(theme: &Theme, name: &str) -> Option<Color> {
    Some(match name.to_ascii_lowercase().as_str() {
        "error" | "err" | "fatal" | "critical" | "crit" | "alert" | "emerg" | "5xx" | "failed" => {
            theme.danger
        }
        "warn" | "warning" | "4xx" => theme.pending,
        "info" | "notice" | "2xx" => theme.series[0],
        "3xx" => theme.accent,
        "ok" => theme.running,
        "debug" | "trace" => theme.dim,
        _ => return None,
    })
}

/// Colours for the strip's categories: their own where they have one, the
/// series palette in order otherwise.
fn strip_colours(theme: &Theme, counts: &Counts) -> Vec<Color> {
    let palette = palette(theme);
    let mut next = 0;
    counts
        .series
        .iter()
        .map(|s| {
            known_colour(theme, &s.name).unwrap_or_else(|| {
                next += 1;
                palette[(next - 1) % palette.len()]
            })
        })
        .collect()
}

/// The colour an event's level gives its bar.
fn level_colour(app: &App, event: &Event) -> Option<Color> {
    let level = event
        .values
        .get(app.level?)?
        .as_str()
        .filter(|l| !l.is_empty())?;
    known_colour(app.theme, level).or(Some(app.theme.series[0]))
}

/// An HTTP status's colour, by its class. Backboard sends it as text.
fn status_colour(theme: &Theme, value: &Value) -> Option<Color> {
    let code = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    Some(match code {
        500.. => theme.danger,
        400.. => theme.pending,
        300.. => theme.series[0],
        1.. => theme.running,
        _ => return None,
    })
}

/// A time in unix milliseconds, local or UTC.
fn clock_ms(utc: bool, ms: i64, format: &str) -> String {
    let Some(t) = chrono::DateTime::from_timestamp_millis(ms) else {
        return String::new();
    };
    if utc {
        t.format(format).to_string()
    } else {
        t.with_timezone(&chrono::Local).format(format).to_string()
    }
}

/// Text that is safe to draw: no colour codes, no tabs, nothing else a
/// terminal would act on.
fn clean(text: &str) -> String {
    console::strip_ansi_codes(text)
        .replace('\t', "  ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// A value as a table cell shows it: its human name when it has one, ids
/// short, durations and sizes in their units, one line.
fn table_cell(app: &App, column: usize, event: &Event) -> String {
    let name = app.columns[column].name.as_str();
    let value = event.values.get(column).unwrap_or(&Value::Null);
    let display = event.display.get(column).and_then(Option::as_ref);
    if name == "timestamp" {
        if let Some(ms) = event.at {
            let (start, end) = app.range();
            let format = if end - start <= 86_400 {
                "%-I:%M:%S%.3f %p"
            } else {
                "%b %-d %-I:%M:%S %p"
            };
            return clock_ms(app.utc, ms, format);
        }
    }
    if display.is_none() {
        if let Some(id) = value.as_str().filter(|_| ID_COLUMNS.contains(&name)) {
            return id.chars().take(8).collect();
        }
        if let Some(v) = value.as_f64() {
            if MS_COLUMNS.contains(&name) {
                return format_ucum(Some(v / 1000.0), "s");
            }
            if BYTE_COLUMNS.contains(&name) {
                return format_ucum(Some(v), "By");
            }
        }
        if value.is_null() || value.as_str() == Some("") {
            return "—".to_string();
        }
    }
    clean(&render::cell(value, display))
}

/// `line` cut into pieces at most `width` wide, wherever they fall, as the
/// dashboard's detail breaks a value.
fn hard_wrap(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            out.push(String::new());
            used = 0;
        }
        out.last_mut().unwrap().push(c);
        used += w;
    }
    out
}

/// A value as the detail shows it, `width` wide: every line, JSON
/// indented, a named id under its name, a time in local time and as written.
fn detail_lines(app: &App, column: usize, event: &Event, width: usize) -> Vec<Line<'static>> {
    let name = app.columns[column].name.as_str();
    let value = event.values.get(column).unwrap_or(&Value::Null);
    let display = event.display.get(column).and_then(Option::as_ref);
    let fg = Style::default().fg(app.theme.fg);
    let dim = Style::default().fg(app.theme.dim);
    let mut texts: Vec<(String, Style)> = Vec::new();
    match value {
        Value::Null => texts.push(("—".to_string(), dim)),
        Value::String(s) if s.is_empty() => texts.push(("—".to_string(), dim)),
        _ if name == "timestamp" && event.at.is_some() => {
            let ms = event.at.unwrap_or_default();
            texts.push((clock_ms(app.utc, ms, "%a %b %-d %Y, %-I:%M:%S%.3f %p"), fg));
            texts.push((format!("{} UTC", render::cell(value, None)), dim));
        }
        Value::String(s) => {
            if let Some(d) = display {
                texts.push((clean(d), fg));
            }
            let style = if display.is_some() { dim } else { fg };
            texts.extend(clean(s).lines().map(|l| (l.to_string(), style)));
        }
        Value::Number(n) => {
            let v = n.as_f64();
            let formatted = if MS_COLUMNS.contains(&name) {
                Some(format_ucum(v.map(|v| v / 1000.0), "s"))
            } else if BYTE_COLUMNS.contains(&name) {
                Some(format_ucum(v, "By"))
            } else {
                display.cloned()
            };
            if let Some(f) = formatted {
                texts.push((f, fg));
                texts.push((n.to_string(), dim));
            } else {
                texts.push((n.to_string(), fg));
            }
        }
        other => {
            let pretty = serde_json::to_string_pretty(other).unwrap_or_default();
            texts.extend(clean(&pretty).lines().map(|l| (l.to_string(), fg)));
        }
    }
    texts
        .into_iter()
        .flat_map(|(text, style)| {
            hard_wrap(&text, width)
                .into_iter()
                .map(move |piece| Line::from(vec![Span::raw("  "), Span::styled(piece, style)]))
        })
        .collect()
}

pub fn render(app: &App, frame: &mut Frame) {
    let area = frame.area();
    if area.width < 40 || area.height < 12 {
        let msg = Paragraph::new("Make the terminal bigger (at least 40×12) to show the events.")
            .style(Style::default().fg(app.theme.pending));
        frame.render_widget(msg, area);
        return;
    }
    let strip_height = match area.height {
        30.. => 6,
        18.. => 5,
        _ => 0,
    };
    let [header, strip, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(strip_height),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(app, frame, header);
    if strip_height > 0 {
        render_strip(app, frame, strip);
    } else {
        app.strip.set(Rect::default());
    }
    let detail = app.detail && app.selected_event().is_some();
    let (table, detail) = match (detail, body.width >= 110) {
        (false, _) => (body, None),
        (true, true) => {
            let side = (body.width * 2 / 5).max(44);
            let [t, d] =
                Layout::horizontal([Constraint::Fill(1), Constraint::Length(side)]).areas(body);
            (t, Some(d))
        }
        (true, false) => {
            let [t, d] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(body.height / 2)])
                    .areas(body);
            (t, Some(d))
        }
    };
    render_table(app, frame, table);
    match detail {
        Some(d) => render_detail(app, frame, d),
        None => app.detail_area.set(Rect::default()),
    }
    render_keys(app.theme, frame, footer, &key_hints(app));
    if app.show_help {
        render_help(app.theme, frame, area, HELP);
    }
}

fn range_text(app: &App) -> String {
    let (start, end) = app.range();
    let format = crate::util::tui::time_format(end - start);
    match app.end {
        None => format!("since {}", clock_at(app.utc, start, format)),
        Some(end) => format!(
            "{} → {}",
            clock_at(app.utc, start, format),
            clock_at(app.utc, end, format)
        ),
    }
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let theme = app.theme;
    let dim = Style::default().fg(theme.dim);
    let query = app.query.split_whitespace().collect::<Vec<_>>().join(" ");
    let left = vec![Span::styled(
        query,
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    )];
    let mut right = vec![Span::styled(
        format!("{} · {}", app.environment, range_text(app)),
        dim,
    )];
    let live = match &app.live {
        Live::Off => None,
        Live::Connecting => Some((" ○ live", theme.pending)),
        Live::On => Some((" ● live", theme.running)),
        Live::Paused => Some((" ‖ paused", theme.dim)),
        Live::Failed(_) => Some((" ● stopped", theme.danger)),
    };
    if let Some((text, colour)) = live {
        right.push(Span::styled(text, Style::default().fg(colour)));
    }
    let first = split_line(left, right, area.width);

    let loaded = app.events.len();
    let mut left = vec![Span::styled(
        match &app.counts {
            Some(c) => format!(
                "{} in range · {loaded} loaded",
                format_ucum(Some(c.total()), "{events}")
            ),
            None => format!("{} loaded", format_ucum(Some(loaded as f64), "{events}")),
        },
        dim,
    )];
    if let Some(counts) = app.counts.as_ref().filter(|c| c.series.len() > 1) {
        for (s, colour) in counts.series.iter().zip(strip_colours(theme, counts)) {
            let total: f64 = s.counts.iter().sum();
            left.push(Span::styled("  ■ ", Style::default().fg(colour)));
            left.push(Span::styled(
                format!("{} {}", s.name, format_ucum(Some(total), "{count}")),
                dim,
            ));
        }
    }
    if let Some(w) = app.warnings.first() {
        left.push(Span::styled(
            format!("  {}", w.message),
            Style::default().fg(theme.pending),
        ));
    }
    let half = usize::from(area.width / 2);
    let status = if let Some(error) = &app.error {
        Span::styled(truncate(error, half), Style::default().fg(theme.danger))
    } else if let Live::Failed(message) = &app.live {
        let retry = " · f to retry";
        Span::styled(
            format!(
                "{}{retry}",
                truncate(message, half.saturating_sub(retry.width()))
            ),
            Style::default().fg(theme.danger),
        )
    } else if app.reloading {
        Span::styled("loading…", Style::default().fg(theme.pending))
    } else if let Some(notice) = &app.notice {
        Span::styled(truncate(notice, half), Style::default().fg(theme.accent))
    } else {
        Span::raw("")
    };
    let second = split_line(left, vec![status], area.width);
    frame.render_widget(Paragraph::new(vec![first, second]), area);
}

/// Each category's count at each column of a strip `width` wide. A step
/// covers the columns of its time; where steps are narrower than a column
/// (the range has grown since they were counted), a column adds them up.
fn strip_columns(
    counts: &Counts,
    colours: &[Color],
    (start, end): (i64, i64),
    width: u16,
) -> Vec<Vec<(f64, Color)>> {
    let span = (end - start).max(1);
    let width_i = i64::from(width);
    let column = |t: i64| ((t - start) * width_i).div_euclid(span);
    let mut columns = vec![vec![0.0f64; counts.series.len()]; usize::from(width)];
    for (b, &ts) in counts.timestamps.iter().enumerate() {
        let from = column(ts);
        let mut to = column(ts + counts.step_seconds).max(from + 1);
        // Wide bars get a gap between them.
        if to - from >= 3 {
            to -= 1;
        }
        for x in from.max(0)..to.min(width_i) {
            for (j, s) in counts.series.iter().enumerate() {
                columns[x as usize][j] += s.counts.get(b).copied().unwrap_or(0.0);
            }
        }
    }
    columns
        .into_iter()
        .map(|stack| stack.into_iter().zip(colours.iter().copied()).collect())
        .collect()
}

fn render_strip(app: &App, frame: &mut Frame, area: Rect) {
    let theme = app.theme;
    let unit = "{count}";
    let Some(counts) = &app.counts else {
        let (plot, _) = plot_layout(area, 0.0, 1.0, unit);
        app.strip.set(plot);
        let text = match &app.counts_error {
            Some(e) => format!("Couldn't count the events: {e}"),
            None => "Counting the events…".to_string(),
        };
        let y = area.y + area.height.saturating_sub(2) / 2;
        frame.render_widget(
            Paragraph::new(truncate(&text, usize::from(area.width)))
                .alignment(Alignment::Center)
                .style(Style::default().fg(theme.dim)),
            Rect {
                y,
                height: 1,
                ..area
            },
        );
        return;
    };
    let colours = strip_colours(theme, counts);
    let range = app.range();
    let top = |columns: &[Vec<(f64, Color)>]| {
        let max = columns
            .iter()
            .map(|c| c.iter().map(|(v, _)| v.max(0.0)).sum::<f64>())
            .fold(0.0, f64::max);
        nice_ceiling(max, unit)
    };
    // The plot's width depends on the labels, which depend on the top, which
    // depends on the width: settle it in a pass or two.
    let mut columns = strip_columns(counts, &colours, range, area.width.saturating_sub(6).max(1));
    let mut max = top(&columns);
    let (mut plot, mut labels) = plot_layout(area, 0.0, max, unit);
    for _ in 0..2 {
        if usize::from(plot.width) == columns.len() {
            break;
        }
        columns = strip_columns(counts, &colours, range, plot.width);
        max = top(&columns);
        (plot, labels) = plot_layout(area, 0.0, max, unit);
    }
    Axes {
        theme,
        utc: app.utc,
        range,
    }
    .draw(frame.buffer_mut(), area, plot, &labels);
    frame.render_widget(
        StackedBars {
            columns: &columns,
            max,
        },
        plot,
    );
    app.strip.set(plot);
}

/// Widths for columns two spaces apart in `width`, from their headers'
/// widths and their widest cells'. Each is as wide as both, up to
/// `MAX_COLUMN`, and `fill` (the message, often longer than any screen)
/// gets the rest. When that leaves `fill` less than a third of the line, the
/// others give way: headers wider than their values first, then the widest
/// columns, and `keep` (the timestamp) last.
pub(super) fn fit(
    headers: &[usize],
    cells: &[usize],
    fill: usize,
    keep: Option<usize>,
    width: usize,
) -> Vec<usize> {
    if headers.is_empty() {
        return Vec::new();
    }
    let mut widths: Vec<usize> = headers
        .iter()
        .zip(cells)
        .enumerate()
        .map(|(i, (&h, &c))| {
            let w = h.max(c);
            if i == fill { w } else { w.min(MAX_COLUMN) }
        })
        .collect();
    let gaps = 2 * widths.len().saturating_sub(1);
    let used = |widths: &[usize]| -> usize {
        let others: usize = widths
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != fill)
            .map(|(_, w)| w)
            .sum();
        others + gaps
    };
    let want = widths[fill].min((width / 3).max(20));
    let mut over = (used(&widths) + want).saturating_sub(width);
    let others: Vec<usize> = (0..widths.len())
        .filter(|&i| i != fill && Some(i) != keep)
        .collect();
    // A header cut short reads better than a value cut short.
    let mut order = others.clone();
    order.sort_by_key(|&i| std::cmp::Reverse(widths[i].saturating_sub(cells[i])));
    for &i in &order {
        let cut = over.min(widths[i].saturating_sub(cells[i].max(6)));
        widths[i] -= cut;
        over -= cut;
    }
    for (columns, floor) in [
        (others.clone(), 12),
        (others, 6),
        (keep.into_iter().collect(), 6),
    ] {
        let mut order = columns;
        order.sort_by_key(|&i| std::cmp::Reverse(widths[i]));
        for i in order {
            let cut = over.min(widths[i].saturating_sub(floor));
            widths[i] -= cut;
            over -= cut;
        }
    }
    widths[fill] = width.saturating_sub(used(&widths));
    widths
}

/// `text` cut or padded to `width`, on the right for numbers.
fn pad(text: &str, width: usize, right: bool) -> String {
    let text = truncate(text, width);
    let fill = " ".repeat(width.saturating_sub(text.width()));
    if right {
        format!("{fill}{text}")
    } else {
        format!("{text}{fill}")
    }
}

fn render_table(app: &App, frame: &mut Frame, area: Rect) {
    let theme = app.theme;
    let dim = Style::default().fg(theme.dim);
    if app.events.is_empty() {
        app.table.set(Rect::default());
        let text = if app.reloading {
            "Running the query…"
        } else if app.following() {
            "No events in this range yet. New ones show up here as they arrive."
        } else {
            "No events in this range."
        };
        let y = area.y + area.height / 2;
        frame.render_widget(
            Paragraph::new(text).alignment(Alignment::Center).style(dim),
            Rect {
                y,
                height: 1,
                ..area
            },
        );
        return;
    }

    let rows = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    app.table.set(rows);
    let visible = usize::from(rows.height).max(1);
    let len = app.events.len();
    let selected = app.selected.min(len - 1);
    let mut offset = app.offset.get();
    if selected < offset {
        offset = selected;
    }
    if selected >= offset + visible {
        offset = selected + 1 - visible;
    }
    // At the last event, the line under it shows too.
    if selected + 1 == len {
        offset = offset.max((len + 1).saturating_sub(visible));
    }
    offset = offset.min((len + 1).saturating_sub(visible));
    app.offset.set(offset);

    let bar = app.level.is_some();
    let inner = Rect {
        x: area.x + if bar { 2 } else { 0 },
        width: area.width.saturating_sub(if bar { 2 } else { 0 }),
        ..area
    };
    let shown = &app.shown;
    let headers: Vec<&str> = shown
        .iter()
        .map(|&i| app.columns[i].name.as_str())
        .collect();
    let on_screen = offset..(offset + visible).min(len);
    let mut cells = vec![0; shown.len()];
    for event in app
        .events
        .iter()
        .take(MEASURED)
        .chain(&app.events[on_screen])
    {
        for (w, &i) in cells.iter_mut().zip(shown) {
            *w = (*w).max(table_cell(app, i, event).width());
        }
    }
    let fill = headers
        .iter()
        .position(|h| PRIMARY_COLUMNS.contains(h))
        .unwrap_or(headers.len().saturating_sub(1));
    let keep = headers.iter().position(|h| *h == "timestamp");
    let header_widths: Vec<usize> = headers.iter().map(|h| h.width()).collect();
    let widths = fit(&header_widths, &cells, fill, keep, usize::from(inner.width));
    let right: Vec<bool> = shown
        .iter()
        .map(|&i| app.columns[i].kind == "number")
        .collect();

    let line = |cells: Vec<Span<'static>>| {
        let mut spans = Vec::new();
        for (n, cell) in cells.into_iter().enumerate() {
            if n > 0 {
                spans.push(Span::raw("  "));
            }
            spans.push(cell);
        }
        Line::from(spans)
    };
    let header = line(
        headers
            .iter()
            .zip(&widths)
            .zip(&right)
            .map(|((h, w), r)| Span::styled(pad(h, *w, *r), dim))
            .collect(),
    );
    let buf = frame.buffer_mut();
    buf.set_line(inner.x, area.y, &header, inner.width);

    for (n, index) in (offset..offset + visible).enumerate() {
        let y = rows.y + n as u16;
        if index >= len {
            if index == len {
                buf.set_line(inner.x, y, &bookend(app), inner.width);
            }
            break;
        }
        let event = &app.events[index];
        let is_selected = index == selected;
        let level = event
            .values
            .get(app.level.unwrap_or(usize::MAX))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let loud = known_colour(theme, &level).filter(|_| {
            matches!(
                level.as_str(),
                "error"
                    | "err"
                    | "fatal"
                    | "critical"
                    | "crit"
                    | "alert"
                    | "emerg"
                    | "warn"
                    | "warning"
            )
        });
        let cells: Vec<Span> = shown
            .iter()
            .zip(&widths)
            .zip(&right)
            .map(|((&i, &w), &r)| {
                let name = app.columns[i].name.as_str();
                let text = pad(&table_cell(app, i, event), w, r);
                let primary = PRIMARY_COLUMNS.contains(&name);
                let colour = match name {
                    "http_status" => event.values.get(i).and_then(|v| status_colour(theme, v)),
                    _ if primary => Some(loud.unwrap_or(theme.fg)),
                    _ if is_selected => Some(theme.fg),
                    _ => Some(theme.dim),
                };
                Span::styled(text, Style::default().fg(colour.unwrap_or(theme.dim)))
            })
            .collect();
        let row_style = if is_selected {
            Style::default().bg(theme.selection)
        } else {
            Style::default()
        };
        buf.set_style(
            Rect {
                y,
                height: 1,
                ..area
            },
            row_style,
        );
        if bar {
            if let Some(colour) = level_colour(app, event) {
                buf.set_string(area.x, y, "▌", Style::default().fg(colour));
            }
        }
        buf.set_line(inner.x, y, &line(cells), inner.width);
    }
}

/// The line under the last event: how to load older ones, or why there are
/// none.
fn bookend(app: &App) -> Line<'static> {
    let theme = app.theme;
    let dim = Style::default().fg(theme.dim);
    if app.loading_older {
        return Line::styled("loading older events…", Style::default().fg(theme.pending));
    }
    if app.older.is_some() {
        return Line::from(vec![
            Span::styled(
                "n",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" load older events", dim),
        ]);
    }
    if app.dropped {
        return Line::styled(
            format!(
                "kept the newest {}; r reads the range again",
                format_ucum(Some(MAX_EVENTS as f64), "{events}")
            ),
            dim,
        );
    }
    let (start, end) = app.range();
    let format = crate::util::tui::time_format(end - start);
    Line::styled(
        format!("oldest in range · {}", clock_at(app.utc, start, format)),
        dim,
    )
}

fn render_detail(app: &App, frame: &mut Frame, area: Rect) {
    let Some(event) = app.selected_event() else {
        return;
    };
    let theme = app.theme;
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent_dim))
        .title(Span::styled(" Event ", Style::default().fg(theme.fg)))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    let width = usize::from(inner.width).saturating_sub(2);
    let mut lines: Vec<Line> = Vec::new();
    for (i, column) in app.columns.iter().enumerate() {
        lines.push(Line::styled(
            column.name.clone(),
            Style::default().fg(theme.dim).add_modifier(Modifier::BOLD),
        ));
        lines.extend(detail_lines(app, i, event, width));
    }
    let max = lines.len().saturating_sub(usize::from(inner.height));
    let max = u16::try_from(max).unwrap_or(u16::MAX);
    app.detail_max.set(max);
    if max > 0 {
        block = block.title_bottom(
            Line::styled(" J/K scroll ", Style::default().fg(theme.dim)).right_aligned(),
        );
    }
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(lines).scroll((app.detail_scroll.min(max), 0)),
        inner,
    );
    app.detail_area.set(area);
}

fn key_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut hints = Vec::new();
    if !app.events.is_empty() {
        hints.push(("j/k", "select"));
        hints.push(("enter", if app.detail { "close" } else { "detail" }));
    }
    if app.older.is_some() {
        hints.push(("n", "older"));
    }
    match app.live {
        Live::Off => {}
        Live::Connecting | Live::On => hints.push(("f", "pause")),
        Live::Paused => hints.push(("f", "resume")),
        Live::Failed(_) => hints.push(("f", "retry")),
    }
    hints.push(("t", "range"));
    if !app.events.is_empty() {
        hints.push(("y", "copy"));
    }
    hints
}

const HELP: &[(&str, &str)] = &[
    (
        "j / k or scroll",
        "select an event; past the last, load older ones",
    ),
    ("pgup / pgdn", "a page up or down"),
    ("g / G", "the newest or the oldest loaded"),
    ("enter or click", "open or close the event's detail"),
    ("J / K", "scroll the detail"),
    ("n", "load older events"),
    ("f", "pause or resume the live tail"),
    ("t", "next range, up to now: 15m, 1h, 6h, 1d, 7d, 30d"),
    ("r", "run the query again"),
    ("y", "copy the event as JSON"),
    ("esc", "close the detail, then quit"),
    ("q", "quit"),
];
