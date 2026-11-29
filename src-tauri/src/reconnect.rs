//! Shared reconnect ladder helpers for every streaming WebSocket provider.
//!
//! Previously each transport carried its own copy of the 1/2/5/10s backoff
//! schedule: the ASR clients shared this module, while the Gemini Live S2S
//! client and the Deepgram Aura TTS client hand-rolled byte-identical
//! `backoff_for_attempt` functions of their own (review n2). Consolidating them
//! here — and offering jitter as an option rather than a second copy — removes
//! the risk of the schedules silently diverging between transports.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default reconnect backoff schedule (seconds), then give up.
///
/// COLD-RESTART TAIL (review m1) — the ladder keeps its original fast head
/// (1s, 2s, 5s, 10s) so a common transient blip recovers exactly as before, then
/// adds a slower **cold-restart tail** (20s, 30s, then 60s rungs) so a long-lived
/// capture can ride out a multi-minute partition (captive portal, roaming
/// handoff, VPN reconnect) instead of giving up permanently after only ~18s and
/// killing transcription for the whole recording. Total budget is ~5 minutes
/// across 10 attempts, after which the session still surfaces a fatal error
/// rather than looping forever against a genuinely dead provider.
///
/// Providers define when a reconnect has recovered. AssemblyAI waits for
/// `Begin`, Soniox waits for a successful response, and OpenAI Realtime ASR
/// waits for `session.updated`. Deepgram v1 is ready at upgrade and Flux v2
/// waits for its `Connected` frame.
/// All four reset their budget only after a sustained healthy session.
/// AWS Transcribe waits for a sustained healthy stream. Gemini and Aura
/// reset when the transport reopens.
pub(crate) const DEFAULT_BACKOFF_SECONDS: [u64; 10] = [1, 2, 5, 10, 20, 30, 60, 60, 60, 60];

pub(crate) const HEALTHY_SESSION_RESET_AFTER: Duration = Duration::from_secs(30);

pub(crate) fn should_reset_reconnect_budget(
    ready_at: Option<tokio::time::Instant>,
    now: impl FnOnce() -> tokio::time::Instant,
) -> bool {
    ready_at.is_some_and(|ready_at| {
        now().saturating_duration_since(ready_at) >= HEALTHY_SESSION_RESET_AFTER
    })
}

/// One step of a reconnect ladder, computed from the number of reconnect
/// attempts already made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconnectStep {
    /// Try a reconnect as 1-based `attempt` after sleeping `backoff_secs`.
    Retry { attempt: u32, backoff_secs: u64 },
    /// The backoff schedule is exhausted after `attempted` failed attempts.
    GiveUp { attempted: u32 },
}

/// Return the default backoff duration for a 1-based reconnect attempt.
pub(crate) fn backoff_for_attempt(attempt: u32) -> Option<u64> {
    let index = attempt.checked_sub(1)? as usize;
    DEFAULT_BACKOFF_SECONDS.get(index).copied()
}

/// Total backoff *sleep* the ladder can spend disconnected, summed across every
/// rung (seconds). This is only the sleeps — see
/// [`total_disconnected_budget_secs`] for the full worst-case wall-clock a
/// capture can spend buffering (review m1/m2).
pub(crate) const fn total_backoff_budget_secs() -> u64 {
    let mut total: u64 = 0;
    let mut i = 0;
    while i < DEFAULT_BACKOFF_SECONDS.len() {
        total += DEFAULT_BACKOFF_SECONDS[i];
        i += 1;
    }
    total
}

/// Worst-case wall-clock the ladder can spend disconnected (seconds): every
/// backoff sleep PLUS a fully stalled connect handshake per rung.
///
/// Each reconnect attempt calls `connect_async_bounded`, which can burn up to
/// [`crate::ws_request::WS_CONNECT_TIMEOUT`] (15s) before the rung fails — in a
/// stalled-handshake partition (TCP accepts, TLS/upgrade never completes) every
/// rung pays that in full, adding rungs x 15s on top of the backoff sleeps.
/// An audio-backlog cap budgeted from the sleeps alone would overflow and
/// fail-fast BEFORE the ladder gives up, resurrecting the Codex P2
/// contradiction — so the cap derives from THIS total, never the sleep sum.
pub(crate) const fn total_disconnected_budget_secs() -> u64 {
    total_backoff_budget_secs()
        + (DEFAULT_BACKOFF_SECONDS.len() as u64) * crate::ws_request::WS_CONNECT_TIMEOUT.as_secs()
}

