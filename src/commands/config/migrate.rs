//! Migrate Config as Code (`railway.json` / `railway.toml`) into
//! `.railway/railway.ts`. CaC → graph/DSL translation lives in the CLI only.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::{
    client::{GQLClient, post_graphql, post_graphql_raw},
    config::Configs,
    gql::mutations::{self, ServiceInstanceUpdate},
    iac::{EvalContext, evaluate_file_with_context},
    util::prompt::prompt_confirm_with_default,
};

use super::authoring::AuthoringLang;
use super::runner;
use super::*;

#[derive(Parser)]
pub struct MigrateArgs {
    #[clap(subcommand)]
    command: Option<MigrateCommand>,

    /// Write `.railway/railway.ts` (default is dry-run). This only touches the
    /// filesystem. Services keep reading Config as Code until you run
    /// `railway config migrate cutover`.
    #[clap(long)]
    apply: bool,

    /// Overwrite an existing `.railway/railway.ts`.
    #[clap(long)]
    force: bool,

    /// Print the full generated authoring file instead of a summary.
    #[clap(long)]
    show: bool,

    /// Delete discovered `railway.json` / `railway.toml` from disk. Push the
    /// deletions only after cutover; the platform reads them until then.
    #[clap(long)]
    delete_files: bool,

    /// Migrate only the service with this name in the linked environment.
    #[clap(long)]
    service: Option<String>,

    /// Authoring language to emit: `ts` (default), `py`, or `go`.
    #[clap(long, default_value = "ts")]
    lang: String,

    /// Who owns service variables: `managed` or `unmanaged`.
    #[clap(long, value_enum, value_name = "managed|unmanaged")]
    variables: Option<super::VariablesMode>,
}

#[derive(Parser)]
enum MigrateCommand {
    /// Switch services off Config as Code so IaC can manage them. Saves a
    /// snapshot of the current config-file paths so the switch is reversible.
    Cutover(CutoverArgs),

    /// Restore the Config as Code paths saved by the last cutover.
    Undo(UndoArgs),

    /// Show migration progress: which services still read Config as Code.
    Status,
}

#[derive(Parser)]
struct CutoverArgs {
    /// Cut over only this service.
    #[clap(long)]
    service: Option<String>,

    /// Skip the confirmation prompt.
    #[clap(long)]
    yes: bool,
}

