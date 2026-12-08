use chrono::{DateTime, Utc};
use serde::Serialize;

use super::*;

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 50;
const MAX_QUERY_LENGTH: usize = 200;
const MAX_SLUG_LENGTH: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 140;

/// Read and search the Railway changelog
#[derive(Parser, Debug)]
#[command(
    about = "Read and search the Railway changelog",
    after_help = "Examples:\n\n  railway changelog\n  railway changelog list --limit 5\n  railway changelog search railql\n  railway changelog describe 2026-12-04-free-plan-5-dollars\n  railway changelog --json\n\nAliases:\n  list: ls\n  search: find\n  describe: show, get\n\nNotes:\n  Does not require authentication."
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Maximum number of entries to return when listing (1-50, default 20)
    #[arg(long, short = 'n', value_parser = clap::value_parser!(i64).range(1..=MAX_LIMIT))]
    limit: Option<i64>,

    /// Output in JSON format
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Parser, Debug)]
enum Commands {
    /// List recent changelog entries, newest first
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Search changelog entries by title, description, or content
    #[command(visible_alias = "find")]
    Search(SearchArgs),

    /// Read a single changelog entry in full by slug
    #[command(visible_alias = "show", visible_alias = "get")]
    Describe(DescribeArgs),
}

#[derive(Parser, Debug)]
struct ListArgs {
    /// Maximum number of entries to return (1-50, default 20)
    #[arg(long, short = 'n', value_parser = clap::value_parser!(i64).range(1..=MAX_LIMIT))]
    limit: Option<i64>,
}

#[derive(Parser, Debug)]
struct SearchArgs {
    /// Search term matched against titles, descriptions, and content
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,

    /// Maximum number of entries to return (1-50, default 20)
    #[arg(long, short = 'n', value_parser = clap::value_parser!(i64).range(1..=MAX_LIMIT))]
    limit: Option<i64>,
}

#[derive(Parser, Debug)]
struct DescribeArgs {
    /// Changelog entry slug (for example, 2026-12-04-free-plan-5-dollars)
    slug: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ChangelogEntrySummary {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    title: String,
    slug: String,
    date: String,
    published_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_image_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ChangelogEntryDetail {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    title: String,
    slug: String,
    date: String,
    published_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListJsonOutput {
    entries: Vec<ChangelogEntrySummary>,
}

impl From<queries::changelog_entries::ChangelogEntriesChangelogEntries> for ChangelogEntrySummary {
    fn from(entry: queries::changelog_entries::ChangelogEntriesChangelogEntries) -> Self {
        Self {
            id: entry.id,
            number: entry.number,
            title: entry.title,
            slug: entry.slug,
            date: entry.published_at.format("%Y-%m-%d").to_string(),
            published_at: entry.published_at,
            updated_at: entry.updated_at,
            description: entry.description,
            url: entry.url,
            preview_image_url: entry.preview_image_url,
        }
    }
}

impl From<queries::changelog_entry::ChangelogEntryChangelogEntry> for ChangelogEntryDetail {
    fn from(entry: queries::changelog_entry::ChangelogEntryChangelogEntry) -> Self {
        Self {
            id: entry.id,
            number: entry.number,
            title: entry.title,
            slug: entry.slug,
            date: entry.published_at.format("%Y-%m-%d").to_string(),
            published_at: entry.published_at,
            updated_at: entry.updated_at,
            description: entry.description,
            url: entry.url,
            preview_image_url: entry.preview_image_url,
            content: entry.content,
        }
    }
}

pub async fn command(args: Args) -> Result<()> {
    let configs = Configs::new()?;
    let client = GQLClient::new_public()?;
    let backboard = configs.get_backboard();

    match args.command {
        None => {
            let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
            run_list(&client, &backboard, limit, None, args.json).await
        }
        Some(Commands::List(list_args)) => {
            let limit = list_args.limit.or(args.limit).unwrap_or(DEFAULT_LIMIT);
            run_list(&client, &backboard, limit, None, args.json).await
        }
        Some(Commands::Search(search_args)) => {
            let query = normalize_query(&search_args.query)?;
            let limit = search_args.limit.or(args.limit).unwrap_or(DEFAULT_LIMIT);
            run_list(&client, &backboard, limit, Some(query), args.json).await
        }
        Some(Commands::Describe(describe_args)) => {
            let slug = normalize_slug(&describe_args.slug)?;
            run_describe(&client, &backboard, slug, args.json).await
        }
    }
}

fn normalize_query(parts: &[String]) -> Result<String> {
    let query = parts.join(" ").trim().to_string();
    if query.is_empty() {
        bail!("Search query cannot be empty.");
    }
    if query.chars().count() > MAX_QUERY_LENGTH {
        bail!("Search query cannot exceed {MAX_QUERY_LENGTH} characters.");
    }
    Ok(query)
}

fn normalize_slug(raw: &str) -> Result<String> {
    let slug = raw.trim().to_string();
    if slug.is_empty() {
        bail!("Changelog slug cannot be empty.");
    }
    if slug.chars().count() > MAX_SLUG_LENGTH {
        bail!("Changelog slug cannot exceed {MAX_SLUG_LENGTH} characters.");
    }
    Ok(slug)
}

async fn fetch_entries(
    client: &reqwest::Client,
    backboard: &str,
    limit: i64,
    query: Option<String>,
) -> Result<Vec<ChangelogEntrySummary>> {
    let vars = queries::changelog_entries::Variables {
        limit: Some(limit),
        query,
    };
    let response = post_graphql_public::<queries::ChangelogEntries, _>(client, backboard, vars)
        .await
        .context("Failed to fetch changelog entries")?;

    Ok(response
        .changelog_entries
        .into_iter()
        .map(ChangelogEntrySummary::from)
        .collect())
}

async fn fetch_entry(
    client: &reqwest::Client,
    backboard: &str,
    slug: &str,
) -> Result<Option<ChangelogEntryDetail>> {
    let vars = queries::changelog_entry::Variables {
        slug: slug.to_string(),
    };
    let response = post_graphql_public::<queries::ChangelogEntry, _>(client, backboard, vars)
        .await
        .context("Failed to fetch changelog entry")?;

    Ok(response.changelog_entry.map(ChangelogEntryDetail::from))
}

async fn run_list(
    client: &reqwest::Client,
    backboard: &str,
    limit: i64,
    query: Option<String>,
    json: bool,
) -> Result<()> {
    let entries = fetch_entries(client, backboard, limit, query.clone()).await?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&ListJsonOutput { entries })?
        );
        return Ok(());
    }

