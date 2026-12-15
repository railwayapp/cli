use std::path::{Path, PathBuf};

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{DirEntry, FileSystem};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::*;

// -- Framework lookup table --

struct FrameworkInfo {
    id: &'static str,
    build: Option<&'static str>,
    start: Option<&'static str>,
    dev: Option<&'static str>,
}

/// Perfect-hash map: config filename → framework info.
/// O(1) lookup for ~55 filenames.
static FRAMEWORKS: phf::Map<&'static str, FrameworkInfo> = phf::phf_map! {
    // -- JS/TS meta-frameworks --
    "next.config.js" => FrameworkInfo { id: "nextjs", build: Some("next build"), start: Some("next start"), dev: Some("next dev") },
    "next.config.mjs" => FrameworkInfo { id: "nextjs", build: Some("next build"), start: Some("next start"), dev: Some("next dev") },
    "next.config.ts" => FrameworkInfo { id: "nextjs", build: Some("next build"), start: Some("next start"), dev: Some("next dev") },
    "nuxt.config.ts" => FrameworkInfo { id: "nuxt", build: Some("nuxt build"), start: Some("node .output/server/index.mjs"), dev: Some("nuxt dev") },
    "nuxt.config.js" => FrameworkInfo { id: "nuxt", build: Some("nuxt build"), start: Some("node .output/server/index.mjs"), dev: Some("nuxt dev") },
    "nuxt.config.mjs" => FrameworkInfo { id: "nuxt", build: Some("nuxt build"), start: Some("node .output/server/index.mjs"), dev: Some("nuxt dev") },
    "svelte.config.js" => FrameworkInfo { id: "sveltekit", build: Some("vite build"), start: Some("node build"), dev: Some("vite dev") },
    "astro.config.mjs" => FrameworkInfo { id: "astro", build: Some("astro build"), start: Some("node dist/server/entry.mjs"), dev: Some("astro dev") },
    "astro.config.ts" => FrameworkInfo { id: "astro", build: Some("astro build"), start: Some("node dist/server/entry.mjs"), dev: Some("astro dev") },
    "astro.config.js" => FrameworkInfo { id: "astro", build: Some("astro build"), start: Some("node dist/server/entry.mjs"), dev: Some("astro dev") },
    "gatsby-config.js" => FrameworkInfo { id: "gatsby", build: Some("gatsby build"), start: Some("gatsby serve"), dev: Some("gatsby develop") },
    "gatsby-config.ts" => FrameworkInfo { id: "gatsby", build: Some("gatsby build"), start: Some("gatsby serve"), dev: Some("gatsby develop") },
    "remix.config.js" => FrameworkInfo { id: "remix", build: Some("remix vite:build"), start: Some("remix-serve build/server/index.js"), dev: Some("remix vite:dev") },
    "remix.config.ts" => FrameworkInfo { id: "remix", build: Some("remix vite:build"), start: Some("remix-serve build/server/index.js"), dev: Some("remix vite:dev") },
    "solidstart.config.ts" => FrameworkInfo { id: "solid-start", build: Some("vinxi build"), start: Some("vinxi start"), dev: Some("vinxi dev") },
    "solidstart.config.js" => FrameworkInfo { id: "solid-start", build: Some("vinxi build"), start: Some("vinxi start"), dev: Some("vinxi dev") },
    "redwood.toml" => FrameworkInfo { id: "redwoodjs", build: Some("rw build"), start: Some("rw serve"), dev: Some("rw dev") },
    "blitz.config.ts" => FrameworkInfo { id: "blitzjs", build: Some("blitz build"), start: Some("blitz start"), dev: Some("blitz dev") },
    "blitz.config.js" => FrameworkInfo { id: "blitzjs", build: Some("blitz build"), start: Some("blitz start"), dev: Some("blitz dev") },

    // -- JS/TS tooling/backend --
    "angular.json" => FrameworkInfo { id: "angular", build: Some("ng build"), start: Some("ng serve"), dev: Some("ng serve") },
    "vite.config.js" => FrameworkInfo { id: "vite", build: Some("vite build"), start: Some("vite preview"), dev: Some("vite") },
    "vite.config.ts" => FrameworkInfo { id: "vite", build: Some("vite build"), start: Some("vite preview"), dev: Some("vite") },
    "vite.config.mjs" => FrameworkInfo { id: "vite", build: Some("vite build"), start: Some("vite preview"), dev: Some("vite") },
    "nest-cli.json" => FrameworkInfo { id: "nestjs", build: Some("nest build"), start: Some("node dist/main"), dev: Some("nest start --watch") },
    "quasar.config.js" => FrameworkInfo { id: "quasar", build: Some("quasar build"), start: Some("quasar serve"), dev: Some("quasar dev") },
    "ionic.config.json" => FrameworkInfo { id: "ionic", build: Some("ionic build"), start: Some("ionic serve"), dev: Some("ionic serve") },
    "stencil.config.ts" => FrameworkInfo { id: "stencil", build: Some("stencil build"), start: Some("stencil build --serve"), dev: Some("stencil build --dev --watch --serve") },
    "stencil.config.js" => FrameworkInfo { id: "stencil", build: Some("stencil build"), start: Some("stencil build --serve"), dev: Some("stencil build --dev --watch --serve") },

    // -- Static site generators --
    "hugo.toml" => FrameworkInfo { id: "hugo", build: Some("hugo"), start: Some("hugo server"), dev: Some("hugo server -D") },
    "hugo.yaml" => FrameworkInfo { id: "hugo", build: Some("hugo"), start: Some("hugo server"), dev: Some("hugo server -D") },
    "hugo.json" => FrameworkInfo { id: "hugo", build: Some("hugo"), start: Some("hugo server"), dev: Some("hugo server -D") },
    ".eleventy.js" => FrameworkInfo { id: "eleventy", build: Some("eleventy"), start: Some("eleventy --serve"), dev: Some("eleventy --serve") },
    "eleventy.config.js" => FrameworkInfo { id: "eleventy", build: Some("eleventy"), start: Some("eleventy --serve"), dev: Some("eleventy --serve") },
    "eleventy.config.mjs" => FrameworkInfo { id: "eleventy", build: Some("eleventy"), start: Some("eleventy --serve"), dev: Some("eleventy --serve") },
    "eleventy.config.cjs" => FrameworkInfo { id: "eleventy", build: Some("eleventy"), start: Some("eleventy --serve"), dev: Some("eleventy --serve") },
    "docusaurus.config.js" => FrameworkInfo { id: "docusaurus", build: Some("docusaurus build"), start: Some("docusaurus serve"), dev: Some("docusaurus start") },
    "docusaurus.config.ts" => FrameworkInfo { id: "docusaurus", build: Some("docusaurus build"), start: Some("docusaurus serve"), dev: Some("docusaurus start") },
    "gridsome.config.js" => FrameworkInfo { id: "gridsome", build: Some("gridsome build"), start: Some("gridsome serve"), dev: Some("gridsome develop") },
    "mkdocs.yml" => FrameworkInfo { id: "mkdocs", build: Some("mkdocs build"), start: Some("mkdocs serve"), dev: Some("mkdocs serve") },

    // -- CMS/Content --
    "sanity.config.ts" => FrameworkInfo { id: "sanity", build: Some("sanity build"), start: Some("sanity start"), dev: Some("sanity dev") },
    "sanity.config.js" => FrameworkInfo { id: "sanity", build: Some("sanity build"), start: Some("sanity start"), dev: Some("sanity dev") },
    "sanity.json" => FrameworkInfo { id: "sanity", build: Some("sanity build"), start: Some("sanity start"), dev: Some("sanity dev") },
    "payload.config.ts" => FrameworkInfo { id: "payload", build: Some("payload build"), start: Some("payload serve"), dev: Some("payload dev") },
    "payload.config.js" => FrameworkInfo { id: "payload", build: Some("payload build"), start: Some("payload serve"), dev: Some("payload dev") },
    "keystone.ts" => FrameworkInfo { id: "keystone", build: Some("keystone build"), start: Some("keystone start"), dev: Some("keystone dev") },
    "keystone.js" => FrameworkInfo { id: "keystone", build: Some("keystone build"), start: Some("keystone start"), dev: Some("keystone dev") },

    // -- Python --
    "manage.py" => FrameworkInfo { id: "django", build: Some("python manage.py collectstatic --noinput"), start: Some("gunicorn config.wsgi"), dev: Some("python manage.py runserver") },
    "pelicanconf.py" => FrameworkInfo { id: "pelican", build: Some("pelican content"), start: Some("pelican --listen"), dev: Some("pelican --listen --autoreload") },

    // -- Ruby --
    // Rails: config/environment.rb — handled specially in observe
    "environment.rb" => FrameworkInfo { id: "rails", build: Some("rails assets:precompile"), start: Some("rails server"), dev: Some("rails server") },

    // -- PHP --
    "artisan" => FrameworkInfo { id: "laravel", build: None, start: Some("php artisan serve"), dev: Some("php artisan serve") },
    "symfony.lock" => FrameworkInfo { id: "symfony", build: None, start: Some("symfony serve"), dev: Some("symfony serve") },
};

