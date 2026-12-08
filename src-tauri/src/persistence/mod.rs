//! File-based persistence for transcripts and knowledge graph snapshots.
//!
//! Transcripts are appended as JSON lines (`.jsonl`) to a session file.
//! The knowledge graph is serialized as a single JSON file.
//!
//! All file I/O is performed asynchronously via a dedicated writer thread
//! to avoid blocking the speech processor or UI thread.

use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::events::{
    CardAnswerStatus, CardOrigin, LiveAssistCardRecord, LiveAssistCardStatus,
    PersistenceQueueBackpressurePayload,
};
use crate::projections::{
    DiarizationSpanRevision, HistoricalProjectionReplay, MaterializedGraph, MaterializedNotes,
    MaterializedProjectionState, ProjectionPatch, SpeakerTimeline, TranscriptEvent,
    TranscriptLedger,
};
use crate::promotion::{
    OrgKnowledgeItem, OrgKnowledgeState, PromotionConflictState, PromotionDraft, PromotionEvent,
    PromotionRevocationRequest, PromotionSourceSessionState, PromotionSyncState,
    PromotionSyncStatus, RedactionSnapshot, validate_source_session_state_for_promotion,
};
use crate::sessions::SessionMetadata;
use crate::state::TranscriptSegment;

mod artifact_read;
#[cfg(test)]
mod canonical_crash_harness;
pub mod canonical_durability;
pub mod canonical_log;
mod projection_history;
#[cfg(all(test, not(debug_assertions)))]
pub(crate) mod projection_profile;
pub(crate) use artifact_read::{ArtifactReadError, ArtifactReadFault};
pub(crate) use projection_history::{
    ExportProjectionBasisLoss, MAX_PROJECTION_EVENTS_BYTES, ProjectionHistory,
};

pub(crate) struct VerifiedCaptureCoverage {
    pub(crate) coverage: projection_history::ProjectionCaptureCoverage,
    pub(crate) transcript_count: u64,
    pub(crate) resume_basis: Option<crate::projections::ProjectionBasis>,
    pub(crate) behind: [bool; 2],
}
pub(crate) mod canonical_reader;
pub(crate) mod speaker_log;
pub(crate) const MAX_DIARIZATION_EVENTS_BYTES: u64 = 4 * 1024 * 1024;
pub mod data_movement;
pub mod io;
mod live_receipt;
pub mod session_artifact_manifest;
pub mod session_semantics;
mod transcript_batch;
use live_receipt::LiveReply;
pub(crate) use live_receipt::PendingLiveTranscript;
pub(crate) mod transcript_startup;
pub use data_movement::{DataMovementLedgerBuilder, hash_artifact_path};
pub use io::write_or_emit_storage_full;

/// Re-export of the session data-movement ledger audit event schema
/// (seed audio-graph-70a3). The types are defined in the dependency-light
/// `audio-graph-ipc-contract` crate so the frontend TS contract can be
/// generated without linking the full app.
pub use audio_graph_ipc_contract::session_data_movement::{
    ArtifactRef, ArtifactStorageKind, DATA_MOVEMENT_SCHEMA_VERSION, DataClass, DataMovementActor,
    DataMovementDestination, DataMovementEvent, DataMovementEventType, DataMovementResult,
    DataMovementSource, DestinationBoundary, MovementBasis, MovementCounts, MovementModel,
    MovementPolicy, MovementStatus, PrivacyMode, RetentionClass,
};

/// User-facing retry after a `capture-storage-full` banner dismissal.
///
/// Probes the transcripts directory with a tiny write. On success, clears the
/// process-wide storage-full flag so the next real ENOSPC will re-emit, and
/// returns `Ok(())` — the banner should dismiss. On failure (disk still
/// full), leaves the flag set and returns `Err(io::Error)` so the UI keeps
/// the banner visible and can show the user they still need to free space.
///
/// Probing writes rather than trusting the writer-thread state: the writer
/// may not have attempted another segment since the failure, so only a real
/// write can confirm the disk is healthy again.
pub fn retry_storage_write() -> Result<(), std::io::Error> {
    let dir = transcripts_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Transcripts directory could not be resolved (no HOME?)",
        )
    })?;
    io::probe_writable(&dir)?;
    io::clear_storage_full_flag();
    Ok(())
}

// ---------------------------------------------------------------------------
// AppHandle registration for background persistence threads
// ---------------------------------------------------------------------------
//
// The transcript writer and graph autosave threads are spawned before the
// Tauri runtime's `AppHandle` is threaded into the app state (and the
// spawn-site in `lib.rs` is intentionally untouched by this module). They
// still need an `AppHandle` to emit `CAPTURE_STORAGE_FULL` events on
// disk-full errors, so we stash one in a process-wide `OnceLock` that the
// speech processor (which receives an `AppHandle` at startup) initialises.
//
// If the handle hasn't been registered yet — e.g. a disk-full error fires
// before any speech processor has started — we fall back to logging only.

static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Register the Tauri `AppHandle` that persistence background threads should
/// use when emitting `CAPTURE_STORAGE_FULL` events. Safe to call repeatedly;
/// only the first call wins.
pub fn register_app_handle(handle: tauri::AppHandle) {
    let _ = APP_HANDLE.set(handle);
}

/// Return the registered `AppHandle`, if one has been set.
pub(crate) fn app_handle() -> Option<&'static tauri::AppHandle> {
    APP_HANDLE.get()
}

// ---------------------------------------------------------------------------
// Base directory resolution
// ---------------------------------------------------------------------------

/// Resolve the transcripts directory.
pub fn transcripts_dir() -> Option<PathBuf> {
    crate::user_data::transcripts_dir().ok()
}

/// Resolve the transcript event-log path for a session.
pub fn transcript_events_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::transcript_events_path(session_id).ok()
}

/// Invalidate the prior capture's coverage before ASR can publish a revision.
pub(crate) fn begin_projection_capture(state: &crate::state::AppState) -> Arc<()> {
    let check = state
        .projection_schedulers
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .begin_coverage_check();
    let mut view = state
        .materialized_projection_state
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    use crate::projections::ProjectionCoverageStatus::BehindTranscript;
    view.notes.transcript_coverage = Some(BehindTranscript);
    view.graph.transcript_coverage = Some(BehindTranscript);
    check
}

/// Resolve the projection event-log path for a session.
pub fn projection_events_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::projection_events_path(session_id).ok()
}

/// Resolve the diarization (speaker-timeline) event-log path for a session.
pub fn diarization_events_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::diarization_events_path(session_id).ok()
}

/// Resolve the data-movement ledger path for a session (seed audio-graph-70a3).
pub fn data_movement_ledger_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::data_movement_ledger_path(session_id).ok()
}

/// Resolve the graphs directory.
pub fn graphs_dir() -> Option<PathBuf> {
    crate::user_data::graphs_dir().ok()
}

/// Resolve the materialized notes path for a session.
pub fn notes_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::notes_path(session_id).ok()
}

/// Resolve the materialized projection graph path for a session.
pub fn materialized_graph_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::materialized_graph_path(session_id).ok()
}

/// Resolve the scheduler queue state snapshot path for a session.
pub fn scheduler_queue_path(session_id: &str) -> Option<PathBuf> {
    crate::user_data::scheduler_queue_path(session_id).ok()
}

/// Ensure a directory exists, creating it (and parents) if necessary.
fn ensure_dir(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create directory {:?}: {}", dir, e))?;
    }
    Ok(())
}

fn push_unique_file_artifact(
    artifacts: &mut Vec<SessionArtifactDescriptor>,
    kind: SessionArtifactKind,
    label: impl Into<String>,
    path: PathBuf,
) {
    if path.as_os_str().is_empty()
        || artifacts.iter().any(|artifact| {
            matches!(&artifact.storage, SessionArtifactStorage::File { path: existing } if existing == &path)
        })
    {
        return;
    }
    artifacts.push(SessionArtifactDescriptor::file(kind, label, path));
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn append_jsonl<T: serde::Serialize>(value: &T, path: &Path, label: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }

    let file = match fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => file,
        Err(e) => {
            io::handle_write_error(app_handle(), path, 0, 0, &e);
            return Err(format!("Failed to open {label} log {:?}: {}", path, e));
        }
    };
    crate::fs_util::set_owner_only(path);

    let mut writer = BufWriter::new(file);
    if let Err(e) = serde_json::to_writer(&mut writer, value) {
        if e.classify() == serde_json::error::Category::Io {
            let io_err = std::io::Error::from(e);
            io::handle_write_error(app_handle(), path, 0, 0, &io_err);
            return Err(format!(
                "Failed to write {label} log {:?}: {}",
                path, io_err
            ));
        }
        return Err(format!("Failed to serialize {label} log {:?}: {}", path, e));
    }
    if let Err(e) = writer.write_all(b"\n") {
        io::handle_write_error(app_handle(), path, 0, 1, &e);
        return Err(format!("Failed to terminate {label} log {:?}: {}", path, e));
    }
    if let Err(e) = writer.flush() {
        io::handle_write_error(app_handle(), path, 0, 0, &e);
        return Err(format!("Failed to flush {label} log {:?}: {}", path, e));
    }
    let file = match writer.into_inner() {
        Ok(file) => file,
        Err(e) => {
            let io_err = e.into_error();
            io::handle_write_error(app_handle(), path, 0, 0, &io_err);
            return Err(format!(
                "Failed to flush {label} log {:?}: {}",
                path, io_err
            ));
        }
    };
    if let Err(e) = file.sync_all() {
        io::handle_write_error(app_handle(), path, 0, 0, &e);
        return Err(format!("Failed to fsync {label} log {:?}: {}", path, e));
    }

    Ok(())
}

/// Serialize movement-ledger rows within this process. Events come from
/// capture, provider, credential, projection, and artifact tasks concurrently;
/// `serde_json::to_writer` may issue multiple writes, so O_APPEND alone does
/// not guarantee that complete JSON rows cannot interleave.
static DATA_MOVEMENT_APPEND_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
static DATA_MOVEMENT_APPEND_ATTEMPT: std::sync::OnceLock<tokio::sync::Notify> =
    std::sync::OnceLock::new();

#[cfg(test)]
#[test]
fn shadow_receipt_leaves_tokio_responsive_while_the_ledger_is_locked() {
    use crate::decision::shadow::{ShadowRuntime, ShadowWork};
    use std::{sync::mpsc, time::Duration};

    crate::user_data::in_private_test_process(|| {
        let session = "shadow-heartbeat";
        let work = ShadowWork {
            settings: crate::settings::DecisionRouteSettings {
                shadow_enabled: true,
                ..Default::default()
            },
            models_dir: crate::user_data::data_root().unwrap().join("empty-models"),
            local_compute: Default::default(),
            privacy: crate::settings::PrivacyMode::LocalOnly,
            runtime: std::sync::Arc::new(ShadowRuntime::with_scheduler(
                session,
                crate::settings::compute::scheduler(),
            )),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (locked, lock_acquired) = mpsc::channel();
        let (beat, heartbeat) = mpsc::channel();
        let attempting = DATA_MOVEMENT_APPEND_ATTEMPT.get_or_init(Default::default);
        let holder = std::thread::spawn(move || {
            let _lock = DATA_MOVEMENT_APPEND_LOCK.lock().unwrap();
            locked.send(()).unwrap();
            heartbeat.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        lock_acquired.recv().unwrap();
        let records = rt.block_on(async {
            let evaluation = tokio::spawn(async move {
                work.evaluate(
                    session,
                    "a note",
                    0.9,
                    None,
                    crate::events::SignalGrade::Strong,
                    &[],
                )
                .await
            });
            // Only send the heartbeat once the real append reaches the held lock.
            tokio::time::timeout(Duration::from_secs(10), attempting.notified())
                .await
                .expect("shadow evaluation reaches the movement ledger");
            let _ = beat.send(());
            evaluation.await.unwrap()
        });
        assert!(
            holder.join().unwrap(),
            "Tokio must deliver the heartbeat before the ledger is released"
        );
        assert_eq!(records[0].error_class.as_deref(), Some("no_cached_route"));
        let rows = FileMemoryRepository::user_data()
            .load_data_movement_events(session)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].event_type,
            DataMovementEventType::ProviderCallFailed
        );
    });
}

/// Serialize live-assist card writes within this process. Card answers, new
/// cards and dismissals land from different threads, and each rewrites the
/// session's whole current-cards file through one temp path, so two at once
/// could drop a card or collide on the temp file. A panicked writer leaves
/// the file whole (the rename is atomic), so a poisoned lock is taken over.
static LIVE_ASSIST_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Take `LIVE_ASSIST_WRITE_LOCK` for a write of card `card_id`. In tests,
/// [`live_assist_lock_probe`] is told when that write found the card files
/// held by another write and had to wait for it.
fn live_assist_write_guard(card_id: &str) -> std::sync::MutexGuard<'static, ()> {
    #[cfg(test)]
    if matches!(
        LIVE_ASSIST_WRITE_LOCK.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ) {
        live_assist_lock_probe::waited(card_id);
    }
    #[cfg(not(test))]
    let _ = card_id;
    LIVE_ASSIST_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Test-only: which card writes had to wait for the card files.
#[cfg(test)]
pub(crate) mod live_assist_lock_probe {
    use std::collections::HashMap;
    use std::sync::Mutex;

    static WAITING: Mutex<Option<HashMap<String, crossbeam_channel::Sender<()>>>> =
        Mutex::new(None);

    /// Tell `waited` once a write of `card_id` finds the card files held by
    /// another write.
    pub(crate) fn arm(card_id: &str, waited: crossbeam_channel::Sender<()>) {
        WAITING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(card_id.to_string(), waited);
    }

    pub(super) fn waited(card_id: &str) {
        let waited = WAITING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .and_then(|waiting| waiting.remove(card_id));
        if let Some(waited) = waited {
            let _ = waited.send(());
        }
    }
}

fn load_session_index_from_path(path: &Path) -> Result<Vec<SessionMetadata>, String> {
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(index) => Ok(index),
            Err(e) => {
                log::warn!("FileMemoryRepository: malformed {}: {}", path.display(), e);
                let backup = path.with_extension(format!("json.corrupt-{}", now_millis()));
                let backup_result = fs::copy(path, &backup);
                let backup_note = match backup_result {
                    Ok(_) => format!("backup preserved at {}", backup.display()),
                    Err(copy_err) => format!("backup failed: {copy_err}"),
                };
                Err(format!(
                    "sessions: malformed index {}; refusing mutation ({backup_note}): {e}",
                    path.display()
                ))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("sessions: read index {}: {}", path.display(), e)),
    }
}

fn save_session_index_to_path(path: &Path, sessions: &[SessionMetadata]) -> Result<(), String> {
    save_json(&sessions, path)
}

fn load_json_array_or_empty<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    load_json(path)
}

fn ensure_org_visible_record_is_safe(item: &OrgKnowledgeItem) -> Result<(), String> {
    const FORBIDDEN_KEYS: &[&str] = &[
        "api_key",
        "apikey",
        "access_token",
        "auth_token",
        "authorization",
        "bearer_token",
        "credential",
        "credentials",
        "secret",
        "raw_payload",
        "raw_transcript_text",
        "speaker_names",
        "source_ids",
        "provider_ids",
    ];

    fn visit(value: &serde_json::Value, path: &str) -> Result<(), String> {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    let normalized = key.to_ascii_lowercase();
                    if FORBIDDEN_KEYS.contains(&normalized.as_str()) {
                        return Err(format!(
                            "Org knowledge item contains forbidden org-visible key {path}.{key}"
                        ));
                    }
                    let next_path = if path.is_empty() {
                        key.to_string()
                    } else {
                        format!("{path}.{key}")
                    };
                    visit(value, &next_path)?;
                }
                Ok(())
            }
            serde_json::Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    visit(value, &format!("{path}[{index}]"))?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    let value = serde_json::to_value(item)
        .map_err(|error| format!("Failed to inspect org knowledge item privacy: {error}"))?;
    visit(&value, "org_knowledge_item")
}

