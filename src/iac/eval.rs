use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::config::LinkedProject;

use super::change_set::Diagnostic;
use super::compiler::{
    normalize_resource_env, project_definition_to_graph, unknown_field_diagnostics,
};
use super::graph::RailwayGraph;
use super::partial::parse_partial_name;

/// Capabilities this CLI honours. SDKs refuse to emit a feature that is not listed.
pub const IAC_FEATURES: &[&str] = &[
    "variables-policy",
    "environments",
    "pr-context",
    "environment-owned-branch",
];

pub struct EvaluatedFile {
    pub file: PathBuf,
    pub graph: RailwayGraph,
    pub partial: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
    /// What the evaluation printed, as it printed it (its objects in the order the file wrote them).
    /// Read by the local engine, which is not built on Windows.
    #[cfg_attr(windows, allow(dead_code))]
    pub output: String,
}

/// Linked project + command, matching the JSON the legacy TS runner sent as `context`.
#[derive(Clone, Debug, Default)]
pub struct EvalContext {
    pub command: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub environment_id: Option<String>,
    pub environment: Option<String>,
    pub environment_name: Option<String>,
    pub pr: Option<PrContext>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrContext {
    pub number: i64,
    pub branch: Option<String>,
    pub base: Option<String>,
    /// The environment is a PR environment, but this token could not read the
    /// source environment's name. `base` stays unset. Evaluation throws if the
    /// config reads it, instead of planning against a silent null.
    pub base_unavailable: bool,
}

impl EvalContext {
    pub fn from_linked_project(linked: &LinkedProject, command: &str) -> Self {
        let environment = linked.environment_name.clone();
        Self {
            command: Some(command.to_string()),
            project_id: Some(linked.project.clone()),
            project_name: linked.name.clone(),
            environment_id: linked.environment.clone(),
            environment: environment.clone(),
            environment_name: environment,
            pr: None,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "command": self.command,
            "projectId": self.project_id,
            "projectName": self.project_name,
            "environmentId": self.environment_id,
            "environment": self.environment,
            "environmentName": self.environment_name,
            "pr": self.pr.as_ref().map(|pr| {
                let mut value = json!({
                    "number": pr.number,
                    "branch": pr.branch,
                    "base": pr.base,
                });
                if pr.base_unavailable {
                    value["baseUnavailable"] = json!(true);
                }
                value
            }),
            "features": IAC_FEATURES,
        })
    }
}

pub fn evaluate_file(file: &Path) -> Result<EvaluatedFile> {
    evaluate_file_with_context(file, &EvalContext::default())
}

pub fn evaluate_file_with_context(file: &Path, ctx: &EvalContext) -> Result<EvaluatedFile> {
    evaluate_file_with_lend(file, ctx, None)
}

/// [`evaluate_file_with_context`], with the `railway` package LENT to a JavaScript or TypeScript file whose own
/// resolution finds none (`lend` is that package's `package.json`): a resolve hook in the evaluating `node` answers
/// `railway` and `railway/...` from there only after the file's own resolution failed, and a load hook reads
/// `.railway/railway.{ts,js}` as an ES module whatever the repository's package.json says. Nothing is installed into the
/// repository.
///
/// `railway/iac` asks the CLI that evaluates it for its version (`$_ --version`, 5.42.1 or newer); the evaluating
/// child is told this CLI (`cli`, else this executable).
pub fn evaluate_file_with_lend(
    file: &Path,
    ctx: &EvalContext,
    lend: Option<(&Path, Option<&Path>)>,
) -> Result<EvaluatedFile> {
    evaluate_file_with_run(file, ctx, lend, None)
}

/// How a caller has `node` started for a JavaScript or TypeScript file, in place of `node` with this process's whole
/// environment and no limits. Made by the local engine, which is not built on Windows.
#[cfg_attr(windows, allow(dead_code))]
pub struct NodeRun<'a> {
    /// `node`, as a command whose environment the caller has made; the evaluator adds only its own variables.
    pub command: &'a dyn Fn() -> Command,
    /// Flags for node before the evaluator's own (its permission model's, say).
    pub flags: Vec<String>,
    /// Node strips TypeScript's types by itself: `--experimental-strip-types` is left out.
    pub strips_types: bool,
    /// How long the evaluation may take before it is stopped.
    pub timeout: Option<Duration>,
}

