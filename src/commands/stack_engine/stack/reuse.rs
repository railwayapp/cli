//! Building only when something the build reads has changed: the build record `S/build/<key>.inputs.json`, and the
//! frontend's digest (`railpack-frontend.json`).
//!
//! A build is a function of the files in its context (less what `.dockerignore` keeps out), the build settings and the
//! variables the build reads. Those are fingerprinted when an image is built; while the fingerprint holds and the image
//! is still here, a bring-up runs that image and builds nothing. In dev mode the source is mounted over the image, so
//! only what FORCES a build counts (`dev_fingerprint`: manifests, lockfiles, the builder's inputs). A new start command
//! on a Railpack image is a new configuration on the same layers: restamped, not built.
//!
//! Tests: `fixtures/build/golden.json` holds the source tree a build reads, and the build variables and context
//! excludes each case gives.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::super::base::ignore::{Ignore, IgnoreOptions};
use super::super::base::manifest::{manifest_digest, manifest_of};
use super::super::plan::{BuildSpec, Builder, LocalService, forces_build};
use super::{RAILPACK_FRONTEND, RAILPACK_VERSION};

/// `FRONTEND_FILE`: the digest the frontend's tag resolved to, by the last build that said.
pub const FRONTEND_FILE: &str = "railpack-frontend.json";

static BUILDER_VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
    super::super::base::pattern::compile(
        r"^(RAILPACK_|NIXPACKS_|NODE_|NPM_|YARN_|PNPM_|BUN_|COREPACK_|PIP_|UV_|POETRY_|PYTHON|BUNDLE_|GEM_|CARGO_|RUST|GO[A-Z]*$|MAVEN_|GRADLE_|JAVA_|COMPOSER_|MIX_|HEX_|DENO_|CI$|GITHUB_TOKEN$)",
    )
});
const BUILD_SCRIPTS: [&str; 7] = [
    "preinstall",
    "install",
    "postinstall",
    "prepare",
    "prebuild",
    "build",
    "postbuild",
];

/// `names`: the candidates named in `text` as whole names.
fn names<'a>(text: &str, candidates: &'a [String]) -> Vec<&'a String> {
    candidates
        .iter()
        .filter(|name| {
            Regex::new(&format!(
                r"(^|[^A-Za-z0-9_]){}([^A-Za-z0-9_]|$)",
                regex::escape(name)
            ))
            .is_ok_and(|r| r.is_match(text))
        })
        .collect()
}

