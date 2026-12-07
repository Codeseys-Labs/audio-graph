/**
 * IPC contract between the React frontend and the Rust backend.
 *
 * Every type in this file mirrors a serde-serialized struct or enum on
 * the Rust side (look for matching `Serialize`/`Deserialize` derives
 * under `src-tauri/src/`). Changes here require a matching change in
 * Rust — and vice versa.
 *
 * Roughly grouped into:
 *   - Audio capture (`AudioSourceInfo`, `ProcessInfo`, `AudioChunk`).
 *   - Transcript + speaker (`TranscriptSegment`, `SpeakerInfo`).
 *   - Knowledge graph (`GraphSnapshot`, `GraphNode`, `GraphLink`,
 *     `GraphDelta`, `GraphStats`).
 *   - Pipeline status + events (`PipelineStatus`, `StageStatus`,
 *     `CaptureErrorPayload`, `CaptureStorageFullPayload`,
 *     `AwsErrorPayload`).
 *   - Settings (`AppSettings` and the provider sub-types).
 *   - Gemini Live events (`GeminiTranscriptionEvent`,
 *     `GeminiResponseEvent`, `GeminiStatusEvent`,
 *     `GeminiErrorCategory`, `UsageMetadata`).
 *   - Error envelope (`AppErrorPayload`) — the structured shape Rust
 *     emits when a command returns `Result<_, AppError>`. See
 *     `src-tauri/src/error.rs`.
 *   - Store type (`AudioGraphStore`) — the Zustand slice that reuses
 *     most of the IPC types above.
 *
 * `ALLOWED_CREDENTIAL_KEYS` must stay in lockstep with
 * `src-tauri/src/credentials/mod.rs::ALLOWED_CREDENTIAL_KEYS`.
 */

// SettingsTab (settings T1, seed audio-graph-2b9a): the Settings rail's tab
// union. Defined in `components/settings/settingsRailConfig.ts` (not here)
// because that file is the single source of truth the rail component and the
// settings controller both read from, and it has zero imports of its own —
// re-imported here (a leaf, so no cycle) so `SettingsRoute` below can widen
// `openSettings` without every external caller reaching into `components/`.
import type { SettingsTab } from "../components/settings/settingsRailConfig";
import type {
  AudioPermissionRecoveryHint,
  AudioPermissionStatus,
  AudioSourceInfo,
  SourceId,
} from "../generated/audioSource";
import type {
  RuntimeDiagnostic,
  RuntimeRetryDelayBucket,
} from "../generated/runtimeDiagnostic";
// AnswerDrafts (audio-graph-83cc T4): per-card transient answer-stream
// progress state. Defined in `store/` (not here) for the same reason
// `ShellNav` is — it ships with the slice creator `store/index.ts` spreads
// in — re-exported below so store consumers can import the type from
// `../types` like every other `AudioGraphStore` field type.
import type { AnswerDraftState } from "../store/answerDrafts";
// ShellNav (SHELL-R1, seed audio-graph-59fb, ADR-0046): the typed nav object
// that replaces App-local `workspaceView`. Defined in `store/` (not here)
// because it ships with pure derivation helpers (`deriveWorkspaceView` /
// `navForWorkspaceView`) the store's own slice creator and `App.tsx` both
// need — re-exported below so store consumers can import the type from
// `../types` like every other `AudioGraphStore` field type.
import type { SessionLens, ShellDest, ShellNav } from "../store/shellNav";

export type {
  AudioChannelProvenanceKind,
  AudioDeviceKind,
  AudioFormatInfo,
  AudioPermissionKind,
  AudioPermissionRecoveryAction,
  AudioPermissionRecoveryActionKind,
  AudioPermissionRecoveryHint,
  AudioPermissionRecoveryPlatform,
  AudioPermissionStatus,
  AudioSampleFormat,
  AudioSourceCapabilities,
  AudioSourceChannelInfo,
  AudioSourceChannelLayout,
  AudioSourceChannelProvenance,
  AudioSourceInfo,
  AudioSourceType,
  SourceId,
} from "../generated/audioSource";
// Session data-movement ledger audit schema (seed audio-graph-70a3), consumed
// by the session data-route / privacy report UI (seed audio-graph-51e0). The
// generated file is the single source of truth mirrored from the Rust
// `ipc-contract` crate; re-export it here so components import from `../types`.
export type {
  ArtifactRef,
  ArtifactStorageKind,
  DataClass,
  DataMovementActor,
  DataMovementDestination,
  DataMovementEvent,
  DataMovementEventType,
  DataMovementResult,
  DataMovementSource,
  DestinationBoundary,
  MovementBasis,
  MovementCounts,
  MovementModel,
  MovementPolicy,
  MovementStatus,
  // NOTE: the generated `PrivacyMode` (`local_only | byok_cloud |
  // cloud_disabled_readiness_only | org_sync`) intentionally differs from the
  // settings-side `PrivacyMode` already exported below (`… | org_promotion`),
  // so it is re-exported under the alias `LedgerPrivacyMode` to avoid a name
  // clash. The ledger event's `policy.privacy_mode` is typed by the generated
  // module directly, so consumers rarely need this name.
  PrivacyMode as LedgerPrivacyMode,
  RetentionClass,
} from "../generated/sessionDataMovement";
export type { AnswerDraftState, SessionLens, ShellDest, ShellNav };

export type SegmentId = string;

// Rust-owned Speech Span Revision v2 contract. The current legacy
// AsrSpanRevisionEvent below remains the display/event compatibility projection
// until audio-graph-48de activates observation admission in the adapters.
export type {
  SpeechChannelFidelity,
  SpeechConfidence,
  SpeechSpanRevision,
  SpeechSpanRevisionRef,
  SpeechSpanSourceOrder,
  SpeechSpanStability,
  SpeechSpeakerFidelity,
  SpeechSpeakerValue,
  SpeechTiming,
  SpeechTimingPrecision,
  SpeechTurnFidelity,
  SpeechTurnValue,
} from "../generated/speechSpanRevision";

export type SourceRecoveryIssueKind =
  | "unselected"
  | "unavailable"
  | "unsupported"
  | "permission"
  | "policy_conflict";

export interface SourceRecoveryIssue {
  kind: SourceRecoveryIssueKind;
  message: string;
  sourceId?: SourceId;
  sourceName?: string;
  permissionStatus?: AudioPermissionStatus;
  permissionRecovery?: AudioPermissionRecoveryHint;
}

export interface SourceRecoveryIntent {
  id: number;
  origin: "provider_setup";
  requestedAt: number;
  issues: SourceRecoveryIssue[];
}

export interface ProcessInfo {
  pid: number;
  name: string;
  exe_path: string | null;
}

// Transcript types
export interface TranscriptSegment {
  id: string; // row identity (span ID for event-derived rows)
  /** Persisted display ID when the live row uses a different span ID. */
  transcript_segment_id?: string;
  source_id: SourceId;
  speaker_id: string | null;
  speaker_label: string | null;
  text: string;
  start_time: number; // seconds since capture start
  end_time: number;
  confidence: number;
}

/** Interim streaming ASR hypothesis shown before a final transcript lands. */
export interface AsrPartialEvent {
  provider: string;
  source_id: SourceId;
  text: string;
  start_time: number;
  end_time: number;
  confidence: number;
  timestamp_ms: number;
}

export type AsrSpanStability = "partial" | "final";

/** Provider-neutral ASR span revision for event-sourced projections. */
export interface AsrSpanRevisionEvent {
  span_id: string;
  provider: string;
  source_id: SourceId;
  provider_item_id?: string | null;
  transcript_segment_id?: string | null;
  speaker_id?: string | null;
  speaker_label?: string | null;
  channel?: string | null;
  text: string;
  start_time: number;
  end_time: number;
  confidence: number;
  is_final: boolean;
  stability: AsrSpanStability;
  revision_number: number;
  supersedes?: string | null;
  turn_id?: string | null;
  end_of_turn: boolean;
  raw_event_ref?: string | null;
  capture_latency_ms?: number | null;
  asr_latency_ms?: number | null;
  received_at_ms: number;
}

export type DiarizationSpanStability = "provisional" | "stable" | "final";

export interface ClusterRef {
  provider: string;
  timeline_id: string;
  speaker_id: string;
}
export type SpeakerBindingState =
  | "anonymous"
  | "suggested"
  | "bound"
  | "user_confirmed";
export interface SpeakerIdentityStamp {
  schema_version: number;
  cluster_ref: ClusterRef;
  person_ref?: string;
  state: SpeakerBindingState;
  label_source: "diarizer" | "provider" | "identity_binding" | "user";
  binding_id: string;
  binding_revision: number;
  confidence?: number;
  evidence: {
    kind: "user_manual" | "user_self" | "mic_self" | "decision";
    weight: number;
    decision_record_id?: string;
    basis_span_ids: string[];
  }[];
  batch?: {
    batch_id: string;
    kind: "bind" | "rename" | "unbind" | "merge" | "split";
    scope: "entity" | "segments";
    index: number;
    len: number;
  };
}
export interface MergedSpeaker {
  cluster: ClusterRef;
  original_label: string;
  connection_number: number;
  span_count: number;
}

export interface SessionSpeakerCluster {
  connection_number: number;
  source_id: SourceId | null;
  merged_speakers: MergedSpeaker[];
  suggested_self: boolean;
  cluster: ClusterRef;
  label: string;
  span_count: number;
  state: SpeakerBindingState;
}

/** Tauri command arguments are camelCase; records and event payloads are snake_case. */
export interface SessionSpeakerCommandArgs {
  list_session_speaker_clusters: { sessionId: string };
  relabel_speaker_cluster: {
    sessionId: string;
    cluster: ClusterRef;
    label: string;
  };
  mark_cluster_is_self: { sessionId: string; cluster: ClusterRef };
  merge_speaker_clusters: {
    sessionId: string;
    cluster: ClusterRef;
    into: ClusterRef;
  };
  unbind_speaker_cluster: { sessionId: string; cluster: ClusterRef };
  separate_speaker_cluster: { sessionId: string; cluster: ClusterRef };
}
export type SessionSpeakerCommandResults = {
  [K in keyof SessionSpeakerCommandArgs]: K extends "list_session_speaker_clusters"
    ? SessionSpeakerCluster[]
    : number;
};
/** Provider-neutral speaker timeline span revision for diffable diarization. */
export interface DiarizationSpanRevisionEvent {
  /** Derived on IPC. Older payloads omit this field. */
  connection_number?: number;
  span_id: string;
  provider: string;
  timeline_id: string;
  source_id?: SourceId | null;
  speaker_id?: string | null;
  speaker_label?: string | null;
  identity?: SpeakerIdentityStamp;
  channel?: string | null;
  start_time: number;
  end_time: number;
  confidence?: number | null;
  is_final: boolean;
  stability: DiarizationSpanStability;
  revision_number: number;
  supersedes?: string | null;
  basis_asr_span_ids: string[];
  basis_transcript_segment_ids: string[];
  raw_event_ref?: string | null;
  capture_latency_ms?: number | null;
  asr_latency_ms?: number | null;
  received_at_ms: number;
}

/**
 * One row of the session seek-timeline, mirroring the backend
 * `crate::timeline::TimelineEntry` (ADR-0026 §4.1). Produced by the
 * `build_session_timeline_cmd` fold — an ordered, speaker-attributed,
 * provenance-linked view of a session's surviving utterances.
 *
 * `span_id` is the immutable ASR span id (the timeline's join key back to the
 * transcript ledger); `start_ms`/`end_ms` are the media-clock axis; `speaker_*`
 * is the diarization latest-wins attribution (falling back to the inline ASR
 * label); `related_edge_ids` are the live graph edges this utterance produced
 * ("in relation to what"). Times are milliseconds here (not the seconds
 * `TranscriptSegment` uses), matching the Rust `TimelineEntry`.
 */
export interface TimelineEntry {
  span_id: string;
  start_ms: number;
  end_ms: number;
  received_at_ms: number;
  turn_id?: string | null;
  speaker_id?: string | null;
  speaker_label?: string | null;
  speaker_provenance?: Pick<SpeakerIdentityStamp, "label_source" | "state"> & {
    previous_label?: string;
  };
  text: string;
  related_edge_ids: string[];
}

/**
 * `build_session_timeline_cmd`'s response shape (fix-round finding for seed
 * audio-graph-4fa5 deliverable e): `entries` is tail-capped to `limit`, but
 * `total_count` is the fold's full length BEFORE that cap, so the frontend
 * can still show "showing the last N of TOTAL utterances" even though
 * `entries.length` can never itself exceed `limit`.
 */
export interface SessionTimelineFold {
  entries: TimelineEntry[];
  total_count: number;
}

/**
 * A request to scroll the transcript to a specific rendered segment, produced
 * when a user clicks/activates a block in the After seek-timeline
 * (audio-graph-3b3f). `segmentId` is the transcript segment id the transcript
 * list renders (bridged from the timeline's `span_id`); `nonce` increments on
 * every request so re-selecting the same segment re-fires the scroll effect
 * (a plain `segmentId` would be `===` and a `useEffect` would skip it).
 */
export interface TranscriptSeekTarget {
  segmentId: string;
  nonce: number;
}

/**
 * A request to focus/highlight a set of knowledge-graph edges, produced when a
 * user activates the "→N" related-edges badge on a seek-timeline utterance
 * (audio-graph-a2a7, 0d72 follow-up). `edgeIds` are the `TimelineEntry`'s
 * `related_edge_ids` — the live graph edges that utterance produced; the
 * `KnowledgeGraphViewer` matches its rendered links by `id` against this set and
 * dims the rest. `nonce` increments on every request so re-activating the same
 * badge re-fires the bridge effect in `App.tsx` (a plain id list would be
 * structurally equal and a `useEffect` would skip it). Post SHELL-R4 that
 * effect writes `nav.lens = "graph"` rather than switching to the (now-deleted)
 * Analysis workspace — see `App.tsx`'s graph-edge-focus-bridge comment for the
 * disclosed gap (`nav.lens` currently has no reader).
 */
export interface GraphEdgeFocus {
  edgeIds: string[];
  nonce: number;
}

export type TurnEventKind =
  | "speech_started"
  | "speech_final"
  | "utterance_end"
  | "eager_end_of_turn"
  | "end_of_turn"
  | "turn_resumed"
  | "local_window";

/** Normalized speech turn lifecycle event from Deepgram/local providers. */
export interface TurnLifecycleEvent {
  provider: string;
  source_id: SourceId;
  kind: TurnEventKind;
  text?: string | null;
  start_time?: number | null;
  end_time?: number | null;
  confidence?: number | null;
  turn_index?: number | null;
  timestamp_ms: number;
}

export type AgentStatusState = "idle" | "running" | "error";

export interface AgentStatusEvent {
  state: AgentStatusState;
  source_segment_id?: string | null;
  message?: string | null;
  timestamp_ms: number;
}

export type AgentProposalKind = "note" | "question" | "graph_suggestion";

/**
 * Backend-computed quality grade for a mint-time `question` proposal
 * (audio-graph-83cc, T2; mirrors Rust `crate::events::SignalGrade`,
 * `src-tauri/src/events.rs`). `strong` is W9's `classifyQueueEntry`
 * `"actionable"` outcome; `weak`/`fragment` both correspond to W9's single
 * `"fragment_suspect"` outcome, split in Rust for observability only — see
 * `events.rs`'s `SignalGrade` doc comment for the exact equivalence this
 * mirror must preserve.
 */
export type SignalGrade = "strong" | "weak" | "fragment";

export interface AgentProposalEvent {
  id: string;
  source_segment_id: string;
  source_id: SourceId;
  speaker_label?: string | null;
  kind: AgentProposalKind;
  title: string;
  body: string;
  confidence: number;
  created_at_ms: number;
  /**
   * Backend signal grade at mint (audio-graph-83cc, T2). Absent for every
   * payload that predates this unit and for any payload that never went
   * through `run_agent_proposal_task` (mirrors Rust
   * `AgentProposalPayload.signal`, `src-tauri/src/events.rs`).
   */
  signal?: SignalGrade | null;
}

export interface AgentActionResult {
  proposal_id: string;
  action: string;
  message: string;
  graph_updated: boolean;
  timestamp_ms: number;
}

export type LiveAssistCardStatus = "pending" | "approved" | "dismissed";

/**
 * Who authored a live-assist card's underlying question (audio-graph-83cc,
 * T1; mirrors Rust `crate::events::CardOrigin`, `src-tauri/src/events.rs`).
 * `"transcript"` is a question detected from the meeting itself — the only
 * origin that has ever existed in production, and therefore the value every
 * pre-83cc record is treated as when `origin` is absent. `"user"` is a
 * free-form chatbox question the user typed.
 */
export type CardOrigin = "transcript" | "user";

/**
 * Terminal (or interrupted) state of a `CardAnswer` (audio-graph-83cc, T1;
 * mirrors Rust `crate::events::CardAnswerStatus`, `src-tauri/src/events.rs`).
 * `"interrupted"` is a user-preempted auto-answer whose partial text is still
 * recorded, not discarded.
 */
export type CardAnswerStatus = "answered" | "failed" | "interrupted";

/**
 * The threaded answer to a live-assist card's question (audio-graph-83cc,
 * T1; mirrors Rust `crate::events::CardAnswer`, `src-tauri/src/events.rs`).
 * Written ONCE, on the answer stream's terminal frame. A Grounded Inference
 * in CONTEXT.md terms: `evidence_span_ids` / `evidence_graph_ids` /
 * `notes_last_sequence` are its Inference Chain, `route_id` is the
 * trusted-code-resolved route that served it.
 */
export interface CardAnswer {
  status: CardAnswerStatus;
  /** Full answer text from the stream's terminal frame. */
  text: string;
  /** `true` when the backend truncated `text` at its length cap. */
  truncated: boolean;
  /** Transcript-window span ids that fed retrieval. */
  evidence_span_ids: string[];
  /** `build_graph_chat_context` node ids that fed retrieval. */
  evidence_graph_ids: string[];
  /** Notes basis sequence, when notes were used to answer. */
  notes_last_sequence?: number | null;
  /** ADR-0038: resolved by trusted code, never model- or config-echoed. */
  route_id: string;
  requested_by: CardOrigin;
  /** Finish reason of an answered or interrupted stream. Records written
   * before `diagnostic` existed may hold a free-form failure string here;
   * it is never rendered. */
  finish_reason?: string | null;
  /** Closed diagnostic of a `"failed"` answer. Untrusted wire data: render
   * it only through `runtimeDiagnosticPresentation`. Absent on records
   * written before it existed. */
  diagnostic?: RuntimeDiagnostic | null;
  /** `null` when the provider omitted usage — never a fabricated zero. */
  total_tokens?: number | null;
  answered_at_ms: number;
}

