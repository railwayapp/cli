//! `cases.json`: folders to propose from (each case's files, laid in a folder named as given). The S11 harness's
//! expectations are asserted by name in `s11_*` below.

use super::*;
use std::fs;

const CASES: &str = include_str!("cases.json");

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

/// Lays a case's files in a new folder of the case's name (the project's name when package.json names none).
fn lay(case: &Value) -> (tempfile::TempDir, PathBuf) {
    let base = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(base.path())
        .unwrap()
        .join(case["dirName"].as_str().unwrap());
    fs::create_dir_all(&root).unwrap();
    for (path, content) in case["files"].as_object().unwrap() {
        let at = root.join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, content.as_str().unwrap()).unwrap();
    }
    (base, root)
}

fn case(id: &str) -> Value {
    cases()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|each| each["id"] == id)
        .unwrap_or_else(|| panic!("no case {id}"))
        .clone()
}

// ---- the S11 report's expectations, at the level of propose (test/reports/s11-zero-to-one.json) --------------------

const BARE: &str = r"no Railway file|Nothing is here to run yet";

fn names(proposal: &Proposal) -> (Vec<String>, Vec<String>) {
    let mut services: Vec<String> = proposal.services.iter().map(|s| s.name.clone()).collect();
    let mut data: Vec<String> = proposal.data.iter().map(|d| d.name.clone()).collect();
    services.sort();
    data.sort();
    (services, data)
}

/// For one S11 folder: "{tool} in the bare repository answers with a proposal, not an error" (three, one per
/// tool), "the proposal says what it could not tell …", "the proposal carries the Railway file and the format …"
/// with the file's line count the report records, "three bare answers wrote nothing", and "railway_plan
/// propose=\"write\" writes the proposed file, says what it left". Returns how many expectations held.
fn s11_folder(
    id: &str,
    services: &[&str],
    data: &[&str],
    unknown_at_most: usize,
    file_lines: usize,
) -> usize {
    let (_base, root) = lay(&case(id));
    let proposal = propose(&root);
    let bare = compile(BARE);
    let mut held = 0;
    for asked in [Asked::Status, Asked::Up, Asked::Plan] {
        let said = proposal_said(&proposal, asked);
        assert!(bare.is_match(&said), "{id} {asked:?}: {said}");
        assert_eq!(
            names(&proposal),
            (
                services.iter().map(|s| s.to_string()).collect(),
                data.iter().map(|s| s.to_string()).collect()
            ),
            "{id}"
        );
        held += 1;
    }
    let said = proposal_said(&proposal, Asked::Plan);
    assert!(
        proposal.unknown.len() <= unknown_at_most,
        "{id}: {:?}",
        proposal.unknown
    );
    if proposal.unknown.is_empty() {
        assert!(said.contains("Nothing was left to guess."), "{id}");
    } else {
        assert!(said.contains("Could not tell"), "{id}");
    }
    held += 1;
    assert!(proposal.file.contains("defineRailway"));
    assert!(
        said.contains("No install is needed")
            && said.contains("RAILWAY_PRIVATE_DOMAIN")
            && said.contains("this is what gives the service an address")
    );
    assert_eq!(
        proposal.file.split('\n').count(),
        file_lines,
        "{id}: lines of file"
    );
    held += 1;
    assert!(
        !root.join(".railway").exists(),
        "{id}: three bare answers wrote nothing"
    );
    held += 1;
    let written = write_proposal(&proposal).unwrap();
    assert!(
        written
            .said
            .starts_with("Written to the repository: .railway/railway.ts, and nothing else.")
    );
    assert!(root.join(".railway").join("railway.ts").is_file());
    held += 1;
    held
}

#[test]
fn s11_node_app_with_a_start_script() {
    assert_eq!(s11_folder("s11z-node", &["web"], &[], 0, 13), 7);
}

#[test]
fn s11_workspace_monorepo() {
    assert_eq!(s11_folder("s11z-notes", &["api", "web"], &["db"], 0, 28), 7);
}

#[test]
fn s11_dockerfile_and_nothing_else() {
    assert_eq!(s11_folder("s11z-docker", &["web"], &[], 1, 15), 7);
    // The one left to guess, in the report's words.
    let (_base, root) = lay(&case("s11z-docker"));
    assert_eq!(
        propose(&root).unknown,
        vec!["A health path for web: none of /health, /healthz, /api/health is in the top directory. \"/\" is proposed so that it gets an address; if \"/\" does not answer 200, name a path that does.".to_string()]
    );
}

#[test]
fn s11_empty_folder_then_guestbook() {
    // "empty folder: railway_plan says nothing is here to run and what to write first, as an answer and not an error"
    let (_base, root) = lay(&case("s11z-guest-empty"));
    let proposal = propose(&root);
    assert!(proposal.empty);
    let said = proposal_said(&proposal, Asked::Plan);
    assert!(said.starts_with("Nothing is here to run yet: this folder holds no code."));
    assert!(said.contains("Write the app first") && said.contains("defineRailway"));
    // "empty folder: nothing was written by the answer"
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert_eq!(write_proposal(&proposal), Err(NotWritten::Nothing));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    // Then the guestbook the agent writes.
    assert_eq!(s11_folder("s11z-guest", &["web"], &["db"], 0, 18), 7);
}