/// [`evaluate_file_with_lend`], with node started as `run` says (JavaScript and TypeScript only).
pub fn evaluate_file_with_run(
    file: &Path,
    ctx: &EvalContext,
    lend: Option<(&Path, Option<&Path>)>,
    run: Option<&NodeRun>,
) -> Result<EvaluatedFile> {
    let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let context_json = ctx.to_json().to_string();
    let ext = file
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (payload, output) = match ext.as_str() {
        "py" => evaluate_python(&file, &context_json)?,
        "go" => evaluate_go(&file, &context_json)?,
        "ts" | "mts" | "cts" | "js" | "mjs" | "cjs" => {
            evaluate_javascript(&file, &context_json, lend, run)?
        }
        other => bail!("Unsupported IaC file extension: .{other}"),
    };
    let partial = parse_partial_name(payload.get("partial").and_then(Value::as_str))
        .map_err(|err| anyhow::anyhow!(err))?;
    let project = payload
        .get("project")
        .cloned()
        .or_else(|| payload.get("graph").cloned())
        .unwrap_or(payload.clone());
    let project = normalize_project(project);
    let diagnostics = unknown_field_diagnostics(&project);
    let graph = project_definition_to_graph(&project);
    Ok(EvaluatedFile {
        file,
        graph,
        partial,
        diagnostics,
        output,
    })
}

pub(crate) fn normalize_project(mut project: Value) -> Value {
    if project.get("resources").is_none() {
        if let Some(resources) = project.get("Resources").cloned() {
            project["resources"] = resources;
        }
    }
    if let Some(resources) = project.get_mut("resources").and_then(Value::as_array_mut) {
        for resource in resources {
            if resource.get("address").is_none() {
                let kind = resource
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("service");
                let name = resource
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("web");
                resource["address"] = json!(format!("{kind}.{name}"));
            }
            if resource.get("kind").is_none()
                && resource.get("type").and_then(Value::as_str) == Some("service")
            {
                resource["kind"] = json!("empty");
            }
            if let Some(start) = resource.get("start").cloned() {
                if resource.get("deploy").is_none() {
                    resource["deploy"] = json!({});
                }
                if resource["deploy"].get("startCommand").is_none() {
                    resource["deploy"]["startCommand"] = start;
                }
            }
            if let Some(build) = resource.get("build").cloned() {
                if build.is_string() {
                    resource["build"] = json!({ "buildCommand": build });
                }
            }
            normalize_resource_env(resource);
        }
    }
    if project.get("name").is_none() {
        project["name"] = json!("app");
    }
    project
}

fn with_eval_context(command: &mut Command, context_json: &str) {
    command.env("RAILWAY_IAC_CONTEXT", context_json);
}

