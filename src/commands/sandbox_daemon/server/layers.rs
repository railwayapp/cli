//! The engine's areas reach only down their layers: base, plan, runtime, workspace, checks, lifecycle, status,
//! server. Rust's visibility keeps `Ctx` inside `server/`, but it cannot stop one area from naming a sibling's `pub`
//! item, so this test reads the engine's own source and fails on every path that names an area above its own.

use std::path::{Path, PathBuf};

/// Each layer and the engine's top-level modules in it, lowest first.
const LAYERS: &[(&str, &[&str])] = &[
    ("base", &["base", "types", "names", "words"]),
    (
        "plan",
        &[
            "plan",
            "planlocal",
            "railway_file",
            "propose",
            "startcommand",
        ],
    ),
    (
        "runtime",
        &["stack", "compose", "docker", "tools", "machine", "up"],
    ),
    ("workspace", &["devmode", "files", "detect", "run", "git"]),
    ("checks", &["checks", "probes", "standing"]),
    ("lifecycle", &["lifecycle"]),
    (
        "status",
        &["state", "feed", "hosted", "router_log", "publish"],
    ),
    ("server", &["server"]),
];

/// The only upward paths allowed, all in test code: the runtime's test stacks plan with the workspace's annotator and
/// publish through the status's publisher, as the server hands both to the real stack (`install_for`).
const TEST_ONLY: &[(&str, &str)] = &[
    ("stack/tests.rs", "devmode::dev_plan::annotate_plan"),
    ("stack/tests.rs", "server::StatusPublish"),
    ("up.rs", "devmode::dev_plan::annotate_plan"),
    ("up.rs", "server::StatusPublish"),
    ("stack/fallback.rs", "devmode::dev_plan::annotate_plan"),
];

fn layer_of(top: &str) -> Option<usize> {
    LAYERS
        .iter()
        .position(|(_, modules)| modules.contains(&top))
}

#[test]
fn areas_only_reach_down() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/sandbox_daemon");
    let mut files = Vec::new();
    collect(&root, &mut files);
    let mut faults = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let mut module: Vec<String> = rel
            .trim_end_matches(".rs")
            .split('/')
            .map(str::to_string)
            .collect();
        if module.last().is_some_and(|last| last == "mod") {
            module.pop();
        }
        let Some(top) = module.first().cloned() else {
            continue; // mod.rs of the engine: the CLI's face, above every area
        };
        let from =
            layer_of(&top).unwrap_or_else(|| panic!("{rel}: `{top}` is in no layer of LAYERS"));
        let source = blank_comments_and_literals(&std::fs::read_to_string(&file).unwrap());
        for (line, path) in reaches(&source, &module) {
            let Some(target) = path.split("::").next() else {
                continue;
            };
            let Some(to) = layer_of(target) else {
                faults.push(format!("{rel}:{line}: `{target}` is in no layer of LAYERS"));
                continue;
            };
            let allowed = TEST_ONLY
                .iter()
                .any(|(f, p)| *f == rel && path.starts_with(p));
            if to > from && !allowed {
                faults.push(format!(
                    "{rel}:{line}: {} reaches up to {path} ({})",
                    LAYERS[from].0, LAYERS[to].0
                ));
            }
        }
    }
    assert!(
        faults.is_empty(),
        "paths that reach up a layer:\n{}",
        faults.join("\n")
    );
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// Every path into the engine that `source` (of the module `module`) names, with its line: `super::…` chains that
/// climb to the engine's root, and `crate::commands::sandbox_daemon::…`; a `{…}` group gives one path per member.
/// Each path is said from the engine's root (`devmode::dev_plan::annotate_plan`).
fn reaches(source: &str, module: &[String]) -> Vec<(usize, String)> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    // The inline modules open at each point (`mod tests {`), with the depth of braces they opened at.
    let mut inline: Vec<(String, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &source[i..];
        let boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b':');
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if inline.last().is_some_and(|(_, at)| *at == depth) {
                    inline.pop();
                }
            }
            _ => {}
        }
        if boundary && rest.starts_with("mod ") {
            let name: String = rest[4..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if rest[4 + name.len()..].trim_start().starts_with('{') {
                inline.push((name, depth));
            }
        }
        let climbed = if boundary && rest.starts_with("crate::commands::sandbox_daemon::") {
            Some((Vec::new(), "crate::commands::sandbox_daemon::".len()))
        } else if boundary && rest.starts_with("super::") {
            let mut here: Vec<String> = module.to_vec();
            here.extend(inline.iter().map(|(name, _)| name.clone()));
            let mut at = 0;
            while source[i + at..].starts_with("super::") {
                here.pop();
                at += "super::".len();
            }
            Some((here, at))
        } else {
            None
        };
        if let Some((base, at)) = climbed {
            let line = source[..i].matches('\n').count() + 1;
            if base.is_empty() {
                for path in members(&source[i + at..]) {
                    out.push((line, path));
                }
            }
            i += at;
            continue;
        }
        i += 1;
    }
    out
}

