import { isPipelineStatus } from "../store/captureFacts";
import type {
  CaptureId,
  CapturePhase,
  EndedCapture,
  PipelineStatus,
  SourceBackpressure,
  TranscriptionSnapshot,
} from "../types";

/**
 * A simulation of the capture snapshot contract (#141): a model backend that
 * publishes a revisioned snapshot on every change and answers every command
 * with the snapshot after its effect, a network that delivers commands once
 * or twice, late or after their invocation already failed, and replies and
 * events in any order (dropping, losing or garbling some), and a scheduler
 * that explores those orders. The renderer side is the production store and
 * hooks, driven through mocked `invoke` and `listen`; this module knows them
 * only through {@link RendererRealm}.
 *
 * The oracle: after every step the renderer displays the state of the
 * highest-revision snapshot delivered to it, offers Stop exactly while it
 * cannot vouch for an idle backend, schedules a read while it cannot, and
 * has landed once on the session of each committed capture whose end the
 * snapshots it applied show; after a status read it displays the model
 * backend's state. The model checks itself: no snapshot it hands out shows
 * pending or running an id that an earlier one retired, a repeated delivery
 * of any earlier capture command changes nothing, and a command delivered
 * for the first time after a later one changes nothing either, except that
 * a stop (a tray Stop included) still ends what was started before it.
 *
 * One live renderer realm, as the product has one window: an attachment
 * supersedes only a realm that is gone (a reload), which still delivers what
 * it already sent and takes no further action. Another window attaching
 * while this one lives (`foreignStarts`) is outside the supported
 * configuration.
 */

// ── Ids ──────────────────────────────────────────────────────────────────

export function compareIds(a: CaptureId, b: CaptureId): number {
  return a.epoch !== b.epoch ? a.epoch - b.epoch : a.seq - b.seq;
}

function maxId(a: CaptureId, b: CaptureId): CaptureId {
  return compareIds(a, b) >= 0 ? a : b;
}

function minId(a: CaptureId, b: CaptureId): CaptureId {
  return compareIds(a, b) <= 0 ? a : b;
}

const sameId = (a: CaptureId, b: CaptureId) => compareIds(a, b) === 0;

const idText = (id: CaptureId) => `(${id.epoch},${id.seq})`;

const ORIGIN: CaptureId = { epoch: 0, seq: 0 };

/** The id just below `id`, as the backend orders ids. */
function predecessor(id: CaptureId): CaptureId {
  if (id.seq > 0) return { epoch: id.epoch, seq: id.seq - 1 };
  return id.epoch > 0
    ? { epoch: id.epoch - 1, seq: Number.MAX_SAFE_INTEGER }
    : id;
}

/** Whether `status` settles start `id`: shows it registered, or retired. */
function settles(status: PipelineStatus | null, id: CaptureId): boolean {
  if (status === null) return false;
  const shown = status.capture_state;
  return (
    (shown.phase !== "idle" && sameId(shown.id, id)) ||
    compareIds(status.retired_through, id) >= 0
  );
}

/**
 * Whether `status` settles stop `id`: idle, with nothing at or below `id`
 * able to begin.
 */
function stopSettles(status: PipelineStatus | null, id: CaptureId): boolean {
  return (
    status !== null &&
    status.capture_state.phase === "idle" &&
    compareIds(status.retired_through, id) >= 0
  );
}

function idPair(value: unknown): CaptureId | null {
  if (
    typeof value === "object" &&
    value !== null &&
    "epoch" in value &&
    "seq" in value &&
    typeof value.epoch === "number" &&
    typeof value.seq === "number"
  ) {
    return { epoch: value.epoch, seq: value.seq };
  }
  return null;
}

function arg(args: unknown, key: string): unknown {
  return typeof args === "object" && args !== null && key in args
    ? Reflect.get(args, key)
    : undefined;
}

function stringArg(args: unknown, key: "realm"): string | null {
  const value = arg(args, key);
  return typeof value === "string" ? value : null;
}

function numberArg(args: unknown, key: "generation"): number | null {
  const value = arg(args, key);
  return typeof value === "number" ? value : null;
}

// ── The model backend ────────────────────────────────────────────────────

/** Deliberate deviations, to show the simulation catches them. */
export interface BackendDefects {
  /** Round 4: a repeated Start of the live id was refused as ended. */
  repeatedStartEndsLive?: boolean;
  /** Round 4: the tray Stop was an event the renderer had to handle. */
  trayStopIsRendererEvent?: boolean;
  /** Round 6: `retired_through` covered the start pending or running. */
  retiredCoversLive?: boolean;
  /**
   * Round 7: a Stop ended through the newest id, whatever its own command
   * id, so one delivered late ended a capture started after it.
   */
  stopEndsNewest?: boolean;
  /**
   * Round 7: a transcription start refused for a missing credential was not
   * consumed, so its repeated delivery, once the credential was back,
   * started transcription.
   */
  credentialRefusalKeepsCommand?: boolean;
  /**
   * Re-check 7, finding 3: the tray's Stop chose its target when it ran,
   * not when it was clicked, so one delayed past a later start ended it.
   */
  trayStopTargetsAtDelivery?: boolean;
}

type CommandOutcome =
  | { ok: true; value: unknown }
  | { ok: false; error: unknown }
  /**
   * Answered later: when the start it registered settles, or, for a
   * repeated delivery of a start still preparing (`repeat`), when that
   * start settles or the bounded wait expires, whichever is first.
   */
  | { deferred: true; repeat: Waiter | null };

/** A delivery of a start waiting for its outcome. */
interface Waiter {
  answer: (outcome: CommandOutcome) => void;
  /** A repeated delivery: answered `repeated` if the start commits. */
  repeat: boolean;
}

interface PendingStart {
  id: CaptureId;
  /** A Stop or a newer attachment fenced it while it prepared. */
  cancelled: boolean;
  waiters: Waiter[];
}

/** What a Stop ends through: a command's id, or the newest id when it runs. */
type StopTarget = { through: CaptureId } | { tray: true };

/** A Stop waiting for the teardown it began, or found under way. */
interface TeardownWaiter {
  answer: (outcome: CommandOutcome) => void;
  outcome: "stopped" | "not_running";
  cleanupFails: boolean;
}

/** Whether an ordered command is executed, and as which delivery. */
type Admission =
  /** Executed: new, or (`repeat`) a repeated delivery of the newest one. */
  { command: CaptureId; repeat: boolean } | { refusal: CommandOutcome };

const transportFailure = () => new Error("IPC transport failure");

const noAnswer = () => {};

export class ModelBackend {
  revision = 0;
  epoch = 0;
  attachedRealm: string | null = null;
  /** Realms a later attach superseded: their late attaches are refused. */
  private superseded: Record<string, true> = {};
  capture: { id: CaptureId; phase: CapturePhase; committed: boolean } = {
    id: ORIGIN,
    phase: "idle",
    committed: false,
  };
  /** The capture that most recently ended. */
  lastEnded: EndedCapture | null = null;
  /**
   * The committed capture being torn down, and the Stops answered when its
   * teardown finishes, as Rust's `end_capture` holds every Stop behind it.
   */
  teardown: { id: CaptureId; waiters: TeardownWaiter[] } | null = null;
  /**
   * The newest id registered or cancelled: no start at or below it begins.
   * `retired_through` is this, capped below a capture that is live.
   */
  watermark: CaptureId = ORIGIN;
  transcription: TranscriptionSnapshot | null = null;
  /** The last transcription generation issued. */
  generations = 0;
  /** Whether the transcription provider's credential is stored. */
  credentialPresent = true;
  session = { id: "session-0", epoch: 0 };
  backpressure: SourceBackpressure[] = [];
  pending: PendingStart | null = null;
  /**
   * The newest command executed from the current attachment: a start or New
   * Session below it is refused `out_of_order`; a stop runs however late.
   */
  private executed: { id: CaptureId; cmd: string } = {
    id: ORIGIN,
    cmd: "capture_attach",
  };
  private foreignWindows = 0;
  private notesSequence = 0;
  /** Every segment spoken, with the session it belongs to. */
  readonly segments: Array<{ id: string; session: number }> = [];
  /** Every contract breach seen, each with its oracle number. */
  readonly violations: string[] = [];
  nextStopFails: "cleanup" | "transport" | null = null;
  nextAttachFails = false;
  nextTranscriptionFails = false;
  /** The last snapshot published while capturing, for a slow thread to repeat. */
  private lastRunning: PipelineStatus | null = null;
  /** The content of the last snapshot published, revision aside. */
  private published = "";
  /** The highest `retired_through` handed out so far. */
  private retiredHandedOut: CaptureId = ORIGIN;

  constructor(
    readonly emit: (name: string, payload: unknown) => void,
    readonly defects: BackendDefects = {},
  ) {}

  /** Record a contract breach, once. */
  breach(message: string): void {
    if (!this.violations.includes(message)) this.violations.push(message);
  }

  /**
   * The state now, at the current revision. Checks item 1: no id at or
   * below a `retired_through` handed out is pending or running in this one.
   */
  snapshot(): PipelineStatus {
    const idle = { type: "Idle" } as const;
    const running = { type: "Running", processed_count: 0 } as const;
    const { id, phase, committed } = this.capture;
    const live = phase === "pending" || phase === "running";
    const retired =
      live && !this.defects.retiredCoversLive
        ? minId(this.retiredMark(), predecessor(id))
        : this.retiredMark();
    this.retiredHandedOut = maxId(this.retiredHandedOut, retired);
    if (live && compareIds(id, this.retiredHandedOut) <= 0) {
      this.breach(
        `8: ${phase}${idText(id)} shown after retired_through ${idText(this.retiredHandedOut)} was handed out`,
      );
    }
    const capturing = phase === "running";
    return {
      revision: this.revision,
      capture_state: { id, phase, committed },
      retired_through: retired,
      last_ended: this.lastEnded && { ...this.lastEnded },
      transcription: this.transcription,
      realtime: { gemini: false, converse: false, openai_realtime: false },
      session: { ...this.session },
      backpressure: [...this.backpressure],
      capture: capturing ? running : idle,
      pipeline: capturing ? running : idle,
      asr: this.transcription !== null ? running : idle,
      diarization: idle,
      entity_extraction: idle,
      graph: idle,
    };
  }

