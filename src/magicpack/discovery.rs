use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::magicpack::error::LaunchError;
use crate::magicpack::fs::{FileSystem, normalize_dir};
use crate::magicpack::signal::{Signal, SignalOutput};
use crate::magicpack::types::{
    DirContext, Discovery, Language, LanguageConfig, Runtime, Service, merge_env_vars,
    merge_string_vecs,
};

/// Walk the filesystem, run all signals, and assemble the final Discovery.
pub fn discover(
    root: &Path,
    mut signals: Vec<Box<dyn Signal>>,
    fs: &dyn FileSystem,
) -> Result<Discovery, LaunchError> {
    walk(root, &mut signals, fs)?;
    let (outputs, warnings) = generate(&mut signals, fs);
    let mut discovery = assemble(outputs, root);
    discovery.warnings = warnings;
    Ok(discovery)
}

// -- Step 1: Walk + Observe --

static EXCLUDED: phf::Set<&'static str> = phf::phf_set! {
    "node_modules", ".git", ".svn", ".hg", "vendor",
    "__pycache__", ".mypy_cache", ".pytest_cache", ".tox", ".nox",
    "target", "dist", "build", "out",
    ".next", ".nuxt", ".svelte-kit", ".output",
    ".vercel", ".netlify", ".cache", ".turbo",
    ".idea", ".vscode", ".vs", ".fleet",
    "coverage", ".nyc_output", ".parcel-cache", ".webpack",
    "deps", "_build", ".gradle", ".mvn",
    "tmp", "temp",
};

fn walk(
    root: &Path,
    signals: &mut [Box<dyn Signal>],
    fs: &dyn FileSystem,
) -> Result<(), LaunchError> {
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = fs
            .read_dir(&dir)
            .map_err(|source| LaunchError::Filesystem {
                path: dir.clone(),
                source,
            })?;

        for entry in entries {
            if entry.is_dir && EXCLUDED.contains(entry.name.as_str()) {
                continue;
            }
            for signal in signals.iter_mut() {
                signal.observe(&dir, &entry);
            }
            if entry.is_dir {
                stack.push(entry.path);
            }
        }
    }

    Ok(())
}

/// Gitignore-aware parallel walk on the real filesystem.
/// Uses the `ignore` crate for nested .gitignore support and work-stealing parallelism.
/// Phase 1: parallel walk collects entries.
/// Phase 2: sequential signal observation grouped by directory.
pub fn walk_local(root: &Path, signals: &mut [Box<dyn Signal>]) -> Result<(), LaunchError> {
    use crate::magicpack::fs::DirEntry;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    let collected: Arc<Mutex<Vec<(PathBuf, DirEntry)>>> = Arc::new(Mutex::new(Vec::new()));

    ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(|e| {
            if e.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = e.file_name().to_str() {
                    return !EXCLUDED.contains(name);
                }
            }
            true
        })
        .build_parallel()
        .run(|| {
            let collected = Arc::clone(&collected);
            let root = root.to_path_buf();
            Box::new(move |result| {
                let entry = match result {
                    Ok(e) => e,
                    Err(_) => return ignore::WalkState::Continue,
                };

                if entry.depth() == 0 {
                    return ignore::WalkState::Continue;
                }

                let path = entry.path().to_path_buf();
                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                let name = entry.file_name().to_string_lossy().into_owned();

                let rel = path.strip_prefix(&root).unwrap_or(&path);
                let dir = rel
                    .parent()
                    .map(|p| {
                        if p.as_os_str().is_empty() {
                            PathBuf::from(".")
                        } else {
                            p.to_path_buf()
                        }
                    })
                    .unwrap_or_else(|| PathBuf::from("."));

                #[allow(clippy::unwrap_used)] // Recover from poisoned mutex — data is still valid
                collected.lock().unwrap_or_else(|p| p.into_inner()).push((
                    dir,
                    DirEntry {
                        path: rel.to_path_buf(),
                        name,
                        is_dir,
                    },
                ));

                ignore::WalkState::Continue
            })
        });

    // Drain the Vec directly from the Mutex. Avoids Arc::try_unwrap, which
    // fails if any walker thread still holds the Arc when run() returns —
    // that assumption doesn't hold under all scheduler conditions.
    let entries = std::mem::take(&mut *collected.lock().unwrap_or_else(|p| p.into_inner()));
    drop(collected);

    let mut by_dir: HashMap<PathBuf, Vec<DirEntry>> = HashMap::new();
    for (dir, entry) in entries {
        by_dir.entry(dir).or_default().push(entry);
    }

    for (dir, dir_entries) in &by_dir {
        for entry in dir_entries {
            for signal in signals.iter_mut() {
                signal.observe(dir, entry);
            }
        }
    }

    Ok(())
}

