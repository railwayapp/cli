//! The series explorer's state: the range on screen, what a key or the mouse
//! does to it, and the result being drawn. No terminal and no network here,
//! so the range maths, the keys and the live splice are tested as they are.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::Value;

use crate::controllers::railql::{
    Page, QueryOutput, QueryRequest, ResultType, SeriesEntry, SeriesOutput, live,
};
use crate::tui_theme::Theme;

/// The ranges `t` steps through, in seconds.
pub const RANGES: [i64; 6] = [15 * 60, 3600, 6 * 3600, 86_400, 7 * 86_400, 30 * 86_400];
/// The narrowest range zooming in reaches: ten of the smallest steps.
pub const MIN_SPAN: i64 = 5 * 60;
/// The widest range zooming out reaches, unless the view began wider.
const MAX_SPAN: i64 = 30 * 86_400;
/// The steps backboard rounds a step up to (`STEP_LADDER` in
/// `@railway/railql`), so asking for one of them asks for what comes back.
const STEP_LADDER: [i64; 15] = [
    30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 10_800, 14_400, 21_600, 28_800, 43_200, 86_400,
];

/// The range on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    /// How many seconds it covers.
    pub span: i64,
    /// Where it ends, in unix seconds; None follows now.
    pub end: Option<i64>,
}

impl View {
    pub fn bounds(self, now: i64) -> (i64, i64) {
        let end = self.end.unwrap_or(now);
        (end - self.span, end)
    }

    pub fn following(self) -> bool {
        self.end.is_none()
    }

    /// A view ending at `end`, which follows now again once it gets there.
    fn ending_at(span: i64, end: i64, now: i64) -> Self {
        Self {
            span,
            end: (end < now).then_some(end),
        }
    }
}

/// The step for a range drawn `columns` wide: about one bucket a column, on
/// backboard's ladder.
pub fn step_for(span: i64, columns: u16) -> i64 {
    let raw = span / i64::from(columns.max(1));
    STEP_LADDER
        .iter()
        .copied()
        .find(|&s| s >= raw)
        .unwrap_or((raw + 86_399) / 86_400 * 86_400)
}

/// A number `p` reads off a distribution, the ones the dashboard offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extraction {
    P50,
    P99,
    Avg,
}

impl Extraction {
    pub fn name(self) -> &'static str {
        match self {
            Extraction::P50 => "p50",
            Extraction::P99 => "p99",
            Extraction::Avg => "avg",
        }
    }

    /// The next one `p` shows: p50, p99, avg, then the distribution again.
    fn after(current: Option<Self>) -> Option<Self> {
        match current {
            None => Some(Extraction::P50),
            Some(Extraction::P50) => Some(Extraction::P99),
            Some(Extraction::P99) => Some(Extraction::Avg),
            Some(Extraction::Avg) => None,
        }
    }
}

/// `query | stage`. `|` binds tighter than arithmetic, so the query goes in
/// parentheses, and the closing one on a line of its own when a `--` comment
/// could swallow it.
pub fn with_stage(query: &str, stage: &str) -> String {
    if query.contains("--") {
        format!("(\n{query}\n) | {stage}")
    } else {
        format!("({query}) | {stage}")
    }
}

/// How a result is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartKind {
    /// Gauges and UpDownCounters: a line per series.
    Line,
    /// Counters and distributions (their counts): per-step totals, stacked.
    Bars,
    /// One step over the range: a bar per series, biggest first.
    Ranking,
    /// A scalar.
    Number,
    /// Nothing to draw yet, or a result this view doesn't draw.
    Empty,
}

/// What the event loop does after a key, the mouse or a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Redraw,
    /// The view changed: run the query for it (the loop waits a moment, so
    /// a held key or a drag runs it once).
    Fetch,
    Quit,
}

/// A query run for the explorer.
#[derive(Clone, Debug)]
pub struct Fetch {
    pub id: u64,
    pub request: QueryRequest,
    /// A live update, to splice into the result shown; the window then
    /// starts here (unix seconds).
    pub splice_from: Option<i64>,
}

pub type SeriesKey = BTreeMap<String, String>;

