//! `read-in-sandbox`: read files whole or by line range, list files by glob,
//! or search their contents.
//!
//! Files are read over `/ws/files`. Listing and searching run one fixed
//! command over `/ws/exec` (the files bridge has no glob or search); the
//! caller's pattern reaches that command only as a quoted argument.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::{
    Args, Ctx, READ_TOOL, TargetDefaults, Tokens, ToolError, absolute, check_path, exclusive,
    in_dir, invalid, resolve_target, short, success, target_args,
};
use crate::controllers::sandbox_files::FilesError;
use crate::util::shell::shell_quote;

/// The most of one file an answer shows.
pub(super) const FILE_BYTES: usize = 256 * 1024;
/// Files larger than this are listed, not read whole.
pub(super) const READ_LIMIT: u64 = 16 * 1024 * 1024;
/// A NUL in this much of a file's start makes it binary.
const BINARY_SNIFF: usize = 8 * 1024;
const MAX_GLOB_PATHS: usize = 500;
const MAX_TEXT_CHARS: usize = 400;
/// The most search output read back from the sandbox.
const SEARCH_OUTPUT_BYTES: usize = 8_000_000;
/// How long a search runs in the sandbox before it is stopped and what it
/// found so far is the answer. Under the call's own wait.
pub(super) const SEARCH_SECS: u64 = 40;
/// How long a listing or a search may take before the call gives up on it.
const RUN_WAIT: Duration = Duration::from_secs(50);

