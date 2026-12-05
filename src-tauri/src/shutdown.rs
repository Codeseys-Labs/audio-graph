use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn main_window_close(
    capturing: &AtomicBool,
    tray_available: impl FnOnce() -> bool,
    hide: impl FnOnce() -> bool,
    request_exit: impl FnOnce(),
    deadline: &std::sync::Once,
) {
    // An idle close never needs the tray manager's lock.
    if capturing.load(Ordering::SeqCst) && tray_available() {
        if hide() {
            log::info!("close.hidden_capturing");
        } else {
            log::warn!("close.hide_failed");
        }
    } else {
        deadline.call_once(|| {
            arm_exit_deadline(super::CLOSE_BUDGET);
            log::info!("close.exit_requested");
            request_exit();
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Done,
    Timeout,
    Failed,
    Absent,
}

impl Outcome {
    pub(super) fn from_flush(finished: bool) -> Self {
        if finished { Self::Done } else { Self::Timeout }
    }
}

/// Run the entire operation off the event loop, including lock acquisition.
pub(super) fn run_step(
    name: &'static str,
    budget: Duration,
    work: impl FnOnce() -> Outcome + Send + 'static,
) -> Outcome {
    let deadline = Instant::now() + budget;
    let (send, receive) = mpsc::channel();
    let worker = thread::Builder::new()
        .name(format!("shutdown-{name}"))
        .spawn(move || {
            let _ = send.send(work());
        });
    let outcome = match worker {
        Err(_) => Outcome::Failed,
        Ok(_) => match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => Outcome::Timeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => Outcome::Failed,
        },
    };
    match outcome {
        Outcome::Done => log::info!("shutdown.{name}.done"),
        Outcome::Timeout => log::warn!("shutdown.{name}.timeout"),
        Outcome::Failed => log::error!("shutdown.{name}.failed"),
        Outcome::Absent => log::warn!("shutdown.{name}.absent"),
    }
    outcome
}

/// Covers the interval between the accepted window close and Tauri's final
/// process cleanup, including stalls outside our Exit callback. A healthy
/// process exits of its own accord while this detached thread is sleeping.
pub(super) fn arm_exit_deadline(budget: Duration) {
    let deadline = Instant::now() + budget;
    if thread::Builder::new()
        .name("close-deadline".into())
        .spawn(move || {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            exit_immediately(1);
        })
        .is_err()
    {
        exit_immediately(1);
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
    fn accepted_close_deadline_ends_a_stalled_process() {
        const CHILD: &str = "AUDIOGRAPH_TEST_STALLED_CLOSE";
        if std::env::var_os(CHILD).is_some() {
            signal_close();
            arm_exit_deadline(Duration::from_millis(150));
            thread::park();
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
        std::fs::remove_dir_all(root).unwrap();
    }
}
