//! The local sandbox tools: listing, arguments, command building, the engine's
//! answers, and the whole protocol against an in-process stand-in for
//! tcp-proxy's `/ws/exec` and `/ws/files` (no network, no sandbox).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;

fn listing(names: &[&str]) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools":
        names.iter().map(|n| json!({ "name": n, "inputSchema": { "type": "object" } })).collect::<Vec<_>>()
    } })
}

fn names(msg: &Value) -> Vec<String> {
    msg["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn code_of(result: &Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    result["structuredContent"]["error"]["code"]
        .as_str()
        .unwrap()
}

// ---- listing ------------------------------------------------------------------------------------------------

/// What a first-time user must not be pointed at without the gated hosted
/// tools: a gated tool, or the stack engine their sandboxes do not run.
const GATED_WORDS: [&str; 10] = [
    "sandbox-status",
    "sandbox-check",
    "sandbox-fork",
    "sandbox-save",
    "railway stack",
    "stack up",
    "stack exec",
    "stack job",
    "Railway file",
    "engine",
];

/// Every description in the local tools a listing carries: each tool's, and
/// each input's at any depth.
fn local_descriptions(msg: &Value) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, v) in map {
                    match (k.as_str(), v) {
                        ("description", Value::String(s)) => out.push(s.clone()),
                        _ => walk(v, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for tool in msg["result"]["tools"].as_array().unwrap() {
        if TOOL_NAMES.contains(&tool["name"].as_str().unwrap()) {
            let mut tool = tool.clone();
            // The output's shape is not read as prose.
            tool.as_object_mut().unwrap().remove("outputSchema");
            walk(&tool, &mut out);
        }
    }
    out
}

#[test]
fn local_tools_are_listed_beside_create_sandbox() {
    // Signed out, or a server without create-sandbox: nothing is added.
    for hosted in [
        &["list-projects", "list-services"][..],
        &["list-projects", "sandbox-fork", "sandbox-status"][..],
        &[][..],
    ] {
        let mut msg = listing(hosted);
        let merged = merge_into_listing(&mut msg);
        assert!(merged.listed.is_empty(), "{hosted:?}");
        assert_eq!(names(&msg), hosted.to_vec());
    }

    // Master's ungated tools: the local tools follow create-sandbox.
    let mut open = listing(&["list-projects", "create-sandbox", "list-sandboxes"]);
    let merged = merge_into_listing(&mut open);
    assert_eq!(merged.listed, TOOL_NAMES.to_vec());
    assert_eq!(merged.tier, Tier::Open);
    assert_eq!(
        names(&open),
        vec![
            "list-projects",
            "create-sandbox",
            "list-sandboxes",
            EXEC_TOOL,
            READ_TOOL,
            EDIT_TOOL
        ]
    );
    // Each definition is a whole tool.
    for tool in &open["result"]["tools"].as_array().unwrap()[3..] {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["description"].as_str().unwrap().len() > 40);
        assert!(tool["annotations"].is_object());
    }

    // With the gated tools too, the same tools.
    for gate in ["sandbox-fork", "sandbox-status"] {
        let mut gated = listing(&["create-sandbox", gate]);
        let merged = merge_into_listing(&mut gated);
        assert_eq!(merged.listed, TOOL_NAMES.to_vec());
        assert_eq!(merged.tier, Tier::Gated);
    }
}

#[test]
fn without_the_gated_tools_no_description_names_them_or_the_engine() {
    let mut open = listing(&["create-sandbox", "list-sandboxes"]);
    merge_into_listing(&mut open);
    let said = local_descriptions(&open);
    assert!(said.len() > 20, "{said:?}");
    for text in &said {
        for word in GATED_WORDS {
            assert!(!text.contains(word), "{word:?} in {text:?}");
        }
    }
    // The inputs are the same whichever text is shown, except the edit
    // inputs only an engine uses: those are not listed at all.
    let mut gated = listing(&["create-sandbox", "sandbox-fork"]);
    merge_into_listing(&mut gated);
    for i in 2..5 {
        let keys = |msg: &Value| {
            let mut keys: Vec<String> = msg["result"]["tools"][i]["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            keys.sort();
            keys
        };
        let mut expected = keys(&gated);
        if open["result"]["tools"][i]["name"] == EDIT_TOOL {
            for unused in ["as", "key", "waitSec"] {
                assert!(expected.contains(&unused.to_string()), "{unused}");
            }
            expected.retain(|k| !["as", "key", "waitSec"].contains(&k.as_str()));
            assert_eq!(expected, vec!["edits", "environmentId", "sandbox"]);
        }
        assert_eq!(keys(&open), expected);
    }
    // No listed input says it is not used.
    for text in &said {
        assert!(!text.contains("Not used"), "{text:?}");
    }
}

#[test]
fn with_the_gated_tools_the_full_text_is_unchanged() {
    let mut gated = listing(&["create-sandbox", "sandbox-status"]);
    assert_eq!(merge_into_listing(&mut gated).tier, Tier::Gated);
    let edit = &gated["result"]["tools"][4];
    assert_eq!(edit["name"], EDIT_TOOL);
    assert_eq!(
        edit["description"],
        "Change files in a sandbox: replace an exact string, write a whole file, delete or rename. \
Overwriting or deleting an existing file needs its hash from read-in-sandbox; a replace needs only its old string. \
Every edit is checked before any is written. With the stack engine running in the sandbox, the edits apply all or \
none and are recorded under `as`; without one they are written straight to the files and the answer says \
`engine: false` (`as`, `key` and `waitSec` then do nothing). Relative paths are under the sandbox's working \
directory. To run commands use exec-in-sandbox."
    );
    let input = &edit["inputSchema"]["properties"];
    assert_eq!(
        input["as"]["description"],
        "Your name, recorded with the change."
    );
    assert_eq!(
        input["key"]["description"],
        "Repeat-safe key: the same key answers the first edit and never applies twice."
    );
    assert_eq!(
        input["waitSec"]["description"],
        "Wait up to this long for the change to go live (default 0)."
    );
    // exec and read read the same for everyone.
    let mut open = listing(&["create-sandbox"]);
    merge_into_listing(&mut open);
    for i in 0..2 {
        assert_eq!(
            open["result"]["tools"][1 + i],
            gated["result"]["tools"][2 + i]
        );
    }
}

#[test]
fn a_paged_listing_is_gated_over_all_its_pages_and_merged_once() {
    let page = |names: &[&str], cursor: Option<&str>| {
        let mut msg = listing(names);
        if let Some(c) = cursor {
            msg["result"]["nextCursor"] = json!(c);
        }
        msg
    };
    // The gated tool is on the first page; the local tools go on the last.
    let mut pages = Listing::default();
    let mut first = page(&["create-sandbox", "list-projects"], Some("p2"));
    assert_eq!(pages.page(&mut first), None);
    assert_eq!(names(&first), vec!["create-sandbox", "list-projects"]);
    let mut last = page(&["list-services", EDIT_TOOL], None);
    let merged = pages.page(&mut last).unwrap();
    assert_eq!(merged.listed, vec![EXEC_TOOL, READ_TOOL]);
    // A hosted name on any page wins.
    assert_eq!(merged.shadowed, vec![EDIT_TOOL]);
    assert_eq!(
        names(&last),
        vec!["list-services", EDIT_TOOL, EXEC_TOOL, READ_TOOL]
    );

    // The next listing starts afresh: without create-sandbox, nothing.
    let mut first = page(&["list-projects"], Some("p2"));
    assert_eq!(pages.page(&mut first), None);
    let mut last = page(&["list-services"], None);
    assert!(pages.page(&mut last).unwrap().listed.is_empty());
}

#[test]
fn a_hosted_tool_with_the_same_name_wins() {
    let mut msg = listing(&["create-sandbox", READ_TOOL]);
    let merged = merge_into_listing(&mut msg);
    assert_eq!(merged.shadowed, vec![READ_TOOL]);
    assert_eq!(merged.listed, vec![EXEC_TOOL, EDIT_TOOL]);
    let listed = names(&msg);
    assert_eq!(listed.iter().filter(|n| *n == READ_TOOL).count(), 1);
    // The hosted definition is the one kept.
    assert_eq!(
        msg["result"]["tools"][1]["inputSchema"],
        json!({ "type": "object" })
    );
}

#[test]
fn only_a_call_of_a_local_tool_is_recognised() {
    let call = |name: &str| json!({ "method": "tools/call", "params": { "name": name } });
    assert_eq!(local_call_name(&call(EXEC_TOOL)), Some(EXEC_TOOL));
    assert_eq!(local_call_name(&call("sandbox-run")), None);
    assert_eq!(
        local_call_name(&json!({ "method": "tools/list", "params": { "name": EXEC_TOOL } })),
        None
    );
}

// ---- answers and targets ------------------------------------------------------------------------------------

#[test]
fn errors_carry_a_code_a_message_and_a_next_step() {
    let result = ToolError::arg("hash_required", "Deleting a.ts needs its hash.")
        .detail(json!({ "path": "a.ts" }))
        .next(next_call(
            READ_TOOL,
            json!({ "paths": ["a.ts"] }),
            "read_file",
        ))
        .into_result();
    assert_eq!(code_of(&result), "hash_required");
    let error = &result["structuredContent"]["error"];
    assert_eq!(error["source"], "local");
    assert_eq!(error["retryable"], false);
    assert_eq!(error["detail"]["path"], "a.ts");
    assert_eq!(error["next"][0]["tool"], READ_TOOL);
    assert_eq!(
        result["content"][0]["text"],
        "Deleting a.ts needs its hash."
    );
}

#[test]
fn the_target_comes_from_the_call_then_this_machine() {
    let active = Target {
        sandbox_id: "sbx-a".into(),
        environment_id: "env-a".into(),
    };
    let defaults = TargetDefaults {
        active: Some(active.clone()),
        known: HashMap::from([("sbx-k".to_string(), "env-k".to_string())]),
        linked_environment: Some("env-l".into()),
    };
    assert_eq!(resolve_target(None, None, &defaults).unwrap(), active);
    assert_eq!(
        resolve_target(Some("sbx-k".into()), None, &defaults)
            .unwrap()
            .environment_id,
        "env-k"
    );
    assert_eq!(
        resolve_target(Some("sbx-k".into()), Some("env-x".into()), &defaults)
            .unwrap()
            .environment_id,
        "env-x"
    );
    assert_eq!(
        resolve_target(Some("sbx-new".into()), None, &defaults)
            .unwrap()
            .environment_id,
        "env-l"
    );
    let none = TargetDefaults::default();
    assert_eq!(
        resolve_target(None, None, &none).unwrap_err().code,
        "sandbox_required"
    );
    assert_eq!(
        resolve_target(Some("sbx".into()), None, &none)
            .unwrap_err()
            .code,
        "environment_required"
    );
}

#[test]
fn content_hash_is_the_engines() {
    // The first 16 hex digits of SHA-256.
    assert_eq!(content_hash(b""), "e3b0c44298fc1c14");
    assert_eq!(content_hash(b"abc"), "ba7816bf8f01cfea");
}

#[test]
fn relative_paths_resolve_under_the_root() {
    assert_eq!(absolute("/work/app", "src/a.ts"), "/work/app/src/a.ts");
    assert_eq!(absolute("/work/app/", "./src/a.ts"), "/work/app/src/a.ts");
    assert_eq!(absolute("/work/app", "/etc/hosts"), "/etc/hosts");
    assert_eq!(absolute("/work/app", "."), "/work/app");
}

// ---- exec-in-sandbox arguments ------------------------------------------------------------------------------

#[test]
fn exec_arguments_are_checked() {
    let parse = |v: Value| exec::parse(Some(&v));
    let run = parse(json!({ "command": "ls", "cwd": "/w", "env": { "A_1": "x" }, "timeoutSec": 5, "waitSec": 3 }))
        .unwrap();
    assert_eq!(run.wait, Duration::from_secs(3));
    assert!(matches!(
        run.mode,
        exec::Mode::Run {
            timeout_secs: 5,
            ..
        }
    ));
    assert_eq!(
        parse(json!({ "command": "ls" })).unwrap().wait,
        Duration::from_secs(45)
    );

    let code = |v: Value| parse(v).unwrap_err().code;
    assert_eq!(code(json!({})), "exclusive_arguments");
    assert_eq!(
        code(json!({ "command": "ls", "handle": "run:s:agent-0123456789abcdef" })),
        "exclusive_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "stop": true })),
        "exclusive_arguments"
    );
    assert_eq!(code(json!({ "stop": true })), "handle_required");
    assert_eq!(
        code(json!({ "handle": "run:s:agent-0123456789abcdef", "cwd": "/x" })),
        "exclusive_arguments"
    );
    assert_eq!(code(json!({ "command": "" })), "invalid_arguments");
    assert_eq!(code(json!({ "command": "a\u{0}b" })), "invalid_arguments");
    assert_eq!(
        code(json!({ "command": "ls", "waitSec": 51 })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "timeoutSec": 0 })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "env": { "1BAD": "x" } })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "env": { "A": 1 } })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "comand": "typo" })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "command": "ls", "sandbox": "has space" })),
        "invalid_arguments"
    );
    assert_eq!(code(json!("ls")), "invalid_arguments");
    // `key`: up to 128 letters, digits, `_` or `-`, with a command only.
    let keyed = parse(json!({ "command": "ls", "key": "build_1-A" })).unwrap();
    assert!(matches!(keyed.mode, exec::Mode::Run { key: Some(ref k), .. } if k == "build_1-A"));
    assert!(parse(json!({ "command": "ls", "key": "k".repeat(128) })).is_ok());
    for bad in [
        json!("k".repeat(129)),
        json!("a.b"),
        json!("a b"),
        json!(""),
        json!(7),
    ] {
        assert_eq!(
            code(json!({ "command": "ls", "key": bad })),
            "invalid_arguments"
        );
    }
    assert_eq!(
        code(json!({ "handle": "run:s:agent-0123456789abcdef", "key": "k" })),
        "exclusive_arguments"
    );
}

