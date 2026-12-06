import { invoke } from "@tauri-apps/api/core";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";
import i18n from "../i18n";
import { useReviewStore } from "../session/reviewStore";
import { deferred, loadedSession, segment } from "../session/reviewTestUtils";
import { useAudioGraphStore } from "../store";
import { NO_PIPELINE_STATUS } from "../store/captureFacts";
import {
  captureBackendReply,
  resetCaptureBackend,
  snapshot,
} from "../test/captureBackend";
import { preloadGraphLens } from "../test/lazyChunks";
import type {
  LoadedSession,
  PendingFinalizingSession,
  SessionMetadata,
} from "../types";
import NowStrip from "./NowStrip";
import { ResidentProjectionNotice } from "./ResidentProjectionNotice";
import SessionsBrowser from "./SessionsBrowser";

// react-force-graph-2d draws to a canvas jsdom cannot drive, and importing it
// is slow under whole-suite load: stub it (the Graph lens is lazy-loaded).
vi.mock("react-force-graph-2d", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    default: React.forwardRef((_props: unknown, ref: React.Ref<unknown>) => {
      React.useImperativeHandle(ref, () => ({
        zoomToFit: () => {},
        d3ReheatSimulation: () => {},
        d3Force: () => ({ strength: () => {}, distance: () => {} }),
      }));
      return React.createElement("div", { "data-testid": "force-graph" });
    }),
  };
});

const mockedInvoke = vi.mocked(invoke);

beforeAll(preloadGraphLens);

/**
 * The just-stopped session B's data stays resident in the global store after
 * Stop. `SessionsBrowser` may show it, and offer "Generate prose summary",
 * exactly while `loadedSessionId === null && pendingFinalizingSession?.id ===
 * row.id` (store truth, see the invariant at the slot's declaration), both
 * while B's row is optimistic and after the sessions list has indexed it. Any
 * action that replaces or clears the resident data clears the slot, so B's row
 * is then gated: never another session's or empty data presented as B's own.
 */

const B_TEXT = "resident line from just-stopped B";

function metadata(id: string, title: string): SessionMetadata {
  return {
    id,
    title,
    created_at: 1_700_000_000_000,
    ended_at: 1_700_000_060_000,
    duration_seconds: 60,
    status: "complete",
    segment_count: 1,
    speaker_count: 0,
    entity_count: 0,
    transcript_path: "",
    graph_path: "",
    deleted: false,
    deleted_at: null,
  };
}

const SESSION_A = metadata("session-a", "Session A");
const SESSION_B = metadata("session-b", "Session B");

const PENDING_B: PendingFinalizingSession = {
  ...SESSION_B,
  status: "active",
  optimistic: true,
};

/** The `sessionId` of a `load_session` call's arguments, narrowed at runtime. */
function sessionIdOf(args: unknown): string {
  if (typeof args === "object" && args !== null && "sessionId" in args) {
    return String(args.sessionId);
  }
  throw new Error("load_session called without a sessionId");
}

function loadSessionIds(): string[] {
  return mockedInvoke.mock.calls
    .filter(([cmd]) => cmd === "load_session")
    .map(([, args]) => sessionIdOf(args));
}

function moreActions(): HTMLElement | null {
  return screen.queryByRole("button", { name: /more actions/i });
}

async function expectResident(): Promise<void> {
  const pane = screen.getByRole("tabpanel");
  expect(
    within(pane).queryByRole("button", { name: /load session/i }),
  ).not.toBeInTheDocument();
  expect(
    within(pane).queryByText(/this view needs the session loaded/i),
  ).not.toBeInTheDocument();
  // The Graph lens is a lazy chunk (preloaded in `beforeAll`), so it mounts
  // after a tick rather than synchronously.
  await waitFor(() => expect(pane).not.toBeEmptyDOMElement());
}

