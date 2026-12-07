//! Contract tests for #735, write side: graph nodes tied to speaker origins.
//! The fixture is shared with `src/store/graphSpeakerOrigin.contract.test.ts`,
//! which applies the same patches through the front end's reducer, so both
//! apply paths are held to one expected graph, node for node and edge for
//! edge.
use crate::identity::ClusterRef;
use crate::projections::{
    DiarizationSpanRevision, MaterializedGraph, MaterializedGraphNode, MaterializedProjectionState,
    ProjectionBasis, ProjectionKind, ProjectionOperation, ProjectionPatch, ProjectionProvenance,
    SpeakerTimeline,
};
use crate::timeline::test_support::anonymous_turn;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    session_id: String,
    patches: Vec<FixturePatch>,
    expected: Expected,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixturePatch {
    name: String,
    sequence: u64,
    refused_tied_merges: u32,
    operations: Vec<ProjectionOperation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expected {
    nodes: Vec<ExpectedNode>,
    edges: Vec<ExpectedEdge>,
    id_aliases: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct ExpectedNode {
    id: String,
    name: String,
    entity_type: String,
    active: bool,
    speaker_origin: Option<ClusterRef>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct ExpectedEdge {
    id: String,
    source: String,
    target: String,
    relation_type: String,
    active: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(
        "../../src/test/fixtures/graph-speaker-origin-contract.json"
    ))
    .expect("parse graph speaker origin fixture")
}

fn patch(sequence: u64, operations: Vec<ProjectionOperation>) -> ProjectionPatch {
    let (event, _, _) = anonymous_turn("graph-origin-basis", "mic", 1.0);
    ProjectionPatch {
        route: None,
        sequence,
        kind: ProjectionKind::Graph,
        llm_request_id: format!("graph-origin-request-{sequence}"),
        basis: ProjectionBasis::from_transcript_events(&[event]),
        operations,
        confidence: 0.8,
        provenance: ProjectionProvenance {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            prompt_id: "graph-v1".to_string(),
            route_id: None,
            model_source: crate::llm::route::ModelIdentitySource::Requested,
            model_placement: None,
        },
        queued_at_ms: None,
        generation_latency_ms: None,
        apply_latency_ms: None,
        basis_currency_at_apply: None,
        created_at_ms: 1_700_000_000_000 + sequence,
    }
}

fn fixture_patches(fixture: &Fixture) -> Vec<ProjectionPatch> {
    fixture
        .patches
        .iter()
        .map(|case| patch(case.sequence, case.operations.clone()))
        .collect()
}

fn summary(graph: &MaterializedGraph) -> (Vec<ExpectedNode>, Vec<ExpectedEdge>) {
    let nodes = graph
        .nodes
        .iter()
        .map(|node| ExpectedNode {
            id: node.id.clone(),
            name: node.name.clone(),
            entity_type: node.entity_type.clone(),
            active: node.valid_until_ms.is_none(),
            speaker_origin: node.speaker_origin.clone(),
        })
        .collect();
    let edges = graph
        .edges
        .iter()
        .map(|edge| ExpectedEdge {
            id: edge.id.clone(),
            source: edge.source.clone(),
            target: edge.target.clone(),
            relation_type: edge.relation_type.clone(),
            active: edge.valid_until_ms.is_none(),
        })
        .collect();
    (nodes, edges)
}

/// Acceptance 3 to 6 and 8: the shared fixture gives the expected graph, and
/// each patch refuses exactly the merges the fixture names.
#[test]
fn shared_fixture_ties_renames_and_refuses_merges_like_the_front_end() {
    let fixture = fixture();
    let mut graph = MaterializedGraph::new(&fixture.session_id);
    for (case, patch) in fixture.patches.iter().zip(fixture_patches(&fixture)) {
        let refused = graph
            .apply_patch_counted(&patch, None)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(refused, case.refused_tied_merges, "{}", case.name);
    }
    let (nodes, edges) = summary(&graph);
    assert_eq!(nodes, fixture.expected.nodes);
    assert_eq!(edges, fixture.expected.edges);
    assert_eq!(graph.id_aliases, fixture.expected.id_aliases);
}

/// Acceptance 7, first half: patches that carry origins keep them through the
/// log's JSON and replay to the graph the live apply produced.
#[test]
fn patches_with_origins_replay_to_the_live_graph() {
    let fixture = fixture();
    let patches = fixture_patches(&fixture);
    let mut live = MaterializedGraph::new(&fixture.session_id);
    for patch in &patches {
        live.apply_patch(patch, None).expect("live apply");
    }
    let logged: Vec<ProjectionPatch> = patches
        .iter()
        .map(|patch| {
            let json = serde_json::to_string(patch).expect("serialize patch");
            serde_json::from_str(&json).expect("deserialize patch")
        })
        .collect();
    assert_eq!(logged, patches, "the origin survives the log's JSON");
    let replayed =
        MaterializedProjectionState::replay_accepted_patches(&fixture.session_id, logged)
            .expect("replay");
    assert_eq!(replayed.graph, live);
    assert_eq!(
        serde_json::to_vec(&replayed.graph).unwrap(),
        serde_json::to_vec(&live).unwrap()
    );
}

/// Acceptance 7, second half: a patch and a node saved before the field
/// existed read back without an origin and serialize to the same bytes, so
/// the hash-chained log and a stored snapshot compare as before.
#[test]
fn records_without_an_origin_keep_their_bytes() {
    let operation = r#"{"type":"upsert_graph_node","id":"n1","name":"Speaker 1","entity_type":"Person","description":null,"evidence":{"claim_class":"grounded_inference","span_id":"span-1"}}"#;
    let parsed: ProjectionOperation = serde_json::from_str(operation).unwrap();
    assert!(matches!(
        &parsed,
        ProjectionOperation::UpsertGraphNode {
            speaker_origin: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_string(&parsed).unwrap(), operation);

    let mut graph = MaterializedGraph::new("legacy-session");
    graph
        .apply_patch(&patch(1, vec![parsed]), None)
        .expect("legacy apply");
    let node: &MaterializedGraphNode = &graph.nodes[0];
    let stored = serde_json::to_value(node).unwrap();
    assert!(stored.get("speaker_origin").is_none());
    let reread: MaterializedGraphNode = serde_json::from_value(stored).unwrap();
    assert_eq!(&reread, node);
    assert!(
        !serde_json::to_string(&graph)
            .unwrap()
            .contains("speaker_origin")
    );
}

/// Acceptance 7, second half: a log without origins replays as name matching
/// always did. The same fixture with every origin removed folds the renamed
/// speaker into a second node and lets the model's merge through, which is
/// the defect of #735 and the behaviour of every session saved before it.
#[test]
fn a_log_without_origins_still_matches_by_name() {
    let fixture = fixture();
    let mut patches = fixture_patches(&fixture);
    for patch in &mut patches {
        for operation in &mut patch.operations {
            if let ProjectionOperation::UpsertGraphNode { speaker_origin, .. } = operation {
                *speaker_origin = None;
            }
        }
    }
    let mut graph = MaterializedGraph::new(&fixture.session_id);
    // Patches 1 to 4: the two "Speaker 1" upserts land on one node by name,
    // the rename makes a second node, and the merge joins them.
    for patch in &patches[..4] {
        assert_eq!(graph.apply_patch_counted(patch, None), Ok(0));
    }
    assert!(graph.nodes.iter().all(|node| node.speaker_origin.is_none()));
    let active_people: Vec<&str> = graph
        .nodes
        .iter()
        .filter(|node| node.valid_until_ms.is_none() && node.entity_type == "Person")
        .map(|node| node.id.as_str())
        .collect();
    assert_eq!(active_people, ["n-name-a"]);
    assert!(graph.nodes.iter().any(|node| node.id == "n-s1"
        && node.valid_until_ms.is_some()
        && node.name == "Speaker 1"));
}

fn applied(count: usize) -> MaterializedGraph {
    let fixture = fixture();
    let mut graph = MaterializedGraph::new(&fixture.session_id);
    for patch in fixture_patches(&fixture).iter().take(count) {
        graph.apply_patch(patch, None).expect("apply");
    }
    graph
}

fn node<'a>(graph: &'a MaterializedGraph, id: &str) -> &'a MaterializedGraphNode {
    graph.nodes.iter().find(|node| node.id == id).expect(id)
}

fn edge_ends(graph: &MaterializedGraph, id: &str) -> (String, String, bool) {
    let edge = graph.edges.iter().find(|edge| edge.id == id).expect(id);
    (
        edge.source.clone(),
        edge.target.clone(),
        edge.valid_until_ms.is_none(),
    )
}

fn speaker_a() -> ClusterRef {
    ClusterRef {
        provider: "local_clustering".into(),
        timeline_id: "mic".into(),
        speaker_id: "speaker-a".into(),
    }
}

fn speaker_b() -> ClusterRef {
    ClusterRef {
        provider: "local_clustering".into(),
        timeline_id: "system".into(),
        speaker_id: "speaker-b".into(),
    }
}

/// Acceptance 3, 4 and 5, after the first three patches of the fixture.
#[test]
fn a_renamed_speaker_stays_one_node_and_two_speakers_of_one_label_stay_two() {
    let graph = applied(3);
    let people: Vec<(&str, &str, Option<&ClusterRef>)> = graph
        .nodes
        .iter()
        .filter(|node| node.entity_type == "Person")
        .map(|node| {
            (
                node.id.as_str(),
                node.name.as_str(),
                node.speaker_origin.as_ref(),
            )
        })
        .collect();
    assert_eq!(
        people,
        [
            ("n-s1", "Name A", Some(&speaker_a())),
            ("n-s2", "Speaker 1", Some(&speaker_b())),
        ]
    );
    // Its edge from before the rename is intact, the edge of the renaming
    // patch reaches it through that patch's redirect, and the later patch's
    // edge through the stored alias.
    assert_eq!(
        edge_ends(&graph, "e1"),
        ("n-s1".into(), "n-topic".into(), true)
    );
    assert_eq!(
        edge_ends(&graph, "e3"),
        ("n-s1".into(), "n-topic".into(), true)
    );
    assert_eq!(
        edge_ends(&graph, "e4"),
        ("n-s1".into(), "n-s2".into(), true)
    );
    assert_eq!(
        graph.id_aliases.get("n-name-a").map(String::as_str),
        Some("n-s1")
    );
    // The untied upsert of patch 3 updated the tied node and kept its origin.
    assert_eq!(
        node(&graph, "n-s2").description.as_deref(),
        Some("Asks about the budget.")
    );
}

/// Acceptance 6: the merge of two speakers is not applied and the rest of
/// its patch is; a speaker's invalidated node is reused under its own id; a
/// tied source hands its origin to an untied survivor; split replacements
/// are untied.
#[test]
fn the_three_apply_decisions_for_merge_reuse_and_split() {
    let mut graph = applied(3);
    let fixture = fixture();
    let patches = fixture_patches(&fixture);
    assert_eq!(graph.apply_patch_counted(&patches[3], None), Ok(1));
    assert!(node(&graph, "n-s2").valid_until_ms.is_none());
    assert!(node(&graph, "n-s1").valid_until_ms.is_none());
    assert!(graph.nodes.iter().any(|node| node.id == "n-budget"));

    graph.apply_patch(&patches[4], None).unwrap();
    assert!(node(&graph, "n-s1").valid_until_ms.is_some());
    graph.apply_patch(&patches[5], None).unwrap();
    let reused = node(&graph, "n-s1");
    assert!(reused.valid_until_ms.is_none());
    assert_eq!(reused.speaker_origin.as_ref(), Some(&speaker_a()));
    assert!(!graph.nodes.iter().any(|node| node.id == "n-again"));
    assert_eq!(
        edge_ends(&graph, "e5"),
        ("n-s1".into(), "n-budget".into(), true)
    );

    assert_eq!(graph.apply_patch_counted(&patches[6], None), Ok(0));
    assert_eq!(node(&graph, "n-s2").speaker_origin, None);
    let survivor = node(&graph, "n-guest");
    assert_eq!(survivor.speaker_origin.as_ref(), Some(&speaker_b()));
    assert_eq!(survivor.name, "Speaker 1", "the speaker's next upsert");

    graph.apply_patch(&patches[7], None).unwrap();
    assert_eq!(node(&graph, "n-host").speaker_origin, None);
    assert_eq!(node(&graph, "n-cohost").speaker_origin, None);
    assert_eq!(
        node(&graph, "n-s1").speaker_origin.as_ref(),
        Some(&speaker_a())
    );
}

fn graph_view_fixture() -> (
    MaterializedGraph,
    SpeakerTimeline,
    DiarizationSpanRevision,
    DiarizationSpanRevision,
) {
    let case = fixture();
    let mut graph = MaterializedGraph::new(&case.session_id);
    graph.apply_patch(&fixture_patches(&case)[0], None).unwrap();
    let (_, _, mut first) = anonymous_turn("turn-a", "mic", 1.0);
    let (_, _, mut second) = anonymous_turn("turn-b", "system", 2.0);
    for (span, node) in [
        (&mut first, &graph.nodes[0]),
        (&mut second, &graph.nodes[1]),
    ] {
        let origin = node.speaker_origin.as_ref().unwrap();
        span.provider.clone_from(&origin.provider);
        span.timeline_id.clone_from(&origin.timeline_id);
        span.speaker_id = Some(origin.speaker_id.clone());
    }
    first.speaker_label = Some("Speaker A".into());
    second.speaker_label = Some("Speaker B".into());
    let timeline =
        SpeakerTimeline::replay(&case.session_id, [first.clone(), second.clone()]).unwrap();
    (graph, timeline, first, second)
}

fn graph_view_edit(
    speakers: &mut SpeakerTimeline,
    origin: &ClusterRef,
    edit: crate::identity::ManualEdit,
) {
    let batch = crate::identity::manual_batch(speakers, origin, edit, 1_700_000_100_000, || {
        Ok("Speaker A".into())
    })
    .unwrap();
    speakers.apply_batch(&batch).unwrap();
}

#[test]
fn graph_view_rename_undo_and_division_leave_reducer_bytes_unchanged() {
    use crate::graph_speakers::resolve_graph_view;
    use crate::identity::ManualEdit;
    use crate::timeline::test_support::rename;
    let (graph, mut speakers, first, _) = graph_view_fixture();
    let stored = serde_json::to_vec(&graph).unwrap();
    let origin = ClusterRef::origin(&first).unwrap();
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Speaker A"
    );
    rename(&mut speakers, &first, "Name A");
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Name A"
    );
    rename(&mut speakers, &first, "Name B");
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Name B"
    );
    rename(&mut speakers, &first, "Name A");
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Name A"
    );
    graph_view_edit(&mut speakers, &origin, ManualEdit::Unbind);
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Speaker A"
    );
    rename(&mut speakers, &first, "Name A");
    let mut divided = speakers
        .latest_spans
        .iter()
        .find(|span| origin.matches_origin(span))
        .unwrap()
        .clone();
    divided.span_id = "divided-span".into();
    divided.identity.as_mut().unwrap().cluster_ref.speaker_id = "other-group".into();
    speakers.latest_spans.push(divided);
    assert_eq!(
        resolve_graph_view(graph.clone(), Some(&speakers)).nodes[0].name,
        "Speaker A"
    );
    assert_eq!(serde_json::to_vec(&graph).unwrap(), stored);
}

