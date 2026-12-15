use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use serde_json::Value;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, detect_system_deps, dir_string, extract_python_requires, parse_mise_toml,
    parse_runtime_txt, parse_tool_versions, read_text, strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, Language, LanguageConfig, PackageManagerInfo, PythonConfig, RuntimeInfo,
};

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    if !files.pyproject_toml
        && !files.setup_py
        && !files.setup_cfg
        && !files.requirements_txt
        && !files.pipfile
        && !files.python_entry_file
    {
        return None;
    }

    // -- Parse pyproject.toml if present --
    let pyproject: Option<Value> = if files.pyproject_toml {
        read_text(fs, &dir.join("pyproject.toml"))
            .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
            .and_then(|tv| serde_json::to_value(tv).ok())
    } else {
        None
    };

    // -- Runtime version --
    let (version, source) = detect_python_version(dir, files, pyproject.as_ref(), fs);

    let runtime = RuntimeInfo {
        name: "python".into(),
        version,
        source,
    };

    // -- Package manager --
    let pm_name = detect_pm_name(files);

    let package_manager = PackageManagerInfo {
        name: pm_name.into(),
        version: None,
    };

    // -- Collect dependencies --
    let all_deps = collect_dep_names(dir, files, pyproject.as_ref(), fs);
    let dep_refs: Vec<&str> = all_deps.iter().map(|s| s.as_str()).collect();

    // -- Framework --
    let framework_patterns: &[(&str, &str)] = &[
        ("django", "django"),
        ("flask", "flask"),
        ("fastapi", "fastapi"),
        ("starlette", "starlette"),
        ("tornado", "tornado"),
        ("sanic", "sanic"),
        ("streamlit", "streamlit"),
        ("gradio", "gradio"),
        ("python-fasthtml", "fasthtml"),
    ];
    let framework = detect_framework(&dep_refs, framework_patterns).map(String::from);

    // -- Main file detection --
    let main_file = detect_main_file(dir, fs);

    // -- WSGI/ASGI app detection (Django) --
    let (wsgi_app, asgi_app) = if framework.as_deref() == Some("django") {
        detect_django_apps(dir, fs)
    } else {
        (None, None)
    };

    // -- Commands --
    let start = pyproject
        .as_ref()
        .and_then(|p| p.get("project"))
        .and_then(|proj| proj.get("scripts"))
        .and_then(|s| s.get("start"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let start = start.or_else(|| {
        infer_start_command(
            &dep_refs,
            framework.as_deref(),
            main_file.as_deref(),
            wsgi_app.as_deref(),
        )
    });

    // -- Build backend from pyproject.toml --
    let build_backend = pyproject
        .as_ref()
        .and_then(|p| p.get("build-system"))
        .and_then(|bs| bs.get("build-backend"))
        .and_then(|v| v.as_str())
        .map(normalize_build_backend);

    let install = infer_python_install(pm_name, build_backend.as_deref(), files);
    let build = infer_python_build(pm_name, build_backend.as_deref());

    let dev = infer_python_dev_command(&dep_refs, framework.as_deref(), main_file.as_deref());

    let commands = Commands {
        install,
        build,
        start,
        dev,
    };

    // -- System deps --
    let mut system_deps = Vec::new();

    // psycopg2 (source build) needs libpq-dev; psycopg2-binary does not
    let uses_binary_psycopg = dep_refs.contains(&"psycopg2-binary");
    if dep_refs.contains(&"psycopg2") && !uses_binary_psycopg {
        system_deps.push("libpq-dev".to_string());
    }
    // psycopg (v3) with [binary] extra also doesn't need libpq-dev;
    // but if psycopg is present without the binary variant, it may need it
    if dep_refs.contains(&"psycopg") && !uses_binary_psycopg {
        if !system_deps.contains(&"libpq-dev".to_string()) {
            system_deps.push("libpq-dev".to_string());
        }
    }

    // Scan Django settings for database backends
    if framework.as_deref() == Some("django") {
        detect_django_db_deps(dir, fs, &mut system_deps);
    }

    let extra_sys_patterns: &[(&str, &[&str])] = &[
        ("mysqlclient", &["libmysqlclient-dev"]),
        ("pycairo", &["libcairo2-dev"]),
        ("pdf2image", &["poppler-utils"]),
        ("pydub", &["ffmpeg"]),
        (
            "pymovie",
            &[
                "ffmpeg",
                "qt5-qmake",
                "qtbase5-dev",
                "qtbase5-dev-tools",
                "qttools5-dev-tools",
                "libqt5core5a",
                "python3-pyqt5",
            ],
        ),
        ("pillow", &["libjpeg-dev", "zlib1g-dev"]),
        ("lxml", &["libxml2-dev", "libxslt1-dev"]),
        ("cffi", &["libffi-dev"]),
        ("cryptography", &["libssl-dev", "libffi-dev"]),
        ("bcrypt", &["libffi-dev"]),
        ("numpy", &["python3-dev"]),
        ("scipy", &["python3-dev", "gfortran", "libopenblas-dev"]),
        ("pandas", &["python3-dev"]),
        ("grpcio", &["python3-dev"]),
        ("greenlet", &["python3-dev"]),
    ];
    let extra = detect_system_deps(&dep_refs, extra_sys_patterns);
    for dep in extra {
        if !system_deps.contains(&dep) {
            system_deps.push(dep);
        }
    }

    // -- Celery detection --
    let has_celery = dep_refs.contains(&"celery");

    // -- Whitenoise detection --
    let has_whitenoise = dep_refs.contains(&"whitenoise");

    // Build backend → system deps for compilation
    match build_backend.as_deref() {
        Some("maturin") => {
            for dep in &["rustc", "cargo"] {
                if !system_deps.contains(&dep.to_string()) {
                    system_deps.push(dep.to_string());
                }
            }
        }
        Some("scikit-build" | "meson") => {
            for dep in &["cmake", "gcc", "g++", "python3-dev"] {
                if !system_deps.contains(&dep.to_string()) {
                    system_deps.push(dep.to_string());
                }
            }
        }
        _ => {}
    }

    // -- Language config --
    let language_config = LanguageConfig::Python(PythonConfig {
        wsgi_app,
        asgi_app,
        has_manage_py: files.manage_py,
        main_file,
        has_celery,
        has_whitenoise,
        build_backend,
    });

    let deploy = deploy_profile(dir, files, fs);

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Python),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck: None,
        env: Vec::new(),
        system_deps,
    })
}