fn validate_live_assist_card(session_id: &str, card: &LiveAssistCardRecord) -> Result<(), String> {
    crate::sessions::validate_session_id(session_id)?;
    if card.session_id != session_id {
        return Err(format!(
            "Live assist card {} session mismatch: {} != {}",
            card.proposal.id, card.session_id, session_id
        ));
    }
    if card.proposal.id.trim().is_empty() {
        return Err("Live assist card id is required".to_string());
    }
    // Q4 (ratified, audio-graph-83cc T1): a user-typed question asked
    // before any speech exists in the session has no real transcript
    // segment to cite. `origin: User` narrowly relaxes the otherwise-
    // unconditional non-empty `source_segment_id` requirement — every
    // OTHER origin, including the default `Transcript` (every
    // transcript-detected proposal AND every legacy pre-83cc record with no
    // `origin` at all), keeps the full invariant unchanged. T1 stopped here;
    // T3G2 (audio-graph-83cc-ba04, immediately below) finishes the same
    // widening for the joint citation invariant this function also
    // enforces, because that second, untouched invariant was still
    // rejecting the exact spanless mint T1 was meant to unblock.
    let source_segment_id_required = !matches!(card.origin, Some(CardOrigin::User));
    if source_segment_id_required && card.proposal.source_segment_id.trim().is_empty() {
        return Err(format!(
            "Live assist card {} source_segment_id is required",
            card.proposal.id
        ));
    }
    // T3G2 (audio-graph-83cc-ba04, completing ratified Q4): permit BOTH
    // citation fields empty ONLY when `origin == CardOrigin::User`. This
    // does NOT touch ADR-0037's evidence-for-claims semantics. The joint
    // check below (source_span_ids OR graph_context_ids non-empty) is this
    // module's own pre-existing live-assist admission rule, which predates
    // ADR-0037; ADR-0037 does not impose it — it cites this exact rule as
    // its own *layering precedent* for a different surface (claims the
    // agent asserts about the meeting), and explicitly contemplates claim
    // classes with no citation at all. So "ADR-0037 semantics unchanged"
    // means: this widening does not touch the claim-evidence rule ADR-0037
    // actually governs. A `CardOrigin::User` card's `proposal.body` is the
    // user's OWN typed text, not a claim about the meeting; there is
    // nothing for it to cite when it is asked before any speech exists in
    // the session (an idle-composer question). Every other origin —
    // `Transcript` and the legacy `None` origin every pre-83cc record
    // implies — is unconditionally still bound by the full citation
    // requirement below, unchanged. NOTE: this widening means ADR-0037's
    // own descriptive sentence about live-assist cards ("admitted if it
    // cites transcript spans or graph context") is no longer universally
    // true, and its `mod.rs` line reference is now stale — filed as a
    // follow-up to update the ADR, not fixed here (out of this ticket's
    // scope).
    let citation_required = !matches!(card.origin, Some(CardOrigin::User));
    if citation_required && card.source_span_ids.is_empty() && card.graph_context_ids.is_empty() {
        return Err(format!(
            "Live assist card {} must cite transcript spans or graph context",
            card.proposal.id
        ));
    }
    if matches!(card.status, LiveAssistCardStatus::Approved) && card.outcome.is_none() {
        return Err(format!(
            "Approved live assist card {} requires an outcome",
            card.proposal.id
        ));
    }
    if matches!(card.status, LiveAssistCardStatus::Approved)
        && card.projection_patch_sequence.is_none()
    {
        return Err(format!(
            "Approved live assist card {} requires a projection patch sequence",
            card.proposal.id
        ));
    }
    // audio-graph-83cc T1: `CardAnswer` invariants, additive to the
    // citation rule above — a card's answer (once T3 starts writing one) is
    // still bound by ADR-0037 evidence validation.
    if let Some(answer) = &card.answer {
        // An answer that was cut short (failed, or cancelled before its first
        // token) may have no text; a completed answer must.
        if matches!(answer.status, CardAnswerStatus::Answered) && answer.text.trim().is_empty() {
            return Err(format!(
                "Live assist card {} answer text is required for an answered card",
                card.proposal.id
            ));
        }
        // This rejection is a hard, terminal failure for the caller — it
        // does NOT truncate. Whoever writes an answer built from unbounded
        // model output (T3) should call `CardAnswer::cap_text` before
        // reaching this validator, so the cap is enforced by truncation
        // (with a `truncated` marker) rather than by losing the answer on a
        // failed `upsert_live_assist_card`. See `MAX_CARD_ANSWER_TEXT_CHARS`'s
        // doc comment (events.rs) for the fix-round rationale.
        if answer.text.chars().count() > crate::events::MAX_CARD_ANSWER_TEXT_CHARS {
            return Err(format!(
                "Live assist card {} answer text exceeds {} characters",
                card.proposal.id,
                crate::events::MAX_CARD_ANSWER_TEXT_CHARS
            ));
        }
        if answer.route_id.trim().is_empty() {
            return Err(format!(
                "Live assist card {} answer route_id is required",
                card.proposal.id
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionArtifactKind {
    LegacyTranscript,
    TranscriptEvents,
    DiarizationEvents,
    ProjectionEvents,
    MaterializedNotes,
    LegacyGraph,
    MaterializedGraph,
    LiveAssistAudit,
    LiveAssistCurrent,
    DataMovementLedger,
    SessionMetadata,
    RepositoryRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum SessionArtifactStorage {
    File { path: PathBuf },
    RepositoryRecord { uri: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct SessionArtifactDescriptor {
    pub kind: SessionArtifactKind,
    pub label: String,
    pub storage: SessionArtifactStorage,
}

impl SessionArtifactDescriptor {
    pub fn file(
        kind: SessionArtifactKind,
        label: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            kind,
            label: label.into(),
            storage: SessionArtifactStorage::File { path: path.into() },
        }
    }

    pub fn repository_record(
        kind: SessionArtifactKind,
        label: impl Into<String>,
        uri: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            label: label.into(),
            storage: SessionArtifactStorage::RepositoryRecord { uri: uri.into() },
        }
    }

    pub fn file_path(&self) -> Option<&Path> {
        match &self.storage {
            SessionArtifactStorage::File { path } => Some(path.as_path()),
            SessionArtifactStorage::RepositoryRecord { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct SessionArtifactDeleteReport {
    pub session_id: String,
    pub deleted_files: Vec<PathBuf>,
    pub missing_files: Vec<PathBuf>,
    pub failed_files: Vec<String>,
    pub deleted_repository_records: Vec<String>,
}

impl SessionArtifactDeleteReport {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            deleted_files: Vec::new(),
            missing_files: Vec::new(),
            failed_files: Vec::new(),
            deleted_repository_records: Vec::new(),
        }
    }

    pub fn has_failures(&self) -> bool {
        !self.failed_files.is_empty()
    }
}

/// Writers acquire the directory guard before this Session's attempt lease.
pub(crate) fn lock_session_stream_for_removal(
    path: &Path,
) -> Result<[Option<fs::File>; 2], String> {
    let parent = path.parent().ok_or("Invalid session stream location")?;
    // Validate the same managed parent as the inventory before opening any lock.
    for directory in [
        parent.parent().ok_or("Invalid session stream location")?,
        parent,
    ] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() && !crate::sessions::is_reparse_point(&metadata) => {}
            Ok(_) => return Err("Invalid session stream directory".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok([None, None]),
            Err(error) => {
                return Err(format!(
                    "Session stream cleanup unavailable: {:?}",
                    error.kind()
                ));
            }
        }
    }
    canonical_durability::lock_transcript_removal(path, || {
        canonical_log::transcript_recovery_artifacts(path).map(|paths| !paths.is_empty())
    })
    .map_err(|error| format!("Session stream cleanup unavailable: {error:?}"))
}

fn remove_repository_files(session_id: &str, paths: Vec<PathBuf>) -> SessionArtifactDeleteReport {
    let mut report = SessionArtifactDeleteReport::new(session_id);
    for path in paths {
        match fs::remove_file(&path) {
            Ok(_) => report.deleted_files.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                report.missing_files.push(path);
            }
            Err(error) => {
                report
                    .failed_files
                    .push(format!("{}: {error}", path.display()));
            }
        }
    }
    report
}

/// Backend-owned repository boundary for local session memory artifacts.
///
/// The first implementation is [`FileMemoryRepository`]. Future adapters (a
/// derived query index, cloud sync, org knowledge promotion) should conform to
/// this shape instead of reaching directly into `user_data` path helpers.
pub trait LocalMemoryRepository: Send + Sync {
    fn load_session_index(&self) -> Result<Vec<SessionMetadata>, String>;
    fn find_session(&self, session_id: &str) -> Result<Option<SessionMetadata>, String>;
    fn register_session(&self, session_id: &str) -> Result<(), String>;
    fn update_session_stats(
        &self,
        session_id: &str,
        segment_count: u64,
        speaker_count: u64,
        entity_count: u64,
    ) -> Result<(), String>;
    fn finalize_session(&self, session_id: &str) -> Result<(), String>;
    fn session_artifacts(&self, session_id: &str)
    -> Result<Vec<SessionArtifactDescriptor>, String>;
    fn session_artifact_paths(&self, session_id: &str) -> Result<Vec<PathBuf>, String> {
        Ok(self
            .session_artifacts(session_id)?
            .into_iter()
            .filter_map(|artifact| match artifact.storage {
                SessionArtifactStorage::File { path } => Some(path),
                SessionArtifactStorage::RepositoryRecord { .. } => None,
            })
            .collect())
    }
    fn delete_session_artifacts(
        &self,
        session_id: &str,
    ) -> Result<SessionArtifactDeleteReport, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(remove_repository_files(
            session_id,
            self.session_artifact_paths(session_id)?,
        ))
    }

    fn transcript_commit_path(
        &self,
        _session_id: &str,
    ) -> Result<PathBuf, canonical_log::TranscriptCommitError> {
        Err(canonical_log::TranscriptCommitError::UnsupportedRepository)
    }

    fn append_transcript_event(
        &self,
        session_id: &str,
        event: &TranscriptEvent,
    ) -> Result<(), String>;
    fn load_transcript_events(&self, session_id: &str) -> Result<Vec<TranscriptEvent>, String>;

    fn projection_commit_path(
        &self,
        _session_id: &str,
    ) -> Result<PathBuf, canonical_log::TranscriptCommitError> {
        Err(canonical_log::TranscriptCommitError::UnsupportedRepository)
    }

    fn append_projection_patch(
        &self,
        session_id: &str,
        patch: &ProjectionPatch,
    ) -> Result<(), String>;
    fn load_projection_patches(&self, session_id: &str) -> Result<Vec<ProjectionPatch>, String>;

    /// Append an immutable diarization (speaker-timeline) span revision to the
    /// session's durable speaker log.
    ///
    /// Default implementations return an "unsupported" error so adapters that
    /// have not wired durable diarization storage fail loudly rather than
    /// silently dropping speaker retcons.
    fn append_diarization_span_revision(
        &self,
        _session_id: &str,
        _revision: &DiarizationSpanRevision,
    ) -> Result<(), String> {
        Err("append_diarization_span_revision not supported by this repository".to_string())
    }
    /// Load the session's durable diarization (speaker-timeline) span revisions
    /// in append order, for replay into a [`SpeakerTimeline`].
    ///
    /// Like [`Self::append_diarization_span_revision`], the default returns an
    /// "unsupported" error so adapters lacking durable diarization storage fail
    /// loudly rather than masquerading as an empty timeline.
    fn load_diarization_span_revisions(
        &self,
        _session_id: &str,
    ) -> Result<Vec<DiarizationSpanRevision>, String> {
        Err("load_diarization_span_revisions not supported by this repository".to_string())
    }

    /// Append a redacted data-movement audit event to the session's ledger
    /// (seed audio-graph-70a3).
    ///
    /// The ledger answers the trust question "where did this session's data
    /// go?": capture start/stop, provider calls, artifact writes/loads/
    /// export/delete, credential save/delete/readiness, projection jobs/
    /// patches, and org promotion state. The event is redacted by
    /// construction — it carries data classes, provider/model ids, source ids,
    /// destination boundaries, counts/hashes, statuses, and redacted errors,
    /// but never raw audio, raw transcript, prompt bodies, API keys, bearer
    /// tokens, service-account JSON, or full provider payloads.
    ///
    /// The default returns an "unsupported" error so adapters that have not
    /// wired durable ledger storage fail loudly rather than silently dropping
    /// audit events.
    fn append_data_movement_event(
        &self,
        _session_id: &str,
        _event: &DataMovementEvent,
    ) -> Result<(), String> {
        Err("append_data_movement_event not supported by this repository".to_string())
    }

    /// Load the session's data-movement ledger events in append order
    /// (seed audio-graph-70a3), for the privacy route report (audio-graph-51e0).
    ///
    /// Like [`Self::append_data_movement_event`], the default returns an
    /// "unsupported" error so adapters lacking durable ledger storage fail
    /// loudly rather than masquerading as an empty ledger.
    fn load_data_movement_events(
        &self,
        _session_id: &str,
    ) -> Result<Vec<DataMovementEvent>, String> {
        Err("load_data_movement_events not supported by this repository".to_string())
    }

    fn save_materialized_notes(
        &self,
        session_id: &str,
        notes: &MaterializedNotes,
    ) -> Result<(), String>;
    fn load_materialized_notes(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedNotes>, String>;

    fn save_materialized_graph(
        &self,
        session_id: &str,
        graph: &MaterializedGraph,
    ) -> Result<(), String>;
    fn load_materialized_graph(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedGraph>, String>;

    /// Read-modify-write on the session's live-assist "current" JSON array
    /// (audio-graph-83cc T3G review finding, filed then, documented — not
    /// fixed — here by T3G2 while this file was already open for the
    /// citation-invariant widening above): this call has no lock of its
    /// own, and neither does `load_live_assist_cards`. Ticket deliverable
    /// (d) named three `commands.rs` call sites that read-modify-write a
    /// session's live-assist current array — `mint_user_question_card`'s
    /// mint, `finalize_card_answer`'s (called from
    /// `answer_question_card_impl`) finalize-on-terminal upsert, and
    /// `delete_orphaned_mint`'s compensating delete — but this is NOT an
    /// exhaustive list of every such call site: `approve_agent_proposal_impl`,
    /// `dismiss_agent_proposal`, and `clear_agent_proposals` (all in
    /// `commands.rs`) and the transcript-mint path in `speech/mod.rs` do
    /// the same unlocked read-modify-write against the same array. None of
    /// the three named sites runs inside `state.session_lifecycle`'s
    /// critical section: they are plain sync `fn`s (not `async fn`), so
    /// none of them can `.await` the `tokio::sync::Mutex<()>` guard without
    /// first being restructured into async — that restructuring, not lock
    /// reentrancy, is why the lock is absent here. Two concurrent upserts
    /// against the same session can each read the same on-disk snapshot,
    /// then each write back their own modification, silently losing
    /// whichever write lands first. Pre-existing risk profile, unchanged by
    /// T3G2's scope (a validator + mint-path widening only) — named here
    /// rather than fixed.
    fn upsert_live_assist_card(
        &self,
        session_id: &str,
        card: &LiveAssistCardRecord,
    ) -> Result<(), String>;
    fn load_live_assist_card_audit(
        &self,
        session_id: &str,
    ) -> Result<Vec<LiveAssistCardRecord>, String>;
    fn load_live_assist_cards(&self, session_id: &str)
    -> Result<Vec<LiveAssistCardRecord>, String>;

    fn append_promotion_event(&self, event: &PromotionEvent) -> Result<(), String>;
    fn load_promotion_events(&self) -> Result<Vec<PromotionEvent>, String>;
    fn append_promotion_draft(&self, draft: &PromotionDraft) -> Result<(), String>;
    fn load_promotion_drafts(&self) -> Result<Vec<PromotionDraft>, String>;
    fn create_promotion_draft_checked(
        &self,
        draft: &PromotionDraft,
        source_state: PromotionSourceSessionState,
    ) -> Result<(), String> {
        validate_source_session_state_for_promotion(source_state).map_err(|error| {
            format!(
                "Blocked promotion draft {} for source session state {source_state:?}: {error:?}",
                draft.id
            )
        })?;
        self.append_promotion_draft(draft)
    }
    fn append_promotion_revocation_request(
        &self,
        request: &PromotionRevocationRequest,
    ) -> Result<(), String>;
    fn load_promotion_revocation_requests(&self)
    -> Result<Vec<PromotionRevocationRequest>, String>;
    fn append_redaction_snapshot(&self, snapshot: &RedactionSnapshot) -> Result<(), String>;
    fn load_redaction_snapshots(&self) -> Result<Vec<RedactionSnapshot>, String>;
    fn upsert_org_knowledge_item(&self, item: &OrgKnowledgeItem) -> Result<(), String>;
    fn load_org_knowledge_item_audit(&self) -> Result<Vec<OrgKnowledgeItem>, String>;
    fn load_org_knowledge_items(&self) -> Result<Vec<OrgKnowledgeItem>, String>;
    fn upsert_promotion_sync_state(&self, state: &PromotionSyncState) -> Result<(), String>;
    fn load_promotion_sync_state_audit(&self) -> Result<Vec<PromotionSyncState>, String>;
    fn load_promotion_sync_states(&self) -> Result<Vec<PromotionSyncState>, String>;
    fn revoke_org_knowledge_item(
        &self,
        item: &OrgKnowledgeItem,
        sync_state: Option<&PromotionSyncState>,
    ) -> Result<(), String>;

    /// Replay the session's transcript event log into a [`TranscriptLedger`]
    /// holding the latest accepted revision per span.
    ///
    /// Loads the rows via [`Self::load_transcript_events`] and folds them
    /// through [`TranscriptLedger::replay`]; a stale or conflicting revision in
    /// the log surfaces as an error rather than being silently dropped.
    fn replay_transcript_ledger(&self, session_id: &str) -> Result<TranscriptLedger, String> {
        let events = self.load_transcript_events(session_id)?;
        TranscriptLedger::replay(session_id, events)
            .map_err(|error| format!("Transcript replay failed for {session_id}: {error:?}"))
    }

    /// Replay the session's diarization event log into a [`SpeakerTimeline`]
    /// holding the latest accepted speaker attribution per span.
    ///
    /// Loads the rows via [`Self::load_diarization_span_revisions`] and folds
    /// them through [`SpeakerTimeline::replay`]. Adapters without durable
    /// diarization storage return the "unsupported" error from
    /// [`Self::load_diarization_span_revisions`]; a session that has never
    /// emitted diarization rows replays an empty timeline.
    fn replay_speaker_timeline(&self, session_id: &str) -> Result<SpeakerTimeline, String> {
        let revisions = self.load_diarization_span_revisions(session_id)?;
        SpeakerTimeline::replay(session_id, revisions)
            .map_err(|error| format!("Speaker timeline replay failed for {session_id}: {error:?}"))
    }

    fn replay_projection_state(
        &self,
        session_id: &str,
    ) -> Result<HistoricalProjectionReplay, String> {
        let transcript_events = self.load_transcript_events(session_id)?;
        let projection_patches = self.load_projection_patches(session_id)?;
        MaterializedProjectionState::replay_accepted_patches_with_transcript_history(
            session_id,
            transcript_events,
            projection_patches,
        )
        .map_err(|error| format!("Projection replay failed for {session_id}: {error:?}"))
    }

    fn load_materialized_projection_state(
        &self,
        session_id: &str,
    ) -> Result<MaterializedProjectionState, String> {
        Ok(MaterializedProjectionState {
            session_id: session_id.to_string(),
            notes: self
                .load_materialized_notes(session_id)?
                .unwrap_or_else(|| MaterializedNotes::new(session_id)),
            graph: self
                .load_materialized_graph(session_id)?
                .unwrap_or_else(|| MaterializedGraph::new(session_id)),
        })
    }
}

/// File-backed [`LocalMemoryRepository`] over AudioGraph's current artifact
/// layout: `sessions.json`, transcript event JSONL, projection patch JSONL,
/// materialized notes JSON, and materialized graph JSON.
#[derive(Debug, Clone, Default)]
pub struct FileMemoryRepository {
    data_root: Option<PathBuf>,
}

impl FileMemoryRepository {
    /// Use the current app data root resolved by [`crate::user_data`].
    pub fn user_data() -> Self {
        Self { data_root: None }
    }

    /// Use an explicit data root. Primarily useful for repository conformance
    /// tests and future migration tooling that should not mutate user data.
    pub fn with_data_root(root: impl Into<PathBuf>) -> Self {
        Self {
            data_root: Some(root.into()),
        }
    }

    fn explicit_root(&self) -> Option<&Path> {
        self.data_root.as_deref()
    }

    /// [`LocalMemoryRepository::upsert_live_assist_card`], unless
    /// `abandoned` says the caller gave up on it once this write holds the
    /// card files: asked under the same exclusion that guards the write, so
    /// no resume can separate the check from the write. Returns whether it
    /// wrote.
    pub fn upsert_live_assist_card_unless(
        &self,
        session_id: &str,
        card: &LiveAssistCardRecord,
        abandoned: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        validate_live_assist_card(session_id, card)?;
        let _write_guard = live_assist_write_guard(&card.proposal.id);
        if abandoned() {
            return Ok(false);
        }
        self.write_live_assist_card(session_id, card).map(|()| true)
    }

    /// Append `card` to the session's card audit and replace it in the
    /// session's current cards; the caller holds `LIVE_ASSIST_WRITE_LOCK`.
    fn write_live_assist_card(
        &self,
        session_id: &str,
        card: &LiveAssistCardRecord,
    ) -> Result<(), String> {
        append_jsonl(
            card,
            &self.live_assist_audit_path(session_id)?,
            "live assist card",
        )?;

        let current_path = self.live_assist_current_path(session_id)?;
        let mut current: Vec<LiveAssistCardRecord> = load_json_array_or_empty(&current_path)?;
        if let Some(existing) = current
            .iter_mut()
            .find(|existing| existing.proposal.id == card.proposal.id)
        {
            *existing = card.clone();
        } else {
            current.push(card.clone());
        }
        current.sort_by(|a, b| {
            a.proposal
                .created_at_ms
                .cmp(&b.proposal.created_at_ms)
                .then(a.proposal.id.cmp(&b.proposal.id))
        });
        save_json(&current, &current_path)
    }

    fn data_root(&self) -> Result<PathBuf, String> {
        crate::user_data::ensure_dir(self.resolve_data_root()?)
    }

    /// Resolve the repository root without creating it. Canonical reads must
    /// use this path so a missing stream cannot materialize user data.
    fn resolve_data_root(&self) -> Result<PathBuf, crate::storage_roots::StorageRootError> {
        match self.explicit_root() {
            Some(root) => crate::storage_roots::checked_data_root(root.to_path_buf()),
            None => crate::storage_roots::data_root(),
        }
    }

    fn commit_path(
        &self,
        session: &str,
        directory: &str,
    ) -> Result<PathBuf, canonical_log::TranscriptCommitError> {
        use canonical_log::TranscriptCommitError;
        crate::sessions::validate_session_id(session)
            .map_err(|_| TranscriptCommitError::InvalidAddress)?;
        let root = self
            .resolve_data_root()
            .map_err(TranscriptCommitError::StorageRoot)?;
        Ok(root.join(directory).join(format!("{session}.events.jsonl")))
    }

    fn resolve_transcript_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("transcripts")
            .join(format!("{session_id}.events.jsonl")))
    }

    fn resolve_diarization_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("transcripts")
            .join(format!("{session_id}.speaker.jsonl")))
    }

    fn resolve_projection_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("projections")
            .join(format!("{session_id}.events.jsonl")))
    }

    fn resolve_data_movement_ledger_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("ledgers")
            .join(format!("{session_id}.movements.jsonl")))
    }

    fn resolve_notes_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("notes")
            .join(format!("{session_id}.json")))
    }

    fn resolve_materialized_graph_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("graphs")
            .join(format!("{session_id}.materialized.json")))
    }

    fn resolve_live_assist_audit_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("live_assist")
            .join(format!("{session_id}.jsonl")))
    }

    fn resolve_live_assist_current_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .resolve_data_root()?
            .join("live_assist")
            .join(format!("{session_id}.current.json")))
    }

    /// Content-free recovery gaps for load, timeline and portable export.
    pub fn transcript_recovery_gaps(
        &self,
        session_id: &str,
    ) -> Result<Vec<canonical_log::TranscriptGap>, canonical_log::TranscriptCommitError> {
        let path = self.transcript_commit_path(session_id)?;
        canonical_log::transcript_gaps(&path)
    }

    pub(crate) fn capture_transcript(
        &self,
        session: &str,
    ) -> Result<Option<canonical_log::CapturedTranscript>, String> {
        canonical_log::capture_committed(&self.resolve_transcript_events_path(session)?, session)
            .map_err(|e| e.to_string())
    }

    pub(crate) fn load_transcript_event_stream(
        &self,
        session_id: &str,
    ) -> Result<canonical_reader::StrictCanonicalRead<TranscriptEvent>, String> {
        self.read_transcript_stream_classified(session_id)
            .map_err(String::from)
    }

    pub(crate) fn append_speaker_relabel_batch(
        &self,
        session_id: &str,
        batch: &crate::identity::relabel::SpeakerRelabelBatch,
    ) -> Result<(), String> {
        speaker_log::append(
            &self.diarization_events_path(session_id)?,
            session_id,
            speaker_log::SpeakerWrite::RelabelBatch(batch),
        )
    }
    pub(crate) fn load_speaker_revision_stream(
        &self,
        session_id: &str,
    ) -> Result<
        canonical_reader::StrictCanonicalRead<speaker_log::CompatibleSpeakerRevisionRecord>,
        String,
    > {
        self.read_speaker_stream_classified(session_id)
            .map_err(String::from)
    }

    pub(crate) fn read_projection_history(
        &self,
        session_id: &str,
        portable: bool,
    ) -> Result<
        (
            ProjectionHistory,
            Option<canonical_log::transcript_export::TranscriptRecoveryExport>,
        ),
        String,
    > {
        self.read_projection_history_classified(session_id, portable)
            .map_err(String::from)
    }

    pub(crate) fn read_projection_history_classified(
        &self,
        session_id: &str,
        portable: bool,
    ) -> Result<
        (
            ProjectionHistory,
            Option<canonical_log::transcript_export::TranscriptRecoveryExport>,
        ),
        ArtifactReadError,
    > {
        self.read_projection_history_with_limit(
            session_id,
            portable,
            MAX_PROJECTION_EVENTS_BYTES,
            || Ok(()),
        )
    }

    fn read_projection_history_with_limit(
        &self,
        session_id: &str,
        portable: bool,
        byte_limit: u64,
        check_active: impl Fn() -> Result<(), String>,
    ) -> Result<
        (
            ProjectionHistory,
            Option<canonical_log::transcript_export::TranscriptRecoveryExport>,
        ),
        ArtifactReadError,
    > {
        // Only a cancellable caller fails here, and it may run again.
        let check_active = || {
            check_active().map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Busy, detail))
        };
        let path = self
            .resolve_projection_events_path(session_id)
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Io, detail))?;
        let (captured, recovery) = canonical_log::transcript_export::capture_projection(
            &path,
            byte_limit,
            || {
                canonical_log::capture_committed_projection_bounded(&path, session_id, byte_limit)
                    .map_err(ArtifactReadError::from)
            },
            portable,
        )?;
        check_active()?;
        let snapshot = captured
            .map(|source| source.verify(session_id))
            .transpose()?;
        check_active()?;
        let evidence = snapshot
            .as_ref()
            .map(|s| canonical_log::receipt_evidence(&path, &s.records))
            .unwrap_or_default();
        let mut history = ProjectionHistory::from_snapshot(snapshot, recovery.as_ref())
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::InvalidContent, detail))?;
        history.receipt_evidence = evidence;
        Ok((history, recovery))
    }

    #[cfg(test)]
    pub(crate) fn projection_capture_coverage(
        &self,
        session_id: &str,
    ) -> Result<projection_history::ProjectionCaptureCoverage, String> {
        Ok(self
            .verify_capture_coverage(session_id, || Ok(()))?
            .coverage)
    }

    pub(crate) fn verify_capture_coverage(
        &self,
        session_id: &str,
        check_active: impl Fn() -> Result<(), String>,
    ) -> Result<VerifiedCaptureCoverage, String> {
        check_active()?;
        #[cfg(test)]
        crate::speech::test_probe::record_read();
        let (history, _) =
            self.read_projection_history_with_limit(session_id, false, u64::MAX, &check_active)?;
        #[cfg(test)]
        crate::speech::test_probe::before_transcript();
        check_active()?;
        #[cfg(test)]
        crate::speech::test_probe::record_read();
        let transcript = self.load_transcript_event_stream(session_id)?;
        check_active()?;
        history.verify_source("transcript_revisions", transcript.records())?;
        check_active()?;
        #[cfg(test)]
        crate::speech::test_probe::record_read();
        history.verify_source(
            "speaker_revisions",
            self.load_speaker_revision_stream(session_id)?.records(),
        )?;
        check_active()?;
        let ledger =
            TranscriptLedger::replay_source_prefix(session_id, &transcript.into_payloads())
                .map_err(|_| "unverified transcript coverage")?;
        let coverage = history.into_capture_coverage();
        let ((notes, graph), gaps) = &coverage;
        let behind = |basis: &Option<crate::projections::ProjectionBasis>, kind| {
            !gaps.for_kind(&kind).is_empty()
                || match basis {
                    Some(basis) => ledger.projection_coverage(Some(basis)).is_some(),
                    None => ledger
                        .latest_spans
                        .iter()
                        .any(crate::projections::projection_event_is_eligible),
                }
        };
        use crate::projections::ProjectionKind;
        let behind = [
            behind(notes, ProjectionKind::Notes),
            behind(graph, ProjectionKind::Graph),
        ];
        let resume_basis = (!gaps.for_kind(&ProjectionKind::Notes).is_empty()
            || !gaps.for_kind(&ProjectionKind::Graph).is_empty())
        .then(|| ledger.current_projection_basis());
        Ok(VerifiedCaptureCoverage {
            coverage,
            transcript_count: ledger.accepted_event_count,
            resume_basis,
            behind,
        })
    }

    /// The transcript stream, with a failure classed for a typed command error.
    pub(crate) fn read_transcript_stream_classified(
        &self,
        session_id: &str,
    ) -> Result<canonical_reader::StrictCanonicalRead<TranscriptEvent>, ArtifactReadError> {
        let path = self
            .resolve_transcript_events_path(session_id)
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Io, detail))?;
        Ok(canonical_reader::load_transcript_revisions(
            &path, session_id,
        )?)
    }

    /// The speaker stream, with a failure classed for a typed command error.
    pub(crate) fn read_speaker_stream_classified(
        &self,
        session_id: &str,
    ) -> Result<
        canonical_reader::StrictCanonicalRead<speaker_log::CompatibleSpeakerRevisionRecord>,
        ArtifactReadError,
    > {
        let path = self
            .resolve_diarization_events_path(session_id)
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Io, detail))?;
        Ok(canonical_reader::load_speaker_revisions(&path, session_id)?)
    }

    /// The materialized notes cache, with a failure classed.
    pub(crate) fn read_materialized_notes_classified(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedNotes>, ArtifactReadError> {
        let path = self
            .resolve_notes_path(session_id)
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Io, detail))?;
        artifact_read::read_snapshot(&path)
    }

    /// The materialized graph cache, with a failure classed.
    pub(crate) fn read_materialized_graph_classified(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedGraph>, ArtifactReadError> {
        let path = self
            .resolve_materialized_graph_path(session_id)
            .map_err(|detail| ArtifactReadError::new(ArtifactReadFault::Io, detail))?;
        artifact_read::read_snapshot(&path)
    }

    pub(crate) fn load_projection_patch_stream(
        &self,
        session_id: &str,
    ) -> Result<canonical_reader::StrictCanonicalRead<ProjectionPatch>, String> {
        canonical_reader::load_projection_patches(
            &self.resolve_projection_events_path(session_id)?,
            session_id,
        )
        .map_err(|error| error.to_string())
    }

    pub(crate) fn load_data_movement_event_stream(
        &self,
        session_id: &str,
    ) -> Result<canonical_reader::StrictCanonicalRead<DataMovementEvent>, String> {
        canonical_reader::load_data_movement_events(
            &self.resolve_data_movement_ledger_path(session_id)?,
            session_id,
        )
        .map_err(|error| error.to_string())
    }

    fn sessions_index_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => Ok(self.data_root()?.join("sessions.json")),
            None => crate::user_data::sessions_index_path(),
        }
    }

    fn transcripts_dir_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => {
                let path = self.data_root()?.join("transcripts");
                ensure_dir(&path)?;
                Ok(path)
            }
            None => crate::user_data::transcripts_dir(),
        }
    }

    fn projections_dir_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => {
                let path = self.data_root()?.join("projections");
                ensure_dir(&path)?;
                Ok(path)
            }
            None => crate::user_data::projections_dir(),
        }
    }

    fn graphs_dir_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => {
                let path = self.data_root()?.join("graphs");
                ensure_dir(&path)?;
                Ok(path)
            }
            None => crate::user_data::graphs_dir(),
        }
    }

    fn notes_dir_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => {
                let path = self.data_root()?.join("notes");
                ensure_dir(&path)?;
                Ok(path)
            }
            None => crate::user_data::notes_dir(),
        }
    }

    fn promotions_dir_path(&self) -> Result<PathBuf, String> {
        let path = self.data_root()?.join("promotions");
        ensure_dir(&path)?;
        Ok(path)
    }

    fn live_assist_dir_path(&self) -> Result<PathBuf, String> {
        let path = self.data_root()?.join("live_assist");
        ensure_dir(&path)?;
        Ok(path)
    }

    fn transcript_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .transcripts_dir_path()?
            .join(format!("{session_id}.jsonl")))
    }

    fn transcript_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .transcripts_dir_path()?
            .join(format!("{session_id}.events.jsonl")))
    }

    fn diarization_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .transcripts_dir_path()?
            .join(format!("{session_id}.speaker.jsonl")))
    }

    fn ledgers_dir_path(&self) -> Result<PathBuf, String> {
        match self.explicit_root() {
            Some(_) => {
                let path = self.data_root()?.join("ledgers");
                ensure_dir(&path)?;
                Ok(path)
            }
            None => crate::user_data::ledgers_dir(),
        }
    }

    fn data_movement_ledger_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .ledgers_dir_path()?
            .join(format!("{session_id}.movements.jsonl")))
    }

    fn projection_events_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .projections_dir_path()?
            .join(format!("{session_id}.events.jsonl")))
    }

    fn graph_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self.graphs_dir_path()?.join(format!("{session_id}.json")))
    }

    fn materialized_graph_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .graphs_dir_path()?
            .join(format!("{session_id}.materialized.json")))
    }

    fn notes_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self.notes_dir_path()?.join(format!("{session_id}.json")))
    }

    fn live_assist_audit_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .live_assist_dir_path()?
            .join(format!("{session_id}.jsonl")))
    }

    fn live_assist_current_path(&self, session_id: &str) -> Result<PathBuf, String> {
        crate::sessions::validate_session_id(session_id)?;
        Ok(self
            .live_assist_dir_path()?
            .join(format!("{session_id}.current.json")))
    }

    fn promotion_events_path(&self) -> Result<PathBuf, String> {
        Ok(self.promotions_dir_path()?.join("promotion_events.jsonl"))
    }

    fn promotion_drafts_path(&self) -> Result<PathBuf, String> {
        Ok(self.promotions_dir_path()?.join("promotion_drafts.jsonl"))
    }

    fn promotion_revocations_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("promotion_revocations.jsonl"))
    }

    fn redaction_snapshots_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("redaction_snapshots.jsonl"))
    }

    fn org_knowledge_audit_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("org_knowledge_items.jsonl"))
    }

    fn org_knowledge_current_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("org_knowledge_items.current.json"))
    }

    fn promotion_sync_audit_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("promotion_sync_states.jsonl"))
    }

    fn promotion_sync_current_path(&self) -> Result<PathBuf, String> {
        Ok(self
            .promotions_dir_path()?
            .join("promotion_sync_states.current.json"))
    }

    fn default_artifact_descriptors(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionArtifactDescriptor>, String> {
        let mut artifacts = Vec::new();
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::LegacyTranscript,
            "Legacy transcript JSONL",
            self.transcript_path(session_id)?,
        );
        let transcript_events = self.transcript_events_path(session_id)?;
        for path in canonical_log::transcript_recovery_artifacts(&transcript_events)
            .map_err(|error| format!("transcript recovery inventory: {:?}", error.kind()))?
        {
            push_unique_file_artifact(
                &mut artifacts,
                SessionArtifactKind::TranscriptEvents,
                "Transcript recovery artifact",
                path,
            );
        }
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::TranscriptEvents,
            "Transcript revision event log",
            transcript_events,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::DiarizationEvents,
            "Diarization span revision event log",
            self.diarization_events_path(session_id)?,
        );
        for path in speaker_log::legacy_quarantines(&self.diarization_events_path(session_id)?)? {
            push_unique_file_artifact(
                &mut artifacts,
                SessionArtifactKind::DiarizationEvents,
                "Quarantined speaker log tail",
                path,
            );
        }
        let projection_events = self.projection_events_path(session_id)?;
        for path in canonical_log::transcript_recovery_artifacts(&projection_events)
            .map_err(|error| format!("projection recovery inventory: {:?}", error.kind()))?
        {
            push_unique_file_artifact(
                &mut artifacts,
                SessionArtifactKind::ProjectionEvents,
                "Projection recovery artifact",
                path,
            );
        }
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::ProjectionEvents,
            "Projection patch event log",
            projection_events,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::MaterializedNotes,
            "Materialized notes snapshot",
            self.notes_path(session_id)?,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::LegacyGraph,
            "Legacy temporal graph snapshot",
            self.graph_path(session_id)?,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::MaterializedGraph,
            "Materialized projection graph snapshot",
            self.materialized_graph_path(session_id)?,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::LiveAssistAudit,
            "Live assist audit log",
            self.live_assist_audit_path(session_id)?,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::LiveAssistCurrent,
            "Live assist current snapshot",
            self.live_assist_current_path(session_id)?,
        );
        push_unique_file_artifact(
            &mut artifacts,
            SessionArtifactKind::DataMovementLedger,
            "Session data-movement ledger",
            self.data_movement_ledger_path(session_id)?,
        );
        Ok(artifacts)
    }

    fn register_session_in_root(&self, session_id: &str) -> Result<(), String> {
        crate::sessions::validate_session_id(session_id)?;
        let index_path = self.sessions_index_path()?;
        let mut index = load_session_index_from_path(&index_path)?;
        for entry in index.iter_mut() {
            if entry.status == "active" && entry.id != session_id {
                entry.status = "crashed".into();
                entry.ended_at.get_or_insert_with(now_millis);
            }
        }

        self.transcripts_dir_path()?;
        self.graphs_dir_path()?;
        index.insert(
            0,
            SessionMetadata {
                id: session_id.to_string(),
                title: None,
                created_at: now_millis(),
                ended_at: None,
                duration_seconds: None,
                status: "active".to_string(),
                segment_count: 0,
                speaker_count: 0,
                entity_count: 0,
                transcript_path: String::new(),
                graph_path: String::new(),
                deleted: false,
                deleted_at: None,
            },
        );
        save_session_index_to_path(&index_path, &index)
    }

    fn update_session_stats_in_root(
        &self,
        session_id: &str,
        segment_count: u64,
        speaker_count: u64,
        entity_count: u64,
    ) -> Result<(), String> {
        let index_path = self.sessions_index_path()?;
        let mut index = load_session_index_from_path(&index_path)?;
        if let Some(entry) = index.iter_mut().find(|entry| entry.id == session_id) {
            entry.segment_count = segment_count;
            entry.speaker_count = speaker_count;
            entry.entity_count = entity_count;
        }
        save_session_index_to_path(&index_path, &index)
    }

    fn finalize_session_in_root(&self, session_id: &str) -> Result<(), String> {
        let index_path = self.sessions_index_path()?;
        let mut index = load_session_index_from_path(&index_path)?;
        if let Some(entry) = index.iter_mut().find(|entry| entry.id == session_id) {
            entry.status = "complete".into();
            let end = now_millis();
            entry.ended_at = Some(end);
            entry.duration_seconds = Some(end.saturating_sub(entry.created_at) / 1000);
        }
        save_session_index_to_path(&index_path, &index)
    }
}

impl LocalMemoryRepository for FileMemoryRepository {
    fn load_session_index(&self) -> Result<Vec<SessionMetadata>, String> {
        match self.explicit_root() {
            Some(_) => load_session_index_from_path(&self.sessions_index_path()?),
            None => {
                self.resolve_data_root()?;
                Ok(crate::sessions::load_index())
            }
        }
    }

    fn find_session(&self, session_id: &str) -> Result<Option<SessionMetadata>, String> {
        match self.explicit_root() {
            Some(_) => Ok(self
                .load_session_index()?
                .into_iter()
                .find(|entry| entry.id == session_id)),
            None => {
                self.resolve_data_root()?;
                Ok(crate::sessions::find_session(session_id))
            }
        }
    }

    fn register_session(&self, session_id: &str) -> Result<(), String> {
        match self.explicit_root() {
            Some(_) => self.register_session_in_root(session_id),
            None => crate::sessions::register_session(session_id),
        }
    }

    fn update_session_stats(
        &self,
        session_id: &str,
        segment_count: u64,
        speaker_count: u64,
        entity_count: u64,
    ) -> Result<(), String> {
        match self.explicit_root() {
            Some(_) => self.update_session_stats_in_root(
                session_id,
                segment_count,
                speaker_count,
                entity_count,
            ),
            None => crate::sessions::update_stats(
                session_id,
                segment_count,
                speaker_count,
                entity_count,
            ),
        }
    }

    fn finalize_session(&self, session_id: &str) -> Result<(), String> {
        match self.explicit_root() {
            Some(_) => self.finalize_session_in_root(session_id),
            None => crate::sessions::finalize_session(session_id),
        }
    }

