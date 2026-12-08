//! The one Tokio runtime the streaming sessions and the HTTP clients run on
//! (#717).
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
use tokio::time::Instant;

/// How long a close may take in all.
///
/// The same three seconds every client's `Drop` used to give its own
/// runtime in `Runtime::shutdown_timeout`. A close fixes one deadline this
/// far ahead when it starts ([`close_deadline`]); the session task's own stop
/// sequence, the delivery of what it has sent, the settling of a cancelled
/// task and any terminal event sent by the close itself all end by it.
pub(crate) const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// The end of a close's time that is kept back for a cancelled task to be
/// dropped.
///
/// A task that is cancelled is dropped the next time the runtime schedules
/// it, which takes microseconds unless the task is inside a blocking call.
/// Waiting this long for it means a close that returns has, in every
/// ordinary case, released the task's socket and its event sender.
pub(crate) const CANCEL_SETTLE: Duration = Duration::from_millis(100);

/// The application's shared runtime.
///
/// From a plain OS thread, `handle().block_on(..)` is fine. From code that
/// already runs on a runtime (an async command, a task) it panics: await
/// there instead.
pub(crate) fn handle() -> tokio::runtime::Handle {
    tauri::async_runtime::handle().inner().clone()
}

/// Wait on a plain OS thread for `future`, run on the shared runtime.
///
/// For a synchronous caller of an async HTTP request (#717 part 2): a
/// dedicated OS thread. The
/// future is polled on the calling thread, so what it records in a
/// thread-local (`llm::http_diag::wire_attempts`) is seen by that thread;
/// the tasks it spawns (a connection's driver) go to the shared runtime.
/// Panics if called from async code, as [`handle`] says: await there.
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    handle().block_on(future)
}

/// How a close ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEnd {
    /// The session task ended by itself before the deadline and everything
    /// it had sent was delivered.
    Finished,
    /// The session task finished its own work, but the deadline passed with
    /// events the consumer had not taken. They were dropped and counted.
    Undelivered,
    /// The task was cancelled, by this close at its deadline or by an
    /// earlier one, before its own work was done. The runtime has dropped
    /// it, so its socket and its event sender are released.
    Cancelled,
    /// The task panicked.
    Panicked,
    /// The task was cancelled but the runtime had not dropped it when the
    /// deadline came. Only a task inside a blocking call does this; what it
    /// holds is released whenever that call returns.
    Abandoned,
}

impl TaskEnd {
    /// A closed code for logs.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Finished => "session_task_finished",
            Self::Undelivered => "session_events_undelivered",
            Self::Cancelled => "session_task_cancelled",
            Self::Panicked => "session_task_panicked",
            Self::Abandoned => "session_task_abandoned",
        }
    }
}

/// The one deadline of a close that may take `bound` in all.
pub(crate) fn close_deadline(bound: Duration) -> Instant {
    Instant::now() + bound
}

/// Until when a task may end by itself under a close `deadline`: the last
/// [`CANCEL_SETTLE`] before it is for a cancelled task to be dropped.
pub(crate) fn graceful_until(deadline: Instant) -> Instant {
    deadline.checked_sub(CANCEL_SETTLE).unwrap_or(deadline)
}

/// What a finished task's join result says about how it ended. A task that
/// panicked, or that an earlier close had already cancelled, did not finish.
pub(crate) fn classify(joined: Result<(), tokio::task::JoinError>) -> TaskEnd {
    match joined {
        Ok(()) => TaskEnd::Finished,
        Err(error) if error.is_panic() => TaskEnd::Panicked,
        Err(_) => TaskEnd::Cancelled,
    }
}

/// Wait for `task` to end by itself until [`graceful_until`]`(deadline)`;
/// past that, cancel it and wait for the cancellation to land. Returns by
/// `deadline`.
///
/// The handle is borrowed so the caller keeps it while this waits. If this
/// future is dropped part-way the task is still owned and can be closed
/// again or aborted. Once this returns the handle must not be awaited again:
/// the task has ended or has been aborted.
pub(crate) async fn join_until(task: &mut JoinHandle<()>, deadline: Instant) -> TaskEnd {
    match tokio::time::timeout_at(graceful_until(deadline), &mut *task).await {
        Ok(joined) => classify(joined),
        Err(_) => cancel_and_settle(task, deadline).await,
    }
}

