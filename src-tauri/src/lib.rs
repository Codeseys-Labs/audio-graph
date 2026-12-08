//! AudioGraph — Real-time audio capture → transcription → knowledge graph
//!
//! This is the Tauri backend for the AudioGraph application.
//! Module structure:
//!   state       — AppState definition (Arc<Mutex<...>>)
//!   commands    — Tauri IPC command handlers
//!   events      — Event name constants and payload types
//!   audio       — Audio capture manager + processing pipeline
//!   asr         — Automatic speech recognition (whisper-rs)
//!   diarization — Speaker diarization (pyannote-rs)
//!   graph       — Temporal knowledge graph (petgraph)
//!   models      — Model management and downloading
//!   persistence — File-based persistence (transcripts + knowledge graph)
//!   sessions    — Session metadata index (~/.audiograph/sessions.json)

// Rust 2024 edition (B21): keep the drop-order / if-let-scope compatibility lints
// VISIBLE so any *new* tail-expression temporary with a significant Drop
// (MutexGuard / RwLockGuard / last Sender / pinned future) is surfaced for review.
// `warn` not `deny`: the 24 existing flagged sites were audited and proven benign
// (their guards protect independent state; the 2024 earlier-release is harmless —
// the full test suite passes under 2024 on Windows + Linux, macOS via CI), so we
// don't force churn-rewrites; we just don't want a *silent* new hazard.
#![warn(tail_expr_drop_order, if_let_rescope)]

pub mod aec_vad;
pub mod analytics;
pub mod asr;
pub mod audio;
pub mod aws_util;
pub mod card_telemetry;
pub mod claim_evidence;
pub mod commands;
pub mod config;
mod config_yaml;
pub mod converse;
pub mod crash_handler;
pub mod credentials;
pub mod decision;
pub mod diarization;
pub mod embeddings;
pub mod error;
pub mod events;
pub mod fs_util;
pub mod gemini;
pub mod graph;
mod graph_speakers;
pub(crate) mod http_client;
pub mod identity;
mod layout_marker;
pub mod llm;
pub mod logging;
pub mod models;
pub mod note_speakers;
pub mod ontology;
pub mod openai_realtime;
pub mod persistence;
pub mod playback;
pub mod projection_basis_hash_v2;
pub mod projection_data_movement;
pub mod projection_eval;
pub mod projection_llm;
pub mod projection_scheduler;
pub mod projections;
pub mod promotion;
pub mod provider_registry;
pub mod reconnect;
pub(crate) mod session_events;
pub mod sessions;
pub mod settings;
pub(crate) mod shared_runtime;
pub mod speak_aloud;
pub mod speech;
pub mod speech_span_revision;
pub mod state;
pub mod status;
pub mod storage_roots;
pub mod timeline;
#[cfg(desktop)]
pub mod tray;
pub mod tts;
pub mod user_data;
pub mod ws_request;

#[cfg(test)]
mod aec_vad_fixtures;
#[cfg(test)]
mod audio_signal_fixtures;
#[cfg(test)]
mod graph_speaker_origin_contract_tests;
#[cfg(test)]
mod note_speaker_reader_contract_tests;
#[cfg(test)]
mod note_speaker_resolver_timing;
#[cfg(test)]
mod note_speaker_writer_contract_tests;
#[cfg(test)]
mod source_separation_fixtures;
#[cfg(test)]
pub(crate) mod test_log_capture;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use state::AppState;
use tauri::Manager;

mod shutdown;
mod worker_group;
use crossbeam_channel::{Receiver, RecvTimeoutError, bounded};
use shutdown::Outcome;

const STEP_BUDGET: Duration = Duration::from_secs(1);
const CLOSE_BUDGET: Duration = Duration::from_secs(20);
const WRITER_JOIN: Duration = Duration::from_secs(3);
const WAIT_MARGIN: Duration = Duration::from_millis(100);
// Per-step caps share the watchdog armed at the accepted close, including
// pre-exit analytics and time spent reaching Tauri's Exit event.
const FRAMEWORK_RESERVE: Duration = Duration::from_secs(1);
const LATE_SAVE_RESERVE: Duration = Duration::from_secs(1);
const AUTOSAVE_JOIN_BUDGET: Duration = Duration::from_millis(1500);
const GRAPH_SAVE_BUDGET: Duration = Duration::from_millis(2500);
const LATE_SAVE_FALLBACK: Duration = Duration::from_secs(1);
const DISPLAY_STEP_BUDGET: Duration = Duration::from_millis(500);

/// Exit can finish teardown after Tauri has stopped dispatching commands.
struct ShutdownHandles {
    state: AppState,
    exit_deadline: Arc<shutdown::ExitDeadline>,
}

impl std::ops::Deref for ShutdownHandles {
    type Target = AppState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

#[derive(Default)]
struct ShutdownResults {
    failed: bool,
    pending: Vec<(&'static str, Receiver<Outcome>)>,
}

impl ShutdownResults {
    fn wait_until(self, deadline: Instant) -> bool {
        let mut ok = !self.failed;
        for (name, completion) in self.pending {
            log::warn!("shutdown.{name}.late");
            match completion.recv_deadline(deadline) {
                Ok(Outcome::Done) => log::info!("shutdown.{name}.late_done"),
                Err(RecvTimeoutError::Timeout) | Ok(Outcome::Timeout) => {
                    log::warn!("shutdown.{name}.abandoned");
                    ok = false;
                }
                _ => {
                    log::error!("shutdown.{name}.late_failed");
                    ok = false;
                }
            }
        }
        ok
    }
}

impl ShutdownHandles {
    fn new(state: &AppState) -> Self {
        Self {
            state: state.clone(),
            exit_deadline: Arc::new(shutdown::ExitDeadline::new(CLOSE_BUDGET)),
        }
    }

