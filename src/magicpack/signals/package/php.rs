use std::path::Path;

use serde_json::Value;

use super::DirFiles;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, dir_string, extract_semver_version, parse_mise_toml, parse_tool_versions,
    read_text, strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, Healthcheck, Language, LanguageConfig, PackageManagerInfo, PhpConfig,
    RuntimeInfo,
};

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.composer_json && !files.index_php {
        return None;
    }

    let (_composer, require) = if files.composer_json {
        let raw = read_text(fs, &dir.join("composer.json"));
        let parsed: Option<Value> = raw.and_then(|r| serde_json::from_str(&r).ok());
        let req = parsed
            .as_ref()
            .and_then(|v| v.get("require"))
            .and_then(|v| v.as_object())
            .cloned();
        (parsed, req)
    } else {
        (None, None)
    };

    // -- Runtime version --
    let (version, source) = detect_php_version(dir, files, require.as_ref(), fs);

    let runtime = RuntimeInfo {
        name: "php".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: "composer".into(),
        version: None,
    };

    // -- Dependencies --
    let deps = collect_dep_names(require.as_ref());
    let dep_refs: Vec<&str> = deps.iter().map(|s| s.as_str()).collect();

    // -- Framework --
    let framework_patterns: &[(&str, &str)] = &[
        ("laravel/framework", "laravel"),
        ("symfony/framework-bundle", "symfony"),
        ("slim/slim", "slim"),
        ("cakephp/cakephp", "cakephp"),
        ("codeigniter4/framework", "codeigniter"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns)
        .map(String::from)
        .or_else(|| {
            if files.artisan {
                Some("laravel".into())
            } else {
                None
            }
        });

    // -- Commands --
    let install = if files.composer_json {
        Some("composer install --optimize-autoloader --no-scripts --no-interaction".into())
    } else {
        None
    };
    let (start, build) = infer_php_commands(framework.as_deref());

    let dev = match framework.as_deref() {
        Some("laravel") => Some("php artisan serve".into()),
        Some("symfony") | Some("slim") | Some("codeigniter") | Some("cakephp") => {
            Some("php -S 0.0.0.0:8000 -t public".into())
        }
        _ => Some("php -S 0.0.0.0:8000".into()),
    };

    let commands = Commands {
        install,
        build,
        start,
        dev,
    };

    // -- Extensions --
    let mut extensions: Vec<String> = deps
        .iter()
        .filter_map(|d| d.strip_prefix("ext-"))
        .map(String::from)
        .collect();

    // Detect extensions from common composer packages
    let extension_packages: &[(&str, &str)] = &[
        ("predis/predis", "redis"),
        ("phpredis/phpredis", "redis"),
        ("ext-redis", "redis"),
        ("ext-memcached", "memcached"),
        ("ext-imagick", "imagick"),
        ("ext-gd", "gd"),
        ("ext-intl", "intl"),
        ("ext-pgsql", "pgsql"),
        ("ext-mysqli", "mysqli"),
        ("ext-zip", "zip"),
    ];
    for (pkg, ext) in extension_packages {
        if deps.iter().any(|d| d == *pkg) && !extensions.contains(&ext.to_string()) {
            extensions.push(ext.to_string());
        }
    }

    // DB extensions from ORM/database packages
    let db_extension_packages: &[(&str, &[&str])] = &[
        ("doctrine/dbal", &["pdo"]),
        ("doctrine/orm", &["pdo"]),
        ("illuminate/database", &["pdo"]),
        ("cakephp/database", &["pdo"]),
        ("ext-pdo_mysql", &["pdo", "pdo_mysql"]),
        ("ext-pdo_pgsql", &["pdo", "pdo_pgsql"]),
        ("ext-pdo_sqlite", &["pdo", "pdo_sqlite"]),
    ];
    for (pkg, exts) in db_extension_packages {
        if deps.iter().any(|d| d == *pkg) {
            for ext in *exts {
                let s = ext.to_string();
                if !extensions.contains(&s) {
                    extensions.push(s);
                }
            }
        }
    }

    if framework.as_deref() == Some("laravel") {
        for ext in &[
            "ctype",
            "curl",
            "dom",
            "fileinfo",
            "filter",
            "hash",
            "mbstring",
            "openssl",
            "pcre",
            "pdo",
            "session",
            "tokenizer",
            "xml",
            "bcmath",
        ] {
            let s = ext.to_string();
            if !extensions.contains(&s) {
                extensions.push(s);
            }
        }
    }

    if framework.as_deref() == Some("symfony") {
        for ext in &["ctype", "iconv", "intl", "mbstring", "xml", "tokenizer"] {
            let s = ext.to_string();
            if !extensions.contains(&s) {
                extensions.push(s);
            }
        }
    }

    // -- System deps --
    let system_deps = vec![
        "git".into(),
        "zip".into(),
        "unzip".into(),
        "ca-certificates".into(),
    ];

    // -- Language config --
    let language_config = LanguageConfig::Php(PhpConfig { extensions });

    // -- Health check --
    let healthcheck = match framework.as_deref() {
        Some("laravel") => Some(Healthcheck::Path("/up".into())),
        _ => None,
    };

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Php),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: None,
        healthcheck,
        env: Vec::new(),
        system_deps,
    })
}

/// Detect PHP version from .php-version, composer.json require.php, .tool-versions, or .mise.toml.
fn detect_php_version(
    dir: &Path,
    files: &DirFiles,
    require: Option<&serde_json::Map<String, Value>>,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .php-version
    if files.php_version_file {
        if let Some(raw) = read_text(fs, &dir.join(".php-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".php-version".into()));
            }
        }
    }

    // 2. composer.json require.php
    if let Some(v) = require.and_then(|r| r.get("php")).and_then(|v| v.as_str()) {
        if let Some(ver) = extract_semver_version(v) {
            return (Some(ver), Some("composer.json".into()));
        }
    }

    // 3. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "php") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 4. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "php") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Collect dependency names from composer.json require.
fn collect_dep_names(require: Option<&serde_json::Map<String, Value>>) -> Vec<String> {
    let Some(require) = require else {
        return Vec::new();
    };
    require.keys().filter(|k| *k != "php").cloned().collect()
}

/// Infer start/build commands from framework.
fn infer_php_commands(framework: Option<&str>) -> (Option<String>, Option<String>) {
    match framework {
        Some("laravel") => (Some("php artisan serve --host=0.0.0.0".into()), None),
        Some("symfony") | Some("slim") | Some("codeigniter") | Some("cakephp") => {
            (Some("php -S 0.0.0.0:8000 -t public".into()), None)
        }
        _ => (None, None),
    }
}
