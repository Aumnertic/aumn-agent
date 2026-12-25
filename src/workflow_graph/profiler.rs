use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::workflow_graph::budget::BudgetUsageSnapshot;
use crate::workflow_graph::error::{WorkflowError, WorkflowResult};
use crate::workflow_graph::observer::SuperstepObserver;
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    NodeExecutionMetric, NodeId, RunId, RunStatus, SuperstepIndex, SuperstepMetrics, WorkflowId,
};

/// Microsecond-resolution execution span recorded for one node invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfiledNodeSpan {
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub attempt: u32,
    pub start_offset_us: u64,
    pub duration_us: u64,
    pub tokens_consumed: u64,
    pub cost_micros_consumed: u64,
    pub channels_written_count: usize,
    pub succeeded: bool,
}

/// Microsecond-resolution execution span recorded for one BSP superstep barrier window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfiledSuperstepSpan {
    pub superstep: SuperstepIndex,
    pub start_offset_us: u64,
    pub duration_us: u64,
    pub active_nodes: Vec<NodeId>,
    /// The slowest node in this superstep that gated barrier commit latency.
    pub bottleneck_node: Option<NodeId>,
    pub bottleneck_duration_us: u64,
    /// `sum(node_durations_us) / superstep_duration_us`: values > 1.0 demonstrate active parallelism.
    pub effective_concurrency_ratio: f64,
    pub writes_committed: usize,
    pub delta_channel_count: usize,
}

/// Aggregated latency distribution and resource consumption per unique `NodeId`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeLatencyProfile {
    pub node_id: NodeId,
    pub invocations: usize,
    pub failures: usize,
    pub critical_path_count: usize,
    pub min_us: u64,
    pub max_us: u64,
    pub mean_us: f64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub total_us: u64,
    pub total_tokens: u64,
    pub total_cost_micros: u64,
}

/// Complete execution timeline & critical-path profiling report for a workflow run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionTimelineReport {
    pub workflow_id: Option<WorkflowId>,
    pub run_id: Option<RunId>,
    pub terminal_status: Option<RunStatus>,
    pub wall_clock_us: u64,
    pub cumulative_node_compute_us: u64,
    /// `cumulative_node_compute_us / wall_clock_us` speedup achieved through BSP concurrency.
    pub parallelism_speedup: f64,
    /// Sequence of `(superstep, bottleneck_node, duration_us)` forming the empirical critical path.
    pub empirical_critical_path: Vec<(SuperstepIndex, NodeId, u64)>,
    /// Node summaries sorted descending by `total_us` hotspot contribution.
    pub hotspot_ranking: Vec<NodeLatencyProfile>,
    pub superstep_spans: Vec<ProfiledSuperstepSpan>,
    pub node_spans: Vec<ProfiledNodeSpan>,
}

impl ExecutionTimelineReport {
    /// Exports recorded superstep and node spans in Google Chrome Trace Event / Perfetto JSON format
    /// (`{"traceEvents": [...]}` with `"ph": "X"` complete duration events).
    pub fn to_chrome_trace_json(&self) -> Value {
        let mut events = Vec::with_capacity(self.superstep_spans.len() + self.node_spans.len());
        let pid = 1;

        for step in &self.superstep_spans {
            events.push(json!({
                "name": format!("superstep_{}", step.superstep.as_u64()),
                "cat": "bsp_superstep",
                "ph": "X",
                "ts": step.start_offset_us,
                "dur": step.duration_us,
                "pid": pid,
                "tid": 0,
                "args": {
                    "active_nodes": step.active_nodes,
                    "bottleneck_node": step.bottleneck_node,
                    "concurrency_ratio": step.effective_concurrency_ratio,
                    "writes_committed": step.writes_committed,
                }
            }));
        }

        // Assign stable deterministic thread IDs (`1..=N`) per unique `NodeId` lane.
        let mut lane_ids: BTreeMap<&NodeId, usize> = BTreeMap::new();
        for span in &self.node_spans {
            let next_tid = lane_ids.len() + 1;
            let tid = *lane_ids.entry(&span.node_id).or_insert(next_tid);
            events.push(json!({
                "name": span.node_id.as_str(),
                "cat": if span.succeeded { "node_ok" } else { "node_error" },
                "ph": "X",
                "ts": span.start_offset_us,
                "dur": span.duration_us,
                "pid": pid,
                "tid": tid,
                "args": {
                    "superstep": span.superstep.as_u64(),
                    "attempt": span.attempt,
                    "tokens": span.tokens_consumed,
                    "cost_micros": span.cost_micros_consumed,
                    "channels_written": span.channels_written_count,
                    "succeeded": span.succeeded,
                }
            }));
        }

        json!({
            "displayTimeUnit": "ms",
            "metadata": {
                "workflow_id": self.workflow_id,
                "run_id": self.run_id,
                "wall_clock_us": self.wall_clock_us,
                "parallelism_speedup": self.parallelism_speedup,
            },
            "traceEvents": events,
        })
    }
}

