//! The credentials verb: the logins a managed database hands out.
//!
//! Only the read-only credential is driven from here so far: an optional
//! second login that can read every table and change nothing. It lives in the
//! database service's own variables (the `READONLY_` ones), so showing it is
//! a variable read. Adding it and regenerating its password are one API call,
//! and both restart the database.
//!
//! A command that needs the credential on a database without it offers to
//! add it there and then, and goes on once the database is back
//! ([`add_read_only_credential`]): `connect --read-only` uses it too.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use is_terminal::IsTerminal;
use reqwest::Client;
use serde::Serialize;

use crate::{
    client::post_graphql,
    config::Configs,
    controllers::{
        database_engines::DatabaseEngine,
        project::{ServiceContext, resolve_service_context},
        variables::get_service_variables,
    },
    gql::{
        mutations,
        queries::{self, deployments::DeploymentStatus},
    },
    util::{
        progress::{create_spinner_if, fail_spinner, success_spinner},
        prompt::prompt_confirm_with_default,
        two_factor::validate_two_factor_if_enabled,
    },
};

use super::confirm_or_bail;

/// The variables the read-only credential lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadOnlyVariables {
    pub user: &'static str,
    pub password: &'static str,
    /// Private network.
    pub database_url: &'static str,
    pub database_public_url: &'static str,
}

pub(crate) const READ_ONLY_VARIABLES: ReadOnlyVariables = ReadOnlyVariables {
    user: "READONLY_POSTGRES_USER",
    password: "READONLY_POSTGRES_PASSWORD",
    database_url: "READONLY_DATABASE_URL",
    database_public_url: "READONLY_DATABASE_PUBLIC_URL",
};

/// The names the variables had first. A database that got the credential
/// under them still has it there.
pub(crate) const EARLIER_READ_ONLY_VARIABLES: ReadOnlyVariables = ReadOnlyVariables {
    user: "READ_ONLY_USER",
    password: "READ_ONLY_PASSWORD",
    database_url: "READ_ONLY_DATABASE_URL",
    database_public_url: "READ_ONLY_DATABASE_PUBLIC_URL",
};

/// The name the database gives the user when the user variable is not set.
const READ_ONLY_DEFAULT_USER: &str = "railway_readonly";

/// Where nobody can be asked: the way to say yes ahead of time.
pub(crate) const NO_READ_ONLY_CREDENTIAL: &str = "This database has no read-only credential. Pass --yes to add it, which restarts the database once.";

const ADD_PROMPT: &str = "This database has no read-only credential. Add it now? The database restarts once, and its own credentials stay as they are.";

/// Long enough for a cluster to restart every member with room to spare.
const SET_UP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const SET_UP_POLL: Duration = Duration::from_secs(3);

/// Show the read-only credential, add it, or regenerate its password
#[derive(Parser)]
#[clap(
    after_help = "Examples:\n\n  railway postgres credentials --service postgres --read-only\n  railway postgres credentials --service postgres --read-only --yes --json\n  railway postgres credentials --service postgres --read-only --reset --yes\n  railway connect postgres --read-only\n\nAutomation notes:\n  Only the read-only credential is managed here for now, so --read-only is required. The database's own credentials are among its variables (`railway variable list`).\n  On a database without the credential this offers to add it, waits for the database to be back and shows it. Adding it restarts the database (a high-availability cluster one member at a time). Non-interactive runs must pass --yes.\n  --reset gives the credential a new password and restarts the database the same way. Non-interactive runs must pass --yes.\n  `railway postgres credentials` prints a password. Avoid sharing command output."
)]
pub struct Args {
    /// Use the read-only credential, which can read every table and change nothing. A database without it is offered one.
    #[clap(long)]
    read_only: bool,

    /// Regenerate the credential's password. Restarts the database.
    #[clap(long)]
    reset: bool,

    /// Skip the confirmation before adding the credential or resetting it
    #[clap(short = 'y', long = "yes", requires = "read_only")]
    yes: bool,

