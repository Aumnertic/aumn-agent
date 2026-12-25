use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Finite execution resources tracked during concurrent DAG scheduling and leveling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    WorkerSlot,
    ShellSubprocess,
    LlmTokenBurst,
    NetworkApiSlot,
    ExclusiveWorkspaceLock,
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::WorkerSlot => "worker_slot",
            Self::ShellSubprocess => "shell_subprocess",
            Self::LlmTokenBurst => "llm_token_burst",
            Self::NetworkApiSlot => "network_api_slot",
            Self::ExclusiveWorkspaceLock => "exclusive_workspace_lock",
        };
        f.write_str(label)
    }
}

/// Capacity envelope across all `ResourceKind` pools available to the autonomous scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceQuota {
    capacities: BTreeMap<ResourceKind, u64>,
}

impl Default for ResourceQuota {
    fn default() -> Self {
        let mut capacities = BTreeMap::new();
        capacities.insert(ResourceKind::WorkerSlot, 4);
        capacities.insert(ResourceKind::ShellSubprocess, 2);
        capacities.insert(ResourceKind::LlmTokenBurst, 100_000);
        capacities.insert(ResourceKind::NetworkApiSlot, 4);
        capacities.insert(ResourceKind::ExclusiveWorkspaceLock, 1);
        Self { capacities }
    }
}

impl ResourceQuota {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(mut self, kind: ResourceKind, max_units: u64) -> Self {
        self.capacities.insert(kind, max_units);
        self
    }

    pub fn capacity_of(&self, kind: ResourceKind) -> u64 {
        self.capacities.get(&kind).copied().unwrap_or(u64::MAX)
    }

    pub fn can_accommodate(
        &self,
        in_use: &BTreeMap<ResourceKind, u64>,
        demand: &BTreeMap<ResourceKind, u64>,
    ) -> bool {
        for (&kind, &req) in demand {
            let cap = self.capacity_of(kind);
            let used = in_use.get(&kind).copied().unwrap_or(0);
            if used.saturating_add(req) > cap {
                return false;
            }
        }
        true
    }

    pub fn validate_single_node_demand(
        &self,
        demand: &BTreeMap<ResourceKind, u64>,
    ) -> AutonomyResult<()> {
        for (&kind, &req) in demand {
            let cap = self.capacity_of(kind);
            if req > cap {
                return Err(AutonomyError::ResourceCapacityExceeded {
                    resource: kind.to_string(),
                    requested: req,
                    capacity: cap,
                });
            }
        }
        Ok(())
    }
}

/// Forward/backward CPM timing and slack metrics for an individual DAG task node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScheduleMetrics {
    pub node_id: String,
    pub remaining_duration_ms: u64,
    pub earliest_start_ms: u64,
    pub earliest_finish_ms: u64,
    pub latest_start_ms: u64,
    pub latest_finish_ms: u64,
    pub total_float_ms: u64,
    pub free_float_ms: u64,
    pub is_critical: bool,
    pub topological_rank: usize,
}

/// Full Critical-Path Method (CPM) analysis report over a `DynamicTaskDag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriticalPathReport {
    pub unconstrained_makespan_ms: u64,
    pub resource_leveled_makespan_ms: u64,
    pub critical_chain: Vec<String>,
    pub all_critical_nodes: Vec<String>,
    pub metrics_by_node: BTreeMap<String, TaskScheduleMetrics>,
    pub parallelism_factor: f64,
    pub deadline_slack_ms: Option<i64>,
    pub deadline_at_risk: bool,
}

/// Batch of ready task IDs selected for immediate concurrent dispatch under `ResourceQuota`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchBatch {
    pub selected_node_ids: Vec<String>,
    pub deferred_ready_ids: Vec<String>,
    pub projected_utilization: BTreeMap<ResourceKind, u64>,
}

/// Critical-Path Method (CPM) analyzer and resource-constrained priority dispatcher.
#[derive(Debug, Clone)]
pub struct CriticalPathScheduler {
    quota: ResourceQuota,
}

impl Default for CriticalPathScheduler {
    fn default() -> Self {
        Self::new(ResourceQuota::default())
    }
}

impl CriticalPathScheduler {
    pub fn new(quota: ResourceQuota) -> Self {
        Self { quota }
    }

    pub fn quota(&self) -> &ResourceQuota {
        &self.quota
    }

    pub fn set_quota(&mut self, quota: ResourceQuota) {
        self.quota = quota;
    }