    fn session_artifacts(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionArtifactDescriptor>, String> {
        match self.explicit_root() {
            Some(_) => {
                let root = self.resolve_data_root()?;
                let entry = load_session_index_from_path(&root.join("sessions.json"))?
                    .into_iter()
                    .find(|entry| entry.id == session_id);
                let (transcript, graph) = crate::sessions::resolve_indexed_session_paths(
                    &root,
                    session_id,
                    entry.as_ref(),
                )?;
                let mut artifacts = Vec::new();
                if entry.is_some() {
                    push_unique_file_artifact(
                        &mut artifacts,
                        SessionArtifactKind::LegacyTranscript,
                        "Indexed transcript artifact",
                        transcript,
                    );
                    push_unique_file_artifact(
                        &mut artifacts,
                        SessionArtifactKind::LegacyGraph,
                        "Indexed graph artifact",
                        graph,
                    );
                }
                for artifact in self.default_artifact_descriptors(session_id)? {
                    if let SessionArtifactStorage::File { path } = &artifact.storage {
                        push_unique_file_artifact(
                            &mut artifacts,
                            artifact.kind.clone(),
                            artifact.label.clone(),
                            path.clone(),
                        );
                    }
                }
                Ok(artifacts)
            }
            None => Ok(
                crate::sessions::session_artifact_paths_for_id_resolve_only(session_id)?
                    .into_iter()
                    .map(|path| {
                        SessionArtifactDescriptor::file(
                            SessionArtifactKind::RepositoryRecord,
                            "User data file artifact",
                            path,
                        )
                    })
                    .collect(),
            ),
        }
    }

    fn delete_session_artifacts(
        &self,
        session_id: &str,
    ) -> Result<SessionArtifactDeleteReport, String> {
        let _locks =
            lock_session_stream_for_removal(&self.resolve_transcript_events_path(session_id)?)?;
        let _projection_locks =
            lock_session_stream_for_removal(&self.resolve_projection_events_path(session_id)?)?;
        let paths = self.session_artifact_paths(session_id)?;
        crate::sessions::validate_artifact_removal_paths(&self.resolve_data_root()?, &paths)?;
        Ok(remove_repository_files(session_id, paths))
    }

    fn transcript_commit_path(
        &self,
        session_id: &str,
    ) -> Result<PathBuf, canonical_log::TranscriptCommitError> {
        self.commit_path(session_id, "transcripts")
    }
    fn append_transcript_event(
        &self,
        session_id: &str,
        event: &TranscriptEvent,
    ) -> Result<(), String> {
        canonical_log::commit_transcript(
            &self.transcript_commit_path(session_id)?,
            session_id,
            event,
        )
        .map(|_| ())
        .map_err(String::from)
    }

    fn load_transcript_events(&self, session_id: &str) -> Result<Vec<TranscriptEvent>, String> {
        self.load_transcript_event_stream(session_id)
            .map(canonical_reader::StrictCanonicalRead::into_payloads)
    }

    fn projection_commit_path(
        &self,
        session_id: &str,
    ) -> Result<PathBuf, canonical_log::TranscriptCommitError> {
        self.commit_path(session_id, "projections")
    }

    fn append_projection_patch(
        &self,
        session_id: &str,
        patch: &ProjectionPatch,
    ) -> Result<(), String> {
        let commit = || {
            let storage = canonical_log::PreparedProjectionStorage::open(
                &self.projection_commit_path(session_id)?,
                session_id,
            )?;
            storage.commit_after(patch, None)
        };
        commit().map(|_| ()).map_err(String::from)
    }
    fn load_projection_patches(&self, session_id: &str) -> Result<Vec<ProjectionPatch>, String> {
        self.load_projection_patch_stream(session_id)
            .map(canonical_reader::StrictCanonicalRead::into_payloads)
    }

    fn append_diarization_span_revision(
        &self,
        session_id: &str,
        revision: &DiarizationSpanRevision,
    ) -> Result<(), String> {
        speaker_log::append(
            &self.diarization_events_path(session_id)?,
            session_id,
            speaker_log::SpeakerWrite::SpanRevision { revision },
        )
    }

    fn load_diarization_span_revisions(
        &self,
        session_id: &str,
    ) -> Result<Vec<DiarizationSpanRevision>, String> {
        Ok(self
            .load_speaker_revision_stream(session_id)?
            .speaker_history(session_id)?
            .unwrap_or_default())
    }

    fn replay_projection_state(
        &self,
        session_id: &str,
    ) -> Result<HistoricalProjectionReplay, String> {
        let (history, _) = self.read_projection_history(session_id, false)?;
        let transcript = self.load_transcript_event_stream(session_id)?;
        history.verify_source("transcript_revisions", transcript.records())?;
        let transcript_events = transcript.into_payloads();
        let speakers = self.load_speaker_revision_stream(session_id)?;
        history.verify_source("speaker_revisions", speakers.records())?;
        let speaker_events = speakers.speaker_history(session_id)?;
        let ledger = TranscriptLedger::replay_source_prefix(session_id, &transcript_events)
            .map_err(|_| "Projection transcript basis invalid".to_string())?;
        let mut replay = MaterializedProjectionState::replay_accepted_patches_with_history(
            session_id,
            transcript_events,
            speaker_events,
            history.patches.clone(),
        )
        .map_err(|_| "Projection replay failed".to_string())?;
        if replay.validation.invalid_patch_count == 0 {
            history.bind(&ledger, &mut replay.state);
        }
        Ok(replay)
    }

    fn append_data_movement_event(
        &self,
        session_id: &str,
        event: &DataMovementEvent,
    ) -> Result<(), String> {
        #[cfg(test)]
        if let Some(attempt) = DATA_MOVEMENT_APPEND_ATTEMPT.get() {
            attempt.notify_one();
        }
        let _append_guard = DATA_MOVEMENT_APPEND_LOCK
            .lock()
            .map_err(|error| format!("data movement append lock poisoned: {error}"))?;
        append_jsonl(
            event,
            &self.data_movement_ledger_path(session_id)?,
            "data movement event",
        )
    }

    fn load_data_movement_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<DataMovementEvent>, String> {
        self.load_data_movement_event_stream(session_id)
            .map(canonical_reader::StrictCanonicalRead::into_payloads)
    }

    fn save_materialized_notes(
        &self,
        session_id: &str,
        notes: &MaterializedNotes,
    ) -> Result<(), String> {
        match self.explicit_root() {
            Some(_) => save_json(notes, &self.notes_path(session_id)?),
            None => save_materialized_notes(session_id, notes),
        }
    }

    fn load_materialized_notes(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedNotes>, String> {
        let path = self.resolve_notes_path(session_id)?;
        if path.exists() {
            load_json(&path).map(Some)
        } else {
            Ok(None)
        }
    }

    fn save_materialized_graph(
        &self,
        session_id: &str,
        graph: &MaterializedGraph,
    ) -> Result<(), String> {
        match self.explicit_root() {
            Some(_) => save_json(graph, &self.materialized_graph_path(session_id)?),
            None => save_materialized_graph(session_id, graph),
        }
    }

    fn load_materialized_graph(
        &self,
        session_id: &str,
    ) -> Result<Option<MaterializedGraph>, String> {
        let path = self.resolve_materialized_graph_path(session_id)?;
        if path.exists() {
            load_json(&path).map(Some)
        } else {
            Ok(None)
        }
    }

    fn upsert_live_assist_card(
        &self,
        session_id: &str,
        card: &LiveAssistCardRecord,
    ) -> Result<(), String> {
        validate_live_assist_card(session_id, card)?;
        let _write_guard = live_assist_write_guard(&card.proposal.id);
        self.write_live_assist_card(session_id, card)
    }

    fn load_live_assist_card_audit(
        &self,
        session_id: &str,
    ) -> Result<Vec<LiveAssistCardRecord>, String> {
        load_jsonl(&self.resolve_live_assist_audit_path(session_id)?)
    }

    fn load_live_assist_cards(
        &self,
        session_id: &str,
    ) -> Result<Vec<LiveAssistCardRecord>, String> {
        load_json_array_or_empty(&self.resolve_live_assist_current_path(session_id)?)
    }

    fn append_promotion_event(&self, event: &PromotionEvent) -> Result<(), String> {
        event
            .validate()
            .map_err(|error| format!("Invalid promotion event {}: {error:?}", event.id))?;
        append_jsonl(event, &self.promotion_events_path()?, "promotion event")
    }

    fn load_promotion_events(&self) -> Result<Vec<PromotionEvent>, String> {
        load_jsonl(&self.promotion_events_path()?)
    }

    fn append_promotion_draft(&self, draft: &PromotionDraft) -> Result<(), String> {
        draft
            .validate()
            .map_err(|error| format!("Invalid promotion draft {}: {error:?}", draft.id))?;
        append_jsonl(draft, &self.promotion_drafts_path()?, "promotion draft")
    }

    fn load_promotion_drafts(&self) -> Result<Vec<PromotionDraft>, String> {
        load_jsonl(&self.promotion_drafts_path()?)
    }

    fn append_promotion_revocation_request(
        &self,
        request: &PromotionRevocationRequest,
    ) -> Result<(), String> {
        request.validate().map_err(|error| {
            format!(
                "Invalid promotion revocation request {}: {error:?}",
                request.id
            )
        })?;
        append_jsonl(
            request,
            &self.promotion_revocations_path()?,
            "promotion revocation request",
        )
    }

    fn load_promotion_revocation_requests(
        &self,
    ) -> Result<Vec<PromotionRevocationRequest>, String> {
        load_jsonl(&self.promotion_revocations_path()?)
    }

    fn append_redaction_snapshot(&self, snapshot: &RedactionSnapshot) -> Result<(), String> {
        snapshot
            .validate()
            .map_err(|error| format!("Invalid redaction snapshot {}: {error:?}", snapshot.id))?;
        append_jsonl(
            snapshot,
            &self.redaction_snapshots_path()?,
            "redaction snapshot",
        )
    }

    fn load_redaction_snapshots(&self) -> Result<Vec<RedactionSnapshot>, String> {
        load_jsonl(&self.redaction_snapshots_path()?)
    }

    fn upsert_org_knowledge_item(&self, item: &OrgKnowledgeItem) -> Result<(), String> {
        item.validate()
            .map_err(|error| format!("Invalid org knowledge item {}: {error:?}", item.id))?;
        ensure_org_visible_record_is_safe(item)?;

        let current_path = self.org_knowledge_current_path()?;
        let mut current: Vec<OrgKnowledgeItem> = load_json_array_or_empty(&current_path)?;
        if let Some(existing) = current.iter().find(|existing| existing.id == item.id) {
            let source_changed = existing.source_local_object_fingerprint
                != item.source_local_object_fingerprint
                || existing.source_promotion_event_id != item.source_promotion_event_id;
            if matches!(
                (&existing.state, &item.state),
                (OrgKnowledgeState::Active, OrgKnowledgeState::Active)
            ) && source_changed
                && matches!(&item.conflict_state, PromotionConflictState::None)
            {
                return Err(format!(
                    "Org knowledge item {} source changed without conflict/review state; create a new promotion draft",
                    item.id
                ));
            }
        }

        append_jsonl(
            item,
            &self.org_knowledge_audit_path()?,
            "org knowledge item",
        )?;

        if let Some(existing) = current.iter_mut().find(|existing| existing.id == item.id) {
            *existing = item.clone();
        } else {
            current.push(item.clone());
        }
        current.sort_by(|a, b| a.id.cmp(&b.id));
        save_json(&current, &current_path)
    }

    fn load_org_knowledge_items(&self) -> Result<Vec<OrgKnowledgeItem>, String> {
        load_json_array_or_empty(&self.org_knowledge_current_path()?)
    }

    fn load_org_knowledge_item_audit(&self) -> Result<Vec<OrgKnowledgeItem>, String> {
        load_jsonl(&self.org_knowledge_audit_path()?)
    }

    fn upsert_promotion_sync_state(&self, state: &PromotionSyncState) -> Result<(), String> {
        state.validate().map_err(|error| {
            format!(
                "Invalid promotion sync state {}: {error:?}",
                state.promotion_event_id
            )
        })?;
        append_jsonl(
            state,
            &self.promotion_sync_audit_path()?,
            "promotion sync state",
        )?;

        let current_path = self.promotion_sync_current_path()?;
        let mut current: Vec<PromotionSyncState> = load_json_array_or_empty(&current_path)?;
        if let Some(existing) = current.iter_mut().find(|existing| {
            existing.promotion_event_id == state.promotion_event_id
                && existing.target_kind == state.target_kind
        }) {
            *existing = state.clone();
        } else {
            current.push(state.clone());
        }
        current.sort_by(|a, b| {
            a.promotion_event_id
                .cmp(&b.promotion_event_id)
                .then(format!("{:?}", a.target_kind).cmp(&format!("{:?}", b.target_kind)))
        });
        save_json(&current, &current_path)
    }

    fn load_promotion_sync_states(&self) -> Result<Vec<PromotionSyncState>, String> {
        load_json_array_or_empty(&self.promotion_sync_current_path()?)
    }

    fn load_promotion_sync_state_audit(&self) -> Result<Vec<PromotionSyncState>, String> {
        load_jsonl(&self.promotion_sync_audit_path()?)
    }

    fn revoke_org_knowledge_item(
        &self,
        item: &OrgKnowledgeItem,
        sync_state: Option<&PromotionSyncState>,
    ) -> Result<(), String> {
        if !matches!(
            &item.state,
            OrgKnowledgeState::Retracted
                | OrgKnowledgeState::Deleted
                | OrgKnowledgeState::RetentionExpired
                | OrgKnowledgeState::PurgePending
                | OrgKnowledgeState::Purged
        ) {
            return Err(format!(
                "Org knowledge item {} revocation must use a terminal/retracted state",
                item.id
            ));
        }
        if item.deleted_at_ms.is_none() {
            return Err(format!(
                "Org knowledge item {} revocation requires deleted_at_ms",
                item.id
            ));
        }
        if item
            .delete_reason
            .as_deref()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            return Err(format!(
                "Org knowledge item {} revocation requires delete_reason",
                item.id
            ));
        }
        self.upsert_org_knowledge_item(item)?;
        if let Some(sync_state) = sync_state {
            if !matches!(&sync_state.status, PromotionSyncStatus::Revoked) {
                return Err(format!(
                    "Promotion sync state {} revocation must use revoked status",
                    sync_state.promotion_event_id
                ));
            }
            self.upsert_promotion_sync_state(sync_state)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Async transcript writer (channel-based)
// ---------------------------------------------------------------------------

/// Messages sent to the transcript writer thread.
pub enum TranscriptWriteMsg {
    /// Append a transcript segment as a JSON line.
    Append(TranscriptSegment),
    /// Acknowledge all preceding rows after draining the user-space buffer.
    Flush(mpsc::Sender<bool>),
    /// Flush the queued prefix and each subsequent row while publishers drain.
    BeginExit(mpsc::Sender<bool>),
    /// Flush the writer and shut down.
    Shutdown,
}

/// Messages sent to the transcript event writer thread.
// Channel message enum: boxing the large `Append` variant would ripple
// through every send and match site for negligible benefit.
#[allow(clippy::large_enum_variant)]
pub(crate) enum TranscriptEventWriteMsg {
    #[cfg(test)]
    PauseAfterFault(
        fn(),
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
        mpsc::Receiver<()>,
    ),
    #[cfg(test)]
    GroupCounts(mpsc::Sender<Result<(usize, usize), canonical_log::TranscriptCommitError>>),
    Live(TranscriptEvent, Arc<Mutex<TranscriptLedger>>, LiveReply),
    /// Append a framed revision and return its durability receipt.
    Append(
        TranscriptEvent,
        Option<u64>,
        mpsc::Sender<
            Result<canonical_log::TranscriptReceipt, canonical_log::TranscriptCommitError>,
        >,
    ),
    /// Flush the writer and shut down.
    Shutdown,
}

impl TranscriptEventWriteMsg {
    fn suppress_unqueued_publication(&mut self) {
        // A refused send is reported by its caller. No late receipt is owed.
        if let Self::Live(_, _, reply) = self {
            reply.suppress_unqueued_publication();
        }
    }
}

/// Messages sent to the projection event writer thread.
pub(crate) enum ProjectionEventWriteMsg {
    #[cfg(test)]
    FailSync,
    #[cfg(test)]
    DiskFull,

    /// Validate and materialize this patch on its canonical receipt.
    Apply(Box<crate::state::ProjectionApplyCommand>),
    #[cfg(test)]
    Append(Box<ProjectionPatch>, mpsc::Sender<ProjectionCommitResult>),
    /// Flush the writer and shut down.
    Shutdown,
}

/// Poll interval for the writer's `recv_timeout`. Small enough that shutdown
/// latency is ~tens of ms on an idle channel, large enough that we don't burn
/// CPU when no segments are arriving.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Queue polling stays responsive to shutdown while a failing storage device rests.
struct RecoveryBackoff {
    delay: std::time::Duration,
    next: std::time::Instant,
}

impl RecoveryBackoff {
    const INITIAL: std::time::Duration = std::time::Duration::from_millis(100);

    fn new() -> Self {
        Self {
            delay: Self::INITIAL,
            next: std::time::Instant::now(),
        }
    }

    fn record(&mut self, now: std::time::Instant, resolved: bool) {
        self.delay = if resolved {
            Self::INITIAL
        } else {
            (self.delay * 2).min(std::time::Duration::from_secs(5))
        };
        self.next = now + self.delay;
    }
}

/// Maximum queued transcript/projection events per durable event writer.
///
/// The policy is drop-new-on-full: producers never block the ASR/projection
/// runtime, queue pressure is surfaced through a redacted event, and the writer
/// drains whatever was already accepted on shutdown.
const EVENT_WRITER_QUEUE_CAPACITY: usize = 2048;

fn emit_event_writer_queue_pressure(
    writer: &'static str,
    is_backpressured: bool,
    queue_capacity: usize,
    dropped_count: u64,
) {
    if let Some(app) = app_handle() {
        crate::events::emit_or_log(
            app,
            crate::events::PERSISTENCE_QUEUE_BACKPRESSURE,
            PersistenceQueueBackpressurePayload {
                writer: writer.to_string(),
                is_backpressured,
                queue_capacity,
                dropped_count,
            },
        );
    } else {
        log::warn!(
            "Persistence queue pressure event suppressed; no AppHandle registered writer={} backpressured={} dropped_count={}",
            writer,
            is_backpressured,
            dropped_count
        );
    }
}

fn note_event_writer_enqueue_success(
    writer: &'static str,
    queue_capacity: usize,
    dropped_count: &AtomicU64,
    queue_full_active: &AtomicBool,
) {
    if queue_full_active.swap(false, Ordering::SeqCst) {
        emit_event_writer_queue_pressure(
            writer,
            false,
            queue_capacity,
            dropped_count.load(Ordering::SeqCst),
        );
    }
}

fn note_event_writer_queue_full(
    writer: &'static str,
    queue_capacity: usize,
    dropped_count: &AtomicU64,
    queue_full_active: &AtomicBool,
) {
    let dropped = dropped_count.fetch_add(1, Ordering::SeqCst) + 1;
    log::warn!(
        "Persistence event writer queue full; dropping new event writer={} capacity={} dropped_count={}",
        writer,
        queue_capacity,
        dropped
    );
    if !queue_full_active.swap(true, Ordering::SeqCst) {
        emit_event_writer_queue_pressure(writer, true, queue_capacity, dropped);
    }
}

fn note_event_writer_disconnected(writer: &'static str) {
    log::warn!(
        "Persistence event writer queue disconnected writer={}",
        writer
    );
}

fn write_segment(
    writer: &mut BufWriter<fs::File>,
    segment: &TranscriptSegment,
    file_path: &Path,
    flush_each_row: bool,
) -> bool {
    let Ok(json) = serde_json::to_string(segment) else {
        log::warn!("transcript_writer.serialize_failed");
        return false;
    };
    if let Err(error) = writeln!(writer, "{json}") {
        io::handle_write_error(app_handle(), file_path, 0, json.len() as u64 + 1, &error);
        return false;
    }
    !flush_each_row || flush_flat_buffer(writer, file_path)
}

fn acknowledge_flush(
    writer: &mut BufWriter<fs::File>,
    path: &Path,
    rows_ok: &mut bool,
    reply: mpsc::Sender<bool>,
) {
    let flushed = flush_flat_buffer(writer, path);
    let _ = reply.send(std::mem::replace(rows_ok, true) && flushed);
}

fn flush_flat_buffer(writer: &mut BufWriter<fs::File>, path: &Path) -> bool {
    writer
        .flush()
        .inspect_err(|error| io::handle_write_error(app_handle(), path, 0, 0, error))
        .is_ok()
}

/// Drain any buffered messages after shutdown is requested, so segments that
/// were already in the channel when `shutdown_requested` flipped still land on
/// disk. Stops at the first `Shutdown` message or when the channel empties.
fn drain_remaining(
    rx: &mpsc::Receiver<TranscriptWriteMsg>,
    writer: &mut BufWriter<fs::File>,
    file_path: &Path,
    rows_ok: bool,
    mut flush_each_row: bool,
) -> bool {
    let mut rows_ok = rows_ok;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            TranscriptWriteMsg::Flush(reply) => {
                acknowledge_flush(writer, file_path, &mut rows_ok, reply)
            }
            TranscriptWriteMsg::BeginExit(reply) => {
                flush_each_row = true;
                acknowledge_flush(writer, file_path, &mut rows_ok, reply)
            }
            TranscriptWriteMsg::Append(segment) => {
                rows_ok &= write_segment(writer, &segment, file_path, flush_each_row);
            }
            TranscriptWriteMsg::Shutdown => break,
        }
    }
    rows_ok
}

#[cfg(test)]
pub(crate) type ProjectionCommitResult =
    Result<canonical_log::ProjectionReceipt, canonical_log::TranscriptCommitError>;

fn projection_worker(
    rx: mpsc::Receiver<ProjectionEventWriteMsg>,
    storage: canonical_log::PreparedProjectionStorage,
    shutdown: &AtomicBool,
) -> bool {
    let mut pending: Option<crate::state::PendingProjectionApply> = None;
    let mut retry = RecoveryBackoff::new();
    loop {
        if let Some(in_flight) = pending.as_mut()
            && std::time::Instant::now() >= retry.next
        {
            let resolved = in_flight.resolve(&storage);
            retry.record(std::time::Instant::now(), resolved);
            if resolved {
                pending = None;
            }
        }
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(ProjectionEventWriteMsg::Apply(apply)) => {
                if pending.is_some() {
                    apply.refuse_pending();
                } else {
                    pending = apply.execute(&storage);
                }
            }
            #[cfg(test)]
            Ok(ProjectionEventWriteMsg::FailSync) => canonical_log::simulate_failed_sync(),
            #[cfg(test)]
            Ok(ProjectionEventWriteMsg::DiskFull) => canonical_log::simulate_disk_full(),
            #[cfg(test)]
            Ok(ProjectionEventWriteMsg::Append(patch, reply)) => {
                let result = storage.commit_after(&patch, None);
                let _ = reply.send(result);
            }
            Ok(ProjectionEventWriteMsg::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if shutdown.load(Ordering::SeqCst) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    // The outgoing lane's candidate, reply and model context end here.
    // Its verified canonical patch remains available to historical replay.
    let flushed = pending.is_none() && !storage.has_pending_attempt();
    drop(pending);
    storage.retire_pending();
    flushed
}

/// Open a session writer's append target before its worker thread is spawned.
///
/// A writer handle is a readiness claim used by session rotation. Opening only
/// inside the worker allowed `spawn()` to return `Some` and publish a new
/// session even when the target was unwritable. Synchronous open makes `None`
/// mean the writer is genuinely unavailable.
fn open_session_writer_file(path: &Path) -> Option<fs::File> {
    match fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            if crate::fs_util::try_set_owner_only(path).is_err() {
                log::warn!("transcript_writer.permissions_failed");
            }
            Some(file)
        }
        Err(error) => {
            io::handle_write_error(app_handle(), path, 0, 0, &error);
            log::warn!("transcript_writer.open_failed");
            None
        }
    }
}

fn flush_transcript_writer(writer: &mut impl Write, path: &Path) -> bool {
    let started = std::time::Instant::now();
    let result = writer.flush();
    let elapsed = started.elapsed();
    let outcome = match result {
        Ok(()) => "ok",
        Err(error) => {
            io::handle_write_error(app_handle(), path, 0, 0, &error);
            "error"
        }
    };
    log::info!(
        "transcript_writer.final_flush elapsed_ms={} outcome={outcome}",
        elapsed.as_millis()
    );
    outcome == "ok"
}

/// A generation remains live while any receiver or deferred publication can
/// append a flat row. Projection-only dispatch contexts hold no producer.
#[derive(Default)]
pub(crate) struct TranscriptProducers {
    active: Mutex<std::collections::BTreeMap<crate::events::CaptureId, usize>>,
    drained: std::sync::Condvar,
    // The registry owns one reference. Each final receipt holds another
    // until its display action returns or is discarded.
    final_publications: Arc<()>,
}

pub(crate) struct TranscriptProducer {
    registry: Arc<TranscriptProducers>,
    capture: crate::events::CaptureId,
}

impl TranscriptProducer {
    pub(crate) fn hold_final_publication(&self) -> Arc<()> {
        self.registry.final_publications.clone()
    }
}

impl TranscriptProducers {
    /// After the canonical writer joins, every accepted final has already
    /// acquired its reference before submission.
    pub(crate) fn wait_for_final_publications(&self, deadline: std::time::Instant) -> bool {
        crate::worker_group::wait_until(deadline, || {
            Arc::strong_count(&self.final_publications) == 1
        })
    }

    pub(crate) fn register(
        self: &Arc<Self>,
        capture: crate::events::CaptureId,
    ) -> Arc<TranscriptProducer> {
        *self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(capture)
            .or_default() += 1;
        Arc::new(TranscriptProducer {
            registry: self.clone(),
            capture,
        })
    }

    /// Stop fences its own capture. Process exit fences every remaining producer.
    pub(crate) fn wait_for_drain(
        &self,
        capture: Option<crate::events::CaptureId>,
        timeout: std::time::Duration,
    ) -> bool {
        let busy = |active: &std::collections::BTreeMap<_, _>| match capture {
            Some(id) => active.contains_key(&id),
            None => !active.is_empty(),
        };
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let (active, _) = self
            .drained
            .wait_timeout_while(guard, timeout, |active| busy(active))
            .unwrap_or_else(|e| e.into_inner());
        !busy(&active)
    }
}

impl Drop for TranscriptProducer {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = active.get_mut(&self.capture).expect("registered producer");
        *count -= 1;
        if *count == 0 {
            active.remove(&self.capture);
            self.registry.drained.notify_all();
        }
    }
}

/// Ok(false) means the worker joined but could not confirm persistence.
fn join_writer(
    name: &'static str,
    handle: Option<std::thread::JoinHandle<bool>>,
    timeout: Option<std::time::Duration>,
) -> Result<bool, crate::shutdown::Outcome> {
    use crate::shutdown::Outcome;
    let Some(handle) = handle else {
        return Ok(true);
    };
    let started = std::time::Instant::now();
    // The exit coordinator owns both waits. Its worker must retain the join
    // through the final flush even if the first-pass budget expires.
    let Some(timeout) = timeout else {
        let result = handle.join().map_err(|_| Outcome::Failed);
        log::info!(
            "{name}.shutdown_join elapsed_ms={} joined={}",
            started.elapsed().as_millis(),
            result.is_ok()
        );
        return result;
    };
    let deadline = started + timeout;
    let result = loop {
        if handle.is_finished() {
            break handle.join().map_err(|_| Outcome::Failed);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            crate::worker_group::process_workers().retain_writer(handle);
            break Err(Outcome::Timeout);
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
    };
    log::info!(
        "{name}.shutdown_join elapsed_ms={} timeout_ms={} joined={}",
        started.elapsed().as_millis(),
        timeout.as_millis(),
        result.is_ok()
    );
    result
}

/// Handle to the transcript writer thread.
pub struct TranscriptWriter {
    tx: mpsc::Sender<TranscriptWriteMsg>,
    /// Writer thread handle. Taken by `shutdown_with_timeout` so the caller
    /// can wait on it with a bounded timeout; left as `None` after that.
    /// Drop signals shutdown and transfers the handle to the process worker group.
    handle: Option<std::thread::JoinHandle<bool>>,
    /// Shutdown flag shared with the writer thread. Set by `shutdown()` /
    /// `shutdown_with_timeout()`; the writer's `recv_timeout` poll checks it
    /// each tick and exits promptly even if no `Shutdown` message is drained.
    /// Dropping the `Sender` alone is not enough — if the channel still has
    /// buffered `Append` messages, the writer would keep flushing them before
    /// seeing the hang-up, holding the file handle open. The flag lets the
    /// writer short-circuit after draining what's already queued, so a new
    /// writer on the same file path can't overlap.
    shutdown_requested: Arc<AtomicBool>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static START_WRITER_AFTER: std::cell::Cell<Option<mpsc::Receiver<()>>> = const { std::cell::Cell::new(None) };
}

impl Drop for TranscriptWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.shutdown();
            crate::worker_group::process_workers().retain_writer(handle);
        }
    }
}

impl TranscriptWriter {
    /// Spawn a new transcript writer thread for the given session.
    ///
    /// Returns `None` if the base directory cannot be resolved or created.
    pub fn spawn(session_id: &str) -> Option<Self> {
        let dir = transcripts_dir()?;
        if ensure_dir(&dir).is_err() {
            log::warn!("transcript_writer.directory_unavailable");
            return None;
        }

        let file_path = dir.join(format!("{}.jsonl", session_id));
        let file = open_session_writer_file(&file_path)?;
        let (tx, rx) = mpsc::channel::<TranscriptWriteMsg>();
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let shutdown_flag = shutdown_requested.clone();
        let thread_path = file_path.clone();

        #[cfg(test)]
        let start_after = START_WRITER_AFTER.take();
        let handle = std::thread::Builder::new()
            .name("transcript-writer".to_string())
            .spawn(move || {
                let mut writer = BufWriter::new(file);
                #[cfg(test)]
                if let Some(release) = start_after {
                    release.recv().unwrap();
                }
                let mut rows_ok = true;
                let mut flush_each_row = false;

                // `io::handle_write_error` owns the "first ENOSPC emits, rest
                // log" debounce via the process-wide `STORAGE_FULL_ACTIVE`
                // atomic, so this loop can forward every error through it
                // without its own local flag. The retry command resets the
                // atomic after a successful probe, which in turn lets the
                // *next* real ENOSPC re-emit.
                //
                // Use `recv_timeout` instead of `recv` so we can poll the
                // shutdown flag each tick. Without this, a slow drain of
                // buffered `Append` messages would delay the writer's exit,
                // keeping the file handle open past the point where a new
                // writer (for a rotated session) wants to open the same path.
                'outer: loop {
                    match rx.recv_timeout(POLL_INTERVAL) {
                        Ok(TranscriptWriteMsg::Append(segment)) => {
                            rows_ok &=
                                write_segment(&mut writer, &segment, &thread_path, flush_each_row);
                            // After writing, if shutdown was requested, drain
                            // anything already queued (best-effort) and exit.
                            if shutdown_flag.load(Ordering::SeqCst) {
                                rows_ok = drain_remaining(
                                    &rx,
                                    &mut writer,
                                    &thread_path,
                                    rows_ok,
                                    flush_each_row,
                                );
                                break 'outer;
                            }
                        }
                        Ok(TranscriptWriteMsg::Flush(reply)) => {
                            acknowledge_flush(&mut writer, &thread_path, &mut rows_ok, reply);
                        }
                        Ok(TranscriptWriteMsg::BeginExit(reply)) => {
                            flush_each_row = true;
                            acknowledge_flush(&mut writer, &thread_path, &mut rows_ok, reply);
                        }
                        Ok(TranscriptWriteMsg::Shutdown) => {
                            break 'outer;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if shutdown_flag.load(Ordering::SeqCst) {
                                rows_ok = drain_remaining(
                                    &rx,
                                    &mut writer,
                                    &thread_path,
                                    rows_ok,
                                    flush_each_row,
                                );
                                break 'outer;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break 'outer;
                        }
                    }
                }

                // Final flush on channel close. Instrumented (ag#8):
                // the wall-clock cost of this BufWriter::flush is the
                // dominant term in the rotation shutdown budget. Logging
                // it per-rotation gives us the data we need to tune
                // TRANSCRIPT_WRITER_SHUTDOWN_TIMEOUT against real p99.
                flush_transcript_writer(&mut writer, &thread_path) && rows_ok
            })
            .ok()?;

        Some(Self {
            tx,
            handle: Some(handle),
            shutdown_requested,
        })
    }

    /// Enqueue a transcript segment for writing. Non-blocking.
    pub fn append(&self, segment: &TranscriptSegment) {
        // Best-effort; if the channel is full or closed, we log and move on.
        if self
            .tx
            .send(TranscriptWriteMsg::Append(segment.clone()))
            .is_err()
        {
            log::warn!("transcript_writer.queue_disconnected");
        }
    }

    /// Queue a FIFO barrier without taking the session's writer out of service.
    pub(crate) fn request_flush(&self) -> Option<mpsc::Receiver<bool>> {
        self.flush_barrier(TranscriptWriteMsg::Flush)
    }

    pub(crate) fn begin_exit_flush(&self) -> Option<mpsc::Receiver<bool>> {
        self.flush_barrier(TranscriptWriteMsg::BeginExit)
    }

    fn flush_barrier(
        &self,
        message: fn(mpsc::Sender<bool>) -> TranscriptWriteMsg,
    ) -> Option<mpsc::Receiver<bool>> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(message(tx)).ok()?;
        Some(rx)
    }

    /// Signal the writer to flush and shut down.
    ///
    /// Non-blocking: flips the shutdown flag and sends the `Shutdown` sentinel.
    /// The thread will exit on its own after flushing (and draining anything
    /// already queued). Use [`Self::shutdown_with_timeout`] when the caller
    /// needs bounded assurance that flush completed before moving on.
    ///
    /// Setting the flag before sending the message matters: a slow writer
    /// mid-`Append` checks the flag after the write lands and exits on the
    /// next tick instead of draining the whole queue first.
    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        let _ = self.tx.send(TranscriptWriteMsg::Shutdown);
    }

    /// Signal shutdown and wait (up to `timeout`) for the writer thread to exit.
    ///
    /// Returns `true` if the thread joined within the timeout, `false` if the
    /// wait expired (the process worker group retains the thread until it exits on
    /// its own when the underlying I/O unsticks, or be torn down at process
    /// exit). On `false` the caller should assume some un-flushed segments may
    /// still be in the writer's BufWriter and proceed with spawning a new
    /// writer anyway — the alternative is blocking the rotation IPC
    /// indefinitely on a wedged disk, which is worse than a rare lost tail.
    ///
    /// Implementation note: `JoinHandle::join` is blocking with no timeout
    /// overload in std. We move the handle into a watchdog thread that
    /// performs the join, and signal completion via a `mpsc` channel so the
    /// calling thread can `recv_timeout`. On timeout the watchdog is itself
    /// leaked — the JoinHandle inside it prevents the writer thread from
    /// becoming a true zombie, just an unobserved one.
    pub fn shutdown_with_timeout(self, timeout: std::time::Duration) -> bool {
        self.shutdown_result(Some(timeout)).is_ok()
    }

    pub(crate) fn shutdown_result(
        mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, crate::shutdown::Outcome> {
        self.shutdown();
        join_writer("transcript_writer", self.handle.take(), timeout)
    }
}

pub(crate) type LiveTranscriptResult =
    Result<(bool, canonical_log::TranscriptReceipt), canonical_log::TranscriptCommitError>;

pub(crate) const MAX_TRANSCRIPT_GROUP: usize = 16;
const TRANSCRIPT_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(test)]
thread_local! {
    static LIVE_ACK_BOUND: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(TRANSCRIPT_ACK_TIMEOUT) };
}

#[cfg(test)]
pub(crate) struct TestLiveAckBound(std::time::Duration);

#[cfg(test)]
impl TestLiveAckBound {
    pub(crate) fn set(bound: std::time::Duration) -> Self {
        Self(LIVE_ACK_BOUND.replace(bound))
    }
}

#[cfg(test)]
impl Drop for TestLiveAckBound {
    fn drop(&mut self) {
        LIVE_ACK_BOUND.set(self.0);
    }
}

pub(crate) struct PendingTranscriptReceipt<T> {
    reply: mpsc::Receiver<Result<T, canonical_log::TranscriptCommitError>>,
    deadline: std::time::Instant,
}

impl<T> PendingTranscriptReceipt<T> {
    pub(crate) fn wait(self) -> Result<T, canonical_log::TranscriptCommitError> {
        use canonical_log::TranscriptCommitError as Error;
        self.reply
            .recv_timeout(
                self.deadline
                    .saturating_duration_since(std::time::Instant::now()),
            )
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => Error::AckTimeout,
                mpsc::RecvTimeoutError::Disconnected => Error::ReplyLost,
            })?
    }
}

#[derive(Clone)]
pub(crate) struct TranscriptCommitClient {
    tx: mpsc::SyncSender<TranscriptEventWriteMsg>,
    dropped_event_count: Arc<AtomicU64>,
    queue_full_active: Arc<AtomicBool>,
}

impl TranscriptCommitClient {
    #[cfg(test)]
    pub(crate) fn append_live(
        &self,
        event: &TranscriptEvent,
        ledger: Arc<Mutex<TranscriptLedger>>,
    ) -> LiveTranscriptResult {
        self.submit_live(event, ledger)?.wait()
    }

    #[cfg(test)]
    pub(crate) fn submit_live(
        &self,
        event: &TranscriptEvent,
        ledger: Arc<Mutex<TranscriptLedger>>,
    ) -> Result<PendingLiveTranscript, canonical_log::TranscriptCommitError> {
        self.submit_live_observed(event, ledger, TRANSCRIPT_ACK_TIMEOUT, None)
    }

