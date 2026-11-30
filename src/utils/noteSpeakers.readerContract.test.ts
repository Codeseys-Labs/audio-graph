import { beforeEach, describe, expect, it } from "vitest";
import {
  notesToOutline,
  outlineToMarkdown,
} from "../components/workspace/liveDocumentModel";
import { useAudioGraphStore } from "../store";
import { NO_PIPELINE_STATUS } from "../store/captureFacts";
import { snapshot } from "../test/captureBackend";
import fixture from "../test/fixtures/note-speaker-reader-contract.json";
import type { ProjectionOperation, ProjectionPatch } from "../types";
import { renderNoteText } from "./noteSpeakers";

type PatchCase = (typeof fixture.patches)[number];

/** Narrow the three fixture operation tags without casting JSON to app types. */
function projectionPatch(testCase: PatchCase): ProjectionPatch {
  const operations: ProjectionOperation[] = testCase.patch.operations.map(
    (operation) => {
      switch (operation.type) {
        case "upsert_note": {
          if (
            !("id" in operation) ||
            typeof operation.id !== "string" ||
            !("title" in operation) ||
            typeof operation.title !== "string" ||
            !("body" in operation) ||
            typeof operation.body !== "string" ||
            !("tags" in operation) ||
            !Array.isArray(operation.tags) ||
            !operation.tags.every((tag) => typeof tag === "string")
          ) {
            throw new Error("Invalid upsert_note reader fixture");
          }
          return {
            type: "upsert_note",
            id: operation.id,
            title: operation.title,
            body: operation.body,
            tags: operation.tags,
            speaker_refs:
              "speaker_refs" in operation ? operation.speaker_refs : undefined,
          };
        }
        case "upsert_note_block": {
          if (
            !("note_id" in operation) ||
            typeof operation.note_id !== "string" ||
            !("block_id" in operation) ||
            typeof operation.block_id !== "string" ||
            !("text" in operation) ||
            typeof operation.text !== "string"
          ) {
            throw new Error("Invalid upsert_note_block reader fixture");
          }
          return {
            type: "upsert_note_block",
            note_id: operation.note_id,
            block_id: operation.block_id,
            text: operation.text,
          };
        }
        case "replace_note_text": {
          if (
            !("note_id" in operation) ||
            typeof operation.note_id !== "string" ||
            !("block_id" in operation) ||
            typeof operation.block_id !== "string" ||
            !("search" in operation) ||
            typeof operation.search !== "string" ||
            !("replace" in operation) ||
            typeof operation.replace !== "string"
          ) {
            throw new Error("Invalid replace_note_text reader fixture");
          }
          return {
            type: "replace_note_text",
            note_id: operation.note_id,
            block_id: operation.block_id,
            search: operation.search,
            replace: operation.replace,
          };
        }
        default:
          throw new Error("Unsupported reader fixture operation");
      }
    },
  );
  return { ...testCase.patch, kind: "notes", operations };
}

function applyFixturePatch(testCase: PatchCase): void {
  useAudioGraphStore.getState().addProjectionPatch(projectionPatch(testCase));
}

beforeEach(() => {
  useAudioGraphStore.setState({
    samplePreviewActive: false,
    pipelineStatus: NO_PIPELINE_STATUS,
    noteSpeakerLabels: null,
    materializedNotes: null,
    sessionProjectionEvents: [],
  });
});

