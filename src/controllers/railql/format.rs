//! Formatting for RailQL results in a terminal: UCUM units, sparklines and
//! aligned tables.
//!
//! `format_ucum` is a port of `formatUcum` in `@railway/railql`, so a value
//! reads the same in the CLI as on the dashboard, except that the number and
//! a scaled unit are joined by a plain space rather than a non-breaking one.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BYTES: &[(f64, &str)] = &[
    (1125899906842624.0, "PiB"),
    (1099511627776.0, "TiB"),
    (1073741824.0, "GiB"),
    (1048576.0, "MiB"),
    (1024.0, "KiB"),
    (1.0, "B"),
];

const DURATION: &[(f64, &str)] = &[
    (86400.0, "d"),
    (3600.0, "h"),
    (60.0, "min"),
    (1.0, "s"),
    (1e-3, "ms"),
    (1e-6, "µs"),
    (1e-9, "ns"),
];

const SI: &[(f64, &str)] = &[(1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")];

/// The singular of the nouns RailQL counts in, for a value that reads 1.
fn singular(word: &str) -> &str {
    match word {
        "requests" => "request",
        "logs" => "log",
        "spans" => "span",
        "queries" => "query",
        "flows" => "flow",
        "packets" => "packet",
        "events" => "event",
        "cores" => "core",
        other => other,
    }
}

/// Fixed-point output with trailing zeros (and a bare point) dropped.
fn trim_zeros(fixed: String) -> String {
    if fixed.contains('.') {
        fixed
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        fixed
    }
}

/// Up to three significant digits, trailing zeros dropped. Below 1 the digit
/// count follows the magnitude, so 0.0003 reads 0.0003 rather than 0.
fn sig(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    let abs = n.abs();
    let digits = if abs >= 100.0 {
        0
    } else if abs >= 10.0 {
        1
    } else if abs >= 1.0 {
        2
    } else {
        (2 - abs.log10().floor() as i64).min(10) as usize
    };
    trim_zeros(format!("{n:.digits$}"))
}

fn scale(value: f64, ladder: &[(f64, &str)], join: &str) -> String {
    let abs = value.abs();
    let (div, suffix) = ladder
        .iter()
        .find(|(div, _)| abs >= *div)
        .unwrap_or(&ladder[ladder.len() - 1]);
    format!("{}{join}{suffix}", sig(value / div))
}

/// Splits a rate's per-time tail off a unit: `By/s` → `By` and `/s`, and
/// `{requests}/5/min` (a `rate per 5min`) → `{requests}` and `/5min`.
pub fn split_rate(unit: &str) -> (&str, String) {
    const TIME: &[&str] = &["ns", "us", "ms", "s", "min", "h", "d", "wk"];
    let Some((rest, time)) = unit.rsplit_once('/') else {
        return (unit, String::new());
    };
    if !TIME.contains(&time) {
        return (unit, String::new());
    }
    // An optional multiple: `{requests}/5/min`.
    if let Some((base, n)) = rest.rsplit_once('/') {
        if !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit() || c == '.')
            && n.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return (base, format!("/{n}{time}"));
        }
    }
    (rest, format!("/{time}"))
}

/// The word a plain count shows: "" for `1` and `{count}`, the annotation's
/// text for one like `{requests}`, None for any other unit.
fn count_word(base: &str) -> Option<&str> {
    if base == "1" || base.is_empty() || base == "{count}" {
        return Some("");
    }
    let inner = base.strip_prefix('{')?.strip_suffix('}')?;
    (!inner.is_empty() && !inner.contains(['{', '}'])).then_some(inner)
}

/// A unit as a label: annotations without their braces (`{requests}/s` →
/// `requests/s`), and `ratio` for the plain number `1`.
pub fn display_unit(unit: &str) -> String {
    if unit == "1" {
        return "ratio".to_string();
    }
    let (base, tail) = split_rate(unit);
    format!("{}{tail}", base.replace(['{', '}'], ""))
}