  /** Every change bumps the revision and is published. */
  private publish(): void {
    this.revision += 1;
    const status = this.snapshot();
    this.published = JSON.stringify({ ...status, revision: 0 });
    if (status.capture_state.phase === "running") this.lastRunning = status;
    this.emit("pipeline-status", status);
  }

  /** Publish only what changed what a snapshot states. */
  private publishIfChanged(): void {
    if (
      JSON.stringify({ ...this.snapshot(), revision: 0 }) !== this.published
    ) {
      this.publish();
    }
  }

  /** A slower thread emits a snapshot it took while capture was running. */
  emitStaleSnapshot(): void {
    if (this.lastRunning !== null)
      this.emit("pipeline-status", this.lastRunning);
  }

  /** Everything a repeated delivery must leave as it was. */
  stateKey(): string {
    return JSON.stringify({
      revision: this.revision,
      epoch: this.epoch,
      attachedRealm: this.attachedRealm,
      superseded: this.superseded,
      capture: this.capture,
      lastEnded: this.lastEnded,
      teardown: this.teardown?.id ?? null,
      watermark: this.watermark,
      transcription: this.transcription,
      generations: this.generations,
      session: this.session,
      backpressure: this.backpressure,
      pending: this.pending && {
        id: this.pending.id,
        cancelled: this.pending.cancelled,
      },
      executed: this.executed,
    });
  }

  private reply(outcome: string): CommandOutcome {
    return { ok: true, value: { outcome, snapshot: this.snapshot() } };
  }

  private startRefusal(reason: string): CommandOutcome {
    return {
      ok: false,
      error: {
        code: "capture_start_failed",
        message: {
          reason,
          source_index: null,
          sources: [],
          snapshot: this.snapshot(),
        },
      },
    };
  }

  private transcriptionRefusal(reason: string): CommandOutcome {
    return {
      ok: false,
      error: {
        code: "transcription_refused",
        message: { reason, snapshot: this.snapshot() },
      },
    };
  }

  private staleCommand(
    reason: "stale_attachment" | "out_of_order",
  ): CommandOutcome {
    return {
      ok: false,
      error: {
        code: "stale_command",
        message: { reason, snapshot: this.snapshot() },
      },
    };
  }

  /** The id an ordered command carries; a breach without one. */
  private commandOf(
    cmd: string,
    value: unknown,
  ): CaptureId | { refusal: CommandOutcome } {
    const command = idPair(value);
    if (command !== null) return command;
    this.breach(`4: ${cmd} without a command id`);
    return { refusal: { ok: false, error: transportFailure() } };
  }

  /** Item 4: two commands of one attachment never share an id. */
  private sameCommand(cmd: string, command: CaptureId): void {
    if (this.executed.cmd !== cmd) {
      this.breach(
        `4: ${cmd}${idText(command)} reuses the id of ${this.executed.cmd}`,
      );
    }
  }

  /**
   * Whether start or New Session `cmd`, numbered `value`, is executed: one
   * of an earlier attachment is refused `stale_attachment`, one below the
   * newest command executed `out_of_order`; a repeated delivery of the
   * newest is the command's own to answer.
   */
  private admitStart(cmd: string, value: unknown): Admission {
    const command = this.commandOf(cmd, value);
    if ("refusal" in command) return command;
    if (command.epoch !== this.epoch) {
      return { refusal: this.staleCommand("stale_attachment") };
    }
    const order = compareIds(command, this.executed.id);
    if (order < 0) return { refusal: this.staleCommand("out_of_order") };
    if (order === 0) {
      this.sameCommand(cmd, command);
      return { command, repeat: true };
    }
    this.executed = { id: command, cmd };
    return { command, repeat: false };
  }

  /**
   * Whether stop `cmd`, numbered `value`, is executed: every one of the
   * current attachment is, however late, acting only on what was started
   * before it; one of an earlier attachment is refused `stale_attachment`.
   */
  private admitStop(cmd: string, value: unknown): Admission {
    const command = this.commandOf(cmd, value);
    if ("refusal" in command) return command;
    if (command.epoch !== this.epoch) {
      return { refusal: this.staleCommand("stale_attachment") };
    }
    const order = compareIds(command, this.executed.id);
    if (order > 0) this.executed = { id: command, cmd };
    if (order === 0) this.sameCommand(cmd, command);
    return { command, repeat: order === 0 };
  }

  /** Execute one delivery of `cmd`, with any fault armed for it. */
  execute(
    cmd: string,
    args: unknown,
    answer: (outcome: CommandOutcome) => void,
  ): CommandOutcome {
    switch (cmd) {
      case "capture_attach":
        if (this.nextAttachFails) {
          // Lost in the transport: the attach never ran.
          this.nextAttachFails = false;
          return { ok: false, error: transportFailure() };
        }
        return this.run(cmd, args, answer);
      case "stop_capture": {
        // Only a Stop that crosses the IPC can fail in transport.
        const failure = this.nextStopFails;
        this.nextStopFails = null;
        if (failure === "transport") {
          return { ok: false, error: transportFailure() };
        }
        return this.stopCommand(args, failure === "cleanup", answer);
      }
      case "start_transcribe": {
        const fails = this.nextTranscriptionFails;
        this.nextTranscriptionFails = false;
        return this.startTranscribe(args, fails);
      }
      default:
        return this.run(cmd, args, answer);
    }
  }

  /** Execute one delivery of `cmd` over a working transport. */
  run(
    cmd: string,
    args: unknown,
    answer: (outcome: CommandOutcome) => void,
  ): CommandOutcome {
    switch (cmd) {
      case "capture_attach":
        return this.attach(stringArg(args, "realm"));
      case "start_capture": {
        const id = idPair(arg(args, "id"));
        if (id === null) throw new Error("start_capture without an id");
        return this.start(id, answer);
      }
      case "stop_capture":
        return this.stopCommand(args, false, answer);
      case "start_transcribe":
        return this.startTranscribe(args, false);
      case "stop_transcribe":
        return this.stopTranscribe(args);
      case "get_pipeline_status":
        return { ok: true, value: this.snapshot() };
      case "new_session_cmd":
        return this.rotate(args);
      default:
        throw new Error(`not a capture command: ${cmd}`);
    }
  }

  /**
   * Deliver `cmd` again as a probe, its reply discarded: nothing it leaves
   * waiting (a repeated start's wait for the preparing one, a Stop's wait
   * for a teardown) stays behind, so no later commit or teardown answers a
   * delivery the scheduler never chose.
   */
  replay(cmd: string, args: unknown): void {
    const startWaiters = this.pending?.waiters.length ?? 0;
    const teardownWaiters = this.teardown?.waiters.length ?? 0;
    this.run(cmd, args, noAnswer);
    this.pending?.waiters.splice(startWaiters);
    this.teardown?.waiters.splice(teardownWaiters);
  }

  private attach(realm: string | null): CommandOutcome {
    if (realm === null) throw new Error("capture_attach without a realm");
    // The attached realm's attach is idempotent; a superseded realm's late
    // one is refused and changes nothing; another one supersedes it.
    if (realm !== this.attachedRealm) {
      if (Object.hasOwn(this.superseded, realm)) {
        return { ok: false, error: { code: "capture_attach_superseded" } };
      }
      this.supersede(realm);
    }
    return {
      ok: true,
      value: { epoch: this.epoch, snapshot: this.snapshot() },
    };
  }

  /**
   * A new attachment: a new epoch, every id of the earlier ones retired,
   * the start the previous attachment left preparing cancelled, and its
   * commands numbered from 1 again.
   */
  private supersede(realm: string): void {
    if (this.attachedRealm !== null) {
      this.superseded[this.attachedRealm] = true;
    }
    this.attachedRealm = realm;
    this.epoch += 1;
    this.executed = {
      id: { epoch: this.epoch, seq: 0 },
      cmd: "capture_attach",
    };
    this.watermark = maxId(this.watermark, { epoch: this.epoch, seq: 0 });
    if (this.pending !== null && !this.pending.cancelled) {
      this.pending.cancelled = true;
      this.capture = {
        id: this.pending.id,
        phase: "stopping",
        committed: false,
      };
    }
    this.publishIfChanged();
  }

  private start(
    id: CaptureId,
    answer: (outcome: CommandOutcome) => void,
  ): CommandOutcome {
    // Identity first, whatever its epoch: a repeat of the live start reports
    // it, and a repeat of the preparing start waits for that start's outcome.
    if (this.capture.phase === "running" && sameId(this.capture.id, id)) {
      if (this.defects.repeatedStartEndsLive) {
        this.revision += 1;
        this.breach(`4: idle${idText(id)} stated while it was running`);
        return {
          ok: false,
          error: {
            code: "capture_start_failed",
            message: {
              reason: "cancelled",
              source_index: null,
              sources: [],
              snapshot: {
                ...this.snapshot(),
                capture_state: { id, phase: "idle", committed: false },
              },
            },
          },
        };
      }
      return this.reply("repeated");
    }
    if (this.pending !== null && sameId(this.pending.id, id)) {
      const waiter = { answer, repeat: true };
      this.pending.waiters.push(waiter);
      return { deferred: true, repeat: waiter };
    }
    const admitted = this.admitStart("start_capture", id);
    if ("refusal" in admitted) return admitted.refusal;
    // A repeat of a start that ended or was refused, or one a Stop retired.
    if (admitted.repeat || compareIds(id, this.watermark) <= 0) {
      return this.startRefusal("cancelled");
    }
    // Registered, refused or not, it can never begin later.
    this.watermark = id;
    if (this.capture.phase !== "idle") {
      this.publishIfChanged();
      return this.startRefusal(
        this.capture.phase === "stopping"
          ? "previous_capture_stopping"
          : "already_running",
      );
    }
    this.capture = { id, phase: "pending", committed: false };
    this.transcription = null;
    this.backpressure = [];
    this.pending = {
      id,
      cancelled: false,
      waiters: [{ answer, repeat: false }],
    };
    this.publish();
    return { deferred: true, repeat: null };
  }

