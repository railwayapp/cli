//! `railway mysql` -- the managed MySQL features: high-availability
//! clustering (Group Replication behind a routing proxy), point-in-time
//! recovery (binlog archiving) and the read-only credential.
//!
//! Only the capability set lives here; every subcommand body is the shared
//! implementation in [`crate::commands::database`]. There is no pooling
//! subcommand because no MySQL pooler companion ships. MySQL's PITR rolls HA
//! clusters the same way Postgres's does -- enable/disable on a cluster root,
//! and progress/cancel/clear, drive backboard's rolling workflow -- which the
//! shared PITR tree reads from the engine's own declaration rather than from
//! anything stated here.

use crate::controllers::database_engines::MYSQL;

use super::database::{self, Action, HistoryArgs, Selectors};
use super::*;

/// Manage MySQL features: high availability, point-in-time recovery and credentials
#[derive(Parser)]
#[clap(
    after_help = "Examples:\n\n  railway mysql ha status --service mysql\n  railway mysql ha convert --service mysql --replicas 2\n  railway mysql ha switchover --service mysql --to MySQL-2\n  railway mysql pitr enable --service mysql\n  railway mysql pitr restore --service mysql --at 2026-07-20T12:00:00Z\n  railway mysql credentials --service mysql --read-only\n\nAutomation notes:\n  --service/--environment/--project/--json apply to every subcommand below `railway mysql`.\n  Actions that change config (enable/disable/convert/revert/scale) deploy by default. Pass --no-deploy to stage the change without deploying (it then applies on each affected service's next deploy).\n  Every MySQL data node votes when the cluster elects a primary, so the cluster needs an odd number of 3 or more. Pass an even --replicas.\n  Point-in-time recovery can be enabled on an HA cluster: enable/disable run a rollout, and progress/cancel/clear manage it."
)]
pub struct Args {
    #[clap(subcommand)]
    command: Commands,

    #[clap(flatten)]
    selectors: Selectors,
}

#[derive(Parser)]
enum Commands {
    /// Manage high-availability clustering
    Ha(database::ha::Args),

    /// Manage point-in-time recovery (continuous backups)
    Pitr(database::pitr::Args),

    /// Show the read-only credential, add it, or regenerate its password
    #[clap(
        after_help = "Examples:\n\n  railway mysql credentials --service mysql --read-only\n  railway mysql credentials --service mysql --read-only --yes --json\n  railway mysql credentials --service mysql --read-only --reset --yes\n  railway connect mysql --read-only\n\nAutomation notes:\n  Only the read-only credential is managed here for now, so --read-only is required. The database's own credentials are among its variables (`railway variable list`).\n  On a database without the credential this offers to add it and shows it. The user is created while the database runs: nothing restarts. Non-interactive runs must pass --yes.\n  --reset gives the credential a new password. The database keeps running, and the services that reference the credential are redeployed with it. Non-interactive runs must pass --yes.\n  The credential has no public URL: from outside the project, `railway connect mysql --read-only` opens a tunnel as the read-only user.\n  `railway mysql credentials` prints a password. Avoid sharing command output."
    )]
    Credentials(database::credentials::Args),

    /// Show the local audit trail of MySQL operations
    History(HistoryArgs),
}

pub async fn command(args: Args) -> Result<()> {
    let action = match args.command {
        Commands::Ha(sub) => Action::Ha(sub),
        Commands::Pitr(sub) => Action::Pitr(sub),
        Commands::Credentials(sub) => Action::Credentials(sub),
        Commands::History(sub) => Action::History(sub),
    };
    database::dispatch(&MYSQL, args.selectors, action).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_the_capabilities_mysql_actually_ships() {
        assert!(matches!(
            Args::parse_from(["mysql", "ha", "status"]).command,
            Commands::Ha(_)
        ));
        assert!(matches!(
            Args::parse_from(["mysql", "pitr", "status"]).command,
            Commands::Pitr(_)
        ));
        assert!(matches!(
            Args::parse_from(["mysql", "history"]).command,
            Commands::History(_)
        ));
        assert!(matches!(
            Args::parse_from(["mysql", "credentials", "--read-only"]).command,
            Commands::Credentials(_)
        ));
    }

    #[test]
    fn the_credentials_help_is_mysqls_own() {
        use clap::CommandFactory;

        let mut command = Args::command();
        let credentials = command
            .find_subcommand_mut("credentials")
            .expect("mysql has the credentials verb");
        let help = credentials.render_long_help().to_string();
        assert!(help.contains("railway mysql credentials --service mysql --read-only"));
        assert!(help.contains("nothing restarts"));
        // The shared verb's own notes are Postgres's: none of them here.
        assert!(!help.contains("railway postgres"));
        assert!(!help.contains("restarts the database"));
    }

    #[test]
    fn no_pooling_subcommand_is_offered() {
        // No MySQL pooler companion ships, so the subcommand must not exist
        // at all -- advertising it in --help and refusing at runtime would be
        // worse than not having it.
        assert!(Args::try_parse_from(["mysql", "pgbouncer", "status"]).is_err());
    }

    #[test]
    fn global_selectors_are_accepted_before_and_after_the_subcommand() {
        let args = Args::parse_from([
            "mysql",
            "--project",
            "project-id",
            "--environment",
            "production",
            "--service",
            "db",
            "--json",
            "ha",
            "status",
        ]);
        assert_eq!(args.selectors.project.as_deref(), Some("project-id"));
        assert_eq!(args.selectors.environment.as_deref(), Some("production"));
        assert_eq!(args.selectors.service.as_deref(), Some("db"));
        assert!(args.selectors.json);

        let args = Args::parse_from(["mysql", "pitr", "status", "--service", "db", "--json"]);
        assert_eq!(args.selectors.service.as_deref(), Some("db"));
        assert!(args.selectors.json);
    }
}
