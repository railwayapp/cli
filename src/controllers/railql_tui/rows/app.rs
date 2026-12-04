//! The event-stream explorer's state: the events loaded, newest first, the
//! one selected, whether its detail is open, and what is in flight. No
//! terminal and no network here, so paging, the live tail's inserts and the
//! keys are tested as they are.

use std::cell::Cell;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use serde_json::{Map, Value};

use crate::controllers::railql::{
    Column, Counts, Page, QueryOutput, QueryRequest, Warning, live,
    tail::{TailPage, TailRequest},
};
use crate::controllers::railql_tui::app::RANGES;
use crate::tui_theme::Theme;

/// The most events kept. Past it, the oldest give way to the ones a live
/// tail brings.
pub const MAX_EVENTS: usize = 20_000;

/// How far the mouse wheel moves the selection or the detail.
const WHEEL: usize = 3;

/// What each source's table shows after `timestamp`, as the dashboard's (and
/// its log views) do. The rest is in the detail.
const DEFAULT_COLUMNS: &[(&str, &[&str])] = &[
    ("logs", &["service", "message"]),
    ("build_logs", &["service", "message"]),
    (
        "http",
        &["method", "host", "path", "http_status", "total_duration"],
    ),
    ("spans", &["service", "name", "kind", "status", "duration"]),
    ("dns", &["service", "qname", "qtype", "rcode"]),
    (
        "flows",
        &[
            "service",
            "direction",
            "peer",
            "protocol",
            "dst_port",
            "byte_count",
            "l4_latency_ms",
        ],
    ),
];

/// The source an event stream's query reads: its first word, past any `--`
/// comment lines (`logs` in `logs{level=error}`).
pub fn source(query: &str) -> &str {
    let mut rest = query.trim_start();
    while let Some(comment) = rest.strip_prefix("--") {
        rest = comment.split_once('\n').map_or("", |(_, r)| r).trim_start();
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The columns the table shows, as indexes into `columns`: `timestamp`, then
/// the source's defaults that the result has. Every column when the query
/// named its columns, or the source has no defaults.
pub fn shown_columns(source: &str, columns: &[Column], named: bool) -> Vec<usize> {
    let all = (0..columns.len()).collect();
    let defaults = DEFAULT_COLUMNS.iter().find(|(s, _)| *s == source);
    let Some((_, defaults)) = defaults.filter(|_| !named) else {
        return all;
    };
    let index = |name: &str| columns.iter().position(|c| c.name == name);
    let picked: Vec<usize> = defaults.iter().filter_map(|n| index(n)).collect();
    if picked.is_empty() {
        return all;
    }
    index("timestamp").into_iter().chain(picked).collect()
}

/// An event's time in unix milliseconds. Events carry ClickHouse's UTC text
/// with no zone (`2026-12-04 14:21:52.128`); RFC 3339 works too.
pub fn event_time(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    if let Ok(t) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(t.and_utc().timestamp_millis());
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp_millis())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub values: Vec<Value>,
    /// Aligned to `values`: a value's human name, None when it reads as is.
    pub display: Vec<Option<String>>,
    /// Its timestamp in unix milliseconds, to keep the events in order.
    pub at: Option<i64>,
}

/// Where the live tail is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Live {
    /// The range ends before now: nothing to follow.
    Off,
    /// Subscribed; nothing has come back yet.
    Connecting,
    /// New events go in as they arrive.
    On,
    /// Paused with `f`.
    Paused,
    /// It gave up, with this message; `f` tries again.
    Failed(String),
}

/// What the event loop does after a key, the mouse or a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Redraw,
    Quit,
    /// Read the page before the oldest event.
    LoadOlder,
    /// Run the query again over the range (`r`, or `t` for the next range).
    Reload,
    /// Stop the live tail, or start it again from the newest event.
    Pause,
    Resume,
    /// Copy the selected event, as JSON.
    Copy,
}

/// A run of the query for the explorer.
#[derive(Clone, Debug)]
pub struct Fetch {
    pub id: u64,
    pub request: QueryRequest,
}

/// A run of the counts above the table.
#[derive(Clone, Debug)]
pub struct CountsFetch {
    pub id: u64,
    pub query: String,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub buckets: i64,
}