#[derive(Default)]
struct ProfilerMutableState {
    anchor: Option<Instant>,
    workflow_id: Option<WorkflowId>,
    run_id: Option<RunId>,
    terminal_status: Option<RunStatus>,
    finished_offset_us: Option<u64>,
    open_supersteps: BTreeMap<SuperstepIndex, (u64, Instant, Vec<NodeId>)>,
    open_nodes: BTreeMap<(SuperstepIndex, NodeId), (u64, Instant, u32)>,
    superstep_spans: Vec<ProfiledSuperstepSpan>,
    node_spans: Vec<ProfiledNodeSpan>,
}

impl ProfilerMutableState {
    fn offset_us(&mut self) -> u64 {
        let base = *self.anchor.get_or_insert_with(Instant::now);
        u64::try_from(base.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// High-resolution `SuperstepObserver` profiling per-node latencies, BSP concurrency speedup,
/// empirical critical path bottlenecks, and Perfetto / Chrome Trace timeline exports.
#[derive(Clone, Default)]
pub struct ExecutionTimelineProfiler {
    inner: Arc<Mutex<ProfilerMutableState>>,
}

impl std::fmt::Debug for ExecutionTimelineProfiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionTimelineProfiler")
            .finish_non_exhaustive()
    }
}

impl ExecutionTimelineProfiler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Synthesizes an `ExecutionTimelineReport` from all spans captured so far.
    pub fn build_report(&self) -> WorkflowResult<ExecutionTimelineReport> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;

        let wall_clock_us = guard
            .finished_offset_us
            .or_else(|| {
                guard
                    .anchor
                    .map(|a| u64::try_from(a.elapsed().as_micros()).unwrap_or(u64::MAX))
            })
            .unwrap_or(0);

        let cumulative_node_compute_us: u64 =
            guard.node_spans.iter().map(|s| s.duration_us).sum();

        let parallelism_speedup = if wall_clock_us > 0 {
            (cumulative_node_compute_us as f64) / (wall_clock_us as f64)
        } else {
            1.0
        };

        let mut empirical_critical_path = Vec::new();
        let mut critical_counts: BTreeMap<NodeId, usize> = BTreeMap::new();
        for step in &guard.superstep_spans {
            if let Some(bn) = &step.bottleneck_node {
                *critical_counts.entry(bn.clone()).or_insert(0) += 1;
                empirical_critical_path.push((
                    step.superstep,
                    bn.clone(),
                    step.bottleneck_duration_us,
                ));
            }
        }

        // Group node spans by `NodeId` to compute exact percentiles (`p50`, `p95`, `p99`).
        let mut grouped: BTreeMap<NodeId, Vec<&ProfiledNodeSpan>> = BTreeMap::new();
        for span in &guard.node_spans {
            grouped.entry(span.node_id.clone()).or_default().push(span);
        }

