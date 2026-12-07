/** Live-session controls for the durable speaker identity ledger. */
import { listen } from "@tauri-apps/api/event";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { safeInvoke as invoke } from "../analytics/safeInvoke";
import { useAudioGraphStore } from "../store";
import type {
  ClusterRef,
  DiarizationSpanRevisionEvent,
  SessionSpeakerCluster,
} from "../types";
import { isAppErrorPayload } from "../utils/errorToMessage";
import { separateSpeakerCluster } from "../utils/separateSpeakerCluster";
import Button from "./Button";

/** Event names — must match `src-tauri/src/events.rs` (same literals as
 * `useTauriEvents.ts`; kept local so this panel does not import the hook's
 * private module scope). */
const DIARIZATION_SPAN_REVISION = "diarization-span-revision";

/** Stable identity for a cluster across refreshes (the ledger rebuilds
 * `SessionSpeakerCluster` values; the `ClusterRef` triple is its key). */
function clusterKey(cluster: ClusterRef): string {
  return `${cluster.provider}:${cluster.timeline_id}:${cluster.speaker_id}`;
}

/** Binding-state badge copy key for a cluster's `SpeakerBindingState`. */
const STATE_LABEL_KEYS = {
  anonymous: "speakerIdentity.state.anonymous",
  suggested: "speakerIdentity.state.suggested",
  bound: "speakerIdentity.state.bound",
  user_confirmed: "speakerIdentity.state.userConfirmed",
} as const;

type SpeakerLink = { member: ClusterRef; speaker: string; name: string };
type LinkedGroup = SpeakerLink & { additionalMembers: ClusterRef[] };
type LinkEdit =
  | (LinkedGroup & { kind: "link" })
  | (SpeakerLink & { kind: "separate" | "undo" });

function earlierNames(
  speaker: SessionSpeakerCluster,
  clusters: SessionSpeakerCluster[],
  locale: string,
) {
  if (
    speaker.state !== "anonymous" ||
    !speaker.source_id ||
    !(speaker.connection_number > 0)
  )
    return [];
  const used = (candidate: SessionSpeakerCluster) =>
    candidate.merged_speakers.some(
      (member) =>
        member.connection_number === speaker.connection_number &&
        member.cluster.timeline_id === speaker.cluster.timeline_id &&
        member.cluster.provider === speaker.cluster.provider,
    );
  const ordered = clusters
    .filter(
      (candidate) =>
        candidate.state === "user_confirmed" &&
        candidate.source_id === speaker.source_id &&
        candidate.cluster.provider === speaker.cluster.provider &&
        candidate.connection_number < speaker.connection_number,
    )
    .sort(
      (a, b) =>
        Number(used(a)) - Number(used(b)) ||
        b.span_count - a.span_count ||
        a.label.localeCompare(b.label, locale),
    );
  const names = new Map<string, SessionSpeakerCluster>();
  for (const candidate of ordered) {
    if (!names.has(candidate.label)) names.set(candidate.label, candidate);
    if (names.size === 4) break;
  }
  return [...names.values()];
}

function errorKey(error: unknown, fallback: "generic" | "list") {
  const code = isAppErrorPayload(error)
    ? error.code
    : error instanceof Error
      ? error.message
      : error;
  switch (code) {
    case "speaker_session_changed":
    case "speaker_cluster_unknown":
    case "speaker_not_linked":
    case "speaker_edit_not_saved":
      return code;
    case "speaker_invalid_name":
    case "invalid or reserved speaker name":
      return "invalidName";
    case "speaker_self_name_missing":
    case "set your display name first":
      return "self";
    case "speaker session has changed":
      return "speaker_session_changed";
    case "unknown speaker cluster":
    case "unknown surviving speaker cluster":
      return "speaker_cluster_unknown";
    default:
      return fallback;
  }
}

