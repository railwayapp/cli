//! Drawing the series explorer: the query and range on top, the chart, its
//! legend, and the keys at the bottom.

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, Padding, Paragraph, Row, Table, TableState,
        canvas::{Canvas, Line as CanvasLine, Points},
    },
};
use unicode_width::UnicodeWidthStr;

use super::app::{App, ChartKind};
use super::bars::StackedBars;
use crate::controllers::railql::{
    SeriesEntry, SeriesOutput,
    format::{display_unit, format_seconds, format_ucum, split_rate, truncate},
};
use crate::tui_theme::Theme;

/// Colours for series past the theme's own, so a dozen series stay apart.
pub fn palette(theme: &Theme) -> Vec<Color> {
    let extra: &[Color] = match theme.slug {
        "terminal" => &[
            Color::Cyan,
            Color::Green,
            Color::LightBlue,
            Color::LightYellow,
            Color::LightMagenta,
            Color::LightRed,
            Color::LightCyan,
            Color::LightGreen,
        ],
        // Greys: more of them would not tell series apart.
        "mono" => &[],
        _ => &[
            Color::Rgb(0x5e, 0xd3, 0xc6),
            Color::Rgb(0x8b, 0xd4, 0x6a),
            Color::Rgb(0xf2, 0x98, 0x5a),
            Color::Rgb(0xf2, 0x8c, 0xc4),
            Color::Rgb(0x7f, 0xc8, 0xf8),
            Color::Rgb(0xc8, 0xe0, 0x6a),
            Color::Rgb(0xa6, 0xa6, 0xf2),
            Color::Rgb(0xd4, 0xb4, 0x8c),
        ],
    };
    theme.series.iter().chain(extra).copied().collect()
}

/// A series' colour: the one it got when it first came, whatever its place
/// in this run's result.
fn colour(app: &App, entry: &SeriesEntry) -> Color {
    let palette = palette(app.theme);
    palette[app.colour_index(entry) % palette.len()]
}

/// What a query's events are called, for counts of them: `requests` for
/// `http`, `spans` for `spans`, and so on.
fn noun(query: &str) -> &'static str {
    let source = query
        .trim_start()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default();
    match source {
        "http" => "requests",
        "spans" => "spans",
        "traces" => "traces",
        "logs" | "build_logs" => "logs",
        "dns" => "queries",
        "flows" => "flows",
        "metric" => "observations",
        _ => "events",
    }
}

/// The field a query's `histogram(…)` reads, if it names one.
fn histogram_field(query: &str) -> Option<&str> {
    let (_, rest) = query.split_once("histogram(")?;
    let (field, _) = rest.split_once(')')?;
    let field = field.trim();
    (!field.is_empty()).then_some(field)
}

/// A time on the screen: local, or UTC where the app says so (tests).
fn clock(app: &App, ts: i64, format: &str) -> String {
    clock_at(app.utc, ts, format)
}

/// A time in local time, or in UTC with `utc`.
pub(super) fn clock_at(utc: bool, ts: i64, format: &str) -> String {
    if utc {
        chrono::DateTime::from_timestamp(ts, 0)
            .map(|t| t.format(format).to_string())
            .unwrap_or_default()
    } else {
        crate::util::tui::local_time(ts, format)
    }
}

