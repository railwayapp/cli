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
use crate::magicpack::types::{DirContext, Healthcheck};

const MAX_FILES_PER_DIR: usize = 30;

// -- Language groups --

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LangGroup {
    Go,
    JsTs,
    Python,
    Php,
}

fn ext_to_lang_group(ext: &str) -> Option<LangGroup> {
    match ext {
        "go" => Some(LangGroup::Go),
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" => Some(LangGroup::JsTs),
        "py" => Some(LangGroup::Python),
        "php" => Some(LangGroup::Php),
        _ => None,
    }
}

// -- Library import pre-filters (Aho-Corasick, one per language) --
// These are broad: false positives just cost one extra regex pass.

static HC_IMPORT_AC_GO: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "hellofresh/health-go",
        "heptiolabs/healthcheck",
        "alexliesenfeld/health",
        "dimiro1/health",
        "etherlabsio/healthcheck",
        "InVisionApp/go-health",
        "GlobalWebIndex/healthcheck",
        "gofiber/fiber/v2/middleware/healthcheck",
        "gofiber/fiber/v3/middleware/healthcheck",
    ])
    .unwrap()
});

static HC_IMPORT_AC_JS_TS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "@nestjs/terminus",
        "@godaddy/terminus",
        "express-healthcheck",
        "healthcheck-middleware",
        "fastify-healthcheck",
        "lightship",
    ])
    .unwrap()
});

static HC_IMPORT_AC_PYTHON: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "health_check.urls",
        "from healthcheck import",
        "from fastapi_healthchecks",
        "from fastapi_health import",
    ])
    .unwrap()
});

static HC_IMPORT_AC_PHP: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new(["PragmaRX\\Health", "Liip\\Monitor", "spatie/laravel-health"]).unwrap()
});

fn import_prefilter_for(lang: LangGroup) -> &'static AhoCorasick {
    match lang {
        LangGroup::Go => &HC_IMPORT_AC_GO,
        LangGroup::JsTs => &HC_IMPORT_AC_JS_TS,
        LangGroup::Python => &HC_IMPORT_AC_PYTHON,
        LangGroup::Php => &HC_IMPORT_AC_PHP,
    }
}

// -- Health path pre-filter (shared across all languages) --

static HC_PATH_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "/health", // covers /health, /healthz, /healthcheck, /health_check
        "/ready",  // covers /ready, /readyz, /readiness
        "/live",   // covers /live, /livez, /liveness
        "/ping",
        "/status",
        "/readiness",
        "/liveness",
        // Django URL conf uses no leading slash — handled by HC_DJANGO_PATH_RE separately
        "health_check.urls",
    ])
    .unwrap()
});

// -- Import regexes (per language, tighter than the pre-filter) --

static HC_GO_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#""github\.com/(?:"#,
        r#"hellofresh/health-go|"#,
        r#"heptiolabs/healthcheck|"#,
        r#"alexliesenfeld/health|"#,
        r#"dimiro1/health|"#,
        r#"etherlabsio/healthcheck|"#,
        r#"InVisionApp/go-health|"#,
        r#"GlobalWebIndex/healthcheck"#,
        r#")[^"]*""#,
        r#"|"github\.com/gofiber/fiber/v[23]/middleware/healthcheck""#,
    ))
    .unwrap()
});

static HC_JS_TS_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"['"](?:"#,
        r#"@nestjs/terminus|"#,
        r#"@godaddy/terminus|"#,
        r#"express-healthcheck|"#,
        r#"healthcheck-middleware|"#,
        r#"fastify-healthcheck|"#,
        r#"lightship"#,
        r#")['"]"#,
    ))
    .unwrap()
});

static HC_PYTHON_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"health_check\.urls"#,
        r#"|from[ \t\n\r]+healthcheck[ \t\n\r]+import"#,
        r#"|from[ \t\n\r]+fastapi_healthchecks[ \t\n\r]+import"#,
        r#"|from[ \t\n\r]+fastapi_health[ \t\n\r]+import"#,
    ))
    .unwrap()
});

static HC_PHP_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"use[ \t\n\r]+(?:PragmaRX\\Health|Liip\\Monitor)"#,
        r#"|spatie/laravel-health"#,
    ))
    .unwrap()
});

fn import_regex_for(lang: LangGroup) -> &'static Regex {
    match lang {
        LangGroup::Go => &HC_GO_IMPORT_RE,
        LangGroup::JsTs => &HC_JS_TS_IMPORT_RE,
        LangGroup::Python => &HC_PYTHON_IMPORT_RE,
        LangGroup::Php => &HC_PHP_IMPORT_RE,
    }
}

