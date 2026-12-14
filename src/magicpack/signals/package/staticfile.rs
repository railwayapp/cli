use std::path::Path;

use super::DirFiles;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{dir_string, read_text};
use crate::magicpack::types::{Commands, DirContext, Language};

/// Detect pure static sites — projects with HTML files but no language/build system.
/// This is a fallback: it only emits when no language module would claim the directory.
pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if has_language_files(files) {
        return None;
    }

    let root = detect_root(dir, files, fs)?;

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Html),
        output_dir: Some(root),
        commands: Commands::default(),
        ..DirContext::default()
    })
}

/// Returns true if any language-specific file is present, meaning a language module
/// will handle this directory instead.
fn has_language_files(files: &DirFiles) -> bool {
    // Node / JS / TS
    files.package_json
    // Deno
    || files.deno_json || files.deno_jsonc
    // Python
    || files.pyproject_toml || files.setup_py || files.setup_cfg
    || files.requirements_txt || files.pipfile
    // Go
    || files.go_mod
    // Rust
    || files.cargo_toml
    // Ruby
    || files.gemfile
    // PHP
    || files.composer_json || files.index_php
    // Java
    || files.pom_xml || files.build_gradle || files.build_gradle_kts
    // Elixir
    || files.mix_exs
}

/// Detect the static file root directory.
/// Priority: Staticfile config → index.html in this directory.
/// Note: public/index.html is handled naturally — the walker visits public/ as its own
/// directory, so the staticfile module runs there independently.
fn detect_root(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<String> {
    // 1. Explicit Staticfile config
    if files.staticfile_config {
        if let Some(content) = read_text(fs, &dir.join("Staticfile")) {
            if let Some(root) = parse_staticfile_config(&content) {
                return Some(root);
            }
        }
    }

    // 2. index.html in the directory
    if files.index_html {
        return Some(".".into());
    }

    None
}

/// Parse a Staticfile config for the `root:` directive.
/// Format: simple YAML with `root: <directory>`
fn parse_staticfile_config(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("root:") {
            let root = value.trim();
            if !root.is_empty() {
                return Some(root.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_staticfile_config() {
        assert_eq!(parse_staticfile_config("root: dist"), Some("dist".into()));
        assert_eq!(
            parse_staticfile_config("root:  build  "),
            Some("build".into())
        );
        assert_eq!(
            parse_staticfile_config("root: public\n"),
            Some("public".into())
        );
        assert_eq!(
            parse_staticfile_config("# comment\nroot: out"),
            Some("out".into())
        );
        assert_eq!(parse_staticfile_config(""), None);
        assert_eq!(parse_staticfile_config("root:"), None);
    }
}
