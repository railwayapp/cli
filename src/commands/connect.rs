use anyhow::bail;
use is_terminal::IsTerminal;
use reqwest::Client;
use std::{collections::BTreeMap, fmt::Display};
use tokio::process::Command;
use url::Url;
use which::which;

use crate::commands::database::credentials::{
    Consent, Database, READ_ONLY_ENGINES_ONLY, ReadOnlyCredential, ReadOnlyEngine,
    add_read_only_credential, read_only_engine,
};
use crate::commands::ssh::{
    PortForward, ensure_ssh_key, get_service_instance_id, spawn_native_ssh_forward,
};
use crate::controllers::{
    database::DatabaseType,
    environment::get_matched_environment,
    project::{find_service_instance, get_environment_instances, get_project},
    variables::get_service_variables,
};
use crate::errors::RailwayError;
use crate::util::prompt::prompt_select;
use crate::{controllers::project::get_service, queries::project::ProjectProjectServicesEdgesNode};

use super::*;

/// Connect to a database's shell (psql for Postgres, mongosh for MongoDB, etc.)
#[derive(Parser)]
#[clap(
    after_help = "Examples:\n\n  railway connect postgres\n  railway connect redis --environment production\n  railway connect postgres --tunnel-only\n  railway connect postgres --read-only\n  railway connect mysql --read-only\n\nAutomation notes:\n  Non-interactive runs must pass the database service name.\n  --read-only on a database without the read-only credential offers to add\n  it; non-interactive runs pass --yes. Adding it restarts a PostgreSQL\n  database once. A MySQL database keeps running.\n  The local database client must be installed before connecting.\n  --tunnel-only skips the client and just opens the tunnel, for pointing\n  external tools (TablePlus, DBeaver, pgAdmin, ...) at a private database."
)]
pub struct Args {
    /// The name of the database to connect to
    service_name: Option<String>,

    /// Environment to pull variables from (defaults to linked environment)
    #[clap(short, long)]
    environment: Option<String>,

    /// Project ID to use (defaults to linked project)
    #[clap(short = 'p', long, value_name = "PROJECT_ID")]
    project: Option<String>,

    /// Tunnel to the database over SSH instead of a public TCP proxy. Works
    /// without a public domain; auto-enabled when the service has no public
    /// proxy URL.
    #[clap(long)]
    ssh: bool,

    /// Force the public TCP proxy path and never fall back to SSH.
    #[clap(long = "no-ssh", conflicts_with = "ssh")]
    no_ssh: bool,

    /// Open the local tunnel without launching a database client. Prints
    /// connection details for external tools (TablePlus, DBeaver, pgAdmin,
    /// ...) and holds the tunnel open until Ctrl+C. Implies --ssh.
    #[clap(long, conflicts_with = "no_ssh")]
    tunnel_only: bool,

    /// Local port to bind for the SSH tunnel (defaults to an ephemeral port).
    #[clap(short = 'P', long)]
    port: Option<u16>,

    /// Connect with the database's read-only credential, which can read every
    /// table and change nothing. PostgreSQL and MySQL only for now. A database
    /// without the credential is offered one, and the connection opens once
    /// the credential works.
    #[clap(long)]
    read_only: bool,

    /// Add the read-only credential without asking when the database has
    /// none. Restarts a PostgreSQL database once; a MySQL one keeps running.
    #[clap(short = 'y', long = "yes", requires = "read_only")]
    yes: bool,

    /// 2FA code for verification when adding the read-only credential
    #[clap(long = "2fa-code", requires = "read_only")]
    two_factor_code: Option<String>,
}

impl Display for ProjectProjectServicesEdgesNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

pub async fn command(args: Args) -> Result<()> {
    let configs = Configs::new()?;
    let client = GQLClient::new_authorized(&configs)?;
    if args.project.is_some() && args.environment.is_none() {
        bail!("--environment is required when using --project");
    }
    let linked_project = if args.project.is_none() {
        Some(configs.get_linked_project().await?)
    } else {
        None
    };
    let project_id = args
        .project
        .clone()
        .or_else(|| linked_project.as_ref().map(|lp| lp.project.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!("No project specified. Use --project or run `railway link` first")
        })?;
    let environment = match args.environment.clone() {
        Some(env) => env,
        None => linked_project
            .as_ref()
            .context("No environment linked. Use --environment when using --project")?
            .environment_id()?
            .to_string(),
    };

    let project = get_project(&client, &configs, project_id.clone()).await?;

    let service = if let Some(name) = args.service_name.clone() {
        get_service(&project, name)?
    } else if std::io::stdout().is_terminal() {
        let nodes_to_prompt = project
            .services
            .edges
            .iter()
            .map(|s| s.node.clone())
            .collect::<Vec<ProjectProjectServicesEdgesNode>>();

        if nodes_to_prompt.is_empty() {
            return Err(RailwayError::ProjectHasNoServices.into());
        }

        prompt_select("Select service", nodes_to_prompt).context("No service selected")?
    } else {
        bail!(
            "Service name required in non-interactive mode. Usage: railway connect <service-name>"
        );
    };

    let environment_id = get_matched_environment(&project, environment)?.id;
    let service_id = service.id.clone();
    let environment_instances =
        get_environment_instances(&client, &configs, &project_id, &environment_id).await?;
    let variables = get_service_variables(
        &client,
        &configs,
        project_id.clone(),
        environment_id.clone(),
        service_id.clone(),
    )
    .await?;
    let database_type = {
        let service_instance = find_service_instance(&environment_instances, &service_id);

        service_instance
            .and_then(|si| si.source.clone())
            .and_then(|source| source.image)
            .map(|image: String| image.to_lowercase())
            .and_then(|image: String| {
                if image.contains("postgres")
                    || image.contains("postgis")
                    || image.contains("timescale")
                {
                    Some(DatabaseType::PostgreSQL)
                } else if image.contains("redis") {
                    Some(DatabaseType::Redis)
                } else if image.contains("mongo") {
                    Some(DatabaseType::MongoDB)
                } else if image.contains("mysql") {
                    Some(DatabaseType::MySQL)
                } else {
                    None
                }
            })
    };
    if let Some(db_type) = database_type {
        // A database that restarted to get the credential sets the user up a
        // moment after it starts accepting connections.
        let mut settle = false;
        let variables = if args.read_only {
            let Some(engine) = read_only_credential_engine(&db_type) else {
                bail!(READ_ONLY_ENGINES_ONLY);
            };
            let variables = if ReadOnlyCredential::from_variables(engine, &variables).is_none() {
                let database = Database {
                    client: &client,
                    configs: &configs,
                    project_id: &project_id,
                    environment_id: &environment_id,
                    service_id: &service_id,
                    engine,
                };
                let consent = Consent {
                    yes: args.yes,
                    two_factor_code: args.two_factor_code.clone(),
                };
                if !add_read_only_credential(&database, consent).await? {
                    println!("No read-only credential added.");
                    return Ok(());
                }
                settle = engine.restarts;
                get_service_variables(
                    &client,
                    &configs,
                    project_id.clone(),
                    environment_id.clone(),
                    service_id.clone(),
                )
                .await?
            } else {
                variables
            };
            read_only_variables(&db_type, variables)?
        } else {
            variables
        };

        let use_ssh = if args.no_ssh {
            false
        } else {
            // --tunnel-only implies --ssh (and clap's conflicts_with rules
            // out --no-ssh alongside it, so this can't fall through to the
            // legacy public-proxy path below).
            args.ssh || args.tunnel_only || !has_public_proxy(&db_type, &variables)
        };

        if args.tunnel_only {
            run_tunnel_only(
                &client,
                &configs,
                &db_type,
                &variables,
                &environment_id,
                &service_id,
                args.port,
            )
            .await?;
        } else if use_ssh {
            run_ssh_connect(
                &client,
                &configs,
                &db_type,
                &variables,
                &environment_id,
                &service_id,
                args.port,
                settle,
            )
            .await?;
        } else {
            let (cmd_name, cmd_args, cmd_envs) = get_connect_command(&db_type, &variables)?;

            if which(cmd_name.clone()).is_err() {
                bail!("{} must be installed to continue", cmd_name);
            }

            if settle {
                wait_for_login(&cmd_name, &cmd_args, &cmd_envs).await;
            }
            Command::new(cmd_name.as_str())
                .args(cmd_args)
                .envs(cmd_envs)
                .spawn()?
                .wait()
                .await?;
        }

        Ok(())
    } else {
        bail!("No supported database found in service")
    }
}

