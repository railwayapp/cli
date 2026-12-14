//! Railpack default tool versions and version-request normalization.
//!
//! Mirrors railpack at the tag pinned in `tests/railpack_parity/RAILPACK_VERSION`.
//! Every constant here is parity-load-bearing: the harness compares the
//! requested versions magicpack emits against `railpack prepare`'s
//! `resolvedPackages[*].requestedVersion` per fixture.

pub const NODE: &str = "22";
pub const BUN: &str = "latest";
pub const PNPM: &str = "9";
pub const YARN_CLASSIC: &str = "1";
pub const YARN_BERRY: &str = "2";
pub const PYTHON: &str = "3.13";
pub const GO: &str = "1.25";
pub const RUST: &str = "1.89";
pub const RUBY: &str = "3.4.6";
pub const JDK: &str = "21";
pub const GRADLE: &str = "8";
pub const MAVEN: &str = "latest";
pub const ERLANG: &str = "27.3";
pub const ELIXIR: &str = "1.18";
pub const DENO: &str = "2";

/// Version for `tool` from the app's own mise config files. Railpack runs
/// `mise` in the app dir and lets tools sourced from app-dir files override
/// every other version source (UseMiseVersions runs last) — mirrored here by
/// checking the files mise reads, in its precedence order. `aliases` covers
/// the asdf-style names .tool-versions uses ("golang", "nodejs");
/// `idiomatic_files` are the tool's plain version files mise also reads
/// (".python-version", ".nvmrc", …).
pub fn app_mise_version(
    dir: &std::path::Path,
    fs: &dyn crate::magicpack::fs::FileSystem,
    aliases: &[&str],
    idiomatic_files: &[&str],
) -> Option<String> {
    use crate::magicpack::signals::package::common::{parse_mise_toml, parse_tool_versions};
    for file in ["mise.toml", ".mise.toml"] {
        if let Ok(bytes) = fs.read_file(&dir.join(file)) {
            let content = String::from_utf8_lossy(&bytes);
            if let Some(v) = aliases.iter().find_map(|a| parse_mise_toml(&content, a)) {
                return Some(v);
            }
        }
    }
    if let Ok(bytes) = fs.read_file(&dir.join(".tool-versions")) {
        let content = String::from_utf8_lossy(&bytes);
        if let Some(v) = aliases
            .iter()
            .find_map(|a| parse_tool_versions(&content, a))
        {
            return Some(v);
        }
    }
    for file in idiomatic_files {
        if let Ok(bytes) = fs.read_file(&dir.join(file)) {
            let v = String::from_utf8_lossy(&bytes).trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// First `X[.Y[.Z]]` group in a string (railpack's ExtractSemverVersion) —
/// how it reads version files like rust-toolchain.toml channels.
pub fn extract_semver(s: &str) -> Option<String> {
    let s = s.trim();
    let bytes = s.as_bytes();
    let start = bytes.iter().position(|b| b.is_ascii_digit())?;
    let mut end = start;
    let mut dots = 0;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_digit() {
            end += 1;
        } else if b == b'.' && dots < 2 && end + 1 < bytes.len() && bytes[end + 1].is_ascii_digit()
        {
            dots += 1;
            end += 1;
        } else {
            break;
        }
    }
    Some(s[start..end].to_string())
}

/// Normalize a version request the way railpack's resolver does before
/// handing it to mise (`resolveToFuzzyVersion`):
/// empty/`*` → `latest`; `>=22 <23` → `22`; `^14.3.2` → `14`; `~14.3.2` →
/// `14.3.2` (tilde keeps the full version); strip a `v` prefix; `14.x` → `14`.
pub fn fuzzy_version(version: &str) -> String {
    let version = version.trim();

    if version.is_empty() || version == "*" {
        return "latest".into();
    }

    // Range notation (e.g. ">=22 <23", ">= 22", ">=20.0.0"): major of the >= bound.
    if version.contains(">=") || version.contains('<') {
        let parts: Vec<&str> = version.split_whitespace().collect();
        for (i, part) in parts.iter().enumerate() {
            if let Some(v) = part.strip_prefix(">=") {
                let v = if v.is_empty() && i + 1 < parts.len() {
                    parts[i + 1]
                } else {
                    v
                };
                return v.trim().split('.').next().unwrap_or_default().into();
            }
        }
    }

    // Caret keeps only the major version.
    if let Some(rest) = version.strip_prefix('^') {
        return rest.split('.').next().unwrap_or_default().into();
    }

    let version = version.strip_prefix('~').unwrap_or(version);
    let version = version.strip_prefix('v').unwrap_or(version);
    let version = version.replace(".x", "");
    version.trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Railpack's own TestResolveToFuzzyVersion table.
    #[test]
    fn fuzzy_version_matches_railpack() {
        let cases = [
            ("14", "14"),
            ("18.2", "18.2"),
            ("18.3.2", "18.3.2"),
            ("14.x", "14"),
            ("14.2.x", "14.2"),
            (">=22 <23", "22"),
            (">= 22", "22"),
            (">=22.1 <23", "22"),
            (">=22.1.3 <23", "22"),
            (">=20.0.0", "20"),
            (">=20.4", "20"),
            ("^14.3.2", "14"),
            ("^14.3", "14"),
            ("^20.0.0", "20"),
            ("^14", "14"),
            ("~14.3.2", "14.3.2"),
            ("v14.3.2", "14.3.2"),
            ("", "latest"),
            ("*", "latest"),
            ("  14.3  ", "14.3"),
            ("14.x.x", "14"),
        ];
        for (input, expected) in cases {
            assert_eq!(fuzzy_version(input), expected, "input: {input:?}");
        }
    }
}