describe("issue #257 shared reader fixture", () => {
  it("runs the same patch lifecycle through the production frontend reducer", () => {
    useAudioGraphStore.setState({
      materializedNotes: {
        schema_version: 1,
        session_id: fixture.sessionId,
        last_sequence: 0,
        notes: [],
      },
    });

    for (const testCase of fixture.patches) {
      applyFixturePatch(testCase);
      const note = useAudioGraphStore.getState().materializedNotes?.notes[0];
      expect(note?.title).toBe(testCase.expected.title);
      expect(note?.body).toBe(testCase.expected.body);
      expect(note?.title_speaker_refs?.length ?? 0).toBe(
        testCase.expected.titleRefCount,
      );
      expect(
        note?.blocks?.map((block) => block.speaker_refs?.length ?? 0),
      ).toEqual(testCase.expected.blockRefCounts);
    }
  });

  it.each(fixture.renderCases)("$name", (testCase) => {
    const refs = testCase.refs.map((reference) => ({
      ...reference,
      anchor: fixture.anchor,
    }));
    const labels: Record<string, string> = {};
    for (const [key, value] of Object.entries(testCase.labels)) {
      if (typeof value !== "string") {
        throw new Error("Invalid render label fixture");
      }
      labels[key] = value;
    }
    expect(renderNoteText(testCase.text, refs, labels)).toBe(testCase.expected);
  });

  it("never resolves names in unmarked prose", () => {
    const examples = [
      '`Speaker 1` said "Speaker 1"',
      "Speaker 1 AND 2",
      "1. Speaker 1\n2. Orador 2\n3. المتحدث 1",
      "Speaker 1's and, on the opposite wall, 2's",
      "Speaker E1 and E1 Speaker 2",
      "{{s:71f5-eb1771af}} is ordinary unmarked text here",
    ];
    const labels = {
      [fixture.anchorKey]: "Ada",
      "other-key": "Bo",
    };
    for (const text of examples) {
      expect(renderNoteText(text, [], labels)).toBe(text);
    }
  });
});

describe("note speaker label event fence", () => {
  it("drops stale and other-session events but applies an equal revision", () => {
    useAudioGraphStore.setState({
      pipelineStatus: snapshot({
        session: { id: "reader-live", epoch: 0 },
      }),
    });
    const store = useAudioGraphStore.getState();
    store.setNoteSpeakerLabels({
      session_id: "reader-live",
      speaker_revision: 10,
      labels: { [fixture.anchorKey]: "Ada" },
    });
    store.setNoteSpeakerLabels({
      session_id: "reader-live",
      speaker_revision: 9,
      labels: { [fixture.anchorKey]: "Stale Name" },
    });
    expect(useAudioGraphStore.getState().noteSpeakerLabels).toEqual({
      sessionId: "reader-live",
      speakerRevision: 10,
      labels: { [fixture.anchorKey]: "Ada" },
    });

    store.setNoteSpeakerLabels({
      session_id: "reader-other",
      speaker_revision: 11,
      labels: { [fixture.anchorKey]: "Other Session" },
    });
    expect(
      useAudioGraphStore.getState().noteSpeakerLabels?.speakerRevision,
    ).toBe(10);

    store.setNoteSpeakerLabels({
      session_id: "reader-live",
      speaker_revision: 10,
      labels: { [fixture.anchorKey]: "Grace" },
    });
    expect(useAudioGraphStore.getState().noteSpeakerLabels).toEqual({
      sessionId: "reader-live",
      speakerRevision: 10,
      labels: { [fixture.anchorKey]: "Grace" },
    });
  });

  it("drops an event before any pipeline snapshot admits its session", () => {
    useAudioGraphStore.getState().setNoteSpeakerLabels({
      session_id: "reader-live",
      speaker_revision: 1,
      labels: { [fixture.anchorKey]: "Ada" },
    });
    expect(useAudioGraphStore.getState().noteSpeakerLabels).toBeNull();
  });
});

describe("live document reader", () => {
  it("changes display and copied Markdown without a stored-content revision", () => {
    applyFixturePatch(fixture.patches[0]);
    const notes = useAudioGraphStore.getState().materializedNotes;
    const anonymous = notesToOutline(null, notes);
    const named = notesToOutline(anonymous, notes, {
      [fixture.anchorKey]: "Ada",
    });
    const anonymousNode = anonymous.sections[0].nodes[0];
    const namedNode = named.sections[0].nodes[0];

    expect(namedNode.lead).toBe("Ada plans");
    expect(namedNode.text).toBe("😀 é Ada will send it.");
    expect(named.changedNodeIds).toEqual([]);
    expect(namedNode.revisions).toBe(anonymousNode.revisions);
    expect(namedNode.changedAtSeq).toBe(anonymousNode.changedAtSeq);
    const markdown = outlineToMarkdown(named);
    expect(markdown).toContain("**Ada plans** 😀 é Ada will send it.");
    expect(markdown).not.toContain("Speaker 1");
  });
});
