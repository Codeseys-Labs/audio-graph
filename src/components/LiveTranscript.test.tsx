import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import { diarizationSpan } from "../session/reviewTestUtils";
import { useAudioGraphStore } from "../store";
import type {
  AsrPartialEvent,
  SpeakerInfo,
  TranscriptEvent,
  TranscriptSegment,
} from "../types";
import LiveTranscript from "./LiveTranscript";

function segment(
  overrides: Partial<TranscriptSegment> = {},
): TranscriptSegment {
  return {
    id: crypto.randomUUID(),
    source_id: "system-default",
    speaker_id: null,
    speaker_label: null,
    text: "hello world",
    start_time: 0,
    end_time: 1,
    confidence: 1,
    ...overrides,
  };
}

function partial(overrides: Partial<AsrPartialEvent> = {}): AsrPartialEvent {
  return {
    provider: "deepgram",
    source_id: "system-default",
    text: "partial text",
    start_time: 0,
    end_time: 1,
    confidence: 0.5,
    timestamp_ms: 0,
    ...overrides,
  };
}

function transcriptEvent(
  revisionNumber: number,
  overrides: Partial<TranscriptEvent> = {},
): TranscriptEvent {
  return {
    span_id: "span-1",
    provider: "deepgram",
    source_id: "system-default",
    provider_item_id: null,
    transcript_segment_id: null,
    speaker_id: null,
    speaker_label: null,
    channel: null,
    text: "hello",
    start_time: 0,
    end_time: 1,
    confidence: 0.9,
    is_final: revisionNumber > 1,
    stability: revisionNumber > 1 ? "final" : "partial",
    revision_number: revisionNumber,
    supersedes: null,
    turn_id: null,
    end_of_turn: revisionNumber > 1,
    raw_event_ref: null,
    received_at_ms: 1_700_000_000_000 + revisionNumber,
    ...overrides,
  };
}

function resetStore(
  overrides: Partial<ReturnType<typeof useAudioGraphStore.getState>> = {},
) {
  useAudioGraphStore.setState({
    observedSpeakerRestarts: null,
    samplePreviewActive: false,
    transcriptSegments: [],
    diarizationSpanRevisions: [],
    asrPartial: null,
    sessionTranscriptEvents: [],
    transcriptSeekTarget: null,
    speakers: [],
    exportTranscript: vi.fn(async () => "{}"),
    getSessionId: vi.fn(async () => "sess-1"),
    isCapturing: false,
    isTranscribing: false,
    isGeminiActive: false,
    ...overrides,
  });
}

function makeSegments(count: number, prefix = "seg"): TranscriptSegment[] {
  return Array.from({ length: count }, (_, i) =>
    segment({
      id: `${prefix}-${i}`,
      text: `line ${i}`,
      start_time: i,
      end_time: i + 1,
    }),
  );
}

/**
 * jsdom has no layout, so give the log a deterministic geometry: every mounted
 * segment is `rowHeight` tall, and `scrollTop` is a plain settable value.
 */
function stubScrollGeometry(log: HTMLElement, rowHeight = 100) {
  let top = 0;
  const rows = () => log.querySelectorAll("[data-segment-id]").length;
  Object.defineProperty(log, "scrollHeight", {
    configurable: true,
    get: () => rows() * rowHeight,
  });
  Object.defineProperty(log, "clientHeight", {
    configurable: true,
    get: () => 400,
  });
  Object.defineProperty(log, "scrollTop", {
    configurable: true,
    get: () => top,
    set: (value: number) => {
      top = value;
    },
  });
}

const LOG_BASE_TOP = 50;
const NOTICE_HEIGHT = 40;
const ROW_HEIGHT = 100;

function domRect(top: number, height: number): DOMRect {
  return {
    top,
    bottom: top + height,
    height,
    left: 0,
    right: 0,
    width: 0,
    x: 0,
    y: top,
    toJSON: () => ({}),
  };
}

/**
 * jsdom has no layout engine. This installs a SIMULATED layout on top of
 * `stubScrollGeometry`: the log starts below a 50px header (plus the 40px
 * window notice while it is in the DOM) and every row is 100px tall, so
 * `getBoundingClientRect()` of the log and its rows follows from the DOM and
 * `scrollTop`. Assertions made with it prove the component computes the right
 * scroll offset for that model; they do NOT prove real browser layout (that is
 * checked separately in a real browser, see the PR).
 */
