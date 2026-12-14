use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem, normalize_dir};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::*;

pub struct MonorepoSignal {
    /// All observed files we care about: (dir, filename, full_path)
    observed: Vec<(PathBuf, String, PathBuf)>,
}

impl MonorepoSignal {
    pub fn new() -> Self {
        Self {
            observed: Vec::new(),
        }
    }
}

impl Signal for MonorepoSignal {
    fn name(&self) -> &'static str {
        "monorepo"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        match entry.name.as_str() {
            "pnpm-workspace.yaml"
            | "package.json"
            | "go.work"
            | "Cargo.toml"
            | "turbo.json"
            | "turbo.jsonc"
            | "nx.json"
            | "lerna.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "bun.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json" => {
                self.observed
                    .push((dir.to_path_buf(), entry.name.clone(), entry.path.clone()));
            }
            _ => {}
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        // Group observed files by directory
        let mut by_dir: HashMap<String, Vec<(&str, &Path)>> = HashMap::new();
        for (dir, name, path) in &self.observed {
            let dir_str = dir.to_string_lossy();
            let key = normalize_dir(&dir_str);
            by_dir
                .entry(key.into_owned())
                .or_default()
                .push((name.as_str(), path.as_path()));
        }

        // Find the topmost directory with workspace config (shortest path = root)
        let mut dirs: Vec<&str> = by_dir.keys().map(|s| s.as_str()).collect();
        dirs.sort_by_key(|d| d.len());

        for dir_key in dirs {
            let files = &by_dir[dir_key];

            // Try to detect workspace config at this directory
            let workspace = detect_workspace(files, fs);
            let workspace = match workspace {
                Some(mut w) => {
                    // Determine package manager from lockfiles if JS workspace
                    if w.ws_type.is_empty() {
                        w.ws_type = detect_package_manager(files);
                    }
                    w
                }
                None => continue,
            };

            // Detect orchestrator
            let tool = detect_tool(files, fs);

            // Expand workspace patterns to find packages
            let base_dir = if dir_key == "." { "" } else { dir_key };
            let packages = expand_packages(&workspace, base_dir, fs);

            if packages.is_empty() {
                continue;
            }

            return Ok(SignalOutput {
                monorepo: Some(Monorepo {
                    monorepo_type: workspace.ws_type,
                    tool,
                    packages,
                }),
                ..SignalOutput::default()
            });
        }

        Ok(SignalOutput::default())
    }
}

// -- Workspace detection --

struct WorkspaceConfig {
    ws_type: String,
    patterns: Vec<String>,
}

fn lookup_file<'a>(files: &'a [(&str, &Path)], name: &str) -> Option<&'a Path> {
    files.iter().find(|(n, _)| *n == name).map(|(_, p)| *p)
}

fn detect_workspace(files: &[(&str, &Path)], fs: &dyn FileSystem) -> Option<WorkspaceConfig> {
    // 1. pnpm-workspace.yaml
    if let Some(path) = lookup_file(files, "pnpm-workspace.yaml") {
        if let Some(pnpm) = read_yaml::<PnpmWorkspace>(fs, path) {
            if !pnpm.packages.is_empty() {
                return Some(WorkspaceConfig {
                    ws_type: "pnpm".into(),
                    patterns: pnpm.packages,
                });
            }
        }
    }

    // 2. package.json with workspaces
    if let Some(path) = lookup_file(files, "package.json") {
        if let Ok(bytes) = fs.read_file(path) {
            if let Ok(pkg) = serde_json::from_slice::<RootPackageJson>(&bytes) {
                if let Some(patterns) = extract_workspace_patterns(&pkg.workspaces) {
                    if !patterns.is_empty() {
                        return Some(WorkspaceConfig {
                            ws_type: String::new(), // filled by detect_package_manager
                            patterns,
                        });
                    }
                }
            }
        }
    }

    // 3. go.work
    if let Some(path) = lookup_file(files, "go.work") {
        if let Ok(bytes) = fs.read_file(path) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let dirs = parse_go_work(text);
                if !dirs.is_empty() {
                    return Some(WorkspaceConfig {
                        ws_type: "go".into(),
                        patterns: dirs,
                    });
                }
            }
        }
    }

    // 4. Cargo.toml with [workspace]
    if let Some(path) = lookup_file(files, "Cargo.toml") {
        if let Ok(bytes) = fs.read_file(path) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                if let Ok(cargo) = toml::from_str::<CargoToml>(text) {
                    if let Some(ws) = cargo.workspace {
                        if !ws.members.is_empty() {
                            return Some(WorkspaceConfig {
                                ws_type: "cargo".into(),
                                patterns: ws.members,
                            });
                        }
                    }
                }
            }
        }
    }

    None
}