/// Railpack-parity deploy facts. Detection diverges from the dev signal in
/// load-bearing ways: requirements.txt beats every lockfile, dep usage is a
/// case-insensitive substring scan over every nested manifest, and django
/// postgres/mysql support is sniffed from *.py contents.
fn deploy_profile(
    dir: &Path,
    files: &DirFiles,
    fs: &dyn FileSystem,
) -> crate::magicpack::types::DeployProfile {
    use deploy::python::{Facts, Manager};

    let scan = deploy_scan(dir, fs);
    let uses = |dep: &str| scan.manifest_text.contains(&dep.to_lowercase());

    let manager = if files.requirements_txt {
        Manager::Pip
    } else if files.pyproject_toml && files.uv_lock {
        Manager::Uv
    } else if files.pyproject_toml && files.poetry_lock {
        Manager::Poetry
    } else if files.pyproject_toml && files.pdm_lock {
        Manager::Pdm
    } else if files.pipfile {
        Manager::Pipenv {
            has_lock: files.pipfile_lock,
        }
    } else {
        Manager::None
    };

    let manager_tool = match manager {
        Manager::Uv => Some("uv"),
        Manager::Poetry => Some("poetry"),
        Manager::Pdm => Some("pdm"),
        Manager::Pipenv { .. } => Some("pipenv"),
        Manager::Pip | Manager::None => None,
    };

    let uses_binary_psycopg = uses("psycopg2-binary") || uses("psycopg[binary]");
    let is_django = files.manage_py && uses("django");

    let requested_version =
        deploy::versions::app_mise_version(dir, fs, &["python"], &[".python-version"])
            .or_else(|| pipfile_deploy_version(dir, files, fs))
            .or_else(|| {
                read_text(fs, &dir.join("runtime.txt"))
                    .and_then(|c| deploy::versions::extract_semver(&c))
            });

    deploy::python::profile(&Facts {
        manager,
        main_file: deploy_main_file(dir, fs),
        django_app: scan.wsgi_module.clone(),
        is_django,
        is_fasthtml: uses("python-fasthtml"),
        is_fastapi: uses("fastapi"),
        is_flask: uses("flask"),
        uses_uvicorn: uses("uvicorn"),
        uses_gunicorn: uses("gunicorn"),
        uses_pycairo: uses("pycairo"),
        uses_pdf2image: uses("pdf2image"),
        uses_pydub: uses("pydub"),
        uses_pymovie: uses("pymovie"),
        uses_postgres: !uses_binary_psycopg
            && (uses("psycopg2") || uses("psycopg") || scan.django_postgres),
        uses_mysql: uses("mysqlclient") || scan.django_mysql,
        requested_version,
        manager_version: manager_tool
            .and_then(|t| deploy::versions::app_mise_version(dir, fs, &[t], &[])),
    })
}

