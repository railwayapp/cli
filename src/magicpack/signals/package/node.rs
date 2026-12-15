use std::path::Path;

use serde_json::Value;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, detect_system_deps, dir_string, extract_semver_version, install_command,
    parse_mise_toml, parse_tool_versions, read_text, strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, Language, LanguageConfig, NodeConfig, PackageManagerInfo, RuntimeInfo,
};

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.package_json {
        return None;
    }

    let raw = read_text(fs, &dir.join("package.json"))?;
    let pkg: Value = serde_json::from_str(&raw).ok()?;

    // -- Language --
    let language = if files.tsconfig_json {
        Language::TypeScript
    } else {
        Language::JavaScript
    };

    // -- Runtime --
    let is_bun_only = (files.bun_lockb || files.bun_lock || files.bun_version)
        && !files.package_lock
        && !files.pnpm_lock
        && !files.yarn_lock;

    let runtime_name = if is_bun_only { "bun" } else { "node" };

    let (version, source) = detect_node_version(dir, files, &pkg, fs);

    let runtime = RuntimeInfo {
        name: runtime_name.into(),
        version,
        source,
    };

    // -- Package manager --
    let pm_field = pkg.get("packageManager").and_then(|v| v.as_str());
    let pm_field_name = pm_field.and_then(|s| s.split_once('@').map(|(name, _)| name));
    let pm_field_version = pm_field.and_then(|s| s.split_once('@').map(|(_, ver)| ver.to_string()));

    let pm_name = pm_field_name.unwrap_or_else(|| detect_pm_name(files));

    let package_manager = PackageManagerInfo {
        name: pm_name.into(),
        version: pm_field_version,
    };

    // -- Framework --
    let all_deps = collect_dep_names(&pkg);
    let dep_refs: Vec<&str> = all_deps.iter().map(|s| s.as_str()).collect();

    let framework_patterns: &[(&str, &str)] = &[
        ("next", "next"),
        ("nuxt", "nuxt"),
        ("@remix-run/", "remix"),
        ("@react-router/dev", "react-router"),
        ("@tanstack/start", "tanstack-start"),
        ("@sveltejs/kit", "sveltekit"),
        ("@sveltejs/adapter-node", "sveltekit"),
        ("astro", "astro"),
        ("gatsby", "gatsby"),
        ("hono", "hono"),
        ("elysia", "elysia"),
        ("vite", "vite"),
        ("@angular/core", "angular"),
        ("@angular/cli", "angular"),
        ("vue", "vue"),
        ("react", "react"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns).map(String::from);

    // -- Commands --
    let scripts = pkg.get("scripts");
    let has_script = |name: &str| {
        scripts
            .and_then(|s| s.get(name))
            .and_then(|v| v.as_str())
            .is_some()
    };
    let pm_cmd = if pm_name == "yarn-classic" {
        "yarn"
    } else {
        pm_name
    };
    let run_script = |name: &str| format!("{pm_cmd} run {name}");

    let start = if has_script("start") {
        Some(run_script("start"))
    } else if has_script("serve") {
        // Static-output toolchains (e.g. build-react-app) expose `serve`, not
        // `start`. Treating it as a start fallback keeps the app runnable — and
        // ensures discovery surfaces the project instead of dropping it for
        // having no inferable start command.
        Some(run_script("serve"))
    } else {
        infer_node_start(runtime_name, &pkg, dir, fs)
    };
    let build = if has_script("build") {
        Some(run_script("build"))
    } else {
        None
    };
    let dev = if has_script("dev") {
        Some(run_script("dev"))
    } else {
        infer_node_dev_command(pm_name, framework.as_deref())
    };
    let install = install_command(pm_name);

    let commands = Commands {
        install,
        build,
        start,
        dev,
    };

    // -- Static site --
    let static_site = detect_static_site(dir, framework.as_deref(), &dep_refs, scripts, fs);

    // -- Output dir --
    // This is what `svc.output_dir()` returns and what drives SWS `--root`, the
    // page-fallback path, and asset retention — so it must reflect a CUSTOM
    // build output dir, not just the framework default. Vite (`build.outDir`),
    // Astro (`outDir`) and Angular (`angular.json outputPath`) are read from
    // config; the rest use defaults.
    let output_dir = framework.as_deref().and_then(|fw| match fw {
        "next" => Some(".next".to_string()),
        "nuxt" | "tanstack-start" => Some(".output".to_string()),
        "gatsby" => Some("public".to_string()),
        "vite" => Some(bundler_outdir(
            dir,
            fs,
            &[
                "vite.config.js",
                "vite.config.ts",
                "vite.config.mjs",
                "vite.config.mts",
            ],
            "outDir",
            "dist",
        )),
        "astro" => Some(bundler_outdir(
            dir,
            fs,
            &["astro.config.mjs", "astro.config.ts", "astro.config.mts"],
            "outDir",
            "dist",
        )),
        "angular" => parse_angular_output_dir(dir, fs).or_else(|| Some("dist".to_string())),
        // react-router is left at its prior default ("build") — its custom
        // `buildDirectory` is untested here, so we don't change its behavior.
        "react" | "sveltekit" | "remix" | "react-router" => Some("build".to_string()),
        _ => None,
    });

    // -- System deps --
    let sys_patterns: &[(&str, &[&str])] = &[
        (
            "puppeteer",
            &[
                "libnss3",
                "libatk1.0-0",
                "libatk-bridge2.0-0",
                "libcups2",
                "libxcomposite1",
                "libxdamage1",
                "libxrandr2",
                "libgbm1",
                "libpango-1.0-0",
                "libcairo2",
                "libasound2",
                "libxshmfence1",
                "libx11-xcb1",
                "libxcb1",
                "libxext6",
                "libxfixes3",
                "libxi6",
                "libxrender1",
                "libxss1",
                "libxtst6",
                "libxcursor1",
                "libfontconfig1",
                "fonts-liberation",
                "ca-certificates",
            ],
        ),
        ("sharp", &["libvips-dev"]),
        ("prisma", &["openssl"]),
        (
            "canvas",
            &[
                "libcairo2-dev",
                "libjpeg-dev",
                "libpango1.0-dev",
                "libgif-dev",
            ],
        ),
        (
            "playwright",
            &[
                "libnss3",
                "libatk1.0-0",
                "libatk-bridge2.0-0",
                "libcups2",
                "libxcomposite1",
                "libxdamage1",
                "libxrandr2",
                "libgbm1",
                "libpango-1.0-0",
                "libasound2",
                "libxshmfence1",
                "libx11-xcb1",
                "libxcb1",
                "libxext6",
                "libxfixes3",
                "fonts-liberation",
            ],
        ),
        (
            "@playwright/test",
            &[
                "libnss3",
                "libatk1.0-0",
                "libatk-bridge2.0-0",
                "libcups2",
                "libxcomposite1",
                "libxdamage1",
                "libxrandr2",
                "libgbm1",
                "libpango-1.0-0",
                "libasound2",
                "libxshmfence1",
                "libx11-xcb1",
                "libxcb1",
                "libxext6",
                "libxfixes3",
                "fonts-liberation",
            ],
        ),
        ("bcrypt", &["python3", "make", "g++"]),
        ("argon2", &["python3", "make", "g++"]),
        ("better-sqlite3", &["python3", "make", "g++"]),
    ];
    let system_deps = detect_system_deps(&dep_refs, sys_patterns);

    // -- Language config --
    let corepack = pm_field.is_some() && pm_name != "bun";

    let has_puppeteer = dep_refs.contains(&"puppeteer");
    let has_playwright = dep_refs.contains(&"playwright") || dep_refs.contains(&"@playwright/test");
    let has_prisma = dep_refs.contains(&"prisma");
    let has_sharp = dep_refs.contains(&"sharp");

    let is_static = static_site.unwrap_or(false);

    let language_config = LanguageConfig::Node(NodeConfig {
        corepack,
        has_puppeteer,
        has_playwright,
        has_prisma,
        has_sharp,
        is_spa: is_static,
    });

    let deploy = deploy_profile(dir, files, fs, &pkg);

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(language),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir,
        commands,
        deploy: Some(deploy),
        healthcheck: None,
        env: Vec::new(),
        system_deps,
    })
}