/// Discover services using gitignore-aware walking on the real filesystem.
pub fn discover_local_impl(
    root: &Path,
    mut signals: Vec<Box<dyn Signal>>,
    fs: &dyn FileSystem,
) -> Result<Discovery, LaunchError> {
    walk_local(root, &mut signals)?;
    let (outputs, warnings) = generate(&mut signals, fs);
    let mut discovery = assemble(outputs, root);
    discovery.warnings = warnings;
    Ok(discovery)
}

// -- Step 2: Generate --

pub fn generate(
    signals: &mut [Box<dyn Signal>],
    fs: &dyn FileSystem,
) -> (Vec<SignalOutput>, Vec<String>) {
    let mut outputs = Vec::with_capacity(signals.len());
    let mut warnings = Vec::new();
    for signal in signals.iter_mut() {
        match signal.generate(fs) {
            Ok(output) => outputs.push(output),
            Err(e) => warnings.push(format!("signal {} failed: {e}", signal.name())),
        }
    }
    (outputs, warnings)
}

// -- Step 3: Assemble --

fn assemble(outputs: Vec<SignalOutput>, root: &Path) -> Discovery {
    // 3.1: Collect and deduplicate services
    let services = dedup_services(&outputs, root);

    // 3.2: Group directory contexts by language
    let contexts = group_contexts(&outputs);

    // 3.3: Layer contexts with ancestor inheritance
    let mut services = apply_contexts(services, &contexts);

    // 3.4: Promote unclaimed directories
    let claimed: HashSet<String> = services.iter().map(|s| s.dir.clone()).collect();
    let promoted = promote_unclaimed(&contexts, &claimed, root);
    let mut promoted = apply_contexts(promoted, &contexts);
    services.append(&mut promoted);

    // 3.5: Enrich with monorepo
    let monorepo = outputs.into_iter().find_map(|o| o.monorepo);
    if let Some(ref mono) = monorepo {
        for service in &mut services {
            if let Some(pkg) = mono.packages.values().find(|p| p.dir == service.dir) {
                service.detected_by.push(format!("monorepo:{}", pkg.name));
                // Rewrite build/dev commands to use the orchestrator tool
                if let Some(ref tool) = mono.tool {
                    enrich_monorepo_commands(service, tool, &pkg.name);
                }
            }
        }
    }

    Discovery {
        services,
        monorepo,
        ..Default::default()
    }
}

/// Get the "dir name" for a path — used for derived name detection.
/// Rewrite build/dev commands on a service's runtimes to use the monorepo
/// orchestrator tool (turborepo, nx, lerna) instead of bare npm/pnpm scripts.
fn enrich_monorepo_commands(service: &mut Service, tool: &str, package_name: &str) {
    for runtime in &mut service.runtimes {
        if runtime.build.is_some() {
            runtime.build = Some(orchestrator_command(tool, "build", package_name));
        }
        if runtime.dev.is_some() {
            runtime.dev = Some(orchestrator_command(tool, "dev", package_name));
        }
    }
}

fn orchestrator_command(tool: &str, task: &str, package_name: &str) -> String {
    match tool {
        "turborepo" => format!("turbo run {task} --filter={package_name}"),
        "nx" => format!("nx run {package_name}:{task}"),
        "lerna" => format!("lerna run {task} --scope={package_name}"),
        _ => format!("{tool} run {task}"),
    }
}

fn dir_name(dir: &str, _root: &Path) -> String {
    if dir == "." || dir.is_empty() {
        // Root: use "app" — matches Dockerfile/Package signal naming conventions
        "app".into()
    } else {
        Path::new(dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.to_string())
    }
}

