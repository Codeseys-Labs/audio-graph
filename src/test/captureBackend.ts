import { compareCaptureIds, NO_PIPELINE_STATUS } from "../store/captureFacts";
import type {
  CaptureId,
  CapturePhase,
  EndedCapture,
  PipelineStatus,
  TranscriptionSnapshot,
} from "../types";

/**
 * Test doubles for the capture snapshot contract (#141): snapshots stamped
 * with ever higher revisions, and a backend that commits every start and
 * completes every Stop, answering each command with the snapshot after its
 * effect. Call {@link resetCaptureBackend} before each test that uses it.
 */

let revision = 0;

/** A snapshot at the next revision: idle, in session `session-0`, unless overridden. */
export function snapshot(
  overrides: Partial<PipelineStatus> = {},
): PipelineStatus {
  revision += 1;
  return {
    ...NO_PIPELINE_STATUS,
    session: { id: "session-0", epoch: 0 },
    revision,
    ...overrides,
  };
}

const ORIGIN: CaptureId = { epoch: 0, seq: 0 };

/**
 * The newest id `retired_through` may name while `id` is in `phase`: below
 * a capture that is pending or running, which it never covers; `id` itself
 * once that capture is stopping or ended.
 */
function retiredWith(id: CaptureId, phase: CapturePhase): CaptureId {
  if (phase !== "pending" && phase !== "running") return id;
  return id.seq > 0 ? { epoch: id.epoch, seq: id.seq - 1 } : ORIGIN;
}

/**
 * A snapshot at the next revision showing capture `id` in `phase` (its
 * capture stage written to match, and `retired_through` as high as the
 * contract allows: just below `id` while it is pending or running, `id`
 * itself otherwise).
 */
export function statusFor(
  id: CaptureId,
  phase: CapturePhase,
  overrides: Partial<PipelineStatus> = {},
): PipelineStatus {
  return snapshot({
    // A capture shown running or stopping committed, unless overridden.
    capture_state: {
      id,
      phase,
      committed: phase === "running" || phase === "stopping",
    },
    retired_through: retiredWith(id, phase),
    capture:
      phase === "running"
        ? { type: "Running", processed_count: 0 }
        : { type: "Idle" },
    ...overrides,
  });
}

interface BackendState {
  attachments: number;
  capture: { id: CaptureId; phase: CapturePhase };
  retired: CaptureId;
  transcription: TranscriptionSnapshot | null;
  generation: number;
  /** The command id of the last transcription start executed. */
  transcribeCommand: CaptureId | null;
  /** The capture the last Stop ended. */
  lastEnded: EndedCapture | null;
  /** The session every snapshot names. */
  sessionId: string;
  last: PipelineStatus | null;
}

function freshBackend(): BackendState {
  return {
    attachments: 0,
    capture: { id: ORIGIN, phase: "idle" },
    retired: ORIGIN,
    transcription: null,
    generation: 0,
    transcribeCommand: null,
    lastEnded: null,
    sessionId: "session-0",
    last: null,
  };
}

let backend: BackendState = freshBackend();

/**
 * A fresh backend: idle, nothing attached, in session `sessionId`.
 * Revisions keep increasing.
 */
export function resetCaptureBackend(sessionId = "session-0"): void {
  backend = { ...freshBackend(), sessionId };
}

/**
 * Capture `id` left running and transcribed (as `generation`) by the page a
 * reload ended, in attachment `id.epoch`: the next attach issues the epoch
 * after it, and adopts that capture.
 */
export function seedRunningCapture(id: CaptureId, generation: number): void {
  backend.attachments = id.epoch;
  backend.capture = { id, phase: "running" };
  backend.retired = newer(backend.retired, id);
  backend.generation = generation;
  backend.transcription = { capture: id, generation };
}

function older(a: CaptureId, b: CaptureId): CaptureId {
  return compareCaptureIds(a, b) <= 0 ? a : b;
}

/** Publish the backend's state as a new revision. */
function publish(): PipelineStatus {
  const { id, phase } = backend.capture;
  backend.last = statusFor(id, phase, {
    retired_through: older(backend.retired, retiredWith(id, phase)),
    last_ended: backend.lastEnded,
    session: { id: backend.sessionId, epoch: 0 },
    transcription: backend.transcription,
  });
  return backend.last;
}