fn get_connect_command(
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    match database_type {
        DatabaseType::PostgreSQL => get_postgres_command(variables),
        DatabaseType::Redis => get_redis_command(variables),
        DatabaseType::MongoDB => get_mongo_command(variables),
        DatabaseType::MySQL => get_mysql_command(variables),
    }
}

/// Whether the URL's actual host is a Railway TCP proxy.
///
/// This gates handing the URL to a database client, so it has to be a decision
/// about the parsed host. A substring test over the whole URL is satisfied by
/// userinfo, path, query, or fragment, which are all attacker-controlled by
/// anyone who can write the service variable — the real host is then free.
fn host_is_tcp_proxy(connect_url: &str) -> bool {
    url::Url::parse(connect_url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(is_railway_proxy_host))
        .unwrap_or(false)
}

fn is_railway_proxy_host(host: &str) -> bool {
    // Hosts are case-insensitive and a trailing dot is the same name.
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "proxy.rlwy.net" || host.ends_with(".proxy.rlwy.net")
}

/// Whether the service exposes a public TCP-proxy URL for this engine — the
/// variable `connect`'s public path needs. Drives auto-fallback: when there's
/// no public proxy, `connect` tunnels over SSH instead of erroring.
fn has_public_proxy(database_type: &DatabaseType, variables: &BTreeMap<String, String>) -> bool {
    let (public_key, private_key) = connection_url_keys(database_type);
    variables
        .get(public_key)
        .or_else(|| variables.get(private_key))
        .map(|url| host_is_tcp_proxy(url))
        .unwrap_or(false)
}

/// The `(public, private)` connection-URL variable names and the engine's
/// in-container default port.
fn connection_url_keys(database_type: &DatabaseType) -> (&'static str, &'static str) {
    match database_type {
        DatabaseType::PostgreSQL => ("DATABASE_PUBLIC_URL", "DATABASE_URL"),
        DatabaseType::Redis => ("REDIS_PUBLIC_URL", "REDIS_URL"),
        DatabaseType::MongoDB => ("MONGO_PUBLIC_URL", "MONGO_URL"),
        DatabaseType::MySQL => ("MYSQL_PUBLIC_URL", "MYSQL_URL"),
    }
}

/// Whether `--read-only` meets a database that could have the credential and
/// has none: the case it offers to add it in. Another engine is refused
/// instead.
#[cfg(test)]
fn lacks_read_only_credential(
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
) -> bool {
    read_only_credential_engine(database_type)
        .is_some_and(|engine| ReadOnlyCredential::from_variables(engine, variables).is_none())
}

/// The arguments that make a client log in, run one statement and exit, on
/// the engine that restarts to set the read-only credential up.
fn login_probe_args(cmd_name: &str, cmd_args: &[String]) -> Option<Vec<String>> {
    (cmd_name == "psql").then(|| {
        cmd_args
            .iter()
            .cloned()
            .chain(["-Atqc".to_string(), "select 1".to_string()])
            .collect()
    })
}

/// Waits, for a short while, until the client can log in: a database that
/// was just given the read-only credential sets the user up a moment after
/// it starts. Gives up quietly, so the client itself reports what is wrong.
async fn wait_for_login(cmd_name: &str, cmd_args: &[String], cmd_envs: &[(String, String)]) {
    let Some(probe_args) = login_probe_args(cmd_name, cmd_args) else {
        return;
    };
    for _ in 0..LOGIN_PROBE_ATTEMPTS {
        let logged_in = Command::new(cmd_name)
            .args(&probe_args)
            .envs(cmd_envs.iter().cloned())
            .env("PGCONNECT_TIMEOUT", "5")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false);
        if logged_in {
            return;
        }
        tokio::time::sleep(LOGIN_PROBE_PAUSE).await;
    }
}

const LOGIN_PROBE_ATTEMPTS: u32 = 30;
const LOGIN_PROBE_PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

/// How the database's engine gives it a read-only credential. None for the
/// engines that have none: Redis and MongoDB so far.
fn read_only_credential_engine(database_type: &DatabaseType) -> Option<&'static ReadOnlyEngine> {
    match database_type {
        DatabaseType::PostgreSQL => read_only_engine("postgres"),
        DatabaseType::MySQL => read_only_engine("mysql"),
        DatabaseType::Redis | DatabaseType::MongoDB => None,
    }
}

