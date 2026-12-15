//! The engine's hashes: SHA-256 as hex, whole or cut.

use sha2::{Digest, Sha256};

/// SHA-256 of `bytes` as lowercase hex (64 digits).
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The first `digits` hex digits of SHA-256 of `bytes` (at most 64).
pub fn sha256_hex_n(bytes: &[u8], digits: usize) -> String {
    let mut hex = sha256_hex(bytes);
    hex.truncate(digits);
    hex
}

/// The first 16 hex digits of the SHA-256 of `bytes`: a file's content as `/read` and `/edit` carry it, and a state
/// directory's path where it names a directory, a socket or a quiet directory.
pub fn short_sha256(bytes: &[u8]) -> String {
    sha256_hex_n(bytes, 16)
}
