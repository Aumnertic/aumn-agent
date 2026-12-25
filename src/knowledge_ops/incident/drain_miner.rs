//! Drain-Style Fixed-Depth Streaming Log Template Miner & Anomaly Spike Detector.
//!
//! Implements the fixed-depth Drain online log parsing parse tree:
//! - Layer 1: Token length partitioning (`token_count -> DrainTreeNode`)
//! - Layers `2..=max_depth`: Exact prefix token transitions with `<*>` wildcard
//!   routing for parameterized tokens and bounded `max_children` fanout
//! - Leaf cluster lists: token-level similarity `sim_seq >= similarity_threshold`
//!   with in-place wildcard `<*>` template generalization.
//!
//! Paired with a windowed time-bucket anomaly detector flagging both burst-rate
//! error z-score spikes and newly emerging ("novel signature") error templates.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::incident::log_formats::{LogSeverity, NormalizedLogRecord};

pub type TemplateClusterId = u64;

/// Hyperparameters for the Drain streaming template parse tree and spike detector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrainMinerConfig {
    /// Fixed prefix tree depth (excluding root and length layer; standard Drain uses `3` or `4`).
    pub max_depth: usize,
    /// Maximum child branches per internal node before routing unseen tokens to `<*>`.
    pub max_children: usize,
    /// Minimum fraction of matching non-wildcard tokens required to merge into a leaf cluster.
    pub similarity_threshold: f64,
    /// Sliding window bucket width in seconds for anomaly spike detection.
    pub bucket_width_secs: i64,
    /// Minimum z-score required to flag a template volume burst.
    pub spike_z_threshold: f64,
    /// Minimum absolute count in the spike bucket to avoid noisy low-count triggers.
    pub min_spike_count: usize,
}

impl Default for DrainMinerConfig {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_children: 64,
            similarity_threshold: 0.55,
            bucket_width_secs: 60,
            spike_z_threshold: 3.0,
            min_spike_count: 4,
        }
    }
}

/// Mined log template cluster summarizing all matching raw log occurrences.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogTemplateCluster {
    pub cluster_id: TemplateClusterId,
    pub template_tokens: Vec<String>,
    pub service_units: Vec<String>,
    pub worst_severity: LogSeverity,
    pub total_occurrences: usize,
    pub error_occurrences: usize,
    pub first_seen_epoch_secs: Option<i64>,
    pub last_seen_epoch_secs: Option<i64>,
    pub sample_message: String,
    /// Time-bucketed occurrence counts (`bucket_index -> count`).
    pub bucket_counts: BTreeMap<i64, usize>,
}

impl LogTemplateCluster {
    pub fn rendered_template(&self) -> String {
        self.template_tokens.join(" ")
    }
}

/// Classification of an anomalous log template behavior during an incident window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LogAnomalyKind {
    /// Previously baseline-quiet or steady template surged sharply in `peak_bucket_epoch_secs`.
    FrequencyBurstSpike {
        baseline_mean_per_bucket: f64,
        peak_bucket_count: usize,
        z_score: f64,
    },
    /// Error/Critical template appeared for the very first time after `onset_epoch_secs`.
    NovelErrorSignature {
        onset_epoch_secs: i64,
        burst_count: usize,
    },
}

/// Detected log anomaly surfaced to the incident root-cause correlator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogTemplateAnomaly {
    pub cluster_id: TemplateClusterId,
    pub service_unit: String,
    pub severity: LogSeverity,
    pub template: String,
    pub sample_message: String,
    pub onset_epoch_secs: i64,
    pub anomaly_score: f64,
    pub kind: LogAnomalyKind,
}

#[derive(Debug, Clone, Default)]
struct DrainInternalNode {
    children: BTreeMap<String, DrainInternalNode>,
    leaf_cluster_ids: Vec<TemplateClusterId>,
}

/// Online Drain log template miner and time-bucket spike analyzer.
#[derive(Debug, Clone)]
pub struct DrainTemplateMiner {
    pub config: DrainMinerConfig,
    length_roots: BTreeMap<usize, DrainInternalNode>,
    clusters: BTreeMap<TemplateClusterId, LogTemplateCluster>,
    next_cluster_id: TemplateClusterId,
    min_observed_bucket: Option<i64>,
    max_observed_bucket: Option<i64>,
}