/// The variables `connect` reads when asked for the read-only credential: its
/// URLs take the place of the database's own, so the public proxy, the SSH
/// tunnel and `--tunnel-only` all log in with it, in the same order of
/// preference. No URL of the database's own is left in place: a database
/// without a read-only public URL is reached over SSH, never as the read and
/// write user.
fn read_only_variables(
    database_type: &DatabaseType,
    mut variables: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let Some(engine) = read_only_credential_engine(database_type) else {
        bail!(READ_ONLY_ENGINES_ONLY);
    };
    let Some(credential) = ReadOnlyCredential::from_variables(engine, &variables) else {
        bail!(engine.no_credential());
    };
    // The URLs are read under the names the credential was found under. An
    // engine whose credential has no public URL has no name for one.
    let read_only_public_key = credential.variables().database_public_url;
    let read_only_private_key = credential.variables().database_url;
    if !read_only_public_key.is_some_and(|key| variables.contains_key(key))
        && !variables.contains_key(read_only_private_key)
    {
        return Err(
            RailwayError::ConnectionVariableNotFound(read_only_private_key.to_string()).into(),
        );
    }

    let (public_key, private_key) = connection_url_keys(database_type);
    for (key, read_only_key) in [
        (public_key, read_only_public_key),
        (private_key, Some(read_only_private_key)),
    ] {
        match read_only_key.and_then(|read_only_key| variables.remove(read_only_key)) {
            Some(url) => variables.insert(key.to_string(), url),
            None => variables.remove(key),
        };
    }

    Ok(variables)
}

fn default_remote_port(database_type: &DatabaseType) -> u16 {
    match database_type {
        DatabaseType::PostgreSQL => 5432,
        DatabaseType::Redis => 6379,
        DatabaseType::MongoDB => 27017,
        DatabaseType::MySQL => 3306,
    }
}

/// Connect to the database through an SSH tunnel into the service's container,
/// forwarding a local port to the engine's loopback listener. Needs no public
/// domain or TCP proxy.
#[allow(clippy::too_many_arguments)]
async fn run_ssh_connect(
    client: &Client,
    configs: &Configs,
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
    environment_id: &str,
    service_id: &str,
    requested_port: Option<u16>,
    settle: bool,
) -> Result<()> {
    let local_port = match requested_port {
        Some(port) => port,
        None => pick_ephemeral_port()?,
    };

    let (cmd_name, cmd_args, cmd_envs, remote_port) =
        get_ssh_connect_command(database_type, variables, local_port)?;

    if which(cmd_name.clone()).is_err() {
        bail!("{} must be installed to continue", cmd_name);
    }

    let identity = ensure_ssh_key(client, configs).await?;
    let ssh_target = get_service_instance_id(client, configs, environment_id, service_id).await?;

    // The database clients trap SIGINT themselves (Ctrl+C cancels the running
    // query, it doesn't exit) — but the terminal delivers it to this parent
    // too, and dying here would skip the guard's Drop and strand the session.
    // Ignore it, same as `run` and `shell`; the session ends when the client
    // exits and the guard tears the tunnel down.
    ctrlc::set_handler(move || {})?;

    // Register SIGTERM/SIGHUP handlers before spawning the forward so a
    // termination signal arriving during startup cannot skip ForwardGuard's Drop.
    // SIGINT stays owned by ctrlc::set_handler above so the client handles Ctrl+C.
    let shutdown = TunnelShutdownSignals::listen(false);

    eprintln!("Opening SSH tunnel: 127.0.0.1:{local_port} → service :{remote_port} ...");

    // Hold the guard for the lifetime of the client; dropping it kills ssh.
    let _forward = spawn_native_ssh_forward(
        &ssh_target,
        identity.as_deref(),
        &[PortForward {
            local_port,
            remote_port,
        }],
    )?;

    let mut shutdown = std::pin::pin!(shutdown.wait());
    if settle {
        tokio::select! {
            _ = wait_for_login(&cmd_name, &cmd_args, &cmd_envs) => {}
            res = &mut shutdown => {
                res?;
                return Ok(());
            }
        }
    }
    let mut child = Command::new(cmd_name.as_str())
        .args(cmd_args)
        .envs(cmd_envs)
        .spawn()?;
    tokio::select! {
        status = child.wait() => {
            status?;
        }
        res = &mut shutdown => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            res?;
        }
    }

    Ok(())
}

/// Open a local SSH tunnel to the database without launching a client, for
/// pointing external GUI tools (TablePlus, DBeaver, pgAdmin, ...) at a
/// private-only database. Prints the connection details and holds the tunnel
/// open until interrupted or terminated.
async fn run_tunnel_only(
    client: &Client,
    configs: &Configs,
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
    environment_id: &str,
    service_id: &str,
    requested_port: Option<u16>,
) -> Result<()> {
    let local_port = match requested_port {
        Some(port) => port,
        None => pick_ephemeral_port()?,
    };

    let (url, remote_port) = local_tunnel_url(database_type, variables, local_port)?;

    let identity = ensure_ssh_key(client, configs).await?;
    let ssh_target = get_service_instance_id(client, configs, environment_id, service_id).await?;

    // Register signal handlers before spawning the forward: ssh runs in its own
    // process group, so only dropping ForwardGuard cleans it up.
    let shutdown = TunnelShutdownSignals::listen(true);

    // Held for the tunnel's lifetime; dropping it (when this function
    // returns) kills the underlying ssh process.
    let _forward = spawn_native_ssh_forward(
        &ssh_target,
        identity.as_deref(),
        &[PortForward {
            local_port,
            remote_port,
        }],
    )?;

    print_tunnel_info(database_type, &url);

    // Unlike run_ssh_connect, there's no client process to hand SIGINT to —
    // wait on SIGINT, SIGTERM, and SIGHUP so ForwardGuard always drops cleanly.
    shutdown.wait().await?;
    eprintln!("\nTunnel closed.");

    Ok(())
}

struct TunnelShutdownSignals {
    include_ctrl_c: bool,
    #[cfg(unix)]
    int: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
}