    fn tracked_step(
        self: &Arc<Self>,
        name: &'static str,
        results: &mut ShutdownResults,
        deadline: Instant,
        work: impl FnOnce(&Self) -> Outcome + Send + 'static,
    ) {
        let handles = self.clone();
        let (saved, completion) = bounded(1);
        let outcome = shutdown::start_step(name, deadline, move || {
            let outcome = work(&handles);
            let _ = saved.send(outcome);
            outcome
        })
        .finish_tracked();
        if outcome == Outcome::Timeout {
            results.pending.push((name, completion));
        } else if outcome != Outcome::Done {
            results.failed = true;
        }
    }
}

fn stop_captures_and_close_movement(h: &ShutdownHandles) -> Outcome {
    // Capture ends here, so, as on every other end, the projection coverage
    // check is cancelled first: verification installs and dispatches nothing
    // from now on.
    let cancelled_settlement = {
        let mut schedulers = h
            .projection_schedulers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let active = schedulers.has_active_stop_settlement();
        schedulers.cancel_coverage_check();
        schedulers.cancel_stop_settlement();
        active
    };
    if cancelled_settlement {
        h.status.publish(|status| {
            let stages = status.stages_mut();
            stages.entity_extraction = crate::events::StageStatus::Idle;
            stages.graph = crate::events::StageStatus::Idle;
        });
    }
    let capture_was_published = h
        .status
        .read(|status| status.capture_state().phase == crate::events::CapturePhase::Running);
    let mut manager = h.capture_manager.lock().unwrap_or_else(|p| p.into_inner());
    let uncertain_start = manager.take_uncertain_capture_start();
    let mut outcome = Outcome::Done;
    manager.stop_all_after_signal(|had_sources| {
        // Every source has been signalled. Record closure before a slow join
        // can use up the capture step's deadline.
        outcome = close_capture_movement(h, uncertain_start, capture_was_published || had_sources);
    });
    crate::commands::publish_capture_state(&h.status, &manager, |_| false);
    outcome
}

fn close_capture_movement(
    h: &ShutdownHandles,
    uncertain_start: Option<String>,
    was_active: bool,
) -> Outcome {
    let privacy_mode = match h.app_settings.read() {
        Ok(settings) => settings.privacy_mode,
        Err(poisoned) => poisoned.into_inner().privacy_mode,
    };
    // A start whose CaptureStarted append reported failure published
    // nothing, but its row may have landed: close it if it did.
    let mut outcome = Outcome::Done;
    if let Some(session_id) = uncertain_start
        && crate::commands::close_unmatched_capture_start(&session_id, privacy_mode).is_err()
    {
        outcome = Outcome::Failed;
        log::error!("shutdown.capture_ledger_uncertain");
    }
    if !was_active {
        return outcome;
    }

    let session_id = match h.session_id.read() {
        Ok(session_id) => session_id.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if crate::commands::append_capture_lifecycle_movement_for(
        &session_id,
        privacy_mode,
        crate::persistence::DataMovementEventType::CaptureStopped,
    )
    .is_err()
    {
        outcome = Outcome::Failed;
        log::error!("shutdown.capture_ledger_failed");
    }
    outcome
}

fn save_shutdown_graph(h: &ShutdownHandles, session_id: &str) -> Outcome {
    if crate::persistence::save_final_session_graph(
        session_id,
        &h.knowledge_graph,
        &h.transcript_buffer,
    ) {
        Outcome::Done
    } else {
        Outcome::Failed
    }
}

fn graceful_shutdown(handles: &Arc<ShutdownHandles>) {
    log::info!("shutdown.begin");
    let process_deadline = handles.exit_deadline.deadline();
    let late_deadline = process_deadline - FRAMEWORK_RESERVE;
    let first_pass = late_deadline - LATE_SAVE_RESERVE;
    let cutoff = |budget| first_pass.min(Instant::now() + budget);
    handles.app_workers.stop_producers();
    let services = shutdown::start_step("process_services", first_pass, || {
        worker_group::process_workers().close();
        Outcome::Done
    });
    // The budget includes acquiring every slot and lock inside the step.
    // Timed-out workers keep ownership of their resources until process exit.
    let step = |name, budget, work: fn(&ShutdownHandles, Instant) -> Outcome| {
        let handles = handles.clone();
        let deadline = cutoff(budget);
        shutdown::start_step(name, deadline, move || work(&handles, deadline)).finish()
    };
    let mut saves = ShutdownResults::default();
    handles.autosave_stop.store(true, Ordering::SeqCst);
    let analytics = shutdown::start_step(
        "analytics",
        cutoff(Duration::from_secs(2) + WAIT_MARGIN),
        || Outcome::analytics(crate::analytics::flush_on_exit()),
    );
    step("capture", STEP_BUDGET, |h, _| {
        stop_captures_and_close_movement(h)
    });
    step("status", DISPLAY_STEP_BUDGET, |h, _| {
        h.status.publish(|status| {
            status.end_transcription();
            *status.realtime_mut() = crate::events::RealtimeModes::default();
        });
        Outcome::Done
    });
    let (claimed, native_claim) = bounded(1);
    let state = handles.state.clone();
    let deadline = cutoff(STEP_BUDGET + WAIT_MARGIN);
    shutdown::start_step("session_workers", deadline, move || {
        let result =
            commands::join_workers_on_exit(&state, deadline.min(Instant::now() + STEP_BUDGET));
        let _ = claimed.send(());
        result
    })
    .finish();
    step(
        "transcript_producers",
        STEP_BUDGET + WAIT_MARGIN,
        |h, deadline| {
            if h.transcript_producers.wait_for_drain(
                None,
                STEP_BUDGET.min(deadline.saturating_duration_since(Instant::now())),
            ) {
                Outcome::Done
            } else {
                Outcome::Timeout
            }
        },
    );
    // The canonical writer retries its last uncertain commit on shutdown.
    // Its callback can still append the display row and submit extraction.
    let (canonical_done, canonical_completion) = bounded(1);
    let (callbacks_done, finalization_barrier) = bounded(1);
    handles.tracked_step(
        "transcript_event_writer",
        &mut saves,
        cutoff(WRITER_JOIN + WAIT_MARGIN),
        move |h| {
            let outcome = match take_writer(&h.transcript_event_writer) {
                Some(writer) => Outcome::writer(writer.shutdown_result(Some(
                    late_deadline.saturating_duration_since(Instant::now()),
                ))),
                None => Outcome::Absent,
            };
            let _ = canonical_done.send(outcome);
            if outcome != Outcome::Timeout {
                let _ = callbacks_done.send(());
            }
            outcome
        },
    );
    handles.tracked_step(
        "transcript_writer",
        &mut saves,
        cutoff(WRITER_JOIN + WAIT_MARGIN),
        move |h| {
            // Flush the prefix and each recovered row independently of other publishers.
            let flush = h
                .transcript_writer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .and_then(|writer| writer.begin_exit_flush());
            let prefix_ok = flush.is_none_or(|reply| {
                reply.recv_timeout(process_deadline.saturating_duration_since(Instant::now()))
                    == Ok(true)
            });
            // A joined writer can have delivered a successful receipt that a
            // receiver still owns. Its display guard follows the callback
            // through the append, independently of idle capture producers.
            let canonical_done = matches!(
                canonical_completion.recv_deadline(late_deadline),
                Ok(Outcome::Done)
            );
            let producers_done = if canonical_done {
                h.transcript_producers
                    .wait_for_final_publications(process_deadline)
            } else {
                h.transcript_producers.wait_for_drain(
                    None,
                    process_deadline.saturating_duration_since(Instant::now()),
                )
            };
            let result = match take_writer(&h.transcript_writer) {
                Some(writer) => Outcome::writer(writer.shutdown_result(Some(
                    late_deadline.saturating_duration_since(Instant::now()),
                ))),
                None => Outcome::Absent,
            };
            if !prefix_ok {
                Outcome::Failed
            } else if !producers_done {
                Outcome::Timeout
            } else {
                result
            }
        },
    );
    let mut services_result = ShutdownResults::default();
    let (drained, session_drain) = bounded(1);
    handles.tracked_step(
        "app_workers",
        &mut services_result,
        cutoff(STEP_BUDGET + WAIT_MARGIN),
        move |h| {
            // A racing Start may have held the lifecycle lock past the initial
            // visit. Wait for the actual claim before treating empty groups as idle.
            let claimed = native_claim.recv_deadline(late_deadline).is_ok();
            let speech = h
                .speech_workers
                .current()
                .drain_session_on_exit(late_deadline);
            let gemini = h
                .gemini_workers
                .current()
                .drain_session_on_exit(late_deadline);
            let producers = h.transcript_producers.wait_for_drain(
                None,
                late_deadline.saturating_duration_since(Instant::now()),
            );
            let native = claimed && h.app_workers.drain_on_exit(late_deadline);
            let callbacks = finalization_barrier.recv_deadline(late_deadline).is_ok();
            let settled = native && speech && gemini && producers && callbacks;
            if settled {
                let _ = drained.send(());
            }
            // Canonical recovery and inference must still accept work from the last
            // publisher until its extraction and proposal tasks have finished.
            let services =
                settled && worker_group::finalization_workers().drain_on_exit(late_deadline);
            let retired = worker_group::retiring_providers().drain_on_exit(late_deadline);
            let process = worker_group::process_workers().drain_on_exit(late_deadline);
            if services && retired && process {
                Outcome::Done
            } else {
                Outcome::Timeout
            }
        },
    );
    step(
        "autosave_join",
        AUTOSAVE_JOIN_BUDGET,
        |h, _| match take_writer(&h.graph_autosave_thread) {
            Some(handle) => match handle.join() {
                Ok(()) => Outcome::Done,
                Err(_) => Outcome::Failed,
            },
            None => Outcome::Done,
        },
    );
    // Both graph writers serialize on the graph mutex. A late or panicked
    // periodic worker must never suppress the final snapshot.
    let refresh_snapshot = session_drain.is_empty() || !saves.pending.is_empty();
    let (saved_session, final_session) = bounded(1);
    handles.tracked_step(
        "graph_save",
        &mut saves,
        cutoff(GRAPH_SAVE_BUDGET),
        move |h| {
            // Reopen even an idle Stop before taking the graph mutex. Its prior
            // capture end is restored only with a successful finalization permit.
            let session_id = h.current_session_id();
            let prior_stop = crate::sessions::reopen_session(&session_id);
            let saved = save_shutdown_graph(h, &session_id);
            let Ok(prior_stop) = prior_stop else {
                return Outcome::Failed;
            };
            let _ = saved_session.send((session_id, prior_stop));
            saved
        },
    );
    handles.tracked_step(
        "projection_event_writer",
        &mut saves,
        cutoff(WRITER_JOIN + WAIT_MARGIN),
        move |h| {
            let settled = session_drain.recv_deadline(late_deadline).is_ok();
            let result = match take_writer(&h.projection_event_writer) {
                Some(writer) => Outcome::writer(writer.shutdown_result(Some(
                    late_deadline.saturating_duration_since(Instant::now()),
                ))),
                None => Outcome::Absent,
            };
            if !settled { Outcome::Timeout } else { result }
        },
    );

    // Finalization may itself need the late I/O budget. Its permit covers
    // every writer, the initial graph save and the session drain.
    let mut finalizer = ShutdownResults::default();
    let (permit, ready) = bounded(1);
    let deferred = !saves.pending.is_empty();
    if !deferred {
        let _ = permit.send(!saves.failed);
    }
    handles.tracked_step("finalize", &mut finalizer, cutoff(STEP_BUDGET), move |h| {
        match ready.recv_deadline(late_deadline) {
            Ok(true) => (),
            Ok(false) | Err(RecvTimeoutError::Disconnected) => return Outcome::Failed,
            Err(RecvTimeoutError::Timeout) => return Outcome::Timeout,
        }
        let Ok((session_id, prior_stop)) = final_session.try_recv() else {
            return Outcome::Failed;
        };
        if refresh_snapshot && save_shutdown_graph(h, &session_id) != Outcome::Done {
            return Outcome::Failed;
        }
        if Instant::now() >= late_deadline {
            return Outcome::Timeout;
        }
        if crate::sessions::finalize_session_after_save(&session_id, prior_stop).is_ok() {
            Outcome::Done
        } else {
            Outcome::Failed
        }
    });
    step("card_summary", DISPLAY_STEP_BUDGET, |h, _| {
        let current_sid = h
            .session_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if log_session_card_summary_best_effort(&current_sid, false) {
            Outcome::Done
        } else {
            Outcome::Failed
        }
    });
    services.finish();
    analytics.finish();
    let late_deadline = if handles.exit_deadline.is_armed() {
        late_deadline
    } else {
        late_deadline.min(Instant::now() + LATE_SAVE_FALLBACK)
    };
    let saved = saves.wait_until(late_deadline);
    if deferred && Instant::now() < late_deadline {
        let _ = permit.send(saved);
    }
    finalizer.wait_until(late_deadline);
    services_result.wait_until(late_deadline);
    let missing = handles
        .display_transcript_write_misses
        .load(Ordering::SeqCst);
    if missing > 0 {
        log::warn!("shutdown.transcript_rows_unwritten count={missing}");
    }
    log::info!("shutdown.exit");
}

/// Log the [`card_telemetry`] per-session card summary (deliverable c) for
/// `session_id` at its natural stop/finalize hooks: the `RunEvent::Exit`
/// handler above, and `commands::new_session_cmd`'s rotation path (audio-graph-81a5).
///
/// Best-effort and side-effect-free on the session/card lifecycle itself:
/// reads the session's persisted live-assist cards (never writes), folds each
/// card's `(kind, confidence)` into a [`card_telemetry::SessionCardCounts`],
/// and logs one summary line — but only when at least one card was recorded.
/// A session that never produced a card is the COMMON case (most sessions
/// have zero live-assist cards), and `load_live_assist_cards` already
/// returns `Ok(vec![])` for a missing file (its normal representation), not
/// an error — so skipping the summary line when `counts.total() == 0` avoids
/// an all-zero noise row on every idle session/rotation without changing
/// behavior for any session that actually created a card. A genuine
/// read/parse error (rare: a corrupt or truncated cards file) also degrades
/// to the same all-zero, skip-the-line outcome rather than erroring — this
/// runs on the shutdown/rotation path, where nothing should ever be allowed
/// to fail louder than a debug log, and that debug log intentionally carries
/// no interpolated data (not the session id, not the error) so it stays
/// outside the `card_telemetry` seam without needing to route through it.
pub(crate) fn log_session_card_summary_best_effort(session_id: &str, include_id: bool) -> bool {
    use crate::persistence::LocalMemoryRepository;
    let Ok(cards) =
        crate::persistence::FileMemoryRepository::user_data().load_live_assist_cards(session_id)
    else {
        log::debug!("card_telemetry.summary_read_failed");
        return false;
    };
    let mut counts = crate::card_telemetry::SessionCardCounts::default();
    for card in &cards {
        counts.record(&card.proposal.kind, card.proposal.confidence);
    }
    if counts.total() > 0 {
        crate::card_telemetry::log_session_summary(include_id.then_some(session_id), &counts);
    }
    true
}

/// Take the owned writer out of a `Arc<Mutex<Option<W>>>` slot, recovering from
/// a poisoned lock (we are shutting down; a poisoned writer mutex should not
/// prevent the flush attempt).
fn take_writer<W>(slot: &Arc<Mutex<Option<W>>>) -> Option<W> {
    match slot.lock() {
        Ok(mut g) => g.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

/// Register the global start/stop capture shortcut Cmd/Ctrl+Shift+R
/// (audio-graph-f67e).
///
/// The plugin fires the handler process-globally (even when the window is
/// unfocused), which is the whole point of a *global* shortcut vs. the
/// window-focus-only `useKeyboardShortcuts` (which owns plain Cmd/Ctrl+R — a
/// DIFFERENT accelerator, so the two never double-fire). On the `Pressed` edge
/// we emit [`events::GLOBAL_SHORTCUT_TOGGLE_CAPTURE`]; the frontend routes it
/// through the SAME store `startCapture`/`stopCapture` path the UI button uses,
/// so no-source-selected still surfaces the existing notification and there is
/// no parallel capture logic in Rust.
#[cfg(desktop)]
fn register_global_capture_shortcut(
    app: &tauri::AppHandle,
) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::Emitter;
    use tauri_plugin_global_shortcut::{
        Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
    };

    // Cmd+Shift+R on macOS, Ctrl+Shift+R elsewhere. `CommandOrControl` maps to
    // SUPER on macOS and CONTROL on Windows/Linux.
    #[cfg(target_os = "macos")]
    let toggle = Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::KeyR);
    #[cfg(not(target_os = "macos"))]
    let toggle = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);

    app.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(move |app, shortcut, event| {
                // Fire once on the press edge only (ignore the release edge so a
                // single keypress toggles capture exactly once).
                if shortcut == &toggle && event.state() == ShortcutState::Pressed {
                    log::info!("Global capture shortcut fired — toggling capture");
                    let _ = app.emit(events::GLOBAL_SHORTCUT_TOGGLE_CAPTURE, ());
                }
            })
            .build(),
    )?;