#[test]
fn graph_view_link_and_separate_preserve_canonical_ids_and_first_edges() {
    use crate::graph_speakers::resolve_graph_view;
    use crate::identity::ManualEdit;
    use crate::timeline::test_support::rename;
    let (mut graph, mut speakers, first, second) = graph_view_fixture();
    let a = ClusterRef::origin(&first).unwrap();
    let b = ClusterRef::origin(&second).unwrap();
    let mut between = graph.edges[0].clone();
    between.id = "between".into();
    between.target = "n-s2".into();
    let mut self_edge = between.clone();
    self_edge.id = "self".into();
    self_edge.target = "n-s1".into();
    graph.edges.extend([between, self_edge]);
    rename(&mut speakers, &second, "Name B");
    graph_view_edit(&mut speakers, &a, ManualEdit::Merge(b));
    let linked = resolve_graph_view(graph.clone(), Some(&speakers));
    assert_eq!(
        linked
            .nodes
            .iter()
            .map(|n| n.id.as_str())
            .collect::<Vec<_>>(),
        ["n-s2", "n-topic"]
    );
    assert_eq!(linked.nodes[0].name, "Name B");
    assert_eq!(
        linked
            .edges
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["e1", "self"]
    );
    assert_eq!(linked.edges[0].source, "n-s2");
    assert_eq!(linked.edges[1].source, "n-s2");
    assert_eq!(linked.edges[1].target, "n-s2");
    graph_view_edit(&mut speakers, &a, ManualEdit::Separate);
    let separate = resolve_graph_view(graph.clone(), Some(&speakers));
    assert_eq!(separate.nodes[0].name, "Speaker A");
    assert_eq!(
        separate.nodes.iter().map(|n| &n.id).collect::<Vec<_>>(),
        graph.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
    );
    assert_eq!(separate.edges, graph.edges);
}