/// A series' name in the legend and the ranking: its labels, by their human
/// names where they have one.
fn label_cells(s: &SeriesOutput, entry: &SeriesEntry) -> Vec<String> {
    s.label_order
        .iter()
        .map(|k| {
            entry
                .names
                .get(k)
                .or_else(|| entry.labels.get(k))
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// The unit of what is drawn: a distribution draws how many events each
/// step holds.
fn unit_of(app: &App) -> String {
    match app.series() {
        Some(s) if s.kind == "Histogram" => format!("{{{}}}", noun(&app.query)),
        Some(s) => s.unit.clone(),
        None => app
            .result
            .as_ref()
            .and_then(|r| r.scalar.as_ref())
            .map(|s| s.unit.clone())
            .unwrap_or_default(),
    }
}

pub fn render(app: &App, frame: &mut Frame) {
    let area = frame.area();
    if area.width < 40 || area.height < 12 {
        let msg = Paragraph::new("Make the terminal bigger (at least 40×12) to draw the chart.")
            .style(Style::default().fg(app.theme.pending));
        frame.render_widget(msg, area);
        return;
    }

    let chart = app.chart();
    let legend_rows = match (chart, app.series()) {
        // A third of the screen at most, and never so much the chart has no room.
        (ChartKind::Line | ChartKind::Bars | ChartKind::Ranking, Some(s)) => {
            (s.series.len() as u16 + 1)
                .min(area.height / 3)
                .min(area.height - 9)
        }
        _ => 0,
    };
    let [header, body, legend, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(legend_rows),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(app, frame, header);
    match chart {
        ChartKind::Line => render_lines(app, frame, body),
        ChartKind::Bars => render_bars(app, frame, body),
        ChartKind::Ranking => render_ranking(app, frame, body),
        ChartKind::Number => render_number(app, frame, body),
        ChartKind::Empty => render_empty(app, frame, body),
    }
    if legend_rows > 0 {
        render_legend(app, frame, legend);
    }
    render_keys(app.theme, frame, footer, &key_hints(app));
    if app.show_help {
        render_help(app.theme, frame, area, HELP);
    }
}

fn range_text(app: &App) -> String {
    let (start, end) = app.view.bounds(app.now);
    if app.view.following() {
        return format!("last {}", format_seconds(app.view.span));
    }
    let format = crate::util::tui::time_format(app.view.span);
    format!(
        "{} → {}",
        clock(app, start, format),
        clock(app, end, format)
    )
}

/// Text on the left, more on the right, on one line of `width`.
pub(super) fn split_line<'a>(left: Vec<Span<'a>>, right: Vec<Span<'a>>, width: u16) -> Line<'a> {
    let right_width: usize = right.iter().map(|s| s.content.width()).sum();
    let room = usize::from(width).saturating_sub(right_width + 1);
    let mut spans = Vec::new();
    let mut used = 0;
    for span in left {
        let w = span.content.width();
        if used + w > room {
            let text = truncate(&span.content, room.saturating_sub(used));
            used += text.width();
            spans.push(Span::styled(text, span.style));
            break;
        }
        used += w;
        spans.push(span);
    }
    spans.push(Span::raw(
        " ".repeat(usize::from(width).saturating_sub(used + right_width)),
    ));
    spans.extend(right);
    Line::from(spans)
}

fn render_header(app: &App, frame: &mut Frame, area: Rect) {
    let theme = app.theme;
    let dim = Style::default().fg(theme.dim);
    let query = app.query.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut left = vec![Span::styled(
        query,
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    )];
    if let Some(e) = app.extraction {
        left.push(Span::styled(
            format!("  | {}", e.name()),
            Style::default().fg(theme.accent),
        ));
    }
    let mut right = vec![Span::styled(
        format!("{} · {}", app.environment, range_text(app)),
        dim,
    )];
    if app.view.following() {
        right.push(Span::styled(" ● live", Style::default().fg(theme.running)));
    }
    let first = split_line(left, right, area.width);

    let mut about = Vec::new();
    if let Some(s) = app.series() {
        let unit = display_unit(&s.unit);
        let step = format_seconds(s.step_seconds);
        match app.chart() {
            // What a bar is, which the axis alone doesn't say: a
            // distribution draws how many events each step holds.
            ChartKind::Bars if s.kind == "Histogram" => {
                let of = match histogram_field(&app.query) {
                    Some(field) if !unit.is_empty() => format!("{field} ({unit})"),
                    Some(field) => field.to_string(),
                    None => format!("{unit} values"),
                };
                about.push(format!("Histogram of {of}"));
                about.push(format!("bars: {} per {step}", noun(&app.query)));
                about.push("p for p50, p99 or avg".to_string());
            }
            ChartKind::Bars if !unit.is_empty() && unit != "ratio" && !unit.contains('/') => {
                about.push(s.kind.clone());
                about.push(format!("bars: {unit} per {step}"));
            }
            chart => {
                about.push(s.kind.clone());
                if !unit.is_empty() {
                    about.push(unit);
                }
                if chart == ChartKind::Bars {
                    about.push("stacked bars".to_string());
                }
                if s.timestamps.len() == 1 {
                    about.push("one step over the range".to_string());
                } else {
                    about.push(format!("step {step}"));
                }
            }
        }
        if let Some(w) = s.window_seconds {
            about.push(format!("window {}", format_seconds(w)));
        }
    } else if app.chart() == ChartKind::Number {
        about.push("number".to_string());
    }
    let mut left = vec![Span::styled(about.join(" · "), dim)];
    if let Some(w) = app.result.as_ref().and_then(|r| r.warnings.first()) {
        left.push(Span::styled(
            format!("  {}", w.message),
            Style::default().fg(theme.pending),
        ));
    }
    let status = if let Some(error) = &app.error {
        Span::styled(
            truncate(error, usize::from(area.width / 2)),
            Style::default().fg(theme.danger),
        )
    } else if app.loading {
        Span::styled("loading…", Style::default().fg(theme.pending))
    } else if let Some(at) = app.updated_at {
        Span::styled(format!("updated {}", clock(app, at, "%-I:%M:%S %p")), dim)
    } else {
        Span::raw("")
    };
    let second = split_line(left, vec![status], area.width);
    frame.render_widget(Paragraph::new(vec![first, second]), area);
}

/// A unit for axis labels: a count's noun left to the header (`{requests}/s`
/// labels read `12/s`), so the labels stay narrow.
fn axis_unit(unit: &str) -> String {
    let (base, tail) = split_rate(unit);
    if base.starts_with('{') && base.ends_with('}') {
        format!("1{tail}")
    } else {
        unit.to_string()
    }
}

/// Bytes scale by 1024, so their round numbers are powers of it.
fn binary(unit: &str) -> bool {
    matches!(split_rate(unit).0, "By" | "B")
}

/// `value` split into a power of 10 (of 1024 for bytes, times a power of 10)
/// and what is left, between 1 and 10.
fn magnitude(value: f64, unit: &str) -> (f64, f64) {
    let base = if binary(unit) && value >= 1024.0 {
        1024f64.powf(value.log(1024.0).floor())
    } else {
        1.0
    };
    let scaled = value / base;
    let decimal = 10f64.powf(scaled.log10().floor());
    (base * decimal, scaled / decimal)
}

/// A rounded-up top for an axis: 1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6 or 8 times
/// a power of ten (of 1024 times one, for bytes).
pub(super) fn nice_ceiling(value: f64, unit: &str) -> f64 {
    if value <= 0.0 || !value.is_finite() {
        return 1.0;
    }
    let (power, rest) = magnitude(value, unit);
    let nice = [1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0]
        .into_iter()
        .find(|n| *n >= rest - 1e-9)
        .unwrap_or(10.0);
    nice * power
}

/// How many steps to divide `[0, top]` into, at most `most`: the most that
/// keeps every label round (1, 2, 2.5 or 5 times a power of ten).
fn tick_count(top: f64, unit: &str, most: u16) -> u16 {
    (2..=most.max(1))
        .rev()
        .find(|&n| {
            let step = top / f64::from(n);
            let (_, rest) = magnitude(step, unit);
            [1.0, 2.0, 2.5, 5.0, 10.0]
                .iter()
                .any(|r| (rest - r).abs() < 1e-6)
        })
        .unwrap_or(1)
}

/// The value labels down the left of a plot and the plot they leave room
/// for, below which go the times.
pub(super) fn plot_layout(area: Rect, min: f64, max: f64, unit: &str) -> (Rect, Vec<String>) {
    let plot_height = area.height.saturating_sub(2).max(1);
    let ticks = tick_count(max - min, unit, (plot_height / 3).clamp(1, 5));
    let label_unit = axis_unit(unit);
    let labels: Vec<String> = (0..=ticks)
        .map(|i| {
            let v = min + (max - min) * f64::from(i) / f64::from(ticks);
            if v == 0.0 {
                "0".to_string()
            } else {
                format_ucum(Some(v), &label_unit)
            }
        })
        .collect();
    let label_width = labels.iter().map(|l| l.width()).max().unwrap_or(0) as u16;
    let plot = Rect {
        x: area.x + label_width + 1,
        y: area.y,
        width: area.width.saturating_sub(label_width + 2).max(1),
        height: plot_height,
    };
    (plot, labels)
}

/// Round intervals for the time axis.
const TIME_STEPS: [i64; 14] = [
    60, 120, 300, 600, 900, 1800, 3600, 7200, 10_800, 21_600, 43_200, 86_400, 172_800, 604_800,
];

/// The seconds local time is ahead of UTC at `ts` (0 when drawing UTC).
fn utc_offset(utc: bool, ts: i64) -> i64 {
    use chrono::{Offset, TimeZone};
    if utc {
        return 0;
    }
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|t| {
            i64::from(
                chrono::Local
                    .offset_from_utc_datetime(&t.naive_utc())
                    .fix()
                    .local_minus_utc(),
            )
        })
        .unwrap_or(0)
}

/// Times on round minutes, hours or days in `[start, end]`, at most `most`
/// of them, and how to write them.
fn time_ticks(utc: bool, start: i64, end: i64, most: i64) -> (Vec<i64>, &'static str) {
    let span = (end - start).max(1);
    let step = TIME_STEPS
        .iter()
        .copied()
        .find(|s| span / s < most.max(1))
        .unwrap_or_else(|| (span / most.max(1)).div_euclid(86_400).max(1) * 86_400);
    let offset = utc_offset(utc, start);
    let first = (start + offset + step - 1).div_euclid(step) * step - offset;
    let format = if step >= 86_400 {
        "%b %-d"
    } else if span > 86_400 {
        "%b %-d %-I %p"
    } else {
        "%-I:%M %p"
    };
    let ticks = std::iter::successors(Some(first), |t| Some(t + step))
        .take_while(|t| *t <= end)
        .collect();
    (ticks, format)
}

/// The axes around a plot laid out by `plot_layout`. Remembers the plot for
/// the mouse.
fn render_axes(app: &App, buf: &mut Buffer, area: Rect, plot: Rect, labels: &[String]) {
    let axes = Axes {
        theme: app.theme,
        utc: app.utc,
        range: app.view.bounds(app.now),
    };
    axes.draw(buf, area, plot, labels);
    app.plot.set(plot);
}

/// What the axes around a plot need: colours, how to write a time, and the
/// range (unix seconds) the plot spans.
pub(super) struct Axes<'a> {
    pub theme: &'a Theme,
    pub utc: bool,
    pub range: (i64, i64),
}

impl Axes<'_> {
    /// Values up the left of `plot` (laid out by `plot_layout` in `area`)
    /// and times along its bottom.
    pub(super) fn draw(&self, buf: &mut Buffer, area: Rect, plot: Rect, labels: &[String]) {
        let utc = self.utc;
        let theme = self.theme;
        let axis = Style::default().fg(theme.dim);
        let ticks = labels.len().saturating_sub(1).max(1);
        let label_width = plot.x - area.x - 1;
        let axis_x = area.x + label_width;
        for y in plot.top()..plot.bottom() {
            buf[(axis_x, y)].set_symbol("│").set_style(axis);
        }
        for (i, label) in labels.iter().enumerate() {
            let share = i as f64 / ticks as f64;
            let y = plot.bottom() - 1 - (share * f64::from(plot.height - 1)).round() as u16;
            buf[(axis_x, y)].set_symbol("┤");
            let x = axis_x - label.width() as u16;
            buf.set_string(x, y, label, axis);
        }

        let axis_y = plot.bottom();
        buf[(axis_x, axis_y)].set_symbol("└").set_style(axis);
        for x in plot.left()..plot.right() {
            buf[(x, axis_y)].set_symbol("─").set_style(axis);
        }
        let (start, end) = self.range;
        let span = (end - start).max(1);
        let (times, format) = time_ticks(utc, start, end, i64::from(plot.width / 14));
        let mut free_from = area.x;
        for t in times {
            // Now, at the very end, gets the last column.
            let x = (plot.x + ((t - start) * i64::from(plot.width) / span) as u16)
                .min(plot.right() - 1);
            let text = clock_at(utc, t, format);
            let w = text.width() as u16;
            let left = x
                .saturating_sub(w / 2)
                .clamp(area.x, area.right().saturating_sub(w));
            if left < free_from {
                continue;
            }
            buf[(x, axis_y)].set_symbol("┬");
            buf.set_string(left, axis_y + 1, &text, axis);
            free_from = left + w + 2;
        }
    }
}

/// A column of the plot under the cursor, behind what is drawn there.
fn render_cursor(app: &App, buf: &mut Buffer, plot: Rect) {
    let Some(t) = app.cursor else { return };
    let (start, end) = app.view.bounds(app.now);
    if t < start || t >= end {
        return;
    }
    let x = plot.x + ((t - start) * i64::from(plot.width) / (end - start).max(1)) as u16;
    for y in plot.top()..plot.bottom() {
        let cell = &mut buf[(x, y)];
        if cell.symbol() == " " {
            cell.set_symbol("│").set_fg(app.theme.accent_dim);
        }
    }
}

/// Visible series in drawing order: the selected one last, so on top.
fn drawn<'a>(app: &App, s: &'a SeriesOutput) -> Vec<(usize, &'a SeriesEntry)> {
    let mut out: Vec<(usize, &SeriesEntry)> = s
        .series
        .iter()
        .enumerate()
        .filter(|(i, e)| !app.is_hidden(e) && *i != app.selected)
        .collect();
    if let Some(e) = s.series.get(app.selected).filter(|e| !app.is_hidden(e)) {
        out.push((app.selected, e));
    }
    out
}

