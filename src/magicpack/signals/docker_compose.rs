use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput, read_config};
use crate::magicpack::types::*;

// -- Serde structs for compose file --

#[derive(Deserialize)]
struct ComposeFile {
    #[serde(default)]
    services: HashMap<String, ComposeService>,
}

#[derive(Deserialize)]
struct ComposeService {
    image: Option<String>,
    build: Option<BuildField>,
    command: Option<StringOrArray>,
    entrypoint: Option<StringOrArray>,
    environment: Option<EnvironmentField>,
    env_file: Option<StringOrArray>,
    ports: Option<Vec<serde_yaml::Value>>,
    volumes: Option<Vec<String>>,
    deploy: Option<DeployConfig>,
    healthcheck: Option<HealthcheckConfig>,
    restart: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BuildField {
    Simple(String),
    Extended(BuildConfig),
}

#[derive(Deserialize)]
struct BuildConfig {
    context: Option<String>,
    dockerfile: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrArray {
    String(String),
    Array(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EnvironmentField {
    List(Vec<String>),
    Map(HashMap<String, serde_yaml::Value>),
}

#[derive(Deserialize)]
struct DeployConfig {
    replicas: Option<u32>,
    resources: Option<ResourcesConfig>,
}

#[derive(Deserialize)]
struct ResourcesConfig {
    limits: Option<ResourceLimits>,
}

#[derive(Deserialize)]
struct ResourceLimits {
    cpus: Option<String>,
    memory: Option<String>,
}

#[derive(Deserialize)]
struct HealthcheckConfig {
    test: Option<StringOrArray>,
}

// -- Helpers --

/// Classify a filename as a compose file. Returns priority (1=highest) or None.
fn classify_compose_file(name: &str) -> Option<u8> {
    match name {
        "compose.yml" => Some(1),
        "compose.yaml" => Some(2),
        "docker-compose.yml" => Some(3),
        "docker-compose.yaml" => Some(4),
        _ => None,
    }
}

/// Normalize a relative path: collapse `.` components and strip leading `./`.
fn normalize_path(p: &Path) -> String {
    use std::path::Component;
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_string_lossy()),
            _ => parts.push(c.as_os_str().to_string_lossy()),
        }
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn string_or_array_join(soa: &StringOrArray) -> String {
    match soa {
        StringOrArray::String(s) => s.clone(),
        StringOrArray::Array(arr) => arr.join(" "),
    }
}

fn parse_env_field(field: &EnvironmentField, detected_by: &str) -> Vec<EnvVar> {
    match field {
        EnvironmentField::List(list) => list
            .iter()
            .map(|entry| {
                if let Some((key, val)) = entry.split_once('=') {
                    EnvVar {
                        key: key.to_string(),
                        default: Some(val.to_string()),
                        detected_by: vec![detected_by.to_string()],
                    }
                } else {
                    EnvVar {
                        key: entry.clone(),
                        default: None,
                        detected_by: vec![detected_by.to_string()],
                    }
                }
            })
            .collect(),
        EnvironmentField::Map(map) => map
            .iter()
            .map(|(key, val)| EnvVar {
                key: key.clone(),
                default: yaml_value_to_string(val),
                detected_by: vec![detected_by.to_string()],
            })
            .collect(),
    }
}

fn yaml_value_to_string(v: &serde_yaml::Value) -> Option<String> {
    match v {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Null => None,
        _ => None,
    }
}

/// Parse an env file into env var keys (no defaults). Skips comments and blank lines.
fn parse_env_file_keys(contents: &str, detected_by: &str) -> Vec<EnvVar> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let key = line.split('=').next().unwrap_or(line).trim();
            if key.is_empty() {
                return None;
            }
            Some(EnvVar {
                key: key.to_string(),
                default: None,
                detected_by: vec![detected_by.to_string()],
            })
        })
        .collect()
}

/// Parse memory string like "512M", "1G", "256m", "2g" to megabytes.
fn parse_memory(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num_str, multiplier) = if let Some(n) = s.strip_suffix('G').or_else(|| s.strip_suffix('g'))
    {
        (n, 1024)
    } else if let Some(n) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        (n, 1)
    } else {
        // Assume bytes if no suffix — convert to MB
        return s.parse::<u64>().ok().map(|b| (b / (1024 * 1024)) as u32);
    };
    num_str
        .trim()
        .parse::<f64>()
        .ok()
        .map(|n| (n * multiplier as f64).ceil() as u32)
}