    /// Runs forward pass (ES/EF), backward pass (LS/LF), float computation, critical chain
    /// extraction, and resource-leveled makespan simulation over `dag`.
    pub fn analyze(
        &self,
        dag: &DynamicTaskDag,
        remaining_budget_ms: Option<u64>,
    ) -> AutonomyResult<CriticalPathReport> {
        let topo = dag.topological_order()?;
        if topo.is_empty() {
            return Ok(CriticalPathReport {
                unconstrained_makespan_ms: 0,
                resource_leveled_makespan_ms: 0,
                critical_chain: Vec::new(),
                all_critical_nodes: Vec::new(),
                metrics_by_node: BTreeMap::new(),
                parallelism_factor: 1.0,
                deadline_slack_ms: remaining_budget_ms.map(|b| b as i64),
                deadline_at_risk: false,
            });
        }

        let mut remaining_dur: BTreeMap<String, u64> = BTreeMap::new();
        let mut total_remaining_work_ms: u64 = 0;

        for id in &topo {
            let Some(node) = dag.get_node(id) else {
                continue;
            };
            self.quota
                .validate_single_node_demand(&node.resource_demands)?;
            let dur = if node.status.is_terminal() {
                0
            } else {
                node.effective_duration_ms()
            };
            total_remaining_work_ms = total_remaining_work_ms.saturating_add(dur);
            remaining_dur.insert(id.clone(), dur);
        }

        // 1. Forward pass: ES(v) = max_{u -> v} EF(u), EF(v) = ES(v) + dur(v)
        let mut es_map: BTreeMap<String, u64> = BTreeMap::new();
        let mut ef_map: BTreeMap<String, u64> = BTreeMap::new();
        let mut best_pred: BTreeMap<String, Option<String>> = BTreeMap::new();

        for id in &topo {
            let mut max_ef = 0u64;
            let mut argmax_pred: Option<String> = None;
            for pred in dag.predecessors_of(id) {
                let pred_ef = ef_map.get(&pred).copied().unwrap_or(0);
                if pred_ef > max_ef || (pred_ef == max_ef && argmax_pred.is_none()) {
                    max_ef = pred_ef;
                    argmax_pred = Some(pred);
                }
            }
            let dur = remaining_dur.get(id).copied().unwrap_or(0);
            es_map.insert(id.clone(), max_ef);
            ef_map.insert(id.clone(), max_ef.saturating_add(dur));
            best_pred.insert(id.clone(), argmax_pred);
        }

        let unconstrained_makespan_ms = ef_map.values().copied().max().unwrap_or(0);

        // 2. Backward pass: LF(u) = min_{u -> v} LS(v) (or makespan if sink), LS(u) = LF(u) - dur(u)
        let mut ls_map: BTreeMap<String, u64> = BTreeMap::new();
        let mut lf_map: BTreeMap<String, u64> = BTreeMap::new();

        for id in topo.iter().rev() {
            let succs = dag.successors_of(id);
            let lf = if succs.is_empty() {
                unconstrained_makespan_ms
            } else {
                succs
                    .iter()
                    .filter_map(|s| ls_map.get(s).copied())
                    .min()
                    .unwrap_or(unconstrained_makespan_ms)
            };
            let dur = remaining_dur.get(id).copied().unwrap_or(0);
            let ls = lf.saturating_sub(dur);
            lf_map.insert(id.clone(), lf);
            ls_map.insert(id.clone(), ls);
        }

        // 3. Assemble per-node metrics, floats, and critical status.
        let mut metrics_by_node = BTreeMap::new();
        let mut all_critical_nodes = Vec::new();

        for (rank, id) in topo.iter().enumerate() {
            let dur = remaining_dur.get(id).copied().unwrap_or(0);
            let es = es_map[id];
            let ef = ef_map[id];
            let ls = ls_map[id];
            let lf = lf_map[id];
            let total_float = ls.saturating_sub(es);

            let succs = dag.successors_of(id);
            let free_float = if succs.is_empty() {
                unconstrained_makespan_ms.saturating_sub(ef)
            } else {
                let min_succ_es = succs
                    .iter()
                    .filter_map(|s| es_map.get(s).copied())
                    .min()
                    .unwrap_or(ef);
                min_succ_es.saturating_sub(ef)
            };

            let is_critical = dur > 0 && total_float == 0;
            if is_critical {
                all_critical_nodes.push(id.clone());
            }

            metrics_by_node.insert(
                id.clone(),
                TaskScheduleMetrics {
                    node_id: id.clone(),
                    remaining_duration_ms: dur,
                    earliest_start_ms: es,
                    earliest_finish_ms: ef,
                    latest_start_ms: ls,
                    latest_finish_ms: lf,
                    total_float_ms: total_float,
                    free_float_ms: free_float,
                    is_critical,
                    topological_rank: rank,
                },
            );
        }

        // 4. Reconstruct primary critical chain from the active node achieving unconstrained_makespan_ms.
        let mut critical_chain = Vec::new();
        if unconstrained_makespan_ms > 0 {
            let end_node = topo
                .iter()
                .rev()
                .find(|id| {
                    ef_map.get(*id).copied() == Some(unconstrained_makespan_ms)
                        && remaining_dur.get(*id).copied().unwrap_or(0) > 0
                })
                .cloned();
            let mut cursor = end_node;
            while let Some(cur_id) = cursor {
                if remaining_dur.get(&cur_id).copied().unwrap_or(0) > 0 {
                    critical_chain.push(cur_id.clone());
                }
                cursor = best_pred.get(&cur_id).cloned().flatten();
            }
            critical_chain.reverse();
        }

        // 5. Simulate resource-leveled serial list schedule using min-LS priority rule.
        let resource_leveled_makespan_ms =
            self.simulate_resource_leveled_makespan(dag, &topo, &metrics_by_node);

        let parallelism_factor = if unconstrained_makespan_ms == 0 {
            1.0
        } else {
            (total_remaining_work_ms as f64) / (unconstrained_makespan_ms as f64)
        };

        let deadline_slack_ms =
            remaining_budget_ms.map(|budget| (budget as i64) - (resource_leveled_makespan_ms as i64));
        let deadline_at_risk = deadline_slack_ms.is_some_and(|slack| slack < 0);

        Ok(CriticalPathReport {
            unconstrained_makespan_ms,
            resource_leveled_makespan_ms,
            critical_chain,
            all_critical_nodes,
            metrics_by_node,
            parallelism_factor,
            deadline_slack_ms,
            deadline_at_risk,
        })
    }