/// Audio-backlog cap (in chunks) that covers the *entire* reconnect ladder —
/// backoff sleeps plus a worst-case stalled connect handshake per rung — at a
/// given per-chunk cadence, plus headroom for send-scheduling slack.
///
/// The ASR clients use this as their reconnect-scoped `send_audio` cap. Their
/// steady-state cap (`AUDIO_BUFFER_MAX_CHUNKS = 200`) is only ~6.4s of audio at
/// the 32ms processed-audio cadence, so without this a long capture would
/// fail-fast ~6s into an outage — long before the ladder's multi-minute
/// cold-restart tail (review m1), making that extended budget unreachable dead
/// code (Codex P2). Deriving the cap from the ladder + connect-timeout budget
/// here is what keeps the policies from silently diverging again — never
/// hand-tune this as a constant. `chunk_duration_ms` is passed in (rather than
/// importing the audio module) so this stays self-contained and unit-testable.
pub(crate) const fn reconnect_backlog_cap_chunks(chunk_duration_ms: u64) -> usize {
    reconnect_backlog_cap_chunks_with_setup(chunk_duration_ms, Duration::ZERO)
}

/// Includes extra time per attempt while a provider's setup holds queued audio
/// after the WebSocket handshake.
pub(crate) const fn reconnect_backlog_cap_chunks_with_setup(
    chunk_duration_ms: u64,
    setup_per_attempt: Duration,
) -> usize {
    // Chunks that arrive over the full disconnected budget, rounded up.
    let budget_ms = total_disconnected_budget_secs() as u128 * 1000
        + DEFAULT_BACKOFF_SECONDS.len() as u128 * setup_per_attempt.as_millis();
    let base = budget_ms.div_ceil(chunk_duration_ms as u128);
    // +10% headroom for send-scheduling jitter. Handshake time no longer needs
    // headroom — it is budgeted explicitly in the total above.
    (base + base / 10) as usize
}

/// Which audio-backlog cap `send_audio` should enforce right now, given a latch
/// tracking whether the session is (or was just) reconnecting.
///
/// This is the single shared policy the ASR clients call so the reconnect-scoped
/// widening (Codex P2) can't drift between transports. The latch is set true
/// while the socket is down and stays true through the post-reconnect *drain*
/// window: after a successful reconnect `connected` flips true while the writer
/// is still flushing a large backlog, and snapping back to the steady cap
/// mid-drain would kill a session that is actually recovering. So the latch
/// only clears once the socket is healthy AND the backlog has drained back under
/// the steady cap.
///
/// `send_audio` on every ASR client has exactly one caller (the capture worker),
/// so the read-modify-write on the latch needs no CAS — a plain load/store on a
/// single-writer atomic is sufficient and keeps the hot path lock-free.
///
/// Returns the cap (in chunks) that the current backlog `depth` must stay under.
pub(crate) fn active_audio_backlog_cap(
    reconnecting_latch: &AtomicBool,
    connected: bool,
    depth: usize,
    steady_cap: usize,
    reconnect_cap: usize,
) -> usize {
    let mut latched = reconnecting_latch.load(Ordering::Relaxed);
    if !connected {
        // Socket is down (initial connect not yet confirmed, or mid-ladder):
        // arm the wide cap so a long partition can buffer instead of fail-fast.
        if !latched {
            reconnecting_latch.store(true, Ordering::Relaxed);
            latched = true;
        }
    } else if latched && depth < steady_cap {
        // Reconnected AND the post-reconnect backlog has drained back under the
        // steady cap — safe to return to fail-fast sizing.
        reconnecting_latch.store(false, Ordering::Relaxed);
        latched = false;
    }
    if latched { reconnect_cap } else { steady_cap }
}

/// Advance the reconnect ladder by exactly one attempt.
pub(crate) fn next_reconnect_step(prior_attempts: u32) -> ReconnectStep {
    let attempt = prior_attempts + 1;
    match backoff_for_attempt(attempt) {
        Some(backoff_secs) => ReconnectStep::Retry {
            attempt,
            backoff_secs,
        },
        None => ReconnectStep::GiveUp {
            attempted: prior_attempts,
        },
    }
}

