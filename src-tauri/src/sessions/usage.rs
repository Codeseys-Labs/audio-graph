//! Per-session token-usage persistence.
//!
//! Before loop 19, token usage + turn counts for each Gemini Live session
//! lived only in the frontend's `localStorage` (`TokenUsagePanel.tsx` keys
//! `tokens.session.v1` / `tokens.lifetime.v1`). That meant a crash, a
//! reinstall, or clearing browser storage lost the history.
//!
//! This module mirrors the frontend accumulator on disk at
//! `~/.audiograph/usage/<session_id>.json` so token totals survive app
//! restarts. The file is small (< 1 KB), bounded by the struct fields, and
//! written atomically via tmp-file + rename.
//!
//! The authoritative write sites are the Gemini `TurnComplete` handler, which
//! calls [`append_turn`] once per model turn, and chat/LLM completions, which
//! call [`append_llm_chat_usage`] when a provider reported a real total. The
//! session index (`sessions.json`) stays the pointer; this file holds the
//! numbers.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Serializes per-session usage file read-modify-write so two concurrent
/// `append_turn` calls (e.g. a TurnComplete landing during `new_session_cmd`)
/// can't lose an increment. One mutex for all sessions is fine: writes are
/// tiny and rare (≤ a few Hz).
static USAGE_LOCK: Mutex<()> = Mutex::new(());

/// Cumulative token totals and turn count for a single session.
///
/// Field names match the frontend's `Totals` shape in
/// `TokenUsagePanel.tsx` so a later loop can wire the backend copy straight
/// into the UI without a translation layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub session_id: String,
    pub prompt: u64,
    pub response: u64,
    pub cached: u64,
    pub thoughts: u64,
    pub tool_use: u64,
    pub total: u64,
    pub turns: u64,
    /// Total tokens reported by chat/LLM completions. Kept separate from the
    /// Gemini breakdown because most chat providers only report a request-wide
    /// total and no reliable prompt/completion split.
    #[serde(default)]
    pub llm_total: u64,
    /// Count of chat/LLM completions that reported a real non-zero total.
    #[serde(default)]
    pub llm_turns: u64,
    /// Unix millis of the last update. `0` means never updated.
    pub updated_at: u64,
}

/// Counter delta for a single Gemini turn. All fields default to 0 so callers
/// only need to fill in what the server sent.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnDelta {
    pub prompt: u64,
    pub response: u64,
    pub cached: u64,
    pub thoughts: u64,
    pub tool_use: u64,
    pub total: u64,
}

/// Root directory for usage files (`~/.audiograph/usage/`). Creates parents.
pub fn usage_dir() -> Result<PathBuf, String> {
    // Fixed label: the underlying error names the data-root path.
    crate::user_data::usage_dir().map_err(|_| "usage directory unavailable".to_string())
}

/// Path to a specific session's usage file.
pub fn usage_path(session_id: &str) -> Result<PathBuf, String> {
    Ok(usage_dir()?.join(format!("{}.json", session_id)))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Load the usage record for `session_id`. Missing file → zeroed record.
/// Malformed file → zeroed record (logged at `warn`); we never propagate a
/// parse error up the stack because a corrupt usage file must not block a
/// live capture.
pub fn load_usage(session_id: &str) -> SessionUsage {
    let path = match usage_path(session_id) {
        Ok(p) => p,
        Err(_) => return zeroed(session_id),
    };
    if !path.exists() {
        return zeroed(session_id);
    }
    match fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str::<SessionUsage>(&contents).unwrap_or_else(|_| {
            // Issue #145: fixed label — the path embeds the session id and the
            // home directory, and the serde error quotes file content.
            log::warn!("usage: malformed session usage record, resetting to zero");
            zeroed(session_id)
        }),
        Err(_) => {
            log::warn!("usage: session usage record read failed");
            zeroed(session_id)
        }
    }
}

fn zeroed(session_id: &str) -> SessionUsage {
    SessionUsage {
        session_id: session_id.to_string(),
        ..SessionUsage::default()
    }
}

