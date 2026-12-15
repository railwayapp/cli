pub(crate) mod common;
mod deno;
mod elixir;
mod go;
mod java;
mod node;
mod php;
mod python;
mod ruby;
mod rust_lang;
mod staticfile;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput};

/// Booleans tracking which files were observed in a directory.
/// No heap allocations — just flipping bits during the walk.
#[derive(Default)]
pub(super) struct DirFiles {
    // Node / JS / TS
    pub package_json: bool,
    pub package_lock: bool,
    pub pnpm_lock: bool,
    pub yarn_lock: bool,
    pub bun_lockb: bool,
    pub bun_lock: bool,
    pub yarnrc_yml: bool,
    pub tsconfig_json: bool,
    pub node_version: bool,
    pub nvmrc: bool,
    pub bun_version: bool,

    // Python
    pub pyproject_toml: bool,
    pub setup_py: bool,
    pub setup_cfg: bool,
    pub requirements_txt: bool,
    pub pipfile: bool,
    pub pipfile_lock: bool,
    pub poetry_lock: bool,
    pub uv_lock: bool,
    pub pdm_lock: bool,
    pub python_version: bool,
    pub runtime_txt: bool,
    pub manage_py: bool,
    /// A known Python entry file (main.py, app.py, etc.) exists
    pub python_entry_file: bool,

    // Go
    pub go_mod: bool,
    pub go_sum: bool,
    pub go_work: bool,
    pub go_version_file: bool,
    pub has_cmd_dir: bool,

    // Rust
    pub cargo_toml: bool,
    pub cargo_lock: bool,
    pub rust_toolchain_toml: bool,
    pub rust_toolchain: bool,
    pub rust_version_file: bool,
    pub rust_version_txt: bool,

    // Ruby
    pub gemfile: bool,
    pub gemfile_lock: bool,
    pub ruby_version: bool,
    pub config_ru: bool,
    pub rakefile: bool,

    // PHP
    pub composer_json: bool,
    pub composer_lock: bool,
    pub artisan: bool,
    pub index_php: bool,
    pub php_version_file: bool,

    // Deno
    pub deno_json: bool,
    pub deno_jsonc: bool,
    pub deno_version: bool,

    // Staticfile
    pub index_html: bool,
    pub staticfile_config: bool,

    // Java / Kotlin
    pub pom_xml: bool,
    pub build_gradle: bool,
    pub build_gradle_kts: bool,
    pub gradlew: bool,
    pub mvnw: bool,
    pub java_version: bool,

    // Elixir
    pub mix_exs: bool,
    pub mix_lock: bool,
    pub elixir_version_file: bool,
    pub erlang_version_file: bool,

    // Shared version managers
    pub tool_versions: bool,
    pub mise_toml: bool,
}

static WATCHED_FILES: phf::Set<&'static str> = phf::phf_set! {
    // Node / JS / TS
    "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock",
    "bun.lockb", "bun.lock", ".yarnrc.yml", "tsconfig.json", ".node-version", ".nvmrc", ".bun-version",

    // Python
    "pyproject.toml", "setup.py", "setup.cfg", "requirements.txt",
    "Pipfile", "Pipfile.lock", "poetry.lock", "uv.lock", "pdm.lock",
    ".python-version", "runtime.txt", "manage.py",
    "main.py", "app.py", "start.py", "server.py", "bot.py", "wsgi.py", "asgi.py",

    // Go
    "go.mod", "go.sum", "go.work", ".go-version",

    // Rust
    "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain", ".rust-version", "rust-version.txt",

    // Ruby
    "Gemfile", "Gemfile.lock", ".ruby-version", "config.ru", "Rakefile",

    // PHP
    "composer.json", "composer.lock", "artisan", "index.php", ".php-version",

    // Java / Kotlin
    "pom.xml", "build.gradle", "build.gradle.kts", "gradlew", "mvnw",
    ".java-version",

    // Elixir
    "mix.exs", "mix.lock", ".elixir-version", ".erlang-version",

    // Deno
    "deno.json", "deno.jsonc", ".deno-version",

    // Staticfile
    "index.html", "Staticfile",

    // Shared version managers
    ".tool-versions", ".mise.toml",
};

pub struct PackageSignal {
    dirs: HashMap<PathBuf, DirFiles>,
}

impl PackageSignal {
    pub fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }
}

