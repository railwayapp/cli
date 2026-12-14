//! What the checks ask of the engine ([`ChecksHost`]), answered over the daemon's context. The checks hold this
//! weakly: a context that is gone answers as an engine with nothing in hand.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::Ctx;
use super::hosts;
use crate::commands::sandbox_daemon::checks::daemon::ChecksHost;
use crate::commands::sandbox_daemon::checks::production::EngineNow;
use crate::commands::sandbox_daemon::devmode::{self, DevPlan};
use crate::commands::sandbox_daemon::docker;
use crate::commands::sandbox_daemon::types::LockState;

pub(in crate::commands::sandbox_daemon::server) struct CtxChecks(pub(crate) Weak<Ctx>);

impl CtxChecks {
    fn ctx(&self) -> Option<Arc<Ctx>> {
        self.0.upgrade()
    }
}

#[async_trait]
impl ChecksHost for CtxChecks {
    fn publisher(&self) -> Arc<dyn crate::commands::sandbox_daemon::up::Publish> {
        Arc::new(super::status_host::StatusPublish)
    }

    fn docker(&self) -> docker::Docker {
        self.ctx().map(|ctx| ctx.docker()).unwrap_or_default()
    }

    fn lock_now(&self) -> LockState {
        self.ctx().map_or(LockState::Open, |ctx| ctx.lock_now())
    }

    fn engine_host_is_some(&self) -> bool {
        self.ctx()
            .is_some_and(|ctx| ctx.lifecycle.get().is_some_and(|l| l.host().is_some()))
    }

    fn engine_holds(&self) -> Option<&'static str> {
        let ctx = self.ctx()?;
        let core = ctx.lifecycle.get()?;
        let st = core.st();
        if st.frozen || st.thawed {
            Some("paused by the engine (frozen for a seal)")
        } else if st.down || st.building.is_some() {
            Some("started again by the engine (after a seal)")
        } else {
            None
        }
    }

    fn starting_copy(&self) -> bool {
        self.ctx().is_some_and(|ctx| {
            ctx.lifecycle
                .get()
                .is_some_and(|core| core.st().starting_copy)
        })
    }

    fn settled_generation(&self) -> Option<u64> {
        let ctx = self.ctx()?;
        let engine = ctx.lifecycle.get()?;
        let st = engine.st();
        Some(
            st.applied
                .max(st.failure.as_ref().map(|f| f.generation).unwrap_or(0)),
        )
    }

    fn applied(&self) -> u64 {
        self.ctx()
            .map_or(0, |ctx| ctx.dev.applied.load(Ordering::SeqCst))
    }

    fn building(&self) -> bool {
        self.ctx().is_some_and(|ctx| hosts::building(&ctx))
    }

    async fn changed(&self, at_most: Duration) {
        match self.ctx() {
            Some(ctx) => hosts::changed(&ctx, at_most).await,
            None => tokio::time::sleep(at_most.min(Duration::from_millis(50))).await,
        }
    }

    fn dev_plan(&self) -> Option<Arc<dyn DevPlan>> {
        let ctx = self.ctx()?;
        ctx.dev.dev_plan.lock_anyway().clone()
    }

    fn dev_failed_names(&self) -> Vec<String> {
        self.ctx()
            .map(|ctx| devmode::docker_sync::dev_failed_names(&ctx.dev))
            .unwrap_or_default()
    }

    fn supervisor_changed_since(&self, since_ms: i64) -> Option<String> {
        let ctx = self.ctx()?;
        ctx.supervisor().and_then(|s| s.changed_since(since_ms))
    }

    fn last_live(&self) -> Option<Value> {
        let ctx = self.ctx()?;
        hosts::last_live(&ctx)
    }

    fn workspace_generation(&self) -> Option<u64> {
        let ctx = self.ctx()?;
        devmode::workspace(&ctx.dev).map(|w| w.generation())
    }

    fn engine_now(&self) -> Option<EngineNow> {
        let ctx = self.ctx()?;
        let engine = ctx.lifecycle.get()?;
        let st = engine.st();
        Some(EngineNow {
            failure: st.failure.is_some(),
            blocked: st.building.is_some()
                || st.lock != LockState::Open
                || st.down
                || st.stopped.is_some()
                || st.awaiting_up.is_some()
                || st.in_flight > 0,
            open: st.lock == LockState::Open,
            generation: st.generation,
            applied: st.applied,
        })
    }

    fn set_production_run(&self, said: Option<String>) {
        if let Some(ctx) = self.ctx()
            && let Some(engine) = ctx.lifecycle.get()
        {
            engine.set_production_run(said);
        }
    }
}