fn detect_package_manager(files: &[(&str, &Path)]) -> String {
    let has = |name: &str| lookup_file(files, name).is_some();
    if has("pnpm-lock.yaml") {
        "pnpm"
    } else if has("bun.lockb") || has("bun.lock") {
        "bun"
    } else if has("yarn.lock") {
        "yarn"
    } else {
        "npm"
    }
    .into()
}

fn detect_tool(files: &[(&str, &Path)], fs: &dyn FileSystem) -> Option<String> {
    // Turborepo
    for name in ["turbo.json", "turbo.jsonc"] {
        if let Some(path) = lookup_file(files, name) {
            if let Ok(bytes) = fs.read_file(path) {
                if let Ok(turbo) = serde_json::from_slice::<TurboConfig>(&bytes) {
                    if !turbo.pipeline.is_empty() || !turbo.tasks.is_empty() {
                        return Some("turborepo".into());
                    }
                }
            }
        }
    }

    // Nx
    if lookup_file(files, "nx.json").is_some() {
        return Some("nx".into());
    }

    // Lerna
    if lookup_file(files, "lerna.json").is_some() {
        return Some("lerna".into());
    }

    None
}

// -- Glob expansion --

fn expand_packages(
    workspace: &WorkspaceConfig,
    base_dir: &str,
    fs: &dyn FileSystem,
) -> HashMap<String, MonorepoPackage> {
    let mut packages = HashMap::new();
    let mut negations: Vec<String> = Vec::new();

    let package_file = match workspace.ws_type.as_str() {
        "go" => "go.mod",
        "cargo" => "Cargo.toml",
        _ => "package.json",
    };

    for pattern in &workspace.patterns {
        if let Some(neg) = pattern.strip_prefix('!') {
            negations.push(join_dir(base_dir, neg));
            continue;
        }

        if !pattern.contains('*') {
            // Exact path like "tools/cli"
            let dir = join_dir(base_dir, pattern);
            if let Some(pkg) = try_read_package(fs, &dir, package_file, &workspace.ws_type) {
                packages.insert(dir_key(&dir), pkg);
            }
        } else {
            // Glob pattern like "apps/*" or "packages/**"
            // Strip glob parts to get the parent directory to enumerate
            let parent = pattern
                .trim_end_matches("/**")
                .trim_end_matches("/*")
                .trim_end_matches('*')
                .trim_end_matches('/');

            let search_dir = join_dir(base_dir, parent);
            let search_path = if search_dir.is_empty() {
                Path::new(".")
            } else {
                Path::new(&search_dir)
            };

            if let Ok(entries) = fs.read_dir(search_path) {
                for entry in entries {
                    if !entry.is_dir {
                        continue;
                    }
                    let dir = if search_dir.is_empty() || search_dir == "." {
                        entry.name.clone()
                    } else {
                        format!("{search_dir}/{}", entry.name)
                    };
                    if let Some(pkg) = try_read_package(fs, &dir, package_file, &workspace.ws_type)
                    {
                        packages.insert(dir_key(&dir), pkg);
                    }
                }
            }
        }
    }

    // Apply negation patterns as exclusions
    for neg in &negations {
        packages.retain(|_, pkg| pkg.dir != *neg);
    }

    packages
}

