pub(super) use crate::{client::*, config::*, gql::*};
pub(super) use anyhow::{Context, Result, bail};
pub(super) use clap::Parser;
pub(super) use colored::Colorize;

pub fn get_dynamic_args(cmd: clap::Command) -> clap::Command {
    // no-op
    cmd
}

pub mod add;
pub mod api;
pub mod autoupdate;
pub mod bucket;
pub mod cdn;
pub mod changelog;
pub mod cloud_agent;
pub mod code;
pub mod completion;
pub mod config;
pub mod connect;
pub mod cron;
pub mod database;
pub mod delete;
pub mod deploy;
pub mod deployment;
pub mod dev;
pub mod docs;
pub mod domain;
pub mod down;
pub mod early_access;
pub mod environment;
pub mod flag;
pub mod functions;
pub mod init;
pub mod link;
pub mod list;
pub mod login;
pub mod logout;
pub mod logs;
pub mod mcp;
pub mod metrics;
pub mod mongo;
pub mod mysql;
pub mod observability;
pub mod open;
pub mod outbound_networking;
mod output;
pub mod postgres;
pub mod private_network;
pub mod project;
pub mod redeploy;
pub mod redis;
pub mod restart;
pub mod run;
pub mod sandbox;
pub mod scale;
pub mod service;
pub mod setup;
pub mod shell;
pub mod skills;
pub mod ssh;
pub mod stack;
// The local engine behind `railway stack`: Unix sockets, macOS and Linux only (see stack.rs).
#[cfg(not(windows))]
pub mod stack_engine;
pub mod starship;
pub mod status;
pub mod tcp_proxy;
pub mod telemetry_cmd;
pub mod templates;
pub mod trace;
pub mod unlink;
pub mod up;
pub mod upgrade;
pub mod usage;
pub mod variable;
pub mod version;
pub mod volume;
pub mod waf;
pub mod whoami;

pub mod agent;
pub mod check_updates;