impl Signal for PackageSignal {
    fn name(&self) -> &'static str {
        "package"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            // Track cmd/ directories for Go binary target detection
            if entry.name == "cmd" {
                if let Some(files) = self.dirs.get_mut(dir) {
                    files.has_cmd_dir = true;
                } else {
                    self.dirs.insert(
                        dir.to_path_buf(),
                        DirFiles {
                            has_cmd_dir: true,
                            ..DirFiles::default()
                        },
                    );
                }
            }
            return;
        }

        if !WATCHED_FILES.contains(entry.name.as_str()) {
            return;
        }

        let files = self.dirs.entry(dir.to_path_buf()).or_default();

        match entry.name.as_str() {
            // Node
            "package.json" => files.package_json = true,
            "package-lock.json" => files.package_lock = true,
            "pnpm-lock.yaml" => files.pnpm_lock = true,
            "yarn.lock" => files.yarn_lock = true,
            "bun.lockb" => files.bun_lockb = true,
            "bun.lock" => files.bun_lock = true,
            ".yarnrc.yml" => files.yarnrc_yml = true,
            "tsconfig.json" => files.tsconfig_json = true,
            ".node-version" => files.node_version = true,
            ".nvmrc" => files.nvmrc = true,
            ".bun-version" => files.bun_version = true,

            // Python
            "pyproject.toml" => files.pyproject_toml = true,
            "setup.py" => files.setup_py = true,
            "setup.cfg" => files.setup_cfg = true,
            "requirements.txt" => files.requirements_txt = true,
            "Pipfile" => files.pipfile = true,
            "Pipfile.lock" => files.pipfile_lock = true,
            "poetry.lock" => files.poetry_lock = true,
            "uv.lock" => files.uv_lock = true,
            "pdm.lock" => files.pdm_lock = true,
            ".python-version" => files.python_version = true,
            "runtime.txt" => files.runtime_txt = true,
            "manage.py" => files.manage_py = true,
            "main.py" | "app.py" | "start.py" | "server.py" | "bot.py" | "wsgi.py" | "asgi.py" => {
                files.python_entry_file = true;
            }

            // Go
            "go.mod" => files.go_mod = true,
            "go.sum" => files.go_sum = true,
            "go.work" => files.go_work = true,
            ".go-version" => files.go_version_file = true,

            // Rust
            "Cargo.toml" => files.cargo_toml = true,
            "Cargo.lock" => files.cargo_lock = true,
            "rust-toolchain.toml" => files.rust_toolchain_toml = true,
            "rust-toolchain" => files.rust_toolchain = true,
            ".rust-version" => files.rust_version_file = true,
            "rust-version.txt" => files.rust_version_txt = true,

            // Ruby
            "Gemfile" => files.gemfile = true,
            "Gemfile.lock" => files.gemfile_lock = true,
            ".ruby-version" => files.ruby_version = true,
            "config.ru" => files.config_ru = true,
            "Rakefile" => files.rakefile = true,

            // PHP
            "composer.json" => files.composer_json = true,
            "composer.lock" => files.composer_lock = true,
            "artisan" => files.artisan = true,
            "index.php" => files.index_php = true,
            ".php-version" => files.php_version_file = true,

            // Java
            "pom.xml" => files.pom_xml = true,
            "build.gradle" => files.build_gradle = true,
            "build.gradle.kts" => files.build_gradle_kts = true,
            "gradlew" => files.gradlew = true,
            "mvnw" => files.mvnw = true,
            ".java-version" => files.java_version = true,

            // Elixir
            "mix.exs" => files.mix_exs = true,
            "mix.lock" => files.mix_lock = true,
            ".elixir-version" => files.elixir_version_file = true,
            ".erlang-version" => files.erlang_version_file = true,

            // Deno
            "deno.json" => files.deno_json = true,
            "deno.jsonc" => files.deno_jsonc = true,
            ".deno-version" => files.deno_version = true,

            // Staticfile
            "index.html" => files.index_html = true,
            "Staticfile" => files.staticfile_config = true,

            // Shared
            ".tool-versions" => files.tool_versions = true,
            ".mise.toml" => files.mise_toml = true,

            _ => {}
        }
    }

    fn generate(&mut self, fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        let dirs = std::mem::take(&mut self.dirs);
        let mut context = Vec::new();

        for (dir, files) in &dirs {
            let mut dir_context = Vec::new();
            // Each language module checks its booleans and emits a DirContext if detected.
            // No short-circuit — multiple languages per directory is fine.
            if let Some(ctx) = node::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = deno::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = python::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = go::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = rust_lang::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = ruby::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = php::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = java::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            if let Some(ctx) = elixir::generate(dir, files, fs) {
                dir_context.push(ctx);
            }
            // Staticfile is a fallback — only emits when no language module claims the dir
            if let Some(ctx) = staticfile::generate(dir, files, fs) {
                dir_context.push(ctx);
            }

            // App-shipped railpack.json overrides the deploy profile the way
            // railpack's config layer overrides its providers.
            if let Some(cfg) = crate::magicpack::deploy::railpack_json::load(dir, fs) {
                for ctx in &mut dir_context {
                    if let Some(profile) = ctx.deploy.as_mut() {
                        crate::magicpack::deploy::railpack_json::overlay(&cfg, profile);
                    }
                }
            }
            context.extend(dir_context);
        }

        Ok(SignalOutput {
            context,
            ..SignalOutput::default()
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use crate::magicpack::fs::MemoryFs;
    use crate::magicpack::signals;
    use crate::magicpack::types::*;

    /// Helper: extract NodeConfig.spa from a service.
    fn is_node_spa(svc: &Service) -> bool {
        matches!(&svc.runtimes[0].language_config, Some(LanguageConfig::Node(nc)) if nc.is_spa)
    }

    // -- Node --

    #[test]
    fn node_package_json() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js","build":"tsc"},"dependencies":{}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::JavaScript));
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "node");
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "npm");
        assert_eq!(svc.start(), Some("npm run start"));
        assert_eq!(svc.build(), Some("npm run build"));
        assert_eq!(svc.install(), Some("npm install"));
    }

    #[test]
    fn node_with_pnpm() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "pnpm");
        assert_eq!(disc.services[0].install(), Some("pnpm install"));
    }

    #[test]
    fn node_pm_version_corepack() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","packageManager":"pnpm@9.1.0","scripts":{"start":"node index.js"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "pnpm");
        assert_eq!(pm.version.as_deref(), Some("9.1.0"));
        if let Some(LanguageConfig::Node(ref nc)) = disc.services[0].runtimes[0].language_config {
            assert!(nc.corepack);
        } else {
            panic!("expected NodeConfig");
        }
    }

    #[test]
    fn typescript_detection() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node dist/index.js"}}"#,
            ),
            ("tsconfig.json", "{}"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].language(), Some(Language::TypeScript));
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.name, "node");
    }

    #[test]
    fn node_version_file() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":">=18"}}"#,
            ),
            (".node-version", "20.11.1"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.1"));
        assert_eq!(rt.version_source.as_deref(), Some(".node-version"));
    }

    #[test]
    fn node_yarn_berry() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            ("yarn.lock", ""),
            (".yarnrc.yml", "nodeLinker: pnp"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "yarn");
    }

    #[test]
    fn node_yarn_classic() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            ("yarn.lock", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "yarn-classic");
    }

    #[test]
    fn version_semver_range() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":">=20.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20"));
        assert_eq!(rt.version_source.as_deref(), Some("package.json"));
    }

    // -- Python --

    #[test]
    fn python_pyproject() {
        let fs = MemoryFs::new(&[
            (
                "pyproject.toml",
                r#"
[project]
name = "myapp"
requires-python = ">=3.12"
dependencies = ["fastapi", "uvicorn"]

[project.scripts]
start = "uvicorn main:app"
"#,
            ),
            ("uv.lock", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Python));
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "python");
        assert_eq!(rt.version.as_deref(), Some("3.12"));
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "uv");
        assert_eq!(svc.framework(), Some("fastapi"));
    }

    #[test]
    fn python_requirements_db() {
        let fs = MemoryFs::new(&[(
            "requirements.txt",
            "flask==3.0.0\npsycopg2-binary==2.9.9\ngunicorn==22.0.0\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "pip");
        assert_eq!(svc.framework(), Some("flask"));
    }

    // -- Go --

    #[test]
    fn go_mod() {
        let fs = MemoryFs::new(&[(
            "go.mod",
            "module example.com/app\n\ngo 1.22.0\n\nrequire github.com/gin-gonic/gin v1.9.1\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Go));
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "go");
        assert_eq!(rt.version.as_deref(), Some("1.22.0"));
        assert_eq!(rt.version_source.as_deref(), Some("go.mod"));
        assert_eq!(svc.framework(), Some("gin"));
        assert_eq!(svc.build(), Some("go build -ldflags=\"-w -s\" -o app ."));
        assert_eq!(svc.start(), Some("./app"));
    }

    #[test]
    fn go_cmd_dir() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n\ngo 1.22.0\n"),
            ("cmd/api/main.go", "package main"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Go(ref gc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(gc.binary_target.as_deref(), Some("./cmd/api"));
        } else {
            panic!("expected GoConfig");
        }
    }

    #[test]
    fn go_workspace() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n\ngo 1.22.0\n"),
            ("go.work", "go 1.22.0\n\nuse (\n\t./svc1\n\t./svc2\n)"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Go(ref gc)) = disc.services[0].runtimes[0].language_config {
            assert!(gc.workspace);
        } else {
            panic!("expected GoConfig");
        }
    }

    #[test]
    fn go_always_has_defaults() {
        // go.mod with no scripts → still gets default commands, promoted via start
        let fs = MemoryFs::new(&[("go.mod", "module example.com/app\n\ngo 1.22.0\n")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert!(disc.services[0].build().is_some());
        assert!(disc.services[0].start().is_some());
    }

    #[test]
    fn go_work_only_triggers_detection() {
        // go.work without go.mod should still detect Go
        let fs = MemoryFs::new(&[("go.work", "go 1.22.0\n\nuse (\n\t./svc1\n\t./svc2\n)")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Go));
        if let Some(LanguageConfig::Go(ref gc)) = svc.runtimes[0].language_config {
            assert!(gc.workspace);
        } else {
            panic!("expected GoConfig with workspace=true");
        }
    }

    #[test]
    fn go_version_file() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n\ngo 1.22.0\n"),
            (".go-version", "1.23.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        // .go-version should win over go.mod
        assert_eq!(rt.version.as_deref(), Some("1.23.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".go-version"));
    }

    #[test]
    fn go_version_file_strips_v_prefix() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n\ngo 1.22.0\n"),
            (".go-version", "v1.23.1\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.23.1"));
    }

    #[test]
    fn go_tool_versions_golang_key() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n"),
            (".tool-versions", "golang 1.22.5\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.22.5"));
        assert_eq!(rt.version_source.as_deref(), Some(".tool-versions"));
    }

    #[test]
    fn go_tool_versions_go_key() {
        let fs = MemoryFs::new(&[
            ("go.mod", "module example.com/app\n"),
            (".tool-versions", "go 1.22.6\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.22.6"));
        assert_eq!(rt.version_source.as_deref(), Some(".tool-versions"));
    }

    // -- Node start fallback --

    #[test]
    fn node_start_fallback_main_field() {
        let fs = MemoryFs::new(&[("package.json", r#"{"name":"app","main":"src/server.js"}"#)]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("node src/server.js"));
    }

    #[test]
    fn node_start_fallback_index_js() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"name":"app"}"#),
            ("index.js", "console.log('hello')"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("node index.js"));
    }

    #[test]
    fn node_start_fallback_index_ts() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"name":"app"}"#),
            ("index.ts", "console.log('hello')"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("node index.ts"));
    }

    #[test]
    fn node_start_fallback_bun_runtime() {
        let fs = MemoryFs::new(&[
            ("package.json", r#"{"name":"app","main":"src/server.ts"}"#),
            ("bun.lockb", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("bun src/server.ts"));
    }

    // -- Rust --

    #[test]
    fn rust_cargo() {
        let fs = MemoryFs::new(&[(
            "Cargo.toml",
            r#"
[package]
name = "myapp"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"

[dependencies]
axum = "0.8"
"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Rust));
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "rust");
        assert_eq!(rt.version.as_deref(), Some("1.85"));
        assert_eq!(svc.framework(), Some("axum"));
        if let Some(LanguageConfig::Rust(ref rc)) = svc.runtimes[0].language_config {
            assert_eq!(rc.edition.as_deref(), Some("2024"));
            assert_eq!(rc.binary_name.as_deref(), Some("myapp"));
        } else {
            panic!("expected RustConfig");
        }
    }

    // -- Ruby --

    #[test]
    fn ruby_gemfile_rails() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\ngem 'rails', '~> 7.1'\ngem 'pg'\ngem 'sprockets-rails'\n",
            ),
            (".ruby-version", "3.3.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Ruby));
        let rt = &svc.runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("3.3.0"));
        assert_eq!(svc.framework(), Some("rails"));
        if let Some(LanguageConfig::Ruby(ref rc)) = svc.runtimes[0].language_config {
            assert_eq!(rc.asset_pipeline.as_deref(), Some("sprockets"));
        } else {
            panic!("expected RubyConfig");
        }
    }

    // -- PHP --

    #[test]
    fn php_composer() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.2","laravel/framework":"^11.0","ext-pgsql":"*","ext-mbstring":"*"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Php));
        assert_eq!(svc.framework(), Some("laravel"));
        if let Some(LanguageConfig::Php(ref pc)) = svc.runtimes[0].language_config {
            assert!(pc.extensions.contains(&"pgsql".to_string()));
            assert!(pc.extensions.contains(&"mbstring".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    // -- Java --

    #[test]
    fn java_maven() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<?xml version="1.0"?>
<project>
  <properties>
    <java.version>21</java.version>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-starter-web</artifactId>
    </dependency>
  </dependencies>
</project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Java));
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "maven");
        assert_eq!(svc.framework(), Some("spring-boot"));
    }

    #[test]
    fn java_gradle_wrapper() {
        let fs = MemoryFs::new(&[
            ("build.gradle", "plugins { id 'org.springframework.boot' }"),
            ("gradlew", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Java(ref jc)) = disc.services[0].runtimes[0].language_config {
            assert!(jc.build_tool_wrapper);
        } else {
            panic!("expected JavaConfig");
        }
    }

    #[test]
    fn java_maven_commands() {
        let fs = MemoryFs::new(&[
            (
                "pom.xml",
                r#"<project>
  <properties><java.version>21</java.version></properties>
  <dependencies>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-starter-web</artifactId>
    </dependency>
  </dependencies>
</project>"#,
            ),
            ("mvnw", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(
            svc.build(),
            Some("./mvnw -B -DskipTests clean package -Pproduction")
        );
        assert_eq!(
            svc.start(),
            Some("java -Dserver.port=$PORT $JAVA_OPTS -jar target/*jar")
        );
        assert_eq!(svc.dev(), Some("./mvnw spring-boot:run"));
    }

    #[test]
    fn java_gradle_commands() {
        let fs = MemoryFs::new(&[
            (
                "build.gradle",
                "plugins { id 'org.springframework.boot' version '3.2.0' }",
            ),
            ("gradlew", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(
            svc.build(),
            Some("./gradlew clean build -x check -x test -Pproduction")
        );
        // Gradle start filters out -plain jars
        assert!(svc.start().unwrap().contains("! -name '*-plain*'"));
        assert_eq!(svc.dev(), Some("./gradlew bootRun"));
    }

    #[test]
    fn java_maven_no_wrapper() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies></dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(
            svc.build(),
            Some("mvn -B -DskipTests clean package -Pproduction")
        );
        assert_eq!(svc.dev(), Some("mvn compile exec:java"));
    }

    #[test]
    fn java_gradle_no_wrapper() {
        let fs = MemoryFs::new(&[("build.gradle", "apply plugin: 'java'")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert!(svc.build().unwrap().starts_with("gradle"));
        assert_eq!(svc.dev(), Some("gradle run"));
    }

    #[test]
    fn java_quarkus_maven() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>io.quarkus</groupId><artifactId>quarkus-core</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("quarkus"));
        assert!(svc.start().unwrap().contains("-Dquarkus.http.port=$PORT"));
        assert_eq!(svc.dev(), Some("mvn quarkus:dev"));
    }

    #[test]
    fn java_micronaut_gradle() {
        let fs = MemoryFs::new(&[
            (
                "build.gradle",
                "plugins { id 'io.micronaut.application' version '4.0.0' }",
            ),
            ("gradlew", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("micronaut"));
        assert!(
            svc.start()
                .unwrap()
                .contains("-Dmicronaut.server.port=$PORT")
        );
        assert_eq!(svc.dev(), Some("./gradlew run"));
    }

    #[test]
    fn java_grails_port_config() {
        let fs = MemoryFs::new(&[
            (
                "build.gradle",
                "plugins { id 'org.grails.grails-web' version '6.0.0' }",
            ),
            ("gradlew", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("grails"));
        // Grails runs on Spring Boot — same port config
        assert!(svc.start().unwrap().contains("-Dserver.port=$PORT"));
        assert_eq!(svc.dev(), Some("./gradlew bootRun"));
    }

    #[test]
    fn java_vertx_gradle() {
        let fs = MemoryFs::new(&[
            (
                "build.gradle.kts",
                r#"dependencies { implementation("io.vertx:vertx-core:4.5.0") }"#,
            ),
            ("gradlew", "#!/bin/sh"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("vertx"));
        assert_eq!(disc.services[0].dev(), Some("./gradlew run"));
    }

    #[test]
    fn java_system_deps() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies></dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"ca-certificates".to_string())
        );
    }

    #[test]
    fn java_version_maven_release_tag() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project>
  <build><plugins><plugin>
    <artifactId>maven-compiler-plugin</artifactId>
    <configuration><release>17</release></configuration>
  </plugin></plugins></build>
</project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("17"));
    }

    #[test]
    fn java_version_gradle_toolchain() {
        let fs = MemoryFs::new(&[(
            "build.gradle.kts",
            r#"java { toolchain { languageVersion.set(JavaLanguageVersion.of(21)) } }"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("21"));
    }

    #[test]
    fn java_wildfly_swarm_port() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>org.wildfly.swarm</groupId><artifactId>undertow</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .start()
                .unwrap()
                .contains("-Dswarm.http.port=$PORT")
        );
    }

    #[test]
    fn java_flyway_detection() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>org.flywaydb</groupId><artifactId>flyway-core</artifactId></dependency>
  <dependency><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-web</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Java(ref jc)) = disc.services[0].runtimes[0].language_config {
            assert!(jc.has_flyway);
            assert!(!jc.has_liquibase);
        } else {
            panic!("expected JavaConfig");
        }
    }

    #[test]
    fn java_liquibase_detection() {
        let fs = MemoryFs::new(&[(
            "build.gradle",
            r#"plugins { id 'org.springframework.boot' }
dependencies { implementation 'org.liquibase:liquibase-core' }"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Java(ref jc)) = disc.services[0].runtimes[0].language_config {
            assert!(jc.has_liquibase);
            assert!(!jc.has_flyway);
        } else {
            panic!("expected JavaConfig");
        }
    }

    #[test]
    fn java_spring_boot_actuator_healthcheck() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-web</artifactId></dependency>
  <dependency><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-actuator</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/actuator/health".into()))
        );
    }

    #[test]
    fn java_spring_boot_no_actuator_no_healthcheck() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-web</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].healthcheck.is_none());
    }

    #[test]
    fn java_quarkus_healthcheck() {
        let fs = MemoryFs::new(&[(
            "pom.xml",
            r#"<project><dependencies>
  <dependency><groupId>io.quarkus</groupId><artifactId>quarkus-core</artifactId></dependency>
  <dependency><groupId>io.quarkus</groupId><artifactId>quarkus-smallrye-health</artifactId></dependency>
</dependencies></project>"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/q/health".into()))
        );
    }

    #[test]
    fn java_micronaut_healthcheck() {
        let fs = MemoryFs::new(&[(
            "build.gradle",
            r#"plugins { id 'io.micronaut.application' }
dependencies { implementation 'io.micronaut:micronaut-management' }"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/health".into()))
        );
    }

    #[test]
    fn ruby_rails_healthcheck() {
        let fs = MemoryFs::new(&[("Gemfile", "source 'https://rubygems.org'\ngem 'rails'\n")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/up".into()))
        );
    }

    #[test]
    fn ruby_okcomputer_healthcheck() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\ngem 'sinatra'\ngem 'okcomputer'\n",
            ),
            ("config.ru", "run Sinatra::Application"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/okcomputer".into()))
        );
    }

    #[test]
    fn ruby_health_check_gem_healthcheck() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\ngem 'sinatra'\ngem 'health_check'\n",
            ),
            ("config.ru", "run Sinatra::Application"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/health_check".into()))
        );
    }

    #[test]
    fn ruby_rails_takes_precedence_over_health_check_gem() {
        // Rails /up is set by the package signal (first-writer-wins).
        // health_check gem is also present but doesn't override.
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'health_check'\n",
        )]);

        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/up".into()))
        );
    }

    #[test]
    fn ruby_sinatra_no_healthcheck() {
        let fs = MemoryFs::new(&[
            ("Gemfile", "source 'https://rubygems.org'\ngem 'sinatra'\n"),
            ("config.ru", "run Sinatra::Application"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].healthcheck.is_none());
    }

    #[test]
    fn php_laravel_healthcheck() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.2","laravel/framework":"^11.0"}}"#,
            ),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/up".into()))
        );
    }

    #[test]
    fn elixir_phoenix_healthcheck() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"defmodule App.MixProject do
  def project, do: [app: :app, elixir: "~> 1.17", deps: deps()]
  defp deps, do: [{:phoenix, "~> 1.7"}]
end"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].healthcheck,
            Some(Healthcheck::Path("/health".into()))
        );
    }

    #[test]
    fn elixir_no_phoenix_no_healthcheck() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"defmodule App.MixProject do
  def project, do: [app: :app, elixir: "~> 1.17", deps: deps()]
  defp deps, do: [{:ecto_sql, "~> 3.11"}]