/// First of railpack's main-file candidates (the dev signal also accepts
/// wsgi.py/asgi.py — railpack does not).
fn deploy_main_file(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    [
        "main.py",
        "app.py",
        "start.py",
        "bot.py",
        "hello.py",
        "server.py",
    ]
    .iter()
    .find(|f| fs.read_file(&dir.join(f)).is_ok())
    .map(|f| (*f).to_string())
}

/// Pipfile python_full_version / python_version (full beats short).
fn pipfile_deploy_version(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<String> {
    if !files.pipfile {
        return None;
    }
    let content = read_text(fs, &dir.join("Pipfile"))?;
    for key in ["python_full_version", "python_version"] {
        if let Some(v) = content.lines().find_map(|line| {
            let (k, value) = line.split_once('=')?;
            (k.trim() == key).then(|| value.trim().trim_matches(['"', '\'']).to_string())
        }) && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

struct DeployScan {
    /// Lowercased concatenation of every nested requirements.txt /
    /// pyproject.toml / Pipfile.
    manifest_text: String,
    /// First WSGI_APPLICATION module ("mysite.wsgi") found in *.py files.
    wsgi_module: Option<String>,
    django_postgres: bool,
    django_mysql: bool,
}

static WSGI_APPLICATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"WSGI_APPLICATION = ["'](.*).application["']"#).unwrap());

/// One recursive pass collecting manifest text + *.py content facts.
fn deploy_scan(dir: &Path, fs: &dyn FileSystem) -> DeployScan {
    let mut scan = DeployScan {
        manifest_text: String::new(),
        wsgi_module: None,
        django_postgres: false,
        django_mysql: false,
    };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs.read_dir(&current) else {
            continue;
        };
        for entry in entries {
            if entry.is_dir {
                if !matches!(
                    entry.name.as_str(),
                    ".git" | "node_modules" | ".venv" | "venv" | "__pycache__" | "dist" | "build"
                ) {
                    stack.push(current.join(&entry.name));
                }
                continue;
            }
            let is_manifest = matches!(
                entry.name.as_str(),
                "requirements.txt" | "pyproject.toml" | "Pipfile"
            );
            let is_py = entry.name.ends_with(".py");
            if !is_manifest && !is_py {
                continue;
            }
            let Some(content) = read_text(fs, &current.join(&entry.name)) else {
                continue;
            };
            if is_manifest {
                scan.manifest_text.push_str(&content.to_lowercase());
                scan.manifest_text.push('\n');
            }
            if is_py {
                if scan.wsgi_module.is_none()
                    && let Some(caps) = WSGI_APPLICATION_RE.captures(&content)
                {
                    scan.wsgi_module = Some(caps[1].to_string());
                }
                scan.django_postgres |= content.contains("django.db.backends.postgresql");
                scan.django_mysql |= content.contains("django.db.backends.mysql");
            }
        }
    }
    scan
}

/// Detect Python version from version files, in priority order.
fn detect_python_version(
    dir: &Path,
    files: &DirFiles,
    pyproject: Option<&Value>,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .python-version
    if files.python_version {
        if let Some(raw) = read_text(fs, &dir.join(".python-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".python-version".into()));
            }
        }
    }

    // 2. pyproject.toml requires-python
    if let Some(ver_str) = pyproject
        .and_then(|p| p.get("project"))
        .and_then(|proj| proj.get("requires-python"))
        .and_then(|v| v.as_str())
    {
        if let Some(v) = extract_python_requires(ver_str) {
            return (Some(v), Some("pyproject.toml".into()));
        }
    }

    // 2.5. Pipfile [requires] python_version
    if files.pipfile {
        if let Some(content) = read_text(fs, &dir.join("Pipfile")) {
            if let Some(v) = parse_pipfile_python_version(&content) {
                return (Some(v), Some("Pipfile".into()));
            }
        }
    }

    // 3. runtime.txt
    if files.runtime_txt {
        if let Some(raw) = read_text(fs, &dir.join("runtime.txt")) {
            if let Some(v) = parse_runtime_txt(&raw) {
                return (Some(v), Some("runtime.txt".into()));
            }
        }
    }

    // 4. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "python") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 5. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "python") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Determine package manager name from lockfiles.
fn detect_pm_name(files: &DirFiles) -> &'static str {
    if files.poetry_lock {
        return "poetry";
    }
    if files.pipfile_lock {
        return "pipenv";
    }
    if files.uv_lock {
        return "uv";
    }
    if files.pdm_lock {
        return "pdm";
    }
    "pip"
}

/// Collect all dependency names from pyproject.toml and/or requirements.txt.
fn collect_dep_names(
    dir: &Path,
    files: &DirFiles,
    pyproject: Option<&Value>,
    fs: &dyn FileSystem,
) -> Vec<String> {
    let mut names = Vec::new();

    // From pyproject.toml project.dependencies
    if let Some(deps) = pyproject
        .and_then(|p| p.get("project"))
        .and_then(|proj| proj.get("dependencies"))
        .and_then(|v| v.as_array())
    {
        for dep in deps {
            if let Some(s) = dep.as_str() {
                if let Some(name) = parse_dep_name(s) {
                    names.push(name);
                }
            }
        }
    }

    // From requirements.txt
    if files.requirements_txt {
        if let Some(content) = read_text(fs, &dir.join("requirements.txt")) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
                    continue;
                }
                if let Some(name) = parse_dep_name(line) {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
    }

    // From Pipfile [packages]
    if files.pipfile {
        if let Some(content) = read_text(fs, &dir.join("Pipfile")) {
            let mut in_packages = false;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed == "[packages]" {
                    in_packages = true;
                    continue;
                }
                if trimmed.starts_with('[') {
                    in_packages = false;
                    continue;
                }
                if in_packages {
                    if let Some((key, _)) = trimmed.split_once('=') {
                        let name = key.trim().to_lowercase().replace('_', "-");
                        if !name.is_empty() && !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
            }
        }
    }

    names
}

/// Extract the package name from a dependency specifier.
/// Handles "package==1.0", "package>=1.0", "package~=1.0", "package[extra]>=1.0", etc.
fn parse_dep_name(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    // Find the first character that isn't part of the package name.
    // Package names consist of alphanumeric, hyphen, underscore, dot.
    let end = spec
        .find(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '.')
        .unwrap_or(spec.len());
    let name = &spec[..end];
    if name.is_empty() {
        return None;
    }
    // Normalize: PEP 503 says names are case-insensitive and _/./- are equivalent
    Some(name.to_lowercase().replace(['_', '.'], "-"))
}

/// Extract python version from Pipfile [requires] section.
/// Checks python_full_version first (e.g. "3.12.1"), then python_version (e.g. "3.12").
fn parse_pipfile_python_version(content: &str) -> Option<String> {
    let mut in_requires = false;
    let mut full_version = None;
    let mut short_version = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[requires]" {
            in_requires = true;
            continue;
        }
        if trimmed.starts_with('[') {
            in_requires = false;
            continue;
        }
        if in_requires {
            if let Some((key, value)) = trimmed.split_once('=') {
                let key = key.trim();
                let val = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
                if key == "python_full_version" {
                    full_version = Some(val);
                } else if key == "python_version" {
                    short_version = Some(val);
                }
            }
        }
    }

    full_version.or(short_version)
}

