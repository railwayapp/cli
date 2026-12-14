//! Rust deploy profile (railpack rust provider semantics).
//!
//! Railpack's `install` step is a BuildKit dependency-layer trick (build a
//! dummy main against Cargo.toml, then `rm -rf src …`) — destructive on a
//! real source tree, so the deploy profile emits no install commands and the
//! parity harness masks that family for rust.

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    /// Workspace member package name railpack would build (`--package <name>`).
    pub workspace_binary: Option<String>,
    /// Non-workspace binaries: package name when src/main.rs exists, then
    /// src/bin/* file stems in sorted order.
    pub bins: Vec<String>,
    /// Cargo.toml `package.default-run`.
    pub default_run: Option<String>,
    /// Requested rust version (railpack's source order, last wins): edition
    /// floor < rust-version.txt/.rust-version < Cargo.toml rust-version <
    /// rust-toolchain.toml channel < app mise config.
    pub requested_version: Option<String>,
}

pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    tools.insert(
        "rust".to_string(),
        facts
            .requested_version
            .clone()
            .unwrap_or_else(|| versions::RUST.to_string()),
    );

    let mut build = Vec::new();
    if let Some(ws) = &facts.workspace_binary {
        build.push("mkdir -p bin".to_string());
        build.push(format!("cargo build --release --package {ws}"));
        build.push(format!("cp target/release/{ws} bin"));
    } else if !facts.bins.is_empty() {
        build.push("mkdir -p bin".to_string());
        build.push("cargo build --release".to_string());
        for bin in &facts.bins {
            build.push(format!("cp target/release/{bin} bin"));
        }
    }

    let start = if let Some(ws) = &facts.workspace_binary {
        Some(format!("./bin/{ws}"))
    } else if facts.bins.len() == 1 {
        Some(format!("./bin/{}", facts.bins[0]))
    } else if facts.bins.len() > 1 {
        // Multiple binaries: only an explicit default-run picks the start.
        facts.default_run.as_ref().map(|dr| format!("./bin/{dr}"))
    } else {
        None
    };

    DeployProfile {
        spa: false,
        paths: Vec::new(),
        vm_env: BTreeMap::new(),
        install: Vec::new(),
        build,
        start,
        tools,
        corepack: false,
        apt_packages: Vec::new(),
        // Lets Rocket apps accept non-local connections; railpack sets it for
        // every rust app.
        variables: BTreeMap::from([("ROCKET_ADDRESS".to_string(), "0.0.0.0".to_string())]),
    }
}

/// Edition → minimum rust version, as railpack maps it.
pub fn edition_floor(edition: &str) -> Option<&'static str> {
    match edition {
        "2015" => Some("1.30.0"),
        "2018" => Some("1.55.0"),
        "2021" => Some("1.84.0"),
        "2024" => Some("1.85.1"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_build_and_start() {
        let p = profile(&Facts {
            workspace_binary: Some("binary".into()),
            bins: Vec::new(),
            default_run: None,
            requested_version: None,
        });
        assert_eq!(
            p.build,
            vec![
                "mkdir -p bin",
                "cargo build --release --package binary",
                "cp target/release/binary bin"
            ]
        );
        assert_eq!(p.start.as_deref(), Some("./bin/binary"));
        assert_eq!(p.tools["rust"], versions::RUST);
        assert_eq!(p.variables["ROCKET_ADDRESS"], "0.0.0.0");
    }

    #[test]
    fn multiple_bins_uses_default_run() {
        let p = profile(&Facts {
            workspace_binary: None,
            bins: vec!["app".into(), "bin1".into(), "bin2".into()],
            default_run: Some("bin1".into()),
            requested_version: Some("1.84.0".into()),
        });
        assert_eq!(
            p.build,
            vec![
                "mkdir -p bin",
                "cargo build --release",
                "cp target/release/app bin",
                "cp target/release/bin1 bin",
                "cp target/release/bin2 bin"
            ]
        );
        assert_eq!(p.start.as_deref(), Some("./bin/bin1"));
    }
}
