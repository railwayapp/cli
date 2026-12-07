//! `railway o11y query -i`: a full-screen explorer for a query's result.
//! Series: gauges draw as lines, Counters and distributions as stacked bars
//! of their per-step totals, one step over the range as a ranking and a
//! scalar as a big number. The range zooms and pans, the legend hides and
//! solos series, and a view that ends at now stays current the way the
//! dashboard's does: by running the query over its last few steps and
//! splicing them in. Event streams get a table of their own (`rows`).

mod app;
mod bars;
mod rows;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, sleep_until};

use crate::controllers::railql::{self, QueryOutput, ResultType, Target};
use crate::errors::RailwayError;
use crate::tui_theme::Theme;
use crate::util::tui::Screen;

use app::{Action, App, AppInit, Fetch};

/// How long the view has to stay put before its query runs, so a held key
/// or a drag runs it once.
const SETTLE: Duration = Duration::from_millis(250);

pub struct Explorer {
    pub target: Target,
    pub query: String,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    /// `--step`, for every run; otherwise each run's step follows the width.
    pub step: Option<i64>,
    /// For an event stream: how many events a page holds, and which columns.
    pub limit: i64,
    pub columns: Vec<String>,
}

/// The theme to draw with: the shared preference, greys under `NO_COLOR`,
/// and the terminal's own sixteen colours where truecolor is known not to
/// work (macOS Terminal).
fn theme() -> &'static Theme {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set("NO_COLOR") {
        return Theme::from_slug(Some("mono"));
    }
    if std::env::var("TERM_PROGRAM").is_ok_and(|p| p == "Apple_Terminal") {
        return Theme::from_slug(Some("terminal"));
    }
    Theme::load_preference()
}

/// A failed run's message for the status line: one line.
fn message(err: RailwayError) -> String {
    let text = err.json_message().unwrap_or_else(|| err.to_string());
    text.lines().next().unwrap_or_default().to_string()
}

type Done = (u64, Option<i64>, Result<QueryOutput, String>);

fn spawn(target: &Arc<Target>, tx: &mpsc::UnboundedSender<Done>, fetch: Fetch) {
    let target = target.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = railql::query(&target, &fetch.request)
            .await
            .map_err(message);
        let _ = tx.send((fetch.id, fetch.splice_from, result));
    });
}

/// An instant for a timer that may not be set; one that isn't never fires.
fn when(at: Option<Instant>) -> Instant {
    at.unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400))
}

/// Runs the query once and opens the explorer on its result: the chart for
/// series and numbers, the table for events. A refused query is an error
/// before anything is drawn, so it prints with its caret like any other.
pub async fn run(explorer: Explorer) -> anyhow::Result<()> {
    let Explorer {
        target,
        query,
        start,
        end,
        step,
        limit,
        columns,
    } = explorer;
    let width = crossterm::terminal::size().map_or(100, |(w, _)| w.saturating_sub(12));
    let mut app = App::new(AppInit {
        theme: theme(),
        query,
        environment: target.environment.name.clone(),
        start: start.timestamp(),
        end: end.map(|e| e.timestamp()),
        step,
        now: Utc::now().timestamp(),
        width,
        limit,
        columns,
    });

    let first = app.fetch();
    let out = railql::query(&target, &first.request).await?;
    if out.result_type == ResultType::Rows {
        return rows::run(rows::Rows {
            target,
            query: app.query,
            start: first.request.start.timestamp(),
            end: first.request.end.map(|e| e.timestamp()),
            limit,
            columns: first.request.columns,
            first: out,
        })
        .await;
    }
    app.apply(first.id, None, Ok(out));

    let target = Arc::new(target);
    let mut screen = Screen::enter()?;
    let terminal = &mut screen.terminal;
    let (tx, mut rx) = mpsc::unbounded_channel::<Done>();
    let mut events = EventStream::new();
    let mut settle_at: Option<Instant> = None;
    let mut live_at = app.live_wait().map(|d| Instant::now() + d);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut dirty = true;

    loop {
        app.now = Utc::now().timestamp();
        if dirty {
            terminal.draw(|f| ui::render(&app, f))?;
            dirty = false;
        }
        tokio::select! {
            Some((id, splice_from, result)) = rx.recv() => {
                if app.apply(id, splice_from, result) == Action::Fetch {
                    spawn(&target, &tx, app.fetch());
                }
                live_at = app.live_wait().map(|d| Instant::now() + d);
                dirty = true;
            }
            Some(Ok(event)) = events.next() => {
                let action = match event {
                    Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                        app.handle_key(key)
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    // A new width is a new step.
                    Event::Resize(_, _) => {
                        terminal.clear()?;
                        Action::Fetch
                    }
                    _ => Action::None,
                };
                match action {
                    Action::Quit => break,
                    Action::Fetch => {
                        settle_at = Some(Instant::now() + SETTLE);
                        live_at = None;
                        dirty = true;
                    }
                    Action::Redraw => dirty = true,
                    Action::None => {}
                }
            }
            _ = sleep_until(when(settle_at)), if settle_at.is_some() => {
                settle_at = None;
                spawn(&target, &tx, app.fetch());
                dirty = true;
            }
            _ = sleep_until(when(live_at)), if live_at.is_some() && !app.loading => {
                live_at = None;
                spawn(&target, &tx, app.live_fetch());
                dirty = true;
            }
            // The time axis moves with now.
            _ = tick.tick(), if app.view.following() => dirty = true,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
