// #644: the saved-graph read while the live writers publish, and the closed
// code of each way it can fail. Included into the `commands` test module for
// its fixtures.

/// Every writer here is one the live session runs: the transcript event
/// writer, the speaker log append that diarization dispatch calls, and the
/// projection actor, whose savers rewrite the materialized graph.
#[test]
fn graph_read_returns_a_snapshot_or_busy_while_the_live_writers_publish() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let _lock = crate::sessions::TEST_HOME_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = unique_tempdir("graph-read-under-writers");
    let _guard = HomeGuard::set(&dir);
    let state = AppState::new();
    let session = state.current_session_id();
    let repository = FileMemoryRepository::user_data();

    let publish_transcript = |index: u64| {
        let mut event = projection_status_test_event(&format!("span-{index}"));
        event.start_time = index as f64;
        event.end_time = index as f64 + 0.5;
        event.received_at_ms += index;
        let basis = {
            let mut ledger = state
                .transcript_ledger
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            ledger.apply_event(event.clone()).expect("ledger event");
            ledger.current_basis()
        };
        append_transcript_event(&state, &event);
        basis
    };
    let publish_speaker = |index: u64| {
        let mut revision = projection_status_test_speaker_revision(&format!("speaker-{index}"));
        revision.start_time = index as f64;
        revision.end_time = index as f64 + 0.5;
        revision.received_at_ms += index;
        repository
            .append_diarization_span_revision(&session, &revision)
            .expect("a reader must not make the speaker append fail");
    };
    let publish_graph = |sequence: u64, basis: &crate::projections::ProjectionBasis| {
        let applied = state
            .apply_runtime_projection_patch(
                &session,
                basis,
                report_graph_patch(sequence, basis.clone()),
            )
            .expect("apply graph patch");
        assert!(
            applied.materialized_snapshot_saved,
            "a reader must not make the snapshot save fail"
        );
    };

    // Enough speaker history that one append holds its file lock long enough
    // to overlap a read, as it does late in a long session.
    for index in 0..100 {
        publish_speaker(index);
    }
    let basis = publish_transcript(0);
    publish_graph(1, &basis);

    let stop = AtomicBool::new(false);
    let start = Barrier::new(3);
    // Keep the fixture under the real artifact-size ceiling even if a reader
    // is descheduled while the writers run.
    const MAX_WRITES_PER_STREAM: u64 = 96;
    let speaker_writes = AtomicUsize::new(0);
    let graph_writes = AtomicUsize::new(0);
    let failures = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for index in 100..100 + MAX_WRITES_PER_STREAM {
                publish_speaker(index);
                speaker_writes.fetch_add(1, Ordering::SeqCst);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                // Live finals arrive in bursts with gaps between them.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        scope.spawn(|| {
            start.wait();
            for sequence in 2..2 + MAX_WRITES_PER_STREAM {
                let basis = publish_transcript(sequence);
                publish_graph(sequence, &basis);
                graph_writes.fetch_add(1, Ordering::SeqCst);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        });

        let mut failures = Vec::new();
        start.wait();
        for _ in 0..30 {
            match load_session_graph_artifact_impl(session.clone()) {
                Ok(Some(_)) | Err(AppError::SessionArtifactBusy { .. }) => {}
                Ok(None) => failures.push("published graph read as absent".into()),
                Err(error) => failures.push(error.to_string()),
            }
        }
        stop.store(true, Ordering::SeqCst);
        failures
    });

    assert!(speaker_writes.load(Ordering::SeqCst) > 0);
    assert!(graph_writes.load(Ordering::SeqCst) > 0);
    assert!(
        failures.is_empty(),
        "of 30 reads ({} speaker appends, {} graph publications) some failed: {failures:#?}",
        speaker_writes.load(Ordering::SeqCst),
        graph_writes.load(Ordering::SeqCst),
    );
    assert!(
        load_session_graph_artifact_impl(session.clone())
            .unwrap()
            .is_some()
    );

    drain_test_writers(&state);
    let _ = std::fs::remove_dir_all(&dir);
}

const GRAPH_READ_SESSION: &str = "graph-read";

/// A stored session with every file the Graph lens reads.
fn with_graph_read_session(label: &str, check: impl FnOnce()) {
    let _lock = crate::sessions::TEST_HOME_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = unique_tempdir(label);
    let _guard = HomeGuard::set(&dir);
    let basis = seed_replayable_projection_session(GRAPH_READ_SESSION, "reed");
    let repository = FileMemoryRepository::user_data();
    repository
        .append_diarization_span_revision(
            GRAPH_READ_SESSION,
            &projection_status_test_speaker_revision("alder"),
        )
        .expect("speaker revision");
    repository
        .save_materialized_graph(
            GRAPH_READ_SESSION,
            &stale_materialized_graph(GRAPH_READ_SESSION, basis),
        )
        .expect("materialized graph");
    check();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hold the lock a writer holds on `path`, until the returned file is dropped.
fn hold_exclusively(path: &std::path::Path) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open the writer's lock target");
    file.try_lock().expect("hold the writer's lock");
    file
}

