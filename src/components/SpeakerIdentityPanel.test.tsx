/**
 * Speaker identity panel unit tests (#340): the per-cluster manual identity
 * edits over the backend's session speaker ledger.
 *
 * Pins the contract the backend commands landed in PR #488 expose:
 *   - `list_session_speaker_clusters` list read + badge rendering
 *     (binding state Anonymous/Suggested/Bound/Confirmed, span count,
 *     suggested-self hint),
 *   - camelCase IPC argument casing (`{ sessionId, ... }` — never
 *     `session_id` at the command boundary; records themselves stay
 *     snake_case),
 *   - rename (inline form, Enter submits / Escape cancels / empty name
 *     rejected) + the label re-read from the backend after the edit,
 *   - mark-as-self, merge-into-other, unbind (bound-only affordance),
 *   - error surfacing (`role="alert"`) on a backend rejection,
 *   - action disabling while a mutation is in flight,
 *   - refresh on the `diarization-span-revision` backend event.
 *
 * The Tauri IPC/event modules are mocked by `src/test/setup.ts`
 * (`invoke: vi.fn()`, `listen: async () => () => {}`); tests override both
 * per-case, the same convention as `TokenUsagePanel.test.tsx`.
 */
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import en from "../i18n/locales/en.json";
import pt from "../i18n/locales/pt.json";
import { useAudioGraphStore } from "../store";
import type { ClusterRef, SessionSpeakerCluster } from "../types";
import SpeakerIdentityPanel from "./SpeakerIdentityPanel";

const mockedInvoke = vi.mocked(invoke);
const mockedListen = listen as unknown as ReturnType<typeof vi.fn>;

const SESSION_ID = "sess-42";

/** Stable identity of a cluster record (the backend's ClusterRef triple). */
function keyOf(cluster: ClusterRef): string {
  return `${cluster.provider}:${cluster.timeline_id}:${cluster.speaker_id}`;
}

function anonCluster(): SessionSpeakerCluster {
  return {
    connection_number: 0,
    source_id: null,
    merged_speakers: [],
    suggested_self: false,
    cluster: {
      provider: "local-diarizer",
      timeline_id: "timeline-1",
      speaker_id: "spk-1",
    },
    label: "Speaker 1",
    span_count: 12,
    state: "anonymous",
  };
}

function boundCluster(): SessionSpeakerCluster {
  return {
    connection_number: 0,
    source_id: null,
    merged_speakers: [],
    suggested_self: true,
    cluster: {
      provider: "local-diarizer",
      timeline_id: "timeline-1",
      speaker_id: "spk-2",
    },
    label: "Alice",
    span_count: 3,
    state: "bound",
  };
}

function cluster(
  label: string,
  connection: number,
  state: SessionSpeakerCluster["state"] = "anonymous",
  count = 1,
  source = "input",
): SessionSpeakerCluster {
  return {
    ...anonCluster(),
    cluster: {
      provider: "deepgram",
      timeline_id: source + connection,
      speaker_id: label,
    },
    source_id: source,
    connection_number: connection,
    label,
    state,
    span_count: count,
  };
}

function memberOf(speaker: SessionSpeakerCluster) {
  return {
    cluster: speaker.cluster,
    original_label: speaker.label,
    connection_number: speaker.connection_number,
    span_count: speaker.span_count,
  };
}

/**
 * Install a scriptable backend over the mocked `invoke`. `list` serves the
 * current cluster list (fresh copies — the component must not be able to
 * mutate the fixtures); the four mutation commands record their args and
 * apply the edit to the list so the post-mutation re-read shows the change.
 */