pub(super) fn definition() -> Value {
    json!({
        "name": READ_TOOL,
        "title": "Read files in a sandbox",
        "description": "Read files from a sandbox, whole or by line range. Find files with `glob` (`src/**/*.ts`), or search their contents with `search` (a regular \
    expression, with lines around each match) under `search.path`, by default the glob's fixed leading directories or \
    else the root relative paths are under; in a git repository ignored files are left out. Binary files are listed \
    with their size, never shown. Files over 16 MiB are read by line range only. Relative paths and globs are under the \
    project checkout in /work when the sandbox has one, else under its working directory. Read-only: use this, not \
    exec-in-sandbox, to look around.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "sandbox": { "type": "string", "description": "The sandbox's id. Defaults to the active sandbox." },
                "environmentId": { "type": "string", "description": "The sandbox's environment, when it is not known here." },
                "paths": {
                    "type": "array", "minItems": 1, "maxItems": 20,
                    "items": { "anyOf": [
                        { "type": "string" },
                        { "type": "object", "properties": {
                            "path": { "type": "string" },
                            "from": { "type": "integer", "minimum": 1 },
                            "to": { "type": "integer", "minimum": 1 }
                          }, "required": ["path"], "additionalProperties": false }
                    ] },
                    "description": "Files to read, each a path or { path, from, to } (lines, 1-based)."
                },
                "glob": { "type": "string", "maxLength": 400, "description": "List files whose path matches: `**`, `*`, `?`, `{a,b}`." },
                "search": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "maxLength": 400, "description": "A regular expression, matched per line." },
                        "path": { "type": "string", "maxLength": 4096, "description": "Directory or file to search." },
                        "glob": { "type": "string", "maxLength": 400, "description": "Only files whose path matches." },
                        "context": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Lines before and after each match (default 0)." },
                        "max": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Most matches (default 100)." }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }
            },
            "additionalProperties": false
        },
        "outputSchema": super::output_schema(vec![
            json!({
                "type": "object",
                "properties": {
                    "sandbox": super::sandbox_schema(),
                    "files": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "lines": {
                                "type": "object",
                                "properties": {
                                    "from": { "type": "integer" },
                                    "to": { "type": "integer" },
                                    "total": { "type": "integer" }
                                },
                                "required": ["from", "to", "total"]
                            },
                            "content": { "type": "string" },
                            "truncated": { "type": "boolean" }
                        },
                        "required": ["path", "lines", "content", "truncated"]
                    } },
                    "binary": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "bytes": { "type": "integer" }
                        },
                        "required": ["path", "bytes"]
                    } },
                    "missing": { "type": "array", "items": { "type": "string" } },
                    "skipped": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "bytes": { "type": "integer" },
                            "why": { "type": "string" }
                        },
                        "required": ["path", "why"]
                    } }
                },
                "required": ["sandbox", "files", "binary", "missing"]
            }),
            json!({
                "type": "object",
                "properties": {
                    "sandbox": super::sandbox_schema(),
                    "glob": { "type": "string" },
                    "paths": { "type": "array", "items": {
                        "type": "object",
                        "properties": { "path": { "type": "string" }, "bytes": { "type": "integer" } },
                        "required": ["path", "bytes"]
                    } },
                    "more": { "type": "boolean" }
                },
                "required": ["sandbox", "glob", "paths", "more"]
            }),
            json!({
                "type": "object",
                "properties": {
                    "sandbox": super::sandbox_schema(),
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                    "matches": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "line": { "type": "integer" },
                            "text": { "type": "string" },
                            "before": { "type": "array", "items": { "type": "string" } },
                            "after": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["path", "line", "text", "before", "after"]
                    } },
                    "more": { "type": "boolean" }
                },
                "required": ["sandbox", "pattern", "matches", "more"]
            }),
        ]),
        "annotations": {
            "title": "Read files in a sandbox",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct PathAsk {
    pub path: String,
    pub from: Option<usize>,
    pub to: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct SearchAsk {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub context: usize,
    pub max: usize,
}

#[derive(Debug, PartialEq)]
pub(super) enum Mode {
    Paths(Vec<PathAsk>),
    Glob(String),
    Search(SearchAsk),
}

fn line_number(value: &Value, field: &str) -> Result<Option<usize>, ToolError> {
    match value {
        Value::Null => Ok(None),
        v => match v.as_u64() {
            Some(n) if n >= 1 => Ok(Some(n as usize)),
            _ => Err(invalid(field, "must be a line number from 1")),
        },
    }
}

fn parse_paths(value: Value) -> Result<Vec<PathAsk>, ToolError> {
    let Value::Array(items) = value else {
        return Err(invalid("paths", "must be a list"));
    };
    if items.is_empty() || items.len() > 20 {
        return Err(
            ToolError::arg("too_many_paths", "Give 1 to 20 paths per call.")
                .detail(json!({ "max": 20, "given": items.len() })),
        );
    }
    items
        .into_iter()
        .map(|item| {
            let ask = match item {
                Value::String(path) => PathAsk {
                    path,
                    from: None,
                    to: None,
                },
                Value::Object(mut map) => {
                    let path = match map.remove("path") {
                        Some(Value::String(p)) => p,
                        _ => return Err(invalid("paths[].path", "must be a string")),
                    };
                    let from =
                        line_number(map.get("from").unwrap_or(&Value::Null), "paths[].from")?;
                    let to = line_number(map.get("to").unwrap_or(&Value::Null), "paths[].to")?;
                    if let Some(extra) = map.keys().find(|k| *k != "from" && *k != "to") {
                        return Err(invalid("paths[]", &format!("has an unknown key `{extra}`")));
                    }
                    if let (Some(f), Some(t)) = (from, to)
                        && f > t
                    {
                        return Err(invalid("paths[].from", "must not be after `to`"));
                    }
                    PathAsk { path, from, to }
                }
                _ => return Err(invalid("paths[]", "must be a path or { path, from, to }")),
            };
            check_path("paths[].path", &ask.path)?;
            Ok(ask)
        })
        .collect()
}

fn parse_search(value: Value) -> Result<SearchAsk, ToolError> {
    let mut args = Args::of(Some(&value)).map_err(|_| invalid("search", "must be an object"))?;
    let pattern = args
        .string("pattern", 400)?
        .ok_or_else(|| invalid("search.pattern", "is required"))?;
    let path = args.string("path", 4096)?;
    let glob = args.string("glob", 400)?;
    let context = args.int("context", 0, 10)?.unwrap_or(0) as usize;
    let max = args.int("max", 1, 500)?.unwrap_or(100) as usize;
    args.finish()?;
    // Checked here so a bad pattern is refused before anything runs.
    if let Err(e) = Regex::new(&pattern) {
        return Err(ToolError::arg(
            "pattern_invalid",
            "The search pattern is not a valid regular expression.",
        )
        .detail(json!({ "pattern": pattern, "why": short(&e.to_string()) })));
    }
    Ok(SearchAsk {
        pattern,
        path,
        glob,
        context,
        max,
    })
}

pub(super) fn parse(
    arguments: Option<&Value>,
) -> Result<(Option<String>, Option<String>, Mode), ToolError> {
    let mut args = Args::of(arguments)?;
    let (sandbox, environment) = target_args(&mut args)?;
    let given: Vec<&str> = ["paths", "glob", "search"]
        .into_iter()
        .filter(|k| args.has(k))
        .collect();
    if given.len() != 1 {
        return Err(exclusive(&["paths", "glob", "search"]));
    }
    let mode = match given[0] {
        "paths" => Mode::Paths(parse_paths(args.raw("paths").unwrap_or_default())?),
        "glob" => {
            let glob = args.string("glob", 400)?.unwrap_or_default();
            check_path("glob", &glob)?;
            Mode::Glob(glob)
        }
        _ => Mode::Search(parse_search(args.raw("search").unwrap_or_default())?),
    };
    args.finish()?;
    Ok((sandbox, environment, mode))
}

pub(super) async fn call<T: Tokens>(
    ctx: &Ctx<'_, T>,
    arguments: Option<&Value>,
    defaults: &TargetDefaults,
) -> Result<Value, ToolError> {
    let (sandbox, environment, mode) = parse(arguments)?;
    let target = resolve_target(sandbox, environment, defaults)?;
    ctx.alive(&target, async {
        match mode {
            Mode::Paths(asks) => read_paths(ctx, &target, asks).await,
            Mode::Glob(glob) => list_glob(ctx, &target, &glob).await,
            Mode::Search(ask) => search(ctx, &target, &ask).await,
        }
    })
    .await
}

// ---- paths --------------------------------------------------------------------------------------------------

/// A file's text cut to the lines asked for, at most [`FILE_BYTES`].
#[derive(Debug, PartialEq)]
pub(super) struct Cut {
    pub content: String,
    pub from: usize,
    pub to: usize,
    pub total: usize,
    pub truncated: bool,
}

pub(super) fn cut_lines(text: &str, from: Option<usize>, to: Option<usize>) -> Cut {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    let from = from.unwrap_or(1).max(1);
    let last = to.unwrap_or(total).min(total);
    let mut content = String::new();
    let mut shown_to = from.saturating_sub(1);
    let mut truncated = false;
    if from <= last {
        for (at, line) in lines[from - 1..last].iter().enumerate() {
            if content.len() + line.len() > FILE_BYTES {
                truncated = true;
                if content.is_empty() {
                    // One line longer than the limit: its start, cut at a
                    // character boundary.
                    let mut end = FILE_BYTES;
                    while !line.is_char_boundary(end) {
                        end -= 1;
                    }
                    content.push_str(&line[..end]);
                    shown_to = from + at;
                }
                break;
            }
            content.push_str(line);
            shown_to = from + at;
        }
    }
    Cut {
        content,
        from,
        to: shown_to,
        total,
        truncated,
    }
}

/// Reads a file too large to fetch whole, in the sandbox: prints
/// `#<newlines> <ends with a newline 0|1> <text|binary>`, then (for
/// text) lines `$2` to `$3` (to the end when empty), at most one byte more
/// than an answer shows. `#unreadable` when it cannot be read.
const RANGE_SCRIPT: &str = r##"f=$1
a=$2
b=$3
[ -f "$f" ] && [ -r "$f" ] || { echo '#unreadable'; exit 0; }
n=$(wc -l < "$f" | tr -d ' ')
e=$(tail -c 1 < "$f" | wc -l | tr -d ' ')
s=$(head -c 8192 < "$f" | wc -c | tr -d ' ')
z=$(head -c 8192 < "$f" | tr -d '\000' | wc -c | tr -d ' ')
if [ "$z" != "$s" ]; then echo "#$n $e binary"; exit 0; fi
echo "#$n $e text"
if [ -n "$b" ]; then sed -n "${a},${b}p;${b}q" < "$f"; else sed -n "${a},\$p" < "$f"; fi | head -c LIMIT"##;

pub(super) fn range_command(path: &str, from: Option<usize>, to: Option<usize>) -> String {
    let script = RANGE_SCRIPT.replace("LIMIT", &(FILE_BYTES + 1).to_string());
    format!(
        "sh -c {} sh {} {} {}",
        shell_quote(&script),
        shell_quote(path),
        from.unwrap_or(1).max(1),
        shell_quote(&to.map(|t| t.to_string()).unwrap_or_default())
    )
}

#[derive(Debug, PartialEq)]
pub(super) enum Ranged {
    Text(Cut),
    Binary,
}

/// The answer from [`RANGE_SCRIPT`]'s output, for a file of `size` bytes
/// whose lines from `from` were asked for.
pub(super) fn parse_range_output(stdout: &str, size: u64, from: Option<usize>) -> Option<Ranged> {
    let (head, body) = stdout.split_once('\n').unwrap_or((stdout, ""));
    let mut words = head.strip_prefix('#')?.split_whitespace();
    let newlines: usize = words.next()?.parse().ok()?;
    let ends_with_newline = words.next()? == "1";
    let kind = words.next()?;
    if kind == "binary" {
        return Some(Ranged::Binary);
    }
    let total = newlines + usize::from(size > 0 && !ends_with_newline);
    let from = from.unwrap_or(1).max(1);
    let shown = cut_lines(body, None, None);
    Some(Ranged::Text(Cut {
        content: shown.content,
        from,
        to: from - 1 + shown.to,
        total,
        truncated: shown.truncated,
    }))
}

pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0)
}