/// Cancel `task` and wait until `deadline` for the runtime to drop it. Says
/// how it ended; [`TaskEnd::Abandoned`] if it was not seen to end, which is
/// when its socket and its event sender are not known to be released.
pub(crate) async fn cancel_and_settle(task: &mut JoinHandle<()>, deadline: Instant) -> TaskEnd {
    task.abort();
    match tokio::time::timeout_at(deadline, task).await {
        Ok(joined) => classify(joined),
        Err(_) => TaskEnd::Abandoned,
    }
}

/// Close the session task in `slot` against `deadline` ([`join_until`]),
/// keeping the handle in the slot until the wait is over. `None` when there
/// was no task.
pub(crate) async fn close_task(
    slot: &mut Option<JoinHandle<()>>,
    deadline: Instant,
) -> Option<TaskEnd> {
    let end = join_until(slot.as_mut()?, deadline).await;
    release_closed_task(slot, end);
    Some(end)
}

pub(crate) fn release_closed_task(slot: &mut Option<JoinHandle<()>>, end: TaskEnd) {
    if let Some(handle) = slot.take()
        && end == TaskEnd::Abandoned
    {
        crate::worker_group::retiring_providers().retain_task(handle);
    }
}

/// Log how a close ended when it was not a clean end.
pub(crate) fn report(label: &'static str, end: TaskEnd) {
    if end != TaskEnd::Finished {
        log::warn!(
            "{label}: close did not end the session cleanly code={}",
            end.code()
        );
    }
}

/// Run `scenario` on a runtime with one worker (current-thread), and fail
/// instead of hanging if it does not finish within `limit`.
///
/// A task that makes a blocking call on a current-thread runtime stops the
/// whole runtime, a timeout inside the scenario included, so the limit is
/// kept by the calling thread. `paused` starts the runtime's clock paused.
#[cfg(test)]
pub(crate) fn run_on_one_worker<F>(
    limit: Duration,
    paused: bool,
    scenario: impl FnOnce() -> F + Send + 'static,
) where
    F: std::future::Future<Output = ()>,
{
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("one-worker-scenario".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(paused)
                .build()
                .expect("build the one-worker runtime");
            runtime.block_on(scenario());
            let _ = done.send(());
        })
        .expect("spawn the scenario thread");
    match finished.recv_timeout(limit) {
        Ok(()) => worker.join().expect("the scenario thread ends"),
        // The scenario panicked: report its panic, not a timeout.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
            "the runtime's only worker was blocked: the scenario did not finish in {limit:?}"
        ),
    }
}

/// A task that never ends by itself, and a receiver that fires when the
/// runtime drops it (so when it has been cancelled).
#[cfg(test)]
pub(crate) fn task_that_never_ends() -> (JoinHandle<()>, tokio::sync::oneshot::Receiver<()>) {
    /// Reports when the task that holds it is dropped.
    struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                let _ = dropped.send(());
            }
        }
    }
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _held = Dropped(Some(dropped_tx));
        std::future::pending::<()>().await;
    });
    (task, dropped_rx)
}

/// A WebSocket fixture server that serves one connection on its own
/// thread, with a blocking socket. Returns its `ws://` URL.
///
/// For a fixture that has to see the client's last frame after flooding it.
/// A client that stops with the server's frames still unread closes its
/// socket with data pending, which resets the connection, and on Windows a
/// reset discards whatever the server has not read yet. A read that is
/// already waiting in the OS gets the frame before the reset; a server task
/// that first has to be scheduled, on the one worker the client is using,
/// does not.
#[cfg(test)]
pub(crate) fn spawn_blocking_ws_server<T: Send + 'static>(
    serve: impl FnOnce(&mut BlockingWsServerSocket) -> T + Send + 'static,
) -> (String, std::thread::JoinHandle<T>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the fixture");
    let addr = listener.local_addr().expect("the fixture's address");
    let server = std::thread::Builder::new()
        .name("blocking-ws-fixture".into())
        .spawn(move || {
            let (stream, _) = listener.accept().expect("accept the client");
            let mut socket =
                tokio_tungstenite::tungstenite::accept(stream).expect("WebSocket handshake");
            serve(&mut socket)
        })
        .expect("spawn the fixture thread");
    (format!("ws://{addr}"), server)
}

