//! `--follow`: an event stream tailed over backboard's `railqlRows`
//! subscription.
//!
//! A tail sends the requested page first, then rows as they arrive, and
//! completes after 10 minutes. Every page's `cursors.newest` is the tail's
//! position, so when one completes the CLI subscribes again from the last
//! position with `older: 0` and the stream carries on without a gap or a
//! repeat. A row that lands late (a producer's clock, a span written when it
//! ends) comes in a later page, older than rows already sent.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

use super::{Column, Target, Warning, diagnostics, enum_name, iso};
use crate::{
    client::ensure_valid_token,
    config::Configs,
    errors::RailwayError,
    gql::subscriptions::{self, railql_rows},
    subscription::subscribe_graphql_internal,
};

/// What backboard's own polls read past a tail's position; a resubscription
/// asks for as much. More than that arrives as the new tail catches up.
const RESUME_ROWS: i64 = 1000;

/// The code on the error backboard refuses a tail with when the account has
/// as many open as it may.
const TAIL_LIMIT_CODE: &str = "RAILQL_TAIL_LIMIT";

/// Codes that another try cannot change, besides the tail limit.
const FINAL_CODES: [&str; 2] = [diagnostics::QUERY_ERROR_CODE, "RAILQL_NOT_ENABLED"];

#[derive(Clone, Debug)]
pub struct TailRequest {
    pub query: String,
    /// The range's start; it always ends at now.
    pub start: DateTime<Utc>,
    /// Rows in the first page.
    pub limit: i64,
    /// Start after a previous result's cursor rather than with the newest rows.
    pub after: Option<String>,
    pub columns: Vec<String>,
}

/// How hard to retry a tail that failed.
#[derive(Clone, Copy, Debug)]
struct Retry {
    /// Failures in a row before following gives up.
    attempts: u32,
    min_delay: Duration,
    max_delay: Duration,
    /// A tail that completes sooner than this waits `min_delay` before the
    /// next, so a server that ends tails at once is not asked again in a loop.
    min_lifetime: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 5,
            min_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            min_lifetime: Duration::from_secs(30),
        }
    }
}

/// One page of a tail, oldest row first.
#[derive(Debug, PartialEq)]
pub struct TailPage {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// Aligned to `rows`: each value's human name, None when it reads as is.
    pub display: Vec<Vec<Option<String>>>,
    pub range_start: String,
    pub warnings: Vec<Warning>,
    /// The tail's position after this page: `--after` it to resume.
    pub cursor: Option<String>,
}

impl TailPage {
    fn new(page: railql_rows::RailqlRowsRailqlRows) -> Self {
        // Backboard sends a page newest first; a tail reads oldest first.
        let (rows, display) = page
            .rows
            .into_iter()
            .rev()
            .map(|row| {
                (
                    row.values
                        .into_iter()
                        .map(|v| v.unwrap_or(Value::Null))
                        .collect(),
                    row.display,
                )
            })
            .unzip();
        Self {
            columns: page
                .columns
                .into_iter()
                .map(|c| Column {
                    name: c.name,
                    kind: enum_name(&c.type_).to_lowercase(),
                })
                .collect(),
            rows,
            display,
            range_start: iso(&page.range_start),
            warnings: page
                .warnings
                .into_iter()
                .map(|w| Warning {
                    code: w.code,
                    message: w.message,
                    details: w.details,
                })
                .collect(),
            cursor: page.cursors.newest,
        }
    }

    /// The rows as `--follow --json` prints them, one object per line.
    pub fn json_rows(&self) -> impl Iterator<Item = JsonRow<'_>> {
        self.rows
            .iter()
            .zip(&self.display)
            .map(|(values, display)| JsonRow {
                columns: &self.columns,
                values,
                display,
            })
    }
}