    print!("{}", format_entries_list(&entries, query.as_deref()));
    Ok(())
}

async fn run_describe(
    client: &reqwest::Client,
    backboard: &str,
    slug: String,
    json: bool,
) -> Result<()> {
    let Some(entry) = fetch_entry(client, backboard, &slug).await? else {
        bail!(
            "Changelog entry '{slug}' not found. Run `railway changelog list` or `railway changelog search <query>` to find available slugs."
        );
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&entry)?);
        return Ok(());
    }

    print!("{}", format_entry_detail(&entry));
    Ok(())
}

fn format_entries_list(entries: &[ChangelogEntrySummary], query: Option<&str>) -> String {
    let mut out = String::new();

    if entries.is_empty() {
        match query {
            Some(q) => out.push_str(&format!("No changelog entries found matching '{q}'.\n")),
            None => out.push_str("No changelog entries found.\n"),
        }
        return out;
    }

    match query {
        Some(q) => out.push_str(&format!(
            "{}\n",
            format!("Railway Changelog matching '{q}'").bold()
        )),
        None => out.push_str(&format!("{}\n", "Railway Changelog".bold())),
    }

    for entry in entries {
        out.push('\n');
        out.push_str(&format!(
            "{}  {}\n",
            entry.date.dimmed(),
            entry.title.bold()
        ));
        out.push_str(&format!("  {} {}\n", "slug:".dimmed(), entry.slug.cyan()));
        if let Some(description) = entry.description.as_deref().map(str::trim) {
            if !description.is_empty() {
                out.push_str(&format!(
                    "  {}\n",
                    truncate_chars(description, MAX_DESCRIPTION_CHARS)
                ));
            }
        }
    }

    out.push('\n');
    out.push_str(&format!(
        "{}\n",
        "Run `railway changelog describe <slug>` to read the full entry.".dimmed()
    ));
    out
}

