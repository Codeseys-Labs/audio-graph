use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct ExitDeadline {
    armed: std::sync::OnceLock<(Instant, bool)>,
    close_requested: AtomicBool,
    budget: Duration,
}

impl ExitDeadline {
    pub(super) fn new(budget: Duration) -> Self {
        Self {
            armed: std::sync::OnceLock::new(),
            close_requested: AtomicBool::new(false),
            budget,
        }
    }
    pub(super) fn arm(&self) {
        self.armed.get_or_init(|| {
            let deadline = Instant::now() + self.budget;
            (deadline, arm_exit_deadline(deadline))
        });
    }

    pub(super) fn is_armed(&self) -> bool {
        self.armed.get().is_some_and(|(_, armed)| *armed)
    }

    pub(super) fn deadline(&self) -> Instant {
        self.armed
            .get()
            .map_or_else(|| Instant::now() + self.budget, |&(deadline, _)| deadline)
    }
}

pub(super) fn main_window_close(
    capturing: &AtomicBool,
    tray_available: impl FnOnce() -> bool,
    hide: impl FnOnce() -> bool,
    request_exit: impl FnOnce(),
    deadline: &ExitDeadline,
) {
    let capturing = capturing.load(Ordering::SeqCst);
    if capturing && tray_available() {
        if hide() {
            log::info!("close.hidden_capturing");
        } else {
            log::warn!("close.hide_failed");
        }
        return;
    }
    deadline.arm();
    if deadline.close_requested.swap(true, Ordering::SeqCst) {
        return;
    }
    if capturing {
        log::info!("close.capturing_no_tray");
    }
    log::info!("close.exit_requested");
    if !hide() {
        log::warn!("close.hide_failed");
    }
    request_exit();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Done,
    Timeout,
    Failed,
    Absent,
}

impl Outcome {
    pub(super) fn writer(result: Result<bool, Self>) -> Self {
        match result {
            Ok(true) => Self::Done,
            Ok(false) => Self::Failed,
            Err(error) => error,
        }
    }

    pub(super) fn analytics(flushed: bool) -> Self {
        if flushed { Self::Done } else { Self::Timeout }
    }
}

/// The deadline includes scheduling, lock acquisition and all synchronous I/O.
pub(super) struct PendingStep {
    name: &'static str,
    deadline: Instant,
    result: mpsc::Receiver<Outcome>,
    thread: Option<thread::JoinHandle<()>>,
}

pub(super) fn start_step(
    name: &'static str,
    deadline: Instant,
    work: impl FnOnce() -> Outcome + Send + 'static,
) -> PendingStep {
    let (send, result) = mpsc::channel();
    let thread = thread::Builder::new()
        .name(format!("shutdown-{name}"))
        .spawn(move || {
            let outcome = work();
            let _ = send.send(if Instant::now() <= deadline {
                outcome
            } else {
                Outcome::Timeout
            });
        })
        .ok();
    PendingStep {
        name,
        deadline,
        result,
        thread,
    }
}

impl PendingStep {
    pub(super) fn finish_tracked(mut self) -> Outcome {
        if let Some(thread) = self.thread.take() {
            crate::worker_group::shutdown_step_workers().retain_thread(thread);
        }
        self.finish()
    }

    pub(super) fn finish(self) -> Outcome {
        let name = self.name;
        let outcome = match self
            .result
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
        {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => Outcome::Timeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => Outcome::Failed,
        };
        match outcome {
            Outcome::Done => log::info!("shutdown.{name}.done"),
            Outcome::Timeout => log::warn!("shutdown.{name}.timeout"),
            Outcome::Failed => log::error!("shutdown.{name}.failed"),
            Outcome::Absent => log::warn!("shutdown.{name}.absent"),
        }
        outcome
    }
}

#[cfg(test)]
pub(super) fn run_step(
    name: &'static str,
    budget: Duration,
    work: impl FnOnce() -> Outcome + Send + 'static,
) -> Outcome {
    start_step(name, Instant::now() + budget, work).finish()
}

/// Covers the interval between the accepted window close and Tauri's final
/// process cleanup, including stalls outside our Exit callback. A healthy
/// process exits of its own accord while this detached thread is sleeping.
fn arm_exit_deadline(deadline: Instant) -> bool {
    if thread::Builder::new()
        .name("close-deadline".into())
        .spawn(move || {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            exit_immediately(1);
        })
        .is_err()
    {
        log::error!("shutdown.watchdog_unavailable");
        return false;
    }
    // Diagnostics get a short head start. Neither logging nor launching this
    // second thread can delay the independent terminal deadline above.
    let _ = thread::Builder::new()
        .name("close-deadline-log".into())
        .spawn(move || {
            let delay = deadline.saturating_duration_since(Instant::now());
            thread::sleep(delay.saturating_sub(Duration::from_millis(50)));
            log::error!("shutdown.exit.deadline");
        });
    true
}