fn render_lines(app: &App, frame: &mut Frame, area: Rect) {
    let Some(s) = app.series() else { return };
    let unit = unit_of(app);
    let lines: Vec<(Color, Vec<Option<f64>>)> = drawn(app, s)
        .into_iter()
        .map(|(_, e)| (colour(app, e), app.points(e)))
        .collect();
    let present = lines.iter().flat_map(|(_, p)| p.iter().flatten().copied());
    let (lo, hi) = present.fold((0.0f64, f64::NEG_INFINITY), |(lo, hi), v| {
        (lo.min(v), hi.max(v))
    });
    let hi = if hi.is_finite() && hi > lo {
        hi
    } else {
        lo + 1.0
    };
    let hi = nice_ceiling(hi, &unit);
    let lo = if lo < 0.0 {
        -nice_ceiling(-lo, &unit)
    } else {
        0.0
    };

    let (plot, labels) = plot_layout(area, lo, hi, &unit);
    render_axes(app, frame.buffer_mut(), area, plot, &labels);
    render_cursor(app, frame.buffer_mut(), plot);
    let (start, end) = app.view.bounds(app.now);
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([start as f64, end as f64])
        .y_bounds([lo, hi])
        .paint(|ctx| {
            for (colour, points) in &lines {
                let colour = *colour;
                let mut previous: Option<(f64, f64)> = None;
                for (ts, value) in s.timestamps.iter().zip(points) {
                    let Some(v) = value else {
                        previous = None;
                        continue;
                    };
                    let point = (*ts as f64, *v);
                    match previous {
                        Some((x, y)) => ctx.draw(&CanvasLine::new(x, y, point.0, point.1, colour)),
                        None => ctx.draw(&Points {
                            coords: &[point],
                            color: colour,
                        }),
                    }
                    previous = Some(point);
                }
            }
        });
    frame.render_widget(canvas, plot);
}