/**
 * B is no longer resident, so its lenses are Review panes: the Transcript lens
 * shows B's OWN transcript read from disk (never the sample's, nothing empty
 * passed off as B's), and the global-store-only actions are withheld.
 */
async function expectReviewOwnData(): Promise<void> {
  fireEvent.click(screen.getByRole("tab", { name: /^transcript$/i }));
  expect(
    await within(screen.getByRole("tabpanel")).findByText("text of session-b"),
  ).toBeVisible();
  for (const lens of [/^notes$/i, /^timeline$/i, /^graph$/i]) {
    fireEvent.click(screen.getByRole("tab", { name: lens }));
    const pane = screen.getByRole("tabpanel");
    expect(
      within(pane).queryByRole("button", { name: /load session/i }),
    ).not.toBeInTheDocument();
    expect(within(pane).queryByText(B_TEXT)).not.toBeInTheDocument();
  }
}

/** Resident B just stopped: capture off, slot names B, nav routed to B. */
function seedJustStoppedB(rows: SessionMetadata[]): void {
  useAudioGraphStore.setState({
    sessions: rows,
    sessionsLoading: false,
    isCapturing: false,
    isTranscribing: false,
    loadedSessionId: null,
    pendingFinalizingSession: PENDING_B,
    transcriptSegments: [segment("b-1", B_TEXT)],
    nav: { dest: "sessions", sessionId: "session-b", lens: "notes" },
  });
}

function mockBackend(load?: (id: string) => Promise<LoadedSession>) {
  const backend = async (cmd: string, args?: unknown) => {
    if (cmd === "list_sessions") return useAudioGraphStore.getState().sessions;
    if (cmd === "load_session") {
      const sessionId = sessionIdOf(args);
      if (load) return load(sessionId);
      return loadedSession(`${sessionId}-1`, `text of ${sessionId}`, "Alice");
    }
    if (cmd === "purge_expired_sessions") return [];
    if (cmd === "build_session_timeline_cmd")
      return { entries: [], total_count: 0 };
    if (cmd === "load_session_notes_artifacts_cmd")
      return { notes: null, projection_events: [] };
    if (cmd === "load_session_graph_artifact_cmd") return null;
    return captureBackendReply(cmd, args) ?? null;
  };
  mockedInvoke.mockImplementation(backend);
  return backend;
}