export interface LiveAssistCardRecord {
  session_id: string;
  proposal: AgentProposalEvent;
  status: LiveAssistCardStatus;
  source_span_ids: string[];
  graph_context_ids: string[];
  outcome?: AgentActionResult | null;
  projection_patch_sequence?: number | null;
  created_at_ms: number;
  updated_at_ms: number;
  /**
   * Who authored the underlying question. Absent ⇒ `"transcript"` (every
   * pre-83cc record) — audio-graph-83cc T1 (mirrors Rust
   * `LiveAssistCardRecord.origin`, `src-tauri/src/events.rs`).
   */
  origin?: CardOrigin | null;
  /**
   * The threaded answer, written once on terminal (T3). Absent for every
   * unanswered card and for every pre-83cc record (mirrors Rust
   * `LiveAssistCardRecord.answer`, `src-tauri/src/events.rs`).
   */
  answer?: CardAnswer | null;
  /**
   * Backend signal grade at mint (T2), mirrored from `proposal.signal`
   * (mirrors Rust `LiveAssistCardRecord.signal`, `src-tauri/src/events.rs`).
   */
  signal?: SignalGrade | null;
}

// ---------------------------------------------------------------------------
// Knowledge graph internal types
// ---------------------------------------------------------------------------

export interface GraphEntity {
  id: string;
  name: string;
  entity_type: string; // PERSON, ORG, LOCATION, EVENT, CONCEPT
  mention_count: number;
  first_seen: number;
  last_seen: number;
  aliases: string[];
  description?: string;
  speakers: string[];
}

// ---------------------------------------------------------------------------
// react-force-graph compatible types (sent from backend via events)
// ---------------------------------------------------------------------------

/** A graph node ready for react-force-graph rendering. */
export interface GraphNode {
  id: string;
  name: string;
  entity_type: string;
  /** Node size (based on mention_count). */
  val: number;
  /** Hex color by entity_type. */
  color: string;
  first_seen: number;
  last_seen: number;
  mention_count: number;
  description?: string;
}

/** A graph link ready for react-force-graph rendering. */
export interface GraphLink {
  /** Stable edge id when provided by the backend. */
  id?: string;
  /** Source node id. */
  source: string | GraphNode;
  /** Target node id. */
  target: string | GraphNode;
  relation_type: string;
  weight: number;
  color: string;
  label?: string;
  /**
   * Id of the transcript segment that sourced this relation (epic 0d72 P2), so
   * the graph view can resolve an edge back to the utterance that produced it.
   * Present on links derived from the live-graph snapshot/delta; absent on links
   * synthesized from the materialized graph, which carries only a whole-window
   * basis (never a per-utterance segment id) — hence optional.
   */
  source_segment_id?: string;
}

/** A single graph edge as carried by incremental graph deltas. */
export interface GraphDeltaEdge {
  id: string;
  source: string;
  target: string;
  relation_type: string;
  weight: number;
  color: string;
  label?: string;
  /**
   * Id of the transcript segment that sourced this relation (epic 0d72 P2).
   * Optional for backwards/test compatibility; the backend always sends it.
   */
  source_segment_id?: string;
}

/**
 * Incremental graph changes emitted by the backend on `graph-delta`.
 *
 * Contract: deltas are low-latency updates between authoritative
 * `graph-update` snapshots. If a snapshot is received after a delta, the
 * snapshot replaces canonical graph state; only view-only force-layout fields
 * are preserved by the store. Stale deltas must not be replayed after a newer
 * snapshot unless a future sequence/basis field proves they belong after it.
 */
export interface GraphDelta {
  added_nodes: GraphNode[];
  updated_nodes: GraphNode[];
  added_edges: GraphDeltaEdge[];
  /**
   * Edges whose weight/label changed since the last delta. Merged onto
   * existing links by `id`. Optional for backwards/test compatibility; the
   * backend always sends it (possibly empty).
   */
  updated_edges?: GraphDeltaEdge[];
  removed_node_ids: string[];
  removed_edge_ids: string[];
  timestamp: number;
}

/** Aggregate graph statistics. */
export interface GraphStats {
  total_nodes: number;
  total_edges: number;
  total_episodes: number;
}

/** A point-in-time snapshot of the knowledge graph for frontend rendering. */
export interface GraphSnapshot {
  /** All nodes in react-force-graph format. */
  nodes: GraphNode[];
  /** All links in react-force-graph format. */
  links: GraphLink[];
  /** Aggregate statistics. */
  stats: GraphStats;
}

// Pipeline status types
export type AsrReconnectReason =
  | "session_rollover"
  | "connection_lost"
  | "provider_retry_later";

export type StageStatus =
  | { type: "Idle" }
  | { type: "Running"; processed_count: number }
  | { type: "Error"; diagnostic: RuntimeDiagnostic }
  | {
      type: "Reconnecting";
      reason: AsrReconnectReason;
      retry_delay: RuntimeRetryDelayBucket;
    }
  /**
   * The stage is running, but not with the backend/fidelity the user's
   * configuration asked for (audio-graph-586b) — e.g. diarization silently
   * fell back from a missing/invalid neural model asset to the basic Simple
   * heuristic. `reason` is a stable `snake_case` degradation-class code
   * (e.g. `"asset_not_downloaded"`, `speech::DiarizationDegradationReason`
   * on the Rust side) — never transcript content, and (review follow-up)
   * never English prose composed in Rust; consumers translate it via
   * `pipeline.diarizationDegradedReason.<code>`, matching this app's
   * existing typed + translated `SttFidelityDegradation` vocabulary.
   */
  | {
      type: "Degraded";
      diagnostic: RuntimeDiagnostic;
      reason:
        | "engine_not_compiled"
        | "clustering_assets_not_downloaded"
        | "asset_not_downloaded"
        | "asset_invalid";
    };

interface PipelineStages {
  capture: StageStatus;
  pipeline: StageStatus;
  asr: StageStatus;
  diarization: StageStatus;
  entity_extraction: StageStatus;
  graph: StageStatus;
}

/**
 * The one backend snapshot of everything the window shows about capture,
 * transcription, the realtime modes and the session (#141). It is the
 * payload of `pipeline-status`, of `get_pipeline_status`, and the `snapshot`
 * of every capture-control reply and refusal. The renderer applies a
 * snapshot only when its `revision` is above the last one it applied, and
 * derives every capture flag from the applied one alone. The stage fields
 * are display only.
 */
export interface PipelineStatus extends PipelineStages {
  /** Strictly increasing within one backend process; every change bumps it. */
  revision: number;
  /**
   * The capture the backend holds, or last held. `committed` says it is
   * recording: while it runs, and while a committed capture stops; a start
   * cancelled before it committed stops uncommitted.
   */
  capture_state: { id: CaptureId; phase: CapturePhase; committed: boolean };
  /**
   * Every start id at or below this can no longer begin, and none is pending
   * or running: no id at or below it is pending or running in this or any
   * later snapshot.
   */
  retired_through: CaptureId;
  /**
   * The capture that most recently ended, whether it had committed, and the
   * session it was captured in: the window lands on that session once when
   * it sees a committed capture end.
   */
  last_ended: EndedCapture | null;
  /**
   * The running transcription: the capture it belongs to and its generation
   * (one per transcription start). Independent of the asr stage's health.
   */
  transcription: TranscriptionSnapshot | null;
  realtime: RealtimeModes;
  /** `epoch` increments on every successful session rotation. */
  session: { id: string; epoch: number };
  /** Backpressured capture sources, by capture and request position. */
  backpressure: SourceBackpressure[];
  transcript_not_saving?:
    | "writer_absent"
    | "storage_full"
    | "write_failed"
    | "confirmation_delayed";
  transcript_crash_safety_unverified?: boolean;
  transcript_captions_lost?: boolean;
  transcript_finals_refused?: number;
}

/** A capture that ended: see {@link PipelineStatus.last_ended}. */
export interface EndedCapture {
  id: CaptureId;
  committed: boolean;
  session_id: string;
}

/**
 * One Stop press in flight: the realm's press number, and its command id
 * once it is numbered.
 */
export interface PendingStop {
  press: number;
  command: CommandId | null;
}

/** A running transcription, addressed by its capture and generation. */
export interface TranscriptionSnapshot {
  capture: CaptureId;
  generation: number;
}

/** Which realtime modes the backend runs. */
export interface RealtimeModes {
  gemini: boolean;
  converse: boolean;
  openai_realtime: boolean;
}

/** The command that starts each realtime mode. */
export type RealtimeStartCommand =
  | "start_gemini"
  | "start_converse"
  | "start_openai_realtime";

/** One backpressured source: its capture and its position in that start. */
export interface SourceBackpressure {
  capture: CaptureId;
  source_index: number;
}

/**
 * Per-stage latency sample emitted by the Rust backend. Keys match
 * `PipelineStages` where possible; future stages such as `agent` can be
 * added without changing the status enum.
 */
export interface PipelineLatencyEvent {
  stage: keyof PipelineStages | "agent" | "turn_detection";
  source_id?: string | null;
  segment_id?: string | null;
  latency_ms: number;
  timestamp_ms: number;
}

/** Mirrors the Rust `ProcessedAudioConsumerStage` (snake_case on the wire). */
export type ProcessedAudioConsumerStage =
  | "speech"
  | "notes"
  | "native_converse"
  | "realtime_agent"
  | "diarization"
  | "other";

export type ProcessedAudioDropPolicy = "drop_oldest" | "drop_newest";

export type ProcessedAudioMixingMode = "per_source" | "mixed_mono";

export type ProcessedAudioSourceFilter =
  | { type: "all" }
  | { type: "sources"; source_ids: SourceId[] };

export interface ProcessedAudioConsumerHealth {
  id: string;
  stage: ProcessedAudioConsumerStage;
  provider?: string | null;
  conflict_group?: string | null;
  active: boolean;
  queue_len: number;
  queue_capacity?: number | null;
  sent_chunks: number;
  dropped_chunks: number;
  drop_policy: ProcessedAudioDropPolicy;
  source_filter: ProcessedAudioSourceFilter;
  mixing_mode: ProcessedAudioMixingMode;
}

export interface ProcessedAudioConsumerHealthPayload {
  consumers: ProcessedAudioConsumerHealth[];
}

// Speaker types
export interface SpeakerInfo {
  id: string;
  label: string;
  color: string; // hex color for UI
  total_speaking_time: number; // seconds
  segment_count: number;
}

// Capture configuration
export interface CaptureSessionConfig {
  source_id: SourceId;
  sample_rate?: number;
  channels?: number;
}

// Event payloads
/** A capture source's kind, the only way a capture-error event names it. */
export type CaptureSourceKind =
  | "system_default"
  | "device"
  | "application"
  | "process_tree"
  | "other";

export interface CaptureErrorPayload {
  /** The capture the failing source belongs to. */
  capture_id: CaptureId;
  source_kind: CaptureSourceKind;
  error: string;
  recoverable: boolean;
}

export interface PersistenceQueueBackpressurePayload {
  writer: string;
  is_backpressured: boolean;
  queue_capacity: number;
  dropped_count: number;
}

/**
 * Payload for `capture-storage-full` events — emitted when a persistence
 * write (transcript JSONL, graph snapshot) fails because the underlying
 * storage is full. `bytes_written` is best-effort and may be `0` when the
 * error happened on the initial open; `bytes_lost` is the size of the
 * buffer the app was trying to persist.
 */
export interface CaptureStorageFullPayload {
  path: string;
  bytes_written: number;
  bytes_lost: number;
}

// ---------------------------------------------------------------------------
// AWS error taxonomy (ag#13)
// ---------------------------------------------------------------------------

/**
 * Structured classification of aws-sdk errors surfaced by the backend, keyed
 * on `category`. Matches Rust `crate::aws_util::UiAwsError` serialized with
 * `#[serde(tag = "category", rename_all = "snake_case")]`.
 *
 * The frontend uses `category` to pick an `aws.error.*` i18n key and to
 * decide which recovery hint to show (e.g. "check Settings → AWS").
 */
export type UiAwsError =
  | { category: "invalid_access_key" }
  | { category: "signature_mismatch" }
  | { category: "expired_token" }
  | { category: "access_denied"; permission: string | null }
  | { category: "region_not_supported"; region: string }
  | { category: "network_unreachable" }
  | { category: "unknown"; message: string };

/**
 * Payload for the `aws-error` event (ag#13). `error` is the structured
 * classification. `raw_message` is NOT provider text on the Transcribe path:
 * it is the `Display` of a closed diagnostic (`runtime/<code>` or
 * `credential/<code>`), and `UiAwsError`'s `unknown.message` carries the same
 * token. An older producer can still send provider text in either field
 * (#148), so the UI never renders them verbatim — see `awsErrorToMessage`.
 */
export interface AwsErrorPayload {
  error: UiAwsError;
  raw_message: string;
}

// ---------------------------------------------------------------------------
// Model management types
// ---------------------------------------------------------------------------

export interface ModelInfo {
  name: string;
  filename: string;
  url: string;
  size_bytes: number | null;
  is_downloaded: boolean;
  has_partial_download?: boolean;
  is_valid: boolean;
  description: string;
  local_path: string | null;
}

export interface DownloadProgress {
  /** Stable identifier — matches `ModelInfo.filename`. */
  model_id: string;
  /** Display name kept for legacy consumers keyed off the friendly label. */
  model_name: string;
  bytes_downloaded: number;
  /** `0` when the server omitted `Content-Length` (treat as unknown). */
  total_bytes: number;
  /** Wall-clock milliseconds since the download started. */
  elapsed_ms: number;
  percent: number;
  /** One of: "downloading", "complete", "error" */
  status: string;
}

// ---------------------------------------------------------------------------
// API endpoint configuration
// ---------------------------------------------------------------------------

/** Configuration for an OpenAI-compatible API endpoint. */
export interface ApiEndpointConfig {
  /** Base URL, e.g. "https://openrouter.ai/api/v1" or "http://localhost:11434/v1" */
  endpoint: string;
  /** Bearer token. Omit for local servers (Ollama, LM Studio). */
  apiKey?: string;
  /** Model identifier, e.g. "gpt-4o-mini", "llama3.2", "qwen2.5:3b" */
  model: string;
}

// ---------------------------------------------------------------------------
// Settings & model readiness types
// ---------------------------------------------------------------------------

/** Model readiness status (matches Rust ModelReadiness enum) */
export type ModelReadiness = "Ready" | "NotDownloaded" | "Invalid";

/** Aggregate model status (matches Rust ModelStatus struct) */
export interface ModelStatus {
  whisper: ModelReadiness;
  llm: ModelReadiness;
  sortformer: ModelReadiness;
}

/** AWS credential source (matches Rust AwsCredentialSource enum with serde tag) */
export type AwsCredentialSource =
  | { type: "default_chain" }
  | { type: "profile"; name: string }
  | {
      type: "access_keys";
      access_key?: string;
      /** Legacy import-only secret material; never persisted in config.yaml. */
      secret_key?: string | null;
      /** Legacy import-only STS token; never persisted in config.yaml. */
      session_token?: string | null;
    };

/** ASR provider configuration (matches Rust AsrProvider enum with serde tag) */
export type AsrProvider =
  | { type: "local_whisper" }
  | { type: "api"; endpoint: string; api_key?: string; model: string }
  | {
      type: "aws_transcribe";
      region: string;
      language_code: string;
      credential_source: AwsCredentialSource;
      enable_diarization: boolean;
    }
  | {
      type: "deepgram";
      api_key?: string;
      model: string;
      enable_diarization: boolean;
      endpointing_ms?: number;
      utterance_end_ms?: number;
      vad_events?: boolean;
      eot_threshold?: number;
      eager_eot_threshold?: number;
      eot_timeout_ms?: number;
      max_speakers?: number;
      /** Domain vocabulary for Deepgram Keyterm Prompting (audio-graph-6470).
       * Config-file-only today — no Settings UI control exists yet — so any
       * whole-struct write MUST pass through the previously-loaded value
       * rather than omit it, or a Settings Save silently wipes a hand-edited
       * glossary back to empty. */
      keyterms?: string[];
    }
  | { type: "assemblyai"; api_key?: string; enable_diarization: boolean }
  | {
      type: "soniox";
      api_key?: string;
      model: string;
      enable_diarization: boolean;
      enable_language_identification: boolean;
      language_hints?: string[];
      max_speakers?: number;
    }
  | {
      type: "openai_realtime";
      api_key?: string;
      model: string;
      language?: string | null;
    }
  | {
      type: "sherpa_onnx";
      model_dir: string;
      enable_endpoint_detection: boolean;
    }
  | {
      type: "moonshine";
      model_dir: string;
      enable_speaker_hints: boolean;
    };

/** LLM provider configuration (matches Rust LlmProvider enum with serde tag) */
export type LlmProvider =
  | { type: "local_llama" }
  | { type: "api"; endpoint: string; api_key?: string; model: string }
  | {
      type: "openrouter";
      model: string;
      base_url: string;
      provider_order?: string[] | null;
      include_usage_in_stream: boolean;
      api_key?: string;
    }
  | {
      type: "aws_bedrock";
      region: string;
      model_id: string;
      credential_source: AwsCredentialSource;
    }
  | { type: "mistralrs"; model_id: string };

/**
 * Settings shape for the first-class OpenRouter provider (ADR-0005).
 * Mirrors the payload inside Rust `LlmProvider::OpenRouter`.
 */
export interface OpenRouterSettings {
  model: string;
  base_url: string;
  provider_order?: string[] | null;
  include_usage_in_stream: boolean;
}

export type OpenRouterDataCollectionPolicy = "allow" | "deny";

export type OpenRouterQuantization =
  | "int4"
  | "int8"
  | "fp4"
  | "fp6"
  | "fp8"
  | "fp16"
  | "bf16"
  | "fp32"
  | "unknown";

export type OpenRouterRoutingSortMetric = "price" | "throughput" | "latency";

export type OpenRouterRoutingSort =
  | OpenRouterRoutingSortMetric
  | {
      by: OpenRouterRoutingSortMetric;
      partition?: "model" | "none";
    };

export type OpenRouterPerformancePreference =
  | number
  | {
      p50?: number;
      p75?: number;
      p90?: number;
      p99?: number;
    };

export interface OpenRouterMaxPrice {
  prompt?: number;
  completion?: number;
  request?: number;
  image?: number;
}

export interface OpenRouterRoutingPolicy {
  order: string[];
  only: string[];
  ignore: string[];
  allow_fallbacks?: boolean;
  require_parameters?: boolean;
  data_collection?: OpenRouterDataCollectionPolicy;
  zdr?: boolean;
  enforce_distillable_text?: boolean;
  quantizations: OpenRouterQuantization[];
  sort?: OpenRouterRoutingSort;
  preferred_min_throughput?: OpenRouterPerformancePreference;
  preferred_max_latency?: OpenRouterPerformancePreference;
  max_price?: OpenRouterMaxPrice;
}

/**
 * Pricing block on an OpenRouter model entry. Strings because OpenRouter
 * returns scientific-notation floats as strings (e.g. "0.000003").
 */
export interface OpenRouterPricing {
  prompt: string;
  completion: string;
}

/**
 * A single entry in the OpenRouter model catalog (`GET /api/v1/models`).
 * Returned by `list_openrouter_models_cmd`.
 */
export interface OpenRouterModel {
  id: string;
  name: string;
  context_length?: number | null;
  pricing?: OpenRouterPricing | null;
}

