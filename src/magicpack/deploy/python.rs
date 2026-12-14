//! Python deploy profile (railpack python provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

/// Package manager, in railpack's detection precedence (requirements.txt
/// first — unlike the dev signal's lockfile-driven order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Pip,
    Uv,
    Poetry,
    Pdm,
    Pipenv { has_lock: bool },
    None,
}

pub struct Facts {
    pub manager: Manager,
    /// First of main.py, app.py, start.py, bot.py, hello.py, server.py.
    pub main_file: Option<String>,
    /// manage.py + django dep; carries the WSGI module ("mysite.wsgi").
    pub django_app: Option<String>,
    pub is_django: bool,
    pub is_fasthtml: bool,
    pub is_fastapi: bool,
    pub is_flask: bool,
    pub uses_uvicorn: bool,
    pub uses_gunicorn: bool,
    /// dep → apt mapping inputs (nested manifests, case-insensitive).
    pub uses_pycairo: bool,
    pub uses_pdf2image: bool,
    pub uses_pydub: bool,
    pub uses_pymovie: bool,
    pub uses_postgres: bool,
    pub uses_mysql: bool,
    /// Requested python version (default < runtime.txt < Pipfile <
    /// app mise config incl. .python-version).
    pub requested_version: Option<String>,
    /// Manager tool version when the app's mise config pins it.
    pub manager_version: Option<String>,
}

pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    tools.insert(
        "python".to_string(),
        facts
            .requested_version
            .clone()
            .unwrap_or_else(|| versions::PYTHON.to_string()),
    );
    let manager_version = || {
        facts
            .manager_version
            .clone()
            .unwrap_or_else(|| "latest".to_string())
    };

    let mut install = Vec::new();
    let mut build = Vec::new();
    let mut paths = Vec::new();
    let mut vm_env: BTreeMap<String, String> = BTreeMap::new();
    let mut env = |k: &str, v: &str| {
        vm_env.insert(k.to_string(), v.to_string());
    };
    match facts.manager {
        Manager::Pip => {
            install.push("python -m venv /app/.venv".to_string());
            install.push("pip install -r requirements.txt".to_string());
            paths.push("/app/.venv/bin".to_string());
            env("VIRTUAL_ENV", "/app/.venv");
        }
        Manager::Uv => {
            tools.insert("uv".to_string(), manager_version());
            install.push("uv sync --locked --no-dev --no-install-project".to_string());
            // The project itself installs during build — it needs the source.
            build.push("uv sync --locked --no-dev --no-editable".to_string());
            paths.extend(["/root/.local/bin".to_string(), "/app/.venv/bin".to_string()]);
            env("VIRTUAL_ENV", "/app/.venv");
            env("UV_COMPILE_BYTECODE", "1");
            env("UV_LINK_MODE", "copy");
            env("UV_PYTHON_DOWNLOADS", "never");
            // uv enumerates interpreters and prefers the newest satisfying
            // requires-python — on a base image with a system python3 that
            // beats the mise-pinned one. Resolve through PATH (mise shims).
            env("UV_PYTHON", "python");
        }
        Manager::Poetry => {
            tools.insert("poetry".to_string(), manager_version());
            install.push(
                "poetry install --no-interaction --no-ansi --only main --no-root".to_string(),
            );
            paths.extend(["/root/.local/bin".to_string(), "/app/.venv/bin".to_string()]);
            env("VIRTUAL_ENV", "/app/.venv");
            env("POETRY_VIRTUALENVS_PATH", "/app/.venv");
            env("POETRY_VIRTUALENVS_IN_PROJECT", "true");
        }
        Manager::Pdm => {
            tools.insert("pdm".to_string(), manager_version());
            install.push("pdm install --check --prod --no-editable".to_string());
            paths.extend(["/root/.local/bin".to_string(), "/app/.venv/bin".to_string()]);
            env("PDM_CHECK_UPDATE", "false");
        }
        Manager::Pipenv { has_lock } => {
            tools.insert("pipenv".to_string(), manager_version());
            install.push(if has_lock {
                "pipenv install --deploy --ignore-pipfile".to_string()
            } else {
                "pipenv install --skip-lock".to_string()
            });
            paths.extend(["/root/.local/bin".to_string(), "/app/.venv/bin".to_string()]);
            env("PIPENV_CHECK_UPDATE", "false");
            env("PIPENV_VENV_IN_PROJECT", "1");
            env("PIPENV_IGNORE_VIRTUALENVS", "1");
        }
        Manager::None => {}
    }

    // Later checks overwrite earlier ones (railpack applies them in this
    // order): django < fasthtml < fastapi < flask < bare main file.
    let mut start = None;
    if facts.is_django
        && let Some(app) = &facts.django_app
    {
        start = Some(format!(
            "python manage.py migrate && gunicorn --bind 0.0.0.0:${{PORT:-8000}} {app}:application"
        ));
    }
    let has_main = facts.main_file.is_some();
    if facts.is_fasthtml && has_main && facts.uses_uvicorn {
        start = Some("uvicorn main:app --host 0.0.0.0 --port ${PORT:-8000}".to_string());
    }
    if facts.is_fastapi && has_main && facts.uses_uvicorn {
        start = Some("uvicorn main:app --host 0.0.0.0 --port ${PORT:-8000}".to_string());
    }
    if facts.is_flask && has_main && facts.uses_gunicorn {
        start = Some("gunicorn --bind 0.0.0.0:${PORT:-8000} main:app".to_string());
    }
    if start.is_none()
        && let Some(main) = &facts.main_file
    {
        start = Some(format!("python {main}"));
    }

    let mut apt = Vec::new();
    if facts.uses_pycairo {
        apt.extend(["libcairo2-dev".to_string(), "libcairo2".to_string()]);
    }
    if facts.uses_pdf2image {
        apt.push("poppler-utils".to_string());
    }
    if facts.uses_pydub {
        apt.push("ffmpeg".to_string());
    }
    if facts.uses_pymovie {
        apt.extend(
            [
                "ffmpeg",
                "qt5-qmake",
                "qtbase5-dev",
                "qtbase5-dev-tools",
                "qttools5-dev-tools",
                "libqt5core5a",
                "python3-pyqt5",
            ]
            .map(String::from),
        );
    }
    if facts.uses_postgres {
        apt.extend(["libpq-dev".to_string(), "libpq5".to_string()]);
    }
    if facts.uses_mysql {
        apt.extend([
            "default-libmysqlclient-dev".to_string(),
            "default-mysql-client".to_string(),
        ]);
    }
    apt.sort();
    apt.dedup();

    DeployProfile {
        spa: false,
        paths,
        vm_env,
        install,
        build,
        start,
        tools,
        corepack: false,
        apt_packages: apt,
        variables: BTreeMap::from(
            [
                ("PYTHONFAULTHANDLER", "1"),
                ("PYTHONUNBUFFERED", "1"),
                ("PYTHONHASHSEED", "random"),
                ("PYTHONDONTWRITEBYTECODE", "1"),
                ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
                ("PIP_DEFAULT_TIMEOUT", "100"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Facts {
        Facts {
            manager: Manager::None,
            main_file: Some("main.py".into()),
            django_app: None,
            is_django: false,
            is_fasthtml: false,
            is_fastapi: false,
            is_flask: false,
            uses_uvicorn: false,
            uses_gunicorn: false,
            uses_pycairo: false,
            uses_pdf2image: false,
            uses_pydub: false,
            uses_pymovie: false,
            uses_postgres: false,
            uses_mysql: false,
            requested_version: None,
            manager_version: None,
        }
    }

    #[test]
    fn uv_two_phase_sync() {
        let p = profile(&Facts {
            manager: Manager::Uv,
            ..base()
        });
        assert_eq!(
            p.install,
            vec!["uv sync --locked --no-dev --no-install-project"]
        );
        assert_eq!(p.build, vec!["uv sync --locked --no-dev --no-editable"]);
        assert_eq!(p.tools["uv"], "latest");
        assert_eq!(p.start.as_deref(), Some("python main.py"));
    }

    #[test]
    fn django_with_postgres() {
        let p = profile(&Facts {
            manager: Manager::Uv,
            is_django: true,
            django_app: Some("mysite.wsgi".into()),
            uses_postgres: true,
            ..base()
        });
        assert_eq!(
            p.start.as_deref(),
            Some(
                "python manage.py migrate && gunicorn --bind 0.0.0.0:${PORT:-8000} mysite.wsgi:application"
            )
        );
        assert_eq!(p.apt_packages, vec!["libpq-dev", "libpq5"]);
    }

    #[test]
    fn flask_uses_gunicorn() {
        let p = profile(&Facts {
            manager: Manager::Pip,
            is_flask: true,
            uses_gunicorn: true,
            ..base()
        });
        assert_eq!(
            p.install,
            vec![
                "python -m venv /app/.venv",
                "pip install -r requirements.txt"
            ]
        );
        assert_eq!(
            p.start.as_deref(),
            Some("gunicorn --bind 0.0.0.0:${PORT:-8000} main:app")
        );
    }
}