/// The variables of a service that its build reads, by name, sorted. `files` is the build context:
/// path to text. Pure.
pub fn build_variables(
    builder: Builder,
    dockerfile: Option<&str>,
    build_command: Option<&str>,
    variables: &[String],
    files: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |name: &String| {
        if !found.contains(name) {
            found.push(name.clone());
        }
    };
    if builder == Builder::Dockerfile {
        static ARG: LazyLock<Regex> = LazyLock::new(|| {
            super::super::base::pattern::compile(r"(?im)^\s*ARG\s+([A-Za-z_][A-Za-z0-9_]*)")
        });
        let text = files
            .get(dockerfile.unwrap_or("Dockerfile"))
            .map(String::as_str)
            .unwrap_or("");
        let declared: Vec<String> = ARG.captures_iter(text).map(|c| c[1].to_string()).collect();
        for name in variables.iter().filter(|n| declared.contains(n)) {
            add(name);
        }
        found.sort();
        return found;
    }
    let scripts: BTreeMap<String, String> = files
        .get("package.json")
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get("scripts").and_then(|s| s.as_object()).cloned())
        .map(|m| {
            m.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut declared = vec![build_command.unwrap_or("").to_string()];
    declared.extend(
        BUILD_SCRIPTS
            .iter()
            .map(|s| scripts.get(*s).cloned().unwrap_or_default()),
    );
    declared.push(files.get("railpack.json").cloned().unwrap_or_default());
    let declared = declared.join("\n");
    let has_build_step = build_command.is_some_and(|c| !c.is_empty())
        || scripts.get("build").is_some_and(|s| !s.is_empty());
    let source = if has_build_step {
        files.values().cloned().collect::<Vec<_>>().join("\n")
    } else {
        String::new()
    };
    for name in variables.iter().filter(|n| BUILDER_VARIABLE.is_match(n)) {
        add(name);
    }
    for name in names(&format!("{declared}\n{source}"), variables) {
        add(name);
    }
    found.sort();
    found
}

/// Which paths a `.dockerignore` keeps out of the build context. Narrower than Docker's matcher,
/// never wider; a file with any `!` exception leaves nothing out. Pure.
pub fn context_excludes(
    dockerignore: Option<&str>,
    always: &[&str],
) -> impl Fn(&str) -> bool + use<> {
    let lines: Vec<String> = dockerignore
        .unwrap_or("")
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let none = lines.is_empty() || lines.iter().any(|l| l.starts_with('!'));
    static LEAD: LazyLock<Regex> =
        LazyLock::new(|| super::super::base::pattern::compile(r"^\.?/+"));
    static TRAIL: LazyLock<Regex> = LazyLock::new(|| super::super::base::pattern::compile(r"/+$"));
    let patterns: Vec<Regex> = if none {
        Vec::new()
    } else {
        lines
            .iter()
            .filter_map(|line| {
                let cleaned = TRAIL.replace(&LEAD.replace(line, ""), "").into_owned();
                let source = cleaned
                    .split('/')
                    .map(|part| {
                        if part == "**" {
                            "\u{0}".to_string()
                        } else {
                            let mut out = String::new();
                            for c in part.chars() {
                                match c {
                                    '*' => out.push_str("[^/]*"),
                                    '?' => out.push_str("[^/]"),
                                    '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '['
                                    | ']' | '\\' => {
                                        out.push('\\');
                                        out.push(c);
                                    }
                                    other => out.push(other),
                                }
                            }
                            out
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("/")
                    .replace("\u{0}/", "(?:.*/)?")
                    .replace("/\u{0}", "(?:/.*)?")
                    .replace('\u{0}', ".*");
                Regex::new(&format!("^{source}(?:/|$)")).ok()
            })
            .collect()
    };
    let mut kept: Vec<String> = vec![".dockerignore".to_string()];
    kept.extend(always.iter().map(|s| s.to_string()));
    move |path: &str| {
        !none && !kept.iter().any(|k| k == path) && patterns.iter().any(|p| p.is_match(path))
    }
}

/// What a build reads, fingerprinted (`BuildInputs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildInputs {
    pub fingerprint: String,
    pub dev_fingerprint: String,
    pub variables: Vec<String>,
}

/// An image's working directory and its entries, read once when it was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub dir: String,
    pub entries: Vec<String>,
}

/// `S/build/<key>.inputs.json`, in a fixed key order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildRecord {
    pub fingerprint: String,
    #[serde(default)]
    pub dev_fingerprint: Option<String>,
    #[serde(default)]
    pub variables: Vec<String>,
    #[serde(default)]
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<App>,
}

pub fn record_file(state_dir: &Path, key: &str) -> std::path::PathBuf {
    state_dir.join("build").join(format!("{key}.inputs.json"))
}

pub fn read_record(state_dir: &Path, key: &str) -> Option<BuildRecord> {
    super::super::base::file::read_json(&record_file(state_dir, key))
}

/// What the build of a service reads, as it is on disk now.
pub fn build_inputs(service: &LocalService, build: &BuildSpec) -> BuildInputs {
    let context = Path::new(&build.context);
    // The whole context, .gitignore or not: an ignored file can still be copied into an image.
    let ignore = Ignore::with_options(
        context,
        IgnoreOptions {
            no_gitignore: true,
            ..Default::default()
        },
    );
    let all = manifest_of(
        context,
        &|path: &str, dir: bool| ignore.ignored(path, dir),
        None,
    );
    let dockerfile = build
        .dockerfile
        .clone()
        .unwrap_or_else(|| "Dockerfile".into());
    let read = |name: &str| {
        std::fs::read(context.join(name))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let ignore_file = if build.builder == Builder::Dockerfile {
        read(&format!("{dockerfile}.dockerignore")).or_else(|| read(".dockerignore"))
    } else {
        read(".dockerignore")
    };
    let own_ignore = format!("{dockerfile}.dockerignore");
    let left = context_excludes(
        ignore_file.as_deref(),
        &[dockerfile.as_str(), own_ignore.as_str()],
    );
    let manifest: BTreeMap<String, String> =
        all.into_iter().filter(|(path, _)| !left(path)).collect();
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for path in manifest.keys() {
        // Text a build could read a variable's name from; large files are not searched.
        let full = context.join(path);
        if std::fs::metadata(&full).is_ok_and(|m| m.len() <= 512 * 1024)
            && let Ok(bytes) = std::fs::read(&full)
        {
            files.insert(path.clone(), String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    let names: Vec<String> = service.env.keys().cloned().collect();
    let variables = build_variables(
        build.builder,
        build.dockerfile.as_deref(),
        build.build_command.as_deref(),
        &names,
        &files,
    );
    let values: Vec<(String, String)> = variables
        .iter()
        .map(|n| {
            (
                n.clone(),
                service
                    .env
                    .get(n)
                    .map(|e| e.value.clone())
                    .unwrap_or_default(),
            )
        })
        .collect();
    let builder = serde_json::to_value(build.builder).unwrap_or_default();
    let print = |digest: String| {
        let text = serde_json::json!([
            RAILPACK_VERSION,
            builder,
            build.dockerfile.clone().unwrap_or_default(),
            build.build_command.clone().unwrap_or_default(),
            build.tag,
            digest,
            values
        ])
        .to_string();
        super::super::base::hash::sha256_hex(text.as_bytes())
    };
    let forced: BTreeMap<String, String> = manifest
        .iter()
        .filter(|(p, _)| forces_build(p))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    BuildInputs {
        fingerprint: print(manifest_digest(&manifest)),
        dev_fingerprint: print(manifest_digest(&forced)),
        variables,
    }
}

/// What makes BuildKit run the steps that read secrets again, over the variables the build reads.
pub fn secrets_hash(service: &LocalService, variables: &[String]) -> String {
    let pairs: Vec<(String, String)> = variables
        .iter()
        .map(|n| {
            (
                n.clone(),
                service
                    .env
                    .get(n)
                    .map(|e| e.value.clone())
                    .unwrap_or_default(),
            )
        })
        .collect();
    super::super::base::hash::sha256_hex(
        serde_json::to_string(&pairs).unwrap_or_default().as_bytes(),
    )
}

/// The record of the image just made (or restamped), 2-space JSON and a newline.
pub fn remember_build(
    state_dir: &Path,
    service: &LocalService,
    build: &BuildSpec,
    inputs: &BuildInputs,
    image: &str,
    app: Option<App>,
) {
    let record = BuildRecord {
        fingerprint: inputs.fingerprint.clone(),
        dev_fingerprint: Some(inputs.dev_fingerprint.clone()),
        variables: inputs.variables.clone(),
        image: image.to_string(),
        start: build.start_command.clone(),
        service: service.name.clone(),
        context: build.context.clone(),
        app,
    };
    if let Ok(text) = serde_json::to_string_pretty(&record) {
        // Written whole, readable by its owner, and never through a link planted at its name. A record that cannot be
        // written means the next build runs again: nothing else depends on it.
        let _ = super::super::base::file::write_private(
            &record_file(state_dir, &service.key),
            format!("{text}\n"),
        );
    }
}

/// The facts read from `image` kept in the service's record, the
/// rest of it as it is, and only while the record is still of that image. Whether it was written.
pub fn keep_image_facts(state_dir: &Path, key: &str, image: &str, app: App) -> bool {
    let Some(mut record) = read_record(state_dir, key) else {
        return false;
    };
    if record.image != image {
        return false;
    }
    record.app = Some(app);
    match serde_json::to_string_pretty(&record) {
        Ok(text) => super::super::base::file::write_private(
            &record_file(state_dir, key),
            format!("{text}\n"),
        )
        .is_ok(),
        Err(_) => false,
    }
}

/// What the reuse decides from the record and the tree, before Docker is asked whether the image is still here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reuse {
    /// A build is due.
    Build,
    /// The recorded image, as it is.
    Image(String),
    /// The recorded image with a new start command stamped on it (Railpack only).
    Restamp { image: String, start: String },
}

/// The reuse decision's pure half.
pub fn reuse_verdict(
    record: Option<&BuildRecord>,
    inputs: Option<&BuildInputs>,
    build: &BuildSpec,
    dev: bool,
) -> Reuse {
    if !Path::new(&build.context).exists() {
        return Reuse::Build;
    }
    let (Some(record), Some(inputs)) = (record, inputs) else {
        return Reuse::Build;
    };
    let same = match (&record.dev_fingerprint, dev) {
        (Some(was), true) => *was == inputs.dev_fingerprint,
        _ => record.fingerprint == inputs.fingerprint,
    };
    if !same || record.image.is_empty() {
        return Reuse::Build;
    }
    if build.builder != Builder::Railpack
        || record.start.clone().unwrap_or_default()
            == build.start_command.clone().unwrap_or_default()
    {
        return Reuse::Image(record.image.clone());
    }
    match &build.start_command {
        Some(start) => Reuse::Restamp {
            image: record.image.clone(),
            start: start.clone(),
        },
        None => Reuse::Build,
    }
}

/// The digest a build's output says the frontend tag resolved to.
pub fn frontend_digest(output: &str) -> Option<String> {
    let pattern = format!(
        r"docker-image://{}@(sha256:[0-9a-f]{{64}})",
        regex::escape(RAILPACK_FRONTEND)
    );
    Regex::new(&pattern)
        .ok()?
        .captures(output)
        .map(|c| c[1].to_string())
}

/// `S/build/railpack-frontend.json`, `(version, digest)`, as the last build that resolved it wrote it.
pub fn known_frontend(build_dir: &Path) -> Option<(String, String)> {
    let said: serde_json::Value =
        super::super::base::file::read_json(&build_dir.join(FRONTEND_FILE))?;
    let field = |name: &str| {
        said.get(name)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    Some((field("version"), field("digest")))
}

/// By digest only when one is known for this version and the caller may use it (a re-apply).
pub fn frontend_ref(known: Option<(&str, &str)>, pinned: bool) -> String {
    static DIGEST: LazyLock<Regex> =
        LazyLock::new(|| super::super::base::pattern::compile(r"^sha256:[0-9a-f]{64}$"));
    match known {
        Some((version, digest))
            if pinned && version == RAILPACK_VERSION && DIGEST.is_match(digest) =>
        {
            format!("{RAILPACK_FRONTEND}@{digest}")
        }
        _ => RAILPACK_FRONTEND.to_string(),
    }
}

/// The restamp's Dockerfile, on stdin (`FROM <image>\nCMD [<start>]\n`).
pub fn restamp_dockerfile(image: &str, start: &str) -> String {
    format!(
        "FROM {image}\nCMD [{}]\n",
        serde_json::to_string(start).unwrap_or_default()
    )
}

/// The image the last build of this service made, and whether it is of the tree as it is
/// now (every file the build reads; in dev mode, `devCurrent`: nothing that forces a build changed). `None`: no record,
/// or the service does not build.
pub fn built_image(state_dir: &Path, service: &LocalService) -> Option<BuiltImage> {
    let build = service.build.as_ref()?;
    let record = read_record(state_dir, &service.key)?;
    if record.image.is_empty() {
        return None;
    }
    let inputs = build_inputs(service, build);
    let current = record.fingerprint == inputs.fingerprint;
    let dev_current = record
        .dev_fingerprint
        .as_ref()
        .map_or(current, |dev| *dev == inputs.dev_fingerprint);
    Some(BuiltImage {
        image: record.image,
        current,
        dev_current: Some(dev_current),
    })
}

/// A service's build record as a check reads it: the image built last, whether it was
/// built from the tree as it is (`current`), and whether nothing that forces a build changed since (`devCurrent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltImage {
    pub image: String,
    pub current: bool,
    pub dev_current: Option<bool>,
}

/// What [`image_of_tree`] is asked of one service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageAsk {
    pub name: String,
    pub builds: bool,
    pub code_here: bool,
    pub has_machine_id: bool,
    /// Why it does not build: the slice names an image for it (`--image`); otherwise its environment's deployed one.
    pub named: bool,
    /// Its source is mounted over the image (a dev server, a restart on edit).
    pub dev: bool,
    pub record: Option<BuiltImage>,
    pub probed: Option<String>,
}

/// Whether the image a check probed for a service is of the code in the workspace: the `image` row a check adds
/// for it, as `(ok, target, detail)`. `None`: no row. Pure.
pub fn image_of_tree(service: &ImageAsk) -> Option<(bool, String, String)> {
    let name = &service.name;
    let probed_or = |or: &str| service.probed.clone().unwrap_or_else(|| or.to_string());
    if !service.builds {
        if !service.code_here || !service.has_machine_id {
            return None;
        }
        let why = if service.named {
            "the slice names for it (--image)"
        } else {
            "its environment deployed"
        };
        return Some((
            false,
            probed_or("its image"),
            format!(
                "{name} runs {}, which {why}: it is not built from the code in this workspace, so nothing in this workspace was checked for {name}",
                probed_or("an image")
            ),
        ));
    }
    let Some(record) = &service.record else {
        return Some((
            false,
            probed_or("its image"),
            format!(
                "it cannot be told whether {} is built from the code in this workspace: there is no build record for {name}",
                probed_or("the image that was probed")
            ),
        ));
    };
    let Some(probed) = &service.probed else {
        return Some((
            false,
            record.image.clone(),
            format!(
                "it cannot be told which image of {name} was probed, so not whether it is built from the code in this workspace"
            ),
        ));
    };
    if service.dev && &record.image == probed && record.dev_current.unwrap_or(record.current) {
        return Some((true, probed.clone(), "the image its dev server runs on, with the workspace's source mounted over it: nothing that forces a build has changed since it was built".into()));
    }
    if !record.current {
        return Some((
            false,
            probed.clone(),
            format!(
                "{probed} was not built from the code in this workspace as it is now: the files its build reads have changed since ({} is the last build)",
                record.image
            ),
        ));
    }
    if &record.image != probed {
        return Some((
            false,
            probed.clone(),
            format!(
                "{probed} was probed, and the image built from the code in this workspace is {}",
                record.image
            ),
        ));
    }
    Some((true, probed.clone(), "built from the code in this workspace as it is (the build record's fingerprint is the tree's)".into()))
}

#[cfg(test)]
mod image_tests {
    use super::*;

    fn built(image: &str, current: bool, dev_current: Option<bool>) -> Option<BuiltImage> {
        Some(BuiltImage {
            image: image.into(),
            current,
            dev_current,
        })
    }

    /// "a check's image row: only an image recorded as built from the workspace's code as it is
    /// passes; a foreign image in a machine fails; what cannot be told fails"
    #[test]
    fn the_image_row() {
        let aaa = "local/sampleapp-api:aaa";
        let builds = |record: Option<BuiltImage>, probed: Option<&str>| ImageAsk {
            name: "api".into(),
            builds: true,
            code_here: true,
            has_machine_id: true,
            record,
            probed: probed.map(String::from),
            ..ImageAsk::default()
        };
        let deployed = |named: bool, probed: &str| ImageAsk {
            name: "api".into(),
            code_here: true,
            has_machine_id: true,
            named,
            probed: Some(probed.into()),
            ..ImageAsk::default()
        };
        // The verdict, and a word the detail must carry so the person is told why.
        let row = |case: &str, ask: ImageAsk, ok: bool, word: &str| {
            let (verdict, _, detail) = image_of_tree(&ask).unwrap();
            assert_eq!(verdict, ok, "{case}");
            assert!(detail.contains(word), "{case}: {detail}");
        };
        row(
            "of the tree",
            builds(built(aaa, true, None), Some(aaa)),
            true,
            "as it is",
        );
        row(
            "stale",
            builds(built(aaa, false, None), Some(aaa)),
            false,
            "changed",
        );
        let bbb = built("local/sampleapp-api:bbb", true, None);
        row("another build", builds(bbb, Some(aaa)), false, ":bbb");
        row(
            "no record",
            builds(None, Some(aaa)),
            false,
            "no build record",
        );
        row(
            "not probed",
            builds(built(aaa, true, None), None),
            false,
            "which image",
        );
        let bun = "oven/bun@sha256:3aa0";
        row("deployed", deployed(false, bun), false, bun);
        row(
            "named",
            deployed(true, "local/sampleapp-api:old"),
            false,
            "--image",
        );
        // No row: a service with no code here, or one outside a machine.
        let other = ImageAsk {
            name: "mailer".into(),
            has_machine_id: true,
            probed: Some("ghcr.io/x/y:1".into()),
            ..ImageAsk::default()
        };
        let outside = ImageAsk {
            has_machine_id: false,
            ..deployed(false, bun)
        };
        assert_eq!(
            (image_of_tree(&other), image_of_tree(&outside)),
            (None, None)
        );
    }

    /// "a service whose source is mounted over its image is of the tree while nothing that
    /// forces a build has changed; …" (its imageOfTree part)
    #[test]
    fn the_image_row_of_a_service_in_dev_mode() {
        let dev = ImageAsk {
            name: "api".into(),
            builds: true,
            code_here: true,
            has_machine_id: true,
            dev: true,
            probed: Some("local/sampleapp-api:aaa".into()),
            ..ImageAsk::default()
        };
        assert!(
            image_of_tree(&ImageAsk {
                record: built("local/sampleapp-api:aaa", false, Some(true)),
                ..dev.clone()
            })
            .unwrap()
            .0
        );
        assert!(
            !image_of_tree(&ImageAsk {
                record: built("local/sampleapp-api:aaa", false, Some(false)),
                ..dev.clone()
            })
            .unwrap()
            .0
        );
        assert!(
            !image_of_tree(&ImageAsk {
                dev: false,
                record: built("local/sampleapp-api:aaa", false, Some(true)),
                ..dev.clone()
            })
            .unwrap()
            .0,
            "on its image as built, the whole tree counts"
        );
        assert!(
            !image_of_tree(&ImageAsk {
                record: built("local/sampleapp-api:bbb", true, Some(true)),
                ..dev.clone()
            })
            .unwrap()
            .0,
            "another image than the recorded one"
        );
    }
}
