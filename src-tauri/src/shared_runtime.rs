//! The one Tokio runtime the streaming sessions run on (#717).
//!
//! The streaming clients (`asr::{deepgram, soniox, assemblyai,
//! openai_realtime, aws_transcribe}`, `gemini`, `openai_realtime`) build no
//! runtime of their own. Each takes a [`tokio::runtime::Handle`] and spawns
//! its session task there; production passes [`handle`], tests pass the
//! runtime they run on.
//!
//! Only [`handle`] names Tauri. The clients import the task helpers below
//! and nothing else from this module.

use std::time::Duration;

use tokio::task::JoinHandle;

/// How long a close waits for a session task before it gives up.
///
/// The same three seconds every client's `Drop` used to give its own
/// runtime in `Runtime::shutdown_timeout`.
pub(crate) const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// The part of a close budget kept back for a cancelled task to be dropped.
///
/// A task that is cancelled is dropped the next time the runtime schedules
/// it, which takes microseconds unless the task is inside a blocking call.
/// Waiting this long for it means a close that returns has, in every
/// ordinary case, released the task's socket and its event sender.
const CANCEL_SETTLE: Duration = Duration::from_millis(100);

/// The application's shared runtime.
///
/// From a plain OS thread, `handle().block_on(..)` is fine. From code that
/// already runs on a runtime (an async command, a task) it panics: await
/// there instead.
pub(crate) fn handle() -> tokio::runtime::Handle {
    tauri::async_runtime::handle().inner().clone()
}

/// Wait for `task` to end by itself, for at most `budget`; past that, cancel
/// it. Returns whether the task ended by itself.
///
/// The whole call is bounded by `budget`: the last [`CANCEL_SETTLE`] of it is
/// spent waiting for the cancellation to land, not for the task to finish.
/// A task stuck in a blocking call cannot be cancelled; it is left behind
/// and the call still returns on time.
pub(crate) async fn join_or_cancel(mut task: JoinHandle<()>, budget: Duration) -> bool {
    if tokio::time::timeout(graceful_part(budget), &mut task)
        .await
        .is_ok()
    {
        return true;
    }
    cancel_and_settle(task).await;
    false
}

/// The part of a close `budget` a task has to end by itself.
pub(crate) fn graceful_part(budget: Duration) -> Duration {
    budget.saturating_sub(CANCEL_SETTLE)
}

/// Cancel `task` and wait briefly for the runtime to drop it.
pub(crate) async fn cancel_and_settle(task: JoinHandle<()>) {
    task.abort();
    let _ = tokio::time::timeout(CANCEL_SETTLE, task).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_task_that_ends_by_itself_is_joined() {
        let task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        assert!(join_or_cancel(task, Duration::from_secs(3)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_never_ends_is_cancelled_within_the_budget() {
        struct Dropped(tokio::sync::oneshot::Sender<()>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let (replacement, _) = tokio::sync::oneshot::channel();
                let _ = std::mem::replace(&mut self.0, replacement).send(());
            }
        }
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _held = Dropped(dropped_tx);
            std::future::pending::<()>().await;
        });
        let started = tokio::time::Instant::now();
        assert!(!join_or_cancel(task, Duration::from_secs(3)).await);
        assert!(started.elapsed() <= Duration::from_secs(3));
        dropped_rx
            .await
            .expect("the cancelled task's state is dropped");
    }
}