/// Detect a common Python entry file in the directory.
fn detect_main_file(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    for name in &[
        "main.py",
        "app.py",
        "start.py",
        "bot.py",
        "hello.py",
        "server.py",
        "wsgi.py",
        "asgi.py",
    ] {
        if fs.read_file(&dir.join(name)).is_ok() {
            return Some(name.to_string());
        }
    }
    None
}

/// Infer a start command from known WSGI/ASGI servers in dependencies.
fn infer_start_command(
    deps: &[&str],
    framework: Option<&str>,
    main_file: Option<&str>,
    wsgi_app: Option<&str>,
) -> Option<String> {
    let has_gunicorn = deps.contains(&"gunicorn");
    let has_uvicorn = deps.contains(&"uvicorn");
    let has_main = main_file.is_some();

    let module = main_file
        .map(|f| f.strip_suffix(".py").unwrap_or(f))
        .unwrap_or("main");

    match framework {
        Some("django") if has_gunicorn => {
            // Use detected WSGI_APPLICATION if available for proper gunicorn binding
            match wsgi_app {
                Some(app) => Some(format!("gunicorn --bind 0.0.0.0:${{PORT:-8000}} {app}")),
                None => Some("gunicorn".into()),
            }
        }
        Some("django") => Some("python manage.py runserver".into()),
        Some("fasthtml") | Some("fastapi") if has_uvicorn && has_main => Some(format!(
            "uvicorn {module}:app --host 0.0.0.0 --port ${{PORT:-8000}}"
        )),
        Some("flask") if has_gunicorn && has_main => Some(format!(
            "gunicorn --bind 0.0.0.0:${{PORT:-8000}} {module}:app"
        )),
        Some("starlette") if has_uvicorn => Some(format!(
            "uvicorn {module}:app --host 0.0.0.0 --port ${{PORT:-8000}}"
        )),
        Some("streamlit") => {
            let file = main_file.unwrap_or("app.py");
            Some(format!("streamlit run {file}"))
        }
        Some("gradio") => {
            let file = main_file.unwrap_or("app.py");
            Some(format!("python {file}"))
        }
        _ if has_gunicorn => Some("gunicorn".into()),
        _ if has_uvicorn => Some("uvicorn".into()),
        _ => main_file.map(|file| format!("python {file}")),
    }
}

