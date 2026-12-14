//! A repository with no Railway file, or an empty folder: what it implies should run, and the file that declares it.
//!
//! `propose` reads what the repository holds (package manifests, Dockerfiles, compose files, workspaces, start
//! scripts, the environment names the code reads) and returns the services and databases it implies, the Railway
//! file that declares them, and what it could not tell. It reads files only: nothing is run, installed or written.
//! `write_proposal` writes that file, and nothing else, when asked.
//!
//! The route is `POST /propose` (`propose_route`): body `{ write?: boolean, asked?: "plan" | "up" | "status" }`,
//! reply `{ where, proposal, file, said, written?, left? }`.
//!
//! Order: a directory's entries, the directories with a manifest and the imports are sorted bytewise on the name
//! (so `A`-`Z` before `_` before `a`-`z`; non-ASCII after ASCII, by UTF-8 bytes). `\b` and `\d` are ASCII (spelt
//! out in the patterns); `m`-flag patterns treat `\r` as a line end (`(?mR)`).

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::Result;
use indexmap::IndexMap;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use super::base::{paths::Paths, pattern::compile, reply::Reply};

// ---- the shapes ---------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DataKind {
    Postgres,
    Redis,
    Mysql,
    Mongo,
}

impl DataKind {
    /// `Object.keys(DATA)`: the order every rule is tried in.
    pub const ALL: [DataKind; 4] = [
        DataKind::Postgres,
        DataKind::Redis,
        DataKind::Mysql,
        DataKind::Mongo,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            DataKind::Postgres => "postgres",
            DataKind::Redis => "redis",
            DataKind::Mysql => "mysql",
            DataKind::Mongo => "mongo",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Builder {
    Dockerfile,
    Node,
    Python,
    Go,
    Rust,
    Ruby,
}

impl Builder {
    pub fn as_str(self) -> &'static str {
        match self {
            Builder::Dockerfile => "dockerfile",
            Builder::Node => "node",
            Builder::Python => "python",
            Builder::Go => "go",
            Builder::Rust => "rust",
            Builder::Ruby => "ruby",
        }
    }
}

/// A service a proposal declares. `healthcheck` is serialised last.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposedService {
    pub name: String,
    /// Its directory, from the repository's top; "" for the top itself.
    pub root: String,
    pub builder: Builder,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// Variable name -> the TypeScript expression that sets it.
    pub env: IndexMap<String, String>,
    /// How each part was read, for the answer.
    pub why: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposedData {
    pub kind: DataKind,
    pub name: String,
    pub why: String,
}

/// What a repository implies: its services and databases, the file that declares them, and what was not clear.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub root: String,
    /// Nothing here to run: no manifest and no source file.
    pub empty: bool,
    pub name: String,
    pub services: Vec<ProposedService>,
    pub data: Vec<ProposedData>,
    /// What the repository does not say, each as one sentence the agent can act on.
    pub unknown: Vec<String>,
    /// The Railway file that declares the above; "" when there is no service to declare.
    pub file: String,
    /// True when the repository's own node_modules holds the `railway` package (else the tools lend theirs).
    pub owns_package: bool,
}

// ---- the rules ----------------------------------------------------------------------------------------------------

const SKIP: [&str; 15] = [
    "node_modules",
    ".git",
    ".railway",
    "dist",
    "build",
    "out",
    ".next",
    "vendor",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "coverage",
    ".turbo",
    ".cache",
];
const MANIFESTS: [&str; 7] = [
    "package.json",
    "Dockerfile",
    "requirements.txt",
    "pyproject.toml",
    "go.mod",
    "Cargo.toml",
    "Gemfile",
];
const HEALTH_PATHS: [&str; 7] = [
    "/health",
    "/healthz",
    "/api/health",
    "/healthcheck",
    "/health-check",
    "/ready",
    "/ping",
];
const RUNTIMES: [&str; 12] = [
    "node", "bun", "deno", "tsx", "ts-node", "python", "python3", "uvicorn", "gunicorn", "ruby",
    "php", "java",
];
const NODE_MAINS: [&str; 10] = [
    "server.js",
    "index.js",
    "app.js",
    "main.js",
    "src/index.js",
    "src/server.js",
    "src/index.ts",
    "src/server.ts",
    "server.ts",
    "index.ts",
];
const PYTHON_MAINS: [&str; 5] = ["main.py", "app.py", "server.py", "manage.py", "src/main.py"];

/// A regular expression built at run time from a service's name (made of `A`-`Z`, `0`-`9` and `_`): one that does
/// not compile matches nothing.
fn named(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

static SOURCE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"\.(?:[cm]?[jt]sx?|py|go|rb|rs|php|java|kt|cs|ex|exs)$"));
static LISTENS: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"createServer\(|\.listen\(|express\(\)|fastify\(|new Hono\(|Bun\.serve\(|Deno\.serve\(|Flask\(|FastAPI\(|uvicorn|gunicorn|HTTPServer\(|http\.ListenAndServe|gin\.(?:Default|New)\(|axum::|actix_web|Sinatra|WEBrick|"next"|"vite"|"astro"|"@remix-run|"nuxt"|"@sveltejs/kit""#,
    )
});
static NOT_THE_PERSONS: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:PORT|HOST|HOSTNAME|NODE_ENV|CI|DEBUG|LOG_LEVEL|TZ|HOME|PATH|PWD|USER|LANG|TERM|NODE_OPTIONS|RAILWAY_.+|npm_.+|VERCEL.*|PYTHON.+)$",
    )
});
static OWN_FILE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?:^|/)(?:Dockerfile|\.env\.example|\.env\.sample|Procfile)$"));
static COMPOSE_FILE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?:^|/)(?:docker-)?compose(?:\.[a-z]+)?\.ya?ml$"));

/// One kind of database: its resource name, the dependencies and variables that say it, the variable it sets,
/// and the images of a compose file that run it (`DATA`).
struct DataRule {
    name: &'static str,
    deps: Regex,
    reads: &'static [&'static str],
    out: &'static str,
    compose: Regex,
}

static DATA: LazyLock<[DataRule; 4]> = LazyLock::new(|| {
    [
        DataRule {
            name: "db",
            deps: compile(
                r"^(?:pg|postgres|pg-promise|psycopg|psycopg2|psycopg2-binary|asyncpg|github\.com/lib/pq|github\.com/jackc/pgx.*|sqlx-postgres|tokio-postgres)$",
            ),
            reads: &["DATABASE_URL", "POSTGRES_URL", "POSTGRESQL_URL", "PG_URL"],
            out: "DATABASE_URL",
            compose: compile(
                r"^(?:postgres|postgis/postgis|pgvector/pgvector|timescale/timescaledb)(?::|$)",
            ),
        },
        DataRule {
            name: "cache",
            deps: compile(
                r"^(?:redis|ioredis|bullmq|bull|github\.com/redis/go-redis.*|github\.com/go-redis/redis.*|celery)$",
            ),
            reads: &["REDIS_URL"],
            out: "REDIS_URL",
            compose: compile(r"^(?:redis|valkey/valkey)(?::|$)"),
        },
        DataRule {
            name: "mysql",
            deps: compile(
                r"^(?:mysql|mysql2|pymysql|mysqlclient|github\.com/go-sql-driver/mysql)$",
            ),
            reads: &["MYSQL_URL"],
            out: "MYSQL_URL",
            compose: compile(r"^(?:mysql|mariadb)(?::|$)"),
        },
        DataRule {
            name: "mongo",
            deps: compile(r"^(?:mongodb|mongoose|pymongo|motor|go\.mongodb\.org/mongo-driver.*)$"),
            reads: &["MONGO_URL", "MONGODB_URI", "MONGODB_URL", "MONGO_URI"],
            out: "MONGO_URL",
            compose: compile(r"^mongo(?::|$)"),
        },
    ]
});