/// Each visible series' value at each column of a plot `width` wide. A
/// bucket covers the columns of its step; where buckets are narrower than a
/// column (a fixed `--step`, or a range zoomed out before its run is back),
/// a column shows the biggest.
fn bar_columns(app: &App, s: &SeriesOutput, width: u16) -> Vec<Vec<(f64, Color)>> {
    let (start, end) = app.view.bounds(app.now);
    let span = (end - start).max(1);
    let width_i = i64::from(width);
    let column = |t: i64| ((t - start) * width_i).div_euclid(span);
    let visible: Vec<(Color, Vec<Option<f64>>)> = s
        .series
        .iter()
        .enumerate()
        .filter(|(_, e)| !app.is_hidden(e))
        .map(|(_, e)| (colour(app, e), app.points(e)))
        .collect();
    let mut columns = vec![vec![0.0f64; visible.len()]; usize::from(width)];
    for (b, &ts) in s.timestamps.iter().enumerate() {
        let from = column(ts);
        let mut to = column(ts + s.step_seconds).max(from + 1);
        // Wide bars get a gap between them.
        if to - from >= 3 {
            to -= 1;
        }
        for x in from.max(0)..to.min(width_i) {
            let stack = &mut columns[x as usize];
            for (j, (_, points)) in visible.iter().enumerate() {
                if let Some(v) = points.get(b).copied().flatten() {
                    stack[j] = stack[j].max(v);
                }
            }
        }
    }
    columns
        .into_iter()
        .map(|stack| {
            stack
                .into_iter()
                .zip(&visible)
                .map(|(v, (c, _))| (v, *c))
                .collect()
        })
        .collect()
}