/// Overwrite the usage file for a session with `usage`. Atomic: writes to a
/// sibling `.tmp` file and renames. Sets owner-only permissions on both.
pub fn save_usage(usage: &SessionUsage) -> Result<(), String> {
    let path = usage_path(&usage.session_id)?;
    let json = serde_json::to_string_pretty(usage)
        .map_err(|_| "usage record serialize failed".to_string())?;
    let tmp = path.with_extension("json.tmp");
    write_tmp_synced(&tmp, json.as_bytes())?;
    crate::fs_util::set_owner_only(&tmp);
    fs::rename(&tmp, &path).map_err(|_| "usage record rename failed".to_string())?;
    crate::fs_util::set_owner_only(&path);
    Ok(())
}

/// Reset one session's usage file to a durable zeroed record.
pub fn reset_usage(session_id: &str) -> Result<SessionUsage, String> {
    let _guard = USAGE_LOCK
        .lock()
        .map_err(|e| format!("usage lock poisoned: {}", e))?;
    let usage = zeroed(session_id);
    save_usage(&usage)?;
    Ok(usage)
}

/// Remove every backend usage record that contributes to lifetime totals.
///
/// Deletes both `.json` records and `.json.tmp` leftovers. The usage directory
/// itself is preserved/recreated so later appends can write normally.
pub fn clear_all_usage() -> Result<(), String> {
    let _guard = USAGE_LOCK
        .lock()
        .map_err(|e| format!("usage lock poisoned: {}", e))?;
    let dir = usage_dir()?;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => {
            log::warn!("usage clear: usage directory read failed");
            return Ok(());
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !(name.ends_with(".json") || name.ends_with(".json.tmp")) {
            continue;
        }
        fs::remove_file(&path).map_err(|_| "usage record removal failed".to_string())?;
    }
    Ok(())
}

/// Write `bytes` to `tmp` and `fsync` the file before returning.
///
/// `fs::write` + `fs::rename` is not crash-safe on its own: the rename can hit
/// the directory before the file's data blocks reach stable storage, so a
/// crash in that window can leave a zero-length file replacing a good one.
/// [`std::fs::File::sync_all`] forces data + metadata to disk before the rename
/// publishes the temp file.
fn write_tmp_synced(tmp: &PathBuf, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut file = fs::File::create(tmp).map_err(|_| "usage record create failed".to_string())?;
    file.write_all(bytes)
        .map_err(|_| "usage record write failed".to_string())?;
    file.sync_all()
        .map_err(|_| "usage record sync failed".to_string())?;
    Ok(())
}

/// Cumulative totals across *every* `~/.audiograph/usage/*.json` file.
///
/// Unlike [`SessionUsage`] this carries no `session_id` — it is an aggregate.
/// `sessions` reports the count of individual session files that contributed
/// to the sum, which the UI surfaces next to lifetime totals so users can
/// tell at a glance how many sessions they're looking at.
///
/// Malformed / unreadable files are skipped (logged at `warn`). A single
/// corrupt file must not zero out the user's lifetime counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifetimeUsage {
    pub prompt: u64,
    pub response: u64,
    pub cached: u64,
    pub thoughts: u64,
    pub tool_use: u64,
    pub total: u64,
    pub turns: u64,
    #[serde(default)]
    pub llm_total: u64,
    #[serde(default)]
    pub llm_turns: u64,
    pub sessions: u64,
}

