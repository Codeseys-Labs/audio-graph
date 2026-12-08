/**
 * Global frontend store (Zustand) — the single source of truth for UI
 * state plus the invoke-bridge to the Rust backend.
 *
 * Slice layout:
 *   - Audio sources          — `audioSources`, `selectedSourceIds`,
 *                              `searchFilter`, `processes` + fetchers.
 *   - Capture lifecycle      — `pipelineStatus` (the applied backend
 *                              snapshot) and the flags derived from it
 *                              alone (`captureStatus`, `isCapturing`,
 *                              `isTranscribing`, `isGeminiActive`, …),
 *                              plus `startCapture` / `stopCapture` (wrap
 *                              `start_capture` / `stop_capture`).
 *   - Transcribe pipeline    — `startTranscribe` / `stopTranscribe` + the
 *                              live `transcriptSegments` buffer populated
 *                              by `TRANSCRIPT_UPDATE` events.
 *   - Gemini Live            — `startGemini` / `stopGemini`, plus the
 *                              separate `geminiTranscripts` buffer appended
 *                              by `GEMINI_TRANSCRIPTION` events.
 *   - Knowledge graph        — `graphSnapshot` (refreshed on
 *                              `GRAPH_UPDATE`) + the `exportGraph` and
 *                              `getSessionId` command wrappers.
 *   - Speakers               — `speakers` (upserted on
 *                              `SPEAKER_DETECTED` events).
 *   - Pipeline status        — `pipelineStatus` + the shown capture's
 *                              `backpressuredSources` + persistence queue
 *                              pressure.
 *   - Chat                   — `chatMessages`, `isChatLoading`,
 *                              `sendChatMessage`, `clearChatHistory`.
 *   - Answer drafts (T4)     — `answerDrafts`, `composerError`,
 *                              `askQuestion` / `answerQuestionCard` (thread
 *                              an answer under a live-assist card instead of
 *                              `chatMessages`; see `store/answerDrafts.ts`).
 *   - Settings / UI          — `settings`, `loadSettings`,
 *                              `settingsOpen` / `sessionsBrowserOpen`
 *                              modal flags + `rightPanelTab` tab state.
 *   - Error + toast wiring   — `error`, `setError`, `clearError`.
 *
 * The invoke-bridge contract: each async action that touches Rust
 * wraps `invoke<T>(command, args)` and translates thrown errors via
 * `utils/errorToMessage`. Events flow the other way — `useTauriEvents`
 * mutates this store on every backend event. See that hook for the
 * full list of subscriptions.
 *
 * Unit tests that exercise slices pull `useAudioGraphStore.getState()`
 * directly and `setState` to seed fixtures.
 */