/**
 * Provider metadata returned by the saved-key `list_openrouter_providers_cmd`
 * (`GET /providers`). Mirrors Rust `openrouter::OpenRouterProvider`. The catalog
 * is metadata-only and may grow fields over time, so every non-identity field is
 * optional. `privacy_policy_url` / `terms_of_service_url` are the verifiable
 * data/privacy policy links — never fabricate them; absence means "unknown".
 */
export interface OpenRouterProvider {
  name: string;
  slug: string;
  privacy_policy_url?: string | null;
  terms_of_service_url?: string | null;
  status_page_url?: string | null;
  headquarters?: string | null;
  datacenters: string[];
}

/** Latency/throughput percentile stats on an OpenRouter endpoint. */
export interface OpenRouterPercentileStats {
  p50?: number | null;
  p75?: number | null;
  p90?: number | null;
  p99?: number | null;
}

/**
 * Per-endpoint pricing on an OpenRouter accelerator endpoint. Strings because
 * OpenRouter returns scientific-notation floats as strings (e.g. `"0.000003"`).
 */
export interface OpenRouterEndpointPricing {
  prompt?: string | null;
  completion?: string | null;
  request?: string | null;
  image?: string | null;
  image_token?: string | null;
  image_output?: string | null;
  audio?: string | null;
  audio_output?: string | null;
  input_audio_cache?: string | null;
  input_cache_read?: string | null;
  input_cache_write?: string | null;
  input_cache_write_1h?: string | null;
  internal_reasoning?: string | null;
  web_search?: string | null;
  discount?: number | null;
}

/**
 * A single concrete provider endpoint serving a model, as returned by the
 * saved-key `list_openrouter_model_endpoints_cmd`
 * (`GET /models/{author}/{slug}/endpoints`). This is the accelerator endpoint
 * the view model normalizes — `provider_name`/`tag` identify the accelerator
 * (e.g. Cerebras, Groq, SambaNova), and the latency/throughput/quantization
 * fields drive the low-latency / high-throughput / Nitro ranking.
 */
export interface OpenRouterEndpoint {
  name?: string | null;
  model_id?: string | null;
  model_name?: string | null;
  context_length?: number | null;
  pricing?: OpenRouterEndpointPricing | null;
  provider_name?: string | null;
  tag?: string | null;
  quantization?: string | null;
  max_completion_tokens?: number | null;
  max_prompt_tokens?: number | null;
  supported_parameters: string[];
  uptime_last_30m?: number | null;
  uptime_last_5m?: number | null;
  uptime_last_1d?: number | null;
  supports_implicit_caching?: boolean | null;
  latency_last_30m?: OpenRouterPercentileStats | null;
  throughput_last_30m?: OpenRouterPercentileStats | null;
  status?: unknown;
}

export interface OpenRouterEndpointArchitecture {
  tokenizer?: string | null;
  instruct_type?: string | null;
  modality?: string | null;
  input_modalities: string[];
  output_modalities: string[];
}

/**
 * Endpoint catalog for one model, returned by
 * `list_openrouter_model_endpoints_cmd`. Mirrors Rust
 * `openrouter::OpenRouterModelEndpoints`.
 */
export interface OpenRouterModelEndpoints {
  id?: string | null;
  name?: string | null;
  created?: number | null;
  description?: string | null;
  architecture?: OpenRouterEndpointArchitecture | null;
  endpoints: OpenRouterEndpoint[];
}

/** LLM API configuration for persistence */
export interface LlmApiConfig {
  endpoint: string;
  api_key?: string | null;
  model: string;
  max_tokens: number;
  temperature: number;
}

/**
 * TTS provider configuration (matches Rust `TtsProvider` enum, plan A1 +
 * ADR-0004). v1 ships `none` (TTS disabled) and `deepgram_aura`; local
 * engines (Kokoro, Piper, Coqui) will be additional variants in their own
 * plans.
 *
 * The Deepgram API key for `deepgram_aura` reuses `deepgram_api_key` -- the
 * same credential slot used by the STT provider.
 */
export type TtsProviderConfig =
  | { type: "none" }
  | {
      type: "deepgram_aura";
      /** Aura voice id, e.g. `aura-asteria-en` or `aura-2-thalia-en`. */
      voice: string;
      /** PCM sample rate in Hz; Aura streaming default is 24000. */
      sample_rate: number;
      /** Speed multiplier (Aura accepts 0.7..=1.5). */
      speed: number;
    };

/**
 * `source_only` (#703) attributes every transcript to the capture source it
 * came from, with no speaker model, provider diarization or heuristic.
 */
export type DiarizationMode =
  | "off"
  | "provider"
  | "local"
  | "hybrid"
  | "source_only";
export type DiarizationSpeakerCount = "auto" | "fixed" | "unbounded";

/**
 * How capture sources reach a single-socket streaming STT provider (#703).
 * `source_mapped_multichannel` is an opt-in that gives each separately
 * captured source a channel of its own; it is used only with a provider
 * verified to keep channels apart (Deepgram) and is otherwise ignored.
 */
export type AudioRoutingPolicy = "mixed_mono" | "source_mapped_multichannel";

/** Non-secret user policy for local/provider/hybrid speaker attribution. */
export interface DiarizationSettings {
  mode: DiarizationMode;
  speaker_count: DiarizationSpeakerCount;
  max_speakers?: number | null;
  /** Absent means `mixed_mono`; the backend omits the default on save. */
  audio_routing?: AudioRoutingPolicy;
}

export type PrivacyMode =
  | "local_only"
  | "byok_cloud"
  | "cloud_disabled_readiness_only"
  | "org_promotion";

// ---------------------------------------------------------------------------
// Provider registry
// ---------------------------------------------------------------------------

/** Provider capability stage (matches Rust `ProviderStage`). */
export type ProviderStage =
  | "asr"
  | "diarization"
  | "llm"
  | "decision"
  | "embeddings"
  | "tts"
  | "realtime_agent";

/** Implementation readiness (matches Rust `ProviderStatus`). */
export type ProviderStatus =
  | "implemented"
  | "planned"
  | "watch"
  | "enterprise_watch"
  | "rejected";

/** Runtime transport family (matches Rust `ProviderTransport`). */
export type ProviderTransport =
  | "local"
  | "http"
  | "web_socket"
  | "rest_init_web_socket"
  | "aws_sdk"
  | "grpc_bidi"
  | "sdk_native"
  | "sidecar_process";

/**
 * Audio source fan-out policy (matches Rust `ProviderSourcePolicy`).
 *
 * `multi_source_mixed` means selected sources are summed into one provider
 * stream; `multi_source_independent` means each source can be processed as its
 * own unit; `single_session` means the provider runtime can handle only one
 * active source today.
 */
export type ProviderSourcePolicy =
  | "multi_source_independent"
  | "multi_source_mixed"
  | "single_session";

/** Model catalog strategy (matches Rust `ModelCatalogPolicy`). */
export type ModelCatalogPolicy =
  | "none"
  | "fixed"
  | "local_files"
  | "remote_command"
  | "user_supplied";

/** Provider event contract (matches Rust `ProviderEventSemantics`). */
export type ProviderEventSemantics =
  | "transcript_final_only"
  | "transcript_partial_final"
  | "transcript_partial_final_turns"
  | "native_realtime_audio_text";

/** Provider audio frame format (matches Rust `ProviderAudioFrameFormat`). */
export type ProviderAudioFrameFormat = "f32" | "pcm_s16_le" | "wav_pcm_s16_le";

/**
 * Provider audio transport encoding (matches Rust
 * `ProviderAudioTransportEncoding`).
 */
export type ProviderAudioTransportEncoding =
  | "local_buffer"
  | "web_socket_binary"
  | "web_socket_json_base64"
  | "aws_event_stream"
  | "grpc_streaming"
  | "sdk_native"
  | "multipart_wav";

export interface ProviderAudioFormat {
  sample_rate_hz: number;
  channels: number;
  frame_format: ProviderAudioFrameFormat;
}

export type ProviderAttributionMode =
  | "none"
  | "speaker"
  | "channel"
  | "speaker_and_channel"
  | "experimental_source_separation";

export type ProviderChannelLayout =
  | "mono"
  | "source_native"
  | "generated_speaker_lanes";

export type ProviderChannelLabelSemantics =
  | "none"
  | "provider_channel_index"
  | "source_channel_id"
  | "generated_speaker_lane";

export interface ProviderAttributionDescriptor {
  mode: ProviderAttributionMode;
  max_channels: number;
  accepted_layouts: ProviderChannelLayout[];
  channel_label_semantics: ProviderChannelLabelSemantics;
  requires_source_native_channels: boolean;
  capability_source_url?: string;
  capability_source_date?: string;
}

export interface ProviderAudioInputDescriptor {
  pipeline_format: ProviderAudioFormat;
  provider_format: ProviderAudioFormat;
  transport_encoding: ProviderAudioTransportEncoding;
  adapter_resamples: boolean;
  supports_multichannel: boolean;
  attribution: ProviderAttributionDescriptor;
}

/** Settings UI grouping hints (matches Rust `ProviderSettingsGroup`). */
export type ProviderSettingsGroup =
  | "basic"
  | "model_catalog"
  | "health"
  | "advanced";

/** Provider credential/auth shape (matches Rust `ProviderAuthLifecycle`). */
export type ProviderAuthLifecycle =
  | "none"
  | "saved_api_key"
  | "openai_compatible_api_key"
  | "aws_credential_chain"
  | "google_api_key_or_service_account"
  | "google_adc_or_service_account"
  | "azure_speech_key_or_entra_token";

/** Provider session shape (matches Rust `ProviderSessionLifecycle`). */
export type ProviderSessionLifecycle =
  | "noop"
  | "per_request"
  | "local_in_process"
  | "local_streaming_runtime"
  | "long_lived_web_socket"
  | "aws_streaming_sdk"
  | "grpc_bidirectional_stream"
  | "native_sdk_conversation"
  | "sidecar_process";

/** Provider keepalive strategy (matches Rust `ProviderKeepaliveStrategy`). */
export type ProviderKeepaliveStrategy =
  | "none"
  | "client_audio_stream"
  | "client_control_message"
  | "provider_specific";

/** Provider teardown strategy (matches Rust `ProviderCloseStrategy`). */
export type ProviderCloseStrategy =
  | "noop"
  | "request_completes"
  | "drop_runtime"
  | "web_socket_close_frame"
  | "end_stream_then_close_frame"
  | "terminate_message_then_close_frame"
  | "provider_close_message_then_close_frame"
  | "aws_end_stream"
  | "provider_specific";

/** App-visible data boundary (matches Rust `ProviderDataBoundary`). */
export type ProviderDataBoundary =
  | "local_only"
  | "user_configured_endpoint"
  | "user_configured_region"
  | "provider_account_boundary"
  | "vendor_cloud";

export type ProviderDataClass =
  | "audio"
  | "transcript_text"
  | "prompt_text"
  | "notes"
  | "graph_context"
  | "embeddings"
  | "generated_text"
  | "generated_audio"
  | "speaker_labels"
  | "timing_metadata"
  | "model_catalog_metadata"
  | "provider_configuration"
  | "credential_auth"
  | "usage_metadata"
  | "provider_diagnostics";

export type ProviderPolicyStatus =
  | "unknown"
  | "not_applicable"
  | "user_configured"
  | "provider_docs_linked"
  | "enterprise_only";

export type ProviderSensitiveErrorPolicy =
  | "unknown"
  | "local_only"
  | "audio_graph_redacted";

export type ProviderEndpointMode =
  | "default_region"
  | "custom_endpoint"
  | "private_endpoint"
  | "sovereign_cloud";

export type ProviderPackagingRequirement =
  | "protobuf_grpc_client"
  | "native_sdk_assets"
  | "native_framework_assets"
  | "system_libraries"
  | "system_certificates"
  | "visual_cpp_redistributable"
  | "sidecar_process";

export type ProviderSpeakerLabelSupport =
  | "none"
  | "batch_only"
  | "streaming_provider_labels"
  | "streaming_unverified";

export interface ProviderSpeakerSemantics {
  label_support: ProviderSpeakerLabelSupport;
  interim_labels_may_be_unknown: boolean;
  speaker_ids_are_stable_identity: boolean;
  local_timeline_recommended: boolean;
}

export type ProviderHealthProbeKind =
  | "token_acquisition"
  | "metadata_only"
  | "sdk_dependency"
  | "endpoint_connectivity"
  | "streaming_rpc_availability"
  | "live_env_gated_smoke";

export type ProviderCredentialSchemaStatus =
  | "not_required"
  | "wired"
  | "required_not_wired"
  | "flexible_external";

export interface ProviderRoadmapMetadata {
  source_url: string;
  source_date: string;
  auth_schema: ProviderCredentialSchemaStatus;
  not_selectable_reason?: string;
}

export interface ProviderEnterpriseMetadata {
  endpoint_modes: ProviderEndpointMode[];
  packaging: ProviderPackagingRequirement[];
  speaker_semantics: ProviderSpeakerSemantics;
  health_probes: ProviderHealthProbeKind[];
}

export interface ProviderLifecycleDescriptor {
  auth: ProviderAuthLifecycle;
  session: ProviderSessionLifecycle;
  keepalive: ProviderKeepaliveStrategy;
  close: ProviderCloseStrategy;
}

export interface ProviderPrivacyDescriptor {
  data_leaves_device: boolean;
  data_boundary: ProviderDataBoundary;
  data_classes_sent: ProviderDataClass[];
  data_classes_returned: ProviderDataClass[];
  health_check_data_classes: ProviderDataClass[];
  cloud_transfer_acknowledgement_required: boolean;
  retention_policy: ProviderPolicyStatus;
  training_policy: ProviderPolicyStatus;
  deletion_policy: ProviderPolicyStatus;
  /** Official provider policy URL backing the *_policy claims; absent when no
   * verifiable source was found (claims then stay "unknown"). */
  policy_url?: string;
  /** ISO date the policy_url was verified; always paired with policy_url. */
  policy_url_source_date?: string;
  /** Official subprocessors / data-residency list URL, when published. */
  subprocessors_url?: string;
  enterprise_no_training_config: ProviderPolicyStatus;
  data_residency: ProviderPolicyStatus;
  sensitive_error_policy: ProviderSensitiveErrorPolicy;
  processor_identity?: string;
}

/** Local runtime model artifact shape (matches Rust `LocalModelKind`). */
export type LocalModelKind = "file" | "directory";

export interface LocalModelRequirement {
  model_id: string;
  kind: LocalModelKind;
  required_files: string[];
}

/**
 * Backend-owned provider metadata returned by `get_provider_registry_cmd`.
 * This is the intended source of truth for future provider settings rendering,
 * readiness checks, and provider expansion work.
 */
export type SttRevisionSemantics = "final_only" | "partial_and_final";

export type SttTimingFidelity =
  | "unavailable"
  | "app_estimated"
  | "provider_coarse"
  | "provider_exact"
  | "unverified";

export type SttProviderEvidence = "unavailable" | "provider" | "unverified";

/** Static provider capability metadata; per-span v2 evidence is authoritative. */
export interface ProviderSttFidelityDescriptor {
  revision_semantics: SttRevisionSemantics;
  timing: SttTimingFidelity;
  confidence: SttProviderEvidence;
  turn: SttProviderEvidence;
  speaker: SttProviderEvidence;
  channel: SttProviderEvidence;
}

export interface ProviderDescriptor {
  id: string;
  display_name: string;
  stage: ProviderStage;
  settings_variant: string;
  status: ProviderStatus;
  /**
   * Whether this provider is enabled for new content-bearing MVP sessions.
   * Distinct from {@link status}: `status` stays truthful about whether the
   * backend runtime is implemented, while `ui_selectable` is enforced by both
   * UI actions and backend start commands. A provider can be implemented but
   * deferred: saved settings stay inspectable while new starts are rejected
   * with `provider_deferred` (ADR-0033).
   */
  ui_selectable: boolean;
  transport: ProviderTransport;
  credential_keys: string[];
  required_features: string[];
  model_catalog: ModelCatalogPolicy;
  local_models: LocalModelRequirement[];
  fixed_model_catalog?: ProviderModelCatalogItem[];
  default_model?: string;
  health_check_command?: string;
  model_catalog_command?: string;
  source_policy?: ProviderSourcePolicy;
  source_policy_label?: string;
  event_semantics?: ProviderEventSemantics;
  stt_fidelity?: ProviderSttFidelityDescriptor;
  settings_groups: ProviderSettingsGroup[];
  audio_input?: ProviderAudioInputDescriptor;
  lifecycle: ProviderLifecycleDescriptor;
  privacy: ProviderPrivacyDescriptor;
  enterprise?: ProviderEnterpriseMetadata;
  roadmap?: ProviderRoadmapMetadata;
  supports_streaming: boolean;
  supports_partial_revisions: boolean;
  supports_diarization: boolean;
}

/** Provider health/readiness state returned by `get_provider_readiness_cmd`. */
export type ProviderReadinessStatus =
  | "ready"
  | "missing_credentials"
  | "unchecked"
  | "error";

export interface ProviderCredentialReadiness {
  key: string;
  present: boolean;
}

export interface ProviderModelCatalogItem {
  id: string;
  display_name: string;
  is_default: boolean;
}

export type ProviderRuntimeReadinessStatus =
  | "feature_missing"
  | "model_missing"
  | "runtime_unavailable"
  | "load_failed"
  | "healthy";

export interface ProviderRuntimeReadiness {
  status: ProviderRuntimeReadinessStatus;
  /** Build feature the runtime needs (static build value). */
  required_feature?: string | null;
  runtime_version?: string | null;
  /** Registry model id the status concerns (static registry value). */
  model_id?: string | null;
}

export type SttFidelityOrigin =
  | "unavailable"
  | "app"
  | "provider"
  | "unverified";

export type SttFidelityDegradation =
  | "final_only_revisions"
  | "app_estimated_timing"
  | "timing_unavailable"
  | "confidence_unavailable"
  | "turn_unavailable"
  | "speaker_unavailable"
  | "speaker_disabled_by_configuration"
  | "speaker_unavailable_for_selected_model"
  | "speaker_remapped_by_configuration"
  | "channel_unavailable"
  | "capability_unverified";

export interface SttTurnDetectionCapabilities {
  speech_start: boolean;
  speech_final: boolean;
  endpointing_configured: boolean;
  utterance_end: boolean;
  end_of_turn: boolean;
  eager_end_of_turn: boolean;
  turn_resume: boolean;
}

/** Selected-config readiness metadata; per-span v2 evidence is authoritative. */
export interface EffectiveSttFidelity {
  revision_semantics: SttRevisionSemantics;
  timing: SttTimingFidelity;
  confidence: SttFidelityOrigin;
  turn: SttFidelityOrigin;
  speaker: SttFidelityOrigin;
  channel: SttFidelityOrigin;
  turn_detection: SttTurnDetectionCapabilities;
  degradations: SttFidelityDegradation[];
}

/**
 * What a readiness entry says, as a closed code the UI localizes (mirrors Rust
 * `ProviderReadinessNote`). A failure is `failed`; its cause is the entry's
 * `diagnostic`. Never render backend prose: switch on `kind`.
 */
