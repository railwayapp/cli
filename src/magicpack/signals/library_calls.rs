// Static Regex/AhoCorasick patterns use compile-time string literals — construction is infallible.
// The from_utf8 unwrap in extract_var_name operates on [A-Z0-9_]+ captures — always valid ASCII.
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

const MAX_FILES_PER_DIR: usize = 20;

// -- Language groups --

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LangGroup {
    JsTs,
    Python,
    Go,
    Rust,
    Ruby,
    Php,
    JavaKotlin,
    Elixir,
    DotNet,
}

/// Check if a filename looks like a test/spec file.
/// Test files reference env vars in mocks — not real dependencies.
fn is_test_file(name: &str) -> bool {
    // foo.test.js, foo.spec.ts, foo_test.go, test_foo.py, FooTest.java, foo_test.rs, foo_test.exs
    // Strip the final extension first to check inner patterns
    let stem = match name.rfind('.') {
        Some(i) => &name[..i],
        None => return false,
    };
    // .test.ext, .spec.ext
    if stem.ends_with(".test") || stem.ends_with(".spec") {
        return true;
    }
    // _test.ext, _spec.ext (Go, Rust, Ruby, Elixir)
    if stem.ends_with("_test") || stem.ends_with("_spec") {
        return true;
    }
    // test_foo.ext (Python)
    if stem.starts_with("test_") {
        return true;
    }
    // FooTest.ext, FooTests.ext (Java/Kotlin)
    if stem.ends_with("Test") || stem.ends_with("Tests") {
        return true;
    }
    false
}

/// Check if the immediate directory name indicates test content.
/// Only checks the last path component — no allocation, no iteration.
fn is_test_dir(dir: &Path) -> bool {
    match dir.file_name().and_then(|n| n.to_str()) {
        Some(name) => matches!(
            name,
            "test"
                | "tests"
                | "spec"
                | "specs"
                | "__tests__"
                | "__test__"
                | "__mocks__"
                | "fixtures"
                | "testdata"
                | "test_data"
        ),
        None => false,
    }
}

fn ext_to_lang_group(ext: &str) -> Option<LangGroup> {
    match ext {
        "js" | "mjs" | "cjs" | "jsx" => Some(LangGroup::JsTs),
        "ts" | "tsx" | "mts" | "cts" => Some(LangGroup::JsTs),
        "py" => Some(LangGroup::Python),
        "go" => Some(LangGroup::Go),
        "rs" => Some(LangGroup::Rust),
        "rb" => Some(LangGroup::Ruby),
        "php" => Some(LangGroup::Php),
        "java" | "kt" | "kts" => Some(LangGroup::JavaKotlin),
        "ex" | "exs" => Some(LangGroup::Elixir),
        "cs" | "vb" | "fs" => Some(LangGroup::DotNet),
        _ => None,
    }
}

// -- Aho-Corasick pre-filters (one per language group) --

static JS_TS_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new(["process.env", "Deno.env", "Bun.env", "import.meta.env"]).unwrap()
});

static PYTHON_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["os.environ", "os.getenv"]).unwrap());

static GO_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["os.Getenv", "os.LookupEnv"]).unwrap());

static RUST_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["env::var", "env!"]).unwrap());

static RUBY_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["ENV[", "ENV.fetch"]).unwrap());

static PHP_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["getenv", "$_ENV", "$_SERVER", "env("]).unwrap());

static JAVA_KOTLIN_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["System.getenv"]).unwrap());

static ELIXIR_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["System.get_env"]).unwrap());

static DOTNET_AC: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(["Environment.GetEnvironmentVariable"]).unwrap());

fn pre_filter_for(lang: LangGroup) -> &'static AhoCorasick {
    match lang {
        LangGroup::JsTs => &JS_TS_AC,
        LangGroup::Python => &PYTHON_AC,
        LangGroup::Go => &GO_AC,
        LangGroup::Rust => &RUST_AC,
        LangGroup::Ruby => &RUBY_AC,
        LangGroup::Php => &PHP_AC,
        LangGroup::JavaKotlin => &JAVA_KOTLIN_AC,
        LangGroup::Elixir => &ELIXIR_AC,
        LangGroup::DotNet => &DOTNET_AC,
    }
}

// -- Regexes (one combined per language group) --

static JS_TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"process\.env\.([A-Z][A-Z0-9_]+)"#,
        r#"|process\.env\[['"]([A-Z][A-Z0-9_]+)['"]\]"#,
        r#"|Deno\.env\.get\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]\)"#,
        r#"|Bun\.env\.([A-Z][A-Z0-9_]+)"#,
        r#"|Bun\.env\[['"]([A-Z][A-Z0-9_]+)['"]\]"#,
        r#"|import\.meta\.env\.([A-Z][A-Z0-9_]+)"#,
        r#"|import\.meta\.env\[['"]([A-Z][A-Z0-9_]+)['"]\]"#,
    ))
    .unwrap()
});