fn render_bars(app: &App, frame: &mut Frame, area: Rect) {
    let Some(s) = app.series() else { return };
    let unit = unit_of(app);
    let top = |columns: &[Vec<(f64, Color)>]| {
        let max = columns
            .iter()
            .map(|c| c.iter().map(|(v, _)| v.max(0.0)).sum::<f64>())
            .fold(0.0, f64::max);
        nice_ceiling(max, &unit)
    };
    // The plot's width depends on the labels, which depend on the top, which
    // depends on the width: settle it in a pass or two.
    let mut columns = bar_columns(app, s, area.width.saturating_sub(10).max(1));
    let mut max = top(&columns);
    let (mut plot, mut labels) = plot_layout(area, 0.0, max, &unit);
    for _ in 0..2 {
        if usize::from(plot.width) == columns.len() {
            break;
        }
        columns = bar_columns(app, s, plot.width);
        max = top(&columns);
        (plot, labels) = plot_layout(area, 0.0, max, &unit);
    }
    render_axes(app, frame.buffer_mut(), area, plot, &labels);
    render_cursor(app, frame.buffer_mut(), plot);
    frame.render_widget(
        StackedBars {
            columns: &columns,
            max,
        },
        plot,
    );
}

/// Horizontal blocks by width in eighths.
const LEFT: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];