export type ProviderReadinessNote =
  /** Credentials are saved and an automatic check can run. */
  | { kind: "ready_to_check" }
  /** Registry credential slot names that are not saved, e.g. `deepgram_api_key`. */
  | { kind: "missing_credentials"; keys: string[] }
  /** AWS profile mode with an empty profile name. */
  | { kind: "aws_profile_required" }
  /** Gemini Vertex AI without a project id or location. */
  | { kind: "vertex_project_required" }
  /** Gemini Vertex AI is not probed automatically. */
  | { kind: "vertex_not_probed" }
  /** The provider has no automatic health probe. */
  | { kind: "no_automatic_probe" }
  /** Local-file provider, checked by the model manager. */
  | { kind: "local_models_managed" }
  /** Local model files summary, by registry model id. */
  | {
      kind: "local_models";
      ready: number;
      total: number;
      missing: string[];
      invalid: string[];
      /** The provider runtime is planned, not selectable yet. */
      planned: boolean;
    }
  /** The probe ran for a provider that is not the selected one. */
  | { kind: "not_selected" }
  /** The readiness check was cancelled. */
  | { kind: "cancelled" }
  /** A check for this provider is already running. */
  | { kind: "check_in_progress" }
  /** A check ran recently; retry after `retry_after_secs` seconds. */
  | { kind: "check_rate_limited"; retry_after_secs: number }
  /** The probe passed; the entry's `model_count` (when set) is the catalog size. */
  | { kind: "verified" }
  /** `status` is `error`; the entry's `diagnostic` says why. */
  | { kind: "failed" };

export interface ProviderReadiness {
  provider_id: string;
  status: ProviderReadinessStatus;
  note: ProviderReadinessNote;
  automatic_probe_available?: boolean;
  checked_at?: number | null;
  stale: boolean;
  credential_epoch: number;
  credentials: ProviderCredentialReadiness[];
  model_count?: number | null;
  model_catalog?: ProviderModelCatalogItem[];
  voice_catalog?: ProviderModelCatalogItem[];
  language_catalog?: ProviderModelCatalogItem[];
  openrouter_models?: OpenRouterModel[];
  runtime?: ProviderRuntimeReadiness | null;
  /**
   * Typed cause of an `error` status; present exactly when `status` is
   * `error` (and `note.kind` is `failed`). Present it through
   * `runtimeDiagnosticPresentation`.
   */
  diagnostic?: RuntimeDiagnostic;
  effective_stt_fidelity?: EffectiveSttFidelity;
}

/**
 * Normalized TTS event from the backend session's playback stream
 * (mirrors Rust `crate::tts::TtsEvent`).
 */
export type TtsEvent =
  | {
      type: "audio_chunk";
      /** i16 PCM samples; `Vec<i16>` on the Rust side. */
      samples: number[];
      /** Hz, e.g. 24000 for Aura linear16 default. */
      sample_rate: number;
    }
  | ({ type: "status" } & TtsStatusKind)
  | { type: "error"; fatal: boolean; diagnostic: RuntimeDiagnostic };

/** TTS lifecycle / acknowledgement signals (matches Rust `TtsStatus`). */
export type TtsStatusKind =
  | { kind: "connected" }
  | { kind: "flushed"; sequence: number }
  | { kind: "cleared" }
  | { kind: "metadata" }
  | { kind: "disconnected" }
  | { kind: "reconnecting"; attempt: number; backoff_secs: number }
  | { kind: "reconnected" };

/** Audio processing settings */
export interface AudioSettings {
  sample_rate: number;
  channels: number;
}

export type ComputeBackend =
  | "auto"
  | "cpu"
  | "metal"
  | "vulkan"
  | "cuda"
  | "direct_ml"
  | "core_ml"
  | "windows_ml";

export type WorkloadKind =
  | "vad"
  | "stt_live"
  | "stt_batch"
  | "diarization_live"
  | "diarization_refine"
  | "llm"
  | "decision"
  | "embeddings"
  | "tts";

export interface LocalComputeSettings {
  backend: ComputeBackend;
  preferred_adapter_id: string | null;
  adapter_index: number | null;
  performance_tier: "low_power" | "balanced" | "max_performance";
  max_vram_fraction: number;
  vram_budget_mib: number | null;
  max_cpu_threads: number | null;
  allow_cuda_pack: boolean;
  per_workload_override: Partial<Record<WorkloadKind, ComputeBackend>>;
}

export interface HardwareInventory {
  os: string;
  cache_key: {
    app_version: string;
    os_build: string;
    adapter_luids: string[];
    driver_versions: string[];
  };
  adapters: GpuAdapterInfo[];
  cpu: {
    logical_cores: number;
    physical_cores: number;
    performance_cores: number | null;
    efficiency_cores: number | null;
    simd: Record<"avx2" | "fma" | "avx512f" | "neon", boolean>;
  };
  drivers: {
    vulkan_available: boolean;
    cuda_driver_version: string | null;
    cuda_runtime_eligible: boolean;
    directml_available: boolean;
    metal_available: boolean;
    coreml_ane_available: boolean;
    winml_available: boolean;
  };
}

export interface GpuAdapterInfo {
  id: string;
  name: string;
  platform_index: number;
  vendor_id: number | null;
  device_id: number | null;
  dedicated_vram_bytes: number | null;
  used_vram_bytes: number | null;
  shared_memory_bytes: number | null;
  recommended_working_set_bytes: number | null;
  unified_memory: boolean | null;
  driver_version: string | null;
  vulkan_available: boolean;
  directml_available: boolean;
}

export interface ExecutionProfile {
  workload: WorkloadKind;
  resolved_backend: Exclude<ComputeBackend, "auto">;
  adapter_id: string | null;
  precision: "model_default" | "fp32" | "bf16";
  n_gpu_layers: "all" | "none" | { partial: number };
  cpu_threads: number;
  fixed_shape_padding: boolean;
  fallback_reason: string | null;
}

export interface ResourceLedgerSnapshot {
  reserved_vram_bytes: number;
  pending_vram_bytes: number;
  reserved_ram_bytes: number;
  reserved_threads: number;
  active_residents: number;
  idle_residents: number;
}

export interface LocalComputeStatus {
  inventory: HardwareInventory;
  profiles: ExecutionProfile[];
  vram_budget_adapter_id: string | null;
  vram_budget: {
    kind: "unified" | "discrete";
    total: number;
    free: number;
  } | null;
  host_memory: { total_bytes: number; available_bytes: number } | null;
  ledger: ResourceLedgerSnapshot | null;
  llm_resident: boolean | null;
  degraded_notice: string | null;
  settings: LocalComputeSettings;
}

/** Top-level application settings (matches Rust AppSettings) */
export interface AppSettings {
  local_compute?: LocalComputeSettings;
  self_display_name?: string | null;
  asr_provider: AsrProvider;
  whisper_model: string;
  vad_min_silence_ms?: number;
  vad_max_utterance_secs?: number;
  llm_provider: LlmProvider;
  openrouter_routing_policy?: OpenRouterRoutingPolicy | null;
  llm_api_config: LlmApiConfig | null;
  audio_settings: AudioSettings;
  gemini: GeminiSettings;
  diarization?: DiarizationSettings;
  privacy_mode?: PrivacyMode;
  /**
   * TTS provider config (plan A1 + ADR-0004). Defaults to `{ type: "none" }`
   * so chat replies stay text-only until the user opts in.
   */
  tts_provider: TtsProviderConfig;
  /**
   * Speak chat replies aloud through the configured TTS provider.
   * Default `false` — opt-in. When true and `tts_provider` is not
   * `{ type: "none" }`, each streaming chat reply is also piped to the
   * TTS provider and audio playback subsystem (Wave C / audio-graph-92c7).
   */
  speak_aloud: boolean;
  /**
   * Enable streaming / incremental prefill on supported local LLM backends
   * (llama.cpp only). Optional — older settings files omit it and the backend
   * defaults it to `false`. Only honored when `llm_provider` is a supporting
   * backend (see ADR-0012); ignored for mistral.rs and remote/API providers.
   */
  streaming_prefill?: boolean;
  /**
   * Runtime log-verbosity preference. One of
   * "off" | "error" | "warn" | "info" | "debug" | "trace".
   * Optional because older settings files won't have it; backend
   * treats `undefined` / missing as "info".
   */
  log_level?: string;
  /**
   * Demo mode — set once on first launch when no cloud credentials are
   * present. `undefined` means "not yet decided"; `true` means the app is
   * running local-only and the demo banner should show until models are
   * downloaded; `false` means the user has already configured providers.
   */
  demo_mode?: boolean;
  /**
   * Opt-in anonymous analytics (Sentry). Off by default — `undefined` /
   * missing is treated as disabled by the backend. Independent of file
   * logging (`log_level`); either, both, or neither may be enabled. No
   * transcripts, audio, credentials, or IP addresses are ever sent; reports
   * are anonymous and scrubbed. Mirrors the Rust `AppSettings.analytics_enabled`
   * field (default `Some(false)`).
   */
  analytics_enabled?: boolean;
  /**
   * Auto-answer engine settings (audio-graph-83cc, T3 backend; mirrored
   * read-only here for T5 — deliverable f). Mirrors Rust
   * `crate::settings::AgentAutoAnswerSettings`
   * (`src-tauri/src/settings/mod.rs`); `#[serde(default)]` there means an
   * older settings file with no `agent_auto_answer` key still round-trips,
   * so this stays optional here too rather than assuming presence.
   * `enabled` is the WHOLE answer engine's off switch (both the auto and
   * the manual live-assist-card answer path — see that Rust struct's own
   * doc comment) — T5's auto-answer TRIGGER reads it as its belt check
   * (never even attempt the dispatch when disabled) alongside Rust's own
   * suspenders (`evaluate_answer_spend_gate`'s `Disabled` refusal, which
   * holds even if this mirror is stale or a caller skips reading it). This
   * type has no settings-panel writer in this unit (T6's scope) — read-only
   * by design, for now.
   */
  agent_auto_answer?: AgentAutoAnswerSettings;
}

/**
 * Auto-answer engine settings (audio-graph-83cc, T3 backend; mirrors Rust
 * `crate::settings::AgentAutoAnswerSettings`, `src-tauri/src/settings/mod.rs`).
 * See {@link AppSettings.agent_auto_answer}'s doc for why this mirror exists
 * and why it is read-only as of T5.
 */
export interface AgentAutoAnswerSettings {
  /** Q1 ratified default: `true`. The whole engine's off switch — governs
   * both the auto path AND the manual Ask AI / typed-question path. */
  enabled: boolean;
  /** Q1 ratified default: `12`. Bounds only the AUTO path's spend. */
  max_per_session: number;
  /** Q1 ratified default: `45`. Bounds only the AUTO path's spend. */
  min_interval_secs: number;
}

/**
 * Runtime status of the anonymous-analytics (Sentry) subsystem, returned by
 * the `get_analytics_info` Tauri command. Mirrors the Rust `AnalyticsInfo`
 * shape. `pii_disabled` is always `true` (the client is initialised with
 * `send_default_pii = false`); `dsn_configured` reflects whether a Sentry DSN
 * is available to send to.
 */
export interface AnalyticsInfo {
  enabled: boolean;
  dsn_configured: boolean;
  pii_disabled: boolean;
}

// ---------------------------------------------------------------------------
// Gemini types
// ---------------------------------------------------------------------------

/** Gemini transcription event payload (matches Rust GeminiEvent::Transcription). */
export interface GeminiTranscriptionEvent {
  type: "transcription";
  text: string;
  is_final: boolean;
}

/** Gemini model response event payload (matches Rust GeminiEvent::ModelResponse). */
export interface GeminiResponseEvent {
  type: "model_response";
  text: string;
}

/** Per-modality token count (matches Rust ModalityTokenCount). */
export interface ModalityTokenCount {
  modality: string;
  tokenCount: number;
}

/**
 * Token usage metadata from Gemini Live `usageMetadata` frames.
 * Matches Rust {@link UsageMetadata} (camelCase preserved via serde).
 *
 * All counters are optional: the server only populates fields that are
 * meaningful for the current frame, and `undefined` means "not reported"
 * (distinct from `0`, which means "reported as zero"). Detail arrays are
 * empty when the server omits them.
 */
export interface UsageMetadata {
  promptTokenCount?: number;
  cachedContentTokenCount?: number;
  responseTokenCount?: number;
  toolUsePromptTokenCount?: number;
  thoughtsTokenCount?: number;
  totalTokenCount?: number;
  promptTokensDetails?: ModalityTokenCount[];
  cacheTokensDetails?: ModalityTokenCount[];
  responseTokensDetails?: ModalityTokenCount[];
  toolUsePromptTokensDetails?: ModalityTokenCount[];
}

/**
 * Categorized failure reason attached to every `gemini-status` event of
 * type `"error"`. Matches Rust {@link GeminiErrorCategory} (snake_case via
 * serde). The `kind` field is the routing key for i18n + toast severity
 * (auth/authExpired/rateLimit → warning, network → info, server/unknown
 * → error). See `gemini/mod.rs::classify_close_frame` /
 * `classify_tungstenite_error` for the mapping rules.
 */
export type GeminiErrorCategory =
  | { kind: "auth" }
  | { kind: "auth_expired" }
  | { kind: "rate_limit"; retry_delay?: RuntimeRetryDelayBucket }
  | { kind: "server" }
  | { kind: "network" }
  | { kind: "unknown" };

/** Gemini status event payload (matches Rust GeminiEvent variants). */
export interface GeminiStatusEvent {
  type:
    | "connected"
    | "disconnected"
    | "error"
    | "reconnecting"
    | "reconnected"
    | "turn_complete";
  /**
   * Stable closed site token (`GeminiErrorSite::token`, issue #145) present
   * on `error` events — never provider text, a WebSocket close reason, a
   * request id, or a payload length. The UI router ignores it in favor of
   * `diagnostic`.
   */
  message?: string;
  /**
   * Present on `error` events. Carries the structured classification
   * determined at the error site so the frontend can route to the
   * correct i18n key + toast severity without re-parsing `message`.
   */
  category?: GeminiErrorCategory;
  /**
   * Present on `error` events (issue #145): the closed
   * [`RuntimeDiagnostic`](../generated/runtimeDiagnostic) envelope the
   * frontend routes through `runtimeDiagnosticPresentation`. This is the
   * only field the UI consumes — `message` is a closed site token and raw
   * provider text never crosses IPC.
   */
  diagnostic?: RuntimeDiagnostic;
  /** Present on `reconnecting` events — 1-based retry number. */
  attempt?: number;
  /** Present on `reconnecting` events — seconds until the next retry. */
  backoff_secs?: number;
  /**
   * Present on `reconnected` events. `true` means the reconnect used a
   * cached session-resumption handle (prior conversation context was
   * requested from the server); `false` means the new socket started from
   * a fresh session. Hint only — server-side rejection of the handle is
   * not observable here.
   */
  resumed?: boolean;
  /**
   * Present on `turn_complete` events when the server attached a
   * `usageMetadata` block to this frame. `undefined` when the frame
   * carries no usage accounting (e.g. mid-stream turn boundaries). The
   * frontend can safely sum `totalTokenCount` across turns for
   * cumulative session usage.
   */
  usage?: UsageMetadata;
}

/** A single Gemini / realtime-agent transcript entry for display. */
export interface GeminiTranscriptEntry {
  id: string;
  text: string;
  timestamp: number;
  is_final: boolean;
  source: "gemini" | "openai-realtime";
}

/**
 * OpenAI Realtime S2S assistant spoken-reply transcript event payload
 * (`openai-realtime-response`). Emitted by the converse driver's
 * `emit_transcript` for the OpenAI voice agent (sibling of `GeminiResponseEvent`,
 * but carries the `{ text, final }` shape the converse sink emits).
 */
export interface OpenAiRealtimeResponseEvent {
  text: string;
  final: boolean;
}

/**
 * Categorized failure reason on every `openai-realtime-status` event of type
 * `"error"`. Matches Rust {@link OpenAiRealtimeErrorCategory} (snake_case via
 * serde).
 */
export type OpenAiRealtimeErrorCategory =
  | { kind: "auth" }
  | { kind: "auth_expired" }
  | { kind: "rate_limit"; retry_delay?: RuntimeRetryDelayBucket }
  | { kind: "server" }
  | { kind: "network" }
  | { kind: "unknown" };

/**
 * OpenAI Realtime S2S status event payload (`openai-realtime-status`). The
 * backend re-emits the serialized `OpenAiRealtimeEvent` envelope for
 * transport/lifecycle frames; `error` events carry the redacted message +
 * category. Mirrors {@link GeminiStatusEvent} so the frontend can route both
 * engines through one status handler.
 */
export interface OpenAiRealtimeStatusEvent {
  type: "connected" | "disconnected" | "error" | "reconnecting" | "reconnected";
  /**
   * Stable closed site token (`OpenAiRealtimeErrorSite::token`, issue #145)
   * present on `error` events — never provider text, a WebSocket close
   * reason, a request id, or a payload length. The UI router ignores it in
   * favor of `diagnostic`.
   */
  message?: string;
  category?: OpenAiRealtimeErrorCategory;
  /**
   * Present on `error` events (issue #145): the closed
   * [`RuntimeDiagnostic`](../generated/runtimeDiagnostic) envelope the
   * frontend routes through `runtimeDiagnosticPresentation` — same contract
   * as {@link GeminiStatusEvent.diagnostic}.
   */
  diagnostic?: RuntimeDiagnostic;
  attempt?: number;
  backoff_secs?: number;
  resumed?: boolean;
}

/** Gemini auth mode (matches Rust GeminiAuthMode enum with serde tag). */
export type GeminiAuthMode =
  | { type: "api_key"; api_key?: string }
  | {
      type: "vertex_ai";
      project_id: string;
      location: string;
      service_account_path?: string;
    };

/** Gemini settings (matches Rust GeminiSettings). */
export interface GeminiSettings {
  auth: GeminiAuthMode;
  model: string;
  /**
   * Prebuilt voice for converse-mode AUDIO sessions (B18 / ADR-0018). Empty /
   * omitted falls back to the engine default. Ignored by the notes/graph TEXT
   * pipeline. Serde-default on the backend, so optional here.
   */
  voice?: string;
}

// ---------------------------------------------------------------------------
// Session management types (v1: list + load transcript + delete)
// ---------------------------------------------------------------------------

export interface SessionMetadata {
  id: string;
  title: string | null;
  created_at: number; // unix millis
  ended_at: number | null; // unix millis
  duration_seconds: number | null;
  status: "active" | "complete" | "crashed";
  segment_count: number;
  speaker_count: number;
  entity_count: number;
  transcript_path: string;
  graph_path: string;
  /**
   * Soft-delete flag. Trashed sessions stay on disk but are hidden from
   * the default list view. Older sessions.json files (pre-SessionsBrowser
   * v2) omit this field — treat `undefined` as `false`.
   */
  deleted?: boolean;
  /**
   * Unix-millis timestamp of when the session was soft-deleted. Used for
   * the 30-day retention countdown before auto-purge.
   */
  deleted_at?: number | null;
}

export interface SessionRecoveryReport {
  discovered: number;
  recovered: number;
  skipped: number;
  errors: string[];
}

