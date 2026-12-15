//! The credentials verb: the logins a managed database hands out.
//!
//! Only the read-only credential is driven from here so far: an optional
//! second login that can read every table and change nothing. It lives in the
//! database service's own variables (the `READ_ONLY_` ones), so showing it is
//! a variable read. Adding it and regenerating its password are one API call,
//! and both restart the database.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use clap::Parser;
use is_terminal::IsTerminal;
use serde::Serialize;

use crate::{
    client::post_graphql,
    controllers::{
        database_engines::DatabaseEngine,
        project::{ServiceContext, resolve_service_context},
        variables::get_service_variables,
    },
    gql::mutations,
    util::two_factor::validate_two_factor_if_enabled,
};

use super::confirm_or_bail;

pub(crate) const READ_ONLY_USER: &str = "READ_ONLY_USER";
pub(crate) const READ_ONLY_PASSWORD: &str = "READ_ONLY_PASSWORD";
pub(crate) const READ_ONLY_DATABASE_URL: &str = "READ_ONLY_DATABASE_URL";
pub(crate) const READ_ONLY_DATABASE_PUBLIC_URL: &str = "READ_ONLY_DATABASE_PUBLIC_URL";

/// The name the database gives the user when `READ_ONLY_USER` is not set.
const READ_ONLY_DEFAULT_USER: &str = "railway_readonly";

pub(crate) const NO_READ_ONLY_CREDENTIAL: &str = "This database has no read-only credential. `railway postgres credentials --read-only --reset` adds it.";

/// Show the read-only credential, add it, or regenerate its password
#[derive(Parser)]
#[clap(
    after_help = "Examples:\n\n  railway postgres credentials --service postgres --read-only\n  railway postgres credentials --service postgres --read-only --json\n  railway postgres credentials --service postgres --read-only --reset --yes\n  railway connect postgres --read-only\n\nAutomation notes:\n  Only the read-only credential is managed here for now, so --read-only is required. The database's own credentials are among its variables (`railway variable list`).\n  --reset restarts the database (a high-availability cluster one member at a time, after the command returns). Non-interactive runs must pass --yes.\n  `railway postgres credentials` prints a password. Avoid sharing command output."
)]
pub struct Args {
    /// Use the read-only credential, which can read every table and change nothing. With --reset, add it or regenerate its password.
    #[clap(long)]
    read_only: bool,

    /// Add the credential, or regenerate its password. Restarts the database.
    #[clap(long)]
    reset: bool,

    /// Skip confirmation dialog when resetting the credential
    #[clap(short = 'y', long = "yes", requires = "reset")]
    yes: bool,

    /// 2FA code for verification when resetting the credential
    #[clap(long = "2fa-code", requires = "reset")]
    two_factor_code: Option<String>,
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
}

impl ReadOnlyCredential {
    /// None for a database without the credential: the password is the one
    /// variable it cannot exist without.
    pub(crate) fn from_variables(variables: &BTreeMap<String, String>) -> Option<Self> {
        let set = |name: &str| variables.get(name).filter(|value| !value.is_empty());

        Some(Self {
            password: set(READ_ONLY_PASSWORD)?.clone(),
            user: set(READ_ONLY_USER)
                .cloned()
                .unwrap_or_else(|| READ_ONLY_DEFAULT_USER.to_string()),
            database_url: set(READ_ONLY_DATABASE_URL).cloned(),
            database_public_url: set(READ_ONLY_DATABASE_PUBLIC_URL).cloned(),
        })
    }

    /// One `NAME=value` line per variable the credential has.
    fn kv_lines(&self) -> Vec<String> {
        [
            (READ_ONLY_USER, Some(&self.user)),
            (READ_ONLY_PASSWORD, Some(&self.password)),
            (READ_ONLY_DATABASE_URL, self.database_url.as_ref()),
            (
                READ_ONLY_DATABASE_PUBLIC_URL,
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

    if !args.reset {
        let Some(credential) = credential else {
            bail!(NO_READ_ONLY_CREDENTIAL);
        };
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

    validate_two_factor_if_enabled(
        &ctx.client,
        &ctx.configs,
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        args.two_factor_code,
    )
    .await?;

    // The API says why when it refuses (another engine, an old PostgreSQL),
    // so its sentence reaches the user as it is.
    let response = post_graphql::<mutations::DatabasePasswordReset, _>(
        &ctx.client,
        ctx.configs.get_backboard(),
        mutations::database_password_reset::Variables {
            input: mutations::database_password_reset::DatabasePasswordResetInput {
                database_type: engine.key.to_string(),
                environment_id: ctx.environment_id.clone(),
                service_id: ctx.service_id.clone(),
                read_only: Some(true),
            },
        },
    )
    .await?;
    let rolling = response
        .database_password_reset
        .rotation_in_progress
        .unwrap_or(false);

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

        assert!(args(&["--read-only", "--yes"]).is_err());
        assert!(args(&["--read-only", "--2fa-code", "123456"]).is_err());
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
                (READ_ONLY_USER, "reporting"),
                (READ_ONLY_PASSWORD, ""),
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
            (READ_ONLY_USER, "reporting"),
            (READ_ONLY_PASSWORD, "s3cr3t"),
            (
                READ_ONLY_DATABASE_URL,
                "postgresql://reporting:s3cr3t@db.railway.internal:5432/railway",
            ),
            (
                READ_ONLY_DATABASE_PUBLIC_URL,
                "postgresql://reporting:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
            ),
        ]))
        .unwrap();

        assert_eq!(
            credential.kv_lines(),
            [
                "READ_ONLY_USER=reporting",
                "READ_ONLY_PASSWORD=s3cr3t",
                "READ_ONLY_DATABASE_URL=postgresql://reporting:s3cr3t@db.railway.internal:5432/railway",
                "READ_ONLY_DATABASE_PUBLIC_URL=postgresql://reporting:s3cr3t@monorail.proxy.rlwy.net:55555/railway",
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
            (READ_ONLY_PASSWORD, "s3cr3t"),
            (
                READ_ONLY_DATABASE_URL,
                "postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ),
        ]))
        .unwrap();

        assert_eq!(
            credential.kv_lines(),
            [
                "READ_ONLY_USER=railway_readonly",
                "READ_ONLY_PASSWORD=s3cr3t",
                "READ_ONLY_DATABASE_URL=postgresql://railway_readonly:s3cr3t@db.railway.internal:5432/railway",
            ]
        );
        assert_eq!(
            serde_json::to_value(&credential).unwrap()["databasePublicUrl"],
            serde_json::Value::Null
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