fn render_ranking(app: &App, frame: &mut Frame, area: Rect) {
    let Some(s) = app.series() else { return };
    let unit = unit_of(app);
    let mut rows: Vec<(usize, String, Option<f64>)> = s
        .series
        .iter()
        .enumerate()
        .filter(|(_, e)| !app.is_hidden(e))
        .map(|(i, e)| {
            let label = label_cells(s, e).join(" · ");
            (i, label, app.points(e).first().copied().flatten())
        })
        .collect();
    rows.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    let max = rows.iter().filter_map(|r| r.2).fold(0.0, f64::max);
    let label_width = rows
        .iter()
        .map(|r| r.1.width())
        .max()
        .unwrap_or(0)
        .min(usize::from(area.width / 3));
    let values: Vec<String> = rows.iter().map(|r| format_ucum(r.2, &unit)).collect();
    let value_width = values.iter().map(|v| v.width()).max().unwrap_or(0);
    let bar_width = usize::from(area.width).saturating_sub(label_width + value_width + 4);

    let buf = frame.buffer_mut();
    for (n, ((i, label, value), text)) in rows.iter().zip(&values).enumerate() {
        let y = area.y + 1 + n as u16;
        if y >= area.bottom() {
            break;
        }
        let style = if *i == app.selected {
            Style::default()
                .fg(app.theme.fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app.theme.fg)
        };
        buf.set_string(area.x + 1, y, truncate(label, label_width), style);
        let eighths = match value {
            Some(v) if max > 0.0 => ((v.max(0.0) / max) * (bar_width * 8) as f64).round() as usize,
            _ => 0,
        };
        let bar = format!("{}{}", "█".repeat(eighths / 8), LEFT[eighths % 8]);
        let x = area.x + 2 + label_width as u16;
        buf.set_string(x, y, &bar, Style::default().fg(colour(app, &s.series[*i])));
        buf.set_string(
            x + (bar.width() as u16) + 1,
            y,
            text,
            Style::default().fg(app.theme.dim),
        );
    }
    app.plot.set(Rect::default());
}

/// Digits three cells wide and three tall.
fn big_glyph(c: char) -> Option<[&'static str; 3]> {
    Some(match c {
        '0' => ["█▀█", "█ █", "▀▀▀"],
        '1' => ["▀█ ", " █ ", "▀▀▀"],
        '2' => ["▀▀█", "█▀▀", "▀▀▀"],
        '3' => ["▀▀█", " ▀█", "▀▀▀"],
        '4' => ["█ █", "▀▀█", "  ▀"],
        '5' => ["█▀▀", "▀▀█", "▀▀▀"],
        '6' => ["█▀▀", "█▀█", "▀▀▀"],
        '7' => ["▀▀█", "  █", "  ▀"],
        '8' => ["█▀█", "█▀█", "▀▀▀"],
        '9' => ["█▀█", "▀▀█", "▀▀▀"],
        '.' => [" ", " ", "▀"],
        '-' => ["   ", "▀▀▀", "   "],
        _ => return None,
    })
}