    /// Selects the highest-priority subset of currently `Ready` tasks that fit simultaneously
    /// alongside currently `Running` tasks within `self.quota`.
    pub fn select_dispatch_batch(
        &self,
        dag: &DynamicTaskDag,
        report: &CriticalPathReport,
    ) -> DispatchBatch {
        let mut in_use: BTreeMap<ResourceKind, u64> = BTreeMap::new();
        for node in dag.nodes().values() {
            if node.status == DagNodeStatus::Running {
                for (&kind, &units) in &node.resource_demands {
                    *in_use.entry(kind).or_insert(0) += units;
                }
            }
        }

        let mut ready_candidates: Vec<&str> = dag
            .ready_nodes()
            .into_iter()
            .map(|n| n.node_id.as_str())
            .collect();

        // Sort ready tasks:
        // 1) Critical tasks / lowest total float first
        // 2) Lowest latest_start_ms (earliest required start)
        // 3) Longest duration first (LPT tie-breaker reduces tail stragglers)
        // 4) Deterministic node_id tie-breaker
        ready_candidates.sort_by(|a, b| {
            let ma = report.metrics_by_node.get(*a);
            let mb = report.metrics_by_node.get(*b);
            match (ma, mb) {
                (Some(ma), Some(mb)) => ma
                    .total_float_ms
                    .cmp(&mb.total_float_ms)
                    .then_with(|| ma.latest_start_ms.cmp(&mb.latest_start_ms))
                    .then_with(|| mb.remaining_duration_ms.cmp(&ma.remaining_duration_ms))
                    .then_with(|| a.cmp(b)),
                _ => a.cmp(b),
            }
        });

        let mut selected = Vec::new();
        let mut deferred = Vec::new();

        for cand_id in ready_candidates {
            let Some(node) = dag.get_node(cand_id) else {
                continue;
            };
            if self.quota.can_accommodate(&in_use, &node.resource_demands) {
                for (&kind, &units) in &node.resource_demands {
                    *in_use.entry(kind).or_insert(0) += units;
                }
                selected.push(cand_id.to_string());
            } else {
                deferred.push(cand_id.to_string());
            }
        }

        DispatchBatch {
            selected_node_ids: selected,
            deferred_ready_ids: deferred,
            projected_utilization: in_use,
        }
    }