/// Sum every session's on-disk totals. Directory missing → zeroed record
/// (e.g. brand new install). Uses saturating-add for the same reason
/// [`append_turn`] does: a runaway counter must not wrap to zero.
pub fn load_lifetime_usage() -> LifetimeUsage {
    let dir = match usage_dir() {
        Ok(d) => d,
        Err(_) => {
            log::warn!("lifetime usage: usage directory unavailable, returning zero");
            return LifetimeUsage::default();
        }
    };
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => {
            log::warn!("lifetime usage: usage directory read failed, returning zero");
            return LifetimeUsage::default();
        }
    };
    let mut acc = LifetimeUsage::default();
    for entry in entries.flatten() {
        let path = entry.path();
        // Only .json files; skip .json.tmp leftovers from interrupted writes.
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let contents = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => {
                log::warn!("lifetime usage: session usage record read failed");
                continue;
            }
        };
        let u: SessionUsage = match serde_json::from_str(&contents) {
            Ok(u) => u,
            Err(_) => {
                log::warn!("lifetime usage: session usage record parse failed");
                continue;
            }
        };
        acc.prompt = acc.prompt.saturating_add(u.prompt);
        acc.response = acc.response.saturating_add(u.response);
        acc.cached = acc.cached.saturating_add(u.cached);
        acc.thoughts = acc.thoughts.saturating_add(u.thoughts);
        acc.tool_use = acc.tool_use.saturating_add(u.tool_use);
        acc.total = acc.total.saturating_add(u.total);
        acc.turns = acc.turns.saturating_add(u.turns);
        acc.llm_total = acc.llm_total.saturating_add(u.llm_total);
        acc.llm_turns = acc.llm_turns.saturating_add(u.llm_turns);
        acc.sessions = acc.sessions.saturating_add(1);
    }
    acc
}

/// Write the frontend's pre-backend `localStorage` lifetime totals into a
/// one-off `migration-<ms>.json` file in the usage dir so they feed into
/// [`load_lifetime_usage`] alongside real session files.
///
/// Before loop 21, the frontend's "Lifetime" totals lived only in
/// `localStorage` under key `tokens.lifetime.v1`. The backend aggregate
/// introduced in loop 20 sums on-disk usage files only, so any usage that
/// accrued before persistence shipped would disappear from the UI the
/// first time `get_lifetime_usage` became the authoritative source.
///
/// This function writes the caller-supplied pre-backend totals into a
/// single synthetic file whose name starts with `migration-`. Its shape
/// is identical to a regular session file (serialized `SessionUsage`),
/// so the existing aggregator counts it without special-casing — only
/// the file naming distinguishes migration records from real sessions.
///
/// Idempotent: if any `migration-*.json` file already exists in the dir,
/// this call is a no-op. The frontend clears `localStorage` after the
/// first successful migration, but a re-seed from stale browser state
/// (e.g. the user restored an old `localStorage` from a backup) must
/// never double-count.
pub fn seed_lifetime_migration(payload: &LifetimeUsage) -> Result<(), String> {
    let _guard = USAGE_LOCK
        .lock()
        .map_err(|e| format!("usage lock poisoned: {}", e))?;
    let dir = usage_dir()?;

    // Idempotency check: any existing migration-*.json means we've already
    // absorbed localStorage into disk. Do nothing so a stale browser state
    // can't double-count. We do this under the lock so two concurrent
    // mounts (first-run race) serialize — whichever wins writes the file;
    // the loser sees it and no-ops.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("migration-") && name.ends_with(".json") {
                // Fixed label: the record file name is not a diagnostic.
                log::info!("lifetime migration: existing record found, skipping seed");
                return Ok(());
            }
        }
    }

    // Synthesize a SessionUsage record carrying the migrated counters so
    // load_lifetime_usage sums it with no special-casing. session_id uses
    // the same prefix as the filename for traceability in logs and any
    // future UI that lists contributing sessions.
    let ts = now_millis();
    let sid = format!("migration-{}", ts);
    let record = SessionUsage {
        session_id: sid.clone(),
        prompt: payload.prompt,
        response: payload.response,
        cached: payload.cached,
        thoughts: payload.thoughts,
        tool_use: payload.tool_use,
        total: payload.total,
        turns: payload.turns,
        llm_total: payload.llm_total,
        llm_turns: payload.llm_turns,
        updated_at: ts,
    };

    let path = dir.join(format!("{}.json", sid));
    let json = serde_json::to_string_pretty(&record)
        .map_err(|_| "usage record serialize failed".to_string())?;
    let tmp = path.with_extension("json.tmp");
    write_tmp_synced(&tmp, json.as_bytes())?;
    crate::fs_util::set_owner_only(&tmp);
    fs::rename(&tmp, &path).map_err(|_| "usage migration record rename failed".to_string())?;
    crate::fs_util::set_owner_only(&path);
    // Fixed label: the record path embeds the data directory and the exact
    // migrated totals are user usage data, not diagnostics.
    log::info!("lifetime migration: wrote migration record");
    Ok(())
}

