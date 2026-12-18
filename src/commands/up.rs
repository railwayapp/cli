use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressFinish, ProgressStyle};
use is_terminal::IsTerminal;

use crate::{
    consts::TICK_STRING,
    controllers::{
        deployment::{BuildLogContext, stream_deploy_logs},
        environment::get_matched_environment,
        project::get_project,
        service::get_or_prompt_service,
        upload::{DeployTarball, create_deploy_tarball, upload_deploy_tarball},
    },
    subscriptions::deployment::DeploymentStatus,
    util::{
        detect::detect_services,
        git::{detect_current_branch, detect_github_remote},
        logs::{LogFormat, print_log},
    },
    workspace::{pick_workspace, workspaces},
};

use super::*;

mod build_logs;
mod deployment_events;
use build_logs::BuildLogs;
use deployment_events::{DeploymentErrors, DeploymentStream};

/// Upload and deploy project from the current directory.
///
/// If you're not signed in, signs you in or creates a Railway account
/// (single unified OAuth flow — new accounts are created on the fly)
/// via a browser, or a device code on SSH/headless sessions, then
/// chains into project + service creation and deploy. Pair with -y to
/// skip the surrounding prompts in scripted or agent-driven contexts.
#[derive(Parser)]
#[clap(
    after_help = "Examples:\n\n  railway up --service api --environment production\n  railway up ./apps/api --path-as-root --service api\n  railway up --detach --json --message \"deploy api\"\n\nAutomation notes:\n  `railway up --detach --json` starts an upload and deployment, but it does not wait for the deployment to become healthy.\n  Poll with `railway deployment list --json` and inspect logs with `railway logs --json --lines 100`.\n  To switch a locally uploaded service to GitHub autodeploys, run `railway service source connect --repo owner/repo --branch main --service api`."
)]
pub struct Args {
    path: Option<PathBuf>,

    #[clap(short, long, alias = "no-wait")]
    /// Don't attach to the log stream — start the deploy and return
    /// immediately. Use --no-wait as the alternate name in scripted
    /// flows. Combine with -y for fully unattended runs.
    detach: bool,

    #[clap(short = 'y', long)]
    /// Accept all defaults — skip the auth confirm prompt for unauthed
    /// users and skip the project-name prompt when creating a new
    /// project from this directory. OAuth itself still needs a human
    /// (browser, or device code on SSH/headless); -y just removes the
    /// surrounding prompts.
    yes: bool,

    #[clap(short, long)]
    /// Stream build logs only, then exit (equivalent to setting $CI=true).
    ci: bool,

    #[clap(short, long)]
    /// Service to deploy to (defaults to linked service)
    service: Option<String>,

    #[clap(short, long)]
    /// Environment to deploy to (defaults to linked environment)
    environment: Option<String>,

    #[clap(short = 'p', long, value_name = "PROJECT_ID")]
    /// Project ID to deploy to (defaults to linked project)
    project: Option<String>,

    #[clap(short, long)]
    /// Workspace to create a new project in (first-run / --new). Auto-selects if you only have one; otherwise prompts.
    workspace: Option<String>,

    #[clap(long)]
    /// Create a NEW project + service from this directory and deploy it,
    /// even if one is already linked. Implied on a cold/unauthenticated
    /// first run, and for `-y` when nothing is linked.
    new: bool,

    #[clap(long)]
    /// Name for a newly created project (defaults to the current
    /// directory's name). Only used when creating a new project.
    name: Option<String>,

    #[clap(long)]
    /// Don't ignore paths from .gitignore
    no_gitignore: bool,

    #[clap(long)]
    /// Use the path argument as the prefix for the archive instead of the project directory.
    path_as_root: bool,

    #[clap(long)]
    /// Verbose output
    verbose: bool,

    #[clap(long)]
    /// Output logs in JSON format (implies CI mode behavior)
    json: bool,

    #[clap(short, long)]
    /// Message to attach to the deployment
    message: Option<String>,

    #[clap(long)]
    /// Deploy this directory as a Website: a static site, or a site with a
    /// server, served from Railway's edge. Creates a Website service when the
    /// target service doesn't exist.
    website: bool,
}

