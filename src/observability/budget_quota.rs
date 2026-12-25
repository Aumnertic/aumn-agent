//! Hierarchical FinOps Budget Quotas (Daily, Weekly, Monthly & Rolling Windows).
//!
//! Enforces multi-level spend limits cascading from `Global` -> `User` -> `Channel`
//! -> `Workflow` -> `Session` -> `Subagent`, supporting soft-warning thresholds,
//! automatic model-downgrade thresholds, hard-stop ceilings, and emergency reserves.

use std::collections::BTreeMap;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::observability::attribution::AttributionTags;
use crate::observability::cost_calculator::NANO_USD_PER_DOLLAR;

const NS_PER_SECOND: u64 = 1_000_000_000;
const NS_PER_DAY: u64 = 86_400 * NS_PER_SECOND;
const NS_PER_WEEK: u64 = 7 * NS_PER_DAY;
const NS_PER_30_DAYS: u64 = 30 * NS_PER_DAY;

/// Time horizon over which a `BudgetQuotaRule` resets or rolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BudgetPeriod {
    Hourly,
    Daily,
    Weekly,
    Monthly,
    CustomSeconds(u64),
}

impl BudgetPeriod {
    pub const fn duration_ns(self) -> u64 {
        match self {
            Self::Hourly => 3_600 * NS_PER_SECOND,
            Self::Daily => NS_PER_DAY,
            Self::Weekly => NS_PER_WEEK,
            Self::Monthly => NS_PER_30_DAYS,
            Self::CustomSeconds(secs) => secs.saturating_mul(NS_PER_SECOND),
        }
    }

    pub const fn bucket_index(self, timestamp_ns: u64) -> u64 {
        let dur = self.duration_ns();
        if dur == 0 {
            0
        } else {
            timestamp_ns / dur
        }
    }

    pub const fn window_bounds_ns(self, timestamp_ns: u64) -> (u64, u64) {
        let dur = self.duration_ns();
        if dur == 0 {
            return (0, u64::MAX);
        }
        let start = (timestamp_ns / dur) * dur;
        (start, start.saturating_add(dur))
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::CustomSeconds(_) => "custom",
        }
    }
}

/// Organizational scope targeted by a budget rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BudgetScope {
    Global,
    User(String),
    Channel(String),
    Workflow(String),
    Session(String),
    Subagent(String),
}

impl BudgetScope {
    pub fn matches(&self, tags: &AttributionTags) -> bool {
        match self {
            Self::Global => true,
            Self::User(u) => tags.user.as_deref() == Some(u.as_str()),
            Self::Channel(c) => tags.channel.as_deref() == Some(c.as_str()),
            Self::Workflow(w) => tags.workflow.as_deref() == Some(w.as_str()),
            Self::Session(s) => tags.session.as_deref() == Some(s.as_str()),
            Self::Subagent(a) => tags.subagent.as_deref() == Some(a.as_str()),
        }
    }

    pub fn specificity_rank(&self) -> u8 {
        match self {
            Self::Global => 0,
            Self::Channel(_) => 1,
            Self::User(_) => 2,
            Self::Workflow(_) => 3,
            Self::Session(_) => 4,
            Self::Subagent(_) => 5,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Global => "global".to_owned(),
            Self::User(v) => format!("user:{v}"),
            Self::Channel(v) => format!("channel:{v}"),
            Self::Workflow(v) => format!("workflow:{v}"),
            Self::Session(v) => format!("session:{v}"),
            Self::Subagent(v) => format!("subagent:{v}"),
        }
    }
}

/// Declarative budget rule defining nano-USD limits and fractional thresholds (`0.0..=1.0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetQuotaRule {
    pub rule_id: String,
    pub scope: BudgetScope,
    pub period: BudgetPeriod,
    pub limit_nano_usd: u64,
    /// Utilization ratio (e.g. `0.75`) emitting a soft warning alert.
    pub soft_warn_ratio: f64,
    /// Utilization ratio (e.g. `0.85`) triggering automatic model-tier downgrade.
    pub downgrade_ratio: f64,
    /// Optional emergency reserve in nano-USD permitted for critical interactive turns past 100%.
    pub emergency_reserve_nano_usd: u64,
    pub hard_enforce: bool,
}

impl BudgetQuotaRule {
    pub fn from_usd(
        rule_id: impl Into<String>,
        scope: BudgetScope,
        period: BudgetPeriod,
        limit_usd: f64,
    ) -> Self {
        let limit_nano = (limit_usd.max(0.0) * (NANO_USD_PER_DOLLAR as f64)).round() as u64;
        Self {
            rule_id: rule_id.into(),
            scope,
            period,
            limit_nano_usd: limit_nano,
            soft_warn_ratio: 0.75,
            downgrade_ratio: 0.85,
            emergency_reserve_nano_usd: 0,
            hard_enforce: true,
        }
    }