/// Merge `other` into `base`: fill None fields, collect env + detected_by.
fn merge_service(base: &mut Service, other: &Service) {
    macro_rules! fill_field {
        ($field:ident) => {
            if base.$field.is_none() {
                base.$field.clone_from(&other.$field);
            }
        };
        (copy $field:ident) => {
            if base.$field.is_none() {
                base.$field = other.$field;
            }
        };
    }

    // Merge runtimes: same-language-group → fill_from, different → append
    for rt in &other.runtimes {
        if let Some(existing) = base
            .runtimes
            .iter_mut()
            .find(|r| r.language.same_group(rt.language))
        {
            existing.fill_from(rt);
        } else {
            base.runtimes.push(rt.clone());
        }
    }

    // Infrastructure fields
    fill_field!(copy network);
    fill_field!(copy exec_mode);
    fill_field!(dockerfile);
    merge_env_vars(&mut base.env, &other.env);
    merge_string_vecs(&mut base.system_deps, &other.system_deps);
    // oci_stages: append stages from other that aren't already present (match by name).
    for stage in &other.oci_stages {
        let already_present = base.oci_stages.iter().any(|s| s.name == stage.name);
        if !already_present {
            base.oci_stages.push(stage.clone());
        }
    }
    base.volumes.extend(other.volumes.iter().cloned());
    fill_field!(resources);
    fill_field!(copy replicas);
    fill_field!(copy restart);
    fill_field!(healthcheck);
    fill_field!(schedule);
    let existing: HashSet<String> = base.detected_by.iter().cloned().collect();
    for d in &other.detected_by {
        if !existing.contains(d) {
            base.detected_by.push(d.clone());
        }
    }
}

/// Convert a derived service's runtimes back into DirContexts for layering onto explicit services.
fn service_to_contexts(s: &Service) -> Vec<DirContext> {
    let mut contexts: Vec<DirContext> = s
        .runtimes
        .iter()
        .map(|rt| {
            let mut ctx = rt.to_context(&s.dir);
            ctx.env.clone_from(&s.env);
            ctx.system_deps.clone_from(&s.system_deps);
            ctx
        })
        .collect();
    if contexts.is_empty() && (!s.env.is_empty() || !s.system_deps.is_empty()) {
        contexts.push(DirContext {
            dir: s.dir.clone(),
            env: s.env.clone(),
            system_deps: s.system_deps.clone(),
            ..DirContext::default()
        });
    }
    contexts
}

fn dedup_services(outputs: &[SignalOutput], root: &Path) -> Vec<Service> {
    // Group all services by dir (preserving signal order, cloning into owned)
    let mut by_dir: HashMap<String, Vec<Service>> = HashMap::new();
    for output in outputs {
        for service in &output.services {
            let dir = normalize_dir(&service.dir);
            by_dir
                .entry(dir.into_owned())
                .or_default()
                .push(service.clone());
        }
    }

    let mut result = Vec::new();

    let mut dirs: Vec<&String> = by_dir.keys().collect();
    dirs.sort();

    for dir in dirs {
        let services = &by_dir[dir];
        let derived_name = dir_name(dir, root);
        let (derived, explicit): (Vec<&Service>, Vec<&Service>) =
            services.iter().partition(|s| s.name == derived_name);

        if explicit.is_empty() {
            // Only derived — merge all into one
            let mut base = derived[0].clone();
            for other in &derived[1..] {
                merge_service(&mut base, other);
            }
            result.push(base);
        } else {
            // Has explicit names — group by name and merge within groups
            let mut by_name: Vec<(String, Service)> = Vec::new();
            for s in &explicit {
                if let Some(entry) = by_name.iter_mut().find(|(n, _)| *n == s.name) {
                    merge_service(&mut entry.1, s);
                } else {
                    by_name.push((s.name.clone(), (*s).clone()));
                }
            }

            // Derived services are subsumed — their data becomes context for all explicit services
            if !derived.is_empty() {
                let mut derived_contexts: Vec<DirContext> = Vec::new();
                for d in &derived {
                    for ctx in service_to_contexts(d) {
                        merge_context_into_group(&mut derived_contexts, ctx);
                    }
                }
                for (_, service) in &mut by_name {
                    service.layer_contexts(&derived_contexts);
                }
            }

            result.extend(by_name.into_iter().map(|(_, s)| s));
        }
    }

    result
}

/// Merge a DirContext into a group, combining same-language contexts.
/// A context with `language: None` is language-agnostic (e.g. framework signal)
/// and merges into the first existing context.
/// First-writer-wins: earlier signals take precedence, later fill gaps.
fn merge_context_into_group(group: &mut Vec<DirContext>, ctx: DirContext) {
    if let Some(existing) = group.iter_mut().find(|c| match (c.language, ctx.language) {
        (Some(a), Some(b)) => a.same_group(b),
        // Language-less context merges with first language-bearing one (or vice versa)
        (Some(_), None) | (None, Some(_)) | (None, None) => true,
    }) {
        existing.merge(&ctx);
    } else {
        group.push(ctx);
    }
}

