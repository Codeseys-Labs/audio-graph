//! Ownership of native workers and bounded follow-up tasks. Closing admission
//! and registering a worker share a lock. Waiters only reap finished handles,
//! so cancelling a wait or exhausting its budget never detaches a worker.
use futures_util::FutureExt;
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Semaphore};

// Poll only completed tasks during reaping.
trait JoinableTask: Send {
    fn finished(&self) -> bool;
    fn join(self: Box<Self>) -> bool;
}

impl<T: Send> JoinableTask for tokio::task::JoinHandle<T> {
    fn finished(&self) -> bool {
        self.is_finished()
    }

    fn join(self: Box<Self>) -> bool {
        !matches!(self.now_or_never(), Some(Err(error)) if error.is_panic())
    }
}

/// A caller can await the result or release the request while its worker is
/// still finishing. The application takes over the original worker's join,
/// while dropping the receiver releases its result (including native claims).
pub(crate) struct OwnedTask<T> {
    worker: Option<tokio::task::JoinHandle<()>>,
    result: tokio::sync::oneshot::Receiver<T>,
}

impl<T: Send + 'static> OwnedTask<T> {
    pub(crate) fn spawn(work: impl Future<Output = T> + Send + 'static) -> Self {
        let (send, result) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let _ = send.send(work.await);
        });
        Self {
            worker: Some(worker),
            result,
        }
    }

    pub(crate) fn spawn_blocking(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (send, result) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let _ = send.send(work());
        });
        Self {
            worker: Some(worker),
            result,
        }
    }
}

impl<T: Send + 'static> Future for OwnedTask<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let handle = self.worker.as_mut().expect("completed task polled twice");
        let joined = std::task::ready!(std::pin::Pin::new(handle).poll(cx));
        self.worker.take();
        // A successful join means the worker sent its value before returning.
        std::task::Poll::Ready(joined.map(|()| self.result.try_recv().expect("worker sent result")))
    }
}

impl<T> Drop for OwnedTask<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.worker.take() {
            process_workers().retain_task(handle);
        }
    }
}

enum Worker {
    // A native receiver can hand its last reference to canonical write
    // recovery. That callback is still a producer until it submits its tail.
    Publisher(std::sync::Weak<dyn Send + Sync>),
    Thread(
        std::thread::JoinHandle<()>,
        Option<Box<dyn FnOnce() + Send>>,
    ),
    Task(Box<dyn JoinableTask>),
    Timer(tokio::task::JoinHandle<()>),
    Writer(std::thread::JoinHandle<bool>),
}

impl Worker {
    fn finished(&self) -> bool {
        match self {
            Self::Publisher(owner) => owner.strong_count() == 0,
            Self::Thread(handle, _) => handle.is_finished(),
            Self::Task(handle) => handle.finished(),
            Self::Timer(handle) => handle.is_finished(),
            Self::Writer(handle) => handle.is_finished(),
        }
    }

    fn join(self) {
        let panicked = match self {
            Self::Publisher(_) => false,
            Self::Thread(handle, _) => handle.join().is_err(),
            Self::Writer(handle) => !matches!(handle.join(), Ok(true)),
            Self::Timer(handle) => {
                matches!(handle.now_or_never(), Some(Err(error)) if error.is_panic())
            }
            Self::Task(handle) => !handle.join(),
        };
        if panicked {
            log::warn!("worker_group.worker_failed");
        }
    }
}

#[derive(Default)]
struct Members {
    native_closed: bool,
    draining_session: bool,
    closed: bool,
    publishers: Vec<std::sync::Weak<dyn Send + Sync>>,
    handles: Vec<Worker>,
    // A native parent can retire its receiver immediately before it exits.
    // The app group adopts this registry under the lifecycle lock at exit.
    retired_threads: Option<RetiredThreads>,
}

impl Members {
    fn stop_producers(&mut self) {
        self.native_closed = true;
        self.handles
            .extend(self.publishers.drain(..).map(Worker::Publisher));
    }