    pub fn with_thresholds(mut self, soft_warn_ratio: f64, downgrade_ratio: f64) -> Self {
        self.soft_warn_ratio = soft_warn_ratio.clamp(0.0, 1.0);
        self.downgrade_ratio = downgrade_ratio.clamp(0.0, 1.0);
        self
    }

    pub fn with_emergency_reserve_usd(mut self, reserve_usd: f64) -> Self {
        self.emergency_reserve_nano_usd =
            (reserve_usd.max(0.0) * (NANO_USD_PER_DOLLAR as f64)).round() as u64;
        self
    }

    pub const fn effective_ceiling_nano_usd(&self, allow_emergency: bool) -> u64 {
        if allow_emergency {
            self.limit_nano_usd
                .saturating_add(self.emergency_reserve_nano_usd)
        } else {
            self.limit_nano_usd
        }
    }
}

/// Action recommended or enforced after evaluating hierarchical budget rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum QuotaAction {
    Allow,
    SoftWarn,
    DowngradeModel,
    BlockHardLimit,
}

/// Per-rule evaluation detail showing current spend, projected spend, and utilization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleEvaluationStatus {
    pub rule_id: String,
    pub scope_label: String,
    pub period: BudgetPeriod,
    pub spent_nano_usd: u64,
    pub projected_nano_usd: u64,
    pub limit_nano_usd: u64,
    pub utilization_ratio: f64,
    pub window_reset_unix_nano: u64,
    pub action: QuotaAction,
}

/// Aggregate result across all matching hierarchical budget rules for a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HierarchicalQuotaVerdict {
    pub action: QuotaAction,
    pub most_restrictive_rule: Option<String>,
    pub max_utilization_ratio: f64,
    pub min_remaining_nano_usd: u64,
    pub matched_evaluations: Vec<RuleEvaluationStatus>,
}

impl HierarchicalQuotaVerdict {
    pub const fn is_allowed(&self) -> bool {
        !matches!(self.action, QuotaAction::BlockHardLimit)
    }
}

#[derive(Debug, Default)]
struct QuotaState {
    rules: BTreeMap<String, BudgetQuotaRule>,
    /// Keyed by `(rule_id, period_bucket_index) -> spent_nano_usd`
    bucket_spend: BTreeMap<(String, u64), u64>,
}

/// Thread-safe Hierarchical Budget Quota Manager.
#[derive(Debug, Default)]
pub struct HierarchicalBudgetManager {
    state: RwLock<QuotaState>,
}