    /// 2FA code for verification when adding the credential or resetting it
    #[clap(long = "2fa-code", requires = "read_only")]
    two_factor_code: Option<String>,
}

/// The database a credential command works on.
pub(crate) struct Database<'a> {
    pub client: &'a Client,
    pub configs: &'a Configs,
    pub project_id: &'a str,
    pub environment_id: &'a str,
    pub service_id: &'a str,
    /// The engine's key, as the API takes it.
    pub database_type: &'a str,
}

/// What lets a command add the credential on its way: `--yes` in place of
/// the question, and the 2FA code a run without a terminal cannot be asked
/// for.
#[derive(Debug, Default)]
pub(crate) struct Consent {
    pub yes: bool,
    pub two_factor_code: Option<String>,
}

/// The read-only credential as the database's variables hold it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadOnlyCredential {
    user: String,
    password: String,
    /// Private network.
    database_url: Option<String>,
    /// Only on a database with a public TCP proxy.
    database_public_url: Option<String>,
    /// The names it was found under.
    #[serde(skip)]
    variables: ReadOnlyVariables,
}

impl ReadOnlyCredential {
    /// None for a database without the credential: the password is the one
    /// variable it cannot exist without.
    pub(crate) fn from_variables(variables: &BTreeMap<String, String>) -> Option<Self> {
        let set = |name: &str| variables.get(name).filter(|value| !value.is_empty());
        let names = [READ_ONLY_VARIABLES, EARLIER_READ_ONLY_VARIABLES]
            .into_iter()
            .find(|names| set(names.password).is_some())?;

        Some(Self {
            password: set(names.password)?.clone(),
            user: set(names.user)
                .cloned()
                .unwrap_or_else(|| READ_ONLY_DEFAULT_USER.to_string()),
            database_url: set(names.database_url).cloned(),
            database_public_url: set(names.database_public_url).cloned(),
            variables: names,
        })
    }

    /// The names of the variables the credential is in.
    pub(crate) fn variables(&self) -> ReadOnlyVariables {
        self.variables
    }

    /// `own_url` with this credential in the place of the database's own
    /// user and password: the same host, port and database, logged in as the
    /// read-only user. None for a URL that cannot carry a login.
    pub(crate) fn url_at(&self, own_url: &str) -> Option<String> {
        let mut url = url::Url::parse(own_url).ok()?;
        url.host_str()?;
        url.set_username(&self.user).ok()?;
        url.set_password(Some(&self.password)).ok()?;
        Some(url.into())
    }

    /// One `NAME=value` line per variable the credential has.
    fn kv_lines(&self) -> Vec<String> {
        [
            (self.variables.user, Some(&self.user)),
            (self.variables.password, Some(&self.password)),
            (self.variables.database_url, self.database_url.as_ref()),
            (
                self.variables.database_public_url,
                self.database_public_url.as_ref(),
            ),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| format!("{name}={value}")))
        .collect()
    }
}

/// What `credentials --read-only --reset` is about to do. The credential is
/// optional: a reset on a database without it adds it, and then no password
/// stops working. Either way the database restarts, because it sets the user
/// up when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialReset {
    Create,
    Regenerate,
}

impl CredentialReset {
    fn prompt(self) -> &'static str {
        match self {
            Self::Create => {
                "This will add a read-only credential to this database and restart the database. The database's own credentials stay as they are. Continue?"
            }
            Self::Regenerate => {
                "This will invalidate the existing read-only password, restart the database and redeploy the services that reference the read-only credential. The database's own credentials stay as they are. Continue?"
            }
        }
    }

    /// The lines printed once the reset is done. `rolling` is the API saying
    /// the work goes on after its answer: a high-availability cluster
    /// restarts one member at a time, which takes minutes.
    fn done_lines(self, service_name: &str, rolling: bool) -> Vec<String> {
        let head = match self {
            Self::Create => format!("Read-only credential created for {service_name}"),
            Self::Regenerate => format!("Read-only credential reset for {service_name}"),
        };
        let restart = match (self, rolling) {
            (Self::Create, false) => {
                "The database is restarting to set it up. Run `railway postgres credentials --read-only` to see it."
            }
            (Self::Create, true) => {
                "The cluster's members are restarting one at a time to set it up, which takes a few minutes; the credential works once they are back. Run `railway postgres credentials --read-only` to see it."
            }
            (Self::Regenerate, false) => {
                "The database is restarting, and services that reference the read-only credential are redeploying with the new password."
            }
            (Self::Regenerate, true) => {
                "The cluster's members are restarting one at a time, which takes a few minutes; the new password works once they are back, and services that reference the read-only credential redeploy then."
            }
        };
        vec![head, restart.to_string()]
    }
}