impl Default for DrainTemplateMiner {
    fn default() -> Self {
        Self::new(DrainMinerConfig::default())
    }
}

impl DrainTemplateMiner {
    pub fn new(mut config: DrainMinerConfig) -> Self {
        config.max_depth = config.max_depth.max(2);
        config.bucket_width_secs = config.bucket_width_secs.max(1);
        Self {
            config,
            length_roots: BTreeMap::new(),
            clusters: BTreeMap::new(),
            next_cluster_id: 1,
            min_observed_bucket: None,
            max_observed_bucket: None,
        }
    }

    pub fn cluster_count(&self) -> usize {
        self.clusters.len()
    }

    pub fn get_cluster(&self, id: TemplateClusterId) -> Option<&LogTemplateCluster> {
        self.clusters.get(&id)
    }

    pub fn clusters(&self) -> Vec<&LogTemplateCluster> {
        let mut list: Vec<&LogTemplateCluster> = self.clusters.values().collect();
        list.sort_by(|a, b| b.total_occurrences.cmp(&a.total_occurrences));
        list
    }

    /// Streams a normalized log record into the Drain parse tree, returning its assigned `TemplateClusterId`.
    pub fn ingest(&mut self, record: &NormalizedLogRecord) -> TemplateClusterId {
        let tokens = if record.masked_tokens.is_empty() {
            vec!["<EMPTY>".to_string()]
        } else {
            record.masked_tokens.clone()
        };
        let seq_len = tokens.len();
        let prefix_depth = self.config.max_depth.saturating_sub(1).min(seq_len);

        // Traverse fixed-depth prefix tree under `length_roots[seq_len]`
        let mut node = self.length_roots.entry(seq_len).or_default();
        for tok in tokens.iter().take(prefix_depth) {
            let key = if is_wildcard_or_variable_token(tok) {
                "<*>".to_string()
            } else if node.children.contains_key(tok) || node.children.len() < self.config.max_children
            {
                tok.clone()
            } else {
                "<*>".to_string()
            };
            node = node.children.entry(key).or_default();
        }

        // Match against leaf cluster candidates at this tree leaf
        let candidate_ids = node.leaf_cluster_ids.clone();
        let mut best_match: Option<(TemplateClusterId, f64)> = None;

        for cid in candidate_ids {
            if let Some(cl) = self.clusters.get(&cid) {
                let sim = sequence_similarity(&cl.template_tokens, &tokens);
                if sim >= self.config.similarity_threshold
                    && best_match.is_none_or(|(_, best_s)| sim > best_s)
                {
                    best_match = Some((cid, sim));
                }
            }
        }

        let bucket_opt = record
            .timestamp_epoch_secs
            .map(|ts| ts.div_euclid(self.config.bucket_width_secs));
        if let Some(b) = bucket_opt {
            self.min_observed_bucket = Some(self.min_observed_bucket.map_or(b, |cur| cur.min(b)));
            self.max_observed_bucket = Some(self.max_observed_bucket.map_or(b, |cur| cur.max(b)));
        }

        match best_match {
            Some((cid, _)) => {
                if let Some(cluster) = self.clusters.get_mut(&cid) {
                    generalize_template_in_place(&mut cluster.template_tokens, &tokens);
                    cluster.total_occurrences += 1;
                    if record.severity.is_error_or_critical() {
                        cluster.error_occurrences += 1;
                    }
                    if record.severity > cluster.worst_severity {
                        cluster.worst_severity = record.severity;
                    }
                    if !record.service_unit.is_empty()
                        && !cluster.service_units.contains(&record.service_unit)
                    {
                        cluster.service_units.push(record.service_unit.clone());
                    }
                    if let Some(ts) = record.timestamp_epoch_secs {
                        cluster.first_seen_epoch_secs =
                            Some(cluster.first_seen_epoch_secs.map_or(ts, |f| f.min(ts)));
                        cluster.last_seen_epoch_secs =
                            Some(cluster.last_seen_epoch_secs.map_or(ts, |l| l.max(ts)));
                    }
                    if let Some(b) = bucket_opt {
                        *cluster.bucket_counts.entry(b).or_insert(0) += 1;
                    }
                }
                cid
            }
            None => {
                let cid = self.next_cluster_id;
                self.next_cluster_id += 1;

                // Re-navigate mutably to append leaf cluster ID
                let mut target_leaf = self.length_roots.entry(seq_len).or_default();
                for tok in tokens.iter().take(prefix_depth) {
                    let key = if is_wildcard_or_variable_token(tok) {
                        "<*>"
                    } else if target_leaf.children.contains_key(tok) {
                        tok.as_str()
                    } else {
                        "<*>"
                    };
                    target_leaf = target_leaf.children.entry(key.to_string()).or_default();
                }
                target_leaf.leaf_cluster_ids.push(cid);

                let mut bucket_counts = BTreeMap::new();
                if let Some(b) = bucket_opt {
                    bucket_counts.insert(b, 1);
                }

                let cluster = LogTemplateCluster {
                    cluster_id: cid,
                    template_tokens: tokens,
                    service_units: if record.service_unit.is_empty() {
                        Vec::new()
                    } else {
                        vec![record.service_unit.clone()]
                    },
                    worst_severity: record.severity,
                    total_occurrences: 1,
                    error_occurrences: usize::from(record.severity.is_error_or_critical()),
                    first_seen_epoch_secs: record.timestamp_epoch_secs,
                    last_seen_epoch_secs: record.timestamp_epoch_secs,
                    sample_message: record.message_body.clone(),
                    bucket_counts,
                };
                self.clusters.insert(cid, cluster);
                cid
            }
        }
    }