/**
 * The optimistic Sessions-rail row `stopCapture` synthesizes for the
 * just-ended session before `sessions.json` is confirmed to contain it
 * (SHELL-R2, plan §R2, ADR-0046 — the "1d92 gap": the just-stopped session must be
 * visible immediately, not only after the next successful `listSessions()`
 * happens to include it). Never returned by the backend — a client-only
 * shape built from in-memory capture state at the moment of Stop.
 *
 * `optimistic: true` is the rendering signal SessionsBrowser uses to (a)
 * show the "Finalizing…" chip tone instead of a real `status`, and (b) skip
 * it once a real `listSessions()` result contains a row with this `id` (the
 * self-clearing merge — see `SessionsBrowser.tsx`).
 */
export interface PendingFinalizingSession extends SessionMetadata {
  readonly optimistic: true;
}

export type TranscriptEventStability = "partial" | "final";

export interface TranscriptEvent {
  span_id: string;
  provider: string;
  source_id: string;
  provider_item_id?: string | null;
  transcript_segment_id?: string | null;
  speaker_id?: string | null;
  speaker_label?: string | null;
  channel?: string | null;
  text: string;
  start_time: number;
  end_time: number;
  confidence: number;
  is_final: boolean;
  stability: TranscriptEventStability;
  revision_number: number;
  supersedes?: string | null;
  turn_id?: string | null;
  end_of_turn: boolean;
  raw_event_ref?: string | null;
  capture_latency_ms?: number | null;
  asr_latency_ms?: number | null;
  received_at_ms: number;
}

export type ProjectionKind = "notes" | "graph";

export interface GraphNodeDraft {
  id: string;
  name: string;
  entity_type: string;
  description?: string | null;
}

export type ProjectionOperation =
  | {
      type: "upsert_note";
      speaker_refs?: NoteSpeakerRefs;
      id: string;
      title: string;
      body: string;
      tags: string[];
      /**
       * Mirrors the `Option<u8>` W1 (audio-graph-a6b5) will add to Rust's
       * `ProjectionOperation::UpsertNote` — additive/optional so this type
       * tolerates today's wire data (the field does not exist yet; every
       * live session sends `undefined`/omitted) and W1's eventual payload
       * without a second edit. `undefined`/`null` means "no structure
       * asserted," never a default depth — never coerce it to a level.
       * `liveDocumentModel.ts`'s `notesToOutline` is the only reader.
       */
      heading_level?: number | null;
    }
  | {
      type: "delete_note";
      id: string;
    }
  | {
      type: "reorder_note";
      id: string;
      after_id?: string | null;
    }
  | {
      type: "invalidate_note";
      id: string;
    }
  | {
      type: "upsert_note_block";
      note_id: string;
      block_id: string;
      text: string;
    }
  | {
      type: "invalidate_note_block";
      note_id: string;
      block_id: string;
    }
  | {
      type: "replace_note_text";
      note_id: string;
      block_id: string;
      search: string;
      replace: string;
    }
  | {
      type: "upsert_graph_node";
      id: string;
      name: string;
      entity_type: string;
      description?: string | null;
      /** The speaker this node stands for, set by trusted code (#735). */
      speaker_origin?: ClusterRef | null;
    }
  | {
      type: "remove_graph_node";
      id: string;
    }
  | {
      type: "invalidate_graph_node";
      id: string;
    }
  | {
      type: "upsert_graph_edge";
      id: string;
      source: string;
      target: string;
      relation_type: string;
      label?: string | null;
      weight: number;
    }
  | {
      type: "remove_graph_edge";
      id: string;
    }
  | {
      type: "invalidate_graph_edge";
      id: string;
    }
  | {
      type: "strengthen_graph_edge";
      id: string;
      weight_delta: number;
    }
  | {
      type: "weaken_graph_edge";
      id: string;
      weight_delta: number;
    }
  | {
      type: "merge_graph_nodes";
      source_id: string;
      target_id: string;
    }
  | {
      type: "split_graph_node";
      id: string;
      replacement_nodes: GraphNodeDraft[];
    };

/**
 * Mirrors Rust's `AppliedBasisCurrency` (`src-tauri/src/projections.rs`) —
 * an internally-tagged enum (`#[serde(tag = "type", rename_all =
 * "snake_case")]`), so it serializes as an OBJECT
 * (`{"type":"current"}` / `{"type":"appended_tail","staleness":{...}}`),
 * never a bare string. `staleness` is left `unknown` deliberately (same
 * posture as `ProjectionPatch.basis`/`provenance` below) — no reader in
 * this app needs its shape; `liveWorkspaceTone.ts`'s
 * `mapBasisCurrencyEvidence` only ever narrows `.type`.
 */
export type AppliedBasisCurrency =
  | { type: "current" }
  | { type: "appended_tail"; staleness: unknown };

export interface ProjectionPatch {
  sequence: number;
  kind: ProjectionKind;
  llm_request_id: string;
  basis: unknown;
  operations: ProjectionOperation[];
  confidence: number;
  provenance: unknown;
  queued_at_ms?: number | null;
  generation_latency_ms?: number | null;
  apply_latency_ms?: number | null;
  /**
   * Additive, event-payload-only (ticket W3, audio-graph-a6b5): what the
   * apply gate proved about this patch's basis when it applied. `Current`
   * is the ONLY value that can ever earn the recency chips' "success"
   * tone (`liveWorkspaceTone.ts`); `AppendedTail` is present evidence of
   * lag and stays honest-neutral. Absent/`null` on every patch this app
   * emitted before this field existed, AND on the persisted canonical
   * projection event log forever — the Rust field is populated only on
   * the frontend-bound event clone, never on the value written to disk
   * (see `ProjectionPatch::basis_currency_at_apply`'s doc comment).
   */
  basis_currency_at_apply?: AppliedBasisCurrency | null;
  created_at_ms: number;
}

export interface NoteSpeakerAnchor {
  source_id: string;
  span_id: string;
  transcript_segment_id?: string | null;
  origin: ClusterRef;
}
export interface NoteSpeakerRef {
  start: number;
  end: number;
  fallback: string;
  k: string;
  anchor: NoteSpeakerAnchor;
}
export interface NoteSpeakerRefs {
  title?: NoteSpeakerRef[];
  body?: NoteSpeakerRef[];
}
export interface NoteSpeakerLabelsEvent {
  session_id: string;
  speaker_revision: number;
  labels: Record<string, string>;
}
/**
 * Mirrors Rust's `NoteBlock` (`src-tauri/src/projections.rs`, issue #255 /
 * ADR-0025 §2) — one addressable sub-note block with the same temporal
 * validity posture as `MaterializedGraphNode` above: `valid_until_ms` absent
 * or `null` = active, `number` = soft-invalidated (hidden from the derived
 * note `body`, retained in materialized state for audit). `valid_from_ms`
 * defaults to `0` server-side on legacy rows, so treat a missing value as
 * "no stamp", never as meaningful time.
 */
export interface NoteBlock {
  speaker_refs?: NoteSpeakerRef[];
  block_id: string;
  text: string;
  valid_from_ms: number;
  valid_until_ms?: number | null;
}

export interface MaterializedNote {
  title_speaker_refs?: NoteSpeakerRef[];
  id: string;
  title: string;
  body: string;
  tags: string[];
  /**
   * Issue #255 (ADR-0025 §2): addressable sub-note blocks. Optional because
   * the Rust side skips serializing an empty vec — absent/undefined means
   * "no block history" (every pre-#255 note deserialized from a persisted
   * snapshot), never anything else. Every note materialized SINCE the
   * contract carries exactly one seed block under the reserved `"body"` id
   * holding the last `upsert_note`-asserted body (mirrors
   * `MaterializedNote::BODY_BLOCK_ID`), so `body == join(active blocks,
   * "\n\n")` holds from creation and a `replace_note_text` can anchor into a
   * pure-`upsert_note` note.
   */
  blocks?: NoteBlock[];
  /**
   * Additive/optional, same contract as `ProjectionOperation`'s
   * `upsert_note.heading_level` above (W1, audio-graph-a6b5, still in
   * flight on the Rust side as of this field's addition). Absent/`null` =
   * legacy: the note carries no asserted structure and
   * `notesToOutline` renders it as a flat, unsectioned bullet.
   */
  heading_level?: number | null;
  updated_by_sequence: number;
  updated_at_ms: number;
  basis: unknown;
  provenance: unknown;
  /**
   * Issue #255 (ADR-0025 §2): note-level temporal validity, mirroring
   * `MaterializedGraphNode`'s fields below exactly. `valid_until_ms`
   * absent/`null` = active; `number` = soft-invalidated by an
   * `invalidate_note` operation — hidden from active rendering, retained in
   * materialized state for audit. Legacy rows deserialize as `valid_from_ms:
   * 0` server-side; treat missing as "no stamp".
   */
  valid_from_ms: number;
  valid_until_ms?: number | null;
}

/** Read-only diagnostics from this lens's verified projection generation. */
interface ProjectionReadStatus {
  projection_recovery?: "recompute_required";
  basis_unavailable?: ProjectionBasisSummary;
  transcript_coverage?: "behind_transcript";
}

export interface MaterializedNotes extends ProjectionReadStatus {
  schema_version: number;
  session_id: string;
  last_sequence: number;
  notes: MaterializedNote[];
}

export interface MaterializedGraphNode {
  id: string;
  name: string;
  entity_type: string;
  description?: string | null;
  confidence: number;
  valid_from_ms: number;
  valid_until_ms?: number | null;
  updated_by_sequence: number;
  updated_at_ms: number;
  basis: unknown;
  provenance: unknown;
  /** The speaker this node stands for (#735); absent when untied. */
  speaker_origin?: ClusterRef | null;
}

export interface MaterializedGraphEdge {
  id: string;
  source: string;
  target: string;
  relation_type: string;
  label?: string | null;
  weight: number;
  confidence: number;
  valid_from_ms: number;
  valid_until_ms?: number | null;
  updated_by_sequence: number;
  updated_at_ms: number;
  basis: unknown;
  provenance: unknown;
}

export interface MaterializedGraph extends ProjectionReadStatus {
  schema_version: number;
  session_id: string;
  last_sequence: number;
  nodes: MaterializedGraphNode[];
  edges: MaterializedGraphEdge[];
  /**
   * Raw model-supplied node id -> the id it was ACTUALLY persisted under,
   * for every redirection ever observed across this graph's whole history
   * (audio-graph-e700 replay-compatibility fix; mirrors
   * `MaterializedGraph::id_aliases` in the Rust backend). Optional/omitted
   * when empty (the Rust side skips serializing an empty map), so treat a
   * missing key the same as `{}`.
   */
  id_aliases?: Record<string, string>;
}

export type PromotionSourceObjectType =
  | "materialized_note"
  | "graph_node_fact"
  | "graph_edge_fact"
  | "live_assist_card"
  | "transcript_span";

export type PromotionStatus =
  | "draft"
  | "redaction_required"
  | "ready_to_promote"
  | "rejected"
  | "queued"
  | "validated"
  | "blocked_by_stale_source"
  | "blocked_by_redaction"
  | "approved_local"
  | "queued_sync"
  | "synced"
  | "failed"
  | "revoked";

export type OrgKnowledgeKind =
  | "note"
  | "graph_fact"
  | "live_card"
  | "decision"
  | "commitment"
  | "question"
  | "risk";

export type OrgKnowledgeState =
  | "active"
  | "superseded"
  | "retracted"
  | "deleted"
  | "retention_expired"
  | "purge_pending"
  | "purged";

export type PromotionConflictState =
  | "none"
  | "remote_newer"
  | "local_redaction_changed"
  | "source_superseded"
  | "acl_conflict"
  | "retention_conflict"
  | "tombstone_conflict"
  | "manual_resolution_required";

export type PromotionSyncTargetKind =
  | "surrealdb_remote"
  | "api_server"
  | "file_export"
  | "disabled";

export type PromotionSyncStatus =
  | "not_configured"
  | "not_synced"
  | "queued"
  | "sync_pending"
  | "in_flight"
  | "syncing"
  | "synced"
  | "conflict"
  | "permission_denied"
  | "redaction_required"
  | "retryable_error"
  | "permanent_error"
  | "auth_required"
  | "failed"
  | "revoked";

export type AclVisibility =
  | "private"
  | "workspace"
  | "org"
  | "principals"
  | "public_link";

export type AclInheritanceMode =
  | "none"
  | "workspace_default"
  | "collection_default"
  | "narrower_of_source_and_target";

export type RetentionCategory =
  | "personal_note"
  | "meeting_memory"
  | "org_knowledge"
  | "regulated"
  | "ephemeral";

export type DeleteBehavior =
  | "tombstone"
  | "retract_remote"
  | "purge_local_and_remote"
  | "preserve_approved_snapshot";

export interface PromotionActor {
  actor_user_id: string;
  actor_local_profile_id?: string | null;
  actor_device_id: string;
  delegated_service_id?: string | null;
}

export interface PromotionTarget {
  source_workspace_id?: string | null;
  target_org_id: string;
  target_workspace_id: string;
  target_collection_id?: string | null;
}

