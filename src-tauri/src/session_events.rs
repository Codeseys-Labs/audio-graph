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
//!
//! Nothing here drops an event on a timer. What a session has sent stays
//! until the consumer takes it. It is dropped only when the session is
//! cancelled, or when the task is aborted, which is what a client's `close`
//! does at its own deadline. Every dropped event is counted, so the `close`
//! can say so ([`OutboxState::outcome`]).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TrySendError};
use tokio::time::Instant;

use crate::shared_runtime::TaskEnd;

/// How often a full consumer queue is tried again.
const RETRY: Duration = Duration::from_millis(2);

/// Whether the session is being stopped, which decides what happens while
/// the consumer has no room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopping {
    /// Running. A full queue holds the session task back.
    No,
    /// A stop was requested. The task runs on so it can finish its stop
    /// sequence; its events keep waiting for room.
    Graceful,
    /// Cancelled. Every event that is not yet in the consumer's queue is
    /// dropped, the one held back for room included: nothing more is
    /// delivered once a session is cancelled, even if the consumer makes
    /// room.
    Cancelled,
}

/// What an outbox shares with the views of it.
#[derive(Default)]
struct Shared {
    /// An event has left `staged` and is not in the consumer's queue yet:
    /// it is being moved, or it is held because the queue was full.
    in_hand: AtomicBool,
    /// The session task's own code has ended: whatever stop sequence it had
    /// is complete, and only delivery is left.
    body_ended: AtomicBool,
    /// Events dropped without being delivered.
    dropped: AtomicUsize,
}

/// The receiving half of a session's outbox: events the task has sent that
/// the consumer's queue has not taken yet.
///
/// Dropping it (the task ended or was aborted) drops the events still in it,
/// counts them and logs the count with a closed code.
pub(crate) struct Outbox<T> {
    staged: Receiver<T>,
    /// The oldest undelivered event, taken out of `staged` when the
    /// consumer's queue turned out to be full.
    held: Option<T>,
    shared: Arc<Shared>,
    /// Told about each event that is dropped undelivered.
    on_dropped: Box<dyn FnMut(&T) + Send>,
    label: &'static str,
}

/// A view of an [`Outbox`] for the client that owns the session: whether
/// events are still waiting, and what became of them.
pub(crate) struct OutboxState<T> {
    staged: Sender<T>,
    shared: Arc<Shared>,
}

