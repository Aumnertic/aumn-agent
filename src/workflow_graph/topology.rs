use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::workflow_graph::channels::ChannelKind;
use crate::workflow_graph::error::{TopologyError, WorkflowResult};
use crate::workflow_graph::registry::NodeEdgeRegistry;
use crate::workflow_graph::state_store::ChannelRegistry;
use crate::workflow_graph::types::{NodeId, WorkflowId};

/// Controls whether directed cycles (agentic reasoning/tool loops) are permitted during compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CyclePolicy {
    /// Strict Directed Acyclic Graph (DAG): any cycle or self-loop fails compilation.
    AcyclicOnly,
    /// LangGraph/Temporal agentic loop mode: bounded cycles are permitted provided every
    /// non-trivial Strongly Connected Component has at least one static or conditional exit
    /// edge leading toward `__end__`.
    AllowBoundedCycles {
        max_scc_size: Option<usize>,
        max_sccs: Option<usize>,
    },
}

impl Default for CyclePolicy {
    fn default() -> Self {
        Self::AllowBoundedCycles {
            max_scc_size: None,
            max_sccs: None,
        }
    }
}

/// Analyzed Strongly Connected Component (SCC) containing a cycle or self-loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CyclicComponent {
    pub component_id: usize,
    pub members: BTreeSet<NodeId>,
    pub entry_nodes: BTreeSet<NodeId>,
    pub exit_edges: Vec<(NodeId, NodeId)>,
    pub has_conditional_router: bool,
}

/// Comprehensive static graph analysis produced during `StateGraph::compile()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyReport {
    pub workflow_id: WorkflowId,
    pub is_acyclic: bool,
    pub vertex_count: usize,
    pub edge_count: usize,
    /// Deterministic Kahn topological ordering when `is_acyclic == true`.
    pub topological_order: Option<Vec<NodeId>>,
    /// Longest-path DAG layer depth (or condensation component depth for cyclic graphs).
    pub layer_depths: BTreeMap<NodeId, usize>,
    /// Minimum hop count from `__start__` to each vertex.
    pub distance_from_start: BTreeMap<NodeId, usize>,
    /// Minimum hop count from each vertex to `__end__`.
    pub distance_to_end: BTreeMap<NodeId, usize>,
    /// All cyclic Strongly Connected Components (including self-loops).
    pub cyclic_components: Vec<CyclicComponent>,
    /// DFS feedback back-edges `(tail, head)` closing directed cycles.
    pub feedback_back_edges: Vec<(NodeId, NodeId)>,
    /// Forward dominator sets `dom[v]` starting from `__start__`.
    pub dominators: BTreeMap<NodeId, BTreeSet<NodeId>>,
}

impl TopologyReport {
    /// Returns true if `dominator` dominates `node` on every path from `__start__`.
    pub fn dominates(&self, dominator: &NodeId, node: &NodeId) -> bool {
        self.dominators
            .get(node)
            .is_some_and(|set| set.contains(dominator))
    }
}

/// Static graph validator and structural analyzer for both cyclic and acyclic `StateGraph`s.
pub struct TopologyValidator;

