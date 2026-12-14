//! The lifecycle's routes as the daemon serves them: each takes the daemon's context, asks its lifecycle and answers.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use super::super::base::reply::Reply;
use super::super::lifecycle::*;
use super::super::types;
use super::Ctx;
use super::hooks::*;

/// `/alive`: `{ work, idleMs, lingerMs }`, no `where`. Not work itself.
pub async fn alive(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    let core = core(ctx);
    core.pull();
    Ok(lifetime::alive_route(&core, body).await)
}

/// `/host`: `{ where, host?, session?, warning? }`; `W/host.json`.
pub async fn host(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    Ok(lifetime::host_route(&core(ctx), body).await)
}

/// The keys of `/state` that state.rs says itself: the lifecycle's own word on them is not taken.
const STATE_OWN: [&str; 5] = ["manifest", "loop", "clients", "builds", "holds"];

/// The lifecycle's part of `/state` (the lock, seal, hold, copy and session fields), put into state.rs's typed
/// fields: the seam `state::fields` calls, so `/state` and the guard's 503 say them, in the type's order. Nothing
/// when the daemon's lifecycle is not made yet.
pub fn fill_state(ctx: &Ctx, fields: &mut types::StateFields) {
    let Some(core) = ctx.lifecycle.get() else {
        return;
    };
    let said = core.state();
    let building = core.st().building;
    let Ok(Value::Object(mut map)) = serde_json::to_value(&*fields) else {
        return;
    };
    // The step in hand is the lifecycle's (state.rs's copy of it can lag a publish).
    map.remove("step");
    let mut taken = map.clone();
    for (key, value) in said {
        if !STATE_OWN.contains(&key.as_str()) {
            taken.insert(key, value);
        }
    }
    taken.insert(
        "holds".into(),
        serde_json::to_value(core.hold_counts()).unwrap_or(json!({})),
    );
    if let Some(asks) = ctx.upward.session_asks() {
        taken.insert("sessionAsks".into(), asks);
    }
    if let (Some(generation), Some(Value::Object(builds))) = (building, taken.get_mut("builds")) {
        builds.entry("building").or_insert(json!(generation));
    }
    match serde_json::from_value::<types::StateFields>(Value::Object(taken.clone())) {
        Ok(filled) => *fields = filled,
        // A field the type does not take as said is left out, the rest stand.
        Err(_) => {
            for (key, value) in taken {
                let mut tried = map.clone();
                tried.insert(key, value);
                if serde_json::from_value::<types::StateFields>(Value::Object(tried.clone()))
                    .is_ok()
                {
                    map = tried;
                }
            }
            if let Ok(filled) = serde_json::from_value(Value::Object(map)) {
                *fields = filled;
            }
        }
    }
}

/// A reply that spreads the state (`{ ...this.state(), started, steps }`): `where`, the whole `/state` document as
/// state.rs says it with the lifecycle's part, then the reply's own keys. Any other reply is left as it is.
fn spread_state(ctx: &Ctx, reply: Reply) -> Reply {
    let Value::Object(body) = reply.body else {
        return reply;
    };
    if !(body.contains_key("lock") && body.contains_key("manifest")) {
        return Reply {
            status: reply.status,
            body: Value::Object(body),
        };
    }
    let mut state = match serde_json::to_value(super::super::state::fields(&ctx.status)) {
        Ok(Value::Object(state)) => state,
        _ => {
            return Reply {
                status: reply.status,
                body: Value::Object(body),
            };
        }
    };
    super::super::state::always_said(&mut state);
    let mut out = Obj::new();
    if let Some(at) = body.get("where") {
        out.insert("where".into(), at.clone());
    }
    let own: Vec<String> = state.keys().cloned().collect();
    out.extend(state);
    for (key, value) in body {
        if key != "where" && !own.contains(&key) {
            out.insert(key, value);
        }
    }
    Reply {
        status: reply.status,
        body: Value::Object(out),
    }
}

/// `/fork-ready` (daemon-hosted): http.rs routes it beside `/ready` once its table names it.
pub async fn fork_ready(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    let said = ready::fork_ready_route(&core(ctx), body).await;
    Ok(spread_state(ctx, said))
}

/// `POST /down {}` (daemon-hosted): the services stopped, and kept stopped.
pub async fn down(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    let said = down::down_route(&core(ctx), body).await;
    super::super::run::end_host_runs(&ctx.paths.work, super::super::run::HOST_RUN_GO_MS).await;
    super::super::stack::forget(&ctx.paths.state);
    Ok(spread_state(ctx, said))
}

/// `POST /services-up { wait? }` (daemon-hosted): what `/down` stopped, started again by the daemon's own start.
pub async fn services_up(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    let said = down::services_up_route(&core(ctx), body).await;
    Ok(spread_state(ctx, said))
}