  /** The pending start's preparation finished: it commits unless cancelled. */
  commit(): void {
    const pending = this.pending;
    if (pending === null) return;
    this.pending = null;
    if (pending.cancelled) {
      // Its cleanup: what was torn down is idle now, showing the newest
      // retired id, and it ended without committing.
      if (sameId(this.capture.id, pending.id)) {
        this.capture = {
          id: this.retiredMark(),
          phase: "idle",
          committed: false,
        };
      }
      this.lastEnded = {
        id: pending.id,
        committed: false,
        session_id: this.session.id,
      };
      this.publishIfChanged();
      for (const waiter of pending.waiters) {
        waiter.answer(this.startRefusal("cancelled"));
      }
      return;
    }
    this.capture = { id: pending.id, phase: "running", committed: true };
    this.publish();
    for (const waiter of pending.waiters) {
      waiter.answer(this.reply(waiter.repeat ? "repeated" : "started"));
    }
  }

  /**
   * A repeated delivery's bounded wait for the preparing start expired:
   * unless that start settled first, it answers `still_preparing`.
   */
  expire(waiter: Waiter): void {
    const waiters = this.pending?.waiters;
    const index = waiters?.indexOf(waiter) ?? -1;
    if (waiters === undefined || index < 0) return;
    waiters.splice(index, 1);
    waiter.answer(this.startRefusal("still_preparing"));
  }

  private stopCommand(
    args: unknown,
    cleanupFails: boolean,
    answer: (outcome: CommandOutcome) => void,
  ): CommandOutcome {
    const admitted = this.admitStop("stop_capture", arg(args, "command"));
    if ("refusal" in admitted) return admitted.refusal;
    // However late, it ends only what was started before it; a repeated
    // delivery runs again, ending nothing more.
    return this.stop(
      {
        through: this.defects.stopEndsNewest ? this.newest() : admitted.command,
      },
      cleanupFails,
      answer,
    );
  }

  /**
   * The tray's target, as its click reads it: the newest id the snapshot
   * names.
   */
  trayTarget(): CaptureId {
    const { capture_state, retired_through } = this.snapshot();
    return maxId(capture_state.id, retired_through);
  }

  /** The newest id the backend knows: what the tray ends through. */
  private newest(): CaptureId {
    return maxId(this.retiredMark(), this.capture.id);
  }

  /**
   * Every id no start can begin at or below, as Rust states it: the
   * watermark, or the newest command executed, of any kind, if newer.
   */
  private retiredMark(): CaptureId {
    return maxId(this.watermark, this.executed.id);
  }

  /**
   * As Rust's `admit`: an admitted command other than a capture start or
   * stop (whose own publish says it) retires every id at or below it, and
   * the snapshot says so at once, so no later delivery changes it.
   */
  private announceAdmission(): void {
    if (this.capture.phase === "idle") {
      this.capture = {
        id: this.retiredMark(),
        phase: "idle",
        committed: false,
      };
    }
    this.publishIfChanged();
  }

  /**
   * End every capture up to what `target` names. A committed one covered
   * is torn down: the Stop is answered when its teardown finishes
   * ({@link finishTeardown}), as is one that finds it under way.
   */
  stop(
    target: StopTarget,
    cleanupFails = false,
    answer: (outcome: CommandOutcome) => void = noAnswer,
  ): CommandOutcome {
    const through = "through" in target ? target.through : this.newest();
    // Accepted: no start at or below it registers from now on, a pending
    // one is cancelled (stopping, uncommitted), and the committed capture
    // it covers reads as stopping before anything is torn down. Its
    // transcription stays until the teardown drained the queued audio, as
    // Rust's `end_capture` does.
    this.watermark = maxId(this.watermark, through);
    const pending = this.pending;
    const cancels =
      pending !== null &&
      !pending.cancelled &&
      compareIds(pending.id, through) <= 0;
    if (cancels) {
      pending.cancelled = true;
      this.capture = { id: pending.id, phase: "stopping", committed: false };
    }
    const { id: shown, phase } = this.capture;
    const accepts = phase === "running" && compareIds(shown, through) <= 0;
    if (accepts) {
      this.capture = { id: shown, phase: "stopping", committed: true };
      this.teardown = { id: shown, waiters: [] };
    }
    this.publishIfChanged();
    const teardown = this.teardown;
    if (teardown !== null && compareIds(teardown.id, through) <= 0) {
      teardown.waiters.push({
        answer,
        outcome: accepts ? "stopped" : "not_running",
        cleanupFails: accepts && cleanupFails,
      });
      return { deferred: true, repeat: null };
    }
    return this.reply(cancels ? "stopped" : "not_running");
  }

  /**
   * The teardown finished: the capture is idle and ended, whether or not
   * its cleanup failed (that Stop then fails with the snapshot after).
   */
  finishTeardown(): void {
    const teardown = this.teardown;
    if (teardown === null) return;
    this.teardown = null;
    this.end();
    for (const waiter of teardown.waiters) {
      waiter.answer(
        waiter.cleanupFails
          ? {
              ok: false,
              error: {
                code: "capture_stop_failed",
                message: { snapshot: this.snapshot() },
              },
            }
          : this.reply(waiter.outcome),
      );
    }
  }

  /** The committed capture shown ends. */
  private end(): void {
    this.lastEnded = {
      id: this.capture.id,
      committed: true,
      session_id: this.session.id,
    };
    // Idle shows the newest retired id: after a Stop, its command id.
    this.capture = { id: this.retiredMark(), phase: "idle", committed: false };
    this.transcription = null;
    this.backpressure = [];
    this.publish();
  }

  /** The live capture's last source died; reconciliation ends it. */
  sourceDies(): void {
    if (this.capture.phase !== "running") return;
    this.capture = { id: this.capture.id, phase: "stopping", committed: true };
    this.publish();
    this.end();
  }

  private startTranscribe(args: unknown, spawnFails: boolean): CommandOutcome {
    const before = this.executed;
    const admitted = this.admitStart("start_transcribe", arg(args, "command"));
    if ("refusal" in admitted) return admitted.refusal;
    this.announceAdmission();
    // A repeated delivery of this command starts nothing.
    if (admitted.repeat) return this.reply("repeated");
    const id = idPair(arg(args, "captureId"));
    if (
      id === null ||
      this.capture.phase !== "running" ||
      !sameId(this.capture.id, id)
    ) {
      return this.transcriptionRefusal("capture_not_running");
    }
    // The credential preflight: refused without a snapshot, the command
    // spent all the same.
    if (!this.credentialPresent) {
      if (this.defects.credentialRefusalKeepsCommand) this.executed = before;
      return {
        ok: false,
        error: {
          code: "credential_missing",
          message: { key: "deepgram_api_key" },
        },
      };
    }
    // A new command while this capture transcribes starts nothing either.
    if (this.transcription !== null && sameId(this.transcription.capture, id)) {
      return this.reply("repeated");
    }
    this.generations += 1;
    this.transcription = { capture: id, generation: this.generations };
    this.publish();
    if (spawnFails) {
      // Its speech thread could not start: undone, the generation spent.
      this.transcription = null;
      this.publish();
      return this.transcriptionRefusal("start_failed");
    }
    return this.reply("started");
  }

  private stopTranscribe(args: unknown): CommandOutcome {
    const admitted = this.admitStop("stop_transcribe", arg(args, "command"));
    if ("refusal" in admitted) return admitted.refusal;
    this.announceAdmission();
    // Addressed: only that capture's generation, however late.
    const id = idPair(arg(args, "captureId"));
    const current = this.transcription;
    if (
      current === null ||
      id === null ||
      !sameId(current.capture, id) ||
      current.generation !== numberArg(args, "generation")
    ) {
      return this.reply("not_running");
    }
    this.transcription = null;
    this.publish();
    return this.reply("stopped");
  }

  private rotate(args: unknown): CommandOutcome {
    const admitted = this.admitStart("new_session_cmd", arg(args, "command"));
    if ("refusal" in admitted) return admitted.refusal;
    this.announceAdmission();
    // A repeated delivery answers the current session, rotating nothing.
    if (admitted.repeat) return { ok: true, value: this.session.id };
    if (this.capture.phase !== "idle" || this.pending !== null) {
      return {
        ok: false,
        error: {
          code: "session_invalid",
          message: { reason: "capture is running" },
        },
      };
    }
    const epoch = this.session.epoch + 1;
    this.session = { id: `session-${epoch}`, epoch };
    this.publish();
    return { ok: true, value: this.session.id };
  }

  /** A running capture's first source starts or stops dropping chunks. */
  toggleBackpressure(): void {
    if (this.capture.phase !== "running") return;
    const id = this.capture.id;
    this.backpressure =
      this.backpressure.length > 0 ? [] : [{ capture: id, source_index: 0 }];
    this.publish();
  }

  /** A transcribed capture produces a segment. */
  speak(): void {
    if (this.transcription === null) return;
    const id = `seg-${this.segments.length + 1}`;
    this.segments.push({ id, session: this.session.epoch });
    this.emit("transcript-update", {
      id,
      source_id: "system-default",
      speaker_id: null,
      speaker_label: null,
      text: id,
      start_time: 0,
      end_time: 1,
      confidence: 1,
    });
  }

  /** The notes projection of the current session is materialized again. */
  materializeNotes(): void {
    this.notesSequence += 1;
    this.emit("materialized-notes-update", {
      schema_version: 1,
      session_id: this.session.id,
      last_sequence: this.notesSequence,
      notes: [],
    });
  }

  /**
   * Another window attaches, superseding this one's attachment, and starts
   * a capture when none is held: two live realms, outside the supported
   * configuration (the product has one window).
   */
  foreignStart(): void {
    this.foreignWindows += 1;
    this.supersede(`foreign-${this.foreignWindows}`);
    if (this.capture.phase !== "idle") return;
    const id = { epoch: this.epoch, seq: 1 };
    this.watermark = id;
    this.capture = { id, phase: "pending", committed: false };
    this.transcription = null;
    this.backpressure = [];
    this.publish();
    this.capture = { id, phase: "running", committed: true };
    this.publish();
  }

  /** The backend holds a capture: registered, owned or being torn down. */
  get holdsCapture(): boolean {
    return this.capture.phase !== "idle" || this.pending !== null;
  }
}

// ── The network and the scheduler ────────────────────────────────────────

