//! App-shipped railpack.json overrides for the deploy profile.
//!
//! Railpack reads a railpack.json at the app root (JSONC — comments allowed)
//! and lets it override the generated plan. The deploy profile honors the
//! same fields so apps that carry one get identical commands. Scope matches
//! what railpack's config layer applies on top of providers: step command
//! replacement, deploy start command, package version requests, apt
//! packages, and deploy variables.

use crate::magicpack::fs::FileSystem;
use crate::magicpack::types::DeployProfile;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
pub struct RailpackJson {
    #[serde(default)]
    pub packages: BTreeMap<String, String>,
    #[serde(default, rename = "buildAptPackages")]
    pub build_apt_packages: Vec<String>,
    #[serde(default)]
    pub steps: BTreeMap<String, StepConfig>,
    #[serde(default)]
    pub deploy: DeployConfig,
}

#[derive(Debug, Default, Deserialize)]
pub struct StepConfig {
    #[serde(default)]
    pub commands: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DeployConfig {
    #[serde(default, rename = "startCommand")]
    pub start_command: Option<String>,
    #[serde(default, rename = "aptPackages")]
    pub apt_packages: Vec<String>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
}

pub fn load(dir: &Path, fs: &dyn FileSystem) -> Option<RailpackJson> {
    let bytes = fs.read_file(&dir.join("railpack.json")).ok()?;
    let text = strip_jsonc_comments(&String::from_utf8_lossy(&bytes));
    serde_json::from_str(&text).ok()
}

/// Apply the config on top of a computed profile, the way railpack's config
/// layer overrides provider output.
pub fn overlay(cfg: &RailpackJson, profile: &mut DeployProfile) {
    if let Some(cmds) = cfg.steps.get("install").and_then(|s| s.commands.as_ref()) {
        profile.install = exec_commands(cmds);
    }
    if let Some(cmds) = cfg.steps.get("build").and_then(|s| s.commands.as_ref()) {
        profile.build = exec_commands(cmds);
    }
    if let Some(start) = &cfg.deploy.start_command {
        profile.start = Some(start.clone());
    }
    for (tool, version) in &cfg.packages {
        profile.tools.insert(tool.clone(), version.clone());
    }
    for pkg in cfg
        .build_apt_packages
        .iter()
        .chain(&cfg.deploy.apt_packages)
    {
        if !profile.apt_packages.contains(pkg) {
            profile.apt_packages.push(pkg.clone());
        }
    }
    for (k, v) in &cfg.deploy.variables {
        profile.variables.insert(k.clone(), v.clone());
    }
}

/// Config string commands render as shell execs (`sh -c '<cmd>'`); layer
/// shortcuts (".", "...", "$step") and object commands aren't exec commands.
fn exec_commands(cmds: &[serde_json::Value]) -> Vec<String> {
    cmds.iter()
        .filter_map(|v| v.as_str())
        .filter(|s| *s != "." && *s != "..." && !s.starts_with('$'))
        .map(|s| format!("sh -c '{s}'"))
        .collect()
}

/// Strip // line comments and trailing commas outside of strings (the JSONC
/// subset railpack's config and test files use).
/// Public for the execution-parity renderer, which parses the same JSONC.
pub fn strip_jsonc_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                // Drop to end of line.
                for nc in chars.by_ref() {
                    if nc == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    strip_trailing_commas(&out)
}

/// Remove `,` immediately preceding `}`/`]` (whitespace-tolerant), outside
/// strings.
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = input.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let next = chars[i + 1..].iter().find(|n| !n.is_whitespace());
                if !matches!(next, Some('}') | Some(']')) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_comments_stripped_strings_kept() {
        let text = r#"{
            // a comment
            "url": "https://schema.railpack.com",
            "deploy": { "startCommand": "poetry run python main.py" } // tail
        }"#;
        let stripped = strip_jsonc_comments(text);
        let v: serde_json::Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(v["url"], "https://schema.railpack.com");
        assert_eq!(v["deploy"]["startCommand"], "poetry run python main.py");
    }

    #[test]
    fn overlay_replaces_step_commands_and_start() {
        let cfg: RailpackJson = serde_json::from_str(
            r#"{"steps":{"build":{"commands":["...","npm ci"]}},"deploy":{"startCommand":"run"}}"#,
        )
        .unwrap();
        let mut profile = DeployProfile {
            build: vec!["npm run build".into()],
            ..DeployProfile::default()
        };
        overlay(&cfg, &mut profile);
        assert_eq!(profile.build, vec!["sh -c 'npm ci'"]);
        assert_eq!(profile.start.as_deref(), Some("run"));
    }
}