static PYTHON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"os\.environ\[['"]([A-Z][A-Z0-9_]+)['"]\]|os\.environ\.get\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]|os\.getenv\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]"#,
    )
    .unwrap()
});

static GO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"os\.Getenv\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)|os\.LookupEnv\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)"#,
    )
    .unwrap()
});

static RUST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"env::var\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)|env::var_os\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)|env!\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)"#,
    )
    .unwrap()
});

static RUBY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"ENV\[['"]([A-Z][A-Z0-9_]+)['"]\]|ENV\.fetch\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]"#)
        .unwrap()
});

static PHP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"getenv\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]|\$_ENV\[['"]([A-Z][A-Z0-9_]+)['"]\]|\$_SERVER\[['"]([A-Z][A-Z0-9_]+)['"]\]|env\([ \t]*['"]([A-Z][A-Z0-9_]+)['"]"#,
    )
    .unwrap()
});

static JAVA_KOTLIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"System\.getenv\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)"#).unwrap());

static ELIXIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"System\.get_env\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)"#).unwrap());

static DOTNET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Environment\.GetEnvironmentVariable\([ \t]*"([A-Z][A-Z0-9_]+)"[ \t]*\)"#).unwrap()
});

fn regex_for(lang: LangGroup) -> &'static Regex {
    match lang {
        LangGroup::JsTs => &JS_TS_RE,
        LangGroup::Python => &PYTHON_RE,
        LangGroup::Go => &GO_RE,
        LangGroup::Rust => &RUST_RE,
        LangGroup::Ruby => &RUBY_RE,
        LangGroup::Php => &PHP_RE,
        LangGroup::JavaKotlin => &JAVA_KOTLIN_RE,
        LangGroup::Elixir => &ELIXIR_RE,
        LangGroup::DotNet => &DOTNET_RE,
    }
}

fn extract_var_name<'a>(captures: &'a regex::bytes::Captures<'_>) -> Option<&'a str> {
    captures
        .iter()
        .skip(1)
        .flatten()
        .next()
        // Matched bytes are always [A-Z0-9_]+ — pure ASCII, always valid UTF-8
        .map(|m| std::str::from_utf8(m.as_bytes()).unwrap())
}

// -- Signal --

pub struct LibraryCallsSignal {
    dirs: HashMap<PathBuf, Vec<(PathBuf, LangGroup)>>,
}

impl LibraryCallsSignal {
    pub fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }
}