pub struct App {
    pub theme: &'static Theme,
    /// The query as written; what runs may have a stage added (`extraction`).
    pub query: String,
    pub environment: String,
    /// The query's own result is a distribution, so `p` reads numbers off it.
    pub distribution: bool,
    pub extraction: Option<Extraction>,
    /// `v`'s choice for counts and rates: stacked bars (true) or lines,
    /// rather than their kind's own. Kept across runs.
    pub stacked: Option<bool>,
    pub initial: View,
    pub view: View,
    /// `--step`, kept for every run; otherwise the step follows the width.
    pub fixed_step: Option<i64>,
    /// Unix seconds, set by the loop before it draws or handles input.
    pub now: i64,
    pub result: Option<QueryOutput>,
    /// Series switched off in the legend, by labels, so a refresh keeps them off.
    pub hidden: HashSet<SeriesKey>,
    /// Each series' colour, by labels, numbered in the order the series
    /// first came: a run that returns them in another order (a zoom, a pan)
    /// leaves every series its colour and its row in the legend.
    pub colours: HashMap<SeriesKey, usize>,
    /// The legend row selected, in the result's series order.
    pub selected: usize,
    /// The time the cursor is at: the legend shows the values there.
    pub cursor: Option<i64>,
    pub loading: bool,
    pub error: Option<String>,
    pub updated_at: Option<i64>,
    pub show_help: bool,
    /// Times in UTC rather than local time, so tests draw the same anywhere.
    pub utc: bool,
    /// Live updates that failed in a row.
    pub failures: u32,
    /// The plot at the last draw, for the mouse and the step.
    pub plot: Cell<Rect>,
    /// The width a plot will have, before the first draw.
    width_hint: u16,
    /// For an event stream: how many events, and which columns.
    limit: i64,
    columns: Vec<String>,
    next_id: u64,
    pending: Option<u64>,
    /// Where a drag started: its column and the view then.
    drag: Option<(u16, View)>,
}

pub struct AppInit {
    pub theme: &'static Theme,
    pub query: String,
    pub environment: String,
    pub start: i64,
    pub end: Option<i64>,
    pub step: Option<i64>,
    pub now: i64,
    /// About how wide the plot will be.
    pub width: u16,
    pub limit: i64,
    pub columns: Vec<String>,
}

impl App {
    pub fn new(init: AppInit) -> Self {
        // `--since 1h` was read a moment ago: a view that follows now keeps
        // the hour it asked for, not an hour and a second.
        let span = (init.end.unwrap_or(init.now) - init.start).max(60);
        let span = match init.end {
            Some(_) => span,
            None => (span + 30) / 60 * 60,
        };
        let view = View {
            span,
            end: init.end,
        };
        Self {
            theme: init.theme,
            query: init.query,
            environment: init.environment,
            distribution: false,
            extraction: None,
            stacked: None,
            initial: view,
            view,
            fixed_step: init.step,
            now: init.now,
            result: None,
            hidden: HashSet::new(),
            colours: HashMap::new(),
            selected: 0,
            cursor: None,
            loading: false,
            error: None,
            updated_at: None,
            show_help: false,
            utc: false,
            failures: 0,
            plot: Cell::new(Rect::default()),
            width_hint: init.width,
            limit: init.limit,
            columns: init.columns,
            next_id: 0,
            pending: None,
            drag: None,
        }
    }

    /// The query that runs: the one written, with `p`'s stage if any.
    pub fn effective_query(&self) -> String {
        match self.extraction {
            Some(e) => with_stage(&self.query, e.name()),
            None => self.query.clone(),
        }
    }

    pub fn series(&self) -> Option<&SeriesOutput> {
        self.result.as_ref()?.series.as_ref()
    }

    pub fn chart(&self) -> ChartKind {
        let Some(result) = &self.result else {
            return ChartKind::Empty;
        };
        match result.result_type {
            ResultType::Scalar => ChartKind::Number,
            ResultType::Rows => ChartKind::Empty,
            ResultType::Series => match &result.series {
                Some(s) if s.timestamps.len() == 1 => ChartKind::Ranking,
                Some(s) if self.can_stack() => match self.stacked {
                    Some(true) => ChartKind::Bars,
                    Some(false) => ChartKind::Line,
                    None if s.kind == "Counter" => ChartKind::Bars,
                    None => ChartKind::Line,
                },
                Some(s) if s.kind == "Histogram" => ChartKind::Bars,
                Some(_) => ChartKind::Line,
                None => ChartKind::Empty,
            },
        }
    }

    /// Whether `v` switches the chart between lines and stacked bars: for
    /// the kinds whose values add up, Counters (`rollup count`) and
    /// UpDownCounters (`| rate`, memory), as the dashboard offers. A Gauge's
    /// values don't add up, so stacking them would mislead.
    pub fn can_stack(&self) -> bool {
        self.series().is_some_and(|s| {
            s.timestamps.len() > 1 && (s.kind == "Counter" || s.kind == "UpDownCounter")
        })
    }

    /// A series' numbers: its values, or a distribution's counts.
    pub fn points(&self, entry: &SeriesEntry) -> Vec<Option<f64>> {
        let histogram = self.series().is_some_and(|s| s.kind == "Histogram");
        entry
            .values
            .iter()
            .map(|v| {
                if histogram {
                    v.get("count").and_then(Value::as_f64)
                } else {
                    v.as_f64()
                }
            })
            .collect()
    }

    pub fn is_hidden(&self, entry: &SeriesEntry) -> bool {
        self.hidden.contains(&entry.labels)
    }

    /// The bucket the cursor is in, if it is on one.
    pub fn cursor_index(&self) -> Option<usize> {
        let cursor = self.cursor?;
        let s = self.series()?;
        let first = *s.timestamps.first()?;
        let step = s.step_seconds.max(1);
        if cursor < first {
            return None;
        }
        let i = usize::try_from((cursor - first) / step).ok()?;
        (i < s.timestamps.len()).then_some(i)
    }