    fn reap(&mut self) {
        let mut index = 0;
        while index < self.handles.len() {
            if self.handles[index].finished() {
                self.handles.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        // Inspect the registry AFTER reaping parents: a joined parent's last
        // transfer must be visible before this group can report zero.
        if let Some(retired) = &self.retired_threads {
            for handle in retired.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                let retired = Worker::Thread(handle, None);
                if retired.finished() {
                    retired.join();
                } else {
                    self.handles.push(retired);
                }
            }
        }
        if self.draining_session
            && !self
                .handles
                .iter()
                .any(|w| matches!(w, Worker::Thread(..) | Worker::Publisher(_)))
        {
            self.closed = true;
        }
    }
}

pub(crate) type ThreadSlot = Arc<Mutex<Option<std::thread::JoinHandle<()>>>>;
type RetiredThreads = Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>;

#[derive(Default)]
pub(crate) struct SessionWorkerGroup {
    members: Mutex<Members>,
    // The command layer also needs each named worker to stop one mode or
    // restart a finished pipeline. These are the very same ownership slots.
    native_slots: Mutex<Vec<ThreadSlot>>,
}

impl SessionWorkerGroup {
    pub(crate) fn adopt_retired_threads(&self, retired: &RetiredThreads) {
        self.members().retired_threads = Some(retired.clone());
    }

    /// Register at capture admission under the lifecycle lock. While capture
    /// is live the writer owns its normal rotation/recovery protocol. Stop
    /// also waits for this exact generation's remaining publishers.
    pub(crate) fn track_publisher(&self, owner: Arc<dyn Send + Sync>) {
        let mut members = self.members();
        if !members.closed {
            let publisher = Arc::downgrade(&owner);
            if members.native_closed {
                members.handles.push(Worker::Publisher(publisher));
            } else {
                members.publishers.retain(|p| p.strong_count() != 0);
                members.publishers.push(publisher);
            }
        }
    }
    fn members(&self) -> std::sync::MutexGuard<'_, Members> {
        self.members.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn thread_slot(&self) -> ThreadSlot {
        let slot = ThreadSlot::default();
        self.native_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(slot.clone());
        slot
    }

    /// The caller holds the lifecycle lock, so a live slot cannot be
    /// repopulated between this transfer and the exit join.
    pub(crate) fn take_native_slots(&self) {
        let slots =
            std::mem::take(&mut *self.native_slots.lock().unwrap_or_else(|p| p.into_inner()));
        for slot in slots {
            if let Some(handle) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
                self.retain_thread(handle);
            }
        }
    }

    pub(crate) fn spawn_thread(
        &self,
        name: &'static str,
        work: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        self.spawn_service(name, work, || {})
    }

