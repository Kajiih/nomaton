//! Layer 1 pure `petgraph 0.8` reducible control-flow graph and bounded loop counters.
//!
//! [`BoundedFlowGraph`] rehydrates ephemeral `DiGraph` indices in canonical
//! `BTreeMap` order and exposes neither `remove_node` nor `remove_edge`,
//! eliminating `DiGraph` swap-remove index invalidation and `HashMap` iteration.

omnicoach_arch::architecture_component!(Graph);

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU32;

use petgraph::Direction;
use petgraph::algo::dominators::{Dominators, simple_fast};
use petgraph::algo::is_cyclic_directed;
use petgraph::graph::{DiGraph, EdgeIndex, NodeIndex};
use petgraph::visit::{EdgeFiltered, EdgeRef as _};

use crate::model::{BackEdgeKey, NomatonError, StateGraphSpec, StateId, TransitionEdge};

/// Immutable, validated reducible control-flow graph with bounded back-edges.
#[derive(Debug, Clone)]
pub struct BoundedFlowGraph {
    index_by_state: BTreeMap<StateId, NodeIndex>,
    dominators: Dominators<NodeIndex>,
    back_edges: BTreeMap<BackEdgeKey, NonZeroU32>,
}

impl BoundedFlowGraph {
    /// Validates and constructs a [`BoundedFlowGraph`] from a flat [`StateGraphSpec`].
    ///
    /// Checks run in strict order:
    /// 1. All states exist and are reachable from `entry_state`.
    /// 2. At least one terminal (`out_degree == 0`) exists and is reachable from every state.
    /// 3. Dominators classify every back-edge `n -> d` with `d in dom(n)`.
    /// 4. Removing back-edges via `EdgeFiltered` leaves a strict DAG (reducible flow graph).
    /// 5. Every back-edge declares `Some(max_iterations)` and every non-back edge declares `None`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Graph`] if any structural invariant is violated.
    pub fn try_new(spec: &StateGraphSpec) -> Result<Self, NomatonError> {
        let built = build_flow_digraph(spec)?;
        let entry_index = built
            .index_by_state
            .get(&spec.entry_state)
            .copied()
            .ok_or_else(|| {
                NomatonError::Graph(format!("entry_state `{}` not in states", spec.entry_state))
            })?;

        for (state_id, stage) in &spec.states {
            let lenses = match stage {
                crate::model::StageConfig::Code { critic_lenses, .. }
                | crate::model::StageConfig::NonCode { critic_lenses, .. } => critic_lenses,
            };
            let unique: BTreeSet<_> = lenses.iter().copied().collect();
            if unique.len() != lenses.len() {
                return Err(NomatonError::Graph(format!(
                    "state `{state_id}` declares duplicate critic_lenses"
                )));
            }
        }
        verify_all_reachable(&built.graph, entry_index)?;
        verify_terminals_reachable(&built.graph)?;

        let dominators = simple_fast(&built.graph, entry_index);
        let mut back_edge_indices = BTreeSet::new();
        for &(edge_index, _) in &built.edge_keys {
            if let Some((source, target)) = built.graph.edge_endpoints(edge_index)
                && dominates_node(&dominators, target, source)
            {
                back_edge_indices.insert(edge_index);
            }
        }

        let filtered =
            EdgeFiltered::from_fn(&built.graph, |edge| !back_edge_indices.contains(&edge.id()));
        if is_cyclic_directed(&filtered) {
            return Err(NomatonError::Graph(String::from(
                "state graph contains an irreducible multi-entry cycle",
            )));
        }

        let mut back_edges = BTreeMap::new();
        for (edge_index, key) in built.edge_keys {
            let is_back = back_edge_indices.contains(&edge_index);
            let limit = built.graph[edge_index].max_iterations;
            match (is_back, limit) {
                (true, Some(max_iterations)) => {
                    back_edges.insert(key, max_iterations);
                }
                (true, None) => {
                    return Err(NomatonError::Graph(format!(
                        "back-edge `{} -> {}` (#{}) must specify max_iterations",
                        key.from, key.to, key.edge_index
                    )));
                }
                (false, Some(_)) => {
                    return Err(NomatonError::Graph(format!(
                        "non-back edge `{} -> {}` (#{}) must not specify max_iterations",
                        key.from, key.to, key.edge_index
                    )));
                }
                (false, None) => {}
            }
        }

        Ok(Self {
            index_by_state: built.index_by_state,
            dominators,
            back_edges,
        })
    }

