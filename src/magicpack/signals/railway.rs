use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput, read_config};
use crate::magicpack::types::*;

// -- Serde structs matching Railway's camelCase schema --

#[derive(Deserialize)]
struct RailwayConfig {
    build: Option<BuildConfig>,
    deploy: Option<DeployConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildConfig {
    build_command: Option<String>,
    dockerfile_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeployConfig {
    start_command: Option<String>,
    build_command: Option<String>,
    healthcheck_path: Option<String>,
    num_replicas: Option<u32>,
    restart_policy_type: Option<String>,
    cron_schedule: Option<String>,
    required_mount_path: Option<String>,
}

// -- Signal --

pub struct RailwaySignal {
    found: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
}

impl RailwaySignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for RailwaySignal {
    fn name(&self) -> &'static str {
        "railway"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if !entry.is_dir && (entry.name == "railway.toml" || entry.name == "railway.json") {
            self.found.push((dir.to_path_buf(), entry.path.clone()));
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut services = Vec::new();
        let mut context = Vec::new();

        for (dir, path) in &self.found {
            let config: RailwayConfig = match read_config(fs, path, self.name()) {
                Some(c) => c,
                None => continue,
            };

            let (svc, ctx) = map_config(config, dir);
            services.push(svc);
            context.push(ctx);
        }

        Ok(SignalOutput {
            services,
            context,
            ..SignalOutput::default()
        })
    }
}

fn map_config(config: RailwayConfig, dir: &Path) -> (Service, DirContext) {
    let deploy = config.deploy.as_ref();
    let build = config.build.as_ref();

    // Build command: deploy.buildCommand takes precedence over build.buildCommand
    let build_command = deploy
        .and_then(|d| d.build_command.clone())
        .or_else(|| build.and_then(|b| b.build_command.clone()));

    let cron_schedule = deploy.and_then(|d| d.cron_schedule.clone());

    let restart = deploy
        .and_then(|d| d.restart_policy_type.as_deref())
        .and_then(|r| match r {
            "ON_FAILURE" => Some(Restart::OnFailure),
            "ALWAYS" => Some(Restart::Always),
            "NEVER" => Some(Restart::Never),
            _ => None,
        });

    let volumes = deploy
        .and_then(|d| d.required_mount_path.as_ref())
        .map(|mount| {
            vec![Volume {
                mount: mount.clone(),
                size_mb: None,
            }]
        })
        .unwrap_or_default();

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

    let svc = Service {
        name,
        dir: dir_normalized.clone(),
        dockerfile: build.and_then(|b| b.dockerfile_path.clone()),
        healthcheck: deploy
            .and_then(|d| d.healthcheck_path.clone())
            .map(Healthcheck::Path),
        replicas: deploy.and_then(|d| d.num_replicas),
        restart,
        schedule: cron_schedule.clone(),
        network: Some(Network::Public),
        exec_mode: if cron_schedule.is_some() {
            Some(ExecMode::Scheduled)
        } else {
            Some(ExecMode::Daemon)
        },
        volumes,
        detected_by: vec!["railway".into()],
        ..Service::default()
    };

    let ctx = DirContext {
        dir: dir_normalized.clone(),
        commands: Commands {
            start: deploy.and_then(|d| d.start_command.clone()),
            build: build_command,
            ..Commands::default()
        },
        ..DirContext::default()
    };

    (svc, ctx)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use crate::magicpack::fs::MemoryFs;
    use crate::magicpack::signals;
    use crate::magicpack::types::*;

    #[test]
    fn toml_basic() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[deploy]
startCommand = "npm start"
buildCommand = "npm run build"
healthcheckPath = "/health"
numReplicas = 2
restartPolicyType = "ON_FAILURE"
"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("npm start"));
        assert_eq!(svc.build(), Some("npm run build"));
        assert_eq!(svc.healthcheck, Some(Healthcheck::Path("/health".into())));
        assert_eq!(svc.replicas, Some(2));
        assert_eq!(svc.restart, Some(Restart::OnFailure));
        assert_eq!(svc.network, Some(Network::Public));
        assert_eq!(svc.exec_mode, Some(ExecMode::Daemon));
        assert!(svc.detected_by.contains(&"railway".to_string()));
    }

    #[test]
    fn json_basic() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.json",
                br#"{
  "deploy": {
    "startCommand": "node dist/index.js",
    "healthcheckPath": "/health",
    "numReplicas": 1,
    "restartPolicyType": "ALWAYS"
  }
}"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("node dist/index.js"));
        assert_eq!(svc.healthcheck, Some(Healthcheck::Path("/health".into())));
        assert_eq!(svc.replicas, Some(1));
        assert_eq!(svc.restart, Some(Restart::Always));
    }

    #[test]
    fn dockerfile_path() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[build]
dockerfilePath = "Dockerfile.prod"
[deploy]
startCommand = "node index.js"
"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(
            disc.services[0].dockerfile.as_deref(),
            Some("Dockerfile.prod")
        );
    }

    #[test]
    fn subdirectory() {
        let fs = MemoryFs::from_bytes(&[
            (
                "apps/api/railway.toml",
                br#"
[deploy]
startCommand = "npm start"
"#,
            ),
            ("apps/api/package.json", b"{\"name\":\"api\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].dir, "apps/api");
        assert_eq!(disc.services[0].name, "api");
    }

    #[test]
    fn cron_schedule() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[deploy]
startCommand = "node cron.js"
cronSchedule = "0 9 * * 1-5"
"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let svc = &disc.services[0];
        assert_eq!(svc.exec_mode, Some(ExecMode::Scheduled));
        assert_eq!(svc.schedule.as_deref(), Some("0 9 * * 1-5"));
    }

    #[test]
    fn volume_mount() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[deploy]
startCommand = "node index.js"
requiredMountPath = "/data"
"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services[0].volumes.len(), 1);
        assert_eq!(disc.services[0].volumes[0].mount, "/data");
    }

    #[test]
    fn no_railway_files() {
        let fs = MemoryFs::new(&[("package.json", "{}")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty());
    }

    #[test]
    fn both_formats() {
        let fs = MemoryFs::from_bytes(&[
            (
                "api/railway.toml",
                br#"
[deploy]
startCommand = "npm start"
"#,
            ),
            (
                "worker/railway.json",
                br#"{
  "deploy": { "startCommand": "node worker.js" }
}"#,
            ),
            ("api/package.json", b"{\"name\":\"api\"}"),
            ("worker/package.json", b"{\"name\":\"worker\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 2);
        let names: Vec<&str> = disc.services.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"api"));
        assert!(names.contains(&"worker"));
    }

    #[test]
    fn build_command_precedence() {
        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[build]
buildCommand = "npm run build:base"
[deploy]
startCommand = "npm start"
buildCommand = "npm run build:deploy"
"#,
            ),
            ("package.json", b"{\"name\":\"app\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // deploy.buildCommand wins over build.buildCommand
        assert_eq!(disc.services[0].build(), Some("npm run build:deploy"));
    }

    #[test]
    fn malformed_config_skipped() {
        let fs = MemoryFs::from_bytes(&[
            (
                "api/railway.toml",
                br#"
[deploy]
startCommand = "npm start"
"#,
            ),
            ("broken/railway.toml", b"this is not valid toml [[["),
            ("broken-json/railway.json", b"{not json}"),
            ("api/package.json", b"{\"name\":\"api\"}"),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // Only the valid config produces a service; broken ones are skipped
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "api");
    }
}