impl TunnelShutdownSignals {
    fn listen(include_ctrl_c: bool) -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                include_ctrl_c,
                int: include_ctrl_c
                    .then(|| signal(SignalKind::interrupt()).ok())
                    .flatten(),
                term: signal(SignalKind::terminate()).ok(),
                hup: signal(SignalKind::hangup()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self { include_ctrl_c }
        }
    }

    async fn wait(self) -> Result<()> {
        #[cfg(unix)]
        {
            let Self {
                include_ctrl_c,
                mut int,
                mut term,
                mut hup,
            } = self;

            async fn recv(signal: Option<&mut tokio::signal::unix::Signal>) {
                match signal {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }

            async fn ctrl_c_fallback(enabled: bool) -> Result<()> {
                if enabled {
                    tokio::signal::ctrl_c()
                        .await
                        .context("Failed to listen for Ctrl+C")
                } else {
                    std::future::pending::<Result<()>>().await
                }
            }

            let fallback_ctrl_c = include_ctrl_c && int.is_none();

            tokio::select! {
                res = ctrl_c_fallback(fallback_ctrl_c) => res,
                _ = recv(int.as_mut()) => Ok(()),
                _ = recv(term.as_mut()) => Ok(()),
                _ = recv(hup.as_mut()) => Ok(()),
            }
        }
        #[cfg(not(unix))]
        {
            if self.include_ctrl_c {
                tokio::signal::ctrl_c()
                    .await
                    .context("Failed to listen for Ctrl+C")
            } else {
                std::future::pending::<Result<()>>().await
            }
        }
    }
}

/// Print the local tunnel's connection details in the shape GUI clients
/// (TablePlus, DBeaver, pgAdmin, ...) expect: host/port/user/password/db
/// broken out, plus the full URL for tools that just want one string.
fn print_tunnel_info(database_type: &DatabaseType, url: &Url) {
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url.port().unwrap_or_default();

    eprintln!();
    eprintln!("{database_type} tunnel open — point an external client at:");
    eprintln!();
    eprintln!("  Host:     {host}");
    eprintln!("  Port:     {port}");
    if !url.username().is_empty() {
        eprintln!("  User:     {}", url.username());
    }
    if let Some(password) = url.password() {
        eprintln!("  Password: {password}");
    }
    let database = url.path().trim_start_matches('/');
    if !database.is_empty() {
        eprintln!("  Database: {database}");
    }
    eprintln!();
    eprintln!("  URL:      {url}");
    eprintln!();
    eprintln!("Press Ctrl+C to close the tunnel.");
    eprintln!();
}

/// Reserve an ephemeral local port by binding then immediately releasing it so
/// ssh can claim it for the `-L` forward. (Small TOCTOU window, same as any
/// pick-a-free-port approach.)
fn pick_ephemeral_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .context("Failed to reserve a local port for the SSH tunnel")?;
    Ok(listener.local_addr()?.port())
}

/// Build the client invocation for the SSH path: rewrite the engine's private
/// connection URL to point at the local tunnel (`127.0.0.1:<local_port>`) while
/// keeping credentials and database name intact. Returns the client binary, its
/// args, and the remote (in-container) port the tunnel must reach.
fn get_ssh_connect_command(
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
    local_port: u16,
) -> Result<(String, Vec<String>, Vec<(String, String)>, u16)> {
    let (url, remote_port) = local_tunnel_url(database_type, variables, local_port)?;
    let (cmd, args, envs) = client_invocation(database_type, &url, Some(local_port));
    Ok((cmd, args, envs, remote_port))
}

/// Build the client binary, its arguments, and any environment it needs.
///
/// The password never goes in the arguments. `/proc/<pid>/cmdline` is readable
/// by every local user, while `/proc/<pid>/environ` is readable only by the
/// process owner, so a credential in argv hands the database password to
/// anyone sharing the host. Each client's documented credential environment
/// variable is used instead and the password is stripped from the URL.
fn client_invocation(
    database_type: &DatabaseType,
    url: &Url,
    mysql_port: Option<u16>,
) -> (String, Vec<String>, Vec<(String, String)>) {
    let password = url.password().unwrap_or("").to_string();
    let mut redacted = url.clone();
    let _ = redacted.set_password(None);

    match database_type {
        DatabaseType::PostgreSQL => (
            "psql".to_string(),
            vec![redacted.to_string()],
            vec![("PGPASSWORD".to_string(), password)],
        ),
        DatabaseType::Redis => (
            "redis-cli".to_string(),
            vec!["-u".to_string(), redacted.to_string()],
            vec![("REDISCLI_AUTH".to_string(), password)],
        ),
        DatabaseType::MySQL => {
            let user = url.username().to_string();
            let database = url.path().trim_start_matches('/').to_string();
            let host = url.host_str().unwrap_or("127.0.0.1").to_string();
            let port = mysql_port
                .or_else(|| url.port())
                .unwrap_or(default_remote_port(database_type));
            (
                "mysql".to_string(),
                vec![
                    "-h".to_string(),
                    host,
                    "-u".to_string(),
                    user,
                    "-P".to_string(),
                    port.to_string(),
                    "-D".to_string(),
                    database,
                ],
                vec![("MYSQL_PWD".to_string(), password)],
            )
        }
        // mongosh has no credential environment variable, and its only
        // alternative to the URI is an interactive prompt. Left as-is rather
        // than silently changing the flow; the other three no longer leak.
        DatabaseType::MongoDB => ("mongosh".to_string(), vec![url.to_string()], Vec::new()),
    }
}

/// Parse the engine's private connection URL (falling back to the public one
/// only for credentials) and rewrite host/port to the local tunnel endpoint.
/// Returns the rewritten URL plus the in-container port the tunnel must reach.
fn local_tunnel_url(
    database_type: &DatabaseType,
    variables: &BTreeMap<String, String>,
    local_port: u16,
) -> Result<(Url, u16)> {
    let (public_key, private_key) = connection_url_keys(database_type);
    let default_port = default_remote_port(database_type);

    // Prefer the internal URL: it carries the real in-container port. The public
    // proxy URL is only a credentials fallback — its port is the proxy's, not
    // the engine's, so fall back to the default in-container port there.
    let (raw, remote_port_override) = if let Some(internal) = variables.get(private_key) {
        (internal.clone(), None)
    } else if let Some(public) = variables.get(public_key) {
        (public.clone(), Some(default_port))
    } else {
        return Err(RailwayError::ConnectionVariableNotFound(private_key.to_string()).into());
    };

    let mut url = Url::parse(&raw).map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    let remote_port = remote_port_override.unwrap_or_else(|| url.port().unwrap_or(default_port));

    url.set_host(Some("127.0.0.1"))
        .map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    url.set_port(Some(local_port))
        .map_err(|_err| RailwayError::InvalidConnectionVariable)?;

    Ok((url, remote_port))
}

