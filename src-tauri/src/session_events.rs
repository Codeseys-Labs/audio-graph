//! Event delivery from a streaming session task to its consumer, without a
//! blocking call on a runtime worker (#717).
//!
//! A session task reports to its consumer over a bounded
//! `crossbeam_channel`. Its code sends from synchronous message handlers as
//! well as from async code, so a send that waits for room would block the
//! worker thread the task runs on: the task could not be cancelled, could not
//! see a stop, and on a shared runtime it would take a worker away from
//! everything else.
//!
//! [`run_session`] removes the wait from the send. The task sends into an
//! unbounded [`outbox`], which never blocks, and `run_session` moves the
//! events to the consumer's queue between polls of the task, in the order
//! they were sent. When the consumer's queue is full the task is not polled:
//! it waits at its own await point, as it used to wait inside the send, so
//! the backpressure is the same. A stop ends that wait, and a cancellation
//! lands at once because the task is always at an await point.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TrySendError};
use tokio::time::Instant;

/// How often a full consumer queue is tried again.
const RETRY: Duration = Duration::from_millis(2);

/// How long events that a stopped session could not deliver are kept for a
/// consumer that is slow, before they are dropped.
///
/// Counted from the moment the session task has ended, so it comes after the
/// task's own stop sequence and stays well inside every close deadline.
pub(crate) const STOP_DELIVERY_GRACE: Duration = Duration::from_millis(250);

/// Whether the session is being stopped, which decides what happens to
/// events the consumer has no room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopping {
    /// Running. A full queue holds the session task back.
    No,
    /// A stop was requested. The task runs on so it can finish its stop
    /// sequence; events wait for room until [`STOP_DELIVERY_GRACE`] after it
    /// has ended.
    Graceful,
    /// Cancelled. Events without room are dropped.
    Cancelled,
}

/// The receiving half of a session's outbox: events the task has sent that
/// the consumer's queue has not taken yet.
pub(crate) struct Outbox<T> {
    staged: Receiver<T>,
    /// The oldest undelivered event, taken out of `staged` when the
    /// consumer's queue turned out to be full.
    held: Option<T>,
    holding: Arc<AtomicBool>,
}

/// A view of an [`Outbox`] for code that also sends straight to the
/// consumer's queue and must not overtake events that are still waiting.
pub(crate) struct OutboxState<T> {
    staged: Sender<T>,
    holding: Arc<AtomicBool>,
}

impl<T> OutboxState<T> {
    /// Whether events sent earlier are still waiting for the consumer.
    pub(crate) fn has_waiting(&self) -> bool {
        self.holding.load(Ordering::SeqCst) || !self.staged.is_empty()
    }
}

/// A new outbox. The sender never blocks; it is what the session task's code
/// is given in place of the consumer's queue.
pub(crate) fn outbox<T>() -> (Sender<T>, Outbox<T>) {
    let (sender, staged) = crossbeam_channel::unbounded();
    (
        sender,
        Outbox {
            staged,
            held: None,
            holding: Arc::new(AtomicBool::new(false)),
        },
    )
}

impl<T> Outbox<T> {
    pub(crate) fn state(&self, sender: &Sender<T>) -> OutboxState<T> {
        OutboxState {
            staged: sender.clone(),
            holding: Arc::clone(&self.holding),
        }
    }

    /// Move events to `out`, oldest first, until it is full. Returns whether
    /// events are still waiting. With no consumer left the events are
    /// discarded, as a failed send discarded them.
    fn forward(&mut self, out: &Sender<T>) -> bool {
        loop {
            let event = match self.held.take() {
                Some(event) => event,
                None => match self.staged.try_recv() {
                    Ok(event) => event,
                    Err(_) => {
                        self.holding.store(false, Ordering::SeqCst);
                        return false;
                    }
                },
            };
            match out.try_send(event) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                Err(TrySendError::Full(event)) => {
                    self.held = Some(event);
                    self.holding.store(true, Ordering::SeqCst);
                    return true;
                }
            }
        }
    }

    /// Drop every waiting event. Returns how many there were.
    fn discard(&mut self) -> usize {
        let mut dropped = usize::from(self.held.take().is_some());
        while self.staged.try_recv().is_ok() {
            dropped += 1;
        }
        self.holding.store(false, Ordering::SeqCst);
        dropped
    }
}