    app.global_shortcut().register(toggle)?;
    Ok(())
}

/// Initialize and run the Tauri application.
pub fn run() -> Result<(), storage_roots::StorageRootError> {
    // Check before even the crash hook and file logger can touch this install.
    let profile = storage_roots::profile_root()?;
    #[cfg(all(feature = "wdio-e2e", not(test)))]
    if profile.is_none() {
        return Err(storage_roots::StorageRootError::ProfileDirRequired);
    }
    #[cfg(windows)]
    if let Some(profile) = &profile
        && let Some(folder) = std::env::var_os("WEBVIEW2_USER_DATA_FOLDER")
        && std::path::Path::new(&folder) != profile.join("webview")
    {
        // WebView2 gives this environment variable precedence over the builder.
        return Err(storage_roots::StorageRootError::WebviewProfileConflict);
    }
    // Decided once for the process; the environment cannot change it later.
    if storage_roots::establish_read_install(profile.is_some())?
        && let Some(profile) = &profile
    {
        settings::check_read_install_settings(profile)?;
    }
    storage_roots::data_root()?;
    // Install the global panic hook before anything else so panics during
    // Tauri startup (builder, state init, plugin load) get captured too.
    crash_handler::install();

    // Install the global tee logger (stderr + optional file sink). Starts
    // with file logging on (Archive mode) so startup is always captured; the
    // setup hook below applies the user's persisted preference.
    crate::logging::init();

    let app_state = AppState::new();
    let initial_session_id = app_state.current_session_id();

    // Register this session in the sessions index (~/.audiograph/sessions.json).
    // Also marks any prior "active" sessions as "crashed" so the UI can
    // distinguish clean shutdowns from crashes.
    if let Err(e) = sessions::register_session(&initial_session_id) {
        log::warn!("Failed to register session in index: {}", e);
    }

    // Surface any persisted token usage from the most-recent prior session
    // so operators can confirm persistence survived the restart. The
    // frontend will wire this to the UI in a later loop; for now it's a
    // log breadcrumb + the `get_session_usage` command is registered below.
    {
        let prior = sessions::load_index();
        if let Some(most_recent) = prior.iter().find(|s| s.id != initial_session_id) {
            let usage = sessions::usage::load_usage(&most_recent.id);
            log::info!(
                "Session restored from prior run {}: {} turns, {} total tokens",
                most_recent.id,
                usage.turns,
                usage.total
            );
        }
    }

    // Spawn graph auto-save background thread (saves every 30s, also refreshes
    // session index stats: segment/speaker/entity counts). The thread reads
    // the current session_id via the shared Arc<RwLock<String>> on each tick
    // so in-process rotation via `new_session_cmd` takes effect without a
    // respawn. It also polls `autosave_stop` so the graceful-shutdown path can
    // stop it and take over the final save (see the RunEvent::Exit handler).
    {
        let handle = persistence::spawn_graph_autosave(
            app_state.session_id.clone(),
            app_state.knowledge_graph.clone(),
            app_state.transcript_buffer.clone(),
            app_state.rotation_in_progress.clone(),
            app_state.autosave_stop.clone(),
        );
        if let Ok(mut guard) = app_state.graph_autosave_thread.lock() {
            *guard = handle;
        }
    }

    let shutdown = Arc::new(ShutdownHandles::new(&app_state));
    let capturing = app_state.is_capturing.clone();
    let close_deadline = shutdown.exit_deadline.clone();

    let builder = tauri::Builder::default()
        // BUG-3: single-instance guard MUST be the first plugin registered
        // (plugins run in registration order). A second launch hands its argv
        // here instead of spawning a process that fails WebView2 creation with
        // 0x800700AA (the running instance holds the user-data-dir lock); we
        // unminimize + focus the existing window so a re-launch behaves like
        // "bring to front" rather than silently dying.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .plugin(crate::persistence::transcript_startup::plugin(
            initial_session_id,
        ));

    // Portable desktop shell E2E (seed audio-graph-f9e0, Wave 3): the embedded
    // `@wdio/tauri-service` provider needs these two plugins registered inside
    // the compiled app — an in-process WebDriver HTTP server plus the
    // `browser.tauri.execute()`/`mock()` bridge. Gated on the `wdio-e2e`
    // Cargo feature (see Cargo.toml), which is off by default and only turned
    // on by the CI-only `tauri-shell-e2e.yml` build. Never present in a
    // default/release binary.
    #[cfg(feature = "wdio-e2e")]
    let builder = builder
        .plugin(tauri_plugin_wdio::init())
        .plugin(tauri_plugin_wdio_webdriver::init());

    let mut context = tauri::generate_context!();
    // Tauri creates configured windows before setup. Defer those windows so
    // their very first webview receives the profile's absolute data directory.
    let mut profile_windows = Vec::new();
    if profile.is_some() {
        for window in &mut context.config_mut().app.windows {
            if window.create {
                profile_windows.push(window.clone());
                window.create = false;
            }
        }
    }
    let app = builder
        .manage(app_state)
        // Hide-to-tray on window close while capture is running (audio-graph-a156):
        // intercept CloseRequested and, if capture is active AND the tray exists,
        // veto the close and hide the window so background capture survives. When
        // idle, let the close proceed to a real exit. `Quit` from the tray menu
        // bypasses this (it calls `app.exit`, not a window close) so the user can
        // always fully exit.
        //
        // The tray-availability gate matters: tray creation in setup is
        // best-effort (log-and-continue), so if it FAILED there is no way to
        // reopen/stop/quit a hidden window — hiding would make the app vanish
        // mid-capture. No tray → the close proceeds normally instead.
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && cfg!(desktop)
                && window.label() == "main"
            {
                // Both branches own the close: either preserve the capturing
                // window, or explicitly request process exit from Tauri.
                api.prevent_close();
                shutdown::main_window_close(
                    &capturing,
                    || {
                        #[cfg(desktop)]
                        {
                            window
                                .app_handle()
                                .tray_by_id(crate::tray::TRAY_ID)
                                .is_some()
                        }
                        #[cfg(not(desktop))]
                        {
                            false
                        }
                    },
                    || window.hide().is_ok(),
                    || window.app_handle().exit(0),
                    &close_deadline,
                );
            }
        })
        .setup(move |app| {
            let app_version = app.package_info().version.to_string();
            app.state::<AppState>()
                .app_workers
                .spawn_thread("hardware-inventory", move || {
                    commands::hardware_inventory(&app_version);
                })?;
            if let Some(profile) = profile {
                for window in &profile_windows {
                    let builder = tauri::WebviewWindowBuilder::from_config(app, window)?;
                    if cfg!(target_os = "macos") {
                        // WKWebView has no directory override.
                        builder.incognito(true).build()?;
                    } else {
                        builder.data_directory(profile.join("webview")).build()?;
                    }
                }
            }
            // Load the persisted log-level preference as soon as we have an
            // AppHandle (env_logger::init() already ran — this only nudges
            // log::max_level()). RUST_LOG still wins at startup since
            // env_logger honoured it before we got here; the setting only
            // overrides the compiled-in default (Info) and is the level
            // every subsequent `set_log_level` command will persist to.
            let handle = app.handle();
            crate::persistence::register_app_handle(handle.clone());
            // Every published status snapshot is emitted to the window from now on.
            app.state::<AppState>().status.set_emitter(handle.clone());
            let loaded_settings = crate::settings::load_settings_with_status(handle);
            let load_status = loaded_settings.status;
            let mut settings = loaded_settings.settings;
            if let Some(ref lvl) = settings.log_level {
                crate::logging::apply_log_level(lvl);
            }
            // Apply the persisted file-logging preference (init() defaulted to
            // on/archive so startup was captured). Only reconfigure when the
            // user's choice differs, to avoid re-archiving the fresh log.
            {
                let enabled = settings.file_logging.unwrap_or(true);
                let mode = crate::logging::LogFileMode::from_str_or_default(
                    settings.log_file_mode.as_deref(),
                );
                let already = enabled && mode == crate::logging::LogFileMode::Archive;
                if !already && let Err(e) = crate::logging::configure_file_logging(enabled, mode) {
                    log::warn!("Failed to apply file-logging settings: {e}");
                }
            }
            // Initialize OPT-IN anonymous analytics (Sentry) only when the
            // persisted setting is true. Independent of file-logging and of the
            // local crash handler (installed unconditionally above). The guard
            // is held for the process lifetime inside the analytics module so
            // buffered events flush on exit; runtime toggling is via the
            // set_analytics_enabled command (bind/unbind on the hub).
            {
                let enabled = settings.analytics_enabled.unwrap_or(false);
                crate::analytics::init_if_enabled(enabled);
                // Emit one anonymous startup ping so an opted-in user gets
                // immediate confirmation in Sentry that telemetry is flowing
                // (and a stable "app launched" signal for release-health
                // baselines). No PII — just the event name; the before_send
                // scrubber still applies. No-op when analytics is disabled.
                if enabled {
                    crate::analytics::capture_anonymous_event("app.startup");
                    // The 0.48 transport POSTs on a background thread with no
                    // debounce, and a fast window close on Windows can force-kill
                    // the process before that POST lands (and RunEvent::Exit does
                    // not fire on a taskkill). Trigger a SHORT, BOUNDED flush off
                    // the UI thread so this most-fragile event gets on the wire
                    // before the user can act. Non-blocking: it spawns its own
                    // detached, timeout-bounded thread. No-op when disabled.
                    crate::analytics::flush_after_capture();
                }
            }
            if crate::settings::has_inline_credentials(&settings)
                && crate::settings::allow_automatic_settings_writeback(
                    load_status,
                    "migrating/redacting settings credentials",
                )
                && let Err(e) = crate::settings::save_settings(handle, &settings)
            {
                log::warn!("Failed to migrate/redact settings credentials: {e}");
            }
            // First-launch demo-mode decision: if `demo_mode` has never been
            // set and no cloud credentials are present, wire the app for
            // local-only providers and persist the decision so subsequent
            // launches skip this branch.
            let runtime_settings = match crate::credentials::load_credentials() {
                Ok(store) => {
                    if crate::settings::apply_first_launch_demo_mode(&mut settings, &store)
                        && crate::settings::allow_automatic_settings_writeback(
                            load_status,
                            "persisting first-launch demo-mode settings",
                        )
                        && let Err(e) = crate::settings::save_settings(handle, &settings)
                    {
                        log::warn!("Failed to persist first-launch demo-mode settings: {e}");
                    }
                    crate::settings::hydrate_runtime_credentials(&settings, &store)
                }
                Err(error) => {
                    log::warn!("{error}");
                    crate::settings::redacted_settings(&settings)
                }
            };
            if let Some(state) = handle.try_state::<AppState>()
                && let Ok(mut cached) = state.app_settings.write()
            {
                *cached = runtime_settings;
            }

            // Native capture UX (epic 5c24): build the system tray recording
            // indicator (audio-graph-a156) and register the global start/stop
            // capture shortcut (audio-graph-f67e). Both are desktop-only; the
            // `#[cfg(desktop)]` gate keeps mobile/headless targets clean.
            #[cfg(desktop)]
            {
                if let Err(e) = crate::tray::build_tray(handle) {
                    // A tray failure must not abort startup — the app is fully
                    // usable without it. Log and continue.
                    log::warn!("Failed to build system tray: {e}");
                }
                if let Err(e) = register_global_capture_shortcut(handle) {
                    log::warn!("Failed to register global capture shortcut: {e}");
                }
            }
            Ok(())
        })
        .invoke_handler(app_invoke_handler())
        .build(context)
        .expect("error while building AudioGraph");
    std::process::exit(run_desktop(app, shutdown))
}