export interface PromotionSourceProvenance {
  asr_provider?: string | null;
  source_id?: string | null;
  speaker_ids: string[];
  span_revisions: unknown[];
  llm?: unknown | null;
  confidence?: number | null;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface PromotionSourceReference {
  source_object_type: PromotionSourceObjectType;
  source_object_id: string;
  source_object_version: string;
  source_session_id: string;
  source_span_ids: string[];
  source_projection_sequence?: number | null;
  source_basis_hash: string;
  source_hash: string;
  source_basis: unknown;
  source_provenance: PromotionSourceProvenance;
}

export interface RedactionDiffEntry {
  field: string;
  reason: string;
  before_hash: string;
  after_hash: string;
}

export interface PromotionRedactionSummary {
  redaction_policy_id: string;
  redaction_policy_version: string;
  redaction_snapshot_hash: string;
  redaction_diff: RedactionDiffEntry[];
  redacted_fields: string[];
  manual_redaction_overrides: string[];
}

export interface ApprovedOrgPayload {
  kind: OrgKnowledgeKind;
  title?: string | null;
  body?: string | null;
  fields: Record<string, unknown>;
  approved_payload_hash: string;
}

export interface PromotionAcl {
  acl_policy_id: string;
  acl_visibility: AclVisibility;
  acl_principals: string[];
  acl_inheritance_mode: AclInheritanceMode;
}

export interface PromotionRetention {
  retention_policy_id: string;
  retention_legal_basis: string;
  retention_category: RetentionCategory;
  expires_at_ms?: number | null;
  delete_behavior: DeleteBehavior;
}

export interface PromotionLineage {
  parent_promotion_id?: string | null;
  supersedes_promotion_id?: string | null;
  conflict_group_id?: string | null;
}

export interface PromotionSyncSnapshot {
  target_kind: PromotionSyncTargetKind;
  sync_target_id?: string | null;
  status: PromotionSyncStatus;
  remote_id?: string | null;
  remote_revision?: string | null;
  remote_etag?: string | null;
  sync_error_code?: string | null;
  sync_error_message_redacted?: string | null;
}

export interface PromotionEvent {
  id: string;
  schema_version: number;
  created_at_ms: number;
  actor: PromotionActor;
  target: PromotionTarget;
  source: PromotionSourceReference;
  redaction: PromotionRedactionSummary;
  reviewer_user_id: string;
  approved_payload_hash: string;
  payload_snapshot: ApprovedOrgPayload;
  acl: PromotionAcl;
  retention: PromotionRetention;
  sync: PromotionSyncSnapshot;
  lineage: PromotionLineage;
  conflict_state: PromotionConflictState;
  requested_at_ms: number;
  approved_at_ms?: number | null;
  status: PromotionStatus;
}

export interface RedactionSnapshot {
  id: string;
  schema_version: number;
  promotion_event_id: string;
  source_object_type: PromotionSourceObjectType;
  source_object_id: string;
  policy_id: string;
  policy_version: string;
  redacted_fields: string[];
  removed_span_ids: string[];
  speaker_alias_map: Record<string, string>;
  entity_alias_map: Record<string, string>;
  manual_overrides: string[];
  payload_before_hash: string;
  payload_after_hash: string;
  approved_payload_hash: string;
  reviewed_by_user_id: string;
  reviewed_at_ms: number;
}

export interface OrgKnowledgeItem {
  id: string;
  schema_version: number;
  org_id: string;
  workspace_id: string;
  kind: OrgKnowledgeKind;
  current_revision_id: string;
  revision_number: number;
  title?: string | null;
  body?: string | null;
  tags: string[];
  content_hash: string;
  redacted_payload: ApprovedOrgPayload;
  graph_subject_id?: string | null;
  graph_object_id?: string | null;
  relation_type?: string | null;
  confidence?: number | null;
  source_promotion_event_id: string;
  promotion_event_ids: string[];
  source_local_object_fingerprint: string;
  source_session_fingerprint: string;
  provenance_summary: string;
  full_provenance_pointer: string;
  acl: PromotionAcl;
  retention: PromotionRetention;
  created_by_user_id: string;
  created_at_ms: number;
  updated_at_ms: number;
  valid_from_ms: number;
  valid_until_ms?: number | null;
  deleted_at_ms?: number | null;
  delete_reason?: string | null;
  state: OrgKnowledgeState;
  conflict_state: PromotionConflictState;
  sync_state: PromotionSyncSnapshot;
  remote_revision?: string | null;
}

export interface PromotionSyncState {
  promotion_event_id: string;
  target_kind: PromotionSyncTargetKind;
  remote_id?: string | null;
  remote_revision?: string | null;
  remote_etag?: string | null;
  queued_at_ms?: number | null;
  last_attempt_at_ms?: number | null;
  last_success_at_ms?: number | null;
  retry_count: number;
  status: PromotionSyncStatus;
  last_error_code?: string | null;
  last_error_message_redacted?: string | null;
}

export type ProjectionStalenessCode =
  | "non_tail_span_inserted"
  | "missing_current_span"
  | "unknown_basis_span"
  | "stale_span_revision"
  | "transcript_hash_mismatch"
  | "covered_span_count_mismatch"
  | "covered_span_order_mismatch"
  | "diarization_basis_unavailable"
  | "missing_current_diarization_span"
  | "unknown_diarization_basis_span"
  | "stale_diarization_span_revision"
  | "summary_window_mismatch";

export interface ProjectionSchedulerMetrics {
  jobs_started: number;
  completed_jobs: number;
  failed_jobs: number;
  generation_failures: number;
  coalesced_updates: number;
  coalesced_span_count: number;
  stale_discards: number;
  /**
   * Sum = stale_discards + explicit refusals whose scheduler recheck was not
   * Revised (excluding superseded completions, which neither count nor log).
   * covered_span_count_mismatch is ambiguous: it also absorbs an insertion
   * or a revision in the compacted prefix. Report it separately from either.
   * phase=scheduler_completion_recheck can be logged for an already applied
   * and saved patch; the repair still runs, so generation is paid twice.
   */
  stale_discards_by_code?: Partial<Record<ProjectionStalenessCode, number>>;
  repair_jobs_started: number;
  follow_up_jobs_started: number;
  accepted_patches: number;
  apply_failures: number;
  tokens_used: number;
  last_job_lag_ms: number;
  max_job_lag_ms: number;
  last_generation_latency_ms: number;
  max_generation_latency_ms: number;
  last_apply_latency_ms: number;
  max_apply_latency_ms: number;
}

export type ProjectionTtftEstimateSource =
  | "default"
  | "configured"
  | "observed_generation";

export interface ProjectionSchedulerTelemetry {
  kind: ProjectionKind;
  ttft_estimate_ms: number;
  ttft_estimate_source: ProjectionTtftEstimateSource;
  in_flight_job_id?: string | null;
  in_flight_age_ms: number;
  in_flight_span_count: number;
  pending_span_count: number;
  /**
   * Queue-onset timestamp (unix millis): stamped the first time this lane's
   * basis goes pending, cleared on a successful completion. `null` means the
   * lane is idle. Spans retries/follow-ups/repairs, so it reflects how long
   * the lane has had *any* unresolved work, not just the in-flight job's age.
   */
  oldest_pending_since_ms?: number | null;
  /**
   * Age (ms) derived from `oldest_pending_since_ms` at the moment the
   * backend produced this snapshot. Render this directly — never subtract
   * `Date.now()` from `oldest_pending_since_ms`: this snapshot is fetched
   * once and can be re-rendered long after the lane drained, at which point
   * a live-clock subtraction grows forever against a since-timestamp the
   * backend already cleared. `null` iff `oldest_pending_since_ms` is
   * `null`.
   */
  oldest_pending_age_ms?: number | null;
  failed_attempts: number;
  metrics: ProjectionSchedulerMetrics;
}

export interface ProjectionSchedulersTelemetry {
  notes: ProjectionSchedulerTelemetry;
  graph: ProjectionSchedulerTelemetry;
}

export interface ProjectionMaterializedStatus {
  notes_last_sequence: number;
  note_count: number;
  graph_last_sequence: number;
  graph_node_count: number;
  graph_edge_count: number;
}

/** Non-secret runtime diagnostics from `get_projection_runtime_status_cmd`. */
export interface ProjectionRuntimeStatus {
  session_id: string;
  ledger_session_id: string;
  materialized_session_id: string;
  accepted_transcript_event_count: number;
  transcript_span_count: number;
  latest_asr_event_age_ms?: number | null;
  projection_event_writer_available: boolean;
  schedulers: ProjectionSchedulersTelemetry;
  materialized: ProjectionMaterializedStatus;
}

export type ProjectionReplayArtifactStatus =
  | "missing"
  | "current"
  | "stale"
  | "ahead";

export interface ProjectionReplayArtifactReport {
  present: boolean;
  status: ProjectionReplayArtifactStatus;
  stored_last_sequence: number;
  replayed_last_sequence: number;
  stored_item_count: number;
  replayed_item_count: number;
}

export interface ProjectionReplayEvaluationMetrics {
  note_operation_count: number;
  graph_operation_count: number;
  graph_retcon_operation_count: number;
  correction_patch_count: number;
  stale_discard_count: number;
  invalidated_graph_node_count: number;
  invalidated_graph_edge_count: number;
  active_graph_node_count: number;
  active_graph_edge_count: number;
  duplicate_active_node_key_count: number;
  duplicate_active_edge_key_count: number;
}

export interface ProjectionReplayKindLatencyMetrics {
  patch_count: number;
  measured_patch_count: number;
  missing_basis_timestamp_count: number;
  total_basis_to_patch_lag_ms: number;
  max_basis_to_patch_lag_ms: number;
  capture_asr: ProjectionReplayStageLatencyMetrics;
  asr_to_queue: ProjectionReplayStageLatencyMetrics;
  projection_queue: ProjectionReplayStageLatencyMetrics;
  generation: ProjectionReplayStageLatencyMetrics;
  apply: ProjectionReplayStageLatencyMetrics;
}

export interface ProjectionReplayStageLatencyMetrics {
  measured_count: number;
  total_ms: number;
  max_ms: number;
}

export interface ProjectionReplayLatencyMetrics
  extends ProjectionReplayKindLatencyMetrics {
  notes: ProjectionReplayKindLatencyMetrics;
  graph: ProjectionReplayKindLatencyMetrics;
}

/** Inclusive canonical projection positions. Later individually verified frames
 * are evidence only and cannot be applied across the missing basis. */
export interface ProjectionBasisSummary {
  first_sequence: number;
  last_sequence: number;
  /** Only the cited source bases verify. These patches were withheld from replay. */
  verified_sequences?: number[];
}

export interface ProjectionBasisUnavailable {
  first_sequence: number;
  last_sequence: number;
  /** Source-basis evidence only. The operations have not been applied. */
  verified_frames?: {
    sequence: number;
    basis_heads: Record<
      string,
      { sequence: number; event_id: string; record_hash: string }
    >;
    patch: ProjectionPatch;
  }[];
}

/** Non-secret replay parity report from `get_projection_replay_report_cmd`. */
export interface ProjectionReplayReport {
  basis_unavailable?: ProjectionBasisSummary;
  session_id: string;
  transcript_event_count: number;
  transcript_replay_error?: string | null;
  transcript_span_count: number;
  projection_event_count: number;
  projection_checked_patch_count: number;
  projection_invalid_basis_count: number;
  projection_replay_error?: string | null;
  replayed: ProjectionMaterializedStatus;
  notes_artifact: ProjectionReplayArtifactReport;
  graph_artifact: ProjectionReplayArtifactReport;
  evaluation: ProjectionReplayEvaluationMetrics;
  latency: ProjectionReplayLatencyMetrics;
}

/**
 * Transcript-lens payload returned when loading a past session. Notes,
 * `materialized_graph`, and the raw `projection_events` log used to be
 * bundled in here too — that bundle, materialized 3x on the synchronous main
 * thread, is what field round 5 traced to a silent renderer-OOM/allocator-
 * abort on a 208MB legacy session (seed audio-graph-4fa5). Those three
 * artifacts now have their own commands (`load_session_notes_artifacts_cmd`
 * → {@link SessionNotesArtifacts}, `load_session_graph_artifact_cmd`), each
 * fetched only once its own lens activates — genuinely deferred for the
 * Graph lens, but the Notes lens is `SessionsBrowser`'s default-active one,
 * so in practice its fetch fires immediately after most session opens too.
 * The byte ceiling (deliverable b), not lens-gating, is what actually
 * protects the Notes-lens artifacts; only the materialized graph is
 * genuinely deferred by lens activation.
 */
export interface LoadedSession {
  transcript: TranscriptSegment[];
  graph: GraphSnapshot;
  transcript_events: TranscriptEvent[];
  /**
   * Durable diarization span revisions from the session's speaker log. Feeding
   * these into `diarizationSpanRevisions` lets `joinSpeakerTimelineToTranscript`
   * resolve trusted latest-wins speaker attribution on a loaded session instead
   * of falling back to the untrusted inline ASR labels (audio-graph-0b33).
   * Missing log arrives as an empty array.
   */
  diarization_events?: DiarizationSpanRevisionEvent[];
  live_assist_cards?: LiveAssistCardRecord[];
}

/**
 * Notes-lens artifacts for a past session (seed audio-graph-4fa5 deliverable
 * a), returned by `load_session_notes_artifacts_cmd`: the materialized notes
 * `NotesPanel` renders plus the raw projection-patch log it derives
 * `noteRevisionCounts` from. Fetched only when the Notes lens activates.
 */
export interface SessionNotesArtifacts {
  speaker_labels?: Record<string, string>;
  /** Shared replay revision and count-only diagnostics for speaker_labels. */
  speaker_revision?: number;
  speaker_resolve_stats?: {
    spans_visited: number;
    anchors_resolved: number;
    resolved: number;
    no_winner: number;
    moved: number;
    divided: number;
    unconfirmed: number;
    bad_label: number;
  };
  basis_unavailable?: ProjectionBasisUnavailable;
  notes: MaterializedNotes | null;
  projection_events: ProjectionPatch[];
}

/**
 * Status of a lens-gated heavy-artifact fetch (seed audio-graph-4fa5
 * deliverables a/b) — the Notes and Graph lenses in `SessionsBrowser` each
 * carry one of these.
 *
 * `idle`: no session loaded, or this lens has never activated for the
 * current session. `refused`: the backend's per-artifact byte ceiling
 * rejected the artifact — `artifactClass`/`sizeBytes`/`ceilingBytes` mirror
 * `AppErrorPayload`'s `artifact_too_large` variant verbatim (see
 * `artifactTooLargeDetails` in `utils/errorToMessage`), rendered as a plain
 * notice rather than a blank panel or a crash.
 */
export type SessionLensArtifactStatus =
  | { type: "idle" }
  | { type: "loading" }
  | { type: "ready" }
  | {
      type: "refused";
      artifactClass: string;
      sizeBytes: number;
      ceilingBytes: number;
    }
  | { type: "error"; message: string };

/**
 * Self-contained version-1 snapshot of the portable core session artifacts,
 * returned by the `export_session_bundle` command. Mirrors the Rust
 * `commands::SessionExportBundle`. Missing artifacts arrive as empty arrays /
 * `null`, so an old transcript-only session still exports cleanly. Usage,
 * scheduler, live-assist audit, and movement-ledger parity remain part of the
 * ADR-0027 typed-manifest migration.
 */
export interface SessionExportBundle {
  notes_display?: { id: string; title: string; body: string }[];
  basis_unavailable?: ProjectionBasisUnavailable;
  projection_notice?: { en: string; pt: string };
  /** Bundle schema version; bump when the bundle shape changes. */
  schema_version: number;
  session_id: string;
  metadata?: SessionMetadata | null;
  transcript: TranscriptSegment[];
  transcript_events: TranscriptEvent[];
  diarization_events: DiarizationSpanRevisionEvent[];
  projection_events: ProjectionPatch[];
  notes?: MaterializedNotes | null;
  materialized_graph?: MaterializedGraph | null;
  graph?: GraphSnapshot | null;
}

/**
 * Per-session token usage record returned by `get_session_usage` /
 * `get_current_session_usage`. Matches Rust `sessions::usage::SessionUsage`
 * (snake_case preserved by serde).
 */
export interface SessionUsage {
  session_id: string;
  prompt: number;
  response: number;
  cached: number;
  thoughts: number;
  tool_use: number;
  total: number;
  turns: number;
  llm_total: number;
  llm_turns: number;
  /** Unix millis of the last update; `0` means never updated. */
  updated_at: number;
}

/**
 * Aggregate token usage across every `~/.audiograph/usage/*.json` file.
 * Returned by the `get_lifetime_usage` command. Has no `session_id` — it's
 * a sum. `sessions` counts how many session files contributed.
 */
export interface LifetimeUsage {
  prompt: number;
  response: number;
  cached: number;
  thoughts: number;
  tool_use: number;
  total: number;
  turns: number;
  llm_total: number;
  llm_turns: number;
  sessions: number;
}

// ---------------------------------------------------------------------------
// Structured error payloads (matches Rust AppError enum)
// ---------------------------------------------------------------------------

/**
 * Structured error payload emitted by commands that return `Result<T, AppError>`.
 *
 * Shape: `{ code: "<snake_case>", message: <variant-specific-payload> }`.
 * Unit variants (e.g. `aws_credential_expired`) omit the `message` key
 * entirely — serde's internally-tagged enum does not emit `null` for empty
 * content. The `message` field is therefore `null | undefined` for those.
 *
 * Fallible commands should reject with this shape. Legacy string errors are
 * wrapped by the Rust command boundary as `{ code: "unknown", message }`, and
 * `errorToMessage` still falls back to `String(e)` for any older bare-string
 * rejection that reaches the UI.
 */
export type AppErrorPayload =
  | { code: "io"; message: string }
  | { code: "credential_missing"; message: { key: string } }
  | { code: "aws_credential_expired"; message?: null }
  | { code: "aws_region_invalid"; message: { region: string } }
  | { code: "gemini_rate_limited"; message?: null }
  | { code: "model_not_found"; message: { name: string } }
  | {
      code: "provider_unavailable";
      message: { provider: string; required_feature: string };
    }
  | {
      code: "provider_deferred";
      message: { provider_id: string; display_name: string };
    }
  | {
      code: "privacy_policy_blocked";
      message: {
        mode: string;
        action: string;
        provider: string;
        data_classes: string[];
        reason: string;
      };
    }
  | { code: "session_invalid"; message: { reason: string } }
  | { code: "network_timeout"; message: { service: string } }
  | {
      code: "artifact_too_large";
      message: {
        artifact_class: string;
        size_bytes: number;
        ceiling_bytes: number;
      };
    }
  | {
      /**
       * A session artifact was being written for longer than the read waits
       * (#644). Nothing is wrong with it: read again. A caller that samples
       * treats this as no sample, never as an empty artifact.
       */
      code: "session_artifact_busy";
      message: { artifact_class: SessionArtifactClass };
    }
  | {
      /** A session artifact could not be read; reading again will not help. */
      code: "session_artifact_unreadable";
      message: {
        artifact_class: SessionArtifactClass;
        reason: "io" | "invalid_content";
      };
    }
  | {
      code: "capture_start_failed";
      message: {
        reason: CaptureFailureReason;
        source_index: number | null;
        sources: CaptureSourceOutcome[];
        /** The backend's state after refusing the start. */
        snapshot: PipelineStatus;
      };
    }
  | {
      code: "capture_stop_failed";
      /** Cleanup did not finish; whether capture still runs is the snapshot's. */
      message: { snapshot: PipelineStatus };
    }
  | {
      code: "transcription_refused";
      message: {
        reason: TranscriptionRefusalReason;
        snapshot: PipelineStatus;
      };
    }
  | {
      /**
       * An ordered command the backend did not execute (#141): its epoch is
       * not the current attachment (`stale_attachment`: another window
       * attached since), or a newer command of the same attachment already
       * ran (`out_of_order`).
       */
      code: "stale_command";
      message: { reason: StaleCommandReason; snapshot: PipelineStatus };
    }
  | { code: "capture_attach_superseded"; message?: null }
  | { code: "speaker_session_changed"; message?: null }
  | { code: "speaker_cluster_unknown"; message?: null }
  | { code: "speaker_not_linked"; message?: null }
  | { code: "speaker_edit_not_saved"; message?: null }
  | { code: "speaker_edit_outcome_unknown"; message?: null }
  | { code: "speaker_invalid_name"; message?: null }
  | { code: "speaker_self_name_missing"; message?: null }
  | { code: "speaker_state_unavailable"; message?: null }
  | { code: "unknown"; message: string };

/** The files behind the Notes and Graph lenses, as their read errors name them. */
export type SessionArtifactClass =
  | "session_inventory"
  | "materialized_graph"
  | "materialized_notes"
  | "projection_events"
  | "transcript_events"
  | "diarization_events";

/** Closed reason `start_transcribe` refused a capture. */
export type TranscriptionRefusalReason =
  | "capture_not_running"
  | "capture_lost"
  | "start_failed";

/** Closed reason an ordered command was not executed. */
export type StaleCommandReason = "stale_attachment" | "out_of_order";

/** Closed reason a capture start failed (`audio::capture::CaptureFailureReason`). */
export const CAPTURE_FAILURE_REASONS = [
  "invalid_source",
  "permission_denied",
  "device_unavailable",
  "unsupported",
  "backend_unavailable",
  "startup_timeout",
  "worker_exited",
  "cancelled",
  "still_preparing",
  "already_running",
  "previous_capture_stopping",
  "previous_capture_reconciling",
] as const;
export type CaptureFailureReason = (typeof CAPTURE_FAILURE_REASONS)[number];

/** What became of one requested source when a capture start failed. */
export type CaptureSourceOutcome =
  | { status: "rolled_back" }
  | { status: "failed"; reason: CaptureFailureReason }
  | { status: "not_attempted" };

/**
 * Identity of one capture start: the epoch `capture_attach` issued this
 * renderer, and the renderer's sequence number for the start within it.
 * Ordered epoch first, then sequence.
 */
export interface CaptureId {
  epoch: number;
  seq: number;
}

/**
 * Identity of one ordered command (#141): the epoch of this realm's
 * attachment, and the next number of the one counter every ordered command
 * of that attachment shares, from 1 after each attach. The backend executes
 * a command only if it is newer than every command it has executed from
 * that attachment, and recognizes a repeated delivery of the latest one. A
 * Stop is the one exception to that order: delivered after a later command
 * ran (Stop 1 after Start 2), it is still executed, and ends what commands
 * before it started (captures at or below its id), never what a later one
 * started. A start's command id is its capture id.
 */
export type CommandId = CaptureId;

/**
 * Where the backend's capture is: `pending` from registration until its
 * sources commit, `running` while it owns them, `stopping` while it (or the
 * pending start) is torn down, `idle` when nothing is registered or owned.
 */
export type CapturePhase = "pending" | "running" | "stopping" | "idle";

/** What a start (of capture or of transcription) did. */
export type StartOutcome = "started" | "repeated";

/** What a stop (of capture or of transcription) did. */
export type StopOutcome = "stopped" | "not_running";

/** A capture command's reply: its outcome and the snapshot after its effect. */
export interface CaptureCommandReply<O extends StartOutcome | StopOutcome> {
  outcome: O;
  snapshot: PipelineStatus;
}

/** `capture_attach`'s reply: this renderer's epoch and the current snapshot. */
export interface CaptureAttachment {
  epoch: number;
  snapshot: PipelineStatus;
}

/**
 * Canonical list of credential keys accepted by the `save_credential` and
 * `delete_credential` Tauri commands, plus the non-secret credential presence
 * read path. Plaintext loadback is internal/test-only; normal UI flows should
 * use provider readiness and credential presence instead.
 *
 * IMPORTANT: this list must stay in sync with the Rust constant
 * `ALLOWED_CREDENTIAL_KEYS` in `src-tauri/src/credentials/mod.rs`. There
 * is no runtime cross-check — this is a convention only. If you add or
 * remove a credential field, update both places.
 */
export const ALLOWED_CREDENTIAL_KEYS: readonly string[] = [
  "openai_api_key",
  "cerebras_api_key",
  "sambanova_api_key",
  "openrouter_api_key",
  "groq_api_key",
  "together_api_key",
  "fireworks_api_key",
  "typesafe_api_key",
  "cloudflare_workers_ai_token",
  "deepgram_api_key",
  "assemblyai_api_key",
  "soniox_api_key",
  "gladia_api_key",
  "speechmatics_api_key",
  "elevenlabs_api_key",
  "revai_api_key",
  "azure_speech_key",
  "gemini_api_key",
  "google_service_account_path",
  "aws_access_key",
  "aws_secret_key",
  "aws_session_token",
  "aws_profile",
  "aws_region",
];

/** Credential store for sensitive API keys. */
export interface CredentialStore {
  openai_api_key?: string;
  cerebras_api_key?: string;
  sambanova_api_key?: string;
  openrouter_api_key?: string;
  groq_api_key?: string;
  together_api_key?: string;
  fireworks_api_key?: string;
  typesafe_api_key?: string;
  cloudflare_workers_ai_token?: string;
  deepgram_api_key?: string;
  assemblyai_api_key?: string;
  soniox_api_key?: string;
  gladia_api_key?: string;
  speechmatics_api_key?: string;
  elevenlabs_api_key?: string;
  revai_api_key?: string;
  azure_speech_key?: string;
  gemini_api_key?: string;
  google_service_account_path?: string;
  aws_access_key?: string;
  aws_secret_key?: string;
  aws_session_token?: string;
  aws_profile?: string;
  aws_region?: string;
}

/** Non-secret credential readiness returned by `load_credential_presence_cmd`. */
export interface CredentialPresence {
  key: string;
  present: boolean;
  source: "credentials_yaml" | "missing" | string;
}

/** A committed credential can carry a nonfatal cleanup or refresh diagnostic. */
export type SaveCredentialOutcome =
  | "saved"
  | "skipped_empty"
  | { saved_with_warning: RuntimeDiagnostic };

// ---------------------------------------------------------------------------
// Chat types
// ---------------------------------------------------------------------------

export interface ChatMessage {
  role: "user" | "assistant" | "system";
  content: string;
}

/**
 * A chat bubble. `failure` marks a failed turn: `content` is then partial
 * model output (possibly empty). The backend recorded no turn for it, so it
 * is never sent back to a provider. `turnId` is set only on a reply still
 * in flight, so its stream updates that bubble and no other.
 */
export interface ChatThreadMessage extends ChatMessage {
  failure?: RuntimeDiagnostic;
  turnId?: string;
}

export interface ChatResponse {
  message: ChatMessage;
  tokens_used: number;
}

/**
 * Streaming-chat token-delta payload (plan A3 / ADR-0006).
 *
 * Delivered as the `delta` frame of the {@link ChatStreamEvent} channel that
 * `start_streaming_chat` streams over (audio-graph-1534 — the per-token hot
 * path moved off `AppHandle::emit`). `request_id` correlates back to the call
 * that started the stream so the store can route deltas onto the right
 * assistant placeholder. Stays the internal store-action shape consumed by
 * `appendChatTokenDelta`.
 */
export interface ChatTokenDeltaEvent {
  request_id: string;
  delta: string;
  finish_reason?: string;
}

/**
 * Streaming-chat terminal payload for a completed or cancelled stream.
 * Delivered as the `done` frame of the {@link ChatStreamEvent} channel at
 * most once per request. `finish_reason`:
 *   - `"stop"` / `"length"` / `"content_filter"` etc. — normal LLM stop.
 *   - `"cancelled"`                                  — user pressed stop.
 * A failed stream ends with a `failed` frame instead
 * ({@link ChatStreamFailedEvent}).
 * Stays the internal store-action shape consumed by `finalizeChatStream`.
 */
export interface ChatTokenDoneEvent {
  request_id: string;
  full_text: string;
  finish_reason: string;
  usage?: {
    prompt_tokens?: number;
    completion_tokens?: number;
    total_tokens?: number;
  };
}

/**
 * Terminal payload of a failed stream, the `failed` frame of the
 * {@link ChatStreamEvent} channel. `full_text` is model output produced
 * before the failure, for display only. `diagnostic` is untrusted wire data:
 * render it only through `runtimeDiagnosticPresentation`, which fails closed.
 */
export interface ChatStreamFailedEvent {
  request_id: string;
  full_text: string;
  diagnostic: unknown;
}

/**
 * Discriminated wire event for the streaming-chat `tauri::ipc::Channel`
 * (audio-graph-1534). Mirrors the Rust `ChatStreamFrame` enum
 * (`#[serde(tag = "event", content = "data")]`): a single `channel.onmessage`
 * handler in the store routes the `delta` frame into `appendChatTokenDelta`,
 * the `done` frame into `finalizeChatStream`, and the `failed` frame into
 * `finalizeChatStreamFailure`. Every stream ends with one `done` or `failed`.
 */
export type ChatStreamEvent =
  | { event: "delta"; data: ChatTokenDeltaEvent }
  | { event: "done"; data: ChatTokenDoneEvent }
  | { event: "failed"; data: ChatStreamFailedEvent };

/** Emitted after provider-reported chat/LLM token usage is persisted. */
export interface LlmUsageUpdateEvent {
  session_id: string;
  total_tokens: number;
  session_llm_total: number;
  session_llm_turns: number;
}

// ---------------------------------------------------------------------------
// Notifications (ADR-0011)
// ---------------------------------------------------------------------------

export type NotificationSeverity = "info" | "success" | "warning" | "error";

/** A transient (or sticky) user-facing notification rendered by the
 *  unified <Notifications> host. */
export interface AppNotification {
  id: string;
  severity: NotificationSeverity;
  message: string;
  /** When true, the notification stays until dismissed (no auto-timeout).
   *  Defaults to false (auto-dismiss). */
  sticky?: boolean;
  /** Optional inline action (e.g. "Open Settings", "Retry"). */
  action?: { label: string; onClick: () => void };
  createdAt: number;
}

/** Options accepted by `notify()`. `id` and `createdAt` are assigned by the
 *  store if omitted. */
export interface NotifyOptions {
  severity?: NotificationSeverity;
  message: string;
  sticky?: boolean;
  action?: { label: string; onClick: () => void };
  id?: string;
}

/**
 * External address for a spot inside the Settings modal — settings T1 (seed
 * audio-graph-2b9a). `fieldId` is a DOM id inside `tab`'s panel;
 * `activate` mirrors `focusSettingsField`'s own flag (click a button target
 * before focusing it, e.g. "Add key" discloses a credential input). No
 * mutation member on purpose — see `openSettings`'s doc comment below.
 */
export interface SettingsRoute {
  tab: SettingsTab;
  fieldId?: string;
  activate?: boolean;
}

// ---------------------------------------------------------------------------
// Store type
// ---------------------------------------------------------------------------

/** Shape of the Zustand audio-graph store. */
export interface AudioGraphStore {
  // ── Shell navigation (SHELL-R1/R4, ADR-0046) ────────────────────────────
  // One typed nav object, store-owned so R2's `stopCapture` (a store action)
  // can route to it — see `store/shellNav.ts` for the full rationale.
  // SHELL-R4 collapsed the shell to the two ADR-0046 destinations, so
  // `setWorkspaceView` now takes `ShellDest` directly (the legacy
  // during/after/analysis derivation is retired outright).
  nav: ShellNav;
  setWorkspaceView: (view: ShellDest) => void;
  setNavDest: (dest: ShellDest) => void;
  setNavSessionId: (sessionId: string | null) => void;
  setNavLens: (lens: SessionLens) => void;

