import { describe, expect, it } from "vitest";
import {
  captureBackendReply,
  resetCaptureBackend,
  snapshot,
  statusFor,
} from "../test/captureBackend";
import type { CaptureId } from "../types";
import {
  captureEndedSince,
  captureToggle,
  captureUnknownOf,
  compareCaptureIds,
  errorSnapshot,
  isCaptureAttachment,
  isCaptureCommandReply,
  isPipelineStatus,
  isStartFailure,
  isStopFailure,
  NO_PIPELINE_STATUS,
  replySnapshot,
  START_OUTCOMES,
  STOP_OUTCOMES,
  sessionAdmits,
  snapshotView,
  staleCommandReason,
  startSettledBy,
  stopSettledBy,
} from "./captureFacts";

const id = (epoch: number, seq: number): CaptureId => ({ epoch, seq });

describe("capture ids", () => {
  it("order by epoch, then sequence", () => {
    expect(compareCaptureIds(id(1, 9), id(2, 0))).toBeLessThan(0);
    expect(compareCaptureIds(id(2, 3), id(2, 1))).toBeGreaterThan(0);
    expect(compareCaptureIds(id(2, 3), id(2, 3))).toBe(0);
  });
});

describe("the capture backend test double", () => {
  it("shows the retirement a Stop made when it finds the backend idle, so a read settles that Stop", () => {
    resetCaptureBackend();
    captureBackendReply("capture_attach", { realm: "double" });
    const command = id(1, 1);
    const reply = captureBackendReply("stop_capture", { command });
    const status = replySnapshot(reply);
    expect(status).not.toBeNull();
    if (status === null) return;
    expect(stopSettledBy(status, command)).toBe(true);
    // A Stop later than a capture it finds running never changes it.
    captureBackendReply("start_capture", { id: id(1, 3), sources: [] });
    const late = replySnapshot(
      captureBackendReply("stop_capture", { command: id(1, 2) }),
    );
    expect(late?.capture_state).toMatchObject({
      id: id(1, 3),
      phase: "running",
    });
  });
});

describe("snapshotView", () => {
  it("derives every flag from the snapshot alone", () => {
    const shown = id(1, 2);
    const view = snapshotView(
      statusFor(shown, "running", {
        transcription: { capture: shown, generation: 1 },
        backpressure: [
          { capture: id(1, 1), source_index: 0 },
          { capture: shown, source_index: 2 },
        ],
        realtime: { gemini: false, converse: false, openai_realtime: true },
      }),
    );
    expect(view).toEqual({
      captureStatus: "running",
      isCapturing: true,
      isTranscribing: true,
      backpressuredSources: ["1.2/2"],
      isGeminiActive: true,
      activeGeminiCommand: "start_openai_realtime",
    });
  });

  it("shows recording while a committed capture stops, whatever was seen before, and never for a start cancelled before it committed", () => {
    const stopping = (committed: boolean) =>
      snapshotView(
        statusFor(id(1, 2), "stopping", {
          capture_state: { id: id(1, 2), phase: "stopping", committed },
        }),
      ).isCapturing;
    expect(stopping(true)).toBe(true);
    expect(stopping(false)).toBe(false);
    expect(snapshotView(statusFor(id(1, 2), "pending")).isCapturing).toBe(
      false,
    );
  });

  it("is idle for the placeholder before any snapshot", () => {
    expect(snapshotView(NO_PIPELINE_STATUS)).toMatchObject({
      captureStatus: "idle",
      isTranscribing: false,
      isGeminiActive: false,
      activeGeminiCommand: null,
    });
  });
});

describe("startSettledBy", () => {
  const start = id(1, 3);
  it.each([
    ["pending", true],
    ["running", true],
    ["stopping", true],
  ] as const)("a snapshot showing the start %s settles it", (phase, settled) => {
    expect(
      startSettledBy(
        statusFor(start, phase, { retired_through: id(1, 2) }),
        start,
      ),
    ).toBe(settled);
  });

  it("a snapshot retiring it settles it; one below it does not", () => {
    expect(startSettledBy(snapshot({ retired_through: start }), start)).toBe(
      true,
    );
    expect(startSettledBy(snapshot({ retired_through: id(2, 0) }), start)).toBe(
      true,
    );
    expect(startSettledBy(snapshot({ retired_through: id(1, 2) }), start)).toBe(
      false,
    );
    // Another capture shown, this one not yet retired: still unknown.
    expect(
      startSettledBy(
        statusFor(id(1, 1), "running", { retired_through: id(1, 1) }),
        start,
      ),
    ).toBe(false);
  });
});

