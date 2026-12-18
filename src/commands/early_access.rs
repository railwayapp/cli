use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

const MEMBERSHIP: &str = "PRIORITY_BOARDING";

// me.featureFlags only returns enabled flags, including internal ones. Keep
// this public subset in sync with Railway's account Early Access settings.
const FEATURES: &[&str] = &[
    "CONNECTOR_TUNNELS",
    "MAGIC_CONFIG",
    "RAILQL",
    "RAILWAY_AGENT_DASHBOARD",
    "TRACING",
];

/// Manage Early Access for your personal Railway account
#[derive(Parser)]
pub struct Args {
    #[command(subcommand)]
    action: Option<Action>,
    /// Output in JSON format
    #[arg(long, global = true)]
    json: bool,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Show membership and current feature access (default)
    List,
    /// Join Early Access and receive automatic features
    Join,
    /// Leave Early Access, keeping independent feature grants
    Leave,
    /// Enable an account feature, e.g. RAILQL
    Enable { feature: String },
    /// Disable an account feature, e.g. RAILQL
    Disable { feature: String },
}

#[derive(Deserialize)]
struct Account {
    me: User,
}

#[derive(Deserialize)]
struct User {
    #[serde(rename = "featureFlags")]
    flags: Vec<String>,
}

#[derive(Deserialize)]
struct Toggle {
    success: bool,
}

#[derive(Serialize)]
struct Feature {
    flag: &'static str,
    enabled: bool,
}

pub async fn command(args: Args) -> Result<()> {
    let change = match args.action.unwrap_or(Action::List) {
        Action::List => None,
        Action::Join => Some((MEMBERSHIP, true)),
        Action::Leave => Some((MEMBERSHIP, false)),
        Action::Enable { feature } => Some((public_feature(&feature)?, true)),
        Action::Disable { feature } => Some((public_feature(&feature)?, false)),
    };
    let mut configs = Configs::new()?;
    ensure_valid_user_token(&mut configs).await?;
    let client = GQLClient::new_user_authorized(&configs)?;
    let url = configs.get_backboard();
    if let Some((flag, enabled)) = change {
        let mutation = if enabled {
            "mutation EarlyAccessEnable($input: FeatureFlagToggleInput!) { success: featureFlagAdd(input: $input) }"
        } else {
            "mutation EarlyAccessDisable($input: FeatureFlagToggleInput!) { success: featureFlagRemove(input: $input) }"
        };
        let result: Toggle =
            post_graphql_raw(&client, &url, mutation, json!({"input": {"flag": flag}})).await?;
        if !result.success {
            bail!("Railway declined the Early Access change for {flag}");
        }
    }

    // Membership, individual preferences and rollouts all affect the result.
    let account: Account = post_graphql_raw(
        &client,
        &url,
        "query EarlyAccess { me { featureFlags } }",
        json!({}),
    )
    .await?;
    let enabled = |flag: &str| account.me.flags.iter().any(|value| value == flag);
    let enrolled = enabled(MEMBERSHIP);
    let features: Vec<_> = FEATURES
        .iter()
        .map(|&flag| Feature {
            flag,
            enabled: enabled(flag),
        })
        .collect();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"enrolled": enrolled, "features": features}))?
        );
    } else {
        println!(
            "Early Access: {}",
            if enrolled { "joined" } else { "not joined" }
        );
        for feature in features {
            println!(
                "  {:<25} {}",
                feature.flag,
                if feature.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            );
        }
    }
    Ok(())
}

fn public_feature(name: &str) -> Result<&'static str> {
    FEATURES.iter().copied().find(|flag| flag.eq_ignore_ascii_case(name))
        .with_context(|| format!("Unknown Early Access feature '{name}'. Run `railway early-access list` for available features."))
}
