// Static Regex/AhoCorasick patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use aho_corasick::AhoCorasick;
use regex::bytes::Regex;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::{DirContext, EnvVar};

// -- Language groups --

#[derive(Debug, Clone, Copy)]
enum ConfigLang {
    TypeScript,
    Go,
    Python,
}

fn ext_to_config_lang(ext: &str) -> Option<ConfigLang> {
    match ext {
        "ts" | "tsx" => Some(ConfigLang::TypeScript),
        "go" => Some(ConfigLang::Go),
        "py" => Some(ConfigLang::Python),
        _ => None,
    }
}

/// Check if the filename stem suggests a configuration file.
/// Case-insensitive substring search without heap allocation.
fn is_config_filename(name: &str) -> bool {
    let stem = match name.rfind('.') {
        Some(i) => &name[..i],
        None => return false,
    };
    let bytes = stem.as_bytes();
    contains_ignore_ascii_case(bytes, b"config")
        || contains_ignore_ascii_case(bytes, b"env")
        || contains_ignore_ascii_case(bytes, b"settings")
        || contains_ignore_ascii_case(bytes, b"environment")
}

/// Case-insensitive substring search on byte slices. No allocation.
fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

// -- Aho-Corasick pre-filters --

static TS_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "z.string(",
        "z.number(",
        "z.object(",
        "z.enum(",
        "z.coerce.",
        "z.boolean(",
        "z.array(",
        "z.infer",
    ])
    .unwrap()
});

static GO_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["env:\"", "envconfig:\""]).unwrap());

static PYTHON_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["BaseSettings", "BaseConfig"]).unwrap());

fn pre_filter_for(lang: ConfigLang) -> &'static AhoCorasick {
    match lang {
        ConfigLang::TypeScript => &TS_AC,
        ConfigLang::Go => &GO_AC,
        ConfigLang::Python => &PYTHON_AC,
    }
}

// -- Regex patterns --

// Zod: KEY: z.something().default(value)
static ZOD_DEFAULT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"([A-Z][A-Z0-9_]+)[ \t]*:[ \t]*z\.[^,}]+\.default\([ \t]*["']?([^"')]+?)["']?[ \t]*\)"#,
    )
    .unwrap()
});

// Zod: KEY: z.something (no default)
static ZOD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"([A-Z][A-Z0-9_]+)[ \t]*:[ \t]*z\."#).unwrap());

// Go: `... env:"KEY" ... default:"VAL" ...`
static GO_DEFAULT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"`[^`]*env:"([A-Z][A-Z0-9_]+)"[^`]*default:"([^"]*)"[^`]*`"#).unwrap()
});

// Go: `... env:"KEY,..." ...`
static GO_ENV_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*env:"([A-Z][A-Z0-9_]+)[,"][^`]*`"#).unwrap());

// Go: `... envconfig:"KEY,..." ...`
static GO_ENVCONFIG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*envconfig:"([A-Z][A-Z0-9_]+)[,"][^`]*`"#).unwrap());

// Pydantic: class Foo(BaseSettings): or class Foo(BaseConfig):
static PYDANTIC_CLASS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"class[ \t]+[a-zA-Z0-9_]+\([^)]*(?:BaseSettings|BaseConfig)[^)]*\)[ \t]*:"#)
        .unwrap()
});

// Pydantic: field_name: type
static PYDANTIC_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^[ \t]+([a-z][a-z0-9_]*)[ \t]*:[ \t]*[a-zA-Z0-9_]+"#).unwrap());

// Pydantic: env_prefix = "PREFIX_" (v1 class Config style)
// or: model_config = SettingsConfigDict(env_prefix="PREFIX_") (v2 style)
static PYDANTIC_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"env_prefix[ \t]*=[ \t]*["']([A-Z_]+)["']"#).unwrap());

// Pydantic: Field(..., env="CUSTOM_NAME")
static PYDANTIC_EXPLICIT_ENV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Field\([^)]*env[ \t]*=[ \t]*["']([A-Z][A-Z0-9_]+)["']"#).unwrap()
});

fn extract_match(captures: &regex::bytes::Captures<'_>, group: usize) -> Option<String> {
    captures
        .get(group)
        .map(|m| std::str::from_utf8(m.as_bytes()).unwrap().to_string())
}

// -- Extraction functions --

