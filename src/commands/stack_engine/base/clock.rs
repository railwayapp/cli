//! The wall clock in milliseconds since the Unix epoch, and timestamps written from it.
//!
//! Milliseconds are `i64` throughout the engine: it is the type `chrono` reads and writes, a difference of two times
//! may be negative, and a time read back from a record or from Docker is compared with one taken here.

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `ms` as an ISO 8601 UTC timestamp with milliseconds and a `Z`: `2026-12-08T17:37:00.123Z`. Empty for a time
/// outside what a timestamp can say (some 262,000 years either side of 1970).
pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// [`iso`] of now.
pub fn now_iso() -> String {
    iso(now_ms())
}

/// An RFC 3339 timestamp read back to milliseconds since the Unix epoch, or `None` when it is not one.
pub fn ms_of(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|t| t.timestamp_millis())
}