/// One failed graph read leaves its closed wire shape and exactly one log
/// line, at `level`, with nothing from the files or their location.
fn assert_graph_read_fails(session: &str, level: &str, line: &str, wire: serde_json::Value) {
    use crate::test_log_capture::{ThreadLogCapture, render};

    let logs = ThreadLogCapture::start();
    let error = load_session_graph_artifact_impl(session.to_owned())
        .expect_err("the graph read must refuse");
    let logs = render(&logs.finish());
    assert_eq!(serde_json::to_value(&error).expect("error wire"), wire);

    let lines: Vec<&str> = logs
        .lines()
        .filter(|entry| entry.contains("load_session_graph_artifact"))
        .collect();
    assert_eq!(lines.len(), 1, "{logs}");
    assert!(lines[0].starts_with(level), "{logs}");
    assert!(lines[0].ends_with(line), "{logs}");

    let root = crate::user_data::resolve_data_root().expect("data root");
    let root = root.to_string_lossy();
    for canary in [root.as_ref(), ".jsonl", ".json", "fern", "reed", "os error"] {
        assert!(!logs.contains(canary), "{canary} escaped into: {logs}");
        assert!(!error.to_string().contains(canary), "{canary} in {error}");
    }
}

fn busy_wire(artifact_class: &str) -> serde_json::Value {
    serde_json::json!({
        "code": "session_artifact_busy",
        "message": {"artifact_class": artifact_class},
    })
}

fn unreadable_wire(artifact_class: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "code": "session_artifact_unreadable",
        "message": {"artifact_class": artifact_class, "reason": reason},
    })
}

/// Reproduce one possible cause of the unclassified read in the long session.
#[cfg(windows)]
#[test]
fn graph_read_waits_out_a_speaker_append_that_holds_the_log() {
    with_graph_read_session("graph-read-speaker-lock", || {
        let path = crate::user_data::resolve_diarization_events_path(GRAPH_READ_SESSION).unwrap();
        let held = hold_exclusively(&path);
        assert!(
            std::fs::read(&path).is_err(),
            "the held lock must refuse a plain read for this test to mean anything"
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(held);
        });
        let graph = load_session_graph_artifact_impl(GRAPH_READ_SESSION.to_owned())
            .expect("the read waits for the append to end");
        assert_eq!(graph.expect("graph").nodes[0].id, "node-report");
        release.join().unwrap();
    });
}

#[cfg(windows)]
#[test]
fn graph_read_reports_a_speaker_log_held_past_its_wait_as_busy() {
    with_graph_read_session("graph-read-speaker-busy", || {
        let path = crate::user_data::resolve_diarization_events_path(GRAPH_READ_SESSION).unwrap();
        let _held = hold_exclusively(&path);
        let started = std::time::Instant::now();
        assert_graph_read_fails(
            GRAPH_READ_SESSION,
            "WARN",
            "session_id=graph-read error_code=session_artifact_busy artifact_class=diarization_events",
            busy_wire("diarization_events"),
        );
        assert!(started.elapsed() >= std::time::Duration::from_secs(3));
    });
}

#[test]
fn graph_read_reports_a_held_stream_coordination_lock_as_busy() {
    with_graph_read_session("graph-read-coordination-busy", || {
        use crate::persistence::canonical_durability::transcript_coordination_path;
        for (artifact_class, source) in [
            (
                "transcript_events",
                crate::user_data::resolve_transcript_events_path(GRAPH_READ_SESSION).unwrap(),
            ),
            (
                "projection_events",
                crate::user_data::resolve_projection_events_path(GRAPH_READ_SESSION).unwrap(),
            ),
        ] {
            let held = hold_exclusively(&transcript_coordination_path(&source));
            assert_graph_read_fails(
                GRAPH_READ_SESSION,
                "WARN",
                &format!(
                    "session_id=graph-read error_code=session_artifact_busy artifact_class={artifact_class}"
                ),
                busy_wire(artifact_class),
            );
            drop(held);
        }
        load_session_graph_artifact_impl(GRAPH_READ_SESSION.to_owned())
            .expect("the same session reads once the writer is done");
    });
}

#[test]
fn graph_read_reports_each_unparseable_file_by_class() {
    with_graph_read_session("graph-read-invalid", || {
        let id = GRAPH_READ_SESSION;
        for (artifact_class, path) in [
            (
                "materialized_graph",
                crate::user_data::resolve_materialized_graph_path(id).unwrap(),
            ),
            (
                "projection_events",
                crate::user_data::resolve_projection_events_path(id).unwrap(),
            ),
            (
                "transcript_events",
                crate::user_data::resolve_transcript_events_path(id).unwrap(),
            ),
            (
                "diarization_events",
                crate::user_data::resolve_diarization_events_path(id).unwrap(),
            ),
        ] {
            let good = std::fs::read(&path).expect("seeded file");
            std::fs::write(&path, b"fern\n").unwrap();
            assert_graph_read_fails(
                id,
                "ERROR",
                &format!(
                    "session_id=graph-read error_code=session_artifact_unreadable artifact_class={artifact_class} reason=invalid_content"
                ),
                unreadable_wire(artifact_class, "invalid_content"),
            );
            std::fs::write(&path, good).unwrap();
        }
    });
}