interface Invocation {
  realm: number;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

type Message =
  | {
      kind: "command";
      seq: number;
      realm: number;
      cmd: string;
      args: unknown;
      invocation: Invocation;
      deliveries: number;
      /**
       * Its invocation was already answered with a failure: every delivery
       * still runs, its reply discarded.
       */
      orphaned: boolean;
    }
  | {
      kind: "reply";
      seq: number;
      cmd: string;
      invocation: Invocation;
      outcome: { ok: true; value: unknown } | { ok: false; error: unknown };
      /** The backend's state when the command was delivered. */
      before: PipelineStatus;
      /** A fault already replaced it. */
      faulted: boolean;
    }
  | {
      kind: "event";
      seq: number;
      realm: number;
      name: string;
      payload: unknown;
    }
  | { kind: "subscribe"; seq: number; realm: number }
  | { kind: "commit"; seq: number }
  | { kind: "expire"; seq: number; waiter: Waiter }
  /** The tray's Stop task, its target taken when it was clicked. */
  | { kind: "tray"; seq: number; through: CaptureId }
  /** The teardown of the committed capture a Stop accepted finishes. */
  | { kind: "teardown"; seq: number };

/** The commands the model backend answers; every other one resolves now. */
const CAPTURE_COMMANDS: Record<string, true> = {
  capture_attach: true,
  start_capture: true,
  stop_capture: true,
  start_transcribe: true,
  stop_transcribe: true,
  get_pipeline_status: true,
  new_session_cmd: true,
};

/**
 * The capture-control commands a repeated delivery must change nothing for
 * (item 3). New Session is one: it names its command id, so a repeated
 * delivery rotates nothing.
 */
const IDEMPOTENT_COMMANDS: Record<string, true> = {
  capture_attach: true,
  start_capture: true,
  stop_capture: true,
  start_transcribe: true,
  stop_transcribe: true,
  new_session_cmd: true,
};

/** The commands whose reply names a closed outcome. */
const OUTCOMES: Record<string, Record<string, true>> = {
  start_capture: { started: true, repeated: true },
  start_transcribe: { started: true, repeated: true },
  stop_capture: { stopped: true, not_running: true },
  stop_transcribe: { stopped: true, not_running: true },
};

/** The ordered commands, by the argument their command id travels in. */
const COMMAND_ID_ARGS: Record<string, "id" | "command"> = {
  start_capture: "id",
  stop_capture: "command",
  start_transcribe: "command",
  stop_transcribe: "command",
  new_session_cmd: "command",
};

/** The command id of an ordered command; null for any other. */
function commandIdOf(cmd: string, args: unknown): CaptureId | null {
  const key = COMMAND_ID_ARGS[cmd];
  return key === undefined ? null : idPair(arg(args, key));
}

/** The closed reasons a capture start fails for. */
const START_FAILURE_REASONS: Record<string, true> = {
  invalid_source: true,
  permission_denied: true,
  device_unavailable: true,
  unsupported: true,
  backend_unavailable: true,
  startup_timeout: true,
  worker_exited: true,
  cancelled: true,
  still_preparing: true,
  already_running: true,
  previous_capture_stopping: true,
  previous_capture_reconciling: true,
};

/** The closed reasons an ordered command was not executed. */
const STALE_REASONS: Record<string, true> = {
  stale_attachment: true,
  out_of_order: true,
};

/** What the simulation reads from one renderer realm. */
export interface RendererView {
  /** The applied snapshot's revision (-1 before any). */
  revision: number;
  captureStatus: CapturePhase;
  /** The capture the applied snapshot names. */
  captureId: CaptureId;
  isCapturing: boolean;
  isTranscribing: boolean;
  backpressuredSources: string[];
  sessionEpoch: number;
  /** The state is shown as unknown. */
  unknown: boolean;
  /** A Start's spinner is on. */
  startInFlight: boolean;
  /** The toggle offers Start (enabled) or Stop. */
  startOffered: boolean;
  stopOffered: boolean;
  /** A periodic read of the backend's state is scheduled. */
  readScheduled: boolean;
  /** The live transcript's segment ids. */
  transcriptIds: string[];
  /** The session whose materialized notes are shown, if any. */
  notesSession: string | null;
  /**
   * The sessions the window landed on (navigated to) after a capture ended,
   * in order, since this realm loaded.
   */
  landings: string[];
  /**
   * The sessions given an optimistic "Finalizing…" row, in order: only
   * landings whose live data this realm held.
   */
  rows: string[];
  /** A Stop was pressed and is not numbered yet (it waits for an attach). */
  stopUnsent: boolean;
}

export interface RendererRealm {
  view(): RendererView;
  pressStart(): void;
  pressStop(): void;
  pressStopTranscription(): void;
  newSession(): void;
  /** A focus, visibility change or timer: read the backend's state again. */
  reconcile(): void;
  /** Unmount the realm's hooks; its pending replies never arrive. */
  unload(): void;
}

/** Builds a realm whose `invoke` and `listen` go through `net`. */
export type RealmFactory = (net: RealmNet) => Promise<RendererRealm>;

/** The mocked IPC a realm's `invoke` and `listen` call. */
export interface RealmNet {
  invoke(cmd: string, args?: unknown): Promise<unknown>;
  listen(name: string, handler: (event: unknown) => void): Promise<() => void>;
}

export interface Budgets {
  starts: number;
  stops: number;
  reloads: number;
  trayStops: number;
  sourceDeaths: number;
  newSessions: number;
  /** Stops whose cleanup does not finish. */
  cleanupFailures: number;
  /** Stops lost in the transport before they ran. */
  stopTransportFailures: number;
  /**
   * Ordered commands whose invocation fails in the transport while the
   * command is still delivered later, for the first time.
   */
  lateDeliveries: number;
  /**
   * Ordered commands whose invocation is refused with a code the contract
   * does not name, beside the backend's current snapshot, while the
   * command is still delivered later.
   */
  unknownRefusals: number;
  /** Times the transcription credential is removed, then restored. */
  credentialLosses: number;
  /** Attaches whose delivery fails in the transport. */
  attachFailures: number;
  /** Transcription starts whose speech thread cannot start. */
  transcriptionFailures: number;
  /** Status snapshots a slower thread emits late. */
  staleSnapshots: number;
  /** Commands that may be delivered twice. */
  duplicates: number;
  /** `pipeline-status` emissions the transport drops. */
  drops: number;
  /** Replies lost in the transport after their command ran. */
  lostReplies: number;
  /** Replies that arrive unreadable. */
  unreadableReplies: number;
  /** Focus, visibility or timer status reads. */
  reconciles: number;
  /** Segments a transcribed capture produces. */
  speech: number;
  /** Materialized notes of the current session. */
  notes: number;
  /** Backpressure changes on the running capture. */
  backpressures: number;
  /** Captures another window attaches and starts. */
  foreignStarts: number;
  /** Stop Transcription presses. */
  stopTranscriptions: number;
}

export const NO_BUDGET: Budgets = {
  starts: 0,
  stops: 0,
  reloads: 0,
  trayStops: 0,
  sourceDeaths: 0,
  newSessions: 0,
  cleanupFailures: 0,
  stopTransportFailures: 0,
  lateDeliveries: 0,
  unknownRefusals: 0,
  credentialLosses: 0,
  attachFailures: 0,
  transcriptionFailures: 0,
  staleSnapshots: 0,
  duplicates: 0,
  drops: 0,
  lostReplies: 0,
  unreadableReplies: 0,
  reconciles: 0,
  speech: 0,
  notes: 0,
  backpressures: 0,
  foreignStarts: 0,
  stopTranscriptions: 0,
};

/** A transition, and how far it departs from delivering oldest first. */
export interface ChoiceInfo {
  label: string;
  /** Older messages it overtakes; 0 for actions. */
  delay: number;
}

interface Choice {
  label: string;
  delay?: number;
  apply: () => Promise<void> | void;
}

/** A Promise turn for every await an action can chain. */
async function settle(): Promise<void> {
  for (let i = 0; i < 64; i += 1) await Promise.resolve();
}

/** The snapshot a delivered reply value or refusal carries, if any. */
function deliveredSnapshot(value: unknown): PipelineStatus | null {
  if (isPipelineStatus(value)) return value;
  if (typeof value !== "object" || value === null) return null;
  for (const key of ["snapshot", "message"] as const) {
    if (key in value) {
      const inner = deliveredSnapshot(Reflect.get(value, key));
      if (inner !== null) return inner;
    }
  }
  return null;
}

/**
 * Whether a delivered reply tells its command's outcome: a reply with an
 * outcome in the command's closed set and a snapshot, or a refusal the
 * contract names for it beside a readable snapshot (`stale_command` with a
 * closed reason; `capture_start_failed` with a closed reason for a start;
 * `capture_stop_failed` for a stop). Any other refusal tells nothing,
 * whatever snapshot it carries.
 */
function tells(
  cmd: string,
  outcome: { ok: true; value: unknown } | { ok: false; error: unknown },
): boolean {
  if (!outcome.ok) {
    const { error } = outcome;
    if (
      typeof error !== "object" ||
      error === null ||
      !("code" in error) ||
      !("message" in error)
    ) {
      return false;
    }
    const { code, message } = error;
    if (
      typeof message !== "object" ||
      message === null ||
      !("snapshot" in message) ||
      !isPipelineStatus(message.snapshot)
    ) {
      return false;
    }
    const reason =
      "reason" in message && typeof message.reason === "string"
        ? message.reason
        : "";
    switch (code) {
      case "stale_command":
        return Object.hasOwn(STALE_REASONS, reason);
      case "capture_start_failed":
        return (
          cmd === "start_capture" &&
          Object.hasOwn(START_FAILURE_REASONS, reason)
        );
      case "capture_stop_failed":
        return cmd === "stop_capture";
      default:
        return false;
    }
  }
  const { value } = outcome;
  return (
    typeof value === "object" &&
    value !== null &&
    "outcome" in value &&
    "snapshot" in value &&
    typeof value.outcome === "string" &&
    Object.hasOwn(OUTCOMES[cmd] ?? {}, value.outcome) &&
    isPipelineStatus(value.snapshot)
  );
}

/**
 * Whether the window shows `status` as recording: a running capture, or a
 * committed one stopping, whatever the window saw of it before (a reload
 * during the teardown shows it recording too). A start cancelled before it
 * committed never records.
 */
function records(status: PipelineStatus): boolean {
  const { phase, committed } = status.capture_state;
  return phase === "running" || (phase === "stopping" && committed);
}

/**
 * The committed capture whose end `status` shows and `previous`, the
 * snapshot applied before it, did not: the window lands on its session.
 * Nothing lands on a realm's first snapshot (what ended before it was not
 * seen to end).
 */
function endedBetween(
  previous: PipelineStatus | null,
  status: PipelineStatus,
): EndedCapture | null {
  const ended = status.last_ended;
  if (previous === null || ended === null || !ended.committed) return null;
  const before = previous.last_ended;
  return before === null || compareIds(ended.id, before.id) > 0 ? ended : null;
}

/** What the window must display for a snapshot, derived independently. */
function displayOf(status: PipelineStatus): string {
  const { id, phase } = status.capture_state;
  return JSON.stringify({
    revision: status.revision,
    captureStatus: phase,
    captureId: idText(id),
    isCapturing: records(status),
    isTranscribing: status.transcription !== null,
    backpressured: status.backpressure
      .filter((entry) => sameId(entry.capture, id))
      .map((entry) => `${id.epoch}.${id.seq}/${entry.source_index}`)
      .sort(),
    sessionEpoch: status.session.epoch,
  });
}

function displayed(view: RendererView): string {
  return JSON.stringify({
    revision: view.revision,
    captureStatus: view.captureStatus,
    captureId: idText(view.captureId),
    isCapturing: view.isCapturing,
    isTranscribing: view.isTranscribing,
    backpressured: [...view.backpressuredSources].sort(),
    sessionEpoch: view.sessionEpoch,
  });
}

/** What a stop may end: the capture shown and the start preparing, before it runs. */
interface StopBefore {
  capture: { id: CaptureId; phase: CapturePhase; committed: boolean };
  pending: { id: CaptureId; cancelled: boolean } | null;
}

export class CaptureSimulation {
  readonly backend: ModelBackend;
  private messages: Message[] = [];
  private seq = 0;
  private realmNumber = 0;
  private realm: RendererRealm | null = null;
  private handlers = new Map<string, (event: unknown) => void>();
  private subscribed = false;
  private pendingListens: Array<() => void> = [];
  private budgets: Budgets;
  /** The highest-revision snapshot delivered to the loaded realm. */
  private highest: PipelineStatus | null = null;
  /**
   * The sessions the loaded realm must have landed on: the session of each
   * committed capture whose end a snapshot it applied shows, and the one
   * before it did not.
   */
  private landings: string[] = [];
  /** Segments the loaded realm must show: spoken to it since its last Start. */
  private owedSegments: Array<{ id: string; session: number }> = [];
  /**
   * The loaded realm's starts no reply has told the outcome of: each is
   * unsettled until a delivered snapshot settles it.
   */
  private untoldStarts: Array<{ invocation: Invocation; id: CaptureId }> = [];
  /**
   * The loaded realm's Stops whose reply has not arrived: each unsettled
   * until then, or until a delivered snapshot settles it.
   */
  private stopsInFlight: Array<{
    invocation: Invocation;
    id: CaptureId | null;
  }> = [];
  /**
   * The loaded realm's Stop commands whose reply told nothing: each
   * unsettled until a read that began after it, or a later Stop's told
   * reply, settles it.
   */
  private untoldStops: CaptureId[] = [];
  /** The untold Stops each of the loaded realm's status reads may settle. */
  private readsBegun = new Map<Invocation, CaptureId[]>();
  /** The command each of the loaded realm's Stop invocations sent. */
  private stopCommands = new Map<Invocation, CaptureId>();
  /**
   * Every capture-control delivery that ran over a working transport, in
   * order: each is delivered again after every later command (item 3).
   */
  private delivered: Array<{ cmd: string; args: unknown }> = [];
  /** The user's last capture action, for the intent invariant. */
  private lastIntent: "start" | "stop" | null = null;
  /**
   * The last Stop's intent cannot hold: it did not complete, as far as the
   * latest delivery of the last Stop command it sent says.
   */
  private lastStopUnreliable = false;
  /** The newest command id the loaded realm's last Stop press sent. */
  private lastStopId: CaptureId | null = null;
  /**
   * The newest ordered command delivered over a working transport: one
   * older delivered for the first time is late (item 9).
   */
  private newestDelivered: CaptureId | null = null;
  /**
   * The loaded realm's last Start press, and the first step since that
   * offered no Stop: a start the realm sends later, with no press, shows
   * that press was never settled (oracle 7).
   */
  private startPress: { noStop: string | null } | null = null;
  /** The label of the step being taken. */
  private stepping: string | null = null;
  /** Oracle failures seen after some step, the first of each oracle. */
  private stepFailures: string[] = [];
  /** Model breaches already reported. */
  private reportedBreaches = 0;
  readonly trace: string[] = [];