fn get_postgres_command(
    variables: &BTreeMap<String, String>,
) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    let connect_url = variables
        .get("DATABASE_PUBLIC_URL")
        .or_else(|| variables.get("DATABASE_URL"))
        .map(|s| s.to_string())
        .ok_or(RailwayError::ConnectionVariableNotFound(
            "DATABASE_PUBLIC_URL".to_string(),
        ))?;

    if !host_is_tcp_proxy(&connect_url) {
        return Err(RailwayError::InvalidConnectionVariable.into());
    }

    let url = Url::parse(&connect_url).map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    Ok(client_invocation(&DatabaseType::PostgreSQL, &url, None))
}

fn get_redis_command(
    variables: &BTreeMap<String, String>,
) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    let connect_url = variables
        .get("REDIS_PUBLIC_URL")
        .or_else(|| variables.get("REDIS_URL"))
        .map(|s| s.to_string())
        .ok_or(RailwayError::ConnectionVariableNotFound(
            "REDIS_PUBLIC_URL".to_string(),
        ))?;

    if !host_is_tcp_proxy(&connect_url) {
        return Err(RailwayError::InvalidConnectionVariable.into());
    }

    let url = Url::parse(&connect_url).map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    Ok(client_invocation(&DatabaseType::Redis, &url, None))
}

fn get_mongo_command(
    variables: &BTreeMap<String, String>,
) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    let connect_url = variables
        .get("MONGO_PUBLIC_URL")
        .or_else(|| variables.get("MONGO_URL"))
        .map(|s| s.to_string())
        .ok_or(RailwayError::ConnectionVariableNotFound(
            "MONGO_PUBLIC_URL".to_string(),
        ))?;

    if !host_is_tcp_proxy(&connect_url) {
        return Err(RailwayError::InvalidConnectionVariable.into());
    }

    let url = Url::parse(&connect_url).map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    Ok(client_invocation(&DatabaseType::MongoDB, &url, None))
}