async fn read_paths<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    asks: Vec<PathAsk>,
) -> Result<Value, ToolError> {
    let root = if asks.iter().any(|a| !a.path.starts_with('/')) {
        Some(ctx.root(target).await?)
    } else {
        None
    };
    let mut conn = ctx
        .open_files(
            target,
            crate::controllers::shell_token::ShellScope::FilesRead,
        )
        .await?;
    let (mut files, mut binary, mut missing, mut skipped) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let lost = |e: anyhow::Error| {
        ToolError::new(
            "connection_lost",
            "platform",
            format!(
                "The connection to the sandbox failed: {}",
                short(&format!("{e:#}"))
            ),
        )
        .retryable()
    };
    for ask in asks {
        let at = absolute(root.as_deref().unwrap_or("/"), &ask.path);
        let entry = match conn.stat(&at).await {
            Ok(entry) => entry,
            Err(FilesError::NotFound(_)) => {
                missing.push(json!(ask.path));
                continue;
            }
            Err(FilesError::Remote(why)) => {
                skipped.push(json!({ "path": ask.path, "why": short(&why) }));
                continue;
            }
            Err(FilesError::Transport(e)) => return Err(lost(e)),
        };
        if entry.is_dir {
            skipped.push(json!({ "path": ask.path, "why": "a directory" }));
            continue;
        }
        if entry.size > READ_LIMIT {
            if ask.from.is_none() && ask.to.is_none() {
                skipped.push(json!({
                    "path": ask.path,
                    "bytes": entry.size,
                    "why": "too large to read whole: read it by line range"
                }));
                continue;
            }
            // Cut in the sandbox: only the lines asked for come back.
            let captured = ctx
                .run_short(
                    target,
                    range_command(&at, ask.from, ask.to),
                    FILE_BYTES + 4096,
                    RUN_WAIT,
                )
                .await?;
            match parse_range_output(&captured.stdout.text(), entry.size, ask.from) {
                Some(Ranged::Text(cut)) => files.push(json!({
                    "path": ask.path,
                    "lines": { "from": cut.from, "to": cut.to, "total": cut.total },
                    "content": cut.content,
                    "truncated": cut.truncated,
                })),
                Some(Ranged::Binary) => {
                    binary.push(json!({ "path": ask.path, "bytes": entry.size }));
                }
                None => skipped.push(json!({ "path": ask.path, "why": "could not be read" })),
            }
            continue;
        }
        let bytes = match conn.read_all(&at, entry.size).await {
            Ok(bytes) => bytes,
            Err(FilesError::NotFound(_)) => {
                missing.push(json!(ask.path));
                continue;
            }
            Err(FilesError::Remote(why)) => {
                skipped.push(json!({ "path": ask.path, "why": short(&why) }));
                continue;
            }
            Err(FilesError::Transport(e)) => return Err(lost(e)),
        };
        if is_binary(&bytes) {
            binary.push(json!({ "path": ask.path, "bytes": bytes.len() }));
            continue;
        }
        let cut = cut_lines(&String::from_utf8_lossy(&bytes), ask.from, ask.to);
        files.push(json!({
            "path": ask.path,
            "lines": { "from": cut.from, "to": cut.to, "total": cut.total },
            "content": cut.content,
            "truncated": cut.truncated,
        }));
    }
    conn.close().await;

    let mut said = Vec::new();
    match files.as_slice() {
        [] => {}
        [one] => said.push(format!(
            "Read 1 file ({}, lines {}-{} of {}).",
            one["path"].as_str().unwrap_or_default(),
            one["lines"]["from"],
            one["lines"]["to"],
            one["lines"]["total"]
        )),
        many => said.push(format!("Read {} files.", many.len())),
    }
    for b in &binary {
        said.push(format!(
            "{} is binary ({} bytes), not shown.",
            b["path"].as_str().unwrap_or_default(),
            b["bytes"]
        ));
    }
    if !missing.is_empty() {
        said.push(format!("{} not found.", missing.len()));
    }
    if !skipped.is_empty() {
        said.push(format!("{} not read.", skipped.len()));
    }
    let mut out = json!({
        "sandbox": target.summary(),
        "files": files,
        "binary": binary,
        "missing": missing,
    });
    if !skipped.is_empty() {
        out["skipped"] = json!(skipped);
    }
    let text = if said.is_empty() {
        "Nothing read.".to_string()
    } else {
        said.join(" ")
    };
    Ok(success(text, out))
}