    pub(crate) fn spawn_service(
        &self,
        name: &'static str,
        work: impl FnOnce() + Send + 'static,
        stop: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let mut members = self.members();
        if members.closed || members.native_closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "worker group closed",
            ));
        }
        members.reap();
        let handle = std::thread::Builder::new().name(name.into()).spawn(work)?;
        members
            .handles
            .push(Worker::Thread(handle, Some(Box::new(stop))));
        Ok(())
    }

    pub(crate) fn spawn_timer(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut members = self.members();
        members.reap();
        if !members.closed {
            members
                .handles
                .push(Worker::Timer(crate::shared_runtime::handle().spawn(work)));
        }
    }

    pub(crate) fn spawn_child(
        self: &Arc<Self>,
        name: &'static str,
        work: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<ChildThread> {
        let members = self.members();
        if members.closed || members.native_closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "worker group closed",
            ));
        }
        let thread = std::thread::Builder::new().name(name.into()).spawn(work)?;
        Ok(ChildThread {
            group: self.clone(),
            thread: Some(thread),
        })
    }

    pub(crate) fn spawn_task(&self, work: impl Future<Output = ()> + Send + 'static) -> bool {
        self.spawn_task_on(&crate::shared_runtime::handle(), work)
    }

    pub(crate) fn spawn_task_on(
        &self,
        runtime: &Handle,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut members = self.members();
        members.reap();
        if members.closed {
            return false;
        }
        members
            .handles
            .push(Worker::Task(Box::new(runtime.spawn(work))));
        true
    }

    pub(crate) fn submit(
        &self,
        runtime: &Handle,
        lane: &'static Lane,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut members = self.members();
        members.reap();
        if members.closed {
            return false;
        }
        // Bound both running jobs and the number of futures waiting for a slot.
        let Ok(admission) = lane.capacity.try_acquire() else {
            log::warn!("worker_group.saturated lane={}", lane.name);
            return false;
        };
        members
            .handles
            .push(Worker::Task(Box::new(runtime.spawn(async move {
                let _admission = admission;
                let _slot = lane.running.acquire().await.expect("permanent semaphore");
                work.await;
            }))));
        true
    }

    /// Called in speech-then-Gemini order under the rotation guard. A failed
    /// rotation must leave both still-current producers able to submit.
    pub(crate) fn seal_idle_pair(&self, other: &Self) -> bool {
        let mut first = self.members();
        let mut second = other.members();
        first.reap();
        second.reap();
        if !first.handles.is_empty() || !second.handles.is_empty() {
            return false;
        }
        first.closed = true;
        second.closed = true;
        true
    }

    pub(crate) fn is_closed(&self) -> bool {
        let members = self.members();
        members.native_closed || members.closed
    }

    pub(crate) fn stop_producers(&self) {
        self.members().stop_producers();
    }

    /// Existing receivers can submit the last coalesced utterance while they
    /// drain. Timeout ends the wait. The last receiver or canonical callback
    /// still owns admission, and its submitted jobs still fence restart.
    pub(crate) async fn drain_session(&self, timeout: Duration) -> bool {
        self.begin_session_drain();
        let deadline = tokio::time::Instant::now() + timeout;
        while self.pending() != 0 {
            if tokio::time::Instant::now() >= deadline {
                self.signal_services(false);
                return false;
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(5)),
            )
            .await;
        }
        true
    }

    fn begin_session_drain(&self) {
        let mut members = self.members();
        members.stop_producers();
        members.draining_session = true;
    }

    // Transfers of existing handles remain legal after admission closes.
    pub(crate) fn retain_task<T: Send + 'static>(&self, handle: tokio::task::JoinHandle<T>) {
        let mut members = self.members();
        members.reap();
        members.handles.push(Worker::Task(Box::new(handle)));
    }

    pub(crate) fn retain_thread(&self, handle: std::thread::JoinHandle<()>) {
        let mut members = self.members();
        members.reap();
        members.handles.push(Worker::Thread(handle, None));
    }

    pub(crate) fn retain_writer(&self, handle: std::thread::JoinHandle<bool>) {
        let mut members = self.members();
        members.reap();
        members.handles.push(Worker::Writer(handle));
    }

    pub(crate) fn close(&self) {
        self.signal_services(true);
    }

    fn signal_services(&self, close: bool) {
        let stops: Vec<_> = {
            let mut members = self.members();
            members.closed |= close;
            members
                .handles
                .iter_mut()
                .filter_map(|worker| match worker {
                    Worker::Thread(_, stop) => stop.take(),
                    Worker::Timer(timer) => {
                        timer.abort();
                        None
                    }
                    Worker::Writer(_) | Worker::Task(_) | Worker::Publisher(_) => None,
                })
                .collect()
        };
        for stop in stops {
            stop();
        }
    }

    pub(crate) fn pending(&self) -> usize {
        let mut members = self.members();
        members.reap();
        members.handles.len()
    }

    #[cfg(test)]
    pub(crate) async fn drain(&self, timeout: Duration) -> bool {
        self.close();
        let deadline = tokio::time::Instant::now() + timeout;
        while self.pending() != 0 {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(5)),
            )
            .await;
        }
        true
    }

    pub(crate) fn drain_on_exit(&self, deadline: Instant) -> bool {
        self.close();
        self.wait_on_exit(deadline)
    }

    pub(crate) fn drain_session_on_exit(&self, deadline: Instant) -> bool {
        self.begin_session_drain();
        let done = self.wait_on_exit(deadline);
        if !done {
            self.signal_services(false);
        }
        done
    }

    fn wait_on_exit(&self, deadline: Instant) -> bool {
        wait_until(deadline, || self.pending() == 0)
    }
}