    fn plot_columns(&self) -> u16 {
        match self.plot.get().width {
            0 => self.width_hint,
            w => w,
        }
    }

    fn next_fetch(&mut self, request: QueryRequest, splice_from: Option<i64>) -> Fetch {
        self.next_id += 1;
        self.pending = Some(self.next_id);
        self.loading = true;
        Fetch {
            id: self.next_id,
            request,
            splice_from,
        }
    }

    fn request(&self, start: i64, end: Option<i64>, step: Option<i64>) -> QueryRequest {
        let at = |ts: i64| DateTime::<Utc>::from_timestamp(ts, 0).unwrap_or_default();
        QueryRequest {
            query: self.effective_query(),
            start: at(start),
            end: end.map(at),
            step_seconds: step,
            page: Page::Latest,
            limit: self.limit,
            columns: self.columns.clone(),
        }
    }

    /// A run of the whole view.
    pub fn fetch(&mut self) -> Fetch {
        let (start, _) = self.view.bounds(self.now);
        let step = self
            .fixed_step
            .unwrap_or_else(|| step_for(self.view.span, self.plot_columns()));
        let request = self.request(start, self.view.end, Some(step));
        self.next_fetch(request, None)
    }

    /// When the next live update is due, while the view follows now.
    pub fn live_wait(&self) -> Option<Duration> {
        if !self.view.following() || self.result.is_none() {
            return None;
        }
        let step = self.series().map_or(60, |s| s.step_seconds);
        Some(live::live_interval(step, self.failures, &self.query))
    }

    /// The live update: the last steps of the result shown, run again to
    /// splice in, or the whole view when that can't be done.
    pub fn live_fetch(&mut self) -> Fetch {
        let from = self.now - self.view.span;
        let tail = self
            .series()
            .filter(|s| s.live_tail)
            .and_then(|s| Some((live::live_tail_start(s, from)?, s.step_seconds)));
        match tail {
            Some((start, step)) => {
                let request = self.request(start, None, Some(step));
                self.next_fetch(request, Some(from))
            }
            None => self.fetch(),
        }
    }

    /// Takes a run's result. Returns `Fetch` when a live update didn't fit
    /// the result shown and the whole view has to run instead.
    pub fn apply(
        &mut self,
        id: u64,
        splice_from: Option<i64>,
        result: Result<QueryOutput, String>,
    ) -> Action {
        if self.pending != Some(id) {
            return Action::None;
        }
        self.pending = None;
        self.loading = false;
        let out = match result {
            Ok(out) => out,
            Err(message) => {
                self.error = Some(message);
                self.failures = self.failures.saturating_add(1);
                return Action::Redraw;
            }
        };
        let selected = self
            .series()
            .and_then(|s| s.series.get(self.selected))
            .map(|e| e.labels.clone());
        match splice_from {
            None => {
                if self.extraction.is_none() {
                    self.distribution = out.series.as_ref().is_some_and(|s| s.kind == "Histogram");
                }
                self.result = Some(out);
            }
            Some(from) => {
                let merged = match (&self.result, out.series) {
                    (
                        Some(QueryOutput {
                            series: Some(base), ..
                        }),
                        Some(tail),
                    ) => live::merge_tail(base, tail, from),
                    _ => None,
                };
                let Some(merged) = merged else {
                    return Action::Fetch;
                };
                if let Some(result) = &mut self.result {
                    result.series = Some(merged);
                    if out.warnings.iter().any(|w| !result.warnings.contains(w)) {
                        result.warnings = out.warnings;
                    }
                }
            }
        }
        self.error = None;
        self.failures = 0;
        self.updated_at = Some(self.now);
        self.keep_order(selected);
        let count = self.series().map_or(0, |s| s.series.len());
        self.selected = self.selected.min(count.saturating_sub(1));
        Action::Redraw
    }

    /// Gives each series the result brings for the first time the next
    /// colour, puts the series in the order they first came, and keeps the
    /// selection on the series it was on. A run returns its series in an
    /// order of its own, which a zoom or a pan changes; this keeps the
    /// colours, the legend's rows and the stacking put.
    fn keep_order(&mut self, selected: Option<SeriesKey>) {
        let colours = &mut self.colours;
        let Some(s) = self.result.as_mut().and_then(|r| r.series.as_mut()) else {
            return;
        };
        for entry in &s.series {
            let next = colours.len();
            colours.entry(entry.labels.clone()).or_insert(next);
        }
        s.series.sort_by_key(|e| colours[&e.labels]);
        if let Some(i) = selected.and_then(|key| s.series.iter().position(|e| e.labels == key)) {
            self.selected = i;
        }
    }

    /// The colour of a series, as an index into the palette.
    pub fn colour_index(&self, entry: &SeriesEntry) -> usize {
        self.colours.get(&entry.labels).copied().unwrap_or(0)
    }

