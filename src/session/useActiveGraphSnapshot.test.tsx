import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { invoke } from "@tauri-apps/api/core";
import {
  act,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useAudioGraphStore } from "../store";
import type { GraphSnapshot, MaterializedGraph } from "../types";
import { diarizationSpan } from "./reviewTestUtils";
import {
  GRAPH_VIEW_READ_INTERVAL_MS,
  useActiveGraphSnapshot,
} from "./useActiveGraphSnapshot";

const EMPTY_SNAPSHOT: GraphSnapshot = {
  nodes: [],
  links: [],
  stats: { total_nodes: 0, total_edges: 0, total_episodes: 0 },
};

function snapshot(overrides: Partial<GraphSnapshot> = {}): GraphSnapshot {
  return { ...EMPTY_SNAPSHOT, ...overrides };
}

function materializedGraph(
  overrides: Partial<MaterializedGraph> = {},
): MaterializedGraph {
  return {
    schema_version: 1,
    session_id: "s1",
    last_sequence: 1,
    nodes: [],
    edges: [],
    ...overrides,
  };
}

/** A minimal harness rendering the hook's output as text, so this file can
 * assert behavior via `@testing-library/react` without needing a full
 * consumer component. */
function Harness() {
  const { snapshot: view } = useActiveGraphSnapshot();
  return (
    <div>
      <span data-testid="nodes">{view.nodes.length}</span>
      <span data-testid="edges">{view.links.length}</span>
      <span data-testid="node-ids">
        {view.nodes.map((node) => node.id).join(",")}
      </span>
    </div>
  );
}

describe("useActiveGraphSnapshot — fallback order (ticket W7)", () => {
  beforeEach(() => {
    useAudioGraphStore.setState({
      materializedProjectionGraph: null,
      graphSnapshot: EMPTY_SNAPSHOT,
    });
  });

  it("falls back to legacy graphSnapshot when materializedProjectionGraph is null", () => {
    useAudioGraphStore.setState({
      graphSnapshot: snapshot({
        nodes: [
          {
            id: "n1",
            name: "Legacy Node",
            entity_type: "person",
            val: 1,
            color: "#000",
            first_seen: 0,
            last_seen: 0,
            mention_count: 1,
          },
        ],
      }),
    });
    render(<Harness />);
    expect(screen.getByTestId("nodes")).toHaveTextContent("1");
  });

  it("prefers the materialized projection graph over the legacy snapshot when both are present", () => {
    useAudioGraphStore.setState({
      graphSnapshot: snapshot({
        nodes: [
          {
            id: "legacy",
            name: "Legacy",
            entity_type: "person",
            val: 1,
            color: "#000",
            first_seen: 0,
            last_seen: 0,
            mention_count: 1,
          },
        ],
      }),
      materializedProjectionGraph: materializedGraph({
        nodes: [
          {
            id: "m1",
            name: "Materialized",
            entity_type: "person",
            confidence: 1,
            valid_from_ms: 0,
            updated_by_sequence: 1,
            updated_at_ms: 0,
            basis: null,
            provenance: null,
          },
        ],
      }),
    });
    render(<Harness />);
    // Exactly one node — the materialized one, not the union of both. A
    // mutation swapping the fallback's operand order (always-legacy) would
    // ALSO leave the count at 1 here (both fixtures have exactly one node),
    // so pin the WINNING node's id too — this is what actually proves
    // materialized won, not legacy.
    expect(screen.getByTestId("nodes")).toHaveTextContent("1");
    expect(screen.getByTestId("node-ids")).toHaveTextContent("m1");
  });

  it("an accepted delete that empties the materialized graph renders empty, never falling through to a stale legacy snapshot", () => {
    useAudioGraphStore.setState({
      graphSnapshot: snapshot({
        nodes: [
          {
            id: "stale-legacy",
            name: "Stale",
            entity_type: "person",
            val: 1,
            color: "#000",
            first_seen: 0,
            last_seen: 0,
            mention_count: 1,
          },
        ],
      }),
      materializedProjectionGraph: materializedGraph({ nodes: [] }),
    });
    render(<Harness />);
    expect(screen.getByTestId("nodes")).toHaveTextContent("0");
  });
});