/// The socket [`spawn_blocking_ws_server`] hands to its closure.
#[cfg(test)]
pub(crate) type BlockingWsServerSocket =
    tokio_tungstenite::tungstenite::WebSocket<std::net::TcpStream>;

/// Wait for a fixture thread without blocking the runtime, and fail if it
/// has not ended within `limit`. A panic in the thread is re-raised.
#[cfg(test)]
pub(crate) async fn join_thread_within<T>(
    thread: std::thread::JoinHandle<T>,
    limit: Duration,
) -> T {
    let deadline = std::time::Instant::now() + limit;
    while !thread.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the fixture thread did not end within {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    match thread.join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_three_seconds() -> Instant {
        close_deadline(Duration::from_secs(3))
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_ends_by_itself_is_joined() {
        let mut task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        assert_eq!(
            join_until(&mut task, in_three_seconds()).await,
            TaskEnd::Finished
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_never_ends_is_cancelled_by_the_deadline() {
        let (mut task, dropped) = task_that_never_ends();
        let started = Instant::now();
        assert_eq!(
            join_until(&mut task, in_three_seconds()).await,
            TaskEnd::Cancelled
        );
        assert!(started.elapsed() <= Duration::from_secs(3));
        dropped
            .await
            .expect("the cancelled task's state is dropped");
    }

    /// Finding D: a panic is not a normal end.
    #[tokio::test(start_paused = true)]
    async fn a_task_that_panics_is_reported_as_panicked() {
        let mut slot = Some(tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            panic!("session task panic (expected by this test)");
        }));
        assert_eq!(
            close_task(&mut slot, in_three_seconds()).await,
            Some(TaskEnd::Panicked)
        );
        assert!(slot.is_none());
    }

    /// Finding D: an earlier close cancelled the task at its deadline and
    /// was itself dropped before it could clear the slot. The next close
    /// finds a cancelled task, which is not a normal end either.
    #[tokio::test(start_paused = true)]
    async fn a_task_cancelled_by_an_earlier_close_is_reported_as_cancelled() {
        let (task, dropped) = task_that_never_ends();
        let mut slot = Some(task);
        // The task is running when the earlier close gets to it.
        tokio::task::yield_now().await;
        // What `join_until` does at the deadline, without the settle wait
        // the dropped close never finished.
        slot.as_ref().unwrap().abort();
        dropped.await.expect("the earlier close's abort landed");

        assert_eq!(
            close_task(&mut slot, in_three_seconds()).await,
            Some(TaskEnd::Cancelled)
        );
    }

    /// A close whose future is dropped part-way must leave the task owned,
    /// so a second close still ends it.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_is_cancelled_part_way_keeps_the_task() {
        let (task, mut dropped) = task_that_never_ends();
        let mut slot = Some(task);

        let first = tokio::time::timeout(
            Duration::from_millis(10),
            close_task(&mut slot, in_three_seconds()),
        )
        .await;
        assert!(first.is_err(), "the first close is cancelled part-way");
        assert!(slot.is_some(), "the task is still owned");
        assert!(dropped.try_recv().is_err(), "and still running");

        assert_eq!(
            close_task(&mut slot, in_three_seconds()).await,
            Some(TaskEnd::Cancelled)
        );
        assert!(slot.is_none());
        dropped.await.expect("the second close ended the task");
    }

    /// A task inside a blocking call cannot be cancelled. The close still
    /// returns on time, and says the task was not seen to end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_that_cannot_be_cancelled_is_reported_as_abandoned() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let mut slot = Some(tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _ = released.recv();
        }));
        entered.await.unwrap();

        let end = close_task(&mut slot, close_deadline(Duration::from_millis(300))).await;
        assert_eq!(end, Some(TaskEnd::Abandoned));
        release.send(()).unwrap();
    }
}
