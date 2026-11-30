//! User-data path resolution.
//!
//! Secrets intentionally stay in their own root (`storage_roots`); this module
//! owns the layout of the non-secret session artifact root used by transcripts,
//! graphs, token usage, crash reports, and the sessions index. The default remains the
//! legacy `~/.audiograph` location so existing installs stay readable while
//! callers stop hand-assembling that path.

use std::fs;
use std::path::{Path, PathBuf};

pub use crate::storage_roots::DATA_DIR_ENV;

fn ensure_dir(path: PathBuf) -> Result<PathBuf, String> {
    fs::create_dir_all(&path).map_err(|e| format!("create {}: {}", path.display(), e))?;
    Ok(path)
}

/// Resolve the configured data root without creating it.
///
/// Read-only persistence paths must use this resolver so a missing session
/// remains observationally missing instead of materializing `~/.audiograph`.
pub(crate) fn resolve_data_root() -> Result<PathBuf, String> {
    Ok(crate::storage_roots::data_root()?)
}

pub fn data_root() -> Result<PathBuf, String> {
    ensure_dir(resolve_data_root()?)
}

pub fn legacy_data_root() -> Option<PathBuf> {
    crate::storage_roots::home_data_root().ok()
}

pub fn recovery_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(root) = data_root() {
        roots.push(root);
    }
    // With an override, usable or not, the home root is not ours to scan.
    if !matches!(crate::storage_roots::data_override(), Ok(None)) {
        return roots;
    }
    if let Some(legacy) = legacy_data_root()
        && !roots.iter().any(|root| same_path(root, &legacy))
    {
        roots.push(legacy);
    }
    roots
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || (a.exists() && b.exists() && a.canonicalize().ok() == b.canonicalize().ok())
}

pub fn sessions_index_path() -> Result<PathBuf, String> {
    Ok(data_root()?.join("sessions.json"))
}

/// Resolve the rebuildable session index without creating the data root.
pub(crate) fn resolve_sessions_index_path() -> Result<PathBuf, String> {
    Ok(resolve_data_root()?.join("sessions.json"))
}

pub fn transcripts_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("transcripts"))
}

pub fn projections_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("projections"))
}

pub fn graphs_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("graphs"))
}

pub fn notes_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("notes"))
}

pub fn usage_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("usage"))
}

pub fn crashes_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("crashes"))
}

/// Directory holding per-session data-movement ledger event logs
/// (seed audio-graph-70a3).
pub fn ledgers_dir() -> Result<PathBuf, String> {
    ensure_dir(data_root()?.join("ledgers"))
}

/// Defense-in-depth guard for the session-id path builders below.
///
/// Every resolver that interpolates `session_id` into a file name calls this
/// first, so an id containing `..`, `/`, `\`, or other separators returns
/// `Err` before any path is assembled — even for callers that skip the command
/// layer's own `validate_session_id` (seed audio-graph-62e6). Delegates to the
/// single canonical validator in `sessions` (rejects empty / >128 chars /
/// anything outside `[A-Za-z0-9_-]`) so the rules stay in one place — no
/// circular dependency, since both are modules of the same crate.
fn guard_session_id(session_id: &str) -> Result<(), String> {
    crate::sessions::validate_session_id(session_id)
}

pub fn transcript_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(transcripts_dir()?.join(format!("{session_id}.jsonl")))
}

pub fn transcript_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(transcripts_dir()?.join(format!("{session_id}.events.jsonl")))
}

/// Resolve the transcript revision stream path without creating its root or
/// parent directory.
pub(crate) fn resolve_transcript_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("transcripts")
        .join(format!("{session_id}.events.jsonl")))
}

pub fn projection_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(projections_dir()?.join(format!("{session_id}.events.jsonl")))
}

/// Resolve the projection patch stream path without creating its root or
/// parent directory.
pub(crate) fn resolve_projection_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("projections")
        .join(format!("{session_id}.events.jsonl")))
}

pub fn diarization_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(transcripts_dir()?.join(format!("{session_id}.speaker.jsonl")))
}

/// Resolve the speaker revision stream path without creating its root or
/// parent directory.
pub(crate) fn resolve_diarization_events_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("transcripts")
        .join(format!("{session_id}.speaker.jsonl")))
}