fn render_number(app: &App, frame: &mut Frame, area: Rect) {
    let Some(scalar) = app.result.as_ref().and_then(|r| r.scalar.as_ref()) else {
        return;
    };
    let text = format_ucum(Some(scalar.value), &scalar.unit);
    let digits = text
        .find(|c: char| big_glyph(c).is_none())
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(digits);
    let mut lines = vec![String::new(); 3];
    for c in number.chars() {
        let glyph = big_glyph(c).unwrap_or(["", "", ""]);
        for (line, part) in lines.iter_mut().zip(glyph) {
            line.push_str(part);
            line.push(' ');
        }
    }
    lines[1].push_str(rest.trim());
    let style = Style::default()
        .fg(app.theme.accent)
        .add_modifier(Modifier::BOLD);
    let width = lines.iter().map(|l| l.width()).max().unwrap_or(0);
    // Centred as one block, not line by line.
    for line in &mut lines {
        let pad = width - line.width();
        line.push_str(&" ".repeat(pad));
    }
    let text: Vec<Line> = if width + 2 <= usize::from(area.width) && !number.is_empty() {
        lines.into_iter().map(|l| Line::styled(l, style)).collect()
    } else {
        vec![Line::styled(text, style)]
    };
    let height = text.len() as u16;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let area = Rect { y, height, ..area };
    frame.render_widget(Paragraph::new(text).alignment(Alignment::Center), area);
    app.plot.set(Rect::default());
}

fn render_empty(app: &App, frame: &mut Frame, area: Rect) {
    let text = if app.loading || app.result.is_none() {
        "Running the query…"
    } else {
        "Nothing in this range."
    };
    let y = area.y + area.height / 2;
    frame.render_widget(
        Paragraph::new(text)
            .alignment(Alignment::Center)
            .style(Style::default().fg(app.theme.dim)),
        Rect {
            y,
            height: 1,
            ..area
        },
    );
}

fn render_legend(app: &App, frame: &mut Frame, area: Rect) {
    let Some(s) = app.series() else { return };
    let theme = app.theme;
    let unit = unit_of(app);
    let histogram = s.kind == "Histogram";
    let counter = s.kind == "Counter";
    let at = app.cursor_index();
    let first = match at {
        Some(i) => {
            let format = crate::util::tui::time_format(app.view.span);
            clock(app, s.timestamps[i], format)
        }
        None => "last".to_string(),
    };
    let mut headers: Vec<String> = vec![String::new()];
    headers.extend(s.label_order.iter().cloned());
    if s.label_order.is_empty() {
        headers.push("series".to_string());
    }
    let stats: Vec<&str> = if s.timestamps.len() == 1 {
        vec![]
    } else if histogram {
        vec!["total"]
    } else if counter {
        vec!["total", "max"]
    } else {
        vec!["min", "avg", "max"]
    };
    let value_header = if s.timestamps.len() == 1 {
        "value".to_string()
    } else {
        first
    };
    headers.push(value_header);
    headers.extend(stats.iter().map(|h| h.to_string()));

    let mut value_widths: Vec<usize> = headers[headers.len() - stats.len() - 1..]
        .iter()
        .map(|h| h.width())
        .collect();
    let rows: Vec<Row> = s
        .series
        .iter()
        .map(|e| {
            let hidden = app.is_hidden(e);
            let points = app.points(e);
            let present: Vec<f64> = points.iter().flatten().copied().collect();
            let value = match at {
                Some(i) => points.get(i).copied().flatten(),
                None => points.iter().rev().flatten().next().copied(),
            };
            let sum: f64 = present.iter().sum();
            let max = present.iter().copied().reduce(f64::max);
            let mut cells = vec![Cell::from(Span::styled(
                if hidden { "○" } else { "●" },
                Style::default().fg(if hidden { theme.dim } else { colour(app, e) }),
            ))];
            let mut labels = label_cells(s, e);
            if labels.is_empty() {
                labels.push(if app.extraction.is_some() {
                    "value".to_string()
                } else if histogram {
                    format!("all {}", noun(&app.query))
                } else {
                    "all".to_string()
                });
            }
            cells.extend(labels.into_iter().map(Cell::from));
            let mut values = vec![format_ucum(value, &unit)];
            for stat in &stats {
                let v = match *stat {
                    "total" => (!present.is_empty()).then_some(sum),
                    "max" => max,
                    "min" => present.iter().copied().reduce(f64::min),
                    _ => (!present.is_empty()).then(|| sum / present.len() as f64),
                };
                values.push(format_ucum(v, &unit));
            }
            for (w, v) in value_widths.iter_mut().zip(&values) {
                *w = (*w).max(v.width());
            }
            cells.extend(values.into_iter().map(Cell::from));
            let style = if hidden {
                Style::default().fg(theme.dim)
            } else {
                Style::default().fg(theme.fg)
            };
            Row::new(cells).style(style)
        })
        .collect();

    let label_columns = headers.len() - 2 - stats.len();
    let mut widths = vec![Constraint::Length(1)];
    widths.extend((0..label_columns).map(|_| Constraint::Fill(1)));
    widths.extend(value_widths.iter().map(|w| Constraint::Length(*w as u16)));
    let table = Table::new(rows, widths)
        .header(Row::new(headers).style(Style::default().fg(theme.dim)))
        .column_spacing(2)
        .row_highlight_style(Style::default().bg(theme.selection));
    let mut state = TableState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(table, area, &mut state);
}