/// Add one turn's counters to the session's on-disk totals. Uses
/// saturating-add so a runaway provider counter can never wrap into zero.
pub fn append_turn(session_id: &str, delta: TurnDelta) -> Result<SessionUsage, String> {
    let _guard = USAGE_LOCK
        .lock()
        .map_err(|e| format!("usage lock poisoned: {}", e))?;
    let mut u = load_usage(session_id);
    u.session_id = session_id.to_string();
    u.prompt = u.prompt.saturating_add(delta.prompt);
    u.response = u.response.saturating_add(delta.response);
    u.cached = u.cached.saturating_add(delta.cached);
    u.thoughts = u.thoughts.saturating_add(delta.thoughts);
    u.tool_use = u.tool_use.saturating_add(delta.tool_use);
    u.total = u.total.saturating_add(delta.total);
    u.turns = u.turns.saturating_add(1);
    u.updated_at = now_millis();
    save_usage(&u)?;
    Ok(u)
}

/// Add one chat/LLM completion's provider-reported total token count.
///
/// Providers sometimes omit usage. Callers should pass only real non-zero
/// counts; if a zero slips through we no-op so unknown usage does not become a
/// fake turn in the UI or lifetime aggregate.
pub fn append_llm_chat_usage(session_id: &str, total_tokens: u64) -> Result<SessionUsage, String> {
    let _guard = USAGE_LOCK
        .lock()
        .map_err(|e| format!("usage lock poisoned: {}", e))?;
    let mut u = load_usage(session_id);
    u.session_id = session_id.to_string();
    if total_tokens == 0 {
        return Ok(u);
    }
    u.llm_total = u.llm_total.saturating_add(total_tokens);
    u.llm_turns = u.llm_turns.saturating_add(1);
    u.updated_at = now_millis();
    save_usage(&u)?;
    Ok(u)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// Integration-style round-trip tests use `AUDIOGRAPH_DATA_DIR` plus HOME /
// USERPROFILE overrides so we hit a tempdir instead of the real user profile.
// The usage file helpers resolve the base dir lazily on each call, so setting
// env just before the test works.
//
// NB: the tests are serialized via `USAGE_TEST_LOCK` so one test's data-root
// override doesn't race another's. `cargo test` runs threaded by default.

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // Shared with `crate::sessions::tests` so parallel tests across both
    // modules can't clobber each other's HOME env var.
    use crate::sessions::TEST_HOME_LOCK as USAGE_TEST_LOCK;

    fn unique_tempdir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        // Include the thread id alongside pid+nanos+counter so a dir from a
        // prior (possibly crashed, un-cleaned) `cargo test` run can never
        // collide with this run's dir and leave a stray `migration-*.json`
        // that breaks the "exactly one" count assertion (seed audio-graph-dce1).
        let tid = format!("{:?}", std::thread::current().id());
        let tid = tid.trim_start_matches("ThreadId(").trim_end_matches(')');
        let dir = crate::storage_roots::test_root::process_root()
            .join(format!("audio-graph-usage-{label}-{pid}-{tid}-{nanos}-{n}"));
        // Defensive: if a dir with this exact name somehow survives (it should
        // not, given the entropy above), start from a guaranteed-empty state so
        // file-count assertions see only what THIS test writes.
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    /// Set the app data root and HOME / USERPROFILE for the duration of a
    /// test. Returns a guard that restores the original values on drop.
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
        #[allow(unsafe_code)] // env mutation, safe while USAGE_TEST_LOCK is held
        fn set(dir: &std::path::Path) -> Self {
            let prev_home = std::env::var("HOME").ok();
            let prev_userprofile = std::env::var("USERPROFILE").ok();
            crate::storage_roots::test_root::assert_owned(dir);
            let prev_data_dir = std::env::var_os(crate::user_data::DATA_DIR_ENV);
            // SAFETY: serialized by USAGE_TEST_LOCK; no other thread reads env.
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
            // SAFETY: serialized by USAGE_TEST_LOCK.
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
    fn missing_file_loads_as_zero_usage() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("missing");
        let _g = HomeGuard::set(&dir);

        let u = load_usage("never-seen");
        assert_eq!(u.session_id, "never-seen");
        assert_eq!(u.turns, 0);
        assert_eq!(u.total, 0);
        assert_eq!(u.updated_at, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Issue #145: directory failures must surface a fixed label, never the
    /// data-root path (home directory, user name) or the exact migrated
    /// totals. The data root is planted UNDER A REGULAR FILE so directory
    /// creation fails with a path-bearing OS error that must not survive.
    #[test]
    fn directory_failures_expose_only_fixed_labels() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("fixed-labels");
        let blocker = dir.join("canary-private-blocker");
        fs::write(&blocker, b"x").expect("write blocker file");
        let _g = HomeGuard::set(&blocker.join("canary-private-root"));
        let capture = crate::test_log_capture::ThreadLogCapture::start();

        let failures = [
            usage_dir().map(|_| ()),
            save_usage(&SessionUsage {
                session_id: "fixed-label-session".into(),
                ..SessionUsage::default()
            }),
            clear_all_usage(),
            seed_lifetime_migration(&LifetimeUsage {
                total: 987_654_321,
                turns: 4_242,
                ..LifetimeUsage::default()
            }),
            append_turn("fixed-label-session", TurnDelta::default()).map(|_| ()),
        ];
        for failure in failures {
            let message = failure.expect_err("an unusable data root must fail");
            assert_eq!(message, "usage directory unavailable");
        }
        assert_eq!(load_lifetime_usage(), LifetimeUsage::default());

        let logs = crate::test_log_capture::render(&capture.finish());
        assert!(
            logs.contains("lifetime usage: usage directory unavailable"),
            "{logs}"
        );
        for leaked in ["canary-private", "987654321", "4242"] {
            assert!(!logs.contains(leaked), "`{leaked}` logged: {logs}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_turn_round_trips_through_disk() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("roundtrip");
        let _g = HomeGuard::set(&dir);

        let sid = "test-session-abc";
        let delta = TurnDelta {
            prompt: 100,
            response: 50,
            cached: 10,
            thoughts: 5,
            tool_use: 2,
            total: 167,
        };

        let after_first = append_turn(sid, delta).expect("first append");
        assert_eq!(after_first.turns, 1);
        assert_eq!(after_first.prompt, 100);
        assert_eq!(after_first.total, 167);
        assert!(after_first.updated_at > 0);

        // Round-trip: load freshly from disk, values must match the
        // in-memory record returned by append_turn.
        let from_disk = load_usage(sid);
        assert_eq!(from_disk, after_first);

        // Second append accumulates — this is the core invariant the
        // frontend's localStorage version has.
        let after_second = append_turn(sid, delta).expect("second append");
        assert_eq!(after_second.turns, 2);
        assert_eq!(after_second.prompt, 200);
        assert_eq!(after_second.total, 334);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_file_recovers_to_zero() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("malformed");
        let _g = HomeGuard::set(&dir);

        let sid = "broken-session";
        let path = usage_path(sid).expect("usage path");
        fs::write(&path, b"this is not json").unwrap();

        // A malformed file must not panic and must not block future writes.
        // Callers get a zeroed record back.
        let u = load_usage(sid);
        assert_eq!(u.turns, 0);
        assert_eq!(u.total, 0);

        // A subsequent append_turn overwrites the garbage file cleanly.
        let delta = TurnDelta {
            total: 42,
            ..TurnDelta::default()
        };
        let after = append_turn(sid, delta).expect("append after malformed");
        assert_eq!(after.turns, 1);
        assert_eq!(after.total, 42);

        let reloaded = load_usage(sid);
        assert_eq!(reloaded, after);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lifetime_usage_sums_across_session_files() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("lifetime");
        let _g = HomeGuard::set(&dir);

        // Empty directory (usage_dir creates it lazily) → zero.
        let zero = load_lifetime_usage();
        assert_eq!(zero, LifetimeUsage::default());

        // Write three session files with known totals, plus a stray .tmp
        // (should be skipped) and a malformed file (should be skipped
        // without zeroing the aggregate).
        for (sid, total, turns) in [("s-a", 100u64, 1u64), ("s-b", 250, 3), ("s-c", 50, 2)] {
            let u = SessionUsage {
                session_id: sid.to_string(),
                prompt: total / 2,
                response: total / 2,
                total,
                turns,
                ..SessionUsage::default()
            };
            save_usage(&u).unwrap();
        }
        // .tmp leftover — must be ignored.
        let tmp_path = usage_dir().unwrap().join("halfwritten.json.tmp");
        fs::write(&tmp_path, b"{}").unwrap();
        // Malformed .json — must be skipped without blowing up the sum.
        let bad_path = usage_dir().unwrap().join("broken.json");
        fs::write(&bad_path, b"not json").unwrap();

        let life = load_lifetime_usage();
        assert_eq!(life.total, 400);
        assert_eq!(life.turns, 6);
        assert_eq!(life.prompt, 200);
        assert_eq!(life.response, 200);
        // 3 good files contributed; broken.json was skipped.
        assert_eq!(life.sessions, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_lifetime_migration_writes_file() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("seed-write");
        let _g = HomeGuard::set(&dir);

        let payload = LifetimeUsage {
            prompt: 1234,
            response: 567,
            cached: 0,
            thoughts: 10,
            tool_use: 0,
            total: 1811,
            turns: 7,
            llm_total: 0,
            llm_turns: 0,
            sessions: 0, // UI-only count; doesn't round-trip via session files.
        };
        seed_lifetime_migration(&payload).expect("seed");

        // Exactly one migration-*.json must exist, and it must parse as a
        // SessionUsage whose counters match the payload.
        let entries: Vec<_> = fs::read_dir(usage_dir().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let s = n.to_string_lossy();
                s.starts_with("migration-") && s.ends_with(".json")
            })
            .collect();
        assert_eq!(entries.len(), 1, "exactly one migration file expected");

        let contents = fs::read_to_string(entries[0].path()).unwrap();
        let record: SessionUsage = serde_json::from_str(&contents).unwrap();
        assert_eq!(record.total, 1811);
        assert_eq!(record.turns, 7);
        assert_eq!(record.prompt, 1234);
        assert_eq!(record.thoughts, 10);
        assert!(record.session_id.starts_with("migration-"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_llm_chat_usage_round_trips_and_aggregates() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("llm-chat");
        let _g = HomeGuard::set(&dir);

        let sid = "chat-session";
        let after_first = append_llm_chat_usage(sid, 321).expect("first append");
        assert_eq!(after_first.llm_total, 321);
        assert_eq!(after_first.llm_turns, 1);
        assert_eq!(after_first.total, 0, "Gemini total stays separate");
        assert_eq!(after_first.turns, 0, "Gemini turn count stays separate");

        let after_second = append_llm_chat_usage(sid, 19).expect("second append");
        assert_eq!(after_second.llm_total, 340);
        assert_eq!(after_second.llm_turns, 2);

        let from_disk = load_usage(sid);
        assert_eq!(from_disk, after_second);

        let life = load_lifetime_usage();
        assert_eq!(life.llm_total, 340);
        assert_eq!(life.llm_turns, 2);
        assert_eq!(life.total, 0);
        assert_eq!(life.turns, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_llm_chat_usage_zero_is_unknown_noop() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("llm-chat-zero");
        let _g = HomeGuard::set(&dir);

        let sid = "zero-chat-session";
        let after = append_llm_chat_usage(sid, 0).expect("zero append");
        assert_eq!(after.llm_total, 0);
        assert_eq!(after.llm_turns, 0);
        assert_eq!(after.updated_at, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_usage_zeroes_session_file() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("reset-usage");
        let _g = HomeGuard::set(&dir);

        let sid = "reset-session";
        append_turn(
            sid,
            TurnDelta {
                prompt: 10,
                response: 5,
                total: 15,
                ..TurnDelta::default()
            },
        )
        .expect("append gemini usage");
        append_llm_chat_usage(sid, 20).expect("append llm usage");

        let reset = reset_usage(sid).expect("reset");
        assert_eq!(reset, zeroed(sid));
        assert_eq!(load_usage(sid), zeroed(sid));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_all_usage_removes_lifetime_contributors() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("clear-all");
        let _g = HomeGuard::set(&dir);

        append_turn(
            "s-a",
            TurnDelta {
                total: 100,
                ..TurnDelta::default()
            },
        )
        .expect("append a");
        append_llm_chat_usage("s-b", 50).expect("append b");
        let tmp_path = usage_dir().unwrap().join("leftover.json.tmp");
        fs::write(&tmp_path, b"{}").unwrap();
        let keep_path = usage_dir().unwrap().join("notes.txt");
        fs::write(&keep_path, b"keep").unwrap();

        assert_eq!(load_lifetime_usage().total, 100);
        assert_eq!(load_lifetime_usage().llm_total, 50);

        clear_all_usage().expect("clear all");

        assert_eq!(load_lifetime_usage(), LifetimeUsage::default());
        assert!(keep_path.exists(), "non-usage files must be preserved");
        assert!(
            !tmp_path.exists(),
            "stale tmp usage files should be removed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_is_idempotent() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("seed-idem");
        let _g = HomeGuard::set(&dir);

        let first = LifetimeUsage {
            total: 100,
            turns: 1,
            prompt: 60,
            response: 40,
            ..LifetimeUsage::default()
        };
        seed_lifetime_migration(&first).expect("first seed");

        // Second call with different numbers: must not write a second file.
        let second = LifetimeUsage {
            total: 9999,
            turns: 99,
            prompt: 5000,
            response: 4999,
            ..LifetimeUsage::default()
        };
        seed_lifetime_migration(&second).expect("second seed (should no-op)");

        let migration_files: Vec<_> = fs::read_dir(usage_dir().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let s = n.to_string_lossy();
                s.starts_with("migration-") && s.ends_with(".json")
            })
            .collect();
        assert_eq!(migration_files.len(), 1, "second seed must be a no-op");

        // And the existing file must still carry the first payload's numbers.
        let contents = fs::read_to_string(migration_files[0].path()).unwrap();
        let record: SessionUsage = serde_json::from_str(&contents).unwrap();
        assert_eq!(record.total, 100);
        assert_eq!(record.turns, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_counted_in_get_lifetime_usage() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("seed-aggregate");
        let _g = HomeGuard::set(&dir);

        // Seed with pre-backend localStorage totals.
        let migrated = LifetimeUsage {
            prompt: 200,
            response: 100,
            total: 300,
            turns: 4,
            ..LifetimeUsage::default()
        };
        seed_lifetime_migration(&migrated).expect("seed");

        // Also write a real session file with its own counters — the
        // aggregator must sum migration + session records without
        // double-counting or special-casing.
        let u = SessionUsage {
            session_id: "real-sess".to_string(),
            prompt: 50,
            response: 25,
            total: 75,
            turns: 2,
            ..SessionUsage::default()
        };
        save_usage(&u).expect("save real session");

        let life = load_lifetime_usage();
        assert_eq!(life.total, 375, "migration + real session must sum");
        assert_eq!(life.turns, 6);
        assert_eq!(life.prompt, 250);
        assert_eq!(life.response, 125);
        // Both files contribute to the `sessions` count.
        assert_eq!(life.sessions, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saturating_add_prevents_overflow() {
        let _lock = USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = unique_tempdir("saturate");
        let _g = HomeGuard::set(&dir);

        // Seed the file near u64::MAX. A subsequent append must clamp to
        // MAX instead of wrapping to zero — which would erase the history
        // we're trying to preserve.
        let sid = "saturating-session";
        let seed = SessionUsage {
            session_id: sid.to_string(),
            total: u64::MAX - 1,
            ..SessionUsage::default()
        };
        save_usage(&seed).unwrap();

        let delta = TurnDelta {
            total: 10,
            ..TurnDelta::default()
        };
        let after = append_turn(sid, delta).unwrap();
        assert_eq!(after.total, u64::MAX);
        assert_eq!(after.turns, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
