//! Conversation Ping-Pong, Semantic Stagnation & Wait-For Deadlock Cycle Detector (`CycleDetector`)
//! — Tarjan's Strongly Connected Components (`O(V + E)`), Elementary Wait-Cycle Reconstruction,
//! Period-`k` Speaker Oscillation Detection, and Automated Circuit-Breaking Interventions.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::consensus::hybrid_text_similarity;
use crate::a2a_swarm::topology::AgentId;

/// Directed blocking dependency edge in the swarm Wait-For Graph (`waiter` blocked on `holder`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitForEdge {
    /// Blocked agent waiting for a reply, lock, or subtask result.
    pub waiter: AgentId,
    /// Agent currently holding the resource or owing the subtask response.
    pub holder: AgentId,
    /// Resource, contract, or task identifier explaining the dependency.
    pub resource_tag: String,
    /// Priority of `waiter` (lower priority waiter is chosen as deadlock victim).
    pub waiter_priority: u32,
    /// Monotonic sequence number when the wait began.
    pub sequence_no: u64,
}

/// Recorded conversational or handoff turn analyzed for ping-pong and semantic livelock loops.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationTurnSample {
    /// Monotonic turn index.
    pub turn_index: usize,
    /// Speaking / sending agent ID.
    pub from_agent: AgentId,
    /// Addressed / receiving agent ID (`None` for broadcast).
    pub to_agent: Option<AgentId>,
    /// Utterance or tool payload summary.
    pub content: String,
    /// Deterministic state/context fingerprint (`ContextVariables::fingerprint_hex`).
    pub state_fingerprint: String,
}

/// Automated governance intervention recommended when a deadlock or livelock pattern is detected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CycleIntervention {
    /// No wait-for cycle or conversational oscillation detected.
    Healthy,
    /// Repeating speaker/content oscillation without hard deadlock — inject a moderator prompt
    /// forcing summarization or alternative strategy.
    InjectModeratorPrompt {
        /// Participating agents in the repeating cycle.
        oscillating_agents: Vec<AgentId>,
        /// Detected period length (e.g., `2` for `A -> B -> A -> B`).
        period: usize,
        /// Diagnostic prompt to inject.
        moderator_instruction: String,
    },
    /// Severe stagnant ping-pong where state fingerprint and semantic output stopped advancing —
    /// force-break the handoff loop immediately.
    ForceBreakLoop {
        /// Agents locked in stagnant ping-pong.
        involved_agents: Vec<AgentId>,
        /// Consecutive stagnant turns observed.
        stagnant_turns: usize,
        /// Explanation of the trip condition.
        reason: String,
    },
    /// Hard wait-for graph deadlock (`A -> B -> ... -> A`) — abort/preempt `victim_agent`'s wait
    /// edge to restore progress.
    AbortDeadlockVictim {
        /// Ordered elementary cycle `[v0, v1, ..., vk, v0]`.
        cycle_path: Vec<AgentId>,
        /// Lowest-priority (or youngest) waiter chosen for preemption.
        victim_agent: AgentId,
        /// Resource tag on the preempted edge.
        victim_resource_tag: String,
    },
}

/// Threshold configuration for [`CycleDetector`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CycleDetectorConfig {
    /// Sliding window of recent turns retained for oscillation analysis.
    pub history_window: usize,
    /// Number of full consecutive period repetitions (e.g., `3` repeats of `(A, B)`) that triggers
    /// [`CycleIntervention::InjectModeratorPrompt`].
    pub soft_oscillation_repeats: usize,
    /// Number of full consecutive period repetitions accompanied by unchanged `state_fingerprint`
    /// that triggers [`CycleIntervention::ForceBreakLoop`].
    pub hard_stagnation_repeats: usize,
    /// Maximum period length `k` (`2..=max_period`) scanned in speaker sequences.
    pub max_period: usize,
    /// Minimum [`hybrid_text_similarity`] (`[0.0, 1.0]`) classifying consecutive utterances by the
    /// same agent as semantically repetitive.
    pub semantic_repetition_threshold: f64,
}

impl Default for CycleDetectorConfig {
    fn default() -> Self {
        Self {
            history_window: 32,
            soft_oscillation_repeats: 3,
            hard_stagnation_repeats: 4,
            max_period: 4,
            semantic_repetition_threshold: 0.86,
        }
    }
}