/// Path to a session's data-movement ledger event log (seed audio-graph-70a3).
pub fn data_movement_ledger_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(ledgers_dir()?.join(format!("{session_id}.movements.jsonl")))
}

/// Resolve the data-movement stream path without creating its root or parent
/// directory.
pub(crate) fn resolve_data_movement_ledger_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("ledgers")
        .join(format!("{session_id}.movements.jsonl")))
}

pub fn graph_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(graphs_dir()?.join(format!("{session_id}.json")))
}

pub fn materialized_graph_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(graphs_dir()?.join(format!("{session_id}.materialized.json")))
}

/// Resolve the materialized graph artifact path without creating its root or
/// parent directory (mirrors `resolve_transcript_events_path` etc. below) —
/// used by the byte-ceiling stat check (seed audio-graph-4fa5 deliverable b),
/// which must never create `graphs/` as a side effect of merely checking
/// whether an artifact is too large to read.
pub(crate) fn resolve_materialized_graph_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("graphs")
        .join(format!("{session_id}.materialized.json")))
}

pub fn notes_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(notes_dir()?.join(format!("{session_id}.json")))
}

/// Resolve the materialized notes artifact path without creating its root or
/// parent directory. See [`resolve_materialized_graph_path`] for why this
/// exists alongside the dir-creating `notes_path`.
pub(crate) fn resolve_notes_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("notes")
        .join(format!("{session_id}.json")))
}

/// Resolve the current live-assist-cards snapshot path
/// (`live_assist/<id>.current.json`) without creating its root or parent
/// directory. Mirrors [`resolve_notes_path`] / [`resolve_materialized_graph_path`]
/// — this artifact has no other resolve-only accessor in this module because
/// its dir-creating counterpart (`live_assist_current_path`) lives on
/// `FileMemoryRepository` in `persistence/mod.rs`, not here.
pub(crate) fn resolve_live_assist_current_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(resolve_data_root()?
        .join("live_assist")
        .join(format!("{session_id}.current.json")))
}

/// Path to the scheduler queue state snapshot for a session.
/// Written after every `observe_ledger` mutation; rehydrated on `load_session`.
pub fn scheduler_queue_path(session_id: &str) -> Result<PathBuf, String> {
    guard_session_id(session_id)?;
    Ok(projections_dir()?.join(format!("{session_id}.scheduler_queue.json")))
}

/// Run a libtest case alone with its own data root. A mutex around environment
/// writers cannot isolate readers or background workers from other tests.
#[cfg(test)]
pub(crate) fn in_private_test_process(check: impl FnOnce()) {
    const CHILD: &str = "AUDIOGRAPH_PRIVATE_TEST_CASE";
    let thread = std::thread::current();
    let name = thread.name().expect("named libtest case");
    if std::env::var(CHILD).as_deref() == Ok(name) {
        check();
        return;
    }
    let dir = std::env::temp_dir().join(format!("audio-graph-test-{}", uuid::Uuid::new_v4()));
    let root = dir.join("store");
    fs::create_dir_all(&root).expect("create isolated data root");
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", name, "--format", "pretty"])
        .env(CHILD, name)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .env(DATA_DIR_ENV, &root)
        .env(
            crate::storage_roots::test_root::PROCESS_ROOT_ENV,
            dir.join("process"),
        )
        .output()
        .expect("run isolated test");
    // The child and its background threads have exited before we remove the fixture.
    let cleanup = fs::remove_dir_all(dir);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "isolated {name} did not pass: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    cleanup.expect("remove isolated data root");
}