fn parse_healthcheck(hc: &HealthcheckConfig) -> Option<Healthcheck> {
    let test = hc.test.as_ref()?;
    match test {
        StringOrArray::String(s) => {
            let s = s.trim();
            if s.eq_ignore_ascii_case("NONE") {
                None
            } else {
                Some(Healthcheck::Command(s.to_string()))
            }
        }
        StringOrArray::Array(arr) => {
            if arr.is_empty() {
                return None;
            }
            // Strip CMD or CMD-SHELL prefix
            let start = if arr[0] == "CMD" || arr[0] == "CMD-SHELL" {
                1
            } else {
                0
            };
            let cmd = arr[start..].join(" ");
            if cmd.is_empty() {
                None
            } else {
                Some(Healthcheck::Command(cmd))
            }
        }
    }
}

fn map_restart(s: &str) -> Option<Restart> {
    match s {
        "always" | "unless-stopped" => Some(Restart::Always),
        "on-failure" => Some(Restart::OnFailure),
        "no" => Some(Restart::Never),
        _ => None,
    }
}

/// Parse a volume spec like "./data:/app/data" or "./data:/app/data:ro".
/// Returns the container mount path for bind mounts, None for named volumes.
fn parse_volume_mount(spec: &str) -> Option<String> {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() >= 2 {
        let host = parts[0];
        let container = parts[1];
        // Bind mounts have host paths starting with . or /
        if host.starts_with('.') || host.starts_with('/') {
            return Some(container.to_string());
        }
    }
    None
}

// -- Signal --

pub struct DockerComposeSignal {
    found: Vec<(PathBuf, PathBuf, u8)>, // (dir, file_path, priority)
}