/// Apply plus-or-minus 20% jitter to a backoff value in seconds, returning the
/// jittered duration.
///
/// Uses a low-quality clock-derived pseudo-random multiplier — we only need
/// enough variance to de-synchronize concurrent reconnects across clients (so a
/// shared outage doesn't produce a synchronized reconnect thundering herd), not
/// crypto-quality randomness. Jitter is opt-in: the ASR ladder sleeps the raw
/// `backoff_secs`, while the Aura TTS client wraps it through here.
pub(crate) fn jittered_backoff(base_secs: u64) -> Duration {
    if base_secs == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // Map nanos in [0, 1_000_000_000) to a multiplier in [0.8, 1.2].
    let frac = (nanos as f64) / 1_000_000_000_f64;
    let multiplier = 0.8 + 0.4 * frac;
    let scaled = (base_secs as f64) * multiplier;
    let millis = (scaled * 1000.0).round().max(1.0) as u64;
    Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_session_requires_at_least_thirty_seconds_after_readiness() {
        let ready_at = tokio::time::Instant::now();
        let boundary = Duration::from_secs(30);
        let tick = Duration::from_millis(1);
        for (elapsed, expected) in [
            (boundary - tick, false),
            (boundary, true),
            (boundary + tick, true),
        ] {
            assert_eq!(
                should_reset_reconnect_budget(Some(ready_at), || ready_at + elapsed),
                expected
            );
        }
        assert!(!should_reset_reconnect_budget(None, || ready_at + boundary));
    }

    #[test]
    fn default_backoff_schedule_matches_provider_contract() {
        // Fast head (unchanged) then the cold-restart tail (review m1).
        assert_eq!(backoff_for_attempt(0), None);
        assert_eq!(backoff_for_attempt(1), Some(1));
        assert_eq!(backoff_for_attempt(2), Some(2));
        assert_eq!(backoff_for_attempt(3), Some(5));
        assert_eq!(backoff_for_attempt(4), Some(10));
        assert_eq!(backoff_for_attempt(5), Some(20));
        assert_eq!(backoff_for_attempt(6), Some(30));
        assert_eq!(backoff_for_attempt(7), Some(60));
        assert_eq!(backoff_for_attempt(8), Some(60));
        assert_eq!(backoff_for_attempt(9), Some(60));
        assert_eq!(backoff_for_attempt(10), Some(60));
        assert_eq!(backoff_for_attempt(11), None);
        assert_eq!(backoff_for_attempt(99), None);
    }

    #[test]
    fn total_reconnect_budget_rides_out_multi_minute_partition() {
        // The whole ladder should sum to a few minutes so a long capture can
        // survive a real partition, not just an ~18s blip (review m1).
        let total: u64 = (1..=DEFAULT_BACKOFF_SECONDS.len() as u32)
            .filter_map(backoff_for_attempt)
            .sum();
        assert_eq!(
            total, 308,
            "ladder budget must be ~5 minutes across 10 rungs"
        );
    }

    #[test]
    fn next_step_advances_once_and_reports_attempted_budget() {
        assert_eq!(
            next_reconnect_step(0),
            ReconnectStep::Retry {
                attempt: 1,
                backoff_secs: 1
            }
        );
        assert_eq!(
            next_reconnect_step(1),
            ReconnectStep::Retry {
                attempt: 2,
                backoff_secs: 2
            }
        );
        assert_eq!(
            next_reconnect_step(2),
            ReconnectStep::Retry {
                attempt: 3,
                backoff_secs: 5
            }
        );
        assert_eq!(
            next_reconnect_step(3),
            ReconnectStep::Retry {
                attempt: 4,
                backoff_secs: 10
            }
        );
        // The ladder now continues into the cold-restart tail instead of giving
        // up at attempt 4 (review m1).
        assert_eq!(
            next_reconnect_step(4),
            ReconnectStep::Retry {
                attempt: 5,
                backoff_secs: 20
            }
        );
        assert_eq!(
            next_reconnect_step(DEFAULT_BACKOFF_SECONDS.len() as u32),
            ReconnectStep::GiveUp {
                attempted: DEFAULT_BACKOFF_SECONDS.len() as u32
            }
        );
    }

    #[test]
    fn jittered_backoff_stays_within_twenty_percent_band() {
        // Sample repeatedly; every draw must land in [0.8x, 1.2x] of the base.
        for _ in 0..1000 {
            let d = jittered_backoff(10);
            assert!(
                d >= Duration::from_millis(8000) && d <= Duration::from_millis(12000),
                "jittered backoff {d:?} out of the ±20% band for a 10s base"
            );
        }
    }

    #[test]
    fn jittered_backoff_zero_is_zero() {
        assert_eq!(jittered_backoff(0), Duration::ZERO);
    }

    #[test]
    fn total_backoff_budget_matches_summed_ladder() {
        // The const-fn budget helpers must agree with the iterator sum, so the
        // reconnect-scoped audio cap is derived from the real ladder.
        let iter_sum: u64 = (1..=DEFAULT_BACKOFF_SECONDS.len() as u32)
            .filter_map(backoff_for_attempt)
            .sum();
        assert_eq!(total_backoff_budget_secs(), iter_sum);
        assert_eq!(total_backoff_budget_secs(), 308);
        // The disconnected budget adds a worst-case stalled connect handshake
        // (WS_CONNECT_TIMEOUT) per rung on top of the sleeps.
        let connect_secs = crate::ws_request::WS_CONNECT_TIMEOUT.as_secs();
        assert_eq!(
            total_disconnected_budget_secs(),
            iter_sum + DEFAULT_BACKOFF_SECONDS.len() as u64 * connect_secs
        );
        assert_eq!(total_disconnected_budget_secs(), 458);
    }

    #[test]
    fn reconnect_backlog_cap_covers_the_whole_ladder() {
        // The reconnect-scoped cap must hold at least a full ladder's worth of
        // audio at the 32ms processed-audio cadence — backoff sleeps PLUS a
        // fully stalled 15s connect handshake per rung — or the cap overflows
        // before the ladder gives up and the cold-restart tail (review m1) is
        // unreachable for the ASR clients (Codex P2, both rounds).
        const CHUNK_MS: u64 = 32;
        let cap = reconnect_backlog_cap_chunks(CHUNK_MS);
        let chunks_over_full_budget = (total_disconnected_budget_secs() * 1000).div_ceil(CHUNK_MS);
        assert!(
            cap as u64 >= chunks_over_full_budget,
            "reconnect cap {cap} must cover the {chunks_over_full_budget}-chunk disconnected budget (sleeps + per-rung connect timeouts)"
        );
        // ...and it must be strictly larger than the steady-state fail-fast cap,
        // otherwise the reconnect scoping buys nothing.
        assert!(
            cap > 200,
            "reconnect cap {cap} must exceed the 200-chunk steady cap"
        );
    }

    #[test]
    fn active_cap_widens_while_down_and_survives_the_drain_window() {
        const STEADY: usize = 200;
        const WIDE: usize = 9000;
        let latch = AtomicBool::new(false);

        // Healthy steady state: fail-fast cap, latch stays disarmed.
        assert_eq!(
            active_audio_backlog_cap(&latch, true, 10, STEADY, WIDE),
            STEADY
        );
        assert!(!latch.load(Ordering::Relaxed));

        // Socket drops: arm the wide cap so a long partition can buffer.
        assert_eq!(
            active_audio_backlog_cap(&latch, false, 250, STEADY, WIDE),
            WIDE
        );
        assert!(latch.load(Ordering::Relaxed));

        // Reconnected but backlog still above the steady cap (drain window):
        // MUST keep the wide cap, or a just-recovered session gets killed.
        assert_eq!(
            active_audio_backlog_cap(&latch, true, 5000, STEADY, WIDE),
            WIDE
        );
        assert!(latch.load(Ordering::Relaxed));

        // Backlog drains back under the steady cap: return to fail-fast sizing.
        assert_eq!(
            active_audio_backlog_cap(&latch, true, 199, STEADY, WIDE),
            STEADY
        );
        assert!(!latch.load(Ordering::Relaxed));
    }
}