// The event loop may already be inside ordinary process cleanup. Calling
// process::exit again can wait on that cleanup's locks or exit handlers.
#[allow(unsafe_code)]
pub(super) fn exit_immediately(code: i32) -> ! {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the pseudo-handle refers exclusively to this process.
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), code as u32);
        }
        std::process::abort()
    }
    #[cfg(unix)]
    // SAFETY: _exit terminates the calling process without running handlers.
    unsafe {
        libc::_exit(code)
    }
    #[cfg(not(any(windows, unix)))]
    std::process::abort()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn accepted_capturing_close_without_tray_hides_before_exit_and_requests_exit_once() {
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        let events = std::cell::RefCell::new(Vec::new());
        let deadline = ExitDeadline::new(Duration::from_secs(300));
        // Isolate the ordering test from the terminal OS action. A separate child
        // exercises arming an actual watchdog through the same accepted close.
        deadline
            .armed
            .set((Instant::now() + deadline.budget, false))
            .unwrap();
        for _ in 0..2 {
            main_window_close(
                &AtomicBool::new(true),
                || false,
                || {
                    events.borrow_mut().push("hide");
                    true
                },
                || events.borrow_mut().push("exit"),
                &deadline,
            );
        }
        assert_eq!(events.into_inner(), ["hide", "exit"]);
        let log = crate::test_log_capture::render(&capture.finish());
        assert!(log.contains("close.capturing_no_tray"));
    }

    #[test]
    fn stalled_step_times_out_and_the_next_step_runs() {
        let (release, stalled) = mpsc::channel();
        assert_eq!(
            run_step("test", Duration::from_millis(30), move || {
                let _ = stalled.recv();
                Outcome::Done
            }),
            Outcome::Timeout
        );
        assert_eq!(
            run_step("test", Duration::from_secs(1), || Outcome::Done),
            Outcome::Done
        );
        release.send(()).unwrap();
    }

    #[test]
    fn timed_out_tracked_step_remains_owned_until_its_panic_is_reaped() {
        crate::user_data::in_private_test_process(|| {
            let handles =
                std::sync::Arc::new(crate::ShutdownHandles::new(&crate::state::AppState::new()));
            let (release, held) = mpsc::channel();
            let mut results = crate::ShutdownResults::default();
            handles.tracked_step(
                "panicking_save",
                &mut results,
                Instant::now() + Duration::from_millis(50),
                move |_| {
                    held.recv().unwrap();
                    std::panic::resume_unwind(Box::new("save failed"));
                },
            );
            let workers = crate::worker_group::shutdown_step_workers();
            assert_eq!(results.pending.len(), 1);
            assert_eq!(workers.pending(), 1);
            drop(handles);
            release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            assert!(!results.wait_until(deadline));
            assert!(workers.drain_on_exit(deadline));
            assert_eq!(workers.pending(), 0);
        });
    }

    #[test]
    fn accepted_close_deadline_ends_a_stalled_process() {
        const CHILD: &str = "AUDIOGRAPH_TEST_STALLED_CLOSE";
        if std::env::var_os(CHILD).is_some() {
            signal_close();
            main_window_close(
                &AtomicBool::new(false),
                || panic!("idle tray lookup"),
                || true,
                thread::park,
                &ExitDeadline::new(Duration::from_millis(150)),
            );
            unreachable!();
        }
        check_child_exit(
            "shutdown::tests::accepted_close_deadline_ends_a_stalled_process",
            CHILD,
            "1",
            1,
            Duration::from_secs(5),
        );
    }

    pub(crate) fn signal_close() {
        let root = std::env::var_os(crate::user_data::DATA_DIR_ENV).unwrap();
        std::fs::write(std::path::Path::new(&root).join("close-requested"), []).unwrap();
    }

    pub(crate) fn check_child_exit(
        test: &str,
        key: &str,
        value: &str,
        expected: i32,
        bound: Duration,
    ) {
        let root =
            crate::storage_roots::test_root::process_root().join(uuid::Uuid::new_v4().to_string());
        let mut child = crate::storage_roots::test_root::child_command(&root)
            .args(["--exact", test])
            .env(key, value)
            .env(crate::user_data::DATA_DIR_ENV, &root)
            .spawn()
            .unwrap();
        let setup_deadline = Instant::now() + Duration::from_secs(60);
        let marker = root.join("close-requested");
        let mut close_deadline = None;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(expected), "{test}");
                break;
            }
            if close_deadline.is_none() && marker.exists() {
                close_deadline = Some(Instant::now() + bound);
            }
            if Instant::now() >= close_deadline.unwrap_or(setup_deadline) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!(
                    "child exceeded deadline, close requested: {}",
                    close_deadline.is_some()
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Exit and file assertions have already succeeded. A Windows scanner can
        // briefly retain a handle in this private fixture after the child exits.
        for _ in 0..2 {
            if std::fs::remove_dir_all(&root).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