#[test]
fn a_railway_file_already_there_is_never_overwritten() {
    let (_base, root) = lay(&case("x-has-file"));
    let proposal = propose(&root);
    assert_eq!(
        write_proposal(&proposal),
        Err(NotWritten::AlreadyThere("railway.mjs".into()))
    );
    fs::remove_file(root.join(".railway/railway.mjs")).unwrap();
    fs::write(root.join(".railway/railway.ts"), "mine").unwrap();
    assert!(write_proposal(&proposal).is_err());
    assert_eq!(
        fs::read_to_string(root.join(".railway/railway.ts")).unwrap(),
        "mine"
    );
}

// ---- the route --------------------------------------------------------------------------------------------------

#[test]
fn route_answers_reads_and_writes_only_when_asked() {
    let (_base, root) = lay(&case("s11z-notes"));
    let (status, reply) = answer(&root, &json!({ "asked": "up" }));
    assert_eq!(status, 200);
    let keys: std::collections::BTreeSet<&str> = reply
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        std::collections::BTreeSet::from(["proposal", "file", "said", "format"])
    );
    assert_eq!(reply["format"], FILE_FORMAT);
    assert!(
        reply["said"]
            .as_str()
            .unwrap()
            .starts_with("Nothing was started: this repository has no Railway file yet")
    );
    assert_eq!(
        reply["file"],
        root.join(".railway/railway.ts").to_string_lossy().as_ref()
    );
    let proposal_keys: std::collections::BTreeSet<&str> = reply["proposal"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        proposal_keys,
        std::collections::BTreeSet::from([
            "root",
            "empty",
            "name",
            "services",
            "data",
            "unknown",
            "file",
            "ownsPackage"
        ])
    );
    assert!(!root.join(".railway").exists());

    let (status, reply) = answer(&root, &json!({ "write": true }));
    assert_eq!(status, 200);
    assert_eq!(reply["written"], true);
    assert!(
        reply["left"]
            .as_str()
            .unwrap()
            .starts_with("Written to the repository: .railway/railway.ts, and nothing else.")
    );
    assert_eq!(
        fs::read_to_string(root.join(".railway/railway.ts")).unwrap(),
        reply["proposal"]["file"].as_str().unwrap()
    );
    // After a write, `said` is what is left to do (`left_said`), never "nothing was written".
    assert_eq!(reply["said"], reply["left"]);
    assert!(
        !reply["said"]
            .as_str()
            .unwrap()
            .contains("nothing was written")
    );

    // A Railway file is there now: nothing is proposed over it, and a write is refused.
    let there = root
        .join(".railway/railway.ts")
        .to_string_lossy()
        .into_owned();
    let (status, reply) = answer(&root, &json!({ "write": true }));
    assert_eq!(status, 409);
    assert_eq!(reply["written"], false);
    assert_eq!(reply["refused"], "there");
    assert_eq!(reply["file"], there.as_str());
    assert_eq!(
        reply["error"],
        format!("{there} is already here and was not overwritten: it is the person's. Call railway_plan without propose to see what it declares.").as_str()
    );
    let (status, reply) = answer(&root, &json!({}));
    assert_eq!(status, 409);
    assert!(
        reply.get("proposal").is_none()
            && reply.get("said").is_none()
            && reply.get("written").is_none()
    );
    assert_eq!(reply["there"], there.as_str());

    assert_eq!(answer(&root, &json!({ "asked": "down" })).0, 400);
}

/// `file` is "" when there is nothing to declare (an empty folder, or no service), as the proposal's own `file` is,
/// so that nothing tells the agent a write would write one.
#[test]
fn route_file_is_empty_when_there_is_nothing_to_declare() {
    for id in ["s11z-guest-empty", "x-library-only"] {
        let (_base, root) = lay(&case(id));
        let (status, reply) = answer(&root, &json!({}));
        assert_eq!(status, 200, "{id}");
        assert_eq!(reply["file"], "", "{id}");
        assert_eq!(reply["proposal"]["file"], "", "{id}");
        let (status, reply) = answer(&root, &json!({ "write": true }));
        assert_eq!(status, 409, "{id}");
        assert_eq!(reply["file"], "", "{id}");
        assert_eq!(reply["refused"], "nothing", "{id}");
        assert_eq!(
            reply["error"],
            NotWritten::Nothing.to_string().as_str(),
            "{id}"
        );
        assert!(!root.join(".railway").exists(), "{id}");
    }
}

/// A Railway file of any of the four names, here or in a directory above, is found as `findConfigFile` finds it.
#[test]
fn route_finds_a_railway_file_by_any_name_and_above() {
    let (_base, root) = lay(&case("x-has-file"));
    let (status, reply) = answer(&root, &json!({}));
    assert_eq!(status, 409);
    assert_eq!(reply["refused"], "there");
    assert_eq!(
        reply["there"],
        root.join(".railway/railway.mjs").to_string_lossy().as_ref()
    );
    let below = root.join("apps/inner");
    fs::create_dir_all(&below).unwrap();
    assert_eq!(
        find_railway_file(&below),
        Some(root.join(".railway/railway.mjs"))
    );
}
