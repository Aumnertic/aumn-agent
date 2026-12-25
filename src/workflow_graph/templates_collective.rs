use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::workflow_graph::channels::ListDedupPolicy;
use crate::workflow_graph::error::WorkflowResult;
use crate::workflow_graph::graph::{CompiledGraph, StateGraph};
use crate::workflow_graph::map_reduce::{
    DynamicMapReduceNode, FanInQuorumPolicy, SendPacket, ShardWorkerContext, ShardWorkerOutput,
};
use crate::workflow_graph::registry::{NodeExecutionOutput, RouteSelection};
use crate::workflow_graph::templates_common::TemplateModelBackend;
use crate::workflow_graph::types::{NodeMetadata, TypedState};

// ============================================================================
// TEMPLATE 4: MapReduce-Research (Decompose -> Parallel Dynamic Send -> Synthesize)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchEvidenceItem {
    pub sub_query: String,
    pub finding: String,
    pub citation: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MapReduceResearchState {
    pub research_question: String,
    pub sub_queries: Vec<String>,
    pub raw_findings: Vec<ResearchEvidenceItem>,
    pub ranked_evidence: Vec<ResearchEvidenceItem>,
    pub final_report: Option<String>,
}

impl MapReduceResearchState {
    pub fn new(question: impl Into<String>) -> Self {
        Self {
            research_question: question.into(),
            ..Self::default()
        }
    }
}

/// Compiler for the built-in MapReduce-Research workflow template powered by `DynamicMapReduceNode`.
pub struct MapReduceResearchWorkflowTemplate;

