use std::{
    collections::HashSet,
    io::{Read, Write},
    path::PathBuf,
};

use is_terminal::IsTerminal;

use crate::{
    controllers::{
        environment::get_matched_environment,
        project::{ensure_project_and_environment_exist, get_project, resolve_project_id_or_name},
        railql::{
            self, EnvironmentRef, Page, QueryRequest, Target, render,
            tail::{self, TailRequest},
        },
        railql_tui::{self, Explorer, Outcome},
    },
    errors::RailwayError,
    util::{reporter, time::parse_time},
};

use super::*;

/// Query metrics, logs, HTTP requests, traces and more with RailQL
#[derive(Parser)]
#[clap(after_help = "Examples:

  railway o11y query 'metric railway.memory.usage | sum by service'
  railway o11y query 'http{http_status>=500} rollup count by service' --step 0
  railway o11y query 'logs{service=api level=error}' --since 6h
  railway o11y query 'http{service=api} rollup count by http_status_class' -i
  railway o11y query 'http{service=api http_status>=500}' --follow
  railway o11y query 'spans{service=api kind=server} rollup histogram(duration) by name | p99'
  railway o11y query --file slow-routes.railql --json
  railway o11y check 'metric railway.cpu.limit | sum'
  railway o11y schema

RailQL is in Priority Boarding: https://docs.railway.com/observability/railql

Automation notes:
  `query --json` prints one object: {query, environment, range, resultType, warnings} and, by
  resultType, `series` {kind, unit, stepSeconds, windowSeconds, timestamps, series[{labels, names,
  values}]}, `rows` {columns, rows, display, olderCursor, newerCursor, hasMore} or `scalar`
  {value, unit}: the shape of the MCP server's `railql-query` tool.
  A refused query exits 1 with {error, code: \"RAILQL_QUERY_ERROR\", diagnostics[{code, message,
  start, end, severity, fix}]}; apply `fix.query` when there is one.
  `query --follow --json` prints NDJSON: one event per line, oldest first, as an object keyed by
  column plus `names` {column: human name}. A late event (a producer's clock, a span written
  when it ends) can come after newer ones; sort by `timestamp` if order matters. A refused tail
  exits 1; code \"RAILQL_TAIL_LIMIT\" means the account has as many live tails open as it may.
  Run `schema --json` once per environment before writing queries; label and source names
  differ between environments.")]
pub struct Args {
    #[clap(subcommand)]
    command: Commands,

    /// Environment to query (defaults to the linked environment)
    #[clap(short, long, global = true)]
    environment: Option<String>,

    /// Project ID or name (defaults to the linked project)
    #[clap(short = 'p', long, value_name = "PROJECT", global = true)]
    project: Option<String>,

    /// Output in JSON format
    #[clap(long, global = true)]
    json: bool,
}

#[derive(Parser)]
enum Commands {
    /// Run a RailQL query: a metric or rollup gives series, an event source on its own gives its events
    #[clap(visible_alias = "q")]
    Query(QueryArgs),

    /// Check a query without running it: what it returns, its canonical form and any problems
    Check(InputArgs),

    /// List the metrics and event sources this environment's queries can read
    Schema,
}

#[derive(Parser)]
struct InputArgs {
    /// The query. Use `-`, or leave it out and pipe one in, to read stdin
    #[clap(value_name = "QUERY", conflicts_with = "file")]
    query: Option<String>,

    /// Read the query from a file
    #[clap(long, value_name = "PATH")]
    file: Option<PathBuf>,
}

#[derive(Parser)]
struct QueryArgs {
    #[clap(flatten)]
    input: InputArgs,

    /// Start of the range: relative (30m, 6h, 7d) or ISO 8601
    #[clap(long, short = 'S', visible_alias = "from", default_value = "1h")]
    since: String,

    /// End of the range, in the same formats (default: now)
    #[clap(long, short = 'U', visible_alias = "to")]
    until: Option<String>,

    /// Step between points (30s, 5m, 1h). 0 is one step over the whole range: one value per series
    #[clap(long, value_parser = parse_step)]
    step: Option<i64>,

    /// Events per page, newest first (event streams only)
    #[clap(short = 'n', long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=railql::MAX_ROWS))]
    limit: i64,

    /// Page back: the events before a previous result's olderCursor (event streams only)
    #[clap(long, value_name = "CURSOR", conflicts_with = "after")]
    before: Option<String>,