    /// Returns all back-edges and their non-zero `max_iterations` caps in canonical order.
    #[must_use]
    pub const fn back_edges(&self) -> &BTreeMap<BackEdgeKey, NonZeroU32> {
        &self.back_edges
    }

    /// Returns every back-edge whose header is strictly dominated by `taken.to`
    /// (empty when `taken` is not a registered back-edge or has no inner loops).
    ///
    /// Sibling back-edges sharing the same header `taken.to` are excluded so they
    /// cannot reset each other into an infinite loop.
    #[must_use]
    pub fn back_edges_to_reset(&self, taken: &BackEdgeKey) -> Vec<BackEdgeKey> {
        if !self.back_edges.contains_key(taken) {
            return Vec::new();
        }
        self.back_edges
            .keys()
            .filter(|candidate| self.strictly_dominates(&taken.to, &candidate.to))
            .cloned()
            .collect()
    }

    fn strictly_dominates(&self, dominator: &StateId, target: &StateId) -> bool {
        if dominator == target {
            return false;
        }
        let (Some(&dom_index), Some(&target_index)) = (
            self.index_by_state.get(dominator),
            self.index_by_state.get(target),
        ) else {
            return false;
        };
        dominates_node(&self.dominators, dom_index, target_index)
    }
}

/// Runtime per-back-edge iteration tracker enforcing strict-domination resets.
///
/// Serialized as a JSON array of `{key, count}` entries with `NonZeroU32` counts
/// because JSON object keys must be plain strings and zero entries are canonical
/// by absence.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopCounters {
    #[serde(with = "loop_counters_wire")]
    counts: BTreeMap<BackEdgeKey, NonZeroU32>,
}

impl LoopCounters {
    /// Validates that every recorded counter references a registered back-edge
    /// within its configured `max_iterations` cap.
    ///
    /// # Errors
    /// Returns [`NomatonError::Graph`] if any entry is unknown or exceeds its limit.
    pub fn validate(&self, graph: &BoundedFlowGraph) -> Result<(), NomatonError> {
        for (key, &count) in &self.counts {
            let Some(&limit) = graph.back_edges().get(key) else {
                return Err(NomatonError::Graph(format!(
                    "loop counter references unknown back-edge `{} -> {}` (#{})",
                    key.from, key.to, key.edge_index
                )));
            };
            if count > limit {
                return Err(NomatonError::BackEdgeExhausted {
                    from: key.from.clone(),
                    to: key.to.clone(),
                    edge_index: key.edge_index,
                    limit: limit.get(),
                });
            }
        }
        Ok(())
    }

    /// Records taking `taken`, rejecting when its `max_iterations` cap is already
    /// reached, and resets counters strictly dominated by `taken.to`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Graph`] if `taken` is not a back-edge, or
    /// [`NomatonError::BackEdgeExhausted`] if `taken` already reached `max_iterations`.
    pub fn record_back_edge(
        &mut self,
        graph: &BoundedFlowGraph,
        taken: &BackEdgeKey,
    ) -> Result<NonZeroU32, NomatonError> {
        let Some(&limit) = graph.back_edges().get(taken) else {
            return Err(NomatonError::Graph(format!(
                "edge `{} -> {}` (#{}) is not a registered back-edge",
                taken.from, taken.to, taken.edge_index
            )));
        };
        let current = self.count(taken);
        if current >= limit.get() {
            return Err(NomatonError::BackEdgeExhausted {
                from: taken.from.clone(),
                to: taken.to.clone(),
                edge_index: taken.edge_index,
                limit: limit.get(),
            });
        }
        let next = NonZeroU32::new(current + 1).ok_or_else(|| NomatonError::BackEdgeExhausted {
            from: taken.from.clone(),
            to: taken.to.clone(),
            edge_index: taken.edge_index,
            limit: limit.get(),
        })?;
        self.counts.insert(taken.clone(), next);
        for inner in graph.back_edges_to_reset(taken) {
            self.counts.remove(&inner);
        }
        Ok(next)
    }