// -- Path extraction regexes --

// Shared regex: requires a leading "/" so bare words don't match.
// Exclude "." to avoid matching module paths like "health_check.urls".
static HC_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"["'](/(?:health[^"'. \t\n\r]*|ready[^"'. \t\n\r]*|live[^"'. \t\n\r]*|ping|status|readiness|liveness))["']"#,
    )
    .unwrap()
});

// Django-specific: path("prefix/", include("health_check.urls"))
// Django URL conf never uses leading slashes, so we capture the prefix and prepend one.
static HC_DJANGO_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"path\([ \t\n\r]*["']([^"']+)["'][ \t\n\r]*,[ \t\n\r]*include\([ \t\n\r]*["']health_check\.urls["']"#).unwrap()
});

// -- is_test_file / is_test_dir (same logic as LibraryCallsSignal) --

fn is_test_file(name: &str) -> bool {
    let stem = match name.rfind('.') {
        Some(i) => &name[..i],
        None => return false,
    };
    stem.ends_with(".test")
        || stem.ends_with(".spec")
        || stem.ends_with("_test")
        || stem.ends_with("_spec")
        || stem.starts_with("test_")
        || stem.ends_with("Test")
        || stem.ends_with("Tests")
}

fn is_test_dir(dir: &Path) -> bool {
    matches!(
        dir.file_name().and_then(|n| n.to_str()),
        Some(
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
        )
    )
}

// -- Signal --

pub struct HealthCheckSignal {
    dirs: HashMap<PathBuf, Vec<(PathBuf, LangGroup)>>,
}

impl HealthCheckSignal {
    pub fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }
}

impl Signal for HealthCheckSignal {
    fn name(&self) -> &'static str {
        "health_check"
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

        let all_files: Vec<(PathBuf, PathBuf, LangGroup)> = dirs
            .into_iter()
            .flat_map(|(dir, files)| {
                files
                    .into_iter()
                    .map(move |(path, lang)| (dir.clone(), path, lang))
            })
            .collect();

        // Per-file: read, pre-filter (must pass both import and path filters), extract
        let file_results: Vec<(PathBuf, Healthcheck)> = all_files
            .into_par_iter()
            .filter_map(|(dir, path, lang)| {
                let bytes = match fs.read_file(&path) {
                    Ok(b) => b,
                    Err(_) => return None,
                };

                // Must contain a health library import substring
                if !import_prefilter_for(lang).is_match(&bytes) {
                    return None;
                }
                // Must contain a health path substring
                if !HC_PATH_AC.is_match(&bytes) {
                    return None;
                }
                // Confirm import via tighter regex
                if !import_regex_for(lang).is_match(&bytes) {
                    return None;
                }
                // Extract the health path.
                // Python/Django: use the dedicated path() call extractor and prepend "/".
                // All other languages: use the shared regex which requires a leading "/".
                let health_path = if lang == LangGroup::Python {
                    if let Some(caps) = HC_DJANGO_PATH_RE.captures(&bytes) {
                        let raw = std::str::from_utf8(caps.get(1)?.as_bytes()).ok()?;
                        format!("/{raw}")
                    } else {
                        let caps = HC_PATH_RE.captures(&bytes)?;
                        std::str::from_utf8(caps.get(1)?.as_bytes())
                            .ok()?
                            .to_string()
                    }
                } else {
                    let caps = HC_PATH_RE.captures(&bytes)?;
                    std::str::from_utf8(caps.get(1)?.as_bytes())
                        .ok()?
                        .to_string()
                };

                Some((dir, Healthcheck::Path(health_path)))
            })
            .collect();

        // Group by dir; first file wins per directory
        let mut by_dir: HashMap<PathBuf, Healthcheck> = HashMap::new();
        for (dir, hc) in file_results {
            by_dir.entry(dir).or_insert(hc);
        }

