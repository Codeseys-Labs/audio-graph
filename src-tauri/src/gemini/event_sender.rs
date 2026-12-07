use audio_graph_provider_contract::CancellationToken;
use crossbeam_channel::{SendTimeoutError, Sender};
use std::time::Duration;

/// Bounded legacy IPC delivery without trapping a cancelled transport worker
/// in a blocking channel send. Backpressure still preserves event ordering.
pub(crate) struct RealtimeEventSender<T> {
    sender: Sender<T>,
    cancel: CancellationToken,
}

impl<T> RealtimeEventSender<T> {
    pub(crate) fn new(sender: Sender<T>, cancel: CancellationToken) -> Self {
        Self { sender, cancel }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) fn send(&self, mut event: T) -> bool {
        while !self.cancel.is_cancelled() {
            match self.sender.send_timeout(event, Duration::from_millis(20)) {
                Ok(()) => return true,
                Err(SendTimeoutError::Timeout(pending)) => event = pending,
                Err(SendTimeoutError::Disconnected(_)) => return false,
            }
        }
        false
    }

    pub(crate) fn is_full(&self) -> bool {
        self.sender.is_full()
    }

    pub(crate) fn try_send(&self, event: T) -> Result<(), crossbeam_channel::TrySendError<T>> {
        self.sender.try_send(event)
    }
}

/// Once finish begins, no consumer is required to keep polling events.
/// Free space only under backpressure so the worker can complete its Stop.
pub(crate) fn finish_worker<T>(
    rt: &tokio::runtime::Runtime,
    handle: tokio::task::JoinHandle<()>,
    rx: &crossbeam_channel::Receiver<T>,
    cancel: CancellationToken,
) -> Result<(), audio_graph_provider_contract::RuntimeDiagnostic> {
    use audio_graph_provider_contract::realtime;
    // The runtime's only worker may be blocked in a synchronous channel send.
    // Drive the bounded wait on the calling thread, not its timer driver.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            cancel.cancel();
            handle.abort();
            let _ = rt.block_on(handle);
            return Err(realtime::cancelled());
        }
        if rx.is_full() {
            for _ in 0..rx.len() / 2 + 1 {
                let _ = rx.try_recv();
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    rt.block_on(handle)
        .map_err(|_| realtime::operation_failed())
}