/// The paths a `use`-tree or a path names from where it starts: `a::b::c`, or each member of `a::{b, c::d}`.
fn members(text: &str) -> Vec<String> {
    let head: String = text
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
        .collect();
    let head = head.trim_end_matches(':').to_string();
    let after = &text[head.len()..].trim_start_matches(':');
    if !after.starts_with('{') {
        return if head.is_empty() {
            Vec::new()
        } else {
            vec![head]
        };
    }
    let mut level = 0;
    let mut end = 0;
    for (k, c) in after.char_indices() {
        match c {
            '{' => level += 1,
            '}' => {
                level -= 1;
                if level == 0 {
                    end = k;
                    break;
                }
            }
            _ => {}
        }
    }
    let inner = &after[1..end];
    let mut out = Vec::new();
    let mut level = 0;
    let mut start = 0;
    for (k, c) in inner
        .char_indices()
        .chain(std::iter::once((inner.len(), ',')))
    {
        match c {
            '{' => level += 1,
            '}' => level -= 1,
            ',' if level == 0 => {
                let member = inner[start..k].trim();
                if !member.is_empty() && member != "self" {
                    for path in members(member) {
                        out.push(if head.is_empty() {
                            path
                        } else {
                            format!("{head}::{path}")
                        });
                    }
                }
                start = k + 1;
            }
            _ => {}
        }
    }
    out
}

/// The source with comments, strings and character literals blanked (newlines kept), so no word in them is read as a
/// path.
fn blank_comments_and_literals(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = chars.clone();
    let blank = |out: &mut Vec<char>, from: usize, to: usize| {
        for c in out.iter_mut().take(to.min(chars.len())).skip(from) {
            if *c != '\n' {
                *c = ' ';
            }
        }
    };
    let starts = |at: usize, s: &str| {
        s.chars()
            .enumerate()
            .all(|(k, c)| chars.get(at + k) == Some(&c))
    };
    let mut i = 0;
    while i < chars.len() {
        let word_before = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        if starts(i, "//") {
            let end = (i..chars.len())
                .find(|&k| chars[k] == '\n')
                .unwrap_or(chars.len());
            blank(&mut out, i, end);
            i = end;
        } else if starts(i, "/*") {
            let end = (i + 2..chars.len())
                .find(|&k| starts(k, "*/"))
                .map_or(chars.len(), |k| k + 2);
            blank(&mut out, i, end);
            i = end;
        } else if chars[i] == 'r' && !word_before && (starts(i + 1, "\"") || starts(i + 1, "#")) {
            let hashes = (i + 1..chars.len())
                .take_while(|&k| chars[k] == '#')
                .count();
            if chars.get(i + 1 + hashes) != Some(&'"') {
                i += 1;
                continue;
            }
            let close: String = std::iter::once('"')
                .chain(std::iter::repeat_n('#', hashes))
                .collect();
            let from = i + 2 + hashes;
            let end = (from..chars.len())
                .find(|&k| starts(k, &close))
                .map_or(chars.len(), |k| k + close.len());
            blank(&mut out, i, end);
            i = end;
        } else if chars[i] == '"' {
            let mut k = i + 1;
            while k < chars.len() && chars[k] != '"' {
                k += if chars[k] == '\\' { 2 } else { 1 };
            }
            blank(&mut out, i, k + 1);
            i = k + 1;
        } else if chars[i] == '\'' {
            // A character literal ('x', '\n', '\u{..}'), not a lifetime ('a).
            let end = if chars.get(i + 1) == Some(&'\\') {
                (i + 2..chars.len())
                    .find(|&k| chars[k] == '\'')
                    .map(|k| k + 1)
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 3)
            } else {
                None
            };
            match end {
                Some(end) => {
                    blank(&mut out, i, end);
                    i = end;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    out.into_iter().collect()
}