pub async fn command(args: Args) -> Result<()> {
    crate::util::reporter::set_mode(args.json);

    let mut configs = Configs::new()?;

    // If the user isn't signed in, intercept early: show a clack-style
    // picker (Create New Account / Log In and Deploy), chain into the
    // login flow, then reload configs and continue with `up`. This
    // turns the previously cryptic "no token" error path into the
    // canonical first-run experience.
    let came_from_unauth_prompt = !configs.has_auth_credentials();
    if came_from_unauth_prompt {
        prompt_unauth_and_login(&args).await?;
        configs = Configs::new()?;
    }

    // Decide whether to create a fresh project from this directory.
    // `--new` always forces it. Otherwise it only applies when there's no
    // project to deploy to (no link, no `--project`): create automatically
    // when creation has been implicitly authorized — a just-completed
    // signup, an explicit `-y`, or an agent harness driving us (the agent
    // invocation is the authorization, the same signal that skips the auth
    // confirm). An interactive human with no link gets a choice
    // (create / link / cancel) instead of a silent create. Pure automation
    // (no link, no flag, no agent) falls through to the standard "no
    // project" error below — we never silently create from a script.
    let ctx = crate::exec_context::ExecutionContext::detect(args.json, args.ci);
    if args.new {
        return deploy_new_project(&args).await;
    }
    if args.project.is_none() && configs.get_linked_project().await.is_err() {
        if came_from_unauth_prompt || args.yes || ctx.agent_implicit_consent() {
            return deploy_new_project(&args).await;
        }
        if ctx.stdout_tty && !args.json && !args.ci {
            match prompt_no_link_action()? {
                NoLinkAction::Create => return deploy_new_project(&args).await,
                NoLinkAction::Link => {
                    super::link::command(super::link::Args::for_service_link(None, None, None))
                        .await?;
                    configs = Configs::new()?;
                    // Fall through to the normal deploy path, now linked.
                }
                NoLinkAction::Cancel => return Ok(()),
            }
        }
        // Non-interactive with no link and no implicit authorization: fall
        // through; the standard "no linked project" error surfaces below.
    }

    let hostname = configs.get_host();
    let client = GQLClient::new_authorized(&configs)?;

    if args.project.is_some() && args.environment.is_none() {
        bail!("--environment is required when using --project");
    }

    let linked_project = if args.project.is_none() {
        Some(configs.get_linked_project().await?)
    } else {
        None
    };

    let linked_project_path = linked_project.as_ref().map(|lp| lp.project_path.clone());
    let deploy_paths = get_deploy_paths(&args, linked_project_path)?;

    let project_id = args
        .project
        .clone()
        .or_else(|| linked_project.as_ref().map(|lp| lp.project.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!("No project specified. Use --project or run `railway link` first")
        })?;

    let project = get_project(&client, &configs, project_id.clone()).await?;

    let environment = args
        .environment
        .clone()
        .or_else(|| {
            linked_project
                .as_ref()
                .and_then(|lp| lp.environment.clone())
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No environment specified. Set RAILWAY_ENVIRONMENT_ID, use --environment, or run `railway environment` to link one."
            )
        })?;
    let environment_id = get_matched_environment(&project, environment)?.id;

    let service = if args.website {
        let linked_here = linked_project
            .as_ref()
            .filter(|lp| lp.project == project_id);
        let linked_service = linked_here.and_then(|lp| lp.service.as_deref());
        let (service_id, created) = website_service(
            &client,
            &configs,
            &project,
            &environment_id,
            &args,
            linked_service,
        )
        .await?;
        // A new Website is linked when this directory is linked to its
        // project and to no service, so the next run deploys to it again.
        if created && linked_here.is_some() && linked_service.is_none() {
            configs.link_service(service_id.clone())?;
            configs.write()?;
        }
        Some(service_id)
    } else {
        get_or_prompt_service(linked_project, project, args.service).await?
    };

    let is_tty = std::io::stdout().is_terminal() && !args.json;

    let spinner = if is_tty {
        let spinner = ProgressBar::new_spinner()
            .with_style(
                ProgressStyle::default_spinner()
                    .tick_chars(TICK_STRING)
                    .template("{spinner:.green} {msg:.cyan.bold}")?,
            )
            .with_message("Indexing");
        spinner.enable_steady_tick(Duration::from_millis(100));
        Some(spinner)
    } else if !args.json {
        println!("Indexing...");
        None
    } else {
        None
    };

    let mut progress_bar: Option<ProgressBar> = None;
    let DeployTarball {
        bytes: body,
        skipped_symlinks,
    } = create_deploy_tarball(
        &deploy_paths.project_path,
        &deploy_paths.archive_prefix_path,
        args.no_gitignore,
        |current, total| {
            if current == 0 {
                // Indexing complete
                if let Some(s) = &spinner {
                    s.finish_with_message("Indexed");
                }
                if is_tty {
                    let pg = ProgressBar::new(total as u64)
                        .with_style(
                            ProgressStyle::default_bar()
                                .template(
                                    "{spinner:.green} {msg:.cyan.bold} [{bar:20}] {percent}% ",
                                )
                                .unwrap()
                                .progress_chars("=> ")
                                .tick_chars(TICK_STRING),
                        )
                        .with_message("Compressing")
                        .with_finish(ProgressFinish::WithMessage("Compressed".into()));
                    pg.enable_steady_tick(Duration::from_millis(100));
                    progress_bar = Some(pg);
                }
            } else if let Some(pg) = &progress_bar {
                pg.inc(1);
            }
        },
    )?;

    // Ensure progress bar finishes if no entries were processed
    drop(progress_bar);
    warn_skipped_symlinks(&skipped_symlinks);

    if args.verbose {
        println!("railway up");
        println!("service: {}", service.as_deref().unwrap_or_default());
        println!("environment: {environment_id}");
        println!("bytes: {}", body.len());
    }

    let spinner = if std::io::stdout().is_terminal() && !args.json {
        let spinner = ProgressBar::new_spinner()
            .with_style(
                ProgressStyle::default_spinner()
                    .tick_chars(TICK_STRING)
                    .template("{spinner:.green} {msg:.cyan.bold}")?,
            )
            .with_message("Uploading");
        spinner.enable_steady_tick(Duration::from_millis(100));
        Some(spinner)
    } else if !args.json {
        println!("Uploading...");
        None
    } else {
        None
    };

    let up_result = upload_deploy_tarball(
        &client,
        hostname,
        &project_id,
        &environment_id,
        service.as_deref(),
        args.message.as_deref(),
        body,
    )
    .await;

    let body = match up_result {
        Err(e) => {
            if let Some(spinner) = spinner {
                spinner.finish_with_message("Failed");
            }
            return Err(e);
        }
        Ok(body) => {
            if let Some(spinner) = spinner {
                spinner.finish_with_message("Uploaded");
            }
            body
        }
    };

    let deployment_id = body.deployment_id;

    if !args.json {
        println!("  {}: {}", "Deployment".green().bold(), body.logs_url);
    }

    if args.detach {
        if args.json {
            println!(
                "{}",
                serde_json::json!({"deploymentId": deployment_id, "logsUrl": body.logs_url})
            );
        }
        return Ok(());
    }

    let ci_mode = Configs::env_is_ci() || args.ci || args.json;
    if ci_mode && !args.json {
        println!("{}", "CI mode enabled".green().bold());
    }

    // If the user is not in a terminal AND if we are not in CI mode, don't stream logs
    if !std::io::stdout().is_terminal() && !ci_mode {
        return Ok(());
    }

    //	Create vector of log streaming tasks
    //	Always stream build logs
    //  Add a small delay before starting log streaming to allow the backend
    //  to fully register the deployment. This prevents race conditions where
    //  the WebSocket subscription fails because the deployment isn't ready yet.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let poll_deployment_id = deployment_id.clone();
    let json_mode = args.json;
    let ci_flag = args.ci;
    let build_logs = Arc::new(BuildLogs::new(json_mode));
    let deployment_errors = Arc::new(DeploymentErrors::default());
    let poll_errors = Arc::clone(&deployment_errors);
    let streamed_build_logs = Arc::clone(&build_logs);
    let mut tasks = vec![tokio::task::spawn(async move {
        if let Err(e) = streamed_build_logs.stream(ci_flag).await {
            eprintln!("Failed to stream build logs: {e}");

            // Losing the log stream is not a build failure. In CI mode the
            // exit code is the deploy verdict, so fall back to polling the
            // deployment's status over plain HTTP — which works whenever the
            // upload could happen at all — instead of failing a deploy that
            // is still running (and, behind a gate like dev.new's, skipping
            // its post-deploy steps).
            if ci_mode {
                eprintln!("Waiting on the deployment status instead…");
                poll_deployment_verdict(
                    poll_deployment_id,
                    json_mode,
                    streamed_build_logs,
                    poll_errors,
                )
                .await;
            }
        }
    })];

    // Stream deploy logs only if is not in ci mode
    if !ci_mode {
        let deploy_deployment_id = deployment_id.clone();
        tasks.push(tokio::task::spawn(async move {
            if let Err(e) = stream_deploy_logs(deploy_deployment_id, None, |log| {
                print_log(log, false, LogFormat::Full)
            })
            .await
            {
                eprintln!("Failed to stream deploy logs: {e}");
            }
        }));
    }

    // The status subscription rides the same WebSocket path as the log
    // streams, so when that path is unusable (see above) it fails the same
    // way. In CI mode the verdict must still arrive: degrade to HTTP polling
    // rather than erroring out of a deploy that is already running.
    let mut stream =
        match DeploymentStream::connect(&deployment_id, Arc::clone(&deployment_errors)).await {
            Ok(stream) => stream,
            Err(e) if ci_mode => {
                eprintln!("Failed to subscribe to the deployment status: {e}");
                eprintln!("Waiting on the deployment status instead…");
                // Exits the process with the verdict; the spawned build-log task
                // keeps printing whatever it can in the meantime.
                poll_deployment_verdict(
                    deployment_id.clone(),
                    json_mode,
                    build_logs,
                    deployment_errors,
                )
                .await;
                return Ok(());
            }
            Err(e) => return Err(e),
        };

    // Handle status in the foreground so log streams closing before FAILED
    // or during final log recovery cannot end the command prematurely.
    let mut log_tasks = futures::future::join_all(tasks);
    let mut logs_finished = false;
    let mut deployment_succeeded = false;
    loop {
        let response = tokio::select! {
            response = stream.status.next() => response,
            _ = &mut log_tasks, if !logs_finished => {
                logs_finished = true;
                if deployment_succeeded {
                    return Ok(());
                }
                continue;
            },
        };
        let Some(Ok(res)) = response else { break };
        if let Some(errors) = res.errors {
            if json_mode {
                eprintln!(
                    "{}",
                    serde_json::json!({"error": errors.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("; ")})
                );
            } else {
                eprintln!(
                    "Failed to get deploy status: {}",
                    errors
                        .iter()
                        .map(|err| err.to_string())
                        .collect::<Vec<String>>()
                        .join("; ")
                );
            }
            if ci_mode {
                std::process::exit(1);
            }
        }
        if let Some(data) = res.data {
            build_logs.set_context(BuildLogContext::new(
                data.deployment.environment_id,
                data.deployment.snapshot_id,
                data.deployment.created_at,
            ));
            match data.deployment.status {
                DeploymentStatus::SUCCESS => {
                    deployment_succeeded = true;
                    if json_mode {
                        println!("{}", serde_json::json!({"status": "success"}));
                    } else {
                        println!("{}", "Deploy complete".green().bold());
                    }
                    if ci_mode {
                        std::process::exit(0);
                    }
                    if logs_finished {
                        return Ok(());
                    }
                }
                DeploymentStatus::FAILED => {
                    build_logs.finish().await;
                    if json_mode {
                        println!(
                            "{}",
                            deployment_errors.with_error(serde_json::json!({"status": "failed"}))
                        );
                    } else {
                        deployment_errors.print_failure();
                    }
                    std::process::exit(1);
                }
                DeploymentStatus::CRASHED => {
                    if json_mode {
                        println!("{}", serde_json::json!({"status": "crashed"}));
                    } else {
                        println!("{}", "Deploy crashed".red().bold());
                    }
                    std::process::exit(1);
                }
                _ => {}
            }
        }
    }

    if !logs_finished {
        log_tasks.await;
    }

    Ok(())
}