end"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].healthcheck.is_none());
    }

    // -- Elixir --

    #[test]
    fn elixir_mix() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}, {:postgrex, "~> 0.18"}]
  end
end
"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Elixir));
        assert_eq!(svc.framework(), Some("phoenix"));
    }

    // -- Cross-cutting --

    #[test]
    fn tool_versions() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            (".tool-versions", "nodejs 20.11.0\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".tool-versions"));
    }

    #[test]
    fn mise_toml() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            (".mise.toml", "[tools]\nnode = \"20.11.0\"\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".mise.toml"));
    }

    #[test]
    fn framework_no_scripts_no_promotion() {
        // next in deps but no scripts → DirContext emitted but no start command, so not promoted
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","dependencies":{"next":"14.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty());
    }

    #[test]
    fn no_framework_no_scripts_no_promotion() {
        // bare package.json with no deps, no scripts → not promoted
        let fs = MemoryFs::new(&[("package.json", r#"{"name":"lib"}"#)]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty());
    }

    #[test]
    fn multi_language_dir() {
        // package.json + go.mod in same dir → two DirContexts
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            ("go.mod", "module example.com/app\n\ngo 1.22.0\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        // Both emit context, but Go has default commands (start) so it gets promoted.
        // Node also has start script. Multiple services possible.
        assert!(!disc.services.is_empty());
    }

    // ==========================================================================
    // Node.js — new feature tests
    // ==========================================================================

    #[test]
    fn node_bun_lock_text_format() {
        // bun.lock (text, Bun 1.2+) should detect bun as PM and runtime
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"bun run index.ts"}}"#,
            ),
            ("bun.lock", "lockfileVersion: 0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "bun");
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "bun");
    }

    #[test]
    fn node_bun_lockb_binary_format() {
        // bun.lockb (binary, legacy) should also detect bun
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"bun run index.ts"}}"#,
            ),
            ("bun.lockb", "\x00"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.name, "bun");
    }

    #[test]
    fn node_react_router_framework() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node server.js"},
            "dependencies":{"@react-router/dev":"^7.0.0","react":"^18.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("react-router"));
        assert_eq!(disc.services[0].output_dir(), Some("build"));
    }

    #[test]
    fn node_tanstack_start_framework() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node server.js"},
            "dependencies":{"@tanstack/start":"^1.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("tanstack-start"));
        assert_eq!(disc.services[0].output_dir(), Some(".output"));
    }

    #[test]
    fn node_sveltekit_adapter_node() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node build/index.js"},
            "dependencies":{"@sveltejs/adapter-node":"^5.0.0","@sveltejs/kit":"^2.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("sveltekit"));
        assert_eq!(disc.services[0].output_dir(), Some("build"));
    }

    #[test]
    fn node_angular_cli() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"ng serve"},
            "devDependencies":{"@angular/cli":"^17.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("angular"));
        assert_eq!(disc.services[0].output_dir(), Some("dist"));
    }

    #[test]
    fn node_puppeteer_real_system_deps() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},
            "dependencies":{"puppeteer":"^22.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        // Should have real library packages, not just "chromium"
        assert!(svc.system_deps.contains(&"libnss3".to_string()));
        assert!(svc.system_deps.contains(&"libgbm1".to_string()));
        assert!(svc.system_deps.contains(&"libasound2".to_string()));
        assert!(!svc.system_deps.contains(&"chromium".to_string()));
        // NodeConfig should flag puppeteer
        if let Some(LanguageConfig::Node(ref nc)) = svc.runtimes[0].language_config {
            assert!(nc.has_puppeteer);
        } else {
            panic!("expected NodeConfig");
        }
    }

    #[test]
    fn node_version_precedence_node_version_over_engines() {
        // .node-version should win over engines.node
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":">=18.0.0"}}"#,
            ),
            (".node-version", "22.1.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("22.1.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".node-version"));
    }

    #[test]
    fn node_version_precedence_nvmrc_over_engines() {
        // .nvmrc should win over engines.node (but lose to .node-version)
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":">=18.0.0"}}"#,
            ),
            (".nvmrc", "20.11.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".nvmrc"));
    }

    #[test]
    fn node_engine_version_caret() {
        // ^18.17.0 → just major "18"
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":"^18.17.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("18"));
        assert_eq!(rt.version_source.as_deref(), Some("package.json"));
    }

    #[test]
    fn node_engine_version_tilde() {
        // ~20.11.0 → just major "20"
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":"~20.11.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20"));
    }

    #[test]
    fn node_engine_version_gt() {
        // >18 → just major "18"
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":">18"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("18"));
    }

    #[test]
    fn node_engine_version_exact_pinned() {
        // Exact version without range → full version returned
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node index.js"},"engines":{"node":"20.11.1"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.1"));
    }

    #[test]
    fn node_next_output_dir() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"next start"},
            "dependencies":{"next":"14.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].output_dir(), Some(".next"));
    }

    // ==========================================================================
    // Node.js — static site detection
    // ==========================================================================

    #[test]
    fn node_static_vite_react() {
        // Vite + React + build script + no start → static SPA
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"build":"vite build"},
                "dependencies":{"react":"^18.0.0","vite":"^5.0.0"}}"#,
            ),
            ("vite.config.ts", "export default {}"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert!(is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_vite_with_start_not_static() {
        // Vite + React + start script → NOT static (has a server)
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"node server.js","build":"vite build"},
            "dependencies":{"react":"^18.0.0","vite":"^5.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        // Has start script → promoted as server, not SPA
        assert!(!is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_vite_sveltekit_not_static() {
        // SvelteKit uses Vite internally but is NOT static by default
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"vite build"},
            "dependencies":{"vite":"^5.0.0","@sveltejs/kit":"^2.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        // SvelteKit → server framework, not promoted without start
        assert!(disc.services.is_empty() || !is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_astro_default() {
        // Astro without SSR adapter → static
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"astro build"},
            "dependencies":{"astro":"^4.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert!(is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_astro_ssr_not_static() {
        // Astro with @astrojs/node adapter → SSR, NOT static
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"astro build"},
            "dependencies":{"astro":"^4.0.0","@astrojs/node":"^8.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty() || !is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_astro_server_config_not_static() {
        // Astro with output: 'server' in config → NOT static
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"build":"astro build"},
                "dependencies":{"astro":"^4.0.0"}}"#,
            ),
            (
                "astro.config.mjs",
                "import { defineConfig } from 'astro/config';\nexport default defineConfig({ output: 'server' });",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty() || !is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_cra() {
        // Create React App: react-scripts dep + react-scripts build → static
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"react-scripts build"},
            "dependencies":{"react":"^18.0.0","react-scripts":"^5.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert!(is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_angular() {
        // Angular with ng build → static SPA
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"ng build"},
            "dependencies":{"@angular/core":"^17.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert!(is_node_spa(&disc.services[0]));
    }

    #[test]
    fn node_static_no_build_script_not_static() {
        // Vite dep but no build script → NOT static (nothing to build)
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","dependencies":{"react":"^18.0.0","vite":"^5.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty());
    }

    #[test]
    fn node_static_express_not_static() {
        // Vite + Express → server app, NOT static
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"build":"vite build"},
            "dependencies":{"react":"^18.0.0","vite":"^5.0.0","express":"^4.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty() || !is_node_spa(&disc.services[0]));
    }

    // ==========================================================================
    // Python — new feature tests
    // ==========================================================================

    #[test]
    fn python_pdm_package_manager() {
        let fs = MemoryFs::new(&[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
            ),
            ("pdm.lock", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "pdm");
        assert_eq!(disc.services[0].install(), Some("pdm install"));
    }

    #[test]
    fn python_fasthtml_framework() {
        let fs = MemoryFs::new(&[(
            "requirements.txt",
            "python-fasthtml==0.6.0\nuvicorn==0.30.0\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("fasthtml"));
    }

    #[test]
    fn python_pipfile_version() {
        let fs = MemoryFs::new(&[
            (
                "Pipfile",
                "[packages]\nflask = \"*\"\ngunicorn = \"*\"\n\n[requires]\npython_version = \"3.12\"\n",
            ),
            ("Pipfile.lock", "{}"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("3.12"));
        assert_eq!(rt.version_source.as_deref(), Some("Pipfile"));
    }

    #[test]
    fn python_pipfile_deps() {
        // Pipfile [packages] should be collected for framework detection
        let fs = MemoryFs::new(&[(
            "Pipfile",
            "[packages]\ndjango = \"*\"\npsycopg2 = \"*\"\ngunicorn = \"*\"\n\n[requires]\npython_version = \"3.11\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("django"));
    }

    #[test]
    fn python_main_file_detection() {
        let fs = MemoryFs::new(&[
            ("requirements.txt", "flask==3.0.0\ngunicorn==22.0.0\n"),
            ("app.py", "from flask import Flask"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.main_file.as_deref(), Some("app.py"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_pydub_ffmpeg_sysdep() {
        let fs = MemoryFs::new(&[(
            "requirements.txt",
            "flask==3.0.0\npydub==0.25.1\ngunicorn==22.0.0\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].system_deps.contains(&"ffmpeg".to_string()));
    }

    // ==========================================================================
    // Go — new feature tests
    // ==========================================================================

    #[test]
    fn go_always_has_ca_certificates() {
        let fs = MemoryFs::new(&[("go.mod", "module example.com/app\n\ngo 1.22.0\n")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"ca-certificates".to_string())
        );
    }

    #[test]
    fn go_build_ldflags() {
        let fs = MemoryFs::new(&[("go.mod", "module example.com/app\n\ngo 1.22.0\n")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].build(),
            Some("go build -ldflags=\"-w -s\" -o app .")
        );
    }

    // ==========================================================================
    // Rust — new feature tests
    // ==========================================================================

    #[test]
    fn rust_toolchain_toml_version() {
        let fs = MemoryFs::new(&[
            (
                "Cargo.toml",
                "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85.0\"\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.85.0"));
        assert_eq!(rt.version_source.as_deref(), Some("rust-toolchain.toml"));
    }

    #[test]
    fn rust_toolchain_plain_text() {
        let fs = MemoryFs::new(&[
            (
                "Cargo.toml",
                "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            ("rust-toolchain", "1.82.0\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.82.0"));
        assert_eq!(rt.version_source.as_deref(), Some("rust-toolchain"));
    }

    #[test]
    fn rust_toolchain_toml_beats_plain_text() {
        // rust-toolchain.toml should take precedence over rust-toolchain (plain text)
        let fs = MemoryFs::new(&[
            (
                "Cargo.toml",
                "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85.0\"\n"),
            ("rust-toolchain", "1.80.0\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.85.0"));
        assert_eq!(rt.version_source.as_deref(), Some("rust-toolchain.toml"));
    }

    #[test]
    fn rust_toolchain_stable_ignored() {
        // "stable" in rust-toolchain.toml → no version (not a pinned version)
        let fs = MemoryFs::new(&[
            (
                "Cargo.toml",
                "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"1.75\"\n\n[dependencies]\n",
            ),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        // Should fall through to Cargo.toml rust-version
        assert_eq!(rt.version.as_deref(), Some("1.75"));
        assert_eq!(rt.version_source.as_deref(), Some("Cargo.toml"));
    }

    #[test]
    fn rust_version_file() {
        let fs = MemoryFs::new(&[
            (
                "Cargo.toml",
                "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            (".rust-version", "1.83.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.83.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".rust-version"));
    }

    #[test]
    fn rust_workspace_detection() {
        let fs = MemoryFs::new(&[(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n\n[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Rust(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert!(rc.workspace);
        } else {
            panic!("expected RustConfig");
        }
    }

    #[test]
    fn rust_default_run() {
        let fs = MemoryFs::new(&[(
            "Cargo.toml",
            "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"server\"\n\n[dependencies]\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Rust(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(rc.binary_name.as_deref(), Some("server"));
        } else {
            panic!("expected RustConfig");
        }
        assert_eq!(disc.services[0].start(), Some("./target/release/server"));
    }

    #[test]
    fn rust_bin_table() {
        let fs = MemoryFs::new(&[(
            "Cargo.toml",
            "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"cli\"\npath = \"src/main.rs\"\n\n[dependencies]\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Rust(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(rc.binary_name.as_deref(), Some("cli"));
        } else {
            panic!("expected RustConfig");
        }
        assert_eq!(disc.services[0].start(), Some("./target/release/cli"));
    }

    // ==========================================================================
    // Ruby — new feature tests
    // ==========================================================================

    #[test]
    fn ruby_gemfile_lock_version() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\ngem 'rails'\ngem 'pg'\n",
            ),
            (
                "Gemfile.lock",
                "GEM\n  remote: https://rubygems.org/\n  specs:\n    rails (7.1.0)\n\nPLATFORMS\n  ruby\n\nRUBY VERSION\n   ruby 3.3.0p0\n\nBUNDLED WITH\n   2.5.4\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("3.3.0"));
        assert_eq!(rt.version_source.as_deref(), Some("Gemfile.lock"));
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.version.as_deref(), Some("2.5.4"));
    }

    #[test]
    fn ruby_ruby_version_beats_gemfile_lock() {
        // .ruby-version should take precedence over Gemfile.lock
        let fs = MemoryFs::new(&[
            ("Gemfile", "source 'https://rubygems.org'\ngem 'rails'\n"),
            (".ruby-version", "3.3.1"),
            (
                "Gemfile.lock",
                "RUBY VERSION\n   ruby 3.3.0p0\n\nBUNDLED WITH\n   2.5.4\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("3.3.1"));
        assert_eq!(rt.version_source.as_deref(), Some(".ruby-version"));
    }

    #[test]
    fn ruby_execjs_needs_node() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'execjs'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert!(rc.needs_node);
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_config_ru_rack_start() {
        // Sinatra-like app: Gemfile + config.ru, no framework → rack start command
        let fs = MemoryFs::new(&[
            ("Gemfile", "source 'https://rubygems.org'\ngem 'rack'\n"),
            ("config.ru", "run Rack::App"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].start(),
            Some("bundle exec rackup config.ru -p ${PORT:-3000}")
        );
    }

    #[test]
    fn ruby_bootsnap_detection() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'bootsnap'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert!(rc.has_bootsnap);
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_system_deps_libvips_charlock() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'libvips'\ngem 'charlock_holmes'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libvips-dev".to_string())
        );
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libicu-dev".to_string())
        );
    }

    #[test]
    fn ruby_always_has_libyaml_jemalloc() {
        let fs = MemoryFs::new(&[("Gemfile", "source 'https://rubygems.org'\ngem 'rails'\n")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert!(svc.system_deps.contains(&"libyaml-dev".to_string()));
        assert!(svc.system_deps.contains(&"libjemalloc2".to_string()));
    }

    #[test]
    fn ruby_yjit_deps_for_3_2_plus() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\nruby '3.3.0'\ngem 'rails'\n",
            ),
            (".ruby-version", "3.3.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert!(svc.system_deps.contains(&"rustc".to_string()));
        assert!(svc.system_deps.contains(&"cargo".to_string()));
    }

    #[test]
    fn ruby_no_yjit_deps_for_3_1() {
        let fs = MemoryFs::new(&[
            (
                "Gemfile",
                "source 'https://rubygems.org'\nruby '3.1.4'\ngem 'rails'\n",
            ),
            (".ruby-version", "3.1.4"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert!(!svc.system_deps.contains(&"rustc".to_string()));
    }

    #[test]
    fn ruby_sqlite3_system_deps() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'sqlite3'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libsqlite3-dev".to_string())
        );
    }

    #[test]
    fn ruby_ffi_system_deps() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'ffi'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libffi-dev".to_string())
        );
    }

    #[test]
    fn ruby_grpc_system_deps() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'grpc'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"build-essential".to_string())
        );
    }

    #[test]
    fn ruby_app_server_puma() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'puma'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(rc.app_server.as_deref(), Some("puma"));
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_app_server_unicorn() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'unicorn'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(rc.app_server.as_deref(), Some("unicorn"));
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_sidekiq_detection() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'sidekiq'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert!(rc.has_sidekiq);
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_good_job_detection() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'good_job'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Ruby(ref rc)) = disc.services[0].runtimes[0].language_config {
            assert!(rc.has_good_job);
        } else {
            panic!("expected RubyConfig");
        }
    }

    #[test]
    fn ruby_mini_racer_system_deps() {
        let fs = MemoryFs::new(&[(
            "Gemfile",
            "source 'https://rubygems.org'\ngem 'rails'\ngem 'mini_racer'\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libv8-dev".to_string())
        );
    }

    // ==========================================================================
    // PHP — new feature tests
    // ==========================================================================

    #[test]
    fn php_index_php_with_artisan() {
        // index.php + artisan → Laravel detection even without composer.json framework dep
        let fs = MemoryFs::new(&[
            ("index.php", "<?php echo 'Hello'; ?>"),
            ("composer.json", r#"{"require":{"php":">=8.2"}}"#),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Php));
        assert_eq!(svc.framework(), Some("laravel"));
        // Has composer.json → install command
        assert_eq!(
            svc.install(),
            Some("composer install --optimize-autoloader --no-scripts --no-interaction")
        );
    }

    #[test]
    fn php_artisan_laravel_detection() {
        // artisan file → Laravel framework even without laravel/framework in require
        let fs = MemoryFs::new(&[
            ("composer.json", r#"{"require":{"php":">=8.2"}}"#),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("laravel"));
    }

    #[test]
    fn php_laravel_auto_extensions() {
        // Laravel detected → auto-include required extensions
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.2","laravel/framework":"^11.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.extensions.contains(&"pdo".to_string()));
            assert!(pc.extensions.contains(&"mbstring".to_string()));
            assert!(pc.extensions.contains(&"tokenizer".to_string()));
            assert!(pc.extensions.contains(&"xml".to_string()));
            assert!(pc.extensions.contains(&"bcmath".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    // ==========================================================================
    // Elixir — new feature tests
    // ==========================================================================

    #[test]
    fn elixir_version_file() {
        let fs = MemoryFs::new(&[
            (
                "mix.exs",
                r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
end
"#,
            ),
            (".elixir-version", "1.18.1"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        // .elixir-version should win over mix.exs
        assert_eq!(rt.version.as_deref(), Some("1.18.1"));
        assert_eq!(rt.version_source.as_deref(), Some(".elixir-version"));
    }

    #[test]
    fn elixir_erlang_version_file() {
        let fs = MemoryFs::new(&[
            (
                "mix.exs",
                r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
end
"#,
            ),
            (".erlang-version", "26.2.1"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Elixir(ref ec)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(ec.erlang_version.as_deref(), Some("26.2.1"));
            assert_eq!(ec.erlang_version_source.as_deref(), Some(".erlang-version"));
        } else {
            panic!("expected ElixirConfig");
        }
    }

    #[test]
    fn elixir_app_name() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_cool_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
end
"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Elixir(ref ec)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(ec.app_name.as_deref(), Some("my_cool_app"));
        } else {
            panic!("expected ElixirConfig");
        }
    }

    #[test]
    fn elixir_has_ecto() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}, {:ecto_sql, "~> 3.11"}, {:postgrex, "~> 0.18"}]
  end
end
"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Elixir(ref ec)) = disc.services[0].runtimes[0].language_config {
            assert!(ec.has_ecto);
        } else {
            panic!("expected ElixirConfig");
        }
    }

    #[test]
    fn elixir_has_assets_deploy() {
        let fs = MemoryFs::new(&[(
            "mix.exs",
            r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
  defp aliases do
    ["assets.deploy": ["esbuild default --minify", "phx.digest"]]
  end
end
"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Elixir(ref ec)) = disc.services[0].runtimes[0].language_config {
            assert!(ec.has_assets_deploy);
        } else {
            panic!("expected ElixirConfig");
        }
    }

    // ==========================================================================
    // Deno
    // ==========================================================================

    #[test]
    fn deno_json_basic() {
        let fs = MemoryFs::new(&[
            (
                "deno.json",
                r#"{"tasks":{"start":"deno run --allow-all main.ts"}}"#,
            ),
            ("main.ts", "console.log('hello')"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::TypeScript));
        assert_eq!(svc.runtimes[0].name, "deno");
        assert_eq!(
            svc.runtimes[0].package_manager.as_ref().unwrap().name,
            "deno"
        );
        assert_eq!(svc.start(), Some("deno task start"));
    }

    #[test]
    fn deno_jsonc() {
        let fs = MemoryFs::new(&[
            (
                "deno.jsonc",
                r#"{"tasks":{"start":"deno run --allow-all main.ts"}}"#,
            ),
            ("main.ts", "console.log('hello')"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.runtimes[0].name, "deno");
    }

    #[test]
    fn deno_version_file() {
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{}"#),
            (".deno-version", "2.1.4"),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("2.1.4"));
        assert_eq!(rt.version_source.as_deref(), Some(".deno-version"));
    }

    #[test]
    fn deno_version_from_tool_versions() {
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{}"#),
            (".tool-versions", "deno 2.0.0\nnodejs 20.11.0"),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = disc
            .services
            .iter()
            .find(|s| s.runtimes.first().is_some_and(|r| r.name == "deno"))
            .unwrap();
        assert_eq!(svc.runtimes[0].version.as_deref(), Some("2.0.0"));
        assert_eq!(
            svc.runtimes[0].version_source.as_deref(),
            Some(".tool-versions")
        );
    }

    #[test]
    fn deno_version_from_mise_toml() {
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{}"#),
            (".mise.toml", "[tools]\ndeno = \"2.1.0\""),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = disc
            .services
            .iter()
            .find(|s| s.runtimes.first().is_some_and(|r| r.name == "deno"))
            .unwrap();
        assert_eq!(svc.runtimes[0].version.as_deref(), Some("2.1.0"));
        assert_eq!(
            svc.runtimes[0].version_source.as_deref(),
            Some(".mise.toml")
        );
    }

    #[test]
    fn deno_main_file_detection() {
        // No explicit start task → auto-generates from main file
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{}"#),
            ("main.ts", "Deno.serve(() => new Response('hi'))"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("deno run --allow-all main.ts"));
        assert_eq!(svc.build(), Some("deno cache main.ts"));
    }

    #[test]
    fn deno_main_js_fallback() {
        let fs = MemoryFs::new(&[("deno.json", r#"{}"#), ("main.js", "console.log('hi')")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert_eq!(
            disc.services[0].start(),
            Some("deno run --allow-all main.js")
        );
    }

    #[test]
    fn deno_tasks_override_auto() {
        // Explicit tasks in deno.json take priority over auto-generated commands
        let fs = MemoryFs::new(&[
            (
                "deno.json",
                r#"{"tasks":{"start":"deno run -A server.ts","build":"deno compile server.ts","dev":"deno run --watch server.ts"}}"#,
            ),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        assert_eq!(svc.start(), Some("deno task start"));
        assert_eq!(svc.build(), Some("deno task build"));
        assert_eq!(svc.dev(), Some("deno task dev"));
    }

    #[test]
    fn deno_fresh_framework() {
        let fs = MemoryFs::new(&[
            (
                "deno.json",
                r#"{"imports":{"$fresh/":"https://deno.land/x/fresh@1.6.8/"},"tasks":{"start":"deno run -A main.ts"}}"#,
            ),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("fresh"));
    }

    #[test]
    fn deno_hono_framework() {
        let fs = MemoryFs::new(&[
            (
                "deno.json",
                r#"{"imports":{"hono/":"https://deno.land/x/hono/"},"tasks":{"start":"deno run -A main.ts"}}"#,
            ),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("hono"));
    }

    #[test]
    fn deno_oak_framework() {
        let fs = MemoryFs::new(&[
            (
                "deno.json",
                r#"{"imports":{"@oak/oak":"jsr:@oak/oak@^17"},"tasks":{"start":"deno run -A main.ts"}}"#,
            ),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("oak"));
    }

    #[test]
    fn deno_no_framework() {
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].framework().is_none());
    }

    #[test]
    fn deno_version_precedence_deno_version_over_tool_versions() {
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#),
            (".deno-version", "2.1.4"),
            (".tool-versions", "deno 2.0.0"),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("2.1.4"));
        assert_eq!(rt.version_source.as_deref(), Some(".deno-version"));
    }

    #[test]
    fn deno_no_install_command() {
        // Deno has no install command — deps are cached on run
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].install().is_none());
    }

    #[test]
    fn deno_and_node_coexist() {
        // Both deno.json and package.json → both emit DirContext at same dir,
        // dedup merges them into one service (derived-name dedup rule).
        // First emitter (node) wins for fields that are set by both.
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node server.js"}}"#,
            ),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        // Merged into one service — both languages detected the same dir
        assert_eq!(disc.services.len(), 1);
        // The service should have one of the start commands (first wins in merge)
        assert!(disc.services[0].start().is_some());
    }

    #[test]
    fn deno_not_staticfile() {
        // deno.json + index.html → Deno claims it, not staticfile
        let fs = MemoryFs::new(&[
            ("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#),
            ("index.html", "<html></html>"),
            ("main.ts", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].runtimes[0].name, "deno");
        assert_ne!(disc.services[0].language(), Some(Language::Html));
    }

    // ==========================================================================
    // Staticfile — pure static site detection (Language::Html)
    // ==========================================================================

    #[test]
    fn staticfile_index_html() {
        let fs = MemoryFs::new(&[(
            "index.html",
            "<!DOCTYPE html><html><body>Hello</body></html>",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Html));
        assert_eq!(svc.output_dir(), Some("."));
        assert_eq!(svc.runtimes[0].name, "static");
        assert!(svc.start().is_none());
    }

    #[test]
    fn staticfile_public_dir() {
        // public/index.html → walker visits public/ dir, staticfile detects there
        let fs = MemoryFs::new(&[(
            "public/index.html",
            "<!DOCTYPE html><html><body>Hello</body></html>",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Html));
        assert_eq!(svc.output_dir(), Some("."));
        assert_eq!(svc.dir, "public");
    }

    #[test]
    fn staticfile_config() {
        let fs = MemoryFs::new(&[
            ("Staticfile", "root: dist"),
            ("dist/index.html", "<html></html>"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Html));
        assert_eq!(svc.output_dir(), Some("dist"));
    }

    #[test]
    fn staticfile_not_when_package_json() {
        // index.html + package.json → Node claims it, not staticfile
        let fs = MemoryFs::new(&[
            ("index.html", "<html></html>"),
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node server.js"}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        // Should be a Node service, not a staticfile service
        if !disc.services.is_empty() {
            assert_ne!(disc.services[0].language(), Some(Language::Html));
        }
    }

    #[test]
    fn staticfile_not_when_no_html() {
        // No index.html, no Staticfile, no public/ → nothing detected
        let fs = MemoryFs::new(&[("readme.txt", "hello")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services.is_empty());
    }

    #[test]
    fn staticfile_both_root_and_public() {
        // Both index.html and public/index.html → two Html services
        // (root dir and public/ dir each detected independently)
        let fs = MemoryFs::new(&[
            ("index.html", "<html>root</html>"),
            ("public/index.html", "<html>public</html>"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 2);
        assert!(
            disc.services
                .iter()
                .all(|s| s.language() == Some(Language::Html))
        );
    }

    // ==========================================================================
    // New detection improvements
    // ==========================================================================

    #[test]
    fn node_bun_version_file() {
        // .bun-version should detect bun as runtime and PM
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"bun run index.ts"}}"#,
            ),
            (".bun-version", "1.1.30"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        let rt = &svc.runtimes[0];
        assert_eq!(rt.name, "bun");
        assert_eq!(rt.version.as_deref(), Some("1.1.30"));
        assert_eq!(rt.version_source.as_deref(), Some(".bun-version"));
        let pm = svc.runtimes[0].package_manager.as_ref().unwrap();
        assert_eq!(pm.name, "bun");
    }

    #[test]
    fn node_bun_version_file_with_node_lockfile() {
        // .bun-version + package-lock.json → node runtime (npm lockfile wins)
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"node index.js"}}"#,
            ),
            (".bun-version", "1.1.30"),
            ("package-lock.json", "{}"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.name, "node");
        let pm = disc.services[0].runtimes[0]
            .package_manager
            .as_ref()
            .unwrap();
        assert_eq!(pm.name, "npm");
    }

    #[test]
    fn node_angular_json_output_path() {
        // angular.json with custom outputPath should override default "dist"
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"ng serve"},
                "devDependencies":{"@angular/cli":"^17.0.0"}}"#,
            ),
            (
                "angular.json",
                r#"{"projects":{"my-app":{"architect":{"build":{"options":{"outputPath":"dist/my-app"}}}}}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].output_dir(), Some("dist/my-app"));
    }

    #[test]
    fn node_angular_json_default_project() {
        // angular.json with defaultProject should use that project's outputPath
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"app","scripts":{"start":"ng serve"},
                "devDependencies":{"@angular/cli":"^17.0.0"}}"#,
            ),
            (
                "angular.json",
                r#"{"defaultProject":"frontend","projects":{"backend":{"architect":{"build":{"options":{"outputPath":"dist/backend"}}}},"frontend":{"architect":{"build":{"options":{"outputPath":"dist/frontend"}}}}}}"#,
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].output_dir(), Some("dist/frontend"));
    }

    #[test]
    fn node_angular_no_angular_json_fallback() {
        // No angular.json → fallback to "dist"
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"app","scripts":{"start":"ng serve"},
            "devDependencies":{"@angular/cli":"^17.0.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].output_dir(), Some("dist"));
    }

    #[test]
    fn node_hono_framework() {
        let fs = MemoryFs::new(&[(
            "package.json",
            r#"{"name":"api","dependencies":{"hono":"^4.0.0"},"scripts":{"start":"node index.js"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("hono"));
    }

    #[test]
    fn node_elysia_framework() {
        let fs = MemoryFs::new(&[
            (
                "package.json",
                r#"{"name":"api","dependencies":{"elysia":"^1.0.0"},"scripts":{"start":"bun index.ts"}}"#,
            ),
            ("bun.lockb", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("elysia"));
    }

    #[test]
    fn python_django_wsgi_app() {
        // Django project with WSGI_APPLICATION in settings.py
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\ngunicorn==22.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
            (
                "myapp/settings.py",
                "DEBUG = True\nWSGI_APPLICATION = \"myapp.wsgi.application\"\nASGI_APPLICATION = \"myapp.asgi.application\"\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.wsgi_app.as_deref(), Some("myapp.wsgi.application"));
            assert_eq!(pc.asgi_app.as_deref(), Some("myapp.asgi.application"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_django_wsgi_config_dir() {
        // Django project with settings in config/ directory
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
            (
                "config/settings.py",
                "WSGI_APPLICATION = 'config.wsgi.application'\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.wsgi_app.as_deref(), Some("config.wsgi.application"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_bare_main_py() {
        // A bare main.py with no package manager files should still detect Python
        let fs = MemoryFs::new(&[("main.py", "print('hello world')")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.language(), Some(Language::Python));
        assert_eq!(svc.start(), Some("python main.py"));
    }

    #[test]
    fn python_bare_app_py() {
        let fs = MemoryFs::new(&[("app.py", "from flask import Flask")]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].language(), Some(Language::Python));
        assert_eq!(disc.services[0].start(), Some("python app.py"));
    }

    #[test]
    fn python_django_gunicorn_with_wsgi_app() {
        // Django + gunicorn + detected WSGI app → full gunicorn command
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\ngunicorn==22.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
            (
                "myapp/settings.py",
                "WSGI_APPLICATION = \"myapp.wsgi.application\"\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].start(),
            Some("gunicorn --bind 0.0.0.0:${PORT:-8000} myapp.wsgi.application")
        );
    }

    #[test]
    fn python_django_gunicorn_no_wsgi_fallback() {
        // Django + gunicorn but no settings.py found → plain gunicorn
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\ngunicorn==22.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].start(), Some("gunicorn"));
    }

    #[test]
    fn python_django_db_backend_postgres() {
        // Django settings with postgresql backend → libpq-dev
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
            (
                "myapp/settings.py",
                "DATABASES = {'default': {'ENGINE': 'django.db.backends.postgresql'}}\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libpq-dev".to_string())
        );
    }

    #[test]
    fn python_django_db_backend_mysql() {
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
            (
                "myapp/settings.py",
                "DATABASES = {'default': {'ENGINE': 'django.db.backends.mysql'}}\n",
            ),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libmysqlclient-dev".to_string())
        );
    }

    #[test]
    fn python_psycopg2_binary_no_sysdep() {
        // psycopg2-binary → no libpq-dev needed
        let fs = MemoryFs::new(&[
            (
                "requirements.txt",
                "django==5.0.0\npsycopg2-binary==2.9.9\n",
            ),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            !disc.services[0]
                .system_deps
                .contains(&"libpq-dev".to_string())
        );
    }

    #[test]
    fn python_psycopg2_source_needs_sysdep() {
        // psycopg2 (source) → libpq-dev needed
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\npsycopg2==2.9.9\n"),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libpq-dev".to_string())
        );
    }

    #[test]
    fn python_maturin_needs_rust() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"maturin>=1.0\"]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = []\n\n[project.scripts]\nstart = \"myapp\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].system_deps.contains(&"rustc".to_string()));
        assert!(disc.services[0].system_deps.contains(&"cargo".to_string()));
    }

    #[test]
    fn python_scikit_build_needs_cmake() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"scikit-build-core\"]\nbuild-backend = \"scikit_build_core.build\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = []\n\n[project.scripts]\nstart = \"myapp\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].system_deps.contains(&"cmake".to_string()));
        assert!(disc.services[0].system_deps.contains(&"gcc".to_string()));
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"python3-dev".to_string())
        );
    }

    #[test]
    fn python_scipy_system_deps() {
        let fs = MemoryFs::new(&[
            (
                "requirements.txt",
                "scipy==1.14.0\nnumpy==2.0.0\nflask==3.0.0\n",
            ),
            ("app.py", "import scipy"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"python3-dev".to_string())
        );
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"gfortran".to_string())
        );
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libopenblas-dev".to_string())
        );
    }

    #[test]
    fn python_cryptography_system_deps() {
        let fs = MemoryFs::new(&[
            ("requirements.txt", "flask==3.0.0\ncryptography==42.0.0\n"),
            ("app.py", "from flask import Flask"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libssl-dev".to_string())
        );
        assert!(
            disc.services[0]
                .system_deps
                .contains(&"libffi-dev".to_string())
        );
    }

    #[test]
    fn python_celery_detection() {
        let fs = MemoryFs::new(&[
            (
                "requirements.txt",
                "django==5.0.0\ncelery==5.4.0\nredis==5.0.0\n",
            ),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.has_celery);
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_no_celery() {
        let fs = MemoryFs::new(&[
            ("requirements.txt", "django==5.0.0\n"),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(!pc.has_celery);
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_whitenoise_detection() {
        let fs = MemoryFs::new(&[
            (
                "requirements.txt",
                "django==5.0.0\nwhitenoise==6.7.0\ngunicorn==22.0.0\n",
            ),
            ("manage.py", "#!/usr/bin/env python"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.has_whitenoise);
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_build_command_with_backend() {
        // pyproject.toml with build-system + pip → "python -m build"
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].build(), Some("python -m build"));
    }

    #[test]
    fn python_build_command_poetry() {
        let fs = MemoryFs::new(&[
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"poetry-core\"]\nbuild-backend = \"poetry.core.masonry.api\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
            ),
            ("poetry.lock", ""),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].build(), Some("poetry build"));
    }

    #[test]
    fn python_build_command_maturin() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"maturin>=1.0\"]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = []\n\n[project.scripts]\nstart = \"myapp\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].build(), Some("maturin build --release"));
    }

    #[test]
    fn python_no_build_command_without_backend() {
        // No build-system → no build command
        let fs = MemoryFs::new(&[
            ("requirements.txt", "flask==3.0.0\n"),
            ("app.py", "from flask import Flask"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].build().is_none());
    }

    #[test]
    fn python_build_backend_setuptools() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"setuptools>=68\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.build_backend.as_deref(), Some("setuptools"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_build_backend_hatchling() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"fastapi\", \"uvicorn\"]\n\n[project.scripts]\nstart = \"uvicorn main:app\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.build_backend.as_deref(), Some("hatchling"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_build_backend_maturin_adds_rustc() {
        // maturin build backend → needs rustc system dep
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"maturin>=1.0\"]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = []\n\n[project.scripts]\nstart = \"myapp\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert!(disc.services[0].system_deps.contains(&"rustc".to_string()));
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.build_backend.as_deref(), Some("maturin"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn python_pip_install_with_build_backend() {
        // pyproject.toml with build-system + pip → "pip install ." (not requirements.txt)
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].install(), Some("pip install ."));
    }

    #[test]
    fn python_pip_install_without_build_backend() {
        // requirements.txt only, no build backend → "pip install -r requirements.txt"
        let fs = MemoryFs::new(&[
            ("requirements.txt", "flask==3.0.0\ngunicorn==22.0.0\n"),
            ("app.py", "from flask import Flask"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(
            disc.services[0].install(),
            Some("pip install -r requirements.txt")
        );
    }

    #[test]
    fn python_build_backend_flit() {
        let fs = MemoryFs::new(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"flit_core>=3.2\"]\nbuild-backend = \"flit_core.buildapi\"\n\n[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndependencies = [\"flask\"]\n\n[project.scripts]\nstart = \"flask run\"\n",
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Python(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(pc.build_backend.as_deref(), Some("flit"));
        } else {
            panic!("expected PythonConfig");
        }
    }

    #[test]
    fn php_redis_extension_from_predis() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.2","laravel/framework":"^11.0","predis/predis":"^2.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.extensions.contains(&"redis".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    #[test]
    fn php_ext_redis_from_require() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.2","laravel/framework":"^11.0","ext-redis":"*","ext-intl":"*"}}"#,
            ),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.extensions.contains(&"redis".to_string()));
            assert!(pc.extensions.contains(&"intl".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    #[test]
    fn php_system_deps() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.2","laravel/framework":"^11.0"}}"#,
            ),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let svc = &disc.services[0];
        for dep in &["git", "zip", "unzip", "ca-certificates"] {
            assert!(
                svc.system_deps.contains(&dep.to_string()),
                "missing system dep: {dep}"
            );
        }
    }

    #[test]
    fn php_doctrine_pdo_extension() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.2","laravel/framework":"^11.0","doctrine/dbal":"^3.0"}}"#,
            ),
            ("artisan", "#!/usr/bin/env php"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.extensions.contains(&"pdo".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    #[test]
    fn php_explicit_pdo_mysql_extension() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.2","slim/slim":"^4.0","ext-pdo_mysql":"*"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            assert!(pc.extensions.contains(&"pdo".to_string()));
            assert!(pc.extensions.contains(&"pdo_mysql".to_string()));
        } else {
            panic!("expected PhpConfig");
        }
    }

    #[test]
    fn php_symfony_framework() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.2","symfony/framework-bundle":"^7.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("symfony"));
        if let Some(LanguageConfig::Php(ref pc)) = disc.services[0].runtimes[0].language_config {
            for ext in &["ctype", "iconv", "intl", "mbstring", "xml", "tokenizer"] {
                assert!(
                    pc.extensions.contains(&ext.to_string()),
                    "symfony missing extension: {ext}"
                );
            }
        } else {
            panic!("expected PhpConfig");
        }
    }

    #[test]
    fn php_slim_framework() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.1","slim/slim":"^4.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("slim"));
        assert_eq!(
            disc.services[0].start(),
            Some("php -S 0.0.0.0:8000 -t public")
        );
    }

    #[test]
    fn php_cakephp_framework() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.1","cakephp/cakephp":"^5.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("cakephp"));
        assert_eq!(
            disc.services[0].start(),
            Some("php -S 0.0.0.0:8000 -t public")
        );
    }

    #[test]
    fn php_codeigniter_framework() {
        let fs = MemoryFs::new(&[(
            "composer.json",
            r#"{"require":{"php":">=8.1","codeigniter4/framework":"^4.0"}}"#,
        )]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        assert_eq!(disc.services[0].framework(), Some("codeigniter"));
        assert_eq!(
            disc.services[0].start(),
            Some("php -S 0.0.0.0:8000 -t public")
        );
    }

    #[test]
    fn php_version_file() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.1","laravel/framework":"^11.0"}}"#,
            ),
            (".php-version", "8.3.0"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        // .php-version should win over composer.json
        assert_eq!(rt.version.as_deref(), Some("8.3.0"));
        assert_eq!(rt.version_source.as_deref(), Some(".php-version"));
    }

    #[test]
    fn php_version_file_strips_v_prefix() {
        let fs = MemoryFs::new(&[
            (
                "composer.json",
                r#"{"require":{"php":">=8.1","laravel/framework":"^11.0"}}"#,
            ),
            (".php-version", "v8.3.1\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("8.3.1"));
    }

    #[test]
    fn elixir_version_file_strips_v_prefix() {
        let fs = MemoryFs::new(&[
            (
                "mix.exs",
                r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
end
"#,
            ),
            (".elixir-version", "v1.18.2\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("1.18.2"));
        assert_eq!(rt.version_source.as_deref(), Some(".elixir-version"));
    }

    #[test]
    fn erlang_version_file_strips_v_prefix() {
        let fs = MemoryFs::new(&[
            (
                "mix.exs",
                r#"
defmodule MyApp.MixProject do
  use Mix.Project
  def project do
    [app: :my_app, elixir: "~> 1.17", deps: deps()]
  end
  defp deps do
    [{:phoenix, "~> 1.7"}]
  end
end
"#,
            ),
            (".erlang-version", "v26.2.1\n"),
        ]);
        let disc =
            crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs)
                .unwrap();
        if let Some(LanguageConfig::Elixir(ref ec)) = disc.services[0].runtimes[0].language_config {
            assert_eq!(ec.erlang_version.as_deref(), Some("26.2.1"));
        } else {
            panic!("expected ElixirConfig");
        }
    }
}
