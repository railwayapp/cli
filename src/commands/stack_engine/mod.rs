//! The engine behind `railway stack`: it runs a project directory's services, in a Railway machine or on a laptop.
//!
//! Its API is `README.md` in this directory. Routes: none of its own; it starts the listeners of `server/http.rs`.

#![deny(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::await_holding_lock
    )
)]

mod base;
mod checks;
mod compose;
mod detect;
mod devmode;
mod docker;
mod feed;
mod files;
mod git;
mod hosted;
mod lifecycle;
mod machine;
mod names;
mod plan;
mod planlocal;
mod probes;
mod propose;
mod publish;
mod railway_file;
mod router_log;
mod run;
mod server;
mod stack;
mod standing;
mod startcommand;
mod state;
mod tools;
mod types;
mod up;

// What the CLI's commands use of the engine; every area is private to it. The areas reach only down their layers
// (base, plan, runtime, workspace, checks, lifecycle, status, server): `server::tests::areas_only_reach_down`.
pub use base::paths::{Paths, in_checkout, live_socket, private_dir, record_text, state_dir};
pub use base::socket::{Answers, PostError, daemon_answers, request_unix};
pub use lifecycle::lifetime::DAEMON_LOG_FILE;
pub use server::{RelayArgs, ServeArgs, relay, serve, stop_left_containers, version_json};