/// HTTP-polling fallback for the deploy verdict, for when the WebSocket
/// subscriptions can't connect at all. Plain POSTs ride the same path the
/// upload just used, so they work whenever the deploy could start in the
/// first place. Exits the process once the deployment reaches a terminal
/// state — mirroring what the status subscription would have done.
async fn poll_deployment_verdict(
    deployment_id: String,
    json_mode: bool,
    build_logs: Arc<BuildLogs>,
    deployment_errors: Arc<DeploymentErrors>,
) {
    use queries::deployment_status::DeploymentStatus as Status;
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let status = async {
            let configs = Configs::new()?;
            let client = GQLClient::new_authorized(&configs)?;
            let data = post_graphql::<queries::DeploymentStatus, _>(
                &client,
                configs.get_backboard(),
                queries::deployment_status::Variables {
                    id: deployment_id.clone(),
                },
            )
            .await?;
            build_logs.set_context(BuildLogContext::new(
                data.deployment.environment_id,
                data.deployment.snapshot_id,
                data.deployment.created_at,
            ));
            Ok::<_, anyhow::Error>(data.deployment.status)
        }
        .await;
        match status {
            Ok(Status::SUCCESS) => {
                if json_mode {
                    println!("{}", serde_json::json!({"status": "success"}));
                } else {
                    println!("{}", "Deploy complete".green().bold());
                }
                std::process::exit(0);
            }
            Ok(Status::FAILED) => {
                build_logs.finish().await;
                if json_mode {
                    println!(
                        "{}",
                        deployment_errors.with_error(serde_json::json!({"status": "failed"}))
                    );
                } else {
                    deployment_errors.print_failure();
                }
                std::process::exit(1);
            }
            Ok(Status::CRASHED) => {
                if json_mode {
                    println!("{}", serde_json::json!({"status": "crashed"}));
                } else {
                    println!("{}", "Deploy crashed".red().bold());
                }
                std::process::exit(1);
            }
            // Still in flight — or a transient read failure; either way the
            // next tick answers. A deployment that disappears entirely never
            // terminates here, but the surrounding CI has its own timeout.
            Ok(_) | Err(_) => {}
        }
    }
}