/// Stateful runtime monitor combining a Tarjan SCC wait-for deadlock detector with an n-gram &
/// semantic stagnation conversation ping-pong detector.
#[derive(Debug, Clone)]
pub struct CycleDetector {
    config: CycleDetectorConfig,
    wait_edges: BTreeMap<(AgentId, AgentId), WaitForEdge>,
    wait_seq_clock: u64,
    recent_turns: VecDeque<ConversationTurnSample>,
}

impl CycleDetector {
    /// Creates a new [`CycleDetector`].
    pub fn new(config: CycleDetectorConfig) -> Self {
        Self {
            config,
            wait_edges: BTreeMap::new(),
            wait_seq_clock: 0,
            recent_turns: VecDeque::new(),
        }
    }

    /// Registers a blocking dependency `waiter -> holder` and immediately checks for newly formed
    /// wait-for deadlocks.
    pub fn register_wait(
        &mut self,
        waiter: impl Into<String>,
        holder: impl Into<String>,
        resource_tag: impl Into<String>,
        waiter_priority: u32,
    ) -> CycleIntervention {
        let w = waiter.into();
        let h = holder.into();
        self.wait_seq_clock += 1;
        let edge = WaitForEdge {
            waiter: w.clone(),
            holder: h.clone(),
            resource_tag: resource_tag.into(),
            waiter_priority,
            sequence_no: self.wait_seq_clock,
        };
        self.wait_edges.insert((w, h), edge);
        self.detect_deadlock()
    }

    /// Clears a specific blocking edge `waiter -> holder` once satisfied or canceled.
    pub fn clear_wait(&mut self, waiter: &str, holder: &str) -> bool {
        self.wait_edges
            .remove(&(waiter.to_owned(), holder.to_owned()))
            .is_some()
    }

    /// Clears all outgoing wait edges owned by `waiter`.
    pub fn clear_all_waits_for(&mut self, waiter: &str) -> usize {
        let before = self.wait_edges.len();
        self.wait_edges.retain(|(w, _), _| w != waiter);
        before - self.wait_edges.len()
    }

    /// Runs Tarjan's Strongly Connected Components algorithm (`O(V + E)`) over the Wait-For Graph,
    /// extracts an exact elementary wait cycle if one exists, and selects the lowest-priority
    /// (tie-broken by youngest `sequence_no`) victim edge to preempt.
    pub fn detect_deadlock(&self) -> CycleIntervention {
        if self.wait_edges.is_empty() {
            return CycleIntervention::Healthy;
        }

        // Check trivial self-deadlock `A -> A` first.
        for ((w, h), edge) in &self.wait_edges {
            if w == h {
                return CycleIntervention::AbortDeadlockVictim {
                    cycle_path: vec![w.clone(), h.clone()],
                    victim_agent: w.clone(),
                    victim_resource_tag: edge.resource_tag.clone(),
                };
            }
        }

        let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut vertices: BTreeSet<&str> = BTreeSet::new();
        for (w, h) in self.wait_edges.keys() {
            vertices.insert(w.as_str());
            vertices.insert(h.as_str());
            adj.entry(w.as_str()).or_default().push(h.as_str());
        }

        let sccs = tarjan_strongly_connected_components(&vertices, &adj);
        let Some(cyclic_scc) = sccs.into_iter().find(|comp| comp.len() >= 2) else {
            return CycleIntervention::Healthy;
        };

        let cycle_path = extract_elementary_cycle_in_scc(&cyclic_scc, &adj);
        if cycle_path.len() < 2 {
            return CycleIntervention::Healthy;
        }

        // Identify the best victim edge `(cycle_path[i], cycle_path[i+1])`:
        // lowest `waiter_priority`, breaking ties by highest (youngest) `sequence_no`.
        let mut victim_edge: Option<&WaitForEdge> = None;
        for win in cycle_path.windows(2) {
            let key = (win[0].clone(), win[1].clone());
            if let Some(edge) = self.wait_edges.get(&key) {
                let replace = match victim_edge {
                    None => true,
                    Some(curr) => {
                        edge.waiter_priority < curr.waiter_priority
                            || (edge.waiter_priority == curr.waiter_priority
                                && edge.sequence_no > curr.sequence_no)
                    }
                };
                if replace {
                    victim_edge = Some(edge);
                }
            }
        }

        let chosen = victim_edge.expect("every cycle window is a registered wait edge");
        CycleIntervention::AbortDeadlockVictim {
            cycle_path,
            victim_agent: chosen.waiter.clone(),
            victim_resource_tag: chosen.resource_tag.clone(),
        }
    }

