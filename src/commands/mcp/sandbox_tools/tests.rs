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

#[test]
fn local_tools_are_listed_only_beside_the_hosted_sandbox_tools() {
    // The hosted gates are closed for this person: no sandbox tools, so no
    // local ones either.
    let mut closed = listing(&["list-projects", "list-services"]);
    let merged = merge_into_listing(&mut closed);
    assert!(merged.listed.is_empty());
    assert_eq!(names(&closed), vec!["list-projects", "list-services"]);

    // Open: the local tools follow the hosted ones.
    let mut open = listing(&["list-projects", "sandbox-fork"]);
    let merged = merge_into_listing(&mut open);
    assert_eq!(merged.listed, TOOL_NAMES.to_vec());
    assert_eq!(
        names(&open),
        vec![
            "list-projects",
            "sandbox-fork",
            EXEC_TOOL,
            READ_TOOL,
            EDIT_TOOL
        ]
    );
    // Each definition is a whole tool.
    for tool in &open["result"]["tools"].as_array().unwrap()[2..] {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["description"].as_str().unwrap().len() > 40);
        assert!(tool["annotations"].is_object());
    }

    // Names the hosted server also serves without the gate open nothing.
    let mut ungated = listing(&["create-sandbox", "list-sandboxes", "sandbox-run"]);
    assert!(merge_into_listing(&mut ungated).listed.is_empty());
    let mut via_status = listing(&["sandbox-status"]);
    assert_eq!(merge_into_listing(&mut via_status).listed.len(), 3);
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
    let mut first = page(&["sandbox-fork", "list-projects"], Some("p2"));
    assert_eq!(pages.page(&mut first), None);
    assert_eq!(names(&first), vec!["sandbox-fork", "list-projects"]);
    let mut last = page(&["list-services", EDIT_TOOL], None);
    let merged = pages.page(&mut last).unwrap();
    assert_eq!(merged.listed, vec![EXEC_TOOL, READ_TOOL]);
    // A hosted name on any page wins.
    assert_eq!(merged.shadowed, vec![EDIT_TOOL]);
    assert_eq!(
        names(&last),
        vec!["list-services", EDIT_TOOL, EXEC_TOOL, READ_TOOL]
    );

    // The next listing starts afresh: without the gated tool, nothing.
    let mut first = page(&["list-projects"], Some("p2"));
    assert_eq!(pages.page(&mut first), None);
    let mut last = page(&["list-services"], None);
    assert!(pages.page(&mut last).unwrap().listed.is_empty());
}

#[test]
fn a_hosted_tool_with_the_same_name_wins() {
    let mut msg = listing(&["sandbox-status", READ_TOOL]);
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
    let built = exec::build_command(hostile, Some("/w/it's here"), &env, 30, 10);
    assert!(built.starts_with("cd -- '/w/it'\\''s here' || exit 1\n"));
    assert!(built.contains("export TOKEN_NAME='a'\\''b; reboot'\n"));
    let quoted = crate::util::shell::shell_quote(hostile);
    assert!(built.contains(&format!("setsid sh -c {quoted} </dev/null &")));
    assert!(built.contains("( sleep 30; kill -USR1 $$ )"));
}

/// The wrapper run by a real shell: a stop reaches the command's whole process
/// group, a child that ignores TERM included, and the time limit is told from
/// a command's own exit 124. (Live check still to do on a sandbox: the same
/// against the bridge's own signal delivery.)
#[cfg(unix)]
mod wrapper {
    use super::*;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    async fn start(command: &str, timeout: i64) -> (tokio::process::Child, i32) {
        let script = exec::build_command(command, None, &BTreeMap::new(), timeout, 1);
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command prints the pid of a grandchild that ignores TERM.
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

    const STUBBORN: &str = "sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $!; wait";

    #[tokio::test]
    async fn a_stop_kills_the_whole_group_even_a_child_that_ignores_term() {
        let (mut child, grandchild) = start(STUBBORN, 600).await;
        assert!(alive(grandchild));
        // What the bridge does on a stop: TERM to the process it started.
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the wrapper ended after the grace")
            .unwrap();
        assert_ne!(status.code(), Some(0));
        // KILL follows the grace (1 s here).
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!alive(grandchild), "the grandchild survived the stop");
    }