  constructor(
    private readonly factory: RealmFactory,
    budgets: Budgets,
    readonly defects: BackendDefects = {},
  ) {
    this.budgets = { ...budgets };
    this.backend = new ModelBackend(
      (name, payload) => this.emit(name, payload),
      defects,
    );
  }

  private push(message: Message): void {
    this.messages.push(message);
  }

  private nextSeq(): number {
    this.seq += 1;
    return this.seq;
  }

  private emit(name: string, payload: unknown): void {
    // An event sent before the realm's listeners subscribed is lost.
    if (!this.subscribed) return;
    if (name === "transcript-update") {
      const segment = this.backend.segments.at(-1);
      if (segment) this.owedSegments.push(segment);
    }
    this.push({
      kind: "event",
      seq: this.nextSeq(),
      realm: this.realmNumber,
      name,
      payload,
    });
  }

  /** The IPC of realm `realm`. */
  private netFor(realm: number): RealmNet {
    return {
      invoke: (cmd, args) => {
        if (!(cmd in CAPTURE_COMMANDS)) return Promise.resolve(undefined);
        return new Promise((resolve, reject) => {
          const invocation = { realm, resolve, reject };
          if (realm === this.realmNumber) {
            const id = commandIdOf(cmd, args);
            if (cmd === "start_capture" && id !== null) {
              this.untoldStarts.push({ invocation, id });
              // Every start is sent by a press: one sent in another step is
              // a retry, and its press was never settled.
              if (this.stepping !== "press Start") {
                const noStop = this.startPress?.noStop ?? null;
                this.stepFailure(
                  `7: start ${idText(id)} was sent with no Start press${noStop === null ? "" : `, though after "${noStop}" no Stop was offered while its press was unsettled`}`,
                );
              }
            } else if (cmd === "stop_capture") {
              this.stopsInFlight.push({ invocation, id });
              if (id !== null) {
                this.stopCommands.set(invocation, id);
                this.lastStopId =
                  this.lastStopId === null ? id : maxId(this.lastStopId, id);
              }
            } else if (cmd === "get_pipeline_status") {
              this.readsBegun.set(invocation, [...this.untoldStops]);
            }
          }
          this.push({
            kind: "command",
            seq: this.nextSeq(),
            realm,
            cmd,
            args,
            invocation,
            deliveries: 0,
            orphaned: false,
          });
        });
      },
      listen: (name, handler) =>
        new Promise((resolve) => {
          const unlisten = () => {
            if (this.realmNumber === realm) this.handlers.delete(name);
          };
          this.handlers.set(name, handler);
          this.pendingListens.push(() => resolve(unlisten));
        }),
    };
  }

  async loadRealm(): Promise<void> {
    this.realm?.unload();
    this.realmNumber += 1;
    this.handlers = new Map();
    this.subscribed = false;
    this.pendingListens = [];
    this.highest = null;
    this.landings = [];
    this.startPress = null;
    this.owedSegments = [];
    this.untoldStarts = [];
    this.stopsInFlight = [];
    this.untoldStops = [];
    this.readsBegun = new Map();
    this.stopCommands = new Map();
    this.realm = await this.factory(this.netFor(this.realmNumber));
    this.push({
      kind: "subscribe",
      seq: this.nextSeq(),
      realm: this.realmNumber,
    });
    await settle();
  }

  /** Unmount the loaded realm: nothing of this run outlives it. */
  close(): void {
    this.realm?.unload();
    this.realm = null;
  }

  view(): RendererView {
    if (this.realm === null) throw new Error("no realm loaded");
    return this.realm.view();
  }

  /**
   * The ids of the loaded realm's starts that nothing has settled. As in
   * the store, a snapshot settles a start when it is applied (or, for a
   * start whose reply told nothing, when that reply arrives): one applied
   * before the start was sent settles nothing in flight.
   */
  get unsettledStarts(): CaptureId[] {
    return this.untoldStarts.map((start) => start.id);
  }

  private observe(status: PipelineStatus | null): void {
    if (status === null) return;
    if (this.highest === null || status.revision > this.highest.revision) {
      const ended = endedBetween(this.highest, status);
      if (ended !== null) this.landings.push(ended.session_id);
      this.highest = status;
      this.untoldStarts = this.untoldStarts.filter(
        (start) => !settles(status, start.id),
      );
      // A Stop is settled once the window applies a snapshot that leaves
      // nothing it could end, whether or not its reply ever arrives.
      this.stopsInFlight = this.stopsInFlight.filter(
        (stop) => stop.id === null || !stopSettles(status, stop.id),
      );
    }
  }

  /**
   * What an answer to the loaded realm settles of its own commands, after
   * the snapshot it carries was applied.
   */
  private settleOwn(
    cmd: string,
    invocation: Invocation,
    outcome: { ok: true; value: unknown } | { ok: false; error: unknown },
  ): void {
    const told = tells(cmd, outcome);
    if (cmd === "start_capture") {
      this.untoldStarts = this.untoldStarts.filter(
        (start) =>
          start.invocation !== invocation ||
          (!told && !settles(this.highest, start.id)),
      );
    } else if (cmd === "stop_capture") {
      this.stopsInFlight = this.stopsInFlight.filter(
        (inFlight) => inFlight.invocation !== invocation,
      );
      // Its command, even if a snapshot settled the Stop before this answer.
      const id = this.stopCommands.get(invocation) ?? null;
      this.stopCommands.delete(invocation);
      if (id !== null) {
        // An executed Stop settles every earlier command's lost outcome: a
        // late delivery of one ends only what this one already ended. A
        // stale one settles only itself.
        const executed =
          told &&
          (outcome.ok ||
            (typeof outcome.error === "object" &&
              outcome.error !== null &&
              "code" in outcome.error &&
              outcome.error.code !== "stale_command"));
        if (executed) {
          this.untoldStops = this.untoldStops.filter(
            (untold) => compareIds(untold, id) > 0,
          );
        } else if (!told) {
          this.untoldStops = [...this.untoldStops, id];
        }
      }
    } else if (cmd === "get_pipeline_status") {
      const settles = this.readsBegun.get(invocation) ?? [];
      this.readsBegun.delete(invocation);
      if (outcome.ok && isPipelineStatus(outcome.value)) {
        this.untoldStops = this.untoldStops.filter(
          (untold) => !settles.some((id) => sameId(id, untold)),
        );
      }
    }
  }