/// Tell the user which symlinks were left out of the upload because they
/// resolve outside the project or into `.git` or `node_modules`. Written to
/// stderr so `--json` output on stdout stays machine-readable.
fn warn_skipped_symlinks(skipped: &[PathBuf]) {
    if skipped.is_empty() {
        return;
    }
    let noun = if skipped.len() == 1 {
        "symlink"
    } else {
        "symlinks"
    };
    eprintln!(
        "  {} Skipped {} {noun} pointing outside the project or into .git or node_modules (not uploaded):",
        "!".yellow().bold(),
        skipped.len(),
    );
    for path in skipped {
        eprintln!("      {}", path.display());
    }
}

struct DeployPaths {
    project_path: PathBuf,
    archive_prefix_path: PathBuf,
}

fn get_deploy_paths(args: &Args, linked_project_path: Option<String>) -> Result<DeployPaths> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    resolve_deploy_paths(
        args.path.as_deref(),
        args.path_as_root,
        linked_project_path.as_deref().map(Path::new),
        &cwd,
    )
}

fn resolve_deploy_paths(
    path: Option<&Path>,
    path_as_root: bool,
    linked_project_path: Option<&Path>,
    cwd: &Path,
) -> Result<DeployPaths> {
    if path_as_root {
        let raw_path = path.context("--path-as-root requires a path to be specified")?;
        let candidate = cwd.join(raw_path);
        let resolved = candidate
            .canonicalize()
            .with_context(|| format!("Failed to resolve deploy path {}", raw_path.display()))?;
        return Ok(DeployPaths {
            project_path: resolved.clone(),
            archive_prefix_path: resolved,
        });
    }

    let project_dir = linked_project_path.unwrap_or(cwd);
    let archive_prefix_path = project_dir.canonicalize().with_context(|| {
        format!(
            "Failed to resolve project directory {}",
            project_dir.display()
        )
    })?;

    let project_path = match path {
        Some(raw_path) => {
            let candidate = cwd.join(raw_path);
            let resolved = candidate
                .canonicalize()
                .with_context(|| format!("Failed to resolve deploy path {}", raw_path.display()))?;
            if !resolved.starts_with(&archive_prefix_path) {
                bail!(
                    "Deploy path {} is outside project directory {} (use --path-as-root to deploy it as the archive root)",
                    raw_path.display(),
                    archive_prefix_path.display()
                );
            }
            resolved
        }
        None => archive_prefix_path.clone(),
    };

    Ok(DeployPaths {
        project_path,
        archive_prefix_path,
    })
}

/// The name of the directory being deployed, used to name a new service.
fn directory_name(args: &Args) -> Result<Option<String>> {
    let path = match &args.path {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("Failed to get current directory")?,
    };
    Ok(path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string()))
}