fn extract_zod(bytes: &[u8], file_path: &str) -> Vec<EnvVar> {
    let mut seen: HashMap<String, EnvVar> = HashMap::new();

    // First pass: extract vars with defaults
    for caps in ZOD_DEFAULT_RE.captures_iter(bytes) {
        if let Some(key) = extract_match(&caps, 1) {
            let default = extract_match(&caps, 2);
            seen.entry(key.clone()).or_insert(EnvVar {
                key,
                default,
                detected_by: vec![file_path.to_string()],
            });
        }
    }

    // Second pass: extract vars without defaults (skip already-seen)
    for caps in ZOD_RE.captures_iter(bytes) {
        if let Some(key) = extract_match(&caps, 1) {
            seen.entry(key.clone()).or_insert(EnvVar {
                key,
                default: None,
                detected_by: vec![file_path.to_string()],
            });
        }
    }

    seen.into_values().collect()
}

fn extract_go(bytes: &[u8], file_path: &str) -> Vec<EnvVar> {
    let mut seen: HashMap<String, EnvVar> = HashMap::new();

    // First: env tags with defaults
    for caps in GO_DEFAULT_RE.captures_iter(bytes) {
        if let Some(key) = extract_match(&caps, 1) {
            let default = extract_match(&caps, 2);
            seen.entry(key.clone()).or_insert(EnvVar {
                key,
                default,
                detected_by: vec![file_path.to_string()],
            });
        }
    }

    // Then: env tags without defaults
    for caps in GO_ENV_RE.captures_iter(bytes) {
        if let Some(key) = extract_match(&caps, 1) {
            seen.entry(key.clone()).or_insert(EnvVar {
                key,
                default: None,
                detected_by: vec![file_path.to_string()],
            });
        }
    }

    // Then: envconfig tags
    for caps in GO_ENVCONFIG_RE.captures_iter(bytes) {
        if let Some(key) = extract_match(&caps, 1) {
            seen.entry(key.clone()).or_insert(EnvVar {
                key,
                default: None,
                detected_by: vec![file_path.to_string()],
            });
        }
    }

    seen.into_values().collect()
}

fn extract_pydantic(bytes: &[u8], file_path: &str) -> Vec<EnvVar> {
    let text = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };

    let lines: Vec<&str> = text.lines().collect();
    let mut vars = Vec::new();

    // Find env_prefix if present anywhere in the file
    let prefix = PYDANTIC_PREFIX_RE
        .captures(bytes)
        .and_then(|caps| extract_match(&caps, 1))
        .unwrap_or_default();

    let mut i = 0;
    while i < lines.len() {
        let line_bytes = lines[i].as_bytes();

        // Look for class header
        if PYDANTIC_CLASS_RE.is_match(line_bytes) {
            i += 1;
            // Collect indented lines (class body)
            while i < lines.len() {
                let body_line = lines[i];
                let body_bytes = body_line.as_bytes();

                // Stop at non-indented, non-empty lines (next class or top-level)
                if !body_line.is_empty()
                    && !body_line.starts_with(' ')
                    && !body_line.starts_with('\t')
                {
                    break;
                }

                // Check for explicit env in Field()
                if let Some(caps) = PYDANTIC_EXPLICIT_ENV_RE.captures(body_bytes) {
                    if let Some(key) = extract_match(&caps, 1) {
                        vars.push(EnvVar {
                            key,
                            default: None,
                            detected_by: vec![file_path.to_string()],
                        });
                        i += 1;
                        continue;
                    }
                }

                // Check for field: type pattern
                if let Some(caps) = PYDANTIC_FIELD_RE.captures(body_bytes) {
                    if let Some(field_name) = extract_match(&caps, 1) {
                        let key = format!("{}{}", prefix, field_name.to_ascii_uppercase());
                        vars.push(EnvVar {
                            key,
                            default: None,
                            detected_by: vec![file_path.to_string()],
                        });
                    }
                }

                i += 1;
            }
        } else {
            i += 1;
        }
    }

    vars
}

// -- Signal --

pub struct StructuredConfigSignal {
    files: Vec<(PathBuf, PathBuf, ConfigLang)>, // (dir, file_path, lang)
}

impl StructuredConfigSignal {
    pub fn new() -> Self {
        Self { files: Vec::new() }
    }
}

