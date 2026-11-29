import {
  type AudioGraphStore,
  CAPTURE_FAILURE_REASONS,
  type CaptureAttachment,
  type CaptureCommandReply,
  type CaptureId,
  type CapturePhase,
  type EndedCapture,
  type PipelineStatus,
  type RealtimeModes,
  type RealtimeStartCommand,
  type StageStatus,
  type StaleCommandReason,
  type StartOutcome,
  type StopOutcome,
} from "../types";

/**
 * The renderer half of the capture snapshot contract (#141): the backend
 * publishes one revisioned snapshot of everything the window shows about
 * capture, transcription, the realtime modes and the session; the store
 * applies a snapshot only when its revision is above the last one applied
 * and derives every flag from the applied ones alone. A command's own
 * outcome only settles its spinner, or marks the state unknown when its
 * reply is lost or tells nothing.
 */

/** Orders capture ids: epoch first, then sequence. */
export function compareCaptureIds(a: CaptureId, b: CaptureId): number {
  return a.epoch !== b.epoch ? a.epoch - b.epoch : a.seq - b.seq;
}

const idle: StageStatus = { type: "Idle" };

/** The store's snapshot until the first one arrives: revision -1, all idle. */
export const NO_PIPELINE_STATUS: PipelineStatus = {
  revision: -1,
  capture_state: { id: { epoch: 0, seq: 0 }, phase: "idle", committed: false },
  retired_through: { epoch: 0, seq: 0 },
  last_ended: null,
  transcription: null,
  realtime: { gemini: false, converse: false, openai_realtime: false },
  session: { id: "", epoch: 0 },
  backpressure: [],
  capture: idle,
  pipeline: idle,
  asr: idle,
  diarization: idle,
  entity_extraction: idle,
  graph: idle,
};

const REALTIME_START_COMMANDS: Record<
  keyof RealtimeModes,
  RealtimeStartCommand
> = {
  gemini: "start_gemini",
  converse: "start_converse",
  openai_realtime: "start_openai_realtime",
};

const REALTIME_MODES = ["gemini", "converse", "openai_realtime"] as const;

/** Every store flag one snapshot determines. */
export interface SnapshotView {
  captureStatus: CapturePhase;
  isCapturing: boolean;
  isTranscribing: boolean;
  backpressuredSources: string[];
  isGeminiActive: boolean;
  activeGeminiCommand: RealtimeStartCommand | null;
}

export function snapshotView(status: PipelineStatus): SnapshotView {
  const { id, phase, committed } = status.capture_state;
  const modes = REALTIME_MODES.filter((mode) => status.realtime[mode]);
  return {
    captureStatus: phase,
    // Recording, to the user, while the capture runs and while a committed
    // one stops (its workers may not have received Stop yet), whatever this
    // window saw of it before. A start cancelled before it committed never
    // records.
    isCapturing: phase === "running" || (phase === "stopping" && committed),
    isTranscribing: status.transcription !== null,
    // Only the shown capture's sources: an entry for another capture
    // describes a capture the window does not show.
    backpressuredSources: status.backpressure
      .filter((entry) => compareCaptureIds(entry.capture, id) === 0)
      .map((entry) => `${id.epoch}.${id.seq}/${entry.source_index}`),
    isGeminiActive: modes.length > 0,
    // Several modes at once name no single stop: `stopGemini` stops them all.
    activeGeminiCommand:
      modes.length === 1 ? REALTIME_START_COMMANDS[modes[0]] : null,
  };
}

/**
 * The committed capture whose end `status` shows and `previous` did not, if
 * any: the window lands on its session once, from the snapshots alone. A
 * capture that ended before this realm's first snapshot is not one it saw
 * end (a reload after a Stop does not land again), nor is a start that
 * ended before it committed. An end is new when it differs from the one
 * `previous` showed, not when its id is larger: a refused Start records an
 * uncommitted end with a larger id than the capture still running, whose
 * later end must land.
 */