#[derive(Parser)]
struct UndoArgs {
    /// Skip the confirmation prompt.
    #[clap(long)]
    yes: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CacFile {
    #[serde(default)]
    build: CacBuild,
    #[serde(default)]
    deploy: CacDeploy,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CacBuild {
    builder: Option<String>,
    build_command: Option<String>,
    dockerfile_path: Option<String>,
    watch_patterns: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CacDeploy {
    start_command: Option<String>,
    pre_deploy_command: Option<JsonValue>,
    pre_deploy_timeout_seconds: Option<i64>,
    healthcheck_path: Option<String>,
    healthcheck_timeout: Option<i64>,
    num_replicas: Option<i64>,
    region: Option<String>,
    multi_region_config: Option<JsonValue>,
    cron_schedule: Option<String>,
}

struct CacService {
    name: String,
    path: PathBuf,
    cac: CacFile,
}

pub async fn migrate_config(args: MigrateArgs) -> Result<()> {
    match &args.command {
        Some(MigrateCommand::Cutover(cutover_args)) => cutover(cutover_args).await,
        Some(MigrateCommand::Undo(undo_args)) => undo(undo_args).await,
        Some(MigrateCommand::Status) => migrate_status().await,
        None => generate(args).await,
    }
}

/// Discover Config as Code files and write `.railway/railway.ts`. Filesystem
/// only — the remote cutover is a separate, reversible step so a generate can
/// never leave a service with neither config.
async fn generate(args: MigrateArgs) -> Result<()> {
    if !matches!(args.lang.as_str(), "ts" | "py" | "go") {
        bail!("--lang must be one of: ts, py, go");
    }
    if args.delete_files && !args.apply {
        bail!("--delete-files requires --apply.");
    }
    let interactive = super::session_is_interactive();
    let variables = super::resolve_variables_mode(args.variables, interactive)?;

    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let services = discover_cac_services(&cwd, args.service.as_deref()).await?;
    // Same import pull uses: no decryption, so variables render as preserve().
    let mut graph = super::load_current_graph(None, false, None, None).await?;
    if graph
        .project
        .as_ref()
        .is_none_or(|project| project.name.trim().is_empty())
    {
        graph.project = Some(runner::DesiredProject {
            name: project_name_for_emit(&cwd, &services).await,
        });
    }
    let project_name = graph
        .project
        .as_ref()
        .map(|project| project.name.clone())
        .unwrap_or_default();
    let named_partial = services.len() == 1;
    let lang = match args.lang.as_str() {
        "py" => AuthoringLang::Python,
        "go" => AuthoringLang::Go,
        _ => AuthoringLang::TypeScript,
    };

    let railway_dir = cwd.join(".railway");
    let ext = match args.lang.as_str() {
        "py" => "py",
        "go" => "go",
        _ => "ts",
    };
    let railway_file = railway_dir.join(format!("railway.{ext}"));
    let emitted = render_migrated(&graph, &services, lang, named_partial, variables.managed());

    // `--show` prints just the file so `migrate --show > out.ts` works.
    if args.show && !args.apply {
        println!("{emitted}");
        return Ok(());
    }

    let environment = linked_environment_name().await;
    print_migration_preview(&cwd, &services, &project_name, environment.as_deref(), ext);

    // --apply writes unconditionally. Bare `migrate` in a terminal asks;
    // piped/non-interactive stays a pure dry run.
    if !args.apply {
        if !interactive {
            eprintln!(
                "\n{} Nothing changed. This was a dry run.",
                "Note:".dimmed()
            );
            eprintln!("\n{}", "Next".bold());
            eprintln!(
                "  {} {}   write the file",
                "•".dimmed(),
                "railway config migrate --apply".cyan()
            );
            return Ok(());
        }
        eprintln!(
            "\n{} Nothing changed yet. This was a dry run.",
            "Note:".dimmed()
        );
        eprintln!();
        let write =
            prompt_confirm_with_default(&format!("Write .railway/railway.{ext} now?"), false)?;
        if !write {
            eprintln!(
                "\n{} When you're ready: {}",
                "Note:".dimmed(),
                "railway config migrate --apply".cyan()
            );
            return Ok(());
        }
    }

    if railway_file.exists() && !args.force {
        bail!(
            "{} already exists. Pass --force to overwrite, or merge the dry-run output manually.",
            railway_file.display()
        );
    }

    fs::create_dir_all(&railway_dir)?;
    fs::write(&railway_file, &emitted)
        .with_context(|| format!("Failed to write {}", railway_file.display()))?;
    eprintln!(
        "\n{} {}",
        "Wrote".green().bold(),
        display_rel(&cwd, &railway_file).cyan()
    );
    eprintln!("  {}", super::variables_policy_written(variables));
    match args.lang.as_str() {
        "go" => {
            let gomod = railway_dir.join("go.mod");
            if !gomod.exists() {
                fs::write(
                    &gomod,
                    "module railway-config\n\ngo 1.22\n\nrequire github.com/railwayapp/railway-go-sdk v0.5.0\n",
                )?;
            }
        }
        "py" => {
            let req = railway_dir.join("requirements.txt");
            if !req.exists() {
                fs::write(&req, "railway-sdk>=0.6.0\n")?;
            }
        }
        _ => {}
    }

    if args.delete_files {
        delete_cac_files(&cwd, &services)?;
        eprintln!(
            "  {} Push these deletions only after cutover — the platform reads them until then.",
            "!".yellow().bold()
        );
    }

    // Offer the next step. Cutover clears the stored path. It does not
    // start a deployment; the next deploy stops reading the old file.
    if interactive {
        eprintln!(
            "\n{} switches these services off Config as Code. The next deploy stops reading the old file.",
            "Cutover".bold()
        );
        eprintln!(
            "  {} Environments that inherit this one pick it up too. A snapshot is saved for undo.",
            "!".yellow().bold()
        );
        let go = prompt_confirm_with_default("Switch them off now? (cutover)", false)?;
        if go {
            let declared: HashSet<String> = services
                .iter()
                .map(|service| service.name.clone())
                .collect();
            return run_cutover(declared, None, true).await;
        }
        eprintln!(
            "\n{} File written. When you're ready: {}",
            "Note:".dimmed(),
            "railway config migrate cutover".cyan()
        );
        return Ok(());
    }

    eprintln!("\n{}", "Next".bold());
    eprintln!(
        "  {} {}   switch these services off Config as Code (saves a snapshot)",
        "•".dimmed(),
        "railway config migrate cutover".cyan()
    );
    eprintln!(
        "  {} {}             preview the IaC changes",
        "•".dimmed(),
        "railway config plan".cyan()
    );
    eprintln!(
        "  {} {}            hand management to IaC",
        "•".dimmed(),
        "railway config apply".cyan()
    );
    eprintln!(
        "\n{} Cutover clears each service's Config File path. It does not start a\n  deployment, so run it right before {}. Config as Code keeps working until then.",
        "Note:".yellow().bold(),
        "railway config plan".cyan()
    );
    Ok(())
}

fn delete_cac_files(cwd: &Path, services: &[CacService]) -> Result<()> {
    let paths: BTreeSet<_> = services.iter().map(|service| &service.path).collect();
    for path in paths {
        fs::remove_file(path).with_context(|| format!("Failed to delete {}", path.display()))?;
        eprintln!(
            "{} {}",
            "Deleted".green().bold(),
            display_rel(cwd, path).cyan()
        );
    }
    Ok(())
}

async fn linked_environment_name() -> Option<String> {
    let configs = Configs::new().ok()?;
    let linked = configs.get_linked_project().await.ok()?;
    linked.environment_name
}

fn pluralize(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Short, scannable preview of what migration found and generated. The full
/// file is written on apply, or printed with `--show`. Columns are padded on
/// the plain strings before coloring so ANSI codes don't break alignment.
fn print_migration_preview(
    cwd: &Path,
    services: &[CacService],
    project_name: &str,
    environment: Option<&str>,
    ext: &str,
) {
    eprintln!("\n{}", "Railway configuration".bold());
    eprintln!("  {}      {}", "Project".dimmed(), project_name.cyan());
    if let Some(env) = environment {
        eprintln!("  {}  {}", "Environment".dimmed(), env.cyan());
    }

    let count = services.len();
    eprintln!(
        "\n{} {} managed by Config as Code",
        "Found".bold(),
        pluralize(count, "service")
    );
    let path_width = services
        .iter()
        .map(|service| display_rel(cwd, &service.path).chars().count())
        .max()
        .unwrap_or(0);
    for service in services {
        let padded = format!(
            "{:<width$}",
            display_rel(cwd, &service.path),
            width = path_width
        );
        eprintln!(
            "  {}  {} {}",
            padded.dimmed(),
            "→".dimmed(),
            service.name.cyan()
        );
    }

    let scope = if count > 1 {
        format!("merged, {count} services")
    } else {
        format!("service {}", services[0].name)
    };
    eprintln!(
        "\n{} {} ({})",
        "Generated".bold(),
        format!(".railway/railway.{ext}").cyan(),
        scope.dimmed()
    );
    let name_width = services
        .iter()
        .map(|service| service.name.chars().count())
        .max()
        .unwrap_or(0);
    for service in services {
        let (builder, carried) = summarize_cac(&service.cac);
        let name_padded = format!("{:<width$}", service.name, width = name_width);
        let builder_padded = format!("{builder:<10}");
        eprintln!(
            "  {}  {}  {}",
            name_padded.cyan(),
            builder_padded.magenta(),
            carried.dimmed()
        );
    }

    eprintln!(
        "\n  {} Run {} for the full file.",
        "→".dimmed(),
        "railway config migrate --show".cyan()
    );
}

/// A one-line summary of what a Config as Code file carries into IaC.
fn summarize_cac(cac: &CacFile) -> (String, String) {
    let builder = cac
        .build
        .builder
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "—".to_string());

    let mut carried = Vec::new();
    if cac.build.build_command.is_some() {
        carried.push("build".to_string());
    }
    if cac.build.dockerfile_path.is_some() {
        carried.push("dockerfile".to_string());
    }
    if cac.deploy.start_command.is_some() {
        carried.push("start".to_string());
    }
    if cac.deploy.healthcheck_path.is_some() {
        carried.push("healthcheck".to_string());
    }
    if let Some(timeout) = cac.deploy.healthcheck_timeout {
        carried.push(format!("healthcheckTimeout {timeout}"));
    }
    if cac.deploy.pre_deploy_command.is_some() {
        carried.push("preDeploy".to_string());
    }
    if let Some(replicas) = cac.deploy.num_replicas {
        carried.push(format!("replicas {replicas}"));
    }
    if cac.deploy.multi_region_config.is_some() {
        carried.push("regions".to_string());
    }
    if cac.deploy.cron_schedule.is_some() {
        carried.push("cron".to_string());
    }
    if cac.deploy.region.is_some() {
        carried.push("region".to_string());
    }

    let summary = if carried.is_empty() {
        "no overrides".to_string()
    } else {
        carried.join(" + ")
    };
    (builder, summary)
}

async fn discover_cac_services(
    cwd: &Path,
    service_filter: Option<&str>,
) -> Result<Vec<CacService>> {
    let root = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let env_index = environment_cac_index(&root)
        .await
        .context("Could not read Config as Code settings for the linked environment")?;
    discover_cac_services_from_index(&root, &env_index, service_filter)
}

fn discover_cac_services_from_index(
    root: &Path,
    env_index: &[(String, EnvCacMeta)],
    service_filter: Option<&str>,
) -> Result<Vec<CacService>> {
    let mut services = Vec::new();
    for (rel, meta) in env_index {
        if service_filter.is_some_and(|filter| filter != meta.name) {
            continue;
        }
        let path = root.join(rel);
        if !path.is_file() {
            bail!(
                "{} is set as the Railway Config File for {} but was not found on disk.",
                rel,
                meta.name
            );
        }
        let cac = parse_cac_file(&path)?;
        services.push(CacService {
            name: meta.name.clone(),
            path,
            cac,
        });
    }

    apply_service_filter(&mut services, service_filter)?;
    if services.is_empty() {
        bail!("No Config as Code files found for services in the linked environment.");
    }
    services.sort_by(|left, right| left.name.cmp(&right.name).then(left.path.cmp(&right.path)));
    Ok(services)
}

fn apply_service_filter(services: &mut Vec<CacService>, filter: Option<&str>) -> Result<()> {
    let Some(filter) = filter else {
        return Ok(());
    };
    if services.iter().any(|service| service.name == filter) {
        services.retain(|service| service.name == filter);
    } else {
        bail!("No Config as Code file found for service {filter}.");
    }
    Ok(())
}

fn git_root(start: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(start)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

fn display_rel(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(git_root(cwd).unwrap_or_else(|| cwd.to_path_buf())))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

struct EnvCacMeta {
    name: String,
}

async fn environment_cac_index(root: &Path) -> Result<Vec<(String, EnvCacMeta)>> {
    let configs = Configs::new()?;
    let linked = configs.get_linked_project().await?;
    let environment_id = linked
        .environment
        .clone()
        .context("No linked environment")?;
    let client = GQLClient::new_authorized(&configs)?;
    let endpoint = configs.get_backboard();

    #[derive(Deserialize)]
    struct EnvQuery {
        environment: EnvNode,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EnvNode {
        config: JsonValue,
    }
    #[derive(Deserialize)]
    struct ProjectQuery {
        project: Option<ProjectNode>,
    }
    #[derive(Deserialize)]
    struct ProjectNode {
        services: Option<ServiceConnection>,
    }
    #[derive(Deserialize)]
    struct ServiceConnection {
        edges: Vec<ServiceEdge>,
    }
    #[derive(Deserialize)]
    struct ServiceEdge {
        node: ServiceNode,
    }
    #[derive(Deserialize)]
    struct ServiceNode {
        id: String,
        name: Option<String>,
    }

    let env = post_graphql_raw::<EnvQuery, _>(
        &client,
        &endpoint,
        "query IacMigrateEnv($id: String!) { environment(id: $id) { config } }",
        json!({ "id": environment_id }),
    )
    .await?;
    let names = post_graphql_raw::<ProjectQuery, _>(
        &client,
        &endpoint,
        "query IacMigrateServices($id: String!) { project(id: $id) { services(first: 1000) { edges { node { id name } } } } }",
        json!({ "id": linked.project }),
    )
    .await?
    .project
    .context("Could not read the linked project's services")?
    .services
    .context("Could not read the linked project's services")?
    .edges
    .into_iter()
    .map(|edge| (edge.node.id, edge.node.name.unwrap_or_default()))
    .collect::<BTreeMap<_, _>>();

    let repo = super::detect_github_remote(root);
    index_environment_cac(root, &env.environment.config, &names, repo.as_deref())
}

fn index_environment_cac(
    root: &Path,
    config: &JsonValue,
    names: &BTreeMap<String, String>,
    repo: Option<&str>,
) -> Result<Vec<(String, EnvCacMeta)>> {
    // Keep one association per environment service, including shared paths.
    // Repository files alone must never introduce services from other projects.
    let mut index = Vec::new();
    let Some(services) = config.get("services").and_then(JsonValue::as_object) else {
        return Ok(index);
    };
    for (id, service) in services {
        let source = service.get("source").unwrap_or(&JsonValue::Null);
        if source.get("image").and_then(JsonValue::as_str).is_some()
            || source.get("code").and_then(JsonValue::as_str).is_some()
        {
            continue;
        }
        if let (Some(local_repo), Some(service_repo)) =
            (repo, source.get("repo").and_then(JsonValue::as_str))
            && !local_repo.eq_ignore_ascii_case(service_repo)
        {
            continue;
        }
        let name = names
            .get(id)
            .filter(|name| !name.is_empty())
            .with_context(|| format!("Could not resolve the name of service {id}"))?;
        let config_file = service
            .get("configFile")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let rel = if let Some(config_file) = config_file {
            normalize_config_file_path(config_file).with_context(|| {
                format!("Railway Config File path {config_file} for service {name} escapes the repository")
            })?
        } else {
            let root_dir = source
                .get("rootDirectory")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let root_dir = normalize_config_file_path(root_dir).with_context(|| {
                format!("Root directory for service {name} escapes the repository")
            })?;
            let Some(path) = default_cac_file(root, &root_dir) else {
                continue;
            };
            path
        };
        index.push((rel, EnvCacMeta { name: name.clone() }));
    }
    Ok(index)
}

fn default_cac_file(root: &Path, root_dir: &str) -> Option<String> {
    // Match the builder: TOML wins over JSON; for each name, prefer the
    // service root over the repository root. Never search sibling directories.
    for name in ["railway.toml", "railway.json"] {
        for relative in [Path::new(root_dir).join(name), PathBuf::from(name)] {
            if root.join(&relative).is_file() {
                return Some(relative.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// The platform stores `configFile` as repo-root-relative, but users commonly
/// write a leading `/` (or `./`). Strip those so `root.join(rel)` doesn't
/// discard `root`. Returns `None` for paths with `..` segments or, on Windows,
/// a `:` (a drive or other prefix).
fn normalize_config_file_path(config_file: &str) -> Option<String> {
    let mut rel = config_file.trim();
    loop {
        let next = rel.trim_start_matches('/').trim_start_matches("./");
        #[cfg(windows)]
        let next = next.trim_start_matches('\\').trim_start_matches(".\\");
        if next.len() == rel.len() {
            break;
        }
        rel = next;
    }
    if rel
        .split(['/', '\\'])
        .any(|segment| segment == ".." || (cfg!(windows) && segment.contains(':')))
    {
        return None;
    }
    Some(rel.to_string())
}

fn is_cac_config_file(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    name == "railway.json" || name == "railway.toml"
}

async fn project_name_for_emit(cwd: &Path, services: &[CacService]) -> String {
    if let Ok(configs) = Configs::new() {
        if let Ok(linked) = configs.get_linked_project().await {
            if let Some(name) = linked.name.filter(|name| !name.is_empty()) {
                return name;
            }
        }
    }
    git_root(cwd)
        .and_then(|root| root.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|name| !name.is_empty())
        .or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| {
            services
                .first()
                .map(|service| service.name.clone())
                .unwrap_or_else(|| "app".to_string())
        })
}

fn parse_cac_file(path: &Path) -> Result<CacFile> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "toml" => toml::from_str(&contents)
            .with_context(|| format!("Failed to parse TOML {}", path.display())),
        "json" => serde_json::from_str(&contents)
            .with_context(|| format!("Failed to parse JSON {}", path.display())),
        other => bail!("Unsupported Config as Code extension: .{other}"),
    }
}

fn render_migrated(
    graph: &runner::DesiredGraph,
    services: &[CacService],
    lang: AuthoringLang,
    named_partial: bool,
    variables_managed: bool,
) -> String {
    let services = if named_partial {
        &services[..services.len().min(1)]
    } else {
        services
    };
    let mut graph = graph.clone();
    if named_partial {
        if let Some(service) = services.first() {
            let name = service.name.clone();
            graph
                .resources
                .retain(|resource| resource.r#type == "service" && resource.name == name);
            for resource in &mut graph.resources {
                resource.group_id = None;
                resource.volume_attachments = None;
            }
        }
    }

    let mut bare_replicas = Vec::new();
    for service in services {
        if let Some(count) = overlay_cac_service(&mut graph, service) {
            bare_replicas.push((service.name.clone(), count));
        }
    }

    let mut rendered = super::render_graph_as_railway(&graph, true, lang, variables_managed);
    rendered = inject_cac_lines(&rendered, services, &bare_replicas, lang);
    if let Some(service) = named_partial.then(|| services.first()).flatten() {
        rendered = insert_partial(&rendered, lang, &service.name);
    }
    rendered
}

fn new_service(name: &str) -> runner::DesiredResource {
    runner::DesiredResource {
        address: Some(format!("service.{name}")),
        r#type: "service".into(),
        name: name.to_string(),
        engine: None,
        variables: None,
        source: None,
        build: None,
        deploy: None,
        networking: None,
        volume_attachments: None,
        volume: None,
        config: None,
        group_id: None,
        tracing: None,
        cdn: None,
        kind: None,
        image: None,
        cluster_role: None,
    }
}

/// Returns a bare replica count the pull renderer cannot emit (`replicas: N`
/// with no region). Region placement is written onto the graph instead.
fn overlay_cac_service(graph: &mut runner::DesiredGraph, service: &CacService) -> Option<i64> {
    let mut matched = false;
    let mut bare_replicas = None;
    for resource in graph
        .resources
        .iter_mut()
        .filter(|resource| resource.r#type == "service" && resource.name == service.name)
    {
        matched = true;
        bare_replicas = apply_cac_fields(resource, &service.cac);
    }
    if !matched {
        let mut resource = new_service(&service.name);
        bare_replicas = apply_cac_fields(&mut resource, &service.cac);
        graph.resources.push(resource);
    }
    bare_replicas
}

fn apply_cac_fields(resource: &mut runner::DesiredResource, cac: &CacFile) -> Option<i64> {
    if let Some(builder) = &cac.build.builder {
        object_mut(&mut resource.build).insert("builder".into(), json!(builder));
    }
    if let Some(path) = &cac.build.dockerfile_path {
        object_mut(&mut resource.build).insert("dockerfilePath".into(), json!(path));
    }
    if let Some(patterns) = &cac.build.watch_patterns {
        object_mut(&mut resource.build).insert("watchPatterns".into(), json!(patterns));
    }
    if let Some(cmd) = &cac.build.build_command {
        object_mut(&mut resource.build).insert("buildCommand".into(), json!(cmd));
    }
    if !cac_has_deploy_fields(&cac.deploy) {
        return None;
    }
    let deploy = object_mut(&mut resource.deploy);
    if let Some(cmd) = &cac.deploy.start_command {
        deploy.insert("startCommand".into(), json!(cmd));
    }
    if let Some(path) = &cac.deploy.healthcheck_path {
        deploy.insert("healthcheckPath".into(), json!(path));
    }
    if let Some(timeout) = cac.deploy.healthcheck_timeout {
        deploy.insert("healthcheckTimeout".into(), json!(timeout));
    }
    if let Some(pre) = &cac.deploy.pre_deploy_command {
        deploy.insert("preDeployCommand".into(), pre.clone());
    }
    if let Some(timeout) = cac.deploy.pre_deploy_timeout_seconds {
        deploy.insert("preDeployTimeoutSeconds".into(), json!(timeout));
    }
    apply_replica_fields(deploy, &cac.deploy)
}

fn cac_has_deploy_fields(deploy: &CacDeploy) -> bool {
    deploy.start_command.is_some()
        || deploy.pre_deploy_command.is_some()
        || deploy.pre_deploy_timeout_seconds.is_some()
        || deploy.healthcheck_path.is_some()
        || deploy.healthcheck_timeout.is_some()
        || deploy.num_replicas.is_some()
        || deploy.region.is_some()
        || deploy.multi_region_config.is_some()
}

fn apply_replica_fields(
    deploy: &mut serde_json::Map<String, JsonValue>,
    cac: &CacDeploy,
) -> Option<i64> {
    if let Some(regions) = &cac.multi_region_config {
        deploy.insert("multiRegionConfig".into(), regions.clone());
        deploy.remove("numReplicas");
        return None;
    }
    if let Some(region) = &cac.region {
        deploy.insert(
            "multiRegionConfig".into(),
            json!({ region: { "numReplicas": 1 } }),
        );
        deploy.remove("numReplicas");
        return None;
    }
    let Some(count) = cac.num_replicas else {
        return None;
    };
    if let Some(regions) = deploy
        .get("multiRegionConfig")
        .and_then(JsonValue::as_object)
        .cloned()
    {
        let mut regions = regions;
        for config in regions.values_mut() {
            if let Some(obj) = config.as_object_mut() {
                obj.insert("numReplicas".into(), json!(count));
            }
        }
        deploy.insert("multiRegionConfig".into(), JsonValue::Object(regions));
        deploy.remove("numReplicas");
        return None;
    }
    deploy.remove("numReplicas");
    Some(count)
}

fn object_mut(slot: &mut Option<JsonValue>) -> &mut serde_json::Map<String, JsonValue> {
    if slot.as_ref().and_then(JsonValue::as_object).is_none() {
        *slot = Some(json!({}));
    }
    slot.as_mut().unwrap().as_object_mut().unwrap()
}

fn cac_extra_lines(cac: &CacFile, replicas: Option<i64>, lang: AuthoringLang) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(count) = replicas {
        lines.push(lang.config_field("replicas", &count.to_string()));
    }
    let comment = |text: String| match lang {
        AuthoringLang::TypeScript => format!("    // {text}"),
        AuthoringLang::Python => format!("        # {text}"),
        AuthoringLang::Go => format!("\t\t// {text}"),
    };
    if let Some(cron) = &cac.deploy.cron_schedule {
        lines.push(comment(format!(
            "cronSchedule from CaC: {}",
            js_string(cron)
        )));
    }
    lines
}

fn inject_cac_lines(
    rendered: &str,
    services: &[CacService],
    bare_replicas: &[(String, i64)],
    lang: AuthoringLang,
) -> String {
    let mut out = rendered.to_string();
    for service in services {
        let replicas = bare_replicas
            .iter()
            .find(|(name, _)| name == &service.name)
            .map(|(_, count)| *count);
        let lines = cac_extra_lines(&service.cac, replicas, lang);
        if lines.is_empty() {
            continue;
        }
        out = insert_service_lines(&out, &js_string(&service.name), &lines, lang);
    }
    out
}

fn insert_service_lines(
    rendered: &str,
    lit: &str,
    lines: &[String],
    lang: AuthoringLang,
) -> String {
    let block = lines.join("\n");
    match lang {
        AuthoringLang::TypeScript => {
            let with_body = format!("service({lit}, {{");
            if let Some(idx) = rendered.find(&with_body) {
                return insert_after(rendered, idx + with_body.len(), &block);
            }
            let bare = format!("service({lit})");
            rendered.replacen(&bare, &format!("service({lit}, {{\n{block}\n  }})"), 1)
        }
        AuthoringLang::Python => {
            let with_body = format!("service(\n        {lit},");
            if let Some(idx) = rendered.find(&with_body) {
                return insert_after(rendered, idx + with_body.len(), &block);
            }
            let bare = format!("service({lit})");
            rendered.replacen(
                &bare,
                &format!("service(\n        {lit},\n{block}\n    )"),
                1,
            )
        }
        AuthoringLang::Go => {
            let with_body = format!("railway.ServiceNamed({lit}, railway.ServiceConfig{{");
            if let Some(idx) = rendered.find(&with_body) {
                return insert_after(rendered, idx + with_body.len(), &block);
            }
            let bare = format!("railway.ServiceNamed({lit}, nil)");
            rendered.replacen(
                &bare,
                &format!("railway.ServiceNamed({lit}, railway.ServiceConfig{{\n{block}\n  }})"),
                1,
            )
        }
    }
}

fn insert_after(rendered: &str, at: usize, block: &str) -> String {
    let mut out = String::with_capacity(rendered.len() + block.len() + 1);
    out.push_str(&rendered[..at]);
    out.push('\n');
    out.push_str(block);
    out.push_str(&rendered[at..]);
    out
}

fn partial_note(prefix: &str) -> String {
    format!(
        "{prefix} This repository manages only its own resources in the environment. Other\n{prefix} repositories export their own partial name.\n{prefix} See https://docs.railway.com/infrastructure-as-code#multi-repo-projects"
    )
}

fn insert_partial(rendered: &str, lang: AuthoringLang, name: &str) -> String {
    let partial = js_string(name);
    match lang {
        AuthoringLang::TypeScript => {
            let block = format!(
                "\n{}\nexport const partial = {partial};\n",
                partial_note("//")
            );
            rendered.replacen(
                "\n\nexport default defineRailway",
                &format!("{block}export default defineRailway"),
                1,
            )
        }
        AuthoringLang::Python => {
            let block = format!("\n{}\nPARTIAL = {partial}\n", partial_note("#"));
            rendered.replacen(
                "\n\n\n@define_railway",
                &format!("{block}@define_railway"),
                1,
            )
        }
        AuthoringLang::Go => {
            let block = format!("\n{}\nconst Partial = {partial}\n", partial_note("//"));
            rendered.replacen("\n\nfunc Railway", &format!("{block}func Railway"), 1)
        }
    }
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{:?}", value))
}

// ===== Cutover / undo / status =====
//
// Generate only writes files. Switching services off Config as Code is a
// separate, explicit, reversible step: it clears each service's config-file
// path so IaC can manage it, after saving a snapshot of
// the previous paths so the switch can be undone.

const SNAPSHOT_FILE: &str = ".cac-migration.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CutoverSnapshot {
    version: u32,
    environment_id: String,
    environment_name: Option<String>,
    created_at: String,
    services: Vec<SnapshotService>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SnapshotService {
    service_id: String,
    service_name: String,
    railway_config_file: String,
}

/// A service in the linked environment that still reads Config as Code.
struct CacInstance {
    service_id: String,
    service_name: String,
    config_file: String,
}

const AUTO_DETECTED_LABEL: &str = "auto-detected railway.toml/json";

/// An empty path means the service reads a root config file it auto-detected.
fn config_file_label(config_file: &str) -> &str {
    if config_file.is_empty() {
        AUTO_DETECTED_LABEL
    } else {
        config_file
    }
}

fn snapshot_path(cwd: &Path) -> PathBuf {
    cwd.join(".railway").join(SNAPSHOT_FILE)
}

fn write_snapshot(cwd: &Path, snapshot: &CutoverSnapshot) -> Result<()> {
    fs::create_dir_all(cwd.join(".railway"))?;
    let path = snapshot_path(cwd);
    let body = serde_json::to_string_pretty(snapshot)?;
    fs::write(&path, body).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn read_snapshot(cwd: &Path) -> Result<Option<CutoverSnapshot>> {
    let path = snapshot_path(cwd);
    match fs::read_to_string(&path) {
        Ok(contents) => Ok(Some(
            serde_json::from_str(&contents)
                .with_context(|| format!("Failed to parse {}", path.display()))?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn find_authoring_file(cwd: &Path) -> Option<PathBuf> {
    const NAMES: &[&str] = &["railway.ts", "railway.py", "railway.go"];
    for dir in [cwd.to_path_buf(), cwd.join(".railway")] {
        for name in NAMES {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Evaluate the authoring file to learn which services (and databases) it
/// declares, so cutover never touches a service that hasn't been migrated yet.
async fn declared_services(cwd: &Path) -> Result<HashSet<String>> {
    let file = find_authoring_file(cwd).context(
        "No .railway/railway.{ts,py,go} found. Run `railway config migrate --apply` first.",
    )?;
    let ctx = match Configs::new() {
        Ok(configs) => match configs.get_linked_project().await {
            Ok(linked) => EvalContext::from_linked_project(&linked, "migrate"),
            Err(_) => EvalContext::default(),
        },
        Err(_) => EvalContext::default(),
    };
    let evaluated = evaluate_file_with_context(&file, &ctx)?;
    Ok(evaluated
        .graph
        .resources
        .iter()
        .filter(|resource| {
            matches!(
                resource.get("type").and_then(JsonValue::as_str),
                Some("service") | Some("database")
            )
        })
        .filter_map(|resource| resource.get("name").and_then(JsonValue::as_str))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

async fn fetch_cac_instances(configs: &Configs, environment_id: &str) -> Result<Vec<CacInstance>> {
    #[derive(Deserialize)]
    struct EnvQuery {
        environment: EnvNode,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EnvNode {
        service_instances: Conn,
    }
    #[derive(Deserialize)]
    struct Conn {
        edges: Vec<Edge>,
    }
    #[derive(Deserialize)]
    struct Edge {
        node: Node,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        service_id: String,
        service_name: String,
        railway_config_file: Option<String>,
        #[serde(default)]
        uses_config_as_code: bool,
    }

    let client = GQLClient::new_authorized(configs)?;
    let endpoint = configs.get_backboard();
    let vars = json!({ "id": environment_id });
    let query = |fields: &str| {
        format!(
            "query IacCutoverInstances($id: String!) {{ environment(id: $id) {{ serviceInstances(first: 1000) {{ edges {{ node {{ serviceId serviceName railwayConfigFile {fields} }} }} }} }} }}"
        )
    };
    // Older servers lack usesConfigAsCode; fall back to stored paths only.
    let edges = match post_graphql_raw::<EnvQuery, _>(
        &client,
        &endpoint,
        &query("usesConfigAsCode"),
        vars.clone(),
    )
    .await
    {
        Ok(data) => data,
        Err(err) if err.to_string().contains("usesConfigAsCode") => {
            post_graphql_raw::<EnvQuery, _>(&client, &endpoint, &query(""), vars).await?
        }
        Err(err) => return Err(err.into()),
    }
    .environment
    .service_instances
    .edges;

    Ok(edges
        .into_iter()
        .filter_map(|edge| {
            cac_instance(
                edge.node.service_id,
                edge.node.service_name,
                edge.node.railway_config_file,
                edge.node.uses_config_as_code,
            )
        })
        .collect())
}

fn cac_instance(
    service_id: String,
    service_name: String,
    railway_config_file: Option<String>,
    uses_config_as_code: bool,
) -> Option<CacInstance> {
    let config_file = railway_config_file.unwrap_or_default().trim().to_string();
    if config_file.is_empty() && !uses_config_as_code {
        return None;
    }
    Some(CacInstance {
        service_id,
        service_name,
        config_file,
    })
}

async fn set_config_file(
    configs: &Configs,
    service_id: &str,
    environment_id: &str,
    value: &str,
) -> Result<()> {
    let client = GQLClient::new_authorized(configs)?;
    let vars = mutations::service_instance_update::Variables {
        service_id: service_id.to_string(),
        environment_id: Some(environment_id.to_string()),
        input: mutations::service_instance_update::ServiceInstanceUpdateInput {
            railway_config_file: Some(value.to_string()),
            ..Default::default()
        },
    };
    post_graphql::<ServiceInstanceUpdate, _>(&client, configs.get_backboard(), vars).await?;
    Ok(())
}

async fn cutover(args: &CutoverArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let declared = declared_services(&cwd).await?;
    run_cutover(declared, args.service.as_deref(), args.yes).await
}

/// Switch the declared services that still read Config as Code over to IaC.
/// `assume_yes` skips the final confirmation (the caller already confirmed),
/// but the affected services and the warning are always shown first.
async fn run_cutover(
    declared: HashSet<String>,
    service_filter: Option<&str>,
    assume_yes: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let configs = Configs::new()?;
    let linked = configs
        .get_linked_project()
        .await
        .context("No linked project. Run `railway link` first.")?;
    let environment_id = linked
        .environment
        .clone()
        .context("No linked environment. Run `railway link` first.")?;
    let env_label = linked
        .environment_name
        .clone()
        .unwrap_or_else(|| environment_id.clone());

    let mut targets: Vec<CacInstance> = fetch_cac_instances(&configs, &environment_id)
        .await?
        .into_iter()
        .filter(|instance| declared.contains(&instance.service_name))
        .filter(|instance| service_filter.is_none_or(|name| instance.service_name == name))
        .collect();
    targets.sort_by(|a, b| a.service_name.cmp(&b.service_name));

    if targets.is_empty() {
        if let Some(name) = service_filter {
            bail!(
                "Service {name} is not managed by Config as Code in {env_label}, or is not declared in your IaC file."
            );
        }
        eprintln!(
            "{} No declared services are still on Config as Code in {}.",
            "Nothing to do.".green().bold(),
            env_label.cyan()
        );
        return Ok(());
    }

    eprintln!("{}", "Cutover".bold());
    eprintln!("  {}  {}", "Environment".dimmed(), env_label.cyan());
    eprintln!();
    eprintln!(
        "This switches {} service(s) off Config as Code:",
        targets.len().to_string().cyan()
    );
    for target in &targets {
        eprintln!(
            "  {} {}  clears {}",
            "-".red(),
            target.service_name.cyan(),
            config_file_label(&target.config_file).dimmed()
        );
    }
    eprintln!();
    eprintln!(
        "{} This does not start a deployment. The next deploy stops reading the old file.\n  Environments that inherit {} pick up the cleared path too.",
        "!".red().bold(),
        env_label.cyan()
    );
    eprintln!(
        "{} Current paths are saved to {} — undo with {}.",
        "!".yellow().bold(),
        ".railway/.cac-migration.json".cyan(),
        "railway config migrate undo".cyan()
    );
    eprintln!();

    if !assume_yes
        && !prompt_confirm_with_default("Switch these services off Config as Code?", false)?
    {
        eprintln!(
            "\n{} No changes made. When you're ready: {}",
            "Aborted.".yellow().bold(),
            "railway config migrate cutover".cyan()
        );
        return Ok(());
    }

    // Snapshot before mutating so undo always has the previous paths.
    let snapshot = CutoverSnapshot {
        version: 1,
        environment_id: environment_id.clone(),
        environment_name: linked.environment_name.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        services: targets
            .iter()
            .map(|target| SnapshotService {
                service_id: target.service_id.clone(),
                service_name: target.service_name.clone(),
                railway_config_file: target.config_file.clone(),
            })
            .collect(),
    };
    write_snapshot(&cwd, &snapshot)?;

    for target in &targets {
        set_config_file(&configs, &target.service_id, &environment_id, "")
            .await
            .with_context(|| {
                format!(
                    "Failed to switch {} off Config as Code. Run `railway config migrate undo` to restore, or clear it in the dashboard.",
                    target.service_name
                )
            })?;
        eprintln!(
            "{} {} off Config as Code",
            "Switched".green().bold(),
            target.service_name.cyan()
        );
    }

    eprintln!("\n{}", "Next".bold());
    eprintln!(
        "  {} {}   preview the IaC changes",
        "•".dimmed(),
        "railway config plan".cyan()
    );
    eprintln!(
        "  {} {}  hand management to IaC",
        "•".dimmed(),
        "railway config apply".cyan()
    );
    eprintln!(
        "\n{} Changed your mind? {} restores the paths above.",
        "Note:".dimmed(),
        "railway config migrate undo".cyan()
    );
    Ok(())
}

async fn undo(args: &UndoArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let snapshot = read_snapshot(&cwd)?
        .context("No cutover snapshot found (.railway/.cac-migration.json). Nothing to undo.")?;
    let configs = Configs::new()?;
    let linked = configs
        .get_linked_project()
        .await
        .context("No linked project. Run `railway link` first.")?;
    let environment_id = linked
        .environment
        .clone()
        .context("No linked environment. Run `railway link` first.")?;
    if environment_id != snapshot.environment_id {
        bail!(
            "The snapshot was taken for environment {}. Link that environment before running undo.",
            snapshot
                .environment_name
                .as_deref()
                .unwrap_or(&snapshot.environment_id)
        );
    }
    if snapshot.services.is_empty() {
        eprintln!(
            "{} The snapshot has no services to restore.",
            "Nothing to do.".green().bold()
        );
        return Ok(());
    }

    eprintln!("{}", "Undo cutover".bold());
    eprintln!(
        "Restores the Config as Code path for {} service(s):",
        snapshot.services.len().to_string().cyan()
    );
    for service in &snapshot.services {
        if service.railway_config_file.is_empty() {
            eprintln!(
                "  {} {}  {} — can't be restored",
                "!".yellow(),
                service.service_name.cyan(),
                AUTO_DETECTED_LABEL.dimmed()
            );
            continue;
        }
        eprintln!(
            "  {} {}  {}",
            "+".green(),
            service.service_name.cyan(),
            service.railway_config_file.dimmed()
        );
    }
    eprintln!(
        "{} Paths are restored. This does not start a deployment.",
        "!".yellow().bold()
    );
    eprintln!();

    if !args.yes && !prompt_confirm_with_default("Restore these Config as Code paths?", false)? {
        eprintln!("\n{} No changes made.", "Aborted.".yellow().bold());
        return Ok(());
    }

    let mut restored = 0;
    for service in &snapshot.services {
        // Auto-detection was cleared server-side; there is no path to put back.
        if service.railway_config_file.is_empty() {
            eprintln!(
                "{} {} used an auto-detected config file. Undo can't restore that; set its config file path in the dashboard to read it again.",
                "Skipped".yellow().bold(),
                service.service_name.cyan()
            );
            continue;
        }
        set_config_file(
            &configs,
            &service.service_id,
            &environment_id,
            &service.railway_config_file,
        )
        .await
        .with_context(|| {
            format!(
                "Failed to restore Config as Code on {}.",
                service.service_name
            )
        })?;
        eprintln!(
            "{} {} → {}",
            "Restored".green().bold(),
            service.service_name.cyan(),
            service.railway_config_file.dimmed()
        );
        restored += 1;
    }

    // Consume the snapshot so a second undo can't replay a stale state.
    let _ = fs::remove_file(snapshot_path(&cwd));
    if restored > 0 {
        eprintln!(
            "\n{} Services are back on Config as Code.",
            "Done.".green().bold()
        );
    }
    Ok(())
}

async fn migrate_status() -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let configs = Configs::new()?;
    let linked = configs
        .get_linked_project()
        .await
        .context("No linked project. Run `railway link` first.")?;
    let environment_id = linked
        .environment
        .clone()
        .context("No linked environment. Run `railway link` first.")?;
    let env_label = linked
        .environment_name
        .clone()
        .unwrap_or_else(|| environment_id.clone());

    let authoring = find_authoring_file(&cwd);
    let declared = if authoring.is_some() {
        declared_services(&cwd).await.ok()
    } else {
        None
    };
    let instances = fetch_cac_instances(&configs, &environment_id).await?;

    eprintln!("{}", "Migration status".bold());
    eprintln!("  {}  {}", "Environment".dimmed(), env_label.cyan());
    match &authoring {
        Some(file) => eprintln!(
            "  {}     {}",
            "IaC file".dimmed(),
            display_rel(&cwd, file).cyan()
        ),
        None => eprintln!(
            "  {}     {}",
            "IaC file".dimmed(),
            "none — run `railway config migrate --apply`".yellow()
        ),
    }
    eprintln!();

    if instances.is_empty() {
        eprintln!(
            "{} No services in {} read Config as Code.",
            "✓".green(),
            env_label.cyan()
        );
    } else {
        eprintln!(
            "Still on Config as Code ({}):",
            instances.len().to_string().cyan()
        );
        for instance in &instances {
            let marker = match &declared {
                Some(set) if set.contains(&instance.service_name) => "declared in IaC".green(),
                Some(_) => "not in IaC file".yellow(),
                None => "".normal(),
            };
            eprintln!(
                "  {} {}  {}  {}",
                "-".red(),
                instance.service_name.cyan(),
                config_file_label(&instance.config_file).dimmed(),
                marker
            );
        }
    }

    if let Some(snapshot) = read_snapshot(&cwd)? {
        eprintln!(
            "\n{} A cutover snapshot exists ({} service(s)). Undo with {}.",
            "Note:".dimmed(),
            snapshot.services.len().to_string().cyan(),
            "railway config migrate undo".cyan()
        );
    }

    eprintln!("\n{}", "Next".bold());
    if authoring.is_none() {
        eprintln!(
            "  {} {}   generate the IaC file",
            "•".dimmed(),
            "railway config migrate --apply".cyan()
        );
    } else if !instances.is_empty() {
        eprintln!(
            "  {} {}   switch declared services off Config as Code",
            "•".dimmed(),
            "railway config migrate cutover".cyan()
        );
    } else {
        eprintln!(
            "  {} {}   preview the IaC changes",
            "•".dimmed(),
            "railway config plan".cyan()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc(name: &str, cac: CacFile) -> CacService {
        CacService {
            name: name.to_string(),
            path: PathBuf::from(name),
            cac,
        }
    }

    fn emit(
        project: &str,
        services: &[CacService],
        lang: AuthoringLang,
        named_partial: bool,
    ) -> String {
        render_migrated(
            &runner::DesiredGraph {
                project: Some(runner::DesiredProject {
                    name: project.to_string(),
                }),
                resources: Vec::new(),
            },
            services,
            lang,
            named_partial,
            true,
        )
    }

    #[test]
    fn migrates_shared_config_only_for_the_linked_environment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("apps/shared/railway.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"build":{"buildCommand":"pnpm build"}}"#).unwrap();
        let config = json!({
            "services": {
                "web-id": { "configFile": "/apps/shared/railway.json" },
                "worker-id": { "configFile": "./apps/shared/railway.json" }
            }
        });
        let names = BTreeMap::from([
            ("web-id".into(), "web".into()),
            ("worker-id".into(), "worker".into()),
        ]);
        let unrelated = root.join("apps/unrelated/railway.json");
        fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        fs::write(&unrelated, "not valid JSON").unwrap();
        let index = index_environment_cac(root, &config, &names, None).unwrap();
        let services = discover_cac_services_from_index(root, &index, None).unwrap();
        assert_eq!(
            services
                .iter()
                .map(|service| service.name.as_str())
                .collect::<Vec<_>>(),
            ["web", "worker"]
        );
        for service in &services {
            assert_eq!(service.path, path);
            assert_eq!(
                service.cac.build.build_command.as_deref(),
                Some("pnpm build")
            );
        }

        for name in ["web", "worker"] {
            let selected = discover_cac_services_from_index(root, &index, Some(name)).unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].name, name);
            assert_eq!(selected[0].path, path);
        }

        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "example".into(),
            }),
            resources: vec![
                graph_resource(
                    "service",
                    "web",
                    None,
                    None,
                    preserve(&["WEB_ONLY", "SHARED"]),
                ),
                graph_resource("service", "worker", None, None, preserve(&["SHARED"])),
            ],
        };
        let out = render_migrated(&graph, &services, AuthoringLang::TypeScript, false, true);
        assert!(out.contains("service(\"web\""), "{out}");
        assert!(out.contains("service(\"worker\""), "{out}");
        assert!(!out.contains("unrelated"), "{out}");
        assert!(!out.contains("export const partial"), "{out}");
        assert_eq!(out.matches("WEB_ONLY: preserve()").count(), 1, "{out}");
        assert_eq!(out.matches("SHARED: preserve()").count(), 2, "{out}");
        assert_eq!(out.matches("build: \"pnpm build\"").count(), 2, "{out}");
        delete_cac_files(root, &services).unwrap();
        assert!(!path.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn discovers_default_paths_using_environment_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for relative in [
            "railway.toml",
            "railway.json",
            "apps/backend/railway.toml",
            "apps/frontend/railway.json",
            "apps/unrelated/railway.toml",
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, if relative.ends_with("json") { "{}" } else { "" }).unwrap();
        }
        let config = json!({ "services": {
            "api": { "source": { "repo": "acme/commerce", "rootDirectory": "/apps/backend" } },
            "web": { "source": { "repo": "acme/commerce", "rootDirectory": "./apps/frontend" } },
            "worker": { "source": { "repo": "acme/commerce" } },
            "foreign": { "source": { "repo": "acme/other" }, "configFile": "/railway.json" },
            "db": { "source": { "image": "postgres:17" } }
        }});
        let names = BTreeMap::from([
            ("api".into(), "api-service".into()),
            ("web".into(), "web-service".into()),
            ("worker".into(), "worker".into()),
            ("foreign".into(), "foreign".into()),
            ("db".into(), "db".into()),
            ("not-in-environment".into(), "unrelated".into()),
        ]);
        let index = index_environment_cac(root, &config, &names, Some("Acme/Commerce")).unwrap();
        let services = discover_cac_services_from_index(root, &index, None).unwrap();
        assert_eq!(
            services
                .iter()
                .map(|service| (
                    service.name.as_str(),
                    service.path.strip_prefix(root).unwrap()
                ))
                .collect::<Vec<_>>(),
            [
                ("api-service", Path::new("apps/backend/railway.toml")),
                ("web-service", Path::new("railway.toml")),
                ("worker", Path::new("railway.toml")),
            ]
        );

        fs::remove_file(root.join("railway.toml")).unwrap();
        let index = index_environment_cac(root, &config, &names, Some("acme/commerce")).unwrap();
        let web = discover_cac_services_from_index(root, &index, Some("web-service")).unwrap();
        assert_eq!(web[0].path, root.join("apps/frontend/railway.json"));
    }

    #[test]
    fn does_not_guess_when_environment_mapping_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("railway.json"), "{}").unwrap();
        let names = BTreeMap::from([("api-id".into(), "api".into())]);
        let config = json!({ "services": { "api-id": { "configFile": "/missing/railway.json" } } });
        let index = index_environment_cac(root, &config, &names, None).unwrap();
        let err = discover_cac_services_from_index(root, &index, None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("missing/railway.json"));
        assert!(err.to_string().contains("api"));
        assert!(discover_cac_services_from_index(root, &[], None).is_err());
        assert!(index_environment_cac(root, &config, &BTreeMap::new(), None).is_err());
    }

    #[test]
    fn normalizes_config_file_paths_relative_to_root() {
        let root = Path::new("/repo");
        for input in [
            "/frontend/railway.json",
            "./frontend/railway.json",
            "frontend/railway.json",
        ] {
            let rel = normalize_config_file_path(input).unwrap();
            assert_eq!(
                root.join(rel),
                root.join("frontend/railway.json"),
                "{input}"
            );
        }
        for input in ["/railway.toml", "./railway.toml", "railway.toml"] {
            let rel = normalize_config_file_path(input).unwrap();
            assert_eq!(root.join(rel), root.join("railway.toml"), "{input}");
        }
    }

    #[test]
    fn rejects_config_file_paths_escaping_root() {
        assert_eq!(normalize_config_file_path("../x/railway.json"), None);
        assert_eq!(
            normalize_config_file_path("/frontend/../../x/railway.json"),
            None
        );
        #[cfg(windows)]
        for path in [
            "C:\\Users\\x",
            "C:/x/railway.json",
            "C:railway.json",
            "\\\\?\\C:\\x\\railway.json",
            "frontend/C:/railway.json",
        ] {
            assert_eq!(normalize_config_file_path(path), None, "{path}");
        }
    }

    #[test]
    fn emits_build_and_start() {
        let cac = CacFile {
            build: CacBuild {
                build_command: Some("pnpm build".into()),
                ..Default::default()
            },
            deploy: CacDeploy {
                start_command: Some("pnpm start".into()),
                healthcheck_path: Some("/health".into()),
                ..Default::default()
            },
        };
        let services = [svc("api", cac)];
        let out = emit("api", &services, AuthoringLang::TypeScript, true);
        assert!(out.contains("build: \"pnpm build\""));
        assert!(out.contains("start: \"pnpm start\""));
        assert!(out.contains("healthcheck: \"/health\""));
        assert!(out.contains("service(\"api\""));
        assert!(out.contains("export const partial = \"api\""));
        let py = emit("api", &services, AuthoringLang::Python, true);
        assert!(py.contains("from railway_sdk import"));
        assert!(py.contains("PARTIAL = \"api\""));
        let go = emit("api", &services, AuthoringLang::Go, true);
        assert!(go.contains("github.com/railwayapp/railway-go-sdk"));
        assert!(go.contains("railway.ServiceNamed"));
        assert!(go.contains("const Partial = \"api\""));
    }

    #[test]
    fn emits_pre_deploy_as_a_real_field() {
        let cac = CacFile {
            deploy: CacDeploy {
                start_command: Some("node index.js".into()),
                pre_deploy_command: Some(serde_json::json!(["npx prisma migrate deploy"])),
                ..Default::default()
            },
            ..Default::default()
        };
        let services = [svc("api", cac)];
        let out = emit("api", &services, AuthoringLang::TypeScript, true);
        assert!(out.contains("preDeploy: \"npx prisma migrate deploy\""));
        assert!(!out.contains("// preDeployCommand from CaC"));
    }

    #[test]
    fn emits_pre_deploy_timeout_under_deploy() {
        let cac = CacFile {
            deploy: CacDeploy {
                pre_deploy_command: Some(serde_json::json!(["npx prisma migrate deploy"])),
                pre_deploy_timeout_seconds: Some(600),
                ..Default::default()
            },
            ..Default::default()
        };
        let services = [svc("api", cac)];
        let out = emit("api", &services, AuthoringLang::TypeScript, true);
        assert!(out.contains("deploy: { preDeployTimeoutSeconds: 600 }"));
    }

    #[test]
    fn merges_multiple_services_without_a_partial() {
        let web = svc(
            "web",
            CacFile {
                build: CacBuild {
                    build_command: Some("pnpm --filter web build".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let api = svc(
            "api",
            CacFile {
                deploy: CacDeploy {
                    start_command: Some("node server.js".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let out = emit("acme", &[web, api], AuthoringLang::TypeScript, false);
        assert!(out.contains("service(\"web\""));
        assert!(out.contains("service(\"api\""));
        assert!(out.contains("project(\"acme\""));
        assert!(out.contains("resources: [web, api]"));
        assert!(!out.contains("export const partial"));
    }

    #[test]
    fn service_filter_selects_matching_service() {
        let mut services = vec![
            svc("web", CacFile::default()),
            svc("api", CacFile::default()),
        ];
        apply_service_filter(&mut services, Some("api")).unwrap();
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "api");
    }

    #[test]
    fn service_filter_does_not_rename_a_single_service() {
        let mut services = vec![svc("worker", CacFile::default())];
        let err = apply_service_filter(&mut services, Some("web")).unwrap_err();
        assert!(
            err.to_string()
                .contains("No Config as Code file found for service web")
        );
    }

    #[test]
    fn service_filter_errors_when_nothing_matches_multiple() {
        let mut services = vec![
            svc("web", CacFile::default()),
            svc("api", CacFile::default()),
        ];
        let err = apply_service_filter(&mut services, Some("worker")).unwrap_err();
        assert!(err.to_string().contains("worker"));
    }

    #[test]
    fn parses_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("railway.toml");
        fs::write(
            &path,
            r#"
[build]
buildCommand = "cargo build"
[deploy]
startCommand = "./app"
healthcheckPath = "/"
"#,
        )
        .unwrap();
        let cac = parse_cac_file(&path).unwrap();
        assert_eq!(cac.build.build_command.as_deref(), Some("cargo build"));
        assert_eq!(cac.deploy.start_command.as_deref(), Some("./app"));
    }

    #[test]
    fn snapshot_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(read_snapshot(cwd).unwrap().is_none());
        let snapshot = CutoverSnapshot {
            version: 1,
            environment_id: "env-1".into(),
            environment_name: Some("production".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            services: vec![SnapshotService {
                service_id: "svc-1".into(),
                service_name: "web".into(),
                railway_config_file: "packages/web/railway.json".into(),
            }],
        };
        write_snapshot(cwd, &snapshot).unwrap();
        let restored = read_snapshot(cwd).unwrap().expect("snapshot present");
        assert_eq!(restored.environment_id, "env-1");
        assert_eq!(restored.services.len(), 1);
        assert_eq!(restored.services[0].service_name, "web");
        assert_eq!(
            restored.services[0].railway_config_file,
            "packages/web/railway.json"
        );
    }

    #[test]
    fn includes_instances_with_auto_detected_config() {
        let stored = cac_instance(
            "a".into(),
            "api".into(),
            Some("api/railway.json".into()),
            true,
        )
        .expect("stored path");
        assert_eq!(config_file_label(&stored.config_file), "api/railway.json");
        let detected = cac_instance("b".into(), "web".into(), None, true).expect("auto-detected");
        assert_eq!(detected.config_file, "");
        assert_eq!(
            config_file_label(&detected.config_file),
            AUTO_DETECTED_LABEL
        );
        // Older servers omit the flag, so only stored paths count.
        assert!(cac_instance("c".into(), "worker".into(), Some(" ".into()), false).is_none());
        assert!(
            cac_instance(
                "d".into(),
                "cron".into(),
                Some("railway.toml".into()),
                false
            )
            .is_some()
        );
    }

    #[test]
    fn finds_authoring_file_in_cwd_and_railway_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(find_authoring_file(cwd).is_none());
        let railway = cwd.join(".railway");
        fs::create_dir_all(&railway).unwrap();
        fs::write(railway.join("railway.ts"), "export default {}").unwrap();
        assert_eq!(find_authoring_file(cwd), Some(railway.join("railway.ts")));
    }

    fn preserve(keys: &[&str]) -> Option<serde_json::Map<String, JsonValue>> {
        Some(
            keys.iter()
                .map(|key| (key.to_string(), json!({"type": "preserve"})))
                .collect(),
        )
    }

    fn graph_resource(
        kind: &str,
        name: &str,
        engine: Option<&str>,
        source: Option<JsonValue>,
        variables: Option<serde_json::Map<String, JsonValue>>,
    ) -> runner::DesiredResource {
        runner::DesiredResource {
            address: Some(format!("{kind}.{name}")),
            r#type: kind.to_string(),
            name: name.to_string(),
            engine: engine.map(str::to_string),
            variables,
            source,
            build: None,
            deploy: None,
            networking: None,
            volume_attachments: None,
            volume: None,
            config: None,
            group_id: None,
            tracing: None,
            cdn: None,
            kind: None,
            image: None,
            cluster_role: None,
        }
    }

    fn pulled_graph() -> runner::DesiredGraph {
        runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "acme".into(),
            }),
            resources: vec![
                graph_resource("database", "postgres", Some("postgres"), None, None),
                graph_resource(
                    "service",
                    "metabase",
                    None,
                    Some(json!({"image": "metabase/metabase"})),
                    None,
                ),
                graph_resource(
                    "service",
                    "api",
                    None,
                    Some(json!({"repo": "acme/api"})),
                    preserve(&["API_KEY", "DATABASE_URL"]),
                ),
            ],
        }
    }

    fn api_cac() -> CacService {
        svc(
            "api",
            CacFile {
                build: CacBuild {
                    build_command: Some("pnpm build".into()),
                    dockerfile_path: Some("Dockerfile.api".into()),
                    ..Default::default()
                },
                deploy: CacDeploy {
                    start_command: Some("pnpm start".into()),
                    healthcheck_path: Some("/health".into()),
                    ..Default::default()
                },
            },
        )
    }

    #[test]
    fn preserves_cac_build_settings_for_multiple_services() {
        for builder in ["DOCKERFILE", "NIXPACKS", "RAILPACK"] {
            let names = ["email-server", "pdf-server"];
            let mut graph = runner::DesiredGraph {
                project: Some(runner::DesiredProject {
                    name: "monorepo".into(),
                }),
                resources: names.iter().map(|name| new_service(name)).collect(),
            };
            graph.resources[0].build = Some(json!({
                "builder": "NIXPACKS",
                "buildEnvironment": "V3",
                "buildCommand": "pnpm build",
                "watchPatterns": ["/old/**/*"]
            }));
            graph.resources[1].build = Some(json!({
                "builder": "NIXPACKS",
                "buildEnvironment": "V3"
            }));
            let services = names.map(|name| {
                svc(
                    name,
                    CacFile {
                        build: CacBuild {
                            builder: Some(builder.into()),
                            watch_patterns: (builder == "DOCKERFILE").then(|| {
                                vec![
                                    "pnpm-lock.yaml".into(),
                                    format!("/apps/{name}/**/*"),
                                    "/packages/**/*".into(),
                                ]
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            });

            for lang in [
                AuthoringLang::TypeScript,
                AuthoringLang::Python,
                AuthoringLang::Go,
            ] {
                let out = render_migrated(&graph, &services, lang, false, true);
                let builder_field = match lang {
                    AuthoringLang::TypeScript => format!("builder: \"{builder}\""),
                    _ => format!("\"builder\": \"{builder}\""),
                };
                assert_eq!(out.matches(&builder_field).count(), 2, "{out}");
                assert!(out.contains("pnpm build"), "{out}");
                assert!(!out.contains("from CaC"), "{out}");
                if builder == "DOCKERFILE" {
                    assert!(!out.contains("NIXPACKS"), "{out}");
                    assert!(!out.contains("/old/**/*"), "{out}");
                    assert_eq!(out.matches("pnpm-lock.yaml").count(), 2, "{out}");
                    for name in names {
                        assert!(out.contains(&format!("/apps/{name}/**/*")), "{out}");
                    }
                }
            }
        }
    }

    #[test]
    fn overlays_cac_onto_the_pulled_graph_without_a_partial() {
        let out = render_migrated(
            &pulled_graph(),
            &[api_cac()],
            AuthoringLang::TypeScript,
            false,
            true,
        );
        assert!(out.contains("postgres(\"postgres\")"), "{out}");
        assert!(out.contains("image(\"metabase/metabase\")"), "{out}");
        assert!(out.contains("service(\"api\""), "{out}");
        let api = &out[out.find("service(\"api\"").unwrap()..];
        assert!(
            api.contains(
                "build: { buildCommand: \"pnpm build\", dockerfilePath: \"Dockerfile.api\" }"
            ),
            "{api}"
        );
        assert!(api.contains("start: \"pnpm start\""), "{api}");
        assert!(api.contains("healthcheck: \"/health\""), "{api}");
        assert!(api.contains("API_KEY: preserve()"), "{api}");
        assert!(api.contains("DATABASE_URL: preserve()"), "{api}");
        assert!(!api.contains("dockerfilePath from CaC"), "{api}");
        assert_eq!(out.matches("preserve()").count(), 2, "{out}");
        assert!(!out.contains("export const partial"), "{out}");
        assert!(!out[..out.find("service(\"api\"").unwrap()].contains("pnpm build"));
    }

    #[test]
    fn overlays_cac_in_python_and_go() {
        let graph = pulled_graph();
        let services = [api_cac()];
        let py = render_migrated(&graph, &services, AuthoringLang::Python, false, true);
        assert!(py.contains("from railway_sdk import"), "{py}");
        assert!(py.contains("def main(ctx=None):"), "{py}");
        assert!(py.contains("postgres(\"postgres\")"), "{py}");
        assert!(py.contains("image(\"metabase/metabase\")"), "{py}");
        assert!(
            py.contains(
                "build={ \"buildCommand\": \"pnpm build\", \"dockerfilePath\": \"Dockerfile.api\" }"
            ),
            "{py}"
        );
        assert!(py.contains("\"API_KEY\": preserve()"), "{py}");
        assert!(py.contains("\"DATABASE_URL\": preserve()"), "{py}");
        assert!(!py.contains("dockerfilePath from CaC"), "{py}");
        assert!(!py.contains("PARTIAL"), "{py}");

        let go = render_migrated(&graph, &services, AuthoringLang::Go, false, true);
        assert!(go.contains("package main"), "{go}");
        assert!(go.contains("func Railway(ctx railway.Context)"), "{go}");
        assert!(go.contains("railway.Postgres(\"postgres\")"), "{go}");
        assert!(go.contains("railway.Image(\"metabase/metabase\")"), "{go}");
        assert!(go.contains("railway.ServiceNamed"), "{go}");
        assert!(
            go.contains("\"build\": map[string]any{\"buildCommand\": \"pnpm build\", \"dockerfilePath\": \"Dockerfile.api\"}"),
            "{go}"
        );
        assert!(go.contains("railway.Preserve()"), "{go}");
        assert_eq!(go.matches("railway.Preserve()").count(), 2, "{go}");
        assert!(!go.contains("dockerfilePath from CaC"), "{go}");
        assert!(!go.contains("const Partial"), "{go}");
    }

    #[test]
    fn single_service_migrate_keeps_the_partial_and_only_that_service() {
        let out = render_migrated(
            &pulled_graph(),
            &[api_cac()],
            AuthoringLang::TypeScript,
            true,
            true,
        );
        assert!(out.contains("export const partial = \"api\""), "{out}");
        assert!(out.contains("service(\"api\""), "{out}");
        assert!(
            out.contains(
                "build: { buildCommand: \"pnpm build\", dockerfilePath: \"Dockerfile.api\" }"
            ),
            "{out}"
        );
        assert!(out.contains("API_KEY: preserve()"), "{out}");
        assert!(!out.contains("postgres("), "{out}");
        assert!(!out.contains("metabase"), "{out}");

        let py = render_migrated(
            &pulled_graph(),
            &[api_cac()],
            AuthoringLang::Python,
            true,
            true,
        );
        assert!(py.contains("PARTIAL = \"api\""), "{py}");
        assert!(!py.contains("postgres("), "{py}");
        let go = render_migrated(&pulled_graph(), &[api_cac()], AuthoringLang::Go, true, true);
        assert!(go.contains("const Partial = \"api\""), "{go}");
        assert!(!go.contains("Postgres"), "{go}");
    }

    #[test]
    fn adds_a_cac_service_missing_from_railway() {
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "acme".into(),
            }),
            resources: vec![graph_resource(
                "database",
                "postgres",
                Some("postgres"),
                None,
                None,
            )],
        };
        let out = render_migrated(
            &graph,
            &[svc(
                "worker",
                CacFile {
                    deploy: CacDeploy {
                        start_command: Some("node worker.js".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )],
            AuthoringLang::TypeScript,
            false,
            true,
        );
        assert!(out.contains("postgres(\"postgres\")"), "{out}");
        assert!(out.contains("service(\"worker\""), "{out}");
        assert!(out.contains("start: \"node worker.js\""), "{out}");
        assert!(!out.contains("export const partial"), "{out}");
    }
}
