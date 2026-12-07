import { beforeEach, describe, expect, it } from "vitest";
import fixture from "../test/fixtures/graph-speaker-origin-contract.json";
import type {
  ClusterRef,
  GraphNodeDraft,
  ProjectionOperation,
  ProjectionPatch,
} from "../types";
import { useAudioGraphStore } from "./index";

/**
 * #735, write side: the front end's reducer applies the patches of the
 * fixture `graph_speaker_origin_contract_tests.rs` applies in Rust, and both
 * must reach the same expected graph, node for node and edge for edge.
 */

type FixtureOperation = (typeof fixture.patches)[number]["operations"][number];

function text(value: unknown, field: string): string {
  if (typeof value !== "string") throw new Error(`Invalid ${field}`);
  return value;
}

function optionalText(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function origin(value: unknown): ClusterRef | null {
  if (value == null) return null;
  if (
    typeof value !== "object" ||
    !("provider" in value) ||
    !("timeline_id" in value) ||
    !("speaker_id" in value)
  ) {
    throw new Error("Invalid speaker origin");
  }
  return {
    provider: text(value.provider, "provider"),
    timeline_id: text(value.timeline_id, "timeline_id"),
    speaker_id: text(value.speaker_id, "speaker_id"),
  };
}

function field(operation: FixtureOperation, name: string): unknown {
  return name in operation
    ? (operation as Record<string, unknown>)[name]
    : undefined;
}

/** Narrow the fixture's operations without casting JSON to app types. */
function operation(op: FixtureOperation): ProjectionOperation {
  switch (op.type) {
    case "upsert_graph_node": {
      const speakerOrigin = origin(field(op, "speaker_origin"));
      return {
        type: "upsert_graph_node",
        id: text(field(op, "id"), "id"),
        name: text(field(op, "name"), "name"),
        entity_type: text(field(op, "entity_type"), "entity_type"),
        description: optionalText(field(op, "description")),
        ...(speakerOrigin ? { speaker_origin: speakerOrigin } : {}),
      };
    }
    case "upsert_graph_edge":
      return {
        type: "upsert_graph_edge",
        id: text(field(op, "id"), "id"),
        source: text(field(op, "source"), "source"),
        target: text(field(op, "target"), "target"),
        relation_type: text(field(op, "relation_type"), "relation_type"),
        label: optionalText(field(op, "label")),
        weight: Number(field(op, "weight")),
      };
    case "merge_graph_nodes":
      return {
        type: "merge_graph_nodes",
        source_id: text(field(op, "source_id"), "source_id"),
        target_id: text(field(op, "target_id"), "target_id"),
      };
    case "invalidate_graph_node":
      return {
        type: "invalidate_graph_node",
        id: text(field(op, "id"), "id"),
      };
    case "split_graph_node": {
      const replacements = field(op, "replacement_nodes");
      if (!Array.isArray(replacements)) throw new Error("Invalid split");
      const nodes: GraphNodeDraft[] = replacements.map(
        (replacement: Record<string, unknown>) => ({
          id: text(replacement.id, "id"),
          name: text(replacement.name, "name"),
          entity_type: text(replacement.entity_type, "entity_type"),
          description: optionalText(replacement.description),
        }),
      );
      return {
        type: "split_graph_node",
        id: text(field(op, "id"), "id"),
        replacement_nodes: nodes,
      };
    }
    default:
      throw new Error("Unsupported graph fixture operation");
  }
}

function patch(testCase: (typeof fixture.patches)[number]): ProjectionPatch {
  return {
    sequence: testCase.sequence,
    kind: "graph",
    llm_request_id: `graph-origin-request-${testCase.sequence}`,
    basis: {},
    operations: testCase.operations.map(operation),
    confidence: 0.8,
    provenance: {},
    created_at_ms: 1_700_000_000_000 + testCase.sequence,
  };
}

beforeEach(() => {
  useAudioGraphStore.setState({
    samplePreviewActive: false,
    materializedProjectionGraph: null,
    sessionProjectionEvents: [],
  });
});

describe("issue #735 shared graph speaker origin fixture", () => {
  it("applies the same patches to the same graph as the Rust backend", () => {
    for (const testCase of fixture.patches) {
      useAudioGraphStore.getState().addProjectionPatch(patch(testCase));
    }
    const graph = useAudioGraphStore.getState().materializedProjectionGraph;
    expect(
      graph?.nodes.map((node) => ({
        id: node.id,
        name: node.name,
        entity_type: node.entity_type,
        active: node.valid_until_ms == null,
        speaker_origin: node.speaker_origin ?? null,
      })),
    ).toEqual(fixture.expected.nodes);
    expect(
      graph?.edges.map((edge) => ({
        id: edge.id,
        source: edge.source,
        target: edge.target,
        relation_type: edge.relation_type,
        active: edge.valid_until_ms == null,
      })),
    ).toEqual(fixture.expected.edges);
    expect(graph?.id_aliases).toEqual(fixture.expected.idAliases);
  });

  it("leaves no origin key on a node that was never tied", () => {
    for (const testCase of fixture.patches) {
      useAudioGraphStore.getState().addProjectionPatch(patch(testCase));
    }
    const graph = useAudioGraphStore.getState().materializedProjectionGraph;
    const topic = graph?.nodes.find((node) => node.id === "n-topic");
    expect(topic && "speaker_origin" in topic).toBe(false);
  });
});
