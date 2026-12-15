// Static Regex patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::magicpack::fs::FileSystem;

/// Read a text file, returning None on any error.
pub fn read_text(fs: &dyn FileSystem, path: &Path) -> Option<String> {
    let bytes = fs.read_file(path).ok()?;
    String::from_utf8(bytes).ok()
}

/// Normalize a directory path to a string for DirContext.dir.
pub fn dir_string(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    if s.is_empty() || s == "." {
        ".".to_string()
    } else {
        s.into_owned()
    }
}

/// Generate the install command for a package manager.
pub fn install_command(pm: &str) -> Option<String> {
    match pm {
        "npm" => Some("npm install".into()),
        "pnpm" => Some("pnpm install".into()),
        "yarn" | "yarn-classic" => Some("yarn install".into()),
        "bun" => Some("bun install".into()),
        "pip" => Some("pip install -r requirements.txt".into()),
        "poetry" => Some("poetry install".into()),
        "pipenv" => Some("pipenv install".into()),
        "uv" => Some("uv sync".into()),
        "pdm" => Some("pdm install".into()),
        "bundler" => Some("bundle install".into()),
        "composer" => Some("composer install".into()),
        "mix" => Some("mix deps.get".into()),
        _ => None,
    }
}

// -- Version parsing --

/// Strip leading v/V prefix and whitespace.
pub fn strip_version_prefix(s: &str) -> String {
    let trimmed = s.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .to_string()
}

/// Extract a clean version from a semver range string (e.g., ">=20.0.0" → "20", "^18.17.0" → "18").
/// Returns the major version for ranges, exact version for pinned.
static SEMVER_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[>=^~]*[ \t]*([0-9]+)(?:\.([0-9]+)(?:\.([0-9]+))?)?").unwrap());

pub fn extract_semver_version(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let caps = SEMVER_RANGE_RE.captures(s)?;
    let major = caps.get(1)?.as_str();
    let minor = caps.get(2).map(|m| m.as_str());
    let patch = caps.get(3).map(|m| m.as_str());

    // If it starts with a range operator, return just the major
    if s.starts_with(">=") || s.starts_with('^') || s.starts_with('~') || s.starts_with('>') {
        return Some(major.to_string());
    }

    // Otherwise return the full version
    match (minor, patch) {
        (Some(min), Some(pat)) => Some(format!("{major}.{min}.{pat}")),
        (Some(min), None) => Some(format!("{major}.{min}")),
        _ => Some(major.to_string()),
    }
}

/// Extract Python version from requires-python PEP 440 specifier (e.g., ">=3.12" → "3.12").
pub fn extract_python_requires(s: &str) -> Option<String> {
    let s = s.trim();
    let caps = SEMVER_RANGE_RE.captures(s)?;
    let major = caps.get(1)?.as_str();
    let minor = caps.get(2).map(|m| m.as_str());
    match minor {
        Some(min) => Some(format!("{major}.{min}")),
        None => Some(major.to_string()),
    }
}

/// Parse runtime.txt (e.g., "python-3.12.1" → "3.12.1").
pub fn parse_runtime_txt(s: &str) -> Option<String> {
    let s = s.trim();
    s.strip_prefix("python-").map(|v| v.to_string())
}

/// Parse .tool-versions for a specific tool (e.g., "nodejs 20.11.0" → "20.11.0").
pub fn parse_tool_versions(content: &str, tool: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let Some(name) = parts.next() {
            if name == tool {
                return parts.next().map(strip_version_prefix);
            }
        }
    }
    None
}

/// Parse .mise.toml for a specific tool version.
pub fn parse_mise_toml(content: &str, tool: &str) -> Option<String> {
    // Simple TOML parsing: look for `tool = "version"` under [tools]
    let mut in_tools = false;
    for line in content.lines() {
        let line = line.trim();
        if line == "[tools]" {
            in_tools = true;
            continue;
        }
        if line.starts_with('[') {
            in_tools = false;
            continue;
        }
        if in_tools {
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if key == tool {
                    let value = value.trim();
                    // Handle inline table: rust = { version = "1.92", components = "..." }
                    if value.starts_with('{') {
                        return extract_mise_inline_version(value);
                    }
                    let value = value.trim_matches('"').trim_matches('\'');
                    return Some(strip_version_prefix(value));
                }
            }
        }
    }
    None
}