/// Railpack-parity deploy facts: packageManager pin > lockfiles > engines
/// for PM selection, engines.node < app mise config (incl. .nvmrc) for the
/// node version, workspace-wide puppeteer scan, astro server-output HOST.
fn deploy_profile(
    dir: &Path,
    files: &DirFiles,
    fs: &dyn FileSystem,
    pkg: &Value,
) -> crate::magicpack::types::DeployProfile {
    use deploy::node::{Facts, Pm};

    let pm_field = pkg.get("packageManager").and_then(|v| v.as_str());
    let pm_field_name = pm_field.and_then(|s| s.split_once('@').map(|(name, _)| name));
    let pm_field_version = pm_field.and_then(|s| s.split_once('@').map(|(_, ver)| ver.to_string()));
    let engines = |key: &str| -> Option<String> {
        pkg.get("engines")
            .and_then(|e| e.get(key))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let yarn_major = |version: &str| {
        if version.split('.').next() == Some("1") {
            Pm::Yarn1
        } else {
            Pm::YarnBerry
        }
    };

    let pm = if let Some(name) = pm_field_name {
        match name {
            "yarn" => pm_field_version
                .as_deref()
                .map(yarn_major)
                .unwrap_or(Pm::Yarn1),
            "pnpm" => Pm::Pnpm,
            "bun" => Pm::Bun,
            _ => Pm::Npm,
        }
    } else if files.pnpm_lock {
        Pm::Pnpm
    } else if files.bun_lockb || files.bun_lock {
        Pm::Bun
    } else if files.yarnrc_yml {
        Pm::YarnBerry
    } else if files.yarn_lock {
        Pm::Yarn1
    } else if engines("pnpm").is_some() {
        Pm::Pnpm
    } else if engines("bun").is_some() {
        Pm::Bun
    } else if let Some(y) = engines("yarn") {
        yarn_major(&y)
    } else {
        Pm::Npm
    };

    let scripts = pkg.get("scripts");
    let has_script = |name: &str| {
        scripts
            .and_then(|s| s.get(name))
            .and_then(|v| v.as_str())
            .is_some()
    };
    let script = |name: &str| -> String {
        scripts
            .and_then(|s| s.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_lowercase()
    };
    let dep = |name: &str| -> bool {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|k| pkg.get(k).and_then(|d| d.get(name)).is_some())
    };

    // pnpm-lock.yaml lockfileVersion → pnpm major.
    let pnpm_lockfile_major = read_text(fs, &dir.join("pnpm-lock.yaml")).and_then(|lock| {
        if lock.starts_with("lockfileVersion: 5.3") {
            Some("6")
        } else if lock.starts_with("lockfileVersion: 5.4") {
            Some("7")
        } else if lock.starts_with("lockfileVersion: '6.0'") {
            Some("8")
        } else {
            None
        }
    });

    // Astro: config file + `astro build` script; SPA unless server output or
    // a server adapter — non-SPA astro gets HOST=0.0.0.0.
    let astro_config = read_text(fs, &dir.join("astro.config.mjs"))
        .or_else(|| read_text(fs, &dir.join("astro.config.ts")));
    let is_astro = astro_config.is_some() && script("build").contains("astro build");
    let astro_spa = is_astro
        && !astro_config
            .as_deref()
            .unwrap_or_default()
            .contains("output: 'server'")
        && !(dep("@astrojs/node")
            || dep("@astrojs/vercel")
            || dep("@astrojs/cloudflare")
            || dep("@astrojs/netlify"));

    // Railpack SPA determination (railpack serves these with caddy; the
    // deploy profile carries the SWS start instead). A custom start script
    // opts out — the stock framework dev scripts don't count.
    let vite_config = read_text(fs, &dir.join("vite.config.js"))
        .or_else(|| read_text(fs, &dir.join("vite.config.ts")));
    let is_vite = dep("vite")
        && has_script("build")
        && (script("build").contains("vite build") || vite_config.is_some())
        && !dep("@sveltejs/kit");
    let is_cra = dep("react-scripts") && script("build").contains("react-scripts build");
    let is_angular = dep("@angular/core")
        && fs.read_file(&dir.join("angular.json")).is_ok()
        && script("build").contains("ng build");
    let rr_config = read_text(fs, &dir.join("react-router.config.js"))
        .or_else(|| read_text(fs, &dir.join("react-router.config.ts")));
    let is_react_router = rr_config.is_some()
        && script("build").contains("react-router build")
        && dep("@react-router/dev")
        && has_script("build");
    let is_gatsby = dep("gatsby") && script("build").contains("gatsby build");
    let start_script = scripts
        .and_then(|s| s.get("start"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let custom_start = !start_script.is_empty()
        && start_script != "ng serve"
        && start_script != "react-scripts start";
    let spa = !custom_start
        && (is_vite || astro_spa || is_cra || is_angular || is_react_router || is_gatsby);
    // Output dir, in railpack's framework precedence.
    let spa_output_dir = if !spa {
        None
    } else if is_react_router {
        Some(config_output_dir(
            rr_config.as_deref(),
            "buildDirectory",
            "build/client/",
        ))
    } else if is_vite {
        Some(config_output_dir(vite_config.as_deref(), "outDir", "dist"))
    } else if astro_spa {
        Some(config_output_dir(astro_config.as_deref(), "outDir", "dist"))
    } else if is_cra {
        Some("build".to_string())
    } else if is_gatsby {
        Some("public".to_string())
    } else {
        angular_output_dir(&pkg_or_angular_json(dir, fs))
    };

    deploy::node::profile(&Facts {
        pm,
        corepack: pm_field.is_some() && pm != Pm::Bun,
        pm_pinned_version: pm_field_version,
        engines_pnpm: engines("pnpm"),
        engines_yarn: engines("yarn"),
        engines_bun: engines("bun"),
        pnpm_lockfile_major,
        has_pnpm_lock: files.pnpm_lock,
        has_package_lock: files.package_lock,
        has_start_script: has_script("start"),
        has_build_script: has_script("build"),
        has_serve_script: has_script("serve"),
        main_field: pkg
            .get("main")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|s| !s.is_empty()),
        root_index_file: ["index.js", "index.ts"]
            .iter()
            .find(|f| fs.read_file(&dir.join(f)).is_ok())
            .map(|f| (*f).to_string()),
        is_next: dep("next"),
        is_nuxt: dep("nuxt"),
        requested_node: deploy::versions::app_mise_version(
            dir,
            fs,
            &["node", "nodejs"],
            &[".nvmrc", ".node-version"],
        )
        .or_else(|| engines("node")),
        bun_version_file: read_text(fs, &dir.join(".bun-version")).map(|v| v.trim().to_string()),
        scripts_use_bun: scripts_run_bun(scripts),
        uses_puppeteer: workspace_has_dependency(dir, fs, pkg, "puppeteer"),
        astro_host_var: is_astro && !astro_spa,
        spa,
        spa_output_dir,
    })
}

/// angular.json contents, when present.
fn pkg_or_angular_json(dir: &Path, fs: &dyn FileSystem) -> Option<Value> {
    read_text(fs, &dir.join("angular.json")).and_then(|raw| serde_json::from_str(&raw).ok())
}

/// Railpack's angular output resolution: the first project's
/// architect.build.options.outputPath, joined with "browser" when the
/// application builder (or an explicit browser field) is in play.
/// Extract a directory value (`key: 'dir'` / `key: "dir"`) from a bundler
/// config file's contents, falling back to `default`. Shared by discovery's
/// `output_dir` (→ `svc.output_dir()`, SWS root + retention) and the
/// deploy-profile `spa_output_dir` so they agree on a custom build dir.
fn config_output_dir(content: Option<&str>, key: &str, default: &str) -> String {
    content
        .and_then(|c| {
            let re = format!(r#"{key}:\s*['"](.+?)['"]"#);
            regex::Regex::new(&re)
                .ok()?
                .captures(c)
                .map(|m| m[1].to_string())
        })
        .unwrap_or_else(|| default.to_string())
}

/// Read the first present config file from `files` and pull `key`'s dir value.
fn bundler_outdir(
    dir: &Path,
    fs: &dyn FileSystem,
    files: &[&str],
    key: &str,
    default: &str,
) -> String {
    let content = files.iter().find_map(|f| read_text(fs, &dir.join(f)));
    config_output_dir(content.as_deref(), key, default)
}

// The loop returns from its first project by design (the first project is the default one).
#[allow(clippy::never_loop)]
fn angular_output_dir(config: &Option<Value>) -> Option<String> {
    let projects = config.as_ref()?.get("projects")?.as_object()?;
    for project in projects.values() {
        let build = project.get("architect")?.get("build")?;
        let output_path = build
            .get("options")
            .and_then(|o| o.get("outputPath"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let builder = build
            .get("builder")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let has_browser = build
            .get("options")
            .and_then(|o| o.get("browser"))
            .and_then(|v| v.as_str())
            .is_some_and(|b| !b.is_empty());
        if builder == "@angular-devkit/build-angular:application" || has_browser {
            return Some(format!("{}/browser", output_path.trim_end_matches('/')));
        }
        return Some(output_path.to_string());
    }
    None
}

/// `bun`/`bunx` as a command in any package.json script (railpack's
/// bunCommandRegex: start of string or after whitespace/;/&/|).
fn scripts_run_bun(scripts: Option<&Value>) -> bool {
    let Some(map) = scripts.and_then(|s| s.as_object()) else {
        return false;
    };
    map.values().filter_map(|v| v.as_str()).any(|script| {
        script.split([';', '&', '|']).any(|segment| {
            let mut words = segment.split_whitespace();
            matches!(words.next(), Some("bun" | "bunx")) && words.next().is_some()
        })
    })
}

/// Dependency check across the root and every workspace member's
/// package.json (railpack's workspace.HasDependency).
fn workspace_has_dependency(dir: &Path, fs: &dyn FileSystem, pkg: &Value, name: &str) -> bool {
    let has = |p: &Value| -> bool {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|k| p.get(k).and_then(|d| d.get(name)).is_some())
    };
    if has(pkg) {
        return true;
    }
    for member in workspace_globs(pkg) {
        // Globs are `<parent>/*` shaped in practice.
        let parent = member.trim_end_matches('*').trim_end_matches('/');
        let Ok(entries) = fs.read_dir(&dir.join(parent)) else {
            continue;
        };
        for entry in entries.iter().filter(|e| e.is_dir) {
            if let Some(raw) =
                read_text(fs, &dir.join(parent).join(&entry.name).join("package.json"))
                && let Ok(member_pkg) = serde_json::from_str::<Value>(&raw)
                && has(&member_pkg)
            {
                return true;
            }
        }
    }
    false
}

/// package.json workspaces (array or {packages: []}).
fn workspace_globs(pkg: &Value) -> Vec<String> {
    let ws = pkg.get("workspaces");
    let arr = match ws {
        Some(Value::Array(a)) => Some(a),
        Some(Value::Object(o)) => o.get("packages").and_then(|v| v.as_array()),
        _ => None,
    };
    arr.map(|a| {
        a.iter()
            .filter_map(|v| v.as_str())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// Detect Node.js version from version files, in priority order.
fn detect_node_version(
    dir: &Path,
    files: &DirFiles,
    pkg: &Value,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .node-version / .bun-version
    if files.node_version {
        if let Some(raw) = read_text(fs, &dir.join(".node-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".node-version".into()));
            }
        }
    }
    if files.bun_version {
        if let Some(raw) = read_text(fs, &dir.join(".bun-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".bun-version".into()));
            }
        }
    }

    // 2. .nvmrc
    if files.nvmrc {
        if let Some(raw) = read_text(fs, &dir.join(".nvmrc")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".nvmrc".into()));
            }
        }
    }

    // 3. engines.node in package.json
    if let Some(ver_str) = pkg
        .get("engines")
        .and_then(|e| e.get("node"))
        .and_then(|v| v.as_str())
    {
        if let Some(v) = extract_semver_version(ver_str) {
            return (Some(v), Some("package.json".into()));
        }
    }

    // 4. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "nodejs") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 5. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "node") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Determine package manager name from lockfiles, falling back to .bun-version.
fn detect_pm_name(files: &DirFiles) -> &'static str {
    if files.package_lock {
        return "npm";
    }
    if files.pnpm_lock {
        return "pnpm";
    }
    if files.yarn_lock {
        // yarn berry has .yarnrc.yml; without it, it's classic
        return if files.yarnrc_yml {
            "yarn"
        } else {
            "yarn-classic"
        };
    }
    if files.bun_lockb || files.bun_lock || files.bun_version {
        return "bun";
    }
    "npm"
}

/// Collect all dependency names from dependencies + devDependencies.
fn collect_dep_names(pkg: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for section in &["dependencies", "devDependencies"] {
        if let Some(deps) = pkg.get(section).and_then(|v| v.as_object()) {
            for key in deps.keys() {
                names.push(key.clone());
            }
        }
    }
    names
}

/// Determine if this is a static site (client-only SPA, no server framework).
///
/// A project is static only if:
/// 1. It matches a known static framework pattern
/// 2. It has a build script (to produce output)
/// 3. It has no server framework/library in deps
/// 4. It has no custom start script (start scripts indicate a server)
fn detect_static_site(
    dir: &Path,
    framework: Option<&str>,
    deps: &[&str],
    scripts: Option<&Value>,
    fs: &dyn FileSystem,
) -> Option<bool> {
    // If there's a custom start script, the project runs a server
    if scripts.and_then(|s| s.get("start")).is_some() {
        return None;
    }

    // Must have a build script to produce static output
    let build_script = scripts
        .and_then(|s| s.get("build"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if build_script.is_empty() {
        return None;
    }

    // Server frameworks/libraries → not static
    let server_deps = [
        "express",
        "fastify",
        "koa",
        "hapi",
        "@hapi/hapi",
        "next",
        "nuxt",
        "@remix-run/",
        "@sveltejs/kit",
    ];
    if deps
        .iter()
        .any(|d| server_deps.iter().any(|sf| *d == *sf || d.starts_with(sf)))
    {
        return None;
    }

    let fw = framework?;
    let is_static = match fw {
        "vite" => {
            // Vite SPA: must have vite dep + (vite config OR "vite" in build script)
            // SvelteKit uses Vite internally but is NOT static by default
            if deps.contains(&"@sveltejs/kit") {
                return None;
            }
            let has_vite_in_build = build_script.contains("vite");
            let has_vite_config = fs.read_file(&dir.join("vite.config.js")).is_ok()
                || fs.read_file(&dir.join("vite.config.ts")).is_ok()
                || fs.read_file(&dir.join("vite.config.mjs")).is_ok()
                || fs.read_file(&dir.join("vite.config.mts")).is_ok();
            has_vite_in_build || has_vite_config
        }
        "astro" => {
            // Astro is static UNLESS it has an SSR adapter or output: 'server' in config
            let has_ssr_adapter = deps.iter().any(|d| {
                *d == "@astrojs/node"
                    || *d == "@astrojs/vercel"
                    || *d == "@astrojs/cloudflare"
                    || *d == "@astrojs/netlify"
            });
            if has_ssr_adapter {
                return None;
            }
            // Check astro config for output: 'server' or output: "server"
            let config = read_text(fs, &dir.join("astro.config.mjs"))
                .or_else(|| read_text(fs, &dir.join("astro.config.ts")))
                .or_else(|| read_text(fs, &dir.join("astro.config.mts")));
            if let Some(content) = config {
                if content.contains("output: 'server'") || content.contains("output: \"server\"") {
                    return None;
                }
            }
            true
        }
        "gatsby" => true,
        "angular" => {
            // Angular SPA: ng build in the build script
            build_script.contains("ng build")
        }
        "react" => {
            // CRA: react-scripts dep + react-scripts in build script
            deps.contains(&"react-scripts") && build_script.contains("react-scripts")
        }
        _ => false,
    };

    if is_static { Some(true) } else { None }
}

/// Infer a start command when scripts.start is missing.
/// Falls back to: main field → index.js → index.ts.
fn infer_node_start(
    runtime_name: &str,
    pkg: &Value,
    dir: &Path,
    fs: &dyn FileSystem,
) -> Option<String> {
    // 1. package.json "main" field
    if let Some(main) = pkg.get("main").and_then(|v| v.as_str()) {
        let runner = if runtime_name == "bun" { "bun" } else { "node" };
        return Some(format!("{runner} {main}"));
    }

    // 2. index.js / index.ts
    for entry in &["index.js", "index.ts"] {
        if fs.read_file(&dir.join(entry)).is_ok() {
            let runner = if runtime_name == "bun" { "bun" } else { "node" };
            return Some(format!("{runner} {entry}"));
        }
    }

    None
}

/// Parse angular.json to extract the output path for the default project.
/// Handles both classic (`outputPath: "dist/app"`) and Angular 17+ application builder
/// formats where the browser output lands in `outputPath/browser`.
fn parse_angular_output_dir(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    let raw = read_text(fs, &dir.join("angular.json"))?;
    let config: Value = serde_json::from_str(&raw).ok()?;

    // Try defaultProject first, then first project alphabetically
    let projects = config.get("projects")?.as_object()?;
    let default_project = config
        .get("defaultProject")
        .and_then(|v| v.as_str())
        .and_then(|name| projects.get(name));
    let project = default_project.or_else(|| projects.values().next())?;

    let build = project.get("architect").and_then(|a| a.get("build"))?;

    let output_path = build
        .get("options")
        .and_then(|o| o.get("outputPath"))
        .and_then(|v| v.as_str());

    // Angular 17+ application builder uses @angular-devkit/build-angular:application
    // and outputs browser files to outputPath/browser
    let builder = build.get("builder").and_then(|v| v.as_str()).unwrap_or("");
    let is_new_builder = builder.contains(":application");

    match output_path {
        Some(path) if is_new_builder => Some(format!("{path}/browser")),
        Some(path) => Some(path.to_string()),
        None => None,
    }
}

/// Infer a dev command from the detected framework when scripts.dev is missing.
/// Uses the package manager's exec command so binaries resolve without PATH setup.
fn infer_node_dev_command(pm: &str, framework: Option<&str>) -> Option<String> {
    let cmd = match framework? {
        "next" => "next dev",
        "nuxt" => "nuxt dev",
        "remix" | "react-router" => "remix dev",
        "sveltekit" => "vite dev",
        "astro" => "astro dev",
        "gatsby" => "gatsby develop",
        "vite" => "vite dev",
        "angular" => "ng serve",
        "tanstack-start" => "vinxi dev",
        _ => return None,
    };
    let exec = match pm {
        "bun" => "bunx",
        "pnpm" => "pnpm exec",
        "yarn" | "yarn-classic" => "yarn exec",
        _ => "npx",
    };
    Some(format!("{exec} {cmd}"))
}

#[cfg(test)]
mod outdir_tests {
    use super::config_output_dir;

    #[test]
    fn reads_custom_outdir_single_and_double_quotes() {
        let vite = "export default { build: { outDir: 'custom_out' } };";
        assert_eq!(
            config_output_dir(Some(vite), "outDir", "dist"),
            "custom_out"
        );
        let vite_dq = r#"export default { build: { outDir: "build2" } };"#;
        assert_eq!(config_output_dir(Some(vite_dq), "outDir", "dist"), "build2");
        let rr = "export default { buildDirectory: 'out/client' };";
        assert_eq!(
            config_output_dir(Some(rr), "buildDirectory", "build/client/"),
            "out/client"
        );
    }

    #[test]
    fn falls_back_to_default_when_absent() {
        assert_eq!(
            config_output_dir(Some("export default {};"), "outDir", "dist"),
            "dist"
        );
        assert_eq!(config_output_dir(None, "outDir", "dist"), "dist");
    }
}