    /// Returns the current traversal count for `key`.
    #[must_use]
    pub fn count(&self, key: &BackEdgeKey) -> u32 {
        self.counts.get(key).copied().map_or(0, NonZeroU32::get)
    }

    /// Resets every recorded back-edge counter on this frame.
    pub fn clear(&mut self) {
        self.counts.clear();
    }
}

struct BuiltFlowDigraph {
    graph: DiGraph<StateId, TransitionEdge>,
    index_by_state: BTreeMap<StateId, NodeIndex>,
    edge_keys: Vec<(EdgeIndex, BackEdgeKey)>,
}

fn build_flow_digraph(spec: &StateGraphSpec) -> Result<BuiltFlowDigraph, NomatonError> {
    let mut graph = DiGraph::new();
    let mut index_by_state = BTreeMap::new();
    for state_id in spec.states.keys() {
        let index = graph.add_node(state_id.clone());
        index_by_state.insert(state_id.clone(), index);
    }

    let mut edge_keys = Vec::new();
    for (source_id, outgoing) in &spec.transitions {
        let Some(&source_index) = index_by_state.get(source_id) else {
            return Err(NomatonError::Graph(format!(
                "transition source `{source_id}` not in states"
            )));
        };
        for (edge_position, edge) in outgoing.iter().enumerate() {
            let Some(&target_index) = index_by_state.get(&edge.target) else {
                return Err(NomatonError::Graph(format!(
                    "transition target `{}` not in states",
                    edge.target
                )));
            };
            let edge_index = graph.add_edge(source_index, target_index, edge.clone());
            edge_keys.push((
                edge_index,
                BackEdgeKey {
                    from: source_id.clone(),
                    to: edge.target.clone(),
                    edge_index: edge_position,
                },
            ));
        }
    }
    Ok(BuiltFlowDigraph {
        graph,
        index_by_state,
        edge_keys,
    })
}

fn verify_all_reachable(
    graph: &DiGraph<StateId, TransitionEdge>,
    entry_index: NodeIndex,
) -> Result<(), NomatonError> {
    let mut visited = BTreeSet::from([entry_index]);
    let mut queue = VecDeque::from([entry_index]);
    while let Some(current) = queue.pop_front() {
        for neighbor in graph.neighbors_directed(current, Direction::Outgoing) {
            if visited.insert(neighbor) {
                queue.push_back(neighbor);
            }
        }
    }
    if visited.len() != graph.node_count() {
        let unreachable: Vec<&str> = graph
            .node_indices()
            .filter(|index| !visited.contains(index))
            .map(|index| graph[index].as_str())
            .collect();
        return Err(NomatonError::Graph(format!(
            "unreachable state(s) from entry_state: {}",
            unreachable.join(", ")
        )));
    }
    Ok(())
}

fn verify_terminals_reachable(
    graph: &DiGraph<StateId, TransitionEdge>,
) -> Result<(), NomatonError> {
    let terminal_indices: Vec<NodeIndex> = graph
        .node_indices()
        .filter(|&index| {
            graph
                .neighbors_directed(index, Direction::Outgoing)
                .next()
                .is_none()
        })
        .collect();
    if terminal_indices.is_empty() {
        return Err(NomatonError::Graph(String::from(
            "state graph must contain at least one terminal state (out_degree == 0)",
        )));
    }

    let mut can_finish = BTreeSet::new();
    let mut queue = VecDeque::new();
    for &terminal in &terminal_indices {
        can_finish.insert(terminal);
        queue.push_back(terminal);
    }
    while let Some(current) = queue.pop_front() {
        for predecessor in graph.neighbors_directed(current, Direction::Incoming) {
            if can_finish.insert(predecessor) {
                queue.push_back(predecessor);
            }
        }
    }
    if can_finish.len() != graph.node_count() {
        let dead_ends: Vec<&str> = graph
            .node_indices()
            .filter(|index| !can_finish.contains(index))
            .map(|index| graph[index].as_str())
            .collect();
        return Err(NomatonError::Graph(format!(
            "state(s) cannot reach any terminal state: {}",
            dead_ends.join(", ")
        )));
    }

    Ok(())
}

