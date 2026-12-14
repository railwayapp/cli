use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput, read_config};
use crate::magicpack::types::*;

// -- Serde structs for fly.toml --

#[derive(Deserialize)]
struct FlyConfig {
    app: Option<String>,
    build: Option<FlyBuild>,
    env: Option<HashMap<String, String>>,
    http_service: Option<FlyHttpService>,
    services: Option<Vec<FlyService>>,
    vm: Option<Vec<FlyVm>>,
    processes: Option<HashMap<String, String>>,
    mounts: Option<Vec<FlyMount>>,
}

#[derive(Deserialize)]
struct FlyBuild {
    dockerfile: Option<String>,
}

#[derive(Deserialize)]
struct FlyHttpService {
    min_machines_running: Option<u32>,
    processes: Option<Vec<String>>,
    #[serde(default)]
    checks: Vec<FlyHttpCheck>,
}

#[derive(Deserialize)]
struct FlyHttpCheck {
    path: Option<String>,
}

#[derive(Deserialize)]
struct FlyService {
    processes: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct FlyVm {
    cpus: Option<u32>,
    memory_mb: Option<u32>,
}

#[derive(Deserialize)]
struct FlyMount {
    destination: Option<String>,
    initial_size: Option<String>,
    processes: Option<Vec<String>>,
}

// -- Signal --

pub struct FlySignal {
    found: Vec<(PathBuf, PathBuf)>, // (dir, file_path)
}

impl FlySignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for FlySignal {
    fn name(&self) -> &'static str {
        "fly"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if !entry.is_dir && entry.name == "fly.toml" {
            self.found.push((dir.to_path_buf(), entry.path.clone()));
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut services = Vec::new();

        for (dir, path) in &self.found {
            let config: FlyConfig = match read_config(fs, path, self.name()) {
                Some(c) => c,
                None => continue,
            };

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            // Name: app field (explicit), fallback to dir basename
            let base_name = config
                .app
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    if dir_normalized == "." {
                        "app".to_string()
                    } else {
                        Path::new(&dir_normalized)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "app".into())
                    }
                });

            // Collect which processes are public (referenced by http_service or [[services]])
            let public_processes = collect_public_processes(&config);

            // Resources from first [[vm]] entry
            let resources = config
                .vm
                .as_ref()
                .and_then(|vms| vms.first())
                .and_then(|vm| {
                    if vm.cpus.is_some() || vm.memory_mb.is_some() {
                        Some(Resources {
                            cpus: vm.cpus,
                            memory_mb: vm.memory_mb,
                        })
                    } else {
                        None
                    }
                });

            // Replicas from http_service.min_machines_running
            let replicas = config
                .http_service
                .as_ref()
                .and_then(|h| h.min_machines_running)
                .filter(|&r| r > 0);

            // Health check path from http_service.checks
            let healthcheck = config
                .http_service
                .as_ref()
                .and_then(|h| h.checks.first())
                .and_then(|c| c.path.clone())
                .map(Healthcheck::Path);

            // Dockerfile
            let dockerfile = config.build.as_ref().and_then(|b| b.dockerfile.clone());

            // Env vars from [env] section
            let env: Vec<EnvVar> = config
                .env
                .as_ref()
                .map(|map| {
                    map.iter()
                        .map(|(k, v)| EnvVar {
                            key: k.clone(),
                            default: Some(v.clone()),
                            detected_by: vec!["fly".into()],
                        })
                        .collect()
                })
                .unwrap_or_default();

            // Mounts
            let all_mounts: Vec<&FlyMount> = config
                .mounts
                .as_ref()
                .map(|m| m.iter().collect())
                .unwrap_or_default();

            if let Some(processes) = config.processes.as_ref().filter(|p| !p.is_empty()) {
                // Multi-process: one service per process
                for proc_name in processes.keys() {
                    // Filter mounts for this process
                    let volumes: Vec<Volume> = all_mounts
                        .iter()
                        .filter(|m| {
                            m.processes
                                .as_ref()
                                .map(|procs| procs.is_empty() || procs.contains(proc_name))
                                .unwrap_or(true)
                        })
                        .filter_map(|m| {
                            m.destination.as_ref().map(|dest| Volume {
                                mount: dest.clone(),
                                size_mb: m.initial_size.as_deref().and_then(parse_volume_size),
                            })
                        })
                        .collect();

                    let network = network_for_process(proc_name, &public_processes);

                    services.push(Service {
                        name: format!("{}-{}", base_name, proc_name),
                        dir: dir_normalized.clone(),
                        network,
                        exec_mode: Some(ExecMode::Daemon),
                        dockerfile: dockerfile.clone(),
                        resources: resources.clone(),
                        replicas,
                        healthcheck: healthcheck.clone(),
                        env: env.clone(),
                        volumes,
                        detected_by: vec!["fly".into()],
                        ..Service::default()
                    });
                }
                continue;
            }

            // Single service (no processes)
            let network = network_for_process("", &public_processes);