#[test]
fn only_handles_this_tool_gave_are_taken() {
    let read = exec::parse(Some(
        &json!({ "handle": "run:sbx-1:agent-0123456789abcdef" }),
    ))
    .unwrap();
    assert_eq!(read.sandbox.as_deref(), Some("sbx-1"));
    assert_eq!(
        read.mode,
        exec::Mode::ReadBack {
            session: "agent-0123456789abcdef".into()
        }
    );
    let stop = exec::parse(Some(
        &json!({ "handle": "run:sbx-1:agent-0123456789abcdef", "stop": true }),
    ))
    .unwrap();
    assert!(matches!(stop.mode, exec::Mode::Stop { .. }));
    let other = exec::parse(Some(
        &json!({ "sandbox": "sbx-2", "handle": "run:sbx-1:agent-0123456789abcdef" }),
    ));
    assert_eq!(other.unwrap_err().code, "invalid_arguments");
    // A bare session name, someone else's session, or anything malformed.
    for bad in [
        "agent-0123456789abcdef",
        "run:sbx-1:my-session",
        "run:sbx-1:agent-1",
        "run:sbx-1",
        "run::agent-0123456789abcdef",
        "x;y",
    ] {
        assert!(exec::parse_handle(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_command_reaches_the_shell_quoted() {
    let hostile = "echo '$(rm -rf /)'; `id` \"$HOME\"";
    let env = BTreeMap::from([("TOKEN_NAME".to_string(), "a'b; reboot".to_string())]);
    let built = exec::build_command(
        hostile,
        Some("/w/it's here"),
        &env,
        30,
        10,
        "agent-0123456789abcdef",
        exec::RUNS_DIR,
    );
    assert!(built.starts_with("cd -- '/w/it'\\''s here' || exit 1\n"));
    assert!(built.contains("export TOKEN_NAME='a'\\''b; reboot'\n"));
    let quoted = crate::util::shell::shell_quote(hostile);
    assert!(built.contains(&format!("setsid sh -c {quoted} </dev/null &")));
    assert!(built.contains("later 30 kill -USR1 $$"));
    // The stop finds the wrapper by this line in its command line.
    assert!(built.contains("\nn=agent-0123456789abcdef\n"));
    let stop = exec::stop_command("agent-0123456789abcdef", 10, exec::RUNS_DIR);
    assert!(stop.ends_with(" sh agent-0123456789abcdef 10 /tmp/.railway-runs"));
}

#[test]
fn a_stop_says_what_it_found() {
    assert_eq!(exec::parse_stop("gone\n"), Some(exec::StopOutcome::Gone));
    assert_eq!(
        exec::parse_stop("x\nleft\n\n"),
        Some(exec::StopOutcome::Left)
    );
    assert_eq!(exec::parse_stop("none"), Some(exec::StopOutcome::None));
    assert_eq!(exec::parse_stop("lost\n"), Some(exec::StopOutcome::Lost));
    assert_eq!(exec::parse_stop("sh: 1: oops\n"), None);
}

/// The wrapper and the stop run by a real shell, the way the sandbox runs
/// them: the wrapper as the leader of its own process group (the bridge starts
/// each command with `setsid`), the stop as a separate command, never a
/// signal from the bridge. Each test checks that nothing of the command, nor
/// of the wrapper's own timers, is left running.
#[cfg(unix)]
mod wrapper {
    use super::*;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    const SESSION: &str = "agent-00000000000000aa";

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    /// Whether any process is left in process group `pgid`.
    fn group_alive(pgid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(-pgid), None).is_ok()
    }

    async fn wait_gone(check: impl Fn() -> bool, within: Duration) -> bool {
        let until = std::time::Instant::now() + within;
        while std::time::Instant::now() < until {
            if !check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        !check()
    }

    fn spawn(command: &str, timeout: i64, runs: &std::path::Path) -> tokio::process::Child {
        let script = exec::build_command(
            command,
            None,
            &BTreeMap::new(),
            timeout,
            1,
            SESSION,
            runs.to_str().unwrap(),
        );
        tokio::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Start the wrapper on a command that prints the pid of a grandchild
    /// that ignores TERM.
    async fn start(
        command: &str,
        timeout: i64,
        runs: &std::path::Path,
    ) -> (tokio::process::Child, i32) {
        let mut child = spawn(command, timeout, runs);
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let pid: i32 = lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        (child, pid)
    }

    /// The stop, run as the tool runs it: its own command, on its own.
    async fn stop(runs: &std::path::Path) -> String {
        let out = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(exec::stop_command(SESSION, 1, runs.to_str().unwrap()))
            .output()
            .await
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    const STUBBORN: &str = "sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $!; wait";

    #[tokio::test]
    async fn a_stop_from_another_command_ends_the_whole_tree() {
        let runs = tempfile::tempdir().unwrap();
        let (mut child, grandchild) = start(STUBBORN, 600, runs.path()).await;
        let wrapper = child.id().unwrap() as i32;
        assert!(alive(grandchild));
        // The stop does not return before the whole tree is gone, the child
        // that ignores TERM included (KILL after the grace).
        assert_eq!(stop(runs.path()).await, "gone");
        assert!(!alive(grandchild), "the grandchild survived the stop");
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the wrapper ended")
            .unwrap();
        assert_ne!(status.code(), Some(0));
        // The wrapper's timers (the time limit, the KILL) ended with it.
        assert!(
            wait_gone(|| group_alive(wrapper), Duration::from_secs(3)).await,
            "something of the wrapper outlived it"
        );
        // Its records are gone; a second stop finds nothing.
        assert_eq!(stop(runs.path()).await, "none");
    }

    #[tokio::test]
    async fn a_stop_before_the_start_keeps_the_command_from_running() {
        let runs = tempfile::tempdir().unwrap();
        let marker = runs.path().join("ran");
        // A cancel that comes before the command started: the stop runs first.
        assert_eq!(stop(runs.path()).await, "none");
        let command = format!("touch '{}'; sleep 100", marker.display());
        let child = spawn(&command, 600, runs.path());
        let wrapper = child.id().unwrap() as i32;
        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("the wrapper ended at once")
            .unwrap();
        assert_eq!(out.status.code(), Some(143));
        assert!(!marker.exists(), "the command ran");
        assert!(!group_alive(wrapper));
    }

    #[tokio::test]
    async fn a_finished_command_leaves_nothing_running() {
        // Many times: a command that ends at once races the wrapper's timers.
        for _ in 0..20 {
            let runs = tempfile::tempdir().unwrap();
            let child = spawn("echo done", 600, runs.path());
            let wrapper = child.id().unwrap() as i32;
            let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(out.status.code(), Some(0));
            assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
            // The time limit's timer does not sit out its 600 s.
            assert!(
                wait_gone(|| group_alive(wrapper), Duration::from_secs(5)).await,
                "the time limit's timer outlived the command"
            );
            // Only how it ended stays recorded.
            let left: Vec<_> = std::fs::read_dir(runs.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(left, vec![format!("{SESSION}.exit")]);
            assert_eq!(
                std::fs::read_to_string(runs.path().join(format!("{SESSION}.exit"))).unwrap(),
                "0 0\n"
            );
        }
    }

    #[tokio::test]
    async fn the_time_limit_ends_children_left_running_in_the_background() {
        let runs = tempfile::tempdir().unwrap();
        let pid_file = runs.path().join("bg.pid");
        let command = format!(
            "nohup sleep 100 >/dev/null 2>&1 & echo $! > '{}'; echo started",
            pid_file.display()
        );
        let child = spawn(&command, 2, runs.path());
        let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("the time limit ended it")
            .unwrap();
        assert_eq!(out.status.code(), Some(124));
        let bg: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_gone(|| alive(bg), Duration::from_secs(3)).await,
            "the background child outlived the time limit"
        );
        let state = std::process::Command::new("sh")
            .arg("-c")
            .arg(exec::state_command(SESSION, runs.path().to_str().unwrap()))
            .output()
            .unwrap();
        assert_eq!(
            exec::parse_state(&String::from_utf8_lossy(&state.stdout)),
            Some(exec::RunState::Exited {
                code: 124,
                timed_out: true
            })
        );
    }

    #[tokio::test]
    async fn the_time_limit_stops_the_group_and_says_so() {
        let runs = tempfile::tempdir().unwrap();
        let (child, grandchild) = start(STUBBORN, 1, runs.path()).await;
        let wrapper = child.id().unwrap() as i32;
        let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .expect("the time limit ended it")
            .unwrap();
        assert_eq!(out.status.code(), Some(124));
        assert!(String::from_utf8_lossy(&out.stderr).contains(exec::TIMED_OUT_LINE));
        assert!(!alive(grandchild));
        assert!(wait_gone(|| group_alive(wrapper), Duration::from_secs(3)).await);

        // A command that exits 124 by itself is not a time limit.
        let own = spawn("exit 124", 600, runs.path())
            .wait_with_output()
            .await
            .unwrap();
        assert_eq!(own.status.code(), Some(124));
        assert!(!String::from_utf8_lossy(&own.stderr).contains(exec::TIMED_OUT_LINE));
    }
}

// ---- read-in-sandbox ----------------------------------------------------------------------------------------

#[test]
fn read_arguments_are_checked() {
    let code = |v: Value| read::parse(Some(&v)).unwrap_err().code;
    assert_eq!(code(json!({})), "exclusive_arguments");
    assert_eq!(
        code(json!({ "glob": "*.ts", "paths": ["a"] })),
        "exclusive_arguments"
    );
    assert_eq!(code(json!({ "paths": [] })), "too_many_paths");
    let many: Vec<String> = (0..21).map(|i| format!("f{i}")).collect();
    assert_eq!(code(json!({ "paths": many })), "too_many_paths");
    assert_eq!(
        code(json!({ "paths": [{ "path": "a", "from": 5, "to": 2 }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "paths": [{ "path": "a", "from": 0 }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "paths": [{ "path": "a", "lines": 3 }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "search": { "pattern": "(" } })),
        "pattern_invalid"
    );
    assert_eq!(
        code(json!({ "search": { "pattern": "x", "max": 0 } })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "search": { "pattern": "x", "extra": 1 } })),
        "invalid_arguments"
    );

    let (_, _, mode) = read::parse(Some(
        &json!({ "paths": ["a.ts", { "path": "b.ts", "from": 2 }] }),
    ))
    .unwrap();
    assert_eq!(
        mode,
        read::Mode::Paths(vec![
            read::PathAsk {
                path: "a.ts".into(),
                from: None,
                to: None
            },
            read::PathAsk {
                path: "b.ts".into(),
                from: Some(2),
                to: None
            },
        ])
    );
}

#[test]
fn lines_are_cut_as_asked() {
    let text = "one\ntwo\nthree\n";
    let all = read::cut_lines(text, None, None);
    assert_eq!(
        (all.from, all.to, all.total, all.truncated),
        (1, 3, 3, false)
    );
    assert_eq!(all.content, text);
    let mid = read::cut_lines(text, Some(2), Some(2));
    assert_eq!((mid.content.as_str(), mid.from, mid.to), ("two\n", 2, 2));
    let past = read::cut_lines(text, Some(9), None);
    assert_eq!((past.content.as_str(), past.total), ("", 3));
    // No newline at the end still counts the last line.
    assert_eq!(read::cut_lines("a\nb", None, None).total, 2);

    let big = "x".repeat(200 * 1024) + "\n" + &"y".repeat(100 * 1024) + "\n";
    let cut = read::cut_lines(&big, None, None);
    assert!(cut.truncated);
    assert_eq!(cut.to, 1);
    let huge = "é".repeat(read::FILE_BYTES);
    let one = read::cut_lines(&huge, None, None);
    assert!(one.truncated && one.content.len() <= read::FILE_BYTES);
}

#[test]
fn a_large_file_read_by_range_counts_lines_as_a_whole_read_does() {
    // The sandbox's answer for lines 2-3 of "l1\nl2\nl3\nl4" (no last newline).
    let got = read::parse_range_output("#a7bcc066fe4c9a49 3 0 text\nl2\nl3\n", 11, Some(2));
    let whole = read::cut_lines("l1\nl2\nl3\nl4", Some(2), Some(3));
    assert_eq!(
        got,
        Some(read::Ranged::Text {
            hash: "a7bcc066fe4c9a49".into(),
            cut: whole
        })
    );
    let past = read::parse_range_output("#a7bcc066fe4c9a49 3 0 text\n", 11, Some(9));
    let Some(read::Ranged::Text { cut, .. }) = past else {
        panic!("{past:?}")
    };
    assert_eq!((cut.from, cut.to, cut.total), (9, 8, 4));
    assert_eq!(read::parse_range_output("#unreadable\n", 11, Some(2)), None);
}

#[test]
fn globs_match_workspace_paths() {
    let matches = |glob: &str, path: &str| {
        regex::Regex::new(&read::glob_to_regex(glob))
            .unwrap()
            .is_match(path)
    };
    assert!(matches("src/**/*.ts", "src/a.ts"));
    assert!(matches("src/**/*.ts", "src/x/y/a.ts"));
    assert!(!matches("src/**/*.ts", "lib/a.ts"));
    assert!(matches("*.ts", "a.ts"));
    assert!(!matches("*.ts", "src/a.ts"));
    assert!(matches("**/*.test.ts", "a.test.ts"));
    assert!(matches("**/*.{ts,tsx}", "x/h.tsx"));
    assert!(matches("src/handle?", "src/handle1"));
    assert!(!matches("a.b", "axb"));
    assert!(matches("./a(1)[2]+$.txt", "a(1)[2]+$.txt"));
    assert_eq!(read::glob_to_regex("**"), "^.*$");
}

#[test]
fn listing_and_search_commands_carry_the_pattern_only_quoted() {
    let hostile = "'; touch /pwned; echo '";
    let glob = read::glob_command(hostile);
    assert!(glob.starts_with("sh -c '"));
    assert!(glob.contains(&format!(
        " sh {} ",
        crate::util::shell::shell_quote(&read::glob_to_regex(hostile))
    )));
    assert!(!glob.contains("; touch /pwned;") || glob.contains("'\\''; touch /pwned; echo '\\''"));

    let ask = read::SearchAsk {
        pattern: hostile.to_string(),
        path: None,
        glob: None,
        context: 2,
        max: 10,
    };
    let search = read::search_command(&ask);
    assert!(search.ends_with(&format!(
        "{} 2 . {}",
        crate::util::shell::shell_quote(hostile),
        read::SEARCH_SECS
    )));
    // The pattern is passed as `-e "$1"`, never spliced into the script.
    assert!(search.contains("-e \"$1\""));
}

#[test]
fn a_search_looks_only_where_it_is_asked() {
    assert_eq!(read::glob_root("root/proof/**/*.ts"), "root/proof");
    assert_eq!(read::glob_root("./src/app/*.ts"), "src/app");
    assert_eq!(read::glob_root("/srv/a/b.txt"), "srv/a");
    assert_eq!(read::glob_root("**/*.ts"), ".");
    assert_eq!(read::glob_root("*.md"), ".");
    assert_eq!(read::glob_root("src/{a,b}/x.ts"), "src");
    assert_eq!(read::glob_root("../x/*.ts"), ".");
    let ask = |path: Option<&str>, glob: Option<&str>| read::SearchAsk {
        pattern: "needle".into(),
        path: path.map(String::from),
        glob: glob.map(String::from),
        context: 0,
        max: 10,
    };
    // Never `/` walked whole: the path asked, else the glob's directories,
    // else the working directory.
    assert_eq!(
        read::search_root(&ask(Some("/root/proof"), Some("**/*.ts"))),
        "/root/proof"
    );
    assert_eq!(
        read::search_root(&ask(None, Some("root/proof/**/*.ts"))),
        "root/proof"
    );
    assert_eq!(read::search_root(&ask(None, None)), ".");
    assert!(
        read::search_command(&ask(None, Some("root/proof/**/*.ts"))).contains(" root/proof 40")
    );
    // The search itself is bounded in the sandbox, its whole group killed.
    assert!(read::search_command(&ask(None, None)).contains("kill -KILL -\"$g\""));
    assert!(read::glob_command("root/proof/**/*.ts").ends_with(" root/proof"));
}

#[test]
fn glob_output_is_read_and_capped() {
    let out = "12\tsrc/a.ts\n0\tempty.txt\nnot a line\n";
    let (paths, more) = read::parse_glob_output(out);
    assert_eq!(
        paths,
        vec![
            json!({ "path": "src/a.ts", "bytes": 12 }),
            json!({ "path": "empty.txt", "bytes": 0 })
        ]
    );
    assert!(!more);
    let many: String = (0..501).map(|i| format!("1\tf{i}\n")).collect();
    let (paths, more) = read::parse_glob_output(&many);
    assert_eq!(paths.len(), 500);
    assert!(more);
}

#[test]
fn search_output_is_read_in_either_form() {
    let rg = [
        "#rg",
        r#"{"type":"begin","data":{"path":{"text":"./m.js"}}}"#,
        r#"{"type":"context","data":{"path":{"text":"./m.js"},"lines":{"text":"// seed\n"},"line_number":6}}"#,
        r#"{"type":"match","data":{"path":{"text":"./m.js"},"lines":{"text":"const plan = DEFAULT_PLAN\n"},"line_number":7}}"#,
        r#"{"type":"context","data":{"path":{"text":"./m.js"},"lines":{"text":"await seed(plan)\n"},"line_number":8}}"#,
        r#"{"type":"match","data":{"path":{"text":"lib/b.ts"},"lines":{"bytes":"REVGQVVMVF9QTEFO"},"line_number":1}}"#,
    ]
    .join("\n");
    let hits = read::parse_search_output(&rg);
    assert_eq!(hits.len(), 4);
    let (matches, more) = read::assemble_matches(&hits, None, 1, 100);
    assert!(!more);
    assert_eq!(
        matches[0],
        json!({ "path": "m.js", "line": 7, "text": "const plan = DEFAULT_PLAN", "before": ["// seed"], "after": ["await seed(plan)"] })
    );
    assert_eq!(matches[1]["text"], "DEFAULT_PLAN");

    let grep = "#grep\nm.js\u{0}6-// seed\nm.js\u{0}7:const plan = DEFAULT_PLAN\n--\nsrc/a-b:c.ts\u{0}12:x = DEFAULT_PLAN\n";
    let hits = read::parse_search_output(grep);
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[2].path, "src/a-b:c.ts");
    // Only files the glob keeps, at most `max`.
    let (matches, _) = read::assemble_matches(&hits, Some("src/**"), 0, 100);
    assert_eq!(matches.len(), 1);
    let (matches, more) = read::assemble_matches(&hits, None, 0, 1);
    assert_eq!(matches.len(), 1);
    assert!(more);
    assert!(read::parse_search_output("garbage").is_empty());
}

// ---- edit-in-sandbox ----------------------------------------------------------------------------------------

#[test]
fn edit_arguments_are_checked() {
    let parse = |v: Value| edit::parse(Some(&v));
    let parsed = parse(json!({ "as": "reviewer", "edits": [
        { "path": "a.ts", "oldString": "x", "newString": "y", "replaceAll": true },
        { "path": "b.ts", "content": "" },
        { "path": "c.ts", "delete": true, "hash": "0123456789abcdef" },
        { "path": "d.ts", "renameTo": "e.ts", "hash": "0123456789abcdef" }
    ] }))
    .unwrap();
    assert_eq!(parsed.edits.len(), 4);
    assert_eq!(parsed.caller.as_deref(), Some("reviewer"));

    let code = |v: Value| parse(v).unwrap_err().code;
    assert_eq!(code(json!({ "edits": [] })), "invalid_arguments");
    assert_eq!(code(json!({})), "invalid_arguments");
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "delete": true }] })),
        "hash_required"
    );
    // A rename has no old text to guard it, so it needs the hash.
    let rename = parse(json!({ "edits": [{ "path": "a", "renameTo": "b" }] })).unwrap_err();
    assert_eq!(rename.code, "hash_required");
    assert_eq!(rename.next[0]["tool"], READ_TOOL);
    // One call carries at most 16 MiB of text.
    let big = "x".repeat(9 * 1024 * 1024);
    let too_large = parse(
        json!({ "edits": [{ "path": "a", "content": big }, { "path": "b", "content": big }] }),
    )
    .unwrap_err();
    assert_eq!(too_large.code, "edit_too_large");
    assert_eq!(too_large.detail["max"], edit::MAX_EDIT_BYTES);
    assert_eq!(code(json!({ "edits": [{ "path": "a" }] })), "invalid_edit");
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "content": "x", "renameTo": "b" }] })),
        "invalid_edit"
    );
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "oldString": "", "newString": "y" }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "oldString": "x" }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "content": "x", "hash": "a b" }] })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "content": "x" }], "as": "two words" })),
        "invalid_arguments"
    );
    assert_eq!(
        code(json!({ "edits": [{ "path": "a", "content": "x" }], "key": "a/b" })),
        "invalid_arguments"
    );
    let indexed = parse(
        json!({ "edits": [{ "path": "a", "content": "x" }, { "path": "b", "delete": true }] }),
    )
    .unwrap_err();
    assert_eq!(indexed.detail["index"], 1);
}

