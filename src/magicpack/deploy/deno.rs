//! Deno deploy profile (railpack deno provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    /// main.{ts,js,mjs,mts} at root, else the first *.{ts,js,mjs,mts} found.
    pub main_file: Option<String>,
    /// App mise config version (railpack reads no other deno version source).
    pub requested_version: Option<String>,
}

pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    tools.insert(
        "deno".to_string(),
        facts
            .requested_version
            .clone()
            .unwrap_or_else(|| versions::DENO.to_string()),
    );

    DeployProfile {
        spa: false,
        paths: Vec::new(),
        vm_env: BTreeMap::new(),
        install: Vec::new(),
        build: facts
            .main_file
            .iter()
            .map(|m| format!("deno cache {m}"))
            .collect(),
        start: facts
            .main_file
            .as_ref()
            .map(|m| format!("deno run --allow-all {m}")),
        tools,
        corepack: false,
        apt_packages: Vec::new(),
        variables: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_file_drives_build_and_start() {
        let p = profile(&Facts {
            main_file: Some("main.ts".into()),
            requested_version: None,
        });
        assert_eq!(p.build, vec!["deno cache main.ts"]);
        assert_eq!(p.start.as_deref(), Some("deno run --allow-all main.ts"));
        assert_eq!(p.tools["deno"], versions::DENO);
        assert!(p.apt_packages.is_empty());
    }

    #[test]
    fn no_main_file_no_commands() {
        let p = profile(&Facts {
            main_file: None,
            requested_version: Some("2.1".into()),
        });
        assert!(p.build.is_empty());
        assert_eq!(p.start, None);
        assert_eq!(p.tools["deno"], "2.1");
    }
}