/// Group DirContexts by directory, keeping different languages separate within each dir.
fn group_contexts(outputs: &[SignalOutput]) -> HashMap<String, Vec<DirContext>> {
    let mut by_dir: HashMap<String, Vec<DirContext>> = HashMap::new();
    for output in outputs {
        for ctx in &output.context {
            let dir = normalize_dir(&ctx.dir);
            let dir_contexts = by_dir.entry(dir.into_owned()).or_default();
            merge_context_into_group(dir_contexts, ctx.clone());
        }
    }
    by_dir
}

/// Layer grouped contexts onto services with ancestor inheritance.
fn apply_contexts(
    mut services: Vec<Service>,
    contexts: &HashMap<String, Vec<DirContext>>,
) -> Vec<Service> {
    for service in &mut services {
        let chain = build_ancestor_chain(&service.dir, contexts);
        service.layer_contexts(&chain);
        service.sort_runtimes();
    }
    services
}

/// Build merged context chain from root down to the given dir.
/// Returns one DirContext per language group, with child values winning over parent.
fn build_ancestor_chain(dir: &str, contexts: &HashMap<String, Vec<DirContext>>) -> Vec<DirContext> {
    let normalized = normalize_dir(dir);
    let mut ancestor_dirs: Vec<String> = Vec::new();

    // Collect ancestor dir keys from dir up to root
    let path = Path::new(normalized.as_ref());
    let mut current = Some(path);
    while let Some(p) = current {
        let key = if p.as_os_str().is_empty() || p.to_string_lossy() == "." {
            ".".to_string()
        } else {
            p.to_string_lossy().into_owned()
        };
        ancestor_dirs.push(key);
        current = p.parent().filter(|parent| parent != &p);
    }
    // Also check root "." explicitly
    if !ancestor_dirs.contains(&".".to_string()) {
        ancestor_dirs.push(".".to_string());
    }

    // Reverse: root first, target dir last (child overrides parent)
    ancestor_dirs.reverse();

    let mut result: Vec<DirContext> = Vec::new();
    for dir_key in &ancestor_dirs {
        if let Some(dir_contexts) = contexts.get(dir_key) {
            for ctx in dir_contexts {
                if let Some(existing) =
                    result
                        .iter_mut()
                        .find(|c| match (c.language, ctx.language) {
                            (Some(a), Some(b)) => a.same_group(b),
                            (Some(_), None) | (None, Some(_)) | (None, None) => true,
                        })
                {
                    // Child overrides parent: child keeps its values, fills gaps from parent
                    let mut child = ctx.clone();
                    child.merge(existing);
                    *existing = child;
                } else {
                    result.push(ctx.clone());
                }
            }
        }
    }

    result
}

