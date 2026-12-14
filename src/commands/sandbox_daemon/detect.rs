//! Finding what a service's code is, and its dev command, in process: magicpack (`crate::magicpack`).
//!
//! `launch` is the public sibling of magicpack, and `/state` reports what was found in launch's shape
//! (`modes.<service>.found`), mapped here from magicpack's own types. No binary is looked for, downloaded or spawned.

use std::path::Path;
use std::time::Instant;

use crate::magicpack::types::{Healthcheck, Runtime, Service};

use super::devmode::discover::{
    LaunchHealthcheck, LaunchPackageManager, LaunchRuntime, LaunchSaid, LaunchService,
};

/// What the code at a service's root is, answered by magicpack on `dir`: never panics or errors; when nothing can be
/// said, the reason is the answer.
pub fn discover_in_process(dir: &Path) -> LaunchSaid {
    let unread = |why: &str| LaunchSaid::No {
        reason: format!(
            "launch could not read this service's root ({}), so only railway dev's own watch form was looked for",
            why.chars().take(200).collect::<String>()
        ),
    };
    if !dir.is_dir() {
        return unread("it is not a directory");
    }
    let began = Instant::now();
    let found = match std::panic::catch_unwind(|| crate::magicpack::discover_local(dir)) {
        Ok(Ok(found)) => found,
        Ok(Err(error)) => return unread(&format!("magicpack: {error}")),
        Err(_) => return unread("magicpack: the detection panicked"),
    };
    LaunchSaid::Ok {
        service: found
            .services
            .iter()
            .find(|service| service.dir == "." || service.dir.is_empty())
            .map(service_of)
            .map(Box::new),
        ms: Some(began.elapsed().as_millis() as u64),
    }
}

/// A text magicpack gives, absent when empty.
fn given(value: &Option<String>) -> Option<String> {
    value.clone().filter(|value| !value.is_empty())
}

fn runtime_of(runtime: &Runtime) -> LaunchRuntime {
    LaunchRuntime {
        // The language as magicpack spells it on the wire (`javascript`, `python`, …).
        language: serde_json::to_value(runtime.language)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default(),
        name: runtime.name.clone(),
        version: given(&runtime.version),
        framework: given(&runtime.framework),
        output_dir: given(&runtime.output_dir),
        install: given(&runtime.install),
        build: given(&runtime.build),
        start: given(&runtime.start),
        dev: given(&runtime.dev),
        package_manager: runtime
            .package_manager
            .as_ref()
            .filter(|manager| !manager.name.is_empty())
            .map(|manager| LaunchPackageManager {
                name: manager.name.clone(),
                version: given(&manager.version),
            }),
    }
}

/// One service as launch describes it: the first runtime's language, and for each command the first runtime that has
/// one; the environment as names only.
pub fn service_of(service: &Service) -> LaunchService {
    let runtimes: Vec<LaunchRuntime> = service.runtimes.iter().map(runtime_of).collect();
    let first = |pick: fn(&LaunchRuntime) -> Option<String>| runtimes.iter().find_map(pick);
    LaunchService {
        name: service.name.clone(),
        dir: if service.dir.is_empty() {
            ".".into()
        } else {
            service.dir.clone()
        },
        env: service
            .env
            .iter()
            .map(|variable| variable.key.clone())
            .filter(|key| !key.is_empty())
            .collect(),
        detected_by: service.detected_by.clone(),
        language: runtimes
            .first()
            .map(|runtime| runtime.language.clone())
            .filter(|language| !language.is_empty()),
        framework: first(|r| r.framework.clone()),
        package_manager: first(|r| r.package_manager.as_ref().map(|m| m.name.clone())),
        install: first(|r| r.install.clone()),
        build: first(|r| r.build.clone()),
        start: first(|r| r.start.clone()),
        dev: first(|r| r.dev.clone()),
        dockerfile: given(&service.dockerfile),
        image: given(&service.image),
        healthcheck: match &service.healthcheck {
            Some(Healthcheck::Path(path)) if !path.is_empty() => {
                Some(LaunchHealthcheck::Path { path: path.clone() })
            }
            Some(Healthcheck::Command(command)) if !command.is_empty() => {
                Some(LaunchHealthcheck::Command {
                    command: command.clone(),
                })
            }
            _ => None,
        },
        runtimes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, path: &str, text: &str) {
        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    #[test]
    fn a_node_service_with_a_dev_script_is_found_with_its_dev_command() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "package.json",
            r#"{ "name": "api", "scripts": { "dev": "node --watch server.js", "start": "node server.js" } }"#,
        );
        write(
            dir.path(),
            "server.js",
            "require('http').createServer(() => {}).listen(3000)\n",
        );
        let LaunchSaid::Ok {
            service: Some(service),
            ..
        } = discover_in_process(dir.path())
        else {
            panic!("not found");
        };
        assert_eq!(service.dir, ".");
        assert!(
            service
                .dev
                .as_deref()
                .is_some_and(|dev| dev.contains("dev")),
            "{service:?}"
        );
        assert!(service.start.as_deref().is_some(), "{service:?}");
        assert_eq!(service.language.as_deref(), Some("javascript"));
    }
}
