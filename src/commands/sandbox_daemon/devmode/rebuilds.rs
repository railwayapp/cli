//! What an edit reaches: the services built from a directory that holds a changed path, over the plan in use.

use std::path::{Path, PathBuf};

use super::DevLoop;
use crate::commands::sandbox_daemon::{
    compose::{self, plan::LocalPlan},
    stack::applied::code_files_named,
};

/// The definition's directory. The plan arrives from the caller and has no file of its own in the tree, so an edit
/// under `.railway` counts as an edit to the definition.
pub const IAC: &str = ".railway";

/// `path.relative(root, to)` for the absolute paths a plan carries, `/`-separated ("" when the same).
fn relative(root: &str, to: &str) -> String {
    let to = Path::new(root).join(to);
    pathdiff::diff_paths(&to, root)
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_else(|| "..".into())
}

/// Per service name, the directory it is built from relative to the root;
/// "" when its source is not under the root as planned.
pub fn contexts_of(root: &str, services: &[compose::plan::LocalService]) -> Vec<(String, String)> {
    let mut contexts: Vec<(String, String)> = Vec::new();
    for service in services {
        let fallback = service.fallback.as_ref().map(|f| f.build.context.as_str());
        let Some(context) = service
            .build
            .as_ref()
            .map(|b| b.context.as_str())
            .or(fallback)
        else {
            continue;
        };
        if context.is_empty() {
            continue;
        }
        let inside = relative(root, context);
        let inside = if inside.starts_with("..") || inside.starts_with(".railway/local") {
            String::new()
        } else {
            inside
        };
        contexts.retain(|(name, _)| name != &service.name);
        contexts.push((service.name.clone(), inside));
    }
    contexts
}

/// The services built from a directory that holds one of the paths; every
/// service when a path is the definition or beside it. Sorted.
/// When every path is the code file of a function this plan runs from the checkout (its start command carries
/// exactly that file's text: the evaluator's `./run.sh <base64>`), those functions' keys; else `None`.
pub fn functions_of_code_files(
    project: &Path,
    plan: &LocalPlan,
    paths: &[String],
) -> Option<Vec<String>> {
    if paths.is_empty() {
        return None;
    }
    let railway = project.join(".railway");
    let file = crate::commands::sandbox_daemon::planlocal::CONFIG_FILES
        .iter()
        .map(|name| railway.join(name))
        .find(|f| f.is_file())?;
    let named = code_files_named(&railway, &file);
    let runs_checkout = |s: &&compose::plan::LocalService| {
        s.kind == super::super::types::ServiceKind::Function
            && s.deployed.is_none()
            && s.start
                .as_deref()
                .and_then(crate::iac::functions::decode_function_code)
                .is_some()
    };
    let mut keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for path in paths {
        let full = project.join(path);
        let owner = named.iter().find_map(|(name, at)| {
            let name = name.as_ref()?;
            (lexical(at) == lexical(&full)).then_some(name)
        })?;
        let service = plan
            .services
            .iter()
            .filter(runs_checkout)
            .find(|s| &s.name == owner)?;
        keys.insert(service.key.clone());
    }
    Some(keys.into_iter().collect())
}

/// A path with `.` and `..` taken out, as written (no file system asked).
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub fn rebuilt_by(
    paths: &[String],
    iac: &str,
    contexts: &[(String, String)],
    all: &[String],
) -> Vec<String> {
    let iac = iac.trim_end_matches('/');
    let beside = |path: &str, directory: &str| {
        directory.is_empty()
            || directory == "."
            || path == directory
            || path.starts_with(&format!("{}/", directory.trim_end_matches('/')))
    };
    if paths.iter().any(|path| beside(path, iac)) {
        let every: std::collections::BTreeSet<String> = all
            .iter()
            .cloned()
            .chain(contexts.iter().map(|(name, _)| name.clone()))
            .collect();
        return every.into_iter().collect();
    }
    let mut names: Vec<String> = contexts
        .iter()
        .filter(|(_, directory)| paths.iter().any(|path| beside(path, directory)))
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// The services an edit of `paths` rebuilds, over the plan as last applied; none without one.
pub fn rebuilds(dev: &DevLoop, paths: &[String]) -> Vec<String> {
    let Some(plan) = dev.applied_plan.plan_cached() else {
        return Vec::new();
    };
    // a path that is a function's code file reaches that function alone (its code, as the
    // plan now carries it, is the file's), not every routed service as any other change beside the Railway file does.
    if let Some(functions) = functions_of_code_files(&dev.paths.project, &plan, paths) {
        return functions;
    }
    let all: Vec<String> = plan
        .router
        .routes
        .iter()
        .map(|route| route.upstream.clone())
        .collect();
    rebuilt_by(paths, IAC, &contexts_of(&plan.root, &plan.services), &all)
}