#[cfg(test)]
pub(crate) fn check_home_guard<G>(set: impl FnOnce(&Path) -> G) {
    in_private_test_process(|| {
        let root = resolve_data_root().unwrap().join("guard");
        let _guard = set(&root);
        assert_eq!(resolve_data_root().unwrap(), root);
        assert!(
            legacy_data_root()
                .unwrap()
                .starts_with(crate::storage_roots::test_root::process_root())
        );
        assert_eq!(recovery_roots(), [root]);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn normal_libtest_exit_removes_only_its_fallback() {
        const CHILD: &str = "AUDIOGRAPH_TEST_FALLBACK_EXIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let root = data_root().unwrap();
            let process_root = crate::storage_roots::test_root::process_root();
            assert_eq!(process_root.parent(), Some(std::env::temp_dir().as_path()));
            for root in [root, crate::credentials::config_dir().unwrap()] {
                assert!(root.starts_with(process_root));
                fs::write(root.join("willow"), b"leaf").unwrap();
            }
            return;
        }
        in_private_test_process(|| {
            let fixture = resolve_data_root().unwrap();
            fs::write(fixture.join("keep"), b"leaf").unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .env_remove(DATA_DIR_ENV)
                .env_remove(crate::storage_roots::test_root::PROCESS_ROOT_ENV)
                .env("TMPDIR", &fixture)
                .env("TEMP", &fixture)
                .env("TMP", &fixture)
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed; 0 failed")
            );
            assert_eq!(fs::read_dir(&fixture).unwrap().count(), 1);
            assert_eq!(fs::read(fixture.join("keep")).unwrap(), b"leaf");
        });
    }

    #[test]
    #[allow(unsafe_code)]
    fn unguarded_writes_and_legacy_reads_share_a_private_process_root() {
        in_private_test_process(|| {
            // This child runs this one test and has a disposable home.
            let fixture = resolve_data_root().unwrap();
            unsafe { std::env::remove_var(DATA_DIR_ENV) };
            let root = resolve_data_root().unwrap();
            assert!(root.starts_with(crate::storage_roots::test_root::process_root()));
            assert_ne!(root, fixture);
            assert_eq!(legacy_data_root().as_deref(), Some(root.as_path()));
            assert_eq!(
                std::thread::spawn(resolve_data_root)
                    .join()
                    .unwrap()
                    .unwrap(),
                root
            );
            assert_eq!(sessions_index_path().unwrap(), root.join("sessions.json"));
            assert_eq!(recovery_roots(), [root]);
        });
    }

    /// Neither the home root nor the working directory stands in for an unusable
    /// override, on any path that reads, writes or recovers sessions.
    #[test]
    #[allow(unsafe_code)]
    fn an_empty_or_relative_override_is_an_error_everywhere() {
        in_private_test_process(|| {
            unsafe { std::env::remove_var(DATA_DIR_ENV) };
            let home = resolve_data_root().unwrap();
            let relative = format!("audio-graph-relative-{}", uuid::Uuid::new_v4());
            for (value, code) in [
                ("", "storage_root/data_dir_empty"),
                (relative.as_str(), "storage_root/data_dir_relative"),
            ] {
                // SAFETY: this child runs this one test.
                unsafe { std::env::set_var(DATA_DIR_ENV, value) };
                for result in [
                    resolve_data_root(),
                    data_root(),
                    sessions_index_path(),
                    resolve_sessions_index_path(),
                    transcripts_dir(),
                    crashes_dir(),
                    transcript_path("session-1"),
                    resolve_notes_path("session-1"),
                ] {
                    assert_eq!(result.unwrap_err(), code);
                }
                assert!(recovery_roots().is_empty());
                assert!(crate::sessions::register_session("session-1").is_err());
                let state = crate::state::AppState::new();
                assert!(state.transcript_event_writer.lock().unwrap().is_none());
                assert!(!home.exists());
                assert!(!Path::new(&relative).exists());
            }
        });
    }

    fn unique_tempdir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "audio-graph-user-data-{label}-{}-{n}",
            std::process::id()
        ))
    }

    struct EnvGuard {
        prev_data_dir: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        #[allow(unsafe_code)]
        fn set_data_dir(path: &Path) -> Self {
            let prev_data_dir = std::env::var_os(DATA_DIR_ENV);
            unsafe {
                std::env::set_var(DATA_DIR_ENV, path);
            }
            Self { prev_data_dir }
        }
    }

    impl Drop for EnvGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            unsafe {
                match &self.prev_data_dir {
                    Some(value) => std::env::set_var(DATA_DIR_ENV, value),
                    None => std::env::remove_var(DATA_DIR_ENV),
                }
            }
        }
    }

    #[test]
    fn env_override_controls_non_secret_data_root() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("override");
        let _guard = EnvGuard::set_data_dir(&dir);

        assert_eq!(data_root().unwrap(), dir);
        assert!(transcripts_dir().unwrap().ends_with("transcripts"));
        assert!(projections_dir().unwrap().ends_with("projections"));
        assert!(graphs_dir().unwrap().ends_with("graphs"));
        assert!(notes_dir().unwrap().ends_with("notes"));
        assert!(usage_dir().unwrap().ends_with("usage"));
        assert!(
            transcript_events_path("session-1")
                .unwrap()
                .ends_with("session-1.events.jsonl")
        );
        assert!(
            projection_events_path("session-1")
                .unwrap()
                .ends_with("session-1.events.jsonl")
        );
        assert!(
            materialized_graph_path("session-1")
                .unwrap()
                .ends_with("session-1.materialized.json")
        );
        assert!(notes_path("session-1").unwrap().ends_with("session-1.json"));
        assert!(ledgers_dir().unwrap().ends_with("ledgers"));
        assert!(
            data_movement_ledger_path("session-1")
                .unwrap()
                .ends_with("session-1.movements.jsonl")
        );
        assert_eq!(recovery_roots(), vec![dir.clone()]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Defense-in-depth (seed audio-graph-62e6): the session-id path builders
    /// must reject a traversal / separator id with `Err` *before* they assemble
    /// any path, so an unsanitized id can never escape the intended directory.
    /// No env guard needed — the validator runs first and short-circuits before
    /// `data_root()` touches the filesystem.
    #[test]
    fn path_resolvers_reject_traversal_session_ids() {
        let malicious = [
            "../evil",
            "../../etc/passwd",
            "foo/../bar",
            "foo/bar",
            "foo\\bar",
            "..",
            "",
        ];
        for id in malicious {
            assert!(
                data_movement_ledger_path(id).is_err(),
                "data_movement_ledger_path must reject {id:?}"
            );
            assert!(
                transcript_path(id).is_err(),
                "transcript_path must reject {id:?}"
            );
            assert!(
                transcript_events_path(id).is_err(),
                "transcript_events_path must reject {id:?}"
            );
            assert!(
                projection_events_path(id).is_err(),
                "projection_events_path must reject {id:?}"
            );
            assert!(
                diarization_events_path(id).is_err(),
                "diarization_events_path must reject {id:?}"
            );
            assert!(graph_path(id).is_err(), "graph_path must reject {id:?}");
        }
    }

    /// A well-formed id still resolves to the expected file name (the guard
    /// must not disturb the happy path).
    #[test]
    fn path_resolvers_accept_valid_session_ids() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("valid-id");
        let _guard = EnvGuard::set_data_dir(&dir);

        let id = "session_ABC-123";
        assert!(
            transcript_path(id)
                .unwrap()
                .ends_with("session_ABC-123.jsonl")
        );
        assert!(
            data_movement_ledger_path(id)
                .unwrap()
                .ends_with("session_ABC-123.movements.jsonl")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_reader_resolvers_do_not_create_the_data_root() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("resolve-only");
        let _ = fs::remove_dir_all(&dir);
        let _guard = EnvGuard::set_data_dir(&dir);

        assert_eq!(resolve_data_root().unwrap(), dir);
        assert!(
            resolve_transcript_events_path("session-1")
                .unwrap()
                .ends_with("session-1.events.jsonl")
        );
        assert!(
            resolve_projection_events_path("session-1")
                .unwrap()
                .ends_with("session-1.events.jsonl")
        );
        assert!(
            resolve_diarization_events_path("session-1")
                .unwrap()
                .ends_with("session-1.speaker.jsonl")
        );
        assert!(
            resolve_data_movement_ledger_path("session-1")
                .unwrap()
                .ends_with("session-1.movements.jsonl")
        );
        assert!(
            resolve_materialized_graph_path("session-1")
                .unwrap()
                .ends_with("session-1.materialized.json")
        );
        assert!(
            resolve_notes_path("session-1")
                .unwrap()
                .ends_with("session-1.json")
        );
        assert!(
            resolve_live_assist_current_path("session-1")
                .unwrap()
                .ends_with("session-1.current.json")
        );
        assert!(!dir.exists(), "resolve-only paths must not create the root");
    }
}