    pub(crate) fn submit_live_with_publication(
        &self,
        event: &TranscriptEvent,
        ledger: Arc<Mutex<TranscriptLedger>>,
        publication: live_receipt::LatePublication,
    ) -> Result<PendingLiveTranscript, canonical_log::TranscriptCommitError> {
        #[cfg(not(test))]
        let timeout = TRANSCRIPT_ACK_TIMEOUT;
        #[cfg(test)]
        let timeout = LIVE_ACK_BOUND.get();
        self.submit_live_observed(event, ledger, timeout, Some(publication))
    }

    pub(crate) fn submit_live_observed(
        &self,
        event: &TranscriptEvent,
        ledger: Arc<Mutex<TranscriptLedger>>,
        timeout: std::time::Duration,
        publication: Option<live_receipt::LatePublication>,
    ) -> Result<PendingLiveTranscript, canonical_log::TranscriptCommitError> {
        let (reply, ticket) = live_receipt::channel(timeout, publication);
        self.send(TranscriptEventWriteMsg::Live(event.clone(), ledger, reply))?;
        Ok(ticket)
    }

    fn request<T>(
        &self,
        message: impl FnOnce(
            mpsc::Sender<Result<T, canonical_log::TranscriptCommitError>>,
        ) -> TranscriptEventWriteMsg,
    ) -> Result<T, canonical_log::TranscriptCommitError> {
        self.request_with_timeout(TRANSCRIPT_ACK_TIMEOUT, message)
    }

    fn request_with_timeout<T>(
        &self,
        timeout: std::time::Duration,
        message: impl FnOnce(
            mpsc::Sender<Result<T, canonical_log::TranscriptCommitError>>,
        ) -> TranscriptEventWriteMsg,
    ) -> Result<T, canonical_log::TranscriptCommitError> {
        self.enqueue(timeout, message)?.wait()
    }

    fn enqueue<T>(
        &self,
        timeout: std::time::Duration,
        message: impl FnOnce(
            mpsc::Sender<Result<T, canonical_log::TranscriptCommitError>>,
        ) -> TranscriptEventWriteMsg,
    ) -> Result<PendingTranscriptReceipt<T>, canonical_log::TranscriptCommitError> {
        let (reply, ack) = mpsc::channel();
        self.send(message(reply))?;
        Ok(PendingTranscriptReceipt {
            reply: ack,
            deadline: std::time::Instant::now() + timeout,
        })
    }

    fn send(
        &self,
        message: TranscriptEventWriteMsg,
    ) -> Result<(), canonical_log::TranscriptCommitError> {
        use canonical_log::TranscriptCommitError as Error;
        match self.tx.try_send(message) {
            Ok(()) => {
                note_event_writer_enqueue_success(
                    "transcript_event",
                    EVENT_WRITER_QUEUE_CAPACITY,
                    &self.dropped_event_count,
                    &self.queue_full_active,
                );
                Ok(())
            }
            Err(mpsc::TrySendError::Full(mut message)) => {
                message.suppress_unqueued_publication();
                note_event_writer_queue_full(
                    "transcript_event",
                    EVENT_WRITER_QUEUE_CAPACITY,
                    &self.dropped_event_count,
                    &self.queue_full_active,
                );
                Err(Error::QueueFull)
            }
            Err(mpsc::TrySendError::Disconnected(mut message)) => {
                message.suppress_unqueued_publication();
                Err(Error::WriterAbsent)
            }
        }
    }
}

// The worker owns commit ordering, including publication after a caller timed out.
// Never hold a live-state guard across the filesystem transaction.
fn commit_to_live_ledger(
    index: &mut crate::projections::TranscriptLiveIndex,
    storage: &canonical_log::PreparedTranscriptStorage,
    path: &Path,
    session: &str,
    event: TranscriptEvent,
    live: &Mutex<TranscriptLedger>,
) -> LiveTranscriptResult {
    use canonical_log::TranscriptCommitError as Error;
    let before = {
        let ledger = live.lock().unwrap_or_else(|e| e.into_inner());
        if ledger.session_id != session {
            return Err(Error::LiveHeadChanged);
        }
        ledger.accepted_event_count
    };
    let receipt = match storage.commit_after(&event, Some(before)) {
        Err(Error::LiveHeadChanged) => {
            // An earlier frame can already be visible after an uncertain
            // descriptor retirement. Reconcile from the verified published log.
            let snapshot = canonical_log::read_committed::<TranscriptEvent>(path, session)
                .map_err(|_| Error::InvalidHistory)?;
            let recovered =
                TranscriptLedger::replay(session, snapshot.records.into_iter().map(|r| r.payload))
                    .map_err(|_| Error::InvalidHistory)?;
            let count = recovered.accepted_event_count;
            if count <= before {
                return Err(Error::LiveHeadChanged);
            }
            {
                let mut ledger = live.lock().unwrap_or_else(|e| e.into_inner());
                if ledger.session_id != session || ledger.accepted_event_count != before {
                    return Err(Error::LiveHeadChanged);
                }
                *ledger = recovered;
            }
            storage.commit_after(&event, Some(count))?
        }
        other => other?,
    };
    let mut ledger = live.lock().unwrap_or_else(|e| e.into_inner());
    if ledger.session_id != session {
        return Err(Error::LiveHeadChanged);
    }
    if receipt.sequence <= ledger.accepted_event_count && receipt.already_accepted {
        return Ok((false, receipt));
    }
    if ledger.accepted_event_count.checked_add(1) != Some(receipt.sequence) {
        return Err(Error::LiveHeadChanged);
    }
    index
        .apply(&mut ledger, event)
        .map_err(|_| Error::InvalidRevision)?;
    Ok((true, receipt))
}

/// Handle to the immutable transcript event-log writer thread.
pub struct TranscriptEventWriter {
    unqualified: bool,
    tx: mpsc::SyncSender<TranscriptEventWriteMsg>,
    handle: Option<std::thread::JoinHandle<bool>>,
    shutdown_requested: Arc<AtomicBool>,
    dropped_event_count: Arc<AtomicU64>,
    queue_full_active: Arc<AtomicBool>,
}

impl Drop for TranscriptEventWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.shutdown();
            crate::worker_group::process_workers().retain_writer(handle);
        }
    }
}

impl TranscriptEventWriter {
    /// Spawn a new transcript event writer thread for the given session.
    pub fn spawn(session_id: &str) -> Option<Self> {
        Self::repository(session_id, Arc::new(FileMemoryRepository::user_data()))
    }