/// Extract version from a mise inline table like `{ version = "1.92", components = "..." }`.
fn extract_mise_inline_version(s: &str) -> Option<String> {
    // Find version = "..." or version = '...' inside the braces
    let inner = s.trim_start_matches('{').trim_end_matches('}');
    for part in inner.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == "version" {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                return Some(strip_version_prefix(v));
            }
        }
    }
    None
}

/// Extract Rust toolchain version from rust-toolchain.toml.
/// Returns None for "stable" or "nightly" — those aren't pinned versions.
pub fn extract_rust_toolchain(content: &str) -> Option<String> {
    // Look for channel = "1.XX.X" under [toolchain]
    let mut in_toolchain = false;
    for line in content.lines() {
        let line = line.trim();
        if line == "[toolchain]" {
            in_toolchain = true;
            continue;
        }
        if line.starts_with('[') {
            in_toolchain = false;
            continue;
        }
        if in_toolchain {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "channel" {
                    let v = value.trim().trim_matches('"');
                    if v == "stable" || v == "nightly" || v.starts_with("nightly-") {
                        return None;
                    }
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Parse a plain-text `rust-toolchain` file (single line: "1.85.0" or "stable").
/// Returns None for "stable" or "nightly".
pub fn extract_rust_toolchain_plain(content: &str) -> Option<String> {
    let v = content.trim();
    if v.is_empty() || v == "stable" || v == "nightly" || v.starts_with("nightly-") {
        return None;
    }
    Some(v.to_string())
}

/// Extract Ruby version from a pessimistic constraint (e.g., "~> 3.3.0" → "3.3.0").
pub fn extract_ruby_constraint(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_prefix("~>").unwrap_or(s).trim();
    let s = s.strip_prefix(">=").unwrap_or(s).trim();
    if s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        Some(s.to_string())
    } else {
        None
    }
}

// -- Dependency detection --

/// Check if any of the patterns appear in the dependency list.
/// Returns the first matching framework name.
pub fn detect_framework<'a>(deps: &[&str], patterns: &[(&str, &'a str)]) -> Option<&'a str> {
    for &(dep_pattern, framework_name) in patterns {
        if deps.iter().any(|d| d.contains(dep_pattern)) {
            return Some(framework_name);
        }
    }
    None
}