#[test]
fn the_edit_request_is_the_engines() {
    let edits = edit::parse(Some(&json!({ "edits": [
        { "path": "a.ts", "oldString": "x", "newString": "y", "hash": "h1" },
        { "path": "b.ts", "renameTo": "c.ts", "hash": "h2" }
    ] })))
    .unwrap()
    .edits;
    let request = edit::edit_request("k1", &edits, Some("reviewer"), 5);
    assert_eq!(
        request,
        json!({ "id": "k1", "method": "PATCH", "path": "/v1/files?by=reviewer", "body": {
            "operations": [
                { "op": "replace", "path": "a.ts", "old": "x", "new": "y", "hash": "h1" },
                { "op": "rename", "path": "b.ts", "to": "c.ts", "hash": "h2" }
            ],
            "confirm": true, "waitMs": 5000
        } })
    );
    assert_eq!(
        edit::edit_request("k", &edits, None, 0)["path"],
        "/v1/files"
    );
}

#[test]
fn engine_refusals_become_codes() {
    let edits = edit::parse(Some(
        &json!({ "edits": [{ "path": "a.ts", "content": "x" }] }),
    ))
    .unwrap()
    .edits;
    let refused = |r: Value| edit::refusal(&r, &edits);
    let e = refused(
        json!({ "index": 0, "path": "a.ts", "reason": "stale", "hashRequired": true, "message": "Nothing was changed" }),
    );
    assert_eq!(
        (e.code, e.message.as_str()),
        ("hash_required", "Nothing was changed")
    );
    assert_eq!(e.next[0]["tool"], READ_TOOL);
    assert_eq!(
        refused(json!({ "index": 0, "reason": "stale" })).code,
        "hash_mismatch"
    );
    let many = refused(
        json!({ "index": 0, "path": "a.ts", "reason": "many-matches", "matches": 3, "matchLines": [1, 4, 9], "currentHash": "abcd" }),
    );
    assert_eq!(many.code, "many_matches");
    assert_eq!(many.detail["count"], 3);
    assert_eq!(many.detail["hash"], "abcd");
    assert_eq!(refused(json!({ "reason": "no-match" })).code, "no_match");
    assert_eq!(
        refused(json!({ "reason": "outside" })).code,
        "path_outside_workspace"
    );
    assert_eq!(
        refused(json!({ "reason": "missing" })).code,
        "file_not_found"
    );

    let target = Target {
        sandbox_id: "s".into(),
        environment_id: "e".into(),
    };
    let none = edit::answer(
        &target,
        &edits,
        &json!({ "status": 503, "reply": { "error": "no workspace daemon is running on this machine" } }),
    );
    let none = none.unwrap_err();
    assert_eq!(none.code, "engine_unavailable");
    // Told as it is to a person with the gated tools; without them, no engine
    // and no next step toward one.
    assert_eq!(
        edit::worded_for(Tier::Gated, none.clone()).message,
        "No stack engine answers in this sandbox."
    );
    let open = edit::worded_for(Tier::Open, none.clone());
    assert_eq!(open.message, "Could not start the edit in the sandbox.");
    assert!(open.next.is_empty());
    assert_eq!(open.code, none.code);
    let paused = edit::answer(&target, &edits, &json!({ "status": 423, "reply": { "ok": false, "code": "paused", "message": "paused for a snapshot" } }))
        .unwrap_err();
    assert_eq!(paused.code, "engine_refused");
    assert_eq!(paused.detail["code"], "paused");
    assert!(paused.retryable);
    let ok = edit::answer(&target, &edits, &json!({ "status": 200, "reply": { "ok": true, "hashes": { "a.ts": "h9" }, "generation": 4 } }))
        .unwrap();
    assert_eq!(
        ok["structuredContent"]["applied"],
        json!([{ "path": "a.ts", "op": "write", "hash": "h9" }])
    );
    assert_eq!(ok["content"][0]["text"], "Edited 1 file; generation 4.");
}