// ---- glob ---------------------------------------------------------------------------------------------------

/// A workspace-relative glob as an anchored regular expression that both POSIX
/// ERE (`grep -E`) and Rust's `regex` read the same way: `**/` any directories,
/// `**` anything, `*` and `?` within one path segment, `{a,b}` either.
/// Everything else is literal.
pub(super) fn glob_to_regex(glob: &str) -> String {
    let glob = glob.trim_start_matches("./").trim_start_matches('/');
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from("^");
    let mut in_braces = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    out.push_str("(.*/)?");
                    i += 3;
                } else {
                    out.push_str(".*");
                    i += 2;
                }
                continue;
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '{' if !in_braces && chars[i..].contains(&'}') => {
                in_braces = true;
                out.push('(');
            }
            '}' if in_braces => {
                in_braces = false;
                out.push(')');
            }
            ',' if in_braces => out.push('|'),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '\\' | '[' | ']' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out.push('$');
    out
}

/// The directories a glob starts with before its first wildcard (`src/app`
/// for `src/app/**/*.ts`), or `.`: where a listing or search need look, so
/// neither walks the whole filesystem from a working directory of `/`.
pub(super) fn glob_root(glob: &str) -> String {
    let glob = glob.trim_start_matches("./").trim_start_matches('/');
    let mut segments: Vec<&str> = glob.split('/').collect();
    segments.pop();
    let fixed: Vec<&str> = segments
        .into_iter()
        .take_while(|s| {
            !s.is_empty() && !s.contains(['*', '?', '{', '}', '[', ']']) && *s != "." && *s != ".."
        })
        .collect();
    if fixed.is_empty() {
        ".".to_string()
    } else {
        fixed.join("/")
    }
}