pub(crate) fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    while !done() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    true
}

/// The speech processor normally joins its own child with a provider-specific
/// bound. Transfer ownership to its generation if that parent unwinds.
pub(crate) struct ChildThread {
    group: Arc<SessionWorkerGroup>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ChildThread {
    pub(crate) fn into_handle(mut self) -> std::thread::JoinHandle<()> {
        self.thread.take().expect("owned child")
    }
}

impl Drop for ChildThread {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.group.retain_thread(thread);
        }
    }
}

impl Drop for SessionWorkerGroup {
    fn drop(&mut self) {
        self.close();
        self.take_native_slots();
        let members = self.members.get_mut().unwrap_or_else(|p| p.into_inner());
        members.reap();
        if !members.handles.is_empty() {
            let mut owner = process_workers().members();
            owner.reap();
            owner.handles.append(&mut members.handles);
        }
    }
}

pub(crate) struct Lane {
    name: &'static str,
    running: Semaphore,
    capacity: Semaphore,
}

impl Lane {
    const fn new(name: &'static str, workers: usize, waiting: usize) -> Self {
        Self {
            name,
            running: Semaphore::const_new(workers),
            capacity: Semaphore::const_new(workers + waiting),
        }
    }
}

pub(crate) static EXTRACTION: Lane = Lane::new("extraction", 4, 32);
#[cfg(feature = "llm-llama")]
pub(crate) static AUTOLOAD: Lane = Lane::new("llm-autoload", 1, 0);
pub(crate) static AGENT: Lane = Lane::new("agent", 2, 32);

/// Producers keep the exact group they started with. A replacement generation
/// cannot reopen an old producer's admission.
#[derive(Default)]
pub(crate) struct WorkerGeneration(Mutex<Arc<SessionWorkerGroup>>);

impl WorkerGeneration {
    pub(crate) fn current(&self) -> Arc<SessionWorkerGroup> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn begin(&self) -> crate::error::Result<()> {
        let mut group = self.0.lock().unwrap_or_else(|p| p.into_inner());
        group.begin_session_drain();
        group.signal_services(false);
        // Reaping the last producer also closes follow-up admission under
        // the members lock, before another submit can race the replacement.
        if group.pending() != 0 {
            return Err(crate::error::AppError::SessionInvalid {
                reason: "Previous session workers are still stopping".into(),
            });
        }
        *group = Arc::default();
        Ok(())
    }

    pub(crate) fn stopping(&self) -> bool {
        let group = self.current();
        let mut members = group.members();
        members.reap();
        (members.native_closed || members.closed) && !members.handles.is_empty()
    }
}

/// Provider clients also have standalone constructors. A terminal task that
/// exceeded its close budget fences a new session until it actually exits.
pub(crate) fn retiring_providers() -> &'static SessionWorkerGroup {
    static GROUP: std::sync::LazyLock<SessionWorkerGroup> =
        std::sync::LazyLock::new(Default::default);
    &GROUP
}

/// Standalone desktop services can also be created through the legacy public
/// constructors. They register before spawn returns, even without an AppHandle.
pub(crate) fn process_workers() -> &'static SessionWorkerGroup {
    static GROUP: std::sync::LazyLock<SessionWorkerGroup> =
        std::sync::LazyLock::new(Default::default);
    &GROUP
}

/// Inference and canonical write recovery remain available while the final
/// transcript receipts and their follow-ups drain on exit.
pub(crate) fn finalization_workers() -> &'static SessionWorkerGroup {
    static GROUP: std::sync::LazyLock<SessionWorkerGroup> =
        std::sync::LazyLock::new(Default::default);
    &GROUP
}

/// Exit steps can wait for each other and drain application and process workers.
/// Keep their own join handles outside all of those drains, through framework teardown.
pub(crate) fn shutdown_step_workers() -> &'static SessionWorkerGroup {
    static GROUP: std::sync::LazyLock<SessionWorkerGroup> =
        std::sync::LazyLock::new(Default::default);
    &GROUP
}