    fn max_span(&self) -> i64 {
        MAX_SPAN.max(self.initial.span)
    }

    /// Zooms by `factor` (below 1 in, above 1 out), keeping `anchor` where it
    /// is on screen; with no anchor, a view that follows now keeps following
    /// and any other keeps its middle.
    pub fn zoom(&mut self, factor: f64, anchor: Option<i64>) -> bool {
        let span =
            ((self.view.span as f64 * factor).round() as i64).clamp(MIN_SPAN, self.max_span());
        if span == self.view.span {
            return false;
        }
        let (start, end) = self.view.bounds(self.now);
        let anchor = match anchor {
            Some(t) => t.clamp(start, end),
            None if self.view.following() => {
                self.view.span = span;
                return true;
            }
            None => start + self.view.span / 2,
        };
        let share = (anchor - start) as f64 / self.view.span as f64;
        let new_start = anchor - (share * span as f64).round() as i64;
        self.view = View::ending_at(span, new_start + span, self.now);
        true
    }

    /// Moves the view by `seconds` (back when negative); one that reaches now
    /// follows it.
    pub fn pan(&mut self, seconds: i64) -> bool {
        let (_, end) = self.view.bounds(self.now);
        if seconds >= 0 && self.view.following() {
            return false;
        }
        self.view = View::ending_at(self.view.span, end + seconds, self.now);
        true
    }

    /// The next range of `RANGES` wider than the one on screen, ending now.
    pub fn cycle_range(&mut self) {
        let span = RANGES
            .iter()
            .copied()
            .find(|&r| r > self.view.span)
            .unwrap_or(RANGES[0]);
        self.view = View { span, end: None };
    }

    fn set_view(&mut self, view: View) -> Action {
        if view == self.view {
            return Action::None;
        }
        self.view = view;
        Action::Fetch
    }

    fn visible_count(&self) -> usize {
        self.series().map_or(0, |s| {
            s.series.iter().filter(|e| !self.is_hidden(e)).count()
        })
    }

    fn toggle_selected(&mut self) {
        let Some(entry) = self.series().and_then(|s| s.series.get(self.selected)) else {
            return;
        };
        let key = entry.labels.clone();
        if !self.hidden.remove(&key) {
            self.hidden.insert(key);
        }
    }

    /// Shows only the selected series, or all of them when it is already the
    /// only one shown.
    fn solo_selected(&mut self) {
        let Some(s) = self.series() else { return };
        let Some(entry) = s.series.get(self.selected) else {
            return;
        };
        let solo = !self.is_hidden(entry) && self.visible_count() == 1;
        let others: HashSet<SeriesKey> = s
            .series
            .iter()
            .filter(|e| e.labels != entry.labels)
            .map(|e| e.labels.clone())
            .collect();
        if solo {
            self.hidden.clear();
        } else {
            self.hidden = others;
        }
    }

    /// Moves the cursor a bucket, from the newest when there is none yet.
    fn move_cursor(&mut self, by: i64) {
        let Some(s) = self.series() else { return };
        let (Some(&first), Some(&last)) = (s.timestamps.first(), s.timestamps.last()) else {
            return;
        };
        let step = s.step_seconds.max(1);
        let at = match self.cursor_index() {
            Some(i) => first + i as i64 * step + by * step,
            None => last,
        };
        self.cursor = Some(at.clamp(first, last) + step / 2);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.show_help {
            self.show_help = false;
            return Action::Redraw;
        }
        let span = self.view.span;
        let rows = self.series().map_or(0, |s| s.series.len());
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Esc if self.cursor.is_some() => {
                self.cursor = None;
                Action::Redraw
            }
            KeyCode::Esc => Action::Quit,
            KeyCode::Char('?') => {
                self.show_help = true;
                Action::Redraw
            }
            KeyCode::Char('t') => {
                self.cycle_range();
                Action::Fetch
            }
            KeyCode::Char('+' | '=') => fetch_if(self.zoom(0.5, self.cursor)),
            KeyCode::Char('-' | '_') => fetch_if(self.zoom(2.0, self.cursor)),
            KeyCode::Left => fetch_if(self.pan(-span / 4)),
            KeyCode::Right => fetch_if(self.pan(span / 4)),
            KeyCode::Char('f') => self.set_view(View { span, end: None }),
            KeyCode::Char('0') => self.set_view(self.initial),
            KeyCode::Char('r') => Action::Fetch,
            KeyCode::Char('j') | KeyCode::Down if rows > 0 => {
                self.selected = (self.selected + 1).min(rows - 1);
                Action::Redraw
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                Action::Redraw
            }
            KeyCode::Char(' ') => {
                self.toggle_selected();
                Action::Redraw
            }
            KeyCode::Char('s') => {
                self.solo_selected();
                Action::Redraw
            }
            KeyCode::Char('h') => {
                self.move_cursor(-1);
                Action::Redraw
            }
            KeyCode::Char('l') => {
                self.move_cursor(1);
                Action::Redraw
            }
            KeyCode::Char('v') if self.can_stack() => {
                self.stacked = Some(self.chart() != ChartKind::Bars);
                Action::Redraw
            }
            KeyCode::Char('p') if self.distribution => {
                self.extraction = Extraction::after(self.extraction);
                Action::Fetch
            }
            _ => Action::None,
        }
    }

    /// The time at a column of the plot, if the column is on it.
    pub fn time_at(&self, column: u16, row: u16) -> Option<i64> {
        let plot = self.plot.get();
        if plot.width == 0
            || column < plot.x
            || column >= plot.right()
            || row < plot.y
            || row >= plot.bottom()
        {
            return None;
        }
        let (start, _) = self.view.bounds(self.now);
        // The middle of the column.
        let at = 2 * i64::from(column - plot.x) + 1;
        Some(start + at * self.view.span / (2 * i64::from(plot.width)))
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Action {
        let at = self.time_at(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp if at.is_some() => fetch_if(self.zoom(0.5, at)),
            MouseEventKind::ScrollDown if at.is_some() => fetch_if(self.zoom(2.0, at)),
            MouseEventKind::Down(MouseButton::Left) if at.is_some() => {
                self.drag = Some((mouse.column, self.view));
                Action::None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some((from, view)) = self.drag else {
                    return Action::None;
                };
                let width = i64::from(self.plot.get().width.max(1));
                let moved = i64::from(mouse.column) - i64::from(from);
                let (_, end) = view.bounds(self.now);
                let dragged = View::ending_at(view.span, end - moved * view.span / width, self.now);
                self.cursor = None;
                self.set_view(dragged)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                Action::None
            }
            MouseEventKind::Moved if self.drag.is_none() => {
                if at == self.cursor {
                    return Action::None;
                }
                self.cursor = at;
                Action::Redraw
            }
            _ => Action::None,
        }
    }
}