/// `/forks`: `{ where, written, queued?, until?, error? }`; 400 on a bad body.
pub async fn forks(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    Ok(lifetime::forks_route(&core(ctx), body).await)
}

/// `/take-check`: `{ where, ok, said?, ... }`.
pub async fn take_check(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    Ok(seal::take_check_route(&core(ctx), body).await)
}

/// `/seal`: always 200.
pub async fn seal(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    Ok(seal::seal_route(&core(ctx), body).await)
}

/// `/unseal`.
pub async fn unseal(ctx: &Arc<Ctx>, body: Value, _id: Option<String>) -> Result<Reply> {
    Ok(seal::unseal_route(&core(ctx), body).await)
}

/// `POST /plan` and `/plan?stopped=1`: an `up` has applied a
/// plan, and this daemon's is replaced by it, so that an edit is classified against what runs.
/// `{ ok: true, plan: <in use> | null }`, or 500 `{ ok: false, error }` when the record does not load.
pub async fn plan(ctx: &Arc<Ctx>, _stopped: bool) -> Reply {
    use futures_util::FutureExt;
    // Taken at once, and once more after an apply of the daemon's own that is in hand (`handOver`,
    // checks/hand_over.rs): that apply ran on the plan before.
    let weak = Arc::downgrade(ctx);
    let take = move || {
        let weak = weak.clone();
        async move {
            match weak.upgrade() {
                // hand_over carries the sentence said as a String.
                Some(ctx) => take_plan_now(&ctx).map_err(String::from),
                None => Err("the daemon is gone".to_string()),
            }
        }
        .boxed()
    };
    let busy = Arc::downgrade(ctx);
    let queue = async move {
        while let Some(ctx) = busy.upgrade() {
            if !super::hosts::building(&ctx) {
                break;
            }
            super::hosts::changed(&ctx, std::time::Duration::from_millis(1000)).await;
        }
    }
    .boxed();
    let handed = super::super::checks::hand_over::hand_over(take, queue);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(handed.queue);
    }
    match handed.answered.await {
        Ok(()) => {
            let in_use = ctx.plan_in_use.lock_anyway().clone();
            Reply::ok(json!({ "ok": true, "plan": in_use }))
        }
        Err(error) => Reply::new(500, json!({ "ok": false, "error": error })),
    }
}

/// `/plan`'s take: the plan an `up` applied, read and made the daemon's.
fn take_plan_now(ctx: &Arc<Ctx>) -> Result<(), LifecycleError> {
    take_plan_from(ctx, false)
}

/// `/fork-ready`'s take for a copy planned from its Railway file (hosted.rs `set_addresses`): the file's plan,
/// loaded with applied-up.json's options, not the empty handed document.
/// Its error is the sentence said, as hosted.rs puts it into its answer.
pub fn take_file_plan(ctx: &Arc<Ctx>) -> Result<(), String> {
    take_plan_from(ctx, true).map_err(|error| error.0)
}

fn take_plan_from(ctx: &Arc<Ctx>, from_file: bool) -> Result<(), LifecycleError> {
    // Read before anything is replaced: a plan that does not load leaves the one in use as it is.
    // With `from_file` (a fork's addresses written for a sandbox planned from its file): the file's plan, not the empty
    // handed document; else the plan handed in, as before.
    let (plan, in_use) =
        super::super::plan::take_plan(&ctx.paths.state, super::super::types::PlanHow::Up)
            .and_then(|(handed, in_use)| {
                let in_force = match ctx.applied_plan.file_plan().filter(|_| from_file) {
                    Some(planned) => Some((*planned?).clone()),
                    None => handed,
                };
                Ok((in_force, in_use))
            })?;
    if let Some(plan) = plan {
        ctx.applied_plan.set_plan(plan);
    }
    *ctx.plan_in_use.lock_anyway() = in_use;
    // What was known of the plan before is not of this one (the dev stamp and dev containers are forgotten): a
    // production set of the plan before is taken down, and the record answers no check
    // until one has run on this plan.
    super::super::checks::daemon::plan_changed(&ctx.checks);
    let dev = ctx.dev.dev_plan.lock_anyway().clone();
    if let Some(dev) = dev {
        dev.plan_changed();
    }
    refollow_soon(ctx);
    Ok(())
}

/// `GET /hold?service=<key>[&public=1]`: held until the service's generation is live, 60 s
/// at most (lifecycle/hold.rs).
pub async fn hold_http(ctx: &Arc<Ctx>, query: &str, no_wait: bool) -> HoldSaid {
    let (service, public) = hold::parse_query(query);
    let core = core(ctx);
    core.pull();
    hold::hold(&core, &deps_of(ctx), &service, !no_wait, public).await
}