/// Lists the files under `$2` (git's view in a repository, so ignored files
/// are left out; otherwise every file but `.git`), keeps those matching `$1`,
/// and prints `<bytes>\t<path>` for the first 501, sorted.
const GLOB_SCRIPT: &str = r#"set -f
{ if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then git -c core.quotepath=off ls-files -co --exclude-standard -- "$2"; elif [ -e "$2" ]; then find "$2" -type f ! -path '*/.git/*' | sed 's|^\./||'; fi; } | grep -E -- "$1" | LC_ALL=C sort -u | head -n 501 | while IFS= read -r f; do if [ -f "$f" ]; then printf '%s\t%s\n' "$(wc -c < "$f" | tr -d ' ')" "$f"; fi; done"#;

pub(super) fn glob_command(glob: &str) -> String {
    format!(
        "sh -c {} sh {} {}",
        shell_quote(GLOB_SCRIPT),
        shell_quote(&glob_to_regex(glob)),
        shell_quote(&glob_root(glob))
    )
}

pub(super) fn parse_glob_output(stdout: &str) -> (Vec<Value>, bool) {
    let mut paths: Vec<Value> = stdout
        .lines()
        .filter_map(|line| {
            let (bytes, path) = line.split_once('\t')?;
            Some(json!({ "path": path, "bytes": bytes.trim().parse::<u64>().ok()? }))
        })
        .collect();
    let more = paths.len() > MAX_GLOB_PATHS;
    paths.truncate(MAX_GLOB_PATHS);
    (paths, more)
}

