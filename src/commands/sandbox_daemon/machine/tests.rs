//! machine.rs: where the size record is read from, and when a fit warning is said at all.

use super::*;

fn golden() -> Value {
    serde_json::from_str(include_str!("../fixtures/machine/golden.json")).unwrap()
}

#[test]
fn the_size_record_sits_beside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("app");
    std::fs::create_dir_all(dir.path().join(".railway-dev")).unwrap();
    assert_eq!(size_record(&root), None);
    std::fs::write(
        dir.path().join(".railway-dev/size.json"),
        r#"{"kind":"railway.size","cpu":2,"memoryMb":4096}"#,
    )
    .unwrap();
    assert_eq!(
        size_record(&root),
        Some(SizeRecord {
            cpu: Some(2.0),
            memory_mb: Some(4096.0)
        })
    );
    std::fs::write(
        dir.path().join(".railway-dev/size.json"),
        r#"{"kind":"x","cpu":2}"#,
    )
    .unwrap();
    assert_eq!(size_record(&root), None, "{}", golden()["record"][1]);
}

#[test]
fn home_fit_is_said_only_in_a_sandbox_with_a_host() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        home_fit(dir.path(), dir.path(), false, true),
        None,
        "not a sandbox: nothing"
    );
    let other = tempfile::tempdir().unwrap();
    assert_eq!(
        home_fit(other.path(), other.path(), true, false),
        None,
        "no host registered: nothing"
    );
}