#[test]
fn graph_view_fold_moves_the_ends_of_invalidated_edges_and_keeps_their_rows() {
    use crate::graph_speakers::resolve_graph_view;
    use crate::identity::ManualEdit;
    use crate::timeline::test_support::rename;
    let (mut graph, mut speakers, first, second) = graph_view_fixture();
    let a = ClusterRef::origin(&first).unwrap();
    let b = ClusterRef::origin(&second).unwrap();
    // Two invalidated edges that start at the node the fold hides: one runs
    // parallel to an active edge, the other ends on the node that is kept.
    let mut old = graph.edges[0].clone();
    old.id = "old".into();
    old.valid_until_ms = Some(1);
    let mut old_between = old.clone();
    old_between.id = "old-between".into();
    old_between.target = "n-s2".into();
    graph.edges.extend([old, old_between]);
    rename(&mut speakers, &second, "Name B");
    graph_view_edit(&mut speakers, &a, ManualEdit::Merge(b));
    let linked = resolve_graph_view(graph.clone(), Some(&speakers));
    let shown: std::collections::HashSet<&str> =
        linked.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(
        linked
            .edges
            .iter()
            .all(|e| shown.contains(e.source.as_str()) && shown.contains(e.target.as_str())),
        "every edge, active or not, ends on a node the view holds"
    );
    assert_eq!(
        linked
            .edges
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["e1", "old", "old-between"],
        "an invalidated edge is neither merged into an active one nor dropped as a self-edge"
    );
    assert_eq!(linked.edges[1].source, "n-s2");
    assert!(linked.edges[1].valid_until_ms.is_some());
    assert_eq!(
        (
            linked.edges[2].source.as_str(),
            linked.edges[2].target.as_str()
        ),
        ("n-s2", "n-s2")
    );
}