/// Where a listing or search runs: `/` for an absolute glob, else the root
/// relative paths resolve under.
async fn run_dir<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    absolute: bool,
) -> Result<String, ToolError> {
    if absolute {
        Ok("/".to_string())
    } else {
        ctx.root(target).await
    }
}

async fn list_glob<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    glob: &str,
) -> Result<Value, ToolError> {
    let dir = run_dir(ctx, target, glob.starts_with('/')).await?;
    let captured = ctx
        .run_short(
            target,
            in_dir(&dir, &glob_command(glob)),
            4_000_000,
            RUN_WAIT,
        )
        .await?;
    let (paths, more) = parse_glob_output(&captured.stdout.text());
    let text = match (paths.len(), more) {
        (0, _) => format!("No files match {glob}."),
        (n, false) => format!("{n} file{} match {glob}.", if n == 1 { "" } else { "s" }),
        (n, true) => format!("More than {n} files match {glob}; narrow the glob."),
    };
    Ok(success(
        text,
        json!({ "sandbox": target.summary(), "glob": glob, "paths": paths, "more": more }),
    ))
}

// ---- search -------------------------------------------------------------------------------------------------

/// Searches `$3` with `rg --json` when the sandbox has it (it honours
/// `.gitignore` itself), else with `grep` over git's file list in a
/// repository, else over the tree. The first line says which (`#missing`
/// when `$3` does not exist); `#done` last says it ran to its end. `$1` is
/// the pattern, `$2` the context lines, `$4` the seconds it may run.
///
/// The search runs in a process group of its own (its output capped by a
/// `head` outside it, so what it found survives), and a watchdog KILLs that
/// whole group when the time is up, or as soon as this script is gone (a
/// cancelled call): nothing of it outlives the call. Not
/// `timeout`, which some sandboxes have in a version that signals only its
/// child (uutils coreutils), leaving `rg` running. From `/`, `rg` stays on that one
/// filesystem, so it never blocks on files like `/sys/kernel/tracing/trace_pipe`
/// that never end.
const SEARCH_SCRIPT: &str = r##"set -f
[ -e "$3" ] || { echo '#missing'; exit 0; }
x=
[ "$(cd -- "$3" 2>/dev/null && pwd -P)" = / ] && x=--one-file-system
s='echo $$ > "$5"; if command -v rg >/dev/null 2>&1; then echo "#rg"; rg ${4:+"$4"} --json -C "$2" -e "$1" -- "$3"; elif git rev-parse --is-inside-work-tree >/dev/null 2>&1; then echo "#grep"; git -c core.quotepath=off ls-files -co --exclude-standard -z -- "$3" | xargs -0 -r grep -nHIEs -Z -C "$2" -e "$1" --; else echo "#grep"; grep -rnHIEs -Z -C "$2" --exclude-dir=.git -e "$1" -- "$3"; fi; echo "#done"'
o=$(mktemp) || exit 1
if command -v setsid >/dev/null 2>&1; then ( setsid sh -c "$s" sh "$1" "$2" "$3" "$x" "$o.g" </dev/null | head -c 8000000 > "$o" ) & else ( set -m 2>/dev/null; sh -c "$s" sh "$1" "$2" "$3" "$x" "$o.g" </dev/null | head -c 8000000 > "$o" ) & fi
p=$!
( i=0; while kill -0 "$p" 2>/dev/null; do if [ "$i" -ge "$4" ] || ! kill -0 $$ 2>/dev/null; then read -r g < "$o.g" && kill -KILL -"$g"; kill -0 $$ 2>/dev/null || rm -f "$o" "$o.g"; exit 0; fi; sleep 1; i=$((i+1)); done ) >/dev/null 2>&1 &
wait "$p"
read -r g < "$o.g" 2>/dev/null && kill -KILL -"$g" 2>/dev/null
cat "$o"
rm -f "$o" "$o.g""##;

