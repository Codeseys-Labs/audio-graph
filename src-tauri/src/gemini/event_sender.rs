use audio_graph_provider_contract::CancellationToken;
use crossbeam_channel::{Sender, TrySendError};
use std::time::Duration;

use crate::session_events::{Outbox, OutboxState};
use crate::shared_runtime::TaskEnd;

/// Event delivery for a realtime agent's session task.
///
/// [`Self::send`] never waits: it puts the event in the session's outbox and
/// [`crate::session_events::run_session`] moves it to the consumer's bounded
/// queue in order, holding the task back at its own await point while that
/// queue is full. So the task is never inside a blocking call on a runtime
/// worker, and a stop or a cancellation always reaches it.
pub(crate) struct RealtimeEventSender<T> {
    /// The consumer's bounded queue.
    sender: Sender<T>,
    /// Where [`Self::send`] puts events: the session's outbox.
    staged: Sender<T>,
    /// `None` for a sender that delivers straight to `sender` (tests).
    outbox: Option<OutboxState<T>>,
    cancel: CancellationToken,
}

impl<T> RealtimeEventSender<T> {
    /// A sender with no outbox, for tests that call a message handler
    /// directly: `send` delivers to `sender` itself and gives up when
    /// cancelled.
    #[cfg(test)]
    pub(crate) fn new(sender: Sender<T>, cancel: CancellationToken) -> Self {
        Self {
            staged: sender.clone(),
            sender,
            outbox: None,
            cancel,
        }
    }