  /**
   * The invocation of `message`, a command of the loaded realm not yet
   * delivered, fails now with `error`; the command is still delivered
   * later, for the first time, its reply discarded.
   */
  private failEarly(
    message: Extract<Message, { kind: "command" }>,
    error: unknown,
  ): void {
    message.orphaned = true;
    this.observe(deliveredSnapshot(error));
    this.settleOwn(message.cmd, message.invocation, { ok: false, error });
    const id = commandIdOf(message.cmd, message.args);
    if (
      message.cmd === "stop_capture" &&
      id !== null &&
      this.lastStopId !== null &&
      sameId(id, this.lastStopId)
    ) {
      this.lastStopUnreliable = true;
    }
    message.invocation.reject(error);
  }

  /** What a stop may end, before it runs: see {@link checkEndsNothingNewer}. */
  private stopBefore(): StopBefore {
    return {
      capture: { ...this.backend.capture },
      pending: this.backend.pending && {
        id: this.backend.pending.id,
        cancelled: this.backend.pending.cancelled,
      },
    };
  }

  /**
   * A stop through `through` ends only what was started before it: never a
   * capture with a bigger id, nor a start with one still preparing.
   */
  private checkEndsNothingNewer(
    label: string,
    through: CaptureId,
    before: StopBefore,
  ): void {
    const backend = this.backend;
    const { capture, pending } = before;
    if (
      (capture.phase === "pending" || capture.phase === "running") &&
      compareIds(capture.id, through) > 0 &&
      JSON.stringify(backend.capture) !== JSON.stringify(capture)
    ) {
      backend.breach(`${label} ended ${idText(capture.id)}, started after it`);
    }
    if (
      pending !== null &&
      !pending.cancelled &&
      compareIds(pending.id, through) > 0 &&
      backend.pending?.cancelled === true
    ) {
      backend.breach(
        `${label} cancelled ${idText(pending.id)}, started after it`,
      );
    }
  }

  /**
   * Item 9: an ordered command delivered for the first time after a later
   * one ran changes nothing, except that a stop still ends what was
   * started before it: never a capture with a bigger id, nor a
   * transcription it does not name.
   */
  private checkLate(
    cmd: string,
    args: unknown,
    command: CaptureId,
    before: {
      key: string;
      stop: StopBefore;
      transcription: TranscriptionSnapshot | null;
    },
  ): void {
    const late = `9: a late first delivery of ${cmd} ${JSON.stringify(args)}`;
    const backend = this.backend;
    if (cmd === "stop_capture") {
      this.checkEndsNothingNewer(late, command, before.stop);
      return;
    }
    if (cmd === "stop_transcribe") {
      const named = idPair(arg(args, "captureId"));
      const { transcription } = before;
      if (
        transcription !== null &&
        (named === null ||
          !sameId(transcription.capture, named) ||
          transcription.generation !== arg(args, "generation")) &&
        JSON.stringify(backend.transcription) !== JSON.stringify(transcription)
      ) {
        backend.breach(`${late} stopped a transcription it does not name`);
      }
      return;
    }
    if (backend.stateKey() !== before.key) {
      backend.breach(`${late} changed the backend`);
    }
  }

  /**
   * Item 3: deliver every earlier capture command again, its reply
   * discarded; none may change anything the backend holds.
   */
  private replayEarlier(): void {
    for (const { cmd, args } of this.delivered) {
      const before = this.backend.stateKey();
      this.backend.replay(cmd, args);
      if (this.backend.stateKey() !== before) {
        this.backend.breach(
          `9: a repeated delivery of ${cmd} ${JSON.stringify(args)} changed the backend`,
        );
      }
    }
  }

  private deliver(message: Message, again: boolean): void {
    switch (message.kind) {
      case "subscribe":
        if (message.realm !== this.realmNumber) return;
        this.subscribed = true;
        for (const resolve of this.pendingListens) resolve();
        this.pendingListens = [];
        return;
      case "event": {
        if (message.realm !== this.realmNumber) return;
        if (message.name === "pipeline-status") {
          this.observe(deliveredSnapshot(message.payload));
        }
        if (message.name === "transcript-update" && this.highest === null) {
          // Untagged content before the first snapshot: that snapshot
          // fences it, as a session rotation does.
          const id = arg(message.payload, "id");
          this.owedSegments = this.owedSegments.filter(
            (segment) => segment.id !== id,
          );
        }
        this.handlers.get(message.name)?.({
          event: message.name,
          id: 0,
          payload: message.payload,
        });
        return;
      }
      case "reply":
        // A reloaded realm's replies never arrive.
        if (message.invocation.realm !== this.realmNumber) return;
        if (message.outcome.ok) {
          this.observe(deliveredSnapshot(message.outcome.value));
          this.settleOwn(message.cmd, message.invocation, message.outcome);
          message.invocation.resolve(message.outcome.value);
        } else {
          this.observe(deliveredSnapshot(message.outcome.error));
          this.settleOwn(message.cmd, message.invocation, message.outcome);
          message.invocation.reject(message.outcome.error);
        }
        return;
      case "commit":
        this.backend.commit();
        return;
      case "expire":
        this.backend.expire(message.waiter);
        return;
      case "tray": {
        // Its target was taken at the click: whenever it runs, it ends
        // nothing started after that.
        const before = this.stopBefore();
        const hadTeardown = this.backend.teardown !== null;
        this.backend.stop(
          this.defects.trayStopTargetsAtDelivery
            ? { tray: true }
            : { through: message.through },
        );
        this.teardownStarted(hadTeardown);
        this.checkEndsNothingNewer(
          `9: a tray Stop clicked through ${idText(message.through)}`,
          message.through,
          before,
        );
        return;
      }
      case "teardown":
        this.backend.finishTeardown();
        return;
      case "command": {
        const first = message.deliveries === 0;
        message.deliveries += 1;
        const before = this.backend.snapshot();
        const command = commandIdOf(message.cmd, message.args);
        const answer = (outcome: CommandOutcome) => {
          if ("deferred" in outcome) return;
          // The last Stop pressed completed only if its latest delivery did.
          if (
            message.cmd === "stop_capture" &&
            command !== null &&
            this.lastStopId !== null &&
            sameId(command, this.lastStopId)
          ) {
            this.lastStopUnreliable = !outcome.ok;
          }
          // Only the last delivery's reply is read, and none once the
          // invocation was answered.
          if (again || message.orphaned) return;
          this.push({
            kind: "reply",
            seq: this.nextSeq(),
            cmd: message.cmd,
            invocation: message.invocation,
            outcome,
            before,
            faulted: false,
          });
        };
        const hadPending = this.backend.pending !== null;
        const hadTeardown = this.backend.teardown !== null;
        // A delivery lost in the transport did not run: it is not repeated
        // below. A Stop whose cleanup fails ran: it ended the capture, and
        // is repeated as every other delivery is.
        const faulted =
          (message.cmd === "capture_attach" && this.backend.nextAttachFails) ||
          (message.cmd === "stop_capture" &&
            this.backend.nextStopFails === "transport");
        const late =
          first &&
          command !== null &&
          this.newestDelivered !== null &&
          compareIds(command, this.newestDelivered) < 0;
        const lateBefore = late
          ? {
              key: this.backend.stateKey(),
              stop: this.stopBefore(),
              transcription: this.backend.transcription,
            }
          : null;
        const outcome = this.backend.execute(message.cmd, message.args, answer);
        if (!hadPending && this.backend.pending !== null) {
          this.push({ kind: "commit", seq: this.nextSeq() });
        }
        this.teardownStarted(hadTeardown);
        // A repeated delivery of a start still preparing waits, boundedly.
        if ("deferred" in outcome && outcome.repeat !== null && !again) {
          this.push({
            kind: "expire",
            seq: this.nextSeq(),
            waiter: outcome.repeat,
          });
        }
        answer(outcome);
        if (lateBefore !== null && command !== null) {
          this.checkLate(message.cmd, message.args, command, lateBefore);
        }
        this.replayEarlier();
        if (command !== null && !faulted) {
          this.newestDelivered =
            this.newestDelivered === null
              ? command
              : maxId(this.newestDelivered, command);
        }
        if (message.cmd in IDEMPOTENT_COMMANDS && !faulted) {
          this.delivered.push({ cmd: message.cmd, args: message.args });
        }
        return;
      }
    }
  }

  /** Schedule the end of a teardown that began in the step just taken. */
  private teardownStarted(hadTeardown: boolean): void {
    if (!hadTeardown && this.backend.teardown !== null) {
      this.push({ kind: "teardown", seq: this.nextSeq() });
    }
  }

  private messageLabel(message: Message): string {
    switch (message.kind) {
      case "command":
        return `deliver ${message.cmd}#${message.seq}`;
      case "reply":
        return `reply ${message.cmd}#${message.seq}`;
      case "event":
        return `event ${message.name}#${message.seq}`;
      case "subscribe":
        return `subscribe#${message.seq}`;
      case "commit":
        return `commit#${message.seq}`;
      case "expire":
        return `wait expires#${message.seq}`;
      case "tray":
        return `tray task#${message.seq}`;
      case "teardown":
        return `teardown#${message.seq}`;
    }
  }

