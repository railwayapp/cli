//! The normalized comparison surface both extractors funnel into.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// One fixture's parity-relevant facts, identical in shape on both sides.
///
/// Commands are trimmed but otherwise byte-exact and order-sensitive; sets
/// and maps are sorted by construction (BTree*) so diffs are stable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ParitySurface {
    /// Railpack provider id ("node", "golang", "Elixir", …).
    pub provider: String,
    /// Step family ("install", "install:node", …) → ordered exec commands.
    pub install: BTreeMap<String, Vec<String>>,
    /// Step family ("build", "build:node", …) → ordered exec commands.
    pub build: BTreeMap<String, Vec<String>>,
    pub start: Option<String>,
    /// Package manager installed via the corepack bootstrap.
    pub uses_corepack: bool,
    /// Build ∪ runtime apt packages (the VM is one environment).
    pub apt: BTreeSet<String>,
    /// Tool → requested version (railpack-normalized).
    pub packages: BTreeMap<String, String>,
    /// Runtime env vars (railpack deploy.variables).
    pub variables: BTreeMap<String, String>,
    /// PATH entries the plan prepends (path commands in install/build steps +
    /// deploy.paths) — behavioral, e.g. /app/.venv/bin activates the venv.
    /// Mise plumbing (/mise/shims) excluded.
    pub paths: BTreeSet<String>,
}

/// A single failing dimension: railpack's value vs magicpack's, pre-rendered
/// as pretty JSON for diffing.
pub struct DimensionDiff {
    pub dimension: &'static str,
    pub railpack: String,
    pub magicpack: String,
}

fn pretty<T: Serialize>(v: &T) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|e| format!("<serialize error: {e}>"))
}

/// Compare per dimension; empty result = the fixture is at parity.
pub fn compare(railpack: &ParitySurface, magicpack: &ParitySurface) -> Vec<DimensionDiff> {
    let mut diffs = Vec::new();
    let mut dim = |dimension: &'static str, l: String, r: String| {
        if l != r {
            diffs.push(DimensionDiff {
                dimension,
                railpack: l,
                magicpack: r,
            });
        }
    };
    dim(
        "provider",
        pretty(&railpack.provider),
        pretty(&magicpack.provider),
    );
    dim(
        "install",
        pretty(&railpack.install),
        pretty(&magicpack.install),
    );
    dim("build", pretty(&railpack.build), pretty(&magicpack.build));
    dim("start", pretty(&railpack.start), pretty(&magicpack.start));
    dim(
        "corepack",
        pretty(&railpack.uses_corepack),
        pretty(&magicpack.uses_corepack),
    );
    dim("apt", pretty(&railpack.apt), pretty(&magicpack.apt));
    dim(
        "packages",
        pretty(&railpack.packages),
        pretty(&magicpack.packages),
    );
    dim(
        "variables",
        pretty(&railpack.variables),
        pretty(&magicpack.variables),
    );
    dim("paths", pretty(&railpack.paths), pretty(&magicpack.paths));
    diffs
}