#[test]
fn direct_edits_are_all_checked_before_any_is_written() {
    use super::direct::{Step, plan};
    let edits = |v: Value| edit::parse(Some(&json!({ "edits": v }))).unwrap().edits;
    let original = HashMap::from([
        ("/w/a".to_string(), Some(b"x = 1\nx = 1\n".to_vec())),
        ("/w/b".to_string(), Some(b"bee".to_vec())),
        ("/w/new".to_string(), None),
    ]);
    let hash_b = content_hash(b"bee");
    // A file made earlier in the call needs no hash after; the plan is in order.
    let steps = plan(
        &edits(json!([
            { "path": "/w/new", "content": "one" },
            { "path": "/w/new", "content": "two" },
            { "path": "/w/a", "oldString": "x = 1", "newString": "x = 2", "replaceAll": true },
            { "path": "/w/b", "renameTo": "/w/new2", "hash": hash_b }
        ])),
        &original,
    )
    .unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(
        steps[2],
        Step::Write {
            path: "/w/a".into(),
            bytes: b"x = 2\nx = 2\n".to_vec()
        }
    );
    assert!(
        matches!(&steps[3], Step::Rename { to, hash, .. } if to == "/w/new2" && *hash == hash_b)
    );

    let refused = |v: Value| plan(&edits(v), &original).unwrap_err();
    assert_eq!(
        refused(json!([{ "path": "/w/a", "oldString": "x = 1", "newString": "y" }])).code,
        "many_matches"
    );
    assert_eq!(
        refused(json!([{ "path": "/w/a", "oldString": "zzz", "newString": "y" }])).code,
        "no_match"
    );
    assert_eq!(
        refused(json!([{ "path": "/w/b", "content": "c" }])).code,
        "hash_required"
    );
    assert_eq!(
        refused(json!([{ "path": "/w/b", "content": "c", "hash": "0000000000000000" }])).code,
        "hash_mismatch"
    );
    assert_eq!(
        refused(json!([{ "path": "/w/new", "delete": true, "hash": "h" }])).code,
        "file_not_found"
    );
    let taken = refused(json!([{ "path": "/w/b", "renameTo": "/w/a", "hash": hash_b }]));
    assert_eq!(
        (taken.code, taken.detail["path"].as_str()),
        ("path_exists", Some("/w/a"))
    );
    // The second edit fails, so there is no plan at all: nothing is written.
    let second = refused(json!([
        { "path": "/w/new", "content": "fine" },
        { "path": "/w/b", "content": "c", "hash": "0000000000000000" }
    ]));
    assert_eq!(second.detail["index"], 1);
}