pub struct App {
    pub theme: &'static Theme,
    pub query: String,
    pub environment: String,
    /// The range: from `start` to `end`, or to now and live when None.
    pub start: i64,
    pub end: Option<i64>,
    /// How long the range is, kept when `r` runs it again up to now.
    span: i64,
    /// Unix seconds, set by the loop before it draws or handles input.
    pub now: i64,
    /// Times in UTC rather than local time, so tests draw the same anywhere.
    pub utc: bool,
    limit: i64,
    /// `--columns`, for every page and the tail.
    named_columns: Vec<String>,
    pub columns: Vec<Column>,
    /// Indexes into `columns` the table shows.
    pub shown: Vec<usize>,
    /// The `level` column, which colours an event's bar.
    pub level: Option<usize>,
    timestamp: Option<usize>,
    /// Newest first.
    pub events: Vec<Event>,
    /// Where the page before the oldest event starts; None at the start of
    /// the range.
    pub older: Option<String>,
    /// The newest position read: where the live tail picks up.
    newest: Option<String>,
    pub warnings: Vec<Warning>,
    /// Events the live tail pushed out past `MAX_EVENTS`.
    pub dropped: bool,
    pub counts: Option<Counts>,
    pub counts_error: Option<String>,
    counts_failures: u32,
    pub selected: usize,
    pub detail: bool,
    pub detail_scroll: u16,
    pub live: Live,
    pub loading_older: bool,
    pub reloading: bool,
    pub error: Option<String>,
    /// A word about the last thing done (copied); gone at the next key.
    pub notice: Option<String>,
    pub show_help: bool,
    /// The first event row on screen, kept by the draw so the selection
    /// stays in view.
    pub offset: Cell<usize>,
    /// The table's event rows and the detail at the last draw, for paging
    /// and the mouse.
    pub table: Cell<Rect>,
    pub detail_area: Cell<Rect>,
    /// How far the detail scrolls before its end is at the bottom.
    pub detail_max: Cell<u16>,
    /// The count strip's plot, for how many buckets to ask for.
    pub strip: Cell<Rect>,
    width_hint: u16,
    next_id: u64,
    pending_older: Option<u64>,
    pending_reload: Option<u64>,
    pending_counts: Option<u64>,
    /// The live tail whose pages count; one stopped or replaced is ignored.
    pub tail: u64,
}

pub struct AppInit {
    pub theme: &'static Theme,
    pub query: String,
    pub environment: String,
    pub start: i64,
    pub end: Option<i64>,
    pub now: i64,
    /// About how wide the strip will be.
    pub width: u16,
    pub limit: i64,
    pub columns: Vec<String>,
    /// The first page, which told the explorer this is an event stream.
    pub first: QueryOutput,
}

impl App {
    pub fn new(init: AppInit) -> Self {
        // A range up to now was read a moment ago: `--since 1h` is an hour.
        let span = match init.end {
            Some(end) => end - init.start,
            None => (init.now - init.start + 30) / 60 * 60,
        };
        let mut app = Self {
            theme: init.theme,
            query: init.query,
            environment: init.environment,
            start: init.start,
            end: init.end,
            span,
            now: init.now,
            utc: false,
            limit: init.limit,
            named_columns: init.columns,
            columns: Vec::new(),
            shown: Vec::new(),
            level: None,
            timestamp: None,
            events: Vec::new(),
            older: None,
            newest: None,
            warnings: Vec::new(),
            dropped: false,
            counts: None,
            counts_error: None,
            counts_failures: 0,
            selected: 0,
            detail: false,
            detail_scroll: 0,
            live: if init.end.is_none() {
                Live::Connecting
            } else {
                Live::Off
            },
            loading_older: false,
            reloading: false,
            error: None,
            notice: None,
            show_help: false,
            offset: Cell::new(0),
            table: Cell::new(Rect::default()),
            detail_area: Cell::new(Rect::default()),
            detail_max: Cell::new(0),
            strip: Cell::new(Rect::default()),
            width_hint: init.width,
            next_id: 0,
            pending_older: None,
            pending_reload: None,
            pending_counts: None,
            tail: 0,
        };
        app.take_first(init.first);
        app
    }

    /// The range ends at now, so a live tail can keep it current.
    pub fn live_range(&self) -> bool {
        self.end.is_none()
    }

    /// A live tail should be running.
    pub fn following(&self) -> bool {
        matches!(self.live, Live::Connecting | Live::On)
    }

    pub fn range(&self) -> (i64, i64) {
        (self.start, self.end.unwrap_or(self.now).max(self.start + 1))
    }

    pub fn selected_event(&self) -> Option<&Event> {
        self.events.get(self.selected)
    }

    fn event(&self, values: Vec<Value>, display: Vec<Option<String>>) -> Event {
        let at = self
            .timestamp
            .and_then(|i| values.get(i))
            .and_then(event_time);
        Event {
            values,
            display,
            at,
        }
    }

