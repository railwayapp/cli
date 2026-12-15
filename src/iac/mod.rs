//! CLI-owned Infrastructure as Code engine.
//!
//! Language packages only author a project definition. This module evaluates
//! those files, diffs against the live environment, and applies ChangeSets.
//! `--runner` / `RAILWAY_IAC_TS_BIN` still invoke `railway-iac-ts` unchanged.

mod change_set;
mod compiler;
mod engine;
mod eval;
pub mod functions;
mod graph;
mod json;
pub mod ownership;
mod partial;
pub mod saved_plan;

#[allow(dead_code)]
pub use change_set::{
    ChangeSet, RAILWAY_CHANGE_SET_VERSION, diff_graphs, normalize_cdn, render_change_set,
};
#[allow(dead_code)]
pub use compiler::{
    CompileOptions, EnvironmentConfigToGraphOptions, environment_config_to_graph,
    graph_to_environment_config, project_definition_to_graph,
};
pub use engine::{NativeRun, enforce_project_pin, run as run_native};
#[allow(dead_code)]
pub use eval::{
    EvalContext, EvaluatedFile, NodeRun, evaluate_file, evaluate_file_with_context,
    evaluate_file_with_node,
};
#[allow(dead_code)]
pub use graph::{
    RAILWAY_GRAPH_VERSION, RailwayGraph, VariablePolicyReport, format_variable_policy_line,
    is_reference_only, resource_address, validate_graph,
};
#[allow(dead_code)]
pub use partial::{needs_partial_claim_apply, parse_partial_name};

pub fn use_legacy_ts_runner(explicit_runner: Option<&str>) -> bool {
    if explicit_runner.is_some() {
        return true;
    }
    if std::env::var("RAILWAY_IAC_TS_BIN").is_ok() {
        return true;
    }
    matches!(
        std::env::var("RAILWAY_IAC_ENGINE").as_deref(),
        Ok("ts") | Ok("typescript") | Ok("legacy")
    )
}

#[cfg(test)]
mod tests;