        let mut hotspot_ranking = Vec::with_capacity(grouped.len());
        for (node_id, spans) in grouped {
            let invocations = spans.len();
            let failures = spans.iter().filter(|s| !s.succeeded).count();
            let mut durations: Vec<u64> = spans.iter().map(|s| s.duration_us).collect();
            durations.sort_unstable();

            let total_us: u64 = durations.iter().sum();
            let min_us = durations.first().copied().unwrap_or(0);
            let max_us = durations.last().copied().unwrap_or(0);
            let mean_us = if invocations > 0 {
                (total_us as f64) / (invocations as f64)
            } else {
                0.0
            };

            let p50_us = percentile_sorted(&durations, 50);
            let p95_us = percentile_sorted(&durations, 95);
            let p99_us = percentile_sorted(&durations, 99);
            let total_tokens = spans.iter().map(|s| s.tokens_consumed).sum();
            let total_cost_micros = spans.iter().map(|s| s.cost_micros_consumed).sum();
            let critical_path_count = critical_counts.get(&node_id).copied().unwrap_or(0);

            hotspot_ranking.push(NodeLatencyProfile {
                node_id,
                invocations,
                failures,
                critical_path_count,
                min_us,
                max_us,
                mean_us,
                p50_us,
                p95_us,
                p99_us,
                total_us,
                total_tokens,
                total_cost_micros,
            });
        }

        hotspot_ranking.sort_by(|a, b| b.total_us.cmp(&a.total_us));

        Ok(ExecutionTimelineReport {
            workflow_id: guard.workflow_id.clone(),
            run_id: guard.run_id.clone(),
            terminal_status: guard.terminal_status,
            wall_clock_us,
            cumulative_node_compute_us,
            parallelism_speedup,
            empirical_critical_path,
            hotspot_ranking,
            superstep_spans: guard.superstep_spans.clone(),
            node_spans: guard.node_spans.clone(),
        })
    }
}

