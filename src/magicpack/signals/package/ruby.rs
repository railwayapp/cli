// Static Regex patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, detect_system_deps, dir_string, extract_ruby_constraint,
    extract_semver_version, install_command, parse_mise_toml, parse_tool_versions, read_text,
    strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, Healthcheck, Language, LanguageConfig, PackageManagerInfo, RubyConfig,
    RuntimeInfo,
};

/// Matches `gem 'name'` or `gem "name"`.
static GEM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"gem[ \t]+['"]([^'"]+)['"]"#).unwrap());

/// Matches `ruby '3.3.0'` or `ruby "3.3.0"` in Gemfile.
static RUBY_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"ruby[ \t]+['"]([^'"]+)['"]"#).unwrap());

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.gemfile {
        return None;
    }

    let gemfile = read_text(fs, &dir.join("Gemfile"))?;

    // -- Dependencies --
    let deps = collect_gem_names(&gemfile);
    let dep_refs: Vec<&str> = deps.iter().map(|s| s.as_str()).collect();

    // -- Runtime version --
    let (version, source) = detect_ruby_version(dir, files, &gemfile, fs);

    let runtime = RuntimeInfo {
        name: "ruby".into(),
        version: version.clone(),
        source,
    };

    // -- Package manager --
    let bundler_version = if files.gemfile_lock {
        read_text(fs, &dir.join("Gemfile.lock"))
            .and_then(|content| parse_gemfile_lock_bundler_version(&content))
    } else {
        None
    };

    let package_manager = PackageManagerInfo {
        name: "bundler".into(),
        version: bundler_version,
    };

    // -- Framework --
    let framework_patterns: &[(&str, &str)] = &[
        ("rails", "rails"),
        ("sinatra", "sinatra"),
        ("hanami", "hanami"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns).map(String::from);

    // -- App server --
    let app_server = detect_app_server(&dep_refs);

    // -- Language config --
    let asset_pipeline = detect_asset_pipeline(&dep_refs);

    // -- Commands --
    let install = install_command("bundler");
    let (start, build) = infer_ruby_commands(
        framework.as_deref(),
        files.config_ru,
        files.rakefile,
        asset_pipeline.as_deref(),
    );

    let dev = infer_ruby_dev_command(framework.as_deref(), files.config_ru);

    let commands = Commands {
        install,
        build,
        start,
        dev,
    };

    // -- System deps --
    let sys_patterns: &[(&str, &[&str])] = &[
        ("pg", &["libpq-dev"]),
        ("mysql2", &["libmysqlclient-dev"]),
        ("sqlite3", &["libsqlite3-dev"]),
        ("nokogiri", &["libxml2-dev", "libxslt-dev"]),
        ("rmagick", &["libmagickwand-dev"]),
        ("magick", &["libmagickwand-dev"]),
        ("libvips", &["libvips-dev"]),
        ("mini_racer", &["libv8-dev"]),
        ("grpc", &["build-essential"]),
        ("ffi", &["libffi-dev"]),
        (
            "charlock_holmes",
            &["libicu-dev", "libxml2-dev", "libxslt-dev"],
        ),
    ];
    let mut system_deps = detect_system_deps(&dep_refs, sys_patterns);

    // Every Ruby app needs libyaml and jemalloc
    for dep in &["libyaml-dev", "libjemalloc2"] {
        if !system_deps.contains(&dep.to_string()) {
            system_deps.push(dep.to_string());
        }
    }

    // YJIT in Ruby 3.2+ needs rustc + cargo at build time
    if needs_yjit_deps(version.as_deref()) {
        for dep in &["rustc", "cargo"] {
            if !system_deps.contains(&dep.to_string()) {
                system_deps.push(dep.to_string());
            }
        }
    }

    let needs_node = dep_refs.iter().any(|d| {
        *d == "webpacker" || *d == "jsbundling-rails" || *d == "cssbundling-rails" || *d == "execjs"
    });

    let has_bootsnap = dep_refs.contains(&"bootsnap");
    let has_sidekiq = dep_refs.contains(&"sidekiq");
    let has_good_job = dep_refs.contains(&"good_job");

    let language_config = LanguageConfig::Ruby(RubyConfig {
        asset_pipeline,
        needs_node,
        has_bootsnap,
        app_server,
        has_sidekiq,
        has_good_job,
    });

    // -- Health check --
    // Rails 7.1+ ships GET /up. okcomputer and health_check gems auto-register
    // their routes on inclusion — no source-file scanning needed.
    let healthcheck = match framework.as_deref() {
        Some("rails") => Some(Healthcheck::Path("/up".into())),
        _ => {
            if dep_refs.contains(&"okcomputer") {
                Some(Healthcheck::Path("/okcomputer".into()))
            } else if dep_refs.contains(&"health_check") {
                Some(Healthcheck::Path("/health_check".into()))
            } else {
                None
            }
        }
    };

    let deploy = deploy_profile(dir, files, fs);

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Ruby),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck,
        env: Vec::new(),
        system_deps,
    })
}