fn dominates_node(
    dominators: &Dominators<NodeIndex>,
    candidate: NodeIndex,
    node: NodeIndex,
) -> bool {
    dominators
        .dominators(node)
        .is_some_and(|mut chain| chain.any(|dom| dom == candidate))
}

mod loop_counters_wire {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::model::BackEdgeKey;

    pub fn serialize<S>(
        counts: &BTreeMap<BackEdgeKey, NonZeroU32>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<Entry> = counts
            .iter()
            .map(|(key, &count)| Entry {
                key: key.clone(),
                count,
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<BackEdgeKey, NonZeroU32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for entry in entries {
            if map.insert(entry.key.clone(), entry.count).is_some() {
                return Err(serde::de::Error::custom(format!(
                    "duplicate back-edge counter for `{} -> {}` (#{})",
                    entry.key.from, entry.key.to, entry.key.edge_index
                )));
            }
        }
        Ok(map)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        key: BackEdgeKey,
        count: NonZeroU32,
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::model::{
        ArtifactKey, CriticLens, GraphId, NonCodeProducer, NonEmptyVec, ScopePosture, StageConfig,
        TransitionGuard,
    };

    fn state_id(raw: &str) -> StateId {
        StateId::try_new(raw).unwrap()
    }

    fn edge(target: &str, max_iterations: Option<u32>) -> TransitionEdge {
        TransitionEdge {
            target: state_id(target),
            guard: TransitionGuard::Always,
            max_iterations: max_iterations.and_then(NonZeroU32::new),
        }
    }

    fn flow_spec(
        entry: &str,
        names: &[&str],
        transitions: Vec<(&str, Vec<TransitionEdge>)>,
    ) -> StateGraphSpec {
        let states = names
            .iter()
            .map(|name| {
                (
                    state_id(name),
                    StageConfig::NonCode {
                        doc_checks: BTreeSet::new(),
                        producer: NonCodeProducer::NomatonResearcher,
                        critic_lenses: NonEmptyVec::singleton(CriticLens::Holistic),
                        output_artifact_key: ArtifactKey::try_new(format!("out_{name}")).unwrap(),
                        scope_posture: ScopePosture::default(),
                    },
                )
            })
            .collect();
        StateGraphSpec {
            id: GraphId::try_new("test-graph").unwrap(),
            entry_state: state_id(entry),
            states,
            transitions: transitions
                .into_iter()
                .map(|(from, outgoing)| (state_id(from), outgoing))
                .collect(),
        }
    }

    #[test]
    fn rejects_irreducible_cycle_before_max_iterations_check() {
        let spec = flow_spec(
            "entry",
            &["entry", "left", "right", "done"],
            vec![
                ("entry", vec![edge("left", None), edge("right", None)]),
                ("left", vec![edge("right", None)]),
                ("right", vec![edge("left", Some(2)), edge("done", None)]),
            ],
        );
        let message = BoundedFlowGraph::try_new(&spec).unwrap_err().to_string();
        assert!(message.contains("irreducible multi-entry cycle"));
    }

    #[test]
    fn rejects_terminal_free_graph_and_duplicate_critic_lenses() {
        let terminal_free = flow_spec("a", &["a"], vec![("a", vec![edge("a", Some(1))])]);
        let mut dup_lens = flow_spec("a", &["a"], vec![]);
        let stage = StageConfig::NonCode {
            producer: NonCodeProducer::NomatonResearcher,
            doc_checks: BTreeSet::new(),
            critic_lenses: NonEmptyVec::from_first(
                CriticLens::Holistic,
                vec![CriticLens::Holistic],
            ),
            output_artifact_key: ArtifactKey::try_new("a").unwrap(),
            scope_posture: ScopePosture::default(),
        };
        dup_lens.states.insert(state_id("a"), stage);
        assert!(
            BoundedFlowGraph::try_new(&terminal_free)
                .unwrap_err()
                .to_string()
                .contains("at least one terminal")
        );
        assert!(
            BoundedFlowGraph::try_new(&dup_lens)
                .unwrap_err()
                .to_string()
                .contains("duplicate critic_lenses")
        );
    }

    #[test]
    fn rejects_unreachable_dead_end_and_bad_bounds() {
        let unreachable = flow_spec(
            "a",
            &["a", "b", "orphan"],
            vec![("a", vec![edge("b", None)])],
        );
        let dead_end = flow_spec(
            "a",
            &["a", "b", "trap"],
            vec![
                ("a", vec![edge("b", None), edge("trap", None)]),
                ("trap", vec![edge("trap", Some(1))]),
            ],
        );
        let missing = flow_spec(
            "a",
            &["a", "done"],
            vec![("a", vec![edge("a", None), edge("done", None)])],
        );
        let forward = flow_spec(
            "a",
            &["a", "done"],
            vec![("a", vec![edge("done", Some(1))])],
        );
        assert!(
            BoundedFlowGraph::try_new(&unreachable)
                .unwrap_err()
                .to_string()
                .contains("unreachable")
        );
        assert!(
            BoundedFlowGraph::try_new(&dead_end)
                .unwrap_err()
                .to_string()
                .contains("cannot reach any terminal")
        );
        assert!(
            BoundedFlowGraph::try_new(&missing)
                .unwrap_err()
                .to_string()
                .contains("must specify max_iterations")
        );
        assert!(
            BoundedFlowGraph::try_new(&forward)
                .unwrap_err()
                .to_string()
                .contains("must not specify max_iterations")
        );
    }

    #[test]
    fn sibling_back_edges_do_not_reset_each_other_and_outer_resets_inner() {
        let spec = flow_spec(
            "outer",
            &["outer", "inner", "done"],
            vec![
                ("outer", vec![edge("inner", None)]),
                (
                    "inner",
                    vec![
                        edge("inner", Some(1)),
                        edge("inner", Some(1)),
                        edge("outer", Some(1)),
                        edge("done", None),
                    ],
                ),
            ],
        );
        let graph = BoundedFlowGraph::try_new(&spec).unwrap();
        let inner_a = BackEdgeKey {
            from: state_id("inner"),
            to: state_id("inner"),
            edge_index: 0,
        };
        let inner_b = BackEdgeKey {
            from: state_id("inner"),
            to: state_id("inner"),
            edge_index: 1,
        };
        let outer = BackEdgeKey {
            from: state_id("inner"),
            to: state_id("outer"),
            edge_index: 2,
        };
        let mut counters = LoopCounters::default();
        counters.record_back_edge(&graph, &inner_a).unwrap();
        counters.record_back_edge(&graph, &inner_b).unwrap();
        let repeated_a = counters.record_back_edge(&graph, &inner_a);
        counters.record_back_edge(&graph, &outer).unwrap();
        assert!(matches!(
            repeated_a,
            Err(NomatonError::BackEdgeExhausted { .. })
        ));
        assert_eq!(counters.count(&inner_a), 0);
        assert_eq!(counters.count(&inner_b), 0);
    }

    #[test]
    fn loop_counters_reject_zero_duplicates_and_unknown_edges() {
        let spec = flow_spec("a", &["a", "b"], vec![("a", vec![edge("b", None)])]);
        let graph = BoundedFlowGraph::try_new(&spec).unwrap();
        let zero = serde_json::json!({ "counts": [{ "key": { "from": "a", "to": "a", "edge_index": 0 }, "count": 0 }] });
        let duplicate = serde_json::json!({ "counts": [
            { "key": { "from": "a", "to": "a", "edge_index": 0 }, "count": 1 },
            { "key": { "from": "a", "to": "a", "edge_index": 0 }, "count": 2 }
        ] });
        let unknown = serde_json::json!({ "counts": [{ "key": { "from": "a", "to": "a", "edge_index": 0 }, "count": 1 }] });
        let parsed_unknown: LoopCounters = serde_json::from_value(unknown).unwrap();
        assert!(serde_json::from_value::<LoopCounters>(zero).is_err());
        assert!(serde_json::from_value::<LoopCounters>(duplicate).is_err());
        assert!(parsed_unknown.validate(&graph).is_err());
    }
}
