/**
 * Live transcript panel — scrolling list of transcribed segments tagged by
 * speaker and timestamp.
 *
 * Each entry shows `[MM:SS] SpeakerLabel: text` colored by the speaker's
 * assigned palette entry (or a fallback). Auto-follows the tail only when
 * the user was already near the bottom — scrolling up to inspect earlier
 * segments cancels auto-follow until the user re-reaches the end.
 *
 * Window: only a bounded window of segments is mounted (the last
 * `TRANSCRIPT_WINDOW_SIZE`, shared with `SeekTimeline`). When earlier ones are
 * hidden a notice says how many and a "Show earlier" control extends the window
 * upward one step at a time, keeping the reader's place (#611). The widened
 * window is anchored to a segment id, so live arrivals append instead of
 * sliding rows out from under a reader.
 *
 * Exports: TXT (via `transcriptToTxt`) or JSON (via the backend's
 * `export_transcript` command); both funnel through `downloadAsFile`.
 *
 * Store bindings: `useTranscriptView()` (`session/SessionViewProvider`) for
 * the segments, `speakers`, speaker-timeline ledger, transcript events and
 * `asrPartial`; `exportTranscript`, `getSessionId`, plus `isCapturing` /
 * `isTranscribing` / `isGeminiActive` to distinguish the "not started" vs
 * "listening" empty states (the same flags ControlBar / PipelineStatusBar
 * drive).
 *
 * Review (issue #140): under a `SessionViewProvider` with a `reviewSessionId`
 * the same panel renders a historical session from the query-backed Review
 * store — loading / closed localized error / empty states, an export named
 * for (and built from) the reviewed session, and no read of Live fields.
 *
 * Parent: two sites post SHELL-R4 (the legacy `App.tsx` right-panel tab,
 * gated on the now-write-only `rightPanelTab` slice, was deleted) —
 * `App.tsx`'s Capture panel (always mounted there) and `SessionsBrowser`'s
 * Transcript lens. No props.
 */
import {
  Fragment,
  type MouseEvent,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import {
  LIVE_TRANSCRIPT_STORE_CAP,
  TRANSCRIPT_WINDOW_SIZE,
} from "../constants/transcript";
import {
  useSessionInteractions,
  useTranscriptView,
} from "../session/SessionViewProvider";
import { useAudioGraphStore } from "../store";
import type { TranscriptSegment } from "../types";
import {
  downloadAsFile,
  filenameTimestamp,
  transcriptToTxt,
} from "../utils/download";
import { errorToMessage } from "../utils/errorToMessage";
import { formatTime } from "../utils/format";
import { scrollBehavior } from "../utils/motion";
import { speakerTranscriptView } from "../utils/speakerTimeline";
import Icon from "./Icon";
import { useRetryFocus } from "./useRetryFocus";

/** Default fallback colors when speaker has no assigned color. */
const FALLBACK_COLORS = [
  "#60a5fa",
  "#f59e0b",
  "#10b981",
  "#ef4444",
  "#a78bfa",
  "#ec4899",
  "#6b7280",
];

/**
 * The first row whose bottom edge is below the top of the scroll container
 * (the row at the top of the viewport) and where it is on screen, or null.
 * Rows are in document order, so a binary search finds it in O(log n) reads.
 */
function readReference(
  container: HTMLElement | null,
): { id: string; top: number } | null {
  if (!container) return null;
  const rows = container.querySelectorAll<HTMLElement>("[data-segment-id]");
  const viewportTop = container.getBoundingClientRect().top;
  let low = 0;
  let high = rows.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if (rows[mid].getBoundingClientRect().bottom > viewportTop) high = mid;
    else low = mid + 1;
  }
  const row = rows[low];
  const id = row?.getAttribute("data-segment-id");
  return row && id ? { id, top: row.getBoundingClientRect().top } : null;
}