#[test]
fn graph_view_without_speaker_history_shows_fallback_labels_and_says_so_by_code() {
    let (graph, _, _, _) = graph_view_fixture();
    let capture = crate::test_log_capture::ThreadLogCapture::start();
    let view = crate::graph_speakers::resolve_graph_view(graph.clone(), None);
    let logs = crate::test_log_capture::render(&capture.finish());
    assert!(logs.contains("graph_speaker_labels_unavailable"));
    assert_eq!(view.nodes.len(), graph.nodes.len());
    let origin = graph.nodes[0].speaker_origin.as_ref().unwrap();
    assert_eq!(view.nodes[0].name, origin.fallback_label());
    assert_eq!(view.edges, graph.edges);
}

#[test]
fn graph_view_no_origins_is_byte_identical() {
    let (mut graph, speakers, _, _) = graph_view_fixture();
    for node in &mut graph.nodes {
        node.speaker_origin = None;
    }
    assert_eq!(
        serde_json::to_vec(&crate::graph_speakers::resolve_graph_view(
            graph.clone(),
            Some(&speakers)
        ))
        .unwrap(),
        serde_json::to_vec(&graph).unwrap()
    );
}

#[test]
fn graph_view_uses_earliest_node_when_canonical_origin_has_no_node() {
    use crate::graph_speakers::resolve_graph_view;
    use crate::identity::ManualEdit;
    use crate::timeline::test_support::rename;
    let (graph, mut speakers, first, second) = graph_view_fixture();
    let (_, _, canonical) = anonymous_turn("canonical-turn", "third-source", 3.0);
    let c = ClusterRef::origin(&canonical).unwrap();
    speakers.apply_event(canonical.clone()).unwrap();
    rename(&mut speakers, &canonical, "Name C");
    for span in [&first, &second] {
        graph_view_edit(
            &mut speakers,
            &ClusterRef::origin(span).unwrap(),
            ManualEdit::Merge(c.clone()),
        );
    }
    let shown = resolve_graph_view(graph, Some(&speakers));
    assert_eq!(
        shown
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
        ["n-s1", "n-topic"]
    );
    assert_eq!(shown.nodes[0].name, "Name C");
    assert_eq!(shown.edges[0].id, "e1");
}
