//! Small helpers every part of the engine uses, each with one definition: the clock and its timestamps, files
//! written whole, JavaScript's coercions of JSON values, slugs of names, and the rules over a path inside a
//! workspace.
//!
//! Nothing here depends on any other module of the engine, so any module may use it without adding to the engine's
//! knot of mutual dependencies.

pub mod args;
pub mod clock;
pub mod file;
pub mod git_safe;
pub mod hash;
pub mod ignore;
pub mod js;
pub mod json;
pub mod launch;
pub mod lock;
pub mod machine_id;
pub mod manifest;
pub mod paths;
pub mod pattern;
pub mod reply;
pub mod settings;
pub mod slug;
pub mod socket;
pub mod workspace_path;