impl TopologyValidator {
    pub fn validate_and_analyze(
        workflow_id: &WorkflowId,
        registry: &NodeEdgeRegistry,
        channels: &ChannelRegistry,
        cycle_policy: CyclePolicy,
    ) -> WorkflowResult<TopologyReport> {
        if registry.nodes().is_empty() {
            return Err(TopologyError::EmptyGraph {
                workflow_id: workflow_id.as_str().to_owned(),
            }
            .into());
        }

        // 1. Validate all endpoint references across static, conditional, and barrier edges.
        Self::validate_edge_endpoints(registry, channels)?;

        // 2. Build full forward & reverse adjacency lists over `{__start__, user_nodes..., __end__}`.
        let mut all_vertices = BTreeSet::new();
        let start = NodeId::start();
        let end = NodeId::end();
        all_vertices.insert(start.clone());
        all_vertices.insert(end.clone());
        for node_id in registry.nodes().keys() {
            all_vertices.insert(node_id.clone());
        }

        let mut forward_adj: BTreeMap<NodeId, BTreeSet<NodeId>> = BTreeMap::new();
        let mut reverse_adj: BTreeMap<NodeId, BTreeSet<NodeId>> = BTreeMap::new();
        for v in &all_vertices {
            forward_adj.insert(v.clone(), BTreeSet::new());
            reverse_adj.insert(v.clone(), BTreeSet::new());
        }

        for v in &all_vertices {
            if v.is_end() {
                continue;
            }
            for succ in registry.all_declared_successors(v) {
                if let Some(fwd) = forward_adj.get_mut(v) {
                    fwd.insert(succ.clone());
                }
                if let Some(rev) = reverse_adj.get_mut(&succ) {
                    rev.insert(v.clone());
                }
            }
        }

        let edge_count: usize = forward_adj.values().map(BTreeSet::len).sum();

        if forward_adj.get(&start).is_none_or(BTreeSet::is_empty) {
            return Err(TopologyError::MissingEntryPoint {
                workflow_id: workflow_id.as_str().to_owned(),
            }
            .into());
        }

        // 3. Forward BFS from `__start__` to verify full reachability.
        let distance_from_start = Self::bfs_distances(&start, &forward_adj);
        if !distance_from_start.contains_key(&end) {
            return Err(TopologyError::MissingExitPath {
                workflow_id: workflow_id.as_str().to_owned(),
            }
            .into());
        }

        let unreachable: Vec<String> = registry
            .nodes()
            .keys()
            .filter(|n| !distance_from_start.contains_key(*n))
            .map(|n| n.as_str().to_owned())
            .collect();
        if !unreachable.is_empty() {
            return Err(TopologyError::UnreachableNodes { nodes: unreachable }.into());
        }

        // 4. Reverse BFS from `__end__` to detect dead-end vertices that can never terminate.
        let distance_to_end = Self::bfs_distances(&end, &reverse_adj);
        let dead_ends: Vec<String> = registry
            .nodes()
            .keys()
            .filter(|n| !distance_to_end.contains_key(*n))
            .map(|n| n.as_str().to_owned())
            .collect();
        if !dead_ends.is_empty() {
            return Err(TopologyError::DeadEndNodes { nodes: dead_ends }.into());
        }

        // 5. Verify barrier satisfiability: every source must be reachable from `__start__`.
        for barrier in registry.barrier_edges() {
            if barrier.sources.is_empty() {
                return Err(TopologyError::UnsatisfiableBarrier {
                    target: barrier.target.as_str().to_owned(),
                    missing_sources: vec!["<empty_barrier_sources>".to_owned()],
                }
                .into());
            }
            let missing: Vec<String> = barrier
                .sources
                .iter()
                .filter(|src| !distance_from_start.contains_key(*src))
                .map(|src| src.as_str().to_owned())
                .collect();
            if !missing.is_empty() {
                return Err(TopologyError::UnsatisfiableBarrier {
                    target: barrier.target.as_str().to_owned(),
                    missing_sources: missing,
                }
                .into());
            }
        }

        // 6. Tarjan's SCC & DFS back-edge detection.
        let sccs = Self::tarjan_sccs(&all_vertices, &forward_adj);
        let feedback_back_edges = Self::find_feedback_back_edges(&start, &forward_adj);

        let conditional_sources: BTreeSet<NodeId> = registry
            .conditional_edges()
            .iter()
            .map(|g| g.source.clone())
            .collect();

        let mut cyclic_components = Vec::new();
        for scc in &sccs {
            let is_self_loop = scc.len() == 1 && {
                let only = scc.iter().next().expect("len == 1");
                forward_adj
                    .get(only)
                    .is_some_and(|succs| succs.contains(only))
            };
            if scc.len() > 1 || is_self_loop {
                if is_self_loop {
                    let only = scc.iter().next().expect("len == 1");
                    if !conditional_sources.contains(only) {
                        return Err(TopologyError::UnconditionalSelfLoop {
                            node_id: only.as_str().to_owned(),
                        }
                        .into());
                    }
                }

                let mut entry_nodes = BTreeSet::new();
                let mut exit_edges = Vec::new();
                let mut has_conditional_router = false;

                for member in scc {
                    if conditional_sources.contains(member) {
                        has_conditional_router = true;
                    }
                    if let Some(preds) = reverse_adj.get(member)
                        && preds.iter().any(|p| !scc.contains(p))
                    {
                        entry_nodes.insert(member.clone());
                    }
                    if let Some(succs) = forward_adj.get(member) {
                        for succ in succs {
                            if !scc.contains(succ) {
                                exit_edges.push((member.clone(), succ.clone()));
                            }
                        }
                    }
                }

                if exit_edges.is_empty() {
                    return Err(TopologyError::InescapableCycle {
                        scc: scc.iter().map(|n| n.as_str().to_owned()).collect(),
                    }
                    .into());
                }

                cyclic_components.push(CyclicComponent {
                    component_id: cyclic_components.len(),
                    members: scc.clone(),
                    entry_nodes,
                    exit_edges,
                    has_conditional_router,
                });
            }
        }

        let is_acyclic = cyclic_components.is_empty();

        // 7. Enforce configured CyclePolicy.
        match cycle_policy {
            CyclePolicy::AcyclicOnly if !is_acyclic => {
                let cycle_path = Self::extract_witness_cycle(&cyclic_components[0], &forward_adj);
                return Err(TopologyError::DisallowedCycle { cycle_path }.into());
            }
            CyclePolicy::AllowBoundedCycles {
                max_scc_size,
                max_sccs,
            } => {
                if let Some(limit) = max_sccs
                    && cyclic_components.len() > limit
                {
                    return Err(TopologyError::MaxCycleDepthExceeded {
                        depth: cyclic_components.len(),
                        max_depth: limit,
                    }
                    .into());
                }
                if let Some(max_size) = max_scc_size {
                    for comp in &cyclic_components {
                        if comp.members.len() > max_size {
                            return Err(TopologyError::MaxCycleDepthExceeded {
                                depth: comp.members.len(),
                                max_depth: max_size,
                            }
                            .into());
                        }
                    }
                }
            }
            CyclePolicy::AcyclicOnly => {}
        }

        // 8. Topological sort & DAG layer depths (using condensation DAG when cyclic).
        let (topological_order, layer_depths) = if is_acyclic {
            let order = Self::kahn_topological_sort(&all_vertices, &forward_adj);
            let depths = Self::compute_dag_layers(&order, &forward_adj);
            (Some(order), depths)
        } else {
            let depths = Self::compute_condensation_layers(&sccs, &forward_adj);
            (None, depths)
        };

        // 9. Compute iterative forward dominators from `__start__`.
        let dominators = Self::compute_dominators(&start, &all_vertices, &reverse_adj);

        Ok(TopologyReport {
            workflow_id: workflow_id.clone(),
            is_acyclic,
            vertex_count: all_vertices.len(),
            edge_count,
            topological_order,
            layer_depths,
            distance_from_start,
            distance_to_end,
            cyclic_components,
            feedback_back_edges,
            dominators,
        })
    }