    /// Analyzes bucketed template histories across the observed window `[min_bucket..=max_bucket]`
    /// to surface sudden rate spikes and novel error signatures emerging mid-stream.
    pub fn detect_anomalies(&self) -> Vec<LogTemplateAnomaly> {
        let (Some(min_b), Some(max_b)) = (self.min_observed_bucket, self.max_observed_bucket) else {
            return Vec::new();
        };
        let total_buckets = (max_b - min_b + 1).max(1);
        if total_buckets < 3 {
            return Vec::new();
        }

        // Split timeline: initial 60% forms baseline reference when testing novel error emergence
        let baseline_cutoff_bucket = min_b + ((total_buckets * 3) / 5).max(1);
        let mut anomalies = Vec::new();

        for cluster in self.clusters.values() {
            let service = cluster
                .service_units
                .first()
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());

            // 1. Check for NovelErrorSignature: zero occurrences throughout baseline window, then error burst!
            let first_bucket = cluster.bucket_counts.keys().next().copied().unwrap_or(min_b);
            if cluster.worst_severity.is_error_or_critical()
                && first_bucket >= baseline_cutoff_bucket
                && cluster.total_occurrences >= self.config.min_spike_count.min(3)
            {
                let onset_secs = cluster
                    .first_seen_epoch_secs
                    .unwrap_or(first_bucket * self.config.bucket_width_secs);
                let score = (cluster.total_occurrences as f64).ln_1p()
                    * if cluster.worst_severity == LogSeverity::Critical {
                        2.6
                    } else {
                        1.8
                    };
                anomalies.push(LogTemplateAnomaly {
                    cluster_id: cluster.cluster_id,
                    service_unit: service,
                    severity: cluster.worst_severity,
                    template: cluster.rendered_template(),
                    sample_message: cluster.sample_message.clone(),
                    onset_epoch_secs: onset_secs,
                    anomaly_score: score,
                    kind: LogAnomalyKind::NovelErrorSignature {
                        onset_epoch_secs: onset_secs,
                        burst_count: cluster.total_occurrences,
                    },
                });
                continue;
            }

            // 2. Check for FrequencyBurstSpike across time buckets relative to historical baseline
            let series: Vec<(i64, usize)> = (min_b..=max_b)
                .map(|b| (b, *cluster.bucket_counts.get(&b).unwrap_or(&0)))
                .collect();

            let baseline_slice = &series[..series.len() - 2];
            if baseline_slice.is_empty() {
                continue;
            }
            let base_mean = baseline_slice.iter().map(|(_, c)| *c as f64).sum::<f64>()
                / (baseline_slice.len() as f64);
            let base_var = baseline_slice
                .iter()
                .map(|(_, c)| (*c as f64 - base_mean).powi(2))
                .sum::<f64>()
                / (baseline_slice.len() as f64);
            // Poisson-floored standard deviation avoids division-by-zero on low steady rates
            let base_std = base_var.sqrt().max(base_mean.sqrt()).max(0.75);

            let mut peak: Option<(i64, usize, f64)> = None;
            for &(b, cnt) in &series[baseline_slice.len()..] {
                if cnt < self.config.min_spike_count {
                    continue;
                }
                let z = (cnt as f64 - base_mean) / base_std;
                if z >= self.config.spike_z_threshold && peak.is_none_or(|(_, _, pz)| z > pz) {
                    peak = Some((b, cnt, z));
                }
            }

            if let Some((peak_b, peak_cnt, z)) = peak {
                let sev_mult = match cluster.worst_severity {
                    LogSeverity::Critical => 2.2,
                    LogSeverity::Error => 1.7,
                    LogSeverity::Warn => 1.2,
                    _ => 0.7,
                };
                anomalies.push(LogTemplateAnomaly {
                    cluster_id: cluster.cluster_id,
                    service_unit: service,
                    severity: cluster.worst_severity,
                    template: cluster.rendered_template(),
                    sample_message: cluster.sample_message.clone(),
                    onset_epoch_secs: peak_b * self.config.bucket_width_secs,
                    anomaly_score: z * sev_mult,
                    kind: LogAnomalyKind::FrequencyBurstSpike {
                        baseline_mean_per_bucket: base_mean,
                        peak_bucket_count: peak_cnt,
                        z_score: z,
                    },
                });
            }
        }

