//! Ruby deploy profile (railpack ruby provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    /// `bundler:<version>` from Gemfile.lock BUNDLED WITH, else bare "bundler".
    pub bundler: String,
    /// Gemfile/Gemfile.lock mention "bootsnap".
    pub bootsnap: bool,
    /// config/application.rb contains Rails::Application.
    pub rails: bool,
    /// rails + an asset pipeline gem (sprockets/propshaft).
    pub asset_pipeline: bool,
    /// Root `rails` binstub vs bin/rails.
    pub has_root_rails_file: bool,
    pub has_config_environment_and_script: bool,
    pub has_config_ru: bool,
    pub has_rakefile: bool,
    /// Gemfile mentions execjs but no node app is present — ruby installs
    /// the node runtime itself.
    pub execjs_without_node: bool,
    /// Extra gem-driven apt packages (pg, mysql, magick, vips,
    /// charlock_holmes), already railpack-named.
    pub gem_apt_packages: Vec<String>,
    /// Requested ruby version (Gemfile.lock RUBY VERSION < app mise config,
    /// incl. .ruby-version idiomatic).
    pub requested_version: Option<String>,
}

pub fn profile(facts: &Facts) -> DeployProfile {
    let ruby_version = facts
        .requested_version
        .clone()
        .unwrap_or_else(|| versions::RUBY.to_string());

    let mut tools = BTreeMap::new();
    tools.insert("ruby".to_string(), ruby_version.clone());
    if facts.execjs_without_node {
        tools.insert("node".to_string(), versions::NODE.to_string());
    }

    let mut install = vec![
        format!("gem install -N {}", facts.bundler),
        "bundle install".to_string(),
    ];
    if facts.bootsnap {
        install.push("bundle exec bootsnap precompile --gemfile".to_string());
    }

    let mut build = Vec::new();
    if facts.rails && facts.asset_pipeline {
        build.push("bundle exec rake assets:precompile".to_string());
    }
    if facts.rails && facts.bootsnap {
        build.push("bundle exec bootsnap precompile app/ lib/".to_string());
    }

    let start = if facts.rails {
        if facts.has_root_rails_file {
            Some("bundle exec rails server -b 0.0.0.0 -p ${PORT:-3000}".to_string())
        } else {
            Some(
                "bundle exec bin/rails server -b 0.0.0.0 -p ${PORT:-3000} -e $RAILS_ENV"
                    .to_string(),
            )
        }
    } else if facts.has_config_environment_and_script {
        Some("bundle exec ruby script/server -p ${PORT:-3000}".to_string())
    } else if facts.has_config_ru {
        Some("bundle exec rackup config.ru -p ${PORT:-3000}".to_string())
    } else if facts.has_rakefile {
        Some("bundle exec rake".to_string())
    } else {
        None
    };

    let mut apt = vec!["libyaml-dev".to_string(), "libjemalloc-dev".to_string()];
    apt.extend(facts.gem_apt_packages.iter().cloned());
    // YJIT in ruby >= 3.2 needs a rust toolchain to install.
    if yjit_needs_rust(&ruby_version) {
        apt.push("rustc".to_string());
        apt.push("cargo".to_string());
    }
    if facts.execjs_without_node {
        apt.push("libatomic1".to_string());
    }
    apt.sort();
    apt.dedup();

    DeployProfile {
        spa: false,
        paths: vec!["/usr/local/bundle".to_string()],
        vm_env: BTreeMap::new(),
        install,
        build,
        start,
        tools,
        corepack: false,
        apt_packages: apt,
        variables: BTreeMap::from(
            [
                ("BUNDLE_GEMFILE", "/app/Gemfile"),
                ("GEM_PATH", "/usr/local/bundle"),
                ("GEM_HOME", "/usr/local/bundle"),
                ("MALLOC_ARENA_MAX", "2"),
                ("LD_PRELOAD", "/usr/lib/x86_64-linux-gnu/libjemalloc.so"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        ),
    }
}

/// major >= 3 && minor > 1, on the first semver found in the version string.
fn yjit_needs_rust(version: &str) -> bool {
    let Some(sem) = versions::extract_semver(version) else {
        return false;
    };
    let mut parts = sem.split('.');
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    major >= 3 && minor > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Facts {
        Facts {
            bundler: "bundler:2.3.7".into(),
            bootsnap: false,
            rails: false,
            asset_pipeline: false,
            has_root_rails_file: false,
            has_config_environment_and_script: false,
            has_config_ru: false,
            has_rakefile: false,
            execjs_without_node: false,
            gem_apt_packages: Vec::new(),
            requested_version: Some("3.1.2".into()),
        }
    }

    #[test]
    fn plain_app_no_start() {
        let p = profile(&base());
        assert_eq!(
            p.install,
            vec!["gem install -N bundler:2.3.7", "bundle install"]
        );
        assert_eq!(p.start, None);
        assert_eq!(p.apt_packages, vec!["libjemalloc-dev", "libyaml-dev"]);
        assert_eq!(p.variables["MALLOC_ARENA_MAX"], "2");
    }

    #[test]
    fn rails_with_bootsnap_and_assets() {
        let p = profile(&Facts {
            bootsnap: true,
            rails: true,
            asset_pipeline: true,
            requested_version: Some("3.2.1".into()),
            ..base()
        });
        assert_eq!(
            p.install,
            vec![
                "gem install -N bundler:2.3.7",
                "bundle install",
                "bundle exec bootsnap precompile --gemfile"
            ]
        );
        assert_eq!(
            p.build,
            vec![
                "bundle exec rake assets:precompile",
                "bundle exec bootsnap precompile app/ lib/"
            ]
        );
        assert_eq!(
            p.start.as_deref(),
            Some("bundle exec bin/rails server -b 0.0.0.0 -p ${PORT:-3000} -e $RAILS_ENV")
        );
        // 3.2.1 → YJIT rust toolchain
        assert!(p.apt_packages.contains(&"rustc".to_string()));
        assert!(p.apt_packages.contains(&"cargo".to_string()));
    }

    #[test]
    fn execjs_pulls_node() {
        let p = profile(&Facts {
            execjs_without_node: true,
            ..base()
        });
        assert_eq!(p.tools["node"], versions::NODE);
        assert!(p.apt_packages.contains(&"libatomic1".to_string()));
    }
}