    /// A result's columns and events in place of the ones shown.
    fn take_first(&mut self, out: QueryOutput) {
        let Some(rows) = out.rows else { return };
        self.columns = rows.columns;
        self.shown = shown_columns(
            source(&self.query),
            &self.columns,
            !self.named_columns.is_empty(),
        );
        self.level = self.columns.iter().position(|c| c.name == "level");
        self.timestamp = self.columns.iter().position(|c| c.name == "timestamp");
        self.events = rows
            .rows
            .into_iter()
            .zip(rows.display)
            .map(|(values, display)| self.event(values, display))
            .collect();
        self.older = rows.older_cursor.filter(|_| rows.has_more.older);
        self.newest = rows.newer_cursor;
        self.warnings = out.warnings;
        self.dropped = false;
        self.selected = 0;
        self.offset.set(0);
        self.detail = false;
        self.detail_scroll = 0;
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn request(&self, page: Page) -> QueryRequest {
        QueryRequest {
            query: self.query.clone(),
            start: at(self.start),
            end: self.end.map(at),
            step_seconds: None,
            page,
            limit: self.limit,
            columns: self.named_columns.clone(),
        }
    }

    /// The page before the oldest event, unless it is being read already or
    /// there is none.
    pub fn older_fetch(&mut self) -> Option<Fetch> {
        if self.pending_older.is_some() || self.reloading {
            return None;
        }
        let cursor = self.older.clone()?;
        let id = self.next_id();
        self.pending_older = Some(id);
        self.loading_older = true;
        Some(Fetch {
            id,
            request: self.request(Page::Before(cursor)),
        })
    }

    pub fn apply_older(&mut self, id: u64, result: Result<QueryOutput, String>) {
        if self.pending_older != Some(id) {
            return;
        }
        self.pending_older = None;
        self.loading_older = false;
        let rows = match result.map(|out| out.rows) {
            Ok(Some(rows)) => rows,
            Ok(None) => return,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };
        self.error = None;
        let older: Vec<Event> = rows
            .rows
            .into_iter()
            .zip(rows.display)
            .map(|(values, display)| self.event(values, display))
            .collect();
        self.events.extend(older);
        self.older = rows.older_cursor.filter(|_| rows.has_more.older);
    }

    /// The whole range again: the newest page, then the tail from there.
    pub fn reload_fetch(&mut self) -> Fetch {
        if self.end.is_none() {
            self.start = self.now - self.span;
        }
        let id = self.next_id();
        self.pending_reload = Some(id);
        self.pending_older = None;
        self.loading_older = false;
        self.reloading = true;
        // The tail of the range before is over.
        self.tail += 1;
        self.live = if self.end.is_none() {
            Live::Connecting
        } else {
            Live::Off
        };
        Fetch {
            id,
            request: self.request(Page::Latest),
        }
    }

    /// Takes a reload's result. True when it is shown, and the tail and the
    /// counts should start over.
    pub fn apply_reload(&mut self, id: u64, result: Result<QueryOutput, String>) -> bool {
        if self.pending_reload != Some(id) {
            return false;
        }
        self.pending_reload = None;
        self.reloading = false;
        match result {
            Ok(out) => {
                self.error = None;
                self.counts = None;
                self.take_first(out);
                true
            }
            Err(message) => {
                self.error = Some(message);
                if self.live == Live::Connecting {
                    self.live = Live::Failed("the query failed".to_string());
                }
                false
            }
        }
    }

    /// A live tail from the newest event on, and the id its pages carry.
    pub fn start_tail(&mut self) -> (u64, TailRequest) {
        self.tail += 1;
        self.live = Live::Connecting;
        let request = TailRequest {
            query: self.query.clone(),
            start: at(self.start),
            limit: self.limit,
            after: self.newest.clone(),
            columns: self.named_columns.clone(),
        };
        (self.tail, request)
    }

    pub fn pause(&mut self) {
        self.tail += 1;
        self.live = Live::Paused;
    }

    /// Takes a page of the live tail: its events go in by time, so a late
    /// one lands below newer ones. At the top with no detail open, the view
    /// stays at the top and shows them; anywhere else it stays on the event
    /// it was on.
    pub fn apply_tail_page(&mut self, tail: u64, page: TailPage) {
        if tail != self.tail {
            return;
        }
        self.live = Live::On;
        for w in page.warnings {
            if !self.warnings.contains(&w) {
                self.warnings.push(w);
            }
        }
        if page.cursor.is_some() {
            self.newest = page.cursor;
        }
        if page.rows.is_empty() {
            return;
        }
        let order: Vec<Option<usize>> = self
            .columns
            .iter()
            .map(|c| page.columns.iter().position(|p| p.name == c.name))
            .collect();
        let same = order.iter().enumerate().all(|(i, p)| *p == Some(i))
            && page.columns.len() == self.columns.len();
        let mut incoming: Vec<Event> = page
            .rows
            .into_iter()
            .zip(page.display)
            .rev()
            .map(|(values, display)| {
                if same {
                    return self.event(values, display);
                }
                let pick = |i: &Option<usize>| i.and_then(|i| values.get(i).cloned());
                let names = |i: &Option<usize>| i.and_then(|i| display.get(i).cloned().flatten());
                self.event(
                    order
                        .iter()
                        .map(|i| pick(i).unwrap_or(Value::Null))
                        .collect(),
                    order.iter().map(names).collect(),
                )
            })
            .collect();
        // Newest first; a stable sort keeps the later of two at the same time on top.
        incoming.sort_by(|a, b| b.at.cmp(&a.at));
        self.merge(incoming);
    }

    /// Merges newer-first `incoming` into the events.
    fn merge(&mut self, incoming: Vec<Event>) {
        let pinned = self.selected == 0 && self.offset.get() == 0 && !self.detail;
        let old = std::mem::take(&mut self.events);
        let (selected, offset) = (self.selected, self.offset.get());
        let mut merged = Vec::with_capacity(old.len() + incoming.len());
        let mut new = incoming.into_iter().peekable();
        let mut moved = (selected, offset);
        for (i, event) in old.into_iter().enumerate() {
            while new.peek().is_some_and(|n| n.at >= event.at) {
                merged.extend(new.next());
            }
            if i == selected {
                moved.0 = merged.len();
            }
            if i == offset {
                moved.1 = merged.len();
            }
            merged.push(event);
        }
        merged.extend(new);
        self.events = merged;
        if !pinned {
            self.selected = moved.0;
            self.offset.set(moved.1);
        }
        if self.events.len() > MAX_EVENTS {
            self.events.truncate(MAX_EVENTS);
            self.older = None;
            self.dropped = true;
            self.selected = self.selected.min(MAX_EVENTS - 1);
        }
    }

    pub fn tail_ended(&mut self, tail: u64, message: String) {
        if tail == self.tail {
            self.live = Live::Failed(message);
        }
    }

    /// The counts over the range, in about a bucket per column of the strip.
    pub fn counts_fetch(&mut self) -> CountsFetch {
        let id = self.next_id();
        self.pending_counts = Some(id);
        let columns = match self.strip.get().width {
            0 => self.width_hint,
            w => w,
        };
        CountsFetch {
            id,
            query: self.query.clone(),
            start: at(self.start),
            end: self.end.map(at),
            buckets: i64::from(columns.max(1)),
        }
    }

    pub fn apply_counts(&mut self, id: u64, result: Result<Option<Counts>, String>) {
        if self.pending_counts != Some(id) {
            return;
        }
        self.pending_counts = None;
        match result {
            Ok(counts) => {
                self.counts = counts;
                self.counts_error = None;
                self.counts_failures = 0;
            }
            Err(message) => {
                self.counts_error = Some(message);
                self.counts_failures = self.counts_failures.saturating_add(1);
            }
        }
    }

    /// When to count again, while the tail keeps the range growing: as the
    /// series explorer refreshes a chart of the same step.
    pub fn counts_wait(&self) -> Option<Duration> {
        if !self.following() {
            return None;
        }
        let step = self.counts.as_ref().map_or(60, |c| c.step_seconds);
        Some(live::live_interval(step, self.counts_failures, &self.query))
    }

    /// The selected event as one JSON object keyed by column, plus `names`,
    /// as `--follow --json` prints events.
    pub fn event_json(&self) -> Option<String> {
        let event = self.selected_event()?;
        let mut object = Map::new();
        let mut names = Map::new();
        for (i, column) in self.columns.iter().enumerate() {
            let value = event.values.get(i).cloned().unwrap_or(Value::Null);
            object.insert(column.name.clone(), value);
            if let Some(Some(name)) = event.display.get(i) {
                names.insert(column.name.clone(), Value::from(name.clone()));
            }
        }
        object.insert("names".to_string(), Value::Object(names));
        serde_json::to_string_pretty(&Value::Object(object)).ok()
    }

    /// The next of `RANGES` longer than the range asked for, ending now.
    fn next_range(&mut self) {
        let span = match self.end {
            Some(end) => end - self.start,
            None => self.span,
        };
        self.span = RANGES
            .iter()
            .copied()
            .find(|&r| r > span)
            .unwrap_or(RANGES[0]);
        self.end = None;
    }

    fn select(&mut self, index: usize) -> Action {
        let index = index.min(self.events.len().saturating_sub(1));
        if index == self.selected {
            return Action::None;
        }
        self.selected = index;
        self.detail_scroll = 0;
        Action::Redraw
    }

    /// Down a row; past the last, the events before it.
    fn down(&mut self, by: usize) -> Action {
        let last = self.events.len().saturating_sub(1);
        if self.selected == last && self.older.is_some() {
            return Action::LoadOlder;
        }
        self.select(self.selected.saturating_add(by))
    }

    fn page(&self) -> usize {
        usize::from(self.table.get().height.max(1))
    }

    fn scroll_detail(&mut self, by: i32) -> Action {
        let max = self.detail_max.get();
        let to = (i32::from(self.detail_scroll) + by).clamp(0, i32::from(max)) as u16;
        if to == self.detail_scroll {
            return Action::None;
        }
        self.detail_scroll = to;
        Action::Redraw
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        self.notice = None;
        if self.show_help {
            self.show_help = false;
            return Action::Redraw;
        }
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Esc if self.detail => {
                self.detail = false;
                Action::Redraw
            }
            KeyCode::Esc => Action::Quit,
            KeyCode::Char('?') => {
                self.show_help = true;
                Action::Redraw
            }
            KeyCode::Char('d') if ctrl => self.down(self.page() / 2),
            KeyCode::Char('u') if ctrl => {
                self.select(self.selected.saturating_sub(self.page() / 2))
            }
            KeyCode::Char('j') | KeyCode::Down => self.down(1),
            KeyCode::Char('k') | KeyCode::Up => self.select(self.selected.saturating_sub(1)),
            KeyCode::PageDown => self.down(self.page()),
            KeyCode::PageUp => self.select(self.selected.saturating_sub(self.page())),
            KeyCode::Char('g') | KeyCode::Home => self.select(0),
            KeyCode::Char('G') | KeyCode::End => self.select(usize::MAX),
            KeyCode::Enter if !self.events.is_empty() => {
                self.detail = !self.detail;
                self.detail_scroll = 0;
                Action::Redraw
            }
            KeyCode::Char('J') if self.detail => self.scroll_detail(1),
            KeyCode::Char('K') if self.detail => self.scroll_detail(-1),
            KeyCode::Char('n') if self.older.is_some() => Action::LoadOlder,
            KeyCode::Char('f') if self.live_range() => {
                if self.following() {
                    Action::Pause
                } else {
                    Action::Resume
                }
            }
            KeyCode::Char('t') => {
                self.next_range();
                Action::Reload
            }
            KeyCode::Char('r') => Action::Reload,
            KeyCode::Char('y') if !self.events.is_empty() => Action::Copy,
            _ => Action::None,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Action {
        let at = Position::new(mouse.column, mouse.row);
        let in_detail = self.detail && self.detail_area.get().contains(at);
        let table = self.table.get();
        match mouse.kind {
            MouseEventKind::ScrollDown if in_detail => self.scroll_detail(WHEEL as i32),
            MouseEventKind::ScrollUp if in_detail => self.scroll_detail(-(WHEEL as i32)),
            MouseEventKind::ScrollDown if table.contains(at) => self.down(WHEEL),
            MouseEventKind::ScrollUp if table.contains(at) => {
                self.select(self.selected.saturating_sub(WHEEL))
            }
            MouseEventKind::Down(MouseButton::Left) if table.contains(at) => {
                let row = self.offset.get() + usize::from(mouse.row - table.y);
                if row >= self.events.len() {
                    // The line under the last event.
                    return if self.older.is_some() && row == self.events.len() {
                        Action::LoadOlder
                    } else {
                        Action::None
                    };
                }
                if row == self.selected {
                    self.detail = !self.detail;
                    self.detail_scroll = 0;
                    return Action::Redraw;
                }
                self.select(row)
            }
            _ => Action::None,
        }
    }
}

fn at(ts: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(ts, 0).unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::controllers::railql::{EnvironmentRef, HasMore, Range, ResultType, RowsOutput};
    use serde_json::json;

    /// 2026-12-01 13:00 UTC.
    pub(crate) const NOW: i64 = 1_796_130_000;

    pub(crate) fn columns() -> Vec<Column> {
        ["timestamp", "service", "level", "message"]
            .into_iter()
            .map(|name| Column {
                name: name.into(),
                kind: "text".into(),
            })
            .collect()
    }

    /// `HH:MM:SS` on 2026-12-01.
    pub(crate) fn ts(time: &str) -> String {
        format!("2026-12-01 {time}.000")
    }

    /// A row: its time (`HH:MM:SS`), level and message.
    pub(crate) fn row(time: &str, level: &str, message: &str) -> (Vec<Value>, Vec<Option<String>>) {
        (
            vec![
                json!(ts(time)),
                json!("svc-1"),
                json!(level),
                json!(message),
            ],
            vec![None, Some("api".into()), None, None],
        )
    }

    /// A page of `rows`, newest first, as the query returns it.
    pub(crate) fn rows_output(
        rows: Vec<(Vec<Value>, Vec<Option<String>>)>,
        older: Option<&str>,
    ) -> QueryOutput {
        let (values, display) = rows.into_iter().unzip();
        QueryOutput {
            query: "logs".into(),
            environment: EnvironmentRef {
                id: "env".into(),
                name: "production".into(),
            },
            range: Some(Range {
                start: String::new(),
                end: String::new(),
            }),
            result_type: ResultType::Rows,
            warnings: Vec::new(),
            series: None,
            rows: Some(RowsOutput {
                columns: columns(),
                rows: values,
                display,
                older_cursor: older.map(str::to_string),
                newer_cursor: Some("c-newest".into()),
                has_more: HasMore {
                    older: older.is_some(),
                    newer: false,
                },
            }),
            scalar: None,
        }
    }

    pub(crate) fn app_with(first: QueryOutput, end: Option<i64>) -> App {
        app_for("logs{service=api}", first, end)
    }

    /// The explorer on `query`'s first page, over the hour to `end` (to now
    /// and live when None), drawing times in UTC.
    pub(crate) fn app_for(query: &str, first: QueryOutput, end: Option<i64>) -> App {
        let mut app = App::new(AppInit {
            theme: Theme::default_theme(),
            query: query.into(),
            environment: "production".into(),
            start: NOW - 3600,
            end,
            now: NOW,
            width: 60,
            limit: 3,
            columns: Vec::new(),
            first,
        });
        app.utc = true;
        app
    }

    fn page(rows: Vec<(Vec<Value>, Vec<Option<String>>)>, cursor: &str) -> TailPage {
        let (rows, display) = rows.into_iter().unzip();
        TailPage {
            columns: columns(),
            rows,
            display,
            range_start: String::new(),
            warnings: Vec::new(),
            cursor: Some(cursor.into()),
        }
    }

    fn messages(app: &App) -> Vec<&str> {
        app.events
            .iter()
            .map(|e| e.values[3].as_str().unwrap())
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn three() -> QueryOutput {
        rows_output(
            vec![
                row("12:59:00", "info", "c"),
                row("12:58:00", "warn", "b"),
                row("12:57:00", "error", "a"),
            ],
            Some("c-older"),
        )
    }

    #[test]
    fn the_source_is_the_first_word() {
        assert_eq!(source("logs{level=error}"), "logs");
        assert_eq!(source("  http | where x"), "http");
        assert_eq!(
            source("-- slow ones\n-- really\nspans{kind=server}"),
            "spans"
        );
        assert_eq!(source("build_logs"), "build_logs");
        assert_eq!(source("(logs)"), "");
    }

    #[test]
    fn the_table_shows_the_sources_columns() {
        let cols = |names: &[&str]| -> Vec<Column> {
            names
                .iter()
                .map(|n| Column {
                    name: n.to_string(),
                    kind: "text".into(),
                })
                .collect()
        };
        let logs = cols(&["timestamp", "service", "deployment", "level", "message"]);
        assert_eq!(shown_columns("logs", &logs, false), vec![0, 1, 4]);
        // Named columns are all shown, and so is a source without defaults.
        assert_eq!(shown_columns("logs", &logs, true), vec![0, 1, 2, 3, 4]);
        assert_eq!(shown_columns("traces", &logs, false), vec![0, 1, 2, 3, 4]);
        let http = cols(&["timestamp", "path", "method", "http_status"]);
        assert_eq!(shown_columns("http", &http, false), vec![0, 2, 1, 3]);
    }

    #[test]
    fn times_read_as_clickhouse_writes_them() {
        assert_eq!(
            event_time(&json!("2026-12-01 13:00:00.250")),
            Some(NOW * 1000 + 250)
        );
        assert_eq!(event_time(&json!("2026-12-01T13:00:00Z")), Some(NOW * 1000));
        assert_eq!(event_time(&json!(12)), None);
    }

    #[test]
    fn the_first_page_is_shown_newest_first() {
        let a = app_with(three(), None);
        assert_eq!(messages(&a), ["c", "b", "a"]);
        assert_eq!(a.older.as_deref(), Some("c-older"));
        assert_eq!(a.live, Live::Connecting);
        assert_eq!(a.shown, vec![0, 1, 3]);
        assert_eq!(a.level, Some(2));
        let (_, tail) = app_with(three(), None).start_tail();
        assert_eq!(tail.after.as_deref(), Some("c-newest"));
        assert_eq!(tail.start.timestamp(), NOW - 3600);

        let fixed = app_with(three(), Some(NOW - 600));
        assert_eq!(fixed.live, Live::Off);
        assert!(!fixed.following());
    }

    #[test]
    fn older_pages_go_below() {
        let mut a = app_with(three(), Some(NOW));
        let f = a.older_fetch().unwrap();
        assert_eq!(f.request.page, Page::Before("c-older".into()));
        assert_eq!(f.request.end.map(|e| e.timestamp()), Some(NOW));
        assert!(a.older_fetch().is_none(), "one at a time");
        a.apply_older(
            f.id,
            Ok(rows_output(vec![row("12:56:00", "info", "z")], None)),
        );
        assert_eq!(messages(&a), ["c", "b", "a", "z"]);
        assert_eq!(a.older, None, "the start of the range");
        assert!(a.older_fetch().is_none());
        assert_eq!(a.handle_key(key(KeyCode::Char('n'))), Action::None);
    }

    #[test]
    fn a_failed_page_can_be_tried_again() {
        let mut a = app_with(three(), Some(NOW));
        let f = a.older_fetch().unwrap();
        a.apply_older(f.id, Err("timed out".into()));
        assert_eq!(a.error.as_deref(), Some("timed out"));
        assert_eq!(a.older.as_deref(), Some("c-older"));
        assert!(!a.loading_older);
        assert!(a.older_fetch().is_some());
    }

    #[test]
    fn down_past_the_last_event_loads_older() {
        let mut a = app_with(three(), None);
        assert_eq!(a.handle_key(key(KeyCode::Char('j'))), Action::Redraw);
        assert_eq!(a.handle_key(key(KeyCode::Char('G'))), Action::Redraw);
        assert_eq!(a.selected, 2);
        assert_eq!(a.handle_key(key(KeyCode::Char('j'))), Action::LoadOlder);
        assert_eq!(a.handle_key(key(KeyCode::Char('g'))), Action::Redraw);
        assert_eq!(a.selected, 0);
        assert_eq!(a.handle_key(key(KeyCode::Char('k'))), Action::None);
    }

    #[test]
    fn at_the_top_new_events_show_above() {
        let mut a = app_with(three(), None);
        let (tail, _) = a.start_tail();
        a.apply_tail_page(
            tail,
            page(
                vec![row("12:59:30", "info", "d"), row("12:59:40", "info", "e")],
                "c-1",
            ),
        );
        assert_eq!(messages(&a), ["e", "d", "c", "b", "a"]);
        assert_eq!(a.selected, 0);
        assert_eq!(a.live, Live::On);
        assert_eq!(a.start_tail().1.after.as_deref(), Some("c-1"));
    }

    #[test]
    fn a_late_event_goes_in_by_time_and_the_selection_stays_put() {
        let mut a = app_with(three(), None);
        let (tail, _) = a.start_tail();
        a.handle_key(key(KeyCode::Char('j')));
        assert_eq!(a.selected_event().unwrap().values[3], "b");
        a.apply_tail_page(
            tail,
            page(
                vec![
                    row("12:57:30", "info", "late"),
                    row("12:59:50", "info", "new"),
                ],
                "c-1",
            ),
        );
        assert_eq!(messages(&a), ["new", "c", "b", "late", "a"]);
        assert_eq!(a.selected_event().unwrap().values[3], "b");

        // With the detail open, the top doesn't follow new events either.
        let mut a = app_with(three(), None);
        let (tail, _) = a.start_tail();
        a.handle_key(key(KeyCode::Enter));
        a.apply_tail_page(tail, page(vec![row("12:59:50", "info", "new")], "c-1"));
        assert_eq!(a.selected_event().unwrap().values[3], "c");
    }

    #[test]
    fn a_stopped_tails_pages_are_ignored() {
        let mut a = app_with(three(), None);
        let (old, _) = a.start_tail();
        assert_eq!(a.handle_key(key(KeyCode::Char('f'))), Action::Pause);
        a.pause();
        a.apply_tail_page(old, page(vec![row("12:59:50", "info", "new")], "c-1"));
        assert_eq!(messages(&a), ["c", "b", "a"]);
        assert_eq!(a.live, Live::Paused);
        assert_eq!(a.handle_key(key(KeyCode::Char('f'))), Action::Resume);
        let (tail, req) = a.start_tail();
        assert_eq!(req.after.as_deref(), Some("c-newest"));
        a.tail_ended(old, "gone".into());
        assert_eq!(a.live, Live::Connecting);
        a.tail_ended(tail, "5 live tails are already open".into());
        assert_eq!(a.live, Live::Failed("5 live tails are already open".into()));
        assert_eq!(a.handle_key(key(KeyCode::Char('f'))), Action::Resume);
    }

    #[test]
    fn a_long_tail_keeps_the_newest_events() {
        let mut a = app_with(three(), None);
        let (tail, _) = a.start_tail();
        let rows: Vec<_> = (0..MAX_EVENTS)
            .map(|i| {
                let (mut values, display) = row("12:59:59", "info", "x");
                values[0] = json!(format!("2026-12-01 13:00:{:02}.{:03}", i / 1000, i % 1000));
                (values, display)
            })
            .collect();
        a.apply_tail_page(tail, page(rows, "c-2"));
        assert_eq!(a.events.len(), MAX_EVENTS);
        assert!(a.dropped);
        assert_eq!(a.older, None);
    }

    #[test]
    fn t_runs_the_next_range_up_to_now() {
        let mut live = app_with(three(), None);
        live.now = NOW + 600;
        live.handle_key(key(KeyCode::Char('t')));
        let f = live.reload_fetch();
        assert_eq!(f.request.start.timestamp(), NOW + 600 - 6 * 3600);

        let mut a = app_with(three(), Some(NOW - 600));
        assert_eq!(a.handle_key(key(KeyCode::Char('t'))), Action::Reload);
        let f = a.reload_fetch();
        assert_eq!(f.request.start.timestamp(), NOW - 3600);
        assert_eq!(f.request.end, None);
        assert_eq!(f.request.page, Page::Latest);
        assert_eq!(a.live, Live::Connecting);
        assert!(a.reloading);
        // A stale result is dropped; the one asked for replaces the events.
        assert!(!a.apply_reload(f.id - 1, Ok(three())));
        assert!(a.apply_reload(
            f.id,
            Ok(rows_output(vec![row("12:59:59", "info", "only")], None))
        ));
        assert_eq!(messages(&a), ["only"]);
        assert!(!a.reloading);
    }

    #[test]
    fn counts_follow_the_strip_and_refresh_while_live() {
        let mut a = app_with(three(), None);
        a.strip.set(Rect::new(4, 3, 50, 4));
        let f = a.counts_fetch();
        assert_eq!(f.buckets, 50);
        assert_eq!(f.end, None);
        a.apply_counts(
            f.id,
            Ok(Some(Counts {
                step_seconds: 120,
                timestamps: vec![NOW - 120],
                series: Vec::new(),
            })),
        );
        assert!(a.counts.is_some());
        assert!(a.counts_wait().unwrap() >= Duration::from_secs(120));
        a.pause();
        assert_eq!(a.counts_wait(), None);
    }

    #[test]
    fn y_copies_the_event_as_follow_prints_it() {
        let mut a = app_with(three(), None);
        assert_eq!(a.handle_key(key(KeyCode::Char('y'))), Action::Copy);
        let json: Value = serde_json::from_str(&a.event_json().unwrap()).unwrap();
        assert_eq!(
            json,
            json!({
                "timestamp": "2026-12-01 12:59:00.000",
                "service": "svc-1",
                "level": "info",
                "message": "c",
                "names": { "service": "api" }
            })
        );
    }

    #[test]
    fn the_mouse_selects_and_opens() {
        let mut a = app_with(three(), Some(NOW));
        a.table.set(Rect::new(0, 10, 80, 8));
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(a.handle_mouse(click(11)), Action::Redraw);
        assert_eq!(a.selected, 1);
        assert_eq!(a.handle_mouse(click(11)), Action::Redraw);
        assert!(a.detail);
        // The line under the last event loads older ones.
        assert_eq!(a.handle_mouse(click(13)), Action::LoadOlder);
        assert_eq!(a.handle_mouse(click(14)), Action::None);
    }
}
