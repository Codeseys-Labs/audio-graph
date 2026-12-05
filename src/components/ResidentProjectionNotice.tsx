import { useLayoutEffect, useState } from "react";
import {
  type ReviewProjectionStatus,
  readResidentProjectionStatuses,
} from "../session/reviewStore";
import { useAudioGraphStore } from "../store";
import { liveCaptureHoldsStore } from "../store/captureFacts";
import type { AudioGraphStore } from "../types";
import { ProjectionNotice } from "./ProjectionNotice";

function settledResident(state: AudioGraphStore, sessionId: string) {
  const slot = state.pendingFinalizingSession;
  const { entity_extraction, graph } = state.pipelineStatus;
  return slot?.id === sessionId &&
    !state.samplePreviewActive &&
    state.loadedSessionId === null &&
    !liveCaptureHoldsStore(state) &&
    entity_extraction.type !== "Running" &&
    graph.type !== "Running"
    ? slot
    : null;
}

export function ResidentProjectionNotice({
  kind,
  sessionId,
}: {
  kind: "notes" | "graph";
  sessionId: string;
}) {
  const [statuses, setStatuses] = useState<ReviewProjectionStatus[]>();
  useLayoutEffect(() => {
    let generation = 0;
    function refresh(readable: boolean) {
      const request = ++generation;
      setStatuses(undefined);
      if (readable) {
        void readResidentProjectionStatuses(kind, sessionId)
          .catch(() => undefined)
          .then((result) => {
            if (request === generation) setStatuses(result);
          });
      }
    }
    // Observe both edges even if React batches the running and idle snapshots
    // into one render. Only settlement or a new resident slot needs another read.
    const unsubscribe = useAudioGraphStore.subscribe((state, previous) => {
      const slot = settledResident(state, sessionId);
      if (slot !== settledResident(previous, sessionId)) refresh(slot !== null);
    });
    refresh(settledResident(useAudioGraphStore.getState(), sessionId) !== null);
    return () => {
      ++generation;
      unsubscribe();
    };
  }, [kind, sessionId]);
  return <ProjectionNotice statuses={statuses} />;
}