fn join_dir(base: &str, rel: &str) -> String {
    let rel = rel.trim_start_matches("./");
    if base.is_empty() || base == "." {
        rel.to_string()
    } else {
        format!("{base}/{rel}")
    }
}

fn dir_key(dir: &str) -> String {
    Path::new(dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.to_string())
}

fn try_read_package(
    fs: &dyn FileSystem,
    dir: &str,
    package_file: &str,
    ws_type: &str,
) -> Option<MonorepoPackage> {
    let pkg_path = Path::new(dir).join(package_file);
    let bytes = fs.read_file(&pkg_path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;

    let name = match ws_type {
        "go" => parse_go_mod_name(text).unwrap_or_else(|| dir_key(dir)),
        "cargo" => toml::from_str::<CargoToml>(text)
            .ok()
            .and_then(|c| c.package.map(|p| p.name))
            .unwrap_or_else(|| dir_key(dir)),
        _ => serde_json::from_str::<PackageJsonName>(text)
            .ok()
            .and_then(|p| p.name)
            .unwrap_or_else(|| dir_key(dir)),
    };

    Some(MonorepoPackage {
        name,
        dir: dir.to_string(),
        watch_patterns: vec![format!("{dir}/**")],
    })
}

// -- Parsers --

fn parse_go_work(text: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut in_use = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "use (" {
            in_use = true;
            continue;
        }
        if line == ")" {
            in_use = false;
            continue;
        }
        if in_use {
            let dir = line.trim_start_matches("./");
            if !dir.is_empty() {
                dirs.push(dir.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("use ") {
            if !rest.contains('(') {
                let dir = rest.trim().trim_start_matches("./");
                if !dir.is_empty() {
                    dirs.push(dir.to_string());
                }
            }
        }
    }
    dirs
}

fn parse_go_mod_name(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(module) = line.trim().strip_prefix("module ") {
            return Some(module.trim().to_string());
        }
    }
    None
}

fn extract_workspace_patterns(value: &Option<serde_json::Value>) -> Option<Vec<String>> {
    let value = value.as_ref()?;
    match value {
        serde_json::Value::Array(arr) => Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
        ),
        serde_json::Value::Object(obj) => {
            if let Some(pkgs) = obj.get("packages") {
                extract_workspace_patterns(&Some(pkgs.clone()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn read_yaml<T: serde::de::DeserializeOwned>(fs: &dyn FileSystem, path: &Path) -> Option<T> {
    let bytes = fs.read_file(path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    serde_yaml::from_str(text).ok()
}

// -- Serde structs --

#[derive(Deserialize)]
struct PnpmWorkspace {
    #[serde(default)]
    packages: Vec<String>,
}

#[derive(Deserialize)]
struct RootPackageJson {
    workspaces: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct PackageJsonName {
    name: Option<String>,
}

#[derive(Deserialize)]
struct TurboConfig {
    #[serde(default)]
    pipeline: HashMap<String, serde_json::Value>,
    #[serde(default)]
    tasks: HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct CargoToml {
    workspace: Option<CargoWorkspaceSection>,
    package: Option<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoWorkspaceSection {
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use crate::magicpack::fs::MemoryFs;
    use crate::magicpack::signals;

    // -- pnpm --

    #[test]
    fn pnpm_workspace() {
        let fs = MemoryFs::new(&[
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'apps/*'\n  - 'packages/*'",
            ),
            ("pnpm-lock.yaml", ""),
            ("apps/api/package.json", r#"{"name": "@myapp/api"}"#),
            ("apps/web/package.json", r#"{"name": "@myapp/web"}"#),
            (
                "packages/shared/package.json",
                r#"{"name": "@myapp/shared"}"#,
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.as_ref().unwrap();
        assert_eq!(mono.monorepo_type, "pnpm");
        assert_eq!(mono.packages.len(), 3);
        assert_eq!(mono.packages["api"].name, "@myapp/api");
        assert_eq!(mono.packages["api"].dir, "apps/api");
        assert_eq!(mono.packages["web"].name, "@myapp/web");
        assert_eq!(mono.packages["shared"].name, "@myapp/shared");
    }

    #[test]
    fn pnpm_watch_patterns() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'"),
            ("apps/api/package.json", r#"{"name": "api"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.packages["api"].watch_patterns, vec!["apps/api/**"]);
    }

    // -- npm --

    #[test]
    fn npm_workspace_array() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"workspaces": ["apps/*", "packages/*"]}"#,
            ),
            ("package-lock.json", ""),
            ("apps/api/package.json", r#"{"name": "@myapp/api"}"#),
            ("packages/lib/package.json", r#"{"name": "@myapp/lib"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.as_ref().unwrap();
        assert_eq!(mono.monorepo_type, "npm");
        assert_eq!(mono.packages.len(), 2);
    }

    #[test]
    fn npm_workspace_object() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"workspaces": {"packages": ["apps/*"]}}"#,
            ),
            ("apps/web/package.json", r#"{"name": "web"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.monorepo_type, "npm");
        assert_eq!(mono.packages.len(), 1);
    }

    // -- yarn --

    #[test]
    fn yarn_workspace() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"workspaces": ["packages/*"]}"#),
            ("yarn.lock", ""),
            ("packages/ui/package.json", r#"{"name": "@co/ui"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.monorepo_type, "yarn");
    }

    // -- bun --

    #[test]
    fn bun_workspace() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"workspaces": ["packages/*"]}"#),
            ("bun.lockb", ""),
            ("packages/core/package.json", r#"{"name": "core"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.monorepo_type, "bun");
    }

    // -- orchestrators --

    #[test]
    fn turbo_detected() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'"),
            (
                "turbo.json",
                r#"{"pipeline": {"build": {"dependsOn": ["^build"]}}}"#,
            ),
            ("apps/api/package.json", r#"{"name": "api"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.tool, Some("turborepo".into()));
    }

    #[test]
    fn turbo_v2_tasks() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'"),
            (
                "turbo.json",
                r#"{"tasks": {"build": {"dependsOn": ["^build"]}}}"#,
            ),
            ("apps/api/package.json", r#"{"name": "api"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.monorepo.unwrap().tool, Some("turborepo".into()));
    }

    #[test]
    fn nx_detected() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"workspaces": ["packages/*"]}"#),
            ("nx.json", r#"{"targetDefaults": {}}"#),
            ("packages/app/package.json", r#"{"name": "app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.monorepo.unwrap().tool, Some("nx".into()));
    }

    #[test]
    fn lerna_detected() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"workspaces": ["packages/*"]}"#),
            ("lerna.json", r#"{"version": "independent"}"#),
            ("packages/app/package.json", r#"{"name": "app"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.monorepo.unwrap().tool, Some("lerna".into()));
    }

    // -- go workspace --

    #[test]
    fn go_workspace() {
        let fs = MemoryFs::new(&[
            (
                "go.work",
                "go 1.21\n\nuse (\n\t./apps/api\n\t./packages/shared\n)",
            ),
            ("apps/api/go.mod", "module github.com/myapp/api\n\ngo 1.21"),
            (
                "packages/shared/go.mod",
                "module github.com/myapp/shared\n\ngo 1.21",
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.monorepo_type, "go");
        assert_eq!(mono.packages.len(), 2);
        assert_eq!(mono.packages["api"].name, "github.com/myapp/api");
        assert_eq!(mono.packages["shared"].name, "github.com/myapp/shared");
    }

    // -- rust workspace --

    #[test]
    fn cargo_workspace() {
        let fs = MemoryFs::new(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]"),
            (
                "crates/core/Cargo.toml",
                "[package]\nname = \"myapp-core\"\nversion = \"0.1.0\"",
            ),
            (
                "crates/cli/Cargo.toml",
                "[package]\nname = \"myapp-cli\"\nversion = \"0.1.0\"",
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.monorepo_type, "cargo");
        assert_eq!(mono.packages.len(), 2);
        assert_eq!(mono.packages["core"].name, "myapp-core");
        assert_eq!(mono.packages["cli"].name, "myapp-cli");
    }

    // -- edge cases --

    #[test]
    fn no_monorepo() {
        let fs = MemoryFs::new(&[("package.json", r#"{"name": "myapp"}"#)]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert!(disc.monorepo.is_none());
    }

    #[test]
    fn package_name_fallback() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'"),
            ("apps/api/package.json", "{}"), // no name field
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.packages["api"].name, "api"); // falls back to dir name
    }

    #[test]
    fn service_to_package_matching() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'"),
            ("apps/api/package.json", r#"{"name": "@myapp/api"}"#),
            (
                "apps/api/railway.toml",
                "[deploy]\nstartCommand = \"npm start\"",
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert!(disc.monorepo.is_some());
        let svc = disc.services.iter().find(|s| s.dir == "apps/api").unwrap();
        assert!(svc.detected_by.iter().any(|d| d == "monorepo:@myapp/api"));
    }

    #[test]
    fn negation_patterns_exclude() {
        let fs = MemoryFs::new(&[
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'apps/*'\n  - '!apps/internal'",
            ),
            ("apps/api/package.json", r#"{"name": "api"}"#),
            ("apps/internal/package.json", r#"{"name": "internal"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert!(mono.packages.contains_key("api"));
        assert!(!mono.packages.contains_key("internal"));
    }

    #[test]
    fn exact_path_pattern() {
        let fs = MemoryFs::new(&[
            ("pnpm-workspace.yaml", "packages:\n  - 'tools/cli'"),
            ("tools/cli/package.json", r#"{"name": "@myapp/cli"}"#),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        let mono = disc.monorepo.unwrap();
        assert_eq!(mono.packages["cli"].name, "@myapp/cli");
        assert_eq!(mono.packages["cli"].dir, "tools/cli");
    }

    #[test]
    fn full_monorepo_integration() {
        let fs = MemoryFs::new(&[
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'apps/*'\n  - 'packages/*'",
            ),
            ("pnpm-lock.yaml", ""),
            (
                "turbo.json",
                r#"{"pipeline": {"build": {"dependsOn": ["^build"]}, "dev": {"cache": false}}}"#,
            ),
            (
                "apps/api/package.json",
                r#"{"name": "@myapp/api", "scripts": {"start": "node index.js", "build": "tsc"}}"#,
            ),
            (
                "apps/api/railway.toml",
                "[deploy]\nstartCommand = \"node dist/index.js\"",
            ),
            (
                "apps/web/package.json",
                r#"{"name": "@myapp/web", "scripts": {"dev": "next dev", "build": "next build"}}"#,
            ),
            (
                "packages/shared/package.json",
                r#"{"name": "@myapp/shared"}"#,
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        // Monorepo detected
        let mono = disc.monorepo.as_ref().unwrap();
        assert_eq!(mono.monorepo_type, "pnpm");
        assert_eq!(mono.tool, Some("turborepo".into()));
        assert_eq!(mono.packages.len(), 3);

        // Railway service at apps/api gets monorepo provenance
        let api_svc = disc.services.iter().find(|s| s.dir == "apps/api");
        assert!(api_svc.is_some());
        assert!(
            api_svc
                .unwrap()
                .detected_by
                .iter()
                .any(|d| d == "monorepo:@myapp/api")
        );
    }
}
