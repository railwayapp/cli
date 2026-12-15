use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::*;

// -- Procfile Signal --

pub struct HerokuSignal {
    procfiles: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
    app_jsons: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
}

impl HerokuSignal {
    pub fn new() -> Self {
        Self {
            procfiles: Vec::new(),
            app_jsons: Vec::new(),
        }
    }
}

impl Signal for HerokuSignal {
    fn name(&self) -> &'static str {
        "heroku"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        match entry.name.as_str() {
            "Procfile" => self.procfiles.push((dir.to_path_buf(), entry.path.clone())),
            "app.json" => self.app_jsons.push((dir.to_path_buf(), entry.path.clone())),
            _ => {}
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut services = Vec::new();
        let mut context = Vec::new();
        let mut procfile_entries: Vec<(String, String, String)> = Vec::new();

        // -- Procfile: one service per process type --
        for (dir, path) in &self.procfiles {
            let bytes = match fs.read_file(path) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(signal = "heroku", path = %path.display(), error = %e, "failed to read Procfile");
                    continue;
                }
            };

            let text = match std::str::from_utf8(&bytes) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(signal = "heroku", path = %path.display(), error = %e, "invalid utf8 in Procfile");
                    continue;
                }
            };

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }

                let Some((process_type, command)) = line.split_once(':') else {
                    continue;
                };

                let process_type = process_type.trim();
                let command = command.trim();

                if process_type.is_empty() || command.is_empty() {
                    continue;
                }

                // release is a one-off migration command, not a long-running service
                if process_type == "release" {
                    continue;
                }

                let exec_mode = exec_mode_from_procfile(process_type, command);

                procfile_entries.push((
                    dir_normalized.clone(),
                    process_type.to_string(),
                    command.to_string(),
                ));

                // TODO: Procfile start commands are not carried on the Service.
                // Multiple processes share the same dir, so DirContext (keyed by dir)
                // can't hold per-process commands. In practice, the package signal
                // (package.json, Gemfile, etc.) detects the language and commands.
                services.push(Service {
                    name: process_type.to_string(),
                    dir: dir_normalized.clone(),
                    network: Some(if process_type == "web" {
                        Network::Public
                    } else {
                        Network::Private
                    }),
                    exec_mode: Some(exec_mode),
                    detected_by: vec!["heroku".into()],
                    ..Service::default()
                });
            }
        }

        // Deploy-profile start override (railpack procfile semantics): the
        // Procfile unconditionally supplies the deploy start command —
        // web > worker > first entry. Emitted as a partial profile; the
        // package signal's profile fills the remaining fields (field-wise
        // deploy merge, heroku registers earlier so its start wins).
        {
            let mut by_dir: HashMap<String, Vec<(String, String)>> = HashMap::new();
            for (dir, process_type, command) in &procfile_entries {
                by_dir
                    .entry(dir.clone())
                    .or_default()
                    .push((process_type.clone(), command.clone()));
            }
            for (dir, entries) in by_dir {
                let start = entries
                    .iter()
                    .find(|(t, _)| t == "web")
                    .or_else(|| entries.iter().find(|(t, _)| t == "worker"))
                    .or_else(|| entries.first())
                    .map(|(_, cmd)| cmd.clone());
                if let Some(start) = start {
                    context.push(DirContext {
                        dir,
                        deploy: Some(crate::magicpack::types::DeployProfile {
                            start: Some(start),
                            ..Default::default()
                        }),
                        ..DirContext::default()
                    });
                }
            }
        }

        // -- app.json: env vars as context, formation replicas onto services --
        for (dir, path) in &self.app_jsons {
            let config: AppJson = match crate::magicpack::signal::read_config(fs, path, self.name())
            {
                Some(c) => c,
                None => continue,
            };

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            // Env vars → DirContext
            if let Some(env_map) = config.env {
                let env: Vec<EnvVar> = env_map
                    .into_iter()
                    .map(|(key, var)| {
                        let default = var.value.and_then(|v| match v {
                            serde_json::Value::String(s) if !s.is_empty() => Some(s),
                            _ => None,
                        });
                        EnvVar {
                            key,
                            default,
                            detected_by: vec!["heroku".into()],
                        }
                    })
                    .collect();

                if !env.is_empty() {
                    context.push(DirContext {
                        dir: dir_normalized.clone(),
                        env,
                        ..DirContext::default()
                    });
                }
            }

            // Formation replicas → layer onto matching services from this dir
            if let Some(formation) = config.formation {
                for svc in &mut services {
                    if svc.dir == dir_normalized {
                        if let Some(f) = formation.get(&svc.name) {
                            if f.quantity > 0 {
                                svc.replicas = Some(f.quantity);
                            }
                        }
                    }
                }
            }

            // Health check path → apply to services in this dir
            if let Some(hc_path) = config.healthcheck.as_ref().and_then(|h| h.path.as_ref()) {
                for svc in services.iter_mut().filter(|s| s.dir == dir_normalized) {
                    if svc.healthcheck.is_none() {
                        svc.healthcheck = Some(Healthcheck::Path(hc_path.clone()));
                    }
                }
            }

            // Addons → separate backing services (databases, caches, etc.)
            for addon in &config.addons {
                let Some(raw_name) = extract_addon_name(addon) else {
                    continue;
                };
                let Some((svc_name, image)) = addon_to_service(raw_name) else {
                    continue;
                };

                services.push(Service {
                    name: svc_name.to_string(),
                    dir: dir_normalized.clone(),
                    image: Some(image.to_string()),
                    network: Some(Network::Private),
                    exec_mode: Some(ExecMode::Daemon),
                    detected_by: vec!["heroku".into()],
                    ..Service::default()
                });
            }
        }

        Ok(SignalOutput {
            services,
            context,
            ..SignalOutput::default()
        })
    }
}