            let volumes: Vec<Volume> = all_mounts
                .iter()
                .filter_map(|m| {
                    m.destination.as_ref().map(|dest| Volume {
                        mount: dest.clone(),
                        size_mb: m.initial_size.as_deref().and_then(parse_volume_size),
                    })
                })
                .collect();

            services.push(Service {
                name: base_name,
                dir: dir_normalized,
                network,
                exec_mode: Some(ExecMode::Daemon),
                dockerfile,
                resources,
                replicas,
                healthcheck,
                env,
                volumes,
                detected_by: vec!["fly".into()],
                ..Service::default()
            });
        }

        Ok(SignalOutput {
            services,
            ..SignalOutput::default()
        })
    }
}

/// Determine which processes are public based on http_service and [[services]] config.
///
/// Returns `None` if no http_service/services exist (all private).
/// Returns `Some(vec![])` if http_service/services exist but have no process filter (all public).
/// Returns `Some(vec!["web", ...])` if scoped to specific processes.
fn collect_public_processes(config: &FlyConfig) -> Option<Vec<String>> {
    let has_http = config.http_service.is_some();
    let has_services = config.services.as_ref().is_some_and(|s| !s.is_empty());

    if !has_http && !has_services {
        return None; // No network config → all private
    }

    let mut scoped: Vec<String> = Vec::new();

    if let Some(http) = &config.http_service {
        if let Some(procs) = &http.processes {
            if !procs.is_empty() {
                scoped.extend(procs.iter().cloned());
            } else {
                return Some(Vec::new()); // Empty filter = all public
            }
        } else {
            return Some(Vec::new()); // No filter = all public
        }
    }

    if let Some(svcs) = &config.services {
        for svc in svcs {
            if let Some(procs) = &svc.processes {
                if !procs.is_empty() {
                    scoped.extend(procs.iter().cloned());
                } else {
                    return Some(Vec::new()); // Empty filter = all public
                }
            } else {
                return Some(Vec::new()); // No filter = all public
            }
        }
    }

    if scoped.is_empty() {
        None
    } else {
        Some(scoped)
    }
}

/// Resolve network for a specific process given public_processes result.
fn network_for_process(
    process_name: &str,
    public_processes: &Option<Vec<String>>,
) -> Option<Network> {
    match public_processes {
        None => Some(Network::Private),
        Some(procs) if procs.is_empty() => Some(Network::Public), // all public
        Some(procs) => {
            if procs.iter().any(|p| p == process_name) {
                Some(Network::Public)
            } else {
                Some(Network::Private)
            }
        }
    }
}

/// Parse Fly volume size string like "20gb" or "512mb" into megabytes.
fn parse_volume_size(s: &str) -> Option<u32> {
    let s = s.trim().to_lowercase();
    if s.ends_with("gb") {
        s[..s.len() - 2]
            .trim()
            .parse::<u32>()
            .ok()
            .map(|n| n * 1024)
    } else if s.ends_with("mb") {
        s[..s.len() - 2].trim().parse::<u32>().ok()
    } else if s.ends_with('g') {
        s[..s.len() - 1]
            .trim()
            .parse::<u32>()
            .ok()
            .map(|n| n * 1024)
    } else if s.ends_with('m') {
        s[..s.len() - 1].trim().parse::<u32>().ok()
    } else {
        // Assume MB if no suffix
        s.parse::<u32>().ok()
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
                "fly.toml",
                br#"
app = "myapp"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        let svc = &svcs[0];
        assert_eq!(svc.name, "myapp");
        assert_eq!(svc.dir, ".");
        assert_eq!(svc.exec_mode, Some(ExecMode::Daemon));
        assert!(svc.detected_by.contains(&"fly".to_string()));
    }

    #[test]
    fn dockerfile() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[build]
dockerfile = "Dockerfile.prod"
"#,
            ),
        ]);

        assert_eq!(svcs[0].dockerfile.as_deref(), Some("Dockerfile.prod"));
    }

    #[test]
    fn env_vars() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[env]
PORT = "8080"
NODE_ENV = "production"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        let env = &svcs[0].env;
        assert!(env.len() >= 2);

        let port = env.iter().find(|e| e.key == "PORT").unwrap();
        assert_eq!(port.default.as_deref(), Some("8080"));
        assert!(port.detected_by.contains(&"fly".to_string()));

        let node_env = env.iter().find(|e| e.key == "NODE_ENV").unwrap();
        assert_eq!(node_env.default.as_deref(), Some("production"));
    }

    #[test]
    fn http_service_public() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[http_service]
internal_port = 8080
force_https = true
"#,
            ),
        ]);

        assert_eq!(svcs[0].network, Some(Network::Public));
    }

    #[test]
    fn services_public() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[[services]]
internal_port = 8080
protocol = "tcp"
"#,
            ),
        ]);

        assert_eq!(svcs[0].network, Some(Network::Public));
    }

    #[test]
    fn no_network_private() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"
"#,
            ),
        ]);

        assert_eq!(svcs[0].network, Some(Network::Private));
    }

    #[test]
    fn volumes() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[[mounts]]