function SpeakerIdentityPanel() {
  const { t, i18n } = useTranslation();
  const getSessionId = useAudioGraphStore((s) => s.getSessionId);
  const isCapturing = useAudioGraphStore((s) => s.isCapturing);
  const liveSessionId = useAudioGraphStore((s) => s.pipelineStatus.session?.id);

  const hidden = useAudioGraphStore((s) => s.hiddenSpeakerRestarts);
  const panel = useRef<HTMLElement>(null);
  const [undo, setUndo] = useState<LinkedGroup | null>(null);
  const focusAfter = useRef<{ trigger: Element | null; target: string } | null>(
    null,
  );
  const activeSession = useRef<string | null>(null);
  const editNotification = useRef<(() => void) | null>(null);

  const refreshOwed = useRef(false);

  // `null` = not loaded yet (or no session); `[]` = loaded, no clusters.
  const [clusters, setClusters] = useState<SessionSpeakerCluster[] | null>(
    null,
  );
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  /** Closed, translated mutation error. */
  const [mutationError, setMutationError] = useState<string | null>(null);
  /** `role="status"` — the latest successful manual edit. */
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  /** Cluster key of the in-flight mutation; `null` = idle. While set, every
   * action button is disabled (one atomic relabel batch at a time). */
  const [pendingKey, setPendingKey] = useState<string | null>(null);
  /** Rename inline-form draft, per cluster key. `undefined` = form closed. */
  const [renameDraft, setRenameDraft] = useState<{
    key: string;
    label: string;
  } | null>(null);
  /** "Same as…" target draft, per cluster key (selected option value). */
  const [mergeTarget, setMergeTarget] = useState<Record<string, string>>({});
  /** Monotonic refresh epoch — a stale `list` response (superseded by a
   * newer refresh or an unmount) must never overwrite newer state. */
  const refreshEpochRef = useRef(0);

  /** Re-read the session id + cluster list from the backend. Stale-response
   * safe: every await re-checks the epoch before committing state. */
  const refresh = useCallback(async () => {
    const epoch = ++refreshEpochRef.current;
    let id: string | null = null;
    try {
      id = await getSessionId();
    } catch {
      id = null;
    }
    if (epoch !== refreshEpochRef.current) return;
    id = typeof id === "string" && id.length > 0 ? id : null;
    if (id !== activeSession.current) {
      activeSession.current = id;
      setClusters(null);
      setUndo(null);
      setStatusMessage(null);
      setMutationError(null);
      setMergeTarget({});
      setRenameDraft(null);
      focusAfter.current = null;
    }
    setSessionId(id);
    if (id === null) {
      setClusters(null);
      setLoadError(null);
      return;
    }
    try {
      const list = await invoke<SessionSpeakerCluster[]>(
        "list_session_speaker_clusters",
        { sessionId: id },
      );
      if (epoch !== refreshEpochRef.current) return;
      setClusters(Array.isArray(list) ? list : []);
      setLoadError(null);
    } catch (error) {
      if (epoch !== refreshEpochRef.current) return;
      setClusters([]);
      setLoadError(
        t(`speakerIdentity.reconnect.errors.${errorKey(error, "list")}`),
      );
    }
  }, [getSessionId, t]);

  // Initial load + capture start/stop (a stop/start rolls the session id).
  // biome-ignore lint/correctness/useExhaustiveDependencies: Capture and session changes are intentional refresh triggers — a capture stop/start rolls the session id (same convention as LiveTranscript.tsx)
  useEffect(() => {
    void refresh();
  }, [refresh, isCapturing, liveSessionId]);

  // Graph events follow the same ledger edits and carry no additional cluster data.
  // Merge the command-completion refresh with its terminal revision notification.
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const requestRefresh = useCallback(() => {
    if (timer.current !== undefined) return;
    timer.current = setTimeout(() => {
      timer.current = undefined;
      void refresh();
    }, 50);
  }, [refresh]);

  useEffect(() => {
    let cancelled = false;
    const incomplete = new Map<string, ReturnType<typeof setTimeout>>();
    const completed = new Set<string>();
    const receivedDuringEdit = new Set<string>();
    const finish = (id: string) => {
      clearTimeout(incomplete.get(id));
      incomplete.delete(id);
      completed.add(id);
      // Only recent duplicate deliveries need suppression.
      if (completed.size > 64)
        completed.delete(completed.values().next().value ?? "");
      const coveredByEdit = receivedDuringEdit.delete(id);
      if (editNotification.current) editNotification.current();
      else if (!coveredByEdit) {
        clearTimeout(timer.current);
        timer.current = undefined;
        void refresh();
      }
    };
    const subscription = listen<DiarizationSpanRevisionEvent>(
      DIARIZATION_SPAN_REVISION,
      ({ payload }) => {
        if (cancelled) return;
        const batch = payload.identity?.batch;
        if (!batch) {
          if (editNotification.current) refreshOwed.current = true;
          else requestRefresh();
          return;
        }
        if (completed.has(batch.batch_id)) return;
        if (editNotification.current) {
          receivedDuringEdit.add(batch.batch_id);
          refreshOwed.current = true;
        }
        clearTimeout(incomplete.get(batch.batch_id));
        if (batch.index === batch.len - 1) finish(batch.batch_id);
        else
          incomplete.set(
            batch.batch_id,
            setTimeout(() => finish(batch.batch_id), 200),
          );
      },
    );
    return () => {
      cancelled = true;
      for (const timeout of incomplete.values()) clearTimeout(timeout);
      activeSession.current = null;
      refreshEpochRef.current++;
      clearTimeout(timer.current);
      timer.current = undefined;
      void subscription.then((off) => off());
    };
  }, [requestRefresh, refresh]);

  /** Run one manual identity edit: invoke, then re-read the ledger (the
   * backend is the source of truth — no local label patching), then surface
   * the outcome in the status/alert regions. */
  const runMutation = useCallback(
    async (
      key: string,
      action: () => Promise<unknown>,
      success: string,
      edit?: LinkEdit,
    ) => {
      if (editNotification.current) return;
      const trigger = document.activeElement;
      setMutationError(null);
      if (!undo) setStatusMessage(null);
      if (sessionId === null) {
        setMutationError(t("speakerIdentity.noSession"));
        return;
      }
      // Tauri may deliver the terminal batch event on either side of the command reply.
      const batchFinished = new Promise<void>((resolve) => {
        editNotification.current = resolve;
      });
      let fallback: ReturnType<typeof setTimeout> | undefined;
      if (timer.current !== undefined) {
        refreshOwed.current = true;
        clearTimeout(timer.current);
        timer.current = undefined;
      }
      setPendingKey(key);
      try {
        await action();
        if (activeSession.current !== sessionId) return;
        // Commands with no observed terminal event still get one authoritative read.
        await Promise.race([
          batchFinished,
          new Promise<void>((resolve) => {
            fallback = setTimeout(resolve, 100);
          }),
        ]);
        if (activeSession.current !== sessionId) return;
        // This read covers all revisions observed so far. A revision received
        // while the list is in flight needs a fresh snapshot after it returns.
        refreshOwed.current = false;
        await refresh();
        if (activeSession.current !== sessionId) return;
        setUndo(edit?.kind === "link" ? edit : null);
        if (edit)
          focusAfter.current = {
            trigger,
            target:
              edit.kind === "link"
                ? '[data-testid="speaker-link-undo"]'
                : `[data-cluster-key="${CSS.escape(clusterKey(edit.member))}"]`,
          };
        setStatusMessage(success);
        setRenameDraft(null);
        setMergeTarget((prev) => {
          if (!(key in prev)) return prev;
          const next = { ...prev };
          delete next[key];
          return next;
        });
      } catch (error) {
        refreshOwed.current = true;
        if (sessionId === activeSession.current) {
          if (edit?.kind === "undo") {
            setUndo(null);
            setStatusMessage(null);
          }
          setMutationError(
            t(`speakerIdentity.reconnect.errors.${errorKey(error, "generic")}`),
          );
        }
      } finally {
        clearTimeout(fallback);
        editNotification.current = null;
        setPendingKey(null);
        if (refreshOwed.current && activeSession.current !== null)
          requestRefresh();
        refreshOwed.current = false;
      }
    },
    [refresh, requestRefresh, sessionId, t, undo],
  );

  const busy = pendingKey !== null;

  useLayoutEffect(() => {
    const intent = focusAfter.current;
    if (!intent || busy) return;
    const active = document.activeElement;
    if (active && active !== document.body && active !== intent.trigger) {
      focusAfter.current = null;
      return;
    }
    const target = panel.current?.querySelector<HTMLElement>(intent.target);
    if (target) {
      target.focus();
      focusAfter.current = null;
    } else if (panel.current) {
      // Retry when the target appears only if focus is still where we put it.
      panel.current.focus();
      intent.trigger = panel.current;
    }
  });

  const options = new Map(
    (clusters ?? []).map((c) => [
      c,
      earlierNames(c, clusters ?? [], i18n.language),
    ]),
  );
  const eligible = (clusters ?? []).filter(
    (c): c is SessionSpeakerCluster & { source_id: string } =>
      c.source_id !== null && Boolean(options.get(c)?.length),
  );
  const showNotice = eligible.some(
    (c) =>
      hidden?.sessionId !== sessionId ||
      c.connection_number > (hidden?.sources.get(c.source_id) ?? 0),
  );
  const link = (
    speaker: SessionSpeakerCluster,
    target: SessionSpeakerCluster,
  ) => {
    const edit = {
      member: speaker.cluster,
      additionalMembers: speaker.merged_speakers.map((m) => m.cluster),
      speaker: speaker.label,
      name: target.label,
      kind: "link",
    } as const;
    const reconnect =
      speaker.state === "anonymous" &&
      target.state === "user_confirmed" &&
      speaker.source_id !== null &&
      speaker.source_id === target.source_id &&
      speaker.cluster.provider === target.cluster.provider &&
      speaker.connection_number > target.connection_number;
    void runMutation(
      clusterKey(speaker.cluster),
      () =>
        invoke("merge_speaker_clusters", {
          sessionId,
          cluster: speaker.cluster,
          into: target.cluster,
        }),
      reconnect
        ? t("speakerIdentity.reconnect.linked", edit)
        : t("speakerIdentity.merged"),
      reconnect ? edit : undefined,
    );
  };
  const separate = (member: SpeakerLink, undoMembers?: ClusterRef[]) => {
    if (!sessionId) return;
    void runMutation(
      clusterKey(member.member),
      async () => {
        await separateSpeakerCluster({ sessionId, cluster: member.member });
        for (const cluster of undoMembers ?? []) {
          await separateSpeakerCluster({ sessionId, cluster });
        }
      },
      undoMembers?.length
        ? t("speakerIdentity.reconnect.groupSeparated", {
            ...member,
            count: undoMembers.length,
          })
        : t("speakerIdentity.reconnect.separated", member),
      { ...member, kind: undoMembers ? "undo" : "separate" },
    );
  };

  const submitRename = (cluster: SessionSpeakerCluster) => {
    const key = clusterKey(cluster.cluster);
    const label = renameDraft?.key === key ? renameDraft.label : "";
    const trimmed = label.trim();
    if (trimmed === "") {
      // Empty name is rejected client-side — the backend would accept it
      // as a label wipe, which is not what a rename form promises.
      setMutationError(t("speakerIdentity.renameEmpty"));
      return;
    }
    void runMutation(
      key,
      () =>
        invoke("relabel_speaker_cluster", {
          sessionId,
          cluster: cluster.cluster,
          label: trimmed,
        }),
      t("speakerIdentity.renamed", { label: trimmed }),
    );
  };

  return (
    <section
      ref={panel}
      tabIndex={-1}
      className="panel flex-1 min-h-0 flex flex-col"
      aria-label={t("speakerIdentity.label")}
    >
      <div className="flex items-center justify-between mb-[10px]">
        <h3 className="panel-title">{t("speakerIdentity.title")}</h3>
        {clusters !== null && clusters.length > 0 && (
          <span className="text-xs font-semibold bg-(--tint-accent-info) text-(--text-on-tint-info) py-px px-(--space-4) rounded-xl min-w-[22px] text-center">
            {clusters.length}
          </span>
        )}
      </div>
      {showNotice && (
        <div
          data-testid="speaker-restart-notice"
          className="p-(--space-3) mb-(--space-3) rounded-sm bg-(--tint-accent-info) text-text-primary"
        >
          <strong>{t("speakerIdentity.reconnect.title")}</strong>
          <p>{t("speakerIdentity.reconnect.body")}</p>
          <Button
            size="sm"
            aria-label={t("speakerIdentity.reconnect.hideLabel")}
            onClick={() => {
              if (!sessionId) return;
              const sources = new Map(
                hidden?.sessionId === sessionId ? hidden.sources : [],
              );
              for (const c of clusters ?? []) {
                if (!c.source_id) continue;
                sources.set(
                  c.source_id,
                  Math.max(sources.get(c.source_id) ?? 0, c.connection_number),
                );
              }
              useAudioGraphStore.setState({
                hiddenSpeakerRestarts: { sessionId, sources },
              });
              const next = panel.current?.querySelector<HTMLElement>(
                '[data-testid="speaker-quick-link"]:enabled',
              );
              (next ?? panel.current)?.focus();
            }}
          >
            {t("speakerIdentity.reconnect.hide")}
          </Button>
        </div>
      )}
      {mutationError !== null && (
        <p
          role="alert"
          className="text-xs m-0 mb-[6px] py-(--space-2) px-(--space-3) text-(--text-on-tint-danger) bg-(--tint-danger) border border-(--tint-border-danger) rounded-sm"
        >
          {mutationError}
        </p>
      )}
      <div className="text-xs text-text-muted">
        <p role="status" className="m-0">
          {statusMessage}
        </p>
        {undo && (
          <Button
            size="sm"
            disabled={busy}
            data-testid="speaker-link-undo"
            aria-label={t("speakerIdentity.reconnect.undoLabel", undo)}
            onClick={() => separate(undo, undo.additionalMembers)}
          >
            {t("speakerIdentity.reconnect.undo")}
          </Button>
        )}
      </div>
      {loadError !== null && (
        <p role="alert" className="text-xs m-0 mb-[6px]">
          {loadError}
        </p>
      )}
      {sessionId === null ? (
        <p className="panel-empty">{t("speakerIdentity.noSession")}</p>
      ) : clusters === null || clusters.length === 0 ? (
        <p className="panel-empty">{t("speakerIdentity.empty")}</p>
      ) : (
        <ul className="list-none m-0 p-0 mt-0 flex flex-col gap-(--space-4) overflow-y-auto">
          {clusters.map((cluster) => {
            const key = clusterKey(cluster.cluster);
            const renaming = renameDraft?.key === key;
            const others = clusters.filter(
              (other) => clusterKey(other.cluster) !== key,
            );
            const canUnbind =
              cluster.state === "bound" || cluster.state === "user_confirmed";
            return (
              <li
                key={key}
                className="flex flex-col gap-(--space-2) py-(--space-3) px-(--space-4) rounded-sm"
                tabIndex={-1}
                aria-label={cluster.label}
                data-cluster-key={key}
              >
                <div className="flex items-center gap-(--space-3)">
                  <span className="text-md text-text-primary overflow-hidden text-ellipsis whitespace-nowrap">
                    {cluster.label}
                  </span>
                  <span className="text-xs font-semibold bg-bg-tertiary text-text-secondary py-px px-(--space-3) rounded-[3px] shrink-0">
                    {t(STATE_LABEL_KEYS[cluster.state])}
                  </span>
                  <span className="text-xs text-text-muted shrink-0 tabular-nums">
                    {t("speakerIdentity.spans", { count: cluster.span_count })}
                  </span>
                  {cluster.suggested_self && (
                    <span className="text-xs text-text-muted shrink-0">
                      {t("speakerIdentity.suggestedSelf")}
                    </span>
                  )}
                </div>
                <div className="flex flex-wrap items-center gap-(--space-3)">
                  {renaming ? (
                    // Inline rename form — Enter submits, Escape cancels.
                    // The input's accessible name carries the cluster label
                    // so a screen reader announces which speaker is edited.
                    <>
                      <input
                        value={renameDraft.label}
                        aria-label={t("speakerIdentity.renamePrompt", {
                          label: cluster.label,
                        })}
                        className="settings-input"
                        onChange={(e) =>
                          setRenameDraft({
                            key,
                            label: e.target.value,
                          })
                        }
                        onKeyDown={(e) => {
                          if (e.key === "Enter") {
                            e.preventDefault();
                            submitRename(cluster);
                          } else if (e.key === "Escape") {
                            e.preventDefault();
                            setRenameDraft(null);
                            setMutationError(null);
                          }
                        }}
                      />
                      <Button
                        size="sm"
                        variant="primary"
                        disabled={busy}
                        onClick={() => submitRename(cluster)}
                      >
                        {t("speakerIdentity.renameSave")}
                      </Button>
                      <Button
                        size="sm"
                        disabled={busy}
                        onClick={() => setRenameDraft(null)}
                      >
                        {t("speakerIdentity.renameCancel")}
                      </Button>
                    </>
                  ) : (
                    <Button
                      size="sm"
                      disabled={busy}
                      onClick={() => {
                        setRenameDraft({ key, label: cluster.label });
                        setMutationError(null);
                      }}
                    >
                      {t("speakerIdentity.rename")}
                    </Button>
                  )}
                  <Button
                    size="sm"
                    disabled={busy}
                    onClick={() =>
                      void runMutation(
                        key,
                        () =>
                          invoke("mark_cluster_is_self", {
                            sessionId,
                            cluster: cluster.cluster,
                          }),
                        t("speakerIdentity.markedSelf"),
                      )
                    }
                  >
                    {t("speakerIdentity.thisIsMe")}
                  </Button>
                  {options.get(cluster)?.map((target) => (
                    <Button
                      key={clusterKey(target.cluster)}
                      size="sm"
                      disabled={busy}
                      data-testid="speaker-quick-link"
                      aria-label={t("speakerIdentity.reconnect.link", {
                        speaker: cluster.label,
                        name: target.label,
                      })}
                      onClick={() => link(cluster, target)}
                    >
                      {t("speakerIdentity.reconnect.sameAs", {
                        name: target.label,
                      })}
                    </Button>
                  ))}
                  {others.length > 0 && (
                    <>
                      <select
                        value={mergeTarget[key] ?? ""}
                        aria-label={t("speakerIdentity.sameAsPrompt", {
                          label: cluster.label,
                        })}
                        className="settings-input"
                        disabled={busy}
                        onChange={(e) =>
                          setMergeTarget((prev) => ({
                            ...prev,
                            [key]: e.target.value,
                          }))
                        }
                      >
                        <option value="">
                          {t("speakerIdentity.sameAsPrompt", {
                            label: cluster.label,
                          })}
                        </option>
                        {others.map((other) => (
                          <option
                            key={clusterKey(other.cluster)}
                            value={clusterKey(other.cluster)}
                          >
                            {other.label}
                          </option>
                        ))}
                      </select>
                      <Button
                        size="sm"
                        disabled={busy || mergeTarget[key] === undefined}
                        onClick={() => {
                          const targetKey = mergeTarget[key];
                          const target = others.find(
                            (other) => clusterKey(other.cluster) === targetKey,
                          );
                          if (target === undefined) return;
                          link(cluster, target);
                        }}
                      >
                        {t("speakerIdentity.merge")}
                      </Button>
                    </>
                  )}
                  {canUnbind && (
                    <Button
                      size="sm"
                      disabled={busy}
                      onClick={() =>
                        void runMutation(
                          key,
                          () =>
                            invoke("unbind_speaker_cluster", {
                              sessionId,
                              cluster: cluster.cluster,
                            }),
                          t("speakerIdentity.unbound"),
                        )
                      }
                    >
                      {t("speakerIdentity.unbind")}
                    </Button>
                  )}
                </div>
                {cluster.merged_speakers
                  .filter((m) => m.cluster.provider === "deepgram")
                  .map((member) => {
                    const item = {
                      member: member.cluster,
                      speaker: member.original_label,
                      name: cluster.label,
                    };
                    return (
                      <div
                        className="flex items-center gap-(--space-3)"
                        key={clusterKey(member.cluster)}
                      >
                        <span>{member.original_label}</span>
                        <Button
                          size="sm"
                          disabled={busy}
                          data-testid="speaker-member-separate"
                          aria-label={t(
                            "speakerIdentity.reconnect.separateLabel",
                            item,
                          )}
                          onClick={() => separate(item)}
                        >
                          {t("speakerIdentity.reconnect.separate")}
                        </Button>
                      </div>
                    );
                  })}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

export default SpeakerIdentityPanel;