        anomalies.sort_by(|a, b| {
            b.anomaly_score
                .partial_cmp(&a.anomaly_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        anomalies
    }
}

fn is_wildcard_or_variable_token(tok: &str) -> bool {
    tok == "<*>"
        || (tok.starts_with('<') && tok.ends_with('>'))
        || tok.contains("=<")
        || tok.chars().any(|c| c.is_ascii_digit())
}

fn sequence_similarity(template: &[String], candidate: &[String]) -> f64 {
    if template.len() != candidate.len() || template.is_empty() {
        return 0.0;
    }
    let mut matches = 0usize;
    for (t, c) in template.iter().zip(candidate.iter()) {
        if t == c {
            matches += 1;
        } else if let (Some((tk, _)), Some((ck, _))) = (t.split_once('='), c.split_once('='))
            && tk == ck
        {
            matches += 1;
        }
    }
    (matches as f64) / (template.len() as f64)
}

fn generalize_template_in_place(template: &mut [String], candidate: &[String]) {
    for (t, c) in template.iter_mut().zip(candidate.iter()) {
        if t == c {
            continue;
        }
        if let (Some((tk, _)), Some((ck, _))) = (t.split_once('='), c.split_once('='))
            && tk == ck
        {
            *t = format!("{tk}=<*>");
        } else {
            *t = "<*>".to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::incident::log_formats::parse_server_log_line;

    #[test]
    fn mines_parameterized_templates_and_detects_novel_error_and_rate_spikes() {
        let mut miner = DrainTemplateMiner::new(DrainMinerConfig {
            bucket_width_secs: 60,
            min_spike_count: 4,
            spike_z_threshold: 2.5,
            ..DrainMinerConfig::default()
        });

        // 6 minutes of steady baseline HTTP 200 traffic + 1 rare warning
        for minute in 0..6 {
            let base_ts = 1_766_600_000 + minute * 60;
            for req_i in 0..5 {
                let raw = format!(
                    "{} app-01 api[100]: INFO Processed order user_alpha_{req_i} shard=shard_{req_i}",
                    base_ts + req_i
                );
                let rec = parse_server_log_line(&raw, "api").unwrap();
                miner.ingest(&rec);
            }
        }

        // Minute 7: sudden novel database pool exhaustion error burst!
        let burst_ts = 1_766_600_000 + 7 * 60;
        for i in 0..6 {
            let raw = format!(
                "{} app-01 api[100]: ERROR PgPool timeout acquiring connection from backend_host_{i}",
                burst_ts + i
            );
            let rec = parse_server_log_line(&raw, "api").unwrap();
            miner.ingest(&rec);
        }

        assert_eq!(miner.cluster_count(), 2);
        let templates: Vec<String> = miner
            .clusters()
            .into_iter()
            .map(|c| c.rendered_template())
            .collect();
        assert!(templates.iter().any(|t| t.contains("user_alpha_") == false && t.contains("<*>")));

        let anomalies = miner.detect_anomalies();
        assert_eq!(anomalies.len(), 1);
        assert!(matches!(
            anomalies[0].kind,
            LogAnomalyKind::NovelErrorSignature { burst_count: 6, .. }
        ));
    }
}