pub async fn command(
    engine: &'static DatabaseEngine,
    args: Args,
    project: Option<String>,
    service: Option<String>,
    environment: Option<String>,
    json: bool,
) -> Result<()> {
    if !args.read_only {
        bail!(
            "Only the read-only credential is managed here for now: pass --read-only. The database's own credentials are among its variables (`railway variable list`)."
        );
    }

    let ctx = resolve_service_context(project, service, environment).await?;
    let credential = fetch_read_only_credential(&ctx).await?;
    let database = Database {
        client: &ctx.client,
        configs: &ctx.configs,
        project_id: &ctx.project_id,
        environment_id: &ctx.environment_id,
        service_id: &ctx.service_id,
        database_type: engine.key,
    };

    if !args.reset {
        if let Some(credential) = credential {
            return print_credential(&credential, json);
        }
        let consent = Consent {
            yes: args.yes,
            two_factor_code: args.two_factor_code,
        };
        if !add_read_only_credential(&database, consent).await? {
            if !json {
                println!("No read-only credential added.");
            }
            return Ok(());
        }
        let credential = fetch_read_only_credential(&ctx)
            .await?
            .context("The read-only credential was added, but it could not be read back. Run `railway postgres credentials --read-only` to see it.")?;
        return print_credential(&credential, json);
    }

    let reset = if credential.is_some() {
        CredentialReset::Regenerate
    } else {
        CredentialReset::Create
    };

    if !confirm_or_bail(reset.prompt(), args.yes)? {
        if !json {
            println!("Credential reset cancelled.");
        }
        return Ok(());
    }

    let rolling = request_read_only_reset(&database, args.two_factor_code).await?;

    if !json {
        for line in reset.done_lines(&ctx.service_name, rolling) {
            println!("{line}");
        }
        return Ok(());
    }
    // A cluster writes the credential to its variables only once it has
    // checked its members, after the API answered: nothing to read back yet.
    if rolling {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "rotationInProgress": true }))?
        );
        return Ok(());
    }

    // The URLs are references to the user and the password, so the API
    // returns neither URL: the credential is read back as it is shown.
    let credential = fetch_read_only_credential(&ctx)
        .await
        .ok()
        .flatten()
        .context(
            "The read-only credential was reset, but it could not be read back. Run `railway postgres credentials --read-only` to see it.",
        )?;
    print_credential(&credential, json)
}

/// Asks the API to add the credential or give it a new password, whichever
/// the database needs, after the 2FA check an account with 2FA goes through.
/// True when the work goes on after the answer: a cluster restarting its
/// members one at a time.
async fn request_read_only_reset(
    database: &Database<'_>,
    two_factor_code: Option<String>,
) -> Result<bool> {
    validate_two_factor_if_enabled(
        database.client,
        database.configs,
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        two_factor_code,
    )
    .await?;

    // The API says why when it refuses (another engine, an old PostgreSQL),
    // so its sentence reaches the user as it is.
    let response = post_graphql::<mutations::DatabasePasswordReset, _>(
        database.client,
        database.configs.get_backboard(),
        mutations::database_password_reset::Variables {
            input: mutations::database_password_reset::DatabasePasswordResetInput {
                database_type: database.database_type.to_string(),
                environment_id: database.environment_id.to_string(),
                service_id: database.service_id.to_string(),
                read_only: Some(true),
            },
        },
    )
    .await?;
    Ok(response
        .database_password_reset
        .rotation_in_progress
        .unwrap_or(false))
}