    /// Discrete-event list-scheduling simulation computing makespan under `ResourceQuota`.
    fn simulate_resource_leveled_makespan(
        &self,
        dag: &DynamicTaskDag,
        topo: &[String],
        metrics: &BTreeMap<String, TaskScheduleMetrics>,
    ) -> u64 {
        let mut active_ids: Vec<String> = topo
            .iter()
            .filter(|id| {
                metrics
                    .get(*id)
                    .is_some_and(|m| m.remaining_duration_ms > 0)
            })
            .cloned()
            .collect();

        if active_ids.is_empty() {
            return 0;
        }

        // Order candidates by Latest Start ascending (standard CPM-LFT heuristic).
        active_ids.sort_by(|a, b| {
            let la = metrics.get(a).map_or(0, |m| m.latest_start_ms);
            let lb = metrics.get(b).map_or(0, |m| m.latest_start_ms);
            la.cmp(&lb)
                .then_with(|| {
                    let ra = metrics.get(a).map_or(0, |m| m.topological_rank);
                    let rb = metrics.get(b).map_or(0, |m| m.topological_rank);
                    ra.cmp(&rb)
                })
                .then_with(|| a.cmp(b))
        });

        // Track scheduled intervals: (start_ms, finish_ms, demands)
        let mut scheduled_finish: BTreeMap<String, u64> = BTreeMap::new();
        for id in topo {
            if metrics.get(id).is_some_and(|m| m.remaining_duration_ms == 0) {
                scheduled_finish.insert(id.clone(), 0);
            }
        }
        let mut intervals: Vec<(u64, u64, BTreeMap<ResourceKind, u64>)> = Vec::new();
        let mut candidate_event_times = vec![0u64];

        let mut unscheduled = active_ids;
        while !unscheduled.is_empty() {
            // Pick the first priority task whose predecessors are all scheduled.
            let Some(pos) = unscheduled.iter().position(|id| {
                dag.predecessors_of(id)
                    .iter()
                    .all(|p| scheduled_finish.contains_key(p))
            }) else {
                break;
            };
            let task_id = unscheduled.remove(pos);
            let Some(node) = dag.get_node(&task_id) else {
                continue;
            };
            let dur = metrics
                .get(&task_id)
                .map_or(node.effective_duration_ms(), |m| m.remaining_duration_ms);

            let pred_ready_time = dag
                .predecessors_of(&task_id)
                .iter()
                .filter_map(|p| scheduled_finish.get(p).copied())
                .max()
                .unwrap_or(0);

            candidate_event_times.sort_unstable();
            candidate_event_times.dedup();

            // Find earliest t >= pred_ready_time where resources fit across [t, t + dur).
            let mut chosen_start = pred_ready_time;
            for &t in &candidate_event_times {
                if t < pred_ready_time {
                    continue;
                }
                if self.interval_fits(t, t.saturating_add(dur), &node.resource_demands, &intervals)
                {
                    chosen_start = t;
                    break;
                }
            }
            // Also check pred_ready_time explicitly if it wasn't an interval boundary.
            if pred_ready_time < chosen_start
                && self.interval_fits(
                    pred_ready_time,
                    pred_ready_time.saturating_add(dur),
                    &node.resource_demands,
                    &intervals,
                )
            {
                chosen_start = pred_ready_time;
            }

            let finish = chosen_start.saturating_add(dur);
            scheduled_finish.insert(task_id, finish);
            intervals.push((chosen_start, finish, node.resource_demands.clone()));
            candidate_event_times.push(chosen_start);
            candidate_event_times.push(finish);
        }

        scheduled_finish.values().copied().max().unwrap_or(0)
    }

    fn interval_fits(
        &self,
        start_ms: u64,
        end_ms: u64,
        demand: &BTreeMap<ResourceKind, u64>,
        existing: &[(u64, u64, BTreeMap<ResourceKind, u64>)],
    ) -> bool {
        // Check resource sum at `start_ms` and every existing interval start inside `[start_ms, end_ms)`.
        let mut check_points = vec![start_ms];
        for &(s, e, _) in existing {
            if s > start_ms && s < end_ms {
                check_points.push(s);
            }
            if e > start_ms && e < end_ms {
                check_points.push(e);
            }
        }
        check_points.sort_unstable();
        check_points.dedup();

        for t in check_points {
            let mut active_usage: BTreeMap<ResourceKind, u64> = BTreeMap::new();
            for (s, e, d) in existing {
                if *s <= t && t < *e {
                    for (&k, &u) in d {
                        *active_usage.entry(k).or_insert(0) += u;
                    }
                }
            }
            if !self.quota.can_accommodate(&active_usage, demand) {
                return false;
            }
        }
        true
    }
}