fn get_mysql_command(
    variables: &BTreeMap<String, String>,
) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    let connect_url = variables
        .get("MYSQL_PUBLIC_URL")
        .or_else(|| variables.get("MYSQL_URL"))
        .map(|s| s.to_string())
        .ok_or(RailwayError::ConnectionVariableNotFound(
            "MYSQL_PUBLIC_URL".to_string(),
        ))?;

    if !host_is_tcp_proxy(&connect_url) {
        return Err(RailwayError::InvalidConnectionVariable.into());
    }

    let url = Url::parse(&connect_url).map_err(|_err| RailwayError::InvalidConnectionVariable)?;
    Ok(client_invocation(&DatabaseType::MySQL, &url, None))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_is_tcp_proxy() {
        // Real proxy hosts, as they actually arrive: full connection URLs.
        assert!(host_is_tcp_proxy(
            "postgresql://u:p@roundhouse.proxy.rlwy.net:5432/railway"
        ));
        assert!(host_is_tcp_proxy(
            "redis://default:p@ROUNDHOUSE.PROXY.RLWY.NET:6379"
        ));
        assert!(host_is_tcp_proxy(
            "postgresql://u:p@proxy.rlwy.net:5432/railway"
        ));

        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@localhost:5432/railway"
        ));
        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@postgres.railway.internal:5432/railway"
        ));

        // The marker anywhere but the host must not satisfy the check.
        assert!(!host_is_tcp_proxy(
            "postgresql://127.0.0.1:4444/postgres?service=production&application_name=proxy.rlwy.net"
        ));
        assert!(!host_is_tcp_proxy(
            "postgresql://proxy.rlwy.net@evil.example:5432/db"
        ));
        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@evil.example:5432/proxy.rlwy.net"
        ));
        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@evil.example:5432/db#proxy.rlwy.net"
        ));
        // Suffix confusion.
        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@proxy.rlwy.net.evil.example:5432/db"
        ));
        assert!(!host_is_tcp_proxy(
            "postgresql://u:p@notproxy.rlwy.net:5432/db"
        ));
        // Not a URL at all.
        assert!(!host_is_tcp_proxy("proxy.rlwy.net"));
    }

    #[test]
    fn test_has_public_proxy() {
        let mut variables = BTreeMap::new();
        variables.insert(
            "DATABASE_URL".to_string(),
            "postgresql://postgres:secret@db.railway.internal:5432/railway".to_string(),
        );
        // Only a private URL → no public proxy → auto path uses SSH.
        assert!(!has_public_proxy(&DatabaseType::PostgreSQL, &variables));

        variables.insert(
            "DATABASE_PUBLIC_URL".to_string(),
            "postgresql://postgres:secret@monorail.proxy.rlwy.net:55555/railway".to_string(),
        );
        assert!(has_public_proxy(&DatabaseType::PostgreSQL, &variables));
    }

    fn postgres_variables(read_only: &[(&str, &str)]) -> BTreeMap<String, String> {
        [
            (
                "DATABASE_PUBLIC_URL",
                "postgresql://postgres:own@monorail.proxy.rlwy.net:55555/railway",
            ),
            (
                "DATABASE_URL",
                "postgresql://postgres:own@db.railway.internal:5432/railway",
            ),
        ]
        .iter()
        .chain(read_only)
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }

    fn mysql_variables(read_only: &[(&str, &str)]) -> BTreeMap<String, String> {
        [
            (
                "MYSQL_PUBLIC_URL",
                "mysql://root:own@monorail.proxy.rlwy.net:55555/railway",
            ),
            (
                "MYSQL_URL",
                "mysql://root:own@db.railway.internal:3306/railway",
            ),
        ]
        .iter()
        .chain(read_only)
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }

    #[test]
    fn the_read_only_credential_exists_for_postgres_and_mysql() {
        assert_eq!(
            read_only_credential_engine(&DatabaseType::PostgreSQL).map(|engine| engine.key),
            Some("postgres")
        );
        assert_eq!(
            read_only_credential_engine(&DatabaseType::MySQL).map(|engine| engine.key),
            Some("mysql")
        );
        for database_type in [DatabaseType::Redis, DatabaseType::MongoDB] {
            assert!(read_only_credential_engine(&database_type).is_none());
            assert_eq!(
                read_only_variables(&database_type, BTreeMap::new())
                    .unwrap_err()
                    .to_string(),
                "The read-only credential is available for PostgreSQL and MySQL only for now."
            );
        }
    }

    #[test]
    fn mysql_read_only_goes_through_the_tunnel_as_the_read_only_user() {
        // The database has a public proxy, and its read-only credential has
        // no public URL: the session opens over SSH, never as root.
        let variables = read_only_variables(
            &DatabaseType::MySQL,
            mysql_variables(&[
                ("READONLY_MYSQL_USER", "railway_readonly"),
                ("READONLY_MYSQL_PASSWORD", "s3cr3t"),
                (
                    "READONLY_MYSQL_URL",
                    "mysql://railway_readonly:s3cr3t@db.railway.internal:3306/railway",
                ),
            ]),
        )
        .unwrap();

        assert!(!has_public_proxy(&DatabaseType::MySQL, &variables));
        assert!(!variables.contains_key("MYSQL_PUBLIC_URL"));
        assert!(!variables.values().any(|value| value.contains("root:own")));

        let (cmd, args, envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::MySQL, &variables, 49152).unwrap();
        assert_eq!(cmd, "mysql");
        assert_eq!(
            args,
            [
                "-h",
                "127.0.0.1",
                "-u",
                "railway_readonly",
                "-P",
                "49152",
                "-D",
                "railway"
            ]
        );
        // The password goes in the client's environment, never in argv.
        assert_eq!(envs, vec![("MYSQL_PWD".to_string(), "s3cr3t".to_string())]);
        assert_eq!(remote_port, 3306);
    }

    #[test]
    fn mysql_read_only_keeps_the_port_and_database_its_url_names() {
        // A cluster member's URL: its own port, and the database's name.
        let variables = read_only_variables(
            &DatabaseType::MySQL,
            mysql_variables(&[
                ("READONLY_MYSQL_PASSWORD", "s3cr3t"),
                (
                    "READONLY_MYSQL_URL",
                    "mysql://reporting:s3cr3t@mysql-2.railway.internal:3307/shop",
                ),
            ]),
        )
        .unwrap();
        let (_cmd, args, _envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::MySQL, &variables, 49153).unwrap();
        assert_eq!(
            args,
            [
                "-h",
                "127.0.0.1",
                "-u",
                "reporting",
                "-P",
                "49153",
                "-D",
                "shop"
            ]
        );
        assert_eq!(remote_port, 3307);
    }

    #[test]
    fn mysql_read_only_without_the_credential_never_connects() {
        let error = read_only_variables(&DatabaseType::MySQL, mysql_variables(&[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no read-only credential"));
        assert!(error.contains("--yes"));
        // Nothing about a restart: MySQL gets the user while it runs.
        assert!(error.contains("keeps running"));
        assert!(!error.contains("restart"));

        // A Postgres credential on the service is not MySQL's.
        assert!(
            read_only_variables(
                &DatabaseType::MySQL,
                mysql_variables(&[("READONLY_POSTGRES_PASSWORD", "s3cr3t")])
            )
            .is_err()
        );

        // The password without the URL: the variable that is missing is named.
        let error = read_only_variables(
            &DatabaseType::MySQL,
            mysql_variables(&[("READONLY_MYSQL_PASSWORD", "s3cr3t")]),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("READONLY_MYSQL_URL"));
    }

    #[test]
    fn read_only_prefers_the_public_url_as_the_own_credential_does() {
        let variables = read_only_variables(
            &DatabaseType::PostgreSQL,
            postgres_variables(&[
                ("READONLY_POSTGRES_PASSWORD", "s3cr3t"),
                (
                    "READONLY_DATABASE_PUBLIC_URL",
                    "postgresql://railway_readonly:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
                ),
                (
                    "READONLY_DATABASE_URL",
                    "postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
                ),
            ]),
        )
        .unwrap();

        assert!(has_public_proxy(&DatabaseType::PostgreSQL, &variables));
        let (cmd, args, envs) = get_connect_command(&DatabaseType::PostgreSQL, &variables).unwrap();
        assert_eq!(cmd, "psql");
        assert_eq!(
            args,
            vec!["postgresql://railway_readonly@monorail.proxy.rlwy.net:55555/railway".to_string()]
        );
        assert_eq!(envs, vec![("PGPASSWORD".to_string(), "s3cr3t".to_string())]);

        // --ssh and --tunnel-only read the private URL first, as they do for
        // the database's own credential.
        let (_cmd, args, envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::PostgreSQL, &variables, 49152).unwrap();
        assert_eq!(remote_port, 5432);
        assert_eq!(
            args,
            vec!["postgresql://railway_readonly@127.0.0.1:49152/railway".to_string()]
        );
        assert_eq!(envs, vec![("PGPASSWORD".to_string(), "s3cr3t".to_string())]);
    }

    #[test]
    fn read_only_connects_with_a_credential_under_the_earlier_variable_names() {
        let variables = read_only_variables(
            &DatabaseType::PostgreSQL,
            postgres_variables(&[
                ("READ_ONLY_PASSWORD", "s3cr3t"),
                (
                    "READ_ONLY_DATABASE_PUBLIC_URL",
                    "postgresql://railway_readonly:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
                ),
            ]),
        )
        .unwrap();

        let (_cmd, args, envs) =
            get_connect_command(&DatabaseType::PostgreSQL, &variables).unwrap();
        assert_eq!(
            args,
            vec!["postgresql://railway_readonly@monorail.proxy.rlwy.net:55555/railway".to_string()]
        );
        assert_eq!(envs, vec![("PGPASSWORD".to_string(), "s3cr3t".to_string())]);
    }

    #[test]
    fn read_only_without_a_public_url_never_falls_back_to_the_own_credential() {
        // The database has a public proxy, but the read-only credential has
        // no public URL: the connection goes over SSH as the read-only user.
        let variables = read_only_variables(
            &DatabaseType::PostgreSQL,
            postgres_variables(&[
                ("READONLY_POSTGRES_PASSWORD", "s3cr3t"),
                (
                    "READONLY_DATABASE_URL",
                    "postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
                ),
            ]),
        )
        .unwrap();

        assert!(!has_public_proxy(&DatabaseType::PostgreSQL, &variables));
        assert!(
            !variables
                .values()
                .any(|value| value.contains("postgres:own"))
        );
        let (_cmd, args, envs, _remote_port) =
            get_ssh_connect_command(&DatabaseType::PostgreSQL, &variables, 49152).unwrap();
        assert_eq!(
            args,
            vec!["postgresql://railway_readonly@127.0.0.1:49152/railway".to_string()]
        );
        assert_eq!(envs, vec![("PGPASSWORD".to_string(), "s3cr3t".to_string())]);
    }

    #[test]
    fn read_only_offers_the_credential_to_a_postgres_without_it() {
        let without = postgres_variables(&[]);
        assert!(lacks_read_only_credential(
            &DatabaseType::PostgreSQL,
            &without
        ));
        assert!(!lacks_read_only_credential(
            &DatabaseType::PostgreSQL,
            &postgres_variables(&[("READONLY_POSTGRES_PASSWORD", "s3cr3t")])
        ));
        assert!(lacks_read_only_credential(
            &DatabaseType::MySQL,
            &mysql_variables(&[])
        ));
        assert!(!lacks_read_only_credential(
            &DatabaseType::MySQL,
            &mysql_variables(&[("READONLY_MYSQL_PASSWORD", "s3cr3t")])
        ));
        // Engines without the credential are refused, never offered one.
        for database_type in [DatabaseType::Redis, DatabaseType::MongoDB] {
            assert!(!lacks_read_only_credential(
                &database_type,
                &BTreeMap::new()
            ));
        }

        let add = Args::try_parse_from(["connect", "db", "--read-only", "--yes"]).unwrap();
        assert!(add.read_only && add.yes);
        assert!(Args::try_parse_from(["connect", "db", "--yes"]).is_err());
        assert!(Args::try_parse_from(["connect", "db", "--2fa-code", "123456"]).is_err());
    }

    #[test]
    fn the_login_probe_runs_one_statement_and_only_through_psql() {
        let args = vec!["postgresql://railway_readonly@host:5432/railway".to_string()];
        assert_eq!(
            login_probe_args("psql", &args),
            Some(vec![
                "postgresql://railway_readonly@host:5432/railway".to_string(),
                "-Atqc".to_string(),
                "select 1".to_string(),
            ])
        );
        assert_eq!(login_probe_args("mongosh", &args), None);
    }

    #[test]
    fn read_only_on_a_database_without_the_credential_never_connects() {
        // Where nobody added it, by answering no or by having nobody to ask.
        let error = read_only_variables(&DatabaseType::PostgreSQL, postgres_variables(&[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no read-only credential"));
        assert!(error.contains("--yes"));

        // The password without either URL: the variable that is missing is named.
        let error = read_only_variables(
            &DatabaseType::PostgreSQL,
            postgres_variables(&[("READONLY_POSTGRES_PASSWORD", "s3cr3t")]),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            RailwayError::ConnectionVariableNotFound("READONLY_DATABASE_URL".to_string())
                .to_string()
        );
    }

    #[test]
    fn test_ssh_connect_command_rewrites_to_local_tunnel() {
        let mut variables = BTreeMap::new();
        variables.insert(
            "DATABASE_URL".to_string(),
            "postgresql://postgres:secret@monorail.railway.internal:5432/railway".to_string(),
        );

        let (cmd, args, _envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::PostgreSQL, &variables, 49152).unwrap();

        assert_eq!(cmd, "psql");
        assert_eq!(remote_port, 5432);
        assert_eq!(
            args,
            vec!["postgresql://postgres@127.0.0.1:49152/railway".to_string()]
        );
    }

    #[test]
    fn test_ssh_connect_command_falls_back_to_public_url_for_creds() {
        // No private URL — only the public proxy URL is present. We reuse it for
        // credentials but must NOT use its (proxy) port as the remote port.
        let mut variables = BTreeMap::new();
        variables.insert(
            "DATABASE_PUBLIC_URL".to_string(),
            "postgresql://postgres:secret@monorail.proxy.rlwy.net:55555/railway".to_string(),
        );

        let (_cmd, args, _envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::PostgreSQL, &variables, 6000).unwrap();

        assert_eq!(remote_port, 5432);
        assert_eq!(
            args,
            vec!["postgresql://postgres@127.0.0.1:6000/railway".to_string()]
        );
    }

    #[test]
    fn no_client_invocation_puts_the_password_in_argv() {
        // /proc/<pid>/cmdline is world-readable; /proc/<pid>/environ is not.
        // Every supported client must keep the secret out of the argument
        // vector. mongosh is the known exception — it has no credential
        // environment variable — so it is asserted explicitly rather than
        // silently passing.
        let cases = [
            (
                DatabaseType::PostgreSQL,
                "postgresql://postgres:s3cr3t@127.0.0.1:6000/railway",
            ),
            (DatabaseType::Redis, "redis://default:s3cr3t@127.0.0.1:6379"),
            (
                DatabaseType::MySQL,
                "mysql://user:s3cr3t@127.0.0.1:3306/railway",
            ),
        ];

        for (database_type, raw) in cases {
            let url = Url::parse(raw).unwrap();
            let (_cmd, args, envs) = client_invocation(&database_type, &url, None);
            assert!(
                !args.iter().any(|arg| arg.contains("s3cr3t")),
                "{database_type:?} leaked the password in argv: {args:?}"
            );
            assert!(
                envs.iter().any(|(_, value)| value == "s3cr3t"),
                "{database_type:?} did not pass the password in the environment"
            );
        }

        let url = Url::parse("mongodb://user:s3cr3t@127.0.0.1:27017/railway").unwrap();
        let (_cmd, args, envs) = client_invocation(&DatabaseType::MongoDB, &url, None);
        assert!(args.iter().any(|arg| arg.contains("s3cr3t")));
        assert!(envs.is_empty());
    }

    #[test]
    fn test_ssh_connect_command_mysql_args() {
        let mut variables = BTreeMap::new();
        variables.insert(
            "MYSQL_URL".to_string(),
            "mysql://user:password@mysql.railway.internal:3306/railway".to_string(),
        );

        let (cmd, args, _envs, remote_port) =
            get_ssh_connect_command(&DatabaseType::MySQL, &variables, 33060).unwrap();

        assert_eq!(cmd, "mysql");
        assert_eq!(remote_port, 3306);
        assert_eq!(
            args,
            vec![
                "-h".to_string(),
                "127.0.0.1".to_string(),
                "-u".to_string(),
                "user".to_string(),
                "-P".to_string(),
                "33060".to_string(),
                "-D".to_string(),
                "railway".to_string(),
            ]
        );
    }

    #[test]
    fn test_gets_postgres_command() {
        let private_postgres_url =
            "postgresql://postgres:password@name.railway.internal:5432/railway".to_string();
        let public_postgres_url =
            "postgresql://postgres:password@roundhouse.proxy.rlwy.net:55555/railway".to_string();

        // Valid DATABASE_PUBLIC_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert(
                "DATABASE_PUBLIC_URL".to_string(),
                public_postgres_url.clone(),
            );
            variables.insert("DATABASE_URL".to_string(), private_postgres_url.clone());

            let (cmd, args, envs) = get_postgres_command(&variables).unwrap();
            assert_eq!(cmd, "psql");
            assert_eq!(args, vec![public_postgres_url.replace(":password@", "@")]);
            assert_eq!(
                envs,
                vec![("PGPASSWORD".to_string(), "password".to_string())]
            );
        }

        // Valid DATABASE_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("DATABASE_URL".to_string(), public_postgres_url.clone());

            let (cmd, args, envs) = get_postgres_command(&variables).unwrap();
            assert_eq!(cmd, "psql");
            assert_eq!(args, vec![public_postgres_url.replace(":password@", "@")]);
            assert_eq!(
                envs,
                vec![("PGPASSWORD".to_string(), "password".to_string())]
            );
        }

        {
            let variables = BTreeMap::new();
            let res = get_postgres_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::ConnectionVariableNotFound("DATABASE_PUBLIC_URL".to_string())
                    .to_string()
            );
        }

        // Invalid DATABASE_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("DATABASE_URL".to_string(), private_postgres_url.clone());

            let res = get_postgres_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::InvalidConnectionVariable.to_string()
            );
        }
    }

    #[test]
    fn test_gets_redis_command() {
        let private_redis_url = "redis://default:password@redis.railway.internal:6379".to_string();
        let public_redis_url = "redis://default:password@monorail.proxy.rlwy.net:26137".to_string();

        // Valid REDIS_PUBLIC_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("REDIS_PUBLIC_URL".to_string(), public_redis_url.clone());
            variables.insert("REDIS_URL".to_string(), private_redis_url.clone());

            let (cmd, args, envs) = get_redis_command(&variables).unwrap();
            assert_eq!(cmd, "redis-cli");
            assert_eq!(
                args,
                vec![
                    "-u".to_string(),
                    public_redis_url.replace(":password@", "@")
                ]
            );
            assert_eq!(
                envs,
                vec![("REDISCLI_AUTH".to_string(), "password".to_string())]
            );
        }

        // Valid REDIS_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("REDIS_URL".to_string(), public_redis_url.clone());

            let (cmd, args, envs) = get_redis_command(&variables).unwrap();
            assert_eq!(cmd, "redis-cli");
            assert_eq!(
                args,
                vec![
                    "-u".to_string(),
                    public_redis_url.replace(":password@", "@")
                ]
            );
            assert_eq!(
                envs,
                vec![("REDISCLI_AUTH".to_string(), "password".to_string())]
            );
        }

        // No public Redis URL
        {
            let variables = BTreeMap::new();
            let res = get_redis_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::ConnectionVariableNotFound("REDIS_PUBLIC_URL".to_string())
                    .to_string()
            );
        }
    }

    #[test]
    fn test_gets_mongo_command() {
        let private_mongo_url =
            "mongodb://user:password@mongo.railway.internal:27017/railway".to_string();
        let public_mongo_url =
            "mongodb://user:password@roundhouse.proxy.rlwy.net:33333/railway".to_string();

        // Valid MONGO_PUBLIC_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("MONGO_PUBLIC_URL".to_string(), public_mongo_url.clone());
            variables.insert("MONGO_URL".to_string(), private_mongo_url.clone());

            let (cmd, args, _envs) = get_mongo_command(&variables).unwrap();
            assert_eq!(cmd, "mongosh");
            assert_eq!(args, vec![public_mongo_url.clone()]);
        }

        // Valid MONGO_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("MONGO_URL".to_string(), public_mongo_url.clone());

            let (cmd, args, _envs) = get_mongo_command(&variables).unwrap();
            assert_eq!(cmd, "mongosh");
            assert_eq!(args, vec![public_mongo_url.clone()]);
        }

        // No public Mongo URL
        {
            let variables = BTreeMap::new();
            let res = get_mongo_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::ConnectionVariableNotFound("MONGO_PUBLIC_URL".to_string())
                    .to_string()
            );
        }

        // Invalid MONGO_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("MONGO_URL".to_string(), private_mongo_url.clone());

            let res = get_mongo_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::InvalidConnectionVariable.to_string()
            );
        }
    }

    #[test]
    fn test_gets_mysql_command() {
        let private_mysql_url =
            "mysql://user:password@mysql.railway.internal:3306/railway".to_string();
        let public_mysql_url =
            "mysql://user:password@roundhouse.proxy.rlwy.net:12345/railway".to_string();

        // Valid MYSQL_PUBLIC_URL
        {
            let mut variables = BTreeMap::new();
            variables.insert("MYSQL_PUBLIC_URL".to_string(), public_mysql_url.clone());
            variables.insert("MYSQL_URL".to_string(), private_mysql_url.clone());

            let (cmd, args, _envs) = get_mysql_command(&variables).unwrap();
            assert_eq!(cmd, "mysql");
            assert_eq!(
                args,
                vec![
                    "-h".to_string(),
                    "roundhouse.proxy.rlwy.net".to_string(),
                    "-u".to_string(),
                    "user".to_string(),
                    "-P".to_string(),
                    "12345".to_string(),
                    "-D".to_string(),
                    "railway".to_string(),
                ]
            );
        }

        // Invalid URL format
        {
            let mut variables = BTreeMap::new();
            variables.insert("MYSQL_URL".to_string(), "invalid_url".to_string());

            let res = get_mysql_command(&variables);
            assert!(res.is_err());
            assert_eq!(
                res.unwrap_err().to_string(),
                RailwayError::InvalidConnectionVariable.to_string()
            );
        }
    }
}
