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
    let hasNotice = false;
    function refresh(readable: boolean) {
      const request = ++generation;
      hasNotice = false;
      setStatuses(undefined);
      if (readable) {
        void readResidentProjectionStatuses(kind, sessionId)
          .catch(() => undefined)
          .then((result) => {
            if (request !== generation) return;
            hasNotice = Boolean(result?.length);
            setStatuses(result);
          });
      }
    }
    // A newer idle snapshot can be the first evidence that Stop settled
    // when the running event was lost. A suppressed read looks clean.
    const unsubscribe = useAudioGraphStore.subscribe((state, previous) => {
      const slot = settledResident(state, sessionId);
      const newerRevision =
        state.pipelineStatus.revision > previous.pipelineStatus.revision;
      if (
        slot !== settledResident(previous, sessionId) ||
        (slot && !hasNotice && newerRevision)
      ) {
        refresh(slot !== null);
      }
    });
    refresh(settledResident(useAudioGraphStore.getState(), sessionId) !== null);
    return () => {
      ++generation;
      unsubscribe();
    };
  }, [kind, sessionId]);
  return <ProjectionNotice statuses={statuses} />;
}
