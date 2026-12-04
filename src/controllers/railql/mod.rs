//! RailQL: one query language over an environment's metrics, logs, HTTP
//! requests, DNS queries, network flows, spans and traces.
//!
//! The `railql*` fields are on backboard's internal schema only, so every
//! call here goes to `/graphql/internal`. The `--json` output mirrors the
//! structured output of the hosted MCP server's `railql-query` and
//! `railql-validate` tools, so an agent sees one shape whichever it uses.

pub mod diagnostics;
pub mod format;
pub mod live;
pub mod render;
pub mod tail;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

use crate::{
    client::{internal_graphql_url, post_graphql},
    errors::RailwayError,
    gql::queries::{self, railql_query, railql_schema, railql_validate},
};

use self::diagnostics::Diagnostic;

/// The most rows one page may ask for, on either side of a cursor.
pub const MAX_ROWS: i64 = 5000;

/// Where queries run: one environment, through backboard's internal endpoint.
pub struct Target {
    pub client: reqwest::Client,
    /// `/graphql/internal`, derived from the configured backboard URL.
    pub url: String,
    pub environment: EnvironmentRef,
}

impl Target {
    pub fn new(client: reqwest::Client, backboard_url: &str, environment: EnvironmentRef) -> Self {
        Self {
            client,
            url: internal_graphql_url(backboard_url),
            environment,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct EnvironmentRef {
    pub id: String,
    pub name: String,
}

/// Which page of an event stream to read. Ignored for series and numbers.
#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    /// The newest rows in the range.
    Latest,
    /// The rows before a previous result's `olderCursor`.
    Before(String),
    /// The rows after a previous result's `newerCursor`.
    After(String),
}

#[derive(Clone, Debug)]
pub struct QueryRequest {
    pub query: String,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    /// None leaves it to backboard (about 300 points); 0 is one step over
    /// the whole range.
    pub step_seconds: Option<i64>,
    pub page: Page,
    pub limit: i64,
    pub columns: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ResultType {
    Series,
    Rows,
    Scalar,
}

/// What `railway observability query --json` prints.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueryOutput {
    pub query: String,
    pub environment: EnvironmentRef,
    /// The range read, after the retention clamp; null for a number.
    pub range: Option<Range>,
    pub result_type: ResultType,
    pub warnings: Vec<Warning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<SeriesOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<RowsOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scalar: Option<ScalarOutput>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Range {
    pub start: String,
    pub end: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Warning {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SeriesOutput {
    pub kind: String,
    /// UCUM unit of the values, e.g. `By`, `s`, `{requests}/s`.
    pub unit: String,
    pub step_seconds: i64,
    pub window_seconds: Option<i64>,
    /// Bucket starts in unix seconds.
    pub timestamps: Vec<i64>,
    pub series: Vec<SeriesEntry>,
    /// Label keys in the order backboard first gave them, for columns.
    #[serde(skip)]
    pub label_order: Vec<String>,
    /// Whether a graph of it that ends at now may stay current with a live
    /// tail (see `live`). The explorer's business, not the output's.
    #[serde(skip)]
    pub live_tail: bool,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct SeriesEntry {
    pub labels: BTreeMap<String, String>,
    /// Human names for the ids in `labels` (a service's name, a replica's
    /// region), where backboard has one.
    pub names: BTreeMap<String, String>,
    /// Aligned to `timestamps`; null is a gap; a distribution object for a
    /// Histogram.
    pub values: Vec<Value>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RowsOutput {
    pub columns: Vec<Column>,
    /// Tuples in `columns` order, newest first; ids are ids.
    pub rows: Vec<Vec<Value>>,
    /// Aligned to `rows`: each value's human name, null when it reads as is.
    pub display: Vec<Vec<Option<String>>>,
    pub older_cursor: Option<String>,
    pub newer_cursor: Option<String>,
    pub has_more: HasMore,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Column {
    pub name: String,
    /// `number`, `text` or `json`.
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct HasMore {
    pub older: bool,
    pub newer: bool,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ScalarOutput {
    pub value: f64,
    pub unit: String,
}

/// What `railway observability check --json` prints.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ValidateOutput {
    pub valid: bool,
    pub result_type: Option<ResultType>,
    pub kind: Option<String>,
    pub unit: Option<String>,
    pub keys: Option<Vec<String>>,
    pub window_seconds: Option<i64>,
    pub source: Option<String>,
    pub columns: Option<Vec<Column>>,
    pub canonical: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// The GraphQL name of a generated enum value: `Counter`, `NUMBER`, …
fn enum_name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn iso(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn result_type(name: &str) -> Option<ResultType> {
    match name {
        "SERIES" => Some(ResultType::Series),
        "ROWS" => Some(ResultType::Rows),
        "SCALAR" => Some(ResultType::Scalar),
        _ => None,
    }
}

/// Puts the query on a refused query's error, so it renders with a caret.
fn with_query(err: RailwayError, query: &str) -> RailwayError {
    match err {
        RailwayError::RailqlQuery { diagnostics, .. } => RailwayError::RailqlQuery {
            query: Some(query.to_string()),
            diagnostics,
        },
        other => other,
    }
}

/// The rows input for a page: what to ask backboard for. A cursor's own row
/// is at or before it, so a page before it asks for one more and drops it.
fn rows_input(req: &QueryRequest) -> railql_query::RailqlRowsInput {
    let columns = (!req.columns.is_empty()).then(|| req.columns.clone());
    let (cursor, older, newer) = match &req.page {
        Page::Latest => (None, req.limit, 0),
        Page::Before(c) => (Some(c.clone()), (req.limit + 1).min(MAX_ROWS), 0),
        Page::After(c) => (Some(c.clone()), 0, req.limit),
    };
    railql_query::RailqlRowsInput {
        cursor,
        older: Some(older),
        newer: Some(newer),
        columns,
    }
}

pub async fn query(target: &Target, req: &QueryRequest) -> Result<QueryOutput, RailwayError> {
    let vars = railql_query::Variables {
        environment_id: target.environment.id.clone(),
        query: req.query.clone(),
        start_date: req.start,
        end_date: req.end,
        step_seconds: req.step_seconds,
        rows: Some(rows_input(req)),
    };
    let data = post_graphql::<queries::RailqlQuery, _>(&target.client, &target.url, vars)
        .await
        .map_err(|e| with_query(e, &req.query))?;
    Ok(query_output(req, &target.environment, data.railql_query))
}

/// The output for a query's result. Paging follows the MCP tool's
/// `railql-query`, so cursors mean the same in both.
pub fn query_output(
    req: &QueryRequest,
    environment: &EnvironmentRef,
    result: railql_query::RailqlQueryRailqlQuery,
) -> QueryOutput {
    use railql_query::RailqlQueryRailqlQuery as R;
    let base = |range, result_type, warnings| QueryOutput {
        query: req.query.clone(),
        environment: environment.clone(),
        range,
        result_type,
        warnings,
        series: None,
        rows: None,
        scalar: None,
    };
    let warning = |code: String, message: String, details: Option<Value>| Warning {
        code,
        message,
        details,
    };

    match result {
        R::RailqlScalarResult(s) => QueryOutput {
            scalar: Some(ScalarOutput {
                value: s.value,
                unit: s.unit,
            }),
            ..base(None, ResultType::Scalar, Vec::new())
        },
        R::RailqlSeriesResult(s) => {
            let mut label_order: Vec<String> = Vec::new();
            let series = s
                .series
                .into_iter()
                .map(|line| {
                    let mut labels = BTreeMap::new();
                    let mut names = BTreeMap::new();
                    for l in line.labels {
                        if !label_order.contains(&l.key) {
                            label_order.push(l.key.clone());
                        }
                        if let Some(display) = l.display {
                            names.insert(l.key.clone(), display);
                        }
                        labels.insert(l.key, l.value);
                    }
                    SeriesEntry {
                        labels,
                        names,
                        values: line
                            .values
                            .into_iter()
                            .map(|v| v.unwrap_or(Value::Null))
                            .collect(),
                    }
                })
                .collect();
            QueryOutput {
                series: Some(SeriesOutput {
                    kind: enum_name(&s.kind),
                    unit: s.unit,
                    step_seconds: s.step_seconds,
                    window_seconds: s.window_seconds,
                    timestamps: s.timestamps,
                    series,
                    label_order,
                    live_tail: s.live_tail,
                }),
                ..base(
                    Some(Range {
                        start: iso(&s.range_start),
                        end: iso(&s.range_end),
                    }),
                    ResultType::Series,
                    s.warnings
                        .into_iter()
                        .map(|w| warning(w.code, w.message, w.details))
                        .collect(),
                )
            }
        }
        R::RailqlRowsResult(r) => {
            let limit = req.limit.max(0) as usize;
            let mut rows = r.rows;
            let mut has_more_older = r.has_more.older;
            if let Page::Before(cursor) = &req.page {
                if r.cursors.newest.as_deref() == Some(cursor.as_str()) && !rows.is_empty() {
                    rows.remove(0);
                }
                if rows.len() > limit {
                    rows.truncate(limit);
                    has_more_older = true;
                }
            }
            let empty = rows.is_empty();
            let older_cursor = if empty { None } else { r.cursors.oldest };
            // A page before a cursor: its newer rows are the pages the caller
            // already has. A page after one with nothing new keeps the cursor.
            let newer_cursor = match &req.page {
                Page::Before(_) => None,
                Page::After(cursor) if empty => Some(cursor.clone()),
                Page::Latest if empty => None,
                _ => r.cursors.newest,
            };
            let has_more = HasMore {
                older: matches!(req.page, Page::After(_)) || has_more_older,
                newer: matches!(req.page, Page::Before(_))
                    || (matches!(req.page, Page::After(_)) && r.has_more.newer),
            };
            let (values, display) = rows
                .into_iter()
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
            QueryOutput {
                rows: Some(RowsOutput {
                    columns: r
                        .columns
                        .into_iter()
                        .map(|c| Column {
                            name: c.name,
                            kind: enum_name(&c.type_).to_lowercase(),
                        })
                        .collect(),
                    rows: values,
                    display,
                    older_cursor,
                    newer_cursor,
                    has_more,
                }),
                ..base(
                    Some(Range {
                        start: iso(&r.range_start),
                        end: iso(&r.range_end),
                    }),
                    ResultType::Rows,
                    r.warnings
                        .into_iter()
                        .map(|w| warning(w.code, w.message, w.details))
                        .collect(),
                )
            }
        }
    }
}

pub async fn validate(target: &Target, query: &str) -> Result<ValidateOutput, RailwayError> {
    let vars = railql_validate::Variables {
        environment_id: target.environment.id.clone(),
        query: query.to_string(),
    };
    let v = post_graphql::<queries::RailqlValidate, _>(&target.client, &target.url, vars)
        .await
        .map_err(|e| with_query(e, query))?
        .railql_validate;
    Ok(ValidateOutput {
        valid: v.valid,
        result_type: v
            .result_type
            .as_ref()
            .and_then(|t| result_type(&enum_name(t))),
        kind: v.kind.as_ref().map(enum_name),
        unit: v.unit,
        keys: v.keys,
        window_seconds: v.window_seconds,
        source: v.source,
        columns: v.columns.map(|cols| {
            cols.into_iter()
                .map(|c| Column {
                    name: c.name,
                    kind: enum_name(&c.type_).to_lowercase(),
                })
                .collect()
        }),
        canonical: v.canonical,
        diagnostics: v
            .diagnostics
            .into_iter()
            .map(|d| Diagnostic {
                code: d.code,
                message: d.message,
                start: d.start.max(0) as usize,
                end: d.end.max(0) as usize,
                severity: d.severity,
                details: d.details,
                fix: d.fix.map(|f| diagnostics::Fix {
                    title: f.title,
                    query: f.query,
                }),
            })
            .collect(),
    })
}

pub async fn schema(
    target: &Target,
) -> Result<railql_schema::RailqlSchemaRailqlSchema, RailwayError> {
    let vars = railql_schema::Variables {
        environment_id: target.environment.id.clone(),
    };
    Ok(
        post_graphql::<queries::RailqlSchema, _>(&target.client, &target.url, vars)
            .await?
            .railql_schema,
    )
}

#[cfg(test)]
mod tests;