fn evaluate_python(file: &Path, context_json: &str) -> Result<(Value, String)> {
    let script = r#"
import importlib.util, inspect, json, os, sys
path = sys.argv[1]
payload = json.loads(os.environ.get("RAILWAY_IAC_CONTEXT") or "{}")

def make_ctx(payload):
    try:
        from railway_sdk import create_railway_context
        return create_railway_context(payload)
    except Exception:
        class _Shared:
            def __getattr__(self, name):
                if name.startswith("_"):
                    raise AttributeError(name)
                return {"type": "sharedReference", "name": name}
        class _Ctx(dict):
            def __init__(self, p):
                super().__init__(p)
                env = p.get("environment") or p.get("environmentName")
                self.environment = env
                self.environmentName = env
                self.shared = _Shared()
            def is_environment(self, name):
                return self.environment == name
            def random_string(self, label="random", bytes=12):
                import hashlib
                seed = f"railway-iac:{self.environment or 'default'}:{label}"
                return hashlib.sha256(seed.encode()).hexdigest()[: bytes * 2]
        return _Ctx(payload)

ctx = make_ctx(payload)
spec = importlib.util.spec_from_file_location("railway_sdk_user", path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
partial = getattr(mod, "PARTIAL", None) or getattr(mod, "Partial", None) or getattr(mod, "partial", None)
candidate = getattr(mod, "main", None) or getattr(mod, "Railway", None) or getattr(mod, "default", None)
if callable(candidate):
    try:
        params = list(inspect.signature(candidate).parameters.values())
    except (TypeError, ValueError):
        params = [None]
    project = candidate() if not params else candidate(ctx)
else:
    project = candidate
if hasattr(project, "to_graph"):
    project = project.to_graph()
print(json.dumps({"partial": partial, "project": project}, default=str))
"#;
    let mut command = Command::new("python3");
    command.args(["-c", script, &file.to_string_lossy()]);
    with_eval_context(&mut command, context_json);
    let output = command
        .output()
        .context("Failed to run python3 to evaluate .railway/railway.py")?;
    decode_eval_output("python3", &output)
}

fn evaluate_go(file: &Path, context_json: &str) -> Result<(Value, String)> {
    let dir = file
        .parent()
        .context("Go IaC file has no parent directory")?;
    let wrapper = dir.join("railway_iac_eval_main.go");
    let has_partial = fs::read_to_string(file)
        .unwrap_or_default()
        .contains("Partial");
    fs::write(&wrapper, go_eval_wrapper(has_partial))?;
    let mut command = Command::new("go");
    command
        .args([
            "run",
            file.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("railway.go"),
            wrapper
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("railway_iac_eval_main.go"),
        ])
        .current_dir(dir);
    with_eval_context(&mut command, context_json);
    let output = command.output();
    let _ = fs::remove_file(&wrapper);
    decode_eval_output(
        "go run",
        &output.context("Failed to run go to evaluate .railway/railway.go")?,
    )
}

fn go_eval_wrapper(include_partial: bool) -> String {
    let payload = if include_partial {
        r#"map[string]any{"partial": Partial, "project": railwayIacGraph(result)}"#
    } else {
        r#"map[string]any{"project": railwayIacGraph(result)}"#
    };
    format!(
        r#"package main
import (
  "encoding/json"
  "os"
  "reflect"
  "strings"
)

func railwayIacContextValue(fnType reflect.Type) reflect.Value {{
  raw := os.Getenv("RAILWAY_IAC_CONTEXT")
  var payload map[string]any
  _ = json.Unmarshal([]byte(raw), &payload)
  in := fnType.In(0)
  arg := reflect.New(in).Elem()
  railwayIacFillValue(arg, payload)
  return arg
}}

func railwayIacFillValue(v reflect.Value, payload map[string]any) {{
  if v.Kind() == reflect.Pointer {{
    if v.IsNil() {{
      v.Set(reflect.New(v.Type().Elem()))
    }}
    railwayIacFillValue(v.Elem(), payload)
    return
  }}
  if v.Kind() != reflect.Struct {{
    return
  }}
  t := v.Type()
  for i := 0; i < t.NumField(); i++ {{
    field := t.Field(i)
    if !field.IsExported() {{
      continue
    }}
    name := strings.ToLower(field.Name)
    if field.Type.Kind() == reflect.Slice && field.Type.Elem().Kind() == reflect.String {{
      for _, key := range []string{{field.Name, name}} {{
        raw, ok := payload[key].([]any)
        if !ok {{
          continue
        }}
        out := reflect.MakeSlice(field.Type, 0, len(raw))
        for _, item := range raw {{
          text, ok := item.(string)
          if !ok {{
            continue
          }}
          out = reflect.Append(out, reflect.ValueOf(text))
        }}
        v.Field(i).Set(out)
        break
      }}
      continue
    }}
    if field.Type.Kind() != reflect.String {{
      continue
    }}
    keys := []string{{field.Name, name}}
    switch name {{
    case "command":
      keys = append(keys, "command")
    case "projectid":
      keys = append(keys, "projectId")
    case "projectname":
      keys = append(keys, "projectName")
    case "environmentid":
      keys = append(keys, "environmentId")
    case "environment":
      keys = append(keys, "environment", "environmentName")
    case "environmentname":
      keys = append(keys, "environmentName", "environment")
    }}
    for _, key := range keys {{
      if text, ok := payload[key].(string); ok && text != "" {{
        v.Field(i).SetString(text)
        break
      }}
    }}
  }}
}}

func railwayIacGraph(project reflect.Value) any {{
  if method := project.MethodByName("Graph"); method.IsValid() {{
    return method.Call(nil)[0].Interface()
  }}
  return project.Interface()
}}

func main() {{
  fn := reflect.ValueOf(Railway)
  var result reflect.Value
  if fn.Type().NumIn() == 0 {{
    result = fn.Call(nil)[0]
  }} else {{
    result = fn.Call([]reflect.Value{{railwayIacContextValue(fn.Type())}})[0]
  }}
  out, err := json.Marshal({payload})
  if err != nil {{ panic(err) }}
  os.Stdout.Write(out)
}}
"#
    )
}

/// The lend's hooks, registered by `--import` in the evaluating child.
const LEND_HOOK: &str = r#"
const lent = process.env.RAILWAY_IAC_LENT;
export async function resolve(specifier, context, nextResolve) {
  try {
    return await nextResolve(specifier, context);
  } catch (error) {
    if (lent && (specifier === "railway" || specifier.startsWith("railway/")) && error && error.code === "ERR_MODULE_NOT_FOUND") return nextResolve(specifier, { ...context, parentURL: lent });
    throw error;
  }
}
export async function load(url, context, nextLoad) {
  // The CLI imports the file with a `?t=` query (a fresh import each time): read past it.
  const own = /\/\.railway\/railway\.(ts|js)(\?[^/]*)?$/.exec(url);
  return nextLoad(url, own ? { ...context, format: own[1] === "ts" ? "module-typescript" : "module" } : context);
}
"#;

fn lend_register() -> String {
    let encode = |text: &str| -> String {
        let mut out = String::new();
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    };
    let hook = format!("data:text/javascript,{}", encode(LEND_HOOK));
    let register = format!(
        "import {{ register }} from \"node:module\"; register({});",
        serde_json::to_string(&hook).unwrap_or_default()
    );
    format!("data:text/javascript,{}", encode(&register))
}

fn evaluate_javascript(
    file: &Path,
    context_json: &str,
    lend: Option<(&Path, Option<&Path>)>,
    run: Option<&NodeRun>,
) -> Result<(Value, String)> {
    let script = r#"
import { createHash } from "node:crypto";
import { pathToFileURL } from "node:url";
const file = process.argv[1];
const input = JSON.parse(process.env.RAILWAY_IAC_CONTEXT || "{}");
const environment = input.environment ?? input.environmentName ?? undefined;
function fallbackContext(payload) {
  return {
    ...payload,
    ...(environment ? { environment, environmentName: environment } : {}),
    isEnvironment: (name) => environment === name,
    randomString: (label = "random", bytes = 12) =>
      createHash("sha256")
        .update(`railway-iac:${environment ?? "default"}:${label}`)
        .digest("hex")
        .slice(0, bytes * 2),
    shared: new Proxy({}, {
      get: (_target, name) => {
        if (typeof name !== "string" || name.startsWith("_")) return undefined;
        return { type: "sharedReference", name };
      },
    }),
  };
}
let ctx = fallbackContext(input);
try {
  const iac = await import("railway/iac");
  if (typeof iac.createRailwayContext === "function") {
    ctx = iac.createRailwayContext(input);
  }
} catch {}
if (input.pr && input.pr.baseUnavailable) {
  const pr = { ...(ctx.pr ?? {}), ...input.pr };
  Object.defineProperty(pr, "base", {
    enumerable: true,
    get() {
      throw new Error("ctx.pr.base is unset because this token cannot read the source environment name. The plan can still run. Use an account token, or a CLI that can read sourceEnvironmentName, to branch on the base environment.");
    },
  });
  ctx = { ...ctx, pr };
}
const mod = await import(`${pathToFileURL(file).href}?t=${Date.now()}`);
const partial = mod.partial ?? mod.PARTIAL ?? mod.Partial ?? undefined;
let exported = mod.default ?? mod.main ?? mod.Railway ?? mod;
while (exported && typeof exported === "object" && "default" in exported && exported.name == null && exported.resources == null) {
  exported = exported.default;
}
const projectFactory = (name, definition = {}) => {
  const resources = (definition.resources ?? definition.services ?? []).flat?.() ?? definition.resources ?? [];
  return { name, ...definition, resources };
};
const project = typeof exported === "function" ? await exported(ctx, projectFactory) : exported;
const graph = project && typeof project === "object" && "to_graph" in project ? project.to_graph() : project;
process.stdout.write(JSON.stringify({ partial, project: graph }));
"#;
    let mut command = run.map_or_else(|| Command::new("node"), |run| (run.command)());
    if let Some(run) = run {
        command.args(&run.flags);
    }
    if !run.is_some_and(|run| run.strips_types) {
        command.arg("--experimental-strip-types");
    }
    command.arg("--disable-warning=ExperimentalWarning");
    if let Some((lend, cli)) = lend {
        command.args(["--import".to_string(), lend_register()]);
        // The CLI named, else the one the shell said started this process (`$_`), else this executable.
        if let Some(cli) = cli.map(Path::to_path_buf).or_else(|| {
            if std::env::var_os("_").is_some() {
                None
            } else {
                std::env::current_exe().ok()
            }
        }) {
            command.env("_", cli);
        }
        let url = url::Url::from_file_path(lend)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("file://{}", lend.display()));
        command.env("RAILWAY_IAC_LENT", url);
    }
    command.args([
        "--input-type=module",
        "-e",
        script,
        "--",
        &file.to_string_lossy(),
    ]);
    with_eval_context(&mut command, context_json);
    if let Some(modules) = nearest_node_modules(file) {
        command.env("NODE_PATH", modules);
    }
    let output = match run.and_then(|run| run.timeout) {
        Some(limit) => output_within(&mut command, limit),
        None => command.output().map_err(anyhow::Error::from),
    }
    .context("Failed to run node to evaluate the IaC file")?;
    decode_eval_output("node", &output)
}