/// Detect Django WSGI_APPLICATION and ASGI_APPLICATION from settings files.
/// Scans known locations: `settings.py`, `<name>/settings.py`, `config/settings.py`.
fn detect_django_apps(dir: &Path, fs: &dyn FileSystem) -> (Option<String>, Option<String>) {
    // Common Django settings file locations
    let candidates = [
        dir.join("settings.py"),
        dir.join("config").join("settings.py"),
    ];

    // Also check <subdir>/settings.py for any immediate subdirectory
    let mut all_candidates: Vec<std::path::PathBuf> = candidates.to_vec();
    if let Ok(entries) = fs.read_dir(dir) {
        for entry in &entries {
            if entry.is_dir {
                all_candidates.push(dir.join(&entry.name).join("settings.py"));
            }
        }
    }

    for path in &all_candidates {
        if let Some(content) = read_text(fs, path) {
            let wsgi = extract_django_setting(&content, "WSGI_APPLICATION");
            let asgi = extract_django_setting(&content, "ASGI_APPLICATION");
            if wsgi.is_some() || asgi.is_some() {
                return (wsgi, asgi);
            }
        }
    }

    (None, None)
}

/// Scan Django settings files for database backend declarations and add system deps.
fn detect_django_db_deps(dir: &Path, fs: &dyn FileSystem, system_deps: &mut Vec<String>) {
    let mut all_candidates = vec![
        dir.join("settings.py"),
        dir.join("config").join("settings.py"),
    ];
    if let Ok(entries) = fs.read_dir(dir) {
        for entry in &entries {
            if entry.is_dir {
                all_candidates.push(dir.join(&entry.name).join("settings.py"));
            }
        }
    }

    for path in &all_candidates {
        if let Some(content) = read_text(fs, path) {
            if content.contains("django.db.backends.postgresql") {
                if !system_deps.contains(&"libpq-dev".to_string()) {
                    system_deps.push("libpq-dev".to_string());
                }
            }
            if content.contains("django.db.backends.mysql") {
                if !system_deps.contains(&"libmysqlclient-dev".to_string()) {
                    system_deps.push("libmysqlclient-dev".to_string());
                }
            }
            if content.contains("django.db.backends.sqlite3") {
                if !system_deps.contains(&"libsqlite3-dev".to_string()) {
                    system_deps.push("libsqlite3-dev".to_string());
                }
            }
        }
    }
}