/// The Website service `railway up --website` deploys to: the service named by
/// `--service`, else the linked one, else the one named after the directory.
/// When none of them exists, a Website with that name is created. Returns the
/// service's ID, and whether it was created.
async fn website_service(
    client: &reqwest::Client,
    configs: &Configs,
    project: &queries::project::ProjectProject,
    environment_id: &str,
    args: &Args,
    linked_service: Option<&str>,
) -> Result<(String, bool)> {
    let directory = directory_name(args)?;
    let find = |wanted: &str| {
        project
            .services
            .edges
            .iter()
            .map(|edge| &edge.node)
            .find(|service| service.id == wanted || service.name == wanted)
    };
    let existing = match &args.service {
        Some(arg) => find(arg),
        None => linked_service
            .and_then(find)
            .or_else(|| directory.as_deref().and_then(find)),
    };

    if let Some(service) = existing {
        if service.kind != Some(queries::project::ServiceKind::WEBSITE) {
            bail!(
                "Service \"{}\" isn't a Website. Convert it in its settings, or pass `--service` with a new name to create a Website.",
                service.name
            );
        }
        return Ok((service.id.clone(), false));
    }
    if let Some(arg) = args
        .service
        .as_deref()
        .filter(|arg| super::code::is_uuid(arg))
    {
        bail!("Service {arg} not found");
    }

    let name = args.service.clone().or(directory);
    let id = create_website_service(
        client,
        configs,
        &project.id,
        environment_id,
        name,
        args.json,
    )
    .await?;
    Ok((id, true))
}

/// Creates a Website service in one environment of a project, and returns
/// its ID.
async fn create_website_service(
    client: &reqwest::Client,
    configs: &Configs,
    project_id: &str,
    environment_id: &str,
    name: Option<String>,
    json: bool,
) -> Result<String> {
    let vars = mutations::website_service_create::Variables {
        name,
        project_id: project_id.to_owned(),
        environment_id: Some(environment_id.to_owned()),
    };
    let created =
        post_graphql::<mutations::WebsiteServiceCreate, _>(client, configs.get_backboard(), vars)
            .await?
            .service_create;
    if !json {
        println!(
            "  {} Created Website service {}",
            "✓".green(),
            created.name.bold()
        );
    }
    Ok(created.id)
}

/// Drop into the login flow when the user isn't signed in. Sign-up
/// and sign-in go through the same OAuth surface, so we don't bother
/// prompting the user to declare which they're doing — the backend
/// detects fresh accounts on its own (from durable compliance state —
/// a CLI client that hasn't accepted ToS/Fair-Use yet) and adapts the
/// consent screen + post-auth landing accordingly.
async fn prompt_unauth_and_login(args: &Args) -> Result<()> {
    // Decide whether there's a human who can complete a sign-in.
    // JSON/CI consumers, and captured-stdout runs with no agent harness,
    // have nobody to drive it — so surface a structured NOT_AUTHENTICATED
    // error (rendered as JSON in --json mode by the top-level handler)
    // instead of starting a flow nobody can finish. Otherwise we proceed
    // with a browser when one is reachable, or a device code (which the
    // human completes on another device) on SSH / no-DISPLAY. The full
    // truth table lives in `exec_context`.
    let ctx = crate::exec_context::ExecutionContext::detect(args.json, args.ci);
    let transport = match ctx.auto_auth(false) {
        crate::exec_context::AutoAuth::Proceed(transport) => transport,
        crate::exec_context::AutoAuth::FailFast => {
            return Err(crate::errors::RailwayError::NotAuthenticated.into());
        }
    };

    // An agent harness with piped stdin is treated as implicit consent:
    // skip the "Continue?" prompt (stdin can't answer it) and proceed.
    let implicit_consent = ctx.agent_implicit_consent();

    println!();
    println!(
        "  {} {}",
        "!".yellow().bold(),
        "You're not signed in to Railway.".bold(),
    );
    println!();
    println!(
        "  {} will sign you in (or create an account if you don't have one),",
        "railway up".bold(),
    );
    println!("  then create a new Railway project from this directory and deploy it.");
    println!();
    println!("  To deploy to an existing project instead, cancel and run");
    println!("  `railway login && railway link --project <name>` first.");
    println!();

    // Skip the confirm prompt under an agent harness (stdin isn't a
    // TTY there either, so the prompt would fail). The agent invoking
    // `railway up` is treated as implicit consent to proceed — print a
    // one-liner so the human watching the agent's transcript knows how
    // sign-in is about to surface, without a prompt.
    if implicit_consent {
        let how = match transport {
            crate::exec_context::AuthTransport::Browser => "opening browser",
            crate::exec_context::AuthTransport::DeviceCode => "printing a device-code sign-in link",
        };
        println!(
            "  {} Agent harness detected — {how} (skipping confirm).",
            "→".cyan(),
        );
    }
    if !args.yes && !implicit_consent {
        // Confirm before opening a browser tab — interactive users
        // appreciate not having tabs spawn out from under them. -y
        // skips this for unattended flows.
        let confirm =
            crate::util::prompt::prompt_confirm_with_default_with_cancel("Continue?", true)?;
        match confirm {
            Some(true) => {}
            _ => bail!("Aborted."),
        }
    }

    super::login::command(super::login::Args { browserless: false }).await
}

/// What an interactive human chooses when `railway up` runs in a
/// directory with no linked project and creation wasn't implicitly
/// authorized (agents / `-y` / just-signed-up are handled before this).
enum NoLinkAction {
    Create,
    Link,
    Cancel,
}

impl std::fmt::Display for NoLinkAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NoLinkAction::Create => "Create a new project here and deploy",
            NoLinkAction::Link => "Link an existing project, then deploy",
            NoLinkAction::Cancel => "Cancel",
        })
    }
}

/// Offer create / link / cancel when there's no linked project. Returning
/// users (wrong dir, fresh clone, moved dir) can pick "Link" instead of
/// being railroaded into a duplicate project.
fn prompt_no_link_action() -> Result<NoLinkAction> {
    println!();
    println!(
        "  {} No Railway project is linked to this directory.",
        "!".yellow().bold(),
    );
    println!();
    crate::util::prompt::prompt_options(
        "What would you like to do?",
        vec![
            NoLinkAction::Create,
            NoLinkAction::Link,
            NoLinkAction::Cancel,
        ],
    )
}