/// A row as an object keyed by column, in column order, plus `names`: the
/// human name of each value that has one (a service id's service name).
pub struct JsonRow<'a> {
    columns: &'a [Column],
    values: &'a [Value],
    display: &'a [Option<String>],
}

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.columns.len() + 1))?;
        for (column, value) in self.columns.iter().zip(self.values) {
            map.serialize_entry(&column.name, value)?;
        }
        let names: serde_json::Map<String, Value> = self
            .columns
            .iter()
            .zip(self.display)
            .filter_map(|(column, name)| Some((column.name.clone(), Value::from(name.clone()?))))
            .collect();
        map.serialize_entry("names", &names)?;
        map.end()
    }
}

/// Follows a Rows query until the caller stops or it fails for good, calling
/// `on_page` with each page. An error from `on_page` stops it and is returned.
pub async fn follow(
    target: &Target,
    req: &TailRequest,
    on_page: impl FnMut(TailPage) -> Result<()>,
) -> Result<()> {
    follow_with(
        &target.environment.id,
        req,
        Retry::default(),
        |vars| async {
            // A tail can outlive the access token it started with.
            if let Ok(mut configs) = Configs::new() {
                let _ = ensure_valid_token(&mut configs).await;
            }
            subscribe_graphql_internal::<subscriptions::RailqlRows>(vars).await
        },
        on_page,
    )
    .await
}

/// The variables for a tail: the newest rows, or the rows after a cursor.
fn variables(
    environment_id: &str,
    req: &TailRequest,
    cursor: Option<&str>,
    first: bool,
) -> railql_rows::Variables {
    let (older, newer) = match (cursor, first) {
        (None, _) => (req.limit, 0),
        (Some(_), true) => (0, req.limit),
        (Some(_), false) => (0, RESUME_ROWS),
    };
    railql_rows::Variables {
        environment_id: environment_id.to_string(),
        query: req.query.clone(),
        start_date: req.start,
        rows: Some(railql_rows::RailqlRowsInput {
            cursor: cursor.map(str::to_string),
            older: Some(older),
            newer: Some(newer),
            columns: (!req.columns.is_empty()).then(|| req.columns.clone()),
        }),
    }
}

/// How one subscription ended.
enum Ended {
    /// It completed: its 10 minutes are up.
    Completed,
    /// The connection failed or dropped.
    Dropped(anyhow::Error),
    /// Backboard refused or ended the tail with an error. The bool says
    /// whether another tail could do better.
    Refused(RailwayError, bool),
    /// `on_page` failed.
    Stopped(anyhow::Error),
}

/// What a tail's errors mean: the query's diagnostics, the tail limit, or
/// backboard's message. The bool says whether trying again could help.
fn tail_error(query: &str, errors: &[graphql_client::Error]) -> (RailwayError, bool) {
    let Some(error) = errors.first() else {
        return (RailwayError::MissingResponseData, true);
    };
    if let Some(diagnostics) = diagnostics::from_extensions(error.extensions.as_ref()) {
        return (
            RailwayError::RailqlQuery {
                query: Some(query.to_string()),
                diagnostics,
            },
            false,
        );
    }
    let code = error
        .extensions
        .as_ref()
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str);
    if code == Some(TAIL_LIMIT_CODE) {
        return (RailwayError::RailqlTailLimit(error.message.clone()), false);
    }
    let retry = !code.is_some_and(|c| FINAL_CODES.contains(&c))
        && !error.message.to_lowercase().contains("not authorized");
    (RailwayError::GraphQLError(error.message.clone()), retry)
}

/// Reads one subscription to its end, passing on its pages and moving
/// `cursor` along. Returns how many pages it sent and how it ended.
async fn read<S>(
    mut stream: S,
    req: &TailRequest,
    cursor: &mut Option<String>,
    on_page: &mut impl FnMut(TailPage) -> Result<()>,
) -> (usize, Ended)
where
    S: Stream<
            Item = Result<
                graphql_client::Response<railql_rows::ResponseData>,
                graphql_ws_client::Error,
            >,
        > + Unpin,
{
    let mut pages = 0;
    while let Some(item) = stream.next().await {
        let response = match item {
            Ok(response) => response,
            Err(e) => return (pages, Ended::Dropped(e.into())),
        };
        if let Some(errors) = response.errors.filter(|e| !e.is_empty()) {
            let (err, retry) = tail_error(&req.query, &errors);
            return (pages, Ended::Refused(err, retry));
        }
        let Some(data) = response.data else {
            return (
                pages,
                Ended::Dropped(RailwayError::MissingResponseData.into()),
            );
        };
        let page = TailPage::new(data.railql_rows);
        if page.cursor.is_some() {
            cursor.clone_from(&page.cursor);
        }
        pages += 1;
        if let Err(e) = on_page(page) {
            return (pages, Ended::Stopped(e));
        }
    }
    (pages, Ended::Completed)
}