// -- Signal --

pub struct FrameworkSignal {
    /// (context_dir, framework_info) — context_dir is the dir to emit context for.
    /// For most frameworks, context_dir == the dir where the file was found.
    /// For Rails (config/environment.rb), context_dir == parent of config/.
    found: Vec<(PathBuf, &'static FrameworkInfo)>,
}

impl FrameworkSignal {
    pub fn new() -> Self {
        Self { found: Vec::new() }
    }
}

impl Signal for FrameworkSignal {
    fn name(&self) -> &'static str {
        "framework"
    }

    fn observe(&mut self, dir: &Path, entry: &DirEntry) {
        if entry.is_dir {
            return;
        }

        if let Some(fw) = FRAMEWORKS.get(entry.name.as_str()) {
            // Rails special case: environment.rb must be inside a config/ directory.
            // Emit context for the parent directory (the project root).
            if fw.id == "rails" {
                let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if dir_name == "config" {
                    let parent = dir.parent().unwrap_or(Path::new("."));
                    self.found.push((parent.to_path_buf(), fw));
                }
                // environment.rb outside config/ — ignore
                return;
            }

            self.found.push((dir.to_path_buf(), fw));
        }
    }

    fn generate(&mut self, _fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
        // Deduplicate: if multiple config files in the same dir map to the same
        // framework, keep only the first occurrence.
        let mut seen = std::collections::HashSet::new();
        let mut context = Vec::new();

        for (dir, info) in &self.found {
            if !seen.insert((dir.clone(), info.id)) {
                continue;
            }

            let dir_str = dir.to_string_lossy();
            let dir_normalized = if dir_str.is_empty() || dir_str == "." {
                ".".to_string()
            } else {
                dir_str.into_owned()
            };

            context.push(DirContext {
                dir: dir_normalized,
                framework: Some(info.id.to_string()),
                commands: Commands {
                    build: info.build.map(String::from),
                    start: info.start.map(String::from),
                    dev: info.dev.map(String::from),
                    ..Commands::default()
                },
                ..DirContext::default()
            });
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
    use crate::magicpack::types::Discovery;

    fn discover(files: &[(&str, &[u8])]) -> Discovery {
        let fs = MemoryFs::from_bytes(files);
        crate::magicpack::discover_with_fs(Path::new("."), signals::default_signals(), &fs).unwrap()
    }

    // -- JS/TS meta-frameworks --

    #[test]
    fn nextjs_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("next.config.js", b"module.exports = {}"),
        ]);
        assert_eq!(disc.services.len(), 1);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("nextjs"));
        assert_eq!(svc.build(), Some("next build"));
        assert_eq!(svc.start(), Some("next start"));
        assert_eq!(svc.dev(), Some("next dev"));
    }

    #[test]
    fn nextjs_mjs() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("next.config.mjs", b"export default {}"),
        ]);
        assert_eq!(disc.services[0].framework(), Some("nextjs"));
    }

    #[test]
    fn nextjs_ts() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("next.config.ts", b"export default {}"),
        ]);
        assert_eq!(disc.services[0].framework(), Some("nextjs"));
    }

    #[test]
    fn nuxt_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("nuxt.config.ts", b"export default defineNuxtConfig({})"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("nuxt"));
        assert_eq!(svc.build(), Some("nuxt build"));
        assert_eq!(svc.start(), Some("node .output/server/index.mjs"));
        assert_eq!(svc.dev(), Some("nuxt dev"));
    }

    #[test]
    fn sveltekit_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("svelte.config.js", b"export default {}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("sveltekit"));
        assert_eq!(svc.build(), Some("vite build"));
        assert_eq!(svc.start(), Some("node build"));
        assert_eq!(svc.dev(), Some("vite dev"));
    }

    #[test]
    fn astro_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("astro.config.mjs", b"export default defineConfig({})"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("astro"));
        assert_eq!(svc.build(), Some("astro build"));
        assert_eq!(svc.dev(), Some("astro dev"));
    }

    #[test]
    fn remix_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("remix.config.js", b"module.exports = {}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("remix"));
        assert_eq!(svc.build(), Some("remix vite:build"));
    }

    // -- Django --

    #[test]
    fn django_manage_py() {
        let disc = discover(&[
            ("requirements.txt", b"django==4.2\n"),
            ("manage.py", b"#!/usr/bin/env python"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("django"));
        // Framework fills build (Package's python module doesn't set it for django)
        assert_eq!(
            svc.build(),
            Some("python manage.py collectstatic --noinput")
        );
        // Package's python module sets start and dev (registered before framework)
        assert_eq!(svc.start(), Some("python manage.py runserver"));
        assert_eq!(svc.dev(), Some("python manage.py runserver"));
    }

    // -- Rails --

    #[test]
    fn rails_config() {
        let disc = discover(&[
            ("Gemfile", b"source 'https://rubygems.org'\ngem 'rails'"),
            ("config/environment.rb", b"require_relative 'application'"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("rails"));
        assert_eq!(svc.dir, ".");
        // Framework fills build (Package's ruby module only sets build when asset pipeline is present)
        assert_eq!(svc.build(), Some("rails assets:precompile"));
        // Package's ruby module sets start and dev (registered before framework)
        assert_eq!(
            svc.start(),
            Some("bundle exec bin/rails server -b 0.0.0.0 -p ${PORT:-3000} -e $RAILS_ENV")
        );
        assert_eq!(svc.dev(), Some("bundle exec bin/rails server"));
    }

    #[test]
    fn rails_environment_rb_not_in_config_ignored() {
        // environment.rb in a non-config directory should NOT be detected as Rails
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("lib/environment.rb", b"# not rails"),
        ]);
        // No Rails framework detected on any service
        for svc in &disc.services {
            assert!(svc.framework() != Some("rails"));
        }
    }

    // -- PHP --

    #[test]
    fn laravel_artisan() {
        let disc = discover(&[
            (
                "composer.json",
                br#"{ "require": { "laravel/framework": "^10.0" } }"#,
            ),
            ("artisan", b"#!/usr/bin/env php"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("laravel"));
        assert!(svc.build().is_none());
        // Package's php module sets start with --host flag (registered before framework)
        assert_eq!(svc.start(), Some("php artisan serve --host=0.0.0.0"));
        assert_eq!(svc.dev(), Some("php artisan serve"));
    }

    // -- Tooling/Backend --

    #[test]
    fn vite_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("vite.config.ts", b"export default defineConfig({})"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("vite"));
        assert_eq!(svc.build(), Some("vite build"));
        assert_eq!(svc.start(), Some("vite preview"));
        assert_eq!(svc.dev(), Some("vite"));
    }

    #[test]
    fn nestjs_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("nest-cli.json", b"{}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("nestjs"));
        assert_eq!(svc.build(), Some("nest build"));
        assert_eq!(svc.start(), Some("node dist/main"));
        assert_eq!(svc.dev(), Some("nest start --watch"));
    }

    // -- Static site generators --

    #[test]
    fn hugo_config() {
        let disc = discover(&[("hugo.toml", b"baseURL = 'https://example.com'")]);
        // Hugo with no language detection source produces no services —
        // framework detection alone isn't sufficient without a runtime.
        assert!(disc.services.is_empty());
    }

    #[test]
    fn eleventy_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            (
                "eleventy.config.js",
                b"module.exports = function(config) {}",
            ),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("eleventy"));
        assert_eq!(svc.build(), Some("eleventy"));
    }

    #[test]
    fn docusaurus_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("docusaurus.config.js", b"module.exports = {}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("docusaurus"));
        assert_eq!(svc.build(), Some("docusaurus build"));
        assert_eq!(svc.start(), Some("docusaurus serve"));
        assert_eq!(svc.dev(), Some("docusaurus start"));
    }

    #[test]
    fn redwood_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("redwood.toml", b"[web]\n  port = 8910"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("redwoodjs"));
        assert_eq!(svc.build(), Some("rw build"));
    }

    // -- CMS --

    #[test]
    fn sanity_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("sanity.config.ts", b"export default defineConfig({})"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("sanity"));
    }

    #[test]
    fn payload_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("payload.config.ts", b"export default buildConfig({})"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("payload"));
    }

    // -- Edge cases --

    #[test]
    fn no_config_no_output() {
        let disc = discover(&[("index.js", b"console.log('hello')")]);
        // No framework config → no framework detected
        for svc in &disc.services {
            assert!(svc.framework().is_none());
        }
    }

    #[test]
    fn subdirectory() {
        let disc = discover(&[
            ("apps/web/package.json", br#"{ "name": "web" }"#),
            ("apps/web/next.config.js", b"module.exports = {}"),
        ]);
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].dir, "apps/web");
        assert_eq!(disc.services[0].framework(), Some("nextjs"));
    }

    #[test]
    fn package_commands_win() {
        // Package signal sets commands from scripts, framework fills gaps.
        // Package is registered before framework, so its context is inserted first.
        // Framework's DirContext::merge fills only None fields.
        let disc = discover(&[
            (
                "package.json",
                br#"{
                    "name": "app",
                    "scripts": {
                        "build": "custom-build",
                        "dev": "custom-dev"
                    }
                }"#,
            ),
            ("next.config.js", b"module.exports = {}"),
        ]);

        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("nextjs"));
        // Package scripts win for build and dev
        assert_eq!(svc.build(), Some("npm run build"));
        assert_eq!(svc.dev(), Some("npm run dev"));
        // Framework fills the gap for start (not in package.json scripts)
        assert_eq!(svc.start(), Some("next start"));
    }

    #[test]
    fn symfony_lock() {
        let disc = discover(&[
            (
                "composer.json",
                br#"{ "require": { "symfony/framework-bundle": "^6.0" } }"#,
            ),
            ("symfony.lock", b"{}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("symfony"));
        assert!(svc.build().is_none());
        // Package's php module sets start (registered before framework)
        assert_eq!(svc.start(), Some("php -S 0.0.0.0:8000 -t public"));
    }

    #[test]
    fn ionic_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("ionic.config.json", b"{}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("ionic"));
        assert_eq!(svc.build(), Some("ionic build"));
        assert_eq!(svc.start(), Some("ionic serve"));
        assert_eq!(svc.dev(), Some("ionic serve"));
    }

    #[test]
    fn stencil_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("stencil.config.ts", b"export const config = {}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("stencil"));
        assert_eq!(svc.build(), Some("stencil build"));
    }

    #[test]
    fn gridsome_config() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("gridsome.config.js", b"module.exports = {}"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("gridsome"));
        assert_eq!(svc.build(), Some("gridsome build"));
        assert_eq!(svc.start(), Some("gridsome serve"));
        assert_eq!(svc.dev(), Some("gridsome develop"));
    }

    #[test]
    fn mkdocs_config() {
        let disc = discover(&[
            ("requirements.txt", b"mkdocs\n"),
            ("mkdocs.yml", b"site_name: My Docs"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("mkdocs"));
        assert_eq!(svc.build(), Some("mkdocs build"));
        assert_eq!(svc.start(), Some("mkdocs serve"));
        assert_eq!(svc.dev(), Some("mkdocs serve"));
    }

    #[test]
    fn pelican_config() {
        let disc = discover(&[
            ("requirements.txt", b"pelican\n"),
            ("pelicanconf.py", b"SITENAME = 'My Blog'"),
        ]);
        let svc = &disc.services[0];
        assert_eq!(svc.framework(), Some("pelican"));
        assert_eq!(svc.build(), Some("pelican content"));
        assert_eq!(svc.start(), Some("pelican --listen"));
        assert_eq!(svc.dev(), Some("pelican --listen --autoreload"));
    }

    #[test]
    fn nuxt_mjs() {
        let disc = discover(&[
            ("package.json", br#"{ "name": "app" }"#),
            ("nuxt.config.mjs", b"export default defineNuxtConfig({})"),
        ]);
        assert_eq!(disc.services[0].framework(), Some("nuxt"));
    }
}