describe("SessionsBrowser: the just-stopped session's resident data", () => {
  beforeEach(async () => {
    mockedInvoke.mockReset();
    localStorage.clear();
    useReviewStore.getState().close();
    await i18n.changeLanguage("en");
    mockBackend();
  });

  afterEach(() => {
    useAudioGraphStore.setState({
      sessions: [],
      isCapturing: false,
      captureStatus: "idle",
      pipelineStatus: NO_PIPELINE_STATUS,
      isTranscribing: false,
      selectedSourceIds: [],
      captureStartTime: null,
      transcriptSegments: [],
      loadedSessionId: null,
      pendingFinalizingSession: null,
      samplePreviewActive: false,
    });
  });

  it("keeps showing B's resident Notes, Timeline and Graph, and the summary action, when Stop resolves B and the row is later indexed, issuing no load", async () => {
    // B runs in the backend, in session `session-b`.
    resetCaptureBackend("session-b");
    captureBackendReply("start_capture", {
      id: { epoch: 1, seq: 1 },
      sources: [],
    });
    useAudioGraphStore.setState({
      sessions: [],
      sessionsLoading: false,
      isCapturing: true,
      captureStatus: "running",
      // B, live: the snapshot names its session, which the Stop routes to.
      pipelineStatus: {
        ...NO_PIPELINE_STATUS,
        revision: 0,
        capture_state: {
          id: { epoch: 1, seq: 1 },
          phase: "running",
          committed: true,
        },
        session: { id: "session-b", epoch: 0 },
      },
      isTranscribing: true,
      selectedSourceIds: ["system-default"],
      captureStartTime: Date.now(),
      loadedSessionId: null,
      transcriptSegments: [segment("b-1", B_TEXT)],
    });
    render(
      <>
        <NowStrip />
        <SessionsBrowser />
      </>,
    );

    // A real Stop that resolves B's id: nav routes to B, B's row is optimistic.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    });
    await waitFor(() =>
      expect(useAudioGraphStore.getState().nav.sessionId).toBe("session-b"),
    );
    const row = await screen.findByTestId("session-session-b");
    expect(row).toHaveTextContent(/finalizing/i);
    expect(useAudioGraphStore.getState().pendingFinalizingSession?.id).toBe(
      "session-b",
    );

    const lenses = [/^notes$/i, /^timeline$/i, /^graph$/i];
    for (const lens of lenses) {
      fireEvent.click(screen.getByRole("tab", { name: lens }));
      await expectResident();
    }
    expect(moreActions()).not.toBeNull();

    // The sessions list refreshes: B's row is no longer optimistic.
    act(() => {
      useAudioGraphStore.setState({ sessions: [SESSION_B] });
    });
    await waitFor(() =>
      expect(screen.getByTestId("session-session-b")).not.toHaveTextContent(
        /finalizing/i,
      ),
    );
    for (const lens of lenses) {
      fireEvent.click(screen.getByRole("tab", { name: lens }));
      await expectResident();
    }
    // The summary stays offered, and nothing was loaded by the transition.
    expect(moreActions()).not.toBeNull();
    expect(loadSessionIds()).toEqual([]);
    expect(mockedInvoke).not.toHaveBeenCalledWith("synthesize_notes");
  });

  it("refreshes the resident Graph notice on Stop settlement and clears it on Start", async () => {
    resetCaptureBackend(SESSION_B.id);
    useAudioGraphStore.setState({
      captureAttach: "ready",
      captureEpoch: 1,
      selectedSourceIds: ["system-default"],
      pipelineStatus: NO_PIPELINE_STATUS,
      sessions: [],
    });
    let settled = false;
    const backend = mockBackend();
    const readGraph = vi.fn(() => ({
      nodes: [],
      edges: [],
      transcript_coverage: settled ? "behind_transcript" : null,
    }));
    mockedInvoke.mockImplementation((cmd, args) =>
      cmd === "load_session_graph_artifact_cmd"
        ? Promise.resolve(readGraph())
        : backend(cmd, args),
    );
    const store = useAudioGraphStore.getState;
    store().setPipelineStatus(
      snapshot({ session: { id: SESSION_B.id, epoch: 0 } }),
    );
    expect(await store().startCapture()).not.toBeNull();
    expect(store().captureStatus).toBe("running");
    await store().stopCapture();
    expect(store().pendingFinalizingSession?.id).toBe(SESSION_B.id);
    expect(store().nav).toEqual({
      dest: "sessions",
      sessionId: SESSION_B.id,
      lens: "notes",
    });
    render(<SessionsBrowser />);
    const notice = i18n.t("sessions.review.projectionBehindTranscript");
    const selectLens = async (name: string) => {
      await act(async () => {
        fireEvent.click(screen.getByRole("tab", { name }));
      });
    };
    expect(screen.queryByText(notice)).toBeNull();
    await selectLens("Graph");
    expect(screen.queryByText(notice)).toBeNull();
    // The landing can be visible before the scheduler publishes its running
    // stages. Replace that clean first read only once both stages have settled.
    const stages = (notesRunning: boolean, graphRunning: boolean) => {
      store().setPipelineStatus({
        ...store().pipelineStatus,
        revision: snapshot().revision,
        entity_extraction: notesRunning
          ? { type: "Running", processed_count: 0 }
          : { type: "Idle" },
        graph: graphRunning
          ? { type: "Running", processed_count: 0 }
          : { type: "Idle" },
      });
    };
    await act(async () => {
      stages(true, true);
      stages(true, false);
    });
    expect(screen.queryByText(notice)).toBeNull();
    expect(readGraph).toHaveBeenCalledTimes(1);
    await act(async () => {
      settled = true;
      stages(false, false);
    });
    expect(
      within(screen.getByRole("tabpanel")).getByText(notice),
    ).toHaveAttribute("role", "status");
    expect(readGraph).toHaveBeenCalledTimes(2);
    await selectLens("Notes");
    expect(screen.queryByText(notice)).toBeNull();
    expect(mockedInvoke).toHaveBeenCalledWith(
      "load_session_notes_artifacts_cmd",
      { sessionId: SESSION_B.id },
    );
    expect(moreActions()).not.toBeNull();
    expect(loadSessionIds()).toEqual([]);
    await selectLens("Graph");
    expect(screen.getByText(notice)).toBeVisible();
    await act(async () => {
      await store().startCapture();
    });
    expect(store().isCapturing).toBe(true);
    expect(store().pendingFinalizingSession).toBeNull();
    expect(screen.queryByText(notice)).toBeNull();
  });

  it.each([
    "clean",
    "in flight",
  ] as const)("recovers a missed Running snapshot when the previous read is %s", async (firstAnswer) => {
    const applyStatus = useAudioGraphStore.getState().setPipelineStatus;
    const idle = snapshot({ session: { id: SESSION_B.id, epoch: 0 } });
    applyStatus(idle);
    seedJustStoppedB([SESSION_B]);
    const first = deferred<unknown>();
    mockedInvoke.mockReturnValueOnce(first.promise).mockResolvedValue({
      nodes: [],
      edges: [],
      transcript_coverage: "behind_transcript",
    });
    render(<ResidentProjectionNotice kind="graph" sessionId={SESSION_B.id} />);
    if (firstAnswer === "clean") {
      await act(async () => first.resolve(null));
    }
    act(() => {
      for (let i = 0; i < 3; i++) applyStatus({ ...idle });
    });
    expect(screen.queryByRole("status")).toBeNull();
    expect(mockedInvoke).toHaveBeenCalledTimes(1);

    // The final revision arrives without the intervening Running snapshot.
    await act(async () => {
      applyStatus({ ...idle, revision: idle.revision + 2 });
    });
    const notice = i18n.t("sessions.review.projectionBehindTranscript");
    expect(screen.getByRole("status")).toHaveTextContent(notice);
    if (firstAnswer === "in flight") {
      await act(async () => first.resolve(null));
    }
    await act(async () => {
      for (let i = 3; i <= 5; i++) {
        applyStatus({ ...idle, revision: idle.revision + i });
      }
    });
    expect(screen.getByRole("status")).toHaveTextContent(notice);
    expect(mockedInvoke).toHaveBeenCalledTimes(2);
  });

  it("discards a late saved notice when the next session becomes resident", async () => {
    seedJustStoppedB([SESSION_A, SESSION_B]);
    const oldRead = deferred<unknown>();
    const newRead = deferred<unknown>();
    mockedInvoke.mockImplementation(async (_cmd, args) =>
      sessionIdOf(args) === SESSION_B.id ? oldRead.promise : newRead.promise,
    );
    const pane = render(
      <ResidentProjectionNotice kind="notes" sessionId={SESSION_B.id} />,
    );
    expect(mockedInvoke).toHaveBeenCalledWith(
      "load_session_notes_artifacts_cmd",
      { sessionId: SESSION_B.id },
    );
    act(() => {
      useAudioGraphStore.setState({
        pendingFinalizingSession: { ...SESSION_A, optimistic: true },
      });
      pane.rerender(
        <ResidentProjectionNotice kind="notes" sessionId={SESSION_A.id} />,
      );
    });
    await act(async () =>
      newRead.resolve({
        notes: {
          basis_unavailable: { first_sequence: 1, last_sequence: 1 },
          projection_recovery: "recompute_required",
        },
        projection_events: [],
      }),
    );
    const current = [
      i18n.t("sessions.review.projectionBasisUnavailable"),
      i18n.t("sessions.review.projectionGap"),
    ].join(" ");
    expect(screen.getByRole("status")).toHaveTextContent(current);
    await act(async () =>
      oldRead.resolve({
        notes: { transcript_coverage: "behind_transcript" },
        projection_events: [],
      }),
    );
    expect(screen.getByRole("status")).toHaveTextContent(current);
    expect(
      screen.queryByText(i18n.t("sessions.review.projectionBehindTranscript")),
    ).toBeNull();
  });

  it("keeps the resident pane available when its saved notice cannot be read", async () => {
    seedJustStoppedB([SESSION_B]);
    const failed = deferred<unknown>();
    const backend = mockBackend();
    mockedInvoke.mockImplementation((cmd, args) =>
      cmd === "load_session_notes_artifacts_cmd"
        ? failed.promise
        : backend(cmd, args),
    );
    render(<SessionsBrowser />);
    expect(mockedInvoke).toHaveBeenCalledWith(
      "load_session_notes_artifacts_cmd",
      { sessionId: SESSION_B.id },
    );
    await act(async () => failed.reject(new Error("unreadable-fixture")));
    await expectResident();
    expect(moreActions()).not.toBeNull();
    expect(screen.queryByText(/unreadable-fixture/)).toBeNull();
    expect(loadSessionIds()).toEqual([]);
  });

  it.each([
    "before",
    "after",
  ] as const)("keeps Transcript selected when the pointer is released %s the row load finishes", async (timing) => {
    seedJustStoppedB([SESSION_B]);
    const user = userEvent.setup();
    const rowLoad = deferred<LoadedSession>();
    const reviewLoad = deferred<LoadedSession>();
    const snapshot: LoadedSession = {
      transcript: [],
      transcript_events: [],
      graph: useAudioGraphStore.getInitialState().graphSnapshot,
    };
    mockBackend(
      vi
        .fn()
        .mockReturnValueOnce(rowLoad.promise)
        .mockReturnValue(reviewLoad.promise),
    );
    render(<SessionsBrowser />);
    fireEvent.click(await screen.findByTestId("session-select-session-b"));
    expect(loadSessionIds()).toEqual([SESSION_B.id]);

    const tab = () => screen.getByRole("tab", { name: /^transcript$/i });
    const pointer = (keys: string) =>
      act(async () => user.pointer({ keys, target: tab() }));
    await pointer("[MouseLeft>]");
    if (timing === "before") {
      await pointer("[/MouseLeft]");
      expect(tab()).toHaveAttribute("aria-selected", "true");
    }
    await act(async () => rowLoad.resolve(snapshot));
    expect(loadSessionIds()).toEqual([SESSION_B.id, SESSION_B.id]);
    if (timing === "after") {
      await pointer("[/MouseLeft]");
    }
    expect(screen.getByRole("tabpanel")).toHaveTextContent(
      i18n.t("sessions.review.loading"),
    );
    await act(async () => reviewLoad.resolve(snapshot));
    expect(tab()).toHaveAttribute("aria-selected", "true");
    expect(document.getElementById("sessions-lens-panel-transcript")).toBe(
      screen.getByRole("tabpanel"),
    );
    expect(screen.getByRole("tabpanel")).toHaveTextContent(
      i18n.t("sessions.review.emptyTranscript"),
    );
  });

  it("selecting A loads A (clearing the slot), and returning to B loads B through the ordinary click path", async () => {
    seedJustStoppedB([SESSION_A, SESSION_B]);
    render(<SessionsBrowser />);
    await screen.findByTestId("session-session-b");
    await expectResident();
    expect(moreActions()).not.toBeNull();

    fireEvent.click(screen.getByTestId("session-select-session-a"));
    await waitFor(() =>
      expect(useAudioGraphStore.getState().loadedSessionId).toBe("session-a"),
    );
    expect(new Set(loadSessionIds())).toEqual(new Set(["session-a"]));
    expect(useAudioGraphStore.getState().pendingFinalizingSession).toBeNull();
    // A is loaded: its lenses show, but the summary (backend buffers) is not
    // offered for a loaded historical session.
    await expectResident();
    expect(moreActions()).toBeNull();

    fireEvent.click(screen.getByTestId("session-select-session-b"));
    await waitFor(() =>
      expect(useAudioGraphStore.getState().loadedSessionId).toBe("session-b"),
    );
    expect(new Set(loadSessionIds())).toEqual(
      new Set(["session-a", "session-b"]),
    );
    expect(moreActions()).toBeNull();
  });

  // The real-session kit relies on this order and on `data-review-session-id`
  // (docs/ops/real-session-runbook.md, driver step 8).
  it("selecting the indexed just-stopped row replaces its resident transcript with a Review pane, which loads before it shows rows", async () => {
    const rowsLoad = deferred<LoadedSession>();
    const paneLoad = deferred<LoadedSession>();
    const loads = [rowsLoad, paneLoad];
    mockBackend(() => {
      const next = loads.shift();
      if (!next) throw new Error("unexpected load_session");
      return next.promise;
    });
    seedJustStoppedB([SESSION_B]);
    render(<SessionsBrowser />);
    const select = await screen.findByTestId("session-select-session-b");
    const panel = () => screen.getByRole("tabpanel");
    const rows = () => panel().querySelectorAll("[data-segment-id]").length;
    const reviewPane = () => panel().querySelector("[data-review-session-id]");

    fireEvent.click(select);
    fireEvent.click(screen.getByRole("tab", { name: /^transcript$/i }));
    // While the row's load runs, the lens still shows the resident rows.
    expect(rows()).toBe(1);
    expect(reviewPane()).toBeNull();

    const stored = loadedSession("session-b-1", "text of session-b", "Alice");
    await act(async () => rowsLoad.resolve(stored));
    // The load swaps in the Review pane, which reads the session again.
    expect(reviewPane()).not.toBeNull();
    expect(rows()).toBe(0);
    expect(panel()).toHaveTextContent(i18n.t("sessions.review.loading"));

    await act(async () => paneLoad.resolve(stored));
    expect(rows()).toBe(1);
    expect(panel()).toHaveTextContent("text of session-b");
  });

  it("shows B's own data from Review after a sample preview is entered and left, never the sample's or an empty resident view", async () => {
    seedJustStoppedB([SESSION_B]);
    render(<SessionsBrowser />);
    await screen.findByTestId("session-session-b");
    await expectResident();

    act(() => {
      useAudioGraphStore.getState().loadSampleSessionPreview("en");
    });
    expect(useAudioGraphStore.getState().pendingFinalizingSession).toBeNull();
    // Sample preview is not B's row.
    expect(
      screen.queryByRole("heading", { name: "Session B" }),
    ).not.toBeInTheDocument();

    act(() => {
      useAudioGraphStore.getState().clearTranscript();
    });
    expect(useAudioGraphStore.getState().samplePreviewActive).toBe(false);
    await screen.findByRole("heading", { name: "Session B" });
    await expectReviewOwnData();
    expect(moreActions()).toBeNull();
    expect(mockedInvoke).toHaveBeenCalledWith("load_session", {
      sessionId: "session-b",
    });
  });

  it("shows B's own data from Review after New session resets the view, with the summary withheld", async () => {
    seedJustStoppedB([SESSION_B]);
    render(<SessionsBrowser />);
    await screen.findByTestId("session-session-b");
    await expectResident();
    expect(moreActions()).not.toBeNull();

    // TokenUsagePanel's "New session": `new_session_cmd`, then this action.
    act(() => {
      useAudioGraphStore.getState().resetSessionView();
    });

    await expectReviewOwnData();
    expect(moreActions()).toBeNull();
    expect(mockedInvoke).not.toHaveBeenCalledWith("synthesize_notes");
  });
});