fn promote_unclaimed(
    contexts: &HashMap<String, Vec<DirContext>>,
    claimed: &HashSet<String>,
    root: &Path,
) -> Vec<Service> {
    let mut promoted = Vec::new();
    for (dir, ctxs) in contexts {
        if claimed.contains(dir) {
            continue;
        }
        // A deploy-profile start (e.g. from an app-shipped railpack.json)
        // makes a dir deployable even when no dev start was inferred.
        let has_start = ctxs.iter().any(|c| {
            c.commands.start.is_some() || c.deploy.as_ref().is_some_and(|d| d.start.is_some())
        });
        let is_html = ctxs.iter().any(|c| c.language == Some(Language::Html));
        let is_spa = ctxs
            .iter()
            .any(|c| matches!(&c.language_config, Some(LanguageConfig::Node(nc)) if nc.is_spa));
        if !has_start && !is_html && !is_spa {
            continue;
        }
        let mut runtimes: Vec<Runtime> = ctxs.iter().filter_map(Runtime::from_context).collect();
        // No runtimes = no language detected — can't provision (Html is handled by is_html above)
        if runtimes.is_empty() && !is_html {
            continue;
        }
        runtimes.sort_by_key(|r| if r.language.is_js_ts() { 1 } else { 0 });
        let name = dir_name(dir, root);
        let mut env = Vec::new();
        let mut system_deps = Vec::new();
        for ctx in ctxs {
            merge_env_vars(&mut env, &ctx.env);
            merge_string_vecs(&mut system_deps, &ctx.system_deps);
        }
        let mut service = Service {
            name,
            dir: dir.clone(),
            runtimes,
            env,
            system_deps,
            ..Service::default()
        };
        service.detected_by.push(format!("context:{dir}"));
        promoted.push(service);
    }
    promoted.sort_by(|a, b| a.dir.cmp(&b.dir));
    promoted
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::magicpack::fs::{DirEntry, MemoryFs};
    use crate::magicpack::signal::SignalOutput;
    use crate::magicpack::types::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    // -- Test helpers --

    fn svc(name: &str, dir: &str) -> Service {
        Service {
            name: name.into(),
            dir: dir.into(),
            ..Service::default()
        }
    }

    fn svc_with_lang(name: &str, dir: &str, lang: Language) -> Service {
        Service {
            name: name.into(),
            dir: dir.into(),
            runtimes: vec![Runtime {
                language: lang,
                name: crate::magicpack::types::default_runtime_name(lang).into(),
                version: None,
                version_source: None,
                package_manager: None,
                framework: None,
                language_config: None,
                output_dir: None,
                install: None,
                build: None,
                start: None,
                dev: None,
                deploy: None,
            }],
            ..Service::default()
        }
    }

    fn ctx(dir: &str) -> DirContext {
        DirContext {
            dir: dir.into(),
            ..DirContext::default()
        }
    }

    /// Monorepo enrichment rewrites dev-profile build/dev to the orchestrator
    /// tool — the railpack-parity deploy profile must never be rewritten.
    #[test]
    fn monorepo_enrichment_never_touches_deploy_profile() {
        let mut service = svc_with_lang("web", "apps/web", Language::TypeScript);
        let rt = &mut service.runtimes[0];
        rt.build = Some("npm run build".into());
        rt.dev = Some("npm run dev".into());
        rt.deploy = Some(DeployProfile {
            install: vec!["npm ci".into()],
            build: vec!["npm run build".into()],
            start: Some("npm run start".into()),
            ..DeployProfile::default()
        });
        let deploy_before = service.runtimes[0].deploy.clone();

        enrich_monorepo_commands(&mut service, "turborepo", "web");

        let rt = &service.runtimes[0];
        assert_eq!(rt.build.as_deref(), Some("turbo run build --filter=web"));
        assert_eq!(rt.dev.as_deref(), Some("turbo run dev --filter=web"));
        assert_eq!(rt.deploy, deploy_before);
    }

    fn output_with_services(services: Vec<Service>) -> SignalOutput {
        SignalOutput {
            services,
            ..SignalOutput::default()
        }
    }

    fn output_with_context(context: Vec<DirContext>) -> SignalOutput {
        SignalOutput {
            context,
            ..SignalOutput::default()
        }
    }

    fn env(key: &str) -> EnvVar {
        EnvVar {
            key: key.into(),
            default: None,
            detected_by: Vec::new(),
        }
    }

    fn env_with_default(key: &str, default: &str) -> EnvVar {
        EnvVar {
            key: key.into(),
            default: Some(default.into()),
            detected_by: Vec::new(),
        }
    }

    // -- Assembly tests --

    #[test]
    fn single_service_single_signal() {
        let outputs = vec![output_with_services(vec![svc("app", ".")])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "app");
    }

    #[test]
    fn dedup_same_dir_derived_names() {
        // Two signals emit derived-name services at same dir → merged into one
        let s1 = svc_with_lang("api", "apps/api", Language::TypeScript);
        let mut s2 = svc("api", "apps/api");
        s2.runtimes.push(Runtime {
            language: Language::TypeScript,
            name: "node".into(),
            version: None,
            version_source: None,
            package_manager: None,
            framework: Some("express".into()),
            language_config: None,
            output_dir: None,
            install: None,
            build: None,
            start: None,
            dev: None,
            deploy: None,
        });

        let outputs = vec![
            output_with_services(vec![s1]),
            output_with_services(vec![s2]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].language(), Some(Language::TypeScript)); // first wins
        assert_eq!(disc.services[0].framework(), Some("express")); // filled from second
    }

    #[test]
    fn dedup_explicit_wins_over_derived() {
        // Explicit "web" + derived "api" (dir name) at apps/api → explicit wins, derived subsumed
        let explicit = svc("web", "apps/api");

        let derived = svc_with_lang("api", "apps/api", Language::TypeScript); // name == dir last component → derived

        // Platform signal context with start command
        let mut platform_ctx = ctx("apps/api");
        platform_ctx.commands.start = Some("node server.js".into());

        let outputs = vec![
            output_with_services(vec![explicit]),
            output_with_services(vec![derived]),
            output_with_context(vec![platform_ctx]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "web"); // explicit name kept
        assert_eq!(disc.services[0].language(), Some(Language::TypeScript)); // derived data layered
    }

    #[test]
    fn dedup_explicit_same_name_merged() {
        // Two explicit services with same name at same dir → merged
        let s1 = svc("web", ".");
        let s2 = svc_with_lang("web", ".", Language::JavaScript);

        // Start command comes through context
        let mut c = ctx(".");
        c.language = Some(Language::JavaScript);
        c.commands.start = Some("node index.js".into());

        let outputs = vec![
            output_with_services(vec![s1]),
            output_with_services(vec![s2]),
            output_with_context(vec![c]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].start(), Some("node index.js"));
        assert_eq!(disc.services[0].language(), Some(Language::JavaScript));
    }

    #[test]
    fn context_layering() {
        // Service with None language + context with language → filled
        let s = svc("api", "apps/api");
        let mut c = ctx("apps/api");
        c.language = Some(Language::Go);
        c.commands.build = Some("go build".into());

        let outputs = vec![output_with_services(vec![s]), output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services[0].language(), Some(Language::Go));
        assert_eq!(disc.services[0].build(), Some("go build"));
    }

    #[test]
    fn context_service_wins() {
        // Service with language set + context with different → service wins
        let s = svc_with_lang("api", "apps/api", Language::TypeScript);
        let mut c = ctx("apps/api");
        c.language = Some(Language::JavaScript); // should NOT override

        let outputs = vec![output_with_services(vec![s]), output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services[0].language(), Some(Language::TypeScript));
    }

    #[test]
    fn ancestor_inheritance() {
        // Root context with runtime, service at subdir → runtime inherited
        let s = svc("api", "apps/api");
        let mut root_ctx = ctx(".");
        root_ctx.runtime = Some(RuntimeInfo {
            name: "node".into(),
            version: Some("20.11.1".into()),
            source: Some(".node-version".into()),
        });

        let outputs = vec![
            output_with_services(vec![s]),
            output_with_context(vec![root_ctx]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20.11.1"));
    }

    #[test]
    fn ancestor_child_wins() {
        // Root context + child context + service → child wins over root
        let s = svc("api", "apps/api");
        let mut root_ctx = ctx(".");
        root_ctx.runtime = Some(RuntimeInfo {
            name: "node".into(),
            version: Some("18".into()),
            source: None,
        });
        root_ctx.language = Some(Language::JavaScript);
        let mut child_ctx = ctx("apps/api");
        child_ctx.runtime = Some(RuntimeInfo {
            name: "node".into(),
            version: Some("20".into()),
            source: None,
        });

        let outputs = vec![
            output_with_services(vec![s]),
            output_with_context(vec![root_ctx, child_ctx]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        let rt = &disc.services[0].runtimes[0];
        assert_eq!(rt.version.as_deref(), Some("20")); // child wins
        assert_eq!(disc.services[0].language(), Some(Language::JavaScript)); // inherited from root
    }

    #[test]
    fn promotion_with_start_command() {
        // Context with start command, no service → promoted
        let mut c = ctx(".");
        c.commands.start = Some("node server.js".into());
        c.language = Some(Language::JavaScript);

        let outputs = vec![output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "app"); // root dir always gets "app"
        assert_eq!(disc.services[0].start(), Some("node server.js"));
    }

    #[test]
    fn no_promotion_without_start() {
        // Context without start command → not promoted
        let mut c = ctx("apps/lib");
        c.language = Some(Language::TypeScript);
        c.commands.build = Some("tsc".into());

        let outputs = vec![output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 0);
    }

    #[test]
    fn no_promotion_when_claimed() {
        // Context at dir that already has a service → not promoted
        let s = svc("api", "apps/api");
        let mut c = ctx("apps/api");
        c.commands.start = Some("node index.js".into());

        let outputs = vec![output_with_services(vec![s]), output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].name, "api"); // the original service, not a promotion
    }

    #[test]
    fn env_dedup_service_wins() {
        // Service env + context env with same key → service wins
        let mut s = svc("api", "apps/api");
        s.env.push(env_with_default("PORT", "8080"));
        let mut c = ctx("apps/api");
        c.env.push(env_with_default("PORT", "3000"));
        c.env.push(env("DATABASE_URL"));

        let outputs = vec![output_with_services(vec![s]), output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        let port = disc.services[0]
            .env
            .iter()
            .find(|e| e.key == "PORT")
            .unwrap();
        assert_eq!(port.default.as_deref(), Some("8080")); // service wins
        assert!(disc.services[0].env.iter().any(|e| e.key == "DATABASE_URL")); // context added
    }

    #[test]
    fn env_ancestor_dedup() {
        // Root .env + subdir .env → subdir wins for same key, both collected for different
        let s = svc("api", "apps/api");
        let mut root_ctx = ctx(".");
        root_ctx.env.push(env_with_default("PORT", "3000"));
        root_ctx.env.push(env("GLOBAL_VAR"));
        let mut child_ctx = ctx("apps/api");
        child_ctx.env.push(env_with_default("PORT", "8080"));
        child_ctx.env.push(env("LOCAL_VAR"));

        let outputs = vec![
            output_with_services(vec![s]),
            output_with_context(vec![root_ctx, child_ctx]),
        ];
        let disc = assemble(outputs, Path::new("/project"));
        let port = disc.services[0]
            .env
            .iter()
            .find(|e| e.key == "PORT")
            .unwrap();
        assert_eq!(port.default.as_deref(), Some("8080")); // child wins
        assert!(disc.services[0].env.iter().any(|e| e.key == "GLOBAL_VAR"));
        assert!(disc.services[0].env.iter().any(|e| e.key == "LOCAL_VAR"));
    }

    // -- Walk test --

    /// A mock signal that records which directories it observed.
    struct RecordingSignal {
        observed_dirs: Mutex<Vec<String>>,
    }

    impl RecordingSignal {
        fn new() -> Self {
            Self {
                observed_dirs: Mutex::new(Vec::new()),
            }
        }

        fn dirs(&self) -> Vec<String> {
            self.observed_dirs.lock().unwrap().clone()
        }
    }

    impl Signal for RecordingSignal {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn observe(&mut self, dir: &Path, _entry: &DirEntry) {
            let d = dir.to_string_lossy().into_owned();
            let mut dirs = self.observed_dirs.lock().unwrap();
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }

        fn generate(&mut self, _fs: &dyn FileSystem) -> Result<SignalOutput, LaunchError> {
            Ok(SignalOutput::default())
        }
    }

    #[test]
    fn walk_skips_excluded() {
        let fs = MemoryFs::new(&[
            ("package.json", "{}"),
            ("src/main.ts", ""),
            ("node_modules/express/package.json", "{}"),
            (".git/config", ""),
        ]);

        let mut signal = RecordingSignal::new();
        // Manual walk for testing since we can't easily box our recording signal
        let mut stack = vec![PathBuf::from(".")];

        while let Some(dir) = stack.pop() {
            let entries = fs.read_dir(&dir).unwrap();
            for entry in &entries {
                if entry.is_dir && EXCLUDED.contains(entry.name.as_str()) {
                    continue;
                }
                signal.observe(&dir, entry);
                if entry.is_dir {
                    stack.push(entry.path.clone());
                }
            }
        }

        let dirs = signal.dirs();
        assert!(dirs.contains(&".".to_string()));
        assert!(dirs.iter().any(|d| d.contains("src")));
        assert!(!dirs.iter().any(|d| d.contains("node_modules")));
        assert!(!dirs.iter().any(|d| d.contains(".git")));
    }

    #[test]
    fn empty_repo() {
        let outputs: Vec<SignalOutput> = vec![];
        let disc = assemble(outputs, Path::new("/project"));
        assert!(disc.services.is_empty());
        assert!(disc.monorepo.is_none());
    }

    #[test]
    fn promotion_html_no_start() {
        // Context with Language::Html but no start command → still promoted
        let mut c = ctx(".");
        c.language = Some(Language::Html);
        c.output_dir = Some(".".into());

        let outputs = vec![output_with_context(vec![c])];
        let disc = assemble(outputs, Path::new("/project"));
        assert_eq!(disc.services.len(), 1);
        assert_eq!(disc.services[0].language(), Some(Language::Html));
        assert_eq!(disc.services[0].output_dir(), Some("."));
        assert!(disc.services[0].start().is_none());
    }
}