impl MapReduceResearchWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
        max_parallel_researchers: usize,
    ) -> WorkflowResult<CompiledGraph<MapReduceResearchState>> {
        let mut g = StateGraph::<MapReduceResearchState>::new("template_mapreduce_research")?;

        let m_decomp = Arc::clone(&model);
        g.add_raw_node(
            "decompose_question",
            NodeMetadata::new().with_tag("decomposer"),
            move |req| {
                let m = Arc::clone(&m_decomp);
                async move {
                    let before: MapReduceResearchState = req.project_state()?;
                    let (resp, toks) = m
                        .generate_structured(
                            "research_decomposer",
                            &before.research_question,
                            &json!({}),
                        )
                        .await?;
                    let sub_queries: Vec<String> = serde_json::from_value(
                        resp.get("sub_queries").cloned().unwrap_or_else(|| json!([])),
                    )
                    .unwrap_or_default();
                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("sub_queries", sub_queries)?;
                    Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
                }
            },
        )?;

        let m_shard = Arc::clone(&model);
        let fanout_node = DynamicMapReduceNode::from_closures(
            |st: &MapReduceResearchState, _view| {
                Ok(st
                    .sub_queries
                    .iter()
                    .enumerate()
                    .map(|(idx, q)| SendPacket::new(idx, format!("research_angle_{idx}"), q.clone()))
                    .collect())
            },
            move |sub_query: String, _ctx: ShardWorkerContext| {
                let m = Arc::clone(&m_shard);
                async move {
                    let (resp, toks) = m
                        .generate_structured("research_shard", &sub_query, &json!({}))
                        .await?;
                    let item = ResearchEvidenceItem {
                        sub_query,
                        finding: resp["finding"].as_str().unwrap_or("").to_owned(),
                        citation: resp["citation"].as_str().unwrap_or("").to_owned(),
                        confidence: resp["confidence"].as_f64().unwrap_or(0.5),
                    };
                    Ok(ShardWorkerOutput::new(item).with_tokens(toks))
                }
            },
            |mut st, completed_shards, _summary| {
                st.raw_findings = completed_shards.into_iter().map(|c| c.value).collect();
                Ok(st)
            },
        )
        .with_max_parallel_shards(max_parallel_researchers.max(1))
        .with_quorum(FanInQuorumPolicy::MinimumPercent { min_percent: 60 });

        g.add_map_reduce_node(
            "parallel_investigate",
            NodeMetadata::new().with_tag("map_reduce"),
            fanout_node,
        )?;

        g.add_node("deduplicate_and_rank", |mut st, _req| async move {
            let mut seen_citations = BTreeSet::new();
            let mut deduped: Vec<ResearchEvidenceItem> = st
                .raw_findings
                .iter()
                .filter(|item| seen_citations.insert(item.citation.clone()))
                .cloned()
                .collect();
            deduped.sort_by(|a, b| {
                b.confidence
                    .partial_cmp(&a.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            st.ranked_evidence = deduped;
            Ok(st)
        })?;

        let m_synth = Arc::clone(&model);
        g.add_raw_node(
            "synthesize_report",
            NodeMetadata::new().with_tag("synthesizer"),
            move |req| {
                let m = Arc::clone(&m_synth);
                async move {
                    let before: MapReduceResearchState = req.project_state()?;
                    let (resp, toks) = m
                        .generate_structured(
                            "research_synthesizer",
                            &before.research_question,
                            &json!({
                                "source_count": before.ranked_evidence.len(),
                                "evidence": before.ranked_evidence,
                            }),
                        )
                        .await?;
                    let report = resp["report"].as_str().unwrap_or("").to_owned();
                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("final_report", Some(report))?;
                    Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
                }
            },
        )?;

        g.add_entry_edge("decompose_question")?
            .add_edge("decompose_question", "parallel_investigate")?
            .add_edge("parallel_investigate", "deduplicate_and_rank")?
            .add_edge("deduplicate_and_rank", "synthesize_report")?
            .add_finish_edge("synthesize_report")?;

        g.compile()
    }
}

// ============================================================================
// TEMPLATE 5: Tree-Search (Tree-of-Thoughts / LATS Beam & Backtracking Graph)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThoughtTreeNode {
    pub node_id: String,
    pub parent_id: Option<String>,
    pub depth: u32,
    pub thought: String,
    pub value_score: f64,
    pub visits: u32,
    pub expanded: bool,
    pub is_terminal_solution: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TreeSearchWorkflowState {
    pub problem: String,
    pub beam_width: usize,
    pub max_depth: u32,
    pub current_depth: u32,
    pub arena: BTreeMap<String, ThoughtTreeNode>,
    pub active_beam: Vec<String>,
    pub winning_node_id: Option<String>,
    pub solution_path: Vec<String>,
}

impl TreeSearchWorkflowState {
    pub fn new(problem: impl Into<String>, beam_width: usize, max_depth: u32) -> Self {
        Self {
            problem: problem.into(),
            beam_width: beam_width.max(1),
            max_depth: max_depth.max(1),
            ..Self::default()
        }
    }
}

/// Compiler for the built-in Tree-Search (`seed_root -> expand_beam -> score_and_select -> reconstruct_path`) template.
pub struct TreeSearchWorkflowTemplate;

impl TreeSearchWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
    ) -> WorkflowResult<CompiledGraph<TreeSearchWorkflowState>> {
        let mut g = StateGraph::<TreeSearchWorkflowState>::new("template_tree_search")?;

        g.add_node("seed_root", |mut st, _req| async move {
            let root = ThoughtTreeNode {
                node_id: "t_root".to_owned(),
                parent_id: None,
                depth: 0,
                thought: format!("Root problem: {}", st.problem),
                value_score: 0.5,
                visits: 1,
                expanded: false,
                is_terminal_solution: false,
            };
            st.arena.insert("t_root".to_owned(), root);
            st.active_beam = vec!["t_root".to_owned()];
            st.current_depth = 0;
            Ok(st)
        })?;

        let m_exp = Arc::clone(&model);
        g.add_raw_node("expand_beam", NodeMetadata::new().with_tag("tree_expand"), move |req| {
            let m = Arc::clone(&m_exp);
            async move {
                let before: TreeSearchWorkflowState = req.project_state()?;
                let mut after = before.clone();
                let mut total_tokens = 0u64;
                let mut seq = after.arena.len();

                for parent_id in before.active_beam.clone() {
                    let Some(parent_snapshot) = after.arena.get(&parent_id).cloned() else {
                        continue;
                    };
                    let (resp, toks) = m
                        .generate_structured(
                            "tree_expander",
                            &parent_snapshot.thought,
                            &json!({
                                "depth": parent_snapshot.depth,
                                "parent_score": parent_snapshot.value_score,
                            }),
                        )
                        .await?;
                    total_tokens += toks;

                    if let Some(p_mut) = after.arena.get_mut(&parent_id) {
                        p_mut.expanded = true;
                        p_mut.visits += 1;
                    }

                    if let Some(arr) = resp["candidates"].as_array() {
                        for cand in arr {
                            seq += 1;
                            let cid = format!("t_{seq}");
                            let h = cand["heuristic"].as_f64().unwrap_or(0.5);
                            let is_sol = cand["is_solution"].as_bool().unwrap_or(false);
                            let child = ThoughtTreeNode {
                                node_id: cid.clone(),
                                parent_id: Some(parent_id.clone()),
                                depth: parent_snapshot.depth + 1,
                                thought: cand["thought"].as_str().unwrap_or("").to_owned(),
                                value_score: h,
                                visits: 1,
                                expanded: false,
                                is_terminal_solution: is_sol,
                            };
                            // Backpropagate child value improvement up ancestor lineage (LATS/MCTS backup)!
                            let mut walk = Some(parent_id.clone());
                            while let Some(anc_id) = walk {
                                if let Some(anc) = after.arena.get_mut(&anc_id) {
                                    anc.visits += 1;
                                    anc.value_score = (anc.value_score * 0.7) + (h * 0.3);
                                    walk = anc.parent_id.clone();
                                } else {
                                    break;
                                }
                            }
                            after.arena.insert(cid, child);
                        }
                    }
                }
                after.current_depth += 1;
                let patch = TreeSearchWorkflowState::diff_patch(&before, &after)?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(total_tokens))
            }
        })?;

        g.add_node("score_and_select", |mut st, _req| async move {
            // Check if any discovered candidate satisfies terminal goal criteria.
            let best_terminal = st
                .arena
                .values()
                .filter(|n| n.is_terminal_solution)
                .max_by(|a, b| {
                    a.value_score
                        .partial_cmp(&b.value_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|n| n.node_id.clone());

            if let Some(win_id) = best_terminal {
                st.winning_node_id = Some(win_id);
                st.active_beam.clear();
                return Ok(st);
            }

            // Otherwise select top `beam_width` unexpanded frontier nodes across ALL depths (enabling backtracking!).
            let total_visits = st.arena.values().map(|n| f64::from(n.visits)).sum::<f64>().max(2.0);
            let mut unexpanded: Vec<(String, f64)> = st
                .arena
                .values()
                .filter(|n| !n.expanded && n.depth < st.max_depth.max(1))
                .map(|n| {
                    let ucb_bonus = 0.15 * (total_visits.ln() / f64::from(n.visits.max(1))).sqrt();
                    (n.node_id.clone(), n.value_score + ucb_bonus)
                })
                .collect();
            unexpanded.sort_by(|a, b| {
                b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
            });

            st.active_beam = unexpanded
                .into_iter()
                .take(st.beam_width.max(1))
                .map(|(id, _)| id)
                .collect();

            if st.active_beam.is_empty() {
                st.winning_node_id = st
                    .arena
                    .values()
                    .max_by(|a, b| {
                        a.value_score
                            .partial_cmp(&b.value_score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|n| n.node_id.clone());
            }
            Ok(st)
        })?;

        g.add_node("reconstruct_path", |mut st, _req| async move {
            let mut lineage = Vec::new();
            let mut cursor = st.winning_node_id.clone();
            while let Some(id) = cursor {
                if let Some(node) = st.arena.get(&id) {
                    lineage.push(node.thought.clone());
                    cursor = node.parent_id.clone();
                } else {
                    break;
                }
            }
            lineage.reverse();
            st.solution_path = lineage;
            Ok(st)
        })?;

        g.add_entry_edge("seed_root")?
            .add_edge("seed_root", "expand_beam")?
            .add_edge("expand_beam", "score_and_select")?
            .add_conditional_edges(
                "score_and_select",
                |st: &TreeSearchWorkflowState| {
                    if st.winning_node_id.is_some()
                        || st.active_beam.is_empty()
                        || st.current_depth >= st.max_depth.max(1)
                    {
                        Ok("extract_winner")
                    } else {
                        Ok("continue_search")
                    }
                },
                [
                    ("continue_search", "expand_beam"),
                    ("extract_winner", "reconstruct_path"),
                ],
            )?
            .add_finish_edge("reconstruct_path")?;

        g.compile()
    }
}

// ============================================================================
// TEMPLATE 6: Debate-Judge (Parallel Proponent vs Skeptic BSP Fan-Out + Arbiter)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebateTurnRecord {
    pub round: u32,
    pub speaker: String,
    pub claim: String,
    pub evidence_strength: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebateJudgeVerdict {
    pub winner: String,
    pub proponent_score: f64,
    pub skeptic_score: f64,
    pub synthesis: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebateJudgeWorkflowState {
    pub motion: String,
    pub round: u32,
    pub max_rounds: u32,
    pub transcript: Vec<DebateTurnRecord>,
    pub verdict: Option<DebateJudgeVerdict>,
}

impl DebateJudgeWorkflowState {
    pub fn new(motion: impl Into<String>, max_rounds: u32) -> Self {
        Self {
            motion: motion.into(),
            round: 1,
            max_rounds: max_rounds.max(1),
            ..Self::default()
        }
    }
}

/// Compiler for the built-in Debate-Judge multi-agent adversarial debate template.
/// Demonstrates true Pregel BSP parallel fan-out (`proponent` || `skeptic` in the same superstep)
/// synchronized via a `BarrierEdge` into `round_moderator`, followed by `arbiter_judge`!
pub struct DebateJudgeWorkflowTemplate;

impl DebateJudgeWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
    ) -> WorkflowResult<CompiledGraph<DebateJudgeWorkflowState>> {
        let mut g = StateGraph::<DebateJudgeWorkflowState>::new("template_debate_judge")?;
        g.add_append_list_channel("transcript", ListDedupPolicy::None, None)?;

        g.add_node("open_floor", |mut st, _req| async move {
            if st.round == 0 {
                st.round = 1;
            }
            Ok(st)
        })?;

        let m_prop = Arc::clone(&model);
        g.add_raw_node(
            "proponent",
            NodeMetadata::new().with_tag("debater"),
            move |req| {
                let m = Arc::clone(&m_prop);
                async move {
                    let st: DebateJudgeWorkflowState = req.project_state()?;
                    let (resp, toks) = m
                        .generate_structured(
                            "debate_proponent",
                            &st.motion,
                            &json!({ "round": st.round, "history": st.transcript }),
                        )
                        .await?;
                    let turn = DebateTurnRecord {
                        round: st.round,
                        speaker: "proponent".to_owned(),
                        claim: resp["claim"].as_str().unwrap_or("").to_owned(),
                        evidence_strength: resp["evidence_strength"].as_f64().unwrap_or(0.5),
                    };
                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("transcript", vec![turn])?;
                    Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
                }
            },
        )?;

        let m_skep = Arc::clone(&model);
        g.add_raw_node(
            "skeptic",
            NodeMetadata::new().with_tag("debater"),
            move |req| {
                let m = Arc::clone(&m_skep);
                async move {
                    let st: DebateJudgeWorkflowState = req.project_state()?;
                    let (resp, toks) = m
                        .generate_structured(
                            "debate_skeptic",
                            &st.motion,
                            &json!({ "round": st.round, "history": st.transcript }),
                        )
                        .await?;
                    let turn = DebateTurnRecord {
                        round: st.round,
                        speaker: "skeptic".to_owned(),
                        claim: resp["claim"].as_str().unwrap_or("").to_owned(),
                        evidence_strength: resp["evidence_strength"].as_f64().unwrap_or(0.5),
                    };
                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("transcript", vec![turn])?;
                    Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
                }
            },
        )?;

        g.add_raw_node(
            "round_moderator",
            NodeMetadata::new().with_tag("moderator"),
            |req| async move {
                let st: DebateJudgeWorkflowState = req.project_state()?;
                let patch = crate::workflow_graph::types::StatePatch::new()
                    .set("round", st.round + 1)?;
                Ok(NodeExecutionOutput::from_patch(patch))
            },
        )?;

        let m_judge = Arc::clone(&model);
        g.add_raw_node(
            "arbiter_judge",
            NodeMetadata::new().with_tag("judge"),
            move |req| {
                let m = Arc::clone(&m_judge);
                async move {
                    let st: DebateJudgeWorkflowState = req.project_state()?;
                    let (resp, toks) = m
                        .generate_structured(
                            "debate_judge",
                            &st.motion,
                            &json!({ "transcript": st.transcript }),
                        )
                        .await?;
                    let verdict = DebateJudgeVerdict {
                        winner: resp["winner"].as_str().unwrap_or("draw").to_owned(),
                        proponent_score: resp["proponent_score"].as_f64().unwrap_or(0.0),
                        skeptic_score: resp["skeptic_score"].as_f64().unwrap_or(0.0),
                        synthesis: resp["verdict_synthesis"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned(),
                    };
                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("verdict", Some(verdict))?;
                    Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
                }
            },
        )?;

        g.add_entry_edge("open_floor")?
            .add_edge("open_floor", "proponent")?
            .add_edge("open_floor", "skeptic")?
            .add_barrier_edge(["proponent", "skeptic"], "round_moderator")?
            .add_conditional_edges(
                "round_moderator",
                |st: &DebateJudgeWorkflowState| {
                    if st.round <= st.max_rounds.max(1) {
                        Ok(RouteSelection::FanOut(vec![
                            "next_proponent".to_owned(),
                            "next_skeptic".to_owned(),
                        ]))
                    } else {
                        Ok(RouteSelection::Single("render_verdict".to_owned()))
                    }
                },
                [
                    ("next_proponent", "proponent"),
                    ("next_skeptic", "skeptic"),
                    ("render_verdict", "arbiter_judge"),
                ],
            )?
            .add_finish_edge("arbiter_judge")?;

        g.compile()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::templates_common::HeuristicTemplateBackend;
    use crate::workflow_graph::types::RunStatus;

    #[tokio::test]
    async fn mapreduce_research_tree_search_and_debate_judge_templates_converge_end_to_end() {
        let backend = Arc::new(HeuristicTemplateBackend::new());

        // 4. MapReduce-Research
        let mr_graph = MapReduceResearchWorkflowTemplate::build(backend.clone(), 4).unwrap();
        let r4 = mr_graph
            .run(MapReduceResearchState::new("SQLite WAL deterministic checkpointing"))
            .await
            .unwrap();
        assert_eq!(r4.status, RunStatus::Completed);
        assert_eq!(r4.final_state.ranked_evidence.len(), 3);
        assert!(r4.final_state.final_report.is_some());

        // 5. Tree-Search (LATS / ToT)
        let ts_graph = TreeSearchWorkflowTemplate::build(backend.clone()).unwrap();
        let r5 = ts_graph
            .run(TreeSearchWorkflowState::new("Synthesize deadlock-free barrier schedule", 2, 3))
            .await
            .unwrap();
        assert_eq!(r5.status, RunStatus::Completed);
        assert!(r5.final_state.winning_node_id.is_some());
        assert!(r5.final_state.solution_path.len() >= 3);

        // 6. Debate-Judge (2 rounds * 2 concurrent debaters = 4 transcript arguments + verdict)
        let dj_graph = DebateJudgeWorkflowTemplate::build(backend).unwrap();
        let r6 = dj_graph
            .run(DebateJudgeWorkflowState::new("Event-sourced hash-chained workflow journals", 2))
            .await
            .unwrap();
        assert_eq!(r6.status, RunStatus::Completed);
        assert_eq!(r6.final_state.transcript.len(), 4);
        assert!(r6.final_state.verdict.is_some());
    }
}