  // Audio sources
  audioSources: AudioSourceInfo[];
  selectedSourceIds: SourceId[];
  setAudioSources: (sources: AudioSourceInfo[]) => void;
  toggleSourceId: (id: SourceId) => void;
  removeSelectedSourceIds: (ids: SourceId[]) => void;
  clearSelectedSources: () => void;
  fetchSources: () => Promise<void>;
  sourceRecoveryIntent: SourceRecoveryIntent | null;
  requestSourceRecovery: (
    intent: Omit<SourceRecoveryIntent, "id" | "requestedAt">,
  ) => void;
  clearSourceRecoveryIntent: () => void;

  // Processes
  processes: ProcessInfo[];
  searchFilter: string;
  fetchProcesses: () => Promise<void>;
  setSearchFilter: (filter: string) => void;

  // Transcript
  samplePreviewActive: boolean;
  transcriptSegments: TranscriptSegment[];
  asrPartial: AsrPartialEvent | null;
  asrSpanRevisions: AsrSpanRevisionEvent[];
  diarizationSpanRevisions: DiarizationSpanRevisionEvent[];
  observedSpeakerRestarts: {
    sessionId: string;
    rows: ReadonlySet<string>;
  } | null;
  hiddenSpeakerRestarts: {
    sessionId: string;
    sources: ReadonlyMap<string, number>;
  } | null;
  /**
   * Ordered, speaker-attributed session seek-timeline (audio-graph-3b3f /
   * ADR-0026 §4.1) for the currently-viewed loaded session, or `null` when no
   * session is loaded / it has not been folded yet. Fed by the backend
   * `build_session_timeline_cmd` fold (a *loaded* session has no diarization
   * revisions in the store, so a frontend-only selector would fall back to
   * untrusted inline ASR labels — the fold reads `SpeakerTimeline` directly).
   */
  sessionTimeline: TimelineEntry[] | null;
  /**
   * Total entries the backend fold produced BEFORE the `limit` tail-cap
   * (fix-round finding for seed audio-graph-4fa5 deliverable e): `limit` is
   * `TRANSCRIPT_WINDOW_SIZE`, the same constant `SeekTimeline`'s own
   * `MAX_BLOCKS` renders, so `sessionTimeline.length` alone can never again
   * exceed what's shown — this field is what lets the "showing the last N
   * of TOTAL" notice fire for a session whose fold produced more than the
   * cap. `null` when no session is loaded / not yet folded; matches
   * `sessionTimeline.length` (not `total_count`) for the sample-preview's
   * synthesized timeline, which is never truncated.
   */
  sessionTimelineTotalCount: number | null;
  /** True while `loadSessionTimeline` is in flight. */
  sessionTimelineLoading: boolean;
  /** Cross-component transcript-seek request from the After seek-timeline. */
  transcriptSeekTarget: TranscriptSeekTarget | null;
  /**
   * Cross-component graph-edge focus request from the After seek-timeline's
   * "→N" related-edges badge (audio-graph-a2a7). `null` when no edges are
   * focused; the `KnowledgeGraphViewer` emphasizes the matching links and dims
   * the rest.
   */
  graphEdgeFocus: GraphEdgeFocus | null;
  sessionTranscriptEvents: TranscriptEvent[];
  sessionProjectionEvents: ProjectionPatch[];
  materializedNotes: MaterializedNotes | null;
  noteSpeakerLabels: {
    sessionId: string;
    speakerRevision: number;
    labels: Record<string, string>;
  } | null;
  setNoteSpeakerLabels: (event: NoteSpeakerLabelsEvent) => void;
  materializedProjectionGraph: MaterializedGraph | null;
  /** Status of the Notes lens's own artifact fetch (seed audio-graph-4fa5
   * deliverable a) — see {@link SessionLensArtifactStatus}. */
  notesLensStatus: SessionLensArtifactStatus;
  /** Status of the Graph lens's own artifact fetch (seed audio-graph-4fa5
   * deliverable a) — see {@link SessionLensArtifactStatus}. */
  graphLensStatus: SessionLensArtifactStatus;
  turnEvents: TurnLifecycleEvent[];
  agentStatus: AgentStatusEvent | null;
  agentProposals: AgentProposalEvent[];
  liveAssistCards: LiveAssistCardRecord[];
  approvingAgentProposalIds: string[];
  /**
   * Proposal ids the auto-answer trigger has ATTEMPTED a dispatch for, this
   * session (audio-graph-83cc T5, deliverable b) — recorded synchronously
   * in `addAgentProposal`, before the async `answerQuestionCard(id, true)`
   * call even starts, the first time `autoAnswerAdmits` admits a proposal.
   * Never removed and never re-checked-then-retried, regardless of the
   * dispatch's outcome (accepted, refused, or a later stream failure): this
   * is what makes a DUPLICATE `addAgentProposal` call for the exact same id
   * (upsert semantics — a replayed/re-emitted backend event, a
   * double-mount) dispatch AT MOST once, and it is deliberately NOT a retry
   * mechanism (the ticket's own stop condition) — the only way back in for
   * a specific card, ever, is the manual Ask AI / Retry button. Reset in
   * `resetSessionView` alongside the other session-scoped answer state.
   */
  autoAnswerAttemptedProposalIds: Set<string>;
  addTranscriptSegment: (segment: TranscriptSegment) => void;
  setAsrPartial: (partial: AsrPartialEvent | null) => void;
  addAsrSpanRevision: (revision: AsrSpanRevisionEvent) => void;
  addDiarizationSpanRevision: (revision: DiarizationSpanRevisionEvent) => void;
  addTurnEvent: (event: TurnLifecycleEvent) => void;
  addProjectionPatch: (patch: ProjectionPatch) => void;
  setMaterializedNotes: (notes: MaterializedNotes) => void;
  setMaterializedProjectionGraph: (graph: MaterializedGraph) => void;
  setAgentStatus: (status: AgentStatusEvent | null) => void;
  addAgentProposal: (proposal: AgentProposalEvent) => void;
  upsertLiveAssistCard: (card: LiveAssistCardRecord) => void;
  approveAgentProposal: (
    proposalId: string,
  ) => Promise<AgentActionResult | null>;
  askAgentProposal: (proposalId: string) => Promise<void>;
  dismissAgentProposal: (
    proposalId: string,
  ) => Promise<LiveAssistCardRecord | null>;
  clearAgentProposals: () => Promise<LiveAssistCardRecord[]>;
  /**
   * Per-card transient answer-stream progress (audio-graph-83cc T4). See
   * `store/answerDrafts.ts`'s module doc for the full lifecycle; keyed by
   * `proposal.id`. Not durable — cleared on a successful terminal frame
   * (the durable `CardAnswer` is expected to supersede it) or on dismiss.
   */
  answerDrafts: Record<string, AnswerDraftState>;
  /** Set when the composer's `askQuestion` dispatch fails before any card
   * exists to key a per-card draft against. Rendered inline in the composer;
   * cleared at the start of the next submit attempt. */
  composerError: string | null;
  /**
   * Count of SUCCESSFULLY dispatched auto-answers this session
   * (audio-graph-83cc T5, deliverable e) — incremented only when
   * `answerQuestionCard(proposalId, true)`'s `invoke` resolves (i.e. Rust's
   * own spend gate accepted the dispatch), never on a refusal, so a burst of
   * refused auto-triggers never inflates the counter chip. NOT derived from
   * `liveAssistCards`/`CardAnswer.requested_by`: that field is `"transcript"`
   * for BOTH an auto dispatch and a manual "Ask AI" click on a
   * transcript-detected question (see `commands.rs`'s `requested_by`
   * assignment), so counting answered cards by that field would conflate
   * the two. Reset to `0` in `resetSessionView` — the same single
   * session-boundary reset point `answerDrafts`/`composerError` use (T4
   * fix-round finding), not duplicated across every other `liveAssistCards`
   * reset site.
   */
  autoAnswerDispatchCount: number;
  setAnswerDraft: (cardId: string, draft: AnswerDraftState) => void;
  appendAnswerDraftDelta: (
    cardId: string,
    requestId: string,
    delta: string,
  ) => void;
  clearAnswerDraft: (cardId: string) => void;
  setComposerError: (message: string | null) => void;
  /** Increments `autoAnswerDispatchCount` by 1. Called ONLY from
   * `answerQuestionCard`'s success branch when `auto === true`. */
  recordAutoAnswerDispatch: () => void;
  /**
   * Composer submit for a free-form, user-typed question (audio-graph-83cc
   * T4, deliverable b). Invokes `ask_question_card` (T3's command name per
   * the synthesis ticket cut) — mints a new `origin: "user"` card and starts
   * its answer stream in one round trip. Degrades gracefully while T3 is
   * unlanded: a rejected `invoke` sets `composerError`, never throws.
   */
  askQuestion: (text: string) => Promise<void>;
  /**
   * Manual "Ask AI" dispatch for an existing card (audio-graph-83cc T4).
   * Invokes `answer_question_card` (T3's command name, `auto: false`) —
   * replaces the old `askAgentProposal` dismiss-then-`sendChatMessage` path,
   * which is exactly the field failure this epic exists to kill (the answer
   * now threads under the card via `answerDrafts`/`CardAnswer` instead of
   * landing in the unreachable `chatMessages`). Also the Retry affordance for
   * a `CardAnswer.status === "failed"` thread. Degrades gracefully while T3
   * is unlanded: a rejected `invoke` sets a failed `answerDraft` for this
   * card, never throws.
   *
   * `auto` (audio-graph-83cc T5, deliverable b): defaults to `false` so
   * every existing manual call site (the queue row's Ask AI button, the
   * feed row's read-only Retry-via-queue, and this file's own Retry
   * affordance) is unaffected. `true` is passed ONLY by the auto-answer
   * trigger in `addAgentProposal` — sharing this SAME action rather than a
   * duplicated dispatch keeps the coalescer/draft logic single-sourced (per
   * the ticket's "do NOT duplicate the coalescer/draft logic"). See this
   * action's implementation for the `auto`-specific behavior differences:
   * no optimistic pre-invoke draft, and drop-not-queue on refusal (never an
   * error banner, never a "failed" draft) — deliverable c.
   */
  answerQuestionCard: (proposalId: string, auto?: boolean) => Promise<void>;
  clearTranscript: () => void;
  /**
   * Clear every frontend projection owned by the current session view; a
   * rotation names the live session it rotated to.
   */
  resetSessionView: (liveSessionId?: string) => void;
  /** Count a New Session press, before its rotation is sent (#550). */
  issueNewSession: () => void;
  loadSampleSessionPreview: (language?: string) => void;
  /**
   * Fetch the session seek-timeline for `sessionId` from the backend fold and
   * store it in `sessionTimeline`. Resolves to the entries (empty array on a
   * fold that yields nothing, `[]` on error so callers can render an
   * empty/graceful state). Never throws. Stale-guarded: a response (success or
   * failure) landing after `loadedSessionId` has moved to a different session
   * is dropped, so a slow fold can never clobber the newer session's timeline.
   */
  loadSessionTimeline: (sessionId: string) => Promise<TimelineEntry[]>;
  /**
   * Fetch the Notes lens's own artifacts (materialized notes + raw
   * projection-patch log) for `sessionId` — deferred out of `loadSession`
   * (seed audio-graph-4fa5 deliverable a). Sets `notesLensStatus` to
   * `refused` (never throws to the caller) when the backend's byte ceiling
   * rejects the artifact, so `SessionsBrowser` can render the refusal notice
   * instead of leaving the lens blank or crashing. Stale-guarded like
   * `loadSessionTimeline`: a response landing after `loadedSessionId` moved
   * on is dropped.
   */
  loadSessionNotesArtifacts: (sessionId: string) => Promise<void>;
  /**
   * Fetch the Graph lens's own materialized-graph artifact for `sessionId` —
   * deferred out of `loadSession` (seed audio-graph-4fa5 deliverable a).
   * Same refusal/stale-guard behavior as {@link loadSessionNotesArtifacts}.
   */
  loadSessionGraphArtifact: (sessionId: string) => Promise<void>;
  /**
   * Request the transcript panel scroll to (and briefly highlight) the rendered
   * segment `segmentId`. Bumps `transcriptSeekTarget.nonce` so re-selecting the
   * same segment re-fires. Clearing (`null`) is available for teardown.
   */
  seekTranscriptToSegment: (segmentId: string | null) => void;
  /**
   * Focus/highlight the knowledge-graph edges `edgeIds` (a timeline
   * utterance's `related_edge_ids`). Bumps `graphEdgeFocus.nonce` so
   * re-activating the same badge re-fires `App.tsx`'s bridge effect, which
   * (post SHELL-R4) writes `nav.lens = "graph"` — currently a disclosed no-op
   * until `SessionsBrowser` reads `nav.lens` (see `App.tsx`'s comment).
   * An empty array or `null` clears the focus (teardown / background click).
   */
  focusGraphEdges: (edgeIds: string[] | null) => void;