fn rule(kind: DataKind) -> &'static DataRule {
    &DATA[kind as usize]
}

// ---- lengths, padding, quoting, joining ------------------------------------------------------------------------

/// `text` padded with spaces to `width` characters.
fn pad_end(text: &str, width: usize) -> String {
    format!("{text:<width$}")
}

/// A string as a JSON (and TypeScript) string literal.
fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// `rel` under `base`: its parts appended, `.` and `..` folded lexically; an absolute `rel` stays under `base` (a
/// manifest's `main` of `/etc/passwd` is read as `<base>/etc/passwd`).
fn js_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// An object's keys, sorted bytewise (the first dependency of a kind named in a proposal is the first of them so);
/// nothing for anything else.
fn keys_of(value: Option<&Value>) -> Vec<String> {
    let mut keys: Vec<String> = value
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// `typeof value === "string" ? value : undefined`.
fn js_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

// ---- reading ------------------------------------------------------------------------------------------------------

/// `read`: a file's text when it is at most 256 KiB, else "" (and "" when it cannot be read).
fn read(file: &Path) -> String {
    match std::fs::metadata(file) {
        Ok(meta) if meta.len() <= 256 * 1024 => std::fs::read(file)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// `json`: a file parsed as JSON when it is an object (or an array: `typeof [] === "object"`).
fn json_file(file: &Path) -> Option<Value> {
    let bytes = std::fs::read(file).ok()?;
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    matches!(value, Value::Object(_) | Value::Array(_)).then_some(value)
}

fn slug(text: &str) -> String {
    static SCOPE: LazyLock<Regex> = LazyLock::new(|| compile(r"^@[^/]+/"));
    super::base::slug::slugify_or(&SCOPE.replace(&text.to_lowercase(), ""), "app")
}

/// A resource's name as a TypeScript identifier (`api-server` -> `apiServer`; a reserved word or a name
/// of the file's own gets `Service` after it).
pub fn ident(name: &str) -> String {
    // `/[^a-zA-Z0-9]+(.)?/g` -> the next character, upper-cased: each run of other characters is dropped and the
    // character after it (always ASCII alphanumeric, the run being greedy) is upper-cased.
    let mut made = String::new();
    let mut chars = name.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphanumeric() {
            made.push(ch);
            continue;
        }
        while chars
            .peek()
            .is_some_and(|next| !next.is_ascii_alphanumeric())
        {
            chars.next();
        }
        if let Some(next) = chars.next() {
            made.push(next.to_ascii_uppercase());
        }
    }
    let made = made
        .trim_start_matches(|ch: char| !(ch.is_ascii_alphabetic() || ch == '_'))
        .to_string();
    const RESERVED: [&str; 16] = [
        "default",
        "class",
        "function",
        "new",
        "delete",
        "import",
        "export",
        "return",
        "project",
        "service",
        "postgres",
        "redis",
        "mysql",
        "mongo",
        "preserve",
        "defineRailway",
    ];
    if made.is_empty() || RESERVED.contains(&made.as_str()) {
        format!("{}Service", if made.is_empty() { "svc" } else { &made })
    } else {
        made
    }
}

/// `walk`: every file under `top` worth reading, to a depth and a count: names from the top, `/`-separated,
/// each directory in `localeCompare` order. A symbolic link is neither a file nor a directory here (a `Dirent`'s
/// own type).
fn walk(top: &Path, limit: usize) -> Vec<String> {
    fn visit(dir: &Path, prefix: &str, depth: usize, limit: usize, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<(String, std::fs::FileType)> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                Some((
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.file_type().ok()?,
                ))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in entries {
            if found.len() >= limit {
                return;
            }
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if kind.is_dir() {
                if !SKIP.contains(&name.as_str()) && !name.starts_with('.') && depth < 5 {
                    visit(&dir.join(&name), &path, depth + 1, limit, found);
                }
            } else if kind.is_file() {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    visit(top, "", 0, limit, &mut found);
    found
}

fn basename(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

/// The environment names a piece of source reads, in the forms the common languages write them. Pure.
pub fn env_names_read(source: &str) -> Vec<String> {
    static FORMS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"process\.env\.([A-Z][A-Z0-9_]*)",
            r#"process\.env\[\s*["'`]([A-Z][A-Z0-9_]*)["'`]\s*\]"#,
            r#"(?:import\.meta|Bun|Deno)\.env\.(?:get\(\s*["'`])?([A-Z][A-Z0-9_]*)"#,
            r#"os\.environ(?:\.get)?[\[(]\s*["']([A-Z][A-Z0-9_]*)["']"#,
            r#"os\.(?:getenv|Getenv|LookupEnv)\(\s*["']([A-Z][A-Z0-9_]*)["']"#,
            r#"ENV(?:\.fetch)?[\[(]\s*["']([A-Z][A-Z0-9_]*)["']"#,
            r#"env::var\(\s*"([A-Z][A-Z0-9_]*)""#,
            r#"getenv\(\s*["']([A-Z][A-Z0-9_]*)["']"#,
        ]
        .into_iter()
        .map(compile)
        .collect()
    });
    // ASCII names: a BTreeSet's order is `[...names].sort()`'s.
    let mut names = BTreeSet::new();
    for form in FORMS.iter() {
        for found in form.captures_iter(source) {
            names.insert(found[1].to_string());
        }
    }
    names.into_iter().collect()
}

/// The dependency names a directory's manifests declare.
fn dependencies(dir: &Path) -> Vec<String> {
    static REQUIREMENT: LazyLock<Regex> = LazyLock::new(|| compile(r"^\s*([A-Za-z0-9_.-]+)"));
    static PYPROJECT: LazyLock<Regex> = LazyLock::new(|| {
        compile(r#"["']([A-Za-z0-9_.-]+)(?:\[[^\]]*\])?\s*(?:[<>=~!][^"']*)?["']"#)
    });
    static GO_MOD: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?mR)^\s*(?:require\s+)?([a-z0-9.-]+\.[a-z]+/[^\s]+)\s+v"));
    static CARGO: LazyLock<Regex> = LazyLock::new(|| compile(r"(?mR)^\s*([a-z0-9_-]+)\s*="));
    static GEMFILE: LazyLock<Regex> =
        LazyLock::new(|| compile(r#"(?mR)^\s*gem\s+["']([^"']+)["']"#));
    let mut names: IndexMap<String, ()> = IndexMap::new();
    let mut add = |name: String| {
        names.entry(name).or_insert(());
    };
    let pkg = json_file(&dir.join("package.json"));
    for key in ["dependencies", "devDependencies", "optionalDependencies"] {
        for name in keys_of(pkg.as_ref().and_then(|pkg| pkg.get(key))) {
            add(name);
        }
    }
    for line in read(&dir.join("requirements.txt")).split('\n') {
        if let Some(found) = REQUIREMENT.captures(line) {
            add(found[1].to_lowercase());
        }
    }
    for found in PYPROJECT.captures_iter(&read(&dir.join("pyproject.toml"))) {
        add(found[1].to_lowercase());
    }
    for found in GO_MOD.captures_iter(&read(&dir.join("go.mod"))) {
        add(found[1].to_string());
    }
    for found in CARGO.captures_iter(&read(&dir.join("Cargo.toml"))) {
        add(found[1].to_string());
    }
    for found in GEMFILE.captures_iter(&read(&dir.join("Gemfile"))) {
        add(found[1].to_string());
    }
    names.into_keys().collect()
}

/// The workspace directories a root names (package.json `workspaces`, pnpm-workspace.yaml), or `None` when it
/// names none.
fn workspace_dirs(root: &Path, files: &[String]) -> Option<Vec<String>> {
    static PNPM_ITEM: LazyLock<Regex> =
        LazyLock::new(|| compile(r#"(?mR)^\s*-\s*["']?([^"'\n#]+?)["']?\s*$"#));
    static TRAILING_SLASHES: LazyLock<Regex> = LazyLock::new(|| compile(r"/+$"));
    static SPECIAL: LazyLock<Regex> = LazyLock::new(|| compile(r"[.+^${}()|\[\]\\]"));
    let pkg = json_file(&root.join("package.json"));
    let declared = pkg.as_ref().and_then(|pkg| pkg.get("workspaces"));
    let strings = |items: &Vec<Value>| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let mut patterns: Vec<String> = match declared {
        Some(Value::Array(items)) => strings(items),
        Some(Value::Object(map)) => match map.get("packages") {
            Some(Value::Array(items)) => strings(items),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let pnpm = read(&root.join("pnpm-workspace.yaml"));
    if !pnpm.is_empty() {
        patterns.extend(
            PNPM_ITEM
                .captures_iter(&pnpm)
                .map(|found| found[1].to_string()),
        );
    }
    if patterns.is_empty() {
        return None;
    }
    let tests: Vec<Regex> = patterns
        .iter()
        .filter(|pattern| !pattern.starts_with('!'))
        .filter_map(|pattern| {
            let bare = TRAILING_SLASHES.replace(pattern, "");
            let escaped = SPECIAL.replace_all(&bare, "\\$0");
            let globbed = escaped
                .replace("**", "\u{0}")
                .replace('*', "[^/]+")
                .replace('\u{0}', ".+");
            // A pattern JavaScript cannot compile throws there; here it names no directory.
            Regex::new(&format!("^{globbed}$")).ok()
        })
        .collect();
    let mut dirs: Vec<String> = files
        .iter()
        .filter_map(|file| file.strip_suffix("/package.json"))
        .filter(|dir| tests.iter().any(|test| test.is_match(dir)))
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    dirs.sort();
    Some(dirs)
}

/// The images a compose file runs, by a line reading of it (no YAML parser: `image:` lines only). Pure.
pub fn compose_images(text: &str) -> Vec<String> {
    static IMAGE: LazyLock<Regex> =
        LazyLock::new(|| compile(r#"(?mR)^\s+image:\s*["']?([^\s"'#]+)"#));
    static HUB: LazyLock<Regex> = LazyLock::new(|| compile(r"^docker\.io/(?:library/)?"));
    IMAGE
        .captures_iter(text)
        .map(|found| HUB.replace(&found[1], "").into_owned())
        .collect()
}

/// `ownsRailway`: true when `node_modules/railway/package.json` is in `dir` or a directory above it.
pub fn owns_railway(dir: &Path) -> bool {
    let start = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    start.ancestors().any(|at| {
        at.join("node_modules")
            .join("railway")
            .join("package.json")
            .exists()
    })
}

/// What a repository implies should run. Reads files under `root` only. A directory is a service when it holds a
/// Dockerfile, or a manifest with a way to start (a start script, a main file, a server file of a known name); a
/// workspace root with no start of its own is not one. Databases come from dependencies, the environment names the
/// code reads, and the images of a compose file.
pub fn propose(root: &Path) -> Proposal {
    let files = walk(root, 1500);
    let manifests: Vec<&String> = files
        .iter()
        .filter(|file| MANIFESTS.contains(&basename(file)))
        .collect();
    let sources = files.iter().any(|file| SOURCE.is_match(file));
    let owns_package = owns_railway(root);
    let root_pkg = json_file(&root.join("package.json"));
    let root_text = root.to_string_lossy().into_owned();
    let name = slug(
        match js_str(root_pkg.as_ref().and_then(|pkg| pkg.get("name"))) {
            Some(name) if !name.is_empty() => name,
            _ => root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(""),
        },
    );
    if manifests.is_empty() && !sources {
        return Proposal {
            root: root_text,
            empty: true,
            name,
            services: vec![],
            data: vec![],
            unknown: vec![],
            file: String::new(),
            owns_package,
        };
    }

    let mut unknown: Vec<String> = Vec::new();
    let workspaces = workspace_dirs(root, &files);
    let mut dirs: Vec<String> = manifests
        .iter()
        .map(|file| {
            file.rfind('/')
                .map(|at| file[..at].to_string())
                .unwrap_or_default()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    dirs.sort();
    let mut text = SourceText {
        root,
        files: &files,
        dirs: &dirs,
        read: HashMap::new(),
    };
    let mut services: Vec<ProposedService> = dirs
        .iter()
        .filter_map(|dir| service_in(root, dir, workspaces.as_deref(), &mut unknown))
        .collect();
    name_services(&mut services, &mut text);
    let mut data: Vec<ProposedData> = Vec::new();
    let names: Vec<String> = services
        .iter()
        .map(|service| service.name.clone())
        .collect();
    for (index, service) in services.iter_mut().enumerate() {
        let source = text.of(&service.root);
        let reads = env_names_read(&source);
        health_and_port(service, &source, &reads, &mut unknown);
        data_needs(root, service, &reads, &mut data, &mut unknown);
        peer_addresses(service, index, &names, &reads);
        unset_said(service, &reads, &mut unknown);
    }
    compose_data(root, &files, &mut data, &mut unknown);
    if services.is_empty() {
        unknown.push("No service: nothing here has both a manifest the builder knows (package.json, requirements.txt, pyproject.toml, go.mod, Cargo.toml, Gemfile, or a Dockerfile) and a way to start. Write the file by hand from the format below, or add a start script and plan again.".to_string());
    }
    let file = if services.is_empty() {
        String::new()
    } else {
        proposal_file(&name, &services, &data)
    };
    Proposal {
        root: root_text,
        empty: false,
        name,
        services,
        data,
        unknown,
        file,
        owns_package,
    }
}

/// The source text of a service's directory (its own files, not those of a service nested in it), read once.
struct SourceText<'a> {
    root: &'a Path,
    files: &'a [String],
    dirs: &'a [String],
    read: HashMap<String, String>,
}

impl SourceText<'_> {
    fn of(&mut self, dir: &str) -> String {
        if let Some(found) = self.read.get(dir) {
            return found.clone();
        }
        let inside = format!("{dir}/");
        let own = self.files.iter().filter(|file| {
            (dir.is_empty() || file.starts_with(&inside))
                && !self.dirs.iter().any(|other| {
                    other != dir
                        && !other.is_empty()
                        && file.starts_with(&format!("{other}/"))
                        && (dir.is_empty() || other.starts_with(&inside))
                })
                && (SOURCE.is_match(file) || OWN_FILE.is_match(file))
        });
        let mut all = String::new();
        let mut length = 0usize;
        for file in own.take(200) {
            let read = read(&js_join(self.root, file));
            length += 1 + read.len();
            all.push('\n');
            all.push_str(&read);
            if length > 2 * 1024 * 1024 {
                break;
            }
        }
        self.read.insert(dir.to_string(), all.clone());
        all
    }
}

/// The service a directory with a manifest is, if it is one: how it is built and how it starts. A package with no
/// way to start is a library (said, when it is a workspace's or the top one).
fn service_in(
    root: &Path,
    dir: &str,
    workspaces: Option<&[String]>,
    unknown: &mut Vec<String>,
) -> Option<ProposedService> {
    static PROCFILE_WEB: LazyLock<Regex> = LazyLock::new(|| compile(r"(?mR)^web:\s*(.+)$"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| compile(r"\s+"));
    static RUNS_ITSELF: LazyLock<Regex> =
        LazyLock::new(|| compile(r"__main__|\.run\(|serve_forever|uvicorn\.run"));
    let at = if dir.is_empty() {
        root.to_path_buf()
    } else {
        js_join(root, dir)
    };
    let has = |file: &str| js_join(&at, file).exists();
    let at_top = |file: &str| root.join(file).exists();
    let pkg = json_file(&at.join("package.json"));
    let scripts = pkg.as_ref().and_then(|pkg| pkg.get("scripts"));
    let start_script =
        js_str(scripts.and_then(|scripts| scripts.get("start"))).filter(|start| !start.is_empty());
    let mut why: Vec<String> = Vec::new();
    let place = if dir.is_empty() {
        "the top directory".to_string()
    } else {
        dir.to_string()
    };
    let mut start: Option<String> = None;
    let procfile = PROCFILE_WEB
        .captures(&read(&at.join("Procfile")))
        .map(|found| found[1].trim().to_string())
        .filter(|line| !line.is_empty());
    // A Procfile's web line, when there is one, is how the service starts.
    let from_procfile = |start: &mut Option<String>, why: &mut Vec<String>| match &procfile {
        Some(procfile) => {
            *start = Some(procfile.clone());
            why.push("start from the Procfile's web line".to_string());
            true
        }
        None => false,
    };
    let builder = if has("Dockerfile") {
        why.push(format!(
            "{}Dockerfile is built; what it runs is the image's own command",
            if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            }
        ));
        Builder::Dockerfile
    } else if let Some(pkg) = &pkg {
        let manager = if has("pnpm-lock.yaml") || at_top("pnpm-lock.yaml") {
            "pnpm"
        } else if has("yarn.lock") || at_top("yarn.lock") {
            "yarn"
        } else if has("bun.lock") || has("bun.lockb") || at_top("bun.lock") || at_top("bun.lockb") {
            "bun"
        } else {
            "npm"
        };
        let main: Option<String> = match pkg.get("main") {
            Some(Value::String(main)) => Some(main.clone()),
            _ => NODE_MAINS
                .iter()
                .find(|main| has(main))
                .map(|main| main.to_string()),
        };
        if from_procfile(&mut start, &mut why) {
            // started as the Procfile says
        } else if let Some(script) = start_script {
            let trimmed = script.trim();
            let first = SPACES.split(trimmed).next().unwrap_or("");
            start = Some(
                if RUNTIMES.contains(&first) && !script.contains([';', '&', '|']) {
                    trimmed.to_string()
                } else {
                    format!("{manager} run start")
                },
            );
            why.push(format!(
                "start from package.json's start script ({trimmed})"
            ));
        } else if let Some(main) = main.as_deref().filter(|main| !main.is_empty() && has(main)) {
            let runner = if main.ends_with(".ts") && manager == "bun" {
                "bun"
            } else {
                "node"
            };
            start = Some(format!("{runner} {main}"));
            why.push(format!("no start script; {main} is run"));
        }
        if start.is_none() {
            // A workspace root with nothing to start is not a service; a package with no way to start is a library
            // unless something says otherwise.
            if !(dir.is_empty() && workspaces.is_some())
                && (workspaces.is_some_and(|dirs| dirs.iter().any(|d| d == dir)) || dir.is_empty())
            {
                unknown.push(format!("{place} has a package.json with no start script and no main file: it is taken for a library and proposed as no service. If it is a service, give it a start script, or add it to the file with start: \"<command>\"."));
            }
            return None;
        }
        Builder::Node
    } else if has("requirements.txt") || has("pyproject.toml") {
        let main = PYTHON_MAINS.iter().find(|main| has(main));
        if from_procfile(&mut start, &mut why) {
            // started as the Procfile says
        } else if let Some(main) =
            main.filter(|main| RUNS_ITSELF.is_match(&read(&js_join(&at, main))))
        {
            start = Some(format!("python {main}"));
            why.push(format!(
                "{main} runs itself (it has a __main__ or a run call)"
            ));
        } else {
            unknown.push(format!("How {place} starts: no Procfile, and no Python file that runs itself was found. Add start: \"<command>\" (for example \"uvicorn main:app --host 0.0.0.0 --port $PORT\")."));
        }
        Builder::Python
    } else if has("go.mod") {
        why.push("a Go module: the builder compiles and runs it".to_string());
        Builder::Go
    } else if has("Cargo.toml") {
        why.push("a Rust crate: the builder compiles and runs it".to_string());
        Builder::Rust
    } else if has("Gemfile") {
        if !from_procfile(&mut start, &mut why) {
            unknown.push(format!(
                "How {place} starts: a Gemfile and no Procfile. Add start: \"<command>\"."
            ));
        }
        Builder::Ruby
    } else {
        return None;
    };
    Some(ProposedService {
        name: if dir.is_empty() {
            String::new()
        } else {
            slug(basename(dir))
        },
        root: dir.to_string(),
        builder,
        start,
        env: IndexMap::new(),
        why,
        healthcheck: None,
    })
}

/// Names: a directory's own; the top directory's is web when it serves HTTP, else app. No two alike, and none a
/// database's.
fn name_services(services: &mut [ProposedService], text: &mut SourceText) {
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for service in services {
        let source = text.of(&service.root);
        let mut wanted = if !service.name.is_empty() {
            service.name.clone()
        } else if LISTENS.is_match(&source) || HEALTH_PATHS.iter().any(|path| source.contains(path))
        {
            "web".to_string()
        } else {
            "app".to_string()
        };
        let mut suffix = 2;
        while taken.contains(&wanted) || DATA.iter().any(|kind| kind.name == wanted) {
            wanted = format!(
                "{}-{suffix}",
                if service.name.is_empty() {
                    "app"
                } else {
                    &service.name
                }
            );
            suffix += 1;
        }
        taken.insert(wanted.clone());
        service.name = wanted;
    }
}

fn place_of(service: &ProposedService) -> String {
    if service.root.is_empty() {
        "the top directory".to_string()
    } else {
        service.root.clone()
    }
}

/// The service's health path (a known one in its code, else "/" when it listens) and, when it does not read PORT,
/// the port it listens on.
fn health_and_port(
    service: &mut ProposedService,
    source: &str,
    reads: &[String],
    unknown: &mut Vec<String>,
) {
    static EXPOSES: LazyLock<Regex> = LazyLock::new(|| compile(r"(?mR)^\s*EXPOSE\s+[0-9]+"));
    static EXPOSE_PORT: LazyLock<Regex> = LazyLock::new(|| compile(r"(?mR)^\s*EXPOSE\s+([0-9]+)"));
    static LISTEN_PORT: LazyLock<Regex> =
        LazyLock::new(|| compile(r"\.listen\(\s*([0-9]{2,5})(?:[^A-Za-z0-9_]|$)"));
    static PORT_SETTING: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?:port|PORT)\s*[=:]\s*([0-9]{4,5})(?:[^A-Za-z0-9_]|$)"));
    static GO_PORT: LazyLock<Regex> =
        LazyLock::new(|| compile(r#"ListenAndServe\(\s*":([0-9]+)""#));
    static READS_PORT: LazyLock<Regex> = LazyLock::new(|| compile(r"\$\{?PORT(?:[^A-Za-z0-9_]|$)"));
    let place = place_of(service);
    // The path in quotes of any kind (`"`, `'` or a backtick on either side).
    let quoted = |path: &str| {
        const QUOTES: [char; 3] = ['"', '\'', '`'];
        QUOTES.iter().any(|open| {
            QUOTES
                .iter()
                .any(|close| source.contains(&format!("{open}{path}{close}")))
        })
    };
    let health = HEALTH_PATHS.iter().find(|path| quoted(path));
    let serves = LISTENS.is_match(source) || EXPOSES.is_match(source);
    if let Some(health) = health {
        service.healthcheck = Some(health.to_string());
        service.why.push(format!(
            "{health} is in its code: it is the healthcheck, and gives the service its address"
        ));
    } else if serves {
        service.healthcheck = Some("/".to_string());
        unknown.push(format!("A health path for {}: none of {} is in {place}. \"/\" is proposed so that it gets an address; if \"/\" does not answer 200, name a path that does.", service.name, HEALTH_PATHS[..3].join(", ")));
    } else {
        unknown.push(format!("Whether {} serves HTTP: nothing in {place} was seen to listen. It is proposed with no healthcheck, so it gets no address (right for a worker). If it serves HTTP, add healthcheck: \"/<path that answers 200>\".", service.name));
    }
    if !(serves || health.is_some())
        || reads.iter().any(|name| name == "PORT")
        || READS_PORT.is_match(source)
    {
        return;
    }
    let port = [&*EXPOSE_PORT, &*LISTEN_PORT, &*PORT_SETTING, &*GO_PORT]
        .iter()
        .find_map(|form| form.captures(source).map(|found| found[1].to_string()));
    if let Some(port) = port {
        service.env.insert("PORT".to_string(), js_string(&port));
        service.why.push(format!(
            "it listens on {port} and does not read PORT, so PORT is set to {port}"
        ));
    } else {
        unknown.push(format!("Which port {} listens on: its code does not read PORT and no port was seen. The tools route to PORT (8080 unless env sets PORT): make it listen there, or set env PORT to its port.", service.name));
    }
}

/// The database of a kind, proposed once: its name.
fn need(data: &mut Vec<ProposedData>, kind: DataKind, why: String) -> String {
    if let Some(found) = data.iter().find(|each| each.kind == kind) {
        return found.name.clone();
    }
    data.push(ProposedData {
        kind,
        name: rule(kind).name.to_string(),
        why,
    });
    rule(kind).name.to_string()
}

/// The databases a service depends on or reads the address of, each proposed, and its variable set to it.
fn data_needs(
    root: &Path,
    service: &mut ProposedService,
    reads: &[String],
    data: &mut Vec<ProposedData>,
    unknown: &mut Vec<String>,
) {
    let deps = dependencies(&if service.root.is_empty() {
        root.to_path_buf()
    } else {
        js_join(root, &service.root)
    });
    let reads_name = |name: &str| reads.iter().any(|each| each == name);
    let any_dep = |kind: DataKind| deps.iter().any(|each| rule(kind).deps.is_match(each));
    for kind in DataKind::ALL {
        let rule = rule(kind);
        let dep = deps.iter().find(|each| rule.deps.is_match(each));
        // DATABASE_URL belongs to whichever SQL database the dependencies name; with none named it is Postgres.
        let sql = (kind == DataKind::Mysql
            && dep.is_some()
            && reads_name("DATABASE_URL")
            && !any_dep(DataKind::Postgres))
        .then_some("DATABASE_URL");
        let variable = sql.or_else(|| {
            rule.reads.iter().copied().find(|each| {
                reads_name(each)
                    && !(kind == DataKind::Postgres
                        && *each == "DATABASE_URL"
                        && !any_dep(DataKind::Postgres)
                        && any_dep(DataKind::Mysql))
            })
        });
        if dep.is_none() && variable.is_none() {
            continue;
        }
        let why = match (dep, variable) {
            (Some(dep), Some(variable)) => {
                format!("{} depends on {dep} and reads {variable}", service.name)
            }
            (Some(dep), None) => format!("{} depends on {dep}", service.name),
            (None, variable) => format!("{} reads {}", service.name, variable.unwrap_or_default()),
        };
        let resource = need(data, kind, why);
        service.env.insert(
            variable.unwrap_or(rule.out).to_string(),
            format!("{}.env.{}", ident(&resource), rule.out),
        );
        if variable.is_none() {
            unknown.push(format!(
                "Which variable {} reads its {} address from: it depends on {} and reads none of {}. {} is set; rename it if the code reads another.",
                service.name,
                kind.as_str(),
                dep.map(String::as_str).unwrap_or_default(),
                rule.reads.join(", "),
                rule.out
            ));
        }
    }
}

/// The variables a service reads that name another service's address: its public or private address, or host.
fn peer_addresses(service: &mut ProposedService, index: usize, names: &[String], reads: &[String]) {
    for (other_index, other) in names.iter().enumerate() {
        if other_index == index {
            continue;
        }
        static NOT_UPPER: LazyLock<Regex> = LazyLock::new(|| compile(r"[^A-Z0-9]+"));
        let upper = NOT_UPPER
            .replace_all(&other.to_uppercase(), "_")
            .into_owned();
        let browser = named(&format!(
            "^(?:NEXT_PUBLIC|VITE|PUBLIC|REACT_APP)_{upper}_(?:URL|ORIGIN|BASE_URL)$"
        ));
        let public = named(&format!("^{upper}_PUBLIC_(?:URL|ORIGIN)$"));
        let private = named(&format!(
            "^{upper}_(?:URL|ORIGIN|BASE_URL|API_URL|ENDPOINT)$"
        ));
        let host = named(&format!("^{upper}_HOST$"));
        let matches = |pattern: &Option<Regex>, variable: &str| {
            pattern.as_ref().is_some_and(|p| p.is_match(variable))
        };
        for variable in reads {
            if service
                .env
                .get(variable)
                .is_some_and(|value| !value.is_empty())
            {
                continue;
            }
            let (value, what) = if matches(&browser, variable) || matches(&public, variable) {
                (
                    format!("\"https://${{{{{other}.RAILWAY_PUBLIC_DOMAIN}}}}\""),
                    "public address",
                )
            } else if matches(&private, variable) {
                (
                    format!(
                        "\"http://${{{{{other}.RAILWAY_PRIVATE_DOMAIN}}}}:${{{{{other}.PORT}}}}\""
                    ),
                    "private address",
                )
            } else if matches(&host, variable) {
                (
                    format!("\"${{{{{other}.RAILWAY_PRIVATE_DOMAIN}}}}\""),
                    "private host",
                )
            } else {
                continue;
            };
            service.env.insert(variable.clone(), value);
            service.why.push(format!("{variable} is {other}'s {what}"));
        }
    }
}

/// The variables a service reads that nothing sets (but the platform's and the databases'), said.
fn unset_said(service: &ProposedService, reads: &[String], unknown: &mut Vec<String>) {
    let unset: Vec<&String> = reads
        .iter()
        .filter(|variable| {
            !service
                .env
                .get(*variable)
                .is_some_and(|value| !value.is_empty())
                && !NOT_THE_PERSONS.is_match(variable)
                && !DATA
                    .iter()
                    .any(|rule| rule.reads.contains(&variable.as_str()))
        })
        .collect();
    if unset.is_empty() {
        return;
    }
    let named = unset
        .iter()
        .take(8)
        .map(|each| each.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let more = if unset.len() > 8 {
        format!(" and {} more", unset.len() - 8)
    } else {
        String::new()
    };
    unknown.push(format!("{} reads {named}{more}, which the repository does not set. Give each under env: a literal for a setting; preserve() for a secret, with its value in .railway/local.env (NAME=value), never in the file.", service.name));
}

/// A compose file: its images say which databases the project expects. Nothing else of it is carried.
fn compose_data(
    root: &Path,
    files: &[String],
    data: &mut Vec<ProposedData>,
    unknown: &mut Vec<String>,
) {
    for file in files.iter().filter(|each| COMPOSE_FILE.is_match(each)) {
        let images = compose_images(&read(&js_join(root, file)));
        for kind in DataKind::ALL {
            let rule = rule(kind);
            let image = images.iter().find(|each| rule.compose.is_match(each));
            if let Some(image) = image.filter(|_| !data.iter().any(|each| each.kind == kind)) {
                need(data, kind, format!("{file} runs {image}"));
                unknown.push(format!(
                    "Which service uses {}: {file} runs {image}, and no service was seen to depend on it. Set {}: {}.env.{} in the env of the service that does.",
                    rule.name,
                    rule.out,
                    ident(rule.name),
                    rule.out
                ));
            }
        }
        unknown.push(format!("{file} was read for its images only: its ports, volumes and environment are not carried into the proposal."));
    }
}

/// The Railway file that declares a proposal. Pure.
pub fn proposal_file(name: &str, services: &[ProposedService], data: &[ProposedData]) -> String {
    let mut imports: Vec<&str> = vec!["defineRailway"];
    for each in data {
        if !imports.contains(&each.kind.as_str()) {
            imports.push(each.kind.as_str());
        }
    }
    if services
        .iter()
        .any(|service| service.env.values().any(|value| value == "preserve()"))
    {
        imports.push("preserve");
    }
    imports.extend(["project", "service"]);
    imports.sort();
    let mut lines: Vec<String> = vec![
        format!("import {{ {} }} from \"railway/iac\";", imports.join(", ")),
        String::new(),
        "// What runs, and how the parts reach each other. Proposed by the railway tools from what this".to_string(),
        "// repository holds; it is yours to edit. The same file describes the project on Railway.".to_string(),
        "export default defineRailway(() => {".to_string(),
    ];
    for each in data {
        lines.push(format!(
            "  const {} = {}({});",
            ident(&each.name),
            each.kind.as_str(),
            js_string(&each.name)
        ));
    }
    if !data.is_empty() {
        lines.push(String::new());
    }
    for service in services {
        lines.push(format!(
            "  const {} = service({}, {{",
            ident(&service.name),
            js_string(&service.name)
        ));
        if !service.root.is_empty() {
            lines.push(format!("    root: {},", js_string(&service.root)));
        }
        if let Some(start) = service.start.as_deref().filter(|start| !start.is_empty()) {
            lines.push(format!("    start: {},", js_string(start)));
        }
        if let Some(health) = service
            .healthcheck
            .as_deref()
            .filter(|health| !health.is_empty())
        {
            lines.push(format!("    healthcheck: {},", js_string(health)));
        }
        if !service.env.is_empty() {
            lines.push("    env: {".to_string());
            lines.extend(
                service
                    .env
                    .iter()
                    .map(|(key, value)| format!("      {key}: {value},")),
            );
            lines.push("    },".to_string());
        }
        lines.push("  });".to_string());
        lines.push(String::new());
    }
    let resources: Vec<String> = services
        .iter()
        .map(|service| ident(&service.name))
        .chain(data.iter().map(|each| ident(&each.name)))
        .collect();
    lines.push(format!(
        "  return project({}, {{ resources: [{}] }});",
        js_string(name),
        resources.join(", ")
    ));
    lines.push("});".to_string());
    lines.push(String::new());
    lines.join("\n")
}

/// The format of the Railway file, in the few lines that settle what an agent otherwise guesses (the package, the
/// file's shape, `root`, the `${{service.VARIABLE}}` syntax, the healthcheck that gives an address). The skill's
/// `references/railway-file.md` is the longer form.
pub const FILE_FORMAT: &str = concat!(
    "The Railway file, .railway/railway.ts, in brief (the skill's references/railway-file.md has the rest):\n",
    "  import { defineRailway, postgres, project, service } from \"railway/iac\";\n",
    "  export default defineRailway(() => {\n",
    "    const db = postgres(\"db\");                         // also redis(\"cache\"), mysql(name), mongo(name), bucket(name)\n",
    "    const api = service(\"api\", {\n",
    "      root: \"apps/api\",                                // its directory, from the repository's top; leave out for the top\n",
    "      start: \"node server.js\",                         // leave out for a Dockerfile (found in root by itself) or to let the builder choose\n",
    "      healthcheck: \"/health\",                          // an HTTP path that answers 200: this is what gives the service an address\n",
    "      env: {\n",
    "        DATABASE_URL: db.env.DATABASE_URL,             // a database's address: <db>.env.DATABASE_URL | REDIS_URL | MYSQL_URL | MONGO_URL\n",
    "        WEB_ORIGIN: \"https://${{web.RAILWAY_PUBLIC_DOMAIN}}\",\n",
    "      },\n",
    "    });\n",
    "    const web = service(\"web\", { root: \"apps/web\", start: \"node server.js\", healthcheck: \"/\",\n",
    "      env: { API_URL: \"http://${{api.RAILWAY_PRIVATE_DOMAIN}}:${{api.PORT}}\" } });   // another service, over the private network\n",
    "    return project(\"my-app\", { resources: [web, api, db] });   // the file must return project(name, { resources })\n",
    "  });\n",
    "A service is given PORT (8080 unless env sets PORT) and must listen on it. A secret is preserve() in env, with its value in .railway/local.env.\n",
    "Railway builds the common languages from a manifest alone: write no Dockerfile unless the person asks or the app needs one. An app retries its database connection at boot: on Railway the database may come up after it.\n",
    "No install is needed: \"railway/iac\" is lent by these tools when the repository does not have the railway package.",
);

/// What an empty folder is told: there is nothing to propose from, and what to write so that there is. Pure.
pub const EMPTY_SAID: &str = concat!(
    "Nothing is here to run yet: this folder holds no code. Nothing was started and nothing was written.\n",
    "Write the app first, with your own file tools, so that these tools can run it:\n",
    "  - a manifest the builder knows: package.json with a start script, requirements.txt, go.mod. Railway builds the common languages from the manifest alone: write no Dockerfile unless the person asks for one or the app needs what the builder cannot do;\n",
    "  - an HTTP service listens on the PORT it is given (process.env.PORT) and answers 200 on a health path such as /health: that path is what gives it an address;\n",
    "  - a database is read from the environment, never hard-coded: DATABASE_URL for Postgres, REDIS_URL for Redis. The tools start it and set the variable. Nothing orders starts on Railway: the app retries its database connection at boot instead of failing for good when the database comes up after it;\n",
    "  - several services go in directories of their own (apps/web, apps/api), each with its manifest.\n",
    "Then call railway_plan again: it reads what you wrote and proposes the Railway file. No Railway account is needed to run on this machine.",
);

/// Which tool asked: the opening of the answer differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Asked {
    #[default]
    Plan,
    Up,
    Status,
}

impl Asked {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "plan" => Some(Asked::Plan),
            "up" => Some(Asked::Up),
            "status" => Some(Asked::Status),
            _ => None,
        }
    }
}

/// The answer in a repository with no Railway file: the proposal, what could not be told, the file, and the next
/// call. Pure.
pub fn proposal_said(proposal: &Proposal, asked: Asked) -> String {
    let opening = match asked {
        Asked::Up => {
            "Nothing was started: this repository has no Railway file yet (.railway/railway.ts), which says what runs. "
        }
        Asked::Status => {
            "Nothing runs here yet: this repository has no Railway file (.railway/railway.ts), which says what runs. "
        }
        Asked::Plan => {
            "This repository has no Railway file yet (.railway/railway.ts), which says what runs. "
        }
    };
    if proposal.empty {
        return format!(
            "{}{EMPTY_SAID}\n\n{FILE_FORMAT}",
            if asked == Asked::Plan { "" } else { opening }
        );
    }
    if proposal.services.is_empty() {
        let mut lines = vec![format!(
            "{opening}The repository was read and no service was found in it."
        )];
        lines.extend(proposal.unknown.iter().map(|each| format!("  ? {each}")));
        lines.extend([
            String::new(),
            FILE_FORMAT.to_string(),
            String::new(),
            "Write .railway/railway.ts with your own file tools, then call railway_plan."
                .to_string(),
        ]);
        return lines.join("\n");
    }
    let mut lines = vec![format!(
        "{opening}It was read, and this is what it implies (a proposal: nothing was written or started):"
    )];
    for service in &proposal.services {
        let how = match service.start.as_deref().filter(|start| !start.is_empty()) {
            Some(start) => format!(" · start: {start}"),
            None if service.builder == Builder::Dockerfile => " · Dockerfile".to_string(),
            None => format!(" · {}, started by the builder", service.builder.as_str()),
        };
        let health = match service
            .healthcheck
            .as_deref()
            .filter(|health| !health.is_empty())
        {
            Some(health) => format!(" · health {health}"),
            None => " · no address".to_string(),
        };
        let sets = if service.env.is_empty() {
            String::new()
        } else {
            format!(
                " · sets {}",
                service
                    .env
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        lines.push(format!(
            "  {} service   {}{how}{health}{sets}",
            pad_end(&service.name, 8),
            if service.root.is_empty() {
                "."
            } else {
                &service.root
            }
        ));
    }
    for each in &proposal.data {
        lines.push(format!(
            "  {} {} starts empty on this machine ({})",
            pad_end(&each.name, 8),
            pad_end(each.kind.as_str(), 9),
            each.why
        ));
    }
    lines.push("Read from:".to_string());
    for service in &proposal.services {
        lines.extend(
            service
                .why
                .iter()
                .map(|why| format!("  {}: {why}", service.name)),
        );
    }
    if proposal.unknown.is_empty() {
        lines.push("Nothing was left to guess.".to_string());
    } else {
        lines.push("Could not tell (settle each, or ask the person):".to_string());
        lines.extend(proposal.unknown.iter().map(|each| format!("  ? {each}")));
    }
    lines.extend(
        [
            "",
            "The file it would write, .railway/railway.ts:",
            "```ts",
            proposal.file.trim_end(),
            "```",
            "To go on, either:",
            "  - railway_plan propose=\"write\": writes exactly this file and shows the plan; or",
            "  - write .railway/railway.ts yourself, changed as the person wants, then railway_plan.",
            "Then railway_up target=\"local\" starts it on this machine (no Railway account needed), railway_status waits for READY, and railway_check proves the wiring.",
            "",
            FILE_FORMAT,
        ]
        .map(str::to_string),
    );
    lines.join("\n")
}

/// What writing the proposal left in the repository, said plainly.
#[derive(Debug, Clone, PartialEq)]
pub struct Written {
    pub file: PathBuf,
    pub said: String,
}

/// Why a proposal was not written.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NotWritten {
    #[error(
        "There is nothing to write: no service was found here to declare. Write the app (or the file) first, then call railway_plan."
    )]
    Nothing,
    #[error(
        ".railway/{0} is already here and was not overwritten: it is the person's. Edit it, or call railway_plan to see what it declares."
    )]
    AlreadyThere(String),
    #[error("{0}")]
    Io(String),
}

impl NotWritten {
    /// The kind of a refusal, for a caller that should not read the words: `nothing` (no service to declare),
    /// `there` (a Railway file is already there), `io` (the write itself failed).
    pub fn kind(&self) -> &'static str {
        match self {
            NotWritten::Nothing => "nothing",
            NotWritten::AlreadyThere(_) => "there",
            NotWritten::Io(_) => "io",
        }
    }
}

/// Writes the proposed Railway file, and only that. Refuses when one is already there (it is the person's). What is
/// left in the repository is said: the file; `.railway/local/`, the tools' own state, which ignores itself; no
/// package, lockfile or node_modules (the `railway` package is lent).
pub fn write_proposal(proposal: &Proposal) -> Result<Written, NotWritten> {
    if proposal.empty || proposal.file.is_empty() {
        return Err(NotWritten::Nothing);
    }
    let dir = Path::new(&proposal.root).join(".railway");
    for name in ["railway.ts", "railway.mts", "railway.js", "railway.mjs"] {
        if dir.join(name).exists() {
            return Err(NotWritten::AlreadyThere(name.to_string()));
        }
    }
    std::fs::create_dir_all(&dir).map_err(|error| NotWritten::Io(error.to_string()))?;
    let file = dir.join("railway.ts");
    // `{ flag: "wx" }`: made here, never over another's.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .and_then(|mut handle| std::io::Write::write_all(&mut handle, proposal.file.as_bytes()))
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                NotWritten::AlreadyThere("railway.ts".to_string())
            } else {
                NotWritten::Io(error.to_string())
            }
        })?;
    Ok(Written {
        file,
        said: left_said(proposal.owns_package),
    })
}

/// What the tools leave in a repository after the file is written. Pure.
pub fn left_said(owns_package: bool) -> String {
    [
        "Written to the repository: .railway/railway.ts, and nothing else. It is the person's file from here: say that you added it.",
        "The tools keep their own state in .railway/local/ (records, build logs); that folder ignores itself in git and is never part of a commit.",
        if owns_package {
            "The file's import, \"railway/iac\", is the repository's own railway package."
        } else {
            "No package was installed, and package.json, the lockfile and node_modules are untouched: the file's import, \"railway/iac\", is lent by these tools. An editor shows that import as unresolved until the person adds the package (npm install -D railway), which the Railway CLI also needs when the project is later created on Railway; running here needs neither."
        },
        "A start on this machine mounts the source into each container, which can leave an empty dependency directory (node_modules, .venv) in a service's directory where there was none: a mountpoint, holding nothing. Git does not see an empty directory; it can be deleted once the stack is down.",
    ]
    .join("\n")
}

// ---- the route ----------------------------------------------------------------------------------------------------

/// `findConfigFile`: the Railway file in `dir` or a directory above it, the four names in order.
pub fn find_railway_file(dir: &Path) -> Option<PathBuf> {
    let start = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    start.ancestors().find_map(|at| {
        ["railway.ts", "railway.mts", "railway.js", "railway.mjs"]
            .iter()
            .map(|name| at.join(".railway").join(name))
            .find(|file| file.exists())
    })
}

/// What `/propose` answers, apart from `where`.
///
/// A workspace with a Railway file is not proposed for: 409, `there` and `file` its path, and `error` saying so.
/// `file` is the path `write` would write, or "" when there is nothing to declare. After a write, `said` is what is
/// left to do (`left_said`), and `left` the same text. Also given: `format` (`FILE_FORMAT`), `there` (the Railway file
/// found), and on a 409 `refused`: `nothing` | `there` | `io`.
fn answer(root: &Path, body: &Value) -> (u16, Value) {
    let write = matches!(body.get("write"), Some(Value::Bool(true)));
    let asked = match body.get("asked") {
        None | Some(Value::Null) => Asked::Plan,
        Some(Value::String(text)) => match Asked::parse(text) {
            Some(asked) => asked,
            None => {
                return (
                    400,
                    json!({ "error": format!("asked takes \"plan\", \"up\" or \"status\", not {}", js_string(text)) }),
                );
            }
        },
        Some(other) => {
            return (
                400,
                json!({ "error": format!("asked takes \"plan\", \"up\" or \"status\", not {other}") }),
            );
        }
    };
    if let Some(there) = find_railway_file(root) {
        let there = there.to_string_lossy().into_owned();
        let error = if write {
            format!(
                "{there} is already here and was not overwritten: it is the person's. Call railway_plan without propose to see what it declares."
            )
        } else {
            format!(
                "{there} is already here: this workspace has a Railway file, so nothing is proposed. Call railway_plan to see what it declares."
            )
        };
        let mut reply =
            json!({ "there": there, "file": there, "refused": "there", "error": error });
        if write {
            reply["written"] = Value::Bool(false);
        }
        return (409, reply);
    }
    let proposal = propose(root);
    let said = proposal_said(&proposal, asked);
    let file = if proposal.empty || proposal.file.is_empty() {
        String::new()
    } else {
        Path::new(&proposal.root)
            .join(".railway")
            .join("railway.ts")
            .to_string_lossy()
            .into_owned()
    };
    let mut reply =
        json!({ "proposal": proposal, "file": file, "said": said, "format": FILE_FORMAT });
    if !write {
        return (200, reply);
    }
    match write_proposal(&proposal) {
        Ok(written) => {
            reply["file"] = Value::String(written.file.to_string_lossy().into_owned());
            reply["said"] = Value::String(written.said.clone());
            reply["written"] = Value::Bool(true);
            reply["left"] = Value::String(written.said);
            (200, reply)
        }
        Err(refused) => {
            reply["written"] = Value::Bool(false);
            reply["refused"] = Value::String(refused.kind().to_string());
            reply["error"] = Value::String(refused.to_string());
            (409, reply)
        }
    }
}

/// `POST /propose`: `{ write?: boolean, asked?: "plan" | "up" | "status" }` -> `{ where, proposal, file, said,
/// format, written?, left? }`; a refused write is 409 with `written: false`, `refused` and `error`; a Railway file
/// already there is 409 `{ where, there, file, refused: "there", error, written? }` and nothing is proposed.
/// Reads the workspace, and writes `.railway/railway.ts` only when `write` is true and no Railway file is there.
/// A refused write is 409 with `written: false` and why as `error`.
pub async fn propose_route(
    paths: &Paths,
    where_: Value,
    body: Value,
    _id: Option<String>,
) -> Result<Reply> {
    let root = paths.project.clone();
    let (status, fields) = tokio::task::spawn_blocking(move || answer(&root, &body)).await?;
    Ok(Reply::with_where(where_, status, fields))
}

#[cfg(test)]
#[path = "propose/tests.rs"]
mod tests;
