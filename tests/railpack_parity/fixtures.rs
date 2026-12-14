//! Fixture enumeration + railpack checkout location/validation.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The pinned railpack tag — single source shared with the regen script.
pub fn pin() -> &'static str {
    include_str!("RAILPACK_VERSION").trim()
}

pub fn parity_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/railpack_parity")
}

/// One comparable fixture: a golden dir name + the app dir discovery runs on.
pub struct Fixture {
    pub name: String,
    pub app_dir: PathBuf,
}

/// Locate the pinned checkout: `RAILPACK_DIR` env override, else the regen
/// script's default clone path. `None` = not present (caller soft-skips).
pub fn locate_checkout() -> Option<PathBuf> {
    let dir = match std::env::var("RAILPACK_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => {
            let home = std::env::var("HOME").ok()?;
            Path::new(&home).join(format!(".cache/magicpack/railpack-{}", pin()))
        }
    };
    dir.join("examples").is_dir().then_some(dir)
}

/// A present-but-wrong checkout always fails — silent wrongness is worse
/// than absence. Returns a description of the problem, if any.
pub fn validate_checkout(checkout: &Path) -> Result<(), String> {
    let git = |args: &[&str]| -> Result<String, String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(args)
            .output()
            .map_err(|e| format!("git {args:?}: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let tag = git(&["describe", "--tags", "--exact-match", "HEAD"])?;
    if tag != pin() {
        return Err(format!(
            "checkout {} is at {tag:?}, pin is {:?} — re-run scripts/regen-railpack-goldens.sh",
            checkout.display(),
            pin()
        ));
    }
    let dirty = git(&["status", "--porcelain"])?;
    if !dirty.is_empty() {
        return Err(format!(
            "checkout {} has local changes:\n{dirty}",
            checkout.display()
        ));
    }
    Ok(())
}

/// Parse fixtures.txt includes + enumerate extra-fixtures/, pairing each with
/// its app dir. Excluded names are returned for the completeness check.
pub fn load(checkout: &Path) -> Result<(Vec<Fixture>, Vec<String>), String> {
    let parity = parity_dir();
    let text = std::fs::read_to_string(parity.join("fixtures.txt"))
        .map_err(|e| format!("fixtures.txt: {e}"))?;

    let mut fixtures = Vec::new();
    let mut excluded = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let verb = parts.next().unwrap_or_default();
        let name = parts.next().unwrap_or_default();
        match verb {
            "include" => fixtures.push(Fixture {
                name: name.to_string(),
                app_dir: checkout.join("examples").join(name),
            }),
            "exclude" => {
                if parts.next().unwrap_or_default().trim().is_empty() {
                    return Err(format!("fixtures.txt:{}: exclude needs a reason", i + 1));
                }
                excluded.push(name.to_string());
            }
            other => return Err(format!("fixtures.txt:{}: unknown verb {other:?}", i + 1)),
        }
    }

    // Our gap fixtures live in-repo and are always included.
    let extra_dir = parity.join("extra-fixtures");
    if extra_dir.is_dir() {
        let mut extras: Vec<_> = std::fs::read_dir(&extra_dir)
            .map_err(|e| format!("extra-fixtures: {e}"))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        extras.sort();
        for base in extras {
            fixtures.push(Fixture {
                name: format!("extra-{base}"),
                app_dir: extra_dir.join(&base),
            });
        }
    }

    Ok((fixtures, excluded))
}

/// Every upstream example must be classified, and every classified name must
/// still exist upstream — same gate the regen script enforces.
pub fn check_completeness(
    checkout: &Path,
    fixtures: &[Fixture],
    excluded: &[String],
) -> Result<(), String> {
    let mut classified: Vec<String> = fixtures
        .iter()
        .filter(|f| !f.name.starts_with("extra-"))
        .map(|f| f.name.clone())
        .chain(excluded.iter().cloned())
        .collect();
    classified.sort();

    let mut upstream: Vec<String> = std::fs::read_dir(checkout.join("examples"))
        .map_err(|e| format!("examples/: {e}"))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    upstream.sort();

    if classified != upstream {
        let missing: Vec<_> = upstream
            .iter()
            .filter(|u| !classified.contains(u))
            .collect();
        let stale: Vec<_> = classified
            .iter()
            .filter(|c| !upstream.contains(c))
            .collect();
        return Err(format!(
            "fixtures.txt out of sync with upstream examples — unclassified: {missing:?}, stale: {stale:?}"
        ));
    }
    Ok(())
}

/// goldens/MANIFEST.json staleness check.
pub fn check_manifest() -> Result<(), String> {
    let path = parity_dir().join("goldens/MANIFEST.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("MANIFEST.json: {e}"))?;
    let tag = manifest["railpackTag"].as_str().unwrap_or_default();
    if tag != pin() {
        return Err(format!(
            "goldens were generated at {tag:?} but the pin is {:?} — re-run scripts/regen-railpack-goldens.sh",
            pin()
        ));
    }
    Ok(())
}