  // Knowledge graph
  graphSnapshot: GraphSnapshot;
  setGraphSnapshot: (snapshot: GraphSnapshot) => void;
  applyGraphDelta: (delta: GraphDelta) => void;

  // Exports (backend → JSON string)
  exportTranscript: () => Promise<string>;
  exportGraph: () => Promise<string>;
  getSessionId: () => Promise<string>;

  // Pipeline status
  /**
   * The applied backend snapshot (#141): the one source of every capture,
   * transcription, backpressure, realtime and stage flag below. Its
   * `revision` is the last one applied; `-1` until the first arrives.
   */
  pipelineStatus: PipelineStatus;
  /**
   * The one way a snapshot enters the store, from an event, a status read,
   * or a command's reply or refusal: applied iff its `revision` is above the
   * last applied one, otherwise dropped whole.
   */
  setPipelineStatus: (status: PipelineStatus) => void;
  /**
   * Read `get_pipeline_status` into the store. Run after every capture
   * command's reply, on focus and visibility changes, and every few seconds
   * while capture is not idle or its state is unknown.
   */
  reconcileCapture: () => Promise<void>;
  pipelineLatencies: Partial<
    Record<PipelineLatencyEvent["stage"], PipelineLatencyEvent>
  >;
  setPipelineLatency: (sample: PipelineLatencyEvent) => void;
  latestAudioConsumerHealth: ProcessedAudioConsumerHealthPayload | null;
  setAudioConsumerHealth: (
    payload: ProcessedAudioConsumerHealthPayload,
  ) => void;
  persistenceQueueBackpressure: Record<
    string,
    PersistenceQueueBackpressurePayload
  >;
  setPersistenceQueueBackpressure: (
    payload: PersistenceQueueBackpressurePayload,
  ) => void;

  // Speakers
  speakers: SpeakerInfo[];
  addOrUpdateSpeaker: (speaker: SpeakerInfo) => void;
  clearSpeakers: () => void;

  // Capture state, derived from the applied snapshots alone
  /** The applied snapshot's capture phase. */
  captureStatus: CapturePhase;
  /**
   * Recording, as the window tells the user (the assertive announcement,
   * the tray indicator, the timer): the applied snapshot shows the capture
   * running, or a committed capture stopping, whatever this window saw of
   * it before. Off at idle, and never for a start cancelled before it
   * committed.
   */
  isCapturing: boolean;
  /** When this renderer first saw the shown capture recording (display clock). */
  captureStartTime: number | null;
  /**
   * Keys `${epoch}.${seq}/${source_index}` of the shown capture's
   * backpressured sources. Non-empty means at least one source's ring buffer
   * is dropping chunks.
   */
  backpressuredSources: string[];
  /**
   * The renderer cannot vouch for the shown state: no snapshot was applied
   * since load, `unknownStart` is set, or `unknownStops` is not empty. Stop
   * stays available and the state reconciles.
   */
  captureUnknown: boolean;
  /**
   * A Start whose outcome its reply did not tell (lost, unreadable, or an
   * outcome outside the closed set). Cleared once a snapshot shows that id
   * pending, running or stopping, or shows it can no longer run
   * (`retired_through` at or above it).
   */
  unknownStart: CaptureId | null;
  /**
   * The commands of this window's Stops whose reply was lost or unreadable.
   * A status read settles those recorded before it began; a later Stop that
   * ran settles the earlier ones (a late delivery of one ends only what it
   * ended), never a later one.
   */
  unknownStops: readonly CommandId[];
  /**
   * Spinner: the id of the Start in flight. Settled by its own readable
   * outcome, or by a snapshot that settles that id as `unknownStart` is.
   */
  startPending: CaptureId | null;
  /**
   * Spinner: this window's Stops in flight, each with its command id once
   * numbered. Each is settled by its own outcome, or by a snapshot that
   * shows the backend idle with `retired_through` at or above its id (see
   * `stopSettledBy`), whether or not its reply ever arrives.
   */
  stopsPending: readonly PendingStop[];
  /**
   * This realm's attachment to capture control. Start is unavailable until
   * it is `ready`; a `failed` one is retried by the next Start.
   */
  captureAttach: "detached" | "attaching" | "ready" | "failed";
  /** The epoch the attachment issued; this realm's commands carry it. */
  captureEpoch: number | null;
  /** This realm's token, sent with every attach, so a repeated one is known. */
  captureRealm: string | null;
  /**
   * The number of this realm's latest ordered command within its
   * attachment epoch (0 after each attach): every ordered command takes the
   * next one.
   */
  commandSeq: number;
  /** Attach this realm to capture control; idempotent once ready. */
  attachCapture: () => void;
  /** Start a capture; resolves to its id, or null if none was sent. */
  startCapture: () => Promise<CaptureId | null>;
  /**
   * Stop every capture this window started before the press, and every
   * capture of an earlier attachment: `stop_capture` with the next command
   * id, attaching first when there is no attachment. A capture started
   * later has a bigger id and never ends by it.
   */
  stopCapture: () => Promise<void>;
  /**
   * ONE START (SHELL-R3, ADR-0046): composes `startCapture` then
   * `startTranscribe` — the latter ONLY when the same ADR-0033 enablement
   * gate the (now-demoted) standalone Transcribe control always used
   * already permits it. Claims no atomicity; ADR-0028's coordinated start
   * (seed audio-graph-10ff) replaces this composition behind the same
   * button when it lands. See `store/index.ts`'s implementation doc.
   */
  startCaptureAndTranscribe: () => Promise<void>;

  // Transcribe state (manual transcription)
  /** The applied snapshot names a running transcription. */
  isTranscribing: boolean;
  /**
   * Start transcription for capture `captureId`. Skipped unless the applied
   * snapshot shows that capture running; the backend refuses it otherwise.
   */
  startTranscribe: (captureId: CaptureId) => Promise<void>;
  /** Stop the applied snapshot's transcription, by capture and generation. */
  stopTranscribe: () => Promise<void>;
  /**
   * Finalize the current session and begin a new one (`new_session_cmd`,
   * an ordered command). The session view resets when a snapshot shows the
   * rotation, not when this replies.
   */
  newSession: () => Promise<void>;

  // Error state
  error: string | null;
  setError: (error: string | null) => void;
  clearError: () => void;

  // Notifications (ADR-0011) — unified transient feedback queue.
  notifications: AppNotification[];
  notify: (opts: NotifyOptions) => string;
  dismissNotification: (id: string) => void;
  clearNotifications: () => void;

  // ── Chat ─────────────────────────────────────────────────────────────
  chatMessages: ChatThreadMessage[];
  isChatLoading: boolean;
  rightPanelTab: "transcript" | "chat";
  setRightPanelTab: (tab: "transcript" | "chat") => void;
  // SHELL-R3 (plan §R3, ADR-0046): `agentOverlayOpen`/`tokenOverlayOpen` and
  // their setters stay wired but UNREAD by the shell — the pop-down overlay
  // they drove (`PopoverOverlay`) is retired outright. Kept for the same
  // reason `sessionsBrowserOpen` survived R2 (`store/shellNav.ts`'s module
  // doc): `App.test.tsx`/`App.contract.test.tsx` both `setState` them
  // directly and must stay byte-identical. R4 owns deleting the now-inert
  // fields when it revisits those fixtures for the tab-id rename.
  agentOverlayOpen: boolean;
  setAgentOverlayOpen: (open: boolean) => void;
  toggleAgentOverlay: () => void;
  tokenOverlayOpen: boolean;
  setTokenOverlayOpen: (open: boolean) => void;
  toggleTokenOverlay: () => void;
  /** System drawer (SHELL-R3, ADR-0046): opened from NowStrip's composite
   * health chip. Hosts `ProjectionRuntimeStatusPanel` + `TokenUsagePanel` +
   * per-stage pipeline detail — see `SystemDrawer.tsx`. */
  systemDrawerOpen: boolean;
  setSystemDrawerOpen: (open: boolean) => void;
  toggleSystemDrawer: () => void;
  /**
   * Non-secret credential-presence snapshot from the same passive startup
   * probe that gates `ExpressSetup` (`App.tsx`'s `runCredentialProbe`).
   * Persisted here (SHELL-R3) so `NowStrip`'s planned-route chip can call
   * the SAME `hasConfiguredDurableNotesRoute` read that probe performs,
   * instead of a route-chip-only re-derivation (`utils/durableRoute.ts`).
   */
  credentialPresence: CredentialPresence[];
  nativeS2sEnabled: boolean;
  setNativeS2sEnabled: (enabled: boolean) => void;
  /**
   * Visual theme preference (ADR-0009, Wave 4). `system` defers to the OS
   * `prefers-color-scheme`; `light`/`dark` pin the palette. Persisted to
   * localStorage under `ag.theme` and reflected onto
   * `document.documentElement.dataset.theme` (see `src/theme.ts`).
   */
  theme: "system" | "light" | "dark";
  setTheme: (theme: "system" | "light" | "dark") => void;
  // Conversation mode (ADR-0013): notes/graph-building vs converse-with-kb.
  conversationMode: "notes" | "converse";
  setConversationMode: (mode: "notes" | "converse") => void;
  converseEngine: "native" | "pipelined";
  setConverseEngine: (engine: "native" | "pipelined") => void;
  /**
   * Which native cloud-native S2S voice agent the `native` converse engine
   * routes to: Gemini Live (`gemini`, the default) or the OpenAI Realtime
   * voice agent (`openai`, `gpt-realtime-2`). Persisted to localStorage under
   * `ag.converseRealtimeAgentProvider`. Only consulted when
   * `conversationMode === "converse" && converseEngine === "native"`.
   */
  converseRealtimeAgentProvider: "gemini" | "openai";
  setConverseRealtimeAgentProvider: (provider: "gemini" | "openai") => void;
  sendChatMessage: (message: string) => Promise<void>;
  clearChatHistory: () => Promise<void>;

  /**
   * `request_id` of the streaming chat reply currently being assembled
   * (plan A3 / ADR-0006). `null` when no stream is in flight.
   */
  streamingChatRequestId: string | null;
  /**
   * `turnId` of the reply `isChatLoading` waits for, or `null`. Only that
   * turn's end resets the chat-wide loading state.
   */
  chatReplyTurnId: string | null;
  /**
   * Append a token delta to the in-progress assistant message with
   * `turnId`. A delta whose message is gone is dropped.
   */
  appendChatTokenDelta: (event: ChatTokenDeltaEvent, turnId: string) => void;
  /**
   * Finalize the in-progress assistant message with `turnId`: replace its
   * content with `full_text` (which is authoritative — handles cases where
   * the provider streamed token deltas and then revised them on the terminal
   * chunk) and mark a cancelled reply, clear `streamingChatRequestId`, and
   * clear `isChatLoading`.
   */
  finalizeChatStream: (event: ChatTokenDoneEvent, turnId: string) => void;
  /**
   * Mark the in-progress assistant message with `turnId` as a failed turn:
   * its content becomes the partial `full_text`, and the diagnostic is
   * normalized so a malformed payload renders the fixed internal copy.
   */
  finalizeChatStreamFailure: (
    event: ChatStreamFailedEvent,
    turnId: string,
  ) => void;

  // ── Models ────────────────────────────────────────────────────────────
  models: ModelInfo[];
  isDownloading: boolean;
  downloadProgress: DownloadProgress | null;
  fetchModels: () => Promise<void>;
  downloadModel: (filename: string) => Promise<void>;

  // ── API endpoint ──────────────────────────────────────────────────────
  apiConfig: ApiEndpointConfig | null;
  configureApiEndpoint: (config: ApiEndpointConfig) => Promise<void>;
  clearApiEndpoint: () => void;

  // ── Gemini Live dual pipeline ───────────────────────────────────────────
  /** The applied snapshot runs a realtime mode (Gemini, converse or OpenAI). */
  isGeminiActive: boolean;
  geminiTranscripts: GeminiTranscriptEntry[];
  /**
   * The start command of the one realtime mode the applied snapshot runs, so
   * `stopGemini` calls the matching stop; `null` when none or several run.
   */
  activeGeminiCommand: RealtimeStartCommand | null;
  addGeminiTranscript: (entry: GeminiTranscriptEntry) => void;
  clearGeminiTranscripts: () => void;
  startGemini: () => Promise<void>;
  stopGemini: () => Promise<void>;

  // ── Settings ──────────────────────────────────────────────────────────
  settings: AppSettings | null;
  /**
   * Authoritative, live value of the anonymous-analytics (Sentry) opt-in as
   * driven by the "Privacy & Diagnostics" toggle in the Logging panel.
   *
   * Kept as a DEDICATED slice — separate from `settings.analytics_enabled` —
   * on purpose: the toggle applies immediately via `set_analytics_enabled`,
   * but must NOT mutate the shared `settings` object identity, because the
   * Settings form re-hydrates from `settings` whenever that identity changes
   * (which would silently wipe unsaved edits). The footer "Save" reads this
   * field (falling back to `settings.analytics_enabled`) so a save still
   * threads the toggle's authoritative value and can't reverse-clobber it.
   * `undefined` means "not toggled this session — defer to the loaded value".
   */
  analyticsEnabled?: boolean;
  modelStatus: ModelStatus | null;
  settingsOpen: boolean;
  settingsLoading: boolean;
  isDeletingModel: string | null;
  /**
   * `openSettings(route)` navigates the Settings modal to a specific tab and
   * (optionally) a field within it — settings T1, seed audio-graph-2b9a. The
   * route parks as `pendingSettingsRoute` below; `useSettingsController`
   * reads it as `activeTab`'s initial state on first mount AND stays
   * reactive to it afterward — a later `openSettings(route)` call while the
   * modal is still open (e.g. the T4b find-a-setting palette) re-navigates
   * in place rather than being silently dropped (see that hook's doc
   * comment on the pending-route effect).
   *
   * Only refetches `settings`/`models`/`modelStatus` the FIRST time (when
   * `settingsOpen` was false) — a subsequent call while already open must
   * never re-hydrate, which would silently clobber an in-progress unsaved
   * edit and reset dirty tracking (T4b review fix, audio-graph-4850).
   *
   * Deliberately has NO `apply`/mutation member: every caller outside the
   * settings controller (PreflightCard, ExpressSetup, NowStrip, the keyboard
   * shortcut, ADR-0013's conversation-mode control, T4b's find palette) may
   * only NAVIGATE, never silently change a provider selection. The
   * controller's own internal route table
   * (`components/settings/settingsRoutes.ts`) has a richer, apply-carrying
   * route type for its own credential/provider-setup flows, but that type is
   * never the argument to this action — which also means a route that needs
   * an `applyAction` to make its target field actually RENDER (e.g. a
   * provider-specific credential field gated on a variant toggle) may land
   * on the right tab without the field being visible if the app isn't
   * already in that variant. This is a known, disclosed T4b limitation, not
   * a guarantee the palette's destinations are always visible on arrival.
   */
  openSettings: (route?: SettingsRoute) => void;
  closeSettings: () => void;
  /**
   * The route (if any) the most recent `openSettings(route)` call parked,
   * awaiting the modal's first hydration. `useSettingsController` reads this
   * as `activeTab`'s initial state, then consumes it via
   * `consumePendingSettingsRoute` below once `settingsLoading` clears.
   */
  pendingSettingsRoute: SettingsRoute | null;
  /** Reads + clears `pendingSettingsRoute` in one step, returning the route
   * that was pending (or `null`). Idempotent: calling it again before a new
   * `openSettings(route)` returns `null`. */
  consumePendingSettingsRoute: () => SettingsRoute | null;
  fetchSettings: () => Promise<void>;
  saveSettings: (settings: AppSettings) => Promise<void>;
  fetchModelStatus: () => Promise<void>;
  deleteModel: (filename: string) => Promise<void>;

  // ── Credentials ──────────────────────────────────────────────────────
  saveCredential: (key: string, value: string) => Promise<void>;
  deleteCredential: (key: string) => Promise<void>;

  // ── AWS profile discovery ────────────────────────────────────────────
  /** List profile names discovered in ~/.aws/config and ~/.aws/credentials. */
  listAwsProfiles: () => Promise<string[]>;

  // ── Sessions (v2: list, load transcript, soft-delete + restore) ──────
  sessionsBrowserOpen: boolean;
  sessions: SessionMetadata[];
  sessionsLoading: boolean;
  /**
   * Id of the most recently loaded historical session, or `null` when the live
   * capture view is active. Drives the session data-route / privacy report
   * (seed audio-graph-51e0) so it can fetch that session's data-movement
   * ledger. Set by `loadSession`, cleared when a fresh live capture starts.
   */
  loadedSessionId: string | null;
  /**
   * The live session this window rotated to with New Session, or `null`
   * while it has not rotated (its live session is the one the app started
   * with). Results the backend tags with their session (an answered card,
   * synthesized notes) are taken only for this session (#550).
   */
  liveSessionId: string | null;
  /**
   * The New Session presses this window has issued. A notes synthesis in
   * flight at one is retired: its result is dropped whenever it arrives,
   * even before the rotation's reply names the new session (#550).
   */
  sessionRotationsIssued: number;
  /**
   * The optimistic "finalizing" row for the just-stopped session (SHELL-R2,
   * plan §R2, ADR-0046), or `null` when no capture has stopped yet this session
   * (or the pending id has already been superseded by a fresher stop). Set
   * by `stopCapture`; cleared implicitly by the Sessions rail's own merge
   * check once `sessions` contains a matching real entry — see
   * `SessionsBrowser.tsx`'s `mergeSessionRows`. Also cleared explicitly by
   * `startCapture` (a fresh capture invalidates the prior stop's
   * resident-data premise), by `stopCapture` itself when the session-id
   * read fails or resolves to the sample-preview sentinel (no id to
   * protect), and by `loadSession` once it successfully loads a session
   * other than the pending one (the prior resident data has since been
   * overwritten).
   */
  pendingFinalizingSession: PendingFinalizingSession | null;
  openSessionsBrowser: () => void;
  closeSessionsBrowser: () => void;
  listSessions: (limit?: number) => Promise<SessionMetadata[]>;
  loadSessionTranscript: (sessionId: string) => Promise<TranscriptSegment[]>;
  loadSession: (sessionId: string) => Promise<LoadedSession | null>;
  /**
   * Drop a `loadSession` or `loadSessionTranscript` that is still in flight,
   * so it cannot land over what the store holds now. Loads nothing.
   */
  cancelPendingSessionLoad: () => void;
  /** Soft-delete: flag as trashed, files stay on disk, restorable. */
  deleteSession: (sessionId: string) => Promise<void>;
  /** Restore a soft-deleted session back to the active list. */
  restoreSession: (sessionId: string) => Promise<void>;
  /** Permanently delete a session (unlinks files). Bypasses trash. */
  deleteSessionPermanently: (sessionId: string) => Promise<void>;
  /** Lazy cleanup: ask backend to hard-delete trash entries older than 30d. */
  purgeExpiredSessions: () => Promise<string[]>;
  /** Scan session artifact files and rebuild missing sessions-index entries. */
  recoverOrphanedSessions: () => Promise<SessionRecoveryReport | null>;
  /** Export all durable session artifacts as a single self-contained bundle. */
  exportSessionBundle: (
    sessionId: string,
  ) => Promise<SessionExportBundle | null>;
}