fn exec_mode_from_procfile(process_type: &str, command: &str) -> ExecMode {
    if process_type == "scheduler"
        || process_type == "cron"
        || command.contains("cron")
        || command.contains("schedule")
    {
        ExecMode::Scheduled
    } else {
        ExecMode::Daemon
    }
}

// -- app.json serde structs --

#[derive(Deserialize)]
struct AppJson {
    #[allow(dead_code)]
    name: Option<String>,
    env: Option<HashMap<String, AppJsonEnvVar>>,
    formation: Option<HashMap<String, AppJsonFormation>>,
    #[serde(default)]
    addons: Vec<serde_json::Value>,
    healthcheck: Option<AppJsonHealthcheck>,
}

#[derive(Deserialize)]
struct AppJsonHealthcheck {
    path: Option<String>,
}

#[derive(Deserialize)]
struct AppJsonEnvVar {
    value: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AppJsonFormation {
    quantity: u32,
}

/// Map Heroku addon names to (service_name, docker_image).
fn addon_to_service(addon: &str) -> Option<(&'static str, &'static str)> {
    // Strip plan suffix: "heroku-postgresql:hobby-dev" → "heroku-postgresql"
    let name = addon.split(':').next().unwrap_or(addon);
    match name {
        "heroku-postgresql" | "postgresql" | "postgres" => Some(("postgresql", "postgres")),
        "heroku-redis" | "redis" | "rediscloud" => Some(("redis", "redis")),
        "memcachier" | "memcached" => Some(("memcached", "memcached")),
        "mongodb" | "mongolab" | "mongohq" => Some(("mongodb", "mongo")),
        _ => None,
    }
}

/// Extract the addon name from an app.json addon entry.
/// Can be a plain string `"heroku-postgresql"` or an object `{"plan": "heroku-postgresql:hobby-dev"}`.
fn extract_addon_name(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(s) => Some(s.as_str()),
        serde_json::Value::Object(obj) => obj.get("plan").and_then(|v| v.as_str()),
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

    // -- Procfile tests --

    #[test]
    fn procfile_single_web() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start"),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.name, "web");
        assert_eq!(svc.network, Some(Network::Public));
        assert_eq!(svc.exec_mode, Some(ExecMode::Daemon));
        assert!(svc.detected_by.contains(&"heroku".to_string()));
    }

    #[test]
    fn procfile_multiple() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start\nworker: node worker.js"),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        let names: Vec<&str> = disc.services.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"web"));
        assert!(names.contains(&"worker"));

