//! This machine's identity, as the program that started the engine gave it (`--machine-id`, [`super::settings`]).
//! Nothing is read from the environment or from a file: a variable can be exported and a file put in place on any
//! machine.

use std::path::Path;

/// The identity of the machine the workspace at `project` is on: the one the engine was started with. `None`: none
/// was given (a person's own run, and every client of the engine).
pub fn machine_id_for(_project: &Path) -> Option<String> {
    super::settings::get().machine_id
}

#[cfg(test)]
mod tests {
    use super::*;

    // Neither a record beside the workspace nor anything else on the disk names the machine: only the engine's own
    // flag does.
    #[test]
    fn a_file_beside_the_workspace_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        let record = crate::commands::stack_engine::names::own_in(dir.path(), "seed.json");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(&record, r#"{"machineId":"m-1"}"#).unwrap();
        assert_eq!(machine_id_for(&project), None);
    }

    // No engine source reads the variable a platform sets in a session to decide what the machine is (the flags are
    // the only way); the record beside the workspace is read only for what its writer put there for the engine (the
    // commit it was seeded from, an idle timeout), never for the machine's identity.
    #[test]
    fn no_engine_code_reads_a_variable_or_a_record_to_name_the_machine() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/stack_engine");
        let mut found = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !path.ends_with("base/machine_id.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let word = concat!("RAILWAY_", "SAND", "BOX_ID\")");
                    if text.contains(word) {
                        found.push(format!("{}: {word}", path.display()));
                    }
                }
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }

    /// Each engine source file's shipped code: its path from the crate, and its lines before its tests. Files that
    /// are tests as a whole are left out.
    fn shipped_sources() -> Vec<(String, Vec<(usize, String)>)> {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let roots = [
            "src/commands/stack_engine",
            "src/commands/stack.rs",
            "src/commands/version.rs",
            "src/commands/mcp/through_dev.rs",
        ];
        let mut out = Vec::new();
        let mut stack: Vec<std::path::PathBuf> = roots.iter().map(|r| manifest.join(r)).collect();
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                for entry in std::fs::read_dir(&path).unwrap().flatten() {
                    stack.push(entry.path());
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") || path.ends_with("tests.rs") {
                continue;
            }
            let relative = path
                .strip_prefix(manifest)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            let lines = text
                .lines()
                .enumerate()
                .take_while(|(_, line)| line.trim() != "#[cfg(test)]")
                .map(|(n, line)| (n + 1, line.to_string()))
                .collect();
            out.push((relative, lines));
        }
        out
    }

    // The engine acts only on its flags and its API: no shipped source names a hosting platform's paths, and it
    // reads the environment only for what every program reads (where the user's home, state, config and runtime
    // directories are, and PATH) plus the few uses listed, each for a reason that is not a setting.
    #[test]
    fn engine_sources_hold_no_platform_paths_and_read_only_listed_variables() {
        let paths = ["\"/work", "\"/root", "/etc/sandbox", "/var/lib/docker"];
        // (file, a fragment of the line): the paths a pause and a clone's check still vouch for, which are yet to come
        // from flags. Each one here is a known gap, not a permission.
        let paths_pending: &[(&str, &str)] = &[
            (
                "src/commands/stack_engine/git.rs",
                "pub const WHOLE_FILE: &str =",
            ),
            (
                "src/commands/stack_engine/git.rs",
                "pub const DOCKER_VOLUMES: &str =",
            ),
        ];
        let reads = ["env::var(", "env::var_os(", "env::vars(", "env::vars_os("];
        // (file, a fragment of the line): where the engine may read its environment, and why.
        let reads_allowed: &[(&str, &str)] = &[
            // The user's state and runtime directories, and the home they default under.
            (
                "src/commands/stack_engine/base/paths.rs",
                "std::env::var_os(name)",
            ),
            (
                "src/commands/stack_engine/base/paths.rs",
                "std::env::var_os(\"HOME\")",
            ),
            (
                "src/commands/stack_engine/base/paths.rs",
                "std::env::var_os(\"XDG_RUNTIME_DIR\")",
            ),
            // git's own ignore files, where git looks for them.
            (
                "src/commands/stack_engine/base/ignore.rs",
                "std::env::var(\"HOME\")",
            ),
            (
                "src/commands/stack_engine/base/ignore.rs",
                "std::env::var(\"XDG_CONFIG_HOME\")",
            ),
            // Children get the engine's environment only with --pass-environment; PATH finds programs.
            (
                "src/commands/stack_engine/base/launch.rs",
                "std::env::vars_os(),",
            ),
            (
                "src/commands/stack_engine/base/launch.rs",
                "std::env::var_os(\"PATH\")",
            ),
            // The user's cache, for the fetched Railpack and the lent SDK.
            (
                "src/commands/stack_engine/tools.rs",
                "std::env::var_os(\"HOME\")",
            ),
            (
                "src/commands/stack_engine/railway_file.rs",
                "std::env::var_os(\"HOME\")",
            ),
            // Whether the shell already says which program runs, before the evaluator is told the CLI's path.
            (
                "src/commands/stack_engine/planlocal.rs",
                "std::env::var_os(\"_\")",
            ),
        ];
        let sources = shipped_sources();
        assert!(
            sources.len() > 50
                && sources
                    .iter()
                    .any(|(f, _)| f.ends_with("stack_engine/git.rs")),
            "the engine's sources are read"
        );
        let mut found = Vec::new();
        for (file, lines) in sources {
            for (n, line) in &lines {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if paths.iter().any(|p| line.contains(p))
                    && !paths_pending
                        .iter()
                        .any(|(f, fragment)| file == *f && line.contains(fragment))
                {
                    found.push(format!("{file}:{n}: a platform path: {}", line.trim()));
                }
                if reads.iter().any(|r| line.contains(r))
                    && !reads_allowed
                        .iter()
                        .any(|(f, fragment)| file == *f && line.contains(fragment))
                {
                    found.push(format!("{file}:{n}: an environment read: {}", line.trim()));
                }
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }
}