/// Create a brand-new project + service from the current directory and
/// deploy it (the `up --new` path, and the cold-start / `-y`-with-no-link
/// path). Creates the project, bundles + uploads the directory, links the
/// project and service to the cwd, and streams the build to completion.
async fn deploy_new_project(args: &Args) -> Result<()> {
    let mut configs = Configs::new()?;

    // Surface a structured error rather than a cryptic GQL failure when
    // unauthed. The unauthed `up` chain runs login before we get here,
    // so this only fires for a direct `up --new` with no/expired token.
    if !configs.has_oauth_token() || configs.is_token_expired() {
        return Err(crate::errors::RailwayError::NotAuthenticated.into());
    }

    let hostname = configs.get_host().to_owned();
    let client = GQLClient::new_authorized(&configs)?;

    let workspaces = workspaces().await?;
    let workspace = pick_workspace(workspaces, args.workspace.clone())?;

    let cwd_path = args
        .path
        .clone()
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)?;

    // Resolve the project name:
    //   --name foo        → "foo"
    //   -y, no --name     → current directory basename (or backboard-
    //                       generated if there isn't one we can read)
    //   interactive TTY   → prompt with the directory basename as
    //                       default; user can hit Enter to accept
    //   non-TTY, no -y    → fall back to directory basename
    let default_name: Option<String> = cwd_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let project_name: Option<String> = if args.name.is_some() {
        args.name.clone()
    } else if args.yes || args.json || !std::io::stdout().is_terminal() {
        default_name.clone()
    } else {
        let default = default_name.clone().unwrap_or_default();
        let input = if default.is_empty() {
            inquire::Text::new("Project name")
                .with_render_config(Configs::get_render_config())
                .prompt()?
        } else {
            inquire::Text::new("Project name")
                .with_default(&default)
                .with_render_config(Configs::get_render_config())
                .prompt()?
        };
        let trimmed = input.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    // Show GitHub repo detection (informational for now — full GH App
    // integration is a separate piece; we deploy from local tarball).
    if !args.json {
        if let Some(remote) = detect_github_remote(&cwd_path) {
            let branch = detect_current_branch(&cwd_path)
                .map(|branch| format!(" on {branch}"))
                .unwrap_or_default();
            println!(
                "  {} GitHub remote: {}{} {}",
                "◇".cyan(),
                remote.full_repo_name().bold(),
                branch,
                "(deploying current directory; GH App integration coming later)".dimmed(),
            );
        }
    }

    let detected_services = detect_services(&cwd_path);
    if !detected_services.is_empty() && !args.json {
        println!(
            "  {} Detected service dependencies: {} {}",
            "◇".cyan(),
            detected_services.join(", ").bold(),
            "(automatic provisioning is not wired yet)".dimmed(),
        );
    }

    // Create the project first so the user has a landing pad even if
    // the build later fails.
    let create_spinner = step_spinner(args.json, "Creating project");

    let vars = mutations::project_create::Variables {
        name: project_name,
        description: None,
        workspace_id: Some(workspace.id().to_owned()),
    };
    let project_create =
        post_graphql::<mutations::ProjectCreate, _>(&client, configs.get_backboard(), vars)
            .await?
            .project_create;

    let environment = project_create
        .environments
        .edges
        .first()
        .context("Project has no default environment")?
        .node
        .clone();

    if let Some(spinner) = create_spinner {
        spinner.finish_and_clear();
    }
    if !args.json {
        println!(
            "  {} Created project {} on {}",
            "✓".green(),
            project_create.name.bold(),
            workspace.name(),
        );
    }

    // Link the project to the current directory *before* bundling and
    // uploading: if either fails, a re-run of `railway up` then targets
    // this project (the landing pad) instead of minting a duplicate.
    // The service link has to wait until after the upload — backboard's
    // /up endpoint is what creates the service.
    configs.link_project(
        project_create.id.clone(),
        Some(project_create.name.clone()),
        environment.id.clone(),
        Some(environment.name.clone()),
    )?;
    configs.write()?;

    // A Website needs its service created as one before the upload; an
    // ordinary service is created by the upload itself.
    let website_service_id = if args.website {
        Some(
            create_website_service(
                &client,
                &configs,
                &project_create.id,
                &environment.id,
                Some(project_create.name.clone()),
                args.json,
            )
            .await?,
        )
    } else {
        None
    };

    // Bundle the directory.
    let bundle_spinner = step_spinner(args.json, "Bundling project");
    let DeployTarball {
        bytes: tarball,
        skipped_symlinks,
    } = create_deploy_tarball(&cwd_path, &cwd_path, args.no_gitignore, |_, _| {})?;
    if let Some(spinner) = bundle_spinner {
        spinner.finish_and_clear();
    }
    warn_skipped_symlinks(&skipped_symlinks);
    if !args.json {
        println!("  {} Bundled ({} bytes)", "✓".green(), tarball.len());
    }

    // Upload + queue the build.
    let upload_spinner = step_spinner(args.json, "Uploading & queuing build");

    // Reuse the GQLClient::new_authorized reqwest client — it bakes the
    // bearer token into default headers, which backboard's
    // /project/:id/environment/:id/up endpoint requires.
    let up_response = upload_deploy_tarball(
        &client,
        &hostname,
        &project_create.id,
        &environment.id,
        website_service_id.as_deref(),
        None,
        tarball,
    )
    .await?;
    if let Some(spinner) = upload_spinner {
        spinner.finish_and_clear();
    }

    // backboard's /up endpoint creates a service implicitly but doesn't
    // return its id, so recover it from the logs_url
    // (.../project/<pid>/service/<sid>?...) to link the service too.
    let service_id =
        website_service_id.or_else(|| parse_service_id_from_logs_url(&up_response.logs_url));
    match &service_id {
        Some(service_id) => configs.link_service(service_id.clone())?,
        None => crate::util::reporter::warn(
            "SERVICE_LINK_UNRESOLVED",
            "Couldn't determine the new service id, so it wasn't linked automatically.",
            Some("Run `railway service` to link it before `railway logs`."),
        ),
    }
    configs.write()?;

    if !args.json {
        println!("  {} Build queued", "✓".green());
        println!(
            "  {} {}",
            "Deployment:".green().bold(),
            up_response.logs_url
        );
    }

    let deploy_url = if up_response.deployment_domain.is_empty() {
        None
    } else if up_response.deployment_domain.starts_with("http") {
        Some(up_response.deployment_domain.clone())
    } else {
        Some(format!("https://{}", up_response.deployment_domain))
    };

    // Single structured result for --json consumers (stream contract:
    // one JSON object on stdout — preceded by NDJSON build logs in
    // attached mode). `status` is the deployment's terminal state, or
    // "queued" under --detach.
    let dashboard_url = match &service_id {
        Some(sid) => format!(
            "https://{hostname}/project/{}/service/{sid}?environmentId={}",
            project_create.id, environment.id
        ),
        None => format!("https://{hostname}/project/{}", project_create.id),
    };
    let json_result = |status: &str| {
        serde_json::json!({
            "status": status,
            "projectId": project_create.id,
            "projectName": project_create.name,
            "environmentId": environment.id,
            "serviceId": service_id,
            "deploymentId": up_response.deployment_id,
            "logsUrl": up_response.logs_url,
            "dashboardUrl": dashboard_url,
            "url": deploy_url,
            "detectedServices": detected_services,
        })
    };

    // --no-wait / --detach: surface the summary and return. The build
    // was only queued — neither output mode claims a deploy outcome.
    if args.detach {
        if args.json {
            crate::util::reporter::emit_json(&json_result("queued"))?;
        } else {
            print_app_summary(
                &hostname,
                &project_create.id,
                &project_create.name,
                service_id.as_deref(),
                &environment.id,
                deploy_url.as_deref(),
                false,
            );
        }
        return Ok(());
    }

    // Stream build + deploy logs so the user sees the build happen.
    // Small delay first to let backboard register the deployment.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let json_mode = args.json;
    let build_logs = Arc::new(BuildLogs::new(json_mode));
    let deployment_errors = Arc::new(DeploymentErrors::default());
    let streamed_build_logs = Arc::clone(&build_logs);
    let _build_task = tokio::task::spawn(async move {
        let _ = streamed_build_logs.stream(false).await;
    });

    // Raw deploy logs are a human nicety; in JSON mode the build-log
    // NDJSON plus the final result object are the whole contract.
    let _deploy_task = if json_mode {
        None
    } else {
        let deploy_id_for_logs = up_response.deployment_id.clone();
        Some(tokio::task::spawn(async move {
            let _ = stream_deploy_logs(deploy_id_for_logs, None, |log| {
                println!(
                    "{}",
                    crate::util::logs::strip_terminal_controls(&log.message)
                );
            })
            .await;
        }))
    };

    // Await the deployment status in the foreground: the exit code must
    // come from the deployment's terminal state, not from the log
    // streams ending (they can close before the build finishes, which
    // previously let a failing deploy exit 0).
    let mut status_stream =
        DeploymentStream::connect(&up_response.deployment_id, Arc::clone(&deployment_errors))
            .await?;
    while let Some(Ok(res)) = status_stream.status.next().await {
        let Some(data) = res.data else { continue };
        build_logs.set_context(BuildLogContext::new(
            data.deployment.environment_id,
            data.deployment.snapshot_id,
            data.deployment.created_at,
        ));
        match data.deployment.status {
            DeploymentStatus::SUCCESS => {
                if json_mode {
                    crate::util::reporter::emit_json(&json_result("success"))?;
                } else {
                    print_app_summary(
                        &hostname,
                        &project_create.id,
                        &project_create.name,
                        service_id.as_deref(),
                        &environment.id,
                        deploy_url.as_deref(),
                        true,
                    );
                }
                std::process::exit(0);
            }
            DeploymentStatus::FAILED => {
                build_logs.finish().await;
                if json_mode {
                    crate::util::reporter::emit_json(
                        &deployment_errors.with_error(json_result("failed")),
                    )?;
                } else {
                    println!();
                    deployment_errors.print_failure();
                    println!(
                        "     {} {}",
                        "Deployment:".dimmed(),
                        up_response.logs_url.bold().underline(),
                    );
                    println!();
                }
                std::process::exit(1);
            }
            DeploymentStatus::CRASHED => {
                if json_mode {
                    crate::util::reporter::emit_json(&json_result("crashed"))?;
                } else {
                    println!();
                    println!("  {} {}", "✗".red(), "Deploy crashed".bold());
                    println!(
                        "     {} {}",
                        "Deployment:".dimmed(),
                        up_response.logs_url.bold().underline(),
                    );
                    println!();
                }
                std::process::exit(1);
            }
            _ => {}
        }
    }

    // The status stream ended without reaching a terminal state (e.g.
    // the websocket dropped). Don't claim success — surface the
    // ambiguity and point at the logs.
    crate::util::reporter::warn(
        "DEPLOY_STATUS_UNKNOWN",
        "Lost the deployment status stream before the deploy finished.",
        Some("Check the build logs or run `railway deployment list --json`."),
    );
    if json_mode {
        crate::util::reporter::emit_json(&json_result("unknown"))?;
    } else {
        println!();
        println!("  {} Watch the build:", "→".cyan());
        println!("     {}", up_response.logs_url.bold().underline());
        println!();
    }

    Ok(())
}