describe("captureToggle", () => {
  const idle = {
    captureStatus: "idle" as const,
    captureUnknown: false,
    startPending: null,
    stopsPending: [],
    captureAttach: "ready" as const,
    selectedSourceIds: ["system-default"],
  };

  it("offers Stop unless the window can vouch for an idle backend", () => {
    for (const captureStatus of ["pending", "running", "stopping"] as const) {
      expect(captureToggle({ ...idle, captureStatus }).offersStop).toBe(true);
    }
    expect(captureToggle({ ...idle, captureUnknown: true }).offersStop).toBe(
      true,
    );
    expect(captureToggle({ ...idle, startPending: id(1, 1) }).offersStop).toBe(
      true,
    );
    // A Stop of this window unsettled: no outcome or snapshot has settled it.
    expect(
      captureToggle({ ...idle, stopsPending: [{ press: 1, command: null }] })
        .offersStop,
    ).toBe(true);
    expect(captureToggle(idle)).toEqual({
      offersStop: false,
      startEnabled: true,
    });
  });

  it("enables Start only attached (or to retry a failed attach) with a source", () => {
    expect(
      captureToggle({ ...idle, captureAttach: "attaching" }).startEnabled,
    ).toBe(false);
    expect(
      captureToggle({ ...idle, captureAttach: "failed" }).startEnabled,
    ).toBe(true);
    expect(captureToggle({ ...idle, selectedSourceIds: [] }).startEnabled).toBe(
      false,
    );
  });
});

describe("captureUnknownOf", () => {
  it("is unknown until a snapshot is applied, and while a command's outcome is", () => {
    const known = {
      pipelineStatus: snapshot(),
      unknownStart: null,
      unknownStops: [],
    };
    expect(
      captureUnknownOf({ ...known, pipelineStatus: NO_PIPELINE_STATUS }),
    ).toBe(true);
    expect(captureUnknownOf({ ...known, unknownStart: id(1, 1) })).toBe(true);
    expect(captureUnknownOf({ ...known, unknownStops: [id(1, 2)] })).toBe(true);
    expect(captureUnknownOf(known)).toBe(false);
  });
});

describe("captureEndedSince", () => {
  const running = id(1, 2);
  const refused = id(1, 3);
  const ended = (at: CaptureId, committed: boolean) => ({
    id: at,
    committed,
    session_id: "s-1",
  });
  it("lands on a committed end that differs from the one shown before, even below a refused Start's uncommitted end", () => {
    // A Start refused while 1:2 runs records its uncommitted end, with the
    // larger id; 1:2's own end, later, still lands.
    const afterRefusal = statusFor(running, "running", {
      revision: 2,
      last_ended: ended(refused, false),
    });
    const afterEnd = statusFor(running, "idle", {
      revision: 3,
      last_ended: ended(running, true),
    });
    expect(captureEndedSince(afterRefusal, afterEnd)).toEqual(
      ended(running, true),
    );
    // The same end shown again lands nothing; nor does an uncommitted one.
    expect(
      captureEndedSince(afterEnd, { ...afterEnd, revision: 4 }),
    ).toBeNull();
    expect(
      captureEndedSince(afterEnd, {
        ...afterEnd,
        revision: 4,
        last_ended: ended(id(1, 4), false),
      }),
    ).toBeNull();
  });
});

describe("sessionAdmits", () => {
  it("admits no session before a snapshot, then only the snapshot's", () => {
    expect(sessionAdmits(NO_PIPELINE_STATUS, "any")).toBe(false);
    expect(sessionAdmits(NO_PIPELINE_STATUS, "")).toBe(false);
    const status = snapshot({ session: { id: "s-1", epoch: 1 } });
    expect(sessionAdmits(status, "s-1")).toBe(true);
    expect(sessionAdmits(status, "s-0")).toBe(false);
  });
});