impl Signal for LibraryCallsSignal {
    fn name(&self) -> &'static str {
        "library_calls"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }
        let ext = match entry.path.extension().and_then(|e| e.to_str()) {
            Some(e) => e,
            None => return,
        };
        let lang = match ext_to_lang_group(ext) {
            Some(l) => l,
            None => return,
        };
        if is_test_file(&entry.name) || is_test_dir(dir) {
            return;
        }
        // Use get_mut to avoid allocating a PathBuf when the dir is already tracked.
        // entry() takes an owned key, so dir.to_path_buf() would allocate on every call.
        if let Some(files) = self.dirs.get_mut(dir) {
            if files.len() < MAX_FILES_PER_DIR {
                files.push((entry.path.clone(), lang));
            }
        } else {
            self.dirs
                .insert(dir.to_path_buf(), vec![(entry.path.clone(), lang)]);
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        use rayon::prelude::*;

        let dirs = std::mem::take(&mut self.dirs);

        // Flatten to per-file for finer-grained rayon work-stealing.
        // Per-directory parallelism creates unbalanced tasks when dirs vary in file count.
        let all_files: Vec<(PathBuf, PathBuf, LangGroup)> = dirs
            .into_iter()
            .flat_map(|(dir, files)| {
                files
                    .into_iter()
                    .map(move |(path, lang)| (dir.clone(), path, lang))
            })
            .collect();

        // Per-file parallel: read, pre-filter, extract env var names
        let file_results: Vec<(PathBuf, String, Vec<String>)> = all_files
            .into_par_iter()
            .filter_map(|(dir, path, lang)| {
                let bytes = match fs.read_file(&path) {
                    Ok(b) => b,
                    Err(_) => return None,
                };

                if !pre_filter_for(lang).is_match(&bytes) {
                    return None;
                }

                let path_str = path.to_string_lossy().into_owned();
                let re = regex_for(lang);
                let mut var_names: Vec<String> = Vec::new();
                for captures in re.captures_iter(&bytes) {
                    if let Some(name) = extract_var_name(&captures) {
                        let s = name.to_string();
                        if !var_names.contains(&s) {
                            var_names.push(s);
                        }
                    }
                }

                if var_names.is_empty() {
                    None
                } else {
                    Some((dir, path_str, var_names))
                }
            })
            .collect();

        // Sequential: group by directory into DirContexts
        let mut by_dir: HashMap<PathBuf, HashMap<String, Vec<String>>> = HashMap::new();
        for (dir, path_str, var_names) in file_results {
            let env_map = by_dir.entry(dir).or_default();
            for var in var_names {
                env_map.entry(var).or_default().push(path_str.clone());
            }
        }

        let context: Vec<DirContext> = by_dir
            .into_iter()
            .map(|(dir, env_map)| {
                let dir_str = dir.to_string_lossy();
                let dir_normalized = if dir_str == "." || dir_str.is_empty() {
                    ".".to_string()
                } else {
                    dir_str.into_owned()
                };

                let mut env_vars: Vec<EnvVar> = env_map
                    .into_iter()
                    .map(|(key, detected_by)| EnvVar {
                        key,
                        default: None,
                        detected_by,
                    })
                    .collect();
                env_vars.sort_by(|a, b| a.key.cmp(&b.key));

                DirContext {
                    dir: dir_normalized,
                    env: env_vars,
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

    /// Run the signal directly: simulate observe for each file, call generate,
    /// return sorted env var keys from all contexts.
    fn run_signal(files: &[(&str, &[u8])]) -> Vec<String> {
        let fs = MemoryFs::from_bytes(files);
        let mut signal = LibraryCallsSignal::new();

        // Simulate the walk: for each file, call observe with its directory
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
        let mut keys: Vec<String> = output
            .context
            .iter()
            .flat_map(|c| c.env.iter().map(|e| e.key.clone()))
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    // -- JavaScript / TypeScript --

    #[test]
    fn js_process_env_dot() {
        let keys = run_signal(&[("app.js", b"const url = process.env.DATABASE_URL;")]);
        assert_eq!(keys, vec!["DATABASE_URL"]);
    }

    #[test]
    fn js_bracket_notation() {
        let keys = run_signal(&[("app.js", b"const port = process.env['PORT'];")]);
        assert_eq!(keys, vec!["PORT"]);
    }

    #[test]
    fn js_bracket_double_quotes() {
        let keys = run_signal(&[("app.js", br#"const key = process.env["API_KEY"];"#)]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    #[test]
    fn ts_file() {
        let keys = run_signal(&[("config.ts", b"export const key = process.env.API_KEY!;")]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    // -- Python --

    #[test]
    fn python_getenv() {
        let keys = run_signal(&[("app.py", b"secret = os.getenv('SECRET_KEY')")]);
        assert_eq!(keys, vec!["SECRET_KEY"]);
    }

    #[test]
    fn python_environ() {
        let keys = run_signal(&[("app.py", b"host = os.environ['DB_HOST']")]);
        assert_eq!(keys, vec!["DB_HOST"]);
    }

    #[test]
    fn python_environ_get() {
        let keys = run_signal(&[("app.py", br#"url = os.environ.get("REDIS_URL")"#)]);
        assert_eq!(keys, vec!["REDIS_URL"]);
    }

    // -- Go --

    #[test]
    fn go_getenv() {
        let keys = run_signal(&[("main.go", br#"key := os.Getenv("API_KEY")"#)]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    #[test]
    fn go_lookup_env() {
        let keys = run_signal(&[("main.go", br#"port, ok := os.LookupEnv("PORT")"#)]);
        assert_eq!(keys, vec!["PORT"]);
    }

    // -- Rust --

    #[test]
    fn rust_env_var() {
        let keys = run_signal(&[(
            "main.rs",
            br#"let url = env::var("DATABASE_URL").unwrap();"#,
        )]);
        assert_eq!(keys, vec!["DATABASE_URL"]);
    }

    #[test]
    fn rust_env_var_os() {
        let keys = run_signal(&[("main.rs", br#"let val = env::var_os("SECRET_KEY");"#)]);
        assert_eq!(keys, vec!["SECRET_KEY"]);
    }

    #[test]
    fn rust_env_macro() {
        let keys = run_signal(&[("build.rs", br#"let ver = env!("CARGO_PKG_VERSION");"#)]);
        assert_eq!(keys, vec!["CARGO_PKG_VERSION"]);
    }

    // -- Ruby --

    #[test]
    fn ruby_env() {
        let keys = run_signal(&[("app.rb", br#"url = ENV["REDIS_URL"]"#)]);
        assert_eq!(keys, vec!["REDIS_URL"]);
    }

    #[test]
    fn ruby_env_fetch() {
        let keys = run_signal(&[("app.rb", br#"secret = ENV.fetch("SECRET")"#)]);
        assert_eq!(keys, vec!["SECRET"]);
    }

    #[test]
    fn ruby_single_quotes() {
        let keys = run_signal(&[("app.rb", b"key = ENV['API_KEY']")]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    // -- PHP --

    #[test]
    fn php_getenv() {
        let keys = run_signal(&[("app.php", b"$key = getenv('APP_KEY');")]);
        assert_eq!(keys, vec!["APP_KEY"]);
    }

    #[test]
    fn php_env_superglobal() {
        let keys = run_signal(&[("app.php", br#"$db = $_ENV["DB_HOST"];"#)]);
        assert_eq!(keys, vec!["DB_HOST"]);
    }

    #[test]
    fn php_server_superglobal() {
        let keys = run_signal(&[("app.php", br#"$host = $_SERVER["HTTP_HOST"];"#)]);
        assert_eq!(keys, vec!["HTTP_HOST"]);
    }

    #[test]
    fn php_laravel_env() {
        let keys = run_signal(&[("config.php", b"'key' => env('DB_HOST'),")]);
        assert_eq!(keys, vec!["DB_HOST"]);
    }

    // -- Java / Kotlin --

    #[test]
    fn java_getenv() {
        let keys = run_signal(&[("App.java", br#"String port = System.getenv("PORT");"#)]);
        assert_eq!(keys, vec!["PORT"]);
    }

    #[test]
    fn kotlin_getenv() {
        let keys = run_signal(&[("App.kt", br#"val port = System.getenv("PORT")"#)]);
        assert_eq!(keys, vec!["PORT"]);
    }

    // -- Elixir --

    #[test]
    fn elixir_get_env() {
        let keys = run_signal(&[("config.ex", br#"secret = System.get_env("SECRET")"#)]);
        assert_eq!(keys, vec!["SECRET"]);
    }

    // -- C# / .NET --

    #[test]
    fn csharp_get_env_variable() {
        let keys = run_signal(&[(
            "Program.cs",
            br#"var conn = Environment.GetEnvironmentVariable("CONNECTION_STRING");"#,
        )]);
        assert_eq!(keys, vec!["CONNECTION_STRING"]);
    }

    #[test]
    fn fsharp_get_env_variable() {
        let keys = run_signal(&[(
            "Program.fs",
            br#"let key = Environment.GetEnvironmentVariable("API_KEY")"#,
        )]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    // -- Deno --

    #[test]
    fn deno_env_get() {
        let keys = run_signal(&[("server.ts", br#"const port = Deno.env.get("PORT");"#)]);
        assert_eq!(keys, vec!["PORT"]);
    }

    #[test]
    fn deno_env_get_single_quotes() {
        let keys = run_signal(&[("server.ts", b"const key = Deno.env.get('API_KEY');")]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    // -- Bun --

    #[test]
    fn bun_env_dot() {
        let keys = run_signal(&[("server.ts", b"const port = Bun.env.PORT;")]);
        assert_eq!(keys, vec!["PORT"]);
    }

    #[test]
    fn bun_env_bracket() {
        let keys = run_signal(&[("server.ts", br#"const key = Bun.env["API_KEY"];"#)]);
        assert_eq!(keys, vec!["API_KEY"]);
    }

    // -- import.meta.env (Vite/Astro/SvelteKit) --

    #[test]
    fn import_meta_env_dot() {
        let keys = run_signal(&[("App.tsx", b"const url = import.meta.env.VITE_API_URL;")]);
        assert_eq!(keys, vec!["VITE_API_URL"]);
    }

    #[test]
    fn import_meta_env_bracket() {
        let keys = run_signal(&[(
            "config.ts",
            br#"const key = import.meta.env["PUBLIC_KEY"];"#,
        )]);
        assert_eq!(keys, vec!["PUBLIC_KEY"]);
    }

    // -- Cross-cutting --

    #[test]
    fn multiple_vars_one_file() {
        let keys = run_signal(&[(
            "server.js",
            b"const port = process.env.PORT;\nconst db = process.env.DATABASE_URL;\nconst key = process.env.SECRET_KEY;",
        )]);
        assert_eq!(keys, vec!["DATABASE_URL", "PORT", "SECRET_KEY"]);
    }

    #[test]
    fn dedup_across_files() {
        let keys = run_signal(&[
            ("src/a.js", b"process.env.DATABASE_URL"),
            ("src/b.js", b"process.env.DATABASE_URL"),
        ]);
        assert_eq!(keys, vec!["DATABASE_URL"]);
    }

    #[test]
    fn dynamic_access_ignored() {
        let keys = run_signal(&[("app.js", b"const val = process.env[variableName];")]);
        assert!(keys.is_empty());
    }

    #[test]
    fn lowercase_var_ignored() {
        let keys = run_signal(&[("app.js", b"const env = process.env.nodeEnv;")]);
        assert!(keys.is_empty());
    }

    #[test]
    fn no_source_files() {
        let keys = run_signal(&[("package.json", b"{}")]);
        assert!(keys.is_empty());
    }

    #[test]
    fn non_matching_extension_ignored() {
        let keys = run_signal(&[("readme.md", b"Use process.env.DATABASE_URL to configure.")]);
        assert!(keys.is_empty());
    }

    #[test]
    fn file_limit_per_dir() {
        // Create 25 JS files. Files 1-20 reference COMMON_VAR.
        // Files 21-25 reference UNIQUE_VAR_21 through UNIQUE_VAR_25.
        // Only the first 20 should be scanned.
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 1..=20 {
            files.push((
                format!("src/file{i:02}.js"),
                b"process.env.COMMON_VAR".to_vec(),
            ));
        }
        for i in 21..=25 {
            files.push((
                format!("src/file{i:02}.js"),
                format!("process.env.UNIQUE_VAR_{i}").into_bytes(),
            ));
        }

        let file_refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_slice()))
            .collect();
        let keys = run_signal(&file_refs);

        assert!(keys.contains(&"COMMON_VAR".to_string()));
        // None of the unique vars from files 21-25 should appear
        for i in 21..=25 {
            assert!(
                !keys.contains(&format!("UNIQUE_VAR_{i}")),
                "UNIQUE_VAR_{i} should not be extracted (file limit exceeded)"
            );
        }
    }

    // -- Test file filtering --

    #[test]
    fn test_files_ignored() {
        let keys = run_signal(&[
            ("app.test.js", b"process.env.FROM_TEST"),
            ("app.spec.ts", b"process.env.FROM_SPEC"),
            ("handler_test.go", br#"os.Getenv("FROM_GO_TEST")"#),
            ("test_views.py", b"os.getenv('FROM_PY_TEST')"),
            ("AppTest.java", br#"System.getenv("FROM_JAVA_TEST")"#),
            // This one should be kept — not a test file
            ("app.js", b"process.env.REAL_VAR"),
        ]);
        assert_eq!(keys, vec!["REAL_VAR"]);
    }

    #[test]
    fn test_dirs_ignored() {
        let keys = run_signal(&[
            ("__tests__/setup.js", b"process.env.MOCK_DB"),
            ("tests/conftest.py", b"os.getenv('TEST_DB')"),
            ("spec/helpers.rb", br#"ENV["TEST_KEY"]"#),
            // This one should be kept
            ("src/config.js", b"process.env.REAL_VAR"),
        ]);
        assert_eq!(keys, vec!["REAL_VAR"]);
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
                "index.js",
                b"const db = process.env.DATABASE_URL;\nconst port = process.env.PORT;",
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

    #[test]
    fn provenance_tracks_source_files() {
        let fs = MemoryFs::from_bytes(&[
            ("src/db.js", b"process.env.DATABASE_URL"),
            (
                "src/server.js",
                b"process.env.DATABASE_URL\nprocess.env.PORT",
            ),
        ]);

        let mut signal = LibraryCallsSignal::new();
        for (path_str, _) in [("src/db.js", &b""[..]), ("src/server.js", &b""[..])] {
            let path = PathBuf::from(path_str);
            let dir = path.parent().unwrap().to_path_buf();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            signal.observe(
                &dir,
                &DirEntry {
                    path,
                    name,
                    is_dir: false,
                },
            );
        }

        let output = signal.generate(&fs).unwrap();
        assert_eq!(output.context.len(), 1);

        let db_var = output.context[0]
            .env
            .iter()
            .find(|e| e.key == "DATABASE_URL")
            .unwrap();
        assert!(db_var.detected_by.contains(&"src/db.js".to_string()));
        assert!(db_var.detected_by.contains(&"src/server.js".to_string()));

        let port_var = output.context[0]
            .env
            .iter()
            .find(|e| e.key == "PORT")
            .unwrap();
        assert_eq!(port_var.detected_by, vec!["src/server.js".to_string()]);
    }
}