function installBackend(initial: SessionSpeakerCluster[]) {
  let current = initial;
  const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
  let held: {
    promise: Promise<unknown>;
    resolve: (value: unknown) => void;
  } | null = null;
  let listGate: Promise<void> | undefined;
  let releaseList: (() => void) | undefined;
  let mutError: unknown = null;
  let successfulCallsBeforeFailure = 0;
  let listError: unknown = null;

  mockedInvoke.mockImplementation(async (cmd: unknown, args?: unknown) => {
    const record = {
      cmd: cmd as string,
      args: (args ?? {}) as Record<string, unknown>,
    };
    calls.push(record);
    if (cmd !== "list_session_speaker_clusters") {
      if (held) await held.promise;
      if (mutError !== null && successfulCallsBeforeFailure-- === 0) {
        const failure = mutError;
        mutError = null;
        throw typeof failure === "string" ? new Error(failure) : failure;
      }
    }
    switch (cmd) {
      case "list_session_speaker_clusters": {
        if (listError !== null) {
          throw typeof listError === "string"
            ? new Error(listError)
            : listError;
        }
        const snapshot = current.map((c) => ({ ...c }));
        if (listGate) await listGate;
        return snapshot;
      }
      case "relabel_speaker_cluster": {
        const a = record.args as unknown as {
          cluster: ClusterRef;
          label: string;
        };
        current = current.map((c) =>
          keyOf(c.cluster) === keyOf(a.cluster) ? { ...c, label: a.label } : c,
        );
        return 1;
      }
      case "mark_cluster_is_self":
      case "merge_speaker_clusters":
      case "separate_speaker_cluster":
      case "unbind_speaker_cluster": {
        if (cmd === "separate_speaker_cluster") {
          const key = keyOf(record.args.cluster as ClusterRef);
          const owner = current.find((c) =>
            c.merged_speakers.some((m) => keyOf(m.cluster) === key),
          );
          const member = owner?.merged_speakers.find(
            (m) => keyOf(m.cluster) === key,
          );
          if (owner && member) {
            current = [
              ...current.map((c) =>
                c === owner
                  ? {
                      ...c,
                      merged_speakers: c.merged_speakers.filter(
                        (m) => m !== member,
                      ),
                    }
                  : c,
              ),
              {
                ...anonCluster(),
                ...member,
                source_id: owner.source_id,
                label: member.original_label,
              },
            ];
          }
          return 0;
        }
        if (cmd === "merge_speaker_clusters") {
          const a = record.args as unknown as {
            cluster: ClusterRef;
            into: ClusterRef;
          };
          const target = current.find(
            (c) => keyOf(c.cluster) === keyOf(a.into),
          );
          const source = current.find(
            (c) => keyOf(c.cluster) === keyOf(a.cluster),
          );
          if (target && source) {
            current = current
              .filter((c) => keyOf(c.cluster) !== keyOf(a.cluster))
              .map((c) =>
                c === target
                  ? {
                      ...c,
                      merged_speakers: [
                        ...c.merged_speakers,
                        memberOf(source),
                        ...source.merged_speakers,
                      ],
                    }
                  : c,
              );
          }
        }
        if (cmd === "unbind_speaker_cluster") {
          const a = record.args as unknown as { cluster: ClusterRef };
          current = current.map((c) =>
            keyOf(c.cluster) === keyOf(a.cluster)
              ? {
                  ...c,
                  state: "anonymous",
                  suggested_self: false,
                  label: "Speaker 0",
                }
              : c,
          );
        }
        if (cmd === "mark_cluster_is_self") {
          const a = record.args as unknown as { cluster: ClusterRef };
          current = current.map((c) =>
            keyOf(c.cluster) === keyOf(a.cluster)
              ? { ...c, state: "user_confirmed" }
              : c,
          );
        }
        return 1;
      }
      default:
        return undefined;
    }
  });

  return {
    calls,
    replace(list: SessionSpeakerCluster[]) {
      current = list;
    },
    /** The row `<li>` a cluster label rendered into. */
    rowFor(label: string) {
      const span = screen.getByText(label, { selector: "span" });
      return span.closest("li") as HTMLLIElement;
    },
    listCalls() {
      return calls.filter((c) => c.cmd === "list_session_speaker_clusters");
    },
    commandCalls(cmd: string) {
      return calls.filter((c) => c.cmd === cmd);
    },
    failNextList(error: unknown) {
      listError = error;
    },
    /** Make the next mutation command reject with `error`. */
    holdNextList() {
      listGate = new Promise<void>((resolve) => {
        releaseList = resolve;
      });
      return () => {
        listGate = undefined;
        releaseList?.();
      };
    },
    failNextMutation(error: unknown, after = 0) {
      successfulCallsBeforeFailure = after;
      mutError = error;
    },
    /** Hold the next mutation open until `release()` (in-flight window). */
    holdNextMutation() {
      // Executor form (not `Promise.withResolvers`): this repo's tsconfig
      // lib is ES2022, which does not type the ES2024 helper.
      let resolve!: (value: unknown) => void;
      const promise = new Promise<unknown>((r) => {
        resolve = r;
      });
      held = { promise, resolve };
    },
    release() {
      held?.resolve(1);
      held = null;
    },
  };
}

interface EventHandlers {
  handlers: Map<string, (event: { payload: unknown }) => void>;
}

function captureListeners(): EventHandlers {
  const handlers = new Map<string, (event: { payload: unknown }) => void>();
  mockedListen.mockImplementation(async (name: unknown, handler: unknown) => {
    handlers.set(
      name as string,
      handler as (event: { payload: unknown }) => void,
    );
    return () => {
      if (handlers.get(name as string) === handler)
        handlers.delete(name as string);
    };
  });
  return { handlers };
}

