//! Lightweight session metadata index for cross-launch continuity.
//!
//! Maintains the user-data-root `sessions.json` — a small JSON array of session
//! descriptors that lets the UI browse past sessions without scanning the
//! transcript / graph directories on disk.
//!
//! The index is a *pointer* to the authoritative data files
//! (`transcripts/<uuid>.jsonl`, `graphs/<uuid>.json`); it is not the data
//! itself. If the index is corrupted or lost, sessions can still be recovered
//! by scanning those directories.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod usage;

/// Shared HOME-mutation lock for tests across `sessions` / `sessions::usage` /
/// `state::rotation_tests` etc. These test suites all set HOME to a unique
/// tempdir to isolate `~/.audiograph` writes, which is process-global mutable
/// state — parallel test threads would otherwise clobber each other's HOME.
#[cfg(test)]
pub static TEST_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes read-modify-write access to `sessions.json` within this process.
///
/// Concurrent writers (e.g. the 30s graph-autosave tick calling `update_stats`
/// at the same instant `finalize_session` runs on shutdown, or an anomaly
/// where two threads race to register) would otherwise risk one overwriting
/// the other's changes because each does load→mutate→save. A process-local
/// mutex is sufficient: only one audio-graph process owns this file.
static INDEX_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_STATS_INDEX_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub fn session_id_is_valid(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty() || session_id.len() > 128 {
        return Err("Invalid session ID (length)".to_string());
    }
    if !session_id_is_valid(session_id) {
        return Err("Invalid session ID (contains disallowed characters)".to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub id: String,
    pub title: Option<String>,
    pub created_at: u64,       // unix millis
    pub ended_at: Option<u64>, // unix millis
    pub duration_seconds: Option<u64>,
    pub status: String, // "active" | "complete" | "crashed"
    pub segment_count: u64,
    pub speaker_count: u64,
    pub entity_count: u64,
    pub transcript_path: String,
    pub graph_path: String,
    /// Soft-delete flag. Trashed sessions keep their files on disk but are
    /// hidden from the default list view. `#[serde(default)]` so older
    /// sessions.json files (pre-SessionsBrowser v2) load without migration.
    #[serde(default)]
    pub deleted: bool,
    /// Unix-millis timestamp of when the session was soft-deleted. Used by
    /// `purge_expired_sessions` to hard-delete entries older than the retention
    /// window (30 days). `None` means not deleted or deleted before this field
    /// existed — treat as "just deleted" so it isn't purged immediately.
    #[serde(default)]
    pub deleted_at: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionRecoveryReport {
    pub discovered: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Default)]
struct RecoveryCandidate {
    id: String,
    transcript_path: Option<PathBuf>,
    transcript_event_path: Option<PathBuf>,
    diarization_event_path: Option<PathBuf>,
    projection_event_path: Option<PathBuf>,
    notes_path: Option<PathBuf>,
    graph_path: Option<PathBuf>,
    materialized_graph_path: Option<PathBuf>,
    usage_path: Option<PathBuf>,
}

/// User-data-root `sessions.json` (index file, not the data itself).
pub fn sessions_index_path() -> Result<PathBuf, String> {
    crate::user_data::sessions_index_path()
}

/// Read-modify-write-safe index load.
///
/// Distinguishes three outcomes that the lenient [`load_index`] conflates:
/// - file absent (`NotFound`) → `Ok(empty)` — the expected first-run / no-file
///   state, safe to treat as an empty index.
/// - present but malformed JSON → back up the corrupt file and return `Err`.
///   A mutating caller cannot prove which legacy paths/index rows it owns, so it
///   must enter recovery rather than rewrite or delete from an assumed-empty
///   index.
/// - present but read failed for any OTHER reason (file locked, EIO, permission
///   denied, …) → `Err`. This is the DATA-LOSS guard: a *transient* read error
///   must NOT be mistaken for "no sessions", or the read-modify-write callers
///   (`register_session`, `update_stats`, `finalize_session`, …) would persist
///   a truncated index and clobber every prior session in `sessions.json`.
fn load_index_checked() -> Result<Vec<SessionMetadata>, String> {
    let path = sessions_index_path()?;
    match fs::read_to_string(&path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(index) => Ok(index),
            Err(_) => {
                log::warn!("session_index_malformed");
                backup_corrupt_index(&path);
                Err(format!(
                    "sessions: malformed index {}; recovery is required before mutation",
                    path.display()
                ))
            }
        },
        // No file yet is the expected empty state — not an error.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        // ANY other IO error (locked, EIO, permission denied) is transient /
        // unexpected. Returning Err makes RMW callers ABORT instead of
        // overwriting sessions.json with a truncated set (DATA LOSS).
        Err(e) => {
            log::error!("session_index_read_failed");
            Err(format!("sessions: read index {}: {}", path.display(), e))
        }
    }
}

/// Lenient index load for read-only callers (UI browse, startup scan,
/// `find_session`). Any failure to read collapses to an empty list — these
/// callers never write the index back, so an empty result cannot cause data
/// loss. Read-modify-write callers must use [`load_index_checked`] instead.
pub fn load_index() -> Vec<SessionMetadata> {
    load_index_checked().unwrap_or_default()
}

/// Resolve the rebuildable index for a read-only consumer without creating the
/// data root or backing up malformed content. Read failures remain equivalent
/// to an unavailable index; canonical session artifacts retain authority.
fn load_index_resolve_only() -> Vec<SessionMetadata> {
    let Ok(path) = crate::user_data::resolve_sessions_index_path() else {
        return Vec::new();
    };
    match fs::read_to_string(&path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(index) => index,
            Err(error) => {
                log::warn!(
                    "sessions: ignoring malformed read-only index {}: {}",
                    path.display(),
                    error
                );
                Vec::new()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            log::warn!(
                "sessions: read-only index unavailable {}: {}",
                path.display(),
                error
            );
            Vec::new()
        }
    }
}

fn backup_corrupt_index(path: &Path) {
    let backup = path.with_extension(format!("json.corrupt-{}", now_millis()));
    if fs::copy(path, &backup).is_err() {
        log::warn!("session_index_backup_failed");
    } else {
        log::warn!("session_index_backup_created");
    }
}

pub fn save_index(sessions: &[SessionMetadata]) -> Result<(), String> {
    let path = sessions_index_path()?;
    let json = serde_json::to_string_pretty(sessions).map_err(|e| format!("{}", e))?;
    let tmp = path.with_extension("json.tmp");
    write_tmp_synced(&tmp, json.as_bytes())?;
    crate::fs_util::set_owner_only(&tmp);
    fs::rename(&tmp, &path).map_err(|e| format!("{}", e))?;
    crate::fs_util::set_owner_only(&path);
    Ok(())
}

/// Write `bytes` to `tmp` and `fsync` the file before returning.
///
/// `fs::write` + `fs::rename` alone is NOT crash-safe: the rename can be
/// committed to the directory while the file's data blocks are still only in
/// the page cache, so a crash between the two flushes leaves a zero-length (or
/// torn) file replacing the previous known-good one. Calling
/// [`std::fs::File::sync_all`] before the rename forces the data + metadata to
/// stable storage first, so the rename only ever publishes a fully-written
/// file.
fn write_tmp_synced(tmp: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut file = fs::File::create(tmp).map_err(|e| format!("create {:?}: {}", tmp, e))?;
    file.write_all(bytes)
        .map_err(|e| format!("write {:?}: {}", tmp, e))?;
    file.sync_all()
        .map_err(|e| format!("sync {:?}: {}", tmp, e))?;
    Ok(())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Register current session in the index (called at app start).
pub fn register_session(session_id: &str) -> Result<(), String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    // Mark any prior "active" sessions (from previous runs that didn't clean
    // up — e.g., SIGKILL, power loss) as "crashed". Skip the CURRENT session
    // id in the unlikely event register_session is called twice for the same
    // ID, which would otherwise cause the second call to self-crash.
    for entry in index.iter_mut() {
        if entry.status == "active" && entry.id != session_id {
            entry.status = "crashed".into();
            if entry.ended_at.is_none() {
                entry.ended_at = Some(now_millis());
            }
        }
    }
    validate_session_id(session_id)?;
    crate::user_data::transcripts_dir()?;
    crate::user_data::graphs_dir()?;
    let meta = SessionMetadata {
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
    };
    index.insert(0, meta);
    save_index(&index)
}

/// Update stats for current session.
pub fn update_stats(
    session_id: &str,
    segment_count: u64,
    speaker_count: u64,
    entity_count: u64,
) -> Result<(), String> {
    update_stats_if(
        session_id,
        Some((segment_count, speaker_count)),
        entity_count,
        || true,
    )
}

/// Evaluate the periodic tick's stop condition while holding the same lock as
/// the index write. An older snapshot cannot pass the check and then overtake
/// a newer final save.
pub(crate) fn update_stats_if(
    session_id: &str,
    transcript_counts: Option<(u64, u64)>,
    entity_count: u64,
    still_wanted: impl FnOnce() -> bool,
) -> Result<(), String> {
    #[cfg(test)]
    BEFORE_STATS_INDEX_LOCK.with(|hook| {
        if let Some(pause) = hook.take() {
            pause();
        }
    });
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    if !still_wanted() {
        return Ok(());
    }
    let mut index = load_index_checked()?;
    if let Some(entry) = index.iter_mut().find(|e| e.id == session_id) {
        if let Some((segments, speakers)) = transcript_counts {
            entry.segment_count = segments;
            entry.speaker_count = speakers;
        }
        entry.entity_count = entity_count;
    }
    save_index(&index)
}

/// Remove a session from the index. Callers are responsible for deleting
/// the transcript/graph files on disk — this only touches the index.
pub fn remove_from_index(session_id: &str) -> Result<(), String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    index.retain(|s| s.id != session_id);
    save_index(&index)
}

/// Soft-delete a session: flag `deleted = true` and stamp `deleted_at`, but
/// keep the transcript/graph files on disk. The user can restore it from the
/// trash view, or `purge_expired_sessions` will hard-delete it after 30 days.
pub fn soft_delete_session(session_id: &str) -> Result<(), String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    let mut found = false;
    for entry in index.iter_mut() {
        if entry.id == session_id {
            entry.deleted = true;
            entry.deleted_at = Some(now_millis());
            found = true;
            break;
        }
    }
    if !found {
        return Err("session not found".to_owned());
    }
    save_index(&index)
}

/// Restore a soft-deleted session: clear the `deleted` flag and `deleted_at`.
/// No-op-equivalent if the session isn't actually deleted, but still succeeds.
pub fn restore_session(session_id: &str) -> Result<(), String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    let mut found = false;
    for entry in index.iter_mut() {
        if entry.id == session_id {
            entry.deleted = false;
            entry.deleted_at = None;
            found = true;
            break;
        }
    }
    if !found {
        return Err(format!("session not found: {}", session_id));
    }
    save_index(&index)
}

/// Retention window for trashed sessions: hard-delete trashed entries whose
/// `deleted_at` is older than this. 30 days matches typical OS-level trash
/// behaviour and gives users a generous recovery window.
pub const TRASH_RETENTION_MILLIS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Purge soft-deleted sessions whose `deleted_at` is older than
/// `TRASH_RETENTION_MILLIS`.
///
/// Deletion is deliberately ordered as artifacts first, index entry last. A
/// session whose artifacts cannot all be removed remains in `sessions.json`
/// as a retry/recovery anchor, and the error reports closed failure reasons.
/// Entries with `deleted_at = None` are never purged (grace for pre-v2
/// trash entries that never got stamped).
///
/// Returns the list of purged session IDs so callers can log / report.
#[cfg(test)]
fn purge_expired_sessions() -> Result<Vec<String>, String> {
    purge_expired_sessions_excluding(&HashSet::new())
}