#[cfg(windows)]
#[test]
fn graph_read_reports_a_refused_transcript_coordination_open_as_io() {
    use std::os::windows::fs::OpenOptionsExt;

    with_graph_read_session("graph-read-coordination-open-io", || {
        let source = crate::user_data::resolve_transcript_events_path(GRAPH_READ_SESSION).unwrap();
        let path = crate::persistence::canonical_durability::transcript_coordination_path(&source);
        // Deny new opens without holding a byte-range lock. This exercises the
        // coordination open error, separately from the retryable lock wait.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap();
        assert_graph_read_fails(
            GRAPH_READ_SESSION,
            "ERROR",
            "session_id=graph-read error_code=session_artifact_unreadable artifact_class=transcript_events reason=io",
            unreadable_wire("transcript_events", "io"),
        );
        drop(held);
        load_session_graph_artifact_impl(GRAPH_READ_SESSION.to_owned())
            .expect("the same session reads after opens are allowed again");
    });
}

#[test]
fn graph_read_reports_a_file_the_system_refuses_as_io() {
    with_graph_read_session("graph-read-io", || {
        let path = crate::user_data::resolve_materialized_graph_path(GRAPH_READ_SESSION).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_graph_read_fails(
            GRAPH_READ_SESSION,
            "ERROR",
            "session_id=graph-read error_code=session_artifact_unreadable artifact_class=materialized_graph reason=io",
            unreadable_wire("materialized_graph", "io"),
        );
    });
}

#[test]
fn graph_read_types_an_unlistable_inventory_and_a_refused_path() {
    with_graph_read_session("graph-read-inventory", || {
        let root = crate::user_data::resolve_data_root().unwrap();
        // A directory the inventory lists is a file instead.
        let projections = root.join("projections");
        std::fs::remove_dir_all(&projections).unwrap();
        std::fs::write(&projections, b"fern").unwrap();
        assert_graph_read_fails(
            GRAPH_READ_SESSION,
            "ERROR",
            "session_id=graph-read error_code=session_artifact_unreadable artifact_class=session_inventory reason=io",
            unreadable_wire("session_inventory", "io"),
        );
        // A legacy artifact directory that is not one is refused as a path.
        let graphs = root.join("graphs");
        std::fs::remove_dir_all(&graphs).unwrap();
        std::fs::write(&graphs, b"fern").unwrap();
        assert_graph_read_fails(
            GRAPH_READ_SESSION,
            "WARN",
            "session_id=graph-read error_code=session_invalid",
            serde_json::json!({
                "code": "session_invalid",
                "message": {"reason": "Invalid historical session artifact path"},
            }),
        );
    });
}

#[test]
fn graph_read_types_a_missing_session_and_does_not_log_a_refused_id() {
    with_graph_read_session("graph-read-missing", || {
        assert_graph_read_fails(
            "absent",
            "WARN",
            "session_id=absent error_code=session_invalid",
            serde_json::json!({
                "code": "session_invalid",
                "message": {"reason": "Session files not found: absent"},
            }),
        );
        assert_graph_read_fails(
            "../willow",
            "WARN",
            ": load_session_graph_artifact error_code=session_invalid",
            serde_json::json!({
                "code": "session_invalid",
                "message": {"reason": "Invalid session id"},
            }),
        );
    });
}

/// The Notes lens shares the projection-state helper, so it shares its codes.
#[test]
fn notes_read_types_its_failures_like_the_graph_read() {
    with_graph_read_session("notes-read-typed", || {
        use crate::test_log_capture::{ThreadLogCapture, render};
        let id = GRAPH_READ_SESSION;
        let fails_with = |expected: serde_json::Value| {
            let logs = ThreadLogCapture::start();
            let error = load_session_notes_artifacts_impl(id.to_owned())
                .expect_err("the notes read must refuse");
            assert_eq!(serde_json::to_value(&error).expect("error wire"), expected);
            render(&logs.finish())
        };

        let notes = crate::user_data::resolve_notes_path(id).unwrap();
        std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
        std::fs::write(&notes, b"fern").unwrap();
        let logs = fails_with(unreadable_wire("materialized_notes", "invalid_content"));
        assert!(logs.contains(
            "load_session_notes_artifacts session_id=graph-read error_code=session_artifact_unreadable artifact_class=materialized_notes reason=invalid_content"
        ));
        assert!(!logs.contains("fern"));
        std::fs::remove_file(&notes).unwrap();

        let speakers = crate::user_data::resolve_diarization_events_path(id).unwrap();
        std::fs::write(&speakers, b"fern\n").unwrap();
        let logs = fails_with(unreadable_wire("diarization_events", "invalid_content"));
        assert!(logs.contains("artifact_class=diarization_events"));
        assert!(!logs.contains("fern"));
    });
}