impl DockerComposeSignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for DockerComposeSignal {
    fn name(&self) -> &'static str {
        "docker_compose"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        if let Some(priority) = classify_compose_file(&entry.name) {
            self.found
                .push((dir.to_path_buf(), entry.path.clone(), priority));
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        // Pick highest-priority compose file per directory
        let mut by_dir: HashMap<String, (PathBuf, u8)> = HashMap::new();
        for (dir, path, priority) in &self.found {
            let dir_key = dir.to_string_lossy().into_owned();
            match by_dir.get(&dir_key) {
                Some((_, existing_priority)) if *existing_priority <= *priority => {}
                _ => {
                    by_dir.insert(dir_key, (path.clone(), *priority));
                }
            }
        }

        let mut services = Vec::new();

        for (dir_key, (path, _)) in &by_dir {
            let compose: ComposeFile = match read_config(fs, path, self.name()) {
                Some(c) => c,
                None => continue,
            };

            let compose_dir = if dir_key == "." || dir_key.is_empty() {
                PathBuf::from(".")
            } else {
                PathBuf::from(dir_key)
            };

            let compose_path = path.to_string_lossy().into_owned();

            for (svc_name, svc) in &compose.services {
                // Need at least a build or image to produce a service
                if svc.build.is_none() && svc.image.is_none() {
                    continue;
                }

                // Resolve dir and dockerfile from build context
                let (service_dir, dockerfile_path) = if let Some(build) = &svc.build {
                    let (build_context, dockerfile) = match build {
                        BuildField::Simple(ctx) => (Some(ctx.as_str()), None),
                        BuildField::Extended(cfg) => {
                            (cfg.context.as_deref(), cfg.dockerfile.as_deref())
                        }
                    };

                    let dir = match build_context {
                        Some(ctx) => normalize_path(&compose_dir.join(ctx)),
                        None => {
                            let s = compose_dir.to_string_lossy();
                            if s.is_empty() {
                                ".".to_string()
                            } else {
                                s.into_owned()
                            }
                        }
                    };

                    let df = dockerfile.map(|df| {
                        if df.contains('/') || dir == "." {
                            df.to_string()
                        } else {
                            format!("{dir}/{df}")
                        }
                    });

                    (dir, df)
                } else {
                    // Image-only service — dir is the compose file's directory
                    let s = compose_dir.to_string_lossy();
                    let dir = if s.is_empty() {
                        ".".to_string()
                    } else {
                        s.into_owned()
                    };
                    (dir, None)
                };

                // Parse command/entrypoint
                let cmd = svc.command.as_ref().map(string_or_array_join);
                let ep = svc.entrypoint.as_ref().map(string_or_array_join);
                let _start = match (ep, cmd) {
                    (Some(e), Some(c)) => Some(format!("{e} {c}")),
                    (Some(e), None) => Some(e),
                    (None, Some(c)) => Some(c),
                    (None, None) => None,
                };

                // Parse environment
                let mut env = svc
                    .environment
                    .as_ref()
                    .map(|e| parse_env_field(e, &compose_path))
                    .unwrap_or_default();

                // Parse env_file — keys only, environment wins on conflicts
                if let Some(ref ef) = svc.env_file {
                    let paths = match ef {
                        StringOrArray::String(s) => vec![s.as_str()],
                        StringOrArray::Array(arr) => arr.iter().map(|s| s.as_str()).collect(),
                    };
                    for rel in paths {
                        let resolved = compose_dir.join(rel);
                        if let Ok(bytes) = fs.read_file(&resolved) {
                            if let Ok(contents) = String::from_utf8(bytes) {
                                let file_path = resolved.to_string_lossy();
                                let file_env = parse_env_file_keys(&contents, &file_path);
                                merge_env_vars(&mut env, &file_env);
                            }
                        }
                    }
                }

                // Network from ports
                let network = if svc.ports.as_ref().is_some_and(|p| !p.is_empty()) {
                    Some(Network::Public)
                } else {
                    Some(Network::Private)
                };

                // Volumes — only bind mounts
                let volumes: Vec<Volume> = svc
                    .volumes
                    .as_ref()
                    .map(|vols| {
                        vols.iter()
                            .filter_map(|v| parse_volume_mount(v))
                            .map(|mount| Volume {
                                mount,
                                size_mb: None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                // Deploy: replicas + resources
                let replicas = svc.deploy.as_ref().and_then(|d| d.replicas);
                let resources = svc.deploy.as_ref().and_then(|d| {
                    let limits = d.resources.as_ref()?.limits.as_ref()?;
                    let cpus = limits
                        .cpus
                        .as_ref()
                        .and_then(|c| c.parse::<f64>().ok())
                        .map(|c| c.ceil() as u32);
                    let memory_mb = limits.memory.as_ref().and_then(|m| parse_memory(m));
                    if cpus.is_some() || memory_mb.is_some() {
                        Some(Resources { cpus, memory_mb })
                    } else {
                        None
                    }
                });

                // Healthcheck
                let healthcheck = svc.healthcheck.as_ref().and_then(parse_healthcheck);

                // Restart
                let restart = svc.restart.as_deref().and_then(map_restart);

                services.push(Service {
                    name: svc_name.clone(),
                    dir: service_dir,
                    image: svc.image.clone(),
                    dockerfile: dockerfile_path,
                    env,
                    network,
                    exec_mode: Some(ExecMode::Daemon),
                    volumes,
                    replicas,
                    resources,
                    healthcheck,
                    restart,
                    detected_by: vec![compose_path.clone()],
                    ..Service::default()
                });
            }
        }

        Ok(SignalOutput {
            services,
            ..SignalOutput::default()
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::magicpack::fs::MemoryFs;

    fn run_signal(files: &[(&str, &[u8])]) -> Vec<Service> {
        let fs = MemoryFs::from_bytes(files);
        let mut signal = DockerComposeSignal::new();

        for (path_str, _) in files {
            let path = PathBuf::from(path_str);
            let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let dir = if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir
            };
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let entry = DirEntry {
                path,
                name,
                is_dir: false,
            };
            signal.observe(&dir, &entry);
        }

        signal.generate(&fs).unwrap().services
    }

    // -- Basic --

    #[test]
    fn basic_compose() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build: .
    command: npm start
"#,
        )]);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "api");
        assert_eq!(services[0].start(), None);
        assert_eq!(services[0].dir, ".");
    }

    #[test]
    fn multi_service() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build: ./api
    command: node server.js
  worker:
    build: ./worker
    command: node worker.js
"#,
        )]);
        assert_eq!(services.len(), 2);
        let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"api"));
        assert!(names.contains(&"worker"));
    }

    #[test]
    fn image_only() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  db:
    image: postgres:15
    environment:
      POSTGRES_DB: myapp
"#,
        )]);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "db");
        assert_eq!(services[0].image.as_deref(), Some("postgres:15"));
        assert!(services[0].dockerfile.is_none());
        let db_env = services[0]
            .env
            .iter()
            .find(|e| e.key == "POSTGRES_DB")
            .unwrap();
        assert_eq!(db_env.default.as_deref(), Some("myapp"));
    }

    #[test]
    fn mixed_build_and_image() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build: .
    command: npm start
  db:
    image: postgres:15
