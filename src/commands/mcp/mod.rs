use super::*;
use rmcp::{
    ServiceExt,
    transport::{async_rw::AsyncRwTransport, stdio},
};

mod handler;
pub(crate) mod install;
mod lifecycle;
pub(crate) mod params;
mod proxy;
// Through the local engine, which is not built on Windows (commands/stack.rs).
#[cfg(not(windows))]
pub(crate) mod through_dev;
mod tools;
use handler::RailwayMcp;

/// Connects AI agents to Railway's MCP server, or installs the MCP config into AI coding tools.
#[derive(Parser)]
pub struct Args {
    #[clap(subcommand)]
    command: Option<Commands>,
}

#[derive(Parser)]
enum Commands {
    /// Install Railway's MCP server config into AI coding tools (Claude Code, Cursor, OpenCode, Codex, Pi, Antigravity)
    Install(install::Args),
    /// Serve the in-process MCP server over stdio, without reaching mcp.railway.com
    Local,
    /// Proxy the remote MCP server over stdio — what a bare `railway mcp` now does
    Proxy,
}

pub async fn command(args: Args) -> Result<()> {
    match args.command {
        // A bare `railway mcp` bridges to mcp.railway.com. The remote surface
        // is the one that gets new tools, and it fails at a lower rate than
        // the in-process server; the proxy reproduces the in-process server's
        // one real advantage by completing a `railway link` project on calls
        // that name no scope of their own.
        //
        // `mcp local` keeps the in-process server for anything that cannot
        // reach mcp.railway.com, and `mcp proxy` still resolves here so
        // configs written before the cutover keep working.
        // With RAILWAY_MCP_THROUGH_DEV set, the upstream is that project's
        // dev engine instead: no login, no token, no mcp.railway.com.
        None | Some(Commands::Proxy) => {
            #[cfg(not(windows))]
            if let Some(dir) = through_dev::project_dir() {
                return through_dev::serve(dir).await;
            }
            proxy::serve_proxy().await
        }
        Some(Commands::Local) => serve_stdio().await,
        Some(Commands::Install(install_args)) => install::command(install_args).await,
    }
}

/// `railway mcp` (or `railway mcp proxy`) with RAILWAY_MCP_THROUGH_DEV set: the
/// project directory whose dev engine carries every call. main.rs runs it before
/// any update check, token refresh or telemetry, so nothing calls Railway's API.
#[cfg(not(windows))]
pub fn through_dev_invocation(cli: &clap::ArgMatches) -> Option<std::path::PathBuf> {
    through_dev::invocation(cli, std::env::var_os(through_dev::ENV))
}

async fn serve_stdio() -> Result<()> {
    let configs = Configs::new()?;
    // Start even when there are no usable credentials. Refusing to boot makes
    // the harness report an opaque "MCP server failed" that no later
    // `railway login` can clear, because the process is already gone. Serving
    // with an unauthenticated client instead means tool calls return an
    // actionable auth error, and `refresh_credentials` swaps in an authorized
    // client as soon as the user signs in — no editor restart.
    let client = match GQLClient::new_authorized(&configs) {
        Ok(client) => client,
        Err(_) => GQLClient::new_public()?,
    };
    let handler = RailwayMcp::new(client, configs);

    // Modern (2026-07-28) clients open with `server/discover`, which rmcp's
    // handshake rejects outright; the wrapper answers it so they fall back to
    // `initialize` instead of watching the process die.
    let (stdin, stdout) = stdio();
    let transport = lifecycle::LegacyLifecycle::new(AsyncRwTransport::new_server(stdin, stdout));
    let service = handler
        .serve(transport)
        .await
        .context("Failed to start MCP server")?;

    service.waiting().await?;

    Ok(())
}