        let context: Vec<DirContext> = by_dir
            .into_iter()
            .map(|(dir, healthcheck)| {
                let dir_str = dir.to_string_lossy();
                let dir_normalized = if dir_str == "." || dir_str.is_empty() {
                    ".".to_string()
                } else {
                    dir_str.into_owned()
                };
                DirContext {
                    dir: dir_normalized,
                    healthcheck: Some(healthcheck),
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
    use std::path::PathBuf;

    use super::*;
    use crate::magicpack::fs::{DirEntry, MemoryFs};

    fn run_signal(files: &[(&str, &[u8])]) -> Vec<DirContext> {
        let fs = MemoryFs::from_bytes(files);
        let mut signal = HealthCheckSignal::new();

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

        signal.generate(&fs).unwrap().context
    }

    fn healthcheck_for(contexts: &[DirContext]) -> Option<&Healthcheck> {
        contexts.iter().find_map(|c| c.healthcheck.as_ref())
    }

    // -- Go --

    #[test]
    fn go_health_go_with_path() {
        let contexts = run_signal(&[(
            "main.go",
            br#"
import (
    health "github.com/hellofresh/health-go/v5"
)

func main() {
    h, _ := health.New()
    http.Handle("/health", h.Handler())
}
"#,
        )]);
        assert_eq!(
            healthcheck_for(&contexts),
            Some(&Healthcheck::Path("/health".into()))
        );
    }

    #[test]
    fn go_heptiolabs_with_healthz() {
        let contexts = run_signal(&[(
            "main.go",
            br#"
import "github.com/heptiolabs/healthcheck"

func main() {
    health := healthcheck.NewHandler()
    http.Handle("/healthz", health)
}
"#,
        )]);
        assert_eq!(
            healthcheck_for(&contexts),
            Some(&Healthcheck::Path("/healthz".into()))
        );
    }

    #[test]
    fn go_import_without_health_path() {
        // Has the import but no health path string — no emission
        let contexts = run_signal(&[(
            "main.go",
            br#"
import "github.com/hellofresh/health-go/v5"

func main() {
    http.ListenAndServe(":8080", nil)
}
"#,
        )]);
        assert!(healthcheck_for(&contexts).is_none());
    }

    #[test]
    fn go_health_path_without_import() {
        // Has a /health string but no health library import — no emission
        let contexts = run_signal(&[(
            "main.go",
            br#"
import "net/http"

func main() {
    http.HandleFunc("/health", func(w http.ResponseWriter, r *http.Request) {
        w.WriteHeader(200)
    })
}
"#,
        )]);
        assert!(healthcheck_for(&contexts).is_none());
    }

    #[test]
    fn go_test_file_skipped() {
        let contexts = run_signal(&[(
            "main_test.go",
            br#"
import "github.com/hellofresh/health-go/v5"
http.Handle("/health", h.Handler())
"#,
        )]);
        assert!(healthcheck_for(&contexts).is_none());
    }

    // -- Node / TypeScript --

    #[test]
    fn node_nestjs_terminus_with_path() {
        let contexts = run_signal(&[(
            "health.controller.ts",
            br#"
import { TerminusModule } from '@nestjs/terminus';

@Controller('health')
export class HealthController {
  constructor(private health: HealthCheckService) {}

  @Get('/health')
  check() { return this.health.check([]); }
}
"#,
        )]);
        assert_eq!(
            healthcheck_for(&contexts),
            Some(&Healthcheck::Path("/health".into()))
        );
    }

    #[test]
    fn node_godaddy_terminus_with_path() {
        let contexts = run_signal(&[(
            "server.js",
            br#"
const { createTerminus } = require('@godaddy/terminus');

createTerminus(server, {
  healthChecks: {
    '/healthcheck': onHealthCheck,
  },
});
"#,
        )]);
        assert_eq!(
            healthcheck_for(&contexts),
            Some(&Healthcheck::Path("/healthcheck".into()))
        );
    }

    #[test]
    fn node_terminus_without_path() {
        let contexts = run_signal(&[(
            "server.js",
            br#"
const { createTerminus } = require('@godaddy/terminus');
createTerminus(server, { signal: 'SIGTERM' });
"#,
        )]);
        assert!(healthcheck_for(&contexts).is_none());
    }

    // -- Python --

    #[test]
    fn python_django_health_check_urls() {
        let contexts = run_signal(&[(
            "urls.py",
            br#"
from django.urls import path, include

urlpatterns = [
    path("health/", include("health_check.urls")),
]
"#,
        )]);
        assert_eq!(
            healthcheck_for(&contexts),
            Some(&Healthcheck::Path("/health/".into()))
        );
    }

    #[test]
    fn python_import_without_path() {
        let contexts = run_signal(&[(
            "urls.py",
            br#"
from django.urls import path, include
from health_check.urls import urlpatterns as health_urls
"#,
        )]);
        // No health path string present — no emission
        assert!(healthcheck_for(&contexts).is_none());
    }
}