/// Extract a Django string setting like `WSGI_APPLICATION = "myapp.wsgi.application"`.
fn extract_django_setting(content: &str, setting: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(setting) {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let val = rest.trim();
                // Strip quotes: "value" or 'value'
                let val = val
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| val.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')));
                if let Some(v) = val {
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Determine the install command based on package manager and build backend.
///
/// When a build backend exists (pyproject.toml with [build-system]), the project
/// itself is a package that needs to be installed — not just its dependencies.
/// - poetry/pdm/uv already handle this (their `install` installs the project too).
/// - pip needs `pip install .` instead of `pip install -r requirements.txt`.
/// - pipenv needs `pipenv install` (handles pyproject.toml automatically).
fn infer_python_install(pm: &str, build_backend: Option<&str>, files: &DirFiles) -> Option<String> {
    match pm {
        "poetry" => Some("poetry install".into()),
        "uv" => Some("uv sync".into()),
        "pdm" => Some("pdm install".into()),
        "pipenv" => Some("pipenv install".into()),
        "pip" => {
            if build_backend.is_some() {
                // Project has a build backend — install the package (which also installs deps)
                Some("pip install .".into())
            } else if files.requirements_txt {
                Some("pip install -r requirements.txt".into())
            } else if files.setup_py || files.setup_cfg {
                Some("pip install .".into())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Determine the build command based on package manager and build backend.
///
/// Projects with a build backend produce a distributable artifact (wheel/sdist).
/// - maturin: compiles Rust extensions → `maturin build`
/// - poetry: `poetry build`
/// - pdm: `pdm build`
/// - pip with any build backend: `python -m build` (PEP 517 standard)
fn infer_python_build(pm: &str, build_backend: Option<&str>) -> Option<String> {
    let backend = build_backend?;

    match backend {
        "maturin" => Some("maturin build --release".into()),
        _ => match pm {
            "poetry" => Some("poetry build".into()),
            "pdm" => Some("pdm build".into()),
            _ => Some("python -m build".into()),
        },
    }
}

/// Normalize a PEP 517 build-backend string to a short name.
/// e.g. "setuptools.build_meta" → "setuptools", "hatchling.build" → "hatchling"
fn normalize_build_backend(backend: &str) -> String {
    // The build-backend is a dotted module path; the first component is the package name
    let name = backend.split('.').next().unwrap_or(backend);
    match name {
        "setuptools" => "setuptools",
        "hatchling" => "hatchling",
        "flit_core" | "flit" => "flit",
        "pdm" => "pdm",
        "maturin" => "maturin",
        "poetry" => "poetry",
        "scikit_build_core" | "scikit-build-core" => "scikit-build",
        "mesonpy" | "meson" => "meson",
        other => other,
    }
    .to_string()
}

/// Infer a dev command with reload/debug flags.
fn infer_python_dev_command(
    deps: &[&str],
    framework: Option<&str>,
    main_file: Option<&str>,
) -> Option<String> {
    let has_uvicorn = deps.contains(&"uvicorn");

    match framework {
        Some("django") => Some("python manage.py runserver".into()),
        Some("fastapi") | Some("fasthtml") | Some("starlette") if has_uvicorn => {
            let module = main_file
                .map(|f| f.strip_suffix(".py").unwrap_or(f))
                .unwrap_or("main");
            Some(format!(
                "uvicorn {module}:app --reload --host 0.0.0.0 --port ${{PORT:-8000}}"
            ))
        }
        Some("flask") => Some("flask run --debug".into()),
        Some("streamlit") => {
            let file = main_file.unwrap_or("app.py");
            Some(format!("streamlit run {file}"))
        }
        Some("gradio") => {
            let file = main_file.unwrap_or("app.py");
            Some(format!("python {file}"))
        }
        _ => main_file.map(|file| {
            if has_uvicorn {
                let module = file.strip_suffix(".py").unwrap_or(file);
                format!("uvicorn {module}:app --reload --host 0.0.0.0 --port ${{PORT:-8000}}")
            } else {
                format!("python {file}")
            }
        }),
    }
}
