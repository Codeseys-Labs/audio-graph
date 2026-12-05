/**
 * Shared transcript render-window size (audio-graph-3b3f).
 *
 * Both panels start at the tail of their own media-time order. When their
 * boundary rows differ, seeking reveals the requested transcript segment.
 */
export const TRANSCRIPT_WINDOW_SIZE = 200;

/**
 * How many transcript segments the LIVE store keeps (`addTranscriptSegment`
 * and the transcript-event fold both retain the latest 500). A live view
 * holding this many may have lost earlier segments; they remain only in the
 * saved session, readable in Sessions after Stop. Mirrors the store's cap; it
 * is not imported from there.
 */
export const LIVE_TRANSCRIPT_STORE_CAP = 500;