/// Purge expired trash while preserving sessions that are still owned by a
/// live runtime. Callers must pass every session generation whose writers or
/// workers may still hold artifact handles.
pub fn purge_expired_sessions_excluding(
    protected_session_ids: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    let now = now_millis();
    let candidates = index.iter().filter(|entry| {
        !protected_session_ids.contains(&entry.id)
            && entry.deleted
            && entry
                .deleted_at
                .is_some_and(|ts| now.saturating_sub(ts) >= TRASH_RETENTION_MILLIS)
    });

    let mut purged = Vec::new();
    let mut residual_failures = Vec::new();
    for entry in candidates {
        let session_id = &entry.id;
        if let Err(error) = check_session_before_unlink(session_id) {
            residual_failures.push(error);
            continue;
        }
        let report = match remove_session_artifacts(session_id, Some(entry)) {
            Ok(report) => report,
            Err(error) => {
                residual_failures.push(error);
                continue;
            }
        };
        if !report.failed_files.is_empty() {
            residual_failures.extend(report.failed_files);
            continue;
        }
        let control_failures = retire_session_control_plane_residue(session_id);
        if control_failures.is_empty() {
            purged.push(session_id.clone());
        } else {
            residual_failures.extend(control_failures);
        }
    }

    if !purged.is_empty() {
        // Every id removed here has already had its complete managed artifact
        // inventory unlinked (or found absent). If this atomic index save
        // fails, the old entries remain durable and a retry is harmless.
        let purged_ids: HashSet<_> = purged.iter().collect();
        index.retain(|entry| !purged_ids.contains(&entry.id));
        save_index(&index)?;
    }

    if !residual_failures.is_empty() {
        return Err(format!(
            "expired session purge incomplete; residual artifacts remain and their index entries were preserved for retry: {}",
            residual_failures.join("; ")
        ));
    }

    Ok(purged)
}

pub fn find_session(session_id: &str) -> Option<SessionMetadata> {
    load_index()
        .into_iter()
        .find(|entry| entry.id == session_id)
}

/// Read-only index lookup for Review/export/inventory paths. Unlike
/// [`find_session`], this never invokes malformed-index backup behavior.
pub(crate) fn find_session_resolve_only(session_id: &str) -> Option<SessionMetadata> {
    load_index_resolve_only()
        .into_iter()
        .find(|entry| entry.id == session_id)
}

/// Resolve only the legacy filenames the writers and recovery scan own. A
/// historical timestamp is part of the session ID, not a filename alias.
pub(crate) fn resolve_indexed_session_paths(
    root: &Path,
    session_id: &str,
    entry: Option<&SessionMetadata>,
) -> Result<(PathBuf, PathBuf), String> {
    validate_session_id(session_id)?;
    let transcripts = root.join("transcripts");
    let graphs = root.join("graphs");
    let transcript_name = format!("{session_id}.jsonl");
    let graph_name = format!("{session_id}.json");
    let transcript = transcripts.join(&transcript_name);
    let graph = graphs.join(&graph_name);
    if let Some(entry) = entry {
        for (value, folder, filename) in [
            (&entry.transcript_path, "transcripts", &transcript_name),
            (&entry.graph_path, "graphs", &graph_name),
        ] {
            if value.trim().is_empty() {
                continue;
            }
            if !matches_legacy_index_path(value, folder, filename) {
                return Err(INVALID_INDEXED_ARTIFACT_PATH.to_owned());
            }
        }
    }
    for dir in [root, &transcripts, &graphs] {
        check_legacy_artifact_entry(dir, fs::Metadata::is_dir)?;
    }
    for path in [&transcript, &graph] {
        check_legacy_artifact_entry(path, fs::Metadata::is_file)?;
    }
    Ok((transcript, graph))
}

pub(crate) const INVALID_INDEXED_ARTIFACT_PATH: &str = "Invalid historical session artifact path";

/// The stored path may have been written on another platform. Compare only
/// its managed suffix and derive every path used for I/O from the current root.
fn matches_legacy_index_path(value: &str, folder: &str, filename: &str) -> bool {
    let unprefixed = value.strip_prefix(r"\\?\").unwrap_or(value);
    let drive = matches!(unprefixed.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    let path = if drive { &unprefixed[2..] } else { unprefixed };
    // A single leading slash marks an absolute POSIX path. Preserve literal
    // backslashes there. Relative, drive, and UNC paths may use either separator.
    let windows = !value.starts_with('/') || value.starts_with("//");
    let mut parts = path
        .rsplit(|ch| ch == '/' || (windows && ch == '\\'))
        .filter(|part| !part.is_empty());
    parts.next() == Some(filename)
        && parts.next() == Some(folder)
        && !parts.any(|part| matches!(part, "." | ".."))
}

fn check_legacy_artifact_entry(
    path: &Path,
    expected_kind: fn(&fs::Metadata) -> bool,
) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if expected_kind(&metadata) && !is_reparse_point(&metadata) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(INVALID_INDEXED_ARTIFACT_PATH.to_owned()),
    }
}

pub(crate) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn push_artifact_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if path.as_os_str().is_empty() || paths.contains(&path) {
        return;
    }
    paths.push(path);
}

/// Add an atomically-written JSON artifact and the sibling temp file left by
/// an interrupted write. `persistence::save_json` and `sessions::usage` both
/// use `with_extension("json.tmp")`, so cleanup must cover that residue too.
fn push_atomic_json_artifact(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if path.as_os_str().is_empty() {
        return;
    }
    push_artifact_path(paths, path.clone());
    push_artifact_path(paths, path.with_extension("json.tmp"));
}

fn is_managed_artifact_path(root: &Path, path: &Path) -> bool {
    if !root.is_absolute()
        || !path.is_absolute()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        || !path.starts_with(root)
    {
        return false;
    }

    // Existing symlinks/reparse points must resolve inside the managed root as
    // well. Missing derived paths are safe to classify lexically because no
    // unlink will occur for them.
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let Ok(canonical_root) = fs::canonicalize(root) else {
                return false;
            };
            // Unlink removes the entry from its parent. Check that directory
            // as well as the file so a link back inside cannot hide an
            // outside directory.
            path.parent()
                .and_then(|parent| fs::canonicalize(parent).ok())
                .is_some_and(|parent| parent.starts_with(&canonical_root))
                && fs::canonicalize(path).is_ok_and(|target| target.starts_with(&canonical_root))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

pub(crate) fn validate_artifact_removal_paths(
    root: &Path,
    paths: &[PathBuf],
) -> Result<(), String> {
    let root = std::path::absolute(root).map_err(|_| INVALID_INDEXED_ARTIFACT_PATH.to_owned())?;
    if paths.iter().any(|path| {
        !std::path::absolute(path).is_ok_and(|path| is_managed_artifact_path(&root, &path))
    }) {
        return Err(INVALID_INDEXED_ARTIFACT_PATH.to_owned());
    }
    Ok(())
}

/// Best-effort inventory for callers displaying managed paths.
pub fn default_session_artifact_paths(session_id: &str) -> Vec<PathBuf> {
    crate::user_data::resolve_data_root()
        .and_then(|root| checked_session_artifact_paths(&root, session_id, None))
        .unwrap_or_default()
}

/// Resolve the complete current artifact inventory for a nominal read without
/// creating directories or invoking malformed-index repair.
pub(crate) fn session_artifact_paths_for_id_resolve_only(
    session_id: &str,
) -> Result<Vec<PathBuf>, String> {
    let root = crate::user_data::resolve_data_root()?;
    let entry = find_session_resolve_only(session_id);
    checked_session_artifact_paths(&root, session_id, entry.as_ref())
}

fn checked_session_artifact_paths(
    root: &Path,
    session_id: &str,
    entry: Option<&SessionMetadata>,
) -> Result<Vec<PathBuf>, String> {
    let (transcript, graph) = resolve_indexed_session_paths(root, session_id, entry)?;
    let mut paths = Vec::new();
    push_artifact_path(&mut paths, transcript);
    push_atomic_json_artifact(&mut paths, graph);
    let events = root
        .join("transcripts")
        .join(format!("{session_id}.events.jsonl"));
    paths.extend(
        crate::persistence::canonical_log::transcript_recovery_artifacts(&events)
            .map_err(|error| format!("transcript recovery inventory: {:?}", error.kind()))?,
    );
    push_artifact_path(&mut paths, events);
    paths.extend(crate::persistence::speaker_log::legacy_quarantines(
        &root
            .join("transcripts")
            .join(format!("{session_id}.speaker.jsonl")),
    )?);
    push_artifact_path(
        &mut paths,
        root.join("transcripts")
            .join(format!("{session_id}.speaker.jsonl")),
    );
    let projections = root
        .join("projections")
        .join(format!("{session_id}.events.jsonl"));
    paths.extend(
        crate::persistence::canonical_log::transcript_recovery_artifacts(&projections)
            .map_err(|error| format!("projection recovery inventory: {:?}", error.kind()))?,
    );
    push_artifact_path(&mut paths, projections);
    push_atomic_json_artifact(
        &mut paths,
        root.join("notes").join(format!("{session_id}.json")),
    );
    push_atomic_json_artifact(
        &mut paths,
        root.join("graphs")
            .join(format!("{session_id}.materialized.json")),
    );
    push_artifact_path(
        &mut paths,
        root.join("ledgers")
            .join(format!("{session_id}.movements.jsonl")),
    );
    push_atomic_json_artifact(
        &mut paths,
        root.join("projections")
            .join(format!("{session_id}.scheduler_queue.json")),
    );
    push_atomic_json_artifact(
        &mut paths,
        root.join("usage").join(format!("{session_id}.json")),
    );
    push_artifact_path(
        &mut paths,
        root.join("live_assist").join(format!("{session_id}.jsonl")),
    );
    push_atomic_json_artifact(
        &mut paths,
        root.join("live_assist")
            .join(format!("{session_id}.current.json")),
    );

    Ok(paths)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionArtifactRemovalReport {
    pub session_id: String,
    pub deleted_files: Vec<PathBuf>,
    pub missing_files: Vec<PathBuf>,
    /// Closed failure reasons. Any failure means the index entry must
    /// remain durable so a later attempt can retry the residual artifact.
    pub failed_files: Vec<String>,
}

fn remove_session_artifacts(
    session_id: &str,
    entry: Option<&SessionMetadata>,
) -> Result<SessionArtifactRemovalReport, String> {
    // Discover every owned path before the first unlink. A failed directory
    // scan leaves the index and all contents available for another attempt.
    let _locks = crate::persistence::lock_session_stream_for_removal(
        &crate::user_data::resolve_transcript_events_path(session_id)?,
    )?;
    let _projection_locks = crate::persistence::lock_session_stream_for_removal(
        &crate::user_data::resolve_projection_events_path(session_id)?,
    )?;
    let root = crate::user_data::resolve_data_root()?;
    let artifact_paths = checked_session_artifact_paths(&root, session_id, entry)?;
    validate_artifact_removal_paths(&root, &artifact_paths)?;
    let mut report = SessionArtifactRemovalReport {
        session_id: session_id.to_string(),
        deleted_files: Vec::new(),
        missing_files: Vec::new(),
        failed_files: Vec::new(),
    };
    for path in artifact_paths {
        match fs::remove_file(&path) {
            Ok(()) => report.deleted_files.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                report.missing_files.push(path);
            }
            Err(error) => report.failed_files.push(format!(
                "Session artifact unlink failed: {:?}",
                error.kind()
            )),
        }
    }
    Ok(report)
}

/// Retire one Session's three OWNED control-plane entries, returning the
/// residual rows that must keep the index entry durable for a retry.
///
/// ADR-0044 §3 makes per-Session control lifecycle a separate authority from the
/// manifest's managed artifact inventory, which is why these three identities are
/// deliberately NOT members of [`default_session_artifact_paths`] and not
/// members of [`remove_session_artifacts`]'s allow-list. The store-owned
/// `.audio-graph-canonical.lock` is unrepresentable in the type the retirement
/// derives, and another Session's entries are unreachable from this Session's
/// validated address.
///
/// With no control residue — every Session at this base, because the only writer
/// is the dormant manifest kernel — this performs three `symlink_metadata` calls
/// and returns no rows, so delete and purge behave exactly as before.
fn retire_session_control_plane_residue(session_id: &str) -> Vec<String> {
    use crate::persistence::session_semantics::{
        SessionControlPlaneRetirement, retire_session_control_plane,
    };

    let root = match crate::user_data::resolve_data_root() {
        Ok(root) => root,
        Err(_) => return vec!["Session control plane data root unavailable".to_owned()],
    };
    match retire_session_control_plane(&root, session_id) {
        SessionControlPlaneRetirement::Nothing | SessionControlPlaneRetirement::Retired => {
            Vec::new()
        }
        SessionControlPlaneRetirement::Residual { .. } => {
            vec!["Session control plane cleanup incomplete".to_owned()]
        }
    }
}

fn check_session_before_unlink(session_id: &str) -> Result<(), String> {
    let root = crate::user_data::resolve_data_root()?;
    crate::persistence::session_semantics::ensure_session_delete_compatible(&root, session_id)
}

/// Permanently delete one session using the same retry-safe ordering as
/// retention purge: remove the complete managed artifact inventory first and
/// publish the index removal only after every unlink succeeds or is already
/// absent.
///
/// This operation is idempotent. If an earlier attempt removed some files but
/// left the index entry because another unlink failed, the next call records
/// those files as missing and continues with the residual path.
///
/// This function owns the storage transaction only. Command/lifecycle callers
/// must reject the active session and quiesce its writers before invoking it.
pub fn permanently_delete_session(
    session_id: &str,
) -> Result<SessionArtifactRemovalReport, String> {
    validate_session_id(session_id)?;
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    check_session_before_unlink(session_id).map_err(|error| {
        format!(
            "session deletion refused; no files unlinked and the index entry was preserved for retry: {error}"
        )
    })?;
    let report = remove_session_artifacts(
        session_id,
        index.iter().find(|entry| entry.id == session_id),
    )?;
    // Content inventory first, then the Session-owned control plane, then the
    // index entry. Control retirement is attempted only once every content
    // unlink succeeded, so a content residual can never leave this Session's
    // manifest head removed while the artifacts it classifies survive.
    let mut residual_failures = report.failed_files.clone();
    if residual_failures.is_empty() {
        residual_failures.extend(retire_session_control_plane_residue(session_id));
    }
    if !residual_failures.is_empty() {
        return Err(format!(
            "session deletion incomplete; residual artifacts remain and the index entry was preserved for retry: {}",
            residual_failures.join("; ")
        ));
    }

    let indexed = index.iter().any(|entry| entry.id == session_id);
    if indexed {
        index.retain(|entry| entry.id != session_id);
        save_index(&index)?;
    }
    Ok(report)
}

fn modified_millis(path: &Path) -> Option<u64> {
    path.metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
}

fn collect_candidates_from_dir(
    candidates: &mut HashMap<String, RecoveryCandidate>,
    dir: &Path,
    extension: &str,
    assign: impl Fn(&mut RecoveryCandidate, PathBuf),
) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut discovered = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some(extension) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if !session_id_is_valid(stem) {
            continue;
        }
        discovered += 1;
        let candidate = candidates
            .entry(stem.to_string())
            .or_insert_with(|| RecoveryCandidate {
                id: stem.to_string(),
                ..RecoveryCandidate::default()
            });
        assign(candidate, path);
    }
    discovered
}