fn run_desktop(app: tauri::App<tauri::Wry>, shutdown: Arc<ShutdownHandles>) -> i32 {
    let exit_deadline = shutdown.exit_deadline.clone();
    let code = app.run_return(move |_app_handle, event| match event {
        tauri::RunEvent::ExitRequested { .. } => {
            shutdown.exit_deadline.arm();
            let deadline =
                (shutdown.exit_deadline.deadline() - FRAMEWORK_RESERVE - LATE_SAVE_RESERVE)
                    .min(Instant::now() + STEP_BUDGET + WAIT_MARGIN);
            shutdown::start_step("pre_exit_analytics", deadline, || {
                Outcome::analytics(crate::analytics::flush(STEP_BUDGET))
            })
            .finish();
        }
        tauri::RunEvent::Exit => graceful_shutdown(&shutdown),
        _ => {}
    });
    // Tauri has now performed its native cleanup. A fast teardown can leave
    // time for an accepted canonical callback and the writer it feeds.
    let deadline = if exit_deadline.is_armed() {
        exit_deadline.deadline()
    } else {
        exit_deadline
            .deadline()
            .min(Instant::now() + LATE_SAVE_FALLBACK)
    };
    if !worker_group::join_shutdown_writes(deadline) && code == 0 {
        return 1;
    }
    code
}

