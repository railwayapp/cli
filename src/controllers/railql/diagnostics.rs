//! RailQL diagnostics: what backboard says is wrong with a query, and where.
//!
//! A refused query comes back as a GraphQL error whose `extensions` carry
//! `code: RAILQL_QUERY_ERROR` and the `diagnostics` list; `railqlValidate`
//! returns the same objects as data. Offsets are JavaScript string indices
//! (UTF-16 code units), so they are converted before a caret is drawn.

use colored::Colorize;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

/// The GraphQL error code backboard puts on every refused RailQL query.
pub const QUERY_ERROR_CODE: &str = "RAILQL_QUERY_ERROR";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    /// Inclusive start, in UTF-16 code units into the query.
    pub start: usize,
    /// Exclusive end, in UTF-16 code units into the query.
    pub end: usize,
    /// `error` or `warning`.
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
}

/// A rewrite of the whole query that resolves the diagnostic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    pub title: String,
    pub query: String,
}

impl Diagnostic {
    pub fn is_error(&self) -> bool {
        self.severity != "warning"
    }
}

/// The diagnostics of a GraphQL error's `extensions`, if it is a RailQL one.
pub fn from_extensions(
    extensions: Option<&std::collections::HashMap<String, serde_json::Value>>,
) -> Option<Vec<Diagnostic>> {
    let extensions = extensions?;
    if extensions.get("code").and_then(|c| c.as_str()) != Some(QUERY_ERROR_CODE) {
        return None;
    }
    let diagnostics = extensions.get("diagnostics")?.clone();
    serde_json::from_value(diagnostics).ok()
}

/// The byte offset of UTF-16 offset `index` in `s`, clamped to its length.
fn byte_offset(s: &str, index: usize) -> usize {
    let mut units = 0;
    for (byte, c) in s.char_indices() {
        if units >= index {
            return byte;
        }
        units += c.len_utf16();
    }
    s.len()
}

/// Renders every diagnostic, rustc style: the code and message, the query
/// line with a caret under the span, and the fix when there is one. Without
/// the query only the messages are printed.
pub fn render(query: Option<&str>, diagnostics: &[Diagnostic]) -> String {
    if diagnostics.is_empty() {
        return "Invalid RailQL query".to_string();
    }
    diagnostics
        .iter()
        .map(|d| render_one(query, d))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_one(query: Option<&str>, d: &Diagnostic) -> String {
    let paint = |s: &str| {
        if d.is_error() {
            s.red().bold()
        } else {
            s.yellow().bold()
        }
    };
    let label = if d.is_error() { "error" } else { "warning" };
    let mut out = format!(
        "{}{}",
        paint(&format!("{label}[{}]", d.code)),
        format!(": {}", d.message).bold()
    );

    if let Some(query) = query {
        let start = byte_offset(query, d.start);
        let end = byte_offset(query, d.end.max(d.start)).max(start);
        // The line holding the start of the span; a span that runs past it
        // is underlined to the end of that line.
        let line_start = query[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = query[start..].find('\n').map_or(query.len(), |i| start + i);
        let line = &query[line_start..line_end];
        let underline_end = end.min(line_end);
        let pad = query[line_start..start].replace('\t', " ").width();
        let width = query[start..underline_end]
            .replace('\t', " ")
            .width()
            .max(1);
        let gutter = "  │ ".dimmed();
        out.push_str(&format!("\n{gutter}{}", line.replace('\t', " ")));
        out.push_str(&format!(
            "\n{gutter}{}{}",
            " ".repeat(pad),
            paint(&"^".repeat(width))
        ));
    }

    if let Some(fix) = &d.fix {
        out.push_str(&format!(
            "\n  {} {}: {}",
            "=".dimmed(),
            format!("fix ({})", fix.title).cyan(),
            fix.query
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diag(start: usize, end: usize) -> Diagnostic {
        Diagnostic {
            code: "E_SUM_OF_GAUGE".into(),
            message: "`sum` of a Gauge adds values that are not additive".into(),
            start,
            end,
            severity: "error".into(),
            details: None,
            fix: Some(Fix {
                title: "Use max".into(),
                query: "metric railway.cpu.limit | max".into(),
            }),
        }
    }

    fn plain(s: String) -> String {
        console::strip_ansi_codes(&s).into_owned()
    }

    #[test]
    fn caret_sits_under_the_span() {
        // The exact payload backboard returned for this query.
        let out = plain(render(
            Some("metric railway.cpu.limit | sum"),
            &[diag(27, 30)],
        ));
        assert_eq!(
            out,
            "error[E_SUM_OF_GAUGE]: `sum` of a Gauge adds values that are not additive\n  \
             │ metric railway.cpu.limit | sum\n  \
             │                            ^^^\n  \
             = fix (Use max): metric railway.cpu.limit | max"
        );
    }

    #[test]
    fn offsets_are_utf16_units() {
        // "é" is one UTF-16 unit but two bytes; "😀" is two units and four bytes.
        let query = "logs{\"café 😀\"} | sum";
        let start = "logs{\"café 😀\"} ".encode_utf16().count() + 2;
        let out = plain(render(Some(query), &[diag(start, start + 3)]));
        let lines: Vec<&str> = out.lines().collect();
        let caret_col = lines[2].find('^').unwrap();
        let sum_col = lines[1].find("sum").unwrap();
        // Same display column: the emoji is two columns wide, as on screen.
        assert_eq!(
            lines[2][..caret_col].width(),
            lines[1][..sum_col].width(),
            "{out}"
        );
    }

    #[test]
    fn multi_line_query_underlines_the_right_line() {
        let query = "(metric railway.memory.usage | sum)\n/ (metric railway.memory.limit | sum)";
        let start = query.find("limit | sum").unwrap() + "limit | ".len();
        let out = plain(render(Some(query), &[diag(start, start + 3)]));
        assert!(
            out.contains("│ / (metric railway.memory.limit | sum)"),
            "{out}"
        );
        assert!(!out.contains("│ (metric railway.memory.usage"), "{out}");
    }

    #[test]
    fn empty_span_still_gets_a_caret() {
        let out = plain(render(Some("metric"), &[diag(6, 6)]));
        assert!(out.contains("│       ^"), "{out}");
    }

    #[test]
    fn without_the_query_only_messages() {
        let out = plain(render(None, &[diag(0, 1)]));
        assert!(!out.contains('│'), "{out}");
        assert!(out.starts_with("error[E_SUM_OF_GAUGE]"));
    }

    #[test]
    fn reads_the_graphql_extensions() {
        let ext: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "code": "RAILQL_QUERY_ERROR",
                "diagnostics": [{
                    "code": "E_SUM_OF_GAUGE",
                    "message": "m",
                    "start": 27,
                    "end": 30,
                    "severity": "error",
                    "fix": {"title": "Use max", "query": "q"}
                }]
            }))
            .unwrap();
        let d = from_extensions(Some(&ext)).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].fix.as_ref().unwrap().title, "Use max");

        let other: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"code": "INTERNAL_SERVER_ERROR"})).unwrap();
        assert!(from_extensions(Some(&other)).is_none());
    }
}