export function captureEndedSince(
  previous: PipelineStatus,
  status: PipelineStatus,
): EndedCapture | null {
  const ended = status.last_ended;
  if (previous.revision < 0 || ended === null || !ended.committed) return null;
  const before = previous.last_ended;
  return before === null || compareCaptureIds(ended.id, before.id) > 0
    ? ended
    : null;
}

/**
 * Whether `status` settles a Start whose reply was lost: it shows that id
 * registered (pending, running or stopping), or shows that it can no longer
 * begin.
 */
export function startSettledBy(status: PipelineStatus, id: CaptureId): boolean {
  const shown = status.capture_state;
  return (
    (shown.phase !== "idle" && compareCaptureIds(shown.id, id) === 0) ||
    compareCaptureIds(status.retired_through, id) >= 0
  );
}

/**
 * Whether `status` settles Stop `command`, whether or not its reply ever
 * arrives: the backend is idle and no id at or below the command can begin,
 * so nothing that Stop could end is held or can still start.
 */
export function stopSettledBy(
  status: PipelineStatus,
  command: CaptureId,
): boolean {
  return (
    status.capture_state.phase === "idle" &&
    compareCaptureIds(status.retired_through, command) >= 0
  );
}

/** What the capture toggle offers. */
export interface CaptureToggle {
  /**
   * Stop, unless the window can vouch for an idle backend: the applied
   * snapshot shows a capture pending, running or stopping, its state is
   * unknown (no snapshot applied since load, or a command's outcome was
   * lost), or a Start or Stop of this window is unsettled. Stop stays
   * enabled throughout.
   */
  offersStop: boolean;
  /**
   * Start is enabled once this realm is attached (a failed attachment's
   * Start retries it) and a source is selected.
   */
  startEnabled: boolean;
}

export function captureToggle(
  state: Pick<
    AudioGraphStore,
    | "captureStatus"
    | "captureUnknown"
    | "startPending"
    | "stopsPending"
    | "captureAttach"
    | "selectedSourceIds"
  >,
): CaptureToggle {
  const offersStop =
    state.captureStatus !== "idle" ||
    state.captureUnknown ||
    state.startPending !== null ||
    state.stopsPending.length > 0;
  return {
    offersStop,
    startEnabled:
      !offersStop &&
      (state.captureAttach === "ready" || state.captureAttach === "failed") &&
      state.selectedSourceIds.length > 0,
  };
}

/**
 * Whether the renderer cannot vouch for the shown state: no snapshot was
 * applied since load, or a Start or Stop of its own has an outcome no
 * snapshot or reply has told.
 */
export function captureUnknownOf(
  state: Pick<
    AudioGraphStore,
    "pipelineStatus" | "unknownStart" | "unknownStops"
  >,
): boolean {
  return (
    state.pipelineStatus.revision < 0 ||
    state.unknownStart !== null ||
    state.unknownStops.length > 0
  );
}

/**
 * A start is in flight or the backend prepares one: the selection it
 * resolved, and the store it opens into, are the capture's.
 */
export function captureStarting(
  state: Pick<AudioGraphStore, "startPending" | "captureStatus">,
): boolean {
  return state.startPending !== null || state.captureStatus === "pending";
}

/**
 * Whether the global store belongs to live capture: the backend holds, or
 * may hold, a capture, or transcribes. A historical load must neither begin
 * nor land meanwhile. Before the first snapshot nothing is held yet: the
 * first snapshot applied fences the view as a session rotation does.
 */
export function liveCaptureHoldsStore(
  state: Pick<
    AudioGraphStore,
    | "captureStatus"
    | "isTranscribing"
    | "startPending"
    | "unknownStart"
    | "unknownStops"
  >,
): boolean {
  return (
    state.captureStatus !== "idle" ||
    state.isTranscribing ||
    state.startPending !== null ||
    state.unknownStart !== null ||
    state.unknownStops.length > 0
  );
}

/**
 * Whether an event tagged with `sessionId` belongs to the applied snapshot's
 * session. Before any snapshot is applied no session is admitted: the event
 * is dropped, as one emitted before this realm subscribed is lost.
 */