// `rawInvoke` is the sanctioned analytics bypass in this module: reserved for
// calls whose rejection is documented, expected control flow (a capability
// probe) or repeats on a timer, where a diagnostic per call would pollute the
// channel. Users: `start_streaming_chat` in `sendChatMessage` (see comment
// there), and `get_pipeline_status` in `reconcileCapture`, which reports one
// diagnostic per failure streak itself.
import { Channel, invoke as rawInvoke } from "@tauri-apps/api/core";
import { create } from "zustand";
// All Rust IPC routes through `safeInvoke` (aliased to `invoke`): a drop-in for
// `@tauri-apps/api/core`'s `invoke` that relays a command-name-only failure
// diagnostic to analytics (ADR-0023: never args/payload) then rethrows, so each
// action's existing catch → `errorToMessage` behavior is unchanged and every
// failure is reported EXACTLY once at this single chokepoint (audio-graph-3e71).
import { safeInvoke as invoke } from "../analytics/safeInvoke";
import { captureFrontendError } from "../analytics/sentry";
import { autoAnswerAdmits } from "../components/workspace/agentQueue";
import { TRANSCRIPT_WINDOW_SIZE } from "../constants/transcript";
import {
  isCerebrasEndpoint,
  isSambanovaEndpoint,
} from "../generated/endpointCredentialRouting";
import { GENERATED_PROVIDER_REGISTRY } from "../generated/providerRegistry";
import i18n from "../i18n";
import enLocale from "../i18n/locales/en.json";
import ptLocale from "../i18n/locales/pt.json";
import { persistTheme, readStoredTheme } from "../theme";
import type {
  AgentProposalEvent,
  AgentStatusEvent,
  ApiEndpointConfig,
  AppSettings,
  AsrPartialEvent,
  AsrSpanRevisionEvent,
  AudioGraphStore,
  AudioSourceInfo,
  CaptureId,
  ChatMessage,
  ChatResponse,
  ChatStreamEvent,
  ChatStreamFailedEvent,
  ChatThreadMessage,
  ChatTokenDeltaEvent,
  ChatTokenDoneEvent,
  ClusterRef,
  CommandId,
  DiarizationSpanRevisionEvent,
  GeminiTranscriptEntry,
  GraphDelta,
  GraphLink,
  GraphNode,
  GraphSnapshot,
  LiveAssistCardRecord,
  LoadedSession,
  MaterializedGraph,
  MaterializedGraphEdge,
  MaterializedGraphNode,
  MaterializedNote,
  MaterializedNotes,
  ModelInfo,
  ModelStatus,
  NoteSpeakerRefs,
  PipelineLatencyEvent,
  PipelineStatus,
  ProcessedAudioConsumerHealthPayload,
  ProcessInfo,
  ProjectionPatch,
  ProviderDescriptor,
  SaveCredentialOutcome,
  SessionExportBundle,
  SessionMetadata,
  SessionNotesArtifacts,
  SessionRecoveryReport,
  SessionTimelineFold,
  TimelineEntry,
  TranscriptEvent,
  TranscriptSegment,
  TurnLifecycleEvent,
} from "../types";
import { removeExclusiveCapturePeer } from "../utils/captureTarget";
import {
  artifactTooLargeDetails,
  captureStartFailureMessage,
  errorToMessage,
  isAppErrorPayload,
  notifyCredentialWarning,
} from "../utils/errorToMessage";
import {
  fuzzyEntityNameMatch,
  sameSpeakerOrigin,
} from "../utils/materializedGraph";
import {
  normalizeRuntimeDiagnostic,
  parseRuntimeDiagnosticAppError,
} from "../utils/runtimeDiagnostic";
import {
  compactSpeakerRevisions,
  limitLiveSpeakerWindow,
} from "../utils/speakerTimeline";
import { createAnswerDraftsSlice } from "./answerDrafts";
import {
  captureEndedSince,
  captureStarting,
  captureToggle,
  captureUnknownOf,
  compareCaptureIds,
  errorSnapshot,
  isCaptureAttachment,
  isCaptureCommandReply,
  isPipelineStatus,
  isStartFailure,
  isStopFailure,
  liveCaptureHoldsStore,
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
import {
  CHAT_STREAM_DELTA_THROTTLE_MS,
  createChatStreamCoalescer,
} from "./chatStream";
import { createShellNavSlice } from "./shellNav";

// Monotonic foreground-session generation. Any transition to Live or a newer
// historical request invalidates older async Review responses before they can
// overwrite the current workspace.
let historicalLoadGeneration = 0;

/** Whether `status` shows capture `id` running. */
function showsCaptureRunning(status: PipelineStatus, id: CaptureId): boolean {
  return (
    status.capture_state.phase === "running" &&
    compareCaptureIds(status.capture_state.id, id) === 0
  );
}

// Whether the last status read failed: a failure streak relays one
// diagnostic, however many reads it spans.
let reconcileFailing = false;

// The number of this realm's latest Stop press: it names the press in
// `stopsPending` until a snapshot or its own outcome settles it.
let stopPresses = 0;

/** A random token: this realm's name to capture control. */
function newCaptureToken(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join(
    "",
  );
}

/**
 * Attach this realm to capture control under `realm`, apply the snapshot
 * the attachment returns, and resolve to its epoch. Rejects when the reply
 * is lost or unusable, or the backend refuses a superseded realm
 * (`capture_attach_superseded`). Ordered commands are numbered afresh in
 * each new epoch.
 */
async function attachRealm(realm: string): Promise<number> {
  useAudioGraphStore.setState({
    captureAttach: "attaching",
    captureRealm: realm,
  });
  try {
    const attachment = await invoke<unknown>("capture_attach", { realm });
    if (!isCaptureAttachment(attachment)) {
      throw new Error("capture_attach returned an unusable reply");
    }
    useAudioGraphStore.getState().setPipelineStatus(attachment.snapshot);
    useAudioGraphStore.setState((state) =>
      state.captureEpoch === attachment.epoch
        ? { captureAttach: "ready" }
        : {
            captureAttach: "ready",
            captureEpoch: attachment.epoch,
            commandSeq: 0,
          },
    );
    return attachment.epoch;
  } catch (error) {
    useAudioGraphStore.setState({
      captureAttach: "failed",
      error: i18n.t("errors.captureAttach.failed"),
    });
    throw error;
  } finally {
    void useAudioGraphStore.getState().reconcileCapture();
  }
}

/**
 * The next id of this realm's ordered commands (#141): one counter per
 * attachment epoch, shared by every ordered command and numbered from 1
 * after each attach, so the backend tells a late or repeated delivery from
 * a new press. Attaches first, once, when this realm has no attachment;
 * null when that attach fails (`attachRealm` shows it). Attached, it
 * numbers before its first await, so ids follow the order of the calls.
 */
async function nextCommand(): Promise<CommandId | null> {
  const { captureAttach, captureEpoch, captureRealm } =
    useAudioGraphStore.getState();
  if (captureAttach !== "ready" || captureEpoch === null) {
    const attached = await attachRealm(captureRealm ?? newCaptureToken()).catch(
      () => null,
    );
    if (attached === null) return null;
  }
  const { captureEpoch: epoch } = useAudioGraphStore.getState();
  return epoch === null ? null : numberCommand(epoch);
}

/** The next command id of attachment `epoch`, numbered now. */
function numberCommand(epoch: number): CommandId {
  const command = {
    epoch,
    seq: useAudioGraphStore.getState().commandSeq + 1,
  };
  useAudioGraphStore.setState({ commandSeq: command.seq });
  return command;
}

// The number of this realm's latest Start press: a Start's outcome is shown
// only while no later Start was pressed.
let startPresses = 0;

// The latest re-attachment after a `stale_attachment` refusal, under its new
// realm token: refusals arriving together join it rather than supersede this
// realm's own new attachment.
let reattaching: { realm: string; epoch: Promise<number | null> } | null = null;

/**
 * Re-attach after a `stale_attachment` refusal of a command numbered in
 * `epoch`, under a new realm token: the backend refuses a superseded realm's
 * token. With one window, what superseded this realm is the attach of the
 * page a reload ended, delivered late (a second live window is outside the
 * supported configuration: see `capture_attach` in `commands.rs`). Joins the
 * re-attachment still in flight for this realm's token (a store reset leaves
 * it behind), and is skipped once this realm attached after `epoch`.
 * Resolves to the epoch to number in, or null when the attach fails
 * (`attachRealm` shows it).
 */
function reattach(epoch: number): Promise<number | null> {
  const { captureAttach, captureEpoch, captureRealm } =
    useAudioGraphStore.getState();
  if (
    reattaching !== null &&
    captureAttach === "attaching" &&
    captureRealm === reattaching.realm
  ) {
    return reattaching.epoch;
  }
  if (
    captureAttach === "ready" &&
    captureEpoch !== null &&
    captureEpoch > epoch
  ) {
    return Promise.resolve(captureEpoch);
  }
  const realm = newCaptureToken();
  const attached = attachRealm(realm).catch(() => null);
  reattaching = { realm, epoch: attached };
  return attached;
}

/** What became of one ordered command other than a capture start. */
type OrderedOutcome =
  /** No attachment could be made, so nothing was sent (`attachRealm` says so). */
  | { kind: "unsent" }
  | { kind: "replied"; reply: unknown }
  /** Refused, or lost in the transport. */
  | { kind: "refused"; error: unknown }
  /**
   * Not executed (`stale_command`): another window took control
   * (`takenOver`), or a newer command of this window already ran, which
   * leaves nothing to show.
   */
  | { kind: "stale"; takenOver: boolean };

/**
 * Send ordered command `cmd` with the next command id, its reply's or
 * refusal's snapshot applied, unless `admits` refuses it once it is
 * numbered (after any attach it waited for). A `stale_command` refusal did
 * nothing. On `stale_attachment` this realm re-attaches so the next press
 * works, and only a stop (`retry`, which may also note that it is unsent
 * again) is sent once more, as the next number of the new epoch: a start is
 * settled, for the user to press again.
 */
async function orderedCommand(
  cmd: string,
  args: (command: CommandId) => Record<string, unknown>,
  retry: () => boolean,
  admits: () => boolean = () => true,
): Promise<OrderedOutcome> {
  for (let retried = false; ; retried = true) {
    const command = await nextCommand();
    if (command === null || !admits()) return { kind: "unsent" };
    try {
      const reply = await invoke<unknown>(cmd, args(command));
      const snapshot = replySnapshot(reply);
      if (snapshot !== null) {
        useAudioGraphStore.getState().setPipelineStatus(snapshot);
      }
      return { kind: "replied", reply };
    } catch (error) {
      const snapshot = errorSnapshot(error);
      if (snapshot !== null) {
        useAudioGraphStore.getState().setPipelineStatus(snapshot);
      }
      const stale = staleCommandReason(error);
      if (stale === null) return { kind: "refused", error };
      if (stale === "out_of_order") return { kind: "stale", takenOver: false };
      if (retried || !retry()) {
        void reattach(command.epoch);
        return { kind: "stale", takenOver: true };
      }
      if ((await reattach(command.epoch)) === null) return { kind: "unsent" };
    }
  }
}

/** For {@link orderedCommand}: a command not sent again after a re-attach. */
const neverRetry = () => false;

/** For {@link orderedCommand}: a stop sent again after a re-attach. */
const alwaysRetry = () => true;

/** The error an ordered command's outcome shows, if any. */
function shownError(
  outcome: Exclude<OrderedOutcome, { kind: "unsent" }>,
): string | null {
  switch (outcome.kind) {
    case "replied":
      return null;
    case "refused":
      return errorToMessage(outcome.error);
    case "stale":
      return outcome.takenOver
        ? i18n.t("errors.captureControl.takenOver")
        : null;
  }
}

/**
 * A failed capture start names its failing source with the user's own label
 * for it: the backend identifies sources only by request position.
 */
function captureStartErrorMessage(
  e: unknown,
  sourceAt: (index: number) => AudioSourceInfo | undefined,
): string {
  const message = errorToMessage(e);
  if (!isAppErrorPayload(e) || e.code !== "capture_start_failed") {
    return message;
  }
  const index = e.message?.source_index;
  const source = typeof index === "number" ? sourceAt(index) : undefined;
  return source
    ? i18n.t("errors.captureStart.forSource", {
        source: source.name,
        reason: message,
      })
    : message;
}

const PROVIDER_DESCRIPTOR_BY_ID = new Map(
  GENERATED_PROVIDER_REGISTRY.map((provider) => [provider.id, provider]),
);

function realtimeProviderIdForStartCommand(
  command: "start_gemini" | "start_converse" | "start_openai_realtime",
): "realtime_agent.gemini_live" | "realtime_agent.openai_realtime" {
  return command === "start_openai_realtime"
    ? "realtime_agent.openai_realtime"
    : "realtime_agent.gemini_live";
}

function providerIdForAsrSettings(settings: AppSettings): `asr.${string}` {
  return `asr.${settings.asr_provider.type}`;
}

function providerIdForLlmSettings(settings: AppSettings): `llm.${string}` {
  const provider = settings.llm_provider;
  if (provider.type === "api") {
    if (isCerebrasEndpoint(provider.endpoint)) return "llm.cerebras";
    if (isSambanovaEndpoint(provider.endpoint)) return "llm.sambanova";
  }
  return `llm.${provider.type}`;
}

function providerIdForTtsSettings(settings: AppSettings): `tts.${string}` {
  return `tts.${settings.tts_provider.type}`;
}

function firstDeferredProvider(
  providerIds: readonly string[],
): ProviderDescriptor | null {
  for (const providerId of providerIds) {
    const descriptor = PROVIDER_DESCRIPTOR_BY_ID.get(providerId);
    if (descriptor?.ui_selectable !== true) return descriptor ?? null;
  }
  return null;
}

/** Registry-mirrored UI gate for the durable ASR + LLM content route. */
export function deferredProviderForDurableStart(
  settings: AppSettings | null,
): ProviderDescriptor | null {
  if (!settings) return null;
  return firstDeferredProvider([
    providerIdForAsrSettings(settings),
    providerIdForLlmSettings(settings),
  ]);
}

/** Registry-mirrored UI gate for any selected-LLM content route. */
export function deferredProviderForLlmStart(
  settings: AppSettings | null,
): ProviderDescriptor | null {
  if (!settings) return null;
  return firstDeferredProvider([providerIdForLlmSettings(settings)]);
}

function deferredProviderForChatStart(
  settings: AppSettings | null,
): ProviderDescriptor | null {
  if (!settings) return null;
  return firstDeferredProvider([
    providerIdForLlmSettings(settings),
    ...(settings.speak_aloud ? [providerIdForTtsSettings(settings)] : []),
  ]);
}

function providerDeferredMessage(provider: ProviderDescriptor): string {
  return errorToMessage({
    code: "provider_deferred",
    message: {
      provider_id: provider.id,
      display_name: provider.display_name,
    },
  });
}

/**
 * Streaming-chat delta coalescing window (audio-graph-1534). Tokens arrive at
 * variable rates from the LLM provider — bursts of 50+ deltas in a single
 * frame are common mid-stream. Without coalescing, every delta would trigger a
 * Zustand subscriber notification + React re-render; at full rate that thrashes
 * layout. The channel `onmessage` handler batches deltas into the store at most
 * once per 33 ms (~30 fps), below the human flicker threshold but well above
 * the burst rate. (Was the `CHAT_DELTA_THROTTLE_MS` coalescer in
 * `useTauriEvents`; it moved here with the transport when the hot path went
 * from `chat-token-delta` events to the per-invocation channel.)
 *
 * audio-graph-83cc T4 fix-round finding (minor): single-sourced from
 * `chatStream.ts`'s `CHAT_STREAM_DELTA_THROTTLE_MS` rather than a second,
 * independently-declared `33` — `sendChatMessage` below is still its own
 * inline implementation (not retrofitted onto `createChatStreamCoalescer`;
 * see that module's doc for why), but there is no reason the two throttle
 * WINDOWS should be free to drift from each other while the two mechanisms
 * stay deliberately un-unified. `chatStream.ts` is a leaf helper this file
 * already imports from — reusing its constant doesn't add a new dependency
 * edge, just removes a duplicate literal.
 */
const CHAT_DELTA_THROTTLE_MS = CHAT_STREAM_DELTA_THROTTLE_MS;

/** Source of the id that binds a chat reply's frames to its own placeholder. */
let lastChatTurnId = 0;

/** How many times the chat has been cleared, counted when the clear starts. */
let chatClears = 0;

/**
 * The chat-wide loading state to reset when `turnId`'s reply ends. Only the
 * turn the chat is currently waiting for resets it, so a superseded turn
 * ending late leaves a newer turn's loading state alone.
 */
function releaseChatTurn(
  state: AudioGraphStore,
  turnId: string,
): Partial<AudioGraphStore> {
  return state.chatReplyTurnId === turnId
    ? {
        isChatLoading: false,
        streamingChatRequestId: null,
        chatReplyTurnId: null,
      }
    : {};
}

/**
 * `messages` with the message carrying `turnId` replaced by `next`, or
 * unchanged when that message is gone because the chat was cleared.
 */
function replaceChatTurn(
  messages: ChatThreadMessage[],
  turnId: string,
  next: ChatThreadMessage,
): ChatThreadMessage[] {
  const index = messages.findIndex((m) => m.turnId === turnId);
  if (index === -1) return messages;
  return [...messages.slice(0, index), next, ...messages.slice(index + 1)];
}

// ── Answer-card commands (audio-graph-83cc T4) ────────────────────────────
// T3 (the backend answer engine, `docs/agentic-runs/2026-08-24-83cc-design-
// panel/synthesis-ticket-cut.md` §T3) is unlanded at the time these actions
// were written. Command names + response shapes below are named in that
// synthesis (angle-a §2.3's `answer_question_card`/`ask_question_card`) but
// not yet backed by a real Rust command in this tree. Both are isolated to
// this one block — command name as a standalone constant, response shape as
// its own local interface — so a T3 rename/reshape is a one-line/one-type
// fix here, never a call-site hunt. Every caller already degrades
// gracefully on a rejected `invoke` (see `askQuestion`/`answerQuestionCard`
// below), which is exactly the "T3 unlanded" case today.
const ANSWER_QUESTION_CARD_COMMAND = "answer_question_card";
const ASK_QUESTION_CARD_COMMAND = "ask_question_card";

/** Response shape named in the synthesis for `answer_question_card`
 * (angle-a §2.3: `AnswerDispatch { request_id }`). The card already exists;
 * only a request id comes back synchronously. */
interface AnswerQuestionCardDispatch {
  request_id: string;
}

/** Response shape named in the synthesis for `ask_question_card` (angle-a
 * §2.3: `AskDispatch { record, request_id }`). Mints the card and starts
 * answering it in one round trip, so the newly-minted record comes back
 * synchronously alongside the request id. */
interface AskQuestionCardDispatch {
  record: LiveAssistCardRecord;
  request_id: string;
}

/** Strips the canned detection-prefix `run_agent_proposal_task` (speech/
 * mod.rs) mints for a Question proposal's body, recovering the underlying
 * utterance — the same extraction `askAgentProposal` already performs.
 * Shared here so `answerQuestionCard` asks the same question a human reading
 * the card would. */
function questionTextForProposal(proposal: AgentProposalEvent): string {
  return (
    proposal.body?.replace(
      /^Consider answering or linking this question:\s*/i,
      "",
    ) || proposal.title
  );
}

function upsertLiveAssistCardRecord(
  cards: LiveAssistCardRecord[],
  card: LiveAssistCardRecord,
): LiveAssistCardRecord[] {
  const next = cards.filter(
    (item) =>
      item.session_id !== card.session_id ||
      item.proposal.id !== card.proposal.id,
  );
  next.push(card);
  return next.sort((a, b) => b.updated_at_ms - a.updated_at_ms);
}

function upsertAgentProposal(
  proposals: AgentProposalEvent[],
  proposal: AgentProposalEvent,
): AgentProposalEvent[] {
  return [
    ...proposals.filter((item) => item.id !== proposal.id),
    proposal,
  ].sort((a, b) => b.created_at_ms - a.created_at_ms);
}

function asrRevisionToTranscriptSegment(
  revision: AsrSpanRevisionEvent,
): TranscriptSegment {
  return {
    id: revision.span_id,
    ...(revision.transcript_segment_id && {
      transcript_segment_id: revision.transcript_segment_id,
    }),
    source_id: revision.source_id,
    speaker_id: revision.speaker_id ?? null,
    speaker_label: revision.speaker_label ?? null,
    text: revision.text,
    start_time: revision.start_time,
    end_time: revision.end_time,
    confidence: revision.confidence,
  };
}

function asrRevisionToTranscriptEvent(
  revision: AsrSpanRevisionEvent,
): TranscriptEvent {
  return {
    span_id: revision.span_id,
    provider: revision.provider,
    source_id: revision.source_id,
    provider_item_id: revision.provider_item_id ?? null,
    transcript_segment_id: revision.transcript_segment_id ?? null,
    speaker_id: revision.speaker_id ?? null,
    speaker_label: revision.speaker_label ?? null,
    channel: revision.channel ?? null,
    text: revision.text,
    start_time: revision.start_time,
    end_time: revision.end_time,
    confidence: revision.confidence,
    is_final: revision.is_final,
    stability: revision.stability,
    revision_number: revision.revision_number,
    supersedes: revision.supersedes ?? null,
    turn_id: revision.turn_id ?? null,
    end_of_turn: revision.end_of_turn,
    raw_event_ref: revision.raw_event_ref ?? null,
    capture_latency_ms: revision.capture_latency_ms ?? null,
    asr_latency_ms: revision.asr_latency_ms ?? null,
    received_at_ms: revision.received_at_ms,
  };
}

/**
 * Synthesize a session seek-timeline from already-final transcript events —
 * the sample-preview / no-backend counterpart to the `build_session_timeline`
 * Rust fold. Collapses each `span_id` to its latest revision, orders by
 * media-clock start (ms), and carries the inline speaker attribution
 * (the sample preview has no separate diarization ledger). Used only for the
 * synthetic sample session; loaded real sessions fold in the backend so a
 * *loaded* session resolves trustworthy latest-wins speakers (ADR-0026 F3).
 */
function deriveTimelineFromTranscriptEvents(
  events: TranscriptEvent[],
): TimelineEntry[] {
  const latestBySpan = new Map<string, TranscriptEvent>();
  for (const event of events) {
    const current = latestBySpan.get(event.span_id);
    if (!current || event.revision_number >= current.revision_number) {
      latestBySpan.set(event.span_id, event);
    }
  }
  return [...latestBySpan.values()]
    .map((event) => ({
      span_id: event.span_id,
      start_ms: Math.round(event.start_time * 1000),
      end_ms: Math.round(event.end_time * 1000),
      received_at_ms: event.received_at_ms,
      turn_id: event.turn_id ?? null,
      speaker_id: event.speaker_id ?? null,
      speaker_label: event.speaker_label ?? null,
      text: event.text,
      related_edge_ids: [],
    }))
    .sort(
      (a, b) =>
        a.start_ms - b.start_ms ||
        a.end_ms - b.end_ms ||
        (a.span_id < b.span_id ? -1 : a.span_id > b.span_id ? 1 : 0),
    );
}

function asrRevisionSegmentKeys(revision: AsrSpanRevisionEvent): Set<string> {
  return new Set(
    [revision.span_id, revision.transcript_segment_id].filter(
      (id): id is string => Boolean(id),
    ),
  );
}

function isStaleAsrRevision(
  revisions: AsrSpanRevisionEvent[],
  revision: AsrSpanRevisionEvent,
): boolean {
  return revisions.some(
    (candidate) =>
      candidate.span_id === revision.span_id &&
      candidate.revision_number >= revision.revision_number,
  );
}

/**
 * Reduces a revision history down to the single revision per `span_id` that
 * actually won `applyAsrRevisionToTranscriptSegments`'s stale check (highest
 * `revision_number`, same tie-break as `deriveTimelineFromTranscriptEvents`).
 * A *stale* revision (superseded by a same-span revision with an equal or
 * higher `revision_number`) is buffered into `asrSpanRevisions` for history
 * but never materializes a `transcriptSegments` row — so it must not be
 * treated as proof that its `transcript_segment_id` is already on screen.
 */
function winningAsrRevisionsBySpan(
  revisions: AsrSpanRevisionEvent[],
): Map<string, AsrSpanRevisionEvent> {
  const winners = new Map<string, AsrSpanRevisionEvent>();
  for (const revision of revisions) {
    const current = winners.get(revision.span_id);
    if (!current || revision.revision_number >= current.revision_number) {
      winners.set(revision.span_id, revision);
    }
  }
  return winners;
}

function applyAsrRevisionToTranscriptSegments(
  segments: TranscriptSegment[],
  revisions: AsrSpanRevisionEvent[],
  revision: AsrSpanRevisionEvent,
): TranscriptSegment[] {
  if (isStaleAsrRevision(revisions, revision)) return segments;

  const nextSegment = asrRevisionToTranscriptSegment(revision);
  const keys = asrRevisionSegmentKeys(revision);
  const replaceIndex = segments.findIndex((segment) => keys.has(segment.id));
  if (replaceIndex < 0) {
    return [...segments.slice(-499), nextSegment];
  }

  const withoutMatching = segments.filter((segment) => !keys.has(segment.id));
  withoutMatching.splice(
    Math.min(replaceIndex, withoutMatching.length),
    0,
    nextSegment,
  );
  return withoutMatching;
}

function projectionUpsertNoteMaterialized(
  patch: ProjectionPatch,
  id: string,
  title: string,
  body: string,
  tags: string[],
  headingLevel: number | null | undefined,
  refs?: NoteSpeakerRefs,
): MaterializedNote {
  return {
    id,
    title,
    body,
    tags,
    ...(refs?.title?.length ? { title_speaker_refs: refs.title } : {}),
    // W1 (audio-graph-a6b5) still in flight on the Rust side — carried
    // through byte-faithfully so `MaterializedNotes` stays a truthful
    // mirror of the wire patch (`liveDocumentModel.ts` is the only reader
    // today). `undefined`/`null` on the wire both collapse to `null` here
    // rather than leaving `undefined`, so this field never silently
    // reappears as "present but unset" after a spread/copy.
    heading_level: headingLevel ?? null,
    // Issue #255 (ADR-0025 §2): a legacy `upsert_note` asserts the whole
    // record and seeds ONE reserved `"body"` block carrying the asserted
    // body (mirrors `MaterializedNote::BODY_BLOCK_ID` in the Rust backend),
    // so `body == join(active blocks, "\n\n")` holds from creation and a
    // `replace_note_text` can anchor into a note that only ever received
    // `upsert_note`s. Block history otherwise resets on every full replace.
    blocks: [
      {
        block_id: "body",
        text: body,
        ...(refs?.body?.length ? { speaker_refs: refs.body } : {}),
        valid_from_ms: patch.created_at_ms,
        valid_until_ms: null,
      },
    ],
    valid_from_ms: patch.created_at_ms,
    valid_until_ms: null,
    updated_by_sequence: patch.sequence,
    updated_at_ms: patch.created_at_ms,
    basis: patch.basis,
    provenance: patch.provenance,
  };
}

/**
 * Issue #255 (ADR-0025 §2): re-derive a note's `body` from its ACTIVE
 * blocks, joined by `\n\n` — mirrors Rust's
 * `MaterializedNotes::sync_body_from_active_blocks` exactly. A note with no
 * block history (absent/empty `blocks`) keeps its asserted body: block ops
 * never ran on it, so the last `upsert_note` is still the source of truth.
 */
function syncNoteBodyFromActiveBlocks(note: MaterializedNote): void {
  const blocks = note.blocks ?? [];
  if (blocks.length === 0) return;
  note.body = blocks
    .filter((block) => block.valid_until_ms == null)
    .map((block) => block.text)
    .join("\n\n");
}

/** Issue #255: the ACTIVE note under `noteId`, or `undefined` when missing
 * or already soft-invalidated — mirrors Rust's
 * `MaterializedNotes::active_note_mut_or_err` guard shape. */
function activeNote(
  notes: MaterializedNotes,
  noteId: string,
): MaterializedNote | undefined {
  return notes.notes.find(
    (note) => note.id === noteId && note.valid_until_ms == null,
  );
}

function applyProjectionNotesPatch(
  current: MaterializedNotes | null,
  patch: ProjectionPatch,
): MaterializedNotes | null {
  if (patch.kind !== "notes") return current;
  if (current && patch.sequence <= current.last_sequence) return current;

  const notes: MaterializedNotes = current
    ? {
        ...current,
        // Issue #255: clone `blocks` (and each block object) alongside
        // `tags`, or a block-level op below would mutate the PREVIOUS
        // state's block rows — Rust clones the whole `MaterializedNotes`
        // (`let mut next = self.clone()`) before any mutation, so the live
        // reducer must never alias prior-state block objects either.
        notes: current.notes.map((note) => ({
          ...note,
          tags: [...note.tags],
          blocks: (note.blocks ?? []).map((block) => ({ ...block })),
        })),
      }
    : {
        schema_version: 1,
        session_id: "live",
        last_sequence: 0,
        notes: [],
      };

  for (const operation of patch.operations) {
    switch (operation.type) {
      case "upsert_note": {
        const next = projectionUpsertNoteMaterialized(
          patch,
          operation.id,
          operation.title,
          operation.body,
          operation.tags,
          operation.heading_level,
          operation.speaker_refs,
        );
        const index = notes.notes.findIndex((note) => note.id === operation.id);
        if (index >= 0) notes.notes[index] = next;
        else notes.notes.push(next);
        break;
      }
      case "delete_note":
        notes.notes = notes.notes.filter((note) => note.id !== operation.id);
        break;
      case "reorder_note": {
        const fromIndex = notes.notes.findIndex(
          (note) => note.id === operation.id,
        );
        if (fromIndex < 0 || operation.after_id === operation.id) break;
        const [note] = notes.notes.splice(fromIndex, 1);
        if (operation.after_id == null) {
          notes.notes.unshift(note);
          break;
        }
        const afterIndex = notes.notes.findIndex(
          (candidate) => candidate.id === operation.after_id,
        );
        if (afterIndex < 0) {
          notes.notes.splice(fromIndex, 0, note);
          break;
        }
        notes.notes.splice(afterIndex + 1, 0, note);
        break;
      }
      // Issue #255 (ADR-0025 §2): notes-patching ops — mirrors of the Rust
      // materializer arms in `MaterializedNotes::apply_patch`. The live path
      // never receives these from the model today (the backend refuses them
      // in a model-submitted draft), so the reducer is parity substrate for
      // replayed/log events.
      case "invalidate_note": {
        const note = activeNote(notes, operation.id);
        if (!note) break;
        note.valid_until_ms = patch.created_at_ms;
        note.updated_by_sequence = patch.sequence;
        note.updated_at_ms = patch.created_at_ms;
        note.basis = patch.basis;
        note.provenance = patch.provenance;
        break;
      }
      case "upsert_note_block": {
        const note = activeNote(notes, operation.note_id);
        if (!note) break;
        note.blocks = note.blocks ?? [];
        const next = {
          block_id: operation.block_id,
          text: operation.text,
          valid_from_ms: patch.created_at_ms,
          valid_until_ms: null,
        };
        const index = note.blocks.findIndex(
          (block) => block.block_id === operation.block_id,
        );
        if (index >= 0) note.blocks[index] = next;
        else note.blocks.push(next);
        note.updated_by_sequence = patch.sequence;
        note.updated_at_ms = patch.created_at_ms;
        note.basis = patch.basis;
        note.provenance = patch.provenance;
        syncNoteBodyFromActiveBlocks(note);
        break;
      }
      case "invalidate_note_block": {
        const note = activeNote(notes, operation.note_id);
        const block = note?.blocks?.find(
          (candidate) =>
            candidate.block_id === operation.block_id &&
            candidate.valid_until_ms == null,
        );
        if (!note || !block) break;
        block.valid_until_ms = patch.created_at_ms;
        note.updated_by_sequence = patch.sequence;
        note.updated_at_ms = patch.created_at_ms;
        note.basis = patch.basis;
        note.provenance = patch.provenance;
        syncNoteBodyFromActiveBlocks(note);
        break;
      }
      case "replace_note_text": {
        const note = activeNote(notes, operation.note_id);
        const block = note?.blocks?.find(
          (candidate) =>
            candidate.block_id === operation.block_id &&
            candidate.valid_until_ms == null,
        );
        // Mirrors the Rust materializer's loud rejection exactly: an empty
        // or non-uniquely-matching anchor refuses the edit (the Rust side
        // rejects the WHOLE patch with `InvalidNoteTextAnchor`; a reducer
        // cannot reject an already-emitted event, so it skips the one
        // invalid operation instead — never applying a blind or ambiguous
        // edit).
        if (
          !note ||
          !block ||
          operation.search === "" ||
          block.text.split(operation.search).length !== 2
        ) {
          break;
        }
        // LITERAL splice-based replacement, mirroring Rust's
        // `str::replacen(.., 1)` exactly: `String.prototype.replace`
        // expands `$&`/`$'`/`$$` patterns in `replace`, silently rewriting
        // a replacement string that happens to contain them. The anchor is
        // unique (guard above), so `indexOf` is exact.
        delete block.speaker_refs;
        const start = block.text.indexOf(operation.search);
        block.text =
          block.text.slice(0, start) +
          operation.replace +
          block.text.slice(start + operation.search.length);
        note.updated_by_sequence = patch.sequence;
        note.updated_at_ms = patch.created_at_ms;
        note.basis = patch.basis;
        note.provenance = patch.provenance;
        syncNoteBodyFromActiveBlocks(note);
        break;
      }
      default:
        break;
    }
  }

  notes.last_sequence = patch.sequence;
  return notes;
}

function projectionGraphPatchNode(
  patch: ProjectionPatch,
  id: string,
  name: string,
  entityType: string,
  description?: string | null,
  speakerOrigin?: ClusterRef | null,
): MaterializedGraphNode {
  return {
    id,
    name,
    entity_type: entityType,
    description: description ?? null,
    confidence: patch.confidence,
    valid_from_ms: patch.created_at_ms,
    valid_until_ms: null,
    updated_by_sequence: patch.sequence,
    updated_at_ms: patch.created_at_ms,
    basis: patch.basis,
    provenance: patch.provenance,
    ...(speakerOrigin != null ? { speaker_origin: speakerOrigin } : {}),
  };
}

function projectionGraphPatchEdge(
  patch: ProjectionPatch,
  id: string,
  source: string,
  target: string,
  relationType: string,
  label: string | null | undefined,
  weight: number,
): MaterializedGraphEdge {
  return {
    id,
    source,
    target,
    relation_type: relationType,
    label: label ?? null,
    weight,
    confidence: patch.confidence,
    valid_from_ms: patch.created_at_ms,
    valid_until_ms: null,
    updated_by_sequence: patch.sequence,
    updated_at_ms: patch.created_at_ms,
    basis: patch.basis,
    provenance: patch.provenance,
  };
}

function activeMaterializedNode(graph: MaterializedGraph, id: string): boolean {
  return graph.nodes.some(
    (node) => node.id === id && node.valid_until_ms == null,
  );
}

/**
 * Mint a collision-free id for a genuinely new node when the model's raw
 * `id` is already owned by a DIFFERENT entity (seed audio-graph-e700 sub-fix
 * 2). Mirrors `MaterializedGraph::disambiguated_new_node_id` in the Rust
 * backend exactly, so the live view and a replayed session never disagree
 * about which id a colliding upsert landed on.
 */
function disambiguatedNewNodeId(graph: MaterializedGraph, id: string): string {
  if (!graph.nodes.some((node) => node.id === id)) return id;
  let suffix = 2;
  while (graph.nodes.some((node) => node.id === `${id}~${suffix}`)) {
    suffix += 1;
  }
  return `${id}~${suffix}`;
}

/**
 * Upsert a graph node by NAME (seed audio-graph-e700 sub-fixes 2 and 3),
 * mirroring `MaterializedGraph::upsert_node` in the Rust backend exactly —
 * see that function's doc comment for the full three-tier rationale. Returns
 * the id the node was ACTUALLY persisted under, so callers can remap
 * same-patch node-id references (an edge created right after the node it
 * connects to) the same way `apply_patch`'s `id_overrides` does.
 *
 * An upsert with a `speakerOrigin` (#735) lands on the node tied to that
 * origin, active or not, and otherwise makes a new node; it never takes over
 * a node by name. One without an origin keeps the origin of the node it
 * lands on. A split's replacement (`untiedRowsOnly`) matches among untied
 * nodes only, so it never lands on a node that stands for a speaker.
 */
function upsertMaterializedGraphNodeByName(
  graph: MaterializedGraph,
  patch: ProjectionPatch,
  id: string,
  name: string,
  entityType: string,
  description: string | null | undefined,
  speakerOrigin?: ClusterRef | null,
  untiedRowsOnly = false,
): string {
  const open = (node: MaterializedGraphNode) =>
    !untiedRowsOnly || node.speaker_origin == null;
  // Matches a node under this exact id regardless of active status — NOT
  // just active rows (audio-graph-e700 replay-compatibility fix). A
  // pre-e700 accepted log commonly contains an
  // upsert-then-invalidate-then-re-upsert-under-the-same-id sequence (the
  // old code always resurrected in place, matching purely on id). Requiring
  // ACTIVE here misses that resurrection, minting a needless disambiguated
  // id instead and breaking a later reference to the same raw id. The name
  // check still guards against treating an UNRELATED entity minted under
  // this same (invalidated) id as the original — mirrors
  // `MaterializedGraph::upsert_node`'s tier 1 in the Rust backend exactly.
  const sameIdIndex =
    speakerOrigin != null
      ? -1
      : graph.nodes.findIndex(
          (node) =>
            open(node) &&
            node.id === id &&
            fuzzyEntityNameMatch(node.name, name),
        );
  const targetIndex =
    speakerOrigin != null
      ? graph.nodes.findIndex((node) =>
          sameSpeakerOrigin(node.speaker_origin, speakerOrigin),
        )
      : sameIdIndex >= 0
        ? sameIdIndex
        : graph.nodes.findIndex(
            (node) =>
              open(node) &&
              node.valid_until_ms == null &&
              node.entity_type.toLowerCase() === entityType.toLowerCase() &&
              fuzzyEntityNameMatch(node.name, name),
          );

  const finalId =
    targetIndex >= 0
      ? graph.nodes[targetIndex].id
      : disambiguatedNewNodeId(graph, id);

  const next = projectionGraphPatchNode(
    patch,
    finalId,
    name,
    entityType,
    description,
    speakerOrigin ??
      (targetIndex >= 0 ? graph.nodes[targetIndex].speaker_origin : null),
  );
  if (targetIndex >= 0) graph.nodes[targetIndex] = next;
  else graph.nodes.push(next);

  return finalId;
}

/**
 * Resolve a node id referenced by a graph operation (edge endpoint,
 * invalidate/merge/split target, ...) to the id it should ACTUALLY be
 * looked up under. Mirrors `resolve_graph_node_id` in the Rust backend
 * exactly — see that function's doc comment for the full three-tier
 * resolution order and rationale (audio-graph-e700 replay-compatibility
 * fix):
 *
 * 1. THIS patch's same-patch remap table (`idOverrides`) — always wins.
 * 2. A literal row under `id` in `graph.nodes` — active OR already
 *    invalidated. Preserves legitimate stable-id reuse across ticks and the
 *    "first owner wins" semantics after a same-id-different-name collision.
 * 3. `graph.id_aliases`, followed to its end (bounded, cycle-safe): the
 *    persistent record of every raw id `upsertMaterializedGraphNodeByName`
 *    ever redirected to a different final id. Lets a LATER, separate patch
 *    resolve a raw id an EARLIER patch's fuzzy name merge absorbed, instead
 *    of failing `activeMaterializedNode` for a node that never had a row of
 *    its own.
 */
function resolveGraphNodeId(
  graph: MaterializedGraph,
  idOverrides: Map<string, string>,
  id: string,
): string {
  const overridden = idOverrides.get(id);
  if (overridden != null) return overridden;
  if (graph.nodes.some((node) => node.id === id)) return id;
  const aliases = graph.id_aliases ?? {};
  let current = id;
  const maxHops = Object.keys(aliases).length + 1;
  for (let hop = 0; hop < maxHops; hop += 1) {
    const aliased = aliases[current];
    if (aliased == null || aliased === current) break;
    current = aliased;
    if (graph.nodes.some((node) => node.id === current)) break;
  }
  return current;
}

function activeMaterializedNodeIndex(
  graph: MaterializedGraph,
  id: string,
): number {
  return graph.nodes.findIndex(
    (node) => node.id === id && node.valid_until_ms == null,
  );
}

function activeMaterializedEdgeIndex(
  graph: MaterializedGraph,
  id: string,
): number {
  return graph.edges.findIndex(
    (edge) => edge.id === id && edge.valid_until_ms == null,
  );
}

function invalidateMaterializedNodeAt(
  graph: MaterializedGraph,
  index: number,
  patch: ProjectionPatch,
): void {
  const node = graph.nodes[index];
  graph.nodes[index] = {
    ...node,
    confidence: patch.confidence,
    valid_until_ms: patch.created_at_ms,
    updated_by_sequence: patch.sequence,
    updated_at_ms: patch.created_at_ms,
    basis: patch.basis,
    provenance: patch.provenance,
  };
}

function invalidateMaterializedEdgeAt(
  graph: MaterializedGraph,
  index: number,
  patch: ProjectionPatch,
): void {
  const edge = graph.edges[index];
  graph.edges[index] = {
    ...edge,
    confidence: patch.confidence,
    valid_until_ms: patch.created_at_ms,
    updated_by_sequence: patch.sequence,
    updated_at_ms: patch.created_at_ms,
    basis: patch.basis,
    provenance: patch.provenance,
  };
}

function cleanupDuplicateActiveMaterializedEdges(
  graph: MaterializedGraph,
  patch: ProjectionPatch,
): void {
  const winners = new Map<string, number>();
  for (let index = 0; index < graph.edges.length; index += 1) {
    const edge = graph.edges[index];
    if (edge.valid_until_ms != null) continue;
    const key = `${edge.source}\u0000${edge.target}\u0000${edge.relation_type}`;
    const winnerIndex = winners.get(key);
    if (winnerIndex == null) {
      winners.set(key, index);
      continue;
    }

    const winner = graph.edges[winnerIndex];
    graph.edges[winnerIndex] = {
      ...winner,
      weight: Math.max(winner.weight, edge.weight),
      label: winner.label ?? edge.label,
      confidence: Math.max(winner.confidence, edge.confidence),
      updated_by_sequence: patch.sequence,
      updated_at_ms: patch.created_at_ms,
      basis: patch.basis,
      provenance: patch.provenance,
    };
    invalidateMaterializedEdgeAt(graph, index, patch);
  }
}

function applyProjectionGraphPatch(
  current: MaterializedGraph | null,
  patch: ProjectionPatch,
): MaterializedGraph | null {
  if (patch.kind !== "graph") return current;
  if (current && patch.sequence <= current.last_sequence) return current;

  const graph: MaterializedGraph = current
    ? {
        ...current,
        nodes: current.nodes.map((node) => ({ ...node })),
        edges: current.edges.map((edge) => ({ ...edge })),
        id_aliases: { ...(current.id_aliases ?? {}) },
      }
    : {
        schema_version: 1,
        session_id: "live",
        last_sequence: 0,
        nodes: [],
        edges: [],
        id_aliases: {},
      };

  // Raw model id -> the id it was ACTUALLY persisted under, for THIS patch
  // only (seed audio-graph-e700 sub-fixes 2/3). Mirrors `apply_patch`'s
  // `id_overrides` in the Rust backend exactly — always wins over
  // `graph.id_aliases` (see `resolveGraphNodeId`'s doc comment), because it
  // reflects what THIS patch itself just did.
  const idOverrides = new Map<string, string>();

  for (const operation of patch.operations) {
    switch (operation.type) {
      case "upsert_graph_node": {
        const finalId = upsertMaterializedGraphNodeByName(
          graph,
          patch,
          operation.id,
          operation.name,
          operation.entity_type,
          operation.description,
          operation.speaker_origin,
        );
        if (finalId !== operation.id) {
          idOverrides.set(operation.id, finalId);
          // Persisted across patches too (audio-graph-e700
          // replay-compatibility fix), so a LATER, SEPARATE patch that
          // references this same raw id can still resolve it instead of
          // failing `activeMaterializedNode`/`activeMaterializedNodeIndex`.
          graph.id_aliases = { ...graph.id_aliases, [operation.id]: finalId };
        }
        break;
      }
      case "remove_graph_node": {
        const id = resolveGraphNodeId(graph, idOverrides, operation.id);
        graph.nodes = graph.nodes.filter((node) => node.id !== id);
        graph.edges = graph.edges.filter(
          (edge) => edge.source !== id && edge.target !== id,
        );
        break;
      }
      case "invalidate_graph_node": {
        const id = resolveGraphNodeId(graph, idOverrides, operation.id);
        const index = activeMaterializedNodeIndex(graph, id);
        if (index < 0) break;
        invalidateMaterializedNodeAt(graph, index, patch);
        for (
          let edgeIndex = 0;
          edgeIndex < graph.edges.length;
          edgeIndex += 1
        ) {
          const edge = graph.edges[edgeIndex];
          if (
            edge.valid_until_ms == null &&
            (edge.source === id || edge.target === id)
          ) {
            invalidateMaterializedEdgeAt(graph, edgeIndex, patch);
          }
        }
        break;
      }
      case "upsert_graph_edge": {
        const source = resolveGraphNodeId(graph, idOverrides, operation.source);
        const target = resolveGraphNodeId(graph, idOverrides, operation.target);
        if (
          !activeMaterializedNode(graph, source) ||
          !activeMaterializedNode(graph, target)
        ) {
          break;
        }
        const next = projectionGraphPatchEdge(
          patch,
          operation.id,
          source,
          target,
          operation.relation_type,
          operation.label,
          operation.weight,
        );
        const index = graph.edges.findIndex((edge) => edge.id === operation.id);
        if (index >= 0) graph.edges[index] = next;
        else graph.edges.push(next);
        break;
      }
      case "remove_graph_edge":
        graph.edges = graph.edges.filter((edge) => edge.id !== operation.id);
        break;
      case "invalidate_graph_edge": {
        const index = activeMaterializedEdgeIndex(graph, operation.id);
        if (index >= 0) invalidateMaterializedEdgeAt(graph, index, patch);
        break;
      }
      case "strengthen_graph_edge":
      case "weaken_graph_edge": {
        const index = activeMaterializedEdgeIndex(graph, operation.id);
        if (index < 0 || !Number.isFinite(operation.weight_delta)) break;
        const sign = operation.type === "strengthen_graph_edge" ? 1 : -1;
        const edge = graph.edges[index];
        graph.edges[index] = {
          ...edge,
          weight: Math.max(
            0,
            Math.min(1, edge.weight + sign * operation.weight_delta),
          ),
          confidence: patch.confidence,
          updated_by_sequence: patch.sequence,
          updated_at_ms: patch.created_at_ms,
          basis: patch.basis,
          provenance: patch.provenance,
        };
        break;
      }
      case "merge_graph_nodes": {
        const sourceId = resolveGraphNodeId(
          graph,
          idOverrides,
          operation.source_id,
        );
        const targetId = resolveGraphNodeId(
          graph,
          idOverrides,
          operation.target_id,
        );
        if (sourceId === targetId || !activeMaterializedNode(graph, targetId)) {
          break;
        }
        const sourceIndex = activeMaterializedNodeIndex(graph, sourceId);
        if (sourceIndex < 0) break;
        // Two nodes tied to different speakers are never merged (#735);
        // mirrors `MaterializedGraph::apply_patch_counted`.
        const targetIndex = activeMaterializedNodeIndex(graph, targetId);
        const sourceOrigin = graph.nodes[sourceIndex].speaker_origin;
        const targetOrigin = graph.nodes[targetIndex].speaker_origin;
        if (
          sourceOrigin != null &&
          targetOrigin != null &&
          !sameSpeakerOrigin(sourceOrigin, targetOrigin)
        ) {
          break;
        }
        invalidateMaterializedNodeAt(graph, sourceIndex, patch);
        // The survivor takes a tied source's origin when it has none.
        if (sourceOrigin != null) {
          const { speaker_origin: _moved, ...retired } =
            graph.nodes[sourceIndex];
          graph.nodes[sourceIndex] = retired;
          if (targetOrigin == null) {
            graph.nodes[targetIndex] = {
              ...graph.nodes[targetIndex],
              speaker_origin: sourceOrigin,
            };
          }
        }
        for (let index = 0; index < graph.edges.length; index += 1) {
          const edge = graph.edges[index];
          if (edge.valid_until_ms != null) continue;
          let next = edge;
          if (next.source === sourceId) {
            next = { ...next, source: targetId };
          }
          if (next.target === sourceId) {
            next = { ...next, target: targetId };
          }
          if (next.source === next.target) {
            graph.edges[index] = next;
            invalidateMaterializedEdgeAt(graph, index, patch);
          } else if (next.source === targetId || next.target === targetId) {
            graph.edges[index] = {
              ...next,
              updated_by_sequence: patch.sequence,
              updated_at_ms: patch.created_at_ms,
              basis: patch.basis,
              provenance: patch.provenance,
            };
          }
        }
        cleanupDuplicateActiveMaterializedEdges(graph, patch);
        break;
      }
      case "split_graph_node": {
        if (operation.replacement_nodes.length < 2) break;
        const id = resolveGraphNodeId(graph, idOverrides, operation.id);
        const index = activeMaterializedNodeIndex(graph, id);
        if (index < 0) break;
        invalidateMaterializedNodeAt(graph, index, patch);
        for (
          let edgeIndex = 0;
          edgeIndex < graph.edges.length;
          edgeIndex += 1
        ) {
          const edge = graph.edges[edgeIndex];
          if (
            edge.valid_until_ms == null &&
            (edge.source === id || edge.target === id)
          ) {
            invalidateMaterializedEdgeAt(graph, edgeIndex, patch);
          }
        }
        // Reuses the same name-based upsert as `upsert_graph_node` (seed
        // audio-graph-e700), mirroring `MaterializedGraph::split_node`'s
        // Rust implementation, which delegates its replacement inserts to
        // `upsert_node` rather than a raw id-keyed insert.
        // A replacement never lands on a node tied to a speaker (#735). One
        // that reuses a tied node's id gets an id of its own, and in the rest
        // of this patch the model's id means the replacement.
        for (const replacement of operation.replacement_nodes) {
          const reusesTiedId = graph.nodes.some(
            (node) => node.id === replacement.id && node.speaker_origin != null,
          );
          const finalId = upsertMaterializedGraphNodeByName(
            graph,
            patch,
            replacement.id,
            replacement.name,
            replacement.entity_type,
            replacement.description,
            null,
            true,
          );
          if (reusesTiedId && finalId !== replacement.id) {
            idOverrides.set(replacement.id, finalId);
          }
        }
        break;
      }
      default:
        break;
    }
  }

  graph.last_sequence = patch.sequence;
  return graph;
}

function graphEndpointId(endpoint: GraphLink["source"]): string {
  return typeof endpoint === "string" ? endpoint : endpoint.id;
}

function graphLinkId(link: GraphLink): string {
  return (
    link.id ??
    `${graphEndpointId(link.source)}->${graphEndpointId(link.target)}:${link.relation_type}:${link.label ?? ""}`
  );
}

// react-force-graph stores live x/y on the node objects. New nodes arrive
// without coordinates and default to (0,0) — when several appear at once they
// pile on the origin and every edge fans to that single point (the "jank").
// Seed each new node near an already-positioned neighbour (or near the centre
// with jitter) so it enters the layout in a sensible place instead of origin.
type PositionedNode = GraphNode & { x?: number; y?: number };
function seedNodePositions(
  nextNodes: GraphNode[],
  links: GraphLink[],
  positioned: Map<string, PositionedNode>,
) {
  const adjacency = new Map<string, string[]>();
  const adjacencyFor = (id: string): string[] => {
    let list = adjacency.get(id);
    if (!list) {
      list = [];
      adjacency.set(id, list);
    }
    return list;
  };
  for (const link of links) {
    const s = graphEndpointId(link.source);
    const t = graphEndpointId(link.target);
    adjacencyFor(s).push(t);
    adjacencyFor(t).push(s);
  }
  for (const node of nextNodes as PositionedNode[]) {
    if (typeof node.x === "number" && typeof node.y === "number") continue;
    let seeded = false;
    for (const neighborId of adjacency.get(node.id) ?? []) {
      const nb = positioned.get(neighborId);
      if (nb && typeof nb.x === "number" && typeof nb.y === "number") {
        node.x = nb.x + (Math.random() - 0.5) * 40;
        node.y = nb.y + (Math.random() - 0.5) * 40;
        seeded = true;
        break;
      }
    }
    if (!seeded) {
      // Spread around the centre rather than stacking on (0,0).
      const angle = Math.random() * Math.PI * 2;
      const radius = 60 + Math.random() * 120;
      node.x = Math.cos(angle) * radius;
      node.y = Math.sin(angle) * radius;
    }
  }
}

const SAMPLE_SESSION_ID = "sample-session-preview";
const SAMPLE_PREVIEW_BASE_MS = 1_700_000_000_000;
const SAMPLE_PREVIEW_CATALOG = {
  en: enLocale.samplePreview,
  pt: ptLocale.samplePreview,
} as const;

type SamplePreviewLocale = keyof typeof SAMPLE_PREVIEW_CATALOG;

function emptyGraphSnapshot(): GraphSnapshot {
  return {
    nodes: [],
    links: [],
    stats: { total_nodes: 0, total_edges: 0, total_episodes: 0 },
  };
}

function samplePreviewLocale(language?: string): SamplePreviewLocale {
  const normalized = language?.toLowerCase().split(/[-_]/)[0];
  return normalized === "pt" ? "pt" : "en";
}

function samplePreviewCopy(language?: string) {
  return SAMPLE_PREVIEW_CATALOG[samplePreviewLocale(language)];
}

function clearSamplePreviewState() {
  return {
    samplePreviewActive: false,
    pendingFinalizingSession: null,
    transcriptSegments: [],
    asrPartial: null,
    asrSpanRevisions: [],
    diarizationSpanRevisions: [],
    observedSpeakerRestarts: null,
    hiddenSpeakerRestarts: null,
    sessionTimeline: null,
    sessionTimelineTotalCount: null,
    sessionTimelineLoading: false,
    transcriptSeekTarget: null,
    graphEdgeFocus: null,
    sessionTranscriptEvents: [],
    sessionProjectionEvents: [],
    noteSpeakerLabels: null,
    materializedNotes: null,
    materializedProjectionGraph: null,
    notesLensStatus: { type: "idle" as const },
    graphLensStatus: { type: "idle" as const },
    turnEvents: [],
    agentStatus: null,
    agentProposals: [],
    liveAssistCards: [],
    approvingAgentProposalIds: [],
    graphSnapshot: emptyGraphSnapshot(),
    speakers: [],
  };
}

function exitSamplePreviewState(active: boolean) {
  return active ? clearSamplePreviewState() : { samplePreviewActive: false };
}

/**
 * What the window does when the capture it shows ends, whoever ended it:
 * land on the ended session's notes. When the store still holds that
 * session's live data (`resident`), with an optimistic "Finalizing…" row:
 * `sessions.json` may not have the session's finished entry yet (the 1d92
 * gap); SessionsBrowser's merge check drops the row the instant a real
 * `listSessions()` result contains this id (see `mergeSessionRows`).
 * Otherwise no row claims its data is resident, and the session loads as
 * any other does once it is indexed.
 */
function captureEndLanding(
  state: AudioGraphStore,
  sessionId: string,
  resident: boolean,
): Partial<AudioGraphStore> {
  const startedAt = state.captureStartTime;
  return {
    persistenceQueueBackpressure: {},
    nav: { dest: "sessions", sessionId, lens: "notes" },
    pendingFinalizingSession: resident
      ? {
          id: sessionId,
          title: null,
          created_at: startedAt ?? Date.now(),
          ended_at: Date.now(),
          duration_seconds: startedAt
            ? Math.max(0, Math.round((Date.now() - startedAt) / 1000))
            : null,
          status: "active",
          segment_count: state.transcriptSegments.length,
          speaker_count: state.speakers.length,
          entity_count: state.graphSnapshot.nodes.length,
          transcript_path: "",
          graph_path: "",
          deleted: false,
          deleted_at: null,
          optimistic: true,
        }
      : null,
  };
}

/**
 * Every frontend projection owned by the current session view, cleared: what
 * `resetSessionView` does, and what an accepted session rotation does once.
 */
function sessionViewReset(state: AudioGraphStore): Partial<AudioGraphStore> {
  return {
    ...exitSamplePreviewState(state.samplePreviewActive),
    pendingFinalizingSession: null,
    transcriptSegments: [],
    asrPartial: null,
    asrSpanRevisions: [],
    diarizationSpanRevisions: [],
    observedSpeakerRestarts: null,
    hiddenSpeakerRestarts: null,
    sessionTimeline: null,
    sessionTimelineTotalCount: null,
    sessionTimelineLoading: false,
    transcriptSeekTarget: null,
    graphEdgeFocus: null,
    sessionTranscriptEvents: [],
    sessionProjectionEvents: [],
    noteSpeakerLabels: null,
    materializedNotes: null,
    materializedProjectionGraph: null,
    notesLensStatus: { type: "idle" as const },
    graphLensStatus: { type: "idle" as const },
    turnEvents: [],
    agentStatus: null,
    agentProposals: [],
    liveAssistCards: [],
    approvingAgentProposalIds: [],
    graphSnapshot: {
      nodes: [],
      links: [],
      stats: { total_nodes: 0, total_edges: 0, total_episodes: 0 },
    },
    speakers: [],
    chatMessages: [],
    isChatLoading: false,
    streamingChatRequestId: null,
    loadedSessionId: null,
    // audio-graph-83cc T4 fix-round finding (major): every OTHER
    // session-scoped transient projection above is reset here — these two
    // (added by this ticket) were an oversight. Without this, a stale
    // `composerError` banner survives a session switch until the next
    // submit, and a stale `"streaming"`/`"failed"` draft can outrank a
    // re-hydrated card's durable `answer` if the same card id reappears
    // (same-session reload), permanently hiding that card's Ask AI button
    // (see `answerDrafts.ts`'s module doc: "a dismissed card never keeps a
    // stale ghost around" — session reset is the session-boundary
    // equivalent of a dismiss for this state).
    answerDrafts: {},
    composerError: null,
    // audio-graph-83cc T5: the auto-answer counter chip's data source is
    // session-scoped for the same reason `answerDrafts`/`composerError`
    // are (see the fix-round comment immediately above) — a stale count
    // from a PREVIOUS session must not survive into a new one's chip.
    autoAnswerDispatchCount: 0,
    // T5: the idempotency guard is ALSO session-scoped — a proposal id
    // from a previous session should never suppress a genuinely new
    // proposal that happens to reuse the same id space (defensive; ids
    // are expected to be unique regardless, but this keeps the field's
    // lifecycle honest and matches every other field reset in this block).
    autoAnswerAttemptedProposalIds: new Set<string>(),
  };
}

function sampleSessionPreviewState(language?: string) {
  const copy = samplePreviewCopy(language);
  const sourceId = "sample-source";
  const provenance = {
    source: "built_in_sample_preview",
    model: "sample-session-v1",
    prompt_id: "sample_session_preview_v1",
  };
  const basis = {
    session_id: SAMPLE_SESSION_ID,
    transcript_span_ids: [
      "sample-span-1",
      "sample-span-2",
      "sample-span-3",
      "sample-span-4",
    ],
  };
  const transcriptSegments: TranscriptSegment[] = [
    {
      id: "sample-segment-1",
      source_id: sourceId,
      speaker_id: "sample-speaker-1",
      speaker_label: copy.speakers.host,
      text: copy.transcript.setupCredential,
      start_time: 0,
      end_time: 4.2,
      confidence: 0.96,
    },
    {
      id: "sample-segment-2",
      source_id: sourceId,
      speaker_id: "sample-speaker-2",
      speaker_label: copy.speakers.engineer,
      text: copy.transcript.firstRun,
      start_time: 4.4,
      end_time: 9.1,
      confidence: 0.94,
    },
    {
      id: "sample-segment-3",
      source_id: sourceId,
      speaker_id: "sample-speaker-1",
      speaker_label: copy.speakers.host,
      text: copy.transcript.revisionGraph,
      start_time: 9.4,
      end_time: 14.7,
      confidence: 0.95,
    },
    {
      id: "sample-segment-4",
      source_id: sourceId,
      speaker_id: "sample-speaker-2",
      speaker_label: copy.speakers.engineer,
      text: copy.transcript.platformRelease,
      start_time: 15.1,
      end_time: 19.2,
      confidence: 0.93,
    },
  ];

  const asrSpanRevisions: AsrSpanRevisionEvent[] = transcriptSegments.map(
    (segment, index) => ({
      span_id: `sample-span-${index + 1}`,
      provider: "sample",
      source_id: segment.source_id,
      provider_item_id: `sample-provider-turn-${index + 1}`,
      transcript_segment_id: segment.id,
      speaker_id: segment.speaker_id,
      speaker_label: segment.speaker_label,
      channel: null,
      text: segment.text,
      start_time: segment.start_time,
      end_time: segment.end_time,
      confidence: segment.confidence,
      is_final: true,
      stability: "final",
      revision_number: 1,
      supersedes: null,
      turn_id: `sample-turn-${index + 1}`,
      end_of_turn: true,
      raw_event_ref: `sample.turn.${index + 1}`,
      capture_latency_ms: 42,
      asr_latency_ms: 180 + index * 20,
      received_at_ms: SAMPLE_PREVIEW_BASE_MS + index * 1_000,
    }),
  );

  const sessionTranscriptEvents = asrSpanRevisions.map(
    asrRevisionToTranscriptEvent,
  );

  const sessionProjectionEvents: ProjectionPatch[] = [
    {
      sequence: 1,
      kind: "notes",
      llm_request_id: "sample-notes-1",
      basis,
      operations: [
        {
          type: "upsert_note",
          id: "sample-note-setup",
          title: copy.notes.setupTitle,
          body: copy.notes.setupBody,
          tags: [...copy.notes.setupTags],
        },
        {
          type: "upsert_note",
          id: "sample-note-retcon",
          title: copy.notes.retconTitle,
          body: copy.notes.retconBody,
          tags: [...copy.notes.retconTags],
        },
        {
          type: "upsert_note",
          id: "sample-note-platform",
          title: copy.notes.platformTitle,
          body: copy.notes.platformBody,
          tags: [...copy.notes.platformTags],
        },
      ],
      confidence: 0.9,
      provenance,
      queued_at_ms: SAMPLE_PREVIEW_BASE_MS + 2_200,
      generation_latency_ms: 740,
      apply_latency_ms: 24,
      created_at_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
    },
    {
      sequence: 2,
      kind: "graph",
      llm_request_id: "sample-graph-1",
      basis,
      operations: [
        {
          type: "upsert_graph_node",
          id: "sample-topic-setup",
          name: copy.graph.savedCredentialsName,
          entity_type: "Topic",
          description: copy.graph.savedCredentialsDescription,
        },
        {
          type: "upsert_graph_node",
          id: "sample-decision-retcon",
          name: copy.graph.retconDecisionName,
          entity_type: "Decision",
          description: copy.graph.retconDecisionDescription,
        },
        {
          type: "upsert_graph_node",
          id: "sample-task-release",
          name: copy.graph.releaseTaskName,
          entity_type: "Task",
          description: copy.graph.releaseTaskDescription,
        },
        {
          type: "upsert_graph_node",
          id: "sample-question-provider",
          name: copy.graph.providerQuestionName,
          entity_type: "Question",
          description: copy.graph.providerQuestionDescription,
        },
        {
          type: "upsert_graph_edge",
          id: "sample-edge-setup-provider",
          source: "sample-topic-setup",
          target: "sample-question-provider",
          relation_type: "raises",
          label: copy.graph.raisesLabel,
          weight: 0.74,
        },
        {
          type: "upsert_graph_edge",
          id: "sample-edge-retcon-release",
          source: "sample-decision-retcon",
          target: "sample-task-release",
          relation_type: "tracks",
          label: copy.graph.tracksLabel,
          weight: 0.68,
        },
      ],
      confidence: 0.88,
      provenance,
      queued_at_ms: SAMPLE_PREVIEW_BASE_MS + 2_900,
      generation_latency_ms: 810,
      apply_latency_ms: 31,
      created_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
    },
  ];

  const materializedNotes: MaterializedNotes = {
    schema_version: 1,
    session_id: SAMPLE_SESSION_ID,
    last_sequence: 1,
    notes: [
      {
        id: "sample-note-setup",
        title: copy.notes.setupTitle,
        body: copy.notes.setupBody,
        tags: [...copy.notes.setupTags],
        blocks: [],
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        valid_until_ms: null,
        updated_by_sequence: 1,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        basis,
        provenance,
      },
      {
        id: "sample-note-retcon",
        title: copy.notes.retconTitle,
        body: copy.notes.retconBody,
        tags: [...copy.notes.retconTags],
        updated_by_sequence: 1,
        blocks: [],
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        valid_until_ms: null,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        basis,
        provenance,
      },
      {
        id: "sample-note-platform",
        title: copy.notes.platformTitle,
        body: copy.notes.platformBody,
        tags: [...copy.notes.platformTags],
        updated_by_sequence: 1,
        blocks: [],
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        valid_until_ms: null,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 3_000,
        basis,
        provenance,
      },
    ],
  };

  const materializedProjectionGraph: MaterializedGraph = {
    schema_version: 1,
    session_id: SAMPLE_SESSION_ID,
    last_sequence: 2,
    nodes: [
      {
        id: "sample-topic-setup",
        name: copy.graph.savedCredentialsName,
        entity_type: "Topic",
        description: copy.graph.savedCredentialsDescription,
        confidence: 0.9,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
      {
        id: "sample-decision-retcon",
        name: copy.graph.retconDecisionName,
        entity_type: "Decision",
        description: copy.graph.retconDecisionDescription,
        confidence: 0.88,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
      {
        id: "sample-task-release",
        name: copy.graph.releaseTaskName,
        entity_type: "Task",
        description: copy.graph.releaseTaskDescription,
        confidence: 0.86,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
      {
        id: "sample-question-provider",
        name: copy.graph.providerQuestionName,
        entity_type: "Question",
        description: copy.graph.providerQuestionDescription,
        confidence: 0.82,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
    ],
    edges: [
      {
        id: "sample-edge-setup-provider",
        source: "sample-topic-setup",
        target: "sample-question-provider",
        relation_type: "raises",
        label: copy.graph.raisesLabel,
        weight: 0.74,
        confidence: 0.88,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
      {
        id: "sample-edge-retcon-release",
        source: "sample-decision-retcon",
        target: "sample-task-release",
        relation_type: "tracks",
        label: copy.graph.tracksLabel,
        weight: 0.68,
        confidence: 0.88,
        valid_from_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        valid_until_ms: null,
        updated_by_sequence: 2,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 4_000,
        basis,
        provenance,
      },
    ],
  };

  const graphSnapshot = {
    nodes: [
      {
        id: "sample-topic-setup",
        name: copy.graph.savedCredentialsName,
        entity_type: "Topic",
        val: 3,
        color: "#f472b6",
        first_seen: 0,
        last_seen: 19.2,
        mention_count: 2,
        description: copy.graph.savedCredentialsShortDescription,
      },
      {
        id: "sample-decision-retcon",
        name: copy.graph.retconDecisionName,
        entity_type: "Decision",
        val: 3,
        color: "#94a3b8",
        first_seen: 9.4,
        last_seen: 14.7,
        mention_count: 1,
        description: copy.graph.retconDecisionShortDescription,
      },
      {
        id: "sample-task-release",
        name: copy.graph.releaseTaskName,
        entity_type: "Task",
        val: 2,
        color: "#94a3b8",
        first_seen: 15.1,
        last_seen: 19.2,
        mention_count: 1,
        description: copy.graph.releaseTaskDescription,
      },
      {
        id: "sample-question-provider",
        name: copy.graph.providerQuestionName,
        entity_type: "Question",
        val: 2,
        color: "#94a3b8",
        first_seen: 4.4,
        last_seen: 9.1,
        mention_count: 1,
        description: copy.graph.providerQuestionShortDescription,
      },
    ],
    links: [
      {
        id: "sample-edge-setup-provider",
        source: "sample-topic-setup",
        target: "sample-question-provider",
        relation_type: "raises",
        weight: 0.74,
        color: "#94a3b8",
        label: copy.graph.raisesLabel,
      },
      {
        id: "sample-edge-retcon-release",
        source: "sample-decision-retcon",
        target: "sample-task-release",
        relation_type: "tracks",
        weight: 0.68,
        color: "#a78bfa",
        label: copy.graph.tracksLabel,
      },
    ],
    stats: { total_nodes: 4, total_edges: 2, total_episodes: 1 },
  };

  const pendingProposal: AgentProposalEvent = {
    id: "sample-live-assist-question",
    source_segment_id: "sample-segment-2",
    source_id: sourceId,
    speaker_label: copy.speakers.engineer,
    kind: "question",
    title: copy.liveAssist.questionTitle,
    body: copy.liveAssist.questionBody,
    confidence: 0.84,
    created_at_ms: SAMPLE_PREVIEW_BASE_MS + 5_000,
  };

  const sampleTimeline = deriveTimelineFromTranscriptEvents(
    sessionTranscriptEvents,
  );
  return {
    samplePreviewActive: true,
    pendingFinalizingSession: null,
    transcriptSegments,
    asrPartial: null,
    asrSpanRevisions,
    diarizationSpanRevisions: [],
    sessionTimeline: sampleTimeline,
    // The sample preview's timeline is synthesized in full, never
    // backend-tail-capped, so its total is just its own length — never
    // truncated, so `SeekTimeline`'s notice never fires for it.
    sessionTimelineTotalCount: sampleTimeline.length,
    sessionTimelineLoading: false,
    transcriptSeekTarget: null,
    graphEdgeFocus: null,
    sessionTranscriptEvents,
    sessionProjectionEvents,
    materializedNotes,
    materializedProjectionGraph,
    // The sample preview bakes every artifact in directly (no lens fetch is
    // ever needed), so both lenses start "ready" rather than "idle".
    notesLensStatus: { type: "ready" as const },
    graphLensStatus: { type: "ready" as const },
    turnEvents: [],
    agentStatus: null,
    agentProposals: [],
    liveAssistCards: [
      {
        session_id: SAMPLE_SESSION_ID,
        proposal: pendingProposal,
        status: "pending" as const,
        source_span_ids: [pendingProposal.source_segment_id],
        graph_context_ids: ["sample-topic-setup", "sample-question-provider"],
        outcome: null,
        projection_patch_sequence: null,
        created_at_ms: pendingProposal.created_at_ms,
        updated_at_ms: pendingProposal.created_at_ms,
      },
      {
        session_id: SAMPLE_SESSION_ID,
        proposal: {
          id: "sample-live-assist-note",
          source_segment_id: "sample-segment-3",
          source_id: sourceId,
          speaker_label: copy.speakers.host,
          kind: "note" as const,
          title: copy.liveAssist.noteTitle,
          body: copy.liveAssist.noteBody,
          confidence: 0.87,
          created_at_ms: SAMPLE_PREVIEW_BASE_MS + 5_500,
        },
        status: "approved" as const,
        source_span_ids: ["sample-segment-3"],
        graph_context_ids: ["sample-decision-retcon"],
        outcome: {
          proposal_id: "sample-live-assist-note",
          action: "preview_only",
          message: copy.liveAssist.approvedMessage,
          graph_updated: false,
          timestamp_ms: SAMPLE_PREVIEW_BASE_MS + 5_700,
        },
        projection_patch_sequence: 2,
        created_at_ms: SAMPLE_PREVIEW_BASE_MS + 5_500,
        updated_at_ms: SAMPLE_PREVIEW_BASE_MS + 5_700,
      },
    ],
    approvingAgentProposalIds: [],
    graphSnapshot,
    speakers: [
      {
        id: "sample-speaker-1",
        label: copy.speakers.host,
        color: "#60a5fa",
        total_speaking_time: 9.5,
        segment_count: 2,
      },
      {
        id: "sample-speaker-2",
        label: copy.speakers.engineer,
        color: "#f59e0b",
        total_speaking_time: 8.8,
        segment_count: 2,
      },
    ],
    persistenceQueueBackpressure: {},
    rightPanelTab: "transcript" as const,
    agentOverlayOpen: true,
    tokenOverlayOpen: false,
    error: null,
  };
}

export const useAudioGraphStore = create<AudioGraphStore>((set, get) => ({
  // ── Shell navigation (SHELL-R1, ADR-0046) ───────────────────────────────
  ...createShellNavSlice(set, get),

  // ── Answer drafts (audio-graph-83cc T4) ─────────────────────────────────
  ...createAnswerDraftsSlice(set, get),

  // ── Audio sources ────────────────────────────────────────────────────
  audioSources: [],
  selectedSourceIds: [],
  setAudioSources: (sources) => set({ audioSources: sources }),
  toggleSourceId: (id) =>
    set((state) => {
      // The selection a pending start resolved must not change under it.
      if (captureStarting(state)) return {};
      const idx = state.selectedSourceIds.indexOf(id);
      if (idx >= 0) {
        return {
          selectedSourceIds: state.selectedSourceIds.filter(
            (sid) => sid !== id,
          ),
        };
      }
      return {
        selectedSourceIds: [
          ...removeExclusiveCapturePeer(state.selectedSourceIds, id),
          id,
        ],
      };
    }),
  removeSelectedSourceIds: (ids) =>
    set((state) => {
      const idsToRemove = new Set(ids);
      return {
        selectedSourceIds: state.selectedSourceIds.filter(
          (sourceId) => !idsToRemove.has(sourceId),
        ),
      };
    }),
  clearSelectedSources: () => set({ selectedSourceIds: [] }),
  sourceRecoveryIntent: null,
  requestSourceRecovery: (intent) =>
    set((state) => ({
      sourceRecoveryIntent: {
        ...intent,
        id: (state.sourceRecoveryIntent?.id ?? 0) + 1,
        requestedAt: Date.now(),
      },
    })),
  clearSourceRecoveryIntent: () => set({ sourceRecoveryIntent: null }),
  fetchSources: async () => {
    try {
      const sources = await invoke<AudioSourceInfo[]>("list_audio_sources");
      set({ audioSources: sources, error: null });
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },

  // ── Processes ────────────────────────────────────────────────────────
  processes: [],
  searchFilter: "",
  fetchProcesses: async () => {
    try {
      const processes = await invoke<ProcessInfo[]>("list_running_processes");
      set({ processes });
    } catch (err) {
      console.error("Failed to fetch processes:", err);
    }
  },
  setSearchFilter: (filter: string) => set({ searchFilter: filter }),

  // ── Transcript ───────────────────────────────────────────────────────
  samplePreviewActive: false,
  transcriptSegments: [],
  asrPartial: null,
  asrSpanRevisions: [],
  diarizationSpanRevisions: [],
  observedSpeakerRestarts: null,
  hiddenSpeakerRestarts: null,
  sessionTimeline: null,
  sessionTimelineTotalCount: null,
  sessionTimelineLoading: false,
  transcriptSeekTarget: null,
  graphEdgeFocus: null,
  sessionTranscriptEvents: [],
  sessionProjectionEvents: [],
  noteSpeakerLabels: null,
  materializedNotes: null,
  materializedProjectionGraph: null,
  notesLensStatus: { type: "idle" },
  graphLensStatus: { type: "idle" },
  turnEvents: [],
  agentStatus: null,
  agentProposals: [],
  liveAssistCards: [],
  approvingAgentProposalIds: [],
  autoAnswerAttemptedProposalIds: new Set<string>(),
  addTranscriptSegment: (segment) =>
    set((state) => {
      const transcriptSegments = state.samplePreviewActive
        ? []
        : state.transcriptSegments;
      const existingRevisions = state.samplePreviewActive
        ? []
        : state.asrSpanRevisions;
      // audio-graph-a35a: every finalized utterance is emitted by the Rust
      // ASR pipeline as BOTH `asr-span-revision` (final) and
      // `transcript-update`, synchronously, in that order
      // (speech/mod.rs `emit_transcript_and_extract_with_meta` and the
      // local-diarization worker tail both emit ASR_SPAN_REVISION
      // immediately before TRANSCRIPT_UPDATE for the identical segment).
      // `addAsrSpanRevision` already folds this utterance into
      // `transcriptSegments` under its stable `span_id`; a blind append here
      // would add a second row for the same utterance keyed by
      // `segment.id`. Skip the append when the *winning* revision for some
      // span already claims this segment id as its `transcript_segment_id`
      // — the revision-derived row already carries the identical (or newer)
      // text/metadata. Checking against every buffered revision (rather than
      // only the winner) would be wrong: a stale/superseded revision (e.g. a
      // reconnect-induced span-id collision) is still appended to
      // `asrSpanRevisions` for history even though it never materialized a
      // row, so keying off it would silently drop a live utterance whose
      // `transcript_segment_id` happens to collide with that dead revision.
      const alreadyFoldedByRevision = [
        ...winningAsrRevisionsBySpan(existingRevisions).values(),
      ].some((revision) => revision.transcript_segment_id === segment.id);
      const rows = alreadyFoldedByRevision
        ? transcriptSegments
        : [...transcriptSegments.slice(-499), segment];
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        transcriptSegments: rows,
        diarizationSpanRevisions: limitLiveSpeakerWindow(
          state.samplePreviewActive ? [] : state.diarizationSpanRevisions,
          rows,
        ),
        asrPartial: null,
      };
    }),
  setAsrPartial: (partial: AsrPartialEvent | null) =>
    set((state) => ({
      ...(partial ? exitSamplePreviewState(state.samplePreviewActive) : {}),
      asrPartial: partial,
    })),
  addAsrSpanRevision: (revision: AsrSpanRevisionEvent) =>
    set((state) => {
      const existingSegments = state.samplePreviewActive
        ? []
        : state.transcriptSegments;
      const existingRevisions = state.samplePreviewActive
        ? []
        : state.asrSpanRevisions;
      const existingEvents = state.samplePreviewActive
        ? []
        : state.sessionTranscriptEvents;
      const transcriptSegments = applyAsrRevisionToTranscriptSegments(
        existingSegments,
        existingRevisions,
        revision,
      );
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        asrSpanRevisions: [...existingRevisions.slice(-499), revision],
        sessionTranscriptEvents: [
          ...existingEvents,
          asrRevisionToTranscriptEvent(revision),
        ],
        transcriptSegments,
        diarizationSpanRevisions: limitLiveSpeakerWindow(
          state.samplePreviewActive ? [] : state.diarizationSpanRevisions,
          transcriptSegments,
        ),
        asrPartial:
          transcriptSegments === existingSegments ? state.asrPartial : null,
      };
    }),
  addDiarizationSpanRevision: (revision: DiarizationSpanRevisionEvent) =>
    set((state) => {
      const existing = state.samplePreviewActive
        ? []
        : state.diarizationSpanRevisions;
      const current = existing.find(
        (span) => span.span_id === revision.span_id,
      );
      if (current && current.revision_number >= revision.revision_number)
        return state;
      const others = current
        ? existing.filter((span) => span !== current)
        : existing;
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        diarizationSpanRevisions: limitLiveSpeakerWindow(
          [...others, revision],
          state.transcriptSegments,
        ),
      };
    }),
  addTurnEvent: (event: TurnLifecycleEvent) =>
    set((state) => {
      const existing = state.samplePreviewActive ? [] : state.turnEvents;
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        turnEvents: [...existing.slice(-99), event],
      };
    }),
  addProjectionPatch: (patch: ProjectionPatch) =>
    set((state) => ({
      ...exitSamplePreviewState(state.samplePreviewActive),
      sessionProjectionEvents: [
        ...(state.samplePreviewActive ? [] : state.sessionProjectionEvents),
        patch,
      ],
      materializedNotes: applyProjectionNotesPatch(
        state.samplePreviewActive ? null : state.materializedNotes,
        patch,
      ),
      materializedProjectionGraph: applyProjectionGraphPatch(
        state.samplePreviewActive ? null : state.materializedProjectionGraph,
        patch,
      ),
    })),
  setNoteSpeakerLabels: (event) =>
    set((state) => {
      const held = state.noteSpeakerLabels;
      if (
        !sessionAdmits(state.pipelineStatus, event.session_id) ||
        (held?.sessionId === event.session_id &&
          held.speakerRevision > event.speaker_revision)
      )
        return state;
      return {
        noteSpeakerLabels: {
          sessionId: event.session_id,
          speakerRevision: event.speaker_revision,
          labels: event.labels,
        },
      };
    }),
  setMaterializedNotes: (notes: MaterializedNotes) =>
    set((state) => ({
      ...exitSamplePreviewState(state.samplePreviewActive),
      materializedNotes: notes,
    })),
  setMaterializedProjectionGraph: (graph: MaterializedGraph) =>
    set((state) => ({
      ...exitSamplePreviewState(state.samplePreviewActive),
      materializedProjectionGraph: graph,
    })),
  setAgentStatus: (status: AgentStatusEvent | null) =>
    set((state) => ({
      ...(status ? exitSamplePreviewState(state.samplePreviewActive) : {}),
      agentStatus: status,
    })),
  upsertLiveAssistCard: (card: LiveAssistCardRecord) =>
    set((state) => {
      // While a historical session is loaded, a card from another session (a
      // live answer finishing meanwhile) stays out of its queue, and so does
      // one for a session this window has rotated away from. General event
      // fencing by session is #142.
      if (
        state.loadedSessionId !== null
          ? card.session_id !== state.loadedSessionId
          : state.liveSessionId !== null &&
            card.session_id !== state.liveSessionId
      ) {
        return {};
      }
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        liveAssistCards: upsertLiveAssistCardRecord(
          state.samplePreviewActive ? [] : state.liveAssistCards,
          card,
        ),
        agentProposals:
          card.status === "pending"
            ? upsertAgentProposal(
                state.samplePreviewActive ? [] : state.agentProposals,
                card.proposal,
              )
            : (state.samplePreviewActive ? [] : state.agentProposals).filter(
                (proposal) => proposal.id !== card.proposal.id,
              ),
        approvingAgentProposalIds:
          card.status === "pending"
            ? state.samplePreviewActive
              ? []
              : state.approvingAgentProposalIds
            : (state.samplePreviewActive
                ? []
                : state.approvingAgentProposalIds
              ).filter((id) => id !== card.proposal.id),
      };
    }),
  addAgentProposal: (proposal: AgentProposalEvent) => {
    set((state) => ({
      ...exitSamplePreviewState(state.samplePreviewActive),
      agentProposals: upsertAgentProposal(
        (state.samplePreviewActive ? [] : state.agentProposals).slice(-49),
        proposal,
      ),
    }));
    // Questions default to the graph: auto-record a Question node (local,
    // no LLM, never rate-limits). The card then only offers the OPTIONAL
    // "Ask AI" action to fetch a possible answer — audio-graph-83cc T5 adds
    // a SECOND, independent question-kind side effect below (the
    // auto-answer trigger), which now makes that "OPTIONAL" fetch also
    // happen automatically for Signal-admitted cards; a fragment or
    // otherwise non-admitted question still only ever gets this local,
    // free graph write plus the manual "Ask AI" button.
    if (proposal.kind === "question") {
      const text =
        proposal.body?.replace(
          /^Consider answering or linking this question:\s*/i,
          "",
        ) || proposal.title;
      void Promise.resolve(
        invoke("add_question_to_graph", {
          text,
          speaker: proposal.speaker_label ?? null,
          sourceSegmentId: proposal.source_segment_id ?? null,
        }),
      ).catch((err) =>
        console.error("auto add_question_to_graph failed:", err),
      );

      // audio-graph-83cc T5 (deliverable b): the auto-answer trigger.
      // Hooked into THIS ONE funnel every card passes through exactly
      // once — never a render path, never a `useEffect` over the queue
      // (a remount/StrictMode double-invoke of an effect would double-
      // spend; a plain function call inside a store action cannot
      // double-fire the way an effect can). Fire-and-forget: never awaited,
      // never blocks `addAgentProposal` itself, and `answerQuestionCard`
      // (below) never throws regardless of outcome.
      //
      // Belt (deliverable f): read the mirrored, read-only
      // `agent_auto_answer.enabled` off switch BEFORE even checking
      // admission — an absent/not-yet-loaded `settings` or an explicit
      // `false` both skip the dispatch entirely (never `=== true` by
      // omission). Rust's own `evaluate_answer_spend_gate` re-checks the
      // SAME setting server-side (its `Disabled` refusal) — the suspenders
      // that hold even if this mirror goes stale or a future caller skips
      // this check.
      //
      // Gate (Q2, "both gates for one release"): `autoAnswerAdmits` is the
      // FE half (Signal-queue admission, by construction — see that
      // function's own doc). It is read AFTER the state update above via a
      // fresh `get()` call, so it sees THIS proposal already merged into
      // `agentProposals` — matching exactly what a render immediately after
      // this action would compute.
      //
      // Idempotency: `autoAnswerAttemptedProposalIds` (recorded
      // SYNCHRONOUSLY, before the async `answerQuestionCard` call below even
      // starts) is what makes a DUPLICATE `addAgentProposal` call for the
      // exact same id (upsert semantics — a replayed/re-emitted backend
      // event, a double-mount) dispatch AT MOST once. Nothing else in this
      // window would catch it: the card carries no `answer` yet (that only
      // lands once the stream's terminal frame does, via `AGENT_CARD_UPDATE`
      // — see T1/T3, and `useTauriEvents.ts`'s listener, wired in this fix
      // round: it emitted since T3/T3G but nothing consumed it before now),
      // so a second synchronous call would otherwise see the
      // identical "admitted, unanswered" state and re-dispatch. Marked
      // regardless of outcome (accepted, refused, or a later stream
      // failure) — deliberately NOT a retry mechanism (the ticket's own
      // stop condition): the only way back in for a specific card, ever, is
      // the manual Ask AI / Retry button.
      // Converse exclusion (fix round, scope-honesty finding): Rust's own
      // `evaluate_answer_spend_gate` `Converse` refusal only observes
      // `AppState::is_converse_active`, which `start_converse` sets — i.e.
      // the NATIVE S2S engine only (see `src-tauri/src/events.rs`'s doc on
      // `AnswerRefusalReason::Converse`). The DEFAULT `converseEngine`
      // ("pipelined") never calls `start_converse`; it runs
      // `sendChatMessage`/`useConverseFrontLeg` instead, so Rust cannot see
      // it at all. `conversationMode` is FE-only session state Rust has no
      // access to either way (not a re-derived W9 threshold), so checking it
      // here is the only place this half of the exclusion can live — this
      // covers BOTH engines directly rather than relying on Rust's
      // native-only half.
      if (
        get().settings?.agent_auto_answer?.enabled === true &&
        get().conversationMode !== "converse"
      ) {
        const {
          liveAssistCards,
          agentProposals,
          autoAnswerAttemptedProposalIds,
        } = get();
        if (
          !autoAnswerAttemptedProposalIds.has(proposal.id) &&
          autoAnswerAdmits(proposal, liveAssistCards, agentProposals)
        ) {
          set((state) => ({
            autoAnswerAttemptedProposalIds: new Set(
              state.autoAnswerAttemptedProposalIds,
            ).add(proposal.id),
          }));
          void get().answerQuestionCard(proposal.id, true);
        }
      }
    }
  },
  askAgentProposal: async (proposalId: string) => {
    const proposal = get().agentProposals.find((p) => p.id === proposalId);
    if (!proposal) return;
    const question =
      proposal.body?.replace(
        /^Consider answering or linking this question:\s*/i,
        "",
      ) || proposal.title;
    // Preserve the card as a dismissed live-assist record, then route the
    // question through the normal streaming chat (429-safe: errors surface
    // in the chat bubble rather than throwing).
    const dismissed = await get().dismissAgentProposal(proposalId);
    if (!dismissed) return;
    await get().sendChatMessage(question);
  },
  answerQuestionCard: async (proposalId: string, auto = false) => {
    const { settings } = get();
    if (!settings) {
      // audio-graph-83cc T5: an `auto` dispatch reaching this function at
      // all already implies the trigger's own belt check
      // (`addAgentProposal`) saw a loaded, enabled `settings.agent_auto_answer`
      // — this branch is unreachable for `auto` in practice. Still guarded
      // defensively here (never a visible banner for a background
      // auto-fire the user never asked for — deliverable c's drop-not-queue
      // spirit) rather than assumed unreachable.
      if (!auto) set({ error: i18n.t("errors.providerSettingsLoading") });
      return;
    }
    const deferredProvider = deferredProviderForChatStart(settings);
    if (deferredProvider) {
      if (!auto) set({ error: providerDeferredMessage(deferredProvider) });
      return;
    }
    const existing =
      get().agentProposals.find((p) => p.id === proposalId) ??
      get().liveAssistCards.find((c) => c.proposal.id === proposalId)?.proposal;
    if (!existing) return;
    const question = questionTextForProposal(existing);

    if (!auto) {
      // Optimistic: show "streaming" the instant the click fires, before the
      // dispatch even resolves — same shape as `sendChatMessage`'s
      // placeholder, just per-card instead of appended to a shared log.
      // Skipped for `auto` (audio-graph-83cc T5, deliverable c,
      // drop-not-queue): a refused auto dispatch must leave NO visible
      // trace, and setting-then-clearing this draft on a fast refusal would
      // flash a "thinking" ghost for a dispatch nobody clicked and that
      // never actually started streaming.
      get().setAnswerDraft(proposalId, {
        status: "streaming",
        text: "",
        requestId: null,
      });
    }

    let armedRequestId: string | null = null;
    const coalescer = createChatStreamCoalescer({
      onDelta: (delta) => {
        if (armedRequestId === null) return;
        get().appendAnswerDraftDelta(proposalId, armedRequestId, delta);
      },
      onDone: () => {
        // audio-graph-83cc T4 fix-round finding (minor): a SUPERSEDED
        // dispatch's terminal frame must never clobber a newer dispatch's
        // draft for the same card (e.g. a double-click on Ask AI/Retry
        // before React re-renders to hide the button, arming a second
        // `armedRequestId` for `proposalId`). Mirrors the staleness guard
        // `appendAnswerDraftDelta` already applies to delta frames, extended
        // to the terminal write here.
        if (get().answerDrafts[proposalId]?.requestId !== armedRequestId) {
          return;
        }
        // The durable `CardAnswer` is expected to land on `liveAssistCards`
        // via the backend's own event (see `answerDrafts.ts`'s module doc) —
        // clear the transient draft rather than leave a stale "streaming"
        // ghost.
        get().clearAnswerDraft(proposalId);
      },
      onFailed: (failedEvent) => {
        if (get().answerDrafts[proposalId]?.requestId !== armedRequestId) {
          return;
        }
        // T5: this handler runs IDENTICALLY for `auto` and manual — a
        // dispatch that WAS accepted (past this point, the gate already let
        // it through) and later fails mid-stream is a genuine
        // `CardAnswerStatus.Failed`, not a gate refusal, and `Failed stays
        // actionable so Retry is reachable` (deliverable d's lifecycle rule)
        // only makes sense if this failure state is visible for auto
        // dispatches too. Drop-not-queue (deliverable c) is scoped to the
        // dispatch-START refusal in the `catch` below, not to a
        // post-acceptance stream error.
        get().setAnswerDraft(proposalId, {
          status: "failed",
          text: failedEvent.full_text,
          requestId: armedRequestId,
          failure: normalizeRuntimeDiagnostic(failedEvent.diagnostic),
        });
      },
    });

    try {
      const dispatch = await invoke<AnswerQuestionCardDispatch>(
        ANSWER_QUESTION_CARD_COMMAND,
        {
          proposalId,
          question,
          auto,
          channel: coalescer.channel,
        },
      );
      armedRequestId = dispatch.request_id;
      get().setAnswerDraft(proposalId, {
        status: "streaming",
        text: "",
        requestId: armedRequestId,
      });
      coalescer.arm(armedRequestId);
      // audio-graph-83cc T5, deliverable e: count only a dispatch Rust's own
      // spend gate actually ACCEPTED (this line only runs once `invoke` has
      // resolved) — a refused auto-trigger never reaches here, so a burst
      // of refusals can never inflate the counter chip.
      if (auto) {
        get().recordAutoAnswerDispatch();
      }
    } catch (err) {
      coalescer.disarm();
      if (auto) {
        // audio-graph-83cc T5, deliverable c (drop-not-queue): ANY
        // refusal — busy, capped, interval, disabled, converse,
        // weak-signal, duplicate (every `AnswerRefusalReason`) — or any
        // other dispatch-start failure is DROPPED here: no error banner,
        // no "failed" draft carrying a Retry affordance nobody asked for.
        // At most, clean up a draft for this card (a no-op today, since
        // the optimistic pre-invoke set above is skipped for `auto` — see
        // that comment — but kept here so a future change to that skip
        // can't silently leave a stale draft behind either).
        get().clearAnswerDraft(proposalId);
        return;
      }
      get().setAnswerDraft(proposalId, {
        status: "failed",
        text: errorToMessage(err),
        requestId: null,
      });
    }
  },
  askQuestion: async (text: string) => {
    const trimmed = text.trim();
    if (!trimmed) return;
    const { settings } = get();
    if (!settings) {
      set({ error: i18n.t("errors.providerSettingsLoading") });
      return;
    }
    const deferredProvider = deferredProviderForChatStart(settings);
    if (deferredProvider) {
      set({ error: providerDeferredMessage(deferredProvider) });
      return;
    }
    get().setComposerError(null);

    // Unlike `answerQuestionCard`, there is no card (and so no draft key)
    // until the dispatch resolves — the mint-and-ask round trip is one call.
    // A synchronous rejection has nowhere to thread onto a per-card draft,
    // hence `composerError` instead (see `answerDrafts.ts`'s module doc).
    let cardId: string | null = null;
    let armedRequestId: string | null = null;
    const coalescer = createChatStreamCoalescer({
      onDelta: (delta) => {
        if (cardId === null || armedRequestId === null) return;
        get().appendAnswerDraftDelta(cardId, armedRequestId, delta);
      },
      onDone: () => {
        if (cardId === null) return;
        // audio-graph-83cc T4 fix-round finding (minor): same staleness
        // guard as `answerQuestionCard`'s `onDone` — see that action's
        // comment. Guards against a Retry (`answerQuestionCard`) re-arming
        // this same freshly-minted card before this dispatch's own terminal
        // frame lands.
        if (get().answerDrafts[cardId]?.requestId !== armedRequestId) {
          return;
        }
        get().clearAnswerDraft(cardId);
      },
      onFailed: (failedEvent) => {
        if (cardId === null) return;
        if (get().answerDrafts[cardId]?.requestId !== armedRequestId) {
          return;
        }
        get().setAnswerDraft(cardId, {
          status: "failed",
          text: failedEvent.full_text,
          requestId: armedRequestId,
          failure: normalizeRuntimeDiagnostic(failedEvent.diagnostic),
        });
      },
    });

    try {
      const dispatch = await invoke<AskQuestionCardDispatch>(
        ASK_QUESTION_CARD_COMMAND,
        { text: trimmed, channel: coalescer.channel },
      );
      cardId = dispatch.record.proposal.id;
      armedRequestId = dispatch.request_id;
      get().upsertLiveAssistCard(dispatch.record);
      get().setAnswerDraft(cardId, {
        status: "streaming",
        text: "",
        requestId: armedRequestId,
      });
      coalescer.arm(armedRequestId);
    } catch (err) {
      coalescer.disarm();
      get().setComposerError(errorToMessage(err));
    }
  },
  approveAgentProposal: async (proposalId: string) => {
    const proposal = get().agentProposals.find(
      (item) => item.id === proposalId,
    );
    if (!proposal) {
      set({ error: "Agent proposal no longer exists" });
      return null;
    }
    if (get().approvingAgentProposalIds.includes(proposalId)) {
      return null;
    }
    set((state) => ({
      approvingAgentProposalIds: [
        ...state.approvingAgentProposalIds,
        proposalId,
      ],
    }));
    // Counted before awaiting: a clear that lands meanwhile keeps the
    // approval's summary out of the cleared chat (the backend drops it too).
    const clearsAtStart = chatClears;
    try {
      const card = await invoke<LiveAssistCardRecord>(
        "approve_agent_proposal",
        { proposalId },
      );
      const result = card.outcome;
      if (!result) {
        throw new Error("Approved live assist card did not include an outcome");
      }
      const message: ChatMessage = {
        role: "assistant",
        content: result.message,
      };
      set((state) => ({
        liveAssistCards: upsertLiveAssistCardRecord(
          state.liveAssistCards,
          card,
        ),
        agentProposals: state.agentProposals.filter(
          (item) => item.id !== proposalId,
        ),
        approvingAgentProposalIds: state.approvingAgentProposalIds.filter(
          (id) => id !== proposalId,
        ),
        chatMessages:
          chatClears === clearsAtStart
            ? [...state.chatMessages, message]
            : state.chatMessages,
        error: null,
      }));
      return result;
    } catch (e) {
      set((state) => ({
        approvingAgentProposalIds: state.approvingAgentProposalIds.filter(
          (id) => id !== proposalId,
        ),
        error: errorToMessage(e),
      }));
      return null;
    }
  },
  dismissAgentProposal: async (proposalId: string) => {
    if (get().approvingAgentProposalIds.includes(proposalId)) {
      return null;
    }
    try {
      const card = await invoke<LiveAssistCardRecord | null>(
        "dismiss_agent_proposal",
        { proposalId },
      );
      set((state) => {
        // audio-graph-83cc T4: a dismissed card never keeps a stale
        // "streaming"/"failed" answer-draft ghost around (answerDrafts.ts's
        // module doc).
        const answerDrafts = { ...state.answerDrafts };
        delete answerDrafts[proposalId];
        return {
          liveAssistCards: card
            ? upsertLiveAssistCardRecord(state.liveAssistCards, card)
            : state.liveAssistCards,
          agentProposals: state.agentProposals.filter(
            (item) => item.id !== proposalId,
          ),
          approvingAgentProposalIds: state.approvingAgentProposalIds.filter(
            (id) => id !== proposalId,
          ),
          answerDrafts,
        };
      });
      return card;
    } catch (err) {
      console.error("Failed to dismiss agent proposal:", err);
      set({ error: errorToMessage(err) });
      return null;
    }
  },
  clearAgentProposals: async () => {
    if (get().approvingAgentProposalIds.length > 0) {
      return [];
    }
    try {
      const cards = await invoke<LiveAssistCardRecord[]>(
        "clear_agent_proposals",
      );
      set((state) => {
        // audio-graph-83cc T4 fix-round finding: only the cards THIS call
        // actually dismissed lose their draft — `answerDrafts` can outlive
        // `"pending"` (an approved card's draft is never cleared, since
        // `approveAgentProposal` doesn't touch it), so a wholesale `{}` reset
        // here would silently delete an unrelated approved card's failure
        // text and Retry affordance. Mirrors `dismissAgentProposal`'s
        // per-card discipline exactly, one line up in this same file.
        const answerDrafts = { ...state.answerDrafts };
        for (const dismissedCard of cards) {
          delete answerDrafts[dismissedCard.proposal.id];
        }
        return {
          liveAssistCards: cards.reduce(
            upsertLiveAssistCardRecord,
            state.liveAssistCards,
          ),
          answerDrafts,
          agentProposals: [],
          approvingAgentProposalIds: [],
        };
      });
      return cards;
    } catch (err) {
      console.error("Failed to clear agent proposals:", err);
      set({ error: errorToMessage(err) });
      return [];
    }
  },
  clearTranscript: () =>
    set((state) =>
      state.samplePreviewActive
        ? clearSamplePreviewState()
        : {
            samplePreviewActive: false,
            pendingFinalizingSession: null,
            transcriptSegments: [],
            asrPartial: null,
            asrSpanRevisions: [],
            diarizationSpanRevisions: [],
            sessionTimeline: null,
            sessionTimelineTotalCount: null,
            sessionTimelineLoading: false,
            transcriptSeekTarget: null,
            graphEdgeFocus: null,
            sessionTranscriptEvents: [],
            sessionProjectionEvents: [],
            noteSpeakerLabels: null,
            materializedNotes: null,
            materializedProjectionGraph: null,
            notesLensStatus: { type: "idle" as const },
            graphLensStatus: { type: "idle" as const },
            turnEvents: [],
            agentStatus: null,
            agentProposals: [],
            liveAssistCards: [],
            approvingAgentProposalIds: [],
          },
    ),
  resetSessionView: (liveSessionId) => {
    historicalLoadGeneration += 1;
    set((state) => ({
      ...sessionViewReset(state),
      liveSessionId: liveSessionId ?? null,
    }));
  },
  loadSampleSessionPreview: (language?: string) => {
    // Capture owns the store from Start onwards: the sample must not land in
    // the store a starting or running capture opens into.
    if (liveCaptureHoldsStore(get())) return;
    set(sampleSessionPreviewState(language));
  },
  loadSessionTimeline: async (sessionId: string) => {
    set({ sessionTimelineLoading: true });
    // Stale-async guard: if the user loads session B while session A's fold is
    // still in flight, A's late response must NOT clobber B's timeline (or its
    // loading flag — B's own fold owns it now). The requested id must still be
    // the loaded session when the response lands, on success AND failure.
    const isStale = () => get().loadedSessionId !== sessionId;
    try {
      // `limit` (seed audio-graph-4fa5 deliverable e): cap the fold to the
      // same tail `SeekTimeline` renders (`entries.slice(-MAX_BLOCKS)`) so a
      // long session's full span log is never serialized just to be sliced
      // away client-side. `total_count` (fix-round finding) is the fold's
      // full length BEFORE that cap — stored separately so the "showing the
      // last N of TOTAL" notice can still fire even though `entries.length`
      // itself can never again exceed `limit`.
      const fold = await invoke<SessionTimelineFold>(
        "build_session_timeline_cmd",
        { sessionId, limit: TRANSCRIPT_WINDOW_SIZE },
      );
      if (isStale()) return fold.entries;
      set({
        sessionTimeline: fold.entries,
        sessionTimelineTotalCount: fold.total_count,
        sessionTimelineLoading: false,
        error: null,
      });
      return fold.entries;
    } catch (e) {
      if (isStale()) return [];
      // A failed fold must not blank the transcript view — surface the error
      // and fall back to an empty timeline so the strip renders its graceful
      // empty state rather than staying in a perpetual loading spinner.
      set({
        sessionTimeline: [],
        sessionTimelineTotalCount: 0,
        sessionTimelineLoading: false,
        error: errorToMessage(e),
      });
      return [];
    }
  },
  loadSessionNotesArtifacts: async (sessionId: string) => {
    set({ notesLensStatus: { type: "loading" } });
    // Stale-async guard, matching `loadSessionTimeline`: a response landing
    // after the store has moved on to a different (or no) session must not
    // clobber that session's state.
    const isStale = () => get().loadedSessionId !== sessionId;
    try {
      const artifacts = await invoke<SessionNotesArtifacts>(
        "load_session_notes_artifacts_cmd",
        { sessionId },
      );
      if (isStale()) return;
      const { noteSpeakerLabels: held, pipelineStatus } = get();
      set({
        materializedNotes: artifacts.notes ?? null,
        noteSpeakerLabels:
          held?.sessionId === sessionId &&
          held.speakerRevision >= 0 &&
          sessionAdmits(pipelineStatus, sessionId)
            ? held
            : {
                sessionId,
                speakerRevision: -1,
                labels: artifacts.speaker_labels ?? {},
              },
        sessionProjectionEvents: artifacts.projection_events ?? [],
        notesLensStatus: { type: "ready" },
      });
    } catch (e) {
      if (isStale()) return;
      const refusal = artifactTooLargeDetails(e);
      set({
        notesLensStatus: refusal
          ? { type: "refused", ...refusal }
          : { type: "error", message: errorToMessage(e) },
      });
    }
  },
  loadSessionGraphArtifact: async (sessionId: string) => {
    set({ graphLensStatus: { type: "loading" } });
    const isStale = () => get().loadedSessionId !== sessionId;
    try {
      const graph = await invoke<MaterializedGraph | null>(
        "load_session_graph_artifact_cmd",
        { sessionId },
      );
      if (isStale()) return;
      set({
        materializedProjectionGraph: graph ?? null,
        graphLensStatus: { type: "ready" },
      });
    } catch (e) {
      if (isStale()) return;
      const refusal = artifactTooLargeDetails(e);
      set({
        graphLensStatus: refusal
          ? { type: "refused", ...refusal }
          : { type: "error", message: errorToMessage(e) },
      });
    }
  },
  seekTranscriptToSegment: (segmentId: string | null) =>
    set((state) =>
      segmentId
        ? {
            transcriptSeekTarget: {
              segmentId,
              nonce: (state.transcriptSeekTarget?.nonce ?? 0) + 1,
            },
          }
        : { transcriptSeekTarget: null },
    ),
  focusGraphEdges: (edgeIds: string[] | null) =>
    set((state) =>
      edgeIds && edgeIds.length > 0
        ? {
            graphEdgeFocus: {
              edgeIds,
              nonce: (state.graphEdgeFocus?.nonce ?? 0) + 1,
            },
          }
        : { graphEdgeFocus: null },
    ),

  // ── Knowledge graph ──────────────────────────────────────────────────
  graphSnapshot: emptyGraphSnapshot(),
  setGraphSnapshot: (snapshot) =>
    set((state) => {
      // Preserve node object identity across snapshots. react-force-graph
      // stores each node's live simulation state (x/y/vx/vy/fx/fy) ON the
      // node object; if we hand it brand-new objects every GRAPH_UPDATE the
      // D3 force sim reheats and all nodes jump. Reuse the prior object for
      // any node whose id we already have (refreshing its data fields), so
      // the layout stays warm and stable.
      const prev = new Map(
        (state.samplePreviewActive ? [] : state.graphSnapshot.nodes).map(
          (n) => [n.id, n],
        ),
      );
      const nodes = snapshot.nodes.map((incoming) => {
        const existing = prev.get(incoming.id);
        return existing ? Object.assign(existing, incoming) : incoming;
      });
      // Seed positions for any node that doesn't have one yet (new nodes),
      // using already-positioned nodes from the merged set.
      const positioned = new Map(nodes.map((n) => [n.id, n]));
      seedNodePositions(nodes, snapshot.links, positioned);
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        graphSnapshot: { ...snapshot, nodes },
      };
    }),
  applyGraphDelta: (delta: GraphDelta) =>
    set((state) => {
      const graphSnapshot = state.samplePreviewActive
        ? emptyGraphSnapshot()
        : state.graphSnapshot;
      const removedNodes = new Set(delta.removed_node_ids);
      const removedEdges = new Set(delta.removed_edge_ids);
      const prev = new Map(graphSnapshot.nodes.map((n) => [n.id, n]));
      const nodes = new Map<string, GraphNode>();

      for (const node of graphSnapshot.nodes) {
        if (!removedNodes.has(node.id)) {
          nodes.set(node.id, node);
        }
      }
      for (const node of delta.added_nodes) {
        nodes.set(node.id, node);
      }
      for (const node of delta.updated_nodes) {
        // Merge onto the existing object to keep its x/y; a fresh object
        // would reset the node to origin and reheat the layout.
        const existing = prev.get(node.id);
        nodes.set(node.id, existing ? Object.assign(existing, node) : node);
      }

      const nextNodes = [...nodes.values()];
      const links = new Map<string, GraphLink>();
      for (const link of graphSnapshot.links) {
        const source = graphEndpointId(link.source);
        const target = graphEndpointId(link.target);
        const id = graphLinkId(link);
        if (
          !removedEdges.has(id) &&
          !removedNodes.has(source) &&
          !removedNodes.has(target)
        ) {
          links.set(id, link);
        }
      }
      for (const edge of delta.added_edges) {
        links.set(edge.id, edge);
      }
      // Merge edge weight/label changes onto existing links by id (or add
      // them if we somehow don't have the edge yet), so edge strength
      // stays current between full snapshots.
      for (const edge of delta.updated_edges ?? []) {
        const existing = links.get(edge.id);
        links.set(edge.id, existing ? Object.assign(existing, edge) : edge);
      }

      const nextLinks = [...links.values()];
      seedNodePositions(
        nextNodes,
        nextLinks,
        nodes as Map<string, PositionedNode>,
      );
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        graphSnapshot: {
          nodes: nextNodes,
          links: nextLinks,
          stats: {
            total_nodes: nextNodes.length,
            total_edges: nextLinks.length,
            total_episodes: graphSnapshot.stats.total_episodes,
          },
        },
      };
    }),

  // ── Exports ──────────────────────────────────────────────────────────
  exportTranscript: async () => {
    if (get().samplePreviewActive) {
      return JSON.stringify(
        {
          session_id: SAMPLE_SESSION_ID,
          preview: true,
          segments: get().transcriptSegments,
          events: get().sessionTranscriptEvents,
        },
        null,
        2,
      );
    }
    return await invoke<string>("export_transcript");
  },
  exportGraph: async () => {
    if (get().samplePreviewActive) {
      return JSON.stringify(
        {
          session_id: SAMPLE_SESSION_ID,
          preview: true,
          materialized_graph: get().materializedProjectionGraph,
          snapshot: get().graphSnapshot,
        },
        null,
        2,
      );
    }
    return await invoke<string>("export_graph");
  },
  getSessionId: async () => {
    if (get().samplePreviewActive) return SAMPLE_SESSION_ID;
    return await invoke<string>("get_session_id");
  },

  // ── Pipeline status ──────────────────────────────────────────────────
  pipelineStatus: NO_PIPELINE_STATUS,
  setPipelineStatus: (status) => {
    const state = get();
    // One ingestion path for events, status reads and every reply's or
    // refusal's snapshot: one no newer than the applied snapshot is dropped
    // whole, whichever path delivered it.
    if (
      !isPipelineStatus(status) ||
      status.revision <= state.pipelineStatus.revision
    ) {
      return;
    }
    const previous = state.pipelineStatus;
    // The session aggregates reset once per epoch advance, and on the first
    // snapshot a realm applies: content that arrived before it belongs to no
    // session this window has seen, so it is fenced as a rotation's is. The
    // built-in sample opened before a first snapshot that shows nothing live
    // stays: the store holds only the sample (live content ends it).
    const rotated =
      previous.revision < 0 || status.session.epoch > previous.session.epoch;
    const keepsSample =
      previous.revision < 0 &&
      state.samplePreviewActive &&
      status.capture_state.phase === "idle" &&
      status.transcription === null;
    if (rotated) historicalLoadGeneration += 1;
    const { id } = status.capture_state;
    const sameCapture = compareCaptureIds(previous.capture_state.id, id) === 0;
    // A committed capture ended since the applied snapshot, however it
    // ended: this window's Stop, the tray's, or its last source lost. The
    // window lands on its session once, from the snapshots alone, whatever
    // it saw of that capture before. Its data is resident only if this realm
    // started that capture (its attachment epoch: a realm loaded while the
    // capture ran or stopped never held all of its data), the store showed
    // that live session, and this snapshot does not reset it.
    const ended = captureEndedSince(previous, status);
    const landing =
      ended !== null
        ? captureEndLanding(
            state,
            ended.session_id,
            ended.id.epoch === state.captureEpoch &&
              !rotated &&
              !state.samplePreviewActive &&
              state.loadedSessionId === null &&
              previous.session.id === ended.session_id,
          )
        : {};
    // One rule for a Start in flight and one whose outcome is unknown: a
    // snapshot showing that id registered, or retired, settles it, whether
    // or not its own reply ever arrives.
    const unknownStart =
      state.unknownStart !== null && !startSettledBy(status, state.unknownStart)
        ? state.unknownStart
        : null;
    const view = snapshotView(status);
    set({
      ...(rotated && !keepsSample ? sessionViewReset(state) : {}),
      // A rotation this window has seen names the live session whose
      // results it takes from now on (#550).
      ...(rotated && previous.revision >= 0
        ? { liveSessionId: status.session.id }
        : {}),
      ...landing,
      pipelineStatus: status,
      ...view,
      // A display clock only: when this renderer first saw the shown
      // capture recording, kept while that capture stops.
      captureStartTime: view.isCapturing
        ? sameCapture && state.captureStartTime !== null
          ? state.captureStartTime
          : Date.now()
        : null,
      startPending:
        state.startPending !== null &&
        !startSettledBy(status, state.startPending)
          ? state.startPending
          : null,
      // A Stop is settled as a Start is: by a snapshot that leaves nothing
      // it could end, whether or not its own reply ever arrives.
      stopsPending: state.stopsPending.filter(
        (stop) => stop.command === null || !stopSettledBy(status, stop.command),
      ),
      unknownStart,
      captureUnknown: unknownStart !== null || state.unknownStops.length > 0,
    });
    // Best-effort refresh so the rail picks up the ended session's real entry
    // (and the optimistic row clears itself) as soon as the index catches up.
    if (ended !== null) void get().listSessions();
  },
  reconcileCapture: async () => {
    // The Stops whose outcome is unknown when this read begins: only those
    // can it settle. A Stop whose reply is lost after the read sampled the
    // backend may have run after that sample.
    const reconciling = get().unknownStops;
    let status: unknown;
    try {
      // Read every few seconds while capture is not idle: a failing backend
      // relays one diagnostic per failure streak, not one per read.
      status = await rawInvoke<unknown>("get_pipeline_status");
    } catch {
      if (!reconcileFailing) {
        reconcileFailing = true;
        captureFrontendError("frontend.invoke.error", {
          category: "frontend",
          surface: "invoke",
          component: "get_pipeline_status",
        });
      }
      // The next trigger reads again.
      return;
    }
    reconcileFailing = false;
    if (!isPipelineStatus(status)) return;
    get().setPipelineStatus(status);
    // A fresh read is what the backend holds now, whatever a Stop whose
    // reply was lost before it began did.
    set((state) => {
      const unknownStops = state.unknownStops.filter(
        (untold) =>
          !reconciling.some((id) => compareCaptureIds(id, untold) === 0),
      );
      return {
        unknownStops,
        captureUnknown: captureUnknownOf({ ...state, unknownStops }),
      };
    });
  },
  pipelineLatencies: {},
  setPipelineLatency: (sample: PipelineLatencyEvent) =>
    set((state) => ({
      pipelineLatencies: {
        ...state.pipelineLatencies,
        [sample.stage]: sample,
      },
    })),
  latestAudioConsumerHealth: null,
  setAudioConsumerHealth: (payload: ProcessedAudioConsumerHealthPayload) =>
    set({ latestAudioConsumerHealth: payload }),
  persistenceQueueBackpressure: {},
  setPersistenceQueueBackpressure: (payload) =>
    set((state) => {
      const next = { ...state.persistenceQueueBackpressure };
      if (payload.is_backpressured) {
        next[payload.writer] = payload;
      } else {
        delete next[payload.writer];
      }
      return { persistenceQueueBackpressure: next };
    }),

  // ── Speakers ─────────────────────────────────────────────────────────
  speakers: [],
  addOrUpdateSpeaker: (speaker) =>
    set((state) => {
      const existingSpeakers = state.samplePreviewActive ? [] : state.speakers;
      const idx = existingSpeakers.findIndex((s) => s.id === speaker.id);
      if (idx >= 0) {
        const updated = [...existingSpeakers];
        updated[idx] = speaker;
        return {
          ...exitSamplePreviewState(state.samplePreviewActive),
          speakers: updated,
        };
      }
      return {
        ...exitSamplePreviewState(state.samplePreviewActive),
        speakers: [...existingSpeakers, speaker],
      };
    }),
  clearSpeakers: () =>
    set((state) => ({
      ...exitSamplePreviewState(state.samplePreviewActive),
      speakers: [],
    })),

  // ── Capture state ────────────────────────────────────────────────────
  // Every flag here derives from the applied `pipelineStatus` alone (see
  // `setPipelineStatus`); the Start and Stop spinners are settled by their
  // own command's outcome (a Start's also by a snapshot that settles it) and
  // never stand in for capture state.
  captureStatus: "idle",
  isCapturing: false,
  captureStartTime: null,
  backpressuredSources: [],
  // No snapshot is applied yet: the backend may hold a capture.
  captureUnknown: true,
  unknownStart: null,
  unknownStops: [],
  startPending: null,
  stopsPending: [],
  commandSeq: 0,
  captureAttach: "detached",
  captureEpoch: null,
  captureRealm: null,
  attachCapture: () => {
    const { captureAttach, captureRealm } = get();
    if (captureAttach === "attaching" || captureAttach === "ready") return;
    // One token per realm, so a repeated delivery of this attach changes
    // nothing and a reload's attach fences the previous page's starts.
    attachRealm(captureRealm ?? newCaptureToken()).catch(() => {
      // `attachRealm` shows the failure; the next Start retries it.
    });
  },
  startCapture: async () => {
    const state = get();
    const { selectedSourceIds, audioSources, captureAttach, captureEpoch } =
      state;
    // One start at a time, and none while the backend holds, or may hold, a
    // capture: a second press (or shortcut) must not reset the view again.
    if (captureToggle(state).offersStop) return null;
    // No Start waits for the attachment: until it is ready nothing starts,
    // and a Start after a failed one retries it.
    if (captureAttach !== "ready" || captureEpoch === null) {
      if (captureAttach === "failed") get().attachCapture();
      return null;
    }
    if (selectedSourceIds.length === 0) {
      set({ error: "No audio source selected" });
      return null;
    }
    // A historical load in flight at the press must not land.
    historicalLoadGeneration += 1;
    startPresses += 1;
    const press = startPresses;
    // The capture id is this start's command id: the next number of this
    // realm's attachment, shared with every other ordered command. It is
    // numbered and reserved in the same step as the press, before anything
    // yields: a second Start sees it in flight, and a Stop is offered.
    const id = numberCommand(captureEpoch);
    set((current) => ({
      // The spinner: session loaders refuse from here until the start
      // settles, so no historical session lands in the store the capture is
      // about to open into.
      startPending: id,
      ...exitSamplePreviewState(current.samplePreviewActive),
      // Starting a fresh live capture leaves any historical session view, so
      // the data-route report should follow the live session, not the old one.
      loadedSessionId: null,
      // A prior stop's optimistic "finalizing" row claims the store still
      // holds that session's resident in-memory data (SessionsBrowser's
      // `handleSelect` uses `optimistic` to skip a redundant `loadSession`).
      // Starting a fresh capture immediately below clears/overwrites every
      // one of those session-scoped fields for the NEW session, so that
      // premise is void — clear the pending row rather than let it outlive
      // the data it described.
      pendingFinalizingSession: null,
      // Historical Review and Live currently share one frontend view store.
      // Clear every session-scoped projection before live listeners resume so
      // the first new event cannot append to or overwrite historical data.
      transcriptSegments: [],
      graphSnapshot: {
        nodes: [],
        links: [],
        stats: { total_nodes: 0, total_edges: 0, total_episodes: 0 },
      },
      asrPartial: null,
      asrSpanRevisions: [],
      diarizationSpanRevisions: [],
      sessionTranscriptEvents: [],
      sessionProjectionEvents: [],
      noteSpeakerLabels: null,
      materializedNotes: null,
      materializedProjectionGraph: null,
      notesLensStatus: { type: "idle" as const },
      graphLensStatus: { type: "idle" as const },
      liveAssistCards: [],
      agentProposals: [],
      approvingAgentProposalIds: [],
      speakers: [],
      // The After seek-timeline is a loaded-session affordance; a fresh live
      // capture has no folded timeline yet, so clear the prior session's.
      sessionTimeline: null,
      sessionTimelineTotalCount: null,
      sessionTimelineLoading: false,
      transcriptSeekTarget: null,
      graphEdgeFocus: null,
    }));
    const sourcesBySelectionId = new Map<string, AudioSourceInfo>();
    for (const source of audioSources) {
      sourcesBySelectionId.set(source.id, source);
      if (source.capture_target)
        sourcesBySelectionId.set(source.capture_target, source);
    }
    const sources: { sourceId: string; source?: AudioSourceInfo }[] =
      selectedSourceIds.map((sourceId) => {
        const source = sourcesBySelectionId.get(sourceId);
        return source ? { sourceId, source } : { sourceId };
      });
    const sourceAt = (index: number) => {
      const selectionId = selectedSourceIds[index];
      return selectionId === undefined
        ? undefined
        : sourcesBySelectionId.get(selectionId);
    };
    // Settle this start by its own outcome: a reply in the closed set, or a
    // refusal the contract names (its snapshot is applied first), tells it.
    // A lost or unreadable reply, an outcome outside the closed set, or any
    // other refusal, whatever snapshot it carries, leaves it unknown until a
    // snapshot settles that id, as one does for a start still in flight.
    const settle = (told: boolean) =>
      set((current) => {
        const inFlight =
          current.startPending !== null &&
          compareCaptureIds(current.startPending, id) === 0;
        const startPending = inFlight ? null : current.startPending;
        if (told) return { startPending };
        const unknownStart = startSettledBy(current.pipelineStatus, id)
          ? current.unknownStart
          : id;
        return {
          startPending,
          unknownStart,
          captureUnknown: captureUnknownOf({ ...current, unknownStart }),
        };
      });
    let error: string | null;
    try {
      // One aggregate start: the backend acknowledges every source or rolls
      // all of them back, so there is nothing to undo here on failure.
      const reply = await invoke<unknown>("start_capture", { id, sources });
      const snapshot = replySnapshot(reply);
      if (snapshot !== null) get().setPipelineStatus(snapshot);
      const told = isCaptureCommandReply(reply, START_OUTCOMES);
      settle(told);
      error = told ? null : captureStartFailureMessage(undefined);
    } catch (e) {
      const snapshot = errorSnapshot(e);
      if (snapshot !== null) get().setPipelineStatus(snapshot);
      // A stale start was not executed and is not sent again: another
      // window took control (this realm re-attaches, so the next press
      // works), or a newer command of this window already ran.
      const stale = staleCommandReason(e);
      settle(stale !== null || isStartFailure(e));
      if (stale === "stale_attachment") void reattach(id.epoch);
      error =
        stale === null
          ? captureStartErrorMessage(e, sourceAt)
          : stale === "stale_attachment"
            ? i18n.t("errors.captureControl.takenOver")
            : null;
    } finally {
      void get().reconcileCapture();
    }
    // A later Start owns the error line: this one's outcome is not shown
    // over the newer Start's.
    if (press === startPresses) set({ error });
    return id;
  },
  // ONE START (SHELL-R3, plan §R3, ADR-0046): the NOW STRIP's Start button
  // composes today's two separately-gated actions behind one control —
  // `startCapture`, then `startTranscribe` ONLY where the SAME ADR-0033
  // enablement gate the (now-demoted) standalone Transcribe control has
  // always rendered its `aria-disabled` from already permits it
  // (`deferredProviderForDurableStart`, mirrored from `ControlBar`'s old
  // `canTranscribe`/`transcribeDisabled`: settings hydrated, no deferred
  // provider, actually capturing, not already transcribing).
  //
  // CRITICAL (verified before this landed, not after): in CI no durable
  // route is configured — the real Rust default `AsrProvider` is
  // `local_whisper` (`src-tauri/src/settings/mod.rs`), whose registry
  // descriptor is `ui_selectable: false` — so `deferredProviderForDurableStart`
  // returns that descriptor and the transcribe leg below never fires. The
  // mocked E2E flow (`e2e/specs/shell.e2e.ts`) therefore issues EXACTLY
  // `start_capture`; `start_transcribe` is never invoked, so it can never
  // fall through to the real (unmocked) Rust command and emit the
  // ERROR-level line that would break that suite's zero-frontend-errors
  // gate. `store/index.test.ts`'s "merged Start" describe block is the
  // jsdom proof of this gating (asserts `startTranscribe`'s underlying
  // `start_transcribe` invoke is NOT called when the predicate is true).
  //
  // NO ATOMICITY CLAIM: this is a frontend composition of two existing,
  // independently-fallible actions — not a new backend contract. The
  // continuation is addressed: it acts only on the capture this start
  // produced, and is skipped (with no error) unless that capture is the one
  // running when the reply arrives; a transcribe leg that itself fails sets
  // `error` via `startTranscribe`'s own catch. ADR-0028's coordinated start
  // (seed audio-graph-10ff) replaces this composition behind the same button
  // when it lands.
  startCaptureAndTranscribe: async () => {
    const id = await get().startCapture();
    if (id === null) return;
    // Addressed: only the capture this start produced, while it runs and is
    // not transcribed yet.
    const { pipelineStatus, settings } = get();
    if (
      !showsCaptureRunning(pipelineStatus, id) ||
      pipelineStatus.transcription !== null
    ) {
      return;
    }
    if (!settings) return;
    if (deferredProviderForDurableStart(settings)) return;
    await get().startTranscribe(id);
  },
  // SHELL-R2 (plan §R2, ADR-0046): "stop lands you on your own session". The
  // landing (Sessions, the ended session's notes, an optimistic
  // "Finalizing…" row) happens when the applied snapshot shows a committed
  // capture ended, so a tray Stop or a lost device lands the window the same
  // way. Nothing is read before the Stop is sent: a Stop waits for no other
  // command, except the one attach it needs when this realm has no
  // attachment (or, refused because another window attached since, the
  // re-attachment its one retry needs).
  stopCapture: async () => {
    // Stop is offered while the backend holds, or may hold, a capture.
    if (!captureToggle(get()).offersStop) return;
    stopPresses += 1;
    const press = stopPresses;
    set((current) => ({
      stopsPending: [...current.stopsPending, { press, command: null }],
    }));
    let sent: CommandId | null = null;
    try {
      // Each press takes the next command id. However late it is delivered,
      // it ends every capture this window started before it and every
      // capture of an earlier attachment; one started after it has a bigger
      // id and never ends by it. Once numbered, a snapshot can settle it; a
      // retry after a re-attachment is the press's new command, unsettled
      // again even if a snapshot settled the one it replaces.
      const outcome = await orderedCommand(
        "stop_capture",
        (command) => {
          sent = command;
          set((current) => ({
            stopsPending: [
              ...current.stopsPending.filter((stop) => stop.press !== press),
              { press, command },
            ],
          }));
          return { command };
        },
        () => {
          // Unnumbered again until the re-attachment numbers its retry: no
          // snapshot settles it meanwhile, and Stop stays offered.
          set((current) => ({
            stopsPending: current.stopsPending.map((stop) =>
              stop.press === press ? { press, command: null } : stop,
            ),
          }));
          return true;
        },
      );
      if (outcome.kind === "unsent") return;
      // Only a reply in the closed set, a refusal the contract names, or a
      // stale one tells what became of this Stop; anything else leaves the
      // state unknown until a status read, whatever snapshot it carries.
      const told =
        outcome.kind === "replied"
          ? isCaptureCommandReply(outcome.reply, STOP_OUTCOMES)
          : outcome.kind === "stale" || isStopFailure(outcome.error);
      // Told and run (not stale): it settles every earlier command's lost
      // outcome too, since a late delivery of one ends only what this one
      // already ended; never a later one's.
      const executed =
        outcome.kind === "replied"
          ? told
          : outcome.kind === "refused" && isStopFailure(outcome.error);
      const message = shownError(outcome);
      set((current) => {
        // Numbered by `orderedCommand` before any outcome but `unsent`.
        const command = sent;
        // A later command of this window owns the error line: this Stop's
        // reply only adds its own failure to it.
        const overtaken =
          command !== null &&
          (current.captureEpoch !== command.epoch ||
            current.commandSeq > command.seq);
        const unknownStops =
          command === null || (told && !executed)
            ? current.unknownStops
            : executed
              ? current.unknownStops.filter(
                  (untold) => compareCaptureIds(untold, command) > 0,
                )
              : [...current.unknownStops, command];
        return {
          unknownStops,
          captureUnknown: captureUnknownOf({ ...current, unknownStops }),
          ...(message !== null || !overtaken ? { error: message } : {}),
        };
      });
    } finally {
      // The spinner stays while any Stop of this window is unsettled: by its
      // own outcome here, or earlier by a snapshot (`setPipelineStatus`).
      set((current) => ({
        stopsPending: current.stopsPending.filter(
          (stop) => stop.press !== press,
        ),
      }));
      void get().reconcileCapture();
    }
  },

  // ── Transcribe state ────────────────────────────────────────────────────────
  isTranscribing: false,
  startTranscribe: async (captureId) => {
    const { pipelineStatus, settings } = get();
    if (!settings) {
      set({ error: i18n.t("errors.providerSettingsLoading") });
      return;
    }
    const deferredProvider = deferredProviderForDurableStart(settings);
    if (deferredProvider) {
      set({ error: providerDeferredMessage(deferredProvider) });
      return;
    }
    // Addressed: only for the capture shown running, and silently skipped
    // once another one has replaced it.
    if (!showsCaptureRunning(pipelineStatus, captureId)) return;
    const outcome = await orderedCommand(
      "start_transcribe",
      // The backend refuses it too unless that capture is the live one; a
      // repeated or late delivery of this command starts nothing.
      (command) => ({ captureId, command }),
      neverRetry,
    );
    if (outcome.kind === "unsent") return;
    // An outcome about a capture another one has replaced is not shown,
    // except that another window took control.
    if (
      (outcome.kind === "stale" && outcome.takenOver) ||
      compareCaptureIds(get().pipelineStatus.capture_state.id, captureId) === 0
    ) {
      set({ error: shownError(outcome) });
    }
    void get().reconcileCapture();
  },
  stopTranscribe: async () => {
    // Addressed: the transcription shown, by its capture and generation, so
    // a late delivery never stops a later one.
    const { transcription } = get().pipelineStatus;
    if (transcription === null) return;
    const outcome = await orderedCommand(
      "stop_transcribe",
      (command) => ({
        captureId: transcription.capture,
        generation: transcription.generation,
        command,
      }),
      alwaysRetry,
    );
    if (outcome.kind !== "unsent") set({ error: shownError(outcome) });
    void get().reconcileCapture();
  },
  newSession: async () => {
    // The backend finalizes the current session on disk and seeds a fresh
    // one. The session view resets when a snapshot shows the rotation (read
    // right after), not on this reply; a refusal leaves everything bound to
    // the current session. It is not sent while live capture holds, or may
    // hold, the store, as the panel's button is locked then, judged when it
    // is numbered: the backend refuses a rotation then, and one numbered
    // after a start whose outcome is unknown would leave that start refused
    // as out of order, with no snapshot ever retiring it.
    const outcome = await orderedCommand(
      "new_session_cmd",
      (command) => ({ command }),
      neverRetry,
      () => {
        if (liveCaptureHoldsStore(get())) return false;
        // Counted as it is sent: results still in flight for the session it
        // leaves are dropped whenever they arrive (#550).
        get().issueNewSession();
        return true;
      },
    );
    if (outcome.kind === "unsent") return;
    const error = shownError(outcome);
    if (error !== null) set({ error });
    await get().reconcileCapture();
  },

  // ── Gemini Live dual pipeline ─────────────────────────────────────────
  isGeminiActive: false,
  geminiTranscripts: [],
  activeGeminiCommand: null,
  addGeminiTranscript: (entry: GeminiTranscriptEntry) =>
    set((state) => ({
      geminiTranscripts: [...state.geminiTranscripts.slice(-499), entry],
    })),
  clearGeminiTranscripts: () => set({ geminiTranscripts: [] }),
  startGemini: async () => {
    const {
      isCapturing,
      conversationMode,
      converseEngine,
      converseRealtimeAgentProvider,
    } = get();
    if (!isCapturing) {
      set({ error: "Cannot start Gemini: capture is not running" });
      return;
    }
    // Route to the native speech-to-speech runtime when the user is in
    // Converse mode with the native engine; otherwise stay on the TEXT/notes
    // Gemini Live pipeline. Within native S2S the user picks the realtime-agent
    // provider (Gemini Live vs. the OpenAI Realtime voice agent).
    const nativeConverse =
      conversationMode === "converse" && converseEngine === "native";
    let startCommand:
      | "start_gemini"
      | "start_converse"
      | "start_openai_realtime";
    if (!nativeConverse) {
      startCommand = "start_gemini";
    } else if (converseRealtimeAgentProvider === "openai") {
      startCommand = "start_openai_realtime";
    } else {
      startCommand = "start_converse";
    }
    const providerId = realtimeProviderIdForStartCommand(startCommand);
    const provider = PROVIDER_DESCRIPTOR_BY_ID.get(providerId);
    // `ui_selectable` is the universal MVP action boundary, not merely picker
    // decoration. This also protects against persisted legacy UI state or a
    // direct store call bypassing disabled controls. stopGemini remains
    // intentionally ungated so an already-running legacy session can exit.
    if (provider?.ui_selectable !== true) {
      set({
        error: provider
          ? providerDeferredMessage(provider)
          : `Cannot start unknown realtime provider: ${providerId}`,
      });
      return;
    }
    set((state) => exitSamplePreviewState(state.samplePreviewActive));
    // The realtime mode shows once the backend's snapshot says it runs.
    const outcome = await orderedCommand(
      startCommand,
      (command) => ({ command }),
      neverRetry,
    );
    if (outcome.kind !== "unsent") set({ error: shownError(outcome) });
    void get().reconcileCapture();
  },
  stopGemini: async () => {
    // Stop the mode the snapshot shows running. When none or several show —
    // e.g. state seeded directly in tests, or a converse session the
    // snapshot has not caught up with — defaulting to stop_gemini would hit
    // the wrong backend and leave the converse session running (FINDING #57
    // P3). Every stop command is idempotent (stopping an inactive session is
    // a no-op), so fire them all defensively to guarantee teardown. Each
    // stops its mode only if the start that turned it on came before it.
    const active = get().activeGeminiCommand;
    const stops =
      active === "start_converse"
        ? ["stop_converse"]
        : active === "start_openai_realtime"
          ? ["stop_openai_realtime"]
          : active === "start_gemini"
            ? ["stop_gemini"]
            : ["stop_converse", "stop_openai_realtime", "stop_gemini"];
    // One rejecting (e.g. "not running") does not abort the others; the
    // first error is shown.
    const outcomes = await Promise.all(
      stops.map((cmd) =>
        orderedCommand(cmd, (command) => ({ command }), alwaysRetry),
      ),
    );
    const shown = outcomes.flatMap((outcome) =>
      outcome.kind === "unsent" ? [] : [shownError(outcome)],
    );
    if (shown.length > 0) {
      set({ error: shown.find((error) => error !== null) ?? null });
    }
    void get().reconcileCapture();
  },

  // ── Error state ──────────────────────────────────────────────────────
  error: null,
  setError: (error) => set({ error }),
  clearError: () => set({ error: null }),

  // ── Notifications (ADR-0011) ─────────────────────────────────────────
  // Unified transient feedback queue. Replaces the single-slot module
  // Toast: callers `notify(...)`, the <Notifications> host renders the
  // stack (newest last) above modals with severity-mapped aria-live.
  notifications: [],
  notify: ({ severity = "info", message, sticky, action, id }) => {
    const nid =
      id ?? `ntf-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    set((state) => ({
      notifications: [
        ...state.notifications,
        {
          id: nid,
          severity,
          message,
          sticky,
          action,
          createdAt: Date.now(),
        },
      ],
    }));
    return nid;
  },
  dismissNotification: (id) =>
    set((state) => ({
      notifications: state.notifications.filter((n) => n.id !== id),
    })),
  clearNotifications: () => set({ notifications: [] }),

  // ── Chat ─────────────────────────────────────────────────────────────
  chatMessages: [],
  isChatLoading: false,
  streamingChatRequestId: null,
  chatReplyTurnId: null,
  rightPanelTab: "transcript",
  setRightPanelTab: (tab) => set({ rightPanelTab: tab }),
  agentOverlayOpen: false,
  setAgentOverlayOpen: (open: boolean) => set({ agentOverlayOpen: open }),
  toggleAgentOverlay: () =>
    set((state) => ({ agentOverlayOpen: !state.agentOverlayOpen })),
  tokenOverlayOpen: false,
  setTokenOverlayOpen: (open: boolean) => set({ tokenOverlayOpen: open }),
  toggleTokenOverlay: () =>
    set((state) => ({ tokenOverlayOpen: !state.tokenOverlayOpen })),
  // System drawer (SHELL-R3, ADR-0046): opened from NowStrip's composite
  // health chip. Replaces the two retired PopoverOverlay consumers' toggle
  // shape above for the surface that actually moved here (token usage).
  systemDrawerOpen: false,
  setSystemDrawerOpen: (open: boolean) => set({ systemDrawerOpen: open }),
  toggleSystemDrawer: () =>
    set((state) => ({ systemDrawerOpen: !state.systemDrawerOpen })),
  // Non-secret credential-presence snapshot (SHELL-R3) — see the field's
  // doc comment in types/index.ts. Written by App.tsx's startup probe.
  credentialPresence: [],
  // Conversation mode: when false (default) the app uses the cascading
  // STT -> LLM -> TTS pipeline; when true the native speech-to-speech path
  // (Gemini Live / OpenAI realtime) is enabled and its top-bar control shows.
  nativeS2sEnabled: (() => {
    try {
      return localStorage.getItem("ag.nativeS2sEnabled") === "true";
    } catch {
      return false;
    }
  })(),
  setNativeS2sEnabled: (enabled: boolean) => {
    try {
      localStorage.setItem("ag.nativeS2sEnabled", String(enabled));
    } catch {
      /* ignore */
    }
    set({ nativeS2sEnabled: enabled });
  },

  // ── Theme (ADR-0009, Wave 4) ─────────────────────────────────────────
  // Persisted UI preference: "system" defers to prefers-color-scheme, while
  // "light"/"dark" pin the palette. The initial value is read from the same
  // localStorage key that main.tsx applied before first paint, so the store
  // and the DOM start in agreement. setTheme persists + reflects the choice
  // onto document.documentElement (see src/theme.ts).
  theme: readStoredTheme(),
  setTheme: (theme) => {
    persistTheme(theme);
    set({ theme });
  },

  // ── Conversation mode (ADR-0013) ─────────────────────────────────────
  // `notes`   → transcribe to build the knowledgebase (graph + notes).
  // `converse`→ talk *to* the knowledgebase. Engine: `pipelined`
  //   (STT → graph-grounded LLM → TTS, reuses the working chat + speak-aloud
  //   path) or `native` (Gemini Live; OpenAI Realtime later). Persisted and
  //   migrated from the legacy `nativeS2sEnabled` flag.
  conversationMode: (() => {
    try {
      const stored = localStorage.getItem("ag.conversationMode");
      if (stored === "notes" || stored === "converse") return stored;
      // Migrate: native-S2S users start in converse mode.
      return localStorage.getItem("ag.nativeS2sEnabled") === "true"
        ? "converse"
        : "notes";
    } catch {
      return "notes";
    }
  })(),
  setConversationMode: (mode) => {
    try {
      localStorage.setItem("ag.conversationMode", mode);
    } catch {
      /* ignore */
    }
    set({ conversationMode: mode });
  },
  converseEngine: (() => {
    try {
      const stored = localStorage.getItem("ag.converseEngine");
      if (stored === "native" || stored === "pipelined") return stored;
      return localStorage.getItem("ag.nativeS2sEnabled") === "true"
        ? "native"
        : "pipelined";
    } catch {
      return "pipelined";
    }
  })(),
  setConverseEngine: (engine) => {
    try {
      localStorage.setItem("ag.converseEngine", engine);
    } catch {
      /* ignore */
    }
    // Keep the legacy native-S2S flag in sync so the existing Gemini
    // start path and Settings checkbox stay consistent.
    const nativeOn =
      engine === "native" && get().conversationMode === "converse";
    try {
      localStorage.setItem("ag.nativeS2sEnabled", String(nativeOn));
    } catch {
      /* ignore */
    }
    set({ converseEngine: engine, nativeS2sEnabled: nativeOn });
  },
  converseRealtimeAgentProvider: (() => {
    try {
      const stored = localStorage.getItem("ag.converseRealtimeAgentProvider");
      if (stored === "gemini" || stored === "openai") return stored;
      return "gemini";
    } catch {
      return "gemini";
    }
  })(),
  setConverseRealtimeAgentProvider: (provider) => {
    try {
      localStorage.setItem("ag.converseRealtimeAgentProvider", provider);
    } catch {
      /* ignore */
    }
    set({ converseRealtimeAgentProvider: provider });
  },
  sendChatMessage: async (message: string) => {
    const { settings } = get();
    if (!settings) {
      set({ error: i18n.t("errors.providerSettingsLoading") });
      return;
    }
    const deferredProvider = deferredProviderForChatStart(settings);
    if (deferredProvider) {
      set({ error: providerDeferredMessage(deferredProvider) });
      return;
    }
    // Optimistic user message + empty assistant placeholder for the
    // streaming reply to grow into. Channel `delta` frames append onto the
    // placeholder; finalizeChatStream replaces its content with the
    // authoritative full_text from the `done` frame. Every update targets the
    // placeholder by `turnId`, so a message appended meanwhile (an approved
    // proposal) is never overwritten, and a reply whose placeholder was
    // cleared is dropped.
    lastChatTurnId += 1;
    const turnId = `chat-turn-${lastChatTurnId}`;
    const clearsAtSend = chatClears;
    // Nothing that arrives after a Clear press is shown for this turn, on
    // the streaming path or the blocking one: the backend cannot recall a
    // reply already on its way when Clear lands.
    const cleared = () => chatClears !== clearsAtSend;
    const dropClearedTurn = () =>
      set((state) => ({
        chatMessages: state.chatMessages.filter((m) => m.turnId !== turnId),
        ...releaseChatTurn(state, turnId),
      }));
    const userMsg: ChatThreadMessage = { role: "user", content: message };
    const assistantPlaceholder: ChatThreadMessage = {
      role: "assistant",
      content: "",
      turnId,
    };
    set((state) => ({
      chatMessages: [...state.chatMessages, userMsg, assistantPlaceholder],
      isChatLoading: true,
      chatReplyTurnId: turnId,
    }));

    // Try streaming first (Api / OpenRouter providers). If the active
    // provider doesn't support streaming yet, fall back to the blocking
    // command — its channel-vs-promise contract is identical from the UI's
    // perspective: replace the placeholder with the final assistant message.
    //
    // audio-graph-1534: the per-token hot path is delivered over a
    // `tauri::ipc::Channel<ChatStreamEvent>` created here and passed as the
    // invoke arg, replacing the old `chat-token-delta` / `chat-token-done`
    // events. Because `onmessage` is wired BEFORE the invoke, no frame can be
    // lost between spawn and handler-registration — this removes the old
    // spawn-before-return early-delta race (and its module-scope buffer).
    //
    // `streamingChatRequestId` is only known once the invoke resolves. Frames
    // can arrive before that, so the handler coalesces deltas into a local
    // buffer and flushes them (at most once per CHAT_DELTA_THROTTLE_MS) once
    // the id is armed; a `done` frame drains synchronously before finalizing.
    let requestId: string | null = null;
    let terminal: ChatStreamEvent | null = null;
    let pendingDelta = "";
    let latestFinishReason: string | undefined;
    let flushTimer: ReturnType<typeof setTimeout> | null = null;

    const flushDeltas = () => {
      flushTimer = null;
      if (requestId === null || pendingDelta.length === 0 || cleared()) return;
      const delta = pendingDelta;
      const finishReason = latestFinishReason;
      pendingDelta = "";
      latestFinishReason = undefined;
      get().appendChatTokenDelta(
        { request_id: requestId, delta, finish_reason: finishReason },
        turnId,
      );
    };
    const scheduleFlush = () => {
      // Only start the timer once the id is armed; before that, deltas simply
      // accumulate in `pendingDelta` and are flushed by the drainNow() call
      // that runs the moment the invoke resolves and arms the id.
      if (requestId === null || flushTimer !== null) return;
      flushTimer = setTimeout(flushDeltas, CHAT_DELTA_THROTTLE_MS);
    };
    const drainNow = () => {
      if (flushTimer !== null) {
        clearTimeout(flushTimer);
        flushTimer = null;
      }
      flushDeltas();
    };
    const applyTerminal = () => {
      const current = terminal;
      if (current === null || current.event === "delta") return;
      if (cleared()) return dropClearedTurn();
      // Drain queued deltas first so the assistant message reflects everything
      // received before finalizing with the authoritative full_text.
      drainNow();
      if (current.event === "done")
        get().finalizeChatStream(current.data, turnId);
      else get().finalizeChatStreamFailure(current.data, turnId);
    };

    const channel = new Channel<ChatStreamEvent>();
    channel.onmessage = (msg) => {
      if (cleared()) {
        if (msg.event !== "delta") dropClearedTurn();
        return;
      }
      if (msg.event === "delta") {
        pendingDelta += msg.data.delta;
        if (msg.data.finish_reason) latestFinishReason = msg.data.finish_reason;
        scheduleFlush();
      } else {
        // Terminal frame. If the invoke hasn't resolved yet (id not armed),
        // hold it — applyTerminal runs the moment the id is armed below.
        terminal = msg;
        if (requestId !== null) applyTerminal();
      }
    };

    try {
      // CAPABILITY PROBE — intentionally `rawInvoke`, NOT the safeInvoke
      // chokepoint: the backend documents returning `Err` when the active
      // provider doesn't support streaming precisely so this caller falls back
      // to the blocking `send_chat_message` below (commands.rs:2292-2294,
      // start_streaming_chat doc). That rejection is expected control flow on
      // every blocking-chat session, not a failure — routing it through
      // safeInvoke would emit a `frontend.invoke.error` diagnostic per
      // non-streaming chat and pollute the analytics channel. A REAL streaming
      // failure surfaces on the fallback path: `send_chat_message` goes
      // through safeInvoke and is captured normally.
      requestId = await rawInvoke<string>("start_streaming_chat", {
        message,
        channel,
      });
      set((state) =>
        state.chatReplyTurnId === turnId
          ? { streamingChatRequestId: requestId }
          : {},
      );
      // Id armed: flush any deltas that arrived before it, then apply a
      // terminal frame if one already landed (done-before-resolve ordering).
      drainNow();
      if (terminal !== null) applyTerminal();
      // The channel handler above drives the rest of the stream, routing
      // frames into the placeholder we just inserted.
      return;
    } catch (streamErr) {
      // Streaming failed (most likely: provider doesn't support it).
      // Fall through to the legacy blocking path. Tear down the coalescer so
      // a stray frame can't touch the store after we've switched paths.
      if (flushTimer !== null) {
        clearTimeout(flushTimer);
        flushTimer = null;
      }
      channel.onmessage = () => {};
      // Never retry a send the user cleared meanwhile, or one the backend
      // refused because the chat was cleared before it was sent.
      if (cleared()) {
        dropClearedTurn();
        return;
      }
      const startDiagnostic =
        parseRuntimeDiagnosticAppError(streamErr)?.diagnostic;
      if (
        startDiagnostic?.kind === "runtime" &&
        startDiagnostic.detail.code === "cancelled"
      ) {
        set((state) => ({
          chatMessages: replaceChatTurn(state.chatMessages, turnId, {
            role: "assistant",
            content: "",
            failure: startDiagnostic,
          }),
          ...releaseChatTurn(state, turnId),
        }));
        return;
      }
      console.info(
        "Streaming chat unavailable; using blocking path:",
        streamErr,
      );
    }

    try {
      const response = await invoke<ChatResponse>("send_chat_message", {
        message,
      });
      if (cleared()) {
        dropClearedTurn();
        return;
      }
      set((state) => ({
        chatMessages: replaceChatTurn(
          state.chatMessages,
          turnId,
          response.message,
        ),
        ...releaseChatTurn(state, turnId),
      }));
    } catch (e) {
      if (cleared()) {
        dropClearedTurn();
        return;
      }
      // A failed LLM call rejects with the closed diagnostic; it renders
      // through the same failed-turn bubble as a failed stream.
      const diagnostic = parseRuntimeDiagnosticAppError(e)?.diagnostic;
      const errorMsg: ChatThreadMessage = diagnostic
        ? { role: "assistant", content: "", failure: diagnostic }
        : { role: "assistant", content: `Error: ${errorToMessage(e)}` };
      set((state) => ({
        chatMessages: replaceChatTurn(state.chatMessages, turnId, errorMsg),
        ...releaseChatTurn(state, turnId),
      }));
    }
  },
  appendChatTokenDelta: (event: ChatTokenDeltaEvent, turnId: string) => {
    // A delta grows only its own turn's bubble. One whose bubble is gone
    // (the chat was cleared) is dropped.
    set((state) => {
      const target = state.chatMessages.find((m) => m.turnId === turnId);
      if (!target) return {};
      return {
        chatMessages: replaceChatTurn(state.chatMessages, turnId, {
          ...target,
          content: target.content + event.delta,
        }),
      };
    });
  },
  finalizeChatStream: (event: ChatTokenDoneEvent, turnId: string) => {
    set((state) => {
      // Authoritative: replace whatever the deltas accumulated with
      // the final full_text. Handles two cases:
      //   1. The provider revised the reply on the terminal chunk.
      //   2. We dropped a delta event (network glitch, IPC backlog).
      // A cancelled reply is always marked, however much text it has, even
      // when a newer turn superseded it.
      const partial =
        event.full_text ||
        state.chatMessages.find((m) => m.turnId === turnId)?.content ||
        "";
      const content =
        event.finish_reason === "cancelled"
          ? `${partial} [cancelled]`.trimStart()
          : event.full_text;
      return {
        chatMessages: replaceChatTurn(state.chatMessages, turnId, {
          role: "assistant",
          content,
        }),
        ...releaseChatTurn(state, turnId),
      };
    });
  },
  finalizeChatStreamFailure: (event: ChatStreamFailedEvent, turnId: string) => {
    // A failed turn shows its partial text (if any) and the closed
    // diagnostic. A malformed diagnostic normalizes to the fixed internal
    // tuple, so no raw wire value ever reaches the bubble.
    set((state) => ({
      chatMessages: replaceChatTurn(state.chatMessages, turnId, {
        role: "assistant",
        content: event.full_text,
        failure: normalizeRuntimeDiagnostic(event.diagnostic),
      }),
      ...releaseChatTurn(state, turnId),
    }));
  },
  clearChatHistory: async () => {
    // Counted before the backend clears, so a send already in flight never
    // falls back to the blocking command after the user asked to clear.
    chatClears += 1;
    try {
      await invoke("clear_chat_history");
      // The discarded turn no longer holds the chat's loading state.
      set({
        chatMessages: [],
        isChatLoading: false,
        streamingChatRequestId: null,
        chatReplyTurnId: null,
      });
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },

  // ── Models ────────────────────────────────────────────────────────────
  models: [],
  isDownloading: false,
  downloadProgress: null,
  fetchModels: async () => {
    try {
      const models = await invoke<ModelInfo[]>("list_available_models");
      set({ models, error: null });
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  downloadModel: async (filename: string) => {
    set({ isDownloading: true, downloadProgress: null });
    try {
      await invoke("download_model_cmd", { modelFilename: filename });
      // Refresh model list after download
      const models = await invoke<ModelInfo[]>("list_available_models");
      set({ models, isDownloading: false, error: null });
    } catch (e) {
      // A failed transfer may have saved a resumable prefix. Refresh the row
      // while preserving the download error for the notification.
      await get().fetchModels();
      set({ isDownloading: false, error: errorToMessage(e) });
    }
  },

  // ── API endpoint ──────────────────────────────────────────────────────
  apiConfig: null,
  configureApiEndpoint: async (config: ApiEndpointConfig) => {
    try {
      await invoke("configure_api_endpoint", {
        endpoint: config.endpoint,
        apiKey: config.apiKey ?? null,
        model: config.model,
      });
      set({ apiConfig: config, error: null });
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  clearApiEndpoint: () => set({ apiConfig: null }),

  // ── Settings ──────────────────────────────────────────────────────────
  settings: null,
  // `undefined` = not toggled this session; footer Save defers to the loaded
  // `settings.analytics_enabled`. The Logging panel toggle sets an explicit
  // boolean here (without touching `settings` identity) once used.
  analyticsEnabled: undefined,
  modelStatus: null,
  settingsOpen: false,
  settingsLoading: false,
  isDeletingModel: null,
  pendingSettingsRoute: null,

  // `route` is settings T1's addressing scheme (seed audio-graph-2b9a):
  // parked as `pendingSettingsRoute` for `useSettingsController` to read as
  // `activeTab`'s initial state and consume (via `consumePendingSettingsRoute`
  // below) once the modal has hydrated. Deliberately no `apply` — see the
  // `openSettings` doc comment on `AudioGraphStore` (types/index.ts).
  //
  // T4b review fix (audio-graph-4850): the refetch below is skipped when
  // Settings is ALREADY open. `fetchSettings()`'s freshly-loaded `settings`
  // object gets a new identity every call, and `useSettingsController`'s
  // hydration effect re-runs on every `settings` identity change,
  // dispatching `HYDRATE_FROM_SETTINGS` (`{...state, ...patch}`) and bumping
  // the dirty-tracking `baselineEpoch` — silently overwriting any in-progress
  // unsaved edit with NO confirm prompt, because the fresh baseline makes the
  // form look clean again. That refetch was only ever needed to prime the
  // FIRST load; a second `openSettings(route)` call while the modal is
  // already mounted and hydrated (e.g. the T4b find palette jumping to a new
  // field without closing Settings first) must only update the navigation
  // target, never re-hydrate.
  openSettings: (route) => {
    const alreadyOpen = get().settingsOpen;
    set({ settingsOpen: true, pendingSettingsRoute: route ?? null });
    if (alreadyOpen) return;
    const { fetchSettings, fetchModels, fetchModelStatus } = get();
    fetchSettings();
    fetchModels();
    fetchModelStatus();
  },
  closeSettings: () => set({ settingsOpen: false }),
  consumePendingSettingsRoute: () => {
    const route = get().pendingSettingsRoute;
    set({ pendingSettingsRoute: null });
    return route;
  },

  fetchSettings: async () => {
    set({ settingsLoading: true });
    try {
      const settings = await invoke<AppSettings>("load_settings_cmd");
      set({ settings, settingsLoading: false, error: null });
    } catch (e) {
      set({
        settingsLoading: false,
        error: errorToMessage(e),
      });
    }
  },
  saveSettings: async (settings: AppSettings) => {
    try {
      const warning = await invoke("save_settings_cmd", { settings });
      notifyCredentialWarning(warning, get().notify);
      const redactedSettings = await invoke<AppSettings>("load_settings_cmd");
      set({ settings: redactedSettings, error: null });
    } catch (e) {
      set({ error: errorToMessage(e) });
      // Rethrow so callers can observe the failure (seed audio-graph-9289).
      // Swallowing here made the Settings controller's save flow report
      // success on a failed persist: it cleared its inline error, reset the
      // dirty baseline, and toasted "Settings saved". The global `error`
      // surface above is kept for the ADR-0011 notification bridge; the sole
      // production caller (useSettingsController.handleSave) catches this.
      throw e;
    }
  },
  fetchModelStatus: async () => {
    try {
      const modelStatus = await invoke<ModelStatus>("get_model_status");
      set({ modelStatus, error: null });
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  deleteModel: async (filename: string) => {
    set({ isDeletingModel: filename });
    try {
      await invoke("delete_model_cmd", { modelFilename: filename });
      // Refresh models and model status after deletion
      const models = await invoke<ModelInfo[]>("list_available_models");
      const modelStatus = await invoke<ModelStatus>("get_model_status");
      set({ models, modelStatus, isDeletingModel: null, error: null });
    } catch (e) {
      set({
        isDeletingModel: null,
        error: errorToMessage(e),
      });
    }
  },

  // ── Credentials ───────────────────────────────────────────────────────
  saveCredential: async (key: string, value: string) => {
    const outcome = await invoke<SaveCredentialOutcome>("save_credential_cmd", {
      key,
      value,
    });
    if (outcome && typeof outcome === "object") {
      const warning = outcome.saved_with_warning;
      if (
        warning?.kind === "credential" &&
        warning.detail.code === "legacy_cleanup_required"
      ) {
        get().notify({
          severity: "warning",
          message: i18n.t("onboarding.credentialSavedCleanupWarning"),
        });
      } else {
        notifyCredentialWarning(warning, get().notify);
      }
    }
  },
  deleteCredential: async (key: string) => {
    const warning = await invoke("delete_credential_cmd", { key });
    notifyCredentialWarning(warning, get().notify);
  },

  // ── AWS profile discovery ─────────────────────────────────────────────
  listAwsProfiles: async () => {
    try {
      return await invoke<string[]>("list_aws_profiles");
    } catch (e) {
      console.error("Failed to list AWS profiles:", e);
      return [];
    }
  },

  // ── Sessions (v2) ─────────────────────────────────────────────────────
  sessionsBrowserOpen: false,
  sessions: [],
  sessionsLoading: false,
  loadedSessionId: null,
  liveSessionId: null,
  sessionRotationsIssued: 0,
  issueNewSession: () =>
    set((state) => ({
      sessionRotationsIssued: state.sessionRotationsIssued + 1,
    })),
  // Invariant: `pendingFinalizingSession` names the session whose data is
  // resident in the global store after Stop; any action that replaces or
  // clears that data must clear it.
  pendingFinalizingSession: null,
  // SHELL-R2 (plan §R2, ADR-0046): the Sessions browser stopped being a modal —
  // it is the "sessions" destination, always rendered inside
  // `#workspace-panel-sessions` (renamed from `#workspace-panel-after` by
  // SHELL-R4). `sessionsBrowserOpen` itself is left wired
  // (per SHELL-R1: state/actions untouched, only the call sites' *effect*
  // changes) so every existing caller (the ControlBar icon, the
  // Cmd/Ctrl+Shift+S shortcut) keeps working — this action now ALSO
  // navigates there instead of toggling a modal flag nothing renders on
  // anymore. The flag now genuinely has zero readers anywhere in the app
  // (useKeyboardShortcuts.ts's Escape branch — its last one — was retired
  // in this same unit, since it was silently swallowing Escape once this
  // flag latched true; see shellNav.ts's "R2 UPDATE" note for why the flag
  // itself stays rather than being deleted outright here).
  openSessionsBrowser: () => {
    set({ sessionsBrowserOpen: true });
    const { listSessions, purgeExpiredSessions, setWorkspaceView } = get();
    setWorkspaceView("sessions");
    // Lazy cleanup of expired trash on every open. Fire-and-forget —
    // purge failures must not block the browser from rendering.
    void purgeExpiredSessions().catch(() => {});
    // Fetch the full index for the browser's search and sort controls.
    void listSessions().catch(() => {});
  },
  closeSessionsBrowser: () => set({ sessionsBrowserOpen: false }),
  listSessions: async (limit?: number) => {
    set({ sessionsLoading: true });
    try {
      const sessions = await invoke<SessionMetadata[]>("list_sessions", {
        limit: limit ?? null,
      });
      // A refreshed list clears no error: the refresh a capture's end runs
      // would otherwise erase what that capture's Stop or refusal showed.
      set({ sessions, sessionsLoading: false });
      return sessions;
    } catch (e) {
      set({
        sessionsLoading: false,
        error: errorToMessage(e),
      });
      return [];
    }
  },
  loadSessionTranscript: async (sessionId: string) => {
    if (liveCaptureHoldsStore(get())) {
      set({ error: i18n.t("sessions.reviewLockedWhileLive") });
      return [];
    }
    const requestGeneration = ++historicalLoadGeneration;
    const isStale = () =>
      requestGeneration !== historicalLoadGeneration ||
      liveCaptureHoldsStore(get());
    try {
      const segments = await invoke<TranscriptSegment[]>(
        "load_session_transcript",
        { sessionId },
      );
      if (isStale()) return [];
      // Replace current transcript view with the loaded session's segments.
      set((state) => ({
        ...exitSamplePreviewState(state.samplePreviewActive),
        pendingFinalizingSession: null,
        transcriptSegments: segments,
        diarizationSpanRevisions: limitLiveSpeakerWindow(
          state.samplePreviewActive ? [] : state.diarizationSpanRevisions,
          segments,
        ),
        asrPartial: null,
        asrSpanRevisions: [],
        sessionTimeline: null,
        sessionTimelineTotalCount: null,
        sessionTimelineLoading: false,
        transcriptSeekTarget: null,
        graphEdgeFocus: null,
        sessionTranscriptEvents: [],
        sessionProjectionEvents: [],
        noteSpeakerLabels: null,
        materializedNotes: null,
        materializedProjectionGraph: null,
        notesLensStatus: { type: "idle" as const },
        graphLensStatus: { type: "idle" as const },
        agentProposals: [],
        liveAssistCards: [],
        approvingAgentProposalIds: [],
        error: null,
      }));
      return segments;
    } catch (e) {
      if (isStale()) return [];
      set({ error: errorToMessage(e) });
      return [];
    }
  },
  loadSession: async (sessionId: string) => {
    if (liveCaptureHoldsStore(get())) {
      set({ error: i18n.t("sessions.reviewLockedWhileLive") });
      return null;
    }
    const requestGeneration = ++historicalLoadGeneration;
    const isStale = () =>
      requestGeneration !== historicalLoadGeneration ||
      liveCaptureHoldsStore(get());
    try {
      const loaded = await invoke<LoadedSession>("load_session", { sessionId });
      if (isStale()) return null;
      set((state) => ({
        ...exitSamplePreviewState(state.samplePreviewActive),
        observedSpeakerRestarts: null,
        transcriptSegments: loaded.transcript,
        // The live graph snapshot only — the richer materialized graph is a
        // separate Graph-lens fetch (seed audio-graph-4fa5 deliverable a).
        // `useActiveGraphSnapshot`'s `materializedGraphToSnapshot(materialized)
        // ?? graphSnapshot` fallback picks this up automatically once
        // `loadSessionGraphArtifact` populates `materializedProjectionGraph`.
        graphSnapshot: loaded.graph,
        asrPartial: null,
        asrSpanRevisions: [],
        // The backend fold below repopulates the seek timeline for this session.
        sessionTimeline: null,
        sessionTimelineTotalCount: null,
        sessionTimelineLoading: false,
        transcriptSeekTarget: null,
        graphEdgeFocus: null,
        sessionTranscriptEvents: loaded.transcript_events ?? [],
        // Hydrate the persisted speaker log so joinSpeakerTimelineToTranscript /
        // speakerAttributionIndex resolve trusted latest-wins attribution on a
        // loaded session instead of trusting inline ASR labels (audio-graph-0b33).
        diarizationSpanRevisions: limitLiveSpeakerWindow(
          compactSpeakerRevisions(loaded.diarization_events ?? []),
          loaded.transcript,
        ),
        // Notes / materialized graph / raw projection events are no longer
        // part of `load_session`'s response (seed audio-graph-4fa5
        // deliverable a) — idle until the Notes/Graph lens activates and
        // calls `loadSessionNotesArtifacts` / `loadSessionGraphArtifact`.
        sessionProjectionEvents: [],
        noteSpeakerLabels: null,
        materializedNotes: null,
        materializedProjectionGraph: null,
        notesLensStatus: { type: "idle" },
        graphLensStatus: { type: "idle" },
        liveAssistCards: loaded.live_assist_cards ?? [],
        agentProposals: [],
        approvingAgentProposalIds: [],
        loadedSessionId: sessionId,
        error: null,
        // Loading a session OTHER than the pending row's own id just
        // overwrote the in-memory data that row's "skip loadSession, the
        // store still holds it resident" premise depends on — clear it so
        // a later re-select of that id goes through `loadSession` instead
        // of trusting now-stale resident data. (SessionsBrowser's
        // `handleSelect` never reaches this call for the pending row's OWN
        // id while the slot names it, so the branch below is effectively
        // "always clear" in production; it stays conditional as a no-op-safe
        // guard rather than an unconditional `null`.)
        pendingFinalizingSession:
          state.pendingFinalizingSession?.id === sessionId
            ? state.pendingFinalizingSession
            : null,
      }));
      // Fire-and-forget the timeline fold: a failure sets an empty timeline +
      // error inside loadSessionTimeline, never rejects, so it can't blank the
      // just-loaded transcript view.
      void get().loadSessionTimeline(sessionId);
      return loaded;
    } catch (e) {
      if (isStale()) return null;
      set({ error: errorToMessage(e) });
      return null;
    }
  },
  cancelPendingSessionLoad: () => {
    historicalLoadGeneration += 1;
  },
  // Soft-delete: flips `deleted = true` in the index; files stay on disk.
  deleteSession: async (sessionId: string) => {
    try {
      await invoke("delete_session", { sessionId });
      set((state) => ({
        sessions: state.sessions.map((s) =>
          s.id === sessionId
            ? { ...s, deleted: true, deleted_at: Date.now() }
            : s,
        ),
        error: null,
      }));
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  restoreSession: async (sessionId: string) => {
    try {
      await invoke("restore_session", { sessionId });
      set((state) => ({
        sessions: state.sessions.map((s) =>
          s.id === sessionId ? { ...s, deleted: false, deleted_at: null } : s,
        ),
        error: null,
      }));
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  deleteSessionPermanently: async (sessionId: string) => {
    try {
      await invoke("delete_session_permanently", { sessionId });
      set((state) => ({
        sessions: state.sessions.filter((s) => s.id !== sessionId),
        error: null,
      }));
    } catch (e) {
      set({ error: errorToMessage(e) });
    }
  },
  purgeExpiredSessions: async () => {
    try {
      const purged = await invoke<string[]>("purge_expired_sessions");
      if (purged.length > 0) {
        set((state) => ({
          sessions: state.sessions.filter((s) => !purged.includes(s.id)),
        }));
      }
      return purged;
    } catch (e) {
      // Purge is best-effort housekeeping; don't stomp error state
      // because the user didn't initiate it explicitly.
      console.warn("purge_expired_sessions failed:", e);
      return [];
    }
  },
  recoverOrphanedSessions: async () => {
    try {
      const report = await invoke<SessionRecoveryReport>(
        "recover_orphaned_sessions",
      );
      const sessions = await get().listSessions();
      set({
        sessions,
        error:
          report.errors.length > 0
            ? `Recovered ${report.recovered} session(s); ${report.errors.length} file(s) had recoverable errors.`
            : null,
      });
      return report;
    } catch (e) {
      set({ error: errorToMessage(e) });
      return null;
    }
  },
  exportSessionBundle: async (sessionId: string) => {
    try {
      const bundle = await invoke<SessionExportBundle>(
        "export_session_bundle",
        {
          sessionId,
        },
      );
      set({ error: null });
      return bundle;
    } catch (e) {
      set({ error: errorToMessage(e) });
      return null;
    }
  },
}));
