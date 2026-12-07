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
}
