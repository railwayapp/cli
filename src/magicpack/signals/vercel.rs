use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput, read_config};
use crate::magicpack::types::*;

// -- Serde structs for vercel.json --

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VercelConfig {
    build_command: Option<String>,
    install_command: Option<String>,
    dev_command: Option<String>,
    output_directory: Option<String>,
    framework: Option<String>,
    env: Option<HashMap<String, String>>,
}

// -- Signal --

pub struct VercelSignal {
    found: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
}

impl VercelSignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for VercelSignal {
    fn name(&self) -> &'static str {
        "vercel"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if !entry.is_dir && entry.name == "vercel.json" {
            self.found.push((dir.to_path_buf(), entry.path.clone()));
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut services = Vec::new();
        let mut context = Vec::new();

        for (dir, path) in &self.found {
            let config: VercelConfig = match read_config(fs, path, self.name()) {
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

            // Env vars: @-prefixed values are linked secrets (no default)
            let env: Vec<EnvVar> = config
                .env
                .as_ref()
                .map(|map| {
                    map.iter()
                        .map(|(k, v)| EnvVar {
                            key: k.clone(),
                            default: if v.starts_with('@') {
                                None
                            } else {
                                Some(v.clone())
                            },
                            detected_by: vec!["vercel".into()],
                        })
                        .collect()
                })
                .unwrap_or_default();

            services.push(Service {
                name,
                dir: dir_normalized.clone(),
                network: Some(Network::Public),
                exec_mode: Some(ExecMode::Daemon),
                env,
                detected_by: vec!["vercel".into()],
                ..Service::default()
            });

            context.push(DirContext {
                dir: dir_normalized,
                commands: Commands {
                    install: config.install_command,
                    build: config.build_command,
                    dev: config.dev_command,
                    ..Commands::default()
                },
                framework: config.framework,
                output_dir: config.output_directory,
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
            ("vercel.json", b"{}"),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        assert_eq!(svcs.len(), 1);
        let svc = &svcs[0];
        assert_eq!(svc.name, "app");
        assert_eq!(svc.dir, ".");
        assert_eq!(svc.network, Some(Network::Public));
        assert_eq!(svc.exec_mode, Some(ExecMode::Daemon));
        assert!(svc.detected_by.contains(&"vercel".to_string()));
    }

    #[test]
    fn commands() {
        let svcs = discover(&[
            (
                "vercel.json",
                br#"{
  "buildCommand": "next build",
  "installCommand": "pnpm install",
  "devCommand": "next dev"
}"#
                .as_slice(),
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let svc = &svcs[0];
        assert_eq!(svc.build(), Some("next build"));
        // Vercel signal runs before package signal (first-writer-wins)
        assert_eq!(svc.install(), Some("pnpm install"));
        assert_eq!(svc.dev(), Some("next dev"));
    }

    #[test]
    fn framework() {
        let svcs = discover(&[
            ("vercel.json", br#"{ "framework": "nextjs" }"#.as_slice()),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        assert_eq!(svcs[0].framework(), Some("nextjs"));
    }

    #[test]
    fn output_directory() {
        let svcs = discover(&[
            (
                "vercel.json",
                br#"{ "outputDirectory": ".next" }"#.as_slice(),
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        assert_eq!(svcs[0].output_dir(), Some(".next"));
    }

    #[test]
    fn env_vars() {
        let svcs = discover(&[
            (
                "vercel.json",
                br#"{
  "env": {
    "NEXT_PUBLIC_API_URL": "https://api.example.com",
    "NODE_ENV": "production"
  }
}"#
                .as_slice(),
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let env = &svcs[0].env;
        assert_eq!(env.len(), 2);

        let api = env.iter().find(|e| e.key == "NEXT_PUBLIC_API_URL").unwrap();
        assert_eq!(api.default.as_deref(), Some("https://api.example.com"));
        assert!(api.detected_by.contains(&"vercel".to_string()));
    }

    #[test]
    fn env_linked_secrets() {
        let svcs = discover(&[
            (
                "vercel.json",
                br#"{
  "env": {
    "DATABASE_URL": "@database-url",
    "PLAIN_VAR": "literal"
  }
}"#
                .as_slice(),
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let env = &svcs[0].env;
        let db = env.iter().find(|e| e.key == "DATABASE_URL").unwrap();
        assert!(db.default.is_none());

        let plain = env.iter().find(|e| e.key == "PLAIN_VAR").unwrap();
        assert_eq!(plain.default.as_deref(), Some("literal"));
    }

    #[test]
    fn subdirectory() {
        let svcs = discover(&[
            (
                "apps/web/vercel.json",
                br#"{ "framework": "nextjs" }"#.as_slice(),
            ),
            ("apps/web/package.json", b"{\"name\":\"web\"}"),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].dir, "apps/web");
        assert_eq!(svcs[0].name, "web");
    }

    #[test]
    fn empty_config() {
        let svcs = discover(&[
            ("vercel.json", b"{}".as_slice()),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        assert_eq!(svcs.len(), 1);
        assert!(svcs[0].build().is_none());
        // Package signal provides default install command from detected package manager
        assert_eq!(svcs[0].install(), Some("npm install"));
        assert!(svcs[0].env.is_empty());
    }

    #[test]
    fn malformed_skipped() {
        let svcs = discover(&[
            ("vercel.json", b"{not json}".as_slice()),
            ("apps/web/vercel.json", br#"{ "framework": "nextjs" }"#),
            ("apps/web/package.json", b"{\"name\":\"web\"}"),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].name, "web");
    }
}