/// The last shutdown step can transfer a still-flushing writer before it exits.
/// Join those handles in order, without waiting again for unrelated services.
pub(crate) fn join_shutdown_writes(deadline: Instant) -> bool {
    wait_until(deadline, || {
        if shutdown_step_workers().pending() != 0 {
            return false;
        }
        let mut process = process_workers().members();
        process.reap();
        !process
            .handles
            .iter()
            .any(|worker| matches!(worker, Worker::Writer(_)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn owned_task_delivers_value_or_original_join_error() {
        assert_eq!(OwnedTask::spawn(async { 17 }).await.unwrap(), 17);
        let panic = OwnedTask::spawn_blocking(|| panic!("load failed"))
            .await
            .unwrap_err();
        assert!(panic.is_panic());
        let task = OwnedTask::spawn(std::future::pending::<()>());
        task.worker.as_ref().unwrap().abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn draining_receiver_can_submit_its_final_batch_before_generation_seals() {
        static LANE: Lane = Lane::new("final", 1, 0);
        let group = Arc::new(SessionWorkerGroup::default());
        let worker = group.clone();
        let runtime = Handle::current();
        let (release, wait) = std::sync::mpsc::channel();
        let (published, result) = tokio::sync::oneshot::channel();
        group
            .spawn_thread("tail-fixture", move || {
                wait.recv().unwrap();
                assert!(worker.submit(&runtime, &LANE, async {
                    published.send(()).unwrap();
                }));
            })
            .unwrap();
        group.stop_producers();
        assert!(group.spawn_thread("late", || {}).is_err());
        release.send(()).unwrap();
        assert!(group.drain_session(Duration::from_secs(1)).await);
        result.await.unwrap();
        assert!(!group.submit(&Handle::current(), &LANE, async {}));
    }

    #[tokio::test]
    async fn restart_seals_old_admission_when_stop_returns_before_the_drain() {
        static LANE: Lane = Lane::new("restart-test", 1, 0);
        let generation = WorkerGeneration::default();
        let old = generation.current();
        let runtime = Handle::current();
        let (release, held) = tokio::sync::oneshot::channel();
        assert!(old.spawn_task_on(&runtime, async { held.await.unwrap() }));
        // Stop has signalled its producers, but its waiter never entered the drain.
        old.stop_producers();
        assert!(generation.begin().is_err());
        let accepted_late_work = old.submit(&runtime, &LANE, async {});
        release.send(()).unwrap();
        assert!(old.drain_session(Duration::from_secs(1)).await);
        assert!(!accepted_late_work);
        generation.begin().unwrap();
        let current = generation.current();
        assert!(current.submit(&runtime, &LANE, async {}));
        assert!(current.drain(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn saturation_cancelled_wait_and_panicked_worker_preserve_admission() {
        static LANE: Lane = Lane::new("test", 1, 1);
        let generation = WorkerGeneration::default();
        let first = generation.current();
        let (release, wait) = tokio::sync::oneshot::channel();
        let (started, entered) = tokio::sync::oneshot::channel();
        let runtime = Handle::current();
        assert!(first.submit(&runtime, &LANE, async {
            started.send(()).unwrap();
            wait.await.unwrap();
        }));
        entered.await.unwrap();
        assert!(first.submit(&runtime, &LANE, async { panic!("fixture") }));
        assert!(!first.submit(&runtime, &LANE, async {}));
        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                first.drain(Duration::from_secs(1))
            )
            .await
            .is_err()
        );
        assert!(generation.stopping());
        assert!(generation.begin().is_err());
        assert!(!first.submit(&runtime, &LANE, async {}));
        release.send(()).unwrap();
        assert!(first.drain(Duration::from_secs(1)).await);
        generation.begin().unwrap();
        assert!(!first.submit(&runtime, &LANE, async {}));
        let next = generation.current();
        assert!(next.submit(&runtime, &LANE, async {}));
        assert!(next.drain(Duration::from_secs(1)).await);
    }
}
