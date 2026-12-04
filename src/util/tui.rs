//! What the full-screen ratatui views share: taking the terminal over (raw
//! mode, the alternate screen, mouse capture) and giving it back, on a panic
//! too, and the labels under a time axis.

use std::io::{Stdout, stdout};
use std::panic;

use anyhow::Result;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

pub type Term = Terminal<CrosstermBackend<Stdout>>;

/// The terminal, taken over for a full-screen view. Dropping it gives the
/// terminal back.
pub struct Screen {
    pub terminal: Term,
}

impl Screen {
    pub fn enter() -> Result<Self> {
        let original_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            leave();
            original_hook(info);
        }));

        enable_raw_mode()?;
        // Raw mode plus the alternate screen means stderr writes land wherever
        // the cursor is and stay there until a full repaint, and an inquire
        // prompt can never complete. The flag makes `reporter::warn` hold its
        // tongue and every prompt helper fail fast for as long as this screen
        // is up.
        crate::util::prompt::set_terminal_owned(true);
        let screen = execute!(stdout(), EnterAlternateScreen, Hide, EnableMouseCapture)
            .map_err(anyhow::Error::from)
            .and_then(|()| Ok(Terminal::new(CrosstermBackend::new(stdout()))?))
            .and_then(|mut terminal| {
                terminal.clear()?;
                Ok(Self { terminal })
            });
        if screen.is_err() {
            leave();
        }
        screen
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        leave();
    }
}

fn leave() {
    let _ = execute!(stdout(), LeaveAlternateScreen, Show, DisableMouseCapture);
    let _ = disable_raw_mode();
    crate::util::prompt::set_terminal_owned(false);
}

/// `count + 1` labels evenly spread over `[start, end]` (unix seconds), in
/// local time.
pub fn time_labels(start: i64, end: i64, count: usize, format: &str) -> Vec<String> {
    let span = (end - start).max(1) as f64;
    let count = count.max(1);
    (0..=count)
        .map(|i| {
            let ts = start as f64 + span * i as f64 / count as f64;
            local_time(ts as i64, format)
        })
        .collect()
}

pub fn local_time(ts: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format(format).to_string())
        .unwrap_or_default()
}

/// A time format that tells the points of a range apart without saying
/// more than it needs: the time of day within a day, the date further out.
pub fn time_format(span_seconds: i64) -> &'static str {
    if span_seconds <= 86_400 {
        "%-I:%M %p"
    } else if span_seconds <= 3 * 86_400 {
        "%b %-d %-I %p"
    } else {
        "%b %-d"
    }
}