/// Where a search looks: the path asked, else the glob's fixed directories,
/// else the working directory.
pub(super) fn search_root(ask: &SearchAsk) -> String {
    match (&ask.path, &ask.glob) {
        (Some(path), _) => path.clone(),
        (None, Some(glob)) => glob_root(glob),
        (None, None) => ".".to_string(),
    }
}

pub(super) fn search_command(ask: &SearchAsk) -> String {
    format!(
        "sh -c {} sh {} {} {} {SEARCH_SECS}",
        shell_quote(SEARCH_SCRIPT),
        shell_quote(&ask.pattern),
        ask.context,
        shell_quote(&search_root(ask))
    )
}

/// One line the search printed: a match or a line of context around one.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Hit {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub is_match: bool,
}

fn clean_path(path: &str) -> String {
    path.strip_prefix("./").unwrap_or(path).to_string()
}

fn rg_text(value: &Value) -> Option<String> {
    value
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            use base64::Engine;
            let bytes = value.get("bytes").and_then(Value::as_str)?;
            let raw = base64::engine::general_purpose::STANDARD
                .decode(bytes)
                .ok()?;
            Some(String::from_utf8_lossy(&raw).into_owned())
        })
}

/// Read the search's output (either form) into hits, in the order printed.
pub(super) fn parse_search_output(stdout: &str) -> Vec<Hit> {
    let mut lines = stdout.lines();
    let rg = match lines.next() {
        Some("#rg") => true,
        Some("#grep") => false,
        _ => return Vec::new(),
    };
    let mut hits = Vec::new();
    for line in lines {
        if rg {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = event.get("type").and_then(Value::as_str);
            let is_match = match kind {
                Some("match") => true,
                Some("context") => false,
                _ => continue,
            };
            let data = &event["data"];
            let (Some(path), Some(text), Some(number)) = (
                rg_text(&data["path"]),
                rg_text(&data["lines"]),
                data["line_number"].as_u64(),
            ) else {
                continue;
            };
            hits.push(Hit {
                path: clean_path(&path),
                line: number as usize,
                text: text.trim_end_matches(['\n', '\r']).to_string(),
                is_match,
            });
        } else {
            // `<path>\0<line>:<text>` for a match, `<path>\0<line>-<text>` for
            // context; `--` between groups.
            let Some((path, rest)) = line.split_once('\0') else {
                continue;
            };
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            let Ok(number) = rest[..digits].parse::<usize>() else {
                continue;
            };
            let is_match = match rest[digits..].chars().next() {
                Some(':') => true,
                Some('-') => false,
                _ => continue,
            };
            hits.push(Hit {
                path: clean_path(path),
                line: number,
                text: rest[digits + 1..].trim_end_matches('\r').to_string(),
                is_match,
            });
        }
    }
    hits
}