    /// Page forward: the events after a previous result's newerCursor (event streams only)
    #[clap(long, value_name = "CURSOR")]
    after: Option<String>,

    /// Columns to return, comma-separated. JSON columns (`attributes`, a span's `events`) only come when named
    #[clap(long, value_delimiter = ',')]
    columns: Vec<String>,

    /// Keep printing events as they arrive, oldest first (event streams only). With --json, one event per line
    #[clap(short = 'f', long, conflicts_with_all = ["until", "before", "step"])]
    follow: bool,

    /// Explore the result full screen: a chart to zoom, pan and keep live, with a legend to pick series from
    #[clap(short = 'i', long, conflicts_with_all = ["follow", "before", "after"])]
    interactive: bool,
}

/// A step as RailQL writes durations: `30s`, `5m`, `5min`, `2h`, `1d`, or a
/// bare number of seconds.
fn parse_step(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: i64 = n
        .parse()
        .map_err(|_| format!("invalid step {s:?}: use a duration like 30s, 5m or 1h, or 0"))?;
    let factor = match unit {
        "" | "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(format!("invalid step unit {unit:?}: use s, m, h or d")),
    };
    Ok(n * factor)
}

pub async fn command(args: Args) -> Result<()> {
    let Args {
        command,
        environment,
        project,
        json,
    } = args;
    reporter::set_mode(json);

    match command {
        Commands::Query(query_args) => run_query(project, environment, query_args, json).await,
        Commands::Check(input) => check(project, environment, input, json).await,
        Commands::Schema => schema(project, environment, json).await,
    }
}

/// The project and environment from the flags or the link.
async fn resolve_target(
    project_arg: Option<String>,
    environment_arg: Option<String>,
) -> Result<Target> {
    let configs = Configs::new()?;
    let client = GQLClient::new_authorized(&configs)?;

    if project_arg.is_some() && environment_arg.is_none() {
        bail!("--environment is required when using --project");
    }

    let linked_project = if project_arg.is_none() {
        Some(configs.get_linked_project().await?)
    } else {
        None
    };
    if let Some(ref linked_project) = linked_project {
        ensure_project_and_environment_exist(&client, &configs, linked_project).await?;
    }

    let project_id = match project_arg {
        Some(project_arg) => resolve_project_id_or_name(&client, &configs, &project_arg).await?,
        None => linked_project
            .as_ref()
            .map(|lp| lp.project.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("No project specified. Use --project or run `railway link` first")
            })?,
    };
    let project = get_project(&client, &configs, project_id).await?;

    let environment_id_or_name = environment_arg.or_else(|| {
        linked_project.as_ref().and_then(|lp| {
            lp.environment_name
                .clone()
                .or_else(|| lp.environment.clone())
        })
    });
    let Some(environment_id_or_name) = environment_id_or_name else {
        bail!("No environment linked. Use --environment when using --project");
    };
    let environment = get_matched_environment(&project, environment_id_or_name)?;

    Ok(Target::new(
        client,
        &configs.get_backboard(),
        EnvironmentRef {
            id: environment.id,
            name: environment.name,
        },
    ))
}