    #[cfg(test)]
    pub(crate) fn saturated_for_tests(event: TranscriptEvent) -> Self {
        let (tx, rx) = mpsc::sync_channel::<TranscriptEventWriteMsg>(1);
        tx.try_send(TranscriptEventWriteMsg::Append(
            event,
            None,
            mpsc::channel().0,
        ))
        .expect("pre-fill transcript event queue");
        std::mem::forget(rx);
        Self {
            unqualified: false,
            tx,
            handle: None,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Build a repository-backed transcript event writer.
    ///
    /// The repository must expose a session-scoped canonical file. Capture
    /// preflight probes its selected receipt tier before starting the worker.
    pub fn repository(
        session_id: impl Into<String>,
        repository: Arc<dyn LocalMemoryRepository>,
    ) -> Option<Self> {
        let session_id = session_id.into();
        let path = repository.transcript_commit_path(&session_id).ok()?;
        let storage = canonical_log::PreparedTranscriptStorage::open(&path, &session_id).ok()?;
        storage.ready().ok()?;
        // A reopened session is materialized by replay. These receipts belong
        // to its prior owner and must not settle a later live transaction.
        storage.take_recovered();
        let unqualified = storage.is_unqualified();
        let (tx, rx) = mpsc::sync_channel(EVENT_WRITER_QUEUE_CAPACITY);
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let flag = shutdown_requested.clone();
        let handle = std::thread::Builder::new()
            .name("transcript-commit".into())
            .spawn(move || {
                transcript_batch::run(rx, &storage, &path, &session_id, &flag);
                let flushed = !storage.has_pending_attempt();
                storage.retire_pending();
                flushed
            })
            .ok()?;
        Some(Self {
            unqualified,
            tx,
            handle: Some(handle),
            shutdown_requested,
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Queue admission is pending until the worker confirms the selected storage tier.
    pub fn append(
        &self,
        event: &TranscriptEvent,
    ) -> Result<canonical_log::TranscriptReceipt, canonical_log::TranscriptCommitError> {
        self.append_after(event, None)
    }

    #[cfg(test)]
    pub(crate) fn group_counts(&self) -> (usize, usize) {
        self.client()
            .request(TranscriptEventWriteMsg::GroupCounts)
            .unwrap()
    }

    #[cfg(test)]
    pub(crate) fn pause_recovery_after_next_sync_failure(
        &self,
    ) -> (mpsc::Sender<()>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        self.pause_recovery_after_fault(canonical_log::simulate_failed_sync)
    }

    #[cfg(test)]
    pub(crate) fn pause_after_next_recovery_sync_failure(
        &self,
    ) -> (mpsc::Sender<()>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        self.pause_recovery_after_fault(canonical_log::simulate_failed_recovery_sync)
    }

    #[cfg(test)]
    pub(crate) fn pause_recovery_after_next_disk_full(
        &self,
    ) -> (mpsc::Sender<()>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        self.pause_recovery_after_fault(canonical_log::simulate_disk_full)
    }

    #[cfg(test)]
    fn pause_recovery_after_fault(
        &self,
        fault: fn(),
    ) -> (mpsc::Sender<()>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (start, started) = mpsc::channel();
        let (failed, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        self.tx
            .send(TranscriptEventWriteMsg::PauseAfterFault(
                fault, started, failed, resumed,
            ))
            .unwrap();
        (start, observed, resume)
    }

    pub(crate) fn client(&self) -> TranscriptCommitClient {
        TranscriptCommitClient {
            tx: self.tx.clone(),
            dropped_event_count: self.dropped_event_count.clone(),
            queue_full_active: self.queue_full_active.clone(),
        }
    }

    pub(crate) fn is_unqualified(&self) -> bool {
        self.unqualified
    }

    pub(crate) fn append_after(
        &self,
        event: &TranscriptEvent,
        expected_head: Option<u64>,
    ) -> Result<canonical_log::TranscriptReceipt, canonical_log::TranscriptCommitError> {
        self.client()
            .request(|reply| TranscriptEventWriteMsg::Append(event.clone(), expected_head, reply))
    }

    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(TranscriptEventWriteMsg::Shutdown);
    }

    pub fn shutdown_with_timeout(self, timeout: std::time::Duration) -> bool {
        self.shutdown_result(Some(timeout)).is_ok()
    }

    pub(crate) fn shutdown_result(
        mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, crate::shutdown::Outcome> {
        self.shutdown();
        join_writer("transcript_event_writer", self.handle.take(), timeout)
    }
}

/// Per-session projection actor. A patch receives the qualified or unqualified
/// sync tier established for its canonical log.
pub struct ProjectionEventWriter {
    tx: mpsc::SyncSender<ProjectionEventWriteMsg>,
    handle: Option<std::thread::JoinHandle<bool>>,
    shutdown_requested: Arc<AtomicBool>,
    queue_capacity: usize,
    dropped_event_count: Arc<AtomicU64>,
    queue_full_active: Arc<AtomicBool>,
}

impl Drop for ProjectionEventWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.shutdown();
            crate::worker_group::process_workers().retain_writer(handle);
        }
    }
}

impl ProjectionEventWriter {
    /// Spawn a new projection event writer thread for the given session.
    pub fn spawn(session_id: &str) -> Option<Self> {
        Self::repository(session_id, Arc::new(FileMemoryRepository::user_data()))
    }

    #[cfg(test)]
    pub(crate) fn saturated_for_tests(patch: ProjectionPatch) -> Self {
        let (tx, rx) = mpsc::sync_channel::<ProjectionEventWriteMsg>(1);
        tx.try_send(ProjectionEventWriteMsg::Append(
            Box::new(patch),
            mpsc::channel().0,
        ))
        .expect("pre-fill projection event queue");
        std::mem::forget(rx);
        Self {
            tx,
            handle: None,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            queue_capacity: 1,
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Open and recover the same framed log that will acknowledge every
    /// projection patch submitted to this worker.
    pub fn repository(
        session_id: impl Into<String>,
        repository: Arc<dyn LocalMemoryRepository>,
    ) -> Option<Self> {
        let session_id = session_id.into();
        let path = repository.projection_commit_path(&session_id).ok()?;
        let storage = canonical_log::PreparedProjectionStorage::open(&path, &session_id).ok()?;
        storage.ready().ok()?;
        let (tx, rx) = mpsc::sync_channel(EVENT_WRITER_QUEUE_CAPACITY);
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let shutdown = shutdown_requested.clone();
        let handle = std::thread::Builder::new()
            .name("projection-commit".into())
            .spawn(move || projection_worker(rx, storage, &shutdown))
            .ok()?;

        Some(Self {
            tx,
            handle: Some(handle),
            shutdown_requested,
            queue_capacity: EVENT_WRITER_QUEUE_CAPACITY,
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn owns_projection_token(&self, token: &Arc<AtomicBool>) -> bool {
        Arc::ptr_eq(token, &self.shutdown_requested)
    }

    pub(crate) fn submit_apply(
        &self,
        mut apply: crate::state::ProjectionApplyCommand,
    ) -> Result<(), canonical_log::TranscriptCommitError> {
        apply.bind(self.shutdown_requested.clone());
        self.enqueue(ProjectionEventWriteMsg::Apply(Box::new(apply)))
    }

    fn enqueue(
        &self,
        message: ProjectionEventWriteMsg,
    ) -> Result<(), canonical_log::TranscriptCommitError> {
        use canonical_log::TranscriptCommitError as Error;
        match self.tx.try_send(message) {
            Ok(()) => {
                note_event_writer_enqueue_success(
                    "projection_event",
                    self.queue_capacity,
                    &self.dropped_event_count,
                    &self.queue_full_active,
                );
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                note_event_writer_queue_full(
                    "projection_event",
                    self.queue_capacity,
                    &self.dropped_event_count,
                    &self.queue_full_active,
                );
                Err(Error::QueueFull)
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                note_event_writer_disconnected("projection_event");
                Err(Error::WriterAbsent)
            }
        }
    }

    /// The materializer owns the lane through settlement. Once the worker accepts
    /// a patch, only its storage result can release the apply transaction.
    #[cfg(test)]
    pub(crate) fn fail_next_projection_sync(&self) {
        self.enqueue(ProjectionEventWriteMsg::FailSync)
            .expect("projection fault channel");
    }

    #[cfg(test)]
    pub(crate) fn fail_next_projection_write_disk_full(&self) {
        self.enqueue(ProjectionEventWriteMsg::DiskFull)
            .expect("projection fault channel");
    }

    #[cfg(test)]
    pub(crate) fn submit(
        &self,
        patch: &ProjectionPatch,
    ) -> Result<mpsc::Receiver<ProjectionCommitResult>, canonical_log::TranscriptCommitError> {
        let (reply, rx) = mpsc::channel();
        self.enqueue(ProjectionEventWriteMsg::Append(
            Box::new(patch.clone()),
            reply,
        ))?;
        Ok(rx)
    }

    #[cfg(test)]
    pub fn append(&self, patch: &ProjectionPatch) -> bool {
        self.submit(patch)
            .and_then(|r| {
                r.recv()
                    .map_err(|_| canonical_log::TranscriptCommitError::ReplyLost)?
            })
            .is_ok()
    }

    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(ProjectionEventWriteMsg::Shutdown);
    }

    pub fn shutdown_with_timeout(self, timeout: std::time::Duration) -> bool {
        self.shutdown_result(Some(timeout)).is_ok()
    }

    pub(crate) fn shutdown_result(
        mut self,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, crate::shutdown::Outcome> {
        self.shutdown();
        join_writer("projection_event_writer", self.handle.take(), timeout)
    }
}

// ---------------------------------------------------------------------------
// Knowledge graph persistence
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    pub(crate) static SNAPSHOT_BEFORE_RENAME: std::cell::Cell<Option<fn() -> !>> = const { std::cell::Cell::new(None) };
}

/// Save a serializable value as pretty-printed JSON to a file.
///
/// Uses an atomic write (tmp file + rename) so a partial write never replaces
/// a known-good file. I/O errors are classified via `io::handle_write_error`
/// so ENOSPC on the tmp file emits `CAPTURE_STORAGE_FULL` to the UI; other
/// errors fall through to the legacy string-return path.
pub fn save_json<T: serde::Serialize>(value: &T, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }

    // Atomic write: write to temp file, then rename
    let tmp_path = path.with_extension("json.tmp");
    let file = match fs::File::create(&tmp_path) {
        Ok(f) => f,
        Err(e) => {
            io::handle_write_error(app_handle(), &tmp_path, 0, 0, &e);
            return Err(format!("Failed to create temp file {:?}: {}", tmp_path, e));
        }
    };
    let mut writer = BufWriter::new(file);
    if let Err(e) = serde_json::to_writer_pretty(&mut writer, value) {
        // `serde_json::Error::classify() == Category::Io` indicates the
        // underlying writer failed — surface storage-full conditions via
        // the shared handler before returning.
        if e.classify() == serde_json::error::Category::Io {
            let io_err = std::io::Error::from(e);
            io::handle_write_error(app_handle(), &tmp_path, 0, 0, &io_err);
            return Err(format!("Failed to serialize to {:?}: {}", tmp_path, io_err));
        }
        return Err(format!("Failed to serialize to {:?}: {}", tmp_path, e));
    }
    if let Err(e) = writer.flush() {
        io::handle_write_error(app_handle(), &tmp_path, 0, 0, &e);
        return Err(format!("Failed to flush {:?}: {}", tmp_path, e));
    }
    // Recover the underlying File and fsync it BEFORE the rename. `flush()`
    // only pushes the BufWriter's buffer into the OS page cache; without an
    // explicit `sync_all`, a crash after the rename commits but before the
    // data blocks reach stable storage can leave a zero-length file replacing
    // the previous known-good snapshot. into_inner() also flushes, so this
    // both surfaces a late buffer-flush error and hands us the File to sync.
    let file = match writer.into_inner() {
        Ok(f) => f,
        Err(e) => {
            let io_err = e.into_error();
            io::handle_write_error(app_handle(), &tmp_path, 0, 0, &io_err);
            return Err(format!("Failed to flush {:?}: {}", tmp_path, io_err));
        }
    };
    if let Err(e) = file.sync_all() {
        io::handle_write_error(app_handle(), &tmp_path, 0, 0, &e);
        return Err(format!("Failed to fsync {:?}: {}", tmp_path, e));
    }
    drop(file);

    // Lock down perms on the tmp file before rename. Graph JSON can contain
    // excerpts of transcribed speech that should not be world-readable.
    crate::fs_util::set_owner_only(&tmp_path);

    #[cfg(test)]
    if let Some(stop) = SNAPSHOT_BEFORE_RENAME.take() {
        stop();
    }
    fs::rename(&tmp_path, path)
        .map_err(|e| format!("Failed to rename {:?} → {:?}: {}", tmp_path, path, e))?;

    // Re-apply after rename in case rename semantics differ across platforms.
    crate::fs_util::set_owner_only(path);

    Ok(())
}

/// Persist the current materialized notes artifact for a session.
pub fn save_materialized_notes(session_id: &str, notes: &MaterializedNotes) -> Result<(), String> {
    let path = crate::user_data::resolve_notes_path(session_id)?;
    save_json(notes, &path)
}

/// Persist the current materialized projection graph artifact for a session.
pub fn save_materialized_graph(session_id: &str, graph: &MaterializedGraph) -> Result<(), String> {
    let path = crate::user_data::resolve_materialized_graph_path(session_id)?;
    save_json(graph, &path)
}

/// Load JSONL rows from a file. Missing files are treated as empty logs so
/// session restore can handle sessions created before a specific artifact
/// existed.
pub fn load_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let file = fs::File::open(path).map_err(|e| format!("Failed to open {:?}: {}", path, e))?;
    let reader = BufReader::new(file);
    let mut rows = Vec::new();
    for (line_number, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| {
            format!(
                "Failed to read line {} from {:?}: {}",
                line_number + 1,
                path,
                e
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        rows.push(serde_json::from_str(&line).map_err(|e| {
            format!(
                "Failed to deserialize line {} from {:?}: {}",
                line_number + 1,
                path,
                e
            )
        })?);
    }
    Ok(rows)
}

/// Load immutable transcript span revision events for a session.
pub(crate) fn load_transcript_event_stream(
    session_id: &str,
) -> Result<canonical_reader::StrictCanonicalRead<TranscriptEvent>, String> {
    let path = crate::user_data::resolve_transcript_events_path(session_id)?;
    canonical_reader::load_transcript_revisions(&path, session_id)
        .map_err(|error| error.to_string())
}

/// Load immutable transcript span revision payloads for compatibility callers.
pub fn load_transcript_events(session_id: &str) -> Result<Vec<TranscriptEvent>, String> {
    load_transcript_event_stream(session_id)
        .map(canonical_reader::StrictCanonicalRead::into_payloads)
}

/// Load the transcript segment view for a session, preferring the immutable
/// event log.
///
/// Resolution order (read-only; never migrates or mutates either file):
///
/// 1. If the session's `<session>.events.jsonl` event log is present, including
///    present-empty, replay it through [`TranscriptLedger::replay`] and derive the
///    canonical, duplicate-free legacy segment view via
///    [`derive_legacy_transcript_segments`](crate::projections::derive_legacy_transcript_segments).
///    Superseding partial revisions collapse to one segment per final span.
/// 2. Only when the canonical stream is missing, fall back to the legacy
///    `<session>.jsonl` rows exactly as they
///    were written — each line is a serialized [`TranscriptSegment`] and is
///    returned unchanged, with no migration into the event log.
pub fn load_transcript_segments_preferring_ledger(
    session_id: &str,
) -> Result<Vec<TranscriptSegment>, String> {
    match load_transcript_event_stream(session_id)? {
        canonical_reader::StrictCanonicalRead::Present(snapshot) => {
            let events: Vec<TranscriptEvent> = snapshot
                .records
                .into_iter()
                .map(|record| record.payload)
                .collect();
            let ledger = TranscriptLedger::replay(session_id, events)
                .map_err(|error| format!("Transcript replay failed for {session_id}: {error:?}"))?;
            Ok(crate::projections::derive_legacy_transcript_segments(
                &ledger,
            ))
        }
        canonical_reader::StrictCanonicalRead::Missing => {
            let legacy_path = crate::user_data::resolve_data_root()?
                .join("transcripts")
                .join(format!("{session_id}.jsonl"));
            load_jsonl::<TranscriptSegment>(&legacy_path)
        }
    }
}

/// Load replayable projection patch events for a session.
pub(crate) fn load_projection_patch_stream(
    session_id: &str,
) -> Result<canonical_reader::StrictCanonicalRead<ProjectionPatch>, String> {
    let path = crate::user_data::resolve_projection_events_path(session_id)?;
    canonical_reader::load_projection_patches(&path, session_id).map_err(|error| error.to_string())
}

/// Load replayable projection patch payloads for compatibility callers.
pub fn load_projection_events(session_id: &str) -> Result<Vec<ProjectionPatch>, String> {
    load_projection_patch_stream(session_id)
        .map(canonical_reader::StrictCanonicalRead::into_payloads)
}

pub(crate) fn speaker_timeline_at(
    path: &std::path::Path,
    session_id: &str,
) -> Result<SpeakerTimeline, String> {
    let rows = canonical_reader::load_speaker_revisions(path, session_id)
        .map_err(|e| e.to_string())?
        .speaker_history(session_id)?
        .unwrap_or_default();
    SpeakerTimeline::replay(session_id, rows).map_err(|e| format!("speaker replay: {e:?}"))
}
/// Load immutable diarization span revision events for a session.
pub(crate) fn load_speaker_revision_stream(
    session_id: &str,
) -> Result<
    canonical_reader::StrictCanonicalRead<speaker_log::CompatibleSpeakerRevisionRecord>,
    String,
> {
    let path = crate::user_data::resolve_diarization_events_path(session_id)?;
    canonical_reader::load_speaker_revisions(&path, session_id).map_err(|error| error.to_string())
}

/// Load immutable speaker revision payloads for compatibility callers.
pub fn load_diarization_span_revisions(
    session_id: &str,
) -> Result<Vec<DiarizationSpanRevision>, String> {
    Ok(load_speaker_revision_stream(session_id)?
        .speaker_history(session_id)?
        .unwrap_or_default())
}

/// Load the session's data-movement ledger events in append order
/// (seed audio-graph-70a3).
pub(crate) fn load_data_movement_event_stream(
    session_id: &str,
) -> Result<canonical_reader::StrictCanonicalRead<DataMovementEvent>, String> {
    let path = crate::user_data::resolve_data_movement_ledger_path(session_id)?;
    canonical_reader::load_data_movement_events(&path, session_id)
        .map_err(|error| error.to_string())
}

/// Load data-movement payloads for compatibility callers.
pub fn load_data_movement_events(session_id: &str) -> Result<Vec<DataMovementEvent>, String> {
    load_data_movement_event_stream(session_id)
        .map(canonical_reader::StrictCanonicalRead::into_payloads)
}

/// Load a materialized notes artifact, if one exists for the session.
pub fn load_materialized_notes(session_id: &str) -> Result<Option<MaterializedNotes>, String> {
    let path = notes_path(session_id).ok_or_else(|| {
        "Materialized notes persistence disabled: could not resolve notes path".to_string()
    })?;
    if !path.exists() {
        return Ok(None);
    }
    load_json(&path).map(Some)
}

/// Load a materialized projection graph artifact, if one exists for the session.
pub fn load_materialized_graph(session_id: &str) -> Result<Option<MaterializedGraph>, String> {
    let path = materialized_graph_path(session_id).ok_or_else(|| {
        "Materialized graph persistence disabled: could not resolve graph path".to_string()
    })?;
    if !path.exists() {
        return Ok(None);
    }
    load_json(&path).map(Some)
}

/// Persist the scheduler queue state snapshot for a session to disk.
///
/// Best-effort: log a warning on failure but never propagate — a missing
/// snapshot means the scheduler restarts clean, which is safe.
pub fn save_scheduler_queue_state(
    session_id: &str,
    state: &crate::projection_scheduler::SchedulerQueueState,
) {
    let Some(path) = scheduler_queue_path(session_id) else {
        log::warn!("scheduler_queue.path_unavailable");
        return;
    };
    if save_json(state, &path).is_err() {
        log::warn!("scheduler_queue.write_failed");
    }
}

/// Load the scheduler queue state snapshot for a session from disk.
///
/// Returns `None` if the file does not exist or cannot be parsed.
pub fn load_scheduler_queue_state(
    session_id: &str,
) -> Option<crate::projection_scheduler::SchedulerQueueState> {
    let path = scheduler_queue_path(session_id)?;
    if !path.exists() {
        return None;
    }
    match load_json::<crate::projection_scheduler::SchedulerQueueState>(&path) {
        Ok(state) => Some(state),
        Err(e) => {
            log::warn!("Failed to load scheduler queue state for {session_id}: {e}");
            None
        }
    }
}

/// Load a deserializable value from a JSON file.
pub fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let data = fs::read_to_string(path).map_err(|e| format!("Failed to read {:?}: {}", path, e))?;
    serde_json::from_str(&data).map_err(|e| format!("Failed to deserialize {:?}: {}", path, e))
}

// ---------------------------------------------------------------------------
// Graph auto-save timer
// ---------------------------------------------------------------------------

use crate::graph::temporal::TemporalKnowledgeGraph;
use std::collections::{HashSet, VecDeque};
use std::sync::RwLock;

/// How often the autosave loop wakes to poll its stop flag. The save cadence
/// stays at [`AUTOSAVE_INTERVAL`] (a save fires only once that much wall-time
/// has elapsed since the last one); this shorter poll just lets a stop request
/// at quit be observed within [`AUTOSAVE_POLL_INTERVAL`] instead of blocking on
/// a full 30s `sleep`, so the Exit handler's `signal + join` stays bounded.
const AUTOSAVE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// The graph auto-save cadence: a save tick fires at most this often.
const AUTOSAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Run a single graph-autosave tick: snapshot the current session, save the
/// knowledge graph to disk (when non-empty), and refresh the session index
/// stats. Shared by the periodic autosave loop and the graceful-shutdown final
/// save so both produce identical on-disk state.
///
/// The caller snapshots the session ID once for the graph and its index row.
fn run_autosave_tick(
    dir: &Path,
    session_id: &str,
    knowledge_graph: &Arc<Mutex<TemporalKnowledgeGraph>>,
    transcript_buffer: &Arc<RwLock<VecDeque<TranscriptSegment>>>,
    periodic_stop: Option<&AtomicBool>,
) -> bool {
    let file_path = dir.join(format!("{session_id}.json"));
    let still_wanted = || periodic_stop.is_none_or(|stop| !stop.load(Ordering::SeqCst));

    // ── Graph snapshot: save to disk + capture entity count ────────
    let (entity_count, graph_saved) = {
        let graph = match knowledge_graph.lock() {
            Ok(g) => g,
            Err(e) => {
                log::warn!("autosave.graph_lock_poisoned");
                e.into_inner()
            }
        };

        if !still_wanted() {
            return true;
        }
        let node_count = graph.node_count();
        if node_count > 0 && graph.save_to_file(&file_path).is_ok() {
            (node_count as u64, true)
        } else {
            // A failed replacement leaves the old file in place. Its index
            // update might itself have been interrupted. An empty live graph
            // also leaves any previous snapshot in place.
            if node_count > 0 {
                log::warn!("autosave.graph_write_failed");
            }
            let count = match file_path.try_exists() {
                Ok(false) => Some(0),
                Ok(true) => TemporalKnowledgeGraph::saved_node_count(&file_path)
                    .ok()
                    .map(|nodes| nodes as u64),
                Err(_) => None,
            };
            let Some(count) = count else {
                log::warn!("autosave.graph_count_unavailable");
                return false;
            };
            (count, node_count == 0)
        }
    };

    // ── Transcript buffer: segment + unique speaker counts ─────────
    let transcript_counts = graph_saved.then(|| {
        let buf = transcript_buffer.read().unwrap_or_else(|e| {
            log::warn!("autosave.transcript_lock_poisoned");
            e.into_inner()
        });
        let speakers: HashSet<&str> = buf.iter().filter_map(|s| s.speaker_id.as_deref()).collect();
        (buf.len() as u64, speakers.len() as u64)
    });

    // ── Refresh session index stats ────────────────────────────────
    if crate::sessions::update_stats_if(session_id, transcript_counts, entity_count, still_wanted)
        .is_err()
    {
        log::warn!("autosave.stats_write_failed");
        return false;
    }
    graph_saved
}

/// Run one final autosave tick synchronously at graceful shutdown.
///
/// Called after signalling the periodic autosave and attempting its bounded
/// join. Both snapshots write under the graph mutex. Only the final snapshot
/// commits stats after shutdown; the periodic check runs under the index lock.
///
/// A no-op (returns without touching disk) if the graphs directory cannot be
/// resolved — mirrors [`spawn_graph_autosave`] returning `None`.
pub fn autosave_final_save(
    session_id: &Arc<RwLock<String>>,
    knowledge_graph: &Arc<Mutex<TemporalKnowledgeGraph>>,
    transcript_buffer: &Arc<RwLock<VecDeque<TranscriptSegment>>>,
) -> bool {
    let session_id = session_id.read().unwrap_or_else(|p| p.into_inner()).clone();
    save_final_session_graph(&session_id, knowledge_graph, transcript_buffer)
}

pub(crate) fn save_final_session_graph(
    session_id: &str,
    knowledge_graph: &Arc<Mutex<TemporalKnowledgeGraph>>,
    transcript_buffer: &Arc<RwLock<VecDeque<TranscriptSegment>>>,
) -> bool {
    let Some(dir) = graphs_dir() else {
        log::warn!("autosave.graph_directory_unavailable");
        return false;
    };
    if ensure_dir(&dir).is_err() {
        log::warn!("autosave.graph_directory_failed");
        return false;
    }
    run_autosave_tick(&dir, session_id, knowledge_graph, transcript_buffer, None)
}

/// Spawn a background thread that auto-saves the knowledge graph every 30 seconds
/// and refreshes the session index stats (segment/speaker/entity counts).
///
/// `session_id` is shared via `Arc<RwLock<String>>` so
/// [`AppState::rotate_session`](crate::state::AppState::rotate_session) can
/// repoint the autosave target mid-run without respawning this thread. Each
/// tick snapshots the current ID once at entry and uses that single value for
/// both the file path *and* the `update_stats` call — so even if a rotation
/// lands mid-tick, the tick's writes all target the same session.
///
/// `rotation_in_progress` is the shared guard from `AppState`: if a rotation
/// is actively swapping the writer/session_id when the tick fires, we skip
/// this tick and wait for the next one rather than race the rotation.
///
/// `stop` is the shared shutdown flag from `AppState`: the loop polls it every
/// [`AUTOSAVE_POLL_INTERVAL`] and exits promptly when set, so the graceful-
/// shutdown path (`RunEvent::Exit`) can signal it and join this thread within a
/// bounded budget instead of waiting out a full 30s `sleep`. The Exit handler
/// performs the final save via [`autosave_final_save`]. A periodic tick already
/// in flight serializes its file write under the same graph lock.
///
/// Returns the thread handle (or `None` if the graphs directory cannot be resolved).
pub fn spawn_graph_autosave(
    session_id: Arc<RwLock<String>>,
    knowledge_graph: Arc<Mutex<TemporalKnowledgeGraph>>,
    transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>>,
    rotation_in_progress: Arc<std::sync::atomic::AtomicBool>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let dir = graphs_dir()?;
    if let Err(e) = ensure_dir(&dir) {
        log::warn!("Graph auto-save disabled: {}", e);
        return None;
    }

    let handle = std::thread::Builder::new()
        .name("graph-autosave".to_string())
        .spawn(move || {
            log::info!("Graph auto-save: started (every 30s → {:?})", dir);
            let mut last_save = std::time::Instant::now();
            loop {
                std::thread::sleep(AUTOSAVE_POLL_INTERVAL);

                // Graceful-shutdown stop signal. Exit WITHOUT saving here — the
                // Exit owns the final save. Do not begin another periodic tick.
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    log::info!("Graph auto-save: stop signalled, exiting");
                    break;
                }

                // Only save once the full cadence has elapsed; the shorter poll
                // above exists solely for stop-signal responsiveness.
                if last_save.elapsed() < AUTOSAVE_INTERVAL {
                    continue;
                }
                last_save = std::time::Instant::now();

                // If a rotation is mid-flight, skip this tick. The in-flight
                // rotation will land soon; the next tick will observe the new
                // session ID atomically. Avoids the window where we could write
                // graph state to the old session file concurrently with the
                // writer-respawn for the new one.
                if rotation_in_progress.load(std::sync::atomic::Ordering::SeqCst) {
                    log::debug!("Graph auto-save: skipping tick (rotation in progress)");
                    continue;
                }

                let session_id = session_id.read().unwrap_or_else(|p| p.into_inner()).clone();
                run_autosave_tick(
                    &dir,
                    &session_id,
                    &knowledge_graph,
                    &transcript_buffer,
                    Some(&stop),
                );
            }
        })
        .ok()?;

    Some(handle)
}

// ---------------------------------------------------------------------------
// Tests — transcript writer shutdown contract (ag#7)
// ---------------------------------------------------------------------------
//
// These pin the behavior that matters for session rotation:
//   - `shutdown()` sets the atomic flag before sending the sentinel, so a
//     writer mid-drain observes the flag on the next `recv_timeout` tick and
//     exits instead of flushing the whole backlog.
//   - `drain_remaining` stops at `Shutdown` without over-consuming the channel.
//
// We test `drain_remaining` directly against a synthetic BufWriter (over a
// `Vec<u8>`-backed temp file) rather than going through `TranscriptWriter::spawn`,
// which would require HOME override and conflict with `sessions::usage::tests`
// under parallel execution.

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tempfile(label: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!(
            "audio-graph-shutdown-{}-{}-{}-{}",
            label, pid, nanos, n
        ));
        fs::create_dir_all(&dir).expect("create tempdir");
        dir.join("t.jsonl")
    }

    fn seg(id: &str, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: id.into(),
            source_id: "test".into(),
            speaker_id: None,
            speaker_label: None,
            text: text.into(),
            start_time: 0.0,
            end_time: 1.0,
            confidence: 1.0,
        }
    }

    #[test]
    fn final_flush_reports_closed_outcomes_without_the_session_or_directory() {
        let path = unique_tempfile("willow").with_file_name("orchard.jsonl");
        fs::write(&path, []).unwrap();
        let mut readonly = BufWriter::new(fs::File::open(&path).unwrap());
        readonly.write_all(b"clover").unwrap();
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        flush_transcript_writer(&mut Vec::new(), &path);
        flush_transcript_writer(&mut readonly, &path);
        let logs = crate::test_log_capture::render(&capture.finish());
        assert_eq!(
            logs.matches("transcript_writer.final_flush elapsed_ms=")
                .count(),
            2
        );
        assert!(logs.contains("outcome=ok"));
        assert!(logs.contains("outcome=error"));
        assert!(logs.contains("persistence.write_failed kind="));
        for canary in ["willow", "orchard", "clover"] {
            assert!(!logs.contains(canary));
        }
        drop(readonly);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    pub(super) fn transcript_event(span_id: &str, text: &str) -> TranscriptEvent {
        TranscriptEvent {
            span_id: span_id.into(),
            provider: "test".into(),
            source_id: "test-source".into(),
            provider_item_id: None,
            transcript_segment_id: Some(format!("segment-{span_id}")),
            speaker_id: Some("speaker-1".into()),
            speaker_label: Some("Speaker 1".into()),
            channel: None,
            text: text.into(),
            start_time: 0.0,
            end_time: 1.0,
            confidence: 1.0,
            is_final: true,
            stability: crate::projections::TranscriptEventStability::Final,
            revision_number: 1,
            supersedes: None,
            turn_id: None,
            end_of_turn: true,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000,
        }
    }

    fn projection_patch(sequence: u64, note_id: &str) -> ProjectionPatch {
        ProjectionPatch {
            route: None,
            sequence,
            kind: crate::projections::ProjectionKind::Notes,
            llm_request_id: format!("llm-request-{sequence}"),
            basis: crate::projections::ProjectionBasis {
                span_revisions: vec![crate::projections::ProjectionBasisSpan {
                    span_id: "span-1".into(),
                    revision_number: sequence,
                }],
                covered_prefix: None,
                diarization_span_revisions: Vec::new(),
                transcript_hash: format!("fnv1a64:{sequence:016x}"),
                summarized_through_revision: None,
            },
            operations: vec![crate::projections::ProjectionOperation::UpsertNote {
                speaker_refs: Default::default(),
                id: note_id.into(),
                title: "Decision".into(),
                body: "Persist projection patches.".into(),
                tags: vec!["decision".into()],
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                heading_level: None,
            }],
            confidence: 0.9,
            provenance: crate::projections::ProjectionProvenance {
                provider: "openrouter".into(),
                model: "anthropic/claude-sonnet-4".into(),
                prompt_id: "notes-v1".into(),
                route_id: None,
                model_source: crate::llm::route::ModelIdentitySource::Requested,
                model_placement: None,
            },
            queued_at_ms: None,
            generation_latency_ms: None,
            apply_latency_ms: None,
            basis_currency_at_apply: None,
            created_at_ms: 1_700_000_000_000 + sequence,
        }
    }

    #[test]
    fn shutdown_flush_markers_acknowledge_failures_only_once() {
        let path = unique_tempfile("flush-markers");
        let mut writer = BufWriter::new(fs::File::create(&path).unwrap());
        let (tx, rx) = mpsc::channel();
        let (reply, result) = mpsc::channel();
        tx.send(TranscriptWriteMsg::Flush(reply.clone())).unwrap();
        tx.send(TranscriptWriteMsg::Flush(reply)).unwrap();
        assert!(drain_remaining(&rx, &mut writer, &path, false, false));
        assert_eq!(result.into_iter().collect::<Vec<_>>(), [false, true]);
        drop(writer);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn shutdown_writer_reports_failed_flush_and_panicked_worker() {
        use crate::shutdown::Outcome;
        let path = unique_tempfile("failed-flush");
        fs::File::create(&path).unwrap();
        let readonly = fs::File::open(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let mut writer = BufWriter::new(readonly);
            writer.write_all(b"0").unwrap();
            flush_transcript_writer(&mut writer, &path)
        });
        assert_eq!(
            Outcome::writer(join_writer(
                "test",
                Some(handle),
                Some(std::time::Duration::from_secs(10))
            )),
            Outcome::Failed
        );
        let panic = std::thread::spawn(|| panic!("test worker"));
        assert_eq!(
            Outcome::writer(join_writer(
                "test",
                Some(panic),
                Some(std::time::Duration::from_secs(10))
            )),
            Outcome::Failed
        );
    }

    #[test]
    fn drain_remaining_writes_pending_appends_then_stops() {
        // Simulates the writer hitting the shutdown flag mid-queue: the helper
        // must persist everything already in the channel so a caller-observed
        // shutdown doesn't silently drop buffered segments.
        let path = unique_tempfile("drain-pending");
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open temp file");
        let mut writer = BufWriter::new(file);

        let (tx, rx) = mpsc::channel::<TranscriptWriteMsg>();
        tx.send(TranscriptWriteMsg::Append(seg("a", "first")))
            .unwrap();
        tx.send(TranscriptWriteMsg::Append(seg("b", "second")))
            .unwrap();
        // Shutdown sentinel mid-queue — drain_remaining must stop here.
        tx.send(TranscriptWriteMsg::Shutdown).unwrap();
        // This one must NOT be written — it comes after the sentinel.
        tx.send(TranscriptWriteMsg::Append(seg("c", "after-sentinel")))
            .unwrap();

        drain_remaining(&rx, &mut writer, &path, true, false);
        writer.flush().unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("first"), "first segment must be written");
        assert!(
            contents.contains("second"),
            "second segment must be written"
        );
        assert!(
            !contents.contains("after-sentinel"),
            "drain must stop at Shutdown sentinel, got: {:?}",
            contents
        );

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn lost_transcript_reply_is_uncertain() {
        let (tx, rx) = mpsc::sync_channel(1);
        let writer = TranscriptEventWriter {
            unqualified: false,
            tx,
            handle: None,
            shutdown_requested: Arc::default(),
            dropped_event_count: Arc::default(),
            queue_full_active: Arc::default(),
        };
        let worker = std::thread::spawn(move || drop(rx.recv().unwrap()));
        assert_eq!(
            writer.append(&transcript_event("plain", "word")),
            Err(canonical_log::TranscriptCommitError::ReplyLost)
        );
        worker.join().unwrap();
    }

    #[test]
    fn recovery_retries_back_off_to_five_seconds_and_reset_after_success() {
        let mut retry = super::RecoveryBackoff::new();
        let start = retry.next;
        for delay_ms in [200, 400, 800, 1600, 3200, 5000, 5000] {
            let previous = retry.next;
            retry.record(previous, false);
            assert_eq!(
                retry.next.duration_since(previous),
                std::time::Duration::from_millis(delay_ms)
            );
        }
        retry.record(start, true);
        assert_eq!(retry.next - start, super::RecoveryBackoff::INITIAL);
    }

    #[test]
    fn projection_worker_returns_receipts_in_order_and_stops_at_shutdown() {
        let root = unique_tempfile("projection-receipts")
            .parent()
            .unwrap()
            .to_path_buf();
        let session = "branch";
        let path = root
            .join("projections")
            .join(format!("{session}.events.jsonl"));
        let storage = canonical_log::PreparedProjectionStorage::open(&path, session).unwrap();
        let (tx, rx) = mpsc::channel();
        let submit = |sequence| {
            let (reply, result) = mpsc::channel();
            let mut patch = projection_patch(sequence, "leaf");
            patch.basis = crate::projections::ProjectionBasis::from_transcript_events(&[]);
            tx.send(ProjectionEventWriteMsg::Append(Box::new(patch), reply))
                .unwrap();
            result
        };
        let first = submit(1);
        let second = submit(2);
        tx.send(ProjectionEventWriteMsg::Shutdown).unwrap();
        let third = submit(3);
        projection_worker(rx, storage, &AtomicBool::default());
        assert_eq!(first.recv().unwrap().unwrap().head.sequence, 1);
        assert_eq!(second.recv().unwrap().unwrap().head.sequence, 2);
        assert!(third.recv().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn drain_remaining_handles_empty_and_disconnected_channel() {
        // Boundary cases: an empty channel, and a channel whose sender is
        // already dropped. Neither should panic or block; both should simply
        // return with whatever BufWriter state the caller passed in.
        let path = unique_tempfile("drain-empty");
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open temp file");
        let mut writer = BufWriter::new(file);

        // Empty, still-open channel.
        let (tx, rx) = mpsc::channel::<TranscriptWriteMsg>();
        drain_remaining(&rx, &mut writer, &path, true, false);
        drop(tx);

        // Disconnected channel.
        let (tx2, rx2) = mpsc::channel::<TranscriptWriteMsg>();
        drop(tx2);
        drain_remaining(&rx2, &mut writer, &path, true, false);

        writer.flush().unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(
            contents.is_empty(),
            "no segments should be written, got: {:?}",
            contents
        );

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn shutdown_sets_flag_before_sending_sentinel() {
        // Contract: `shutdown()` must flip `shutdown_requested` *before* the
        // sentinel lands in the channel, so a writer polling the flag on
        // recv_timeout observes shutdown even if it hasn't consumed the
        // sentinel yet. We stand up a fake TranscriptWriter (no real thread)
        // and assert flag state after the call — the send itself is covered
        // by the end-to-end `#[ignore]`d rotation tests in state.rs.
        let (tx, _rx) = mpsc::channel::<TranscriptWriteMsg>();
        let flag = Arc::new(AtomicBool::new(false));
        let writer = TranscriptWriter {
            tx,
            handle: None,
            shutdown_requested: flag.clone(),
        };
        assert!(!flag.load(Ordering::SeqCst));
        writer.shutdown();
        assert!(
            flag.load(Ordering::SeqCst),
            "shutdown() must set the shutdown_requested flag"
        );
    }

    #[test]
    fn event_shutdown_sets_flag_before_sending_sentinel() {
        let (tx, _rx) = mpsc::sync_channel::<TranscriptEventWriteMsg>(1);
        let flag = Arc::new(AtomicBool::new(false));
        let writer = TranscriptEventWriter {
            unqualified: false,
            tx,
            handle: None,
            shutdown_requested: flag.clone(),
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        };
        assert!(!flag.load(Ordering::SeqCst));
        writer.shutdown();
        assert!(
            flag.load(Ordering::SeqCst),
            "event shutdown() must set the shutdown_requested flag"
        );
    }

    #[test]
    fn projection_event_shutdown_sets_flag_before_sending_sentinel() {
        let (tx, _rx) = mpsc::sync_channel::<ProjectionEventWriteMsg>(1);
        let flag = Arc::new(AtomicBool::new(false));
        let writer = ProjectionEventWriter {
            tx,
            handle: None,
            shutdown_requested: flag.clone(),
            queue_capacity: 1,
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        };
        assert!(!flag.load(Ordering::SeqCst));
        writer.shutdown();
        assert!(
            flag.load(Ordering::SeqCst),
            "projection event shutdown() must set the shutdown_requested flag"
        );
    }

    #[test]
    fn event_append_reports_full_bounded_queue_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel::<TranscriptEventWriteMsg>(1);
        let dropped_event_count = Arc::new(AtomicU64::new(0));
        let queue_full_active = Arc::new(AtomicBool::new(false));
        let writer = TranscriptEventWriter {
            unqualified: false,
            tx,
            handle: None,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            dropped_event_count: dropped_event_count.clone(),
            queue_full_active: queue_full_active.clone(),
        };

        writer
            .tx
            .try_send(TranscriptEventWriteMsg::Append(
                transcript_event("queued", "first"),
                None,
                mpsc::channel().0,
            ))
            .unwrap();
        assert_eq!(
            writer.append(&transcript_event("dropped", "second")),
            Err(canonical_log::TranscriptCommitError::QueueFull)
        );
        assert_eq!(dropped_event_count.load(Ordering::SeqCst), 1);
        assert!(queue_full_active.load(Ordering::SeqCst));
    }

    #[test]
    fn projection_event_append_reports_full_bounded_queue_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel::<ProjectionEventWriteMsg>(1);
        let dropped_event_count = Arc::new(AtomicU64::new(0));
        let queue_full_active = Arc::new(AtomicBool::new(false));
        let writer = ProjectionEventWriter {
            tx,
            handle: None,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            queue_capacity: 1,
            dropped_event_count: dropped_event_count.clone(),
            queue_full_active: queue_full_active.clone(),
        };

        let _waiting = writer.submit(&projection_patch(1, "queued-note")).unwrap();
        assert!(!writer.append(&projection_patch(2, "dropped-note")));
        assert_eq!(dropped_event_count.load(Ordering::SeqCst), 1);
        assert!(queue_full_active.load(Ordering::SeqCst));
    }

    #[test]
    fn event_shutdown_does_not_block_when_bounded_queue_is_full() {
        let (tx, _rx) = mpsc::sync_channel::<TranscriptEventWriteMsg>(1);
        tx.try_send(TranscriptEventWriteMsg::Append(
            transcript_event("queued", "first"),
            None,
            mpsc::channel().0,
        ))
        .expect("pre-fill bounded queue");
        let flag = Arc::new(AtomicBool::new(false));
        let writer = TranscriptEventWriter {
            unqualified: false,
            tx,
            handle: None,
            shutdown_requested: flag.clone(),
            dropped_event_count: Arc::new(AtomicU64::new(0)),
            queue_full_active: Arc::new(AtomicBool::new(false)),
        };

        let started = std::time::Instant::now();
        writer.shutdown();

        assert!(flag.load(Ordering::SeqCst));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "shutdown must not block behind a full queue"
        );
    }
}

#[cfg(test)]
mod local_memory_repository_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use crate::events::{
        AgentActionResult, AgentProposalKind, AgentProposalPayload, CardAnswer, CardAnswerStatus,
        CardOrigin, LiveAssistCardRecord, LiveAssistCardStatus, SignalGrade,
    };
    use crate::projections::{
        HistoricalProjectionValidationError, ProjectionBasisStaleness, ProjectionKind,
        ProjectionOperation, ProjectionProvenance, TranscriptLedgerError,
    };
    use crate::promotion::{
        AclInheritanceMode, AclVisibility, ApprovedOrgPayload, DeleteBehavior, OrgKnowledgeKind,
        PROMOTION_SCHEMA_VERSION, PromotionAcl, PromotionActor, PromotionConflictState,
        PromotionDraft, PromotionLineage, PromotionRedactionSummary, PromotionRetention,
        PromotionRevocationRequest, PromotionSourceObjectType, PromotionSourceProvenance,
        PromotionSourceReference, PromotionStatus, PromotionSyncSnapshot, PromotionSyncTargetKind,
        PromotionTarget, RedactionDiffEntry, RetentionCategory,
    };

    fn unique_tempdir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-memory-repo-{}-{}-{}-{}",
            label, pid, nanos, n
        ));
        fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    #[test]
    fn layout_marker_refusal_precedes_startup_recovery_and_every_writer() {
        use crate::storage_roots::StorageRootError::LayoutMarkerRefused;
        const SESSION: &str = "reed";
        const CODE: &str = "storage_root/layout_marker_refused";
        crate::user_data::in_private_test_process(|| {
            let root = crate::user_data::resolve_data_root().unwrap();
            let marker = root.join("layout.json");
            let oversized = format!(r#"{{"version":1}}{}"#, " ".repeat(4096));
            for contents in [
                Some(r#"{"version":2}"#),
                Some("private invalid text"),
                Some("{}"),
                Some(r#"{"version":0}"#),
                Some(r#"{"version":"1"}"#),
                Some("[1]"),
                Some(r#"{"version":2,"version":1}"#),
                Some(oversized.as_str()),
                None,
            ] {
                if let Some(contents) = contents {
                    fs::write(&marker, contents).unwrap();
                } else {
                    fs::create_dir(&marker).unwrap();
                }
                assert_eq!(crate::run(), Err(LayoutMarkerRefused));
                assert_eq!(
                    transcript_startup::recover_at_startup(SESSION),
                    Err(LayoutMarkerRefused)
                );
                assert_eq!(
                    crate::sessions::rebuild_index_from_files().unwrap_err(),
                    CODE
                );
                assert_eq!(
                    crate::sessions::register_session(SESSION).unwrap_err(),
                    CODE
                );
                assert_eq!(crate::logging::logs_dir().unwrap_err(), CODE);
                assert_eq!(
                    crate::sessions::usage::reset_usage(SESSION).unwrap_err(),
                    CODE
                );
                assert!(TranscriptWriter::spawn(SESSION).is_none());
                let card = sample_live_assist_card(SESSION, "card", LiveAssistCardStatus::Pending);
                for repo in [
                    FileMemoryRepository::user_data(),
                    FileMemoryRepository::with_data_root(&root),
                ] {
                    assert_eq!(repo.register_session(SESSION).unwrap_err(), CODE);
                    assert_eq!(
                        repo.upsert_live_assist_card(SESSION, &card).unwrap_err(),
                        CODE
                    );
                    assert_eq!(
                        repo.save_materialized_graph(SESSION, &MaterializedGraph::new(SESSION))
                            .unwrap_err(),
                        CODE
                    );
                    assert_eq!(
                        String::from(repo.transcript_commit_path(SESSION).unwrap_err()),
                        CODE
                    );
                    assert_eq!(
                        String::from(repo.projection_commit_path(SESSION).unwrap_err()),
                        CODE
                    );
                    let repo = Arc::new(repo);
                    assert!(TranscriptEventWriter::repository(SESSION, repo.clone()).is_none());
                    assert!(ProjectionEventWriter::repository(SESSION, repo).is_none());
                }
                let stream = root.join("transcripts/reed.events.jsonl");
                assert!(matches!(
                    canonical_log::PreparedTranscriptStorage::open(&stream, SESSION),
                    Err(canonical_log::TranscriptCommitError::StorageRoot(
                        LayoutMarkerRefused
                    ))
                ));
                assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
                if let Some(contents) = contents {
                    assert_eq!(fs::read(&marker).unwrap(), contents.as_bytes());
                    fs::remove_file(&marker).unwrap();
                } else {
                    fs::remove_dir(&marker).unwrap(); // must still be empty
                }
            }
        });
    }

    #[test]
    fn layout_marker_preserves_existing_attempts_and_malformed_index() {
        crate::user_data::in_private_test_process(|| {
            let root = crate::user_data::resolve_data_root().unwrap();
            for dir in ["transcripts", "projections"] {
                fs::create_dir(root.join(dir)).unwrap();
                fs::write(root.join(dir).join("old.events.jsonl.attempt"), b"pending").unwrap();
            }
            fs::write(root.join("sessions.json"), b"unrecognized index").unwrap();
            fs::write(root.join("layout.json"), br#"{"version":2}"#).unwrap();
            let code = "storage_root/layout_marker_refused";
            let state = crate::state::AppState::new();
            assert!(state.transcript_writer.lock().unwrap().is_none());
            assert!(state.transcript_event_writer.lock().unwrap().is_none());
            assert!(state.projection_event_writer.lock().unwrap().is_none());
            assert!(
                spawn_graph_autosave(
                    state.session_id.clone(),
                    state.knowledge_graph.clone(),
                    state.transcript_buffer.clone(),
                    state.rotation_in_progress.clone(),
                    state.autosave_stop.clone(),
                )
                .is_none()
            );
            assert_eq!(
                transcript_startup::recover_at_startup("live")
                    .unwrap_err()
                    .to_string(),
                code
            );
            for repo in [
                FileMemoryRepository::with_data_root(&root),
                FileMemoryRepository::user_data(),
            ] {
                assert_eq!(repo.load_session_index().unwrap_err(), code);
                assert_eq!(repo.session_artifacts("old").unwrap_err(), code);
            }
            assert_eq!(fs::read_dir(&root).unwrap().count(), 4);
            assert_eq!(
                fs::read(root.join("sessions.json")).unwrap(),
                b"unrecognized index"
            );
            for dir in ["transcripts", "projections"] {
                let dir = root.join(dir);
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
                assert_eq!(
                    fs::read(dir.join("old.events.jsonl.attempt")).unwrap(),
                    b"pending"
                );
            }
        });
    }

    #[test]
    fn layout_one_keeps_normal_session_and_writer_startup() {
        crate::user_data::in_private_test_process(|| {
            let root = crate::user_data::resolve_data_root().unwrap();
            let marker = root.join("layout.json");
            for session in ["absent", "explicit"] {
                if session == "explicit" {
                    fs::write(&marker, br#"{"version":1}"#).unwrap();
                }
                transcript_startup::recover_at_startup(session).unwrap();
                crate::sessions::register_session(session).unwrap();
                assert!(crate::sessions::find_session(session).is_some());
                let writer = TranscriptWriter::spawn(session).unwrap();
                assert!(writer.shutdown_with_timeout(std::time::Duration::from_secs(5)));
                assert!(
                    root.join("transcripts")
                        .join(format!("{session}.jsonl"))
                        .is_file()
                );
                assert_eq!(marker.exists(), session == "explicit");
            }
        });
    }

    fn transcript_event(
        span_id: &str,
        revision_number: u64,
        text: &str,
        received_at_ms: u64,
    ) -> TranscriptEvent {
        TranscriptEvent {
            span_id: span_id.into(),
            provider: "fixture-asr".into(),
            source_id: "source-1".into(),
            provider_item_id: Some(format!("provider-{span_id}-{revision_number}")),
            transcript_segment_id: Some(format!("segment-{span_id}")),
            speaker_id: Some("speaker-1".into()),
            speaker_label: Some("Speaker 1".into()),
            channel: None,
            text: text.into(),
            start_time: revision_number as f64,
            end_time: revision_number as f64 + 0.75,
            confidence: 0.94,
            is_final: true,
            stability: crate::projections::TranscriptEventStability::Final,
            revision_number,
            supersedes: None,
            turn_id: Some(format!("turn-{revision_number}")),
            end_of_turn: true,
            raw_event_ref: None,
            capture_latency_ms: Some(10),
            asr_latency_ms: Some(80),
            received_at_ms,
        }
    }

    fn speaker_revision(
        span_id: &str,
        revision_number: u64,
        received_at_ms: u64,
    ) -> DiarizationSpanRevision {
        DiarizationSpanRevision {
            identity: None,
            provider_revision_number: None,
            span_id: span_id.into(),
            provider: "fixture-diarizer".into(),
            timeline_id: "session".into(),
            source_id: Some("source-1".into()),
            speaker_id: Some("speaker-1".into()),
            speaker_label: Some("Private Speaker Label".into()),
            provider_speaker_id: Some("provider-speaker-1".into()),
            channel: None,
            start_time: 0.0,
            end_time: 1.0,
            confidence: Some(0.9),
            is_final: true,
            stability: crate::projections::DiarizationEventStability::Final,
            revision_number,
            supersedes: None,
            basis_asr_span_ids: vec!["span-1".into()],
            basis_transcript_segment_ids: vec!["segment-span-1".into()],
            raw_event_ref: None,
            capture_latency_ms: Some(10),
            asr_latency_ms: Some(20),
            received_at_ms,
        }
    }

    fn note_patch(
        sequence: u64,
        basis: crate::projections::ProjectionBasis,
        created_at_ms: u64,
    ) -> ProjectionPatch {
        ProjectionPatch {
            route: None,
            sequence,
            kind: crate::projections::ProjectionKind::Notes,
            llm_request_id: format!("llm-notes-{sequence}"),
            basis,
            operations: vec![crate::projections::ProjectionOperation::UpsertNote {
                speaker_refs: Default::default(),
                id: "note-1".into(),
                title: "Decision".into(),
                body: "Persist the memory repository boundary.".into(),
                tags: vec!["architecture".into()],
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                heading_level: None,
            }],
            confidence: 0.91,
            provenance: crate::projections::ProjectionProvenance {
                provider: "openrouter".into(),
                model: "model-a".into(),
                prompt_id: "notes-v1".into(),
                route_id: None,
                model_source: crate::llm::route::ModelIdentitySource::Requested,
                model_placement: None,
            },
            queued_at_ms: Some(created_at_ms.saturating_sub(50)),
            generation_latency_ms: Some(120),
            apply_latency_ms: None,
            basis_currency_at_apply: None,
            created_at_ms,
        }
    }

    fn graph_patch(
        sequence: u64,
        basis: crate::projections::ProjectionBasis,
        created_at_ms: u64,
    ) -> ProjectionPatch {
        ProjectionPatch {
            route: None,
            sequence,
            kind: crate::projections::ProjectionKind::Graph,
            llm_request_id: format!("llm-graph-{sequence}"),
            basis,
            operations: vec![crate::projections::ProjectionOperation::UpsertGraphNode {
                id: "node-repository".into(),
                name: "LocalMemoryRepository".into(),
                entity_type: "architecture_component".into(),
                description: Some("Backend-owned local memory boundary".into()),
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                speaker_origin: None,
            }],
            confidence: 0.88,
            provenance: crate::projections::ProjectionProvenance {
                provider: "openrouter".into(),
                model: "model-a".into(),
                prompt_id: "graph-v1".into(),
                route_id: None,
                model_source: crate::llm::route::ModelIdentitySource::Requested,
                model_placement: None,
            },
            queued_at_ms: Some(created_at_ms.saturating_sub(50)),
            generation_latency_ms: Some(140),
            apply_latency_ms: None,
            basis_currency_at_apply: None,
            created_at_ms,
        }
    }

    fn projection_patch(
        sequence: u64,
        kind: ProjectionKind,
        basis: crate::projections::ProjectionBasis,
        operations: Vec<ProjectionOperation>,
        created_at_ms: u64,
    ) -> ProjectionPatch {
        ProjectionPatch {
            route: None,
            sequence,
            kind,
            llm_request_id: format!("llm-conformance-{sequence}"),
            basis,
            operations,
            confidence: 0.9,
            provenance: ProjectionProvenance {
                provider: "test-provider".into(),
                model: "projection-conformance".into(),
                prompt_id: "repository-replay-parity".into(),
                route_id: None,
                model_source: crate::llm::route::ModelIdentitySource::Requested,
                model_placement: None,
            },
            queued_at_ms: Some(created_at_ms.saturating_sub(25)),
            generation_latency_ms: Some(50),
            apply_latency_ms: Some(5),
            basis_currency_at_apply: None,
            created_at_ms,
        }
    }

    pub(crate) fn assert_repository_replay_parity_conformance(
        repo: &dyn LocalMemoryRepository,
        session_id: &str,
    ) {
        let first_revision = transcript_event(
            "span-conformance-1",
            1,
            "Alice owns the old launch plan.",
            1_000,
        );
        let second_revision = transcript_event(
            "span-conformance-1",
            2,
            "Alice owns the revised launch plan.",
            2_000,
        );
        repo.append_transcript_event(session_id, &first_revision)
            .expect("append first revision");
        repo.append_transcript_event(session_id, &second_revision)
            .expect("append replacement revision");

        let ledger = repo
            .replay_transcript_ledger(session_id)
            .expect("replay replacement revisions");
        assert_eq!(ledger.accepted_event_count, 2);
        assert_eq!(ledger.latest_spans.len(), 1);
        assert_eq!(ledger.latest_spans[0].revision_number, 2);
        assert_eq!(
            ledger.latest_spans[0].text,
            "Alice owns the revised launch plan."
        );
        let basis = ledger.current_basis();

        let notes_seed = projection_patch(
            1,
            ProjectionKind::Notes,
            basis.clone(),
            vec![
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-a".into(),
                    title: "Launch owner".into(),
                    body: "Alice owns the launch plan.".into(),
                    tags: vec!["launch".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-b".into(),
                    title: "Temporary note".into(),
                    body: "This should be removed by a later diff.".into(),
                    tags: vec!["temporary".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
            ],
            3_000,
        );
        let notes_diff = projection_patch(
            2,
            ProjectionKind::Notes,
            basis.clone(),
            vec![
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-a".into(),
                    title: "Launch owner".into(),
                    body: "Alice owns the revised launch plan.".into(),
                    tags: vec!["launch".into(), "revised".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-c".into(),
                    title: "Follow up".into(),
                    body: "Confirm launch readiness next week.".into(),
                    tags: vec!["follow-up".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
                ProjectionOperation::DeleteNote {
                    id: "note-b".into(),
                },
                ProjectionOperation::ReorderNote {
                    id: "note-a".into(),
                    after_id: Some("note-c".into()),
                },
            ],
            4_000,
        );
        let graph_seed = projection_patch(
            1,
            ProjectionKind::Graph,
            basis.clone(),
            vec![
                ProjectionOperation::UpsertGraphNode {
                    id: "person-alice".into(),
                    name: "Alice".into(),
                    entity_type: "Person".into(),
                    description: Some("Launch owner".into()),
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    speaker_origin: None,
                },
                ProjectionOperation::UpsertGraphNode {
                    id: "project-launch".into(),
                    name: "Launch".into(),
                    entity_type: "Project".into(),
                    description: Some("Revised launch plan".into()),
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    speaker_origin: None,
                },
                ProjectionOperation::UpsertGraphEdge {
                    id: "edge-owns".into(),
                    source: "person-alice".into(),
                    target: "project-launch".into(),
                    relation_type: "owns".into(),
                    label: Some("owns launch".into()),
                    weight: 0.82,
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                },
            ],
            5_000,
        );
        let graph_edge_invalidation = projection_patch(
            2,
            ProjectionKind::Graph,
            basis.clone(),
            vec![ProjectionOperation::InvalidateGraphEdge {
                id: "edge-owns".into(),
            }],
            6_000,
        );
        let graph_node_invalidation = projection_patch(
            3,
            ProjectionKind::Graph,
            basis.clone(),
            vec![ProjectionOperation::InvalidateGraphNode {
                id: "project-launch".into(),
            }],
            7_000,
        );

        for patch in [
            &notes_seed,
            &graph_seed,
            &notes_diff,
            &graph_edge_invalidation,
            &graph_node_invalidation,
        ] {
            repo.append_projection_patch(session_id, patch)
                .expect("append projection patch");
        }

        let replay = repo
            .replay_projection_state(session_id)
            .expect("replay projection state");
        assert_eq!(replay.validation.checked_patch_count, 5);
        assert_eq!(replay.validation.invalid_patch_count, 0);

        let notes = &replay.state.notes;
        assert_eq!(notes.last_sequence, 2);
        assert_eq!(
            notes
                .notes
                .iter()
                .map(|note| note.id.as_str())
                .collect::<Vec<_>>(),
            vec!["note-c", "note-a"]
        );
        assert_eq!(notes.notes[1].body, "Alice owns the revised launch plan.");
        assert!(notes.notes.iter().all(|note| note.id != "note-b"));

        let graph = &replay.state.graph;
        assert_eq!(graph.last_sequence, 3);
        let launch = graph
            .nodes
            .iter()
            .find(|node| node.id == "project-launch")
            .expect("launch node exists");
        assert_eq!(launch.valid_until_ms, Some(7_000));
        let owns = graph
            .edges
            .iter()
            .find(|edge| edge.id == "edge-owns")
            .expect("owns edge exists");
        assert_eq!(owns.valid_until_ms, Some(6_000));
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|node| node.valid_until_ms.is_none())
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            vec!["person-alice"]
        );
        assert!(
            graph.edges.iter().all(|edge| edge.valid_until_ms.is_some()),
            "edge invalidation should leave no active edges"
        );

        repo.save_materialized_notes(session_id, &replay.state.notes)
            .expect("save replayed notes");
        repo.save_materialized_graph(session_id, &replay.state.graph)
            .expect("save replayed graph");
        assert_eq!(
            repo.load_materialized_projection_state(session_id)
                .expect("load materialized projection state"),
            replay.state
        );

        let stale_session_id = format!("{session_id}-stale");
        let latest = transcript_event("span-stale", 2, "Latest transcript text.", 2_000);
        let stale = transcript_event("span-stale", 1, "Stale transcript text.", 3_000);
        match repo.transcript_commit_path(&stale_session_id) {
            Ok(path) => {
                // Seed historical corruption directly. The file writer now
                // rejects the stale second row before issuing a receipt.
                for row in [&latest, &stale] {
                    append_jsonl(row, &path, "legacy transcript").expect("seed stale history");
                }
            }
            Err(canonical_log::TranscriptCommitError::UnsupportedRepository) => {
                for row in [&latest, &stale] {
                    repo.append_transcript_event(&stale_session_id, row)
                        .expect("seed repository replay fixture");
                }
            }
            Err(error) => panic!("resolve replay fixture: {error:?}"),
        }
        let error = repo
            .replay_transcript_ledger(&stale_session_id)
            .expect_err("stale transcript replay must fail");
        assert!(
            error.contains("StaleTranscriptRevision")
                || error.contains(&format!(
                    "{:?}",
                    TranscriptLedgerError::StaleTranscriptRevision {
                        span_id: "span-stale".into(),
                        current_revision: 2,
                        incoming_revision: 1,
                    }
                )),
            "unexpected stale replay error: {error}"
        );
    }

    fn sample_agent_proposal(id: &str, kind: AgentProposalKind) -> AgentProposalPayload {
        AgentProposalPayload {
            id: id.into(),
            source_segment_id: "span-live-1".into(),
            source_id: "default-mic".into(),
            speaker_label: Some("Speaker 1".into()),
            kind,
            title: "Follow up on launch risk".into(),
            body: "Review this for an action item, decision, or relationship: launch risk".into(),
            confidence: 0.86,
            created_at_ms: 1_700_000_000_000,
            signal: None,
            decision_provenance: None,
        }
    }

    fn sample_live_assist_card(
        session_id: &str,
        id: &str,
        status: LiveAssistCardStatus,
    ) -> LiveAssistCardRecord {
        let projection_patch_sequence =
            matches!(status, LiveAssistCardStatus::Approved).then_some(3);
        let outcome = matches!(status, LiveAssistCardStatus::Approved).then(|| AgentActionResult {
            proposal_id: id.into(),
            action: "graph_update".into(),
            message: "Approved live assist card".into(),
            graph_updated: true,
            timestamp_ms: 1_700_000_000_100,
        });
        LiveAssistCardRecord {
            session_id: session_id.into(),
            proposal: sample_agent_proposal(id, AgentProposalKind::GraphSuggestion),
            status,
            source_span_ids: vec!["span-live-1".into()],
            graph_context_ids: Vec::new(),
            outcome,
            projection_patch_sequence,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_100,
            origin: None,
            answer: None,
            signal: None,
            decision_provenance: None,
        }
    }

    fn sample_card_answer(status: CardAnswerStatus, requested_by: CardOrigin) -> CardAnswer {
        CardAnswer {
            status,
            text: if matches!(status, CardAnswerStatus::Failed) {
                String::new()
            } else {
                "The migration deadline moved to Friday.".into()
            },
            truncated: false,
            evidence_span_ids: vec!["span-live-1".into()],
            evidence_graph_ids: Vec::new(),
            notes_last_sequence: None,
            route_id: "route.openrouter".into(),
            requested_by,
            finish_reason: Some("stop".into()),
            diagnostic: None,
            total_tokens: Some(64),
            answered_at_ms: 1_700_000_000_200,
        }
    }

    fn sample_promotion_payload() -> ApprovedOrgPayload {
        ApprovedOrgPayload {
            kind: OrgKnowledgeKind::Note,
            title: Some("Approved summary".into()),
            body: Some("Redacted approved body.".into()),
            fields: BTreeMap::from([("topic".into(), json!("roadmap"))]),
            approved_payload_hash: "sha256:approved".into(),
        }
    }

    fn sample_promotion_acl() -> PromotionAcl {
        PromotionAcl {
            acl_policy_id: "acl-workspace".into(),
            acl_visibility: AclVisibility::Workspace,
            acl_principals: vec!["workspace:workspace-1".into()],
            acl_inheritance_mode: AclInheritanceMode::NarrowerOfSourceAndTarget,
        }
    }

    fn sample_promotion_retention() -> PromotionRetention {
        PromotionRetention {
            retention_policy_id: "retention-org-memory".into(),
            retention_legal_basis: "user_approved_org_memory".into(),
            retention_category: RetentionCategory::OrgKnowledge,
            expires_at_ms: None,
            delete_behavior: DeleteBehavior::RetractRemote,
        }
    }

    fn sample_source_reference() -> PromotionSourceReference {
        PromotionSourceReference {
            source_object_type: PromotionSourceObjectType::MaterializedNote,
            source_object_id: "note-1".into(),
            source_object_version: "sequence:7".into(),
            source_session_id: "session-1".into(),
            source_span_ids: vec!["span-1".into()],
            source_projection_sequence: Some(7),
            source_basis_hash: "sha256:basis".into(),
            source_hash: "sha256:source".into(),
            source_basis: crate::projections::ProjectionBasis {
                span_revisions: vec![crate::projections::ProjectionBasisSpan {
                    span_id: "span-1".into(),
                    revision_number: 2,
                }],
                covered_prefix: None,
                diarization_span_revisions: Vec::new(),
                transcript_hash: "sha256:transcript".into(),
                summarized_through_revision: None,
            },
            source_provenance: PromotionSourceProvenance {
                asr_provider: Some("soniox".into()),
                source_id: Some("default-mic".into()),
                speaker_ids: vec!["speaker-local-1".into()],
                span_revisions: vec![crate::projections::ProjectionBasisSpan {
                    span_id: "span-1".into(),
                    revision_number: 2,
                }],
                llm: Some(crate::projections::ProjectionProvenance {
                    provider: "openrouter".into(),
                    model: "model-a".into(),
                    prompt_id: "projection-v1".into(),
                    route_id: None,
                    model_source: crate::llm::route::ModelIdentitySource::Requested,
                    model_placement: None,
                }),
                confidence: Some(0.91),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_100,
            },
        }
    }

    fn sample_promotion_draft() -> PromotionDraft {
        PromotionDraft {
            id: "promotion-draft-1".into(),
            schema_version: PROMOTION_SCHEMA_VERSION,
            created_at_ms: 1_700_000_000_000,
            actor: PromotionActor {
                actor_user_id: "user-1".into(),
                actor_local_profile_id: Some("profile-1".into()),
                actor_device_id: "device-1".into(),
                delegated_service_id: None,
            },
            target: PromotionTarget {
                source_workspace_id: Some("local-workspace".into()),
                target_org_id: "org-1".into(),
                target_workspace_id: "workspace-1".into(),
                target_collection_id: Some("collection-1".into()),
            },
            source: sample_source_reference(),
            candidate_payload_hash: "sha256:candidate".into(),
            requested_redaction_fields: vec!["speaker_name".into()],
            reviewer_user_id: Some("reviewer-1".into()),
            note_redacted: Some("Candidate requires speaker redaction before approval.".into()),
            status: PromotionStatus::Draft,
        }
    }

    fn sample_promotion_event() -> PromotionEvent {
        PromotionEvent {
            id: "promotion-1".into(),
            schema_version: PROMOTION_SCHEMA_VERSION,
            created_at_ms: 1_700_000_000_000,
            actor: PromotionActor {
                actor_user_id: "user-1".into(),
                actor_local_profile_id: Some("profile-1".into()),
                actor_device_id: "device-1".into(),
                delegated_service_id: None,
            },
            target: PromotionTarget {
                source_workspace_id: Some("local-workspace".into()),
                target_org_id: "org-1".into(),
                target_workspace_id: "workspace-1".into(),
                target_collection_id: Some("collection-1".into()),
            },
            source: sample_source_reference(),
            redaction: PromotionRedactionSummary {
                redaction_policy_id: "policy-1".into(),
                redaction_policy_version: "2026-06-26".into(),
                redaction_snapshot_hash: "sha256:redaction".into(),
                redaction_diff: vec![RedactionDiffEntry {
                    field: "body".into(),
                    reason: "speaker_name".into(),
                    before_hash: "sha256:before".into(),
                    after_hash: "sha256:after".into(),
                }],
                redacted_fields: vec!["speaker_name".into()],
                manual_redaction_overrides: vec!["alias-speaker-a".into()],
            },
            reviewer_user_id: "reviewer-1".into(),
            approved_payload_hash: "sha256:approved".into(),
            payload_snapshot: sample_promotion_payload(),
            acl: sample_promotion_acl(),
            retention: sample_promotion_retention(),
            sync: PromotionSyncSnapshot {
                target_kind: PromotionSyncTargetKind::Disabled,
                sync_target_id: None,
                status: PromotionSyncStatus::NotConfigured,
                remote_id: None,
                remote_revision: None,
                remote_etag: None,
                sync_error_code: None,
                sync_error_message_redacted: None,
            },
            lineage: PromotionLineage {
                parent_promotion_id: None,
                supersedes_promotion_id: None,
                conflict_group_id: Some("conflict-group-1".into()),
            },
            conflict_state: PromotionConflictState::None,
            requested_at_ms: 1_700_000_000_000,
            approved_at_ms: Some(1_700_000_000_100),
            status: PromotionStatus::ApprovedLocal,
        }
    }

    fn sample_promotion_revocation_request() -> PromotionRevocationRequest {
        PromotionRevocationRequest {
            id: "revocation-request-1".into(),
            schema_version: PROMOTION_SCHEMA_VERSION,
            promotion_event_id: "promotion-1".into(),
            org_knowledge_item_id: "org-item-1".into(),
            requested_by_user_id: "reviewer-1".into(),
            requested_at_ms: 1_700_000_000_200,
            reason_code: "source_retracted".into(),
            reason_redacted: "Reviewer requested retraction after source review.".into(),
            target_kind: PromotionSyncTargetKind::Disabled,
        }
    }

    fn sample_redaction_snapshot() -> RedactionSnapshot {
        RedactionSnapshot {
            id: "redaction-1".into(),
            schema_version: PROMOTION_SCHEMA_VERSION,
            promotion_event_id: "promotion-1".into(),
            source_object_type: PromotionSourceObjectType::MaterializedNote,
            source_object_id: "note-1".into(),
            policy_id: "policy-1".into(),
            policy_version: "2026-06-26".into(),
            redacted_fields: vec!["speaker_name".into()],
            removed_span_ids: vec!["span-private".into()],
            speaker_alias_map: BTreeMap::from([("speaker-local-1".into(), "Speaker A".into())]),
            entity_alias_map: BTreeMap::new(),
            manual_overrides: vec!["remove private name".into()],
            payload_before_hash: "sha256:before".into(),
            payload_after_hash: "sha256:after".into(),
            approved_payload_hash: "sha256:approved".into(),
            reviewed_by_user_id: "reviewer-1".into(),
            reviewed_at_ms: 1_700_000_000_100,
        }
    }

    fn sample_org_knowledge_item() -> OrgKnowledgeItem {
        OrgKnowledgeItem {
            id: "org-item-1".into(),
            schema_version: PROMOTION_SCHEMA_VERSION,
            org_id: "org-1".into(),
            workspace_id: "workspace-1".into(),
            kind: OrgKnowledgeKind::Note,
            current_revision_id: "org-item-1-r1".into(),
            revision_number: 1,
            title: Some("Approved summary".into()),
            body: Some("Redacted approved body.".into()),
            tags: vec!["roadmap".into()],
            content_hash: "sha256:content".into(),
            redacted_payload: sample_promotion_payload(),
            graph_subject_id: None,
            graph_object_id: None,
            relation_type: None,
            confidence: Some(0.91),
            source_promotion_event_id: "promotion-1".into(),
            promotion_event_ids: vec!["promotion-1".into()],
            source_local_object_fingerprint: "sha256:local-object".into(),
            source_session_fingerprint: "sha256:session".into(),
            provenance_summary: "Approved redacted note from session-1".into(),
            full_provenance_pointer: "promotion://promotion-1".into(),
            acl: sample_promotion_acl(),
            retention: sample_promotion_retention(),
            created_by_user_id: "reviewer-1".into(),
            created_at_ms: 1_700_000_000_100,
            updated_at_ms: 1_700_000_000_100,
            valid_from_ms: 1_700_000_000_100,
            valid_until_ms: None,
            deleted_at_ms: None,
            delete_reason: None,
            state: OrgKnowledgeState::Active,
            conflict_state: PromotionConflictState::None,
            sync_state: PromotionSyncSnapshot {
                target_kind: PromotionSyncTargetKind::Disabled,
                sync_target_id: None,
                status: PromotionSyncStatus::NotConfigured,
                remote_id: None,
                remote_revision: None,
                remote_etag: None,
                sync_error_code: None,
                sync_error_message_redacted: None,
            },
            remote_revision: None,
        }
    }

    fn sample_sync_state() -> PromotionSyncState {
        PromotionSyncState {
            promotion_event_id: "promotion-1".into(),
            target_kind: PromotionSyncTargetKind::ApiServer,
            remote_id: None,
            remote_revision: None,
            remote_etag: None,
            queued_at_ms: Some(1_700_000_000_100),
            last_attempt_at_ms: None,
            last_success_at_ms: None,
            retry_count: 0,
            status: PromotionSyncStatus::Queued,
            last_error_code: None,
            last_error_message_redacted: None,
        }
    }

    #[test]
    fn file_memory_repository_retains_150_rows_in_order() {
        let dir = unique_tempdir("session-index-retention");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let ids: Vec<_> = (0..150).map(|n| format!("fixture-{n:03}")).collect();
        for id in &ids {
            repo.register_session(id).unwrap();
        }

        let rows = repo.load_session_index().unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(rows.len(), 150);
        assert!(rows.iter().map(|row| &row.id).eq(ids.iter().rev()));
    }

    #[test]
    fn file_memory_repository_manages_session_metadata_in_explicit_root() {
        let dir = unique_tempdir("sessions");
        let repo = FileMemoryRepository::with_data_root(&dir);

        repo.register_session("session-1")
            .expect("register session");
        repo.update_session_stats("session-1", 7, 2, 3)
            .expect("update stats");
        repo.finalize_session("session-1")
            .expect("finalize session");

        let index = repo.load_session_index().expect("load index");
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].id, "session-1");
        assert_eq!(index[0].status, "complete");
        assert_eq!(index[0].segment_count, 7);
        assert_eq!(index[0].speaker_count, 2);
        assert_eq!(index[0].entity_count, 3);
        assert!(index[0].transcript_path.is_empty());
        assert!(index[0].graph_path.is_empty());

        let found = repo
            .find_session("session-1")
            .expect("find session")
            .expect("session exists");
        assert_eq!(found.id, "session-1");

        let artifacts = repo
            .session_artifact_paths("session-1")
            .expect("artifact paths");
        assert!(artifacts.contains(&dir.join("transcripts").join("session-1.jsonl")));
        assert!(artifacts.contains(&dir.join("graphs").join("session-1.json")));
        assert!(
            artifacts
                .iter()
                .any(|path| path.ends_with("session-1.events.jsonl")),
            "repository must expose transcript/projection event artifacts"
        );
        assert!(
            artifacts
                .iter()
                .any(|path| path.ends_with("session-1.materialized.json")),
            "repository must expose materialized graph artifact"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_refuses_to_overwrite_malformed_explicit_index() {
        let dir = unique_tempdir("sessions-malformed-index");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let index_path = repo.sessions_index_path().expect("sessions index path");
        fs::create_dir_all(index_path.parent().expect("index parent")).expect("create index root");
        let malformed = b"{ definitely-not-valid-json";
        fs::write(&index_path, malformed).expect("write malformed index");

        for result in [
            repo.register_session("session-new"),
            repo.update_session_stats("session-new", 1, 1, 1),
            repo.finalize_session("session-new"),
        ] {
            let error = result.expect_err("malformed index must fail closed");
            assert!(error.contains("refusing mutation"), "{error}");
            assert_eq!(
                fs::read(&index_path).expect("read original index"),
                malformed
            );
        }

        let backup_exists = fs::read_dir(index_path.parent().expect("index parent"))
            .expect("read index root")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sessions.json.corrupt-")
            });
        assert!(backup_exists, "a diagnostic backup should be preserved");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_round_trips_events_replay_and_materialized_state() {
        let dir = unique_tempdir("roundtrip");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "memory-session-1";
        let first = transcript_event("span-1", 1, "We need a memory boundary.", 1_000);
        let second = transcript_event("span-2", 1, "The file adapter stays default.", 3_000);

        repo.append_transcript_event(session_id, &first)
            .expect("append first transcript event");
        repo.append_transcript_event(session_id, &second)
            .expect("append second transcript event");
        assert_eq!(
            repo.load_transcript_events(session_id)
                .expect("load transcript events"),
            vec![first.clone(), second.clone()]
        );

        let basis_one = crate::projections::ProjectionBasis::from_transcript_events(
            std::slice::from_ref(&first),
        );
        let basis_two = crate::projections::ProjectionBasis::from_transcript_events(&[
            first.clone(),
            second.clone(),
        ]);
        let notes_patch = note_patch(1, basis_one, 2_000);
        let graph_patch = graph_patch(2, basis_two, 4_000);
        repo.append_projection_patch(session_id, &notes_patch)
            .expect("append notes patch");
        repo.append_projection_patch(session_id, &graph_patch)
            .expect("append graph patch");

        assert_eq!(
            repo.load_projection_patches(session_id)
                .expect("load projection patches"),
            vec![notes_patch.clone(), graph_patch.clone()]
        );
        let ledger = repo
            .replay_transcript_ledger(session_id)
            .expect("replay transcript ledger");
        assert_eq!(ledger.latest_spans.len(), 2);

        let replay = repo
            .replay_projection_state(session_id)
            .expect("replay projection state");
        assert_eq!(replay.validation.invalid_patch_count, 0);
        assert_eq!(replay.state.notes.notes.len(), 1);
        assert_eq!(replay.state.graph.nodes.len(), 1);
        assert_eq!(replay.state.graph.nodes[0].id, "node-repository");

        repo.save_materialized_notes(session_id, &replay.state.notes)
            .expect("save materialized notes");
        repo.save_materialized_graph(session_id, &replay.state.graph)
            .expect("save materialized graph");
        let materialized = repo
            .load_materialized_projection_state(session_id)
            .expect("load materialized state");
        assert_eq!(materialized.notes.notes[0].id, "note-1");
        assert_eq!(materialized.graph.nodes[0].name, "LocalMemoryRepository");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_replays_speaker_bearing_projection_basis() {
        let dir = unique_tempdir("speaker-bearing-projection-replay");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "memory-session-speaker-replay";
        let transcript = transcript_event("span-1", 1, "Speaker-aware basis.", 1_000);
        let speaker = speaker_revision("speaker-span-1", 1, 1_100);
        let basis = crate::projections::ProjectionBasis::from_transcript_events_and_speaker_spans(
            std::slice::from_ref(&transcript),
            &[crate::projections::ProjectionBasisSpan {
                span_id: speaker.span_id.clone(),
                revision_number: speaker.revision_number,
            }],
        );
        let patch = note_patch(1, basis, 1_200);

        repo.append_transcript_event(session_id, &transcript)
            .expect("append transcript event");
        repo.append_diarization_span_revision(session_id, &speaker)
            .expect("append speaker revision");
        repo.append_projection_patch(session_id, &patch)
            .expect("append projection patch");

        let replay = repo
            .replay_projection_state(session_id)
            .expect("speaker-aware repository replay");
        assert_eq!(replay.validation.checked_patch_count, 1);
        assert_eq!(replay.validation.invalid_patch_count, 0);
        assert_eq!(replay.state.notes.last_sequence, 1);
        assert_eq!(replay.state.notes.notes.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_restores_full_session_projection_after_artifact_loss() {
        let dir = unique_tempdir("restore-full-session-projection");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "memory-session-restore";
        let first = transcript_event(
            "span-restore-1",
            1,
            "Alice confirmed the backend repository boundary.",
            1_000,
        );
        let second = transcript_event(
            "span-restore-2",
            1,
            "Bob will verify projection replay after artifact loss.",
            2_000,
        );

        for event in [&first, &second] {
            repo.append_transcript_event(session_id, event)
                .expect("append transcript event");
        }

        let basis = crate::projections::ProjectionBasis::from_transcript_events(&[
            first.clone(),
            second.clone(),
        ]);
        let notes_seed = projection_patch(
            1,
            ProjectionKind::Notes,
            basis.clone(),
            vec![ProjectionOperation::UpsertNote {
                speaker_refs: Default::default(),
                id: "note-restore-summary".into(),
                title: "Repository restore".into(),
                body: "Materialized notes can be rebuilt from transcript and projection events."
                    .into(),
                tags: vec!["persistence".into(), "projection".into()],
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                heading_level: None,
            }],
            3_000,
        );
        let graph_seed = projection_patch(
            1,
            ProjectionKind::Graph,
            basis.clone(),
            vec![
                ProjectionOperation::UpsertGraphNode {
                    id: "person-alice".into(),
                    name: "Alice".into(),
                    entity_type: "Person".into(),
                    description: Some("Confirmed the repository boundary".into()),
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    speaker_origin: None,
                },
                ProjectionOperation::UpsertGraphNode {
                    id: "task-restore".into(),
                    name: "Projection replay restore".into(),
                    entity_type: "Task".into(),
                    description: Some("Verify restore after materialized artifact loss".into()),
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    speaker_origin: None,
                },
                ProjectionOperation::UpsertGraphEdge {
                    id: "edge-alice-restore".into(),
                    source: "person-alice".into(),
                    target: "task-restore".into(),
                    relation_type: "confirmed".into(),
                    label: Some("confirmed restore work".into()),
                    weight: 0.84,
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                },
            ],
            4_000,
        );
        let notes_update = projection_patch(
            2,
            ProjectionKind::Notes,
            basis,
            vec![
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-restore-summary".into(),
                    title: "Repository restore".into(),
                    body:
                        "Transcript events plus projection patches rebuild notes and graph state."
                            .into(),
                    tags: vec!["persistence".into(), "projection".into(), "replay".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
                ProjectionOperation::UpsertNote {
                    speaker_refs: Default::default(),
                    id: "note-restore-risk".into(),
                    title: "Remaining command gap".into(),
                    body: "load_session state isolation still needs command-level coverage.".into(),
                    tags: vec!["follow-up".into()],
                    evidence: crate::claim_evidence::EvidenceAnchor::default(),
                    heading_level: None,
                },
            ],
            5_000,
        );

        for patch in [&notes_seed, &graph_seed, &notes_update] {
            repo.append_projection_patch(session_id, patch)
                .expect("append projection patch");
        }

        let expected = repo
            .replay_projection_state(session_id)
            .expect("replay expected projection state");
        assert_eq!(expected.validation.checked_patch_count, 3);
        assert_eq!(expected.validation.invalid_patch_count, 0);
        assert_eq!(expected.state.notes.last_sequence, 2);
        assert_eq!(expected.state.notes.notes.len(), 2);
        assert_eq!(expected.state.graph.last_sequence, 1);
        assert_eq!(expected.state.graph.nodes.len(), 2);
        assert_eq!(expected.state.graph.edges.len(), 1);

        let mut stale_notes = expected.state.notes.clone();
        stale_notes.last_sequence = 0;
        stale_notes.notes[0].body = "Stale materialized notes artifact.".into();
        let mut stale_graph = expected.state.graph.clone();
        stale_graph.last_sequence = 0;
        stale_graph.nodes[0].name = "Stale graph artifact".into();
        repo.save_materialized_notes(session_id, &stale_notes)
            .expect("save stale notes artifact");
        repo.save_materialized_graph(session_id, &stale_graph)
            .expect("save stale graph artifact");

        let loaded_stale = repo
            .load_materialized_projection_state(session_id)
            .expect("load stale materialized state");
        assert_ne!(loaded_stale, expected.state);
        assert_eq!(
            loaded_stale.notes.notes[0].body,
            "Stale materialized notes artifact."
        );
        assert_eq!(loaded_stale.graph.nodes[0].name, "Stale graph artifact");

        let replay_from_stale_artifacts = repo
            .replay_projection_state(session_id)
            .expect("replay ignores stale materialized artifacts");
        assert_eq!(replay_from_stale_artifacts.state, expected.state);
        repo.save_materialized_notes(session_id, &replay_from_stale_artifacts.state.notes)
            .expect("repair notes from replay");
        repo.save_materialized_graph(session_id, &replay_from_stale_artifacts.state.graph)
            .expect("repair graph from replay");
        assert_eq!(
            repo.load_materialized_projection_state(session_id)
                .expect("load repaired materialized state"),
            expected.state
        );

        fs::remove_file(repo.notes_path(session_id).expect("notes path"))
            .expect("remove materialized notes artifact");
        fs::remove_file(
            repo.materialized_graph_path(session_id)
                .expect("materialized graph path"),
        )
        .expect("remove materialized graph artifact");

        let missing_materialized = repo
            .load_materialized_projection_state(session_id)
            .expect("missing materialized artifacts load as empty defaults");
        assert!(missing_materialized.notes.notes.is_empty());
        assert!(missing_materialized.graph.nodes.is_empty());
        assert!(missing_materialized.graph.edges.is_empty());

        let restarted = FileMemoryRepository::with_data_root(&dir);
        let replay_after_artifact_loss = restarted
            .replay_projection_state(session_id)
            .expect("replay after materialized artifact loss");
        assert_eq!(replay_after_artifact_loss.state, expected.state);
        restarted
            .save_materialized_notes(session_id, &replay_after_artifact_loss.state.notes)
            .expect("resave notes after artifact loss");
        restarted
            .save_materialized_graph(session_id, &replay_after_artifact_loss.state.graph)
            .expect("resave graph after artifact loss");
        assert_eq!(
            restarted
                .load_materialized_projection_state(session_id)
                .expect("load restored materialized state"),
            expected.state
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_replay_skips_invalid_historical_projection_basis_and_reports_error() {
        let dir = unique_tempdir("invalid-historical-basis");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "memory-session-invalid-basis";
        let first = transcript_event("span-retcon", 1, "The old transcript text.", 1_000);
        let corrected = transcript_event("span-retcon", 2, "The corrected transcript text.", 2_000);

        repo.append_transcript_event(session_id, &first)
            .expect("append first transcript revision");
        repo.append_transcript_event(session_id, &corrected)
            .expect("append corrected transcript revision");

        let stale_basis = crate::projections::ProjectionBasis::from_transcript_events(
            std::slice::from_ref(&first),
        );
        let current_basis = crate::projections::ProjectionBasis::from_transcript_events(
            std::slice::from_ref(&corrected),
        );
        let stale_patch = projection_patch(
            1,
            ProjectionKind::Notes,
            stale_basis,
            vec![ProjectionOperation::UpsertNote {
                speaker_refs: Default::default(),
                id: "note-stale".into(),
                title: "Stale patch".into(),
                body: "This patch was based on a superseded transcript revision.".into(),
                tags: vec!["stale".into()],
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                heading_level: None,
            }],
            3_000,
        );
        let repair_patch = projection_patch(
            2,
            ProjectionKind::Notes,
            current_basis,
            vec![ProjectionOperation::UpsertNote {
                speaker_refs: Default::default(),
                id: "note-current".into(),
                title: "Current patch".into(),
                body: "This patch uses the corrected transcript revision.".into(),
                tags: vec!["current".into()],
                evidence: crate::claim_evidence::EvidenceAnchor::default(),
                heading_level: None,
            }],
            4_000,
        );

        // Seed a predecessor's legacy row whose transcript was already revised.
        // The activated writer refuses to create this history.
        let path = repo.projection_events_path(session_id).unwrap();
        append_jsonl(&stale_patch, &path, "legacy projection").unwrap();
        repo.append_projection_patch(session_id, &repair_patch)
            .expect("append repair projection patch");

        let replay = repo
            .replay_projection_state(session_id)
            .expect("replay with historical validation report");
        assert_eq!(replay.validation.checked_patch_count, 2);
        assert_eq!(replay.validation.invalid_patch_count, 1);
        assert!(matches!(
            replay.validation.errors.first(),
            Some(HistoricalProjectionValidationError::StaleBasis {
                sequence: 1,
                kind: ProjectionKind::Notes,
                staleness: ProjectionBasisStaleness::StaleSpanRevision {
                    span_id,
                    current_revision: 2,
                    basis_revision: 1,
                },
            }) if span_id == "span-retcon"
        ));
        assert_eq!(replay.state.notes.last_sequence, 2);
        assert_eq!(
            replay
                .state
                .notes
                .notes
                .iter()
                .map(|note| note.id.as_str())
                .collect::<Vec<_>>(),
            vec!["note-current"]
        );

        repo.save_materialized_notes(session_id, &replay.state.notes)
            .expect("save valid replayed notes");
        assert_eq!(
            repo.load_materialized_notes(session_id)
                .expect("load materialized notes")
                .expect("notes artifact exists")
                .notes
                .iter()
                .map(|note| note.id.as_str())
                .collect::<Vec<_>>(),
            vec!["note-current"]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_event_writer_can_append_through_repository_handle() {
        let dir = unique_tempdir("repository-transcript-writer");
        let repo = Arc::new(FileMemoryRepository::with_data_root(&dir));
        let repository: Arc<dyn LocalMemoryRepository> = repo.clone();
        let session_id = "repository-writer-session";
        let first = transcript_event(
            "span-repo-1",
            1,
            "Repository-backed transcript write.",
            1_000,
        );
        let second = transcript_event("span-repo-2", 1, "File writer stays default.", 2_000);
        let writer =
            TranscriptEventWriter::repository(session_id, repository).expect("repository writer");

        writer.append(&first).unwrap();
        writer.append(&second).unwrap();
        assert_eq!(writer.shutdown_result(None), Ok(true));

        assert_eq!(
            repo.load_transcript_events(session_id)
                .expect("load repository transcript events"),
            vec![first, second]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn projection_event_writer_can_append_through_repository_handle() {
        let dir = unique_tempdir("repository-projection-writer");
        let repo = Arc::new(FileMemoryRepository::with_data_root(&dir));
        let repository: Arc<dyn LocalMemoryRepository> = repo.clone();
        let session_id = "repository-projection-session";
        let event = transcript_event("span-projection-repo", 1, "Project this span.", 1_000);
        let basis = crate::projections::ProjectionBasis::from_transcript_events(
            std::slice::from_ref(&event),
        );
        let notes_patch = note_patch(1, basis.clone(), 2_000);
        let graph_patch = graph_patch(2, basis, 3_000);
        repo.append_transcript_event(session_id, &event)
            .expect("seed verified transcript basis");
        let writer =
            ProjectionEventWriter::repository(session_id, repository).expect("repository writer");

        assert!(writer.append(&notes_patch));
        assert!(writer.append(&graph_patch));
        assert!(
            writer.shutdown_with_timeout(std::time::Duration::from_secs(2)),
            "repository writer should drain and join"
        );

        assert_eq!(
            repo.load_projection_patches(session_id)
                .expect("load repository projection patches"),
            vec![notes_patch, graph_patch]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_passes_replay_parity_conformance_suite() {
        let dir = unique_tempdir("replay-parity-conformance");
        let repo = FileMemoryRepository::with_data_root(&dir);

        super::repository_conformance::assert_repository_replay_parity_conformance(
            &repo,
            "replay-parity-session",
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_persists_live_assist_cards_and_outcomes() {
        let dir = unique_tempdir("live-assist-cards");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-live-assist";
        let pending =
            sample_live_assist_card(session_id, "card-pending", LiveAssistCardStatus::Pending);
        let approved =
            sample_live_assist_card(session_id, "card-approved", LiveAssistCardStatus::Approved);
        let dismissed = sample_live_assist_card(
            session_id,
            "card-dismissed",
            LiveAssistCardStatus::Dismissed,
        );

        repo.upsert_live_assist_card(session_id, &pending)
            .expect("upsert pending card");
        repo.upsert_live_assist_card(session_id, &approved)
            .expect("upsert approved card");
        repo.upsert_live_assist_card(session_id, &dismissed)
            .expect("upsert dismissed card");

        let restarted = FileMemoryRepository::with_data_root(&dir);
        assert_eq!(
            restarted
                .load_live_assist_card_audit(session_id)
                .expect("live assist audit survives restart"),
            vec![pending.clone(), approved.clone(), dismissed.clone()]
        );
        assert_eq!(
            restarted
                .load_live_assist_cards(session_id)
                .expect("current live assist cards survive restart"),
            vec![approved.clone(), dismissed, pending]
        );
        assert_eq!(
            approved
                .outcome
                .as_ref()
                .map(|outcome| outcome.action.as_str()),
            Some("graph_update")
        );
        assert_eq!(approved.projection_patch_sequence, Some(3));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Card writes land from several threads at once, each rewriting the
    /// session's current-cards file: every card written survives, and the
    /// audit holds one row for each.
    #[test]
    fn concurrent_live_assist_card_writes_in_one_session_keep_every_card() {
        const WRITERS: usize = 8;
        const CARDS_EACH: usize = 6;
        let dir = unique_tempdir("live-assist-concurrent");
        let session_id = "session-live-assist";
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let dir = &dir;
                scope.spawn(move || {
                    let repo = FileMemoryRepository::with_data_root(dir);
                    for card in 0..CARDS_EACH {
                        let card = sample_live_assist_card(
                            session_id,
                            &format!("card-{writer}-{card}"),
                            LiveAssistCardStatus::Pending,
                        );
                        repo.upsert_live_assist_card(session_id, &card)
                            .expect("upsert a card");
                    }
                });
            }
        });

        let repo = FileMemoryRepository::with_data_root(&dir);
        assert_eq!(
            repo.load_live_assist_cards(session_id)
                .expect("current cards")
                .len(),
            WRITERS * CARDS_EACH
        );
        assert_eq!(
            repo.load_live_assist_card_audit(session_id)
                .expect("audit")
                .len(),
            WRITERS * CARDS_EACH
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_rejects_live_assist_cards_without_citations_or_outcome() {
        let dir = unique_tempdir("live-assist-invalid");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-live-assist";
        let mut no_citation = sample_live_assist_card(
            session_id,
            "card-no-citation",
            LiveAssistCardStatus::Pending,
        );
        no_citation.source_span_ids.clear();
        no_citation.graph_context_ids.clear();

        let error = repo
            .upsert_live_assist_card(session_id, &no_citation)
            .expect_err("live assist cards must cite transcript spans or graph context");
        assert!(
            error.contains("must cite transcript spans or graph context"),
            "unexpected error: {error}"
        );

        let mut missing_outcome = sample_live_assist_card(
            session_id,
            "card-missing-outcome",
            LiveAssistCardStatus::Approved,
        );
        missing_outcome.outcome = None;
        let error = repo
            .upsert_live_assist_card(session_id, &missing_outcome)
            .expect_err("approved live assist cards require outcomes");
        assert!(
            error.contains("requires an outcome"),
            "unexpected error: {error}"
        );
        let mut missing_projection = sample_live_assist_card(
            session_id,
            "card-missing-projection",
            LiveAssistCardStatus::Approved,
        );
        missing_projection.projection_patch_sequence = None;
        let error = repo
            .upsert_live_assist_card(session_id, &missing_projection)
            .expect_err("approved live assist cards require projection patch evidence");
        assert!(
            error.contains("requires a projection patch sequence"),
            "unexpected error: {error}"
        );
        assert!(
            repo.load_live_assist_cards(session_id)
                .expect("load current live assist cards")
                .is_empty(),
            "invalid live assist cards must not materialize"
        );
        assert!(
            repo.load_live_assist_card_audit(session_id)
                .expect("load live assist audit")
                .is_empty(),
            "invalid live assist cards must not enter audit log"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // audio-graph-83cc T1: Q4's narrow `validate_live_assist_card` widening —
    // an empty `source_segment_id` is permitted ONLY when `origin ==
    // CardOrigin::User`; every other origin (including the default
    // `Transcript` a legacy `None` origin implies) keeps the full,
    // pre-existing invariant. Pinned both ways per the ticket's own
    // requirement.
    // -----------------------------------------------------------------------

    #[test]
    fn validate_live_assist_card_q4_widening_accepts_empty_source_segment_id_only_for_user_origin()
    {
        let dir = unique_tempdir("live-assist-q4-user-origin");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-q4-user";

        let mut card =
            sample_live_assist_card(session_id, "card-user-typed", LiveAssistCardStatus::Pending);
        card.origin = Some(CardOrigin::User);
        card.proposal.source_segment_id = String::new();
        // The OTHER half of the citation invariant (spans OR graph context)
        // must still hold independently of this widening — keep a graph
        // context id so this test isolates the `source_segment_id` rule.
        card.source_span_ids = Vec::new();
        card.graph_context_ids = vec!["node-1".into()];

        repo.upsert_live_assist_card(session_id, &card)
            .expect("origin: User with an empty source_segment_id must be accepted");

        let loaded = repo
            .load_live_assist_cards(session_id)
            .expect("load q4-widened card");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].proposal.source_segment_id, "");
        assert_eq!(loaded[0].origin, Some(CardOrigin::User));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_live_assist_card_q4_widening_still_rejects_empty_source_segment_id_for_every_other_origin()
     {
        let dir = unique_tempdir("live-assist-q4-transcript-origin");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-q4-transcript";

        // Explicit `Transcript` origin.
        let mut explicit_transcript = sample_live_assist_card(
            session_id,
            "card-explicit-transcript",
            LiveAssistCardStatus::Pending,
        );
        explicit_transcript.origin = Some(CardOrigin::Transcript);
        explicit_transcript.proposal.source_segment_id = String::new();
        let error = repo
            .upsert_live_assist_card(session_id, &explicit_transcript)
            .expect_err("origin: Transcript must still require source_segment_id");
        assert!(error.contains("source_segment_id is required"), "{error}");

        // Legacy `None` origin (every pre-83cc record) must be treated the
        // same as `Transcript`, not the same as `User`.
        let mut legacy_none_origin = sample_live_assist_card(
            session_id,
            "card-legacy-none-origin",
            LiveAssistCardStatus::Pending,
        );
        legacy_none_origin.origin = None;
        legacy_none_origin.proposal.source_segment_id = String::new();
        let error = repo
            .upsert_live_assist_card(session_id, &legacy_none_origin)
            .expect_err("a legacy None origin must default to the Transcript-strength invariant");
        assert!(error.contains("source_segment_id is required"), "{error}");

        assert!(
            repo.load_live_assist_cards(session_id)
                .expect("load current live assist cards")
                .is_empty(),
            "neither rejected card may have materialized"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // audio-graph-83cc T3G2 (ba04): completes Q4 by widening the SECOND,
    // joint citation invariant (source_span_ids OR graph_context_ids
    // non-empty) the same way T1 widened `source_segment_id` — ONLY for
    // `origin: User`, and ONLY when BOTH citation fields are empty. Pinned
    // both ways, same idiom as T1's own pair of tests above.
    // -----------------------------------------------------------------------

    #[test]
    fn validate_live_assist_card_t3g2_widening_accepts_fully_empty_citations_only_for_user_origin()
    {
        let dir = unique_tempdir("live-assist-t3g2-user-origin-spanless");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-t3g2-user-spanless";

        let mut card = sample_live_assist_card(
            session_id,
            "card-user-typed-spanless",
            LiveAssistCardStatus::Pending,
        );
        card.origin = Some(CardOrigin::User);
        // The idle-composer case this ticket exists to unblock: a question
        // typed before any speech exists in the session has neither a
        // transcript span nor graph context to cite.
        card.proposal.source_segment_id = String::new();
        card.source_span_ids = Vec::new();
        card.graph_context_ids = Vec::new();

        repo.upsert_live_assist_card(session_id, &card)
            .expect("origin: User with fully empty citations must be accepted");

        let loaded = repo
            .load_live_assist_cards(session_id)
            .expect("load t3g2-widened card");
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].source_span_ids.is_empty());
        assert!(loaded[0].graph_context_ids.is_empty());
        assert_eq!(loaded[0].origin, Some(CardOrigin::User));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_live_assist_card_t3g2_widening_still_rejects_fully_empty_citations_for_every_other_origin()
     {
        let dir = unique_tempdir("live-assist-t3g2-transcript-origin-spanless");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-t3g2-transcript-spanless";

        // Explicit `Transcript` origin: the ADR-0037 evidence-for-claims
        // invariant is UNCHANGED — a transcript-detected proposal must
        // still cite a span or graph context.
        let mut explicit_transcript = sample_live_assist_card(
            session_id,
            "card-explicit-transcript-spanless",
            LiveAssistCardStatus::Pending,
        );
        explicit_transcript.origin = Some(CardOrigin::Transcript);
        explicit_transcript.source_span_ids = Vec::new();
        explicit_transcript.graph_context_ids = Vec::new();
        let error = repo
            .upsert_live_assist_card(session_id, &explicit_transcript)
            .expect_err("origin: Transcript must still require a citation");
        assert!(
            error.contains("must cite transcript spans or graph context"),
            "{error}"
        );

        // Legacy `None` origin (every pre-83cc record) must be treated the
        // same as `Transcript`, not the same as `User`.
        let mut legacy_none_origin = sample_live_assist_card(
            session_id,
            "card-legacy-none-origin-spanless",
            LiveAssistCardStatus::Pending,
        );
        legacy_none_origin.origin = None;
        legacy_none_origin.source_span_ids = Vec::new();
        legacy_none_origin.graph_context_ids = Vec::new();
        let error = repo
            .upsert_live_assist_card(session_id, &legacy_none_origin)
            .expect_err("a legacy None origin must default to the Transcript-strength invariant");
        assert!(
            error.contains("must cite transcript spans or graph context"),
            "{error}"
        );

        assert!(
            repo.load_live_assist_cards(session_id)
                .expect("load current live assist cards")
                .is_empty(),
            "neither rejected card may have materialized"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // audio-graph-83cc T1: `CardAnswer` validator invariants, additive to
    // the pre-existing citation rule.
    // -----------------------------------------------------------------------

    #[test]
    fn validate_live_assist_card_rejects_a_non_failed_answer_with_empty_text() {
        let dir = unique_tempdir("live-assist-answer-empty-text");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-answer-empty-text";

        let mut card = sample_live_assist_card(
            session_id,
            "card-empty-answer",
            LiveAssistCardStatus::Pending,
        );
        let mut answer = sample_card_answer(CardAnswerStatus::Answered, CardOrigin::Transcript);
        answer.text = "   ".into();
        card.answer = Some(answer);

        let error = repo
            .upsert_live_assist_card(session_id, &card)
            .expect_err("a non-Failed answer with empty/whitespace text must be rejected");
        assert!(
            error.contains("answer text is required for an answered card"),
            "{error}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_live_assist_card_permits_a_failed_or_interrupted_answer_with_empty_text() {
        let dir = unique_tempdir("live-assist-answer-failed-empty-text");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-answer-failed-empty-text";

        for (card_id, status) in [
            ("card-failed-answer", CardAnswerStatus::Failed),
            ("card-interrupted-answer", CardAnswerStatus::Interrupted),
        ] {
            let mut card =
                sample_live_assist_card(session_id, card_id, LiveAssistCardStatus::Pending);
            let mut answer = sample_card_answer(status, CardOrigin::Transcript);
            answer.text = String::new();
            card.answer = Some(answer);

            repo.upsert_live_assist_card(session_id, &card)
                .expect("an answer cut short may carry empty text");
            let loaded = repo
                .load_live_assist_cards(session_id)
                .expect("load the card");
            let loaded = loaded
                .iter()
                .find(|loaded| loaded.proposal.id == card_id)
                .expect("the card is stored");
            assert_eq!(loaded.answer.as_ref().map(|a| a.status), Some(status));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_live_assist_card_rejects_an_answer_with_empty_route_id_regardless_of_status() {
        let dir = unique_tempdir("live-assist-answer-empty-route");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-answer-empty-route";

        let mut card = sample_live_assist_card(
            session_id,
            "card-empty-route-failed",
            LiveAssistCardStatus::Pending,
        );
        let mut failed_answer =
            sample_card_answer(CardAnswerStatus::Failed, CardOrigin::Transcript);
        failed_answer.route_id = String::new();
        card.answer = Some(failed_answer);

        let error = repo
            .upsert_live_assist_card(session_id, &card)
            .expect_err("route_id is required even for a Failed answer");
        assert!(error.contains("answer route_id is required"), "{error}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_live_assist_card_rejects_and_accepts_answer_text_at_the_max_char_cap_boundary() {
        let dir = unique_tempdir("live-assist-answer-text-cap");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-answer-text-cap";

        let mut over_cap = sample_live_assist_card(
            session_id,
            "card-answer-over-cap",
            LiveAssistCardStatus::Pending,
        );
        let mut over_cap_answer =
            sample_card_answer(CardAnswerStatus::Answered, CardOrigin::Transcript);
        over_cap_answer.text = "a".repeat(crate::events::MAX_CARD_ANSWER_TEXT_CHARS + 1);
        over_cap.answer = Some(over_cap_answer);
        let error = repo
            .upsert_live_assist_card(session_id, &over_cap)
            .expect_err("answer text over the cap must be rejected");
        assert!(error.contains("exceeds"), "{error}");
        assert!(
            error.contains(&crate::events::MAX_CARD_ANSWER_TEXT_CHARS.to_string()),
            "{error}"
        );

        let mut at_cap = sample_live_assist_card(
            session_id,
            "card-answer-at-cap",
            LiveAssistCardStatus::Pending,
        );
        let mut at_cap_answer =
            sample_card_answer(CardAnswerStatus::Answered, CardOrigin::Transcript);
        at_cap_answer.text = "a".repeat(crate::events::MAX_CARD_ANSWER_TEXT_CHARS);
        at_cap.answer = Some(at_cap_answer);
        repo.upsert_live_assist_card(session_id, &at_cap)
            .expect("answer text exactly at the cap must be accepted");

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // audio-graph-83cc T1: upsert -> load round trip preserves the answer
    // (and origin/signal), and a pre-83cc on-disk fixture (no
    // origin/answer/signal keys at all) still loads with defaults and
    // re-serializes without corruption.
    // -----------------------------------------------------------------------

    #[test]
    fn file_memory_repository_upsert_then_load_round_trip_preserves_the_answer() {
        let dir = unique_tempdir("live-assist-answer-round-trip");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-answer-round-trip";

        let mut card =
            sample_live_assist_card(session_id, "card-round-trip", LiveAssistCardStatus::Pending);
        card.origin = Some(CardOrigin::Transcript);
        card.signal = Some(SignalGrade::Strong);
        card.answer = Some(sample_card_answer(
            CardAnswerStatus::Answered,
            CardOrigin::Transcript,
        ));

        repo.upsert_live_assist_card(session_id, &card)
            .expect("upsert answered card");

        let restarted = FileMemoryRepository::with_data_root(&dir);
        let loaded = restarted
            .load_live_assist_cards(session_id)
            .expect("load answered card after restart");
        assert_eq!(loaded, vec![card.clone()]);
        assert_eq!(loaded[0].answer, card.answer);
        assert_eq!(loaded[0].origin, Some(CardOrigin::Transcript));
        assert_eq!(loaded[0].signal, Some(SignalGrade::Strong));

        let audit = restarted
            .load_live_assist_card_audit(session_id)
            .expect("load answered card audit");
        assert_eq!(audit, vec![card]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_loads_a_pre_83cc_on_disk_fixture_with_defaults_and_resaves_it_intact()
    {
        let dir = unique_tempdir("live-assist-legacy-on-disk-83cc");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-legacy-on-disk-83cc";

        // Hand-written OLD-SHAPE row: exactly what a pre-83cc
        // `current.json`/audit `.jsonl` record looks like on disk today —
        // no `origin`, `answer`, `signal`, or `proposal.signal` key at all.
        let legacy_row = serde_json::json!({
            "session_id": session_id,
            "proposal": {
                "id": "card-legacy-on-disk",
                "source_segment_id": "seg-legacy-on-disk",
                "source_id": "default-mic",
                "speaker_label": "Speaker 1",
                "kind": "question",
                "title": "Question from Speaker 1",
                "body": "Consider answering or linking this question: What changed?",
                "confidence": 0.9,
                "created_at_ms": 1_700_000_000_000u64
            },
            "status": "pending",
            "source_span_ids": ["seg-legacy-on-disk"],
            "graph_context_ids": [],
            "created_at_ms": 1_700_000_000_000u64,
            "updated_at_ms": 1_700_000_000_000u64
        });

        let current_path = repo
            .live_assist_current_path(session_id)
            .expect("current path");
        fs::create_dir_all(current_path.parent().expect("current dir")).expect("mkdir");
        fs::write(
            &current_path,
            serde_json::to_string(&vec![legacy_row.clone()]).expect("legacy current.json"),
        )
        .expect("write legacy current.json");

        let audit_path = repo.live_assist_audit_path(session_id).expect("audit path");
        fs::write(
            &audit_path,
            format!(
                "{}\n",
                serde_json::to_string(&legacy_row).expect("legacy jsonl row")
            ),
        )
        .expect("write legacy audit jsonl");

        let loaded = repo
            .load_live_assist_cards(session_id)
            .expect("load pre-83cc on-disk fixture");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].origin, None);
        assert_eq!(loaded[0].answer, None);
        assert_eq!(loaded[0].signal, None);
        assert_eq!(loaded[0].proposal.signal, None);

        let audit = repo
            .load_live_assist_card_audit(session_id)
            .expect("load pre-83cc on-disk audit fixture");
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].origin, None);

        // Re-upsert the defaulted record (simulating any lifecycle
        // transition, e.g. dismiss) and confirm the file re-serializes and
        // re-loads without corruption.
        let mut resaved = loaded[0].clone();
        resaved.status = LiveAssistCardStatus::Dismissed;
        resaved.updated_at_ms = 1_700_000_000_500;
        repo.upsert_live_assist_card(session_id, &resaved)
            .expect("re-upsert a legacy-defaulted record");
        let reloaded = repo
            .load_live_assist_cards(session_id)
            .expect("reload after re-upsert");
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].status, LiveAssistCardStatus::Dismissed);
        assert_eq!(reloaded[0].updated_at_ms, 1_700_000_000_500);
        assert_eq!(reloaded[0].origin, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_exposes_live_assist_artifact_paths() {
        let dir = unique_tempdir("live-assist-artifact-paths");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let artifacts = repo
            .session_artifacts("session-live-assist")
            .expect("session artifact descriptors");
        let paths = repo
            .session_artifact_paths("session-live-assist")
            .expect("session artifact paths");

        assert!(
            artifacts.iter().any(|artifact| matches!(
                (&artifact.kind, &artifact.storage),
                (
                    SessionArtifactKind::LiveAssistAudit,
                    SessionArtifactStorage::File { path },
                ) if path.ends_with("session-live-assist.jsonl")
            )),
            "live assist audit descriptor should be a file artifact: {artifacts:?}"
        );
        assert!(
            artifacts.iter().any(|artifact| matches!(
                (&artifact.kind, &artifact.storage),
                (
                    SessionArtifactKind::LiveAssistCurrent,
                    SessionArtifactStorage::File { path },
                ) if path.ends_with("session-live-assist.current.json")
            )),
            "live assist current descriptor should be a file artifact: {artifacts:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("session-live-assist.jsonl")),
            "live assist audit log should be part of session artifacts: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("session-live-assist.current.json")),
            "live assist current snapshot should be part of session artifacts: {paths:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_delete_session_artifacts_reports_file_cleanup() {
        let dir = unique_tempdir("delete-session-artifacts");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-delete-artifacts";
        let event = transcript_event("span-delete", 1, "Delete file artifacts.", 1_000);

        repo.register_session(session_id).expect("register session");
        repo.append_transcript_event(session_id, &event)
            .expect("append transcript event");
        let transcript_events_path = repo
            .session_artifact_paths(session_id)
            .expect("artifact paths")
            .into_iter()
            .find(|path| path.ends_with("session-delete-artifacts.events.jsonl"))
            .expect("transcript events path");
        assert!(transcript_events_path.exists());

        let report = repo
            .delete_session_artifacts(session_id)
            .expect("delete artifacts");
        assert!(!report.has_failures(), "unexpected failures: {report:?}");
        assert!(
            report
                .deleted_files
                .iter()
                .any(|path| path == &transcript_events_path),
            "transcript event log should be deleted: {report:?}"
        );
        assert!(!transcript_events_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn file_memory_repository_moved_row_refuses_linked_notes_before_unlink() {
        let dir = unique_tempdir("moved-row-linked-notes");
        let root = dir.join("copied-profile");
        let original = dir.join("original-profile");
        let repo = FileMemoryRepository::with_data_root(&root);
        let session = "fixture";
        repo.register_session(session).unwrap();
        let index = root.join("sessions.json");
        let mut rows = load_session_index_from_path(&index).unwrap();
        rows[0].transcript_path = original
            .join("transcripts/fixture.jsonl")
            .to_string_lossy()
            .into_owned();
        rows[0].graph_path = original
            .join("graphs/fixture.json")
            .to_string_lossy()
            .into_owned();
        save_session_index_to_path(&index, &rows).unwrap();

        let transcript = root.join("transcripts/fixture.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, b"fixture transcript").unwrap();
        let outside_notes = original.join("notes");
        fs::create_dir_all(&outside_notes).unwrap();
        let note = outside_notes.join("fixture.json");
        fs::write(&note, b"fixture note").unwrap();
        let linked_notes = root.join("notes");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_notes, &linked_notes).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&linked_notes)
                .arg(&outside_notes)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let result = repo.delete_session_artifacts(session);
        let note_after = fs::read(&note).ok();
        let transcript_after = fs::read(&transcript).ok();
        #[cfg(unix)]
        {
            let inside = root.join("still-owned.json");
            fs::write(&inside, b"fixture note").unwrap();
            fs::remove_file(&note).unwrap();
            std::os::unix::fs::symlink(&inside, &note).unwrap();
            assert_eq!(
                repo.delete_session_artifacts(session).unwrap_err(),
                "Invalid historical session artifact path"
            );
            assert!(fs::symlink_metadata(&note).unwrap().is_symlink());
            assert_eq!(fs::read(&inside).unwrap(), b"fixture note");
        }
        #[cfg(unix)]
        fs::remove_file(linked_notes).unwrap();
        #[cfg(windows)]
        fs::remove_dir(linked_notes).unwrap();
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(
            result.unwrap_err(),
            "Invalid historical session artifact path"
        );
        assert_eq!(note_after.as_deref(), Some(b"fixture note".as_slice()));
        assert_eq!(
            transcript_after.as_deref(),
            Some(b"fixture transcript".as_slice())
        );
    }

    #[test]
    fn file_memory_repository_persists_promotion_audit_without_projection_side_effects() {
        let dir = unique_tempdir("promotion-audit");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let draft = sample_promotion_draft();
        let event = sample_promotion_event();
        let snapshot = sample_redaction_snapshot();
        let item = sample_org_knowledge_item();
        let sync_state = sample_sync_state();
        let revocation_request = sample_promotion_revocation_request();

        repo.append_promotion_draft(&draft)
            .expect("append promotion draft");
        repo.append_promotion_event(&event)
            .expect("append promotion event");
        repo.append_redaction_snapshot(&snapshot)
            .expect("append redaction snapshot");
        repo.upsert_org_knowledge_item(&item)
            .expect("upsert org item");
        repo.upsert_promotion_sync_state(&sync_state)
            .expect("upsert sync state");
        repo.append_promotion_revocation_request(&revocation_request)
            .expect("append revocation request");

        let restarted = FileMemoryRepository::with_data_root(&dir);
        assert_eq!(
            restarted
                .load_promotion_drafts()
                .expect("promotion drafts survive restart"),
            vec![draft]
        );
        assert_eq!(
            restarted
                .load_promotion_events()
                .expect("promotion events survive restart"),
            vec![event]
        );
        assert_eq!(
            restarted
                .load_redaction_snapshots()
                .expect("redaction snapshots survive restart"),
            vec![snapshot]
        );
        assert_eq!(
            restarted
                .load_org_knowledge_item_audit()
                .expect("org item audit survives restart"),
            vec![item.clone()]
        );
        assert_eq!(
            restarted
                .load_org_knowledge_items()
                .expect("current org items survive restart"),
            vec![item.clone()]
        );
        assert_eq!(
            restarted
                .load_promotion_sync_state_audit()
                .expect("sync audit survives restart"),
            vec![sync_state.clone()]
        );
        assert_eq!(
            restarted
                .load_promotion_sync_states()
                .expect("current sync survives restart"),
            vec![sync_state]
        );
        assert_eq!(
            restarted
                .load_promotion_revocation_requests()
                .expect("revocation requests survive restart"),
            vec![revocation_request]
        );
        assert!(
            restarted
                .load_transcript_events("session-1")
                .expect("promotion persistence must not create transcript events")
                .is_empty()
        );
        assert!(
            restarted
                .load_projection_patches("session-1")
                .expect("promotion persistence must not create projection patches")
                .is_empty()
        );

        let org_visible_json =
            serde_json::to_string(&item).expect("serialize org-visible current item");
        for forbidden in [
            "api_key",
            "raw_transcript_text",
            "speaker_names",
            "source_ids",
            "provider_ids",
        ] {
            assert!(
                !org_visible_json.contains(forbidden),
                "org-visible item must omit {forbidden}: {org_visible_json}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_blocked_promotion_event_has_no_current_side_effects() {
        let dir = unique_tempdir("promotion-blocked-event");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let mut event = sample_promotion_event();
        event.id = "promotion-blocked-1".into();
        event.status = PromotionStatus::BlockedByStaleSource;
        event.conflict_state = PromotionConflictState::SourceSuperseded;
        event.approved_at_ms = None;

        repo.append_promotion_event(&event)
            .expect("append blocked promotion event");

        let events = repo.load_promotion_events().expect("load promotion events");
        assert_eq!(events, vec![event]);
        assert!(
            repo.load_org_knowledge_items()
                .expect("load current org items")
                .is_empty(),
            "blocked promotion events must not materialize org-visible items"
        );
        assert!(
            repo.load_promotion_sync_states()
                .expect("load current sync states")
                .is_empty(),
            "blocked promotion events must not enqueue sync state"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_preserves_org_item_conflict_state() {
        let dir = unique_tempdir("promotion-conflict-state");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let mut item = sample_org_knowledge_item();
        item.conflict_state = PromotionConflictState::RemoteNewer;
        item.sync_state.target_kind = PromotionSyncTargetKind::ApiServer;
        item.sync_state.sync_target_id = Some("org-api-1".into());
        item.sync_state.status = PromotionSyncStatus::Conflict;
        item.sync_state.remote_revision = Some("remote-r2".into());
        item.remote_revision = Some("remote-r2".into());

        repo.upsert_org_knowledge_item(&item)
            .expect("upsert conflicted org item");

        let current = repo
            .load_org_knowledge_items()
            .expect("load current org items");
        assert_eq!(current.len(), 1);
        assert_eq!(
            current[0].conflict_state,
            PromotionConflictState::RemoteNewer
        );
        assert_eq!(current[0].sync_state.status, PromotionSyncStatus::Conflict);
        assert_eq!(current[0].remote_revision.as_deref(), Some("remote-r2"));
        assert_eq!(
            repo.load_org_knowledge_item_audit()
                .expect("load org item audit"),
            vec![item]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_rejects_silent_active_org_item_source_mutation() {
        let dir = unique_tempdir("promotion-source-mutation");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let active = sample_org_knowledge_item();
        repo.upsert_org_knowledge_item(&active)
            .expect("upsert active item");

        let mut changed = active.clone();
        changed.current_revision_id = "org-item-1-r2".into();
        changed.revision_number = 2;
        changed.updated_at_ms = 1_700_000_000_200;
        changed.source_promotion_event_id = "promotion-2".into();
        changed.promotion_event_ids = vec!["promotion-2".into()];
        changed.source_local_object_fingerprint = "sha256:local-object-v2".into();

        let error = repo
            .upsert_org_knowledge_item(&changed)
            .expect_err("changed source must create a new promotion draft");
        assert!(
            error.contains("source changed without conflict/review state"),
            "unexpected error: {error}"
        );
        assert_eq!(
            repo.load_org_knowledge_items()
                .expect("load current org items"),
            vec![active.clone()]
        );
        assert_eq!(
            repo.load_org_knowledge_item_audit()
                .expect("load org item audit"),
            vec![active]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_rejects_unredacted_revocation_requests() {
        let dir = unique_tempdir("promotion-unredacted-revocation");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let mut request = sample_promotion_revocation_request();
        request.reason_redacted = "Authorization: Bearer sk-private".into();

        let error = repo
            .append_promotion_revocation_request(&request)
            .expect_err("revocation reasons must be redacted");
        assert!(
            error.contains("UnredactedErrorMessage"),
            "unexpected error: {error}"
        );
        assert!(
            repo.load_promotion_revocation_requests()
                .expect("load revocation requests")
                .is_empty(),
            "rejected revocation request must not enter audit log"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checked_promotion_draft_creation_does_not_append_blocked_source_sessions() {
        let dir = unique_tempdir("promotion-draft-blocked-source");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let draft = sample_promotion_draft();

        for state in [
            PromotionSourceSessionState::SoftDeleted,
            PromotionSourceSessionState::RetentionExpired,
        ] {
            let error = repo
                .create_promotion_draft_checked(&draft, state)
                .expect_err("blocked source sessions must not create promotion drafts");
            assert!(
                error.contains("BlockedSourceSessionState"),
                "unexpected error for {state:?}: {error}"
            );
            assert!(
                repo.load_promotion_drafts()
                    .expect("load promotion drafts")
                    .is_empty(),
                "blocked state {state:?} must leave draft audit empty"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checked_promotion_draft_creation_allows_explicit_review_restore() {
        let dir = unique_tempdir("promotion-draft-restored-source");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let draft = sample_promotion_draft();

        repo.create_promotion_draft_checked(
            &draft,
            PromotionSourceSessionState::ExplicitlyRestoredForReview,
        )
        .expect("explicit review restore permits draft creation");

        assert_eq!(
            repo.load_promotion_drafts().expect("load promotion drafts"),
            vec![draft]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_rejects_private_org_visible_payload_fields() {
        let dir = unique_tempdir("promotion-private-fields");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let mut item = sample_org_knowledge_item();
        item.redacted_payload
            .fields
            .insert("api_key".into(), json!("sk-local-secret"));

        let error = repo
            .upsert_org_knowledge_item(&item)
            .expect_err("org-visible records must reject credential-like fields");
        assert!(
            error.contains("PrivatePayloadField") || error.contains("forbidden org-visible key"),
            "unexpected error: {error}"
        );
        assert!(
            repo.load_org_knowledge_items()
                .expect("load current org items")
                .is_empty(),
            "rejected org item must not be materialized"
        );
        assert!(
            repo.load_org_knowledge_item_audit()
                .expect("load org item audit")
                .is_empty(),
            "rejected org item must not enter audit log"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_revokes_org_item_and_sync_state() {
        let dir = unique_tempdir("promotion-revocation");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let active = sample_org_knowledge_item();
        repo.upsert_org_knowledge_item(&active)
            .expect("upsert active item");

        let mut revoked = active.clone();
        revoked.revision_number = 2;
        revoked.current_revision_id = "org-item-1-r2".into();
        revoked.updated_at_ms = 1_700_000_000_200;
        revoked.deleted_at_ms = Some(1_700_000_000_200);
        revoked.delete_reason = Some("reviewer_revoked".into());
        revoked.state = OrgKnowledgeState::Retracted;
        revoked.sync_state.status = PromotionSyncStatus::Revoked;

        let mut sync_state = sample_sync_state();
        sync_state.status = PromotionSyncStatus::Revoked;
        sync_state.last_attempt_at_ms = Some(1_700_000_000_200);

        repo.revoke_org_knowledge_item(&revoked, Some(&sync_state))
            .expect("revoke org item");

        let current = repo
            .load_org_knowledge_items()
            .expect("load current org items");
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].state, OrgKnowledgeState::Retracted);
        assert_eq!(current[0].deleted_at_ms, Some(1_700_000_000_200));
        assert_eq!(
            current[0].delete_reason.as_deref(),
            Some("reviewer_revoked")
        );

        let audit = repo
            .load_org_knowledge_item_audit()
            .expect("load org item audit");
        assert_eq!(
            audit.len(),
            2,
            "active and revoked revisions must be audited"
        );
        assert_eq!(audit[0].state, OrgKnowledgeState::Active);
        assert_eq!(audit[1].state, OrgKnowledgeState::Retracted);

        let sync_current = repo
            .load_promotion_sync_states()
            .expect("load current sync states");
        assert_eq!(sync_current, vec![sync_state.clone()]);
        assert_eq!(
            repo.load_promotion_sync_state_audit()
                .expect("load sync audit"),
            vec![sync_state]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_missing_logs_load_as_empty_state() {
        let dir = unique_tempdir("missing");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "empty-session";

        assert!(
            repo.load_transcript_events(session_id)
                .expect("missing transcript log")
                .is_empty()
        );
        assert!(
            repo.load_projection_patches(session_id)
                .expect("missing projection log")
                .is_empty()
        );
        let materialized = repo
            .load_materialized_projection_state(session_id)
            .expect("missing materialized state defaults");
        assert_eq!(materialized.session_id, session_id);
        assert!(materialized.notes.notes.is_empty());
        assert!(materialized.graph.nodes.is_empty());
        assert!(materialized.graph.edges.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_memory_repository_rejects_path_like_session_ids() {
        let dir = unique_tempdir("invalid-session-id");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let event = transcript_event("span-1", 1, "Invalid session ids stay rejected.", 1_000);

        for invalid in ["", "../escape", "nested/session", "nested\\session"] {
            assert!(
                repo.register_session(invalid).is_err(),
                "register_session must reject {invalid:?}"
            );
            assert!(
                repo.append_transcript_event(invalid, &event).is_err(),
                "append_transcript_event must reject {invalid:?}"
            );
            assert!(
                repo.load_transcript_events(invalid).is_err(),
                "load_transcript_events must reject {invalid:?}"
            );
            assert!(
                repo.session_artifact_paths(invalid).is_err(),
                "session_artifact_paths must reject {invalid:?}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// RAII guard that points `AUDIOGRAPH_DATA_DIR` at an isolated tempdir and
    /// restores the previous value on drop. Mutating process env requires the
    /// `crate::sessions::TEST_HOME_LOCK` to be held by the caller.
    pub(super) struct DataDirGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl DataDirGuard {
        #[allow(unsafe_code)]
        pub(super) fn set(path: &Path) -> Self {
            crate::storage_roots::test_root::assert_owned(path);
            let prev = std::env::var_os(crate::user_data::DATA_DIR_ENV);
            // SAFETY: serialized by crate::sessions::TEST_HOME_LOCK.
            unsafe {
                std::env::set_var(crate::user_data::DATA_DIR_ENV, path);
            }
            Self { prev }
        }
    }

    impl Drop for DataDirGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: serialized by crate::sessions::TEST_HOME_LOCK.
            unsafe {
                match &self.prev {
                    Some(value) => std::env::set_var(crate::user_data::DATA_DIR_ENV, value),
                    None => std::env::remove_var(crate::user_data::DATA_DIR_ENV),
                }
            }
        }
    }

    pub(super) fn legacy_segment(
        id: &str,
        source_id: &str,
        text: &str,
        start: f64,
        end: f64,
    ) -> TranscriptSegment {
        TranscriptSegment {
            id: id.into(),
            source_id: source_id.into(),
            speaker_id: Some("speaker-1".into()),
            speaker_label: Some("Speaker 1".into()),
            text: text.into(),
            start_time: start,
            end_time: end,
            confidence: 0.9,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn provider_span(
        provider: &str,
        source_id: &str,
        span_id: &str,
        segment_id: Option<&str>,
        revision_number: u64,
        text: &str,
        is_final: bool,
        received_at_ms: u64,
    ) -> TranscriptEvent {
        TranscriptEvent {
            span_id: span_id.into(),
            provider: provider.into(),
            source_id: source_id.into(),
            provider_item_id: None,
            transcript_segment_id: segment_id.map(str::to_string),
            speaker_id: None,
            speaker_label: None,
            channel: None,
            text: text.into(),
            start_time: revision_number as f64,
            end_time: revision_number as f64 + 0.5,
            confidence: 0.92,
            is_final,
            stability: if is_final {
                crate::projections::TranscriptEventStability::Final
            } else {
                crate::projections::TranscriptEventStability::Partial
            },
            revision_number,
            supersedes: (revision_number > 1).then(|| format!("{span_id}@rev1")),
            turn_id: None,
            end_of_turn: is_final,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms,
        }
    }

    #[test]
    fn load_transcript_segments_prefers_event_log_and_derives_duplicate_free_view() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("prefer-ledger");
        let _guard = DataDirGuard::set(&dir);
        let session_id = "session-prefer-ledger";

        // Two stable spans, each a partial superseded by a final revision.
        let events = [
            provider_span(
                "openai_realtime",
                "system",
                "openai_realtime:system:item-1",
                Some("openai_realtime:system:item-1-seg"),
                1,
                "partial one",
                false,
                1_000,
            ),
            provider_span(
                "openai_realtime",
                "system",
                "openai_realtime:system:item-1",
                Some("openai_realtime:system:item-1-seg"),
                2,
                "final one",
                true,
                1_100,
            ),
            provider_span(
                "deepgram",
                "system",
                "deepgram:system:start-2000",
                Some("deepgram:system:start-2000-seg"),
                1,
                "partial two",
                false,
                1_200,
            ),
            provider_span(
                "deepgram",
                "system",
                "deepgram:system:start-2000",
                Some("deepgram:system:start-2000-seg"),
                2,
                "final two",
                true,
                1_300,
            ),
        ];
        let events_path =
            crate::user_data::transcript_events_path(session_id).expect("events path");
        for event in &events {
            append_jsonl(event, &events_path, "transcript event").expect("append transcript event");
        }
        // A stale legacy file must be ignored when the event log is present.
        let legacy_path = crate::user_data::transcript_path(session_id).expect("legacy path");
        append_jsonl(
            &legacy_segment("stale-legacy", "system", "stale legacy row", 0.0, 1.0),
            &legacy_path,
            "legacy transcript segment",
        )
        .expect("write stale legacy row");

        let segments =
            load_transcript_segments_preferring_ledger(session_id).expect("load preferring ledger");

        assert_eq!(
            segments.len(),
            2,
            "event-log session must derive a duplicate-free canonical view"
        );
        // Both final revisions share start_time == 2.0, so the canonical view
        // orders them by span_id (`deepgram:...` < `openai_realtime:...`).
        assert_eq!(
            segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            vec!["final two", "final one"],
            "derived view reflects latest accepted revisions, not the stale legacy row"
        );
        assert_eq!(
            segments.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec![
                "deepgram:system:start-2000-seg",
                "openai_realtime:system:item-1-seg",
            ]
        );
        assert!(
            segments.iter().all(|s| s.text != "stale legacy row"),
            "legacy rows must not leak into the event-derived view"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_transcript_segments_falls_back_to_legacy_jsonl_unchanged() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("legacy-only");
        let _guard = DataDirGuard::set(&dir);
        let session_id = "session-legacy-only";

        // Legacy-only session: no .events.jsonl, only the legacy .jsonl rows.
        let legacy_path = crate::user_data::transcript_path(session_id).expect("legacy path");
        let rows = [
            legacy_segment("seg-1", "system", "hello world", 0.0, 1.5),
            legacy_segment("seg-2", "mic-1", "second utterance", 1.5, 3.0),
        ];
        for row in &rows {
            append_jsonl(row, &legacy_path, "legacy transcript segment").expect("write legacy row");
        }

        let idle_writer = TranscriptEventWriter::spawn(session_id).expect("prepare idle writer");
        assert!(matches!(
            load_transcript_event_stream(session_id).expect("read idle transcript"),
            canonical_reader::StrictCanonicalRead::Missing
        ));
        let segments = load_transcript_segments_preferring_ledger(session_id)
            .expect("load legacy-only session");

        assert_eq!(segments.len(), 2, "legacy rows must load unchanged");
        assert_eq!(
            segments.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["seg-1", "seg-2"],
            "legacy segment ids are returned verbatim with no migration"
        );
        assert_eq!(segments[0].text, "hello world");
        assert_eq!(segments[1].source_id, "mic-1");
        assert_eq!(segments[1].text, "second utterance");

        assert!(idle_writer.shutdown_with_timeout(std::time::Duration::from_secs(60)));
        // Preparing and stopping a writer without events preserves legacy authority.
        let events_path =
            crate::user_data::transcript_events_path(session_id).expect("events path");
        assert!(
            !events_path.exists(),
            "the read path must not migrate legacy rows into an event log"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_reader_transcript_segment_helper_preserves_present_empty_authority() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("present-empty-segment-helper");
        let _guard = DataDirGuard::set(&dir);
        let session_id = "session-present-empty-helper";

        let legacy_path = crate::user_data::transcript_path(session_id).expect("legacy path");
        append_jsonl(
            &legacy_segment("stale", "system", "stale legacy row", 0.0, 1.0),
            &legacy_path,
            "legacy transcript segment",
        )
        .expect("write stale legacy row");
        let events_path =
            crate::user_data::transcript_events_path(session_id).expect("events path");
        fs::write(events_path, b"").expect("write present-empty canonical stream");

        let segments = load_transcript_segments_preferring_ledger(session_id)
            .expect("load present-empty canonical stream");
        assert!(
            segments.is_empty(),
            "present-empty canonical authority must suppress legacy rows"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_transcript_segments_superseding_partials_yield_one_segment_per_final_span() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("superseding-partials");
        let _guard = DataDirGuard::set(&dir);
        let session_id = "session-superseding";

        // A single span that receives three partial revisions then a final one.
        let span_id = "deepgram:system:start-5000";
        let events_path =
            crate::user_data::transcript_events_path(session_id).expect("events path");
        for (revision, text, is_final, received) in [
            (1u64, "the", false, 5_000u64),
            (2, "the quick", false, 5_050),
            (3, "the quick brown", false, 5_100),
            (4, "the quick brown fox", true, 5_150),
        ] {
            append_jsonl(
                &provider_span(
                    "deepgram",
                    "system",
                    span_id,
                    Some("deepgram:system:start-5000-seg"),
                    revision,
                    text,
                    is_final,
                    received,
                ),
                &events_path,
                "transcript event",
            )
            .expect("append revision");
        }

        let segments =
            load_transcript_segments_preferring_ledger(session_id).expect("load preferring ledger");

        assert_eq!(
            segments.len(),
            1,
            "four superseding revisions of one span collapse to a single segment"
        );
        assert_eq!(segments[0].text, "the quick brown fox");
        assert_eq!(segments[0].id, "deepgram:system:start-5000-seg");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod repository_conformance {
    pub(crate) use super::local_memory_repository_tests::assert_repository_replay_parity_conformance;
}

// ---------------------------------------------------------------------------
// Tests — graph autosave stop signal + graceful-shutdown final save
// ---------------------------------------------------------------------------
//
// Pins the graceful-shutdown wiring the RunEvent::Exit handler relies on:
//   - `spawn_graph_autosave`'s loop observes the shared `stop` flag within a
//     poll interval and exits (so Exit can signal + join it bounded).
//   - `autosave_final_save` writes the current session's graph to disk (so a
//     clean File->Quit doesn't lose up to ~30s of derived-graph state).
//
// Both touch `graphs_dir()`, which resolves from HOME / AUDIOGRAPH_DATA_DIR, so
// they mutate the process env under `crate::sessions::TEST_HOME_LOCK` (shared
// with sessions/rotation tests) and run `--test-threads=1`.
#[cfg(test)]
mod autosave_shutdown_tests {
    use super::*;
    use crate::graph::entities::ExtractedEntity;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_tempdir(label: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-autosave-shutdown-{}-{}-{}-{}",
            label, pid, nanos, n
        ));
        fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    struct HomeGuard {
        prev_home: Option<String>,
        prev_userprofile: Option<String>,
        prev_data_dir: Option<std::ffi::OsString>,
    }

    #[test]
    fn home_guard_isolates_session_storage_and_recovery() {
        crate::user_data::check_home_guard(HomeGuard::set);
    }

    impl HomeGuard {
        #[allow(unsafe_code)]
        fn set(dir: &std::path::Path) -> Self {
            let prev_home = std::env::var("HOME").ok();
            let prev_userprofile = std::env::var("USERPROFILE").ok();
            crate::storage_roots::test_root::assert_owned(dir);
            let prev_data_dir = std::env::var_os(crate::user_data::DATA_DIR_ENV);
            // SAFETY: serialized by crate::sessions::TEST_HOME_LOCK; the caller
            // MUST hold that lock for the lifetime of this guard.
            unsafe {
                std::env::set_var(crate::user_data::DATA_DIR_ENV, dir);
                std::env::set_var("HOME", dir);
                std::env::set_var("USERPROFILE", dir);
            }
            Self {
                prev_home,
                prev_userprofile,
                prev_data_dir,
            }
        }
    }

    impl Drop for HomeGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: serialized by crate::sessions::TEST_HOME_LOCK.
            unsafe {
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.prev_userprofile {
                    Some(v) => std::env::set_var("USERPROFILE", v),
                    None => std::env::remove_var("USERPROFILE"),
                }
                match &self.prev_data_dir {
                    Some(v) => std::env::set_var(crate::user_data::DATA_DIR_ENV, v),
                    None => std::env::remove_var(crate::user_data::DATA_DIR_ENV),
                }
            }
        }
    }

    #[test]
    fn autosave_loop_exits_promptly_on_stop_signal() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("stop-signal");
        let _g = HomeGuard::set(&dir);

        let session_id = Arc::new(RwLock::new("autosave-stop-session".to_string()));
        let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
        let buffer = Arc::new(RwLock::new(VecDeque::new()));
        let rotation = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let handle = spawn_graph_autosave(session_id, graph, buffer, rotation, stop.clone())
            .expect("autosave thread must spawn with HOME override");

        // Signal stop and confirm the thread joins well within the 30s cadence —
        // proving the loop polls the flag on the short interval, not the sleep.
        stop.store(true, Ordering::SeqCst);
        let start = Instant::now();
        // Join on a watchdog so a regression (loop ignoring the flag) fails the
        // test with a timeout rather than hanging the suite for 30s.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = handle.join();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "autosave loop must exit within 5s of the stop signal (elapsed {:?})",
            start.elapsed()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_periodic_tick_cannot_overwrite_the_final_graph_counts() {
        crate::user_data::in_private_test_process(|| {
            let state = crate::state::AppState::new();
            let session = state.current_session_id();
            crate::sessions::register_session(&session).unwrap();
            let add_node = |name: &str| {
                state.knowledge_graph.lock().unwrap().add_entity(
                    &ExtractedEntity {
                        name: name.into(),
                        entity_type: "0".into(),
                        description: None,
                    },
                    0.,
                    "",
                );
            };
            add_node("0");
            let dir = graphs_dir().unwrap();
            ensure_dir(&dir).unwrap();
            let (ready, paused) = std::sync::mpsc::channel();
            let (resume, release) = std::sync::mpsc::channel();
            let periodic = {
                let graph = state.knowledge_graph.clone();
                let session = state.current_session_id();
                let buffer = state.transcript_buffer.clone();
                let stop = state.autosave_stop.clone();
                std::thread::spawn(move || {
                    crate::sessions::BEFORE_STATS_INDEX_LOCK.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move || {
                            ready.send(()).unwrap();
                            release.recv_timeout(Duration::from_secs(30)).unwrap();
                        }))
                    });
                    assert!(!stop.load(Ordering::SeqCst));
                    run_autosave_tick(&dir, &session, &graph, &buffer, Some(&stop))
                })
            };
            paused.recv_timeout(Duration::from_secs(15)).unwrap();
            state.autosave_stop.store(true, Ordering::SeqCst);
            add_node("1");
            assert!(autosave_final_save(
                &state.session_id,
                &state.knowledge_graph,
                &state.transcript_buffer
            ));
            let count = || {
                crate::sessions::load_index()
                    .into_iter()
                    .find(|s| s.id == session)
                    .unwrap()
                    .entity_count
            };
            assert_eq!(count(), 2);
            resume.send(()).unwrap();
            assert!(periodic.join().unwrap());
            assert_eq!(count(), 2);
        });
    }

    #[test]
    fn autosave_final_save_writes_current_session_graph() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("final-save");
        let _g = HomeGuard::set(&dir);

        let session_id = Arc::new(RwLock::new("autosave-final-session".to_string()));
        let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
        {
            let mut g = graph.lock().unwrap();
            g.add_entity(
                &ExtractedEntity {
                    name: "AudioGraph".to_string(),
                    entity_type: "Product".to_string(),
                    description: Some("Streaming speech knowledge graph app.".to_string()),
                },
                0.0,
                "speaker-1",
            );
            assert_eq!(g.node_count(), 1, "seeded graph must have one node");
        }
        let buffer = Arc::new(RwLock::new(VecDeque::new()));

        // The one-shot final save the Exit handler performs after the autosave
        // thread has stopped.
        autosave_final_save(&session_id, &graph, &buffer);

        let expected = graphs_dir()
            .expect("graphs dir resolves under HOME override")
            .join("autosave-final-session.json");
        assert!(
            expected.exists(),
            "final save must write the current session graph to {:?}",
            expected
        );
        let contents = fs::read_to_string(&expected).expect("read saved graph");
        assert!(
            contents.contains("AudioGraph"),
            "saved graph must contain the seeded entity, got: {contents}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autosave_final_save_empty_graph_writes_no_file() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("final-save-empty");
        let _g = HomeGuard::set(&dir);

        let session_id = Arc::new(RwLock::new("autosave-empty-session".to_string()));
        let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
        let buffer = Arc::new(RwLock::new(VecDeque::new()));

        autosave_final_save(&session_id, &graph, &buffer);

        // An empty graph (node_count == 0) is not persisted — mirrors the loop
        // tick's `node_count > 0` guard.
        let graph_file = graphs_dir()
            .expect("graphs dir resolves under HOME override")
            .join("autosave-empty-session.json");
        assert!(
            !graph_file.exists(),
            "final save of an empty graph must not write a file at {:?}",
            graph_file
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Data-movement ledger (seed audio-graph-70a3)
    // -----------------------------------------------------------------------

    fn provider_call_event(session_id: &str, created_at_ms: u64) -> DataMovementEvent {
        DataMovementLedgerBuilder::new(
            session_id,
            DataMovementActor::System,
            DataMovementEventType::ProviderCallSucceeded,
            MovementPolicy {
                privacy_mode: PrivacyMode::ByokCloud,
                user_visible: true,
                retention_class: RetentionClass::Transient,
            },
            DataMovementDestination::provider("llm.openrouter", "chat_completions"),
        )
        .created_at_ms(created_at_ms)
        .data_classes([DataClass::TranscriptText, DataClass::Prompts])
        .model(MovementModel {
            provider_id: Some("llm.openrouter".to_string()),
            model_id: Some("anthropic/claude-sonnet-4".to_string()),
            model_placement: Some(audio_graph_ipc_contract::model_id::ModelPlacement::Remote),
        })
        .counts(MovementCounts {
            audio_ms: None,
            text_chars: Some(1200),
            tokens_in: Some(300),
            tokens_out: Some(80),
            bytes: None,
        })
        .basis(MovementBasis {
            transcript_sequence: Some(12),
            projection_sequence: Some(4),
        })
        .build()
    }

    #[test]
    fn data_movement_ledger_appends_and_loads_in_order() {
        let dir = unique_tempdir("data-movement-append");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-ledger";

        // Empty ledger loads as empty, not an error.
        assert!(
            repo.load_data_movement_events(session_id)
                .expect("empty ledger loads")
                .is_empty()
        );

        let first = provider_call_event(session_id, 1_000);
        let second = DataMovementLedgerBuilder::new(
            session_id,
            DataMovementActor::User,
            DataMovementEventType::ArtifactExported,
            MovementPolicy {
                privacy_mode: PrivacyMode::LocalOnly,
                user_visible: true,
                retention_class: RetentionClass::SessionArtifact,
            },
            DataMovementDestination {
                boundary: DestinationBoundary::Export,
                provider_id: None,
                endpoint_class: None,
            },
        )
        .created_at_ms(2_000)
        .data_classes([DataClass::TranscriptText, DataClass::Notes])
        .artifact(
            "transcript_events",
            ArtifactStorageKind::File,
            std::path::Path::new("/home/alice/.audiograph/transcripts/session-ledger.events.jsonl"),
        )
        .build();

        repo.append_data_movement_event(session_id, &first)
            .expect("append first");
        repo.append_data_movement_event(session_id, &second)
            .expect("append second");

        let loaded = repo
            .load_data_movement_events(session_id)
            .expect("load ledger");
        assert_eq!(loaded, vec![first, second]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_data_movement_appends_remain_complete_jsonl_rows() {
        let dir = unique_tempdir("data-movement-concurrent-append");
        let repo = Arc::new(FileMemoryRepository::with_data_root(&dir));
        let session_id = "session-concurrent-ledger";
        let start = Arc::new(std::sync::Barrier::new(17));
        let mut workers = Vec::new();

        for index in 0..16_u64 {
            let repo = Arc::clone(&repo);
            let start = Arc::clone(&start);
            workers.push(std::thread::spawn(move || {
                let event = provider_call_event(session_id, 10_000 + index);
                start.wait();
                repo.append_data_movement_event(session_id, &event)
                    .expect("concurrent append");
                event.event_id
            }));
        }
        start.wait();
        let expected_ids = workers
            .into_iter()
            .map(|worker| worker.join().expect("movement writer thread"))
            .collect::<HashSet<_>>();

        let loaded = repo
            .load_data_movement_events(session_id)
            .expect("every concurrent row remains parseable");
        assert_eq!(loaded.len(), expected_ids.len());
        assert_eq!(
            loaded
                .into_iter()
                .map(|event| event.event_id)
                .collect::<HashSet<_>>(),
            expected_ids
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_movement_ledger_records_provider_model_boundary_counts_and_basis() {
        let dir = unique_tempdir("data-movement-provider");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-provider-call";

        repo.append_data_movement_event(session_id, &provider_call_event(session_id, 5_000))
            .expect("append provider call");

        let loaded = repo
            .load_data_movement_events(session_id)
            .expect("load ledger");
        assert_eq!(loaded.len(), 1);
        let event = &loaded[0];

        // Data classes recorded.
        assert!(event.data_classes.contains(&DataClass::TranscriptText));
        assert!(event.data_classes.contains(&DataClass::Prompts));
        // Provider / model ids recorded.
        assert_eq!(event.destination.boundary, DestinationBoundary::Provider);
        assert_eq!(
            event.destination.provider_id.as_deref(),
            Some("llm.openrouter")
        );
        assert_eq!(
            event.destination.endpoint_class.as_deref(),
            Some("chat_completions")
        );
        assert_eq!(
            event.model.as_ref().and_then(|m| m.model_id.as_deref()),
            Some("anthropic/claude-sonnet-4")
        );
        // Counts recorded.
        let counts = event.counts.as_ref().expect("counts recorded");
        assert_eq!(counts.tokens_in, Some(300));
        assert_eq!(counts.tokens_out, Some(80));
        assert_eq!(counts.text_chars, Some(1200));
        // Basis recorded.
        assert_eq!(
            event.basis.as_ref().and_then(|b| b.transcript_sequence),
            Some(12)
        );
        // Status.
        assert_eq!(event.result.status, MovementStatus::Succeeded);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_movement_ledger_records_delete_export_with_hashed_paths_not_raw() {
        let dir = unique_tempdir("data-movement-delete");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-delete";
        let raw_path =
            std::path::Path::new("/home/alice/.audiograph/transcripts/session-delete.events.jsonl");

        let delete_event = DataMovementLedgerBuilder::new(
            session_id,
            DataMovementActor::User,
            DataMovementEventType::ArtifactHardDeleted,
            MovementPolicy {
                privacy_mode: PrivacyMode::LocalOnly,
                user_visible: true,
                retention_class: RetentionClass::SessionArtifact,
            },
            DataMovementDestination::local(),
        )
        .data_classes([DataClass::TranscriptText])
        .artifact("transcript_events", ArtifactStorageKind::File, raw_path)
        .build();

        repo.append_data_movement_event(session_id, &delete_event)
            .expect("append delete");

        // The persisted ledger bytes must not contain the raw path or username.
        let ledger_bytes = fs::read_to_string(
            repo.data_movement_ledger_path(session_id)
                .expect("ledger path"),
        )
        .expect("read ledger");
        assert!(
            !ledger_bytes.contains("/home/alice"),
            "raw artifact path leaked into ledger: {ledger_bytes}"
        );
        assert!(ledger_bytes.contains("h64:"), "expected hashed path ref");

        let loaded = repo
            .load_data_movement_events(session_id)
            .expect("load ledger");
        let artifact = &loaded[0].artifact_refs[0];
        assert_eq!(artifact.kind, "transcript_events");
        assert!(
            artifact
                .path_hash
                .as_deref()
                .expect("hash")
                .starts_with("h64:")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_movement_ledger_records_redacted_failed_provider_error() {
        let dir = unique_tempdir("data-movement-failed");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-failed";

        // Runtime-assembled key-shaped sentinel — no static sk- literal appears
        // in source (avoids tripping secret scanners on the fake test sentinel)
        // while still exercising the redactor on real credential shape.
        let fake_key = ["s", "k", "-", &"A".repeat(24)].concat();

        let failed = DataMovementLedgerBuilder::new(
            session_id,
            DataMovementActor::Provider,
            DataMovementEventType::ProviderCallFailed,
            MovementPolicy {
                privacy_mode: PrivacyMode::ByokCloud,
                user_visible: true,
                retention_class: RetentionClass::Diagnostic,
            },
            DataMovementDestination::provider("llm.openrouter", "chat_completions"),
        )
        .data_classes([DataClass::ProviderDiagnostics])
        .result(DataMovementResult::failed(
            "provider_auth",
            format!("rejected key {fake_key} returned 401 Unauthorized"),
        ))
        .build();

        repo.append_data_movement_event(session_id, &failed)
            .expect("append failed");

        let ledger_bytes = fs::read_to_string(
            repo.data_movement_ledger_path(session_id)
                .expect("ledger path"),
        )
        .expect("read ledger");
        assert!(
            !ledger_bytes.contains(&fake_key),
            "API key leaked into ledger: {ledger_bytes}"
        );

        let loaded = repo
            .load_data_movement_events(session_id)
            .expect("load ledger");
        let event = &loaded[0];
        assert_eq!(event.result.status, MovementStatus::Failed);
        assert_eq!(event.result.error_code.as_deref(), Some("provider_auth"));
        let message = event
            .result
            .error_message_redacted
            .as_deref()
            .expect("redacted message");
        assert!(message.contains("<redacted>"));
        assert!(message.contains("401"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_movement_ledger_is_a_session_artifact_for_deletion() {
        let dir = unique_tempdir("data-movement-artifact-descriptor");
        let repo = FileMemoryRepository::with_data_root(&dir);
        let session_id = "session-artifact-ledger";

        let artifacts = repo
            .session_artifacts(session_id)
            .expect("session artifact descriptors");
        assert!(
            artifacts.iter().any(|artifact| matches!(
                (&artifact.kind, &artifact.storage),
                (
                    SessionArtifactKind::DataMovementLedger,
                    SessionArtifactStorage::File { path },
                ) if path.ends_with("session-artifact-ledger.movements.jsonl")
            )),
            "data-movement ledger should be a deletable session artifact: {artifacts:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