/// Railpack-parity deploy facts. Railpack's gem detection is a plain
/// substring scan over Gemfile + Gemfile.lock (not parsed gem entries), its
/// rails check reads config/application.rb, and the effective ruby version
/// source is Gemfile.lock's RUBY VERSION (its Gemfile regex is inert) — app
/// mise config (incl. .ruby-version) wins last.
fn deploy_profile(
    dir: &Path,
    files: &DirFiles,
    fs: &dyn FileSystem,
) -> crate::magicpack::types::DeployProfile {
    let gemfile_text = read_text(fs, &dir.join("Gemfile")).unwrap_or_default();
    let lock_text = read_text(fs, &dir.join("Gemfile.lock")).unwrap_or_default();
    let uses = |dep: &str| gemfile_text.contains(dep) || lock_text.contains(dep);

    let bundler = lock_text
        .lines()
        .skip_while(|l| !l.contains("BUNDLED WITH"))
        .nth(1)
        .map(|l| format!("bundler:{}", l.trim()))
        .unwrap_or_else(|| "bundler".to_string());

    let rails = read_text(fs, &dir.join("config/application.rb"))
        .is_some_and(|c| c.contains("Rails::Application"));

    let requested_version =
        deploy::versions::app_mise_version(dir, fs, &["ruby"], &[".ruby-version"])
            .or_else(|| gemfile_lock_ruby_version(&lock_text));

    let node_app_present = fs.read_file(&dir.join("package.json")).is_ok();

    let mut gem_apt = Vec::new();
    if uses("pg") {
        gem_apt.push("libpq-dev".to_string());
    }
    if uses("mysql") {
        gem_apt.push("default-libmysqlclient-dev".to_string());
    }
    if uses("magick") {
        gem_apt.push("libmagickwand-dev".to_string());
    }
    if uses("vips") {
        gem_apt.push("libvips-dev".to_string());
    }
    if uses("charlock_holmes") {
        gem_apt.extend(
            ["libicu-dev", "libxml2-dev", "libxslt-dev"]
                .iter()
                .map(|s| s.to_string()),
        );
    }

    deploy::ruby::profile(&deploy::ruby::Facts {
        bundler,
        bootsnap: uses("bootsnap"),
        rails,
        asset_pipeline: uses("sprockets") || uses("propshaft"),
        has_root_rails_file: fs.read_file(&dir.join("rails")).is_ok(),
        has_config_environment_and_script: fs.read_file(&dir.join("config/environment.rb")).is_ok()
            && fs.read_dir(&dir.join("script")).is_ok(),
        has_config_ru: files.config_ru,
        has_rakefile: files.rakefile,
        execjs_without_node: uses("execjs") && !node_app_present,
        gem_apt_packages: gem_apt,
        requested_version,
    })
}

/// `RUBY VERSION\n   ruby 3.1.2p20` → "3.1.2".
fn gemfile_lock_ruby_version(lock: &str) -> Option<String> {
    lock.lines()
        .skip_while(|l| !l.contains("RUBY VERSION"))
        .nth(1)
        .and_then(|l| {
            let l = l.trim().strip_prefix("ruby ")?;
            deploy::versions::extract_semver(l)
        })
}