/// Adds the read-only credential to a database that has none, for a command
/// that needs it to go on, and returns once the database is back with it.
/// False when the user said no; nothing was changed then.
///
/// Adding it restarts the database, so it is asked first. `--yes` answers
/// ahead of time, and a run without a terminal that did not pass it fails
/// with the way to do so.
pub(crate) async fn add_read_only_credential(
    database: &Database<'_>,
    consent: Consent,
) -> Result<bool> {
    if !consent.yes {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            bail!(NO_READ_ONLY_CREDENTIAL);
        }
        if !prompt_confirm_with_default(ADD_PROMPT, false)? {
            return Ok(false);
        }
    }

    // What the restart is told apart from: the deployment running now.
    let before = latest_deployment(database).await?.map(|(id, _)| id);
    let rolling = request_read_only_reset(database, consent.two_factor_code).await?;

    let mut spinner = create_spinner_if(
        std::io::stderr().is_terminal(),
        SetUp::Waiting(None).label(rolling),
    );
    let deadline = Instant::now() + SET_UP_TIMEOUT;
    loop {
        let state = if rolling {
            cluster_set_up(rotation_progress(database).await?)
        } else {
            standalone_set_up(before.as_deref(), latest_deployment(database).await?)
        };
        match state {
            SetUp::Done => {
                if let Some(spinner) = spinner.as_mut() {
                    success_spinner(spinner, "Read-only credential added".to_string());
                }
                return Ok(true);
            }
            SetUp::Failed(reason) => {
                if let Some(spinner) = spinner.as_mut() {
                    fail_spinner(
                        spinner,
                        "The read-only credential was not set up".to_string(),
                    );
                }
                bail!(
                    "The read-only credential was written, but the database did not come back with it: {reason}. Check the service's deployments."
                );
            }
            waiting @ SetUp::Waiting(_) => {
                if let Some(spinner) = spinner.as_ref() {
                    spinner.set_message(waiting.label(rolling));
                }
            }
        }
        if Instant::now() >= deadline {
            if let Some(spinner) = spinner.as_mut() {
                fail_spinner(spinner, "Still restarting".to_string());
            }
            bail!(
                "The read-only credential was added, but the database is still restarting. Run the command again once it is back."
            );
        }
        tokio::time::sleep(SET_UP_POLL).await;
    }
}

/// Where a database that was just given the credential is on its way back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SetUp {
    /// Still restarting; on a cluster, the member being restarted when known.
    Waiting(Option<String>),
    Done,
    Failed(String),
}

impl SetUp {
    fn label(&self, rolling: bool) -> String {
        match (self, rolling) {
            (Self::Waiting(Some(member)), _) => {
                format!("Restarting the cluster's members one at a time ({member})...")
            }
            (_, true) => "Restarting the cluster's members one at a time...".to_string(),
            (_, false) => "Restarting the database to set up the credential...".to_string(),
        }
    }
}

/// A standalone database is back once the deployment the change started is
/// running: one that is not `before`, the one that ran when it was asked.
fn standalone_set_up(before: Option<&str>, latest: Option<(String, DeploymentStatus)>) -> SetUp {
    let Some((id, status)) = latest else {
        return SetUp::Waiting(None);
    };
    if before == Some(id.as_str()) {
        return SetUp::Waiting(None);
    }
    match status {
        DeploymentStatus::SUCCESS => SetUp::Done,
        DeploymentStatus::FAILED
        | DeploymentStatus::CRASHED
        | DeploymentStatus::REMOVED
        | DeploymentStatus::SKIPPED => {
            SetUp::Failed(format!("its new deployment ended as {status:?}"))
        }
        _ => SetUp::Waiting(None),
    }
}