describe("reply guards", () => {
  it("accept the contract's shapes and reject anything else", () => {
    const status = snapshot();
    expect(isPipelineStatus(status)).toBe(true);
    expect(isPipelineStatus({ ...status, revision: -1 })).toBe(false);
    expect(
      isPipelineStatus({
        ...status,
        capture_state: { id: id(0, 0), phase: "toString", committed: false },
      }),
    ).toBe(false);
    // Each stage is a closed variant with the fields it requires.
    expect(isPipelineStatus({ ...status, asr: { type: "garbled" } })).toBe(
      false,
    );
    expect(isPipelineStatus({ ...status, capture: { type: "Running" } })).toBe(
      false,
    );
    expect(
      isPipelineStatus({
        ...status,
        asr: { type: "Reconnecting", reason: "connection_lost" },
      }),
    ).toBe(false);
    expect(
      isPipelineStatus({
        ...status,
        diarization: { type: "Degraded", reason: "asset_invalid" },
      }),
    ).toBe(false);
    expect(isPipelineStatus({ ...status, graph: { type: "Error" } })).toBe(
      false,
    );
    expect(
      isPipelineStatus({
        ...status,
        capture: { type: "Running", processed_count: 3 },
        asr: { type: "Idle" },
      }),
    ).toBe(true);
    expect(isPipelineStatus({ ...status, transcription: { capture: 1 } })).toBe(
      false,
    );
    const { asr: _asr, ...noStage } = status;
    expect(isPipelineStatus(noStage)).toBe(false);

    // Outcomes are a closed set per command; anything else tells nothing.
    for (const outcome of ["started", "repeated"]) {
      expect(
        isCaptureCommandReply({ outcome, snapshot: status }, START_OUTCOMES),
      ).toBe(true);
      expect(
        isCaptureCommandReply({ outcome, snapshot: status }, STOP_OUTCOMES),
      ).toBe(false);
    }
    for (const outcome of ["stopped", "not_running"]) {
      expect(
        isCaptureCommandReply({ outcome, snapshot: status }, STOP_OUTCOMES),
      ).toBe(true);
    }
    for (const outcome of ["nothing_running", "toString", "", "garbled"]) {
      expect(
        isCaptureCommandReply({ outcome, snapshot: status }, START_OUTCOMES),
      ).toBe(false);
      expect(
        isCaptureCommandReply({ outcome, snapshot: status }, STOP_OUTCOMES),
      ).toBe(false);
    }
    expect(isCaptureCommandReply({ snapshot: status }, START_OUTCOMES)).toBe(
      false,
    );
    // The snapshot beside any outcome is still read by its revision.
    expect(replySnapshot({ outcome: "garbled", snapshot: status })).toBe(
      status,
    );
    expect(replySnapshot({ outcome: "started", snapshot: {} })).toBeNull();
    expect(replySnapshot(undefined)).toBeNull();
    expect(isCaptureAttachment({ epoch: 3, snapshot: status })).toBe(true);
    expect(isCaptureAttachment({ epoch: 0, snapshot: status })).toBe(false);

    expect(
      errorSnapshot({
        code: "capture_stop_failed",
        message: { snapshot: status },
      }),
    ).toBe(status);
    expect(errorSnapshot(new Error("IPC transport failure"))).toBeNull();
    expect(
      errorSnapshot({ code: "session_invalid", message: { reason: "x" } }),
    ).toBeNull();
  });
});

describe("refusal guards", () => {
  const status = snapshot();
  const refusal = (code: string, message: unknown) => ({ code, message });

  it("read a stale_command refusal's closed reason beside a readable snapshot, and nothing else", () => {
    for (const reason of ["stale_attachment", "out_of_order"] as const) {
      expect(
        staleCommandReason(
          refusal("stale_command", { reason, snapshot: status }),
        ),
      ).toBe(reason);
    }
    expect(
      staleCommandReason(
        refusal("stale_command", { reason: "superseded", snapshot: status }),
      ),
    ).toBeNull();
    expect(
      staleCommandReason(
        refusal("stale_command", { reason: "out_of_order", snapshot: {} }),
      ),
    ).toBeNull();
    expect(
      staleCommandReason(
        refusal("capture_start_failed", {
          reason: "stale_attachment",
          snapshot: status,
        }),
      ),
    ).toBeNull();
    expect(staleCommandReason(new Error("IPC transport failure"))).toBeNull();
  });

  it("settle a start or a Stop only by the refusal the contract names for it", () => {
    expect(
      isStartFailure(
        refusal("capture_start_failed", {
          reason: "device_unavailable",
          source_index: 0,
          sources: [],
          snapshot: status,
        }),
      ),
    ).toBe(true);
    // `stale_attachment` is a stale_command reason now, not a start failure.
    for (const reason of ["stale_attachment", "toString", "garbled"]) {
      expect(
        isStartFailure(
          refusal("capture_start_failed", { reason, snapshot: status }),
        ),
      ).toBe(false);
    }
    expect(
      isStartFailure(
        refusal("capture_start_failed", { reason: "cancelled", snapshot: {} }),
      ),
    ).toBe(false);
    // An unrecognised code tells nothing, whatever snapshot it carries.
    expect(
      isStartFailure(refusal("capture_reconfigured", { snapshot: status })),
    ).toBe(false);
    expect(
      isStopFailure(refusal("capture_stop_failed", { snapshot: status })),
    ).toBe(true);
    expect(isStopFailure(refusal("capture_stop_failed", {}))).toBe(false);
    expect(
      isStopFailure(refusal("capture_reconfigured", { snapshot: status })),
    ).toBe(false);
  });
});
