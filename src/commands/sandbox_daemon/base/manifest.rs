//! A workspace's content as a manifest: every file and link that is
//! not left out, by path, with its mode and SHA-1, and one digest over it all. The watcher counts a generation by
//! it; the build records name a build's input by it.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::SystemTime;

// ---- the content of a workspace ------------------------------------------------------------------------

/// What a file was when it was last read: one whose size, mode and time have not moved is not read again.
#[derive(Debug, Clone, PartialEq)]
pub struct StatEntry {
    modified: Option<SystemTime>,
    size: u64,
    mode: u32,
    entry: String,
}

pub type StatCache = HashMap<String, StatEntry>;

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

/// Every file and link under `root` that is not left out, fingerprinted. Names are
/// walked sorted; a directory left out is not entered.
pub fn manifest_of(
    root: &Path,
    ignored: &dyn Fn(&str, bool) -> bool,
    mut cache: Option<&mut StatCache>,
) -> BTreeMap<String, String> {
    let mut manifest = BTreeMap::new();
    let mut stack = vec![String::new()];
    while let Some(relative) = stack.pop() {
        let Ok(read) = std::fs::read_dir(root.join(&relative)) else {
            continue;
        };
        let mut names: Vec<String> = read
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        // Depth first in name order (only the set matters: the map is sorted).
        let mut below = Vec::new();
        for name in names {
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            let Ok(meta) = std::fs::symlink_metadata(root.join(&path)) else {
                continue;
            };
            if ignored(&path, meta.is_dir()) {
                continue;
            }
            if meta.is_dir() {
                below.push(path);
            } else if meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(root.join(&path)) {
                    manifest.insert(path, format!("link:{}", target.to_string_lossy()));
                }
            } else if meta.is_file() {
                let mode = mode_of(&meta);
                // No modified time: the content decides.
                let modified = meta.modified().ok();
                if let Some(known) = cache.as_ref().and_then(|c| c.get(&path))
                    && known.modified == modified
                    && known.size == meta.len()
                    && known.mode == mode
                {
                    manifest.insert(path, known.entry.clone());
                    continue;
                }
                if let Ok(bytes) = std::fs::read(root.join(&path)) {
                    let entry = format!("{mode:o}:{}", sha1_hex(&bytes));
                    if let Some(cache) = cache.as_mut() {
                        cache.insert(
                            path.clone(),
                            StatEntry {
                                modified,
                                size: meta.len(),
                                mode,
                                entry: entry.clone(),
                            },
                        );
                    }
                    manifest.insert(path, entry);
                }
            }
        }
        stack.extend(below.into_iter().rev());
    }
    manifest
}

/// SHA-1 over the entries as a JSON object sorted by path.
pub fn manifest_digest(manifest: &BTreeMap<String, String>) -> String {
    let entries: Vec<(&str, &str)> = manifest
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    sha1_hex(
        serde_json::to_string(&entries)
            .unwrap_or_default()
            .as_bytes(),
    )
}

/// SHA-1, hex: the fingerprint of a file and of the manifest (a name for content, not a security boundary).
pub fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    sha1::Sha1::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