fn format_entry_detail(entry: &ChangelogEntryDetail) -> String {
    let mut out = String::new();
    out.push_str(&format!("{}\n", entry.title.bold()));

    let mut meta = vec![entry.date.clone()];
    if let Some(number) = entry.number.as_deref().map(str::trim) {
        if !number.is_empty() {
            meta.push(format!("#{number}"));
        }
    }
    meta.push(entry.url.clone());
    out.push_str(&format!("{}\n", meta.join(" · ").dimmed()));

    let body = entry
        .content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    if let Some(body) = body {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }

    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}...", truncated.trim_end())
    } else {
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::MockBackboard;
    use serde_json::json;

    #[test]
    fn normalizes_and_validates_query() {
        assert_eq!(
            normalize_query(&["volume".to_string(), "auto-grow".to_string()]).unwrap(),
            "volume auto-grow"
        );
        assert!(normalize_query(&["   ".to_string()]).is_err());
        assert!(normalize_query(&["a".repeat(MAX_QUERY_LENGTH + 1)]).is_err());
    }

    #[test]
    fn normalizes_and_validates_slug() {
        assert_eq!(
            normalize_slug("  2026-12-04-free-plan-5-dollars  ").unwrap(),
            "2026-12-04-free-plan-5-dollars"
        );
        assert!(normalize_slug("   ").is_err());
        assert!(normalize_slug(&"a".repeat(MAX_SLUG_LENGTH + 1)).is_err());
    }

    #[test]
    fn truncates_long_descriptions_cleanly() {
        assert_eq!(truncate_chars("short  text\nhere", 40), "short text here");
        assert_eq!(truncate_chars("hello world", 5), "hello...");
    }

    #[test]
    fn formats_empty_and_populated_lists() {
        colored::control::set_override(false);
        assert_eq!(
            format_entries_list(&[], None),
            "No changelog entries found.\n"
        );
        assert_eq!(
            format_entries_list(&[], Some("railql")),
            "No changelog entries found matching 'railql'.\n"
        );

        let entry = ChangelogEntrySummary {
            id: "321".into(),
            number: Some("0319".into()),
            title: "RailQL in Priority Boarding".into(),
            slug: "2026-12-04-free-plan-5-dollars".into(),
            date: "2026-12-04".into(),
            published_at: "2026-12-04T20:07:00Z".parse().unwrap(),
            updated_at: "2026-12-04T20:07:00Z".parse().unwrap(),
            description: Some("Unified observability explorer.".into()),
            url: "https://railway.com/changelog/2026-12-04-free-plan-5-dollars".into(),
            preview_image_url: None,
        };

        let rendered = format_entries_list(&[entry], Some("railql"));
        assert!(rendered.contains("Railway Changelog matching 'railql'"));
        assert!(rendered.contains("2026-12-04  RailQL in Priority Boarding"));
        assert!(rendered.contains("slug: 2026-12-04-free-plan-5-dollars"));
        assert!(rendered.contains("Unified observability explorer."));
        assert!(rendered.contains("railway changelog describe <slug>"));
    }

    #[test]
    fn formats_entry_detail_with_markdown_body() {
        colored::control::set_override(false);
        let entry = ChangelogEntryDetail {
            id: "321".into(),
            number: Some("0319".into()),
            title: "RailQL".into(),
            slug: "2026-12-04-free-plan-5-dollars".into(),
            date: "2026-12-04".into(),
            published_at: "2026-12-04T20:07:00Z".parse().unwrap(),
            updated_at: "2026-12-04T20:07:00Z".parse().unwrap(),
            description: Some("Summary".into()),
            url: "https://railway.com/changelog/2026-12-04-free-plan-5-dollars".into(),
            preview_image_url: None,
            content: Some("# RailQL\n\nQuery logs and metrics.".into()),
        };

        let rendered = format_entry_detail(&entry);
        assert!(rendered.contains("RailQL\n"));
        assert!(rendered.contains(
            "2026-12-04 · #0319 · https://railway.com/changelog/2026-12-04-free-plan-5-dollars"
        ));
        assert!(rendered.contains("# RailQL\n\nQuery logs and metrics."));
    }

    #[tokio::test]
    async fn fetch_entries_uses_public_unauthenticated_graphql() {
        let server = MockBackboard::spawn();
        server.stub(
            "ChangelogEntries",
            json!({
                "changelogEntries": [
                    {
                        "id": "321",
                        "number": "0319",
                        "title": "RailQL",
                        "slug": "2026-12-04-free-plan-5-dollars",
                        "description": "Unified observability explorer.",
                        "publishedAt": "2026-12-04T20:07:00Z",
                        "updatedAt": "2026-12-04T20:07:00Z",
                        "url": "https://railway.com/changelog/2026-12-04-free-plan-5-dollars",
                        "previewImageUrl": null
                    }
                ]
            }),
        );

        let client = GQLClient::new_public().unwrap();
        let entries = fetch_entries(&client, &server.url(), 5, Some("railql".into()))
            .await
            .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].slug, "2026-12-04-free-plan-5-dollars");
        assert_eq!(entries[0].date, "2026-12-04");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["operationName"], "ChangelogEntries");
        assert_eq!(requests[0]["variables"]["limit"], 5);
        assert_eq!(requests[0]["variables"]["query"], "railql");
        assert_eq!(server.auth_headers(), vec![None]);
    }

    #[tokio::test]
    async fn fetch_entry_returns_content_without_auth() {
        let server = MockBackboard::spawn();
        server.stub(
            "ChangelogEntry",
            json!({
                "changelogEntry": {
                    "id": "321",
                    "number": "0319",
                    "title": "RailQL",
                    "slug": "2026-12-04-free-plan-5-dollars",
                    "description": "Summary",
                    "publishedAt": "2026-12-04T20:07:00Z",
                    "updatedAt": "2026-12-04T20:07:00Z",
                    "url": "https://railway.com/changelog/2026-12-04-free-plan-5-dollars",
                    "previewImageUrl": null,
                    "content": "# RailQL\n\nBody"
                }
            }),
        );

        let client = GQLClient::new_public().unwrap();
        let entry = fetch_entry(&client, &server.url(), "2026-12-04-free-plan-5-dollars")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(entry.content.as_deref(), Some("# RailQL\n\nBody"));
        assert_eq!(server.auth_headers(), vec![None]);
    }

    #[tokio::test]
    async fn run_describe_errors_cleanly_when_slug_missing() {
        let server = MockBackboard::spawn();
        server.stub("ChangelogEntry", json!({ "changelogEntry": null }));

        let client = GQLClient::new_public().unwrap();
        let err = run_describe(&client, &server.url(), "does-not-exist".into(), false)
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Changelog entry 'does-not-exist' not found")
        );
    }
}