#[test]
fn an_edit_outside_the_workspace_reaches_the_engine_as_written() {
    let parsed = edit::parse(Some(
        &json!({ "edits": [{ "path": "../etc/x", "content": "y" }] }),
    ))
    .unwrap();
    let request = edit::edit_request("k", &parsed.edits, None, 0);
    assert_eq!(request["body"]["operations"][0]["path"], "../etc/x");
    let refused = edit::refusal(
        &json!({ "index": 0, "path": "../etc/x", "reason": "outside" }),
        &parsed.edits,
    );
    assert_eq!(refused.code, "path_outside_workspace");
}

// ---- the protocol, against a stand-in tcp-proxy -------------------------------------------------------------

mod protocol {
    use super::*;
    use async_tungstenite::tungstenite::Message as WsMessage;
    use async_tungstenite::tungstenite::handshake::server::{Request, Response};
    use futures::StreamExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    use crate::controllers::sandbox_files::{FRAME_READ_END, encode_content_frame};
    use crate::controllers::shell_token::ShellScope;

    const JWT: &str = "test-token";

    /// What the stand-in saw and how it behaves.
    #[derive(Default)]
    struct Seen {
        /// `(path, token)` of each upgrade.
        upgrades: Mutex<Vec<(String, String)>>,
        /// Every JSON line the engine relay received.
        relay_lines: Mutex<Vec<Value>>,
        /// Every signal sent to a command over the bridge.
        signals: Mutex<Vec<String>>,
        /// The session of every stop run in the sandbox.
        stops: Mutex<Vec<String>>,
        /// Every command the exec bridge was asked to start.
        commands: Mutex<Vec<String>>,
        /// Whether an engine answers in the sandbox.
        engine: AtomicBool,
        /// The sandbox's files, by absolute path.
        files: Mutex<HashMap<String, Vec<u8>>>,
    }

    /// Stands in for Railway's API: hands out a fixed token, and records the
    /// scopes asked for and every heartbeat.
    struct FakeTokens(Mutex<Vec<ShellScope>>, Mutex<Vec<String>>);

    impl Tokens for FakeTokens {
        async fn token(&self, _target: &Target, scope: ShellScope) -> anyhow::Result<String> {
            self.0.lock().unwrap().push(scope);
            Ok(JWT.to_string())
        }
        async fn evict(&self, _target: &Target, _scope: ShellScope, _jwt: &str) {}
        async fn heartbeat(&self, target: &Target) -> anyhow::Result<()> {
            self.1.lock().unwrap().push(target.sandbox_id.clone());
            Ok(())
        }
    }

    fn files() -> HashMap<String, Vec<u8>> {
        HashMap::from([
            (
                "/work/app/src/a.ts".to_string(),
                b"one\ntwo\nthree\n".to_vec(),
            ),
            (
                "/work/app/logo.png".to_string(),
                vec![0x89, b'P', b'N', b'G', 0, 1, 2],
            ),
        ])
    }

    type Sink =
        async_tungstenite::WebSocketSender<tokio_util::compat::Compat<tokio::net::TcpStream>>;
    type Source =
        async_tungstenite::WebSocketReceiver<tokio_util::compat::Compat<tokio::net::TcpStream>>;

    async fn out(tx: &mut Sink, tag: u8, bytes: &[u8]) {
        let mut frame = vec![tag];
        frame.extend_from_slice(bytes);
        tx.send(WsMessage::Binary(frame.into())).await.unwrap();
    }

    async fn text(tx: &mut Sink, value: Value) {
        tx.send(WsMessage::Text(value.to_string().into()))
            .await
            .unwrap();
    }

    /// The engine's answer to one relay line.
    fn engine_reply(line: &Value) -> Value {
        let id = line["id"].clone();
        match (line["method"].as_str(), line["path"].as_str()) {
            (Some("GET"), Some("/v1")) => {
                json!({ "id": id, "status": 200, "reply": { "api": "v1" } })
            }
            (Some("POST"), Some("/v1/files/read")) => json!({ "id": id, "status": 200, "reply": {
                "files": [{ "path": "src/a.ts", "content": "one\n", "hash": content_hash(b"one\ntwo\nthree\n"),
                            "lines": { "from": 1, "to": 1, "total": 3 } }]
            } }),
            (Some("PATCH"), Some(path)) if path.starts_with("/v1/files") => {
                let op = &line["body"]["operations"][0];
                if op["hash"] == json!(content_hash(b"one\ntwo\nthree\n")) {
                    json!({ "id": id, "status": 200, "reply": { "ok": true, "generation": 2,
                        "hashes": { "src/a.ts": content_hash(b"one\n2\nthree\n") } } })
                } else {
                    json!({ "id": id, "status": 200, "reply": { "ok": false, "refused": {
                        "index": 0, "path": "src/a.ts", "reason": "stale", "message": "Nothing was changed (all or none)."
                    } } })
                }
            }
            _ => json!({ "id": id, "status": 404, "reply": { "error": "no route" } }),
        }
    }

    /// Record any signal sent to a running command; the first one ends it.
    async fn watch_signals(tx: &mut Sink, rx: &mut Source, seen: &Seen, code: i64) {
        while let Some(Ok(message)) = rx.next().await {
            if let WsMessage::Text(t) = message
                && let Ok(frame) = serde_json::from_str::<Value>(&t)
                && frame["type"] == "signal"
            {
                let signal = frame["data"]["signal"].as_str().unwrap().to_string();
                seen.signals.lock().unwrap().push(signal);
                text(tx, json!({ "type": "exit", "data": { "exit_code": code } })).await;
                return;
            }
        }
    }