fn collect_candidates_from_dir_by_suffix(
    candidates: &mut HashMap<String, RecoveryCandidate>,
    dir: &Path,
    suffix: &str,
    assign: impl Fn(&mut RecoveryCandidate, PathBuf),
) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut discovered = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(filename) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(session_id) = filename.strip_suffix(suffix) else {
            continue;
        };
        if !session_id_is_valid(session_id) {
            continue;
        }
        discovered += 1;
        let candidate =
            candidates
                .entry(session_id.to_string())
                .or_insert_with(|| RecoveryCandidate {
                    id: session_id.to_string(),
                    ..RecoveryCandidate::default()
                });
        assign(candidate, path);
    }
    discovered
}

fn collect_recovery_candidates() -> (HashMap<String, RecoveryCandidate>, usize) {
    let mut candidates = HashMap::new();
    let mut discovered = 0;
    for root in crate::user_data::recovery_roots() {
        discovered += collect_candidates_from_dir(
            &mut candidates,
            &root.join("transcripts"),
            "jsonl",
            |candidate, path| {
                if candidate.transcript_path.is_none() {
                    candidate.transcript_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir_by_suffix(
            &mut candidates,
            &root.join("transcripts"),
            ".events.jsonl",
            |candidate, path| {
                if candidate.transcript_event_path.is_none() {
                    candidate.transcript_event_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir_by_suffix(
            &mut candidates,
            &root.join("transcripts"),
            ".speaker.jsonl",
            |candidate, path| {
                if candidate.diarization_event_path.is_none() {
                    candidate.diarization_event_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir_by_suffix(
            &mut candidates,
            &root.join("projections"),
            ".events.jsonl",
            |candidate, path| {
                if candidate.projection_event_path.is_none() {
                    candidate.projection_event_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir(
            &mut candidates,
            &root.join("notes"),
            "json",
            |candidate, path| {
                if candidate.notes_path.is_none() {
                    candidate.notes_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir(
            &mut candidates,
            &root.join("graphs"),
            "json",
            |candidate, path| {
                if candidate.graph_path.is_none() {
                    candidate.graph_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir_by_suffix(
            &mut candidates,
            &root.join("graphs"),
            ".materialized.json",
            |candidate, path| {
                if candidate.materialized_graph_path.is_none() {
                    candidate.materialized_graph_path = Some(path);
                }
            },
        );
        discovered += collect_candidates_from_dir(
            &mut candidates,
            &root.join("usage"),
            "json",
            |candidate, path| {
                if candidate.usage_path.is_none() {
                    candidate.usage_path = Some(path);
                }
            },
        );
    }
    (candidates, discovered)
}

fn transcript_stats(path: &Path, errors: &mut Vec<String>) -> (u64, u64) {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) => {
            errors.push(format!("read transcript {}: {}", path.display(), e));
            return (0, 0);
        }
    };
    let mut segments = 0;
    let mut speakers = HashSet::new();
    for (line_no, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<crate::state::TranscriptSegment>(line) {
            Ok(segment) => {
                segments += 1;
                if let Some(speaker_id) = segment.speaker_id
                    && !speaker_id.trim().is_empty()
                {
                    speakers.insert(speaker_id);
                }
            }
            Err(e) => errors.push(format!(
                "skip malformed transcript line {}:{}: {}",
                path.display(),
                line_no + 1,
                e
            )),
        }
    }
    (segments, speakers.len() as u64)
}

fn transcript_event_stats(path: &Path, errors: &mut Vec<String>) -> (u64, u64) {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) => {
            errors.push(format!("read transcript events {}: {}", path.display(), e));
            return (0, 0);
        }
    };
    let mut spans = HashSet::new();
    let mut speakers = HashSet::new();
    for (line_no, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<crate::projections::TranscriptEvent>(line) {
            Ok(event) => {
                spans.insert(event.span_id);
                if let Some(speaker_id) = event.speaker_id
                    && !speaker_id.trim().is_empty()
                {
                    speakers.insert(speaker_id);
                }
            }
            Err(e) => errors.push(format!(
                "skip malformed transcript event line {}:{}: {}",
                path.display(),
                line_no + 1,
                e
            )),
        }
    }
    (spans.len() as u64, speakers.len() as u64)
}

/// Count distinct resolved speakers across a diarization span-revision log,
/// collapsing revisions by their provider-neutral span id (so a span that was
/// remapped provisional -> stable only contributes its latest attribution).
fn diarization_event_speaker_count(path: &Path, session_id: &str, errors: &mut Vec<String>) -> u64 {
    match crate::persistence::speaker_timeline_at(path, session_id) {
        Ok(t) => t.speaker_count() as u64,
        Err(e) => {
            errors.push(format!("read diarization history: {e}"));
            0
        }
    }
}

fn graph_entity_count(path: &Path, errors: &mut Vec<String>) -> u64 {
    match crate::graph::temporal::TemporalKnowledgeGraph::load_from_file(path) {
        Ok(graph) => graph.snapshot().stats.total_nodes as u64,
        Err(e) => {
            errors.push(format!("skip malformed graph {}: {}", path.display(), e));
            0
        }
    }
}

fn materialized_graph_entity_count(path: &Path, errors: &mut Vec<String>) -> u64 {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) => {
            errors.push(format!("read materialized graph {}: {}", path.display(), e));
            return 0;
        }
    };
    match serde_json::from_str::<crate::projections::MaterializedGraph>(&contents) {
        Ok(graph) => graph.nodes.len() as u64,
        Err(e) => {
            errors.push(format!(
                "skip malformed materialized graph {}: {}",
                path.display(),
                e
            ));
            0
        }
    }
}

fn usage_has_value(path: &Path, errors: &mut Vec<String>) -> bool {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) => {
            errors.push(format!("read usage {}: {}", path.display(), e));
            return false;
        }
    };
    match serde_json::from_str::<usage::SessionUsage>(&contents) {
        Ok(usage) => {
            usage.total > 0
                || usage.turns > 0
                || usage.prompt > 0
                || usage.response > 0
                || usage.cached > 0
                || usage.thoughts > 0
                || usage.tool_use > 0
        }
        Err(e) => {
            errors.push(format!("skip malformed usage {}: {}", path.display(), e));
            false
        }
    }
}

fn recovered_metadata(
    candidate: &RecoveryCandidate,
    errors: &mut Vec<String>,
) -> Option<SessionMetadata> {
    let has_session_artifact = candidate.transcript_path.is_some()
        || candidate.transcript_event_path.is_some()
        || candidate.diarization_event_path.is_some()
        || candidate.projection_event_path.is_some()
        || candidate.notes_path.is_some()
        || candidate.graph_path.is_some()
        || candidate.materialized_graph_path.is_some();
    if !has_session_artifact {
        if let Some(usage_path) = &candidate.usage_path {
            let _ = usage_has_value(usage_path, errors);
        }
        return None;
    }

    let (segment_count, transcript_speaker_count) = candidate
        .transcript_path
        .as_deref()
        .map(|path| transcript_stats(path, errors))
        .or_else(|| {
            candidate
                .transcript_event_path
                .as_deref()
                .map(|path| transcript_event_stats(path, errors))
        })
        .unwrap_or((0, 0));
    // The durable speaker timeline is the authoritative speaker source once it
    // exists (it captures retconned/grown attributions the transcript rows
    // never saw); fall back to the transcript-derived count otherwise.
    let diarization_speaker_count = candidate
        .diarization_event_path
        .as_deref()
        .map(|path| diarization_event_speaker_count(path, &candidate.id, errors));
    let speaker_count = diarization_speaker_count
        .map(|diarization| diarization.max(transcript_speaker_count))
        .unwrap_or(transcript_speaker_count);
    let entity_count = candidate
        .graph_path
        .as_deref()
        .map(|path| graph_entity_count(path, errors))
        .or_else(|| {
            candidate
                .materialized_graph_path
                .as_deref()
                .map(|path| materialized_graph_entity_count(path, errors))
        })
        .unwrap_or(0);

    let mut mtimes = Vec::new();
    if let Some(path) = &candidate.transcript_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.graph_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.transcript_event_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.diarization_event_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.projection_event_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.notes_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.materialized_graph_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }
    if let Some(path) = &candidate.usage_path
        && let Some(ts) = modified_millis(path)
    {
        mtimes.push(ts);
    }

    let created_at = mtimes.iter().copied().min().unwrap_or_else(now_millis);
    let ended_at = mtimes.iter().copied().max();
    let duration_seconds = ended_at.map(|end| end.saturating_sub(created_at) / 1000);
    Some(SessionMetadata {
        id: candidate.id.clone(),
        title: None,
        created_at,
        ended_at,
        duration_seconds,
        status: "complete".to_string(),
        segment_count,
        speaker_count,
        entity_count,
        transcript_path: String::new(),
        graph_path: String::new(),
        deleted: false,
        deleted_at: None,
    })
}

pub fn rebuild_index_from_files() -> Result<SessionRecoveryReport, String> {
    let _guard = INDEX_LOCK
        .lock()
        .map_err(|e| format!("index lock poisoned: {}", e))?;
    let mut index = load_index_checked()?;
    let existing_ids: HashSet<String> = index.iter().map(|entry| entry.id.clone()).collect();
    let (candidates, discovered) = collect_recovery_candidates();
    let mut report = SessionRecoveryReport {
        discovered,
        ..SessionRecoveryReport::default()
    };

    for candidate in candidates.values() {
        if existing_ids.contains(&candidate.id) {
            report.skipped += 1;
            continue;
        }
        match recovered_metadata(candidate, &mut report.errors) {
            Some(metadata) => {
                index.push(metadata);
                report.recovered += 1;
            }
            None => report.skipped += 1,
        }
    }

    if report.recovered > 0 {
        index.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        save_index(&index)?;
    }

    Ok(report)
}

/// Reopen a prior Stop before resuming capture or starting the final disk save.
/// Exit restores the capture end only after the saved work has been confirmed.
pub(crate) fn reopen_session(session_id: &str) -> Result<Option<(u64, u64)>, String> {
    let _guard = INDEX_LOCK.lock().map_err(|_| "session_index_unavailable")?;
    let mut index = load_index_checked()?;
    let Some(entry) = index
        .iter_mut()
        .find(|entry| entry.id == session_id && entry.status == "complete")
    else {
        return Ok(None);
    };
    let previous_stop = entry.ended_at.take().zip(entry.duration_seconds.take());
    entry.status = "active".into();
    save_index(&index)?;
    Ok(previous_stop)
}

pub(crate) enum SessionBoundary {
    CaptureStopped,
    RotationOrExit { previous_stop: Option<(u64, u64)> },
}

pub(crate) fn update_session_boundary(
    session_id: &str,
    boundary: SessionBoundary,
) -> Result<(), String> {
    let _guard = INDEX_LOCK.lock().map_err(|_| "session_index_unavailable")?;
    let mut index = load_index_checked()?;
    let Some(entry) = index.iter_mut().find(|entry| entry.id == session_id) else {
        return Ok(());
    };
    let (end, duration) = match boundary {
        // An idle exit or rotation preserves the preceding Stop's timestamp.
        SessionBoundary::RotationOrExit { .. }
            if entry.status == "complete"
                && entry.ended_at.is_some()
                && entry.duration_seconds.is_some() =>
        {
            return Ok(());
        }
        SessionBoundary::RotationOrExit {
            previous_stop: Some(end),
        } => end,
        SessionBoundary::CaptureStopped
        | SessionBoundary::RotationOrExit {
            previous_stop: None,
        } => {
            // Stop records this capture even if its best-effort resume index
            // update failed, leaving the preceding capture's end on disk.
            let end = now_millis();
            (end, end.saturating_sub(entry.created_at) / 1000)
        }
    };
    entry.status = "complete".into();
    entry.ended_at = Some(end);
    entry.duration_seconds = Some(duration);
    save_index(&index)
}

#[cfg(test)]
pub(crate) static FINALIZE_AFTER: Mutex<Option<std::sync::mpsc::Receiver<()>>> = Mutex::new(None);

/// Finalize on rotation or shutdown, retaining the last Stop time if idle.
pub fn finalize_session(session_id: &str) -> Result<(), String> {
    finalize_session_after_save(session_id, None)
}

pub(crate) fn finalize_session_after_save(
    session_id: &str,
    previous_stop: Option<(u64, u64)>,
) -> Result<(), String> {
    #[cfg(test)]
    if let Some(release) = FINALIZE_AFTER.lock().unwrap().take() {
        release.recv().unwrap();
    }
    update_session_boundary(
        session_id,
        SessionBoundary::RotationOrExit { previous_stop },
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// Soft-delete / restore / purge tests. These mutate process-global env so they
// share the same guard pattern and lock used by `sessions::usage::tests` and
// `user_data::tests`.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_tempdir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-sessions-{}-{}-{}-{}",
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
    fn shutdown_periodic_stats_predicate_runs_under_the_index_lock() {
        crate::user_data::in_private_test_process(|| {
            update_stats_if("", Some((0, 0)), 0, || {
                assert!(matches!(
                    INDEX_LOCK.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                false
            })
            .unwrap();
        });
    }

    #[test]
    fn home_guard_isolates_session_storage_and_recovery() {
        crate::user_data::check_home_guard(HomeGuard::set);
    }

    #[test]
    fn registration_retains_150_rows_in_order_including_trash() {
        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("retains-rows");
        let _home = HomeGuard::set(&dir);
        let ids: Vec<_> = (0..150).map(|n| format!("fixture-{n:03}")).collect();

        for id in &ids {
            register_session(id).unwrap();
            if id == &ids[0] {
                soft_delete_session(id).unwrap();
            }
        }

        let rows = crate::commands::list_sessions(None);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(rows.len(), 150);
        assert!(rows.iter().map(|row| &row.id).eq(ids.iter().rev()));
        let oldest = rows.last().unwrap();
        assert!(oldest.deleted && oldest.deleted_at.is_some());
    }

    impl HomeGuard {
        #[allow(unsafe_code)]
        fn set(dir: &std::path::Path) -> Self {
            let prev_home = std::env::var("HOME").ok();
            let prev_userprofile = std::env::var("USERPROFILE").ok();
            crate::storage_roots::test_root::assert_owned(dir);
            let prev_data_dir = std::env::var_os(crate::user_data::DATA_DIR_ENV);
            // SAFETY: serialized by crate::sessions::TEST_HOME_LOCK.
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

    fn make_meta(id: &str) -> SessionMetadata {
        SessionMetadata {
            id: id.to_string(),
            title: None,
            created_at: now_millis(),
            ended_at: None,
            duration_seconds: None,
            status: "complete".to_string(),
            segment_count: 0,
            speaker_count: 0,
            entity_count: 0,
            transcript_path: String::new(),
            graph_path: String::new(),
            deleted: false,
            deleted_at: None,
        }
    }

    fn write_artifact(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create artifact parent");
        }
        fs::write(path, contents).expect("write session artifact");
    }

    fn seed_legacy_artifacts(session_id: &str) -> (PathBuf, PathBuf) {
        let transcript = write_transcript(session_id, None);
        let graph = crate::user_data::graph_path(session_id).unwrap();
        crate::graph::temporal::TemporalKnowledgeGraph::new()
            .save_to_file(&graph)
            .unwrap();
        (transcript, graph)
    }

    #[test]
    fn moved_legacy_paths_allow_delete_and_purge() {
        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("moved-session-cleanup");
        let former_root = dir.join("former");
        let current_root = dir.join("current");
        let _home = HomeGuard::set(&current_root);
        let id = "moved-fixture";
        let mut outcomes = Vec::new();
        for purge in [false, true] {
            let (transcript, graph) = seed_legacy_artifacts(id);
            let stored_transcript = former_root.join("transcripts").join("moved-fixture.jsonl");
            let stored_graph = former_root.join("graphs").join("moved-fixture.json");
            write_artifact(&stored_transcript, b"original transcript");
            write_artifact(&stored_graph, b"original graph");
            let mut entry = make_meta(id);
            entry.transcript_path = stored_transcript.to_string_lossy().into_owned();
            entry.graph_path = stored_graph.to_string_lossy().into_owned();
            entry.deleted = purge;
            entry.deleted_at = purge.then_some(0);
            save_index(&[entry]).unwrap();

            let succeeded = if purge {
                purge_expired_sessions().is_ok()
            } else {
                permanently_delete_session(id).is_ok()
            };
            outcomes.push((
                succeeded,
                transcript.exists(),
                graph.exists(),
                find_session(id).is_some(),
            ));
            assert_eq!(fs::read(stored_transcript).unwrap(), b"original transcript");
            assert_eq!(fs::read(stored_graph).unwrap(), b"original graph");
        }
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(
            outcomes,
            [(true, false, false, false); 2],
            "operation succeeded, transcript remains, graph remains, index row remains"
        );
    }

    #[test]
    fn registration_writes_both_required_path_fields_as_empty_strings() {
        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("blank-index-path-fields");
        let _home = HomeGuard::set(&dir);
        register_session("fixture").unwrap();

        let bytes = fs::read(sessions_index_path().unwrap()).unwrap();
        let rows: Vec<SessionMetadata> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].transcript_path.is_empty());
        assert!(rows[0].graph_path.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copied_profile_can_list_review_export_trash_and_purge_all_sessions() {
        use crate::commands::{build_session_timeline_cmd, export_session_bundle, load_session};

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("copy-session-profile");
        let original_root = dir.join("original");
        let copied_root = dir.join("copy");
        let ids = ["fixture-first", "fixture-second"];
        let original_paths = {
            let _home = HomeGuard::set(&original_root);
            let mut rows = Vec::new();
            let mut original_paths = Vec::new();
            for id in ids {
                let (transcript, graph) = seed_legacy_artifacts(id);
                let mut row = make_meta(id);
                row.transcript_path = transcript.to_string_lossy().into_owned();
                row.graph_path = graph.to_string_lossy().into_owned();
                rows.push(row);
                original_paths.extend([transcript, graph]);
            }
            save_index(&rows).unwrap();
            original_paths
        };

        let _home = HomeGuard::set(&copied_root);
        let index = sessions_index_path().unwrap();
        fs::copy(original_root.join("sessions.json"), &index).unwrap();
        let before = fs::read(&index).unwrap();
        let copied_paths: Vec<_> = original_paths
            .iter()
            .map(|original| {
                let copy = copied_root.join(original.strip_prefix(&original_root).unwrap());
                write_artifact(&copy, &fs::read(original).unwrap());
                copy
            })
            .collect();

        let listed = crate::commands::list_sessions(None);
        assert!(listed.iter().map(|row| row.id.as_str()).eq(ids));
        tauri::async_runtime::block_on(async {
            for id in ids {
                let review = load_session(id.into()).await.unwrap();
                assert_eq!(review.transcript[0].text, "Recovered transcript");
                let export = export_session_bundle(id.into()).await.unwrap();
                assert_eq!(export.transcript[0].text, "Recovered transcript");
                assert!(export.graph.is_some());
                build_session_timeline_cmd(id.into(), None).await.unwrap();
            }
        });
        assert_eq!(fs::read(&index).unwrap(), before);

        for id in ids {
            soft_delete_session(id).unwrap();
        }
        assert!(copied_paths.iter().all(|path| path.exists()));
        let mut trashed = load_index_checked().unwrap();
        for row in &mut trashed {
            assert!(row.deleted && row.deleted_at.is_some());
            let original = listed
                .iter()
                .find(|original| original.id == row.id)
                .unwrap();
            assert_eq!(row.transcript_path, original.transcript_path);
            assert_eq!(row.graph_path, original.graph_path);
            row.deleted_at = Some(0);
        }
        save_index(&trashed).unwrap();
        assert_eq!(purge_expired_sessions().unwrap(), ids);
        assert!(load_index_checked().unwrap().is_empty());
        assert!(copied_paths.iter().all(|path| !path.exists()));
        assert!(original_paths.iter().all(|path| path.exists()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn indexed_paths_accept_root_spelling_and_relative_legacy_paths() {
        let dir = unique_tempdir("indexed-path-spelling");
        let root = dir.join("MixedRoot");
        fs::create_dir(&root).unwrap();
        let transcript = Path::new("transcripts/fixture.jsonl");
        let graph = Path::new("graphs/fixture.json");
        let derived = (root.join(transcript), root.join(graph));
        let mut row = make_meta("fixture");
        for spelling in [
            root.clone(),
            dir.join("MIXEDROOT"),
            fs::canonicalize(&root).unwrap(),
            PathBuf::new(),
        ] {
            row.transcript_path = spelling.join(transcript).to_string_lossy().into_owned();
            row.graph_path = spelling.join(graph).to_string_lossy().into_owned();
            assert_eq!(
                resolve_indexed_session_paths(&root, &row.id, Some(&row)).unwrap(),
                derived
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn indexed_paths_read_windows_legacy_spelling_on_every_host() {
        let root = unique_tempdir("indexed-windows-paths");
        let mut row = make_meta("fixture");
        let derived = (
            root.join("transcripts/fixture.jsonl"),
            root.join("graphs/fixture.json"),
        );
        for (transcript, graph) in [
            (
                r"C:\old\transcripts\fixture.jsonl",
                r"C:\old\graphs\fixture.json",
            ),
            (
                r"\\server\share\transcripts\fixture.jsonl",
                r"\\server\share\graphs\fixture.json",
            ),
            (
                r"//server/share\transcripts\fixture.jsonl",
                r"//server/share\graphs\fixture.json",
            ),
            (r"transcripts\fixture.jsonl", r"graphs\fixture.json"),
        ] {
            row.transcript_path = transcript.into();
            row.graph_path = graph.into();
            assert_eq!(
                resolve_indexed_session_paths(&root, &row.id, Some(&row)).unwrap(),
                derived
            );
        }
        for transcript in [
            r"C:\old\.\transcripts\fixture.jsonl",
            r"C:\old\..\transcripts\fixture.jsonl",
            r"C:.\transcripts\fixture.jsonl",
            r"//server/share\..\transcripts\fixture.jsonl",
            r"C:\old\transcripts\other.jsonl",
        ] {
            row.transcript_path = transcript.into();
            assert!(resolve_indexed_session_paths(&root, &row.id, Some(&row)).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn assert_historical_paths_refused(root: &Path, id: &str) {
        use crate::commands::{
            build_session_timeline_cmd, export_session_bundle, load_session,
            load_session_transcript,
        };
        use crate::persistence::{FileMemoryRepository, LocalMemoryRepository};

        let refusals = tauri::async_runtime::block_on(async {
            [
                load_session(id.into()).await.expect_err("Review refusal"),
                load_session_transcript(id.into())
                    .await
                    .expect_err("transcript refusal"),
                export_session_bundle(id.into())
                    .await
                    .expect_err("export refusal"),
                build_session_timeline_cmd(id.into(), None)
                    .await
                    .expect_err("timeline refusal"),
            ]
        });
        for error in refusals {
            assert!(
                matches!(&error, crate::error::AppError::Unknown(reason)
                    if reason == INVALID_INDEXED_ARTIFACT_PATH),
                "expected a redacted path refusal, got {error}"
            );
        }
        for repository in [
            FileMemoryRepository::user_data(),
            FileMemoryRepository::with_data_root(root),
        ] {
            assert_eq!(
                repository.session_artifacts(id).unwrap_err(),
                INVALID_INDEXED_ARTIFACT_PATH,
            );
        }
    }

    fn assert_cleanup_preserves_files(id: &str, paths: &[&Path]) {
        let index = sessions_index_path().unwrap();
        let before = fs::read(&index).unwrap();
        let contents: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();

        assert_eq!(
            permanently_delete_session(id).unwrap_err(),
            INVALID_INDEXED_ARTIFACT_PATH
        );
        assert!(
            purge_expired_sessions()
                .unwrap_err()
                .contains(INVALID_INDEXED_ARTIFACT_PATH)
        );

        assert_eq!(fs::read(index).unwrap(), before);
        for (path, expected) in paths.iter().zip(contents) {
            assert_eq!(fs::read(path).unwrap(), expected);
        }
    }

    #[test]
    fn historical_surfaces_require_the_same_session_and_managed_root() {
        use crate::commands::{build_session_timeline_cmd, export_session_bundle, load_session};
        use crate::persistence::{FileMemoryRepository, LocalMemoryRepository};

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("indexed-artifact-containment");
        let root = dir.join("store");
        let _home = HomeGuard::set(&root);
        let id = "2026-08-19_12-37-42";
        let other_id = "other-session";
        let (owned_transcript, owned_graph) = seed_legacy_artifacts(id);
        let (other_transcript, other_graph) = seed_legacy_artifacts(other_id);
        register_session(id).unwrap();
        let mut entry = find_session(id).unwrap();
        entry.deleted = true;
        entry.deleted_at = Some(0);

        let (review, export) = tauri::async_runtime::block_on(async {
            let review = load_session(id.into()).await.expect("historical Review");
            let export = export_session_bundle(id.into())
                .await
                .expect("historical export");
            build_session_timeline_cmd(id.into(), None)
                .await
                .expect("historical timeline");
            (review, export)
        });
        assert_eq!(review.transcript[0].text, "Recovered transcript");
        assert!(export.graph.is_some());
        for repository in [
            FileMemoryRepository::user_data(),
            FileMemoryRepository::with_data_root(&root),
        ] {
            let paths = repository.session_artifact_paths(id).unwrap();
            assert!(paths.contains(&owned_transcript));
            assert!(paths.contains(&owned_graph));
        }

        let outside_transcript = dir.join(owned_transcript.file_name().unwrap());
        let outside_graph = dir.join(owned_graph.file_name().unwrap());
        fs::copy(&owned_transcript, &outside_transcript).unwrap();
        fs::copy(&owned_graph, &outside_graph).unwrap();
        write_artifact(
            &crate::user_data::transcript_events_path(id).unwrap(),
            b"malformed canonical log",
        );
        let with_parent_component = |path: &Path| {
            let parent = path.parent().unwrap();
            let sep = std::path::MAIN_SEPARATOR;
            PathBuf::from(format!(
                "{}{sep}..{sep}{}{sep}{}",
                parent.display(),
                parent.file_name().unwrap().to_string_lossy(),
                path.file_name().unwrap().to_string_lossy(),
            ))
        };
        let with_current_component = |path: &Path| {
            let sep = std::path::MAIN_SEPARATOR;
            PathBuf::from(format!(
                "{}{sep}.{sep}{}",
                root.display(),
                path.strip_prefix(&root).unwrap().display()
            ))
        };
        let wrong_folder = root.join("wrong-folder");
        let owned_files = [owned_transcript.as_path(), owned_graph.as_path()];
        for (bad_transcript, bad_graph) in [
            (
                with_parent_component(&owned_transcript),
                with_parent_component(&owned_graph),
            ),
            (outside_transcript, outside_graph),
            (other_transcript, other_graph),
            (
                wrong_folder.join(owned_transcript.file_name().unwrap()),
                wrong_folder.join(owned_graph.file_name().unwrap()),
            ),
            (
                with_current_component(&owned_transcript),
                with_current_component(&owned_graph),
            ),
        ] {
            entry.transcript_path = bad_transcript.to_string_lossy().into_owned();
            save_index(std::slice::from_ref(&entry)).unwrap();
            assert_historical_paths_refused(&root, id);
            assert_cleanup_preserves_files(id, &owned_files);
            entry.transcript_path = owned_transcript.to_string_lossy().into_owned();
            entry.graph_path = bad_graph.to_string_lossy().into_owned();
            save_index(std::slice::from_ref(&entry)).unwrap();
            assert_historical_paths_refused(&root, id);
            assert_cleanup_preserves_files(id, &owned_files);
            entry.graph_path = owned_graph.to_string_lossy().into_owned();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn historical_surfaces_refuse_linked_legacy_artifacts_and_parents() {
        crate::user_data::in_private_test_process(check_linked_legacy_artifacts);
    }

    #[cfg(any(unix, windows))]
    fn check_linked_legacy_artifacts() {
        let root = crate::user_data::resolve_data_root().unwrap();
        let id = "linked-legacy";
        let artifacts = seed_legacy_artifacts(id);
        let mut row = make_meta(id);
        row.deleted = true;
        row.deleted_at = Some(0);
        save_index(&[row]).unwrap();

        #[cfg(unix)]
        {
            let transcript = &artifacts.0;
            let target = transcript.with_extension("original");
            fs::rename(transcript, &target).unwrap();
            std::os::unix::fs::symlink(&target, transcript).unwrap();
            assert_historical_paths_refused(&root, id);
            assert_cleanup_preserves_files(id, &[transcript, &artifacts.1, &target]);
            fs::remove_file(transcript).unwrap();
            fs::rename(target, transcript).unwrap();
        }
        let managed_parent = artifacts.1.parent().unwrap();
        let relocated_parent = root.parent().unwrap().join("relocated-graphs");
        fs::rename(managed_parent, &relocated_parent).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&relocated_parent, managed_parent).unwrap();
        #[cfg(windows)]
        {
            // Junction creation does not need Windows Developer Mode.
            let output = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(managed_parent)
                .arg(&relocated_parent)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        assert_historical_paths_refused(&root, id);
        assert_cleanup_preserves_files(id, &[&artifacts.0, &artifacts.1]);
        #[cfg(unix)]
        fs::remove_file(managed_parent).unwrap();
        #[cfg(windows)]
        fs::remove_dir(managed_parent).unwrap();
    }

    fn seed_control_plane(
        root: &Path,
        session_id: &str,
        v2: bool,
    ) -> (
        crate::persistence::session_artifact_manifest::SessionArtifactManifestV1,
        Vec<u8>,
    ) {
        use crate::persistence::session_artifact_manifest::{
            ArtifactAvailability, ArtifactContentIdentity, ArtifactPrivacyClass,
            SessionArtifactEntry, SessionArtifactKind, SessionSemanticsTransitionProofV1,
            session_control_identities_for,
        };
        use crate::persistence::session_semantics::{
            HistoricalOriginalAudio, SessionSemanticsVersion,
            historical_session_bootstrap_candidate, session_control_plane_paths,
            store_coordination_path,
        };

        let idempotency_id = "seed-control-plane";
        let mut manifest = historical_session_bootstrap_candidate(
            session_id,
            idempotency_id,
            Vec::new(),
            HistoricalOriginalAudio::NoObservableBytes,
        )
        .unwrap();
        let (proof, sha256) =
            SessionSemanticsTransitionProofV1::v1_to_v2(session_id, idempotency_id)
                .unwrap()
                .canonical_bytes_and_digest()
                .unwrap();
        manifest.generation = 1;
        if v2 {
            manifest.session_semantics_version = SessionSemanticsVersion::V2;
            manifest.transition.fingerprint = sha256.clone();
            manifest.artifacts.push(SessionArtifactEntry {
                kind: SessionArtifactKind::SessionProvenanceEvents,
                privacy_class: ArtifactPrivacyClass::CanonicalSessionMemory,
                managed_identity: session_control_identities_for(session_id)
                    .unwrap()
                    .provenance,
                availability: ArtifactAvailability::Present {
                    content: ArtifactContentIdentity {
                        sha256,
                        byte_length: proof.len() as u64,
                    },
                },
            });
        }
        let paths = session_control_plane_paths(root, session_id).unwrap();
        write_artifact(&paths.manifest, &serde_json::to_vec(&manifest).unwrap());
        write_artifact(&paths.provenance, &proof);
        write_artifact(&store_coordination_path(root, session_id).unwrap(), b"");
        (manifest, proof)
    }

    fn guarded_control_plane_read_supported(root: &Path, id: &str) -> bool {
        use crate::persistence::session_artifact_manifest::{
            ManifestStoreError, SessionArtifactManifestStore,
        };
        match SessionArtifactManifestStore::qualified_existing_session(root, id) {
            Ok(_) => true,
            Err(ManifestStoreError::Qualification(error)) => {
                SessionArtifactManifestStore::after_qualification_refusal(root, id, error).is_ok()
            }
            Err(error) => panic!("fixture store could not be opened: {error:?}"),
        }
    }

    #[test]
    fn predecessor_delete_and_purge_keep_all_files_for_incompatible_control_state() {
        use crate::persistence::session_semantics::session_control_plane_paths;

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique_tempdir("delete-incompatible-floor");
        let _home = HomeGuard::set(&root);
        let id = "guard-ahead";
        let mut entry = make_meta(id);
        entry.deleted = true;
        entry.deleted_at = Some(0);
        save_index(&[entry]).unwrap();
        let index_path = sessions_index_path().unwrap();
        let index_bytes = fs::read(&index_path).unwrap();
        let content = default_session_artifact_paths(id);
        for path in &content {
            write_artifact(path, b"v1 content");
        }
        let (mut manifest, _) = seed_control_plane(&root, id, true);
        let paths = session_control_plane_paths(&root, id).unwrap();
        let v2 = serde_json::to_vec(&manifest).unwrap();
        manifest.schema_version += 1;
        let unknown_schema = serde_json::to_vec(&manifest).unwrap();
        let read_supported = guarded_control_plane_read_supported(&root, id);
        for (head, reason) in [
            (v2, "requires semantics floor v2"),
            (unknown_schema, "UnsupportedSchema"),
            (b"invalid manifest".to_vec(), "Malformed"),
        ] {
            write_artifact(&paths.manifest, &head);
            let reason = if read_supported {
                reason
            } else {
                "Session control plane unavailable: Qualification"
            };
            let delete_error = permanently_delete_session(id).unwrap_err();
            assert!(delete_error.contains(reason), "{delete_error}");
            let purge_error = purge_expired_sessions().unwrap_err();
            assert!(purge_error.contains(reason), "{purge_error}");
            assert_eq!(fs::read(&index_path).unwrap(), index_bytes);
            assert_eq!(fs::read(&paths.manifest).unwrap(), head);
            for path in &content {
                assert_eq!(fs::read(path).unwrap(), b"v1 content");
            }
        }

        if read_supported {
            let mut compatible = make_meta("compatible");
            compatible.deleted = true;
            compatible.deleted_at = Some(0);
            let compatible_path = crate::user_data::transcript_path(&compatible.id).unwrap();
            write_artifact(&compatible_path, b"purgeable");
            let mut index = load_index();
            index.push(compatible);
            save_index(&index).unwrap();
            purge_expired_sessions().expect_err("only the incompatible session is retained");
            assert!(!compatible_path.exists());
            let index = load_index();
            assert_eq!(index.len(), 1);
            assert_eq!(index[0].id, id);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_reads_refuse_v2_before_side_artifact_parsing() {
        use crate::commands::{
            export_session_bundle, load_session, load_session_data_movement_cmd,
        };
        use crate::error::AppError;

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique_tempdir("guard-ahead-side-reads");
        let _home = HomeGuard::set(&root);
        let id = "v2-side-reads";
        for path in default_session_artifact_paths(id) {
            write_artifact(&path, b"malformed private artifact");
        }
        seed_control_plane(&root, id, true);
        let reason = if guarded_control_plane_read_supported(&root, id) {
            "requires semantics floor v2"
        } else {
            "Session control plane unavailable: Qualification"
        };
        let refusals = tauri::async_runtime::block_on(async {
            [
                load_session(id.into()).await.expect_err("Review refusal"),
                load_session_data_movement_cmd(id.into())
                    .await
                    .expect_err("ledger refusal"),
                export_session_bundle(id.into())
                    .await
                    .expect_err("export refusal"),
            ]
        });
        for error in refusals {
            assert!(
                matches!(&error, AppError::SessionInvalid { reason: message } if message.contains(reason)),
                "expected control-plane refusal, got {error}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_bundle_serializes_available_control_evidence_without_the_lock() {
        use crate::commands::export_session_bundle;

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique_tempdir("historical-bundle-control-evidence");
        let _home = HomeGuard::set(&root);
        let id = "v1-export-proof";
        seed_legacy_artifacts(id);
        let (manifest, proof) = seed_control_plane(&root, id, false);
        let export = tauri::async_runtime::block_on(export_session_bundle(id.into()));
        if guarded_control_plane_read_supported(&root, id) {
            let bundle = serde_json::to_value(export.expect("guarded export")).unwrap();
            assert_eq!(bundle["transcript"][0]["text"], "Recovered transcript");
            assert_eq!(
                bundle["control_plane"],
                serde_json::json!({
                    "manifest": manifest,
                    "proof": proof,
                    "temporary_residual": false,
                })
            );
        } else {
            assert!(matches!(
                export,
                Err(crate::error::AppError::SessionInvalid { reason })
                    if reason.starts_with("Session control plane unavailable: Qualification")
            ));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn strict_reader_resolve_only_inventory_does_not_create_data_root() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let parent = unique_tempdir("resolve-only-inventory-parent");
        let data_root = parent.join("missing-data-root");
        let _guard = HomeGuard::set(&data_root);

        let paths = session_artifact_paths_for_id_resolve_only("missing-session")
            .expect("resolve missing inventory");
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("missing-session.events.jsonl"))
        );
        assert!(
            !data_root.exists(),
            "resolve-only inventory must not create the data root"
        );

        let _ = fs::remove_dir_all(parent);
    }

    #[test]
    fn strict_reader_resolve_only_index_does_not_back_up_malformed_content() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("resolve-only-malformed-index");
        let _guard = HomeGuard::set(&dir);
        fs::write(dir.join("sessions.json"), b"{ malformed index").expect("write malformed index");
        let before: Vec<_> = fs::read_dir(&dir)
            .expect("read data root before")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();

        assert!(find_session_resolve_only("missing-session").is_none());
        let paths = session_artifact_paths_for_id_resolve_only("missing-session")
            .expect("resolve default inventory");
        assert!(!paths.is_empty());

        let after: Vec<_> = fs::read_dir(&dir)
            .expect("read data root after")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();
        assert_eq!(before, after, "read-only lookup must not create a backup");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn soft_delete_flags_entry_and_stamps_timestamp() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("soft-delete");
        let _g = HomeGuard::set(&dir);

        save_index(&[make_meta("sid-1")]).expect("seed index");
        let before = now_millis();
        soft_delete_session("sid-1").expect("soft delete");

        let index = load_index();
        let entry = index.iter().find(|e| e.id == "sid-1").expect("found");
        assert!(entry.deleted, "entry must be flagged deleted");
        assert!(
            entry.deleted_at.unwrap() >= before,
            "deleted_at must be set to a recent timestamp"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_clears_deleted_flag() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("restore");
        let _g = HomeGuard::set(&dir);

        save_index(&[make_meta("sid-2")]).expect("seed index");
        soft_delete_session("sid-2").expect("soft delete");
        restore_session("sid-2").expect("restore");

        let index = load_index();
        let entry = index.iter().find(|e| e.id == "sid-2").expect("found");
        assert!(!entry.deleted, "restore must clear deleted flag");
        assert!(entry.deleted_at.is_none(), "restore must clear deleted_at");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn soft_delete_missing_session_errors() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("missing-soft");
        let _g = HomeGuard::set(&dir);

        save_index(&[]).expect("seed empty");
        let err = soft_delete_session("ghost").expect_err("must error");
        assert!(
            err.contains("not found"),
            "error should mention not found: {}",
            err
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_removes_only_expired_trashed_entries() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("purge");
        let _g = HomeGuard::set(&dir);

        let now = now_millis();
        let mut old_trash = make_meta("old-trash");
        old_trash.deleted = true;
        old_trash.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1000);

        let mut fresh_trash = make_meta("fresh-trash");
        fresh_trash.deleted = true;
        fresh_trash.deleted_at = Some(now - 1000);

        let alive = make_meta("alive");

        let mut pre_v2_trash = make_meta("pre-v2-trash");
        pre_v2_trash.deleted = true;
        pre_v2_trash.deleted_at = None; // never purge entries missing the stamp

        save_index(&[old_trash, fresh_trash, alive, pre_v2_trash]).expect("seed");

        let purged = purge_expired_sessions().expect("purge");
        assert_eq!(purged, vec!["old-trash".to_string()]);

        let remaining: Vec<String> = load_index().into_iter().map(|e| e.id).collect();
        assert_eq!(
            remaining,
            vec![
                "fresh-trash".to_string(),
                "alive".to_string(),
                "pre-v2-trash".to_string(),
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_preserves_expired_session_owned_by_live_runtime() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("purge-protected-runtime");
        let _g = HomeGuard::set(&dir);
        let now = now_millis();

        let mut active = make_meta("active-expired-trash");
        active.deleted = true;
        active.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1);
        let active_artifact = crate::user_data::transcript_path(&active.id).unwrap();
        write_artifact(&active_artifact, b"active writer may still own this file\n");

        let mut inactive = make_meta("inactive-expired-trash");
        inactive.deleted = true;
        inactive.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1);
        save_index(&[active, inactive]).expect("seed expired trash");

        let protected = HashSet::from(["active-expired-trash".to_string()]);
        let purged = purge_expired_sessions_excluding(&protected).expect("purge");

        assert_eq!(purged, vec!["inactive-expired-trash".to_string()]);
        assert!(
            active_artifact.exists(),
            "protected artifacts remain intact"
        );
        assert!(find_session("active-expired-trash").is_some());
        assert!(find_session("inactive-expired-trash").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_removes_all_expired_session_artifacts() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("purge-artifacts");
        let _g = HomeGuard::set(&dir);

        let now = now_millis();
        let mut old_trash = make_meta("old-trash-artifacts");
        old_trash.deleted = true;
        old_trash.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1000);

        let artifact_paths = default_session_artifact_paths(&old_trash.id);
        for path in &artifact_paths {
            write_artifact(path, b"{}\n");
            assert!(
                path.exists(),
                "artifact should exist before purge: {path:?}"
            );
        }

        save_index(&[old_trash]).expect("seed");
        let purged = purge_expired_sessions().expect("purge");
        assert_eq!(purged, vec!["old-trash-artifacts".to_string()]);

        for path in artifact_paths {
            assert!(!path.exists(), "purge should remove artifact: {path:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_artifact_inventory_covers_every_managed_session_file_and_temp() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("complete-artifact-inventory");
        let _g = HomeGuard::set(&dir);
        let session_id = "complete-inventory";

        let transcript = crate::user_data::transcript_path(session_id).unwrap();
        let transcript_events = crate::user_data::transcript_events_path(session_id).unwrap();
        let diarization = crate::user_data::diarization_events_path(session_id).unwrap();
        let projections = crate::user_data::projection_events_path(session_id).unwrap();
        let notes = crate::user_data::notes_path(session_id).unwrap();
        let graph = crate::user_data::graph_path(session_id).unwrap();
        let materialized_graph = crate::user_data::materialized_graph_path(session_id).unwrap();
        let movement_ledger = crate::user_data::data_movement_ledger_path(session_id).unwrap();
        let scheduler = crate::user_data::scheduler_queue_path(session_id).unwrap();
        let usage = usage::usage_path(session_id).unwrap();
        let live_assist = crate::user_data::data_root().unwrap().join("live_assist");
        let live_audit = live_assist.join(format!("{session_id}.jsonl"));
        let live_current = live_assist.join(format!("{session_id}.current.json"));

        let expected = [
            transcript,
            transcript_events,
            diarization,
            projections,
            notes.clone(),
            notes.with_extension("json.tmp"),
            graph.clone(),
            graph.with_extension("json.tmp"),
            materialized_graph.clone(),
            materialized_graph.with_extension("json.tmp"),
            movement_ledger,
            scheduler.clone(),
            scheduler.with_extension("json.tmp"),
            usage.clone(),
            usage.with_extension("json.tmp"),
            live_audit,
            live_current.clone(),
            live_current.with_extension("json.tmp"),
        ]
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
        let actual = default_session_artifact_paths(session_id)
            .into_iter()
            .collect::<std::collections::HashSet<_>>();

        assert_eq!(actual, expected, "managed artifact inventory drifted");
        assert_eq!(actual.len(), 18, "artifact paths must be unique");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_recovery_inventory_is_session_scoped_and_removed_before_the_index() {
        use crate::persistence::{FileMemoryRepository, LocalMemoryRepository};

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("transcript-recovery-inventory");
        let _home = HomeGuard::set(&dir);
        let session = "orchard";
        save_index(&[make_meta(session)]).unwrap();
        let events = crate::user_data::transcript_events_path(session).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let gap = events.with_added_extension(format!("{id}.gap"));
        let quarantine = events.with_added_extension(format!("{id}.quarantine"));
        let owned = [
            events.with_added_extension("attempt"),
            events.with_added_extension("attempt-lock"),
            events.with_added_extension("attempt-stage"),
            gap,
            quarantine,
        ];
        let other = crate::user_data::transcript_events_path("pear")
            .unwrap()
            .with_added_extension(format!("{id}.gap"));
        let unrelated = events.with_added_extension("not-an-attempt.gap");
        for path in owned.iter().chain([&other, &unrelated]) {
            write_artifact(path, b"evidence");
        }

        for repo in [
            FileMemoryRepository::user_data(),
            FileMemoryRepository::with_data_root(&dir),
        ] {
            let files = repo.session_artifact_paths(session).unwrap();
            assert!(owned.iter().all(|file| files.contains(file)));
            assert!(!files.contains(&other));
            assert!(!files.contains(&unrelated));
        }
        let report = permanently_delete_session(session).unwrap();
        assert!(
            owned
                .iter()
                .all(|path| report.deleted_files.contains(path) && !path.exists())
        );
        assert!(other.exists() && unrelated.exists());
        assert!(find_session(session).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn busy_session_stream_cleanup_preserves_index_and_evidence_until_owner_releases() {
        use crate::persistence::{FileMemoryRepository, LocalMemoryRepository};

        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique_tempdir("transcript-cleanup-contention");
        let _home = HomeGuard::set(&root);
        for (projection, directory_busy) in
            [(false, true), (false, false), (true, true), (true, false)]
        {
            let session = "orchard";
            let mut metadata = make_meta(session);
            metadata.deleted = true;
            metadata.deleted_at = Some(0);
            save_index(&[metadata]).unwrap();

            let source = if projection {
                crate::user_data::projection_events_path(session)
            } else {
                crate::user_data::transcript_events_path(session)
            }
            .unwrap();
            let directory_lock =
                crate::persistence::canonical_durability::transcript_coordination_path(&source);
            let lease = source.with_added_extension("attempt-lock");
            let evidence =
                source.with_added_extension(format!("{}.quarantine", uuid::Uuid::new_v4()));
            write_artifact(&source, b"source");
            write_artifact(&lease, b"");
            write_artifact(&directory_lock, b"");
            write_artifact(&evidence, b"evidence");
            let owner = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(if directory_busy {
                    &directory_lock
                } else {
                    &lease
                })
                .unwrap();
            owner.try_lock().unwrap();

            let expected = "Session stream cleanup unavailable: Contended";
            assert_eq!(permanently_delete_session(session).unwrap_err(), expected);
            assert!(purge_expired_sessions().unwrap_err().contains(expected));
            for repo in [
                FileMemoryRepository::user_data(),
                FileMemoryRepository::with_data_root(&root),
            ] {
                assert_eq!(
                    repo.delete_session_artifacts(session).unwrap_err(),
                    expected
                );
            }
            assert!(find_session(session).is_some());
            assert_eq!(fs::read(&source).unwrap(), b"source");
            assert_eq!(fs::read(&evidence).unwrap(), b"evidence");
            assert!(lease.exists());

            drop(owner);
            if directory_busy {
                let report = FileMemoryRepository::with_data_root(&root)
                    .delete_session_artifacts(session)
                    .unwrap();
                assert!(report.deleted_files.contains(&evidence) && !report.has_failures());
            }
            permanently_delete_session(session).unwrap();
            assert!(!source.exists() && !lease.exists() && !evidence.exists());
            assert!(find_session(session).is_none());
            assert!(
                directory_lock.exists(),
                "cleanup keeps the shared directory lock"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcript_inventory_obstruction_preserves_session_and_other_artifacts() {
        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("transcript-inventory-obstruction");
        let _home = HomeGuard::set(&dir);
        let session = "orchard";
        save_index(&[make_meta(session)]).unwrap();
        write_artifact(&dir.join("transcripts"), b"obstructed");
        let notes = crate::user_data::notes_path(session).unwrap();
        write_artifact(&notes, b"retained");

        assert!(permanently_delete_session(session).is_err());
        assert_eq!(fs::read(notes).unwrap(), b"retained");
        assert!(find_session(session).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn permanent_delete_owns_only_this_sessions_projection_recovery_and_receipt_files() {
        let _lock = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("projection-receipt-inventory");
        let _home = HomeGuard::set(&dir);
        save_index(&[make_meta("orchard"), make_meta("forest")]).unwrap();
        let gap = uuid::Uuid::new_v4();
        let mut keep = Vec::new();
        let mut remove = Vec::new();
        for (id, paths) in [("forest", &mut keep), ("orchard", &mut remove)] {
            let stream = crate::user_data::resolve_projection_events_path(id).unwrap();
            for suffix in [
                "attempt".to_owned(),
                "attempt-stage".into(),
                format!("{gap}.gap"),
                format!("{gap}.quarantine"),
                "qualified-receipt".into(),
                "unqualified-receipt".into(),
                "attempt-origin".into(),
                "recovered-unqualified-attempt".into(),
            ] {
                let path = stream.with_added_extension(suffix);
                write_artifact(&path, b"twig");
                paths.push(path);
            }
        }
        let inventory = session_artifact_paths_for_id_resolve_only("orchard").unwrap();
        assert!(remove.iter().all(|p| inventory.contains(p)));
        assert!(keep.iter().all(|p| !inventory.contains(p)));
        permanently_delete_session("orchard").unwrap();
        assert!(remove.iter().all(|p| !p.exists()));
        assert!(keep.iter().all(|p| p.is_file()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn permanent_delete_preserves_index_on_residual_and_retry_finishes() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("permanent-delete-retry");
        let _g = HomeGuard::set(&dir);
        let session_id = "permanent-delete-retry";
        let metadata = make_meta(session_id);
        let paths = default_session_artifact_paths(session_id);
        let residual = crate::user_data::scheduler_queue_path(session_id).unwrap();
        for path in &paths {
            if path == &residual {
                fs::create_dir_all(path).expect("create undeletable directory artifact");
            } else {
                write_artifact(path, b"fixture");
            }
        }
        save_index(&[metadata]).expect("seed index");

        let error = permanently_delete_session(session_id)
            .expect_err("directory-shaped artifact must preserve the index");
        assert!(
            error.contains("Session artifact unlink failed"),
            "unlink failure should be reported: {error}"
        );
        assert!(
            find_session(session_id).is_some(),
            "failed deletion must preserve retry anchor"
        );
        assert!(residual.is_dir(), "residual artifact must remain");
        for path in paths.iter().filter(|path| *path != &residual) {
            assert!(
                !path.exists(),
                "successful unlinks should not be rolled back: {path:?}"
            );
        }

        fs::remove_dir(&residual).expect("remove blocking directory");
        write_artifact(&residual, b"retryable");
        let report = permanently_delete_session(session_id).expect("retry delete");
        assert!(
            report.deleted_files.contains(&residual),
            "retry should remove the repaired residual"
        );
        assert!(
            !report.missing_files.is_empty(),
            "retry should tolerate files removed by the first attempt"
        );
        assert!(find_session(session_id).is_none(), "index is removed last");
        assert!(
            paths.iter().all(|path| !path.exists()),
            "no managed artifact may survive a successful retry"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn permanent_delete_rejects_indexed_paths_outside_managed_data_root() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dir = unique_tempdir("delete-containment-root");
        let outside = unique_tempdir("delete-containment-outside");
        let _guard = HomeGuard::set(&dir);
        let session_id = "delete-containment";
        let outside_file = outside.join("must-not-delete.jsonl");
        write_artifact(&outside_file, b"outside managed root");

        let (transcript, graph) = seed_legacy_artifacts(session_id);
        let mut metadata = make_meta(session_id);
        metadata.transcript_path = outside_file.to_string_lossy().to_string();
        save_index(&[metadata]).expect("seed tampered index path");

        let error = permanently_delete_session(session_id)
            .expect_err("external indexed path must block index removal");
        assert_eq!(error, INVALID_INDEXED_ARTIFACT_PATH);
        assert!(transcript.exists() && graph.exists());
        assert!(
            outside_file.exists(),
            "external file must never be unlinked"
        );
        assert!(
            find_session(session_id).is_some(),
            "index remains as a recovery anchor"
        );

        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn permanent_delete_rejects_cross_session_and_index_paths() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dir = unique_tempdir("delete-cross-session-containment");
        let _guard = HomeGuard::set(&dir);

        let victim_path = crate::user_data::transcript_path("victim-session").unwrap();
        write_artifact(&victim_path, b"victim transcript must survive\n");

        let (transcript, graph) = seed_legacy_artifacts("attacker-session");
        let mut attacker = make_meta("attacker-session");
        attacker.transcript_path = victim_path.to_string_lossy().to_string();
        attacker.graph_path = sessions_index_path()
            .expect("sessions index path")
            .to_string_lossy()
            .to_string();
        let victim = make_meta("victim-session");
        save_index(&[attacker, victim]).expect("seed tampered index");

        let error = permanently_delete_session("attacker-session")
            .expect_err("cross-session paths must preserve the index anchor");
        assert_eq!(error, INVALID_INDEXED_ARTIFACT_PATH);
        assert!(transcript.exists() && graph.exists());
        assert!(
            victim_path.exists(),
            "victim artifact must never be unlinked"
        );
        assert!(
            sessions_index_path().expect("sessions index").exists(),
            "the index cannot delete itself"
        );
        assert!(find_session("attacker-session").is_some());
        assert!(find_session("victim-session").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_reports_residuals_preserves_only_failed_entries_and_retries() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("purge-residual-retry");
        let _g = HomeGuard::set(&dir);
        let now = now_millis();

        let mut blocked = make_meta("purge-blocked");
        blocked.deleted = true;
        blocked.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1);
        let blocked_paths = default_session_artifact_paths(&blocked.id);
        let residual = crate::user_data::data_movement_ledger_path(&blocked.id).unwrap();
        for path in &blocked_paths {
            if path == &residual {
                fs::create_dir_all(path).expect("create blocking artifact directory");
            } else {
                write_artifact(path, b"blocked");
            }
        }

        let mut clean = make_meta("purge-clean");
        clean.deleted = true;
        clean.deleted_at = Some(now - TRASH_RETENTION_MILLIS - 1);
        let clean_paths = default_session_artifact_paths(&clean.id);
        for path in &clean_paths {
            write_artifact(path, b"clean");
        }
        save_index(&[blocked, clean]).expect("seed expired trash");

        let error = purge_expired_sessions().expect_err("residual must be reported");
        assert!(
            error.contains("Session artifact unlink failed"),
            "purge should report the unlink failure: {error}"
        );
        let remaining = load_index();
        assert_eq!(
            remaining
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["purge-blocked"],
            "successful sessions are indexed last; failed session stays retryable"
        );
        assert!(clean_paths.iter().all(|path| !path.exists()));
        assert!(residual.is_dir());

        fs::remove_dir(&residual).expect("remove blocking directory");
        write_artifact(&residual, b"retryable");
        let purged = purge_expired_sessions().expect("retry purge");
        assert_eq!(purged, vec!["purge-blocked".to_string()]);
        assert!(load_index().is_empty());
        assert!(blocked_paths.iter().all(|path| !path.exists()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_session_json_loads_with_deleted_defaulted_to_false() {
        // Pre-SessionsBrowser-v2 files won't have `deleted` / `deleted_at`.
        // `#[serde(default)]` on those fields must let them load cleanly.
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("legacy");
        let _g = HomeGuard::set(&dir);

        let legacy = r#"[{
            "id":"legacy-1",
            "title":null,
            "created_at":1,
            "ended_at":null,
            "duration_seconds":null,
            "status":"complete",
            "segment_count":0,
            "speaker_count":0,
            "entity_count":0,
            "transcript_path":"",
            "graph_path":""
        }]"#;
        let path = sessions_index_path().expect("path");
        fs::write(&path, legacy).unwrap();

        let index = load_index();
        assert_eq!(index.len(), 1);
        assert!(!index[0].deleted);
        assert!(index[0].deleted_at.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    fn write_transcript(session_id: &str, speaker_id: Option<&str>) -> PathBuf {
        let path = crate::user_data::transcript_path(session_id).expect("transcript path");
        let segment = crate::state::TranscriptSegment {
            id: "seg-1".into(),
            source_id: "test-source".into(),
            speaker_id: speaker_id.map(str::to_string),
            speaker_label: speaker_id.map(str::to_string),
            text: "Recovered transcript".into(),
            start_time: 0.0,
            end_time: 1.0,
            confidence: 0.9,
        };
        let json = serde_json::to_string(&segment).expect("serialize segment");
        fs::write(&path, format!("{json}\n")).expect("write transcript");
        path
    }

    fn write_transcript_events(session_id: &str, speaker_id: Option<&str>) -> PathBuf {
        let path =
            crate::user_data::transcript_events_path(session_id).expect("transcript event path");
        let event = crate::projections::TranscriptEvent {
            span_id: "span-1".into(),
            provider: "test".into(),
            source_id: "test-source".into(),
            provider_item_id: None,
            transcript_segment_id: Some("seg-1".into()),
            speaker_id: speaker_id.map(str::to_string),
            speaker_label: speaker_id.map(str::to_string),
            channel: None,
            text: "Recovered event transcript".into(),
            start_time: 0.0,
            end_time: 1.0,
            confidence: 0.9,
            is_final: true,
            stability: crate::projections::TranscriptEventStability::Final,
            revision_number: 1,
            supersedes: None,
            turn_id: None,
            end_of_turn: true,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: now_millis(),
        };
        let json = serde_json::to_string(&event).expect("serialize transcript event");
        fs::write(&path, format!("{json}\n")).expect("write transcript event");
        path
    }

    #[test]
    fn rebuild_index_recovers_orphaned_transcript() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recover-transcript");
        let _g = HomeGuard::set(&dir);

        write_transcript("orphan-1", Some("speaker-a"));
        save_index(&[]).expect("seed empty index");

        let report = rebuild_index_from_files().expect("recover");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.skipped, 0);

        let index = load_index();
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].id, "orphan-1");
        assert_eq!(index[0].segment_count, 1);
        assert_eq!(index[0].speaker_count, 1);
        assert!(index[0].transcript_path.is_empty());
        assert!(index[0].graph_path.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebuild_index_recovers_orphaned_transcript_events() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recover-transcript-events");
        let _g = HomeGuard::set(&dir);

        write_transcript_events("event-only-1", Some("speaker-event"));
        save_index(&[]).expect("seed empty index");

        let report = rebuild_index_from_files().expect("recover");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.skipped, 0);

        let index = load_index();
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].id, "event-only-1");
        assert_eq!(index[0].segment_count, 1);
        assert_eq!(index[0].speaker_count, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    fn write_diarization_revision(
        session_id: &str,
        span_id: &str,
        revision_number: u64,
        speaker_id: &str,
        append: bool,
    ) -> PathBuf {
        let path =
            crate::user_data::diarization_events_path(session_id).expect("diarization event path");
        let revision = crate::projections::DiarizationSpanRevision {
            identity: None,
            provider_revision_number: None,
            span_id: span_id.into(),
            provider: "deepgram".into(),
            timeline_id: "session".into(),
            source_id: None,
            speaker_id: Some(speaker_id.to_string()),
            speaker_label: Some(format!("Speaker {speaker_id}")),
            provider_speaker_id: None,
            channel: None,
            start_time: 0.0,
            end_time: 1.0,
            confidence: Some(0.9),
            is_final: revision_number > 1,
            stability: if revision_number > 1 {
                crate::projections::DiarizationEventStability::Stable
            } else {
                crate::projections::DiarizationEventStability::Provisional
            },
            revision_number,
            supersedes: (revision_number > 1)
                .then(|| format!("{span_id}@rev{}", revision_number - 1)),
            basis_asr_span_ids: vec![format!("{span_id}-asr")],
            basis_transcript_segment_ids: Vec::new(),
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: now_millis() + revision_number,
        };
        let json = serde_json::to_string(&revision).expect("serialize diarization revision");
        if append {
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .expect("open diarization log");
            writeln!(file, "{json}").expect("append diarization revision");
        } else {
            fs::write(&path, format!("{json}\n")).expect("write diarization revision");
        }
        path
    }

    #[test]
    fn rebuild_index_recovers_orphaned_diarization_events() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recover-diarization-events");
        let _g = HomeGuard::set(&dir);

        // Speaker-count growth across revisions: span-1 starts as spk-a then is
        // remapped (provisional -> stable) to spk-b; span-2 introduces spk-c.
        write_diarization_revision("diar-only-1", "span-1", 1, "spk-a", false);
        write_diarization_revision("diar-only-1", "span-1", 2, "spk-b", true);
        write_diarization_revision("diar-only-1", "span-2", 1, "spk-c", true);
        save_index(&[]).expect("seed empty index");

        let report = rebuild_index_from_files().expect("recover");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.skipped, 0);

        let index = load_index();
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].id, "diar-only-1");
        // span-1's spk-a was superseded by spk-b, so distinct speakers are
        // {spk-b, spk-c} = 2.
        assert_eq!(index[0].speaker_count, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diarization_log_is_a_default_session_artifact_path() {
        crate::user_data::in_private_test_process(|| {
            let paths = default_session_artifact_paths("artifact-session-1");
            let expected = crate::user_data::diarization_events_path("artifact-session-1")
                .expect("diarization path");
            assert!(
                paths.contains(&expected),
                "diarization speaker log must be in the cleanup/delete artifact set"
            );
        });
    }

    #[test]
    fn rebuild_index_skips_usage_only_zero_files() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recover-usage-zero");
        let _g = HomeGuard::set(&dir);

        let usage = usage::SessionUsage {
            session_id: "usage-only".into(),
            ..usage::SessionUsage::default()
        };
        usage::save_usage(&usage).expect("write usage");
        save_index(&[]).expect("seed empty index");

        let report = rebuild_index_from_files().expect("recover");
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 1);
        assert!(load_index().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebuild_index_does_not_duplicate_existing_ids() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recover-duplicate");
        let _g = HomeGuard::set(&dir);

        write_transcript("existing-1", Some("speaker-a"));
        save_index(&[make_meta("existing-1")]).expect("seed index");

        let report = rebuild_index_from_files().expect("recover");
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 1);
        assert_eq!(load_index().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Replace the on-disk index file with a *directory* at the same path so
    /// `fs::read_to_string` fails with a non-`NotFound` IO error (reading a
    /// directory as a file). This stands in for any transient read failure
    /// (file locked, EIO) without needing platform-specific fault injection.
    fn make_index_unreadable() -> PathBuf {
        let path = sessions_index_path().expect("index path");
        let _ = fs::remove_file(&path);
        fs::create_dir_all(&path).expect("create dir at index path");
        path
    }

    #[test]
    fn load_index_checked_distinguishes_missing_from_read_error() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("checked-classify");
        let _g = HomeGuard::set(&dir);

        // Missing file → Ok(empty), the expected first-run state.
        assert!(
            load_index_checked().expect("missing must be Ok").is_empty(),
            "absent index must classify as empty, not error"
        );

        // Malformed content is backed up but remains a mutation blocker. RMW
        // callers cannot safely infer legacy ownership from an empty fallback.
        let idx_path = sessions_index_path().expect("index path");
        if let Some(parent) = idx_path.parent() {
            fs::create_dir_all(parent).expect("index parent");
        }
        fs::write(&idx_path, b"{not-json").expect("write malformed index");
        let malformed = load_index_checked().expect_err("malformed index must block mutation");
        assert!(malformed.contains("recovery is required"));
        fs::remove_file(&idx_path).expect("remove malformed index");

        // Present-but-unreadable (a directory at the path) → Err, so RMW
        // callers abort rather than treat it as "no sessions".
        let idx_path = make_index_unreadable();
        let err = load_index_checked().expect_err("read error must propagate");
        assert!(
            err.contains("read index"),
            "error must come from the IO-error branch, got: {}",
            err
        );

        let _ = fs::remove_dir_all(&idx_path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_read_error_does_not_clobber_index() {
        // DATA LOSS guard (finding #50): a transient read failure during a
        // read-modify-write must make the writer ABORT, not overwrite the
        // index with a truncated (empty) set. We simulate the read failure by
        // putting a directory where the index file should be — reads fail, but
        // the path is "present", so it must NOT be mistaken for "no file".
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("no-clobber");
        let _g = HomeGuard::set(&dir);

        let idx_path = make_index_unreadable();

        // Each RMW entry point must surface an error rather than succeed by
        // writing an empty/truncated index over the (unreadable) target.
        assert!(
            register_session("sid-x").is_err(),
            "register_session must abort on a transient read error"
        );
        assert!(
            update_stats("sid-x", 1, 1, 1).is_err(),
            "update_stats must abort on a transient read error"
        );
        assert!(
            finalize_session("sid-x").is_err(),
            "finalize_session must abort on a transient read error"
        );

        // The path must still be the directory we planted — no RMW caller
        // replaced it with a regular (truncated) file.
        assert!(
            idx_path.is_dir(),
            "index path must remain untouched (not clobbered with a truncated file)"
        );

        let _ = fs::remove_dir_all(&idx_path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_session_duration_saturates_on_backwards_clock() {
        // finding #51(a): a backwards wall clock (NTP step) can make the
        // finalize timestamp earlier than created_at. Raw u64 subtraction
        // would debug-panic / release-wrap; saturating_sub must clamp the
        // duration to 0 instead of producing garbage.
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("clock-backwards");
        let _g = HomeGuard::set(&dir);

        // Seed a session whose created_at is FAR in the future relative to the
        // wall clock `finalize_session` will read via now_millis().
        let mut meta = make_meta("future-born");
        meta.status = "active".to_string();
        meta.created_at = u64::MAX - 5; // unreachable future → end < created_at
        meta.ended_at = None;
        meta.duration_seconds = None;
        save_index(&[meta]).expect("seed index");

        // Must not panic, even in debug builds where overflow checks are on.
        finalize_session("future-born").expect("finalize must succeed");

        let entry = load_index()
            .into_iter()
            .find(|e| e.id == "future-born")
            .expect("entry present");
        assert_eq!(entry.status, "complete");
        assert_eq!(
            entry.duration_seconds,
            Some(0),
            "backwards-clock duration must saturate to 0, not wrap"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -- audio-graph-e8e7: per-Session control-plane parity -----------------

    /// The historical bootstrap inventory is exactly the live artifact inventory
    /// minus its interrupted-write `*.json.tmp` sidecars, which have no kind in
    /// the manifest wire vocabulary. If either side drifts this fails.
    #[test]
    fn bootstrap_inventory_matches_the_live_session_artifact_inventory() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("bootstrap-inventory-parity");
        let _g = HomeGuard::set(&dir);
        let session_id = "bootstrap-parity";

        let root = crate::user_data::data_root().expect("data root");
        let live = default_session_artifact_paths(session_id)
            .into_iter()
            .collect::<HashSet<_>>();
        let bootstrap =
            crate::persistence::session_semantics::historical_managed_inventory(session_id)
                .into_iter()
                .map(|entry| root.join(entry.managed_identity))
                .collect::<HashSet<_>>();

        assert!(
            bootstrap.is_subset(&live),
            "every bootstrap identity must be a live managed artifact path"
        );
        let uncovered = live
            .difference(&bootstrap)
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            uncovered.len(),
            6,
            "only the six interrupted-write sidecars may be uncovered: {uncovered:?}"
        );
        assert!(
            uncovered.iter().all(|path| path.ends_with(".json.tmp")),
            "the uncovered paths must all be `*.json.tmp` sidecars: {uncovered:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Control residue alone must not resurrect or rename a Session: the recovery
    /// scan reads only the artifact subdirectories, never the flat root.
    #[test]
    fn recovery_scan_ignores_session_control_residue() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("recovery-ignores-control-residue");
        let _g = HomeGuard::set(&dir);
        let session_id = "control-residue-only";

        let root = crate::user_data::data_root().expect("data root");
        let paths =
            crate::persistence::session_semantics::session_control_plane_paths(&root, session_id)
                .expect("control paths");
        for path in paths.all() {
            write_artifact(path, b"control residue");
        }
        let lock =
            crate::persistence::session_semantics::store_coordination_path(&root, session_id)
                .expect("coordination path");
        write_artifact(&lock, b"");

        let report = rebuild_index_from_files().expect("rebuild");
        assert_eq!(report.discovered, 0, "control residue is not a candidate");
        assert_eq!(report.recovered, 0);
        assert!(find_session(session_id).is_none());
        for path in paths.all() {
            assert!(path.exists(), "the recovery scan removed nothing: {path:?}");
        }
        assert!(lock.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Delete residual/retry parity for the control plane.
    ///
    /// The obstruction is a NON-REGULAR entry at the manifest control identity,
    /// which is host-independent: on a root the substrate qualifies, the durable
    /// unlink refuses `NonRegularCanonicalEntry`; on a root it cannot qualify,
    /// retirement has no durable removal path at all. Both are `Residual`, so
    /// this test asserts the same contract on every host. The durable-removal
    /// half is asserted against a test-qualified store in
    /// `persistence::session_semantics::guarded_admission_tests`.
    #[test]
    fn permanent_delete_preserves_the_index_on_control_plane_residue() {
        let _lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("delete-control-residue");
        let _g = HomeGuard::set(&dir);
        let session_id = "delete-control-residue";

        let mut entry = make_meta(session_id);
        entry.deleted = true;
        save_index(&[entry]).expect("seed index");
        let root = crate::user_data::data_root().expect("data root");
        let paths =
            crate::persistence::session_semantics::session_control_plane_paths(&root, session_id)
                .expect("control paths");
        fs::create_dir_all(&paths.manifest).expect("non-regular control residue");

        let refused = permanently_delete_session(session_id)
            .expect_err("control residue that cannot be retired must refuse the delete");
        assert!(
            refused.contains("index entry was preserved for retry"),
            "the refusal must keep the documented retry contract: {refused}"
        );
        assert!(
            find_session(session_id).is_some(),
            "the index entry survives for a retry"
        );
        assert!(
            paths.manifest.exists(),
            "a refused retirement removes nothing"
        );

        // Obstruction cleared: the retry converges and publishes the index removal.
        fs::remove_dir(&paths.manifest).expect("clear the residue");
        permanently_delete_session(session_id).expect("retry after the obstruction clears");
        assert!(find_session(session_id).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