/// [`follow`] with the subscription and the retry policy passed in.
async fn follow_with<C, Fut, S>(
    environment_id: &str,
    req: &TailRequest,
    retry: Retry,
    mut connect: C,
    mut on_page: impl FnMut(TailPage) -> Result<()>,
) -> Result<()>
where
    C: FnMut(railql_rows::Variables) -> Fut,
    Fut: Future<Output = Result<S>>,
    S: Stream<
            Item = Result<
                graphql_client::Response<railql_rows::ResponseData>,
                graphql_ws_client::Error,
            >,
        > + Unpin,
{
    let mut cursor = req.after.clone();
    // Nothing has arrived yet: a refusal now is about the query or the
    // account, and is shown rather than retried.
    let mut first = true;
    let mut failures = 0;
    let mut delay = retry.min_delay;

    loop {
        let opened = Instant::now();
        let vars = variables(environment_id, req, cursor.as_deref(), first);
        let (pages, ended) = match connect(vars).await {
            Ok(stream) => read(stream, req, &mut cursor, &mut on_page).await,
            Err(e) => (0, Ended::Dropped(e)),
        };
        if pages > 0 {
            first = false;
            failures = 0;
            delay = retry.min_delay;
        }
        let err = match ended {
            Ended::Completed if pages > 0 => {
                if opened.elapsed() < retry.min_lifetime {
                    tokio::time::sleep(retry.min_delay).await;
                }
                continue;
            }
            Ended::Completed => anyhow!("The live tail ended before it sent anything"),
            Ended::Stopped(e) => return Err(e),
            Ended::Refused(e, retry) if first || !retry => return Err(e.into()),
            Ended::Refused(e, _) => e.into(),
            Ended::Dropped(e) => e,
        };
        failures += 1;
        if failures >= retry.attempts {
            return Err(err);
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(retry.max_delay);
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use serde_json::json;
    use unicode_width::UnicodeWidthStr;

    use super::*;
    use crate::controllers::railql::render::{self, Style};

    type Item =
        Result<graphql_client::Response<railql_rows::ResponseData>, graphql_ws_client::Error>;

    const NO_WAIT: Retry = Retry {
        attempts: 3,
        min_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        min_lifetime: Duration::ZERO,
    };

    fn request(after: Option<&str>) -> TailRequest {
        TailRequest {
            query: "logs{level=error}".into(),
            start: "2026-12-04T12:00:00Z".parse().unwrap(),
            limit: 50,
            after: after.map(str::to_string),
            columns: Vec::new(),
        }
    }

    /// A page as backboard sends it: newest first, at position `newest`.
    fn page(newest: &str, rows: &[(&str, &str)]) -> Item {
        Ok(serde_json::from_value(json!({
            "data": {
                "railqlRows": {
                    "columns": [
                        { "name": "timestamp", "type": "TEXT" },
                        { "name": "service", "type": "TEXT" },
                        { "name": "level", "type": "TEXT" },
                        { "name": "message", "type": "TEXT" }
                    ],
                    "rows": rows.iter().map(|(ts, msg)| json!({
                        "values": [ts, "svc-1", "error", msg],
                        "display": [null, "api", null, null]
                    })).collect::<Vec<_>>(),
                    "cursors": { "newest": newest },
                    "rangeStart": "2026-12-04T12:00:00.000Z",
                    "warnings": []
                }
            }
        }))
        .unwrap())
    }

    fn refused(message: &str, extensions: Value) -> Item {
        Ok(serde_json::from_value(json!({
            "data": null,
            "errors": [{ "message": message, "extensions": extensions }]
        }))
        .unwrap())
    }

    /// One subscription's script: its items, or a failure to connect.
    type Script = Result<Vec<Item>, String>;

    /// Follows `req` through scripted subscriptions. Returns the result, the
    /// `rows` variable each subscription was opened with, and the messages
    /// of the rows handed on, in order.
    async fn run(req: TailRequest, scripts: Vec<Script>) -> (Result<()>, Vec<Value>, Vec<String>) {
        let scripts = RefCell::new(VecDeque::from(scripts));
        let opened = RefCell::new(Vec::new());
        let mut seen = Vec::new();
        let result = follow_with(
            "env-1",
            &req,
            NO_WAIT,
            |vars| {
                let vars = serde_json::to_value(&vars).unwrap();
                opened.borrow_mut().push(vars["rows"].clone());
                let script = scripts
                    .borrow_mut()
                    .pop_front()
                    .expect("subscribed too often");
                async move { script.map(futures::stream::iter).map_err(|e| anyhow!(e)) }
            },
            |page| {
                seen.extend(page.rows.iter().map(|r| r[3].as_str().unwrap().to_string()));
                Ok(())
            },
        )
        .await;
        (result, opened.into_inner(), seen)
    }

    fn tail_limit() -> Item {
        refused(
            "5 live tails are already open on your account, the most at once. Close one, then resume.",
            json!({ "code": "RAILQL_TAIL_LIMIT", "limit": 5 }),
        )
    }

    #[tokio::test]
    async fn a_completed_tail_resumes_from_its_position() {
        let (result, opened, seen) = run(
            request(None),
            vec![
                Ok(vec![
                    page("c-1", &[("12:00:02", "two"), ("12:00:01", "one")]),
                    page("c-2", &[("12:00:03", "three")]),
                ]),
                Ok(vec![page("c-3", &[]), page("c-4", &[("12:00:04", "four")])]),
                Ok(vec![tail_limit()]),
            ],
        )
        .await;
        assert_eq!(seen, ["one", "two", "three", "four"]);
        assert_eq!(
            opened,
            [
                json!({ "older": 50, "newer": 0 }),
                json!({ "cursor": "c-2", "older": 0, "newer": 1000 }),
                json!({ "cursor": "c-4", "older": 0, "newer": 1000 }),
            ]
        );
        let err = result.unwrap_err();
        let err = err.downcast_ref::<RailwayError>().unwrap();
        assert!(matches!(err, RailwayError::RailqlTailLimit(_)), "{err}");
        assert_eq!(err.code(), "RAILQL_TAIL_LIMIT");
    }

    #[tokio::test]
    async fn after_a_cursor_the_first_page_is_what_came_since() {
        let (_, opened, _) = run(request(Some("c-0")), vec![Ok(vec![tail_limit()])]).await;
        assert_eq!(
            opened,
            [json!({ "cursor": "c-0", "older": 0, "newer": 50 })]
        );
    }

    #[tokio::test]
    async fn a_refused_query_is_shown_not_retried() {
        let diagnostics = json!([{
            "code": "E_STAGE_TYPE",
            "message": "Only rows can be tailed; this query returns series.",
            "start": 0, "end": 6, "severity": "error"
        }]);
        let (result, opened, _) = run(
            request(None),
            vec![Ok(vec![refused(
                "Only rows can be tailed; this query returns series.",
                json!({ "code": "RAILQL_QUERY_ERROR", "diagnostics": diagnostics }),
            )])],
        )
        .await;
        assert_eq!(opened.len(), 1);
        match result.unwrap_err().downcast::<RailwayError>().unwrap() {
            RailwayError::RailqlQuery { query, diagnostics } => {
                assert_eq!(query.as_deref(), Some("logs{level=error}"));
                assert_eq!(diagnostics[0].code, "E_STAGE_TYPE");
            }
            other => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn an_error_before_anything_arrived_is_not_retried() {
        let (result, opened, _) = run(
            request(None),
            vec![Ok(vec![refused("Environment not found", json!({}))])],
        )
        .await;
        assert_eq!(opened.len(), 1);
        assert_eq!(result.unwrap_err().to_string(), "Environment not found");
    }

    #[tokio::test]
    async fn a_failed_tail_is_tried_again_from_its_position() {
        let (result, opened, seen) = run(
            request(None),
            vec![
                Ok(vec![
                    page("c-1", &[("12:00:01", "one")]),
                    refused("This source took too long.", json!({})),
                ]),
                Err("connection refused".into()),
                Ok(vec![page("c-2", &[("12:00:02", "two")])]),
                Ok(vec![tail_limit()]),
            ],
        )
        .await;
        assert_eq!(seen, ["one", "two"]);
        assert_eq!(opened[1]["cursor"], "c-1");
        assert_eq!(opened[2]["cursor"], "c-1");
        assert_eq!(opened[3]["cursor"], "c-2");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn following_gives_up_after_failures_in_a_row() {
        let (result, opened, _) = run(
            request(None),
            vec![
                Err("connection refused".into()),
                Err("connection refused".into()),
                Err("connection refused".into()),
            ],
        )
        .await;
        assert_eq!(opened.len(), NO_WAIT.attempts as usize);
        assert_eq!(result.unwrap_err().to_string(), "connection refused");
    }

    #[tokio::test]
    async fn an_error_from_the_caller_stops_following() {
        let req = request(None);
        let result = follow_with(
            "env-1",
            &req,
            NO_WAIT,
            |_| async { Ok(futures::stream::iter(vec![page("c-1", &[])])) },
            |_| Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()),
        )
        .await;
        let err = result.unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::BrokenPipe)
        );
    }

    fn tail_page(rows: &[(&str, &str)]) -> TailPage {
        let Ok(response) = page("c", rows) else {
            unreachable!()
        };
        TailPage::new(response.data.unwrap().railql_rows)
    }

    #[test]
    fn json_rows_are_objects_keyed_by_column_with_names() {
        let p = tail_page(&[("12:00:02", "two"), ("12:00:01", "one")]);
        let lines: Vec<String> = p
            .json_rows()
            .map(|r| serde_json::to_string(&r).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                r#"{"timestamp":"12:00:01","service":"svc-1","level":"error","message":"one","names":{"service":"api"}}"#,
                r#"{"timestamp":"12:00:02","service":"svc-1","level":"error","message":"two","names":{"service":"api"}}"#,
            ]
        );
    }

    #[test]
    fn the_table_keeps_the_first_rows_columns() {
        let mut table = render::Tail::new(Style::PLAIN);
        assert_eq!(table.page(&tail_page(&[])), None);
        assert_eq!(
            table.page(&tail_page(&[("12:00:01", "one")])).unwrap(),
            "timestamp  service  level  message\n\
             12:00:01   api      error  one"
        );
        // Piped, a wider value runs over rather than being cut.
        assert_eq!(
            table
                .page(&tail_page(&[("2026-12-04 12:00:02", "two\nlines")]))
                .unwrap(),
            "2026-12-04 12:00:02  api      error  two ⏎ lines"
        );
    }

    #[test]
    fn on_a_terminal_the_table_fits_and_the_message_takes_the_rest() {
        let mut table = render::Tail::new(Style {
            tty: true,
            width: Some(40),
        });
        let first = table.page(&tail_page(&[("12:00:01", "one")])).unwrap();
        let first = console::strip_ansi_codes(&first).into_owned();
        assert!(first.starts_with("Following since "), "{first}");
        let long = "a message far longer than the rest of the line";
        let next = table.page(&tail_page(&[("12:00:02", long)])).unwrap();
        let next = console::strip_ansi_codes(&next).into_owned();
        assert_eq!(next.width(), 40, "{next}");
        assert!(
            next.contains("a message fa") && next.ends_with('…'),
            "{next}"
        );
    }
}