/// A value in its UCUM unit, scaled for people: `1.5 KiB/s`, `250 ms`,
/// `1.23k requests`. A gap or a non-finite value is `—`.
pub fn format_ucum(value: Option<f64>, unit: &str) -> String {
    let Some(value) = value.filter(|v| v.is_finite()) else {
        return "—".to_string();
    };
    let (base, tail) = split_rate(unit);
    match base {
        "%" => return format!("{}%{tail}", sig(value)),
        "By" | "B" => return format!("{}{tail}", scale(value, BYTES, " ")),
        "s" if !tail.is_empty() => return format!("{} s{tail}", sig(value)),
        "s" => return scale(value, DURATION, " "),
        _ => {}
    }
    let Some(word) = count_word(base) else {
        return format!("{} {}", sig(value), display_unit(unit));
    };
    let number = if value.abs() >= 1000.0 {
        scale(value, SI, "")
    } else {
        sig(value)
    };
    if word.is_empty() {
        return format!("{number}{tail}");
    }
    let noun = if number == "1" { singular(word) } else { word };
    format!("{number} {noun}{tail}")
}

/// A duration in seconds as RailQL writes it: `30s`, `5min`, `2h`, `7d`.
pub fn format_seconds(seconds: i64) -> String {
    for (div, suffix) in [(86400, "d"), (3600, "h"), (60, "min")] {
        if seconds >= div && seconds % div == 0 {
            return format!("{}{suffix}", seconds / div);
        }
    }
    format!("{seconds}s")
}

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// One character per bucket of `values`, at most `width` of them. A bucket
/// is the mean of its points; a bucket of gaps is a space. Scaled to the
/// series' own range, so a flat line reads flat whatever its level.
pub fn sparkline(values: &[Option<f64>], width: usize) -> String {
    if values.is_empty() || width == 0 {
        return String::new();
    }
    let buckets = values.len().min(width);
    let means: Vec<Option<f64>> = (0..buckets)
        .map(|b| {
            let from = b * values.len() / buckets;
            let to = ((b + 1) * values.len() / buckets).max(from + 1);
            let points: Vec<f64> = values[from..to].iter().flatten().copied().collect();
            (!points.is_empty()).then(|| points.iter().sum::<f64>() / points.len() as f64)
        })
        .collect();
    let present = means.iter().flatten();
    let min = present.clone().copied().fold(f64::INFINITY, f64::min);
    let max = present.copied().fold(f64::NEG_INFINITY, f64::max);
    means
        .iter()
        .map(|m| match m {
            None => ' ',
            Some(_) if max <= min => {
                if max == 0.0 {
                    BARS[0]
                } else {
                    BARS[3]
                }
            }
            Some(v) => {
                let i = ((v - min) / (max - min) * (BARS.len() - 1) as f64).round() as usize;
                BARS[i.min(BARS.len() - 1)]
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    Left,
    Right,
}

/// A plain-text table: a header row and aligned columns, two spaces apart.
pub struct Table {
    pub headers: Vec<String>,
    pub align: Vec<Align>,
    pub rows: Vec<Vec<String>>,
    /// Columns that give way only when nothing else can (a timestamp).
    pub keep: Vec<usize>,
}

/// `s` cut to `width` display columns, ending in `…` when cut.
pub fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width - 1 {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

impl Table {
    pub fn new(headers: Vec<String>, align: Vec<Align>) -> Self {
        Self {
            headers,
            align,
            rows: Vec::new(),
            keep: Vec::new(),
        }
    }

    /// The column widths: each column's widest cell. With `max_width`, the
    /// columns give way until the row fits: first every column but the last
    /// (ids, names) down to 12, widest first, then the last (usually the
    /// message, the one people read) down to 8, then the rest down to 8, and
    /// the `keep` columns only at the very end.
    pub fn widths(&self, max_width: Option<usize>) -> Vec<usize> {
        let mut widths: Vec<usize> = self.headers.iter().map(|h| h.width()).collect();
        for row in &self.rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.width());
            }
        }
        let Some(max_width) = max_width.filter(|w| *w > 0) else {
            return widths;
        };
        let gaps = 2 * widths.len().saturating_sub(1);
        let mut total: usize = widths.iter().sum::<usize>() + gaps;
        let last = widths.len().saturating_sub(1);
        let others: Vec<usize> = (0..last).filter(|i| !self.keep.contains(i)).collect();
        let kept: Vec<usize> = (0..last).filter(|i| self.keep.contains(i)).collect();
        for (columns, floor) in [
            (others.clone(), 12),
            (vec![last], 8),
            (others, 8),
            (kept, 8),
        ] {
            let mut order = columns;
            order.sort_by_key(|i| std::cmp::Reverse(widths[*i]));
            for i in order {
                if total <= max_width {
                    return widths;
                }
                let cut = (total - max_width).min(widths[i].saturating_sub(floor));
                widths[i] -= cut;
                total -= cut;
            }
        }
        widths
    }

    /// Renders the table. `max_width` truncates cells to fit a terminal;
    /// `style` colours a cell after it is padded (column, raw text, padded).
    pub fn render(
        &self,
        max_width: Option<usize>,
        header_style: impl Fn(&str) -> String,
        style: impl Fn(usize, &str, String) -> String,
    ) -> String {
        let widths = self.widths(max_width);
        let mut out = vec![line(
            &widths,
            &self.align,
            &self.headers,
            true,
            |_, _, padded| header_style(&padded),
        )];
        out.extend(
            self.rows
                .iter()
                .map(|row| line(&widths, &self.align, row, true, &style)),
        );
        out.join("\n")
    }
}

/// One table line: each cell padded to its column's width, two spaces apart.
/// With `cut`, a cell wider than its column is truncated; without, it runs
/// over and pushes the rest of its line along.
pub fn line(
    widths: &[usize],
    align: &[Align],
    cells: &[String],
    cut: bool,
    style: impl Fn(usize, &str, String) -> String,
) -> String {
    let last = cells.len().saturating_sub(1);
    cells
        .iter()
        .enumerate()
        .map(|(i, cell)| {
            let width = widths.get(i).copied().unwrap_or(0);
            let text = if cut {
                truncate(cell, width)
            } else {
                cell.clone()
            };
            let fill = width.saturating_sub(text.width());
            let padded = match align.get(i).copied().unwrap_or(Align::Left) {
                Align::Right => format!("{}{text}", " ".repeat(fill)),
                // No trailing spaces after the last column.
                Align::Left if i == last => text,
                Align::Left => format!("{text}{}", " ".repeat(fill)),
            };
            style(i, cell, padded)
        })
        .collect::<Vec<_>>()
        .join("  ")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The cases of `formatUcum.test.ts` in `@railway/railql`, with a plain
    // space where the dashboard uses a non-breaking one.
    #[test]
    fn small_values_keep_three_significant_digits() {
        assert_eq!(format_ucum(Some(0.0234), "1"), "0.0234");
        assert_eq!(format_ucum(Some(0.0003), "1"), "0.0003");
        assert_eq!(format_ucum(Some(0.00045), "{cores}"), "0.00045 cores");
        assert_eq!(format_ucum(Some(0.5), "%"), "0.5%");
        assert_eq!(format_ucum(Some(-0.0025), "1/s"), "-0.0025/s");
    }

    #[test]
    fn zero_and_larger_magnitudes() {
        assert_eq!(format_ucum(Some(0.0), "1"), "0");
        assert_eq!(format_ucum(Some(12.345), "1"), "12.3");
        assert_eq!(format_ucum(Some(123.456), "{count}"), "123");
        assert_eq!(format_ucum(Some(2500.0), "{count}"), "2.5k");
        assert_eq!(format_ucum(Some(1536.0), "By"), "1.5 KiB");
        assert_eq!(format_ucum(Some(1536.0), "By/s"), "1.5 KiB/s");
        assert_eq!(format_ucum(Some(3600.0), "s"), "1 h");
        assert_eq!(format_ucum(Some(0.0015), "s"), "1.5 ms");
        assert_eq!(format_ucum(None, "1"), "—");
        assert_eq!(format_ucum(Some(f64::NAN), "1"), "—");
    }

    #[test]
    fn annotations_read_as_words_singular_at_one() {
        assert_eq!(format_ucum(Some(35.0), "{requests}"), "35 requests");
        assert_eq!(format_ucum(Some(1.0), "{requests}"), "1 request");
        assert_eq!(format_ucum(Some(1.0), "{queries}"), "1 query");
        assert_eq!(format_ucum(Some(1.0), "{cores}"), "1 core");
        assert_eq!(format_ucum(Some(1.0), "{widget}"), "1 widget");
        assert_eq!(format_ucum(Some(1234.0), "{requests}"), "1.23k requests");
        assert_eq!(format_ucum(Some(0.5), "{logs}"), "0.5 logs");
    }

    #[test]
    fn rates_keep_their_tail() {
        assert_eq!(format_ucum(Some(12.5), "{requests}/s"), "12.5 requests/s");
        assert_eq!(format_ucum(Some(1.0), "{spans}/s"), "1 span/s");
        assert_eq!(format_ucum(Some(4.0), "{count}/min"), "4/min");
        assert_eq!(
            format_ucum(Some(300.0), "{requests}/5/min"),
            "300 requests/5min"
        );
        assert_eq!(
            format_ucum(Some(2500.0), "{requests}/wk"),
            "2.5k requests/wk"
        );
        assert_eq!(format_ucum(Some(3.0), "{count}/us"), "3/us");
        assert_eq!(format_ucum(Some(1536.0), "By/h"), "1.5 KiB/h");
        assert_eq!(format_ucum(Some(0.25), "s/s"), "0.25 s/s");
    }

    #[test]
    fn unknown_units_lose_their_braces() {
        assert_eq!(
            format_ucum(Some(0.5), "{logs}/{requests}"),
            "0.5 logs/requests"
        );
    }

    #[test]
    fn display_unit_reads_like_a_label() {
        assert_eq!(display_unit("1"), "ratio");
        assert_eq!(display_unit("{requests}"), "requests");
        assert_eq!(display_unit("{requests}/s"), "requests/s");
        assert_eq!(display_unit("{requests}/5/min"), "requests/5min");
        assert_eq!(display_unit("{requests}/wk"), "requests/wk");
        assert_eq!(display_unit("By/s"), "By/s");
        assert_eq!(display_unit(""), "");
    }

    #[test]
    fn seconds_read_as_railql_durations() {
        assert_eq!(format_seconds(30), "30s");
        assert_eq!(format_seconds(60), "1min");
        assert_eq!(format_seconds(90), "90s");
        assert_eq!(format_seconds(7200), "2h");
        assert_eq!(format_seconds(86400 * 7), "7d");
    }

    #[test]
    fn sparkline_scales_to_the_series() {
        let v = |xs: &[f64]| xs.iter().map(|x| Some(*x)).collect::<Vec<_>>();
        assert_eq!(
            sparkline(&v(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]), 8),
            "▁▂▃▄▅▆▇█"
        );
        assert_eq!(sparkline(&v(&[5.0, 5.0, 5.0]), 10), "▄▄▄");
        assert_eq!(sparkline(&v(&[0.0, 0.0]), 10), "▁▁");
        assert_eq!(sparkline(&[Some(1.0), None, Some(3.0)], 10), "▁ █");
        // Ten points into five columns: each column is a pair's mean.
        assert_eq!(
            sparkline(&v(&[0.0, 0.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]), 5)
                .chars()
                .count(),
            5
        );
    }

    #[test]
    fn table_aligns_and_fits_the_width() {
        let mut t = Table::new(
            vec!["service".into(), "value".into(), "message".into()],
            vec![Align::Left, Align::Right, Align::Left],
        );
        t.rows
            .push(vec!["api".into(), "1.5 KiB".into(), "short".into()]);
        t.rows.push(vec![
            "worker".into(),
            "12 B".into(),
            "a much longer message that will not fit".into(),
        ]);
        let plain = t.render(None, |s| s.to_string(), |_, _, s| s);
        assert_eq!(
            plain,
            "service    value  message\n\
             api      1.5 KiB  short\n\
             worker      12 B  a much longer message that will not fit"
        );
        let fitted = t.render(Some(30), |s| s.to_string(), |_, _, s| s);
        assert!(fitted.lines().all(|l| l.width() <= 30), "{fitted}");
        assert!(fitted.contains('…'), "{fitted}");
    }
}