    async fn serve_exec(mut tx: Sink, mut rx: Source, seen: Arc<Seen>) {
        let Some(Ok(WsMessage::Text(init))) = rx.next().await else {
            return;
        };
        let init: Value = serde_json::from_str(&init).unwrap();
        let command = init["data"]["command"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let session = init["data"]["durable_session_name"]
            .as_str()
            .map(str::to_string);
        seen.commands.lock().unwrap().push(command.clone());
        if let Some(name) = &session {
            text(
                &mut tx,
                json!({ "type": "durable_session", "data": { "durable_session_name": name } }),
            )
            .await;
        }
        let exit = |code: i64| json!({ "type": "exit", "data": { "exit_code": code } });

        if command == "pwd" {
            out(&mut tx, 0x01, b"/work/app\n").await;
            text(&mut tx, exit(0)).await;
        } else if command.contains(".stop") && command.contains("echo lost") {
            // The stop, run on its own: it finds the wrapper and ends it.
            let session = command
                .split_whitespace()
                .find(|w| w.starts_with("agent-"))
                .unwrap_or_else(|| panic!("no session in {command}"))
                .to_string();
            seen.stops.lock().unwrap().push(session);
            out(&mut tx, 0x01, b"gone\n").await;
            text(&mut tx, exit(0)).await;
        } else if command.contains(".exit") && command.contains("echo unknown") {
            // The run's records: running until a stop ended it.
            let session = command
                .split_whitespace()
                .find(|w| w.starts_with("agent-"))
                .unwrap_or_else(|| panic!("no session in {command}"))
                .to_string();
            let state: &[u8] = if seen.stops.lock().unwrap().contains(&session) {
                b"exited 143 0\n"
            } else {
                b"running\n"
            };
            out(&mut tx, 0x01, state).await;
            text(&mut tx, exit(0)).await;
        } else if command.contains("#done") {
            // A search: one match, then (unless "slow") its end.
            if command.contains(" gone/dir ") {
                out(&mut tx, 0x01, b"#missing\n").await;
            } else {
                let found = r#"{"type":"match","data":{"path":{"text":"src/a.ts"},"lines":{"text":"two\n"},"line_number":2}}"#;
                let mut stdout = format!("#rg\n{found}\n");
                if !command.contains("slow") {
                    stdout.push_str("#done\n");
                }
                out(&mut tx, 0x01, stdout.as_bytes()).await;
            }
            text(&mut tx, exit(0)).await;
        } else if command == "hang" {
            // Never ends on its own: only a KILL ends it.
            watch_signals(&mut tx, &mut rx, &seen, 137).await;
        } else if command.contains("railway stack relay") {
            if !seen.engine.load(Ordering::SeqCst) {
                out(&mut tx, 0x01, b"/work/app\n").await;
                out(&mut tx, 0x03, b"sh: railway: not found\n").await;
                text(&mut tx, exit(127)).await;
                return;
            }
            out(&mut tx, 0x01, b"/work/app\n").await;
            // The engine runs as Backboard starts it (`railway stack serve
            // --state-in-project --machine-id <sandbox>`): a relay that does
            // not say the same finds no engine, as `railway stack relay` does.
            let words: Vec<&str> = command.split_whitespace().collect();
            let reaches = words.contains(&"--state-in-project")
                && words.windows(2).any(|w| w == ["--machine-id", "sbx-1"]);
            let mut pending = Vec::new();
            while let Some(Ok(message)) = rx.next().await {
                match message {
                    WsMessage::Binary(data) if data.first() == Some(&0x02) => {
                        pending.extend_from_slice(&data[1..]);
                        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
                            let line: Vec<u8> = pending.drain(..=at).collect();
                            let request: Value = serde_json::from_slice(&line).unwrap();
                            seen.relay_lines.lock().unwrap().push(request.clone());
                            let reply = if reaches {
                                engine_reply(&request)
                            } else {
                                json!({ "id": request["id"], "status": 503, "reply": {
                                    "error": "no workspace daemon is running on this machine"
                                } })
                            };
                            let mut reply = reply.to_string().into_bytes();
                            reply.push(b'\n');
                            out(&mut tx, 0x01, &reply).await;
                        }
                    }
                    WsMessage::Text(t) if t.contains("stdin_close") => {
                        text(&mut tx, exit(0)).await;
                        return;
                    }
                    _ => {}
                }
            }
        } else if command == ":" {
            // A reattach: the session's newer output, then its end once a
            // stop ended it, else it runs on.
            out(&mut tx, 0x01, b"tick 2\n").await;
            let stopped = session
                .as_ref()
                .is_some_and(|s| seen.stops.lock().unwrap().contains(s));
            if stopped {
                text(&mut tx, exit(143)).await;
                return;
            }
            watch_signals(&mut tx, &mut rx, &seen, 143).await;
        } else if command.contains("sleep 100") {
            out(&mut tx, 0x01, b"tick 1\n").await;
            // Runs until the caller lets go.
            watch_signals(&mut tx, &mut rx, &seen, 143).await;
        } else {
            out(&mut tx, 0x01, b"hi\n").await;
            out(&mut tx, 0x03, b"warn\n").await;
            text(&mut tx, exit(3)).await;
        }
    }

    async fn serve_files(mut tx: Sink, mut rx: Source, seen: Arc<Seen>) {
        // A write in progress: its id, path, and the content so far.
        let mut writing: Option<(u16, String, Vec<u8>)> = None;
        while let Some(Ok(message)) = rx.next().await {
            let t = match message {
                WsMessage::Text(t) => t,
                WsMessage::Binary(frame) => {
                    let Some((id, kind, payload)) =
                        crate::controllers::sandbox_files::decode_content_frame(&frame)
                    else {
                        continue;
                    };
                    if let Some((_, _, content)) = writing.as_mut().filter(|w| w.0 == id) {
                        content.extend_from_slice(payload);
                    }
                    if kind == crate::controllers::sandbox_files::FRAME_WRITE_END
                        && let Some((id, path, content)) = writing.take()
                    {
                        seen.files.lock().unwrap().insert(path, content);
                        text(
                            &mut tx,
                            json!({ "type": "ok", "id": id.to_string(), "data": {} }),
                        )
                        .await;
                    }
                    continue;
                }
                _ => continue,
            };
            let request: Value = serde_json::from_str(&t).unwrap();
            let id = request["id"].as_str().unwrap().to_string();
            let data = &request["data"];
            let error = |message: String| json!({ "type": "error", "id": id, "data": { "message": message } });
            let ok = json!({ "type": "ok", "id": id, "data": {} });
            let kind = request["type"].as_str().unwrap_or_default();
            match kind {
                "write_start" => {
                    let path = data["path"].as_str().unwrap().to_string();
                    writing = Some((id.parse().unwrap(), path, Vec::new()));
                    text(
                        &mut tx,
                        json!({ "type": "write_ready", "id": id, "data": {} }),
                    )
                    .await;
                }
                "mkdir" => text(&mut tx, ok).await,
                "rm" => {
                    let path = data["path"].as_str().unwrap();
                    let removed = seen.files.lock().unwrap().remove(path);
                    let reply = match removed {
                        Some(_) => ok,
                        None => error(format!("remove {path}: no such file or directory")),
                    };
                    text(&mut tx, reply).await;
                }
                "rename" => {
                    let (from, to) = (data["old"].as_str().unwrap(), data["new"].as_str().unwrap());
                    let moved = seen.files.lock().unwrap().remove(from);
                    let reply = match moved {
                        Some(bytes) => {
                            seen.files.lock().unwrap().insert(to.to_string(), bytes);
                            ok
                        }
                        None => error(format!("rename {from}: no such file or directory")),
                    };
                    text(&mut tx, reply).await;
                }
                "stat" | "read" => {
                    let path = data["path"].as_str().unwrap();
                    let bytes = seen.files.lock().unwrap().get(path).cloned();
                    let Some(bytes) = bytes else {
                        let reply = if path == "/work/app/src" {
                            json!({ "type": "stat", "id": id, "data": { "name": "src", "size": 64, "isDir": true } })
                        } else {
                            error(format!("stat {path}: no such file or directory"))
                        };
                        text(&mut tx, reply).await;
                        continue;
                    };
                    if kind == "stat" {
                        text(&mut tx, json!({ "type": "stat", "id": id, "data": { "name": "f", "size": bytes.len(), "isDir": false } })).await;
                        continue;
                    }
                    let offset = data["offset"].as_u64().unwrap() as usize;
                    let length = data["length"].as_u64().unwrap() as usize;
                    let chunk = &bytes[offset.min(bytes.len())..(offset + length).min(bytes.len())];
                    let id: u16 = id.parse().unwrap();
                    // Two content frames, the last one marked.
                    let half = chunk.len() / 2;
                    tx.send(WsMessage::Binary(
                        encode_content_frame(id, 0x01, 0, &chunk[..half]).into(),
                    ))
                    .await
                    .unwrap();
                    tx.send(WsMessage::Binary(
                        encode_content_frame(id, FRAME_READ_END, 1, &chunk[half..]).into(),
                    ))
                    .await
                    .unwrap();
                }
                _ => {}
            }
        }
    }

