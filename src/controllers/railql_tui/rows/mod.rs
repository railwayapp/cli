//! `railway o11y query -i` on an event stream: its events newest first, a
//! strip of how many each step of the range holds, every column of the one
//! selected, older pages on demand, and new events as they arrive over a
//! live tail while the range ends at now.

mod app;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, sleep_until};

use crate::controllers::railql::{
    self, Counts, QueryOutput, Target,
    tail::{self, TailPage, TailRequest},
};
use crate::errors::RailwayError;
use crate::util::tui::Screen;

use super::{SETTLE, message, theme, when};
use app::{Action, App, AppInit, CountsFetch, Fetch};

/// What comes back to the event loop from the work it started.
enum Msg {
    Older(u64, Result<QueryOutput, String>),
    Reload(u64, Result<QueryOutput, String>),
    Counts(u64, Result<Option<Counts>, String>),
    TailPage(u64, TailPage),
    TailEnded(u64, String),
}

/// The live tail's task; dropping it stops the tail.
struct TailTask(JoinHandle<()>);

impl Drop for TailTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An error's message for the status line: one line.
fn error_message(err: anyhow::Error) -> String {
    match err.downcast::<RailwayError>() {
        Ok(err) => message(err),
        Err(err) => err
            .to_string()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

fn spawn_tail(
    target: &Arc<Target>,
    tx: &UnboundedSender<Msg>,
    (id, request): (u64, TailRequest),
) -> TailTask {
    let target = target.clone();
    let tx = tx.clone();
    TailTask(tokio::spawn(async move {
        let pages = tx.clone();
        let result = tail::follow(&target, &request, |page| {
            pages
                .send(Msg::TailPage(id, page))
                .map_err(|_| anyhow::anyhow!("the explorer closed"))
        })
        .await;
        let message = match result {
            Ok(()) => "The live tail ended".to_string(),
            Err(err) => error_message(err),
        };
        let _ = tx.send(Msg::TailEnded(id, message));
    }))
}

fn spawn_query(
    target: &Arc<Target>,
    tx: &UnboundedSender<Msg>,
    fetch: Fetch,
    msg: fn(u64, Result<QueryOutput, String>) -> Msg,
) {
    let target = target.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = railql::query(&target, &fetch.request)
            .await
            .map_err(message);
        let _ = tx.send(msg(fetch.id, result));
    });
}

fn spawn_counts(target: &Arc<Target>, tx: &UnboundedSender<Msg>, fetch: CountsFetch) {
    let target = target.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = railql::counts(&target, &fetch.query, fetch.start, fetch.end, fetch.buckets)
            .await
            .map_err(message);
        let _ = tx.send(Msg::Counts(fetch.id, result));
    });
}

pub struct Rows {
    pub target: Target,
    pub query: String,
    pub start: i64,
    pub end: Option<i64>,
    pub limit: i64,
    pub columns: Vec<String>,
    /// The first page, which showed the query gives events.
    pub first: QueryOutput,
}

/// Explores an event stream until it is closed.
pub async fn run(rows: Rows) -> anyhow::Result<()> {
    let Rows {
        target,
        query,
        start,
        end,
        limit,
        columns,
        first,
    } = rows;
    let width = crossterm::terminal::size().map_or(100, |(w, _)| w.saturating_sub(8));
    let mut app = App::new(AppInit {
        theme: theme(),
        query,
        environment: target.environment.name.clone(),
        start,
        end,
        now: Utc::now().timestamp(),
        width,
        limit,
        columns,
        first,
    });

    let target = Arc::new(target);
    let mut screen = Screen::enter()?;
    let terminal = &mut screen.terminal;
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let mut events = EventStream::new();
    let mut tail: Option<TailTask> = None;
    if app.live_range() {
        tail.replace(spawn_tail(&target, &tx, app.start_tail()));
    }
    // Counted once the strip is drawn and its width known.
    let mut counts_at = Some(Instant::now());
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
            Some(msg) = rx.recv() => {
                match msg {
                    Msg::Older(id, result) => app.apply_older(id, result),
                    Msg::Reload(id, result) => {
                        if app.apply_reload(id, result) {
                            if app.live_range() {
                                tail.replace(spawn_tail(&target, &tx, app.start_tail()));
                            }
                            counts_at = Some(Instant::now());
                        }
                    }
                    Msg::Counts(id, result) => {
                        app.apply_counts(id, result);
                        counts_at = app.counts_wait().map(|d| Instant::now() + d);
                    }
                    Msg::TailPage(id, page) => app.apply_tail_page(id, page),
                    Msg::TailEnded(id, message) => app.tail_ended(id, message),
                }
                dirty = true;
            }
            Some(Ok(event)) = events.next() => {
                let action = match event {
                    Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                        app.handle_key(key)
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    // A new width counts in new steps.
                    Event::Resize(_, _) => {
                        terminal.clear()?;
                        counts_at = Some(Instant::now() + SETTLE);
                        Action::Redraw
                    }
                    _ => Action::None,
                };
                match action {
                    Action::Quit => break,
                    Action::None => {}
                    Action::Redraw => dirty = true,
                    Action::LoadOlder => {
                        if let Some(fetch) = app.older_fetch() {
                            spawn_query(&target, &tx, fetch, Msg::Older);
                        }
                        dirty = true;
                    }
                    Action::Reload => {
                        tail.take();
                        counts_at = None;
                        spawn_query(&target, &tx, app.reload_fetch(), Msg::Reload);
                        dirty = true;
                    }
                    Action::Pause => {
                        tail.take();
                        app.pause();
                        dirty = true;
                    }
                    Action::Resume => {
                        tail.replace(spawn_tail(&target, &tx, app.start_tail()));
                        counts_at = Some(Instant::now());
                        dirty = true;
                    }
                    Action::Copy => {
                        if let Some(json) = app.event_json() {
                            app.notice = Some(match crate::util::clipboard::copy(&json) {
                                Ok(()) => "copied the event as JSON".to_string(),
                                Err(e) => format!("couldn't copy: {e}"),
                            });
                        }
                        dirty = true;
                    }
                }
            }
            _ = sleep_until(when(counts_at)), if counts_at.is_some() => {
                counts_at = None;
                spawn_counts(&target, &tx, app.counts_fetch());
            }
            // The range's end, and the strip's axis, move with now.
            _ = tick.tick(), if app.following() => dirty = true,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    drop(tail.take());
    Ok(())
}

#[cfg(test)]
mod tests;