fn percentile_sorted(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

#[async_trait]
impl SuperstepObserver for ExecutionTimelineProfiler {
    async fn on_run_started(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        _initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        guard.anchor = Some(Instant::now());
        guard.workflow_id = Some(workflow_id.clone());
        guard.run_id = Some(run_id.clone());
        Ok(())
    }

    async fn on_superstep_started(
        &self,
        _run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &[NodeId],
        _state_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        let start_us = guard.offset_us();
        guard
            .open_supersteps
            .insert(superstep, (start_us, Instant::now(), frontier.to_vec()));
        Ok(())
    }

    async fn on_node_started(
        &self,
        _run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        let start_us = guard.offset_us();
        guard
            .open_nodes
            .insert((superstep, node_id.clone()), (start_us, Instant::now(), attempt));
        Ok(())
    }

    async fn on_node_completed(
        &self,
        _run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        let now_us = guard.offset_us();
        let (start_offset_us, duration_us, attempt) = match guard
            .open_nodes
            .remove(&(metric.superstep, metric.node_id.clone()))
        {
            Some((s_us, timer, att)) => {
                let dur = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
                (s_us, dur.max(1), att)
            }
            None => {
                let dur = metric.duration_ms.saturating_mul(1_000).max(1);
                (now_us.saturating_sub(dur), dur, 1)
            }
        };

        guard.node_spans.push(ProfiledNodeSpan {
            node_id: metric.node_id.clone(),
            superstep: metric.superstep,
            attempt,
            start_offset_us,
            duration_us,
            tokens_consumed: metric.tokens_consumed,
            cost_micros_consumed: metric.cost_micros_consumed,
            channels_written_count: metric.channels_written.len(),
            succeeded: metric.succeeded,
        });
        Ok(())
    }

    async fn on_superstep_committed(
        &self,
        _run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        _post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        let now_us = guard.offset_us();
        let (start_offset_us, duration_us, active_nodes) =
            match guard.open_supersteps.remove(&metrics.superstep) {
                Some((s_us, timer, nodes)) => {
                    let dur = u64::try_from(timer.elapsed().as_micros()).unwrap_or(u64::MAX);
                    (s_us, dur.max(1), nodes)
                }
                None => {
                    let dur = metrics.duration_ms.saturating_mul(1_000).max(1);
                    (now_us.saturating_sub(dur), dur, metrics.active_nodes.clone())
                }
            };

        let mut step_node_sum_us = 0u64;
        let mut bottleneck_node: Option<NodeId> = None;
        let mut bottleneck_duration_us = 0u64;

        for span in guard
            .node_spans
            .iter()
            .filter(|s| s.superstep == metrics.superstep)
        {
            step_node_sum_us = step_node_sum_us.saturating_add(span.duration_us);
            if span.duration_us >= bottleneck_duration_us {
                bottleneck_duration_us = span.duration_us;
                bottleneck_node = Some(span.node_id.clone());
            }
        }

        let effective_concurrency_ratio = (step_node_sum_us as f64) / (duration_us as f64);

        guard.superstep_spans.push(ProfiledSuperstepSpan {
            superstep: metrics.superstep,
            start_offset_us,
            duration_us,
            active_nodes,
            bottleneck_node,
            bottleneck_duration_us,
            effective_concurrency_ratio,
            writes_committed: metrics.writes_committed,
            delta_channel_count: diff.deltas.len(),
        });
        Ok(())
    }

    async fn on_run_finished(
        &self,
        _workflow_id: &WorkflowId,
        _run_id: &RunId,
        status: RunStatus,
        _final_view: &GraphStateView,
        _budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkflowError::persistence("profiler mutex poisoned"))?;
        let end_us = guard.offset_us();
        guard.terminal_status = Some(status);
        guard.finished_offset_us = Some(end_us);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::pregel::ExecutionConfig;
    use serde::{Deserialize, Serialize};
    use std::time::Duration;

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    struct PerfState {
        a_done: bool,
        b_done: bool,
    }

    #[tokio::test]
    async fn profiler_identifies_critical_path_bottleneck_and_exports_chrome_trace() {
        let mut g = StateGraph::<PerfState>::new("perf_diamond").unwrap();
        g.add_node("entry", |s, _req| async move { Ok(s) })
            .unwrap()
            .add_node("fast_branch", |mut s, _req| async move {
                tokio::time::sleep(Duration::from_millis(8)).await;
                s.a_done = true;
                Ok(s)
            })
            .unwrap()
            .add_node("slow_bottleneck", |mut s, _req| async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                s.b_done = true;
                Ok(s)
            })
            .unwrap()
            .add_node("sink", |s, _req| async move { Ok(s) })
            .unwrap()
            .add_entry_edge("entry")
            .unwrap()
            .add_edge("entry", "fast_branch")
            .unwrap()
            .add_edge("entry", "slow_bottleneck")
            .unwrap()
            .add_barrier_edge(["fast_branch", "slow_bottleneck"], "sink")
            .unwrap()
            .add_finish_edge("sink")
            .unwrap();

        let profiler = Arc::new(ExecutionTimelineProfiler::new());
        let cfg = ExecutionConfig::default().with_observer(profiler.clone());
        g.compile()
            .unwrap()
            .run_with_config(PerfState::default(), cfg)
            .await
            .unwrap();

        let report = profiler.build_report().unwrap();
        assert_eq!(report.superstep_spans.len(), 3);
        assert_eq!(
            report.superstep_spans[1]
                .bottleneck_node
                .as_ref()
                .map(NodeId::as_str),
            Some("slow_bottleneck")
        );
        assert_eq!(
            report.hotspot_ranking[0].node_id.as_str(),
            "slow_bottleneck"
        );

        let chrome = report.to_chrome_trace_json();
        let trace_events = chrome["traceEvents"].as_array().unwrap();
        assert_eq!(trace_events.len(), 7);
    }
}
