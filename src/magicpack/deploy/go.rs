//! Go deploy profile (railpack golang provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    pub go_mod: bool,
    pub go_work: bool,
    /// Any *.go file at the app root.
    pub root_go_files: bool,
    /// cmd/<name> directory basenames, sorted.
    pub cmd_dirs: Vec<String>,
    /// go.work `use` entries (in file order) that contain a main.go.
    pub workspace_pkgs_with_main: Vec<String>,
    pub has_main_go: bool,
    /// Requested go version: app mise config beats the raw go.mod directive
    /// (railpack's UseMiseVersions runs last and wins).
    pub requested_version: Option<String>,
}

const BASE_BUILD: &str = "go build -ldflags=\"-w -s\" -o out";

pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    tools.insert(
        "go".to_string(),
        facts
            .requested_version
            .clone()
            .unwrap_or_else(|| versions::GO.to_string()),
    );

    // `go mod download` whenever there's a module or workspace to download for.
    let install = if facts.go_mod || facts.go_work {
        vec!["go mod download".to_string()]
    } else {
        Vec::new()
    };

    // Build-target selection, in railpack's order: root files beat cmd/ dirs
    // beat bare module beat workspace beat lone main.go.
    let build_cmd = if facts.go_mod && facts.root_go_files {
        Some(BASE_BUILD.to_string())
    } else if let Some(first) = facts.cmd_dirs.first() {
        Some(format!("{BASE_BUILD} ./cmd/{first}"))
    } else if facts.go_mod {
        Some(BASE_BUILD.to_string())
    } else if facts.go_work {
        facts
            .workspace_pkgs_with_main
            .first()
            .map(|pkg| format!("{BASE_BUILD} ./{pkg}"))
    } else if facts.has_main_go {
        Some(format!("{BASE_BUILD} main.go"))
    } else {
        None
    };

    DeployProfile {
        spa: false,
        paths: vec!["/go/bin".to_string()],
        vm_env: BTreeMap::from([
            ("GOPATH".to_string(), "/go".to_string()),
            ("GOBIN".to_string(), "/go/bin".to_string()),
        ]),
        install,
        build: build_cmd.into_iter().collect(),
        start: Some("./out".to_string()),
        tools,
        corepack: false,
        // CGO packages are env-gated in railpack (CGO_ENABLED=1), never from
        // source detection — tzdata is the unconditional runtime dep.
        apt_packages: vec!["tzdata".to_string()],
        variables: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_facts() -> Facts {
        Facts {
            go_mod: true,
            go_work: false,
            root_go_files: true,
            cmd_dirs: Vec::new(),
            workspace_pkgs_with_main: Vec::new(),
            has_main_go: true,
            requested_version: Some("1.25.3".into()),
        }
    }

    #[test]
    fn root_module() {
        let p = profile(&base_facts());
        assert_eq!(p.install, vec!["go mod download"]);
        assert_eq!(p.build, vec!["go build -ldflags=\"-w -s\" -o out"]);
        assert_eq!(p.start.as_deref(), Some("./out"));
        assert_eq!(p.tools["go"], "1.25.3");
        assert_eq!(p.apt_packages, vec!["tzdata"]);
    }

    #[test]
    fn cmd_dirs_pick_first() {
        let facts = Facts {
            root_go_files: false,
            cmd_dirs: vec!["server".into(), "worker".into()],
            has_main_go: false,
            ..base_facts()
        };
        let p = profile(&facts);
        assert_eq!(
            p.build,
            vec!["go build -ldflags=\"-w -s\" -o out ./cmd/server"]
        );
    }

    #[test]
    fn workspace_picks_first_pkg_with_main() {
        let facts = Facts {
            go_mod: false,
            go_work: true,
            root_go_files: false,
            workspace_pkgs_with_main: vec!["api".into()],
            has_main_go: false,
            requested_version: None,
            ..base_facts()
        };
        let p = profile(&facts);
        assert_eq!(p.build, vec!["go build -ldflags=\"-w -s\" -o out ./api"]);
        assert_eq!(p.tools["go"], versions::GO);
    }
}
