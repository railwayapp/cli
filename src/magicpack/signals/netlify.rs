use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput, read_config};
use crate::magicpack::types::*;

// -- Serde structs for netlify.toml --

#[derive(Deserialize)]
struct NetlifyConfig {
    build: Option<NetlifyBuild>,
    dev: Option<NetlifyDev>,
    plugins: Option<Vec<NetlifyPlugin>>,
}

#[derive(Deserialize)]
struct NetlifyBuild {
    command: Option<String>,
    publish: Option<String>,
    environment: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct NetlifyDev {
    command: Option<String>,
}

#[derive(Deserialize)]
struct NetlifyPlugin {
    package: Option<String>,
}

// -- Signal --

pub struct NetlifySignal {
    found: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
}

impl NetlifySignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for NetlifySignal {
    fn name(&self) -> &'static str {
        "netlify"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if !entry.is_dir && entry.name == "netlify.toml" {
            self.found.push((dir.to_path_buf(), entry.path.clone()));
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut services = Vec::new();
        let mut context = Vec::new();

        for (dir, path) in &self.found {
            let config: NetlifyConfig = match read_config(fs, path, self.name()) {
                Some(c) => c,
                None => continue,
            };

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            let name = if dir_normalized == "." {
                "app".to_string()
            } else {
                Path::new(&dir_normalized)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "app".into())
            };

            let build = config.build.as_ref();

            // Extract dev command before config.dev is consumed
            let dev_command = config.dev.and_then(|d| d.command);

            // Env vars from build.environment
            let env: Vec<EnvVar> = build
                .and_then(|b| b.environment.as_ref())
                .map(|map| {
                    map.iter()
                        .map(|(k, v)| EnvVar {
                            key: k.clone(),
                            default: Some(v.clone()),
                            detected_by: vec!["netlify".into()],
                        })
                        .collect()
                })
                .unwrap_or_default();

            // Framework from plugin detection
            let framework = config
                .plugins
                .as_ref()
                .and_then(|plugins| {
                    plugins
                        .iter()
                        .find_map(|p| p.package.as_deref().and_then(plugin_to_framework))
                })
                .map(|s| s.to_string());

            services.push(Service {
                name,
                dir: dir_normalized.clone(),
                network: Some(Network::Public),
                exec_mode: Some(ExecMode::Daemon),
                env,
                detected_by: vec!["netlify".into()],
                ..Service::default()
            });

            context.push(DirContext {
                dir: dir_normalized,
                commands: Commands {
                    build: build.and_then(|b| b.command.clone()),
                    dev: dev_command,
                    ..Commands::default()
                },
                framework,
                output_dir: build.and_then(|b| b.publish.clone()),
                ..DirContext::default()
            });
        }

        Ok(SignalOutput {
            services,
            context,
            ..SignalOutput::default()
        })
    }
}

fn plugin_to_framework(package: &str) -> Option<&'static str> {
    match package {
        "@netlify/plugin-nextjs" => Some("Next.js"),
        "@netlify/plugin-gatsby" => Some("Gatsby"),
        "@netlify/plugin-nuxt" => Some("Nuxt"),
        "@netlify/plugin-angular" => Some("Angular"),
        "@netlify/plugin-astro" => Some("Astro"),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use crate::magicpack::fs::MemoryFs;
    use crate::magicpack::signals;
    use crate::magicpack::types::*;

    fn discover(files: &[(&str, &[u8])]) -> Vec<Service> {
        let fs = MemoryFs::from_bytes(files);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        disc.services
    }

    #[test]
    fn basic() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        let svc = &svcs[0];
        assert_eq!(svc.name, "app");
        assert_eq!(svc.dir, ".");
        assert_eq!(svc.network, Some(Network::Public));
        assert_eq!(svc.exec_mode, Some(ExecMode::Daemon));
        assert!(svc.detected_by.contains(&"netlify".to_string()));
    }

    #[test]
    fn build_command() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"
"#,
            ),
        ]);

        assert_eq!(svcs[0].build(), Some("npm run build"));
    }

    #[test]
    fn dev_command() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[dev]
command = "npm run dev"
"#,
            ),
        ]);

        assert_eq!(svcs[0].dev(), Some("npm run dev"));
    }

    #[test]
    fn publish_dir() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"
publish = "dist"
"#,
            ),
        ]);

        assert_eq!(svcs[0].output_dir(), Some("dist"));
    }

    #[test]
    fn env_vars() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"

[build.environment]
NODE_VERSION = "20"
NPM_FLAGS = "--prefix=/dev/null"
"#,
            ),
        ]);

        let env = &svcs[0].env;
        assert_eq!(env.len(), 2);

        let node = env.iter().find(|e| e.key == "NODE_VERSION").unwrap();
        assert_eq!(node.default.as_deref(), Some("20"));
        assert!(node.detected_by.contains(&"netlify".to_string()));
    }

    #[test]
    fn plugin_nextjs() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"

[[plugins]]
package = "@netlify/plugin-nextjs"
"#,
            ),
        ]);

        assert_eq!(svcs[0].framework(), Some("Next.js"));
    }

    #[test]
    fn plugin_unknown_ignored() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "netlify.toml",
                br#"
[build]
command = "npm run build"

[[plugins]]
package = "@netlify/plugin-lighthouse"
"#,
            ),
        ]);

        assert!(svcs[0].framework().is_none());
    }

    #[test]
    fn subdirectory() {
        let svcs = discover(&[
            ("apps/web/package.json", b"{\"name\":\"web\"}"),
            (
                "apps/web/netlify.toml",
                br#"
[build]
command = "npm run build"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].dir, "apps/web");
        assert_eq!(svcs[0].name, "web");
    }

    #[test]
    fn empty_config() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            ("netlify.toml", b""),
        ]);

        assert_eq!(svcs.len(), 1);
        assert!(svcs[0].build().is_none());
        assert!(svcs[0].env.is_empty());
    }

    #[test]
    fn malformed_skipped() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            ("netlify.toml", b"this is not valid toml [[["),
            ("apps/web/package.json", b"{\"name\":\"web\"}"),
            (
                "apps/web/netlify.toml",
                br#"
[build]
command = "npm run build"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].name, "web");
    }
}