/**
 * `react-force-graph` mutates each node object IN PLACE with its live
 * simulation state (x/y/vx/vy/fx/fy) — `store/index.ts`'s `setGraphSnapshot`
 * doc comment explains the hazard in full: a fresh object per update reheats
 * the whole D3 layout. `materializedGraphToSnapshot` has no memory of its
 * own, so this hook must be the one preserving node object identity across
 * re-derivations for any id that survives from one call to the next.
 */
describe("useActiveGraphSnapshot — node object identity across re-derivations (reheat guard)", () => {
  beforeEach(() => {
    useAudioGraphStore.setState({
      materializedProjectionGraph: null,
      graphSnapshot: EMPTY_SNAPSHOT,
    });
  });

  it("reuses the same node object across two materialized re-derivations for an unchanged id", () => {
    useAudioGraphStore.setState({
      materializedProjectionGraph: materializedGraph({
        last_sequence: 1,
        nodes: [
          {
            id: "m1",
            name: "Materialized",
            entity_type: "person",
            confidence: 1,
            valid_from_ms: 0,
            updated_by_sequence: 1,
            updated_at_ms: 0,
            basis: null,
            provenance: null,
          },
        ],
      }),
    });
    const { result, rerender } = renderHook(() => useActiveGraphSnapshot());
    const firstNode = result.current.snapshot.nodes[0];
    expect(firstNode).toBeDefined();
    // A live simulation would have stamped these onto the object; a fresh
    // object per render silently drops them.
    (firstNode as unknown as { x: number; y: number }).x = 42;
    (firstNode as unknown as { x: number; y: number }).y = 7;

    // A second accepted patch that folds onto the SAME materialized graph
    // (a new object, per `applyProjectionGraphPatch`'s spread-and-clone),
    // updating this node's data but not removing it.
    useAudioGraphStore.setState({
      materializedProjectionGraph: materializedGraph({
        last_sequence: 2,
        nodes: [
          {
            id: "m1",
            name: "Materialized (renamed)",
            entity_type: "person",
            confidence: 1,
            valid_from_ms: 0,
            updated_by_sequence: 2,
            updated_at_ms: 5,
            basis: null,
            provenance: null,
          },
        ],
      }),
    });
    rerender();

    const secondNode = result.current.snapshot.nodes[0];
    expect(secondNode).toBe(firstNode); // same object identity, not just equal
    expect((secondNode as unknown as { x: number }).x).toBe(42); // sim state survived
    expect(secondNode.name).toBe("Materialized (renamed)"); // data still refreshed
  });

  it("drops a removed node from the identity cache instead of resurrecting stale simulation state", () => {
    useAudioGraphStore.setState({
      materializedProjectionGraph: materializedGraph({
        last_sequence: 1,
        nodes: [
          {
            id: "gone",
            name: "Gone",
            entity_type: "person",
            confidence: 1,
            valid_from_ms: 0,
            updated_by_sequence: 1,
            updated_at_ms: 0,
            basis: null,
            provenance: null,
          },
        ],
      }),
    });
    const { result, rerender } = renderHook(() => useActiveGraphSnapshot());
    expect(result.current.snapshot.nodes).toHaveLength(1);

    useAudioGraphStore.setState({
      materializedProjectionGraph: materializedGraph({
        last_sequence: 2,
        nodes: [],
      }),
    });
    rerender();
    expect(result.current.snapshot.nodes).toHaveLength(0);

    // A later patch re-introduces a DIFFERENT node under a coincidentally
    // reused id ("gone" could be reissued by a merge/split); it must not
    // come back carrying the previous node's stale simulation-state object.
    useAudioGraphStore.setState({
      materializedProjectionGraph: materializedGraph({
        last_sequence: 3,
        nodes: [
          {
            id: "gone",
            name: "Reincarnated",
            entity_type: "person",
            confidence: 1,
            valid_from_ms: 0,
            updated_by_sequence: 3,
            updated_at_ms: 10,
            basis: null,
            provenance: null,
          },
        ],
      }),
    });
    rerender();
    expect(result.current.snapshot.nodes[0]?.name).toBe("Reincarnated");
  });
});