pub(crate) fn app_invoke_handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync
{
    tauri::generate_handler![
        #[cfg(feature = "wdio-e2e")]
        asr::deepgram::reconnect_test_hook::force_deepgram_reconnect,
        commands::list_audio_sources,
        commands::capture_attach,
        commands::start_capture,
        commands::stop_capture,
        commands::update_tray_capturing,
        commands::start_transcribe,
        commands::stop_transcribe,
        commands::get_graph_snapshot,
        commands::get_transcript,
        commands::get_pipeline_status,
        commands::send_chat_message,
        commands::synthesize_notes,
        commands::start_streaming_chat,
        commands::cancel_streaming_chat,
        commands::get_chat_history,
        commands::clear_chat_history,
        commands::approve_agent_proposal,
        commands::dismiss_agent_proposal,
        commands::clear_agent_proposals,
        commands::add_question_to_graph,
        commands::answer_question_card,
        commands::ask_question_card,
        commands::merge_graph_entities,
        commands::relabel_speaker_cluster,
        commands::mark_cluster_is_self,
        commands::merge_speaker_clusters,
        commands::unbind_speaker_cluster,
        commands::separate_speaker_cluster,
        commands::list_session_speaker_clusters,
        commands::list_available_models,
        commands::download_model_cmd,
        commands::get_model_status,
        commands::get_local_compute_status,
        commands::load_llm_model,
        commands::unload_llm_model,
        commands::unload_local_model,
        commands::configure_api_endpoint,
        commands::load_settings_cmd,
        commands::save_settings_cmd,
        commands::set_log_level,
        commands::get_log_info,
        commands::set_logging_config,
        commands::purge_logs_cmd,
        commands::open_logs_dir,
        commands::get_analytics_info,
        commands::set_analytics_enabled,
        commands::report_frontend_diagnostic,
        commands::delete_model_cmd,
        commands::list_running_processes,
        commands::start_gemini,
        commands::stop_gemini,
        commands::start_converse,
        commands::stop_converse,
        commands::start_openai_realtime,
        commands::stop_openai_realtime,
        // Persistence commands
        commands::export_transcript,
        commands::save_graph,
        commands::load_graph,
        commands::export_graph,
        commands::get_session_id,
        commands::get_projection_runtime_status_cmd,
        commands::get_projection_replay_report_cmd,
        commands::retry_storage_write,
        // Session management
        commands::list_sessions,
        commands::load_session,
        commands::load_session_transcript,
        commands::load_session_notes_artifacts_cmd,
        commands::load_session_graph_artifact_cmd,
        commands::read_live_graph_view,
        commands::export_session_bundle,
        commands::build_session_timeline_cmd,
        commands::load_session_data_movement_cmd,
        commands::delete_session,
        commands::restore_session,
        commands::delete_session_permanently,
        commands::purge_expired_sessions,
        commands::recover_orphaned_sessions,
        commands::get_session_usage,
        commands::get_current_session_usage,
        commands::get_lifetime_usage,
        commands::seed_lifetime_migration,
        commands::reset_current_session_usage,
        commands::clear_all_usage,
        commands::new_session_cmd,
        // Credential management
        commands::save_credential_cmd,
        commands::load_credential_presence_cmd,
        commands::get_provider_readiness_cmd,
        commands::cancel_provider_readiness_cmd,
        commands::delete_credential_cmd,
        commands::diagnose_credentials,
        commands::list_aws_profiles,
        // Cloud provider connection tests
        commands::test_cloud_asr_connection,
        commands::test_deepgram_connection,
        commands::test_assemblyai_connection,
        commands::test_soniox_connection,
        commands::test_cerebras_connection_cmd,
        commands::test_sambanova_connection_cmd,
        commands::test_openai_compatible_llm_connection_cmd,
        commands::test_gemini_api_key,
        commands::test_aws_credentials,
        commands::test_openrouter_connection_cmd,
        commands::list_deepgram_models_cmd,
        commands::list_soniox_models_cmd,
        commands::list_cerebras_models_cmd,
        commands::list_sambanova_models_cmd,
        commands::list_openai_compatible_llm_models_cmd,
        commands::list_openrouter_models_cmd,
        commands::list_openrouter_providers_cmd,
        commands::list_openrouter_model_endpoints_cmd,
        commands::test_tts_connection_cmd,
        provider_registry::get_provider_registry_cmd,
        commands::list_audio_output_devices_cmd,
        commands::start_audio_playback_cmd,
        commands::stop_audio_playback_cmd,
    ]
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    struct DataDirGuard(Option<std::ffi::OsString>);

    impl DataDirGuard {
        #[allow(unsafe_code)]
        fn set(path: &std::path::Path) -> Self {
            crate::storage_roots::test_root::assert_owned(path);
            let previous = std::env::var_os(crate::user_data::DATA_DIR_ENV);
            // SAFETY: the shared sessions test lock serializes process-global
            // data-root mutation for the full test body.
            unsafe { std::env::set_var(crate::user_data::DATA_DIR_ENV, path) };
            Self(previous)
        }
    }

    impl Drop for DataDirGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: protected by `TEST_HOME_LOCK` for this guard's lifetime.
            unsafe {
                match self.0.take() {
                    Some(previous) => std::env::set_var(crate::user_data::DATA_DIR_ENV, previous),
                    None => std::env::remove_var(crate::user_data::DATA_DIR_ENV),
                }
            }
        }
    }

    #[test]
    fn clean_shutdown_stops_capture_and_closes_movement_lifecycle() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-shutdown-capture-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let _data_root = DataDirGuard::set(&root);
        let app = AppState::new();
        let session_id = app.current_session_id();
        {
            let mut manager = app.capture_manager.lock().unwrap();
            manager.insert_synthetic_handle("shutdown-source", false);
            crate::commands::publish_capture_state(&app.status, &manager, |_| false);
        }
        let check = crate::persistence::begin_projection_capture(&app);
        let schedulers = app.projection_schedulers.clone();
        assert!(
            schedulers
                .lock()
                .unwrap()
                .owns_coverage_check(&session_id, &check)
        );

        // Quit must cancel a deferred Stop settlement without waiting for
        // a producer's potentially confirmation-pending receipt.
        let settlement = schedulers.lock().unwrap().reserve_stop_settlement();
        app.status.publish(|status| {
            let stages = status.stages_mut();
            stages.entity_extraction = crate::events::StageStatus::Running { processed_count: 0 };
            stages.graph = crate::events::StageStatus::Running { processed_count: 0 };
        });
        let capture = app.capture_manager.lock().unwrap().newest_capture_id();
        let lease = app.transcript_producers.register(capture);
        let handles = ShutdownHandles::new(&app);
        stop_captures_and_close_movement(&handles);
        assert!(!schedulers.lock().unwrap().owns_stop_settlement(&settlement));
        assert!(matches!(
            app.status.snapshot().stages().entity_extraction,
            crate::events::StageStatus::Idle
        ));
        assert!(matches!(
            app.status.snapshot().stages().graph,
            crate::events::StageStatus::Idle
        ));
        assert!(
            !app.transcript_producers
                .wait_for_drain(Some(capture), Duration::ZERO)
        );
        drop(lease);

        // Shutdown ends the capture, so the coverage check is cancelled:
        // verification installs and dispatches nothing during the quit.
        assert!(
            !schedulers
                .lock()
                .unwrap()
                .owns_coverage_check(&session_id, &check)
        );

        assert!(
            app.capture_manager
                .lock()
                .unwrap()
                .active_captures()
                .is_empty()
        );
        let events = crate::persistence::load_data_movement_events(&session_id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            crate::persistence::DataMovementEventType::CaptureStopped
        );

        for writer in [
            app.transcript_writer
                .lock()
                .unwrap()
                .take()
                .map(|writer| writer.shutdown_with_timeout(Duration::from_secs(1))),
            app.transcript_event_writer
                .lock()
                .unwrap()
                .take()
                .map(|writer| writer.shutdown_with_timeout(Duration::from_secs(1))),
            app.projection_event_writer
                .lock()
                .unwrap()
                .take()
                .map(|writer| writer.shutdown_with_timeout(Duration::from_secs(1))),
        ] {
            assert_ne!(writer, Some(false));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clean_shutdown_closes_a_start_row_whose_append_reported_failure() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-shutdown-uncertain-start-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let _data_root = DataDirGuard::set(&root);
        let app = AppState::new();
        let session_id = app.current_session_id();
        // The start's CaptureStarted row landed although its append reported
        // a failure, so nothing was published and the start is uncertain.
        crate::commands::append_capture_lifecycle_movement_for(
            &session_id,
            crate::settings::PrivacyMode::default(),
            crate::persistence::DataMovementEventType::CaptureStarted,
        )
        .unwrap();
        app.capture_manager
            .lock()
            .unwrap()
            .mark_capture_start_uncertain(session_id.clone());

        let handles = ShutdownHandles::new(&app);
        stop_captures_and_close_movement(&handles);

        let kinds: Vec<_> = crate::persistence::load_data_movement_events(&session_id)
            .unwrap()
            .into_iter()
            .map(|event| event.event_type)
            .collect();
        assert_eq!(
            kinds,
            [
                crate::persistence::DataMovementEventType::CaptureStarted,
                crate::persistence::DataMovementEventType::CaptureStopped,
            ]
        );
        assert!(
            app.capture_manager
                .lock()
                .unwrap()
                .take_uncertain_capture_start()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn session_card_summary_helper_gates_summary_and_keeps_the_debug_line_content_free() {
        // Source-text pins (this crate has no log-capture harness by
        // design — see `card_telemetry`'s module doc, which uses the same
        // technique): (1) the summary line only fires when at least one
        // card was recorded, so idle sessions/rotations don't emit an
        // all-zero noise row on every exit/rotation; (2) the load-error
        // fallback's debug line carries no interpolated data (a fixed
        // string only), so it can't bypass the `card_telemetry` seam's
        // hygiene guarantee by echoing an unsanitized session_id or a
        // persistence error string that may itself embed a corrupted
        // field's value.
        let source = include_str!("lib.rs");
        let start = source
            .find("fn log_session_card_summary_best_effort(")
            .expect("log_session_card_summary_best_effort must exist");
        let end = source[start..]
            .find("fn take_writer")
            .map(|rel| start + rel)
            .expect("take_writer must follow the summary helper");
        let body = &source[start..end];
        assert!(
            body.contains("if counts.total() > 0 {"),
            "the summary line must be gated on a nonzero total:\n{body}"
        );
        assert!(
            body.contains("card_telemetry.summary_read_failed"),
            "the load-error debug line must be the fixed, content-free string:\n{body}"
        );
    }
}
