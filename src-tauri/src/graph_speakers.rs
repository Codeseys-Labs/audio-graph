use crate::identity::{ClusterRef, SessionIdentityLedger};
use crate::note_speakers::{confirmed_name, origin_cohesion};
use crate::projections::{MaterializedGraph, SpeakerTimeline};
use std::collections::{HashMap, HashSet};

/// Resolve only a display copy; the caller retains the graph used for replay and apply.
pub(crate) fn resolve_graph_view(
    mut graph: MaterializedGraph,
    speakers: Option<&SpeakerTimeline>,
) -> MaterializedGraph {
    if !graph.nodes.iter().any(|node| node.speaker_origin.is_some()) {
        return graph;
    }
    let speakers = speakers.filter(|s| s.session_id == graph.session_id);
    if speakers.is_none() {
        // The speaker history could not be read, so tied nodes show their
        // fallback labels and nothing is folded. Said by code only.
        log::warn!("graph_speaker_labels_unavailable");
    }
    let cohesion = speakers.map(origin_cohesion).unwrap_or_default();
    let ledger = speakers.map(SessionIdentityLedger::from_timeline);
    let mut representatives: HashMap<&ClusterRef, usize> = HashMap::new();
    let mut groups = Vec::with_capacity(graph.nodes.len());
    for (index, node) in graph.nodes.iter_mut().enumerate() {
        let group = node.speaker_origin.as_ref().and_then(|origin| {
            let canonical = cohesion.get(origin)?.as_ref()?;
            let binding = ledger.as_ref()?.clusters.get(canonical)?;
            let name = confirmed_name(binding.identity, Some(binding.label)).ok()?;
            Some((canonical, name))
        });
        if let Some(origin) = &node.speaker_origin {
            node.name = group
                .map_or_else(
                    || {
                        speakers
                            .and_then(|s| s.anonymous_label(origin))
                            .unwrap_or_else(|| origin.fallback_label())
                    },
                    |(_, name)| name,
                )
                .to_owned();
        }
        let group = group
            .filter(|_| node.valid_until_ms.is_none())
            .map(|(canonical, _)| canonical);
        if let Some(canonical) = group {
            let representative = representatives.entry(canonical).or_insert(index);
            if node.speaker_origin.as_ref() == Some(canonical) {
                *representative = index;
            }
        }
        groups.push(group);
    }
    let redirects: HashMap<String, String> = groups
        .iter()
        .enumerate()
        .filter_map(|(index, group)| {
            let representative = *representatives.get(group.as_ref()?)?;
            (index != representative).then(|| {
                (
                    graph.nodes[index].id.clone(),
                    graph.nodes[representative].id.clone(),
                )
            })
        })
        .collect();
    if redirects.is_empty() {
        return graph;
    }
    graph.nodes.retain(|node| !redirects.contains_key(&node.id));
    // Only pairs changed by the fold participate in deduplication.
    let affected: HashSet<_> = graph
        .edges
        .iter()
        .filter(|edge| {
            edge.valid_until_ms.is_none()
                && (redirects.contains_key(&edge.source) || redirects.contains_key(&edge.target))
        })
        .map(|edge| {
            (
                redirects.get(&edge.source).unwrap_or(&edge.source).clone(),
                redirects.get(&edge.target).unwrap_or(&edge.target).clone(),
                edge.relation_type.clone(),
            )
        })
        .collect();
    let mut seen = HashSet::new();
    graph.edges.retain_mut(|edge| {
        let was_self = edge.source == edge.target;
        if let Some(id) = redirects.get(&edge.source) {
            edge.source.clone_from(id);
        }
        if let Some(id) = redirects.get(&edge.target) {
            edge.target.clone_from(id);
        }
        // An invalidated edge keeps its row and follows the node that is
        // kept, so no edge names a node the view does not hold. Only active
        // edges are dropped or merged.
        if edge.valid_until_ms.is_some() {
            return true;
        }
        if !was_self && edge.source == edge.target {
            return false;
        }
        let key = (
            edge.source.clone(),
            edge.target.clone(),
            edge.relation_type.clone(),
        );
        !affected.contains(&key) || seen.insert(key)
    });
    graph
}
