//! Node deploy profile (railpack node provider semantics — npm/pnpm/bun/
//! yarn1/yarn-berry, corepack, frameworks, puppeteer apt, SPA env).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pm {
    Npm,
    Pnpm,
    Bun,
    Yarn1,
    YarnBerry,
}

impl Pm {
    fn name(self) -> &'static str {
        match self {
            Pm::Npm => "npm",
            Pm::Pnpm => "pnpm",
            Pm::Bun => "bun",
            Pm::Yarn1 | Pm::YarnBerry => "yarn",
        }
    }
}

pub struct Facts {
    pub pm: Pm,
    /// package.json pins `packageManager` and the PM isn't bun.
    pub corepack: bool,
    /// Version from the `packageManager` pin.
    pub pm_pinned_version: Option<String>,
    pub engines_pnpm: Option<String>,
    pub engines_yarn: Option<String>,
    pub engines_bun: Option<String>,
    /// pnpm-lock.yaml lockfileVersion sniff (5.3→6, 5.4→7, 6.0→8).
    pub pnpm_lockfile_major: Option<&'static str>,
    pub has_pnpm_lock: bool,
    pub has_package_lock: bool,
    pub has_start_script: bool,
    pub has_build_script: bool,
    /// `serve` script — static-output toolchains (e.g. build-react-app) expose
    /// `serve` instead of `start`; used as a start fallback so the app is still
    /// runnable (and the project gets surfaced) when there's no `start`.
    pub has_serve_script: bool,
    pub main_field: Option<String>,
    /// index.js / index.ts at the app root.
    pub root_index_file: Option<String>,
    pub is_next: bool,
    pub is_nuxt: bool,
    /// engines.node (raw) < app mise config incl. .nvmrc/.node-version.
    pub requested_node: Option<String>,
    /// .bun-version contents, raw.
    pub bun_version_file: Option<String>,
    /// Any package.json script runs `bun`/`bunx` — bun gets installed even
    /// when it isn't the package manager.
    pub scripts_use_bun: bool,
    /// Any workspace package depends on puppeteer.
    pub uses_puppeteer: bool,
    /// Astro app that is NOT an SPA (server output / adapter) gets HOST.
    pub astro_host_var: bool,
    /// Railpack's isSPA: one of {vite, astro-static, CRA, angular,
    /// react-router} with an output dir, and no custom start (the stock
    /// `ng serve` / `react-scripts start` dev scripts don't count).
    pub spa: bool,
    /// Railpack's per-framework output-dir resolution for the SPA.
    pub spa_output_dir: Option<String>,
}

/// Puppeteer's chromium runtime libraries (railpack's list, verbatim).
const PUPPETEER_APT: &[&str] = &[
    "xvfb",
    "gconf-service",
    "libasound2",
    "libatk1.0-0",
    "libc6",
    "libcairo2",
    "libcups2",
    "libdbus-1-3",
    "libexpat1",
    "libfontconfig1",
    "libgbm1",
    "libgcc1",
    "libgconf-2-4",
    "libgdk-pixbuf2.0-0",
    "libglib2.0-0",
    "libgtk-3-0",
    "libnspr4",
    "libpango-1.0-0",
    "libpangocairo-1.0-0",
    "libstdc++6",
    "libx11-6",
    "libx11-xcb1",
    "libxcb1",
    "libxcomposite1",
    "libxcursor1",
    "libxdamage1",
    "libxext6",
    "libxfixes3",
    "libxi6",
    "libxrandr2",
    "libxrender1",
    "libxss1",
    "libxtst6",
    "ca-certificates",
    "fonts-liberation",
    "libappindicator1",
    "libnss3",
    "lsb-release",
    "xdg-utils",
    "wget",
];

pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    // Node is installed even for bun apps (native module builds need it).
    tools.insert(
        "node".to_string(),
        facts
            .requested_node
            .clone()
            .unwrap_or_else(|| versions::NODE.to_string()),
    );

    if facts.pm == Pm::Bun || facts.scripts_use_bun {
        let bun = facts
            .bun_version_file
            .clone()
            .or_else(|| facts.engines_bun.clone())
            .unwrap_or_else(|| versions::BUN.to_string());
        tools.insert("bun".to_string(), bun);
    }

    match facts.pm {
        Pm::Bun => {}
        Pm::Pnpm => {
            // Default < engines < lockfile sniff < packageManager pin.
            let mut pnpm = versions::PNPM.to_string();
            if let Some(v) = &facts.engines_pnpm {
                pnpm = v.clone();
            }
            if let Some(v) = facts.pnpm_lockfile_major {
                pnpm = v.to_string();
            }
            if let Some(v) = &facts.pm_pinned_version {
                pnpm = v.clone();
            }
            tools.insert("pnpm".to_string(), pnpm);
        }
        Pm::Yarn1 | Pm::YarnBerry => {
            let mut yarn = if facts.pm == Pm::Yarn1 {
                versions::YARN_CLASSIC.to_string()
            } else {
                versions::YARN_BERRY.to_string()
            };
            if let Some(v) = &facts.engines_yarn {
                yarn = v.clone();
            }
            if let Some(v) = &facts.pm_pinned_version {
                yarn = v.clone();
            }
            tools.insert("yarn".to_string(), yarn);
        }
        Pm::Npm => {}
    }

    let mut install = Vec::new();
    let mut paths = vec!["/app/node_modules/.bin".to_string()];
    let mut vm_env: BTreeMap<String, String> = BTreeMap::new();
    match facts.pm {
        Pm::Npm => install.push(
            if facts.has_package_lock {
                "npm ci"
            } else {
                "npm install"
            }
            .to_string(),
        ),
        Pm::Pnpm => {
            if !facts.corepack {
                // Standalone pnpm doesn't bundle node-gyp the way npm does, so
                // install it globally. pnpm 7+ refuses a global install unless
                // PNPM_HOME exists AND is on PATH *at that moment* — the deploy
                // profile's vm_env/paths only apply at runtime, not to this
                // build-time setup shell, so set them inline here. Steps are
                // `&&`-joined into one shell, so the export also carries into
                // the `pnpm install` below (node-gyp on PATH for native builds).
                install.push(
                    "mkdir -p /pnpm && export PNPM_HOME=/pnpm && export PATH=\"/pnpm:$PATH\" && pnpm add -g node-gyp"
                        .to_string(),
                );
                paths.push("/pnpm".to_string());
                vm_env.insert("PNPM_HOME".to_string(), "/pnpm".to_string());
            }
            install.push(
                if facts.has_pnpm_lock {
                    "pnpm install --frozen-lockfile --prefer-offline"
                } else {
                    "pnpm install"
                }
                .to_string(),
            );
        }
        Pm::Bun => install.push("bun install --frozen-lockfile".to_string()),
        Pm::Yarn1 => install.push("yarn install --frozen-lockfile".to_string()),
        Pm::YarnBerry => install.push("yarn install --check-cache".to_string()),
    }

    let build = if facts.has_build_script {
        vec![format!("{} run build", facts.pm.name())]
    } else {
        Vec::new()
    };

    let script_runner = |file: &str| {
        if facts.pm == Pm::Bun {
            format!("bun {file}")
        } else {
            format!("node {file}")
        }
    };
    let spa = facts.spa && facts.spa_output_dir.is_some();
    let start = if spa {
        // Railpack serves SPAs with caddy; magicpack serves them with SWS
        // (never caddy), so the start command differs from railpack's here.
        facts.spa_output_dir.as_ref().map(|dir| {
            let dir = dir.trim_end_matches('/');
            // `--page-fallback` is resolved relative to the process CWD (the
            // working dir, e.g. `/app`), NOT `--root`. Qualify it with the
            // output dir so the shell resolves when the build lives in
            // `dist`/`build`/etc — a bare `index.html` silently no-ops and
            // 404s every deep client route.
            format!(
                "static-web-server --root {dir} --port ${{PORT:-8080}} --config-file /etc/railway/sws.toml --page-fallback {dir}/index.html"
            )
        })
    } else if facts.has_start_script {
        Some(format!("{} run start", facts.pm.name()))
    } else if facts.has_serve_script {
        Some(format!("{} run serve", facts.pm.name()))
    } else if let Some(main) = &facts.main_field {
        Some(script_runner(main))
    } else if let Some(index) = &facts.root_index_file {
        Some(script_runner(index))
    } else if facts.is_nuxt {
        Some("node .output/server/index.mjs".to_string())
    } else {
        None
    };

    let mut apt = vec!["libatomic1".to_string()];
    if facts.pm == Pm::Yarn1 {
        apt.push("tar".to_string());
        apt.push("gpg".to_string());
    }
    if facts.uses_puppeteer {
        apt.extend(PUPPETEER_APT.iter().map(|s| s.to_string()));
    }
    apt.sort();
    apt.dedup();

    let mut variables = BTreeMap::from(
        [
            ("NODE_ENV", "production"),
            ("NPM_CONFIG_PRODUCTION", "false"),
            ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
            ("NPM_CONFIG_FUND", "false"),
            ("CI", "true"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string())),
    );
    if facts.pm == Pm::Yarn1 {
        variables.insert("YARN_PRODUCTION".to_string(), "false".to_string());
    }
    if facts.astro_host_var {
        variables.insert("HOST".to_string(), "0.0.0.0".to_string());
    }

    let _ = facts.is_next; // NEXT_TELEMETRY_DISABLED is a build-step var, not deploy.

    DeployProfile {
        paths,
        vm_env,
        install,
        build,
        start,
        tools,
        corepack: facts.corepack,
        apt_packages: apt,
        variables,
        spa,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Facts {
        Facts {
            spa: false,
            spa_output_dir: None,
            pm: Pm::Npm,
            corepack: false,
            pm_pinned_version: None,
            engines_pnpm: None,
            engines_yarn: None,
            engines_bun: None,
            pnpm_lockfile_major: None,
            has_pnpm_lock: false,
            has_package_lock: true,
            has_start_script: true,
            has_build_script: false,
            has_serve_script: false,
            main_field: None,
            root_index_file: None,
            is_next: false,
            is_nuxt: false,
            requested_node: None,
            bun_version_file: None,
            scripts_use_bun: false,
            uses_puppeteer: false,
            astro_host_var: false,
        }
    }

    #[test]
    fn npm_with_lockfile() {
        let p = profile(&base());
        assert_eq!(p.install, vec!["npm ci"]);
        assert_eq!(p.start.as_deref(), Some("npm run start"));
        assert_eq!(p.tools["node"], versions::NODE);
        assert_eq!(p.apt_packages, vec!["libatomic1"]);
        assert_eq!(p.variables["CI"], "true");
        assert!(!p.variables.contains_key("YARN_PRODUCTION"));
    }

    #[test]
    fn serve_script_is_start_fallback() {
        // No `start`, but a `serve` script (e.g. build-react-app) → use it,
        // so the app is runnable and discovery surfaces the project.
        let p = profile(&Facts {
            has_start_script: false,
            has_serve_script: true,
            has_build_script: true,
            ..base()
        });
        assert_eq!(p.start.as_deref(), Some("npm run serve"));
    }

    #[test]
    fn corepack_pnpm_skips_node_gyp() {
        let p = profile(&Facts {
            pm: Pm::Pnpm,
            corepack: true,
            pm_pinned_version: Some("10.4.1".into()),
            has_pnpm_lock: true,
            ..base()
        });
        assert_eq!(
            p.install,
            vec!["pnpm install --frozen-lockfile --prefer-offline"]
        );
        assert!(p.corepack);
        assert_eq!(p.tools["pnpm"], "10.4.1");
    }

    #[test]
    fn standalone_pnpm_adds_node_gyp() {
        let p = profile(&Facts {
            pm: Pm::Pnpm,
            pnpm_lockfile_major: Some("8"),
            has_pnpm_lock: true,
            ..base()
        });
        // The global node-gyp install must set up + PATH-export PNPM_HOME
        // inline (pnpm 7+ requires the global bin dir on PATH at that moment;
        // the runtime vm_env doesn't apply to this build-time setup shell).
        assert_eq!(
            p.install,
            vec![
                "mkdir -p /pnpm && export PNPM_HOME=/pnpm && export PATH=\"/pnpm:$PATH\" && pnpm add -g node-gyp",
                "pnpm install --frozen-lockfile --prefer-offline"
            ]
        );
        assert_eq!(p.tools["pnpm"], "8");
        // PNPM_HOME is also exported for runtime + /pnpm is on PATH.
        assert_eq!(p.vm_env.get("PNPM_HOME").map(String::as_str), Some("/pnpm"));
        assert!(p.paths.contains(&"/pnpm".to_string()));
    }

    #[test]
    fn yarn1_extras() {
        let p = profile(&Facts {
            pm: Pm::Yarn1,
            corepack: true,
            pm_pinned_version: Some("1.22.22".into()),
            ..base()
        });
        assert_eq!(p.install, vec!["yarn install --frozen-lockfile"]);
        assert_eq!(p.variables["YARN_PRODUCTION"], "false");
        assert!(p.apt_packages.contains(&"tar".to_string()));
        assert!(p.apt_packages.contains(&"gpg".to_string()));
    }

    #[test]
    fn bun_runs_scripts_with_bun() {
        let p = profile(&Facts {
            pm: Pm::Bun,
            has_start_script: false,
            main_field: Some("index.ts".into()),
            ..base()
        });
        assert_eq!(p.install, vec!["bun install --frozen-lockfile"]);
        assert_eq!(p.start.as_deref(), Some("bun index.ts"));
        assert_eq!(p.tools["bun"], versions::BUN);
        assert_eq!(p.tools["node"], versions::NODE);
    }
}