fn key_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut hints = Vec::new();
    // First, so it shows however narrow the terminal: what `v` draws instead.
    if app.can_stack() {
        hints.push((
            "v",
            if app.chart() == ChartKind::Bars {
                "lines"
            } else {
                "stacked bars"
            },
        ));
    }
    hints.extend([
        ("t", "range"),
        ("+/-", "zoom"),
        ("←/→", "pan"),
        ("f", "live"),
    ]);
    if app.distribution {
        hints.push(("p", "p50/p99/avg"));
    }
    if app.series().is_some() {
        hints.extend([("space", "hide"), ("s", "solo"), ("j/k", "select")]);
    }
    hints.push(("0", "reset"));
    hints
}

/// The keys along the bottom: help and quit always, the others in order as
/// far as they fit.
pub(super) fn render_keys(theme: &Theme, frame: &mut Frame, area: Rect, keys: &[(&str, &str)]) {
    let hint = |key: &str, what: &str| {
        vec![
            Span::styled(
                key.to_string(),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {what}  "), Style::default().fg(theme.dim)),
        ]
    };
    let width = |spans: &[Span]| spans.iter().map(|s| s.content.width()).sum::<usize>();
    let last: Vec<Span> = [("?", "help"), ("q", "quit")]
        .into_iter()
        .flat_map(|(k, w)| hint(k, w))
        .collect();
    let mut spans = Vec::new();
    for (key, what) in keys {
        let next = hint(key, what);
        if width(&spans) + width(&next) + width(&last) > usize::from(area.width) {
            continue;
        }
        spans.extend(next);
    }
    spans.extend(last);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

const HELP: &[(&str, &str)] = &[
    ("t", "next range: 15m, 1h, 6h, 1d, 7d, 30d"),
    ("+ / - or scroll", "zoom in and out"),
    ("← / → or drag", "go back and forward in time"),
    ("f", "follow now: keep the chart live"),
    ("0", "back to the range you started with"),
    (
        "h / l or hover",
        "move the cursor; the legend shows its values",
    ),
    ("j / k", "select a series"),
    ("space", "hide or show the selected series"),
    ("s", "show only the selected series, or all again"),
    ("v", "lines or stacked bars, for counts and rates"),
    ("p", "a distribution's p50, p99 or average"),
    ("r", "run the query again"),
    ("esc", "drop the cursor, then quit"),
    ("q", "quit"),
];

/// A box in the middle of `area` listing `keys` and what they do.
pub(super) fn render_help(theme: &Theme, frame: &mut Frame, area: Rect, keys: &[(&str, &str)]) {
    let key_width = keys.iter().map(|(k, _)| k.width()).max().unwrap_or(0);
    let lines: Vec<Line> = keys
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(
                    format!("{key:<key_width$}  "),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(*what, Style::default().fg(theme.fg)),
            ])
        })
        .collect();
    let width = (lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 6).min(area.width);
    let height = (lines.len() as u16 + 4).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(" Keys ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.accent_dim))
                .padding(Padding::new(2, 2, 1, 1))
                .style(Style::default().bg(theme.surface)),
        ),
        popup,
    );
}