/// Run a session task, delivering what it puts in `outbox` to `out`.
///
/// Ends when `body` has ended and its events are delivered, or dropped
/// because the session was stopping and the consumer had no room. Every wait
/// in here is an await point, so aborting the task that runs this always
/// takes effect. `label` names the client in the one log line this writes.
pub(crate) async fn run_session<T>(
    body: impl Future<Output = ()>,
    mut outbox: Outbox<T>,
    out: Sender<T>,
    stopping: impl Fn() -> Stopping,
    label: &'static str,
) {
    tokio::pin!(body);
    let retry = tokio::time::sleep(RETRY);
    tokio::pin!(retry);

    std::future::poll_fn(|cx| {
        loop {
            if outbox.forward(&out) {
                match stopping() {
                    Stopping::No => {
                        // The consumer has no room. The task waits here, at
                        // its own await point, where it used to wait inside
                        // a blocking send.
                        retry.as_mut().reset(Instant::now() + RETRY);
                        if retry.as_mut().poll(cx).is_pending() {
                            return Poll::Pending;
                        }
                        continue;
                    }
                    Stopping::Graceful => {}
                    Stopping::Cancelled => {
                        outbox.discard();
                    }
                }
            }
            if body.as_mut().poll(cx).is_ready() {
                return Poll::Ready(());
            }
            // Deliver what this poll produced. If the consumer is full, come
            // back for the rest: nothing else would wake this task for it.
            if !outbox.forward(&out) {
                return Poll::Pending;
            }
            retry.as_mut().reset(Instant::now() + RETRY);
            if retry.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    })
    .await;

    let mut grace_ends = None;
    while outbox.forward(&out) {
        match stopping() {
            Stopping::No => {}
            Stopping::Graceful => {
                let ends = *grace_ends.get_or_insert_with(|| Instant::now() + STOP_DELIVERY_GRACE);
                if Instant::now() >= ends {
                    break;
                }
            }
            Stopping::Cancelled => break,
        }
        tokio::time::sleep(RETRY).await;
    }
    let dropped = outbox.discard();
    if dropped > 0 {
        log::warn!(
            "{label}: session events dropped at stop code=event_delivery_abandoned count={dropped}"
        );
    }
}

/// Deliver one event from outside a session task, waiting for room without
/// blocking the thread. Gives up when `give_up` says so or the consumer is
/// gone. Returns whether the event was delivered.
pub(crate) async fn send<T>(out: &Sender<T>, mut event: T, give_up: impl Fn() -> bool) -> bool {
    loop {
        match out.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(pending)) => {
                if give_up() {
                    return false;
                }
                event = pending;
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// [`send`], giving up after `within`.
pub(crate) async fn send_within<T>(out: &Sender<T>, event: T, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    send(out, event, || Instant::now() >= deadline).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn full_queue() -> (Sender<u32>, Receiver<u32>) {
        let (out, consumer) = crossbeam_channel::bounded(2);
        out.try_send(0).unwrap();
        out.try_send(0).unwrap();
        (out, consumer)
    }

    #[tokio::test(start_paused = true)]
    async fn events_arrive_in_order_and_a_full_queue_holds_the_task_back() {
        let (out, consumer) = crossbeam_channel::bounded(2);
        let (events, outbox) = outbox();
        let steps = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run_session(
            {
                let steps = Arc::clone(&steps);
                async move {
                    for event in 1..=6_u32 {
                        events.send(event).unwrap();
                        steps.store(event as usize, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                    }
                }
            },
            outbox,
            out,
            || Stopping::No,
            "test",
        ));

        tokio::time::sleep(Duration::from_millis(50)).await;
        // Two events fill the queue and the third is held: the task got as
        // far as its next await point and no further.
        assert_eq!(steps.load(Ordering::SeqCst), 3);
        assert!(!task.is_finished());

        let mut received = Vec::new();
        while received.len() < 6 {
            match consumer.try_recv() {
                Ok(event) => received.push(event),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        assert_eq!(received, [1, 2, 3, 4, 5, 6]);
        task.await.unwrap();
    }

    /// The single-worker case of #717: a consumer that has stopped reading
    /// must not keep the task from seeing a stop.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_stop_reaches_a_task_whose_consumer_has_stalled() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_seen, stop_was_seen) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(run_session(
            {
                let stop = Arc::clone(&stop);
                async move {
                    events.send(1).unwrap();
                    while !stop.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    // The stop sequence reports too; the consumer is still
                    // not reading.
                    events.send(2).unwrap();
                    let _ = stop_seen.send(());
                }
            },
            outbox,
            out,
            {
                let stop = Arc::clone(&stop);
                move || {
                    if stop.load(Ordering::SeqCst) {
                        Stopping::Graceful
                    } else {
                        Stopping::No
                    }
                }
            },
            "test",
        ));

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!task.is_finished());
        stop.store(true, Ordering::SeqCst);
        let stopped_at = Instant::now();
        stop_was_seen.await.expect("the task ran its stop sequence");
        task.await.unwrap();
        assert!(stopped_at.elapsed() <= STOP_DELIVERY_GRACE + Duration::from_millis(50));
        // What the consumer already had is untouched; the rest was dropped.
        assert_eq!(consumer.try_iter().collect::<Vec<_>>(), [0, 0]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_task_held_back_by_a_full_queue_can_be_cancelled() {
        let (out, _consumer) = full_queue();
        let (events, outbox) = outbox();
        let mut task = tokio::spawn(run_session(
            async move {
                events.send(1).unwrap();
                std::future::pending::<()>().await;
            },
            outbox,
            out,
            || Stopping::No,
            "test",
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            crate::shared_runtime::join_or_cancel(&mut task, Duration::from_secs(1)).await,
            crate::shared_runtime::TaskEnd::Cancelled
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_session_drops_what_the_consumer_has_no_room_for() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        run_session(
            async move {
                events.send(1).unwrap();
            },
            outbox,
            out,
            || Stopping::Cancelled,
            "test",
        )
        .await;
        assert_eq!(consumer.try_iter().collect::<Vec<_>>(), [0, 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_ended_by_itself_keeps_its_last_events_for_a_slow_consumer() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        let task = tokio::spawn(run_session(
            async move {
                events.send(7).unwrap();
            },
            outbox,
            out,
            || Stopping::No,
            "test",
        ));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!task.is_finished());
        assert_eq!(consumer.try_recv(), Ok(0));
        task.await.unwrap();
        assert_eq!(consumer.try_iter().collect::<Vec<_>>(), [0, 7]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_direct_send_gives_up_at_its_deadline() {
        let (out, consumer) = full_queue();
        let started = Instant::now();
        assert!(!send_within(&out, 9, STOP_DELIVERY_GRACE).await);
        assert!(started.elapsed() <= STOP_DELIVERY_GRACE + RETRY);
        assert_eq!(consumer.try_recv(), Ok(0));
        assert!(send_within(&out, 9, STOP_DELIVERY_GRACE).await);
    }

    #[test]
    fn waiting_events_are_visible_to_a_direct_sender() {
        let (out, consumer) = full_queue();
        let (events, mut outbox) = outbox();
        let state = outbox.state(&events);
        assert!(!state.has_waiting());
        events.send(1).unwrap();
        assert!(state.has_waiting());
        assert!(outbox.forward(&out));
        assert!(state.has_waiting());
        consumer.try_recv().unwrap();
        assert!(!outbox.forward(&out));
        assert!(!state.has_waiting());
    }
}