    /// Records a new conversational or handoff turn and evaluates both hard deadlock state and
    /// period-`k` ping-pong / semantic stagnation loops.
    pub fn observe_turn(&mut self, sample: ConversationTurnSample) -> CycleIntervention {
        let deadlock = self.detect_deadlock();
        if deadlock != CycleIntervention::Healthy {
            return deadlock;
        }

        while self.recent_turns.len() >= self.config.history_window.max(8) {
            self.recent_turns.pop_front();
        }
        self.recent_turns.push_back(sample);

        if let Some(semantic_trip) = self.check_same_agent_semantic_stagnation() {
            return semantic_trip;
        }

        self.check_periodic_speaker_oscillation()
    }

    fn check_same_agent_semantic_stagnation(&self) -> Option<CycleIntervention> {
        let n = self.recent_turns.len();
        let needed = self.config.hard_stagnation_repeats.max(3);
        if n < needed {
            return None;
        }

        // Check if an agent's last `needed` utterances have identical state fingerprint AND high
        // pairwise semantic similarity (e.g., repeating the same failed tool call or prompt).
        let latest = &self.recent_turns[n - 1];
        let same_speaker_tail: Vec<&ConversationTurnSample> = self
            .recent_turns
            .iter()
            .rev()
            .filter(|t| t.from_agent == latest.from_agent)
            .take(needed)
            .collect();

        if same_speaker_tail.len() < needed {
            return None;
        }

        let stagnant_state = same_speaker_tail
            .iter()
            .all(|t| t.state_fingerprint == latest.state_fingerprint);
        if !stagnant_state {
            return None;
        }

        let repetitive_content = same_speaker_tail.windows(2).all(|pair| {
            hybrid_text_similarity(&pair[0].content, &pair[1].content)
                >= self.config.semantic_repetition_threshold
        });

        if repetitive_content {
            let mut involved = vec![latest.from_agent.clone()];
            if let Some(ref peer) = latest.to_agent
                && !involved.contains(peer)
            {
                involved.push(peer.clone());
            }
            return Some(CycleIntervention::ForceBreakLoop {
                involved_agents: involved,
                stagnant_turns: same_speaker_tail.len(),
                reason: format!(
                    "agent `{}` emitted {} semantically identical turns (>= {:.2}) without state progress",
                    latest.from_agent,
                    same_speaker_tail.len(),
                    self.config.semantic_repetition_threshold
                ),
            });
        }
        None
    }

    fn check_periodic_speaker_oscillation(&self) -> CycleIntervention {
        let speakers: Vec<&str> = self
            .recent_turns
            .iter()
            .map(|t| t.from_agent.as_str())
            .collect();
        let n = speakers.len();

        for period in 2..=self.config.max_period.max(2) {
            let hard_len = period * self.config.hard_stagnation_repeats.max(2);
            if n >= hard_len && has_exact_tail_period(&speakers, period, self.config.hard_stagnation_repeats) {
                let tail_slice: Vec<&ConversationTurnSample> =
                    self.recent_turns.iter().skip(n - hard_len).collect();
                let first_fp = &tail_slice[0].state_fingerprint;
                let state_unchanged = tail_slice.iter().all(|t| &t.state_fingerprint == first_fp);
                if state_unchanged {
                    let involved = unique_ordered(&speakers[n - period..]);
                    return CycleIntervention::ForceBreakLoop {
                        involved_agents: involved,
                        stagnant_turns: hard_len,
                        reason: format!(
                            "period-{period} speaker ping-pong repeated {} times with zero state mutation",
                            self.config.hard_stagnation_repeats
                        ),
                    };
                }
            }

            let soft_len = period * self.config.soft_oscillation_repeats.max(2);
            if n >= soft_len
                && has_exact_tail_period(&speakers, period, self.config.soft_oscillation_repeats)
            {
                let involved = unique_ordered(&speakers[n - period..]);
                if involved.len() >= 2 {
                    return CycleIntervention::InjectModeratorPrompt {
                        moderator_instruction: format!(
                            "Detected {}-turn period-{period} ping-pong cycle among [{}]. Synthesize current findings or escalate instead of transferring back.",
                            soft_len,
                            involved.join(", ")
                        ),
                        oscillating_agents: involved,
                        period,
                    };
                }
            }
        }

        CycleIntervention::Healthy
    }
}