    #[tokio::test]
    async fn the_time_limit_stops_the_group_and_says_so() {
        let (child, grandchild) = start(STUBBORN, 1).await;
        let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .expect("the time limit ended it")
            .unwrap();
        assert_eq!(out.status.code(), Some(124));
        assert!(String::from_utf8_lossy(&out.stderr).contains(exec::TIMED_OUT_LINE));
        assert!(!alive(grandchild));

        // A command that exits 124 by itself is not a time limit.
        let script = exec::build_command("exit 124", None, &BTreeMap::new(), 600, 1);
        let own = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .output()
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
    assert!(
        glob.ends_with(&crate::util::shell::shell_quote(&read::glob_to_regex(
            hostile
        )))
    );
    assert!(!glob.contains("; touch /pwned;") || glob.contains("'\\''; touch /pwned; echo '\\''"));

    let ask = read::SearchAsk {
        pattern: hostile.to_string(),
        glob: None,
        context: 2,
        max: 10,
    };
    let search = read::search_command(&ask);
    assert!(search.ends_with(&format!("{} 2", crate::util::shell::shell_quote(hostile))));
    // The pattern is passed as `-e "$1"`, never spliced into the script.
    assert!(search.contains("-e \"$1\""));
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
    assert_eq!(none.unwrap_err().code, "engine_unavailable");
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
        /// Every signal sent to a command.
        signals: Mutex<Vec<String>>,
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
        } else if command.contains("railway stack relay") {
            if !seen.engine.load(Ordering::SeqCst) {
                out(&mut tx, 0x01, b"/work/app\n").await;
                out(&mut tx, 0x03, b"sh: railway: not found\n").await;
                text(&mut tx, exit(127)).await;
                return;
            }
            out(&mut tx, 0x01, b"/work/app\n").await;
            let mut pending = Vec::new();
            while let Some(Ok(message)) = rx.next().await {
                match message {
                    WsMessage::Binary(data) if data.first() == Some(&0x02) => {
                        pending.extend_from_slice(&data[1..]);
                        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
                            let line: Vec<u8> = pending.drain(..=at).collect();
                            let request: Value = serde_json::from_slice(&line).unwrap();
                            seen.relay_lines.lock().unwrap().push(request.clone());
                            let mut reply = engine_reply(&request).to_string().into_bytes();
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
            // A reattach: the session's newer output, then its end, or a stop.
            out(&mut tx, 0x01, b"tick 2\n").await;
            while let Some(Ok(message)) = rx.next().await {
                if let WsMessage::Text(t) = message
                    && let Ok(frame) = serde_json::from_str::<Value>(&t)
                    && frame["type"] == "signal"
                {
                    let signal = frame["data"]["signal"].as_str().unwrap().to_string();
                    seen.signals.lock().unwrap().push(signal);
                    text(&mut tx, exit(143)).await;
                    return;
                }
            }
        } else if command.contains("sleep 100") {
            out(&mut tx, 0x01, b"tick 1\n").await;
            // Runs until stopped, or until the caller lets go.
            while let Some(Ok(message)) = rx.next().await {
                if let WsMessage::Text(t) = message
                    && let Ok(frame) = serde_json::from_str::<Value>(&t)
                    && frame["type"] == "signal"
                {
                    let signal = frame["data"]["signal"].as_str().unwrap().to_string();
                    seen.signals.lock().unwrap().push(signal);
                    text(&mut tx, exit(143)).await;
                    return;
                }
            }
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
        assert_eq!(stopped["structuredContent"]["state"], "stopped");
        assert_eq!(stopped["structuredContent"]["exitCode"], 143);
        assert_eq!(stopped["structuredContent"]["output"], "tick 2\n");
        assert_eq!(*h.seen.signals.lock().unwrap(), vec!["TERM"]);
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
        assert_eq!(result["structuredContent"]["state"], "stopped");
        assert_eq!(*h.seen.signals.lock().unwrap(), vec!["TERM"]);
    }
}