/// `command`'s output, the program stopped (and an error) when it runs past `limit`.
fn output_within(command: &mut Command, limit: Duration) -> Result<std::process::Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                // A read error leaves what was read: the output is only shown to say what went wrong.
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!(
                "it did not finish within {} seconds, and was stopped",
                limit.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn nearest_node_modules(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let candidate = dir.join("node_modules");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

fn decode_eval_output(runtime: &str, output: &std::process::Output) -> Result<(Value, String)> {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        if let Some(help) = missing_authoring_package_help(runtime, &stderr, &stdout) {
            bail!("{help}");
        }
        bail!("{runtime} failed to evaluate IaC file.\n{stderr}\n{stdout}");
    }
    let value = serde_json::from_str(&stdout).with_context(|| {
        format!("{runtime} returned non-JSON output.\nstdout:\n{stdout}\nstderr:\n{stderr}")
    })?;
    Ok((value, stdout))
}

fn missing_authoring_package_help(runtime: &str, stderr: &str, stdout: &str) -> Option<String> {
    let text = format!("{stderr}\n{stdout}");
    match runtime {
        "node" if is_missing_js_railway_package(&text) => Some(
            "The Railway TypeScript SDK is not installed.\n\
             \n\
             `.railway/railway.ts` imports `railway/iac`. Install the package \
             from the repository root, then re-run this command:\n\
             \n\
               npm install railway\n\
             \n\
             or `pnpm add railway` / `yarn add railway` / `bun add railway`."
                .to_string(),
        ),
        "python3" if is_missing_python_railway_package(&text) => Some(
            "The Railway Python SDK is not installed.\n\
             \n\
             `.railway/railway.py` imports `railway_sdk`. Install it, then re-run this command:\n\
             \n\
               pip install railway-sdk"
                .to_string(),
        ),
        "go run" if is_missing_go_railway_package(&text) => Some(
            "The Railway Go SDK is not installed.\n\
             \n\
             `.railway/railway.go` imports `github.com/railwayapp/railway-go-sdk`. \
             From `.railway/`, run:\n\
             \n\
               go get github.com/railwayapp/railway-go-sdk"
                .to_string(),
        ),
        _ => None,
    }
}

fn is_missing_js_railway_package(text: &str) -> bool {
    let missing_module = text.contains("ERR_MODULE_NOT_FOUND")
        || text.contains("Cannot find package")
        || text.contains("Cannot find module");
    missing_module
        && (text.contains("package 'railway'")
            || text.contains("package \"railway\"")
            || text.contains("'railway/iac'")
            || text.contains("\"railway/iac\"")
            || text.contains("/railway/iac")
            || text.contains("imported from") && text.contains("'railway'"))
}

fn is_missing_python_railway_package(text: &str) -> bool {
    text.contains("ModuleNotFoundError") && text.contains("railway_sdk")
}

fn is_missing_go_railway_package(text: &str) -> bool {
    (text.contains("cannot find module") || text.contains("cannot find package"))
        && text.contains("railway-go-sdk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_node_missing_railway_package() {
        let stderr = r#"node:internal/modules/package_json_reader:301
  throw new ERR_MODULE_NOT_FOUND(packageName, fileURLToPath(base), null);
        ^

Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'railway' imported from /tmp/.railway-config-pull-ioRDH0/railway.ts
"#;
        let help = missing_authoring_package_help("node", stderr, "").unwrap();
        assert!(help.contains("npm install railway"));
        assert!(help.contains("railway/iac"));
        assert!(!help.contains("package_json_reader"));
    }

    #[test]
    fn ignores_unrelated_node_module_errors() {
        let stderr = "Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'left-pad'";
        assert!(missing_authoring_package_help("node", stderr, "").is_none());
    }
}
