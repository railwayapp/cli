//! Railpack ⇄ magicpack parity harness.
//!
//! Compares magicpack's deploy-profile output against committed goldens from
//! `railpack prepare` at the pinned tag (RAILPACK_VERSION), per fixture, on
//! every dimension of the parity surface. Offline: goldens are committed;
//! only the fixture *sources* come from the railpack checkout
//! (scripts/regen-railpack-goldens.sh --clone-only fetches it).
//!
//! Checkout missing → soft-skip with instructions (MAGICPACK_PARITY_STRICT=1
//! upgrades to failure, for CI). Checkout present-but-wrong → always fails.

mod extract_magicpack;
mod extract_railpack;
mod fixtures;
mod report;
mod surface;

use report::FixtureFailure;

#[test]
fn railpack_parity() {
    let strict = std::env::var("MAGICPACK_PARITY_STRICT").is_ok_and(|v| v == "1");
    let Some(checkout) = fixtures::locate_checkout() else {
        let msg = format!(
            "railpack checkout not found — fixture sources are required to run the parity test.\n\
             Clone github.com/railwayapp/railpack at tag {0} into ~/.cache/magicpack/railpack-{0}\n\
             (or point RAILPACK_DIR at a checkout of railpack {0})",
            fixtures::pin()
        );
        if strict {
            panic!("{msg}");
        }
        eprintln!("\nSKIPPED: {msg}\n");
        return;
    };

    fixtures::validate_checkout(&checkout).unwrap_or_else(|e| panic!("{e}"));
    fixtures::check_manifest().unwrap_or_else(|e| panic!("{e}"));
    let (list, excluded) = fixtures::load(&checkout).unwrap_or_else(|e| panic!("{e}"));
    fixtures::check_completeness(&checkout, &list, &excluded).unwrap_or_else(|e| panic!("{e}"));

    let goldens = fixtures::parity_dir().join("goldens");
    let mut failures: Vec<FixtureFailure> = Vec::new();
    let mut passed = 0usize;

    for fixture in &list {
        let golden = match extract_railpack::extract(&goldens.join(&fixture.name), &fixture.app_dir)
        {
            Ok(g) => g,
            Err(e) => {
                failures.push(FixtureFailure {
                    fixture: fixture.name.clone(),
                    error: Some(format!("golden extraction: {e}")),
                    diffs: Vec::new(),
                });
                continue;
            }
        };
        assert_eq!(
            golden.railpack_version,
            fixtures::pin(),
            "{}: golden predates the current pin — re-run scripts/regen-railpack-goldens.sh",
            fixture.name
        );

        let mut magicpack = match extract_magicpack::extract(&fixture.app_dir) {
            Ok(s) => s,
            Err(e) => {
                failures.push(FixtureFailure {
                    fixture: fixture.name.clone(),
                    error: Some(e),
                    diffs: Vec::new(),
                });
                continue;
            }
        };
        if golden.spa_masked {
            // No-caddy rule: railpack serves SPAs via caddy; magicpack serves
            // them via SWS. Start is intentionally non-parity there.
            magicpack.start = None;
        }

        let diffs = surface::compare(&golden.surface, &magicpack);
        if diffs.is_empty() {
            passed += 1;
        } else {
            failures.push(FixtureFailure {
                fixture: fixture.name.clone(),
                error: None,
                diffs,
            });
        }
    }

    if !failures.is_empty() {
        panic!("{}", report::render(&failures, passed, list.len()));
    }
    println!("railpack parity: {passed}/{} fixtures green", list.len());
}