/// A cluster is back once the run the API started reports DONE, which it does
/// after logging in as the read-only user. No progress yet reads as waiting:
/// the run may not have reported its first step.
fn cluster_set_up(progress: Option<(String, Option<String>, Option<String>)>) -> SetUp {
    let Some((phase, member, error)) = progress else {
        return SetUp::Waiting(None);
    };
    match phase.as_str() {
        "DONE" => SetUp::Done,
        "FAILED" => {
            SetUp::Failed(error.unwrap_or_else(|| "the cluster's restart failed".to_string()))
        }
        _ => SetUp::Waiting(member),
    }
}

/// The newest deployment of the database, and how it stands.
async fn latest_deployment(database: &Database<'_>) -> Result<Option<(String, DeploymentStatus)>> {
    let response = post_graphql::<queries::Deployments, _>(
        database.client,
        database.configs.get_backboard(),
        queries::deployments::Variables {
            input: queries::deployments::DeploymentListInput {
                service_id: Some(database.service_id.to_string()),
                environment_id: Some(database.environment_id.to_string()),
                project_id: Some(database.project_id.to_string()),
                status: None,
                include_deleted: None,
            },
            first: Some(1),
        },
    )
    .await?;
    Ok(response
        .deployments
        .edges
        .into_iter()
        .next()
        .map(|edge| (edge.node.id, edge.node.status)))
}

/// Phase, member being restarted and error of the run that adds the
/// credential to a cluster.
async fn rotation_progress(
    database: &Database<'_>,
) -> Result<Option<(String, Option<String>, Option<String>)>> {
    let response = post_graphql::<queries::DatabasePasswordRotationProgress, _>(
        database.client,
        database.configs.get_backboard(),
        queries::database_password_rotation_progress::Variables {
            environment_id: database.environment_id.to_string(),
            service_id: database.service_id.to_string(),
            read_only: Some(true),
        },
    )
    .await?;
    Ok(response
        .database_password_rotation_progress
        .map(|progress| (progress.phase, progress.member_service_name, progress.error)))
}

async fn fetch_read_only_credential(ctx: &ServiceContext) -> Result<Option<ReadOnlyCredential>> {
    let variables = get_service_variables(
        &ctx.client,
        &ctx.configs,
        ctx.project_id.clone(),
        ctx.environment_id.clone(),
        ctx.service_id.clone(),
    )
    .await?;

    Ok(ReadOnlyCredential::from_variables(&variables))
}