/// The query from the argument, a file or stdin.
fn read_query(input: InputArgs) -> Result<String> {
    let read_stdin = || -> Result<String> {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .context("Failed to read the query from stdin")?;
        Ok(s)
    };
    let text = match (input.query, input.file) {
        (_, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?,
        (Some(q), None) if q == "-" => read_stdin()?,
        (Some(q), None) => q,
        (None, None) if !std::io::stdin().is_terminal() => read_stdin()?,
        (None, None) => bail!(
            "No query given. Pass one as an argument, e.g. `railway o11y query 'logs{{level=error}}'`, use --file, or pipe it on stdin"
        ),
    };
    let text = text.trim();
    if text.is_empty() {
        bail!("The query is empty");
    }
    Ok(text.to_string())
}

/// Backboard errors that need words a generic GraphQL error doesn't have.
fn explain(err: RailwayError) -> anyhow::Error {
    let RailwayError::GraphQLError(message) = &err else {
        return err.into();
    };
    if message.contains("RailQL is not enabled") {
        if Configs::get_railway_token().is_some() {
            return anyhow::anyhow!(
                "A project token (RAILWAY_TOKEN) can't run RailQL queries. Unset it and run `railway login`, or use an account token in RAILWAY_API_TOKEN"
            );
        }
        return anyhow::anyhow!(
            "RailQL is not enabled for this account. It is in Priority Boarding: turn Priority Boarding on at https://railway.com/account/feature-flags, then run this again"
        );
    }
    let lower = message.to_lowercase();
    if lower.contains("railql")
        && (lower.contains("cannot query field")
            || lower.contains("unknown argument")
            || lower.contains("unknown type"))
    {
        return anyhow::anyhow!(
            "Railway's RailQL API has changed since this version of the CLI was released. Run `railway upgrade` and try again ({message})"
        );
    }
    err.into()
}

fn style() -> render::Style {
    let tty = std::io::stdout().is_terminal();
    render::Style {
        tty,
        width: tty
            .then(|| {
                crossterm::terminal::size()
                    .ok()
                    .map(|(cols, _)| usize::from(cols))
            })
            .flatten(),
    }
}

fn print_notes(notes: &[String]) {
    for note in notes {
        eprintln!("{}", note.dimmed());
    }
}

async fn run_query(
    project: Option<String>,
    environment: Option<String>,
    args: QueryArgs,
    json: bool,
) -> Result<()> {
    let query = read_query(args.input)?;
    let start = parse_time(&args.since)?;
    let end = args.until.as_deref().map(parse_time).transpose()?;
    if let Some(end) = end {
        if end <= start {
            bail!("--until must be after --since");
        }
    }
    if args.interactive {
        let request = QueryRequest {
            query,
            start,
            end,
            step_seconds: args.step,
            page: Page::Latest,
            limit: args.limit,
            columns: args.columns,
        };
        return explore(project, environment, request, json).await;
    }
    if args.follow {
        let target = resolve_target(project, environment).await?;
        let request = TailRequest {
            query,
            start,
            limit: args.limit,
            after: args.after,
            columns: args.columns,
        };
        return follow(&target, &request, json).await;
    }
    let page = match (args.before, args.after) {
        (Some(cursor), _) => Page::Before(cursor),
        (None, Some(cursor)) => Page::After(cursor),
        (None, None) => Page::Latest,
    };

    let target = resolve_target(project, environment).await?;
    let request = QueryRequest {
        query,
        start,
        end,
        step_seconds: args.step,
        page,
        limit: args.limit,
        columns: args.columns,
    };
    let out = railql::query(&target, &request).await.map_err(explain)?;

    if json {
        return reporter::emit_json(&out);
    }
    print_result(&out);
    Ok(())
}

fn print_result(out: &railql::QueryOutput) {
    for w in &out.warnings {
        reporter::warn(&w.code, &w.message, None);
    }
    let rendered = render::query(out, style());
    println!("{}", rendered.stdout);
    print_notes(&rendered.notes);
}

/// `query -i`: the full-screen explorer, which needs a terminal to draw on.
async fn explore(
    project: Option<String>,
    environment: Option<String>,
    request: QueryRequest,
    json: bool,
) -> Result<()> {
    if json {
        bail!(
            "--interactive draws on the terminal, so it can't print JSON. Leave out one or the other"
        );
    }
    if !std::io::stdout().is_terminal() {
        bail!(
            "--interactive needs a terminal to draw on. Leave it out for a table, or add --json for output another program reads"
        );
    }
    let target = resolve_target(project, environment).await?;
    let outcome = railql_tui::run(Explorer {
        target,
        query: request.query,
        start: request.start,
        end: request.end,
        step: request.step_seconds,
        limit: request.limit,
        columns: request.columns,
    })
    .await
    .map_err(|err| match err.downcast::<RailwayError>() {
        Ok(err) => explain(err),
        Err(err) => err,
    })?;
    if let Outcome::Events(out) = outcome {
        eprintln!(
            "{}",
            "The explorer draws series and numbers. This query gives events, so here they are as a table."
                .dimmed()
        );
        print_result(&out);
    }
    Ok(())
}

/// Prints an event stream as it arrives, until Ctrl+C or until the tail fails
/// for good. Piped into something that stops reading (`| head`), it stops too.
async fn follow(target: &Target, request: &TailRequest, json: bool) -> Result<()> {
    let mut table = render::Tail::new(style());
    let mut warned = HashSet::new();
    let mut position: Option<String> = None;
    let result = tail::follow(target, request, |page| {
        for w in &page.warnings {
            if warned.insert((w.code.clone(), w.message.clone())) {
                reporter::warn(&w.code, &w.message, None);
            }
        }
        let mut out = std::io::stdout().lock();
        if json {
            for row in page.json_rows() {
                writeln!(out, "{}", serde_json::to_string(&row)?)?;
            }
        } else if let Some(text) = table.page(&page) {
            writeln!(out, "{text}")?;
        }
        out.flush()?;
        if page.cursor.is_some() {
            position = page.cursor;
        }
        Ok(())
    })
    .await;

    let Err(err) = result else { return Ok(()) };
    if err
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
    {
        return Ok(());
    }
    if let Some(cursor) = position {
        let since = request
            .start
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        reporter::warn(
            "RAILQL_TAIL_STOPPED",
            "Stopped following",
            Some(&format!(
                "Add `--after {cursor} --since {since}` to pick up where it stopped"
            )),
        );
    }
    Err(match err.downcast::<RailwayError>() {
        Ok(err) => explain(err),
        Err(err) => err,
    })
}

async fn check(
    project: Option<String>,
    environment: Option<String>,
    input: InputArgs,
    json: bool,
) -> Result<()> {
    let query = read_query(input)?;
    let target = resolve_target(project, environment).await?;
    let v = railql::validate(&target, &query).await.map_err(explain)?;

    if !v.valid {
        // The same error, and exit status, as running the query.
        return Err(RailwayError::RailqlQuery {
            query: Some(query),
            diagnostics: v.diagnostics,
        }
        .into());
    }
    if json {
        return reporter::emit_json(&v);
    }
    println!("{}", render::validate(&v));
    if !v.diagnostics.is_empty() {
        eprintln!(
            "\n{}",
            railql::diagnostics::render(Some(&query), &v.diagnostics)
        );
    }
    Ok(())
}

async fn schema(project: Option<String>, environment: Option<String>, json: bool) -> Result<()> {
    let target = resolve_target(project, environment).await?;
    let s = railql::schema(&target).await.map_err(explain)?;
    if json {
        return reporter::emit_json(&s);
    }
    println!("{}", render::schema(&s, style()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_parse_like_railql_durations() {
        assert_eq!(parse_step("0"), Ok(0));
        assert_eq!(parse_step("90"), Ok(90));
        assert_eq!(parse_step("30s"), Ok(30));
        assert_eq!(parse_step("5m"), Ok(300));
        assert_eq!(parse_step("5min"), Ok(300));
        assert_eq!(parse_step("2h"), Ok(7200));
        assert_eq!(parse_step("1d"), Ok(86400));
        assert!(parse_step("5x").is_err());
        assert!(parse_step("m").is_err());
        assert!(parse_step("-5m").is_err());
    }

    #[test]
    fn the_explorer_does_not_page_or_follow() {
        for extra in [["--follow"], ["--before=c"], ["--after=c"]] {
            let args = ["o11y", "query", "metric railway.cpu.usage", "-i"];
            let parsed = Args::try_parse_from(args.into_iter().chain(extra));
            assert!(parsed.is_err(), "-i with {extra:?} parsed");
        }
        assert!(
            Args::try_parse_from(["o11y", "q", "metric railway.cpu.usage", "-i", "--step", "0"])
                .is_ok()
        );
    }

    #[test]
    fn not_enabled_points_at_priority_boarding() {
        let err = explain(RailwayError::GraphQLError(
            "RailQL is not enabled for this account".into(),
        ));
        // RAILWAY_TOKEN may be set in a developer's shell; either message is
        // about why RailQL refused, not a raw GraphQL error.
        let text = err.to_string();
        assert!(
            text.contains("Priority Boarding") || text.contains("project token"),
            "{text}"
        );
    }

    #[test]
    fn schema_drift_asks_for_an_upgrade() {
        let err = explain(RailwayError::GraphQLError(
            "Unknown argument \"mode\" on field \"Query.railqlQuery\".".into(),
        ));
        assert!(err.to_string().contains("railway upgrade"), "{err}");
        let other = explain(RailwayError::GraphQLError("Something else".into()));
        assert_eq!(other.to_string(), "Something else");
    }
}