"#,
        )]);
        assert_eq!(services.len(), 2);
        let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"api"));
        assert!(names.contains(&"db"));
        let db = services.iter().find(|s| s.name == "db").unwrap();
        assert_eq!(db.image.as_deref(), Some("postgres:15"));
    }

    // -- Environment --

    #[test]
    fn env_list_format() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    environment:
      - DATABASE_URL=postgres://localhost/db
      - SECRET_KEY
"#,
        )]);
        assert_eq!(services[0].env.len(), 2);
        let db = services[0]
            .env
            .iter()
            .find(|e| e.key == "DATABASE_URL")
            .unwrap();
        assert_eq!(db.default.as_deref(), Some("postgres://localhost/db"));
        let secret = services[0]
            .env
            .iter()
            .find(|e| e.key == "SECRET_KEY")
            .unwrap();
        assert!(secret.default.is_none());
    }

    #[test]
    fn env_map_format() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    environment:
      DATABASE_URL: postgres://localhost/db
      PORT: 3000
      DEBUG: true
"#,
        )]);
        let env = &services[0].env;
        assert_eq!(env.len(), 3);
        let db = env.iter().find(|e| e.key == "DATABASE_URL").unwrap();
        assert_eq!(db.default.as_deref(), Some("postgres://localhost/db"));
        let port = env.iter().find(|e| e.key == "PORT").unwrap();
        assert_eq!(port.default.as_deref(), Some("3000"));
        let debug = env.iter().find(|e| e.key == "DEBUG").unwrap();
        assert_eq!(debug.default.as_deref(), Some("true"));
    }

    // -- Ports / Network --

    #[test]
    fn ports_public() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    ports:
      - "3000:3000"
"#,
        )]);
        assert_eq!(services[0].network, Some(Network::Public));
    }

    #[test]
    fn no_ports_private() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  worker:
    build: .
    command: node worker.js
"#,
        )]);
        assert_eq!(services[0].network, Some(Network::Private));
    }

    // -- Volumes --

    #[test]
    fn volumes_bind_mount() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    volumes:
      - ./data:/app/data
      - ./logs:/app/logs:ro
"#,
        )]);
        assert_eq!(services[0].volumes.len(), 2);
        assert_eq!(services[0].volumes[0].mount, "/app/data");
        assert_eq!(services[0].volumes[1].mount, "/app/logs");
    }

    #[test]
    fn volumes_named_skipped() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    volumes:
      - data_vol:/app/data
"#,
        )]);
        assert!(services[0].volumes.is_empty());
    }

    // -- Resources --

    #[test]
    fn resources_parsed() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    deploy:
      resources:
        limits:
          cpus: "2"
          memory: 512M
"#,
        )]);
        let res = services[0].resources.as_ref().unwrap();
        assert_eq!(res.cpus, Some(2));
        assert_eq!(res.memory_mb, Some(512));
    }

    #[test]
    fn memory_units() {
        assert_eq!(parse_memory("512M"), Some(512));
        assert_eq!(parse_memory("1G"), Some(1024));
        assert_eq!(parse_memory("256m"), Some(256));
        assert_eq!(parse_memory("2g"), Some(2048));
        assert_eq!(parse_memory("1.5G"), Some(1536));
    }

    #[test]
    fn replicas_parsed() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    deploy:
      replicas: 3
"#,
        )]);
        assert_eq!(services[0].replicas, Some(3));
    }

    // -- Restart --

    #[test]
    fn restart_always() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    restart: always
"#,
        )]);
        assert_eq!(services[0].restart, Some(Restart::Always));
    }

    #[test]
    fn restart_on_failure() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    restart: on-failure
"#,
        )]);
        assert_eq!(services[0].restart, Some(Restart::OnFailure));
    }

    #[test]
    fn restart_no() {
        let services = run_signal(&[(
            "docker-compose.yml",
            b"services:\n  app:\n    build: .\n    restart: \"no\"\n",
        )]);
        assert_eq!(services[0].restart, Some(Restart::Never));
    }

    // -- Command --

    #[test]
    fn command_string() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    command: npm start
"#,
        )]);
        // Docker compose commands are used directly by docker, not emitted as start commands
        assert_eq!(services[0].start(), None);
    }

    #[test]
    fn command_array() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    command: ["npm", "start"]
"#,
        )]);
        assert_eq!(services[0].start(), None);
    }

    #[test]
    fn entrypoint_overrides() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    entrypoint: python
    command: app.py
"#,
        )]);
        assert_eq!(services[0].start(), None);
    }

    // -- Build context --

    #[test]
    fn build_context_string() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build: ./api
    command: node server.js
"#,
        )]);
        assert_eq!(services[0].dir, "api");
    }

    #[test]
    fn build_context_extended() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build:
      context: ./api
    command: node server.js
