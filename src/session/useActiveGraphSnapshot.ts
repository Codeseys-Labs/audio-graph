/**
 * `useActiveGraphSnapshot` — the ONE shared graph-view selector (ticket W7,
 * synthesis audio-graph-a6b5). Before this ticket, the fallback rule
 * `materializedGraphToSnapshot(materializedProjectionGraph) ?? graphSnapshot`
 * was hand-written inline in TWO places (`KnowledgeGraphViewer.tsx` and the
 * now-deleted `GraphTilePlaceholder.tsx`) — both `useMemo`-wrapped, both
 * reading the identical two store fields. A design that needs a third
 * consumer (`LiveGraphStrip`, this ticket) is exactly the point where "two
 * copies" becomes "the two copies silently drift" — constraints.md's recon
 * already had to verify live that the two existing copies agreed. This hook
 * is the single seam every present and future consumer reads through;
 * `KnowledgeGraphViewer` migrates to it in this same ticket (see that file's
 * diff) so there is no second copy of the `??` fallback left anywhere in the
 * tree (`useActiveGraphSnapshot.test.tsx` pins that with a source-text
 * grep, the same durable-contract style `layout.bento.contract.test.ts`
 * established for CSS).
 *
 * Returns BOTH the merged display snapshot (what every consumer needs for
 * node/edge rendering) and the resolved `materialized` graph (what `graphFocus.ts`
 * needs for patch-recency: `MaterializedGraphNode.updated_by_sequence` has no
 * equivalent on the legacy `GraphNode` snapshot type — design-b's synthesis
 * §1.4 finding — so a recency-aware caller needs the untranslated
 * materialized shape, not just the snapshot).
 */
import { invoke } from "@tauri-apps/api/core";
import { useEffect, useMemo, useRef, useState } from "react";
import { useAudioGraphStore } from "../store";
import type { GraphNode, GraphSnapshot, MaterializedGraph } from "../types";
import { materializedGraphToSnapshot } from "../utils/materializedGraph";
import { useReviewSessionId, useSessionView } from "./SessionViewProvider";

export interface ActiveGraphView {
  /** `materializedGraphToSnapshot(materialized) ?? snapshot` — the ONE
   * fallback rule, computed here and nowhere else. */
  snapshot: GraphSnapshot;
  /** The display materialized graph, when this session has one. `null` for a
   * legacy-only session (pre-projection-graph recordings) — callers that
   * need recency (`updated_by_sequence`) must treat `null` as "rank by
   * `GraphNode.last_seen` instead," never as "empty." */
  materialized: MaterializedGraph | null;
}

/** Least time between two reads that speaker revisions asked for. A reply
 * carries the whole graph, and the revision window changes several times a
 * second while someone speaks. A new patch is read at once. */
export const GRAPH_VIEW_READ_INTERVAL_MS = 500;

/** Whether two reads of one session's graph show the same thing. Between two
 * reads with one `last_sequence` no patch was applied, so only what the
 * resolution decides can differ: a node's name, which nodes the fold keeps,
 * and where an edge ends. */
function sameGraphView(a: MaterializedGraph, b: MaterializedGraph): boolean {
  const rest = (graph: MaterializedGraph) =>
    JSON.stringify({ ...graph, nodes: null, edges: null });
  return (
    a.last_sequence === b.last_sequence &&
    a.nodes.length === b.nodes.length &&
    a.edges.length === b.edges.length &&
    a.nodes.every((node, i) => {
      const other = b.nodes[i];
      return (
        node.id === other.id &&
        node.name === other.name &&
        node.valid_until_ms === other.valid_until_ms
      );
    }) &&
    a.edges.every((edge, i) => {
      const other = b.edges[i];
      return (
        edge.id === other.id &&
        edge.source === other.source &&
        edge.target === other.target &&
        edge.valid_until_ms === other.valid_until_ms
      );
    }) &&
    rest(a) === rest(b)
  );
}

/** Reads the resolved graph of one session, one read at a time. A request
 * made while a read runs, or sooner than the interval after the last read
 * began, becomes one later read, so the last request is never lost and a
 * burst of them costs one read. */
function createGraphViewReader(
  publish: (view: MaterializedGraph) => void,
  failed: () => void,
) {
  let sessionId: string | null = null;
  let running = false;
  let wanted = false;
  // Whether the read that is wanted was asked for at once. It is kept while
  // another read runs, so a patch that arrives then is read when that one
  // ends and does not wait out the interval.
  let urgent = false;
  let startedAt = Number.NEGATIVE_INFINITY;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const clearTimer = () => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
  const start = () => {
    const id = sessionId;
    if (id === null || !wanted || running) return;
    wanted = false;
    urgent = false;
    running = true;
    startedAt = Date.now();
    const done = (view: MaterializedGraph | null | undefined) => {
      running = false;
      // A reply for a session this reader has left is dropped.
      if (sessionId === id) {
        if (view?.session_id === id) publish(view);
        else failed();
      }
      if (wanted) schedule(false);
    };
    invoke<MaterializedGraph | null>("read_live_graph_view", {
      sessionId: id,
    }).then(done, () => done(undefined));
  };
  const schedule = (now: boolean) => {
    if (now) urgent = true;
    if (running) return;
    const wait = urgent
      ? 0
      : startedAt + GRAPH_VIEW_READ_INTERVAL_MS - Date.now();
    if (wait <= 0) {
      clearTimer();
      start();
    } else if (timer === null) {
      timer = setTimeout(() => {
        timer = null;
        start();
      }, wait);
    }
  };
  return {
    request(id: string, now: boolean) {
      const changed = id !== sessionId;
      sessionId = id;
      wanted = true;
      schedule(now || changed);
    },
    stop() {
      sessionId = null;
      wanted = false;
      urgent = false;
      clearTimer();
    },
  };
}

