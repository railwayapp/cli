//! machine.rs: when a fit warning is said at all.

use super::*;

#[test]
fn home_fit_is_said_only_with_a_machine_id_and_a_host() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        home_fit(dir.path(), false, true),
        None,
        "no machine id: nothing"
    );
    let other = tempfile::tempdir().unwrap();
    assert_eq!(
        home_fit(other.path(), true, false),
        None,
        "no host registered: nothing"
    );
}