/// Detect Ruby version from .ruby-version, Gemfile, .tool-versions, or .mise.toml.
fn detect_ruby_version(
    dir: &Path,
    files: &DirFiles,
    gemfile: &str,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .ruby-version
    if files.ruby_version {
        if let Some(raw) = read_text(fs, &dir.join(".ruby-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".ruby-version".into()));
            }
        }
    }

    // 1.5. Gemfile.lock RUBY VERSION section
    if files.gemfile_lock {
        if let Some(content) = read_text(fs, &dir.join("Gemfile.lock")) {
            if let Some(v) = parse_gemfile_lock_ruby_version(&content) {
                return (Some(v), Some("Gemfile.lock".into()));
            }
        }
    }

    // 2. Gemfile `ruby '3.3.0'` or `ruby '~> 3.3.0'`
    for line in gemfile.lines() {
        let trimmed = line.trim();
        if let Some(caps) = RUBY_VERSION_RE.captures(trimmed) {
            if let Some(m) = caps.get(1) {
                if let Some(v) = extract_ruby_constraint(m.as_str()) {
                    return (Some(v), Some("Gemfile".into()));
                }
            }
        }
    }

    // 3. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "ruby") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 4. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "ruby") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Collect gem names from Gemfile.
fn collect_gem_names(gemfile: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in gemfile.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(caps) = GEM_RE.captures(line) {
            if let Some(m) = caps.get(1) {
                names.push(m.as_str().to_string());
            }
        }
    }
    names
}

/// Infer start and build commands from framework and asset pipeline.
fn infer_ruby_commands(
    framework: Option<&str>,
    has_config_ru: bool,
    has_rakefile: bool,
    asset_pipeline: Option<&str>,
) -> (Option<String>, Option<String>) {
    match framework {
        Some("rails") => {
            let start = "bundle exec bin/rails server -b 0.0.0.0 -p ${PORT:-3000} -e $RAILS_ENV"
                .to_string();
            // Only precompile assets if an asset pipeline gem is present
            let build = asset_pipeline.map(|_| "bundle exec rake assets:precompile".to_string());
            (Some(start), build)
        }
        Some("sinatra") => (Some("bundle exec ruby app.rb".into()), None),
        _ if has_config_ru => (
            Some("bundle exec rackup config.ru -p ${PORT:-3000}".into()),
            None,
        ),
        _ if has_rakefile => (Some("bundle exec rake".into()), None),
        _ => (None, None),
    }
}

/// Parse Ruby version from Gemfile.lock RUBY VERSION section.
fn parse_gemfile_lock_ruby_version(content: &str) -> Option<String> {
    let mut in_ruby_version = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "RUBY VERSION" {
            in_ruby_version = true;
            continue;
        }
        if in_ruby_version {
            // Line like: "ruby 3.3.0p0" or "ruby 3.3.0"
            if let Some(rest) = trimmed.strip_prefix("ruby ") {
                let version = rest
                    .split(|c: char| !c.is_ascii_digit() && c != '.')
                    .next()?;
                if !version.is_empty() {
                    return Some(version.to_string());
                }
            }
            if trimmed.is_empty() {
                in_ruby_version = false;
            }
        }
    }
    None
}

/// Parse bundler version from Gemfile.lock BUNDLED WITH section.
fn parse_gemfile_lock_bundler_version(content: &str) -> Option<String> {
    let mut in_bundled = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "BUNDLED WITH" {
            in_bundled = true;
            continue;
        }
        if in_bundled {
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Infer a dev command for Ruby projects.
fn infer_ruby_dev_command(framework: Option<&str>, has_config_ru: bool) -> Option<String> {
    match framework {
        Some("rails") => Some("bundle exec bin/rails server".into()),
        Some("sinatra") => Some("bundle exec ruby app.rb".into()),
        Some("hanami") => Some("bundle exec hanami server".into()),
        _ if has_config_ru => Some("bundle exec rackup config.ru".into()),
        _ => None,
    }
}

/// Detect asset pipeline from dependencies.
fn detect_asset_pipeline(deps: &[&str]) -> Option<String> {
    if deps.contains(&"propshaft") {
        return Some("propshaft".into());
    }
    if deps.contains(&"sprockets-rails") || deps.contains(&"sprockets") {
        return Some("sprockets".into());
    }
    None
}

/// Detect the app server gem.
fn detect_app_server(deps: &[&str]) -> Option<String> {
    let servers: &[(&str, &str)] = &[
        ("puma", "puma"),
        ("unicorn", "unicorn"),
        ("passenger", "passenger"),
        ("thin", "thin"),
        ("falcon", "falcon"),
    ];
    for (gem, name) in servers {
        if deps.contains(gem) {
            return Some(name.to_string());
        }
    }
    None
}

/// Ruby 3.2+ ships with YJIT which needs rustc+cargo to compile.
fn needs_yjit_deps(version: Option<&str>) -> bool {
    let Some(v) = version else { return false };
    let v = extract_semver_version(v).unwrap_or_else(|| v.to_string());
    let mut parts = v.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    major > 3 || (major == 3 && minor >= 2)
}