"#,
        )]);
        assert_eq!(services[0].dir, "api");
    }

    #[test]
    fn build_dockerfile_set() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  api:
    build:
      context: ./api
      dockerfile: Dockerfile.prod
"#,
        )]);
        assert_eq!(
            services[0].dockerfile.as_deref(),
            Some("api/Dockerfile.prod")
        );
    }

    // -- Compose file priority --

    #[test]
    fn compose_yml_preferred() {
        let services = run_signal(&[
            (
                "compose.yml",
                br#"
services:
  web:
    build: .
    command: node web.js
"#,
            ),
            (
                "docker-compose.yml",
                br#"
services:
  old:
    build: .
    command: node old.js
"#,
            ),
        ]);
        // compose.yml has priority 1, docker-compose.yml has priority 3
        // Only compose.yml should be parsed
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "web");
    }

    // -- Healthcheck --

    #[test]
    fn healthcheck_cmd_array() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:3000/health"]
"#,
        )]);
        assert_eq!(
            services[0].healthcheck,
            Some(Healthcheck::Command(
                "curl -f http://localhost:3000/health".into()
            ))
        );
    }

    #[test]
    fn healthcheck_string() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    healthcheck:
      test: curl -f http://localhost:3000/health
"#,
        )]);
        assert_eq!(
            services[0].healthcheck,
            Some(Healthcheck::Command(
                "curl -f http://localhost:3000/health".into()
            ))
        );
    }

    #[test]
    fn healthcheck_cmd_shell() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    healthcheck:
      test: ["CMD-SHELL", "pg_isready"]
"#,
        )]);
        assert_eq!(
            services[0].healthcheck,
            Some(Healthcheck::Command("pg_isready".into()))
        );
    }

    // -- Skip variants --

    #[test]
    fn skip_dev_compose() {
        let services = run_signal(&[(
            "docker-compose.dev.yml",
            br#"
services:
  app:
    build: .
    command: npm run dev
"#,
        )]);
        assert!(services.is_empty());
    }

    #[test]
    fn skip_override() {
        let services = run_signal(&[(
            "docker-compose.override.yml",
            br#"
services:
  app:
    build: .
"#,
        )]);
        assert!(services.is_empty());
    }

    // -- Provenance --

    #[test]
    fn detected_by_set() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
"#,
        )]);
        assert!(
            services[0]
                .detected_by
                .contains(&"docker-compose.yml".to_string())
        );
    }

    #[test]
    fn env_provenance() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
    environment:
      - PORT=3000
"#,
        )]);
        assert!(
            services[0].env[0]
                .detected_by
                .contains(&"docker-compose.yml".to_string())
        );
    }

    #[test]
    fn env_file_keys_only() {
        let services = run_signal(&[
            (
                "docker-compose.yml",
                br#"
services:
  app:
    build: .
    environment:
      - PORT=3000
    env_file:
      - .env
"#,
            ),
            (
                ".env",
                b"# comment\nDATABASE_URL=postgres://localhost/db\nSECRET_KEY=hunter2\n",
            ),
        ]);
        assert_eq!(services[0].env.len(), 3);
        // environment wins — PORT has a default
        let port = services[0].env.iter().find(|e| e.key == "PORT").unwrap();
        assert_eq!(port.default.as_deref(), Some("3000"));
        // env_file keys have no defaults
        let db = services[0]
            .env
            .iter()
            .find(|e| e.key == "DATABASE_URL")
            .unwrap();
        assert!(db.default.is_none());
        let secret = services[0]
            .env
            .iter()
            .find(|e| e.key == "SECRET_KEY")
            .unwrap();
        assert!(secret.default.is_none());
    }

    // -- Subdirectory --

    #[test]
    fn subdirectory() {
        let services = run_signal(&[(
            "apps/api/docker-compose.yml",
            br#"
services:
  api:
    build: .
    command: node server.js
"#,
        )]);
        assert_eq!(services[0].dir, "apps/api");
    }

    // -- Exec mode --

    #[test]
    fn exec_mode_daemon() {
        let services = run_signal(&[(
            "docker-compose.yml",
            br#"
services:
  app:
    build: .
"#,
        )]);
        assert_eq!(services[0].exec_mode, Some(ExecMode::Daemon));
    }

    // -- Malformed --

    #[test]
    fn malformed_skipped() {
        let services = run_signal(&[("docker-compose.yml", b"this is not valid yaml [[[")]);
        assert!(services.is_empty());
    }
}