function installLayout(log: HTMLElement) {
  stubScrollGeometry(log, ROW_HEIGHT);
  const logTop = () =>
    LOG_BASE_TOP +
    (document.querySelector('[data-testid="transcript-window-notice"]')
      ? NOTICE_HEIGHT
      : 0);
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(
    function (this: Element) {
      if (this === log) return domRect(logTop(), 400);
      const rows = Array.from(log.querySelectorAll("[data-segment-id]"));
      const index = rows.indexOf(this);
      return index === -1
        ? domRect(0, 0)
        : domRect(logTop() + index * ROW_HEIGHT - log.scrollTop, ROW_HEIGHT);
    },
  );
}

/** Where a mounted segment sits on screen in the simulated layout. */
function rowTop(container: HTMLElement, id: string): number {
  const row = container.querySelector(`[data-segment-id="${id}"]`);
  if (!row) throw new Error(`segment ${id} is not mounted`);
  return row.getBoundingClientRect().top;
}

function mountedSegmentIds(container: HTMLElement): string[] {
  return Array.from(container.querySelectorAll("[data-segment-id]")).map(
    (el) => el.getAttribute("data-segment-id") ?? "",
  );
}

function cleanupAndRender(segments: TranscriptSegment[]) {
  cleanup();
  resetStore({ transcriptSegments: segments });
  return render(<LiveTranscript />);
}