/// Detect system dependencies from a list of dependency names.
pub fn detect_system_deps(deps: &[&str], patterns: &[(&str, &[&str])]) -> Vec<String> {
    let mut sys_deps = Vec::new();
    for &(dep_pattern, sys_packages) in patterns {
        if deps.iter().any(|d| d.contains(dep_pattern)) {
            for pkg in sys_packages {
                if !sys_deps.contains(&pkg.to_string()) {
                    sys_deps.push(pkg.to_string());
                }
            }
        }
    }
    sys_deps
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_version_prefix() {
        assert_eq!(strip_version_prefix("v20.11.1"), "20.11.1");
        assert_eq!(strip_version_prefix("V3.12"), "3.12");
        assert_eq!(strip_version_prefix("  20.11.1  "), "20.11.1");
        assert_eq!(strip_version_prefix("3.12"), "3.12");
    }

    #[test]
    fn test_extract_semver_version() {
        assert_eq!(extract_semver_version(">=20.0.0"), Some("20".into()));
        assert_eq!(extract_semver_version("^18.17.0"), Some("18".into()));
        assert_eq!(extract_semver_version("~20.0.0"), Some("20".into()));
        assert_eq!(extract_semver_version("20.11.1"), Some("20.11.1".into()));
        assert_eq!(extract_semver_version("20"), Some("20".into()));
        assert_eq!(extract_semver_version(""), None);
    }

    #[test]
    fn test_extract_python_requires() {
        assert_eq!(extract_python_requires(">=3.12"), Some("3.12".into()));
        assert_eq!(extract_python_requires(">=3.12.0"), Some("3.12".into()));
        assert_eq!(extract_python_requires("3.11"), Some("3.11".into()));
    }

    #[test]
    fn test_parse_runtime_txt() {
        assert_eq!(parse_runtime_txt("python-3.12.1"), Some("3.12.1".into()));
        assert_eq!(
            parse_runtime_txt("  python-3.11.0  "),
            Some("3.11.0".into())
        );
        assert_eq!(parse_runtime_txt("node-20"), None);
    }

    #[test]
    fn test_parse_tool_versions() {
        let content = "nodejs 20.11.0\npython 3.12.1\nruby 3.3.0\n";
        assert_eq!(
            parse_tool_versions(content, "nodejs"),
            Some("20.11.0".into())
        );
        assert_eq!(
            parse_tool_versions(content, "python"),
            Some("3.12.1".into())
        );
        assert_eq!(parse_tool_versions(content, "go"), None);
    }

    #[test]
    fn test_parse_mise_toml() {
        let content = "[tools]\nnode = \"20.11.0\"\npython = \"3.12.1\"\n";
        assert_eq!(parse_mise_toml(content, "node"), Some("20.11.0".into()));
        assert_eq!(parse_mise_toml(content, "python"), Some("3.12.1".into()));
        assert_eq!(parse_mise_toml(content, "go"), None);
    }

    #[test]
    fn test_extract_rust_toolchain() {
        let content = "[toolchain]\nchannel = \"1.85.0\"\n";
        assert_eq!(extract_rust_toolchain(content), Some("1.85.0".into()));

        let content = "[toolchain]\nchannel = \"stable\"\n";
        assert_eq!(extract_rust_toolchain(content), None);

        let content = "[toolchain]\nchannel = \"nightly\"\n";
        assert_eq!(extract_rust_toolchain(content), None);
    }

    #[test]
    fn test_extract_rust_toolchain_plain() {
        assert_eq!(
            extract_rust_toolchain_plain("1.85.0\n"),
            Some("1.85.0".into())
        );
        assert_eq!(extract_rust_toolchain_plain("stable"), None);
        assert_eq!(extract_rust_toolchain_plain("nightly"), None);
        assert_eq!(extract_rust_toolchain_plain("nightly-2024-01-01"), None);
        assert_eq!(extract_rust_toolchain_plain(""), None);
        assert_eq!(extract_rust_toolchain_plain("  "), None);
    }

    #[test]
    fn test_extract_semver_version_edge_cases() {
        // Whitespace handling
        assert_eq!(
            extract_semver_version("  20.11.1  "),
            Some("20.11.1".into())
        );
        // Greater-than (not >=)
        assert_eq!(extract_semver_version(">18"), Some("18".into()));
        // Major.minor without patch
        assert_eq!(extract_semver_version("20.11"), Some("20.11".into()));
        // Range with caret — just major
        assert_eq!(extract_semver_version("^20.11.1"), Some("20".into()));
        // Tilde — just major
        assert_eq!(extract_semver_version("~18.17"), Some("18".into()));
        // Exact pinned
        assert_eq!(extract_semver_version("18.17.0"), Some("18.17.0".into()));
    }

    #[test]
    fn test_extract_ruby_constraint() {
        assert_eq!(extract_ruby_constraint("~> 3.3.0"), Some("3.3.0".into()));
        assert_eq!(extract_ruby_constraint(">= 3.2"), Some("3.2".into()));
        assert_eq!(extract_ruby_constraint("3.3.0"), Some("3.3.0".into()));
    }

    #[test]
    fn test_parse_tool_versions_with_comments() {
        let content = "# this is a comment\nnodejs 20.11.0\n  # another\npython 3.12.1\n";
        assert_eq!(
            parse_tool_versions(content, "nodejs"),
            Some("20.11.0".into())
        );
        assert_eq!(
            parse_tool_versions(content, "python"),
            Some("3.12.1".into())
        );
    }

    #[test]
    fn test_parse_tool_versions_strips_v_prefix() {
        let content = "ruby v3.3.0\n";
        assert_eq!(parse_tool_versions(content, "ruby"), Some("3.3.0".into()));
    }

    #[test]
    fn test_parse_mise_toml_single_quotes() {
        let content = "[tools]\nnode = '22.0.0'\n";
        assert_eq!(parse_mise_toml(content, "node"), Some("22.0.0".into()));
    }

    #[test]
    fn test_parse_mise_toml_inline_table() {
        let content = "[tools]\nrust = { version = \"1.92\", components = \"rustfmt,clippy\" }\nnode = \"22.0.0\"\n";
        assert_eq!(parse_mise_toml(content, "rust"), Some("1.92".into()));
        assert_eq!(parse_mise_toml(content, "node"), Some("22.0.0".into()));
    }

    #[test]
    fn test_parse_mise_toml_stops_at_next_section() {
        let content = "[tools]\nnode = \"20.11.0\"\n[settings]\nverbose = true\n";
        assert_eq!(parse_mise_toml(content, "node"), Some("20.11.0".into()));
        // "verbose" is not a tool
        assert_eq!(parse_mise_toml(content, "verbose"), None);
    }
}