function idArg(
  args: unknown,
  key: "id" | "captureId" | "command",
): CaptureId | null {
  if (typeof args !== "object" || args === null || !(key in args)) {
    throw new Error(`a capture command without ${key}`);
  }
  const id: unknown = Reflect.get(args, key);
  if (id === null) return null;
  if (typeof id === "object" && "epoch" in id && "seq" in id) {
    return { epoch: Number(id.epoch), seq: Number(id.seq) };
  }
  throw new Error(`a capture command with an unreadable ${key}`);
}

function newer(a: CaptureId, b: CaptureId): CaptureId {
  return compareCaptureIds(a, b) >= 0 ? a : b;
}

/**
 * The reply to `cmd` from a backend that commits every start and completes
 * every Stop, or `undefined` when `cmd` is not a capture control command.
 * Each attach issues a new epoch. It does not order commands: every one is
 * executed as it arrives.
 */
export function captureBackendReply(cmd: string, args?: unknown): unknown {
  switch (cmd) {
    case "capture_attach": {
      backend.attachments += 1;
      backend.retired = newer(backend.retired, {
        epoch: backend.attachments,
        seq: 0,
      });
      return { epoch: backend.attachments, snapshot: publish() };
    }
    case "start_capture": {
      const id = idArg(args, "id");
      if (id === null) throw new Error("start_capture without an id");
      backend.capture = { id, phase: "running" };
      backend.retired = newer(backend.retired, id);
      backend.transcription = null;
      return { outcome: "started", snapshot: publish() };
    }
    case "stop_capture": {
      // Ends every capture at or below its command id; idle then shows the
      // newest retired id, the Stop's own.
      const command = idArg(args, "command");
      if (command === null) throw new Error("stop_capture without a command");
      backend.retired = newer(backend.retired, command);
      if (backend.capture.phase === "idle") {
        // Idle already: it shows the retirement this Stop made, so a read
        // settles the Stop if its reply is lost.
        backend.capture = { id: backend.retired, phase: "idle" };
        return { outcome: "not_running", snapshot: publish() };
      }
      // A late Stop never changes a capture started after it.
      if (compareCaptureIds(backend.capture.id, command) > 0) {
        return { outcome: "not_running", snapshot: publish() };
      }
      backend.lastEnded = {
        id: backend.capture.id,
        committed: true,
        session_id: backend.sessionId,
      };
      backend.capture = { id: backend.retired, phase: "idle" };
      backend.transcription = null;
      return { outcome: "stopped", snapshot: publish() };
    }
    case "start_transcribe": {
      const id = idArg(args, "captureId");
      const command = idArg(args, "command");
      if (
        id === null ||
        backend.capture.phase !== "running" ||
        compareCaptureIds(backend.capture.id, id) !== 0
      ) {
        throw {
          code: "transcription_refused",
          message: { reason: "capture_not_running", snapshot: publish() },
        };
      }
      // A repeated delivery of the last start, or a new one while this
      // capture transcribes, starts nothing.
      if (
        (command !== null &&
          backend.transcribeCommand !== null &&
          compareCaptureIds(command, backend.transcribeCommand) === 0) ||
        backend.transcription !== null
      ) {
        return { outcome: "repeated", snapshot: backend.last ?? publish() };
      }
      backend.transcribeCommand = command;
      backend.generation += 1;
      backend.transcription = { capture: id, generation: backend.generation };
      return { outcome: "started", snapshot: publish() };
    }
    case "stop_transcribe": {
      const id = idArg(args, "captureId");
      const generation: unknown =
        typeof args === "object" && args !== null
          ? Reflect.get(args, "generation")
          : undefined;
      const current = backend.transcription;
      if (
        current === null ||
        id === null ||
        compareCaptureIds(current.capture, id) !== 0 ||
        current.generation !== generation
      ) {
        return { outcome: "not_running", snapshot: backend.last ?? publish() };
      }
      backend.transcription = null;
      return { outcome: "stopped", snapshot: publish() };
    }
    case "get_pipeline_status":
      return backend.last ?? publish();
    default:
      return undefined;
  }
}
