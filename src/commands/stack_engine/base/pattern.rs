//! Regular expressions the engine writes itself.

use regex::Regex;

/// A regular expression written in this program's own source, compiled (once, from a `static`). It panics on a
/// pattern that does not compile, on purpose: a pattern written here always compiles, and one that does not is a bug
/// the first test that touches it shows. A pattern from a request or a file never comes here: it goes through
/// `Regex::new`, and a failure is answered as an error.
#[expect(
    clippy::expect_used,
    reason = "the one place a regex is trusted to compile: a pattern written in this program's source"
)]
pub fn compile(source: &'static str) -> Regex {
    Regex::new(source).expect("a regular expression written in the engine's source compiles")
}