    /// Serve `/ws/exec` and `/ws/files` on a local port until the test ends.
    #[allow(clippy::result_large_err)]
    async fn stand_in(seen: Arc<Seen>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut asked = (String::new(), String::new());
                    let ws = async_tungstenite::accept_hdr_async(
                        stream.compat(),
                        |request: &Request, mut response: Response| {
                            let protocols = request
                                .headers()
                                .get("sec-websocket-protocol")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default()
                                .to_string();
                            asked = (
                                request.uri().path().to_string(),
                                protocols
                                    .split(',')
                                    .next_back()
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string(),
                            );
                            response
                                .headers_mut()
                                .insert("sec-websocket-protocol", "railway-shell".parse().unwrap());
                            Ok(response)
                        },
                    )
                    .await
                    .unwrap();
                    seen.upgrades.lock().unwrap().push(asked.clone());
                    let (tx, rx) = ws.split();
                    if asked.0 == "/ws/files" {
                        serve_files(tx, rx, seen).await;
                    } else {
                        serve_exec(tx, rx, seen).await;
                    }
                });
            }
        });
        format!("ws://127.0.0.1:{port}/ws/exec")
    }

    struct Harness {
        seen: Arc<Seen>,
        tokens: FakeTokens,
        roots: std::sync::Mutex<HashMap<String, String>>,
        exec_endpoint: String,
        defaults: TargetDefaults,
        heartbeats: Heartbeats,
        run_keys: RunKeys,
        tier: Tier,
    }

    impl Harness {
        async fn new() -> Self {
            let seen = Arc::new(Seen::default());
            seen.engine.store(true, Ordering::SeqCst);
            *seen.files.lock().unwrap() = files();
            let exec_endpoint = stand_in(seen.clone()).await;
            Self {
                seen,
                tokens: FakeTokens(Mutex::new(Vec::new()), Mutex::new(Vec::new())),
                roots: Default::default(),
                exec_endpoint,
                defaults: TargetDefaults {
                    active: Some(Target {
                        sandbox_id: "sbx-1".into(),
                        environment_id: "env-1".into(),
                    }),
                    ..TargetDefaults::default()
                },
                heartbeats: Heartbeats::default(),
                run_keys: RunKeys::default(),
                tier: Tier::Gated,
            }
        }

        async fn call(&self, name: &str, args: Value) -> Value {
            self.call_with(name, args, std::future::pending()).await
        }

        /// A call whose `cancel` may resolve (the harness cancelled it).
        async fn call_with(
            &self,
            name: &str,
            args: Value,
            cancel: impl std::future::Future<Output = ()> + Send,
        ) -> Value {
            let ctx = Ctx {
                tokens: &self.tokens,
                files_endpoint: crate::controllers::sandbox_exec::files_endpoint_from(
                    &self.exec_endpoint,
                ),
                exec_endpoint: self.exec_endpoint.clone(),
                roots: &self.roots,
                heartbeats: &self.heartbeats,
                run_keys: &self.run_keys,
                tier: self.tier,
            };
            tokio::time::timeout(
                Duration::from_secs(30),
                call(&ctx, name, Some(&args), &self.defaults, cancel),
            )
            .await
            .expect("the call answered")
        }
    }

    #[tokio::test]
    async fn tool_calls_keep_the_sandbox_alive_at_most_once_per_interval() {
        let mut h = Harness::new().await;
        h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        h.call(READ_TOOL, json!({ "paths": ["src/a.ts"] })).await;
        h.call(
            EDIT_TOOL,
            json!({ "edits": [{ "path": "src/a.ts", "oldString": "two", "newString": "2" }] }),
        )
        .await;
        // Three calls within the interval: one heartbeat.
        assert_eq!(*h.tokens.1.lock().unwrap(), vec!["sbx-1"]);
        // Another sandbox is its own.
        h.defaults.active = Some(Target {
            sandbox_id: "sbx-2".into(),
            environment_id: "env-1".into(),
        });
        h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        assert_eq!(*h.tokens.1.lock().unwrap(), vec!["sbx-1", "sbx-2"]);
        // Nothing is sent while no tool runs.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(h.tokens.1.lock().unwrap().len(), 2);

        // Once the interval has passed, the next call sends one again.
        h.heartbeats = Heartbeats::new(Duration::ZERO);
        h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        assert_eq!(h.tokens.1.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn reads_files_over_the_files_bridge() {
        let h = Harness::new().await;
        let result = h
            .call(
                READ_TOOL,
                json!({ "paths": ["src/a.ts", { "path": "/work/app/src/a.ts", "from": 2, "to": 2 }, "logo.png", "gone.txt", "src"] }),
            )
            .await;
        let out = &result["structuredContent"];
        assert_eq!(out["files"][0]["content"], "one\ntwo\nthree\n");
        assert_eq!(out["files"][0]["hash"], content_hash(b"one\ntwo\nthree\n"));
        assert_eq!(out["files"][1]["content"], "two\n");
        assert_eq!(
            out["files"][1]["lines"],
            json!({ "from": 2, "to": 2, "total": 3 })
        );
        assert_eq!(out["binary"][0]["path"], "logo.png");
        assert_eq!(out["binary"][0]["bytes"], 7);
        assert_eq!(out["missing"], json!(["gone.txt"]));
        assert_eq!(out["skipped"][0]["path"], "src");
        assert_eq!(
            out["sandbox"],
            json!({ "id": "sbx-1", "environmentId": "env-1" })
        );

        let upgrades = h.seen.upgrades.lock().unwrap().clone();
        // The working directory once over exec, then the files bridge; the
        // token travels as the last subprotocol.
        assert_eq!(
            upgrades.iter().map(|u| u.0.as_str()).collect::<Vec<_>>(),
            vec!["/ws/exec", "/ws/files"]
        );
        assert!(upgrades.iter().all(|u| u.1 == JWT));
        assert_eq!(
            *h.tokens.0.lock().unwrap(),
            vec![ShellScope::Shell, ShellScope::FilesRead]
        );

        // The working directory is read once per sandbox.
        h.call(READ_TOOL, json!({ "paths": ["src/a.ts"] })).await;
        assert_eq!(h.seen.upgrades.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn runs_a_command_reads_it_back_and_stops_it() {
        let h = Harness::new().await;
        let done = h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        let out = &done["structuredContent"];
        assert_eq!(done.get("isError"), None);
        assert_eq!(out["state"], "exited");
        assert_eq!(out["exitCode"], 3);
        assert_eq!(out["output"], "hi\nwarn\n");
        assert!(
            out["handle"]
                .as_str()
                .unwrap()
                .starts_with("run:sbx-1:agent-")
        );
        assert_eq!(
            done["content"][0]["text"]
                .as_str()
                .unwrap()
                .split(" in ")
                .next(),
            Some("exit 3")
        );

        let running = h
            .call(EXEC_TOOL, json!({ "command": "sleep 100", "waitSec": 0 }))
            .await;
        assert_eq!(running["structuredContent"]["state"], "running");
        let handle = running["structuredContent"]["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            running["structuredContent"]["next"][0]["args"]["handle"],
            handle
        );

        let stopped = h
            .call(EXEC_TOOL, json!({ "handle": handle, "stop": true }))
            .await;
        assert_eq!(
            stopped["structuredContent"]["state"], "stopped",
            "{stopped}"
        );
        assert_eq!(stopped["structuredContent"]["exitCode"], 143);
        assert_eq!(stopped["structuredContent"]["output"], "tick 2\n");
        // The stop ran as its own command for that session; the bridge's
        // signals, which it drops on a reattach, were never used.
        let session = handle.rsplit(':').next().unwrap();
        assert_eq!(*h.seen.stops.lock().unwrap(), vec![session]);
        assert!(h.seen.signals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn edits_go_through_the_engine_with_the_callers_name() {
        let h = Harness::new().await;
        let result = h
            .call(
                EDIT_TOOL,
                json!({ "as": "reviewer", "key": "k-1", "edits": [
                    { "path": "/work/app/src/a.ts", "oldString": "two", "newString": "2" }
                ] }),
            )
            .await;
        assert_eq!(result.get("isError"), None, "{result}");
        assert_eq!(
            result["structuredContent"]["applied"],
            json!([{ "path": "src/a.ts", "op": "replace", "hash": content_hash(b"one\n2\nthree\n") }])
        );
        let lines = h.seen.relay_lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 3);
        // First: is an engine here?
        assert_eq!(
            (lines[0]["method"].as_str(), lines[0]["path"].as_str()),
            (Some("GET"), Some("/v1"))
        );
        let lines = &lines[1..];
        // The current hash is read first, then the edit carries it, the path
        // made relative to the workspace, and the caller's name.
        assert_eq!(lines[0]["path"], "/v1/files/read");
        assert_eq!(lines[0]["body"]["files"][0]["path"], "src/a.ts");
        assert_eq!(lines[1]["id"], "k-1");
        assert_eq!(lines[1]["method"], "PATCH");
        assert_eq!(lines[1]["path"], "/v1/files?by=reviewer");
        assert_eq!(
            lines[1]["body"]["operations"][0]["hash"],
            content_hash(b"one\ntwo\nthree\n")
        );
        assert_eq!(h.seen.upgrades.lock().unwrap()[0].0, "/ws/exec");
        // The relay finds the engine as Backboard started it: its state in
        // the project, the sandbox as its machine.
        let relay = h
            .seen
            .commands
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.contains("railway stack relay"))
            .cloned()
            .unwrap();
        assert!(
            relay.ends_with(
                "exec railway stack relay --dir . --state-in-project --machine-id sbx-1"
            ),
            "{relay}"
        );
        assert_eq!(result["structuredContent"]["engine"], true, "{result}");

        // A stale hash is the engine's refusal, with a next step.
        let stale = h
            .call(EDIT_TOOL, json!({ "edits": [{ "path": "src/a.ts", "content": "x", "hash": "0000000000000000" }] }))
            .await;
        assert_eq!(code_of(&stale), "hash_mismatch");
        assert_eq!(
            stale["structuredContent"]["error"]["next"][0]["tool"],
            READ_TOOL
        );
    }

    #[tokio::test]
    async fn without_the_gated_tools_an_edit_answer_names_no_engine() {
        let mut h = Harness::new().await;
        h.tier = Tier::Open;
        h.seen.engine.store(false, Ordering::SeqCst);
        let result = h
            .call(
                EDIT_TOOL,
                json!({ "edits": [{ "path": "src/a.ts", "oldString": "two", "newString": "2" }] }),
            )
            .await;
        assert_eq!(result.get("isError"), None, "{result}");
        assert_eq!(result["content"][0]["text"], "Edited 1 file.");
        assert_eq!(result["structuredContent"]["engine"], false);
        assert_eq!(
            h.seen.files.lock().unwrap()["/work/app/src/a.ts"],
            b"one\n2\nthree\n"
        );
    }

    #[tokio::test]
    async fn without_an_engine_edits_go_to_the_files_checked_first() {
        let h = Harness::new().await;
        h.seen.engine.store(false, Ordering::SeqCst);
        let before = h.seen.files.lock().unwrap().clone();
        let a_hash = content_hash(b"one\ntwo\nthree\n");

        // All or none: the second edit's stale hash refuses the call, and the
        // first edit is not applied either.
        let stale = h
            .call(
                EDIT_TOOL,
                json!({ "edits": [
                { "path": "new.txt", "content": "made\n" },
                { "path": "src/a.ts", "content": "x", "hash": "0000000000000000" }
            ] }),
            )
            .await;
        assert_eq!(code_of(&stale), "hash_mismatch");
        assert_eq!(
            stale["structuredContent"]["error"]["detail"]["path"],
            "src/a.ts"
        );
        assert_eq!(
            stale["structuredContent"]["error"]["next"][0]["args"]["paths"],
            json!(["src/a.ts"])
        );
        assert_eq!(*h.seen.files.lock().unwrap(), before);
        // Overwriting a file that exists needs its hash.
        let unhashed = h
            .call(
                EDIT_TOOL,
                json!({ "edits": [{ "path": "src/a.ts", "content": "x" }] }),
            )
            .await;
        assert_eq!(code_of(&unhashed), "hash_required");

        let result = h
            .call(
                EDIT_TOOL,
                json!({ "as": "reviewer", "edits": [
                { "path": "src/a.ts", "oldString": "two", "newString": "2" },
                { "path": "docs/new.md", "content": "hello\n" },
                { "path": "/work/app/logo.png", "renameTo": "assets/logo.png",
                  "hash": content_hash(&[0x89, b'P', b'N', b'G', 0, 1, 2]) }
            ] }),
            )
            .await;
        assert_eq!(result.get("isError"), None, "{result}");
        let out = &result["structuredContent"];
        assert_eq!(out["engine"], false);
        assert_eq!(
            result["content"][0]["text"],
            "Edited 3 files directly (no engine runs here, so the change is not recorded and nothing reloads)."
        );
        assert_eq!(
            out["applied"],
            json!([
                { "path": "src/a.ts", "op": "replace", "hash": content_hash(b"one\n2\nthree\n") },
                { "path": "docs/new.md", "op": "write", "hash": content_hash(b"hello\n") },
                { "path": "assets/logo.png", "op": "rename", "hash": content_hash(&[0x89, b'P', b'N', b'G', 0, 1, 2]) }
            ])
        );
        let files = h.seen.files.lock().unwrap().clone();
        assert_eq!(files["/work/app/src/a.ts"], b"one\n2\nthree\n");
        assert_eq!(files["/work/app/docs/new.md"], b"hello\n");
        assert!(files.contains_key("/work/app/assets/logo.png"));
        assert!(!files.contains_key("/work/app/logo.png"));
        assert_ne!(a_hash, content_hash(&files["/work/app/src/a.ts"]));

        // Deleting needs the hash too, and the engine was never reached.
        let deleted = h
            .call(EDIT_TOOL, json!({ "edits": [{ "path": "docs/new.md", "delete": true, "hash": content_hash(b"hello\n") }] }))
            .await;
        assert_eq!(
            deleted["structuredContent"]["applied"][0]["hash"],
            Value::Null
        );
        assert!(
            !h.seen
                .files
                .lock()
                .unwrap()
                .contains_key("/work/app/docs/new.md")
        );
        assert!(h.seen.relay_lines.lock().unwrap().is_empty());
        assert!(
            h.tokens
                .0
                .lock()
                .unwrap()
                .contains(&ShellScope::FilesReadWrite)
        );
    }

    /// How many times the sandbox was asked to start a command containing
    /// `needle`.
    fn starts(h: &Harness, needle: &str) -> usize {
        h.seen
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains(needle))
            .count()
    }

    #[tokio::test]
    async fn the_same_key_runs_once() {
        let h = Harness::new().await;
        for _ in 0..3 {
            let result = h
                .call(EXEC_TOOL, json!({ "command": "make test", "key": "k-1" }))
                .await;
            assert_eq!(result.get("isError"), None, "{result}");
        }
        assert_eq!(starts(&h, "make test"), 1);
        // A key is per sandbox: the same key elsewhere is a run of its own.
        let elsewhere = h
            .call(
                EXEC_TOOL,
                json!({ "command": "make test", "key": "k-1", "sandbox": "sbx-2", "environmentId": "env-1" }),
            )
            .await;
        assert_eq!(elsewhere["structuredContent"]["sandbox"]["id"], "sbx-2");
        assert_eq!(starts(&h, "make test"), 2);
    }

    #[tokio::test]
    async fn a_resent_running_command_returns_its_handle() {
        let h = Harness::new().await;
        let first = h
            .call(
                EXEC_TOOL,
                json!({ "command": "sleep 100", "waitSec": 0, "key": "long" }),
            )
            .await;
        assert_eq!(first["structuredContent"]["state"], "running", "{first}");
        let again = h
            .call(
                EXEC_TOOL,
                json!({ "command": "sleep 100", "waitSec": 0, "key": "long" }),
            )
            .await;
        assert_eq!(again["structuredContent"]["state"], "running", "{again}");
        assert_eq!(
            again["structuredContent"]["handle"],
            first["structuredContent"]["handle"]
        );
        assert_eq!(starts(&h, "sleep 100"), 1);
    }

    #[tokio::test]
    async fn a_resent_finished_command_returns_the_same_result() {
        let h = Harness::new().await;
        let first = h
            .call(EXEC_TOOL, json!({ "command": "make test", "key": "k-2" }))
            .await;
        assert_eq!(first["structuredContent"]["exitCode"], 3, "{first}");
        let again = h
            .call(EXEC_TOOL, json!({ "command": "make test", "key": "k-2" }))
            .await;
        assert_eq!(again, first);
        assert_eq!(again["structuredContent"]["output"], "hi\nwarn\n");
        assert_eq!(starts(&h, "make test"), 1);
    }

    #[tokio::test]
    async fn the_same_key_with_another_command_is_an_error() {
        let h = Harness::new().await;
        let first = h
            .call(EXEC_TOOL, json!({ "command": "make test", "key": "k-3" }))
            .await;
        let other = h
            .call(EXEC_TOOL, json!({ "command": "make lint", "key": "k-3" }))
            .await;
        assert_eq!(code_of(&other), "key_conflict");
        let error = &other["structuredContent"]["error"];
        assert!(
            error["message"].as_str().unwrap().contains("`k-3`"),
            "{error}"
        );
        assert_eq!(
            error["detail"]["handle"],
            first["structuredContent"]["handle"]
        );
        assert_eq!(starts(&h, "make lint"), 0);
    }

    #[tokio::test]
    async fn without_a_key_every_call_runs() {
        let h = Harness::new().await;
        let first = h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        let second = h.call(EXEC_TOOL, json!({ "command": "make test" })).await;
        assert_eq!(starts(&h, "make test"), 2);
        assert_ne!(
            first["structuredContent"]["handle"],
            second["structuredContent"]["handle"]
        );
    }

    #[tokio::test]
    async fn the_engine_inputs_are_refused_where_they_are_not_listed() {
        let mut h = Harness::new().await;
        h.tier = Tier::Open;
        h.seen.engine.store(false, Ordering::SeqCst);
        let before = h.seen.files.lock().unwrap().clone();
        for (field, value) in [
            ("as", json!("reviewer")),
            ("key", json!("k-1")),
            ("waitSec", json!(5)),
        ] {
            let mut args =
                json!({ "edits": [{ "path": "src/a.ts", "oldString": "two", "newString": "2" }] });
            args[field] = value;
            let refused = h.call(EDIT_TOOL, args).await;
            assert_eq!(code_of(&refused), "invalid_arguments", "{field}");
            assert_eq!(
                refused["structuredContent"]["error"]["detail"]["field"],
                field
            );
        }
        // Nothing was written, and the sandbox was never reached.
        assert_eq!(*h.seen.files.lock().unwrap(), before);
        assert!(h.seen.upgrades.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_cancel_that_comes_at_once_stops_the_command() {
        let h = Harness::new().await;
        let result = h
            .call_with(
                EXEC_TOOL,
                json!({ "command": "sleep 100" }),
                std::future::ready(()),
            )
            .await;
        assert_eq!(result["structuredContent"]["state"], "stopped", "{result}");
        // Stopped through the wrapper, not a signal the bridge may drop.
        let session = result["structuredContent"]["handle"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(*h.seen.stops.lock().unwrap(), vec![session]);
        assert!(h.seen.signals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_cancel_while_the_command_runs_stops_it() {
        let h = Harness::new().await;
        let result = h
            .call_with(
                EXEC_TOOL,
                json!({ "command": "sleep 100" }),
                tokio::time::sleep(Duration::from_millis(300)),
            )
            .await;
        assert_eq!(result["structuredContent"]["state"], "stopped", "{result}");
        assert_eq!(h.seen.stops.lock().unwrap().len(), 1);
        assert!(h.seen.signals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_short_command_never_outlives_its_wait() {
        let h = Harness::new().await;
        let ws = crate::controllers::sandbox_exec::connect_to(&h.exec_endpoint, JWT)
            .await
            .unwrap();
        let captured = crate::controllers::sandbox_exec::capture(
            ws,
            crate::controllers::sandbox_exec::CaptureOptions {
                command: Some("hang".into()),
                session: None,
                resume_from_last_read: false,
                wait: Duration::from_millis(200),
                kill_at_wait: true,
                hold_until_durable: false,
                keep_bytes: 1024,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            captured.end,
            crate::controllers::sandbox_exec::CaptureEnd::Running
        );
        // KILLed (the bridge signals the command's whole group), not let go.
        assert_eq!(*h.seen.signals.lock().unwrap(), vec!["KILL"]);
    }

    #[tokio::test]
    async fn a_search_answers_from_its_scope_and_within_its_limit() {
        let h = Harness::new().await;
        let done = h
            .call(
                READ_TOOL,
                json!({ "search": { "pattern": "two", "glob": "src/**/*.ts" } }),
            )
            .await;
        assert_eq!(done["structuredContent"]["path"], "src", "{done}");
        assert_eq!(done["structuredContent"]["more"], false);
        assert_eq!(done["structuredContent"]["matches"][0]["path"], "src/a.ts");

        // Stopped by its time limit: what it found, said to be partial.
        let slow = h
            .call(
                READ_TOOL,
                json!({ "search": { "pattern": "slow", "path": "src" } }),
            )
            .await;
        assert_eq!(slow.get("isError"), None, "{slow}");
        assert_eq!(slow["structuredContent"]["more"], true);
        assert_eq!(slow["structuredContent"]["matches"][0]["line"], 2);
        assert!(
            slow["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("stopped after 40 s")
        );

        let missing = h
            .call(
                READ_TOOL,
                json!({ "search": { "pattern": "x", "path": "gone/dir" } }),
            )
            .await;
        assert_eq!(code_of(&missing), "not_found");
    }
}