export function sessionAdmits(
  status: PipelineStatus,
  sessionId: string,
): boolean {
  return status.revision >= 0 && status.session.id === sessionId;
}

function isCount(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isCaptureId(value: unknown): value is CaptureId {
  return (
    typeof value === "object" &&
    value !== null &&
    "epoch" in value &&
    "seq" in value &&
    isCount(value.epoch) &&
    isCount(value.seq)
  );
}

const CAPTURE_PHASES: Record<CapturePhase, true> = {
  pending: true,
  running: true,
  stopping: true,
  idle: true,
};

const STAGES = [
  "capture",
  "pipeline",
  "asr",
  "diarization",
  "entity_extraction",
  "graph",
] as const;

function isDiagnostic(value: unknown): boolean {
  return (
    typeof value === "object" &&
    value !== null &&
    "kind" in value &&
    "detail" in value &&
    typeof value.kind === "string" &&
    typeof value.detail === "object" &&
    value.detail !== null
  );
}

/** One stage: a closed `StageStatus` variant with the fields it requires. */
function isStageStatus(value: unknown): value is StageStatus {
  if (typeof value !== "object" || value === null || !("type" in value)) {
    return false;
  }
  switch (value.type) {
    case "Idle":
      return true;
    case "Running":
      return "processed_count" in value && isCount(value.processed_count);
    case "Error":
      return "diagnostic" in value && isDiagnostic(value.diagnostic);
    case "Reconnecting":
      return (
        "reason" in value &&
        "retry_delay" in value &&
        typeof value.reason === "string" &&
        typeof value.retry_delay === "string"
      );
    case "Degraded":
      return (
        "diagnostic" in value &&
        "reason" in value &&
        isDiagnostic(value.diagnostic) &&
        typeof value.reason === "string"
      );
    default:
      return false;
  }
}

/** A complete snapshot, as the contract shapes it. */
export function isPipelineStatus(value: unknown): value is PipelineStatus {
  if (
    typeof value !== "object" ||
    value === null ||
    !("revision" in value) ||
    !("capture_state" in value) ||
    !("retired_through" in value) ||
    !("last_ended" in value) ||
    !("transcription" in value) ||
    !("realtime" in value) ||
    !("session" in value) ||
    !("backpressure" in value)
  ) {
    return false;
  }
  const {
    revision,
    capture_state,
    retired_through,
    last_ended,
    transcription,
    realtime,
    session,
    backpressure,
  } = value;
  return (
    isCount(revision) &&
    typeof capture_state === "object" &&
    capture_state !== null &&
    "id" in capture_state &&
    "phase" in capture_state &&
    "committed" in capture_state &&
    isCaptureId(capture_state.id) &&
    typeof capture_state.phase === "string" &&
    Object.hasOwn(CAPTURE_PHASES, capture_state.phase) &&
    typeof capture_state.committed === "boolean" &&
    isCaptureId(retired_through) &&
    (last_ended === null ||
      (typeof last_ended === "object" &&
        "id" in last_ended &&
        "committed" in last_ended &&
        "session_id" in last_ended &&
        isCaptureId(last_ended.id) &&
        typeof last_ended.committed === "boolean" &&
        typeof last_ended.session_id === "string")) &&
    (transcription === null ||
      (typeof transcription === "object" &&
        "capture" in transcription &&
        "generation" in transcription &&
        isCaptureId(transcription.capture) &&
        isCount(transcription.generation))) &&
    typeof realtime === "object" &&
    realtime !== null &&
    REALTIME_MODES.every(
      (mode) =>
        mode in realtime && typeof Reflect.get(realtime, mode) === "boolean",
    ) &&
    typeof session === "object" &&
    session !== null &&
    "id" in session &&
    "epoch" in session &&
    typeof session.id === "string" &&
    isCount(session.epoch) &&
    Array.isArray(backpressure) &&
    backpressure.every(
      (entry: unknown) =>
        typeof entry === "object" &&
        entry !== null &&
        "capture" in entry &&
        "source_index" in entry &&
        isCaptureId(entry.capture) &&
        isCount(entry.source_index),
    ) &&
    STAGES.every((stage) => {
      const status: unknown = Reflect.get(value, stage);
      return (
        typeof status === "object" &&
        status !== null &&
        "type" in status &&
        typeof status.type === "string"
      );
    })
  );
}

/** The outcomes a start (of capture or of transcription) replies with. */
export const START_OUTCOMES: Record<StartOutcome, true> = {
  started: true,
  repeated: true,
};

/** The outcomes a stop (of capture or of transcription) replies with. */
export const STOP_OUTCOMES: Record<StopOutcome, true> = {
  stopped: true,
  not_running: true,
};

/**
 * A reply whose outcome is one of `outcomes`, with a readable snapshot. An
 * outcome outside the closed set tells nothing: the command's effect is
 * unknown.
 */
export function isCaptureCommandReply<O extends StartOutcome | StopOutcome>(
  value: unknown,
  outcomes: Record<O, true>,
): value is CaptureCommandReply<O> {
  return (
    typeof value === "object" &&
    value !== null &&
    "outcome" in value &&
    "snapshot" in value &&
    typeof value.outcome === "string" &&
    Object.hasOwn(outcomes, value.outcome) &&
    isPipelineStatus(value.snapshot)
  );
}

/**
 * The snapshot a reply carries when it carries a readable one, whatever its
 * outcome: a snapshot is applied by its revision alone.
 */
export function replySnapshot(reply: unknown): PipelineStatus | null {
  if (typeof reply !== "object" || reply === null || !("snapshot" in reply)) {
    return null;
  }
  return isPipelineStatus(reply.snapshot) ? reply.snapshot : null;
}

export function isCaptureAttachment(
  value: unknown,
): value is CaptureAttachment {
  return (
    typeof value === "object" &&
    value !== null &&
    "epoch" in value &&
    "snapshot" in value &&
    isCount(value.epoch) &&
    value.epoch > 0 &&
    isPipelineStatus(value.snapshot)
  );
}

/** The snapshot a structured refusal carries, when it carries a readable one. */
export function errorSnapshot(error: unknown): PipelineStatus | null {
  if (typeof error !== "object" || error === null || !("message" in error)) {
    return null;
  }
  const { message } = error;
  if (typeof message !== "object" || message === null) return null;
  if (!("snapshot" in message)) return null;
  return isPipelineStatus(message.snapshot) ? message.snapshot : null;
}

/** The message of a refusal coded `code` that carries a readable snapshot. */
function refusalMessage(error: unknown, code: string): object | null {
  if (
    typeof error !== "object" ||
    error === null ||
    !("code" in error) ||
    error.code !== code ||
    !("message" in error)
  ) {
    return null;
  }
  const { message } = error;
  return typeof message === "object" &&
    message !== null &&
    "snapshot" in message &&
    isPipelineStatus(message.snapshot)
    ? message
    : null;
}

/**
 * The reason of a `stale_command` refusal: the backend did not execute the
 * ordered command, and its snapshot says what it holds now. Null for any
 * other error, a reason outside the closed set included.
 */
export function staleCommandReason(error: unknown): StaleCommandReason | null {
  const message = refusalMessage(error, "stale_command");
  if (message === null || !("reason" in message)) return null;
  const { reason } = message;
  return reason === "stale_attachment" || reason === "out_of_order"
    ? reason
    : null;
}

/**
 * A start refusal that tells the start's outcome: `capture_start_failed`
 * with a reason in the closed set, beside a readable snapshot. Any other
 * code or reason tells nothing, whatever snapshot it carries.
 */
export function isStartFailure(error: unknown): boolean {
  const message = refusalMessage(error, "capture_start_failed");
  if (message === null || !("reason" in message)) return false;
  const { reason } = message;
  return CAPTURE_FAILURE_REASONS.some((known) => known === reason);
}

/**
 * A stop refusal that tells the Stop's outcome: `capture_stop_failed`
 * beside a readable snapshot.
 */
export function isStopFailure(error: unknown): boolean {
  return refusalMessage(error, "capture_stop_failed") !== null;
}