  /** Every transition enabled now. */
  choices(): Choice[] {
    const choices: Choice[] = [];
    const b = this.budgets;
    this.messages.forEach((message, age) => {
      const take = () => {
        this.messages = this.messages.filter((m) => m !== message);
      };
      const label = this.messageLabel(message);
      choices.push({
        label,
        delay: age,
        apply: () => {
          take();
          this.deliver(message, false);
        },
      });
      if (
        message.kind === "command" &&
        message.deliveries === 0 &&
        b.duplicates > 0
      ) {
        choices.push({
          label: `${label} twice`,
          delay: age,
          apply: () => {
            // Delivered now, and again later: only the later reply is read.
            b.duplicates -= 1;
            this.deliver(message, true);
          },
        });
      }
      if (
        message.kind === "command" &&
        message.deliveries === 0 &&
        !message.orphaned &&
        message.invocation.realm === this.realmNumber &&
        message.cmd in COMMAND_ID_ARGS
      ) {
        if (b.lateDeliveries > 0) {
          choices.push({
            label: `fail ${label} in transit`,
            apply: () => {
              b.lateDeliveries -= 1;
              this.failEarly(message, transportFailure());
            },
          });
        }
        if (b.unknownRefusals > 0) {
          choices.push({
            label: `refuse ${label} with an unknown code`,
            apply: () => {
              b.unknownRefusals -= 1;
              this.failEarly(message, {
                code: "capture_reconfigured",
                message: {
                  reason: "unknown",
                  snapshot: this.backend.snapshot(),
                },
              });
            },
          });
        }
      }
      if (
        message.kind === "event" &&
        message.name === "pipeline-status" &&
        b.drops > 0
      ) {
        choices.push({
          label: `drop ${label}`,
          apply: () => {
            b.drops -= 1;
            take();
          },
        });
      }
      if (message.kind === "reply" && !message.faulted) {
        if (b.lostReplies > 0) {
          choices.push({
            label: `lose ${label}`,
            apply: () => {
              b.lostReplies -= 1;
              message.faulted = true;
              message.outcome = { ok: false, error: transportFailure() };
            },
          });
        }
        if (b.unreadableReplies > 0) {
          choices.push({
            label: `garble ${label}`,
            apply: () => {
              b.unreadableReplies -= 1;
              message.faulted = true;
              // An outcome outside the closed set, beside the snapshot from
              // before the command ran; a reply with no outcome is garbled
              // whole.
              message.outcome = {
                ok: true,
                value:
                  message.cmd in OUTCOMES
                    ? { outcome: "garbled", snapshot: message.before }
                    : { unreadable: true },
              };
            },
          });
        }
      }
    });
    const view = this.realm?.view();
    if (view && b.starts > 0 && view.startOffered) {
      choices.push({
        label: "press Start",
        apply: () => {
          b.starts -= 1;
          this.lastIntent = "start";
          this.owedSegments = [];
          this.realm?.pressStart();
        },
      });
    }
    if (view && b.stops > 0 && view.stopOffered) {
      choices.push({
        label: "press Stop",
        apply: () => {
          b.stops -= 1;
          this.lastIntent = "stop";
          // Unreliable until a delivery of the Stop it sends completes.
          this.lastStopUnreliable = true;
          this.lastStopId = null;
          this.realm?.pressStop();
        },
      });
    }
    if (view && b.stopTranscriptions > 0 && view.isTranscribing) {
      choices.push({
        label: "press Stop Transcription",
        apply: () => {
          b.stopTranscriptions -= 1;
          this.realm?.pressStopTranscription();
        },
      });
    }
    if (b.trayStops > 0) {
      choices.push({
        label: "tray Stop",
        apply: () => {
          b.trayStops -= 1;
          this.lastIntent = "stop";
          this.lastStopId = null;
          // A start already sent and not yet registered, or one this window
          // will still send, is newer than anything the tray Stop can name.
          this.lastStopUnreliable =
            view?.startInFlight === true ||
            this.messages.some(
              (m) => m.kind === "command" && m.cmd === "start_capture",
            );
          if (this.defects.trayStopIsRendererEvent) {
            this.emit("tray-stop-capture", null);
          } else {
            this.push({
              kind: "tray",
              seq: this.nextSeq(),
              through: this.backend.trayTarget(),
            });
          }
        },
      });
    }
    if (b.reloads > 0) {
      choices.push({
        label: "reload",
        apply: async () => {
          b.reloads -= 1;
          await this.loadRealm();
        },
      });
    }
    if (b.sourceDeaths > 0 && this.backend.capture.phase === "running") {
      choices.push({
        label: "source dies",
        apply: () => {
          b.sourceDeaths -= 1;
          this.backend.sourceDies();
        },
      });
    }
    if (view && b.newSessions > 0) {
      choices.push({
        label: "New Session",
        apply: () => {
          b.newSessions -= 1;
          this.realm?.newSession();
        },
      });
    }
    if (view && b.reconciles > 0) {
      choices.push({
        label: "reconcile",
        apply: () => {
          b.reconciles -= 1;
          this.realm?.reconcile();
        },
      });
    }
    if (b.speech > 0 && this.backend.transcription !== null) {
      choices.push({
        label: "speech",
        apply: () => {
          b.speech -= 1;
          this.backend.speak();
        },
      });
    }
    if (b.notes > 0 && this.subscribed) {
      choices.push({
        label: "notes",
        apply: () => {
          b.notes -= 1;
          this.backend.materializeNotes();
        },
      });
    }
    if (b.backpressures > 0 && this.backend.capture.phase === "running") {
      choices.push({
        label: "backpressure",
        apply: () => {
          b.backpressures -= 1;
          this.backend.toggleBackpressure();
        },
      });
    }
    if (b.foreignStarts > 0) {
      choices.push({
        label: "another window starts",
        apply: () => {
          b.foreignStarts -= 1;
          this.lastIntent = "start";
          this.backend.foreignStart();
        },
      });
    }
    // Arming a fault only matters for the next delivery it affects, so it is
    // offered only while such a command is in flight: arming it any earlier
    // explores nothing new.
    const inFlight = (cmd: string) =>
      this.messages.some((m) => m.kind === "command" && m.cmd === cmd);
    for (const [kind, budget] of [
      ["cleanup", "cleanupFailures"],
      ["transport", "stopTransportFailures"],
    ] as const) {
      if (b[budget] > 0 && inFlight("stop_capture")) {
        choices.push({
          label: `next Stop fails (${kind})`,
          apply: () => {
            b[budget] -= 1;
            this.backend.nextStopFails = kind;
          },
        });
      }
    }
    if (b.attachFailures > 0 && inFlight("capture_attach")) {
      choices.push({
        label: "next attach fails",
        apply: () => {
          b.attachFailures -= 1;
          this.backend.nextAttachFails = true;
        },
      });
    }
    if (b.transcriptionFailures > 0 && inFlight("start_transcribe")) {
      choices.push({
        label: "next transcription start fails",
        apply: () => {
          b.transcriptionFailures -= 1;
          this.backend.nextTranscriptionFails = true;
        },
      });
    }
    if (
      b.credentialLosses > 0 &&
      this.backend.credentialPresent &&
      inFlight("start_transcribe")
    ) {
      choices.push({
        label: "credential removed",
        apply: () => {
          b.credentialLosses -= 1;
          this.backend.credentialPresent = false;
        },
      });
    }
    if (!this.backend.credentialPresent) {
      choices.push({
        label: "credential restored",
        apply: () => {
          this.backend.credentialPresent = true;
        },
      });
    }
    if (b.staleSnapshots > 0) {
      choices.push({
        label: "stale snapshot",
        apply: () => {
          b.staleSnapshots -= 1;
          this.backend.emitStaleSnapshot();
        },
      });
    }
    return choices;
  }

  get quiescent(): boolean {
    return this.messages.length === 0;
  }

  /** Record the first failure of each oracle, with the step it followed. */
  private stepFailure(message: string): void {
    const oracle = message.slice(0, message.indexOf(":"));
    if (!this.stepFailures.some((f) => f.startsWith(`${oracle}:`))) {
      this.stepFailures.push(message);
    }
  }

  /**
   * Oracle 7: the window offers Stop exactly while it cannot vouch for an
   * idle backend: no snapshot applied since load, the latest applied one
   * not idle, or a command of its own unsettled; and while it cannot vouch,
   * as the deliveries (not its own flags) say, a read is scheduled. A start
   * is settled only by a reply in its closed set, a refusal the contract
   * names, or a snapshot that settles its id; a stop by its reply, or by a
   * snapshot that settles it; a stop whose reply told nothing by a read
   * that began after it, or a later stop's told reply; and a Start press
   * only once it sends no further start (see {@link netFor}).
   */
  private vouchFailure(view: RendererView): string | null {
    const unvouched = this.unvouched();
    if (!view.stopOffered && unvouched !== null) {
      return `no Stop is offered ${unvouched}`;
    }
    if (view.stopOffered && unvouched === null && !view.stopUnsent) {
      return "Stop is offered, not Start, though the applied snapshot is idle and nothing of this window's is unsettled";
    }
    if (unvouched !== null && !view.readScheduled) {
      return `no read is scheduled ${unvouched}`;
    }
    if (
      (view.unknown || view.captureStatus !== "idle" || view.startInFlight) &&
      !view.readScheduled
    ) {
      return `the window shows ${view.unknown ? "unknown" : view.captureStatus}${view.startInFlight ? " with a Start in flight" : ""} and no read is scheduled`;
    }
    return null;
  }

  /** Why the window cannot vouch for an idle backend, if it can't. */
  private unvouched(): string | null {
    const highest = this.highest;
    if (highest === null) return "before any snapshot";
    if (highest.capture_state.phase !== "idle") {
      return `while ${highest.capture_state.phase} is applied`;
    }
    const [start] = this.unsettledStarts;
    if (start !== undefined) return `while start ${idText(start)} is unsettled`;
    if (this.stopsInFlight.length > 0) return "while a Stop is unsettled";
    const [untold] = this.untoldStops;
    if (untold !== undefined) {
      return `while Stop ${idText(untold)}'s outcome is unknown`;
    }
    return null;
  }