fn cap_text(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        text.to_string()
    } else {
        text.chars().take(MAX_TEXT_CHARS).collect()
    }
}

/// Matches with the lines around each, only in files `glob` keeps, at most
/// `max`. `more` when there were more.
pub(super) fn assemble_matches(
    hits: &[Hit],
    glob: Option<&str>,
    context: usize,
    max: usize,
) -> (Vec<Value>, bool) {
    let keep = glob.and_then(|g| Regex::new(&glob_to_regex(g)).ok());
    let mut by_path: HashMap<&str, BTreeMap<usize, &str>> = HashMap::new();
    for hit in hits {
        by_path
            .entry(hit.path.as_str())
            .or_default()
            .insert(hit.line, hit.text.as_str());
    }
    let mut matches = Vec::new();
    let mut more = false;
    for hit in hits.iter().filter(|h| h.is_match) {
        if keep.as_ref().is_some_and(|k| !k.is_match(&hit.path)) {
            continue;
        }
        if matches.len() == max {
            more = true;
            break;
        }
        let lines = &by_path[hit.path.as_str()];
        let before: Vec<String> = lines
            .range(hit.line.saturating_sub(context)..hit.line)
            .map(|(_, t)| cap_text(t))
            .collect();
        let after: Vec<String> = lines
            .range(hit.line + 1..hit.line + 1 + context)
            .map(|(_, t)| cap_text(t))
            .collect();
        matches.push(json!({
            "path": hit.path,
            "line": hit.line,
            "text": cap_text(&hit.text),
            "before": before,
            "after": after,
        }));
    }
    (matches, more)
}

async fn search<T: Tokens>(
    ctx: &Ctx<'_, T>,
    target: &super::Target,
    ask: &SearchAsk,
) -> Result<Value, ToolError> {
    let absolute_glob =
        ask.path.is_none() && ask.glob.as_deref().is_some_and(|g| g.starts_with('/'));
    let dir = run_dir(ctx, target, absolute_glob).await?;
    let captured = ctx
        .run_short(
            target,
            in_dir(&dir, &search_command(ask)),
            SEARCH_OUTPUT_BYTES + 1024,
            RUN_WAIT,
        )
        .await?;
    let stdout = captured.stdout.text();
    if stdout.lines().next() == Some("#missing") {
        let path = search_root(ask);
        return Err(
            ToolError::arg("not_found", format!("Nothing to search at {path}."))
                .detail(json!({ "path": path })),
        );
    }
    let hits = parse_search_output(&stdout);
    let cut_short = stdout.len() >= SEARCH_OUTPUT_BYTES;
    // No `#done`: the time limit stopped it before it ran to its end.
    let stopped = !cut_short && !stdout.lines().any(|l| l == "#done");
    if hits.is_empty() && !stopped {
        let why = captured.stderr.text();
        if !why.trim().is_empty() {
            return Err(ToolError::arg(
                "pattern_invalid",
                "The search could not run with this pattern.",
            )
            .detail(json!({ "pattern": ask.pattern, "why": short(&why) })));
        }
    }
    let (matches, capped) = assemble_matches(&hits, ask.glob.as_deref(), ask.context, ask.max);
    let more = capped || cut_short || stopped;
    let files = matches
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();
    let mut text = match matches.len() {
        0 if stopped => format!("No matches for {} yet.", ask.pattern),
        0 => format!("No matches for {}.", ask.pattern),
        n => format!(
            "{n}{} match{} for {} in {files} file{}.{}",
            if more { "+" } else { "" },
            if n == 1 { "" } else { "es" },
            ask.pattern,
            if files == 1 { "" } else { "s" },
            if capped || cut_short {
                " More matched than shown: narrow the search."
            } else {
                ""
            }
        ),
    };
    if stopped {
        text.push_str(&format!(
            " The search stopped after {SEARCH_SECS} s: give a narrower `path`."
        ));
    }
    Ok(success(
        text,
        json!({ "sandbox": target.summary(), "pattern": ask.pattern, "path": search_root(ask), "matches": matches, "more": more }),
    ))
}
