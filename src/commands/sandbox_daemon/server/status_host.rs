//! What the status area asks of the engine ([`StatusHost`]), answered over the daemon's context. The status handle
//! holds this weakly: a context that is gone answers as an engine with nothing in hand.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::Ctx;
use crate::commands::sandbox_daemon::lifecycle::Lifecycle;
use crate::commands::sandbox_daemon::publish;
use crate::commands::sandbox_daemon::state::StatusHost;
use crate::commands::sandbox_daemon::types::{LockState, PlanInUse, ReadyStep, StateFields, Where};

pub(in crate::commands::sandbox_daemon::server) struct CtxStatus(pub(crate) Weak<Ctx>);

impl CtxStatus {
    fn ctx(&self) -> Option<Arc<Ctx>> {
        self.0.upgrade()
    }
}

#[async_trait]
impl StatusHost for CtxStatus {
    fn where_(&self) -> Option<Where> {
        self.ctx().map(|ctx| ctx.where_())
    }

    fn lock_now(&self) -> LockState {
        self.ctx().map_or(LockState::Open, |ctx| ctx.lock_now())
    }

    fn step(&self) -> Option<ReadyStep> {
        self.ctx()?.step.lock_anyway().clone()
    }

    fn clients(&self) -> u32 {
        self.ctx().map_or(0, |ctx| ctx.upward.clients())
    }

    fn plan_in_use(&self) -> Option<PlanInUse> {
        self.ctx()?.plan_in_use.lock_anyway().clone()
    }

    fn in_sandbox(&self) -> bool {
        self.ctx().is_some_and(|ctx| ctx.sandbox.is_some())
    }

    fn lifecycle(&self) -> Option<Arc<Lifecycle>> {
        self.ctx()?.lifecycle.get().cloned()
    }

    fn fill_lifecycle(&self, fields: &mut StateFields) {
        if let Some(ctx) = self.ctx() {
            super::routes::fill_state(&ctx, fields);
        }
    }

    async fn guard_now(&self) -> Option<Value> {
        super::hooks::guard_now(&self.ctx()?).await
    }

    async fn health_lag(&self) -> Option<Value> {
        super::hooks::health_lag(&self.ctx()?).await
    }

    /// `/git`'s facts and the verified state, as `/git` answers them; nothing when it cannot.
    async fn git_facts(&self) -> Option<Value> {
        let ctx = self.ctx()?;
        let reply = super::hosts::git(&ctx, json!({}), None).await.ok()?;
        if reply.status != 200 {
            return None;
        }
        let Value::Object(mut facts) = reply.body else {
            return None;
        };
        facts.remove("where");
        Some(Value::Object(facts))
    }

    fn hold_moved(&self) -> Option<Value> {
        super::start::hold_moved(&self.ctx()?.paths.state)
    }
}

/// The bring-up's and the checks' words to the status documents (`up::Publish`), said by `publish.rs`.
pub(crate) struct StatusPublish;

impl crate::commands::sandbox_daemon::up::Publish for StatusPublish {
    fn begin(
        &self,
        state_dir: &std::path::Path,
        plan: &crate::commands::sandbox_daemon::types::LocalPlan,
        slice: Option<&crate::commands::sandbox_daemon::types::Slice>,
    ) {
        publish::begin(state_dir, plan, Vec::new(), slice);
    }

    fn starting(
        &self,
        state_dir: &std::path::Path,
        plan: &crate::commands::sandbox_daemon::types::LocalPlan,
        existing: &[crate::commands::sandbox_daemon::plan::ContainerRow],
        slice: Option<&crate::commands::sandbox_daemon::types::Slice>,
    ) {
        publish::publish(
            state_dir,
            plan,
            publish::Publish {
                phase: Some("starting"),
                fresh: false,
                containers: existing.iter().map(publish::container_of).collect(),
                slice,
            },
        );
    }

    fn phase(
        &self,
        state_dir: &std::path::Path,
        plan: &crate::commands::sandbox_daemon::types::LocalPlan,
        next: &str,
        slice: Option<&crate::commands::sandbox_daemon::types::Slice>,
    ) {
        publish::phase(state_dir, plan, next, None, slice);
    }

    fn checked(
        &self,
        state_dir: &std::path::Path,
        plan: &crate::commands::sandbox_daemon::types::LocalPlan,
        containers: Option<Vec<crate::commands::sandbox_daemon::docker::Container>>,
        slice: Option<&crate::commands::sandbox_daemon::types::Slice>,
        results: &[serde_json::Value],
    ) {
        let unlisted = containers.is_none();
        let options = publish::Publish {
            phase: None,
            fresh: false,
            containers: containers.unwrap_or_default(),
            slice,
        };
        if unlisted {
            publish::publish_checked_unlisted(state_dir, plan, options, Some(results));
        } else {
            publish::publish_checked(state_dir, plan, options, Some(results));
        }
    }
}