fn print_credential(credential: &ReadOnlyCredential, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(credential)?);
    } else {
        for line in credential.kv_lines() {
            println!("{line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn args(argv: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(["credentials"].iter().chain(argv))
    }

    #[test]
    fn read_only_works_alone_and_with_the_reset_flags() {
        let show = args(&["--read-only"]).unwrap();
        assert!(show.read_only && !show.reset && !show.yes);

        let reset = args(&["--read-only", "--reset", "--yes", "--2fa-code", "123456"]).unwrap();
        assert!(reset.read_only && reset.reset && reset.yes);
        assert_eq!(reset.two_factor_code.as_deref(), Some("123456"));

        // Showing it may have to add it first, which is what these answer.
        let add = args(&["--read-only", "--yes", "--2fa-code", "123456"]).unwrap();
        assert!(add.read_only && !add.reset && add.yes);
        assert_eq!(add.two_factor_code.as_deref(), Some("123456"));

        assert!(args(&["--yes"]).is_err());
        assert!(args(&["--2fa-code", "123456"]).is_err());
    }

    #[test]
    fn nobody_to_ask_is_told_how_to_say_yes() {
        assert!(NO_READ_ONLY_CREDENTIAL.contains("--yes"));
        assert!(NO_READ_ONLY_CREDENTIAL.contains("restarts the database"));
        assert!(ADD_PROMPT.contains("restarts once"));
        assert!(ADD_PROMPT.contains("own credentials stay"));
    }

    #[test]
    fn a_standalone_database_is_back_once_its_new_deployment_runs() {
        let latest = |id: &str, status| Some((id.to_string(), status));

        // The deployment that ran when the credential was asked for.
        assert_eq!(
            standalone_set_up(Some("old"), latest("old", DeploymentStatus::SUCCESS)),
            SetUp::Waiting(None)
        );
        assert_eq!(standalone_set_up(Some("old"), None), SetUp::Waiting(None));
        for status in [
            DeploymentStatus::INITIALIZING,
            DeploymentStatus::BUILDING,
            DeploymentStatus::DEPLOYING,
            DeploymentStatus::QUEUED,
            DeploymentStatus::WAITING,
        ] {
            assert_eq!(
                standalone_set_up(Some("old"), latest("new", status)),
                SetUp::Waiting(None)
            );
        }
        assert_eq!(
            standalone_set_up(Some("old"), latest("new", DeploymentStatus::SUCCESS)),
            SetUp::Done
        );
        // A database that had no deployment to tell the new one from.
        assert_eq!(
            standalone_set_up(None, latest("new", DeploymentStatus::SUCCESS)),
            SetUp::Done
        );
        for status in [DeploymentStatus::FAILED, DeploymentStatus::CRASHED] {
            assert!(matches!(
                standalone_set_up(Some("old"), latest("new", status)),
                SetUp::Failed(_)
            ));
        }
    }

    #[test]
    fn a_cluster_is_back_once_its_run_reports_done() {
        let progress = |phase: &str, member: Option<&str>, error: Option<&str>| {
            Some((
                phase.to_string(),
                member.map(str::to_string),
                error.map(str::to_string),
            ))
        };

        // Right after the API answered the run may have nothing to report.
        assert_eq!(cluster_set_up(None), SetUp::Waiting(None));
        assert_eq!(
            cluster_set_up(progress("PREFLIGHT", None, None)),
            SetUp::Waiting(None)
        );
        let rolling = cluster_set_up(progress("ROLL", Some("Postgres-2"), None));
        assert_eq!(rolling, SetUp::Waiting(Some("Postgres-2".to_string())));
        assert!(rolling.label(true).contains("Postgres-2"));
        assert_eq!(cluster_set_up(progress("DONE", None, None)), SetUp::Done);
        assert_eq!(
            cluster_set_up(progress(
                "FAILED",
                None,
                Some("Postgres-3 did not come back")
            )),
            SetUp::Failed("Postgres-3 did not come back".to_string())
        );
    }

    #[test]
    fn a_database_without_the_password_variable_has_no_credential() {
        assert_eq!(ReadOnlyCredential::from_variables(&variables(&[])), None);
        // The own credentials, and a user name set ahead of the credential.
        assert_eq!(
            ReadOnlyCredential::from_variables(&variables(&[
                (
                    "DATABASE_URL",
                    "postgresql://postgres:own@db.railway.internal:5432/railway"
                ),
                (READ_ONLY_VARIABLES.user, "reporting"),
                (READ_ONLY_VARIABLES.password, ""),
            ])),
            None
        );
    }

    #[test]
    fn the_credential_is_read_from_the_read_only_variables() {
        let credential = ReadOnlyCredential::from_variables(&variables(&[
            (
                "DATABASE_URL",
                "postgresql://postgres:own@db.railway.internal:5432/railway",
            ),
            (READ_ONLY_VARIABLES.user, "reporting"),
            (READ_ONLY_VARIABLES.password, "s3cr3t"),
            (
                READ_ONLY_VARIABLES.database_url,
                "postgresql://reporting:s3cr3t@db.railway.internal:5432/railway",
            ),
            (
                READ_ONLY_VARIABLES.database_public_url,
                "postgresql://reporting:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
            ),
        ]))
        .unwrap();

        assert_eq!(
            credential.kv_lines(),
            [
                "READONLY_POSTGRES_USER=reporting",
                "READONLY_POSTGRES_PASSWORD=s3cr3t",
                "READONLY_DATABASE_URL=postgresql://reporting:s3cr3t@db.railway.internal:5432/railway",
                "READONLY_DATABASE_PUBLIC_URL=postgresql://reporting:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
            ]
        );
        assert_eq!(
            serde_json::to_value(&credential).unwrap(),
            serde_json::json!({
                "user": "reporting",
                "password": "s3cr3t",
                "databaseUrl": "postgresql://reporting:s3cr3t@db.railway.internal:5432/railway",
                "databasePublicUrl": "postgresql://reporting:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
            })
        );
    }

    #[test]
    fn a_private_database_has_no_public_url_and_the_user_has_a_default() {
        let credential = ReadOnlyCredential::from_variables(&variables(&[
            (READ_ONLY_VARIABLES.password, "s3cr3t"),
            (
                READ_ONLY_VARIABLES.database_url,
                "postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ),
        ]))
        .unwrap();

        assert_eq!(
            credential.kv_lines(),
            [
                "READONLY_POSTGRES_USER=railway_readonly",
                "READONLY_POSTGRES_PASSWORD=s3cr3t",
                "READONLY_DATABASE_URL=postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ]
        );
        assert_eq!(
            serde_json::to_value(&credential).unwrap()["databasePublicUrl"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn a_credential_under_the_earlier_variable_names_is_still_read() {
        let earlier = [
            (EARLIER_READ_ONLY_VARIABLES.user, "reporting"),
            (EARLIER_READ_ONLY_VARIABLES.password, "earlier"),
            (
                EARLIER_READ_ONLY_VARIABLES.database_url,
                "postgresql://reporting:earlier@db.railway.internal:5432/railway",
            ),
        ];
        let credential = ReadOnlyCredential::from_variables(&variables(&earlier)).unwrap();
        assert_eq!(
            credential.kv_lines(),
            [
                "READ_ONLY_USER=reporting",
                "READ_ONLY_PASSWORD=earlier",
                "READ_ONLY_DATABASE_URL=postgresql://reporting:earlier@db.railway.internal:5432/railway",
            ]
        );

        // Both sets on one database: the current names are the credential.
        let mut both = earlier.to_vec();
        both.extend([
            (READ_ONLY_VARIABLES.password, "s3cr3t"),
            (
                READ_ONLY_VARIABLES.database_url,
                "postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ),
        ]);
        assert_eq!(
            ReadOnlyCredential::from_variables(&variables(&both))
                .unwrap()
                .kv_lines(),
            [
                "READONLY_POSTGRES_USER=railway_readonly",
                "READONLY_POSTGRES_PASSWORD=s3cr3t",
                "READONLY_DATABASE_URL=postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ]
        );
    }

    #[test]
    fn every_reset_says_the_database_restarts_and_its_own_credentials_stay() {
        for reset in [CredentialReset::Create, CredentialReset::Regenerate] {
            assert!(reset.prompt().contains("restart the database"));
            assert!(
                reset
                    .prompt()
                    .contains("database's own credentials stay as they are")
            );
            for rolling in [false, true] {
                let lines = reset.done_lines("Postgres", rolling);
                assert!(lines[0].starts_with("Read-only credential "));
                assert!(lines[0].ends_with(" for Postgres"));
                assert!(lines[1].contains("restarting"));
                assert_eq!(lines[1].contains("one at a time"), rolling);
            }
        }
    }

    #[test]
    fn adding_the_credential_promises_no_invalidation() {
        let regenerate = CredentialReset::Regenerate;
        assert!(regenerate.prompt().contains("invalidate"));
        assert!(regenerate.prompt().contains("redeploy the services"));
        assert!(regenerate.done_lines("Postgres", false)[1].contains("redeploying"));
        assert!(regenerate.done_lines("Postgres", true)[1].contains("redeploy then"));

        let create = CredentialReset::Create;
        let text = format!(
            "{} {}",
            create.prompt(),
            create.done_lines("Postgres", false).join(" ")
        );
        assert!(!text.contains("invalidate"));
        assert!(!text.contains("redeploy"));
        assert!(text.contains("Read-only credential created for Postgres"));
    }
}