/**
 * Durable source-text contract, same style `layout.bento.contract.test.ts`
 * established for CSS: grep every `.ts`/`.tsx` source file OTHER than this
 * hook's own module for the literal fallback expression. Migration is only
 * real if no second copy survives — a component that re-derives the same
 * `?? ` fallback locally would silently drift the moment one copy changes
 * and the other doesn't (exactly the risk this ticket's selector exists to
 * remove).
 *
 * `store/index.ts`'s `loadSession` is a DISCLOSED, deliberate exception,
 * not a gap this test missed: it collapses a `LoadedSession` RPC payload's
 * OWN `materialized_graph`/`graph` fields (session-hydration data, a
 * completely different pair of values from the live `state.
 * materializedProjectionGraph`/`state.graphSnapshot` this ticket's three
 * render-time consumers read) into the store's `graphSnapshot` field once,
 * at load time — and a plain store action cannot call a React hook anyway.
 * `LiveGraphStrip`/`KnowledgeGraphViewer` still read the resulting
 * `graphSnapshot` back through THIS hook afterward, so no live consumer
 * ever computes the fallback a second way.
 */
describe("useActiveGraphSnapshot — no remaining inline duplicates of the fallback rule", () => {
  it("is the ONLY place `materializedGraphToSnapshot(...) ?? graphSnapshot`-shaped fallback logic appears in src/, aside from the disclosed store/index.ts loadSession hydration exception", () => {
    const offenders: string[] = [];
    const pattern = /materializedGraphToSnapshot\([^)]*\)\s*\?\?/;
    const disclosedExceptions = [join("src", "store", "index.ts")];

    function walk(dir: string) {
      for (const entry of readdirSync(dir, { withFileTypes: true })) {
        if (entry.name === "node_modules") continue;
        const full = join(dir, entry.name);
        if (entry.isDirectory()) {
          walk(full);
          continue;
        }
        if (!/\.(ts|tsx)$/.test(entry.name)) continue;
        if (full.endsWith("useActiveGraphSnapshot.ts")) continue;
        if (disclosedExceptions.includes(full)) continue;
        if (/\.test\.tsx?$/.test(entry.name)) continue; // test fixtures may reference the pattern in prose/comments
        const text = readFileSync(full, "utf8");
        if (pattern.test(text)) offenders.push(full);
      }
    }
    walk("src");

    expect(
      offenders,
      `found a duplicate inline fallback outside useActiveGraphSnapshot.ts: ${offenders.join(", ")}`,
    ).toEqual([]);
  });
});

/** A read that a speaker revision asked for waits out the interval first. */
const AFTER_INTERVAL = { timeout: 4000 };

const TIED = {
  id: "tied",
  name: "Stored name",
  entity_type: "person",
  confidence: 1,
  valid_from_ms: 0,
  updated_by_sequence: 1,
  updated_at_ms: 0,
  basis: null,
  provenance: null,
  speaker_origin: {
    provider: "deepgram",
    timeline_id: "fixture",
    speaker_id: "1",
  },
};

function graphViewReads(): number {
  return vi
    .mocked(invoke)
    .mock.calls.filter(([command]) => command === "read_live_graph_view")
    .length;
}