fn fetch_if(changed: bool) -> Action {
    if changed { Action::Fetch } else { Action::None }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::controllers::railql::{EnvironmentRef, Range};
    use serde_json::json;

    const NOW: i64 = 1_796_130_000;

    pub(crate) fn app(start: i64, end: Option<i64>) -> App {
        App::new(AppInit {
            theme: Theme::default_theme(),
            query: "metric railway.memory.usage | sum by service".into(),
            environment: "production".into(),
            start,
            end,
            step: None,
            now: NOW,
            width: 120,
            limit: 100,
            columns: Vec::new(),
        })
    }

    pub(crate) fn entry(service: &str, values: Vec<Value>) -> SeriesEntry {
        SeriesEntry {
            labels: BTreeMap::from([("service".to_string(), service.to_string())]),
            names: BTreeMap::new(),
            values,
        }
    }

    pub(crate) fn series_output(
        kind: &str,
        step: i64,
        timestamps: Vec<i64>,
        series: Vec<SeriesEntry>,
    ) -> QueryOutput {
        QueryOutput {
            query: "q".into(),
            environment: EnvironmentRef {
                id: "env".into(),
                name: "production".into(),
            },
            range: Some(Range {
                start: String::new(),
                end: String::new(),
            }),
            result_type: ResultType::Series,
            warnings: Vec::new(),
            series: Some(SeriesOutput {
                kind: kind.into(),
                unit: "By".into(),
                step_seconds: step,
                window_seconds: None,
                timestamps,
                series,
                label_order: vec!["service".into()],
                live_tail: true,
            }),
            rows: None,
            scalar: None,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_step_fits_a_bucket_a_column() {
        assert_eq!(step_for(3600, 120), 30);
        assert_eq!(step_for(6 * 3600, 120), 300);
        assert_eq!(step_for(86_400, 100), 900);
        assert_eq!(step_for(30 * 86_400, 100), 28_800);
        assert_eq!(step_for(365 * 86_400, 100), 4 * 86_400);
        assert_eq!(step_for(3600, 0), 3600);
    }

    #[test]
    fn the_first_run_reads_the_range_asked_for() {
        let mut a = app(NOW - 3600, None);
        let f = a.fetch();
        assert_eq!(f.request.start.timestamp(), NOW - 3600);
        assert_eq!(f.request.end, None);
        assert_eq!(f.request.step_seconds, Some(30));
        assert!(a.loading);

        let mut fixed = app(NOW - 7200, Some(NOW - 3600));
        fixed.fixed_step = Some(0);
        let f = fixed.fetch();
        assert_eq!(f.request.start.timestamp(), NOW - 7200);
        assert_eq!(f.request.end.map(|e| e.timestamp()), Some(NOW - 3600));
        assert_eq!(f.request.step_seconds, Some(0));
    }

    #[test]
    fn zooming_keeps_following_now() {
        let mut a = app(NOW - 3600, None);
        assert!(a.zoom(0.5, None));
        assert_eq!(
            a.view,
            View {
                span: 1800,
                end: None
            }
        );
        // Out again past the widest range stops there.
        a.view.span = 20 * 86_400;
        assert!(a.zoom(2.0, None));
        assert_eq!(a.view.span, 30 * 86_400);
        assert!(!a.zoom(2.0, None));
        a.view.span = MIN_SPAN;
        assert!(!a.zoom(0.5, None));
    }

    #[test]
    fn zooming_keeps_the_anchor_in_place() {
        let mut a = app(NOW - 7200, Some(NOW - 3600));
        // The cursor a quarter in stays a quarter in.
        assert!(a.zoom(0.5, Some(NOW - 7200 + 900)));
        assert_eq!(a.view.bounds(NOW), (NOW - 7200 + 450, NOW - 7200 + 2250));
        // With none, the middle stays the middle.
        let mut a = app(NOW - 7200, Some(NOW - 3600));
        a.zoom(0.5, None);
        assert_eq!(a.view.bounds(NOW), (NOW - 6300, NOW - 4500));
        // Zooming out past now follows it.
        let mut a = app(NOW - 3600, Some(NOW - 600));
        a.zoom(2.0, None);
        assert_eq!(
            a.view,
            View {
                span: 6000,
                end: None
            }
        );
    }

    #[test]
    fn panning_moves_back_and_follows_now_again() {
        let mut a = app(NOW - 3600, None);
        assert!(!a.pan(900), "a view at now can't go further");
        assert!(a.pan(-900));
        assert_eq!(
            a.view,
            View {
                span: 3600,
                end: Some(NOW - 900)
            }
        );
        assert!(a.pan(450));
        assert_eq!(a.view.end, Some(NOW - 450));
        assert!(a.pan(900));
        assert_eq!(
            a.view,
            View {
                span: 3600,
                end: None
            }
        );
    }

    #[test]
    fn keys_move_the_view() {
        let mut a = app(NOW - 3600, None);
        assert_eq!(a.handle_key(key(KeyCode::Left)), Action::Fetch);
        assert_eq!(a.view.end, Some(NOW - 900));
        assert_eq!(a.handle_key(key(KeyCode::Char('f'))), Action::Fetch);
        assert!(a.view.following());
        assert_eq!(a.handle_key(key(KeyCode::Char('f'))), Action::None);
        assert_eq!(a.handle_key(key(KeyCode::Char('t'))), Action::Fetch);
        assert_eq!(a.view.span, 6 * 3600);
        assert_eq!(a.handle_key(key(KeyCode::Char('-'))), Action::Fetch);
        assert_eq!(a.view.span, 12 * 3600);
        assert_eq!(a.handle_key(key(KeyCode::Char('0'))), Action::Fetch);
        assert_eq!(a.view, a.initial);
        a.view.span = 30 * 86_400;
        a.handle_key(key(KeyCode::Char('t')));
        assert_eq!(a.view.span, 15 * 60, "past the last range it starts over");
        assert_eq!(a.handle_key(key(KeyCode::Char('q'))), Action::Quit);
    }

    #[test]
    fn the_legend_hides_and_solos_series() {
        let mut a = app(NOW - 3600, None);
        let f = a.fetch();
        a.apply(
            f.id,
            None,
            Ok(series_output(
                "Gauge",
                60,
                vec![NOW - 120, NOW - 60],
                vec![
                    entry("api", vec![json!(1), json!(2)]),
                    entry("worker", vec![json!(3), json!(4)]),
                    entry("cron", vec![json!(5), json!(6)]),
                ],
            )),
        );
        a.handle_key(key(KeyCode::Char('j')));
        a.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(a.visible_count(), 2);
        a.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(a.visible_count(), 3);
        a.handle_key(key(KeyCode::Char('s')));
        let visible: Vec<&str> = a
            .series()
            .unwrap()
            .series
            .iter()
            .filter(|e| !a.is_hidden(e))
            .map(|e| e.labels["service"].as_str())
            .collect();
        assert_eq!(visible, vec!["worker"]);
        a.handle_key(key(KeyCode::Char('s')));
        assert_eq!(a.visible_count(), 3);
        for _ in 0..5 {
            a.handle_key(key(KeyCode::Down));
        }
        assert_eq!(a.selected, 2);
    }

    #[test]
    fn a_series_keeps_its_colour_and_row_whatever_order_a_run_returns() {
        let mut a = app(NOW - 3600, None);
        let run = |a: &mut App, services: &[&str]| {
            let f = a.fetch();
            let entries = services
                .iter()
                .map(|s| entry(s, vec![json!(1), json!(2)]))
                .collect();
            a.apply(
                f.id,
                None,
                Ok(series_output(
                    "Gauge",
                    60,
                    vec![NOW - 120, NOW - 60],
                    entries,
                )),
            );
        };
        let order = |a: &App| -> Vec<(String, usize)> {
            a.series()
                .unwrap()
                .series
                .iter()
                .map(|e| (e.labels["service"].clone(), a.colour_index(e)))
                .collect()
        };
        run(&mut a, &["api", "worker", "cron"]);
        a.handle_key(key(KeyCode::Char('j')));
        assert_eq!(a.selected, 1);

        // A zoom brings them back in another order, one gone and one new.
        run(&mut a, &["cron", "web", "worker"]);
        assert_eq!(
            order(&a),
            vec![
                ("worker".to_string(), 1),
                ("cron".to_string(), 2),
                ("web".to_string(), 3)
            ]
        );
        assert_eq!(a.selected, 0, "the selection stays on worker");

        // And when the first one comes back, it has its colour and row again.
        run(&mut a, &["web", "api", "worker"]);
        assert_eq!(
            order(&a),
            vec![
                ("api".to_string(), 0),
                ("worker".to_string(), 1),
                ("web".to_string(), 3)
            ]
        );
        assert_eq!(a.selected, 1);
    }

    #[test]
    fn v_stacks_counts_and_rates_and_keeps_that_across_runs() {
        let mut a = app(NOW - 3600, None);
        let run = |a: &mut App, kind: &str| {
            let f = a.fetch();
            let series = vec![
                entry("eu", vec![json!(1), json!(2)]),
                entry("us", vec![json!(3), json!(4)]),
            ];
            a.apply(
                f.id,
                None,
                Ok(series_output(kind, 60, vec![NOW - 120, NOW - 60], series)),
            );
        };
        // `rollup count by region | rate` is an UpDownCounter: lines, and `v` stacks it.
        run(&mut a, "UpDownCounter");
        assert_eq!(a.chart(), ChartKind::Line);
        assert_eq!(a.handle_key(key(KeyCode::Char('v'))), Action::Redraw);
        assert_eq!(a.chart(), ChartKind::Bars);
        // A zoom runs it again; the bars stay.
        assert_eq!(a.handle_key(key(KeyCode::Char('-'))), Action::Fetch);
        run(&mut a, "UpDownCounter");
        assert_eq!(a.chart(), ChartKind::Bars);
        a.handle_key(key(KeyCode::Char('v')));
        assert_eq!(a.chart(), ChartKind::Line);

        // A Counter starts as bars and `v` draws it as lines.
        let mut c = app(NOW - 3600, None);
        run(&mut c, "Counter");
        assert_eq!(c.chart(), ChartKind::Bars);
        c.handle_key(key(KeyCode::Char('v')));
        assert_eq!(c.chart(), ChartKind::Line);

        // A Gauge's values don't add up: `v` leaves it a line.
        let mut g = app(NOW - 3600, None);
        run(&mut g, "Gauge");
        assert_eq!(g.handle_key(key(KeyCode::Char('v'))), Action::None);
        assert_eq!(g.chart(), ChartKind::Line);
    }

    #[test]
    fn a_stale_result_is_dropped() {
        let mut a = app(NOW - 3600, None);
        let first = a.fetch();
        let second = a.fetch();
        let out = || Ok(series_output("Gauge", 60, vec![NOW - 60], vec![]));
        assert_eq!(a.apply(first.id, None, out()), Action::None);
        assert!(a.result.is_none());
        assert_eq!(a.apply(second.id, None, out()), Action::Redraw);
        assert!(a.result.is_some());
    }

    #[test]
    fn a_live_update_splices_in_the_last_steps() {
        let mut a = app(NOW - 600, None);
        let f = a.fetch();
        let timestamps: Vec<i64> = (0..10).map(|i| NOW - 600 + i * 60).collect();
        a.apply(
            f.id,
            None,
            Ok(series_output(
                "Gauge",
                60,
                timestamps.clone(),
                vec![entry("api", (0..10).map(|i| json!(i)).collect())],
            )),
        );
        assert!(a.live_wait().is_some());

        a.now = NOW + 60;
        let live = a.live_fetch();
        assert_eq!(live.splice_from, Some(NOW + 60 - 600));
        assert_eq!(live.request.start.timestamp(), NOW - 600 + 5 * 60);
        assert_eq!(live.request.end, None);
        assert_eq!(live.request.step_seconds, Some(60));

        let tail_ts: Vec<i64> = (5..11).map(|i| NOW - 600 + i * 60).collect();
        let action = a.apply(
            live.id,
            live.splice_from,
            Ok(series_output(
                "Gauge",
                60,
                tail_ts,
                vec![entry("api", (5..11).map(|i| json!(i * 10)).collect())],
            )),
        );
        assert_eq!(action, Action::Redraw);
        let s = a.series().unwrap();
        assert_eq!(s.timestamps.first(), Some(&(NOW - 540)));
        assert_eq!(s.timestamps.len(), 10);
        assert_eq!(s.series[0].values.last(), Some(&json!(100)));
        assert_eq!(a.updated_at, Some(NOW + 60));
    }

    #[test]
    fn a_live_update_that_does_not_fit_runs_everything() {
        let mut a = app(NOW - 600, None);
        let f = a.fetch();
        a.apply(
            f.id,
            None,
            Ok(series_output(
                "Gauge",
                60,
                vec![NOW - 120, NOW - 60],
                vec![],
            )),
        );
        let live = a.live_fetch();
        let mut other = series_output("Gauge", 60, vec![NOW - 90], vec![]);
        other.series.as_mut().unwrap().step_seconds = 30;
        assert_eq!(a.apply(live.id, live.splice_from, Ok(other)), Action::Fetch);

        // A view the tail has fallen out of runs whole straight away.
        a.now = NOW + 3600;
        assert_eq!(a.live_fetch().splice_from, None);

        // And a view that doesn't follow now isn't kept live.
        a.view.end = Some(NOW);
        assert_eq!(a.live_wait(), None);
    }

    #[test]
    fn a_failed_update_keeps_the_result_and_backs_off() {
        let mut a = app(NOW - 600, None);
        let f = a.fetch();
        a.apply(
            f.id,
            None,
            Ok(series_output("Gauge", 60, vec![NOW - 60], vec![])),
        );
        let before = a.live_wait().unwrap();
        let live = a.live_fetch();
        a.apply(live.id, live.splice_from, Err("connection reset".into()));
        assert!(a.result.is_some());
        assert_eq!(a.error.as_deref(), Some("connection reset"));
        assert!(a.live_wait().unwrap() > before);
    }

    #[test]
    fn p_reads_numbers_off_a_distribution() {
        let mut a = app(NOW - 600, None);
        assert_eq!(a.handle_key(key(KeyCode::Char('p'))), Action::None);
        let f = a.fetch();
        a.apply(
            f.id,
            None,
            Ok(series_output("Histogram", 60, vec![NOW - 60], vec![])),
        );
        assert!(a.distribution);
        let mut seen = Vec::new();
        for _ in 0..4 {
            assert_eq!(a.handle_key(key(KeyCode::Char('p'))), Action::Fetch);
            seen.push(a.fetch().request.query);
        }
        assert_eq!(
            seen,
            vec![
                "(metric railway.memory.usage | sum by service) | p50",
                "(metric railway.memory.usage | sum by service) | p99",
                "(metric railway.memory.usage | sum by service) | avg",
                "metric railway.memory.usage | sum by service",
            ]
        );
        assert_eq!(
            with_stage("http -- all of it\n rollup histogram(duration)", "p99"),
            "(\nhttp -- all of it\n rollup histogram(duration)\n) | p99"
        );
    }

    #[test]
    fn the_cursor_steps_through_buckets() {
        let mut a = app(NOW - 600, None);
        let f = a.fetch();
        a.apply(
            f.id,
            None,
            Ok(series_output(
                "Gauge",
                60,
                vec![NOW - 180, NOW - 120, NOW - 60],
                vec![],
            )),
        );
        a.handle_key(key(KeyCode::Char('h')));
        assert_eq!(a.cursor_index(), Some(2), "it starts at the newest");
        a.handle_key(key(KeyCode::Char('h')));
        a.handle_key(key(KeyCode::Char('h')));
        a.handle_key(key(KeyCode::Char('h')));
        assert_eq!(a.cursor_index(), Some(0));
        a.handle_key(key(KeyCode::Char('l')));
        assert_eq!(a.cursor_index(), Some(1));
        assert_eq!(a.handle_key(key(KeyCode::Esc)), Action::Redraw);
        assert_eq!(a.cursor, None);
        assert_eq!(a.handle_key(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn the_mouse_zooms_and_drags() {
        let mut a = app(NOW - 3600, None);
        a.plot.set(Rect::new(10, 2, 100, 20));
        let at = |kind, column| MouseEvent {
            kind,
            column,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        // Off the plot, nothing happens.
        assert_eq!(
            a.handle_mouse(at(MouseEventKind::ScrollUp, 5)),
            Action::None
        );
        // Scrolling in at the middle keeps the middle there.
        assert_eq!(
            a.handle_mouse(at(MouseEventKind::ScrollUp, 60)),
            Action::Fetch
        );
        assert_eq!(a.view.span, 1800);
        let (start, end) = a.view.bounds(NOW);
        assert!((start - (NOW - 2700)).abs() <= 18, "{start}");
        assert!((end - (NOW - 900)).abs() <= 18, "{end}");

        // Dragging right by a fifth of the plot goes back a fifth of the span.
        let mut a = app(NOW - 3600, None);
        a.plot.set(Rect::new(10, 2, 100, 20));
        a.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), 50));
        assert_eq!(
            a.handle_mouse(at(MouseEventKind::Drag(MouseButton::Left), 70)),
            Action::Fetch
        );
        assert_eq!(
            a.view,
            View {
                span: 3600,
                end: Some(NOW - 720)
            }
        );
        // And back to where it started follows now again.
        a.handle_mouse(at(MouseEventKind::Drag(MouseButton::Left), 50));
        assert!(a.view.following());
        a.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), 50));

        // Hovering puts the cursor there.
        assert_eq!(
            a.handle_mouse(at(MouseEventKind::Moved, 109)),
            Action::Redraw
        );
        assert_eq!(a.cursor, Some(NOW - 18));
    }
}
