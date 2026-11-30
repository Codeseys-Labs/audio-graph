/**
 * The capture IPC contract across the Tauri boundary (#141): every shape the
 * backend sends for capture control, serialized by the Rust types themselves
 * (`capture_ipc_shapes_match_the_committed_fixture` writes and checks the
 * fixture), must pass the validators the store applies it with. A field
 * renamed or added on one side only fails here or in that Rust test.
 */
import { describe, expect, it } from "vitest";
import shapes from "../test/fixtures/capture-ipc-shapes.json";
import {
  CAPTURE_FAILURE_REASONS,
  type PipelineStatus,
  type StageStatus,
  type StaleCommandReason,
  type TranscriptionRefusalReason,
} from "../types";
import { isAppErrorPayload } from "../utils/errorToMessage";
import {
  errorSnapshot,
  isCaptureAttachment,
  isCaptureCommandReply,
  isPipelineStatus,
  isStartFailure,
  isStopFailure,
  START_OUTCOMES,
  STOP_OUTCOMES,
  staleCommandReason,
} from "./captureFacts";

/** Every key the renderer's snapshot type names, and only those. */
const SNAPSHOT_KEYS: Record<keyof PipelineStatus, true> = {
  revision: true,
  capture_state: true,
  retired_through: true,
  last_ended: true,
  transcription: true,
  realtime: true,
  session: true,
  backpressure: true,
  transcript_not_saving: true,
  transcript_crash_safety_unverified: true,
  transcript_captions_lost: true,
  transcript_finals_refused: true,
  capture: true,
  pipeline: true,
  asr: true,
  diarization: true,
  entity_extraction: true,
  graph: true,
};

const TRANSCRIPTION_REFUSAL_REASONS: Record<TranscriptionRefusalReason, true> =
  {
    capture_not_running: true,
    capture_lost: true,
    start_failed: true,
  };

const STALE_COMMAND_REASONS: Record<StaleCommandReason, true> = {
  stale_attachment: true,
  out_of_order: true,
};

/** The fields each stage variant carries besides its `type`. */
const STAGE_FIELDS: Record<StageStatus["type"], readonly string[]> = {
  Idle: [],
  Running: ["processed_count"],
  Error: ["diagnostic"],
  Reconnecting: ["reason", "retry_delay"],
  Degraded: ["diagnostic", "reason"],
};

describe("the capture IPC shapes the backend sends", () => {
  it("names exactly the snapshot fields the renderer's type declares, and the store accepts it", () => {
    expect(Object.keys(shapes.snapshot).sort()).toEqual(
      Object.keys(SNAPSHOT_KEYS).sort(),
    );
    expect(isPipelineStatus(shapes.snapshot)).toBe(true);
  });

  it("serializes every stage variant with the fields the renderer reads", () => {
    const stages = [
      shapes.snapshot.capture,
      shapes.snapshot.pipeline,
      shapes.snapshot.asr,
      shapes.snapshot.diarization,
      shapes.snapshot.entity_extraction,
      shapes.snapshot.graph,
    ];
    expect([...new Set(stages.map((stage) => stage.type))].sort()).toEqual(
      Object.keys(STAGE_FIELDS).sort(),
    );
    for (const stage of stages) {
      const fields = Object.entries(STAGE_FIELDS).find(
        ([type]) => type === stage.type,
      )?.[1];
      expect(fields).toBeDefined();
      expect(Object.keys(stage).sort()).toEqual(
        ["type", ...(fields ?? [])].sort(),
      );
    }
  });

  it("accepts every start and stop reply, each outcome in its closed set", () => {
    expect(shapes.start_replies.map((reply) => reply.outcome).sort()).toEqual(
      Object.keys(START_OUTCOMES).sort(),
    );
    for (const reply of shapes.start_replies) {
      expect(isCaptureCommandReply(reply, START_OUTCOMES)).toBe(true);
    }
    expect(shapes.stop_replies.map((reply) => reply.outcome).sort()).toEqual(
      Object.keys(STOP_OUTCOMES).sort(),
    );
    for (const reply of shapes.stop_replies) {
      expect(isCaptureCommandReply(reply, STOP_OUTCOMES)).toBe(true);
    }
  });

  it("accepts the attach reply", () => {
    expect(isCaptureAttachment(shapes.attachment)).toBe(true);
  });

  it("reads the snapshot and the closed reason of every refusal", () => {
    const { errors } = shapes;
    // One refusal per closed reason, each read as the contract shapes it.
    expect(
      errors.capture_start_failed
        .map((refusal) => refusal.message.reason)
        .sort(),
    ).toEqual([...CAPTURE_FAILURE_REASONS].sort());
    for (const refusal of errors.capture_start_failed) {
      expect(isAppErrorPayload(refusal)).toBe(true);
      expect(refusal.code).toBe("capture_start_failed");
      expect(errorSnapshot(refusal)).not.toBeNull();
      // A closed refusal: it settles the start it answers.
      expect(isStartFailure(refusal)).toBe(true);
      expect(CAPTURE_FAILURE_REASONS).toContain(refusal.message.reason);
      const index = refusal.message.source_index;
      expect(index === null || typeof index === "number").toBe(true);
      expect(refusal.message.sources.length).toBeGreaterThan(0);
    }
    expect(errors.capture_stop_failed.code).toBe("capture_stop_failed");
    expect(errorSnapshot(errors.capture_stop_failed)).not.toBeNull();
    expect(isStopFailure(errors.capture_stop_failed)).toBe(true);
    // Every ordered command's refusal when it was not executed, one per
    // closed reason, each settling the command it answers.
    expect(
      errors.stale_command.map((refusal) => refusal.message.reason).sort(),
    ).toEqual(Object.keys(STALE_COMMAND_REASONS).sort());
    for (const refusal of errors.stale_command) {
      expect(refusal.code).toBe("stale_command");
      expect(errorSnapshot(refusal)).not.toBeNull();
      expect(staleCommandReason(refusal)).toBe(refusal.message.reason);
    }
    expect(
      errors.transcription_refused
        .map((refusal) => refusal.message.reason)
        .sort(),
    ).toEqual(Object.keys(TRANSCRIPTION_REFUSAL_REASONS).sort());
    for (const refusal of errors.transcription_refused) {
      expect(refusal.code).toBe("transcription_refused");
      expect(errorSnapshot(refusal)).not.toBeNull();
    }
    expect(errors.capture_attach_superseded).toEqual({
      code: "capture_attach_superseded",
    });
  });
});