        let worker = disc.services.iter().find(|s| s.name == "worker").unwrap();
        assert_eq!(worker.network, Some(Network::Private));
    }

    #[test]
    fn procfile_skips_release() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start\nrelease: npm run migrate"),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "web");
    }

    #[test]
    fn procfile_comments_and_blanks() {
        let fs = MemoryFs::new(&[
            (
                "Procfile",
                "# this is a comment\n\nweb: npm start\n\n# another comment\nworker: node worker.js",
            ),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
    }

    #[test]
    fn procfile_scheduled_by_process_type() {
        let fs = MemoryFs::new(&[
            (
                "Procfile",
                "scheduler: rake scheduled_tasks\ncron: python cron.py",
            ),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        for svc in &disc.services {
            assert_eq!(svc.exec_mode, Some(ExecMode::Scheduled));
            assert_eq!(svc.network, Some(Network::Private));
        }
    }

    #[test]
    fn procfile_scheduled_by_command() {
        let fs = MemoryFs::new(&[
            ("Procfile", "worker: node run-cron-jobs.js"),
            ("package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].exec_mode, Some(ExecMode::Scheduled));
    }

    #[test]
    fn procfile_in_subdirectory() {
        let fs = MemoryFs::new(&[
            (
                "apps/api/Procfile",
                "web: npm start\nworker: node worker.js",
            ),
            ("apps/api/package.json", r#"{"name":"app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        for svc in &disc.services {
            assert_eq!(svc.dir, "apps/api");
        }
    }

    // -- app.json tests --

    #[test]
    fn app_json_env_vars() {
        let fs = MemoryFs::new(&[(
            "app.json",
            r#"{
                "name": "myapp",
                "env": {
                    "DATABASE_URL": { "required": true },
                    "SECRET_KEY": { "value": "default-secret" },
                    "DEBUG": { "value": "" }
                }
            }"#,
        )]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // No services from app.json alone — it's context
        assert!(disc.services.is_empty());

        // But we can't directly inspect context from the public API,
        // so test it combined with a Procfile
    }

    #[test]
    fn app_json_env_vars_layered_onto_procfile() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start"),
            ("package.json", r#"{"name":"app"}"#),
            (
                "app.json",
                r#"{
                    "name": "myapp",
                    "env": {
                        "DATABASE_URL": { "required": true },
                        "SECRET_KEY": { "value": "changeme" }
                    }
                }"#,
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];

        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"DATABASE_URL"));
        assert!(keys.contains(&"SECRET_KEY"));

        let secret = svc.env.iter().find(|e| e.key == "SECRET_KEY").unwrap();
        assert_eq!(secret.default.as_deref(), Some("changeme"));

        // DATABASE_URL has no value / empty → no default
        let db = svc.env.iter().find(|e| e.key == "DATABASE_URL").unwrap();
        assert!(db.default.is_none());
    }

    #[test]
    fn app_json_formation_replicas() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start\nworker: node worker.js"),
            ("package.json", r#"{"name":"app"}"#),
            (
                "app.json",
                r#"{
                    "formation": {
                        "web": { "quantity": 3 },
                        "worker": { "quantity": 5 }
                    }
                }"#,
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        let web = disc.services.iter().find(|s| s.name == "web").unwrap();
        let worker = disc.services.iter().find(|s| s.name == "worker").unwrap();
        assert_eq!(web.replicas, Some(3));
        assert_eq!(worker.replicas, Some(5));
    }

    #[test]
    fn app_json_addons_as_services() {
        let fs = MemoryFs::new(&[(
            "app.json",
            r#"{
                "addons": ["heroku-postgresql", "heroku-redis"]
            }"#,
        )]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        let pg = disc
            .services
            .iter()
            .find(|s| s.name == "postgresql")
            .unwrap();
        assert_eq!(pg.image.as_deref(), Some("postgres"));
        assert_eq!(pg.network, Some(Network::Private));
        assert_eq!(pg.exec_mode, Some(ExecMode::Daemon));

        let redis = disc.services.iter().find(|s| s.name == "redis").unwrap();
        assert_eq!(redis.image.as_deref(), Some("redis"));
    }

    #[test]
    fn app_json_addon_with_plan() {
        let fs = MemoryFs::new(&[(
            "app.json",
            r#"{
                "addons": [{"plan": "heroku-postgresql:hobby-dev"}]
            }"#,
        )]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "postgresql");
        assert_eq!(disc.services[0].image.as_deref(), Some("postgres"));
    }

    #[test]
    fn app_json_unknown_addon_skipped() {
        let fs = MemoryFs::new(&[(
            "app.json",
            r#"{
                "addons": ["heroku-postgresql", "some-unknown-addon"]
            }"#,
        )]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // Only known addons produce services
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "postgresql");
    }

    #[test]
    fn app_json_malformed_skipped() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start"),
            ("package.json", r#"{"name":"app"}"#),
            ("app.json", "not valid json {{{"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // Procfile still works, malformed app.json is skipped
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "web");
    }

    #[test]
    fn app_json_healthcheck() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start"),
            ("package.json", r#"{"name":"app"}"#),
            ("app.json", r#"{"healthcheck":{"path":"/health"}}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let web = disc.services.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(web.healthcheck, Some(Healthcheck::Path("/health".into())));
    }

    #[test]
    fn app_json_no_healthcheck() {
        let fs = MemoryFs::new(&[
            ("Procfile", "web: npm start"),
            ("package.json", r#"{"name":"app"}"#),
            ("app.json", r#"{"env":{"PORT":{"value":"3000"}}}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let web = disc.services.iter().find(|s| s.name == "web").unwrap();
        assert!(web.healthcheck.is_none());
    }
}