    fn validate_edge_endpoints(
        registry: &NodeEdgeRegistry,
        channels: &ChannelRegistry,
    ) -> WorkflowResult<()> {
        for edge in registry.static_edges() {
            if edge.from.is_end() {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "source (cannot exit __end__)".to_owned(),
                    node_id: edge.from.as_str().to_owned(),
                }
                .into());
            }
            if edge.to.is_start() {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "target (cannot enter __start__)".to_owned(),
                    node_id: edge.to.as_str().to_owned(),
                }
                .into());
            }
            if !registry.is_valid_endpoint(&edge.from) {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "source".to_owned(),
                    node_id: edge.from.as_str().to_owned(),
                }
                .into());
            }
            if !registry.is_valid_endpoint(&edge.to) {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "target".to_owned(),
                    node_id: edge.to.as_str().to_owned(),
                }
                .into());
            }
        }

        for cond in registry.conditional_edges() {
            if cond.source.is_end() || !registry.is_valid_endpoint(&cond.source) {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "conditional source".to_owned(),
                    node_id: cond.source.as_str().to_owned(),
                }
                .into());
            }
            if cond.branches.is_empty() {
                return Err(TopologyError::EmptyConditionalBranches {
                    source_node: cond.source.as_str().to_owned(),
                }
                .into());
            }
            for target in cond.branches.values() {
                if target.is_start() || !registry.is_valid_endpoint(target) {
                    return Err(TopologyError::UnknownNodeReference {
                        endpoint: "conditional branch target".to_owned(),
                        node_id: target.as_str().to_owned(),
                    }
                    .into());
                }
            }
        }

        for barrier in registry.barrier_edges() {
            if barrier.target.is_start() || !registry.is_valid_endpoint(&barrier.target) {
                return Err(TopologyError::UnknownNodeReference {
                    endpoint: "barrier target".to_owned(),
                    node_id: barrier.target.as_str().to_owned(),
                }
                .into());
            }
            for src in &barrier.sources {
                if src.is_end() || !registry.is_valid_endpoint(src) {
                    return Err(TopologyError::UnknownNodeReference {
                        endpoint: "barrier source".to_owned(),
                        node_id: src.as_str().to_owned(),
                    }
                    .into());
                }
            }
        }

        for (ch_key, ch) in channels.channels() {
            if ch.kind() == ChannelKind::EphemeralBarrier
                && let Some(producers) = ch.expected_barrier_producers()
            {
                for producer in producers {
                    if !registry.nodes().contains_key(producer) {
                        return Err(TopologyError::UnknownBarrierProducer {
                            channel: ch_key.as_str().to_owned(),
                            producer: producer.as_str().to_owned(),
                        }
                        .into());
                    }
                }
            }
        }

        Ok(())
    }

    fn bfs_distances(
        origin: &NodeId,
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> BTreeMap<NodeId, usize> {
        let mut dist = BTreeMap::new();
        let mut queue = VecDeque::new();
        dist.insert(origin.clone(), 0);
        queue.push_back(origin.clone());

        while let Some(curr) = queue.pop_front() {
            let next_d = dist[&curr] + 1;
            if let Some(neighbors) = adj.get(&curr) {
                for nb in neighbors {
                    if !dist.contains_key(nb) {
                        dist.insert(nb.clone(), next_d);
                        queue.push_back(nb.clone());
                    }
                }
            }
        }
        dist
    }

    fn tarjan_sccs(
        vertices: &BTreeSet<NodeId>,
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> Vec<BTreeSet<NodeId>> {
        struct TarjanState<'a> {
            adj: &'a BTreeMap<NodeId, BTreeSet<NodeId>>,
            index_counter: usize,
            indices: BTreeMap<NodeId, usize>,
            lowlink: BTreeMap<NodeId, usize>,
            stack: Vec<NodeId>,
            on_stack: BTreeSet<NodeId>,
            sccs: Vec<BTreeSet<NodeId>>,
        }

        fn strongconnect(v: &NodeId, st: &mut TarjanState<'_>) {
            let idx = st.index_counter;
            st.index_counter += 1;
            st.indices.insert(v.clone(), idx);
            st.lowlink.insert(v.clone(), idx);
            st.stack.push(v.clone());
            st.on_stack.insert(v.clone());

            if let Some(neighbors) = st.adj.get(v) {
                for w in neighbors {
                    if !st.indices.contains_key(w) {
                        strongconnect(w, st);
                        let low_w = st.lowlink[w];
                        let low_v = st.lowlink[v];
                        if low_w < low_v {
                            st.lowlink.insert(v.clone(), low_w);
                        }
                    } else if st.on_stack.contains(w) {
                        let idx_w = st.indices[w];
                        let low_v = st.lowlink[v];
                        if idx_w < low_v {
                            st.lowlink.insert(v.clone(), idx_w);
                        }
                    }
                }
            }

            if st.lowlink[v] == st.indices[v] {
                let mut component = BTreeSet::new();
                while let Some(w) = st.stack.pop() {
                    st.on_stack.remove(&w);
                    let done = &w == v;
                    component.insert(w);
                    if done {
                        break;
                    }
                }
                st.sccs.push(component);
            }
        }

        let mut state = TarjanState {
            adj,
            index_counter: 0,
            indices: BTreeMap::new(),
            lowlink: BTreeMap::new(),
            stack: Vec::new(),
            on_stack: BTreeSet::new(),
            sccs: Vec::new(),
        };

        for v in vertices {
            if !state.indices.contains_key(v) {
                strongconnect(v, &mut state);
            }
        }
        state.sccs.reverse();
        state.sccs
    }

    fn find_feedback_back_edges(
        start: &NodeId,
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> Vec<(NodeId, NodeId)> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Color {
            Gray,
            Black,
        }

        fn dfs(
            u: &NodeId,
            adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
            colors: &mut BTreeMap<NodeId, Color>,
            back_edges: &mut Vec<(NodeId, NodeId)>,
        ) {
            colors.insert(u.clone(), Color::Gray);
            if let Some(neighbors) = adj.get(u) {
                for v in neighbors {
                    match colors.get(v) {
                        Some(Color::Gray) => back_edges.push((u.clone(), v.clone())),
                        Some(Color::Black) => {}
                        None => dfs(v, adj, colors, back_edges),
                    }
                }
            }
            colors.insert(u.clone(), Color::Black);
        }

        let mut colors = BTreeMap::new();
        let mut back_edges = Vec::new();
        dfs(start, adj, &mut colors, &mut back_edges);
        back_edges
    }

    fn extract_witness_cycle(
        comp: &CyclicComponent,
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> Vec<String> {
        let start = comp
            .entry_nodes
            .iter()
            .next()
            .or_else(|| comp.members.iter().next())
            .expect("cyclic component non-empty");

        if comp.members.len() == 1 {
            return vec![start.as_str().to_owned(), start.as_str().to_owned()];
        }

        // BFS inside `comp.members` to find shortest returning cycle to `start`.
        let mut parent: BTreeMap<NodeId, NodeId> = BTreeMap::new();
        let mut queue = VecDeque::new();
        if let Some(neighbors) = adj.get(start) {
            for nb in neighbors {
                if comp.members.contains(nb) {
                    parent.insert(nb.clone(), start.clone());
                    queue.push_back(nb.clone());
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if &curr == start {
                let mut path = vec![start.as_str().to_owned()];
                let mut walk = parent.get(start);
                while let Some(p) = walk {
                    path.push(p.as_str().to_owned());
                    if p == start {
                        break;
                    }
                    walk = parent.get(p);
                }
                path.reverse();
                return path;
            }
            if let Some(neighbors) = adj.get(&curr) {
                for nb in neighbors {
                    if comp.members.contains(nb) && !parent.contains_key(nb) {
                        parent.insert(nb.clone(), curr.clone());
                        queue.push_back(nb.clone());
                    }
                }
            }
        }
        comp.members.iter().map(|n| n.as_str().to_owned()).collect()
    }

    fn kahn_topological_sort(
        vertices: &BTreeSet<NodeId>,
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> Vec<NodeId> {
        let mut indegree: BTreeMap<NodeId, usize> = vertices.iter().map(|v| (v.clone(), 0)).collect();
        for neighbors in adj.values() {
            for nb in neighbors {
                if let Some(cnt) = indegree.get_mut(nb) {
                    *cnt += 1;
                }
            }
        }

        let mut ready: BTreeSet<NodeId> = indegree
            .iter()
            .filter_map(|(k, &deg)| (deg == 0).then(|| k.clone()))
            .collect();

        let mut order = Vec::with_capacity(vertices.len());
        while let Some(node) = ready.pop_first() {
            order.push(node.clone());
            if let Some(neighbors) = adj.get(&node) {
                for nb in neighbors {
                    if let Some(cnt) = indegree.get_mut(nb) {
                        *cnt -= 1;
                        if *cnt == 0 {
                            ready.insert(nb.clone());
                        }
                    }
                }
            }
        }
        order
    }

    fn compute_dag_layers(
        topo_order: &[NodeId],
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> BTreeMap<NodeId, usize> {
        let mut depths: BTreeMap<NodeId, usize> = topo_order.iter().map(|n| (n.clone(), 0)).collect();
        for node in topo_order {
            let d = depths[node];
            if let Some(neighbors) = adj.get(node) {
                for nb in neighbors {
                    let entry = depths.entry(nb.clone()).or_insert(0);
                    if d + 1 > *entry {
                        *entry = d + 1;
                    }
                }
            }
        }
        depths
    }

    fn compute_condensation_layers(
        sccs: &[BTreeSet<NodeId>],
        adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> BTreeMap<NodeId, usize> {
        let mut node_to_comp = BTreeMap::new();
        for (idx, comp) in sccs.iter().enumerate() {
            for member in comp {
                node_to_comp.insert(member.clone(), idx);
            }
        }

        let mut comp_depths = vec![0usize; sccs.len()];
        for (idx, comp) in sccs.iter().enumerate() {
            let d = comp_depths[idx];
            for member in comp {
                if let Some(neighbors) = adj.get(member) {
                    for nb in neighbors {
                        let nb_comp = node_to_comp[nb];
                        if nb_comp != idx && d + 1 > comp_depths[nb_comp] {
                            comp_depths[nb_comp] = d + 1;
                        }
                    }
                }
            }
        }

        let mut out = BTreeMap::new();
        for (node, comp_idx) in node_to_comp {
            out.insert(node, comp_depths[comp_idx]);
        }
        out
    }

    fn compute_dominators(
        start: &NodeId,
        vertices: &BTreeSet<NodeId>,
        reverse_adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    ) -> BTreeMap<NodeId, BTreeSet<NodeId>> {
        let mut dom: BTreeMap<NodeId, BTreeSet<NodeId>> = BTreeMap::new();
        let mut root_set = BTreeSet::new();
        root_set.insert(start.clone());
        dom.insert(start.clone(), root_set);

        for v in vertices {
            if v != start {
                dom.insert(v.clone(), vertices.clone());
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for v in vertices {
                if v == start {
                    continue;
                }
                let Some(preds) = reverse_adj.get(v) else {
                    continue;
                };
                let mut new_dom: Option<BTreeSet<NodeId>> = None;
                for p in preds {
                    if let Some(p_dom) = dom.get(p) {
                        new_dom = Some(match new_dom {
                            None => p_dom.clone(),
                            Some(acc) => acc.intersection(p_dom).cloned().collect(),
                        });
                    }
                }
                let mut resolved = new_dom.unwrap_or_default();
                resolved.insert(v.clone());
                if dom.get(v) != Some(&resolved) {
                    dom.insert(v.clone(), resolved);
                    changed = true;
                }
            }
        }
        dom
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::registry::{
        ConditionalEdgeGroup, NodeExecutionOutput, RawClosureNode, RegisteredNode, StaticEdge,
        SyncViewRouter,
    };
    use crate::workflow_graph::types::NodeMetadata;
    use std::sync::Arc;

    fn dummy_node(name: &str) -> RegisteredNode {
        RegisteredNode {
            id: NodeId::user(name).unwrap(),
            metadata: NodeMetadata::default(),
            handler: Arc::new(RawClosureNode::new(|_req| async move {
                Ok(NodeExecutionOutput::empty())
            })),
        }
    }

    #[test]
    fn validator_detects_cycles_in_acyclic_mode_and_allows_escaped_cycles() {
        let mut reg = NodeEdgeRegistry::new();
        reg.insert_node(dummy_node("agent")).unwrap();
        reg.insert_node(dummy_node("tools")).unwrap();
        reg.add_static_edge(StaticEdge::new(
            NodeId::start(),
            NodeId::user("agent").unwrap(),
        ));
        reg.add_static_edge(StaticEdge::new(
            NodeId::user("tools").unwrap(),
            NodeId::user("agent").unwrap(),
        ));

        let mut branches = BTreeMap::new();
        branches.insert("call_tool".to_owned(), NodeId::user("tools").unwrap());
        branches.insert("finish".to_owned(), NodeId::end());
        reg.add_conditional_group(ConditionalEdgeGroup {
            source: NodeId::user("agent").unwrap(),
            router: Arc::new(SyncViewRouter::new(
                |_: &crate::workflow_graph::state_store::GraphStateView| Ok("finish"),
            )),
            branches,
            fallback_branch: None,
        });

        let wf_id = WorkflowId::new("react_loop").unwrap();
        let channels = ChannelRegistry::default();

        // Fails under AcyclicOnly
        let err = TopologyValidator::validate_and_analyze(
            &wf_id,
            &reg,
            &channels,
            CyclePolicy::AcyclicOnly,
        )
        .unwrap_err();
        assert_eq!(
            err.class(),
            crate::workflow_graph::error::ErrorClass::TopologyViolation
        );

        // Passes under AllowBoundedCycles because `agent -> __end__` provides an exit edge
        let report = TopologyValidator::validate_and_analyze(
            &wf_id,
            &reg,
            &channels,
            CyclePolicy::default(),
        )
        .unwrap();
        assert!(!report.is_acyclic);
        assert_eq!(report.cyclic_components.len(), 1);
        assert!(report.cyclic_components[0].has_conditional_router);
    }
}