/// Spinner for one step of the create-and-deploy flow, or `None` in JSON
/// mode (machine consumers get the structured result instead; indicatif
/// already no-ops when stderr isn't a terminal).
fn step_spinner(json_mode: bool, msg: &'static str) -> Option<ProgressBar> {
    if json_mode {
        return None;
    }
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .tick_chars(TICK_STRING)
            .template("{spinner:.green} {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    spinner.set_message(msg);
    spinner.enable_steady_tick(Duration::from_millis(100));
    Some(spinner)
}

/// Print the end-of-run summary: the running URL when one exists, a hint
/// to add one when it doesn't, and the project + dashboard link so an
/// agent (or human) has something concrete to hand back. We never
/// auto-generate a domain — exposing a service publicly is the user's
/// call (`railway domain`). `completed` distinguishes a deploy that
/// reached SUCCESS from a --detach run where the build was only queued.
fn print_app_summary(
    host: &str,
    project_id: &str,
    project_name: &str,
    service_id: Option<&str>,
    environment_id: &str,
    deploy_url: Option<&str>,
    completed: bool,
) {
    println!();
    match (completed, deploy_url) {
        (true, Some(url)) => {
            println!("  {} {}", "✓".green(), "Live at".bold());
            println!("     {}", url.bold().underline());
        }
        (true, None) => {
            println!("  {} {}", "✓".green(), "Deploy complete".bold());
            println!(
                "     {} run {} to add a public URL.",
                "No public domain yet —".dimmed(),
                "railway domain".bold(),
            );
        }
        (false, Some(url)) => {
            println!(
                "  {} {}",
                "→".cyan(),
                "Build queued — once deployed, live at".bold()
            );
            println!("     {}", url.bold().underline());
        }
        (false, None) => {
            println!("  {} {}", "→".cyan(), "Build queued".bold());
            println!(
                "     {} run {} to add a public URL.",
                "No public domain yet —".dimmed(),
                "railway domain".bold(),
            );
        }
    }

    let dashboard = match service_id {
        Some(sid) => format!(
            "https://{host}/project/{project_id}/service/{sid}?environmentId={environment_id}"
        ),
        None => format!("https://{host}/project/{project_id}"),
    };
    println!();
    println!("  {} Project {}", "✓".green(), project_name.bold());
    println!(
        "     {} {}",
        "Manage:".dimmed(),
        dashboard.bold().underline()
    );
    println!();
}

/// Extract the service ID from a logs URL of shape
/// `.../project/{project_id}/service/{service_id}?...`. Returns None if
/// the URL doesn't contain a `/service/<id>` segment.
fn parse_service_id_from_logs_url(logs_url: &str) -> Option<String> {
    let after_service = logs_url.split("/service/").nth(1)?;
    let service_id: String = after_service
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if service_id.is_empty() {
        None
    } else {
        Some(service_id)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flate2::read::GzDecoder;
    use tar::Archive;

    use super::*;

    fn archive_entries(deploy_paths: &DeployPaths) -> Vec<String> {
        let DeployTarball { bytes, .. } = create_deploy_tarball(
            &deploy_paths.project_path,
            &deploy_paths.archive_prefix_path,
            true,
            |_, _| {},
        )
        .unwrap();
        let gz = GzDecoder::new(bytes.as_slice());
        let mut archive = Archive::new(gz);
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            names.push(entry.path().unwrap().to_string_lossy().into_owned());
        }
        names.sort();
        names
    }

    #[test]
    fn resolves_relative_deploy_path_within_linked_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api").join("server.rs"), "fn main() {}").unwrap();

        let paths =
            resolve_deploy_paths(Some(Path::new("./api")), false, Some(root), root).unwrap();
        let entries = archive_entries(&paths);

        assert!(entries.iter().any(|e| e == "api/server.rs"), "{entries:?}");
    }

    #[test]
    fn resolves_parent_relative_deploy_path_from_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("api")).unwrap();
        fs::create_dir_all(root.join("web")).unwrap();
        fs::write(root.join("api").join("index.ts"), "export {};").unwrap();

        let paths = resolve_deploy_paths(
            Some(Path::new("../api")),
            false,
            Some(root),
            &root.join("web"),
        )
        .unwrap();
        let entries = archive_entries(&paths);

        assert!(entries.iter().any(|e| e == "api/index.ts"), "{entries:?}");
    }

    #[test]
    fn resolves_relative_deploy_path_with_path_as_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api").join("main.rs"), "fn main() {}").unwrap();

        let paths = resolve_deploy_paths(Some(Path::new("./api")), true, Some(root), root).unwrap();
        let entries = archive_entries(&paths);

        assert!(entries.iter().any(|e| e == "main.rs"), "{entries:?}");
        assert!(
            !entries.iter().any(|e| e.starts_with("api/")),
            "{entries:?}"
        );
    }

    #[test]
    fn rejects_relative_path_outside_linked_project_without_path_as_root() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let err = resolve_deploy_paths(
            Some(Path::new("../outside")),
            false,
            Some(&project),
            &project,
        )
        .err()
        .expect("expected error for path outside linked project");

        assert!(
            err.to_string().contains("outside project directory"),
            "unexpected error: {err}"
        );
    }
}