    /// The sender a session task reports through. `staged` is the sending
    /// half of `outbox`; `sender` is the consumer's queue the outbox is
    /// delivered to.
    pub(crate) fn for_session(
        sender: Sender<T>,
        staged: Sender<T>,
        outbox: &Outbox<T>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            outbox: Some(outbox.state(&staged)),
            sender,
            staged,
            cancel,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Report `event`. Never waits for the consumer. Returns `false` when
    /// the session is cancelled or the event has nowhere to go.
    pub(crate) fn send(&self, event: T) -> bool {
        #[cfg(test)]
        if self.outbox.is_none() {
            return self.send_direct(event);
        }
        !self.cancel.is_cancelled() && self.staged.send(event).is_ok()
    }

    #[cfg(test)]
    fn send_direct(&self, mut event: T) -> bool {
        use crossbeam_channel::SendTimeoutError;
        while !self.cancel.is_cancelled() {
            match self.sender.send_timeout(event, Duration::from_millis(20)) {
                Ok(()) => return true,
                Err(SendTimeoutError::Timeout(pending)) => event = pending,
                Err(SendTimeoutError::Disconnected(_)) => return false,
            }
        }
        false
    }

    /// Whether events sent earlier are still waiting for the consumer.
    fn has_waiting(&self) -> bool {
        self.outbox.as_ref().is_some_and(OutboxState::has_waiting)
    }

    /// Whether an event sent now would have to wait: the consumer's queue is
    /// full, or earlier events are still waiting for it.
    pub(crate) fn is_full(&self) -> bool {
        self.has_waiting() || self.sender.is_full()
    }

    /// Put `event` straight into the consumer's queue if that keeps the
    /// order: it is refused as `Full` while earlier events are waiting.
    pub(crate) fn try_send(&self, event: T) -> Result<(), TrySendError<T>> {
        if self.has_waiting() {
            return Err(TrySendError::Full(event));
        }
        self.sender.try_send(event)
    }
}

/// Once finish begins, no consumer is required to keep polling events.
/// Free space only under backpressure so the worker can hand over its last
/// events, without dropping a terminal event if a consumer raced with the
/// check.
///
/// Takes at most [`crate::shared_runtime::SESSION_CLOSE_TIMEOUT`] in all,
/// against one deadline fixed when it starts: a worker that has not ended
/// [`crate::shared_runtime::CANCEL_SETTLE`] before it is cancelled, and the
/// rest is for the cancellation to land. Anything but a clean end is logged
/// with a closed code. Never blocks the calling thread.
///
/// The error says what happened to the worker: `cancelled()` when it was
/// cancelled, by this call at its deadline or by an earlier one whose future
/// was dropped; `operation_failed()` when it panicked.
///
/// `handle` is borrowed so the caller keeps the worker while this waits: if
/// this future is dropped part-way, the worker is still owned and finish can
/// be called again. Once this returns the handle must not be awaited again.
pub(crate) async fn finish_worker<T>(
    handle: &mut tokio::task::JoinHandle<()>,
    tx: &crossbeam_channel::Sender<T>,
    rx: &crossbeam_channel::Receiver<T>,
    cancel: CancellationToken,
    is_terminal: impl Fn(&T) -> bool,
    label: &'static str,
) -> TaskEnd {
    let deadline =
        crate::shared_runtime::close_deadline(crate::shared_runtime::SESSION_CLOSE_TIMEOUT);
    let graceful = tokio::time::sleep_until(crate::shared_runtime::graceful_until(deadline));
    tokio::pin!(graceful);
    // A full queue with no consumer is relieved here, on a short tick, so
    // the worker's last events have somewhere to go.
    let mut relieve = tokio::time::interval(Duration::from_millis(5));
    relieve.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            joined = &mut *handle => {
                let end = crate::shared_runtime::classify(joined);
                crate::shared_runtime::report(label, end);
                return end;
            }
            () = &mut graceful => {
                cancel.cancel();
                // A worker that sees the token ends by itself, which the
                // join reports as a normal end. It was cancelled all the
                // same.
                let end = match crate::shared_runtime::cancel_and_settle(handle, deadline).await {
                    TaskEnd::Finished => TaskEnd::Cancelled,
                    other => other,
                };
                crate::shared_runtime::report(label, end);
                return end;
            }
            _ = relieve.tick() => {
                if rx.is_full() {
                    let batch = rx.capacity().unwrap_or(64).div_ceil(2).max(1);
                    for _ in 0..batch {
                        match rx.try_recv() {
                            Ok(event) if is_terminal(&event) => {
                                let _ = tx.try_send(event);
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
}

/// What [`finish_worker`] returns for how the worker ended.
pub(crate) fn worker_result(
    end: TaskEnd,
) -> Result<(), audio_graph_provider_contract::RuntimeDiagnostic> {
    use audio_graph_provider_contract::realtime;
    match end {
        TaskEnd::Finished | TaskEnd::Undelivered => Ok(()),
        TaskEnd::Cancelled | TaskEnd::Abandoned => Err(realtime::cancelled()),
        TaskEnd::Panicked => Err(realtime::operation_failed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_provider_contract::realtime;

    async fn finish(
        handle: &mut tokio::task::JoinHandle<()>,
    ) -> Result<(), audio_graph_provider_contract::RuntimeDiagnostic> {
        let (tx, rx) = crossbeam_channel::bounded::<u32>(4);
        worker_result(
            finish_worker(
                handle,
                &tx,
                &rx,
                CancellationToken::new(),
                |_| false,
                "test",
            )
            .await,
        )
    }

    /// Finding D for the agents: a retried finish that finds a worker the
    /// first attempt had already cancelled records the cancellation, as an
    /// uninterrupted finish does, not a failed operation.
    #[tokio::test(start_paused = true)]
    async fn a_worker_cancelled_by_an_earlier_finish_is_recorded_as_cancelled() {
        let (mut worker, dropped) = crate::shared_runtime::task_that_never_ends();
        // The worker is running when the first attempt gets to it.
        tokio::task::yield_now().await;
        worker.abort();
        dropped.await.expect("the earlier abort landed");
        assert_eq!(finish(&mut worker).await, Err(realtime::cancelled()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_panicked_is_recorded_as_a_failed_operation() {
        let mut worker = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            panic!("session worker panic (expected by this test)");
        });
        assert_eq!(finish(&mut worker).await, Err(realtime::operation_failed()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_never_ends_is_cancelled_at_the_deadline() {
        let (mut worker, dropped) = crate::shared_runtime::task_that_never_ends();
        let started = tokio::time::Instant::now();
        assert_eq!(finish(&mut worker).await, Err(realtime::cancelled()));
        assert!(started.elapsed() <= crate::shared_runtime::SESSION_CLOSE_TIMEOUT);
        dropped.await.expect("the worker is gone");
    }
}