describe("speaker-resolved live graph", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.mocked(invoke).mockReset();
  });
  it("refreshes the display on revisions without replacing the patch reducer", async () => {
    const node = {
      id: "tied",
      name: "Stored name",
      entity_type: "person",
      confidence: 1,
      valid_from_ms: 0,
      updated_by_sequence: 1,
      updated_at_ms: 0,
      basis: null,
      provenance: null,
      speaker_origin: {
        provider: "deepgram",
        timeline_id: "fixture",
        speaker_id: "1",
      },
    };
    const stored = materializedGraph({ nodes: [node] });
    const mock = vi.mocked(invoke);
    mock.mockResolvedValueOnce({
      ...stored,
      nodes: [{ ...node, name: "Speaker 1" }],
    });
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    await waitFor(() =>
      expect(result.current.snapshot.nodes[0]?.name).toBe("Speaker 1"),
    );
    mock.mockResolvedValueOnce({
      ...stored,
      nodes: [{ ...node, name: "Name A" }],
    });
    act(() =>
      useAudioGraphStore.setState({
        diarizationSpanRevisions: [diarizationSpan("fixture", "1", "Name A")],
      }),
    );
    await waitFor(
      () => expect(result.current.snapshot.nodes[0]?.name).toBe("Name A"),
      AFTER_INTERVAL,
    );
    expect(useAudioGraphStore.getState().materializedProjectionGraph).toBe(
      stored,
    );
    expect(stored.nodes[0]?.name).toBe("Stored name");
  });
  it("reads once for a burst of revisions, after the interval", async () => {
    vi.useFakeTimers();
    const stored = materializedGraph({ nodes: [TIED] });
    const mock = vi.mocked(invoke);
    mock.mockImplementation(async () => ({
      ...stored,
      nodes: [{ ...TIED, name: "Speaker 1" }],
    }));
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    renderHook(() => useActiveGraphSnapshot());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(graphViewReads()).toBe(1);
    for (const label of ["Name A", "Name B", "Name C"]) {
      act(() =>
        useAudioGraphStore.setState({
          diarizationSpanRevisions: [diarizationSpan("fixture", "1", label)],
        }),
      );
    }
    expect(graphViewReads()).toBe(1);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(GRAPH_VIEW_READ_INTERVAL_MS);
    });
    expect(graphViewReads()).toBe(2);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(GRAPH_VIEW_READ_INTERVAL_MS * 4);
    });
    expect(graphViewReads()).toBe(2);
  });
  it("keeps the shown graph object when a reply shows the same thing", async () => {
    vi.useFakeTimers();
    const stored = materializedGraph({ nodes: [TIED] });
    const mock = vi.mocked(invoke);
    let shown = "Speaker 1";
    mock.mockImplementation(async () => ({
      ...stored,
      nodes: [{ ...TIED, name: shown }],
    }));
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const first = result.current.materialized;
    expect(first?.nodes[0]?.name).toBe("Speaker 1");
    act(() =>
      useAudioGraphStore.setState({
        diarizationSpanRevisions: [diarizationSpan("fixture", "1", "one")],
      }),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(GRAPH_VIEW_READ_INTERVAL_MS);
    });
    expect(graphViewReads()).toBe(2);
    expect(result.current.materialized).toBe(first);
    shown = "Name A";
    act(() =>
      useAudioGraphStore.setState({
        diarizationSpanRevisions: [diarizationSpan("fixture", "1", "two")],
      }),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(GRAPH_VIEW_READ_INTERVAL_MS);
    });
    expect(result.current.materialized?.nodes[0]?.name).toBe("Name A");
  });
  it("reads a new patch at once", async () => {
    vi.useFakeTimers();
    let stored = materializedGraph({ nodes: [TIED] });
    const mock = vi.mocked(invoke);
    mock.mockImplementation(async () => stored);
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(graphViewReads()).toBe(1);
    stored = materializedGraph({
      last_sequence: 2,
      nodes: [TIED, { ...TIED, id: "topic", speaker_origin: undefined }],
    });
    act(() =>
      useAudioGraphStore.setState({ materializedProjectionGraph: stored }),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(graphViewReads()).toBe(2);
    expect(result.current.materialized?.last_sequence).toBe(2);
  });
  it("reads a patch that arrived during a read as soon as that read ends", async () => {
    vi.useFakeTimers();
    const first = materializedGraph({ nodes: [TIED] });
    const next = materializedGraph({
      last_sequence: 2,
      nodes: [TIED, { ...TIED, id: "topic", speaker_origin: undefined }],
    });
    let release: (view: MaterializedGraph) => void = () => {};
    const mock = vi.mocked(invoke);
    mock.mockImplementation(async () => next);
    mock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: first,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    expect(graphViewReads()).toBe(1);
    act(() =>
      useAudioGraphStore.setState({ materializedProjectionGraph: next }),
    );
    expect(graphViewReads()).toBe(1);
    // No time passes: the queued read must not wait out the interval.
    await act(async () => {
      release(first);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(graphViewReads()).toBe(2);
    expect(result.current.materialized?.last_sequence).toBe(2);
  });
  it("shows a new patch from the stored graph when its read fails", async () => {
    vi.useFakeTimers();
    const first = materializedGraph({ nodes: [TIED] });
    const next = materializedGraph({
      last_sequence: 2,
      nodes: [TIED, { ...TIED, id: "topic", speaker_origin: undefined }],
    });
    let fail: (reason: unknown) => void = () => {};
    const mock = vi.mocked(invoke);
    mock.mockImplementationOnce(async () => ({
      ...first,
      nodes: [{ ...TIED, name: "Speaker 1" }],
    }));
    mock.mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          fail = reject;
        }),
    );
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: first,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.materialized?.nodes[0]?.name).toBe("Speaker 1");
    act(() =>
      useAudioGraphStore.setState({ materializedProjectionGraph: next }),
    );
    // While the patch's read is on its way the held view stays.
    expect(graphViewReads()).toBe(2);
    expect(result.current.materialized?.last_sequence).toBe(1);
    await act(async () => {
      fail(new Error("busy"));
      await vi.advanceTimersByTimeAsync(0);
    });
    // It failed: the patch is shown from the stored graph, not hidden.
    expect(result.current.materialized).toBe(next);
  });
  it("shows the stored graph while a read is pending and when it fails", async () => {
    const stored = materializedGraph({ nodes: [TIED] });
    let fail: (reason: unknown) => void = () => {};
    vi.mocked(invoke).mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          fail = reject;
        }),
    );
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    expect(result.current.snapshot.nodes.map((n) => n.name)).toEqual([
      "Stored name",
    ]);
    await act(async () => {
      fail(new Error("refused"));
      await Promise.resolve();
    });
    expect(result.current.snapshot.nodes.map((n) => n.name)).toEqual([
      "Stored name",
    ]);
  });
  it("keeps surviving view keys across a link and unlink with no patch", async () => {
    const first = {
      id: "a",
      name: "Speaker 1",
      entity_type: "person",
      confidence: 1,
      valid_from_ms: 0,
      updated_by_sequence: 1,
      updated_at_ms: 0,
      basis: null,
      provenance: null,
      speaker_origin: {
        provider: "deepgram",
        timeline_id: "fixture",
        speaker_id: "1",
      },
    };
    const second = {
      ...first,
      id: "b",
      name: "Name B",
      speaker_origin: { ...first.speaker_origin, speaker_id: "2" },
    };
    const topic = {
      ...first,
      id: "topic",
      name: "Topic",
      entity_type: "topic",
      speaker_origin: undefined,
    };
    const edge = {
      id: "first",
      source: "a",
      target: "topic",
      relation_type: "discusses",
      weight: 1,
      confidence: 1,
      valid_from_ms: 0,
      updated_by_sequence: 1,
      updated_at_ms: 0,
      basis: null,
      provenance: null,
    };
    const stored = materializedGraph({
      nodes: [first, second, topic],
      edges: [edge, { ...edge, id: "second", source: "b" }],
    });
    const mock = vi.mocked(invoke);
    mock.mockResolvedValueOnce(stored);
    useAudioGraphStore.setState({
      loadedSessionId: null,
      materializedProjectionGraph: stored,
      diarizationSpanRevisions: [],
      graphSnapshot: EMPTY_SNAPSHOT,
    });
    const { result } = renderHook(() => useActiveGraphSnapshot());
    await waitFor(() =>
      expect(result.current.snapshot.nodes.map((n) => n.id)).toEqual([
        "a",
        "b",
        "topic",
      ]),
    );
    mock.mockResolvedValueOnce({
      ...stored,
      nodes: [second, topic],
      edges: [{ ...edge, source: "b" }],
    });
    act(() =>
      useAudioGraphStore.setState({
        diarizationSpanRevisions: [diarizationSpan("fixture", "1", "Name B")],
      }),
    );
    await waitFor(
      () =>
        expect(result.current.snapshot.nodes.map((n) => n.id)).toEqual([
          "b",
          "topic",
        ]),
      AFTER_INTERVAL,
    );
    expect(result.current.snapshot.links.map((e) => e.id)).toEqual(["first"]);
    mock.mockResolvedValueOnce(stored);
    act(() =>
      useAudioGraphStore.setState({
        diarizationSpanRevisions: [
          diarizationSpan("fixture", "1", "Speaker 1"),
        ],
      }),
    );
    await waitFor(
      () =>
        expect(result.current.snapshot.nodes.map((n) => n.id)).toEqual([
          "a",
          "b",
          "topic",
        ]),
      AFTER_INTERVAL,
    );
    expect(result.current.snapshot.links.map((e) => e.id)).toEqual([
      "first",
      "second",
    ]);
    expect(useAudioGraphStore.getState().materializedProjectionGraph).toBe(
      stored,
    );
  });
});