export function useActiveGraphSnapshot(): ActiveGraphView {
  // Both graph lanes come through the session view, so a Review subtree reads
  // its own session's graph and holds no subscription to the Live store.
  const { graphSnapshot, materializedProjectionGraph: stored } =
    useSessionView();
  const reviewSessionId = useReviewSessionId();
  const loadedSessionId = useAudioGraphStore((s) =>
    reviewSessionId === null ? s.loadedSessionId : null,
  );
  const needsResolution =
    reviewSessionId === null &&
    loadedSessionId === null &&
    stored?.nodes.some((node) => node.speaker_origin != null);
  // The bounded transcript window is only an invalidation signal. Rust owns
  // the complete speaker timeline and the unmodified graph reducer state.
  const revisions = useAudioGraphStore((s) =>
    needsResolution ? s.diarizationSpanRevisions : null,
  );
  const [resolved, setResolved] = useState<MaterializedGraph | null>(null);
  const readStored = useRef<MaterializedGraph | null>(null);
  const readerRef = useRef<ReturnType<typeof createGraphViewReader> | null>(
    null,
  );
  if (readerRef.current === null) {
    readerRef.current = createGraphViewReader(
      // A reply that shows what is already shown keeps the held object, so
      // the canvas is not handed a new graph for nothing.
      (view) =>
        setResolved((held) =>
          held !== null && sameGraphView(held, view) ? held : view,
        ),
      // A read failed. A held view from before the stored graph's latest
      // patch is dropped, so that patch is shown from the stored graph and
      // not hidden behind the older view.
      () =>
        setResolved((held) => {
          const latest = readStored.current;
          return held !== null &&
            latest !== null &&
            held.session_id === latest.session_id &&
            held.last_sequence < latest.last_sequence
            ? null
            : held;
        }),
    );
  }
  const reader = readerRef.current;
  useEffect(() => {
    if (!needsResolution || !stored || revisions === null) {
      reader.stop();
      readStored.current = null;
      return;
    }
    // Revisions (including manual edits) invalidate this read independently
    // of graph patches. A new patch is read at once; a revision waits out the
    // interval.
    const patch = readStored.current !== stored;
    readStored.current = stored;
    reader.request(stored.session_id, patch);
  }, [needsResolution, stored, revisions, reader]);
  useEffect(() => () => reader.stop(), [reader]);
  const materializedProjectionGraph = useMemo(() => {
    if (!needsResolution || !stored) return stored;
    // Until this session's first reply, the stored graph is shown, as it was
    // before names were resolved at read: a read that waits or fails never
    // empties the pane. After a patch the held view stays while its read is
    // on the way, and is dropped if that read fails (see the reader above).
    // The legacy graph is never used here.
    return resolved?.session_id === stored.session_id ? resolved : stored;
  }, [needsResolution, resolved, stored]);
  // `materializedGraphToSnapshot` is a pure function with no memory of its
  // own: it allocates a brand-new `GraphNode` object for every node on
  // EVERY call. The legacy lane's own store actions (`setGraphSnapshot`,
  // `applyGraphDelta` in `store/index.ts`) defend against this exact hazard
  // by reusing each node's prior object identity across updates — its doc
  // comment there: "react-force-graph stores each node's live simulation
  // state (x/y/vx/vy/fx/fy) ON the node object; if we hand it brand-new
  // objects every GRAPH_UPDATE the D3 force sim reheats and all nodes
  // jump." The materialized lane had no equivalent defense before this
  // hook could be mounted live (ticket W7's `LiveGraphStrip` canvas mode is
  // the first live mount of `KnowledgeGraphViewer` — previously it only
  // ever loaded a session's materialized graph ONCE), so every accepted
  // graph patch would otherwise reheat the canvas. `nodeIdentityRef` is
  // scoped to THIS hook call (i.e. private per mounted consumer), mirroring
  // the store's own id-keyed `Object.assign(existing, incoming)` reuse.
  const nodeIdentityRef = useRef<Map<string, GraphNode>>(new Map());
  const snapshot = useMemo(() => {
    const derived =
      materializedGraphToSnapshot(materializedProjectionGraph) ?? graphSnapshot;
    if (derived === graphSnapshot) {
      // Legacy path: the store already preserves node object identity, so
      // there is nothing to merge here.
      return derived;
    }
    const prevById = nodeIdentityRef.current;
    const nodes = derived.nodes.map((incoming) => {
      const existing = prevById.get(incoming.id);
      return existing ? Object.assign(existing, incoming) : incoming;
    });
    nodeIdentityRef.current = new Map(nodes.map((node) => [node.id, node]));
    return { ...derived, nodes };
  }, [materializedProjectionGraph, graphSnapshot]);
  return { snapshot, materialized: materializedProjectionGraph };
}

export default useActiveGraphSnapshot;