impl Signal for StructuredConfigSignal {
    fn name(&self) -> &'static str {
        "structured_config"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        let ext = match entry.path.extension().and_then(|e| e.to_str()) {
            Some(e) => e,
            None => return,
        };
        let lang = match ext_to_config_lang(ext) {
            Some(l) => l,
            None => return,
        };
        if !is_config_filename(&entry.name) {
            return;
        }
        self.files
            .push((dir.to_path_buf(), entry.path.clone(), lang));
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let mut dir_envs: HashMap<String, Vec<EnvVar>> = HashMap::new();

        for (dir, path, lang) in &self.files {
            let bytes = match fs.read_file(path) {
                Ok(b) => b,
                Err(_) => continue,
            };

            if !pre_filter_for(*lang).is_match(&bytes) {
                continue;
            }

            let file_path = path.to_string_lossy().into_owned();
            let vars = match lang {
                ConfigLang::TypeScript => extract_zod(&bytes, &file_path),
                ConfigLang::Go => extract_go(&bytes, &file_path),
                ConfigLang::Python => extract_pydantic(&bytes, &file_path),
            };

            if vars.is_empty() {
                continue;
            }

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            dir_envs.entry(dir_normalized).or_default().extend(vars);
        }

        let context: Vec<DirContext> = dir_envs
            .into_iter()
            .map(|(dir, mut env)| {
                // Dedup by key, keeping first occurrence
                let mut seen = HashMap::new();
                env.retain(|v| seen.insert(v.key.clone(), ()).is_none());
                env.sort_by(|a, b| a.key.cmp(&b.key));

                DirContext {
                    dir,
                    env,
                    ..DirContext::default()
                }
            })
            .collect();

