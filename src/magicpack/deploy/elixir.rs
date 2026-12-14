//! Elixir deploy profile (railpack Elixir provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    /// mix.exs `app: :name` — the release binary name.
    pub app_name: Option<String>,
    /// mix.exs mentions of the corresponding mix tasks.
    pub has_assets_setup: bool,
    pub has_assets_deploy: bool,
    pub has_ecto_deploy: bool,
    /// Requested elixir version (mix.exs `elixir: "~> X.Y"` < .elixir-version
    /// < app mise config).
    pub elixir_version: Option<String>,
    /// Explicit erlang request (.erlang-version or app mise config).
    pub erlang_version: Option<String>,
}

pub fn profile(facts: &Facts) -> DeployProfile {
    let elixir = facts
        .elixir_version
        .clone()
        .unwrap_or_else(|| versions::ELIXIR.to_string());

    // Erlang: explicit pin > the -otp-NN suffix of the elixir request > the
    // elixir→OTP compatibility table.
    let erlang = facts.erlang_version.clone().unwrap_or_else(|| {
        elixir
            .split_once("-otp-")
            .and_then(|(_, otp)| versions::extract_semver(otp))
            .unwrap_or_else(|| compatible_erlang(&elixir).to_string())
    });

    let mut tools = BTreeMap::new();
    tools.insert("elixir".to_string(), elixir);
    tools.insert("erlang".to_string(), erlang);

    let mut install = vec![
        "mkdir -p config deps _build".to_string(),
        "mix local.hex --force".to_string(),
        "mix local.rebar --force".to_string(),
        "mix deps.get --only prod".to_string(),
        "mix deps.compile".to_string(),
    ];
    if facts.has_assets_setup {
        install.push("mix assets.setup".to_string());
    }

    let mut build = vec!["mix compile".to_string()];
    if facts.has_assets_deploy {
        build.push("mix assets.deploy".to_string());
    }
    if facts.has_ecto_deploy {
        build.push("mix ecto.deploy".to_string());
    }
    build.push("mix release".to_string());

    let start = facts
        .app_name
        .as_ref()
        .map(|bin| format!("/app/_build/prod/rel/{bin}/bin/{bin} start"));

    DeployProfile {
        spa: false,
        paths: Vec::new(),
        vm_env: BTreeMap::new(),
        install,
        build,
        start,
        tools,
        corepack: false,
        apt_packages: Vec::new(),
        variables: BTreeMap::from(
            [
                ("LANG", "en_US.UTF-8"),
                ("LANGUAGE", "en_US:en"),
                ("LC_ALL", "en_US.UTF-8"),
                ("ELIXIR_ERL_OPTIONS", "+fnu"),
                ("MIX_ENV", "prod"),
                ("MIX_HOME", "/root/.mix"),
                ("MIX_ARCHIVES", "/root/.mix/archives"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        ),
    }
}

/// Elixir major.minor → compatible OTP major (railpack's table).
fn compatible_erlang(elixir_version: &str) -> &'static str {
    let major_minor = versions::extract_semver(elixir_version)
        .map(|v| {
            let mut parts = v.split('.');
            format!(
                "{}.{}",
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default()
            )
        })
        .unwrap_or_default();
    match major_minor.as_str() {
        "1.0" | "1.1" => "18",
        "1.2" | "1.3" => "19",
        "1.4" | "1.5" => "20",
        "1.6" => "21",
        "1.7" | "1.8" | "1.9" => "22",
        "1.10" => "23",
        "1.11" | "1.12" => "24",
        "1.13" => "25",
        "1.14" | "1.15" | "1.16" => "26",
        "1.17" | "1.18" => "27",
        "1.19" => "28",
        _ => versions::ERLANG,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecto_app_compat_erlang() {
        let p = profile(&Facts {
            app_name: Some("friends".into()),
            has_assets_setup: false,
            has_assets_deploy: false,
            has_ecto_deploy: false,
            elixir_version: Some("1.13".into()),
            erlang_version: None,
        });
        assert_eq!(p.tools["elixir"], "1.13");
        assert_eq!(p.tools["erlang"], "25");
        assert_eq!(
            p.start.as_deref(),
            Some("/app/_build/prod/rel/friends/bin/friends start")
        );
        assert_eq!(p.build, vec!["mix compile", "mix release"]);
        assert_eq!(p.variables["MIX_ENV"], "prod");
    }

    #[test]
    fn phoenix_assets_tasks() {
        let p = profile(&Facts {
            app_name: Some("hello".into()),
            has_assets_setup: true,
            has_assets_deploy: true,
            has_ecto_deploy: false,
            elixir_version: Some("1.16".into()),
            erlang_version: Some("27.3".into()),
        });
        assert_eq!(*p.install.last().unwrap(), "mix assets.setup");
        assert_eq!(
            p.build,
            vec!["mix compile", "mix assets.deploy", "mix release"]
        );
        assert_eq!(p.tools["erlang"], "27.3");
    }

    #[test]
    fn otp_suffix_beats_compat_table() {
        let p = profile(&Facts {
            app_name: None,
            has_assets_setup: false,
            has_assets_deploy: false,
            has_ecto_deploy: false,
            elixir_version: Some("1.20.1-otp-29".into()),
            erlang_version: None,
        });
        assert_eq!(p.tools["erlang"], "29");
    }
}