function seedStore(
  overrides: Partial<ReturnType<typeof useAudioGraphStore.getState>> = {},
) {
  useAudioGraphStore.setState({
    isCapturing: false,
    hiddenSpeakerRestarts: null,
    getSessionId: vi.fn(async () => SESSION_ID),
    ...overrides,
  } as Parameters<typeof useAudioGraphStore.setState>[0]);
}

describe("SpeakerIdentityPanel", () => {
  beforeEach(() => {
    mockedInvoke.mockReset();
    mockedListen.mockReset();
    mockedListen.mockImplementation(async () => () => {});
    seedStore();
  });

  it("renders anonymous and bound clusters with binding-state badges, span counts, and the suggested-self hint", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);

    // Region is an accessible landmark by its own label.
    expect(
      screen.getByRole("region", { name: "Speaker identity" }),
    ).toBeInTheDocument();

    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));
    expect(
      screen.getByText("Speaker 1", { selector: "span" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Alice", { selector: "span" })).toBeInTheDocument();
    expect(screen.getByText("Anonymous")).toBeInTheDocument();
    expect(screen.getByText("Bound")).toBeInTheDocument();
    expect(screen.getByText("12 spans")).toBeInTheDocument();
    expect(screen.getByText("Suggested as you")).toBeInTheDocument();
    expect(screen.getByText("Anonymous").closest("li")).not.toContainHTML(
      "Not this person",
    );
  });

  it("reads the cluster list with camelCase sessionId args (never snake_case)", async () => {
    const backend = installBackend([anonCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));
    const listArgs = backend.listCalls().map((c) => c.args);
    for (const args of listArgs) {
      expect(args.sessionId).toBe(SESSION_ID);
      expect(args.session_id).toBeUndefined();
    }
  });

  it("renames a cluster via relabel_speaker_cluster and re-reads the refreshed label from the backend", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "Rename" }));

    const input = within(row).getByLabelText("New name for Speaker 1");
    fireEvent.change(input, { target: { value: "Bob" } });
    fireEvent.keyDown(input, { key: "Enter" });

    const relabels = backend.commandCalls("relabel_speaker_cluster");
    expect(relabels).toHaveLength(1);
    expect(relabels[0].args).toEqual({
      sessionId: SESSION_ID,
      cluster: anonCluster().cluster,
      label: "Bob",
    });

    // The display re-reads the ledger — the new label comes back from
    // `list_session_speaker_clusters`, not a local patch.
    await waitFor(() =>
      expect(screen.getByText("Bob", { selector: "span" })).toBeInTheDocument(),
    );
    expect(screen.getByText("Renamed to Bob")).toBeInTheDocument();
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(1));
  });

  it("rejects an empty rename without invoking the backend", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "Rename" }));
    const input = within(row).getByLabelText("New name for Speaker 1");
    fireEvent.change(input, { target: { value: "   " } });
    fireEvent.keyDown(input, { key: "Enter" });

    expect(screen.getByRole("alert").textContent).toMatch(
      /enter a name before saving/i,
    );
    expect(backend.commandCalls("relabel_speaker_cluster")).toHaveLength(0);
  });

  it("cancels the inline rename form with Escape", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "Rename" }));
    const input = within(row).getByLabelText("New name for Speaker 1");
    fireEvent.keyDown(input, { key: "Escape" });

    expect(
      within(row).queryByLabelText("New name for Speaker 1"),
    ).not.toBeInTheDocument();
    expect(backend.commandCalls("relabel_speaker_cluster")).toHaveLength(0);
  });

  it("marks a cluster as self via mark_cluster_is_self with camelCase args", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "This is me" }));

    const marks = backend.commandCalls("mark_cluster_is_self");
    expect(marks).toHaveLength(1);
    expect(marks[0].args).toEqual({
      sessionId: SESSION_ID,
      cluster: anonCluster().cluster,
    });
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toMatch(/marked as you/i),
    );
  });

  it("merges a cluster into another via merge_speaker_clusters once a target is picked", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    const select = within(row).getByRole("combobox", {
      name: "Same as which other speaker?",
    });
    // Merge stays disabled until a target is selected.
    const mergeButton = within(row).getByRole("button", { name: "Merge" });
    expect(mergeButton).toBeDisabled();

    fireEvent.change(select, {
      target: { value: keyOf(boundCluster().cluster) },
    });
    expect(mergeButton).toBeEnabled();
    fireEvent.click(mergeButton);

    const merges = backend.commandCalls("merge_speaker_clusters");
    expect(merges).toHaveLength(1);
    expect(merges[0].args).toEqual({
      sessionId: SESSION_ID,
      cluster: anonCluster().cluster,
      into: boundCluster().cluster,
    });
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toMatch(
        /clusters merged/i,
      ),
    );
  });

  it("offers unbind only for bound/user-confirmed clusters and unbinds with camelCase args", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const anonRow = backend.rowFor("Speaker 1");
    expect(
      within(anonRow).queryByRole("button", { name: "Not this person" }),
    ).not.toBeInTheDocument();

    const boundRow = backend.rowFor("Alice");
    fireEvent.click(
      within(boundRow).getByRole("button", { name: "Not this person" }),
    );

    const unbinds = backend.commandCalls("unbind_speaker_cluster");
    expect(unbinds).toHaveLength(1);
    expect(unbinds[0].args).toEqual({
      sessionId: SESSION_ID,
      cluster: boundCluster().cluster,
    });
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toMatch(
        /binding removed/i,
      ),
    );
  });

  it("surfaces a backend rejection in an alert region", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    backend.failNextMutation("set your display name first");
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "This is me" }));

    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toMatch(
        /set your display name first/i,
      ),
    );
  });

  it("disables every action while a mutation is in flight", async () => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    backend.holdNextMutation();
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "This is me" }));

    // The mutation is pending: every action button in the panel is disabled.
    // Re-query fresh inside `waitFor` — the busy re-render replaces the
    // button nodes, so a ref captured before the click would go stale.
    await waitFor(() => {
      const busyRow = backend.rowFor("Speaker 1");
      expect(
        within(busyRow).getByRole("button", { name: "Rename" }),
      ).toBeDisabled();
      expect(
        within(busyRow).getByRole("button", { name: "This is me" }),
      ).toBeDisabled();
    });

    backend.release();
    await waitFor(() =>
      expect(
        within(backend.rowFor("Speaker 1")).getByRole("button", {
          name: "This is me",
        }),
      ).toBeEnabled(),
    );
  });

  it("re-reads the cluster list when the backend emits a diarization-span-revision", async () => {
    const backend = installBackend([anonCluster()]);
    const { handlers } = captureListeners();
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));
    const listsBefore = backend.listCalls().length;

    act(() => {
      const handler = handlers.get("diarization-span-revision");
      expect(handler).toBeDefined();
      handler?.({ payload: { span_id: "s1", revision_number: 2 } });
    });

    await waitFor(() =>
      expect(backend.listCalls().length).toBeGreaterThan(listsBefore),
    );
  });

  it("offers only earlier confirmed names on this source, unused first, then by speech and name", async () => {
    const later = cluster("Speaker 4", 2);
    const earlier = cluster("Speaker 0", 0);
    const used = cluster("Used", 0, "user_confirmed", 99);
    used.merged_speakers = [memberOf(cluster("Speaker 3", 2))];
    const large = cluster("Large", 1, "user_confirmed", 12);
    large.merged_speakers = [memberOf(cluster("Speaker 6", 1))];
    const backend = installBackend([
      later,
      earlier,
      used,
      cluster("Low", 1, "user_confirmed"),
      large,
      cluster("Beta", 0, "user_confirmed", 5),
      cluster("Alpha", 1, "user_confirmed", 5),
      cluster("Elsewhere", 0, "user_confirmed", 90, "other"),
      cluster("Same connection", 2, "user_confirmed", 100),
    ]);
    render(<SpeakerIdentityPanel />);
    await screen.findByTestId("speaker-restart-notice");
    const row = within(backend.rowFor(later.label));
    expect(
      row.getAllByTestId("speaker-quick-link").map((b) => b.textContent),
    ).toEqual([
      "Same as Large",
      "Same as Alpha",
      "Same as Beta",
      "Same as Low",
    ]);
    expect(row.getByRole("combobox")).toHaveValue("");
    expect(row.getByRole("option", { name: "Used" })).toBeInTheDocument();
    expect(
      within(backend.rowFor(earlier.label)).queryByTestId("speaker-quick-link"),
    ).toBeNull();
  });

  it("excludes a confirmed name from another provider on the same source", async () => {
    const otherProvider = cluster(
      "Different provider",
      0,
      "user_confirmed",
      100,
    );
    otherProvider.cluster.provider = "local-diarizer";
    installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
      otherProvider,
    ]);
    render(<SpeakerIdentityPanel />);
    const links = await screen.findAllByTestId("speaker-quick-link");
    expect(links.map((link) => link.textContent)).toEqual([
      "Same as Confirmed",
    ]);
  });

  it("keeps an already used name available and offers it after unused names", async () => {
    const later = cluster("Speaker 4", 2);
    const used = cluster("Used", 0, "user_confirmed", 99);
    used.merged_speakers = [memberOf(cluster("Speaker 3", 2))];
    installBackend([used, later, cluster("Unused", 1, "user_confirmed")]);
    render(<SpeakerIdentityPanel />);
    expect(
      (await screen.findAllByTestId("speaker-quick-link")).map(
        (b) => b.textContent,
      ),
    ).toEqual(["Same as Unused", "Same as Used"]);
  });

  it("hides the notice until a later eligible connection, including across panel remounts", async () => {
    const { handlers } = captureListeners();
    const named = cluster("Earlier name", 1, "user_confirmed");
    const later = cluster("Speaker 3", 2);
    const backend = installBackend([named]);
    const update = (list: SessionSpeakerCluster[]) => {
      backend.replace(list);
      act(() => handlers.get("diarization-span-revision")?.({ payload: {} }));
    };
    const view = render(<SpeakerIdentityPanel />);
    await screen.findByText(named.label, { selector: "span" });
    expect(screen.queryByTestId("speaker-restart-notice")).toBeNull();
    update([
      named,
      cluster("Other input", 2, "anonymous", 1, "other"),
      cluster("Earlier", 0),
    ]);
    await screen.findByText("Other input", { selector: "span" });
    expect(screen.queryByTestId("speaker-restart-notice")).toBeNull();
    update([later, cluster("Suggested", 0, "suggested")]);
    await screen.findByText(later.label, { selector: "span" });
    expect(screen.queryByTestId("speaker-restart-notice")).toBeNull();
    update([later, named]);
    await screen.findByTestId("speaker-restart-notice");
    await userEvent.click(
      screen.getByRole("button", { name: "Hide the speaker names notice" }),
    );
    expect(screen.queryByTestId("speaker-restart-notice")).toBeNull();
    expect(screen.getByTestId("speaker-quick-link")).toHaveFocus();
    view.unmount();
    render(<SpeakerIdentityPanel />);
    await screen.findByTestId("speaker-quick-link");
    expect(screen.queryByTestId("speaker-restart-notice")).toBeNull();
    update([later, named, cluster("Speaker 5", 3)]);
    await screen.findByTestId("speaker-restart-notice");
    update([named]);
    await waitFor(() =>
      expect(screen.queryByTestId("speaker-restart-notice")).toBeNull(),
    );
  });

  it("links with the keyboard, focuses Undo and separates the member back to its card", async () => {
    const user = userEvent.setup();
    const later = cluster("Speaker 2", 1);
    const target = cluster("Confirmed", 0, "user_confirmed");
    const backend = installBackend([later, target]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByRole("button", {
      name: "Same as Confirmed: link Speaker 2",
    });
    for (let i = 0; i < 12 && document.activeElement !== button; i++)
      await user.tab();
    expect(button).toHaveFocus();
    await user.keyboard("{Enter}");
    const undo = await screen.findByRole("button", {
      name: "Undo the link between Speaker 2 and Confirmed",
    });
    expect(
      backend.commandCalls("merge_speaker_clusters").map((c) => c.args),
    ).toEqual([
      { sessionId: SESSION_ID, cluster: later.cluster, into: target.cluster },
    ]);
    expect(undo).toHaveFocus();
    expect(screen.getByRole("status")).toHaveTextContent(
      "Speaker 2 is now linked to Confirmed.",
    );
    await screen.findByTestId("speaker-member-separate");
    await user.keyboard(" ");
    await waitFor(() => expect(backend.rowFor(later.label)).toHaveFocus());
    expect(
      backend.commandCalls("separate_speaker_cluster").map((c) => c.args),
    ).toEqual([{ sessionId: SESSION_ID, cluster: later.cluster }]);
    expect(screen.getByRole("status")).toHaveTextContent(
      "Speaker 2 is separate from Confirmed again.",
    );
  });

  it("keeps Separate after unlinking the group from its person", async () => {
    const later = cluster("Speaker 2", 1);
    const backend = installBackend([
      later,
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    await screen.findByTestId("speaker-link-undo");
    await userEvent.click(
      screen.getByRole("button", { name: "Not this person" }),
    );
    const separate = await screen.findByRole("button", {
      name: "Separate Speaker 2 from Speaker 0",
    });
    await userEvent.click(separate);
    await waitFor(() => expect(backend.rowFor(later.label)).toHaveFocus());
    expect(
      backend.commandCalls("separate_speaker_cluster")[0].args.cluster,
    ).toEqual(later.cluster);
  });

  it.each([
    1, 2,
  ])("undoes a link with %i additional group members", async (count) => {
    const group = cluster("Speaker 2", 1);
    const others = Array.from({ length: count }, (_, i) =>
      cluster(`Speaker ${3 + i}`, 1),
    );
    group.merged_speakers = others.map(memberOf);
    const backend = installBackend([
      group,
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    const undo = await screen.findByTestId("speaker-link-undo");
    expect(screen.getAllByTestId("speaker-member-separate")).toHaveLength(
      1 + count,
    );
    await userEvent.click(undo);
    await waitFor(() => expect(backend.rowFor(group.label)).toHaveFocus());
    expect(
      backend
        .commandCalls("separate_speaker_cluster")
        .map((c) => c.args.cluster),
    ).toEqual([group, ...others].map((c) => c.cluster));
    for (const c of others)
      expect(
        screen.getByRole("listitem", { name: c.label }),
      ).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent(
      `Speaker 2 and ${count} linked speaker${count === 1 ? "" : "s"} are separate from Confirmed again.`,
    );
  });

  it("clears a partially completed Undo and leaves the remaining Separate action", async () => {
    const group = cluster("Speaker 2", 1);
    group.merged_speakers = [memberOf(cluster("Speaker 3", 1))];
    const backend = installBackend([
      group,
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    const undo = await screen.findByTestId("speaker-link-undo");
    backend.failNextMutation("speaker_cluster_unknown", 1);
    await userEvent.click(undo);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      en.speakerIdentity.reconnect.errors.speaker_cluster_unknown,
    );
    await screen.findByRole("listitem", { name: group.label });
    expect(screen.queryByTestId("speaker-link-undo")).toBeNull();
    expect(screen.getByTestId("speaker-member-separate")).toHaveAccessibleName(
      "Separate Speaker 3 from Confirmed",
    );
    expect(screen.getByRole("status")).toBeEmptyDOMElement();
  });

  it("reads revisions received during a refused edit", async () => {
    const { handlers } = captureListeners();
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByTestId("speaker-quick-link");
    backend.holdNextMutation();
    fireEvent.click(button);
    backend.replace([cluster("New speaker", 2)]);
    act(() => handlers.get("diarization-span-revision")?.({ payload: {} }));
    backend.failNextMutation("unknown speaker cluster");
    backend.release();
    await screen.findByRole("alert");
    await screen.findByRole("listitem", { name: "New speaker" });
  });

  it("reads again when a revision arrives after the edit's list snapshot", async () => {
    const { handlers } = captureListeners();
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByTestId("speaker-quick-link");
    const release = backend.holdNextList();
    const before = backend.listCalls().length;
    fireEvent.click(button);
    await waitFor(() => expect(backend.listCalls()).toHaveLength(before + 1));
    backend.replace([cluster("New speaker", 2)]);
    act(() => handlers.get("diarization-span-revision")?.({ payload: {} }));
    release();
    await screen.findByRole("listitem", { name: "New speaker" });
  });

  it("respects focus moved elsewhere while a command is pending", async () => {
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(
      <>
        <SpeakerIdentityPanel />
        <button type="button">Elsewhere</button>
      </>,
    );
    backend.holdNextMutation();
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    const elsewhere = screen.getByRole("button", { name: "Elsewhere" });
    elsewhere.focus();
    backend.release();
    await screen.findByTestId("speaker-link-undo");
    expect(elsewhere).toHaveFocus();
  });

  it("focuses the panel when Hide has no enabled quick link", async () => {
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    backend.holdNextMutation();
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    await userEvent.click(
      screen.getByRole("button", { name: "Hide the speaker names notice" }),
    );
    expect(
      screen.getByRole("region", { name: "Speaker identity" }),
    ).toHaveFocus();
    backend.release();
    await screen.findByTestId("speaker-link-undo");
    expect(
      screen.getByRole("region", { name: "Speaker identity" }),
    ).toHaveFocus();
  });

  it("refreshes on session rotation while idle and clears the previous Undo and status", async () => {
    let id = SESSION_ID;
    seedStore({ getSessionId: async () => id });
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    await userEvent.click(await screen.findByTestId("speaker-quick-link"));
    await screen.findByTestId("speaker-link-undo");
    expect(screen.getByRole("status")).not.toBeEmptyDOMElement();
    id = "next";
    backend.replace([cluster("New speaker", 0)]);
    act(() =>
      useAudioGraphStore.setState((s) => ({
        pipelineStatus: {
          ...s.pipelineStatus,
          session: { id, epoch: s.pipelineStatus.session.epoch + 1 },
        },
      })),
    );
    await screen.findByRole("listitem", { name: "New speaker" });
    expect(screen.queryByTestId("speaker-link-undo")).toBeNull();
    expect(screen.getByRole("status")).toBeEmptyDOMElement();
  });

  it.each([
    [
      "invalid or reserved speaker name",
      "That name cannot be used. Choose another.",
    ],
    [
      "unknown speaker cluster",
      en.speakerIdentity.reconnect.errors.speaker_cluster_unknown,
    ],
    [
      "unknown surviving speaker cluster",
      en.speakerIdentity.reconnect.errors.speaker_cluster_unknown,
    ],
    [
      "unknown speaker cluster details",
      en.speakerIdentity.reconnect.errors.generic,
    ],
  ])("explains a refused edit for %s and refreshes without an event", async (error, message) => {
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    const quick = await screen.findByTestId("speaker-quick-link");
    backend.failNextMutation(error);
    backend.replace([cluster("New speaker", 0)]);
    if (error === "invalid or reserved speaker name") {
      const row = within(backend.rowFor("Next"));
      fireEvent.click(row.getByRole("button", { name: "Rename" }));
      fireEvent.change(row.getByRole("textbox"), {
        target: { value: "Speaker 9" },
      });
      fireEvent.click(row.getByRole("button", { name: "Save name" }));
    } else fireEvent.click(quick);
    expect(await screen.findByRole("alert")).toHaveTextContent(message);
    await screen.findByRole("listitem", { name: "New speaker" });
  });

  it("separates a saved member without an Undo message and focuses its restored card", async () => {
    const later = cluster("Speaker 2", 1);
    const target = cluster("Confirmed", 0, "user_confirmed");
    target.merged_speakers = [memberOf(later)];
    const backend = installBackend([target]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByRole("button", {
      name: "Separate Speaker 2 from Confirmed",
    });
    expect(screen.queryByTestId("speaker-link-undo")).toBeNull();
    await userEvent.click(button);
    await waitFor(() => expect(backend.rowFor(later.label)).toHaveFocus());
    expect(backend.commandCalls("separate_speaker_cluster")[0].args).toEqual({
      sessionId: SESSION_ID,
      cluster: later.cluster,
    });
  });

  it.each([
    "speaker_session_changed",
    "speaker_cluster_unknown",
    "speaker_not_linked",
    "speaker_edit_not_saved",
    "private failure",
  ] as const)("translates the rejection %s without printing the backend text", async (code) => {
    const target = cluster("Confirmed", 0, "user_confirmed");
    target.merged_speakers = [memberOf(cluster("Speaker 2", 1))];
    const backend = installBackend([target]);
    backend.failNextMutation(code);
    render(<SpeakerIdentityPanel />);
    await userEvent.click(await screen.findByTestId("speaker-member-separate"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe(
      en.speakerIdentity.reconnect.errors[
        code === "private failure" ? "generic" : code
      ],
    );
    expect(alert.textContent).not.toContain(code);
  });

  it("reads the ledger once for each relabel batch, including duplicate final notifications", async () => {
    const backend = installBackend([anonCluster()]);
    const { handlers } = captureListeners();
    render(<SpeakerIdentityPanel />);
    await screen.findByText("Speaker 1", { selector: "span" });
    const start = backend.listCalls().length;
    const emit = (id: string, index: number) =>
      handlers.get("diarization-span-revision")?.({
        payload: { identity: { batch: { batch_id: id, index, len: 100 } } },
      });
    act(() => {
      for (let i = 0; i < 99; i++) emit("merge", i);
    });
    expect(backend.listCalls().length).toBe(start);
    await act(async () => {
      emit("merge", 99);
      emit("merge", 99);
    });
    expect(backend.listCalls().length).toBe(start + 1);
    await act(async () => {
      for (let i = 0; i < 100; i++) emit("split", i);
    });
    expect(backend.listCalls().length).toBe(start + 2);
  });

  it("shares the command refresh with its batch when revisions arrive before the link reply", async () => {
    const { handlers } = captureListeners();
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Earlier name", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByTestId("speaker-quick-link");
    const before = backend.listCalls().length;
    backend.holdNextMutation();
    fireEvent.click(button);
    await act(async () => {
      for (let i = 0; i < 4; i++)
        handlers.get("diarization-span-revision")?.({
          payload: {
            identity: { batch: { batch_id: "link", index: i, len: 4 } },
          },
        });
      backend.release();
    });
    await screen.findByTestId("speaker-link-undo");
    expect(backend.listCalls().length).toBe(before + 1);
  });

  it("does not read a locally edited batch again when its missing terminal event times out", async () => {
    const { handlers } = captureListeners();
    const backend = installBackend([
      cluster("Next", 1),
      cluster("Confirmed", 0, "user_confirmed"),
    ]);
    render(<SpeakerIdentityPanel />);
    const button = await screen.findByTestId("speaker-quick-link");
    const before = backend.listCalls().length;
    vi.useFakeTimers();
    try {
      fireEvent.click(button);
      await act(async () => {
        handlers.get("diarization-span-revision")?.({
          payload: {
            identity: { batch: { batch_id: "local", index: 0, len: 2 } },
          },
        });
        await vi.advanceTimersByTimeAsync(100);
      });
      expect(screen.getByTestId("speaker-link-undo")).toBeInTheDocument();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
      });
      expect(backend.listCalls()).toHaveLength(before + 1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("refreshes an incomplete batch once if the terminal event is missing", async () => {
    const { handlers } = captureListeners();
    const backend = installBackend([anonCluster()]);
    render(<SpeakerIdentityPanel />);
    await screen.findByText("Speaker 1", { selector: "span" });
    const before = backend.listCalls().length;
    const emit = (index: number) =>
      handlers.get("diarization-span-revision")?.({
        payload: {
          identity: { batch: { batch_id: "partial", index, len: 3 } },
        },
      });
    act(() => {
      emit(0);
      emit(1);
    });
    await waitFor(() => expect(backend.listCalls().length).toBe(before + 1));
    await act(async () => emit(2));
    expect(backend.listCalls().length).toBe(before + 1);
  });

  it.each([
    "en",
    "pt",
  ] as const)("starts each reconnect action's accessible name with its visible %s label", (language) => {
    const copy = i18n.getFixedT(
      language,
      "translation",
      "speakerIdentity.reconnect",
    );
    const values = { speaker: "Speaker 2", name: "Confirmed" };
    for (const [visible, accessible] of [
      ["sameAs", "link"],
      ["hide", "hideLabel"],
      ["undo", "undoLabel"],
      ["separate", "separateLabel"],
    ] as const) {
      expect(copy(accessible, values).startsWith(copy(visible, values))).toBe(
        true,
      );
    }
  });

  it("includes Portuguese and English copy for every reconnect label and error", () => {
    for (const key of Object.keys(en.speakerIdentity.reconnect)
      .filter((key) => key !== "errors")
      .concat(
        Object.keys(en.speakerIdentity.reconnect.errors).map(
          (key) => `errors.${key}`,
        ),
      )) {
      const path = `speakerIdentity.reconnect.${key}`;
      expect(i18n.getResource("en", "translation", path)).toEqual(
        expect.any(String),
      );
      expect(i18n.getResource("pt", "translation", path)).toEqual(
        expect.any(String),
      );
      expect(i18n.getResource("pt", "translation", path)).not.toBe(
        i18n.getResource("en", "translation", path),
      );
    }
    expect(Object.keys(pt.speakerIdentity.reconnect).sort()).toEqual(
      Object.keys(en.speakerIdentity.reconnect).sort(),
    );
  });

  it("renders the idle empty state and issues no cluster commands while there is no session", async () => {
    seedStore({ getSessionId: vi.fn(async () => "") });
    const backend = installBackend([anonCluster()]);
    render(<SpeakerIdentityPanel />);

    await waitFor(() =>
      expect(
        screen.getByText(/start or load a session to name its speakers/i),
      ).toBeInTheDocument(),
    );
    expect(backend.calls).toHaveLength(0);
  });

  it("surfaces a failed cluster-list read in an alert region", async () => {
    const backend = installBackend([anonCluster()]);
    backend.failNextList({ code: "speaker_session_changed" });
    render(<SpeakerIdentityPanel />);

    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toBe(
        en.speakerIdentity.reconnect.errors.speaker_session_changed,
      ),
    );
    // Still a usable surface: the empty copy renders alongside the error.
    expect(
      screen.getByText(/no speaker clusters in this session yet/i),
    ).toBeInTheDocument();
  });

  it.each([
    [
      { code: "speaker_session_changed" },
      en.speakerIdentity.reconnect.errors.speaker_session_changed,
    ],
    [
      { code: "speaker_cluster_unknown" },
      en.speakerIdentity.reconnect.errors.speaker_cluster_unknown,
    ],
    [
      { code: "speaker_not_linked" },
      en.speakerIdentity.reconnect.errors.speaker_not_linked,
    ],
    [
      { code: "speaker_edit_not_saved" },
      en.speakerIdentity.reconnect.errors.speaker_edit_not_saved,
    ],
    [
      { code: "speaker_invalid_name" },
      en.speakerIdentity.reconnect.errors.invalidName,
    ],
    [
      { code: "speaker_self_name_missing" },
      en.speakerIdentity.reconnect.errors.self,
    ],
    [
      { code: "speaker_state_unavailable" },
      en.speakerIdentity.reconnect.errors.generic,
    ],
    // The write may have landed: not the text that says nothing was changed.
    [
      { code: "speaker_edit_outcome_unknown" },
      en.speakerIdentity.reconnect.errors.generic,
    ],
  ])("translates structured AppError payload %o without leaking codes", async (payload, message) => {
    const backend = installBackend([anonCluster(), boundCluster()]);
    backend.failNextMutation(payload);
    render(<SpeakerIdentityPanel />);
    await waitFor(() => expect(backend.listCalls().length).toBeGreaterThan(0));

    const row = backend.rowFor("Speaker 1");
    fireEvent.click(within(row).getByRole("button", { name: "This is me" }));

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe(message);
    expect(alert.textContent).not.toContain(payload.code);
  });
});