        Ok(SignalOutput {
            context,
            ..SignalOutput::default()
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::magicpack::fs::MemoryFs;

    /// Run the signal directly and return env vars from all contexts.
    fn run_signal(files: &[(&str, &[u8])]) -> Vec<EnvVar> {
        let fs = MemoryFs::from_bytes(files);
        let mut signal = StructuredConfigSignal::new();

        for (path_str, _) in files {
            let path = PathBuf::from(path_str);
            let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let dir = if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir
            };
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let entry = DirEntry {
                path,
                name,
                is_dir: false,
            };
            signal.observe(&dir, &entry);
        }

        let output = signal.generate(&fs).unwrap();
        output.context.into_iter().flat_map(|c| c.env).collect()
    }

    fn keys(vars: &[EnvVar]) -> Vec<&str> {
        let mut k: Vec<&str> = vars.iter().map(|v| v.key.as_str()).collect();
        k.sort();
        k
    }

    // -- Zod --

    #[test]
    fn zod_schema() {
        let vars = run_signal(&[(
            "env.ts",
            br#"
const envSchema = z.object({
  DATABASE_URL: z.string().url(),
  PORT: z.coerce.number(),
  NODE_ENV: z.enum(["development", "production"]),
});
"#,
        )]);

        assert_eq!(keys(&vars), vec!["DATABASE_URL", "NODE_ENV", "PORT"]);
    }

    #[test]
    fn zod_with_defaults() {
        let vars = run_signal(&[(
            "config.ts",
            br#"
const env = z.object({
  PORT: z.coerce.number().default(3000),
  HOST: z.string().default("localhost"),
});
"#,
        )]);

        let port = vars.iter().find(|v| v.key == "PORT").unwrap();
        assert_eq!(port.default.as_deref(), Some("3000"));

        let host = vars.iter().find(|v| v.key == "HOST").unwrap();
        assert_eq!(host.default.as_deref(), Some("localhost"));
    }

    #[test]
    fn zod_no_default_has_none() {
        let vars = run_signal(&[(
            "env.ts",
            b"const env = z.object({ DATABASE_URL: z.string().url() });",
        )]);

        assert_eq!(vars.len(), 1);
        assert!(vars[0].default.is_none());
    }

    // -- Go --

    #[test]
    fn go_env_tag() {
        let vars = run_signal(&[(
            "config.go",
            br#"
type Config struct {
    DatabaseURL string `env:"DATABASE_URL" required:"true"`
    Port        int    `env:"PORT"`
}
"#,
        )]);

        assert_eq!(keys(&vars), vec!["DATABASE_URL", "PORT"]);
    }

    #[test]
    fn go_envconfig_tag() {
        let vars = run_signal(&[(
            "config.go",
            br#"
type Config struct {
    Debug bool   `envconfig:"DEBUG"`
    Port  int    `envconfig:"PORT"`
}
"#,
        )]);

        assert_eq!(keys(&vars), vec!["DEBUG", "PORT"]);
    }

    #[test]
    fn go_default_tag() {
        let vars = run_signal(&[(
            "config.go",
            br#"
type Config struct {
    Port int `env:"PORT" default:"8080"`
}
"#,
        )]);

        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].key, "PORT");
        assert_eq!(vars[0].default.as_deref(), Some("8080"));
    }

    #[test]
    fn go_env_with_options() {
        let vars = run_signal(&[(
            "config.go",
            br#"
type Config struct {
    APIKey string `env:"API_KEY,required"`
}
"#,
        )]);

        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].key, "API_KEY");
    }

    // -- Pydantic --

    #[test]
    fn pydantic_base_settings() {
        let vars = run_signal(&[(
            "settings.py",
            b"
class Settings(BaseSettings):
    database_url: str
    port: int = 8080
    debug: bool = False
",
        )]);

        assert_eq!(keys(&vars), vec!["DATABASE_URL", "DEBUG", "PORT"]);
    }

    #[test]
    fn pydantic_env_prefix() {
        let vars = run_signal(&[(
            "settings.py",
            br#"
class Settings(BaseSettings):
    database_url: str
    port: int

    class Config:
        env_prefix = "APP_"
"#,
        )]);

        assert_eq!(keys(&vars), vec!["APP_DATABASE_URL", "APP_PORT"]);
    }

    #[test]
    fn pydantic_explicit_env() {
        let vars = run_signal(&[(
            "settings.py",
            br#"
class Settings(BaseSettings):
    api_key: str = Field(..., env="CUSTOM_API_KEY")
    secret: str = Field(default="", env="MY_SECRET")
"#,
        )]);

        assert_eq!(keys(&vars), vec!["CUSTOM_API_KEY", "MY_SECRET"]);
    }

    #[test]
    fn pydantic_env_prefix_v2() {
        let vars = run_signal(&[(
            "settings.py",
            br#"
class Settings(BaseSettings):
    model_config = SettingsConfigDict(env_prefix="MYAPP_")

    database_url: str
    port: int
"#,
        )]);

        assert_eq!(keys(&vars), vec!["MYAPP_DATABASE_URL", "MYAPP_PORT"]);
    }

    #[test]
    fn pydantic_base_config() {
        let vars = run_signal(&[(
            "config.py",
            b"
class AppConfig(BaseConfig):
    redis_url: str
",
        )]);

        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].key, "REDIS_URL");
    }

    // -- File filtering --

    #[test]
    fn non_config_file_skipped() {
        let vars = run_signal(&[(
            "app.ts",
            b"const env = z.object({ DATABASE_URL: z.string() });",
        )]);

        assert!(vars.is_empty());
    }

    #[test]
    fn file_name_filter() {
        let vars = run_signal(&[
            (
                "config.ts",
                b"const env = z.object({ API_KEY: z.string() });",
            ),
            ("app.ts", b"const env = z.object({ SECRET: z.string() });"),
        ]);

        assert_eq!(keys(&vars), vec!["API_KEY"]);
    }

    #[test]
    fn multiple_vars_one_file() {
        let vars = run_signal(&[(
            "config.go",
            br#"
type Config struct {
    Host string `env:"HOST"`
    Port int    `env:"PORT"`
    Key  string `env:"API_KEY"`
}
"#,
        )]);

        assert_eq!(keys(&vars), vec!["API_KEY", "HOST", "PORT"]);
    }

    #[test]
    fn subdirectory() {
        let vars = run_signal(&[(
            "apps/api/config.go",
            br#"
type Config struct {
    Port int `env:"PORT"`
}
"#,
        )]);

        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].detected_by, vec!["apps/api/config.go"]);
    }

    // -- Pipeline integration --

    #[test]
    fn pipeline_integration() {
        use crate::magicpack::signals;

        let fs = MemoryFs::from_bytes(&[
            (
                "railway.toml",
                br#"
[deploy]
startCommand = "node index.js"
"#,
            ),
            (
                "env.ts",
                br#"
import { z } from "zod";
export const env = z.object({
  DATABASE_URL: z.string().url(),
  PORT: z.coerce.number().default(3000),
});
"#,
            ),
        ]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();

        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        let env_keys: Vec<&str> = svc.env.iter().map(|e| e.key.as_str()).collect();
        assert!(env_keys.contains(&"DATABASE_URL"));
        assert!(env_keys.contains(&"PORT"));
    }
}