impl HierarchicalBudgetManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert_rule(&self, rule: BudgetQuotaRule) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.rules.insert(rule.rule_id.clone(), rule);
    }

    pub fn remove_rule(&self, rule_id: &str) -> Option<BudgetQuotaRule> {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.rules.remove(rule_id)
    }

    pub fn list_rules(&self) -> Vec<BudgetQuotaRule> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rules
            .values()
            .cloned()
            .collect()
    }

    /// Record actual completed spend against every rule matching `tags` at `timestamp_ns`.
    pub fn record_spend(
        &self,
        tags: &AttributionTags,
        spend_nano_usd: u64,
        timestamp_ns: u64,
    ) -> HierarchicalQuotaVerdict {
        if spend_nano_usd > 0 {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            let matching_ids: Vec<(String, u64)> = guard
                .rules
                .values()
                .filter(|r| r.scope.matches(tags))
                .map(|r| (r.rule_id.clone(), r.period.bucket_index(timestamp_ns)))
                .collect();
            for key in matching_ids {
                let slot = guard.bucket_spend.entry(key).or_insert(0);
                *slot = slot.saturating_add(spend_nano_usd);
            }
        }
        self.evaluate(tags, 0, timestamp_ns, false)
    }

    /// Evaluate all matching hierarchical quotas for an estimated upcoming spend `estimated_nano_usd`.
    pub fn evaluate(
        &self,
        tags: &AttributionTags,
        estimated_nano_usd: u64,
        timestamp_ns: u64,
        allow_emergency_reserve: bool,
    ) -> HierarchicalQuotaVerdict {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut evaluations = Vec::new();
        let mut worst_action = QuotaAction::Allow;
        let mut worst_rule: Option<String> = None;
        let mut max_util = 0.0f64;
        let mut min_remaining = u64::MAX;

        let mut matching_rules: Vec<&BudgetQuotaRule> = guard
            .rules
            .values()
            .filter(|r| r.scope.matches(tags))
            .collect();
        matching_rules.sort_by_key(|r| (r.scope.specificity_rank(), r.rule_id.as_str()));

        for rule in matching_rules {
            let bucket = rule.period.bucket_index(timestamp_ns);
            let (_, reset_ns) = rule.period.window_bounds_ns(timestamp_ns);
            let spent = guard
                .bucket_spend
                .get(&(rule.rule_id.clone(), bucket))
                .copied()
                .unwrap_or(0);
            let projected = spent.saturating_add(estimated_nano_usd);
            let ceiling = rule.effective_ceiling_nano_usd(allow_emergency_reserve);
            let util = if rule.limit_nano_usd == 0 {
                if projected > 0 { 1.0 } else { 0.0 }
            } else {
                (projected as f64) / (rule.limit_nano_usd as f64)
            };

            let action = if projected > ceiling && rule.hard_enforce {
                QuotaAction::BlockHardLimit
            } else if util >= rule.downgrade_ratio {
                QuotaAction::DowngradeModel
            } else if util >= rule.soft_warn_ratio {
                QuotaAction::SoftWarn
            } else {
                QuotaAction::Allow
            };

            let remaining = ceiling.saturating_sub(spent);
            min_remaining = min_remaining.min(remaining);
            if util > max_util {
                max_util = util;
            }
            if action > worst_action {
                worst_action = action;
                worst_rule = Some(rule.rule_id.clone());
            }

            evaluations.push(RuleEvaluationStatus {
                rule_id: rule.rule_id.clone(),
                scope_label: rule.scope.label(),
                period: rule.period,
                spent_nano_usd: spent,
                projected_nano_usd: projected,
                limit_nano_usd: rule.limit_nano_usd,
                utilization_ratio: util,
                window_reset_unix_nano: reset_ns,
                action,
            });
        }

        if evaluations.is_empty() {
            min_remaining = u64::MAX;
        }

        HierarchicalQuotaVerdict {
            action: worst_action,
            most_restrictive_rule: worst_rule,
            max_utilization_ratio: max_util,
            min_remaining_nano_usd: min_remaining,
            matched_evaluations: evaluations,
        }
    }

    /// Prune expired historical period buckets older than `retain_before_ns`.
    pub fn prune_expired_buckets(&self, retain_before_ns: u64) -> usize {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let rule_periods: BTreeMap<String, BudgetPeriod> = guard
            .rules
            .iter()
            .map(|(k, r)| (k.clone(), r.period))
            .collect();
        let before_len = guard.bucket_spend.len();
        guard.bucket_spend.retain(|(rule_id, bucket), _| {
            let Some(period) = rule_periods.get(rule_id) else {
                return false;
            };
            let min_bucket = period.bucket_index(retain_before_ns);
            *bucket >= min_bucket
        });
        before_len.saturating_sub(guard.bucket_spend.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hierarchical_quotas_cascade_global_user_and_session_limits() {
        let mgr = HierarchicalBudgetManager::new();
        mgr.upsert_rule(BudgetQuotaRule::from_usd(
            "global-monthly",
            BudgetScope::Global,
            BudgetPeriod::Monthly,
            100.0,
        ));
        mgr.upsert_rule(
            BudgetQuotaRule::from_usd(
                "alice-daily",
                BudgetScope::User("alice".to_owned()),
                BudgetPeriod::Daily,
                1.0,
            )
            .with_thresholds(0.70, 0.85),
        );

        let tags = AttributionTags {
            user: Some("alice".to_owned()),
            session: Some("s1".to_owned()),
            ..Default::default()
        };
        let t0 = 10 * NS_PER_DAY + 1_000;

        // Spend $0.88 -> exceeds 85% downgrade threshold on alice-daily
        let v1 = mgr.record_spend(&tags, 880_000_000, t0);
        assert_eq!(v1.action, QuotaAction::DowngradeModel);
        assert_eq!(v1.most_restrictive_rule.as_deref(), Some("alice-daily"));

        // Requesting another $0.20 ($1.08 > $1.00) -> blocked!
        let v2 = mgr.evaluate(&tags, 200_000_000, t0 + 100, false);
        assert_eq!(v2.action, QuotaAction::BlockHardLimit);

        // Next day -> daily bucket resets automatically while monthly persists
        let v_next_day = mgr.evaluate(&tags, 200_000_000, t0 + NS_PER_DAY, false);
        assert_eq!(v_next_day.action, QuotaAction::Allow);
    }
}