fn has_exact_tail_period(seq: &[&str], period: usize, repeats: usize) -> bool {
    let total = period * repeats;
    if seq.len() < total || period == 0 {
        return false;
    }
    let start = seq.len() - total;
    let pattern = &seq[start..start + period];
    // Require at least 2 distinct speakers inside the motif so `[A, A]` isn't misclassified as period-2.
    if pattern.iter().all(|&x| x == pattern[0]) {
        return false;
    }
    for r in 1..repeats {
        let slice = &seq[start + r * period..start + (r + 1) * period];
        if slice != pattern {
            return false;
        }
    }
    true
}

fn unique_ordered(slice: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for &s in slice {
        let owned = s.to_owned();
        if !out.contains(&owned) {
            out.push(owned);
        }
    }
    out
}

struct TarjanState<'a> {
    index_counter: usize,
    indices: BTreeMap<&'a str, usize>,
    lowlink: BTreeMap<&'a str, usize>,
    stack: Vec<&'a str>,
    on_stack: BTreeSet<&'a str>,
    sccs: Vec<BTreeSet<String>>,
}

fn tarjan_strongly_connected_components<'a>(
    vertices: &BTreeSet<&'a str>,
    adj: &BTreeMap<&'a str, Vec<&'a str>>,
) -> Vec<BTreeSet<String>> {
    let mut st = TarjanState {
        index_counter: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        sccs: Vec::new(),
    };

    for &v in vertices {
        if !st.indices.contains_key(v) {
            strongconnect(v, adj, &mut st);
        }
    }
    st.sccs
}

fn strongconnect<'a>(
    v: &'a str,
    adj: &BTreeMap<&'a str, Vec<&'a str>>,
    st: &mut TarjanState<'a>,
) {
    let idx = st.index_counter;
    st.index_counter += 1;
    st.indices.insert(v, idx);
    st.lowlink.insert(v, idx);
    st.stack.push(v);
    st.on_stack.insert(v);

    if let Some(neighbors) = adj.get(v) {
        for &w in neighbors {
            if !st.indices.contains_key(w) {
                strongconnect(w, adj, st);
                let low_v = st.lowlink[v];
                let low_w = st.lowlink[w];
                st.lowlink.insert(v, low_v.min(low_w));
            } else if st.on_stack.contains(w) {
                let low_v = st.lowlink[v];
                let idx_w = st.indices[w];
                st.lowlink.insert(v, low_v.min(idx_w));
            }
        }
    }

    if st.lowlink[v] == st.indices[v] {
        let mut comp = BTreeSet::new();
        while let Some(w) = st.stack.pop() {
            st.on_stack.remove(w);
            comp.insert(w.to_owned());
            if w == v {
                break;
            }
        }
        st.sccs.push(comp);
    }
}

fn extract_elementary_cycle_in_scc(
    scc: &BTreeSet<String>,
    adj: &BTreeMap<&str, Vec<&str>>,
) -> Vec<String> {
    let Some(start) = scc.iter().next() else {
        return Vec::new();
    };
    // BFS shortest directed path from every neighbor of `start` (inside `scc`) back to `start`.
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();

    if let Some(neighbors) = adj.get(start.as_str()) {
        for &n in neighbors {
            if scc.contains(n) {
                if n == start {
                    return vec![start.clone(), start.clone()];
                }
                visited.insert(n.to_owned());
                queue.push_back(vec![start.clone(), n.to_owned()]);
            }
        }
    }

    while let Some(path) = queue.pop_front() {
        let last = path.last().expect("non-empty path");
        if let Some(neighbors) = adj.get(last.as_str()) {
            for &next in neighbors {
                if !scc.contains(next) {
                    continue;
                }
                if next == start {
                    let mut closed = path;
                    closed.push(start.clone());
                    return closed;
                }
                if visited.insert(next.to_owned()) {
                    let mut extended = path.clone();
                    extended.push(next.to_owned());
                    queue.push_back(extended);
                }
            }
        }
    }
    Vec::new()
}
