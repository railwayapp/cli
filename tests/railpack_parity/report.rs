//! Failure rendering: per-fixture per-dimension unified diffs + scoreboard.

use super::surface::DimensionDiff;
use similar::TextDiff;
use std::collections::BTreeMap;

pub struct FixtureFailure {
    pub fixture: String,
    /// Extraction/discovery error, when the fixture never reached comparison.
    pub error: Option<String>,
    pub diffs: Vec<DimensionDiff>,
}

pub fn render(failures: &[FixtureFailure], passed: usize, total: usize) -> String {
    let mut out = String::new();
    let mut by_dimension: BTreeMap<&str, usize> = BTreeMap::new();

    for failure in failures {
        out.push_str(&format!("\n━━ {} ━━\n", failure.fixture));
        if let Some(err) = &failure.error {
            out.push_str(&format!("  error: {err}\n"));
            *by_dimension.entry("error").or_default() += 1;
            continue;
        }
        for diff in &failure.diffs {
            *by_dimension.entry(diff.dimension).or_default() += 1;
            out.push_str(&format!("  ✗ {} (-railpack +magicpack)\n", diff.dimension));
            let text = TextDiff::from_lines(&diff.railpack, &diff.magicpack);
            for change in text.iter_all_changes() {
                let sign = match change.tag() {
                    similar::ChangeTag::Delete => "-",
                    similar::ChangeTag::Insert => "+",
                    similar::ChangeTag::Equal => " ",
                };
                out.push_str(&format!("    {sign}{change}"));
            }
        }
    }

    out.push_str(&format!(
        "\nrailpack parity: {passed}/{total} fixtures green; failing: {}\n",
        failures.len()
    ));
    if !by_dimension.is_empty() {
        let dims: Vec<String> = by_dimension
            .iter()
            .map(|(d, n)| format!("{d} {n}"))
            .collect();
        out.push_str(&format!("by dimension: {}\n", dims.join(", ")));
    }
    out
}