function LiveTranscript() {
  const { t } = useTranslation();
  const {
    reviewSessionId,
    review,
    segments: rawSegments,
    transcriptEvents: sessionTranscriptEvents,
    diarizationSpanRevisions,
    speakers,
    asrPartial,
  } = useTranscriptView();
  const isReview = reviewSessionId !== null;
  const liveId = useAudioGraphStore((s) =>
    isReview ? null : (s.loadedSessionId ?? s.pipelineStatus.session.id),
  );
  const previousMarkers = useAudioGraphStore((s) =>
    liveId !== null && s.observedSpeakerRestarts?.sessionId === liveId
      ? s.observedSpeakerRestarts.rows
      : undefined,
  );
  // Materialize the speaker-timeline ledger (seed 8145): the backend resolves
  // speaker attribution in its own provider-neutral `SpeakerTimeline`, so JOIN
  // the same revision stream onto the rendered transcript here. Segments the
  // timeline does not attribute keep their inline speaker fields (and object
  // identity), so this is a no-op until diarization spans actually arrive.
  // Under Review the ledger is the session's persisted diarization log.
  const { segments, restartRows } = useMemo(() => {
    // Keep the event store in delivery order. Window, seek and export use
    // the same display order as the Rust transcript readers.
    const ordered = [...rawSegments].sort((a, b) => {
      const byTime = a.start_time - b.start_time || a.end_time - b.end_time;
      if (byTime) return byTime;
      // Same order as the Rust readers: start, end, source, then id.
      if (a.source_id !== b.source_id) {
        return a.source_id < b.source_id ? -1 : 1;
      }
      const left = a.transcript_segment_id ?? a.id;
      const right = b.transcript_segment_id ?? b.id;
      return left < right ? -1 : left > right ? 1 : 0;
    });
    return speakerTranscriptView(
      ordered,
      diarizationSpanRevisions,
      previousMarkers,
    );
  }, [previousMarkers, rawSegments, diarizationSpanRevisions]);
  useLayoutEffect(() => {
    if (
      liveId === null ||
      (restartRows.size === (previousMarkers?.size ?? 0) &&
        [...restartRows].every((id) => previousMarkers?.has(id)))
    )
      return;
    useAudioGraphStore.setState({
      observedSpeakerRestarts: restartRows.size
        ? { sessionId: liveId, rows: restartRows }
        : null,
    });
  }, [liveId, previousMarkers, restartRows]);
  const exportTranscript = useAudioGraphStore((s) => s.exportTranscript);
  const getSessionId = useAudioGraphStore((s) => s.getSessionId);
  // Capture + transcription pipeline flags (same source of truth as ControlBar
  // and PipelineStatusBar) used to distinguish the empty-state messaging.
  const isCapturing = useAudioGraphStore((s) => s.isCapturing);
  const isTranscribing = useAudioGraphStore((s) => s.isTranscribing);
  const isGeminiActive = useAudioGraphStore((s) => s.isGeminiActive);
  // The transcript log is fed by either the local ASR pipeline or Gemini Live,
  // so "transcription is running" means capture is up AND at least one of those
  // pipelines is active.
  const isTranscriptionRunning =
    isCapturing && (isTranscribing || isGeminiActive);

  // Cross-component seek request from the After seek-timeline
  // (audio-graph-3b3f): a bumped `nonce` re-fires the scroll even when the same
  // segment is re-selected. A Review pane reads the Review store's own
  // target (written by its own Timeline lens) and holds no Live subscription.
  const { transcriptSeekTarget } = useSessionInteractions();

  const scrollRef = useRef<HTMLDivElement>(null);
  // Keyboard focus after a Review retry control goes away (`useRetryFocus`).
  const rootRef = useRef<HTMLDivElement>(null);
  const markRetry = useRetryFocus(rootRef, scrollRef);
  const retryReview = useCallback(
    (event: MouseEvent<HTMLElement>) => {
      markRetry(event);
      review?.retry();
    },
    [markRetry, review],
  );

  const wasNearBottomRef = useRef(true);

  const [isExporting, setIsExporting] = useState(false);
  const [exportError, setExportError] = useState<string | null>(null);
  // The segment id currently flashed by a seek, cleared after the highlight
  // window so the emphasis is transient (not a persistent selection).
  const [seekedSegmentId, setSeekedSegmentId] = useState<string | null>(null);
  // SR counterpart to the visual scroll+flash: a polite status announcement
  // ("Jumped to Alice at 0:42") so screen-reader users know the jump happened.
  const [seekAnnouncement, setSeekAnnouncement] = useState("");
  // Where the mounted window starts, as a segment id. `null` = the sliding
  // tail of `TRANSCRIPT_WINDOW_SIZE`. Set by "show earlier" (and, while the
  // reader is scrolled away from the bottom, pinned so the window stops
  // sliding). Local on purpose: the store keeps every segment.
  const [windowStartId, setWindowStartId] = useState<string | null>(null);
  // True once the reader explicitly revealed earlier segments; keeps their
  // wider window when they scroll back to the bottom.
  const userExpandedRef = useRef(false);
  const firstVisibleIdRef = useRef<string | null>(null);
  // Keyboard focus parked on the log when the control it was on goes away.
  const focusLogRef = useRef(false);
  // The row the reader is looking at, as read from the DOM just before a
  // render changes the mounted rows (see `readReference`), and the window
  // that was last committed (to tell a live append/eviction from a reset).
  const referenceRef = useRef<{ id: string; top: number } | null>(null);
  const committedRef = useRef<{
    segments: readonly TranscriptSegment[];
    lastArrivalId: string | undefined;
    startIndex: number;
  } | null>(null);
  // Polite SR confirmation of "show earlier" (the control itself may unmount).
  const [earlierAnnouncement, setEarlierAnnouncement] = useState("");
  // Whether that status currently says everything earlier is shown, which a
  // live session can later make untrue (see the effect after `showEarlier`).
  const allShownAnnouncedRef = useRef(false);
  // The log is a polite live region; prepending up to a whole step of rows
  // would make a screen reader read them all out. Silence it for the reveal
  // and speak the short count via the status region instead.
  const [muteLog, setMuteLog] = useState(false);
  useEffect(() => {
    if (!muteLog) return;
    const timer = window.setTimeout(() => setMuteLog(false), 1000);
    return () => window.clearTimeout(timer);
  }, [muteLog]);
  // A different reviewed session starts from its own tail.
  // biome-ignore lint/correctness/useExhaustiveDependencies: reviewSessionId is the intentional reset trigger
  useEffect(() => {
    userExpandedRef.current = false;
    allShownAnnouncedRef.current = false;
    setWindowStartId(null);
    setEarlierAnnouncement("");
  }, [reviewSessionId]);

  // Build a filename for an export in the form
  // `transcript-<sessionId>-<timestamp>.<ext>`. A reviewed session names its
  // own id (never the live session's); Live falls back to "session" if the
  // backend session id can't be resolved.
  const buildFilename = useCallback(
    async (ext: "json" | "txt") => {
      let sessionId = "session";
      if (reviewSessionId !== null) {
        sessionId = reviewSessionId;
      } else {
        try {
          sessionId = await getSessionId();
        } catch {
          // Non-fatal — keep the fallback.
        }
      }
      return `transcript-${sessionId}-${filenameTimestamp()}.${ext}`;
    },
    [getSessionId, reviewSessionId],
  );

  const handleExportJson = useCallback(async () => {
    setIsExporting(true);
    setExportError(null);
    try {
      // `export_transcript` exports the LIVE session's buffer; a reviewed
      // session is serialized from its own snapshot (speaker attribution
      // joined from its persisted ledger) so no backend command is issued.
      // Same shape as the backend export, a pretty-printed
      // `TranscriptSegment[]`, so consumers of the JSON see one format; the
      // session id is in the filename.
      const json =
        reviewSessionId !== null
          ? JSON.stringify(segments, null, 2)
          : await exportTranscript();
      const filename = await buildFilename("json");
      downloadAsFile(json, filename, "application/json");
    } catch (e) {
      setExportError(errorToMessage(e));
    } finally {
      setIsExporting(false);
    }
  }, [exportTranscript, buildFilename, reviewSessionId, segments]);

  const handleExportTxt = useCallback(async () => {
    setIsExporting(true);
    setExportError(null);
    try {
      const text = transcriptToTxt(segments);
      const filename = await buildFilename("txt");
      downloadAsFile(text, filename, "text/plain");
    } catch (e) {
      setExportError(errorToMessage(e));
    } finally {
      setIsExporting(false);
    }
  }, [segments, buildFilename]);

  // Build a quick speaker-color lookup
  const speakerColorMap = useMemo(() => {
    const map = new Map<string, string>();
    speakers.forEach((s) => {
      map.set(s.id, s.color);
    });
    return map;
  }, [speakers]);

  const transcriptRevisionNumbers = useMemo(() => {
    const revisions = new Map<string, number>();
    for (const event of sessionTranscriptEvents) {
      const keys = [event.span_id, event.transcript_segment_id].filter(
        (id): id is string => Boolean(id),
      );
      for (const key of keys) {
        revisions.set(
          key,
          Math.max(revisions.get(key) ?? 0, event.revision_number),
        );
      }
    }
    return revisions;
  }, [sessionTranscriptEvents]);

  const getSpeakerColor = useCallback(
    (speakerId: string | null): string => {
      if (!speakerId) return FALLBACK_COLORS[0];
      const mapped = speakerColorMap.get(speakerId);
      if (mapped) return mapped;
      // Deterministic fallback based on id hash
      let hash = 0;
      for (let i = 0; i < speakerId.length; i++) {
        hash = (hash * 31 + speakerId.charCodeAt(i)) | 0;
      }
      return FALLBACK_COLORS[Math.abs(hash) % FALLBACK_COLORS.length];
    },
    [speakerColorMap],
  );

  // Auto-scroll: only if user is near the bottom.
  // segments / asrPartial are not referenced in the body but are intentional
  // re-run triggers: each new/updated transcript segment should re-evaluate
  // and follow the bottom. Dropping them would only scroll once on mount.
  // biome-ignore lint/correctness/useExhaustiveDependencies: deps are intentional scroll triggers
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;

    // Check if we were near the bottom before the new segment arrived
    if (wasNearBottomRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [segments, asrPartial]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const nearBottom = distanceFromBottom < 100;
    wasNearBottomRef.current = nearBottom;
    if (!nearBottom) {
      // Reading above the tail: stop the tail window from sliding (which
      // would drop the top row under the reader on engines without scroll
      // anchoring) until they return to the bottom.
      const first = firstVisibleIdRef.current;
      setWindowStartId((current) => current ?? first);
    } else if (!userExpandedRef.current) {
      setWindowStartId(null);
    }
  }, []);

  // Mount a bounded window for performance, not the whole transcript. The
  // default window shows the last `TRANSCRIPT_WINDOW_SIZE` rows in display
  // order. Seeking or "Show earlier" can extend it. The window starts at
  // `windowStartId` when that row is present, else the sliding tail. An anchored start does not
  // slide as live segments arrive, so rows are never dropped from under a
  // reader; a stale id (another session's segments) falls back to the tail.
  // Did this render's `segments` continue the committed ones (an append,
  // possibly evicting the oldest rows) rather than replace them (a new
  // session, or another reviewed session)? Judged by the newest committed
  // row still being present.
  const continuesPrevious = useMemo(() => {
    const newestId = committedRef.current?.lastArrivalId;
    return newestId === undefined || rawSegments.some((s) => s.id === newestId);
  }, [rawSegments]);
  const startIndex = useMemo(() => {
    const tailStart = Math.max(0, segments.length - TRANSCRIPT_WINDOW_SIZE);
    if (windowStartId === null) return tailStart;
    const anchored = segments.findIndex((s) => s.id === windowStartId);
    // The anchor is gone: the store evicted it (it keeps a bounded number of
    // live rows) while the session carries on, so the window now starts at the
    // oldest surviving row; keep it wide rather than collapsing to the tail
    // and dropping the row the reader is on. A replaced transcript falls back
    // to the tail.
    if (anchored === -1) return continuesPrevious ? 0 : tailStart;
    return Math.min(anchored, tailStart);
  }, [segments, windowStartId, continuesPrevious]);

  // Keep the anchor valid after an eviction, and forget everything about the
  // previous session when the transcript is replaced (the Capture panel stays
  // mounted across sessions): a stale anchor would otherwise block pinning, and
  // a stale "show earlier" status would keep describing the old transcript.
  // biome-ignore lint/correctness/useExhaustiveDependencies: only segment changes should trigger the check
  useEffect(() => {
    if (!continuesPrevious) {
      userExpandedRef.current = false;
      allShownAnnouncedRef.current = false;
      setWindowStartId(null);
      setEarlierAnnouncement("");
      return;
    }
    if (
      windowStartId !== null &&
      !segments.some((s) => s.id === windowStartId)
    ) {
      setWindowStartId(segments[0]?.id ?? null);
    }
  }, [segments]);
  // Ref mirror of the joined segments so the seek effect can build its SR
  // announcement without re-firing the scroll on every transcript update.
  const segmentsRef = useRef(segments);
  segmentsRef.current = segments;

  // Seek-to-segment: scroll the requested segment into view, flash it briefly,
  // and announce the jump via the polite status region below — the scroll +
  // flash alone are purely visual, so screen-reader users would otherwise get
  // no signal that the view moved. Cancelling auto-follow
  // (wasNearBottom=false) keeps the tail from yanking the view back to the
  // bottom while the user inspects a moment.
  // A Review pane has no segments until its snapshot has loaded, so it waits
  // for `ready` (once: a later refresh does not re-fire the jump).
  const seekReady = !review || review.status === "ready";
  // Retry this request after React commits the expanded window. Ordinary
  // transcript updates must not repeat the scroll or its announcement.
  const [revealedSeek, setRevealedSeek] =
    useState<typeof transcriptSeekTarget>(null);
  useEffect(() => {
    if (!transcriptSeekTarget || !seekReady) return;
    const { segmentId } = transcriptSeekTarget;
    const container = scrollRef.current;
    const el = container?.querySelector<HTMLElement>(
      `[data-segment-id="${CSS.escape(segmentId)}"]`,
    );
    const seg = segmentsRef.current.find((s) => s.id === segmentId);
    if (!el) {
      if (seg && revealedSeek !== transcriptSeekTarget) {
        wasNearBottomRef.current = false;
        userExpandedRef.current = true;
        setMuteLog(true);
        setWindowStartId(segmentId);
        setRevealedSeek(transcriptSeekTarget);
      }
      return;
    }
    wasNearBottomRef.current = false;
    el.scrollIntoView({ behavior: scrollBehavior(), block: "center" });
    setSeekedSegmentId(segmentId);
    setSeekAnnouncement(
      seg?.speaker_label
        ? t("transcript.seekJumpedTo", {
            speaker: seg.speaker_label,
            time: formatTime(seg.start_time),
          })
        : t("transcript.seekJumpedToTime", {
            time: formatTime(seg?.start_time ?? 0),
          }),
    );
    const timer = window.setTimeout(() => {
      setSeekedSegmentId(null);
      // Clearing lets a repeat jump to the same segment re-announce (a live
      // region only fires on content CHANGE).
      setSeekAnnouncement("");
    }, 1600);
    return () => window.clearTimeout(timer);
  }, [transcriptSeekTarget, revealedSeek, seekReady, t]);

  const visibleSegments = useMemo(
    () => segments.slice(startIndex),
    [segments, startIndex],
  );
  const hiddenCount = startIndex;
  firstVisibleIdRef.current = visibleSegments[0]?.id ?? null;

  // The live store keeps only its latest `LIVE_TRANSCRIPT_STORE_CAP` segments:
  // once a live transcript has that many, everything revealed is all the live
  // view can ever show, and older text lives only in the saved session.
  const liveHistoryTruncated =
    !isReview && segments.length >= LIVE_TRANSCRIPT_STORE_CAP;

  // Keep the reader's place when the mounted rows change: the row at the top
  // of the viewport is measured now, while the DOM still shows the previous
  // window, and put back at the same screen position by the layout effect
  // below. Measuring the row (not summing heights) also covers whatever else
  // moved, e.g. the notice above the log disappearing on the last reveal.
  // Skipped while following the tail, where the auto-follow effect owns the
  // scroll position.
  const committed = committedRef.current;
  if (
    committed !== null &&
    (committed.segments !== segments || committed.startIndex !== startIndex)
  ) {
    referenceRef.current = wasNearBottomRef.current
      ? null
      : readReference(scrollRef.current);
  }

  // Reveal the next step of earlier segments. Scroll position is restored in
  // the layout effect below once the rows are prepended.
  const showEarlier = useCallback(
    (event: MouseEvent<HTMLElement>) => {
      const newStart = Math.max(0, startIndex - TRANSCRIPT_WINDOW_SIZE);
      const first = segments[newStart];
      if (!first) return;
      // The control unmounts once nothing is hidden; park keyboard focus on
      // the log rather than letting it fall to the body.
      focusLogRef.current =
        newStart === 0 && document.activeElement === event.currentTarget;
      userExpandedRef.current = true;
      setMuteLog(true);
      // Cancel auto-follow so arriving live segments cannot pull the reader
      // from the text just revealed.
      wasNearBottomRef.current = false;
      setWindowStartId(first.id);
      allShownAnnouncedRef.current = newStart === 0 && !liveHistoryTruncated;
      setEarlierAnnouncement(
        newStart > 0
          ? t("transcript.earlierShown", {
              count: startIndex - newStart,
              remaining: newStart,
            })
          : liveHistoryTruncated
            ? t("transcript.earlierUnavailableLive", {
                count: LIVE_TRANSCRIPT_STORE_CAP,
              })
            : t("transcript.earlierShownAll"),
      );
    },
    [segments, startIndex, liveHistoryTruncated, t],
  );

  // "All earlier segments are shown" stops being true once the live session
  // grows to the store's cap and starts losing its oldest rows. Replace the
  // status with what the live view can still show.
  useEffect(() => {
    if (!liveHistoryTruncated || !allShownAnnouncedRef.current) return;
    allShownAnnouncedRef.current = false;
    setEarlierAnnouncement(
      t("transcript.earlierUnavailableLive", {
        count: LIVE_TRANSCRIPT_STORE_CAP,
      }),
    );
  }, [liveHistoryTruncated, t]);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    const reference = referenceRef.current;
    referenceRef.current = null;
    committedRef.current = {
      segments,
      startIndex,
      lastArrivalId: rawSegments.at(-1)?.id,
    };
    if (!el) return;
    if (focusLogRef.current) {
      focusLogRef.current = false;
      el.focus({ preventScroll: true });
    }
    if (!reference) return;
    const row = el.querySelector<HTMLElement>(
      `[data-segment-id="${CSS.escape(reference.id)}"]`,
    );
    if (!row) return;
    const delta = row.getBoundingClientRect().top - reference.top;
    if (delta !== 0) el.scrollTop += delta;
  }, [segments, startIndex, rawSegments]);

  return (
    <div
      ref={rootRef}
      className="flex flex-col h-full p-(--space-5)"
      data-review-session-id={reviewSessionId ?? undefined}
    >
      {/* Polite SR announcement for seek jumps and "show earlier" reveals
          (WCAG 4.1.3): the scroll + transient highlight are visual-only, so
          voice the jump here. */}
      <div role="status" aria-live="polite" className="sr-only">
        {seekAnnouncement || earlierAnnouncement}
      </div>
      <div className="flex items-center justify-between mb-[10px] shrink-0">
        <h3 className="panel-title">
          {isReview
            ? t("sessions.review.transcriptTitle")
            : t("transcript.title")}
        </h3>
        <div className="flex items-center gap-(--space-3)">
          {segments.length > 0 && (
            <span className="text-xs font-semibold bg-(--tint-accent-info) text-(--text-on-tint-info) py-px px-(--space-4) rounded-[10px] min-w-[22px] text-center">
              {segments.length}
            </span>
          )}
          <button
            type="button"
            className="ag-btn-micro"
            onClick={handleExportJson}
            disabled={isExporting || segments.length === 0}
            title={t("transcript.exportJsonTitle")}
            aria-label={t("transcript.exportJsonTitle")}
          >
            <Icon name="download" size={14} /> JSON
          </button>
          <button
            type="button"
            className="ag-btn-micro"
            onClick={handleExportTxt}
            disabled={isExporting || segments.length === 0}
            title={t("transcript.exportTxtTitle")}
            aria-label={t("transcript.exportTxtTitle")}
          >
            <Icon name="download" size={14} /> TXT
          </button>
        </div>
      </div>
      {review?.stale && review.status === "ready" && (
        <div
          className="mb-(--space-4) flex items-center justify-between gap-(--space-3) py-(--space-3) px-(--space-4) text-xs text-(--text-on-tint-warning) bg-(--tint-warning) border border-(--tint-border-warning) rounded-sm"
          role="alert"
        >
          <span>{t("sessions.review.stale")}</span>
          <button
            type="button"
            className="ag-btn-micro"
            data-review-retry
            onClick={retryReview}
            disabled={review.refreshing}
          >
            <Icon name="refresh" size={14} /> {t("sessions.review.retry")}
          </button>
        </div>
      )}
      {exportError && (
        <div
          className="mb-(--space-4) py-(--space-3) px-(--space-4) text-xs text-(--text-on-tint-danger) bg-(--tint-danger) border border-(--tint-border-danger) rounded-sm"
          role="alert"
        >
          {t("transcript.exportFailed", { error: exportError })}
        </div>
      )}
      {hiddenCount > 0 ? (
        // Static text (not a live region): the count moves with every live
        // segment, and announcing that would drown the transcript itself. The
        // reveal is confirmed once, via the status region above.
        <div
          data-testid="transcript-window-notice"
          className="mb-(--space-4) flex items-center justify-between gap-(--space-3) py-(--space-3) px-(--space-4) text-xs text-(--text-on-tint-info) bg-(--tint-accent-info) border border-(--tint-border-accent-info) rounded-sm shrink-0"
        >
          <span>{t("transcript.earlierHidden", { count: hiddenCount })}</span>
          <button type="button" className="ag-btn-micro" onClick={showEarlier}>
            {t("transcript.showEarlier", {
              count: Math.min(TRANSCRIPT_WINDOW_SIZE, hiddenCount),
            })}
          </button>
        </div>
      ) : (
        liveHistoryTruncated && (
          <div
            data-testid="transcript-window-notice"
            className="mb-(--space-4) py-(--space-3) px-(--space-4) text-xs text-(--text-on-tint-info) bg-(--tint-accent-info) border border-(--tint-border-accent-info) rounded-sm shrink-0"
          >
            {t("transcript.earlierUnavailableLive", {
              count: LIVE_TRANSCRIPT_STORE_CAP,
            })}
          </div>
        )
      )}

      <div
        className="flex-1 overflow-y-auto min-h-0 flex flex-col gap-px [scrollbar-width:thin] [scrollbar-color:var(--hover-overlay-strong)_transparent]"
        ref={scrollRef}
        tabIndex={-1}
        onScroll={handleScroll}
        role="log"
        aria-live={muteLog ? "off" : "polite"}
        aria-label={
          isReview
            ? t("sessions.review.transcriptLabel")
            : t("transcript.label")
        }
      >
        {visibleSegments.length === 0 && !asrPartial ? (
          <div className="flex flex-col items-center justify-center flex-1 select-none">
            <span
              className="text-3xl text-text-muted opacity-40 mb-(--space-4) tracking-normal"
              aria-hidden="true"
            >
              <Icon name="transcript" size={24} />
            </span>
            {review ? (
              review.status === "error" ? (
                <>
                  <p
                    className="text-text-secondary text-md font-medium m-0"
                    role="alert"
                  >
                    {t("sessions.review.unavailable")}
                  </p>
                  <button
                    type="button"
                    className="ag-btn-micro mt-(--space-3)"
                    data-review-retry
                    onClick={retryReview}
                  >
                    <Icon name="refresh" size={14} />{" "}
                    {t("sessions.review.retry")}
                  </button>
                </>
              ) : review.status === "loading" ? (
                <p className="text-text-muted text-md italic m-0" role="status">
                  {t("sessions.review.loading")}
                </p>
              ) : (
                <p className="text-text-secondary text-md m-0">
                  {t("sessions.review.emptyTranscript")}
                </p>
              )
            ) : isTranscriptionRunning ? (
              <p className="text-text-muted text-md italic m-0">
                {t("transcript.listening")}
              </p>
            ) : (
              <>
                <p className="text-text-secondary text-md font-medium m-0">
                  {t("transcript.notRunningTitle")}
                </p>
                <p className="text-text-muted text-sm m-0 mt-(--space-2) text-center max-w-[260px]">
                  {t("transcript.notRunningHint")}
                </p>
              </>
            )}
          </div>
        ) : (
          <>
            {visibleSegments.map((seg) => (
              <Fragment key={seg.id}>
                {restartRows.has(seg.id) && (
                  <p
                    data-testid="speaker-restart-marker"
                    className="my-(--space-3) border-t border-(--edge) pt-(--space-3) text-xs text-text-secondary"
                  >
                    {t(
                      isReview
                        ? "speakerIdentity.reconnect.reviewMarker"
                        : "speakerIdentity.reconnect.marker",
                    )}
                  </p>
                )}
                <div
                  data-segment-id={seg.id}
                  className={`py-(--space-3) px-(--space-4) rounded-md transition-colors animate-[segment-fade-in_0.3s_ease-out] hover:bg-(--hover-overlay) ${
                    seekedSegmentId === seg.id
                      ? "bg-(--tint-accent-info) ring-1 ring-(--tint-border-accent-info)"
                      : ""
                  }`}
                >
                  <div className="flex items-center gap-(--space-4) mb-[3px]">
                    {seg.speaker_label && (
                      <span
                        className="ag-label py-px px-(--space-4) rounded-[10px] border border-solid whitespace-nowrap"
                        style={{
                          backgroundColor: `${getSpeakerColor(seg.speaker_id)}20`,
                          color: getSpeakerColor(seg.speaker_id),
                          borderColor: `${getSpeakerColor(seg.speaker_id)}40`,
                        }}
                      >
                        {seg.speaker_label}
                      </span>
                    )}
                    <span className="[font-family:'SF_Mono','Fira_Code','Consolas',monospace] text-xs text-text-muted shrink-0">
                      {formatTime(seg.start_time)}
                    </span>
                    {(transcriptRevisionNumbers.get(seg.id) ?? 0) > 1 && (
                      <span className="text-[11px] leading-[1.25] text-accent-yellow shrink-0">
                        {t("transcript.revisions", {
                          count: transcriptRevisionNumbers.get(seg.id),
                        })}
                      </span>
                    )}
                  </div>
                  <p className="text-md text-text-primary m-0 leading-normal break-words">
                    {seg.text}
                  </p>
                  {seg.confidence < 1 && (
                    // A native <meter> cannot host the custom inner fill element
                    // used for styling; role="meter" keeps it accessible.
                    // biome-ignore lint/a11y/useSemanticElements: see comment above
                    <div
                      className="h-[2px] bg-(--hover-overlay-strong) rounded-[1px] mt-(--space-2) overflow-hidden"
                      role="meter"
                      aria-valuenow={Math.round(seg.confidence * 100)}
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-label={t("transcript.confidence", {
                        percent: Math.round(seg.confidence * 100),
                      })}
                    >
                      <div
                        className="h-full bg-accent-green rounded-[1px] transition-[width] duration-300 ease-[ease]"
                        style={{ width: `${seg.confidence * 100}%` }}
                      />
                    </div>
                  )}
                </div>
              </Fragment>
            ))}
            {asrPartial?.text && (
              <div
                className="py-(--space-3) px-(--space-4) rounded-md transition-colors animate-[segment-fade-in_0.3s_ease-out] border-l-2 border-l-(--accent-yellow) bg-(--tint-warning) hover:bg-(--tint-warning)"
                aria-live="polite"
              >
                <div className="flex items-center gap-(--space-4) mb-[3px]">
                  <span className="text-xs font-semibold py-px px-(--space-4) rounded-[10px] border border-(--tint-border-warning) bg-(--tint-warning) text-(--text-on-tint-warning) whitespace-nowrap uppercase">
                    {asrPartial.provider}
                  </span>
                  <span className="[font-family:'SF_Mono','Fira_Code','Consolas',monospace] text-xs text-text-muted shrink-0">
                    {formatTime(asrPartial.start_time)}
                  </span>
                </div>
                <p className="text-md text-text-secondary m-0 leading-normal break-words italic">
                  {asrPartial.text}
                </p>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}

export default LiveTranscript;