describe("LiveTranscript", () => {
  beforeEach(() => {
    resetStore();
  });

  it("places one ordinary marker before restarted speech and keeps it through a relabel", () => {
    const rows = makeSegments(4);
    rows[1].source_id = "other";
    const spans = rows.map((row, i) => ({
      ...diarizationSpan(row.id, "n", "Anonymous"),
      source_id: row.source_id,
      connection_number: i === 0 ? 0 : 1,
    }));
    resetStore({
      transcriptSegments: [...rows].reverse(),
      diarizationSpanRevisions: spans,
    });
    render(<LiveTranscript />);
    const log = screen.getByRole("log");
    const marker = screen.getByTestId("speaker-restart-marker");
    expect(log).toContainElement(marker);
    expect(marker.nextElementSibling).toHaveAttribute(
      "data-segment-id",
      rows[2].id,
    );
    expect(marker).not.toHaveAttribute("tabindex");
    expect(marker).not.toHaveAttribute("role");
    expect(marker).not.toHaveAttribute("aria-live");
    expect(marker).not.toHaveFocus();
    act(() =>
      useAudioGraphStore.getState().addDiarizationSpanRevision({
        ...spans[2],
        revision_number: 2,
        speaker_label: "Confirmed",
      }),
    );
    expect(screen.getByTestId("speaker-restart-marker")).toBe(marker);
    expect(marker.nextElementSibling).toHaveTextContent("Confirmed");
    // Losing the baseline row must neither move the marker nor create another.
    act(() =>
      useAudioGraphStore.setState({ transcriptSegments: rows.slice(2) }),
    );
    expect(screen.getByTestId("speaker-restart-marker")).toBe(marker);
    act(() =>
      useAudioGraphStore.setState({ transcriptSegments: rows.slice(3) }),
    );
    expect(screen.queryByTestId("speaker-restart-marker")).toBeNull();
  });

  it("remembers an observed restart across remounts until the live session changes", () => {
    const rows = makeSegments(2);
    const spans = rows.map((row, index) => ({
      ...diarizationSpan(row.id, "n", "Anonymous"),
      connection_number: index,
    }));
    resetStore({ transcriptSegments: rows, diarizationSpanRevisions: spans });
    const view = render(<LiveTranscript />);
    expect(screen.getByTestId("speaker-restart-marker")).toHaveTextContent(
      "open Speakers",
    );
    act(() =>
      useAudioGraphStore.setState({ transcriptSegments: rows.slice(1) }),
    );
    view.unmount();
    render(<LiveTranscript />);
    expect(
      screen.getByTestId("speaker-restart-marker").nextElementSibling,
    ).toHaveAttribute("data-segment-id", rows[1].id);
    // Even reusing that row's id in another session cannot inherit the boundary.
    act(() => {
      const store = useAudioGraphStore.getState();
      store.setPipelineStatus({
        ...store.pipelineStatus,
        revision: store.pipelineStatus.revision + 1,
        session: { id: "next", epoch: store.pipelineStatus.session.epoch + 1 },
      });
      useAudioGraphStore.setState({
        transcriptSegments: rows.slice(1),
        diarizationSpanRevisions: spans.slice(1),
      });
    });
    expect(screen.queryByTestId("speaker-restart-marker")).toBeNull();
  });

  it.each([
    ["deepgram", 0],
    ["deepgram", undefined],
    ["another-provider", 0],
  ] as const)("omits the marker for %s with connection %s", (provider, connection_number) => {
    const rows = makeSegments(2);
    resetStore({
      transcriptSegments: rows,
      diarizationSpanRevisions: rows.map((row) => ({
        ...diarizationSpan(row.id, "n", "Anonymous"),
        provider,
        connection_number,
      })),
    });
    render(<LiveTranscript />);
    expect(screen.queryByTestId("speaker-restart-marker")).toBeNull();
  });

  it("renders the panel title and an aria-live log region", () => {
    render(<LiveTranscript />);
    expect(
      screen.getByRole("heading", { name: /live transcript/i }),
    ).toBeInTheDocument();
    const log = screen.getByRole("log", { name: /live transcript/i });
    expect(log).toHaveAttribute("aria-live", "polite");
  });

  it("shows the not-running empty state when capture is off", () => {
    resetStore({ isCapturing: false });
    render(<LiveTranscript />);
    expect(
      screen.getByText(/transcription isn't running/i),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/start capture and turn on transcribe/i),
    ).toBeInTheDocument();
    // The listening prompt must NOT show while not running.
    expect(
      screen.queryByText(/listening… waiting for speech/i),
    ).not.toBeInTheDocument();
  });

  it("shows the listening empty state when capturing + transcribing", () => {
    resetStore({ isCapturing: true, isTranscribing: true });
    render(<LiveTranscript />);
    expect(
      screen.getByText(/listening… waiting for speech/i),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/transcription isn't running/i),
    ).not.toBeInTheDocument();
  });

  it("treats Gemini-active capture as a running pipeline (listening state)", () => {
    resetStore({ isCapturing: true, isGeminiActive: true });
    render(<LiveTranscript />);
    expect(
      screen.getByText(/listening… waiting for speech/i),
    ).toBeInTheDocument();
  });

  it("treats capture-without-any-engine as not running", () => {
    // Capturing but neither transcribing nor Gemini active → not running.
    resetStore({
      isCapturing: true,
      isTranscribing: false,
      isGeminiActive: false,
    });
    render(<LiveTranscript />);
    expect(
      screen.getByText(/transcription isn't running/i),
    ).toBeInTheDocument();
  });

  it("renders transcript segments with speaker label and text", () => {
    resetStore({
      transcriptSegments: [
        segment({
          text: "First line",
          speaker_label: "SPK 1",
          speaker_id: "s1",
        }),
      ],
      speakers: [
        {
          id: "s1",
          label: "SPK 1",
          color: "#60a5fa",
          total_speaking_time: 1,
          segment_count: 1,
        } satisfies SpeakerInfo,
      ],
    });
    render(<LiveTranscript />);
    expect(screen.getByText("First line")).toBeInTheDocument();
    expect(screen.getByText("SPK 1")).toHaveClass("ag-label");
    // Empty-state copy is gone once segments exist.
    expect(
      screen.queryByText(/transcription isn't running/i),
    ).not.toBeInTheDocument();
  });

  it("shows a segment count badge and renders a low-confidence meter", () => {
    resetStore({
      transcriptSegments: [segment({ text: "uncertain", confidence: 0.42 })],
    });
    render(<LiveTranscript />);
    expect(screen.getByText("1")).toBeInTheDocument();
    const meter = screen.getByRole("meter", { name: /confidence: 42%/i });
    expect(meter).toHaveAttribute("aria-valuenow", "42");
  });

  it("shows a subtle revision indicator for corrected transcript spans", () => {
    resetStore({
      transcriptSegments: [
        segment({
          id: "span-1",
          text: "corrected transcript",
        }),
      ],
      sessionTranscriptEvents: [
        transcriptEvent(1, {
          span_id: "span-1",
          text: "partial transcript",
        }),
        transcriptEvent(2, {
          span_id: "span-1",
          text: "corrected transcript",
        }),
      ],
    });
    render(<LiveTranscript />);

    expect(screen.getByText("corrected transcript")).toBeInTheDocument();
    expect(screen.getByText(/revised 2x/i)).toBeInTheDocument();
  });

  it("renders an in-flight partial below the committed segments", () => {
    resetStore({
      transcriptSegments: [segment({ text: "committed" })],
      asrPartial: partial({ text: "still talking", provider: "gemini" }),
    });
    render(<LiveTranscript />);
    expect(screen.getByText("committed")).toBeInTheDocument();
    expect(screen.getByText("still talking")).toBeInTheDocument();
    expect(screen.getByText("gemini")).toBeInTheDocument();
  });

  it("disables both export buttons when there are no segments", () => {
    render(<LiveTranscript />);
    expect(
      screen.getByRole("button", { name: /export transcript as json/i }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /export transcript as plain text/i }),
    ).toBeDisabled();
  });

  it("enables exports once there is at least one segment", () => {
    resetStore({ transcriptSegments: [segment()] });
    render(<LiveTranscript />);
    const jsonButton = screen.getByRole("button", {
      name: /export transcript as json/i,
    });
    expect(jsonButton).toBeEnabled();
    expect(jsonButton).toHaveClass("ag-btn-micro");
  });

  it("exporting JSON invokes exportTranscript and resolves a session-scoped filename", async () => {
    // jsdom lacks URL.createObjectURL; stub the download primitives so the
    // happy path doesn't fall into the catch branch.
    const createObjectURL = vi
      .spyOn(URL, "createObjectURL")
      .mockReturnValue("blob:fake");
    const revokeObjectURL = vi
      .spyOn(URL, "revokeObjectURL")
      .mockImplementation(() => {});
    const exportTranscript = vi.fn(async () => '{"segments":[]}');
    const getSessionId = vi.fn(async () => "abc123");
    resetStore({
      transcriptSegments: [segment()],
      exportTranscript,
      getSessionId,
    });
    render(<LiveTranscript />);
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: /export transcript as json/i }),
      );
    });
    await waitFor(() => expect(exportTranscript).toHaveBeenCalledTimes(1));
    expect(getSessionId).toHaveBeenCalled();
    // No error alert on the happy path.
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    createObjectURL.mockRestore();
    revokeObjectURL.mockRestore();
  });

  it("surfaces an export error alert when exportTranscript rejects", async () => {
    const exportTranscript = vi.fn(async () => {
      throw new Error("disk gone");
    });
    resetStore({
      transcriptSegments: [segment()],
      exportTranscript,
    });
    render(<LiveTranscript />);
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: /export transcript as json/i }),
      );
    });
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/export failed/i);
    expect(alert).toHaveTextContent(/disk gone/i);
  });

  it("tags each rendered segment with a data-segment-id for seek targeting", () => {
    resetStore({
      transcriptSegments: [segment({ id: "seg-77", text: "target me" })],
    });
    const { container } = render(<LiveTranscript />);
    expect(
      container.querySelector('[data-segment-id="seg-77"]'),
    ).toBeInTheDocument();
  });

  it("scrolls, highlights, and announces the segment named by a seek target", () => {
    const scrollIntoView = vi.fn();
    // jsdom does not implement scrollIntoView; stub it on the prototype and
    // restore the original afterwards so the patch can't leak into other
    // tests/files.
    const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
    HTMLElement.prototype.scrollIntoView = scrollIntoView;
    try {
      resetStore({
        transcriptSegments: [
          segment({ id: "seg-a", text: "first" }),
          segment({
            id: "seg-b",
            text: "second",
            speaker_label: "Alice",
            start_time: 42,
          }),
        ],
        transcriptSeekTarget: { segmentId: "seg-b", nonce: 1 },
      });
      render(<LiveTranscript />);
      // The seek effect scrolls the matching segment into view.
      expect(scrollIntoView).toHaveBeenCalledTimes(1);
      expect(scrollIntoView).toHaveBeenCalledWith(
        expect.objectContaining({ block: "center" }),
      );
      // And announces the jump for screen-reader users (the scroll + flash
      // are visual-only).
      expect(screen.getByText(/jumped to alice at 0:42/i)).toBeInTheDocument();
    } finally {
      HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    }
  });

  describe("earlier segments beyond the render window (#611)", () => {
    afterEach(async () => {
      vi.restoreAllMocks();
      await i18n.changeLanguage("en");
    });

    it("mounts only the tail window and says how many earlier segments are hidden", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      const { container } = render(<LiveTranscript />);
      const ids = mountedSegmentIds(container);
      expect(ids).toHaveLength(200);
      expect(ids[0]).toBe("seg-50");
      expect(
        screen.getByText("50 earlier segments are not shown."),
      ).toBeVisible();
      expect(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      ).toBeEnabled();
    });

    it("windows by speech time when a transcript event arrives late", () => {
      const rows = makeSegments(200);
      resetStore({ transcriptSegments: rows });
      const { container } = render(<LiveTranscript />);
      act(() => {
        useAudioGraphStore
          .getState()
          .addTranscriptSegment(
            segment({ id: "late", start_time: 0.5, end_time: 0.75 }),
          );
      });
      expect(mountedSegmentIds(container)).toEqual([
        "late",
        ...rows.slice(1).map((r) => r.id),
      ]);
      fireEvent.click(
        screen.getByRole("button", { name: /show 1 earlier segment/i }),
      );
      expect(mountedSegmentIds(container).slice(0, 3)).toEqual([
        "seg-0",
        "late",
        "seg-1",
      ]);
      expect(useAudioGraphStore.getState().transcriptSegments.at(-1)?.id).toBe(
        "late",
      );
    });

    it("breaks simultaneous turn ties by the persisted ID before and after reload", () => {
      resetStore({ asrSpanRevisions: [] });
      const { container } = render(<LiveTranscript />);
      act(() => {
        const store = useAudioGraphStore.getState();
        for (const [spanId, id] of [
          ["span-1", "2"],
          ["span-2", "1"],
        ]) {
          store.addAsrSpanRevision(
            transcriptEvent(2, {
              span_id: spanId,
              transcript_segment_id: id,
              text: id,
            }),
          );
          store.addTranscriptSegment(segment({ id, text: id }));
        }
      });
      expect(mountedSegmentIds(container)).toEqual(["span-2", "span-1"]);
      const saved = cleanupAndRender([
        segment({ id: "2", text: "2" }),
        segment({ id: "1", text: "1" }),
      ]);
      expect(mountedSegmentIds(saved.container)).toEqual(["1", "2"]);
    });

    it("breaks simultaneous turn ties by source before the persisted ID", () => {
      // Two sources speak over the same interval. The Rust readers order by
      // start, end, source, then id; an id-only tie-break would put "a"
      // (source "system") ahead of "b" (source "mic").
      const saved = cleanupAndRender([
        segment({ id: "a", text: "a", source_id: "system" }),
        segment({ id: "b", text: "b", source_id: "mic" }),
      ]);
      expect(mountedSegmentIds(saved.container)).toEqual(["b", "a"]);
    });

    it("shows no notice when everything fits in the window", () => {
      resetStore({ transcriptSegments: makeSegments(200) });
      render(<LiveTranscript />);
      expect(
        screen.queryByText(/earlier segments? (is|are) not shown/i),
      ).toBeNull();
      expect(
        screen.queryByRole("button", { name: /earlier segment/i }),
      ).toBeNull();
    });

    it("reveals the first segment of a transcript longer than the window", () => {
      resetStore({ transcriptSegments: makeSegments(388) });
      const { container } = render(<LiveTranscript />);
      expect(container.querySelector('[data-segment-id="seg-0"]')).toBeNull();
      fireEvent.click(
        screen.getByRole("button", { name: "Show 188 earlier segments" }),
      );
      expect(mountedSegmentIds(container)).toHaveLength(388);
      expect(screen.getByText("line 0")).toBeInTheDocument();
      expect(
        screen.queryByText(/earlier segments? (is|are) not shown/i),
      ).toBeNull();
    });

    it("extends the window upward one step at a time", () => {
      resetStore({ transcriptSegments: makeSegments(650) });
      const { container } = render(<LiveTranscript />);
      expect(
        screen.getByText("450 earlier segments are not shown."),
      ).toBeVisible();
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      expect(mountedSegmentIds(container)).toHaveLength(400);
      expect(mountedSegmentIds(container)[0]).toBe("seg-250");
      expect(
        screen.getByText("250 earlier segments are not shown."),
      ).toBeVisible();
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      fireEvent.click(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
      expect(mountedSegmentIds(container)).toHaveLength(650);
    });

    it("keeps the reader's place when earlier segments are prepended and the notice stays", () => {
      resetStore({ transcriptSegments: makeSegments(450) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      installLayout(log);
      // seg-250 is the first mounted row; scroll so seg-260 is at the top.
      log.scrollTop = 1000;
      fireEvent.scroll(log);
      const before = rowTop(container, "seg-260");
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      // 200 rows x 100px were added above: offset computed, row has not moved.
      expect(log.scrollTop).toBe(1000 + 200 * ROW_HEIGHT);
      expect(rowTop(container, "seg-260")).toBe(before);
    });

    it("keeps the reader's place on the final reveal, when the notice above the log disappears", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      installLayout(log);
      // seg-100 at the top of the log, notice (40px) still above it.
      log.scrollTop = 50 * ROW_HEIGHT;
      fireEvent.scroll(log);
      const before = rowTop(container, "seg-100");
      expect(before).toBe(LOG_BASE_TOP + NOTICE_HEIGHT);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
      expect(screen.queryByTestId("transcript-window-notice")).toBeNull();
      // 50 rows were prepended AND the 40px notice went away: both are
      // compensated, so the row is exactly where it was on screen.
      expect(log.scrollTop).toBe(
        50 * ROW_HEIGHT + 50 * ROW_HEIGHT - NOTICE_HEIGHT,
      );
      expect(rowTop(container, "seg-100")).toBe(before);
    });

    it("does not pull a reader of earlier text to the bottom when live segments arrive", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      installLayout(log);
      log.scrollTop = 1000;
      fireEvent.scroll(log);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
      const before = log.scrollTop;
      const rowBefore = rowTop(container, "seg-100");
      act(() => {
        useAudioGraphStore.setState({
          transcriptSegments: [
            ...makeSegments(250),
            segment({
              id: "seg-250",
              text: "line 250",
              start_time: 250,
              end_time: 251,
            }),
          ],
        });
      });
      expect(mountedSegmentIds(container)).toHaveLength(251);
      expect(log.scrollTop).toBe(before);
      expect(rowTop(container, "seg-100")).toBe(rowBefore);
    });

    it("stops the tail window sliding under a reader scrolled away from the bottom, and resumes at the bottom", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      stubScrollGeometry(log);
      log.scrollTop = 1000;
      fireEvent.scroll(log);
      act(() => {
        useAudioGraphStore.setState({
          transcriptSegments: makeSegments(251),
        });
      });
      // The first row the reader was looking at is still mounted.
      expect(mountedSegmentIds(container)[0]).toBe("seg-50");
      expect(mountedSegmentIds(container)).toHaveLength(201);
      // Back at the bottom the bounded tail window resumes.
      log.scrollTop = log.scrollHeight - 400;
      fireEvent.scroll(log);
      expect(mountedSegmentIds(container)).toHaveLength(200);
      expect(mountedSegmentIds(container)[0]).toBe("seg-51");
    });

    it("keeps the widened window when the reader scrolls back to the bottom", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      stubScrollGeometry(log);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
      log.scrollTop = log.scrollHeight - 400;
      fireEvent.scroll(log);
      expect(mountedSegmentIds(container)).toHaveLength(250);
    });

    it("moves keyboard focus to the log when the control is used up, and announces the reveal", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      render(<LiveTranscript />);
      const button = screen.getByRole("button", {
        name: "Show 50 earlier segments",
      });
      button.focus();
      expect(document.activeElement).toBe(button);
      fireEvent.click(button);
      expect(
        screen.queryByRole("button", { name: /earlier segment/i }),
      ).toBeNull();
      expect(document.activeElement).toBe(screen.getByRole("log"));
      expect(screen.getByRole("status")).toHaveTextContent(
        "All earlier segments are shown",
      );
    });

    it("announces how many segments are still hidden after a partial reveal and keeps the control", () => {
      resetStore({ transcriptSegments: makeSegments(450) });
      render(<LiveTranscript />);
      const button = screen.getByRole("button", {
        name: "Show 200 earlier segments",
      });
      button.focus();
      fireEvent.click(button);
      expect(screen.getByRole("status")).toHaveTextContent(
        "200 earlier segments shown, 50 still hidden",
      );
      expect(document.activeElement).toBe(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
    });

    it("silences the log's live region while earlier rows are inserted, then restores it", () => {
      vi.useFakeTimers();
      try {
        resetStore({ transcriptSegments: makeSegments(450) });
        render(<LiveTranscript />);
        const log = screen.getByRole("log");
        expect(log).toHaveAttribute("aria-live", "polite");
        fireEvent.click(
          screen.getByRole("button", { name: "Show 200 earlier segments" }),
        );
        expect(log).toHaveAttribute("aria-live", "off");
        // The count is still spoken through the status region.
        expect(screen.getByRole("status")).toHaveTextContent(
          "200 earlier segments shown",
        );
        act(() => {
          vi.advanceTimersByTime(1500);
        });
        expect(log).toHaveAttribute("aria-live", "polite");
      } finally {
        vi.useRealTimers();
      }
    });

    it("pins again after a widened transcript is replaced by a new session's segments", () => {
      resetStore({ transcriptSegments: makeSegments(450, "a") });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      stubScrollGeometry(log);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      // New session: capture resets the transcript to unrelated segments.
      act(() => {
        useAudioGraphStore.setState({
          transcriptSegments: makeSegments(250, "b"),
        });
      });
      expect(mountedSegmentIds(container)).toHaveLength(200);
      log.scrollTop = 1000;
      fireEvent.scroll(log);
      act(() => {
        useAudioGraphStore.setState({
          transcriptSegments: makeSegments(251, "b"),
        });
      });
      // The window stopped sliding under the reader of the new session.
      expect(mountedSegmentIds(container)[0]).toBe("b-50");
      expect(mountedSegmentIds(container)).toHaveLength(201);
    });

    it("keeps the expanded window when the oldest arrival sorts last and is evicted", () => {
      const rows = makeSegments(500);
      rows[0] = { ...rows[0], start_time: 900, end_time: 901 };
      resetStore({ transcriptSegments: rows });
      const { container } = render(<LiveTranscript />);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      const before = mountedSegmentIds(container);
      expect(before).toHaveLength(400);
      expect(before.at(-1)).toBe("seg-0");
      act(() => {
        useAudioGraphStore
          .getState()
          .addTranscriptSegment(
            segment({ id: "500", start_time: 500, end_time: 501 }),
          );
      });
      expect(mountedSegmentIds(container)).toEqual([
        ...before.slice(0, -1),
        "500",
      ]);
    });

    it("keeps a mounted segment in place when the store evicts the oldest at its 500 cap", () => {
      resetStore({ transcriptSegments: makeSegments(500) });
      const { container } = render(<LiveTranscript />);
      const log = screen.getByRole("log");
      installLayout(log);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      fireEvent.click(
        screen.getByRole("button", { name: "Show 100 earlier segments" }),
      );
      expect(mountedSegmentIds(container)).toHaveLength(500);
      // Read segment 125 at the top of the log.
      log.scrollTop = 125 * ROW_HEIGHT;
      fireEvent.scroll(log);
      const before = rowTop(container, "seg-125");
      const scrollBefore = log.scrollTop;
      act(() => {
        useAudioGraphStore.getState().addTranscriptSegment(
          segment({
            id: "seg-500",
            text: "line 500",
            start_time: 500,
            end_time: 501,
          }),
        );
      });
      // The real store evicted exactly segment 0.
      const stored = useAudioGraphStore.getState().transcriptSegments;
      expect(stored).toHaveLength(500);
      expect(stored[0].id).toBe("seg-1");
      // The widened window survived: still 500 rows, segment 125 mounted
      // (master-after-first-round collapsed to 200 and dropped it).
      expect(mountedSegmentIds(container)).toHaveLength(500);
      expect(
        container.querySelector('[data-segment-id="seg-125"]'),
      ).not.toBeNull();
      // Position: segment 0's row (100px) left the top, so the offset moved by
      // exactly that, and the row stays where it was (simulated layout).
      expect(log.scrollTop).toBe(scrollBefore - ROW_HEIGHT);
      expect(rowTop(container, "seg-125")).toBe(before);
    });

    it("does not claim the whole transcript is shown when a live session exceeds the store's cap", () => {
      resetStore();
      render(<LiveTranscript />);
      act(() => {
        for (let i = 0; i < 550; i++) {
          useAudioGraphStore
            .getState()
            .addTranscriptSegment(
              segment({ id: `seg-${i}`, text: `line ${i}` }),
            );
        }
      });
      expect(useAudioGraphStore.getState().transcriptSegments).toHaveLength(
        500,
      );
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      fireEvent.click(
        screen.getByRole("button", { name: "Show 100 earlier segments" }),
      );
      const status = screen.getByRole("status");
      expect(status).not.toHaveTextContent("All earlier segments are shown");
      expect(status).toHaveTextContent(
        "The live view keeps only the latest 500 segments",
      );
      expect(status).toHaveTextContent("Read the full transcript in Sessions");
      // The same fact stays visible once the control is used up.
      expect(screen.getByTestId("transcript-window-notice")).toHaveTextContent(
        "Read the full transcript in Sessions after you stop.",
      );
      expect(
        screen.queryByRole("button", { name: /earlier segment/i }),
      ).toBeNull();
    });

    it("replaces 'all shown' once the live session then grows to the store's cap", () => {
      resetStore({ transcriptSegments: makeSegments(250) });
      render(<LiveTranscript />);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 50 earlier segments" }),
      );
      const status = screen.getByRole("status");
      expect(status).toHaveTextContent("All earlier segments are shown");
      // The session carries on until the store holds its cap of 500.
      act(() => {
        for (let i = 250; i < 500; i++) {
          useAudioGraphStore
            .getState()
            .addTranscriptSegment(
              segment({ id: `later-${i}`, text: `line ${i}` }),
            );
        }
      });
      expect(useAudioGraphStore.getState().transcriptSegments).toHaveLength(
        500,
      );
      expect(status).not.toHaveTextContent("All earlier segments are shown");
      expect(status).toHaveTextContent(
        "The live view keeps only the latest 500 segments",
      );
    });

    it("clears the show-earlier status when the live transcript is reset", () => {
      resetStore({ transcriptSegments: makeSegments(450) });
      render(<LiveTranscript />);
      fireEvent.click(
        screen.getByRole("button", { name: "Show 200 earlier segments" }),
      );
      expect(screen.getByRole("status")).toHaveTextContent(
        "200 earlier segments shown, 50 still hidden",
      );
      // A new live session: capture resets the transcript.
      act(() => {
        useAudioGraphStore.setState({ transcriptSegments: [] });
      });
      expect(screen.getByRole("status")).toBeEmptyDOMElement();
    });

    it("says in Portuguese that live history beyond the cap is only in Sessions", async () => {
      await i18n.changeLanguage("pt");
      resetStore({ transcriptSegments: makeSegments(500) });
      render(<LiveTranscript />);
      fireEvent.click(
        screen.getByRole("button", {
          name: "Mostrar 200 segmentos anteriores",
        }),
      );
      fireEvent.click(
        screen.getByRole("button", {
          name: "Mostrar 100 segmentos anteriores",
        }),
      );
      expect(screen.getByRole("status")).toHaveTextContent(
        "Leia a transcrição completa em Sessões depois de parar.",
      );
    });

    it("speaks Portuguese, with singular and plural forms", async () => {
      await i18n.changeLanguage("pt");
      resetStore({ transcriptSegments: makeSegments(201) });
      render(<LiveTranscript />);
      expect(
        screen.getByText("1 segmento anterior não está visível."),
      ).toBeVisible();
      cleanupAndRender(makeSegments(205));
      expect(
        screen.getByText("5 segmentos anteriores não estão visíveis."),
      ).toBeVisible();
      fireEvent.click(
        screen.getByRole("button", { name: "Mostrar 5 segmentos anteriores" }),
      );
      expect(screen.getByRole("status")).toHaveTextContent(
        "Todos os segmentos anteriores estão visíveis",
      );
    });
  });
});
