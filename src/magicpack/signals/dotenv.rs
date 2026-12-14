use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::{DirContext, EnvVar};

/// Priority order for .env file variants (lower index = higher priority).
const ENV_FILE_PRIORITY: &[&str] = &[
    ".env",
    ".env.local",
    ".env.prod",
    ".env.dev",
    ".env.staging",
    ".env.production",
    ".env.development",
    ".env.example",
    ".env.sample",
    ".env.template",
];

pub struct DotEnvSignal {
    dirs: HashMap<PathBuf, Vec<String>>,
}

impl DotEnvSignal {
    pub fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }
}

impl Signal for DotEnvSignal {
    fn name(&self) -> &'static str {
        "dotenv"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        let name = entry.name.as_str();
        if name == ".env" || name.starts_with(".env.") {
            // Use get_mut to avoid allocating a PathBuf when the dir is already tracked.
            if let Some(files) = self.dirs.get_mut(dir) {
                files.push(name.to_string());
            } else {
                self.dirs.insert(dir.to_path_buf(), vec![name.to_string()]);
            }
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let dirs = std::mem::take(&mut self.dirs);
        let mut context = Vec::new();

        for (dir, filenames) in &dirs {
            let env_vars = parse_dir_env_files(dir, filenames, fs);
            if env_vars.is_empty() {
                continue;
            }
            context.push(DirContext {
                dir: dir.to_string_lossy().to_string(),
                env: env_vars,
                ..DirContext::default()
            });
        }

        Ok(SignalOutput {
            context,
            ..SignalOutput::default()
        })
    }
}

/// Parse all .env files in a directory, merge by priority, return deduplicated EnvVars.
fn parse_dir_env_files(dir: &Path, filenames: &[String], fs: &dyn FileSystem) -> Vec<EnvVar> {
    // Sort filenames by priority order
    let mut sorted: Vec<&String> = filenames.iter().collect();
    sorted.sort_by_key(|name| {
        ENV_FILE_PRIORITY
            .iter()
            .position(|p| *p == name.as_str())
            .unwrap_or(usize::MAX)
    });

    let mut seen: HashMap<String, EnvVar> = HashMap::new();

    for filename in sorted {
        let path = dir.join(filename);
        let bytes = match fs.read_file(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };

        let reader = std::io::Cursor::new(&bytes);
        for item in dotenvy::from_read_iter(reader).flatten() {
            let (key, _value) = item;
            if seen.contains_key(&key) {
                // Higher-priority file already claimed this key — just add provenance
                if let Some(existing) = seen.get_mut(&key) {
                    let source = filename.to_string();
                    if !existing.detected_by.contains(&source) {
                        existing.detected_by.push(source);
                    }
                }
                continue;
            }

            seen.insert(
                key.clone(),
                EnvVar {
                    key,
                    default: None,
                    detected_by: vec![filename.to_string()],
                },
            );
        }
    }

    let mut vars: Vec<EnvVar> = seen.into_values().collect();
    vars.sort_by(|a, b| a.key.cmp(&b.key));
    vars
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use crate::magicpack::fs::MemoryFs;
    use crate::magicpack::signals;
    use crate::magicpack::types::Language;

    #[test]
    fn basic_env() {
        let fs = MemoryFs::new(&[
            (
                ".env",
                "DATABASE_URL=postgres://localhost/db\nSECRET_KEY=abc123\n",
            ),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"DATABASE_URL"));
        assert!(keys.contains(&"SECRET_KEY"));
    }

    #[test]
    fn env_comments_and_empty_lines() {
        let fs = MemoryFs::new(&[
            (
                ".env",
                "# this is a comment\n\nFOO=bar\n# another comment\nBAZ=qux\n",
            ),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"FOO"));
        assert!(keys.contains(&"BAZ"));
        assert_eq!(svc.env.len(), 2);
    }

    #[test]
    fn env_example_keys_only() {
        let fs = MemoryFs::new(&[
            (".env.example", "DATABASE_URL=\nAPI_KEY=your-key-here\n"),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let db = svc.env.iter().find(|e| e.key == "DATABASE_URL").unwrap();
        assert!(db.default.is_none());
        assert!(db.detected_by.contains(&".env.example".to_string()));
    }

    #[test]
    fn multiple_env_files_merge() {
        let fs = MemoryFs::new(&[
            (".env", "SHARED=from_env\nONLY_BASE=yes\n"),
            (".env.local", "SHARED=from_local\nONLY_LOCAL=yes\n"),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"SHARED"));
        assert!(keys.contains(&"ONLY_BASE"));
        assert!(keys.contains(&"ONLY_LOCAL"));
        // SHARED should be detected_by .env (higher priority) with .env.local also listed
        let shared = svc.env.iter().find(|e| e.key == "SHARED").unwrap();
        assert_eq!(shared.detected_by[0], ".env");
    }

    #[test]
    fn empty_env_file() {
        let fs = MemoryFs::new(&[
            (".env", ""),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert!(svc.env.is_empty());
    }

    #[test]
    fn env_in_subdirectory() {
        let fs = MemoryFs::new(&[
            ("apps/api/.env", "PORT=3000\n"),
            (
                "apps/api/package.json",
                r#"{"name":"api","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::JavaScript));
        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"PORT"));
    }

    #[test]
    fn quoted_values_parsed() {
        let fs = MemoryFs::new(&[
            (".env", "SINGLE='hello world'\nDOUBLE=\"foo bar\"\n"),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"SINGLE"));
        assert!(keys.contains(&"DOUBLE"));
    }
}