  async step(choice: Choice): Promise<void> {
    this.trace.push(choice.label);
    this.stepping = choice.label;
    try {
      await choice.apply();
      await settle();
    } finally {
      this.stepping = null;
    }
    if (this.realm === null) return;
    const view = this.view();
    if (choice.label === "press Start") this.startPress = { noStop: null };
    if (
      this.startPress !== null &&
      this.startPress.noStop === null &&
      !view.stopOffered
    ) {
      this.startPress.noStop = choice.label;
    }
    // The oracle, after every step: the highest revision delivered is what
    // the window shows.
    if (this.highest !== null) {
      const expected = displayOf(this.highest);
      const shown = displayed(view);
      if (shown !== expected) {
        this.stepFailure(
          `1: after "${choice.label}" the window shows ${shown}, the highest revision delivered is ${expected}`,
        );
      }
    }
    // It lands once on the session of each committed capture whose end the
    // snapshots it applied show, and on nothing else.
    if (JSON.stringify(view.landings) !== JSON.stringify(this.landings)) {
      this.stepFailure(
        `11: after "${choice.label}" the window landed on ${JSON.stringify(view.landings)}, the snapshots it applied end captures of ${JSON.stringify(this.landings)}`,
      );
    }
    const vouch = this.vouchFailure(view);
    if (vouch !== null) this.stepFailure(`7: after "${choice.label}" ${vouch}`);
    // Tagged content of another session than the applied snapshot's, or
    // shown before any, is fenced.
    if (
      view.notesSession !== null &&
      view.notesSession !== this.highest?.session.id
    ) {
      this.stepFailure(
        `10: after "${choice.label}" the window shows notes of ${view.notesSession} while ${this.highest?.session.id ?? "no snapshot"} is applied`,
      );
    }
  }

  /** Deliver everything pending, oldest first, until nothing is. */
  async drain(): Promise<void> {
    for (let guard = 0; !this.quiescent; guard += 1) {
      if (guard > 300) throw new Error("the system never went quiet");
      const [oldest] = [...this.messages].sort((a, b) => a.seq - b.seq);
      const label = this.messageLabel(oldest);
      const choice = this.choices().find((c) => c.label === label);
      if (!choice) throw new Error(`no choice for ${label}`);
      await this.step(choice);
    }
  }

  /** Disarm every fault: what follows runs over a working transport. */
  private disarm(): void {
    this.backend.nextStopFails = null;
    this.backend.nextAttachFails = false;
    this.backend.nextTranscriptionFails = false;
    this.backend.credentialPresent = true;
    for (const key of [
      "drops",
      "lostReplies",
      "unreadableReplies",
      "duplicates",
      "lateDeliveries",
      "unknownRefusals",
      "credentialLosses",
    ] as const) {
      this.budgets[key] = 0;
    }
  }

  /** Model breaches not reported yet. */
  private newBreaches(): string[] {
    const breaches = this.backend.violations.slice(this.reportedBreaches);
    this.reportedBreaches = this.backend.violations.length;
    return breaches;
  }

  /**
   * The invariants at quiescence; empty when all hold. A status read is
   * delivered first: the oracle's second half is that afterwards the window
   * shows the backend's state.
   */
  async invariantFailures(): Promise<string[]> {
    this.disarm();
    this.realm?.reconcile();
    await settle();
    await this.drain();
    const failures = [...this.stepFailures];
    const view = this.view();
    const backend = this.backend.snapshot();
    const expected = displayOf(backend);
    if (displayed(view) !== expected) {
      failures.push(
        `2: after a status read the window shows ${displayed(view)}, the backend holds ${expected}`,
      );
    }
    if (view.unknown)
      failures.push("2: after a status read the state is unknown");
    if (this.backend.holdsCapture && !view.stopOffered) {
      failures.push("3: the backend holds a capture and no Stop is offered");
    }
    failures.push(...this.newBreaches());
    if (
      this.lastIntent === "stop" &&
      !this.lastStopUnreliable &&
      this.backend.holdsCapture
    ) {
      failures.push("5: the last action was a Stop and a capture is running");
    }
    const shownSegments = new Set(view.transcriptIds);
    const lost = this.owedSegments.filter(
      (segment) =>
        segment.session === this.backend.session.epoch &&
        !shownSegments.has(segment.id),
    );
    if (lost.length > 0) {
      failures.push(
        `6: the live transcript lost ${lost.map((s) => s.id).join(", ")}`,
      );
    }
    return failures;
  }

  /**
   * Invariant 3's second half: this Stop, over a working transport, leads
   * to an idle backend and a window that shows it idle.
   */
  async finalStop(kind: "window" | "tray"): Promise<string[]> {
    const stepped = this.stepFailures.length;
    this.disarm();
    if (kind === "window") {
      if (this.view().stopOffered) this.realm?.pressStop();
    } else if (this.defects.trayStopIsRendererEvent) {
      this.emit("tray-stop-capture", null);
    } else {
      this.push({
        kind: "tray",
        seq: this.nextSeq(),
        through: this.backend.trayTarget(),
      });
    }
    await settle();
    await this.drain();
    const failures = [
      ...this.stepFailures.slice(stepped),
      ...this.newBreaches(),
    ];
    const view = this.view();
    if (this.backend.holdsCapture) {
      failures.push(`3: a ${kind} Stop left the backend capturing`);
    }
    if (view.captureStatus !== "idle" || view.startInFlight || view.unknown) {
      failures.push(
        `3: after a ${kind} Stop the window shows ${view.captureStatus}${view.unknown ? " (unknown)" : ""}`,
      );
    }
    return failures;
  }
}

// ── Exploration ──────────────────────────────────────────────────────────

export interface RunResult {
  trace: string[];
  failures: string[];
}

/** Picks the next transition, or ends a quiet run. */
export type Pick = (
  choices: ChoiceInfo[],
  quiescent: boolean,
) => number | "end";

export interface RunOptions {
  budgets: Budgets;
  defects?: BackendDefects;
  /** Deliver the first realm's startup in order before anything else. */
  startAttached?: boolean;
}

/** One run: choices follow `pick` until it ends the run at quiescence. */
export async function runSchedule(
  factory: RealmFactory,
  options: RunOptions,
  pick: Pick,
  finalStop: "window" | "tray",
): Promise<RunResult> {
  const sim = new CaptureSimulation(factory, options.budgets, options.defects);
  try {
    await sim.loadRealm();
    if (options.startAttached) await sim.drain();
    for (let step = 0; ; step += 1) {
      if (step > 300) throw new Error("schedule too long");
      const choices = sim.choices();
      const picked = pick(
        choices.map((c) => ({ label: c.label, delay: c.delay ?? 0 })),
        sim.quiescent,
      );
      if (picked === "end") {
        if (!sim.quiescent) throw new Error("a run ends only when quiet");
        break;
      }
      await sim.step(choices[picked]);
    }
    const failures = await sim.invariantFailures();
    failures.push(...(await sim.finalStop(finalStop)));
    return { trace: [...sim.trace], failures };
  } finally {
    sim.close();
  }
}

/**
 * Every schedule within `options.budgets` whose deliveries overtake at most
 * `maxDelay` older messages in total (delay bounding): depth-first over the
 * option at each step (each enabled transition within the bound, and ending
 * the run when quiet), replaying the prefix from a fresh system each time.
 * Each schedule runs twice, ending once with a window Stop and once with a
 * tray Stop. Returns the number of schedules.
 */
export async function exploreExhaustively(
  factory: RealmFactory,
  options: RunOptions & { maxDelay: number; maxSchedules: number },
  onRun: (result: RunResult) => void,
): Promise<number> {
  let prefix: number[] = [];
  let schedules = 0;
  for (;;) {
    let taken: number[] = [];
    let widths: number[] = [];
    for (const finalStop of ["window", "tray"] as const) {
      const path: number[] = [];
      const pathWidths: number[] = [];
      let delayLeft = options.maxDelay;
      const result = await runSchedule(
        factory,
        options,
        (choices, quiescent) => {
          // This step's options in a fixed order; -1 ends the run.
          const open = choices.flatMap((choice, index) =>
            choice.delay <= delayLeft ? [index] : [],
          );
          if (quiescent) open.push(-1);
          const position =
            path.length < prefix.length ? prefix[path.length] : 0;
          path.push(position);
          pathWidths.push(open.length);
          const option = open[position];
          if (option === -1) return "end";
          delayLeft -= choices[option].delay;
          return option;
        },
        finalStop,
      );
      onRun(result);
      taken = path;
      widths = pathWidths;
    }
    schedules += 1;
    if (schedules > options.maxSchedules) {
      throw new Error(
        `more than ${options.maxSchedules} schedules: not exhaustive`,
      );
    }
    let depth = taken.length - 1;
    while (depth >= 0 && taken[depth] + 1 >= widths[depth]) depth -= 1;
    if (depth < 0) return schedules;
    prefix = [...taken.slice(0, depth), taken[depth] + 1];
  }
}

/** Deterministic PRNG (mulberry32). */
export function seededRandom(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** A random schedule: ends at quiescence with probability `endChance`. */
export function randomPick(random: () => number, endChance = 0.3): Pick {
  return (choices, quiescent) => {
    if (quiescent && (choices.length === 0 || random() < endChance)) {
      return "end";
    }
    if (choices.length === 0) throw new Error("stuck with messages pending");
    return Math.floor(random() * choices.length);
  };
}

/** A script step: deliver everything pending, oldest first, until quiet. */
export const SETTLE = "(deliver everything pending)";

/** The oldest pending message, delivered once. */
function oldestDelivery(choices: ChoiceInfo[]): number {
  const oldest = choices.findIndex(
    ({ label, delay }) =>
      delay === 0 &&
      /^(deliver|reply|event|subscribe|commit|wait|tray|teardown)/.test(label),
  );
  if (oldest < 0) throw new Error("nothing to drain");
  return oldest;
}

/**
 * A named schedule: each step takes the first choice whose label starts
 * with the next entry (or matches it, for a pattern), or, for
 * {@link SETTLE}, delivers everything pending; afterwards everything pending
 * is delivered oldest first.
 */
export function scriptedPick(script: readonly (string | RegExp)[]): Pick {
  let next = 0;
  return (choices, quiescent) => {
    while (next < script.length && script[next] === SETTLE && quiescent) {
      next += 1;
    }
    if (next < script.length) {
      const step = script[next];
      if (step === SETTLE) return oldestDelivery(choices);
      const index = choices.findIndex(({ label }) =>
        typeof step === "string" ? label.startsWith(step) : step.test(label),
      );
      if (index < 0) {
        throw new Error(
          `step "${step}" is not enabled; enabled: ${choices.map((c) => c.label).join(", ")}`,
        );
      }
      next += 1;
      return index;
    }
    if (quiescent) return "end";
    return oldestDelivery(choices);
  };
}
