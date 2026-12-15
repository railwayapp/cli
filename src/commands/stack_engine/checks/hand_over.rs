//! `/plan`'s hand-over: an `up` that applied another plan hands it to the running daemon. The plan is taken AT ONCE
//! (the asking `up` holds the apply lock until it is answered, so waiting behind the daemon's own apply would never
//! end), and taken once more after whatever the daemon's queue holds: an apply of the daemon's own that was in hand ran
//! on the plan before and may have written it back.
//!
//! Here because the production set follows the plan (checks/daemon.rs `plan_changed` is part of the take); the take itself is the
//! lifecycle's `/plan` (lifecycle.rs `plan`).

use futures_util::future::{BoxFuture, FutureExt, Shared};

/// The answer to the asking `up` and the queue that follows it.
pub struct HandedOver {
    /// Resolves when the plan has been taken now; `Err` is a plan that does not load (said to the `up`).
    pub answered: Shared<BoxFuture<'static, Result<(), String>>>,
    /// The daemon's queue: what it held, then the plan taken again (only when the first take succeeded). A take
    /// that fails here leaves the queue working.
    pub queue: BoxFuture<'static, ()>,
}

/// Hands the plan over. `take` is started at once: the returned `answered` is already running when this returns
/// if polled by its caller, and the queue's second take waits for both `queue` and the first answer.
pub fn hand_over<T>(take: T, queue: BoxFuture<'static, ()>) -> HandedOver
where
    T: Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
{
    let answered = take().shared();
    let first = answered.clone();
    let queue = async move {
        queue.await;
        if first.await.is_ok() {
            let _ = take().await;
        }
    }
    .boxed();
    HandedOver { answered, queue }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// "the daemon's plan follows up: the plan is taken at once, not from behind the daemon's
    /// queue, where an apply of its own waits for the lock the asking up still holds (the up would never end); and
    /// once more after that apply"
    #[tokio::test]
    async fn the_daemons_plan_follows_up_the_plan_is_taken_at_once_not_from_behind_the_daemons_queue()
     {
        let order: Arc<Mutex<Vec<String>>> = Arc::default();
        let (release, lock) = tokio::sync::oneshot::channel::<()>();
        // The daemon's queue: an apply of its own, which waits for the lock the up holds.
        let mine = order.clone();
        let queue = async move {
            mine.lock()
                .unwrap()
                .push("daemon's apply waits for the lock".into());
            let _ = lock.await;
            mine.lock().unwrap().push("daemon's apply ran".into());
        }
        .boxed();
        let taken = order.clone();
        let take = move || {
            let taken = taken.clone();
            async move {
                taken.lock().unwrap().push("plan taken".into());
                Ok(())
            }
            .boxed()
        };
        let handed = hand_over(take, queue);
        let queue = tokio::spawn(handed.queue);
        let answered = tokio::time::timeout(Duration::from_millis(500), handed.answered).await;
        assert_eq!(
            answered.ok(),
            Some(Ok(())),
            "the up is answered while the daemon's apply still waits for the up's lock"
        );
        tokio::task::yield_now().await;
        assert_eq!(
            *order.lock().unwrap(),
            ["plan taken", "daemon's apply waits for the lock"]
        );
        // The up ends and lets the lock go: the daemon's apply runs, and the plan is taken again after it.
        release.send(()).unwrap();
        queue.await.unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            [
                "plan taken",
                "daemon's apply waits for the lock",
                "daemon's apply ran",
                "plan taken"
            ]
        );

        // A plan that does not load is said to the up and leaves the queue working.
        let failing = hand_over(
            || async { Err("does not load".to_string()) }.boxed(),
            async {}.boxed(),
        );
        assert_eq!(failing.answered.await, Err("does not load".to_string()));
        failing.queue.await;
    }
}
