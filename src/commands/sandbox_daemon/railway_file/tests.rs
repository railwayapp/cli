//! The workspace's Railway file: the lend, the evaluation against the recorded cases (fixtures/railway_file), the
//! route, and planning from the file.

use super::*;
use sha2::{Digest, Sha256};

pub(crate) fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/commands/sandbox_daemon/fixtures/railway_file/golden.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
pub(crate) fn the_lend_is_the_published_module_written_once_outside_the_workspace() {
    // Nothing of the lend is under a workspace: its place is the engine's own cache.
    let project = std::path::Path::new("/work/some-project");
    assert!(!lend_dir().starts_with(project));
    assert!(!lend_dir().to_string_lossy().contains(".railway/local"));
    assert_eq!(
        format!("{:x}", Sha256::digest(LEND_MODULE.as_bytes())),
        LEND_SHA256,
        "the carried module is the published one"
    );
    let state = tempfile::tempdir().unwrap();
    let lent = ensure_lend_in(&state.path().join("lend")).unwrap();
    assert_eq!(lent, state.path().join("lend/package.json"));
    let module = state
        .path()
        .join("lend/node_modules/railway/dist/iac/index.js");
    assert_eq!(std::fs::read_to_string(&module).unwrap(), LEND_MODULE);
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(state.path().join("lend/node_modules/railway/package.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (
            manifest["name"].as_str(),
            manifest["version"].as_str(),
            manifest["type"].as_str()
        ),
        (Some("railway"), Some(LEND_VERSION), Some("module"))
    );
    // A changed copy is written again; an intact one is left.
    std::fs::write(&module, "tampered").unwrap();
    ensure_lend_in(&state.path().join("lend")).unwrap();
    assert_eq!(std::fs::read_to_string(&module).unwrap(), LEND_MODULE);
}

#[test]
pub(crate) fn a_file_that_does_not_evaluate_names_the_file_and_its_cause() {
    crate::commands::sandbox_daemon::railway_file::stand_in_cli();
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let missing = evaluate(dir.path(), "local").unwrap_err();
    assert!(missing.contains(".railway/railway.ts"), "{missing}");
    std::fs::create_dir_all(dir.path().join(".railway")).unwrap();
    std::fs::write(
        dir.path().join(".railway/railway.ts"),
        "import { project } from \"railway/iac\";\nthrow new Error(\"broken on purpose\");\n",
    )
    .unwrap();
    let error = evaluate(dir.path(), "local").unwrap_err();
    let file = dir.path().join(".railway/railway.ts");
    assert!(error.contains(&*file.to_string_lossy()), "{error}");
    assert!(error.contains("broken on purpose"), "{error}");
}

#[test]
pub(crate) fn a_remote_is_said_without_its_credentials() {
    assert_eq!(
        // A GitHub-token-shaped credential, spelled in parts so the source holds no provider-shaped literal.
        cut_credentials(concat!(
            "https://x-access-token:",
            "gh",
            "s_abc@github.com/acme/app.git"
        )),
        "https://github.com/acme/app.git"
    );
    assert_eq!(
        cut_credentials("https://github.com/acme/app.git"),
        "https://github.com/acme/app.git"
    );
    assert_eq!(
        cut_credentials("git@github.com:acme/app.git"),
        "git@github.com:acme/app.git"
    );
}

// Story 8 and the rest of the rule: `/plan/source` says which way `source()` decides, read anew at each asking.
#[test]
pub(crate) fn the_plan_source_says_where_the_plan_in_force_comes_from() {
    use super::super::plan::{snapshot::SNAPSHOT_FILE, write_applied_up};
    let dir = tempfile::tempdir().unwrap();
    let (project, state) = (dir.path().to_path_buf(), dir.path().join(".railway/local"));
    std::fs::create_dir_all(&state).unwrap();
    let said = |p: &Path, s: &Path| source_said(p, s);
    assert_eq!(
        said(&project, &state),
        json!({ "kind": "handed-in", "why": "nothing-applied", "railwayFile": null })
    );
    // Story 8: no Railway file, the plan from the linked environment.
    std::fs::write(state.join(SNAPSHOT_FILE), r#"{"version":1,"project":{"id":"p1","name":"shop"},"environment":{"id":"e1","name":"production"},"services":[{"id":"s1"}]}"#).unwrap();
    let linked = PlanOptions {
        from_environment: Some(state.join(SNAPSHOT_FILE).to_string_lossy().into_owned()),
        ..PlanOptions::default()
    };
    write_applied_up(&state, &linked, None).unwrap();
    assert_eq!(
        said(&project, &state),
        json!({ "kind": "environment", "why": "no-file", "railwayFile": null, "environment": { "id": "e1", "name": "production", "project": { "id": "p1", "name": "shop" } } })
    );
    // A file appears beside an environment whose truth is the environment's: the environment still decides.
    std::fs::create_dir_all(project.join(".railway")).unwrap();
    std::fs::write(project.join(".railway/railway.ts"), "export default {}\n").unwrap();
    let now = said(&project, &state);
    assert_eq!(
        (
            now["kind"].clone(),
            now["why"].clone(),
            now["railwayFile"].clone()
        ),
        (
            json!("environment"),
            json!("truth-environment"),
            json!(".railway/railway.ts")
        )
    );
    write_applied_up(
        &state,
        &PlanOptions {
            truth: Some(Truth::File),
            ..linked.clone()
        },
        None,
    )
    .unwrap();
    assert_eq!(
        (
            said(&project, &state)["kind"].clone(),
            said(&project, &state)["why"].clone()
        ),
        (json!("file"), json!("truth-file"))
    );
    // An environment with no service (an empty workspace's start): the file from the moment there is one.
    std::fs::write(state.join(SNAPSHOT_FILE), r#"{"version":1,"project":{"id":"p1","name":"shop"},"environment":{"id":"e1","name":"production"},"services":[]}"#).unwrap();
    write_applied_up(&state, &linked, None).unwrap();
    assert_eq!(said(&project, &state)["why"], json!("empty-environment"));
    write_applied_up(
        &state,
        &PlanOptions {
            file: Some(".railway/railway.ts".into()),
            ..PlanOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(
        said(&project, &state),
        json!({ "kind": "file", "why": "file-named", "railwayFile": ".railway/railway.ts" })
    );
    write_applied_up(&state, &PlanOptions::default(), None).unwrap();
    assert_eq!(
        said(&project, &state),
        json!({ "kind": "handed-in", "why": "handed-in", "railwayFile": ".railway/railway.ts" })
    );
    std::fs::remove_file(state.join("applied-up.json")).unwrap();
    assert_eq!(said(&project, &state)["why"], json!("nothing-applied"));
}