source = "data"
destination = "/data"
"#,
            ),
        ]);

        assert_eq!(svcs[0].volumes.len(), 1);
        assert_eq!(svcs[0].volumes[0].mount, "/data");
        assert_eq!(svcs[0].volumes[0].size_mb, None);
    }

    #[test]
    fn volume_size_gb() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[[mounts]]
source = "data"
destination = "/data"
initial_size = "20gb"
"#,
            ),
        ]);

        assert_eq!(svcs[0].volumes[0].size_mb, Some(20480));
    }

    #[test]
    fn volume_size_mb() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[[mounts]]
source = "data"
destination = "/data"
initial_size = "512mb"
"#,
            ),
        ]);

        assert_eq!(svcs[0].volumes[0].size_mb, Some(512));
    }

    #[test]
    fn resources() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[[vm]]
cpus = 2
memory_mb = 1024
"#,
            ),
        ]);

        let res = svcs[0].resources.as_ref().unwrap();
        assert_eq!(res.cpus, Some(2));
        assert_eq!(res.memory_mb, Some(1024));
    }

    #[test]
    fn replicas() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[http_service]
internal_port = 8080
min_machines_running = 3
"#,
            ),
        ]);

        assert_eq!(svcs[0].replicas, Some(3));
    }

    #[test]
    fn processes_multi() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[processes]
web = "bundle exec rails server"
worker = "bundle exec sidekiq"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 2);
        let names: Vec<&str> = svcs.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"myapp-web"));
        assert!(names.contains(&"myapp-worker"));

        // fly.toml process commands are deployment-time config;
        // start commands come from language detection (package signal).
        let web = svcs.iter().find(|s| s.name == "myapp-web").unwrap();
        assert!(web.start().is_none());

        let worker = svcs.iter().find(|s| s.name == "myapp-worker").unwrap();
        assert!(worker.start().is_none());
    }

    #[test]
    fn processes_mount_filter() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[processes]
web = "rails server"
worker = "sidekiq"

[[mounts]]
source = "data"
destination = "/data"
processes = ["worker"]
initial_size = "10gb"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 2);

        let web = svcs.iter().find(|s| s.name == "myapp-web").unwrap();
        assert!(web.volumes.is_empty());

        let worker = svcs.iter().find(|s| s.name == "myapp-worker").unwrap();
        assert_eq!(worker.volumes.len(), 1);
        assert_eq!(worker.volumes[0].mount, "/data");
        assert_eq!(worker.volumes[0].size_mb, Some(10240));
    }

    #[test]
    fn no_processes_single() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[http_service]
internal_port = 8080
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].name, "myapp");
        assert!(svcs[0].start().is_none());
    }

    #[test]
    fn subdirectory() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "apps/api/fly.toml",
                br#"
app = "my-api"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].dir, "apps/api");
        assert_eq!(svcs[0].name, "my-api");
    }

    #[test]
    fn no_app_fallback() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "apps/api/fly.toml",
                br#"
[http_service]
internal_port = 8080
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].name, "api");
    }

    #[test]
    fn processes_network_scoped() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[processes]
web = "rails server"
worker = "sidekiq"

[http_service]
internal_port = 8080
processes = ["web"]
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 2);

        let web = svcs.iter().find(|s| s.name == "myapp-web").unwrap();
        assert_eq!(web.network, Some(Network::Public));

        let worker = svcs.iter().find(|s| s.name == "myapp-worker").unwrap();
        assert_eq!(worker.network, Some(Network::Private));
    }

    #[test]
    fn processes_network_no_filter_all_public() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            (
                "fly.toml",
                br#"
app = "myapp"

[processes]
web = "rails server"
worker = "sidekiq"

[http_service]
internal_port = 8080
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 2);

        let web = svcs.iter().find(|s| s.name == "myapp-web").unwrap();
        assert_eq!(web.network, Some(Network::Public));

        let worker = svcs.iter().find(|s| s.name == "myapp-worker").unwrap();
        assert_eq!(worker.network, Some(Network::Public));
    }

    #[test]
    fn malformed_skipped() {
        let svcs = discover(&[
            ("package.json", b"{\"name\":\"app\"}"),
            ("fly.toml", b"this is not valid toml [[["),
            (
                "apps/api/fly.toml",
                br#"
app = "my-api"
"#,
            ),
        ]);

        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].name, "my-api");
    }

    #[test]
    fn http_service_healthcheck() {
        let svcs = discover(&[(
            "fly.toml",
            br#"
app = "myapp"

[http_service]
  [[http_service.checks]]
    path = "/health"
    interval = "10s"
    timeout = "2s"
"#,
        )]);
        assert_eq!(
            svcs[0].healthcheck,
            Some(Healthcheck::Path("/health".into()))
        );
    }

    #[test]
    fn http_service_no_healthcheck() {
        let svcs = discover(&[(
            "fly.toml",
            br#"
app = "myapp"

[http_service]
  min_machines_running = 1
"#,
        )]);
        assert!(svcs[0].healthcheck.is_none());
    }
}