impl<T> Clone for OutboxState<T> {
    fn clone(&self) -> Self {
        Self {
            staged: self.staged.clone(),
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> OutboxState<T> {
    /// Whether events sent earlier are still waiting for the consumer.
    ///
    /// Code that publishes straight to the consumer's queue from outside the
    /// session task checks this first, so it cannot overtake them. It never
    /// misses an event that was sent before the check began.
    pub(crate) fn has_waiting(&self) -> bool {
        // `staged` is read first, and the order matters. The pump raises
        // `in_hand` before it takes an event out of `staged`, and lowers it
        // only when everything it took is in the consumer's queue or
        // dropped. So an event already gone from `staged` when it is read
        // here still shows in `in_hand`, read after it. Read the other way
        // round, the pump could take the event between the two reads and it
        // would be seen in neither place.
        !self.staged.is_empty() || self.shared.in_hand.load(Ordering::SeqCst)
    }

    /// How many events were dropped without being delivered.
    pub(crate) fn dropped(&self) -> usize {
        self.shared.dropped.load(Ordering::SeqCst)
    }

    /// What a close amounts to, given how its task ended and what the
    /// session delivered.
    ///
    /// [`TaskEnd::Finished`] stands only if nothing was dropped. A task that
    /// had finished its own work and was cancelled at the deadline with
    /// events still waiting is [`TaskEnd::Undelivered`], not a cancelled
    /// stop sequence.
    pub(crate) fn outcome(&self, end: TaskEnd) -> TaskEnd {
        let dropped = self.dropped() > 0;
        match end {
            TaskEnd::Finished if dropped => TaskEnd::Undelivered,
            TaskEnd::Cancelled if dropped && self.shared.body_ended.load(Ordering::SeqCst) => {
                TaskEnd::Undelivered
            }
            other => other,
        }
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
            shared: Arc::default(),
            on_dropped: Box::new(|_| {}),
            label: "session",
        },
    )
}

impl<T> Outbox<T> {
    pub(crate) fn state(&self, sender: &Sender<T>) -> OutboxState<T> {
        OutboxState {
            staged: sender.clone(),
            shared: Arc::clone(&self.shared),
        }
    }

    /// Have `on_dropped` told about each event that is dropped undelivered.
    /// A client uses it to take back a "terminal event sent" mark when that
    /// event never reached the consumer.
    pub(crate) fn on_dropped(mut self, on_dropped: impl FnMut(&T) + Send + 'static) -> Self {
        self.on_dropped = Box::new(on_dropped);
        self
    }

    /// Move events to `out`, oldest first, until it is full. Returns whether
    /// events are still waiting. With no consumer left the events are
    /// discarded, as a failed send discarded them.
    fn forward(&mut self, out: &Sender<T>) -> bool {
        // Raised before an event leaves `staged`, so `has_waiting` never
        // finds it in neither place.
        self.shared.in_hand.store(true, Ordering::SeqCst);
        loop {
            let event = match self.held.take() {
                Some(event) => event,
                None => match self.staged.try_recv() {
                    Ok(event) => event,
                    Err(_) => {
                        self.shared.in_hand.store(false, Ordering::SeqCst);
                        return false;
                    }
                },
            };
            match out.try_send(event) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                Err(TrySendError::Full(event)) => {
                    self.held = Some(event);
                    return true;
                }
            }
        }
    }

    /// Drop every waiting event and count it.
    fn discard(&mut self) {
        let mut dropped = 0;
        while let Some(event) = self.held.take().or_else(|| self.staged.try_recv().ok()) {
            (self.on_dropped)(&event);
            dropped += 1;
        }
        self.shared.dropped.fetch_add(dropped, Ordering::SeqCst);
        self.shared.in_hand.store(false, Ordering::SeqCst);
    }
}

impl<T> Drop for Outbox<T> {
    fn drop(&mut self) {
        self.discard();
        let dropped = self.shared.dropped.load(Ordering::SeqCst);
        if dropped > 0 {
            log::warn!(
                "{}: session events dropped undelivered code=event_delivery_abandoned \
                 count={dropped}",
                self.label
            );
        }
    }
}

/// Run a session task, delivering what it puts in `outbox` to `out`.
///
/// Ends when `body` has ended and its events are delivered. If the consumer
/// has no room, they wait: until the session is cancelled, or until the task
/// that runs this is aborted, which is what a `close` does at its deadline.
/// Every wait in here is an await point, so that abort always takes effect.
/// `label` names the client in the log line for dropped events.
pub(crate) async fn run_session<T>(
    body: impl Future<Output = ()>,
    mut outbox: Outbox<T>,
    out: Sender<T>,
    stopping: impl Fn() -> Stopping,
    label: &'static str,
) {
    outbox.label = label;
    tokio::pin!(body);
    let retry = tokio::time::sleep(RETRY);
    tokio::pin!(retry);

    // The cancellation is looked at before anything is forwarded, each time:
    // a consumer that makes room just after a cancellation gets nothing
    // more.
    std::future::poll_fn(|cx| {
        loop {
            match stopping() {
                Stopping::Cancelled => outbox.discard(),
                Stopping::Graceful => {
                    outbox.forward(&out);
                }
                Stopping::No => {
                    if outbox.forward(&out) {
                        // The consumer has no room. The task waits here, at
                        // its own await point, where it used to wait inside
                        // a blocking send.
                        retry.as_mut().reset(Instant::now() + RETRY);
                        if retry.as_mut().poll(cx).is_pending() {
                            return Poll::Pending;
                        }
                        continue;
                    }
                }
            }
            if body.as_mut().poll(cx).is_ready() {
                return Poll::Ready(());
            }
            // Deliver what this poll produced. If the consumer is full, come
            // back for the rest: nothing else would wake this task for it.
            if stopping() == Stopping::Cancelled {
                outbox.discard();
                return Poll::Pending;
            }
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
    outbox.shared.body_ended.store(true, Ordering::SeqCst);

    // The session's own work is done. What it sent stays for the consumer;
    // only a cancellation, or the abort a close sends at its deadline, ends
    // the wait. Dropping the outbox counts what was left.
    while stopping() != Stopping::Cancelled && outbox.forward(&out) {
        tokio::time::sleep(RETRY).await;
    }
}

/// Deliver one event from outside a session task, waiting for room without
/// blocking the thread. Gives up when `give_up` says so or the consumer is
/// gone. Returns whether the event is in the consumer's queue.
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

/// [`send`], giving up at `deadline` and not after it. Tries once even if
/// the deadline has passed.
pub(crate) async fn send_until<T>(out: &Sender<T>, mut event: T, deadline: Instant) -> bool {
    loop {
        match out.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(pending)) => {
                if Instant::now() >= deadline {
                    return false;
                }
                event = pending;
            }
        }
        tokio::time::sleep_until((Instant::now() + RETRY).min(deadline)).await;
    }
}

#[cfg(test)]
impl<T> OutboxState<T> {
    /// Wait until the session has an event the consumer has not taken.
    pub(crate) async fn until_waiting(&self) {
        while !self.has_waiting() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_queue() -> (Sender<u32>, Receiver<u32>) {
        let (out, consumer) = crossbeam_channel::bounded(2);
        out.try_send(0).unwrap();
        out.try_send(0).unwrap();
        (out, consumer)
    }

    async fn until_waiting(state: &OutboxState<u32>) {
        state.until_waiting().await;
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
        let state = outbox.state(&events);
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

        until_waiting(&state).await;
        assert!(!task.is_finished());
        stop.store(true, Ordering::SeqCst);
        stop_was_seen.await.expect("the task ran its stop sequence");
        // Its events wait for the consumer; none is lost.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!task.is_finished());
        let mut received = Vec::new();
        while received.len() < 4 {
            match consumer.try_recv() {
                Ok(event) => received.push(event),
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
        assert_eq!(received, [0, 0, 1, 2]);
        task.await.unwrap();
        assert_eq!(state.dropped(), 0);
    }

    /// Finding A: an ordinary stop with a consumer that is slow, not gone.
    /// The session stages its last result and its terminal event and ends;
    /// the consumer makes room half a second later and must get both.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_session_keeps_its_last_events_until_the_consumer_takes_them() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        let state = outbox.state(&events);
        let mut task = tokio::spawn(run_session(
            async move {
                events.send(7).unwrap();
                events.send(8).unwrap();
            },
            outbox,
            out,
            || Stopping::Graceful,
            "test",
        ));
        let deadline = Instant::now() + Duration::from_secs(3);

        until_waiting(&state).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(consumer.try_iter().collect::<Vec<_>>(), [0, 0]);

        let end = crate::shared_runtime::join_until(&mut task, deadline).await;
        assert_eq!(
            consumer.try_iter().collect::<Vec<_>>(),
            [7, 8],
            "the events staged before the stop ended reach a consumer that was only slow"
        );
        assert_eq!(state.outcome(end), TaskEnd::Finished);
        assert_eq!(state.dropped(), 0);
    }

    /// Finding A, the other half: if the consumer never makes room, the
    /// events are dropped at the close deadline, and the close says so.
    #[tokio::test(start_paused = true)]
    async fn events_still_waiting_at_the_close_deadline_are_counted() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        let state = outbox.state(&events);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let outbox = outbox.on_dropped({
            let seen = Arc::clone(&seen);
            move |event| seen.lock().unwrap().push(*event)
        });
        let mut task = tokio::spawn(run_session(
            async move {
                events.send(7).unwrap();
                events.send(8).unwrap();
            },
            outbox,
            out,
            || Stopping::Graceful,
            "test",
        ));
        let started = Instant::now();
        let deadline = started + Duration::from_secs(3);

        let end = crate::shared_runtime::join_until(&mut task, deadline).await;
        assert!(started.elapsed() <= Duration::from_secs(3));
        assert_eq!(end, TaskEnd::Cancelled, "the task had to be cancelled");
        assert_eq!(
            state.outcome(end),
            TaskEnd::Undelivered,
            "its own work was done; what failed is delivery"
        );
        assert_eq!(state.dropped(), 2);
        assert_eq!(*seen.lock().unwrap(), [7, 8]);
        assert_eq!(consumer.try_iter().collect::<Vec<_>>(), [0, 0]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_task_held_back_by_a_full_queue_can_be_cancelled() {
        let (out, _consumer) = full_queue();
        let (events, outbox) = outbox();
        let state = outbox.state(&events);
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
        until_waiting(&state).await;
        let end =
            crate::shared_runtime::join_until(&mut task, Instant::now() + Duration::from_secs(1))
                .await;
        assert_eq!(end, TaskEnd::Cancelled);
        // Its own work had not ended, so this is a cancelled session, not
        // only an undelivered event.
        assert_eq!(state.outcome(end), TaskEnd::Cancelled);
        assert_eq!(state.dropped(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_session_drops_what_the_consumer_has_no_room_for() {
        let (out, consumer) = full_queue();
        let (events, outbox) = outbox();
        let state = outbox.state(&events);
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
        assert_eq!(state.dropped(), 1);
        assert_eq!(state.outcome(TaskEnd::Finished), TaskEnd::Undelivered);
    }

    /// Finding H: once a session is cancelled nothing more is delivered,
    /// even to a consumer that makes room right after the cancellation.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_session_delivers_nothing_more_when_the_consumer_makes_room() {
        for body_ends in [false, true] {
            let (out, consumer) = full_queue();
            let (events, outbox) = outbox();
            let state = outbox.state(&events);
            let cancelled = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(run_session(
                async move {
                    events.send(1).unwrap();
                    if !body_ends {
                        std::future::pending::<()>().await;
                    }
                },
                outbox,
                out,
                {
                    let cancelled = Arc::clone(&cancelled);
                    move || {
                        if cancelled.load(Ordering::SeqCst) {
                            Stopping::Cancelled
                        } else {
                            Stopping::No
                        }
                    }
                },
                "test",
            ));
            until_waiting(&state).await;

            cancelled.store(true, Ordering::SeqCst);
            assert_eq!(consumer.try_recv(), Ok(0), "the consumer makes room");
            tokio::time::sleep(Duration::from_millis(50)).await;

            assert_eq!(
                consumer.try_iter().collect::<Vec<_>>(),
                [0],
                "the held event is not delivered after the cancellation (body ended: {body_ends})"
            );
            assert_eq!(state.dropped(), 1);
            task.abort();
        }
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
        let within = Duration::from_millis(250);
        assert!(!send_until(&out, 9, started + within).await);
        assert!(started.elapsed() <= within + RETRY);
        assert_eq!(consumer.try_recv(), Ok(0));
        // Past its deadline it still tries once.
        assert!(send_until(&out, 9, started).await);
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

    /// A direct sender that finds nothing waiting has not missed an event
    /// the pump was moving at that moment: every event sent before its check
    /// began is by then in the consumer's queue. A stress test, because the
    /// check and the pump race on two reads and two writes.
    #[test]
    fn a_direct_sender_never_misses_an_event_the_pump_is_moving() {
        const EVENTS: usize = 400_000;
        let (out, consumer) = crossbeam_channel::bounded(EVENTS);
        let (events, mut outbox) = outbox::<u32>();
        let state = outbox.state(&events);
        let sent = Arc::new(AtomicUsize::new(0));
        let pump = std::thread::spawn({
            let sent = Arc::clone(&sent);
            move || {
                for event in 0..EVENTS {
                    events.send(event as u32).unwrap();
                    sent.store(event + 1, Ordering::SeqCst);
                    assert!(!outbox.forward(&out));
                }
            }
        });

        loop {
            let sent_before = sent.load(Ordering::SeqCst);
            if !state.has_waiting() {
                let delivered = consumer.len();
                assert!(
                    delivered >= sent_before,
                    "nothing was reported waiting with {sent_before} events sent and only \
                     {delivered} delivered"
                );
            }
            if sent_before == EVENTS {
                break;
            }
        }
        pump.join().unwrap();
    }
}
