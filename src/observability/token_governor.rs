//! Pre-Flight Token & Cost Admission Governor with Reservation Leases (`TokenAdmissionGovernor`).
//!
//! Prevents parallel subagents or concurrent tool-calling loops from racing past
//! remaining hierarchical budgets by issuing TTL-bound nano-USD reservation leases
//! prior to LLM dispatch and reconciling actual post-call spend on completion.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observability::attribution::AttributionTags;
use crate::observability::budget_quota::{HierarchicalBudgetManager, QuotaAction};
use crate::observability::cost_calculator::{BillableUsage, FinOpsCostCalculator};
use crate::observability::semconv::GenAiTokenUsage;

const DEFAULT_LEASE_TTL_NS: u64 = 120 * 1_000_000_000; // 2 minutes

/// Errors returned when pre-flight admission denies an LLM invocation.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum AdmissionRejection {
    #[error("hard budget quota exceeded on rule '{rule_id}' (remaining={remaining_nano_usd} nano-USD, requested={requested_nano_usd} nano-USD)")]
    QuotaExceeded {
        rule_id: String,
        remaining_nano_usd: u64,
        requested_nano_usd: u64,
    },
    #[error("concurrent in-flight reservations ({inflight_nano_usd} nano-USD) exhaust remaining budget ({remaining_nano_usd} nano-USD)")]
    InFlightBudgetExhausted {
        inflight_nano_usd: u64,
        remaining_nano_usd: u64,
        requested_nano_usd: u64,
    },
    #[error("single-call token cap exceeded: estimated {estimated_tokens} > max {max_tokens_per_call}")]
    SingleCallTokenCapExceeded {
        estimated_tokens: u64,
        max_tokens_per_call: u64,
    },
    #[error("concurrent active request cap ({max_concurrent_leases}) reached")]
    ConcurrencyCapReached { max_concurrent_leases: usize },
}

/// Active pre-flight reservation lease granted to an in-flight LLM call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLease {
    pub lease_id: u64,
    pub model: String,
    pub tags: AttributionTags,
    pub reserved_nano_usd: u64,
    pub acquired_at_ns: u64,
    pub expires_at_ns: u64,
}

/// Configuration for `TokenAdmissionGovernor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernorConfig {
    pub lease_ttl_ns: u64,
    pub max_tokens_per_call: u64,
    pub max_concurrent_leases: usize,
    pub allow_emergency_reserve: bool,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            lease_ttl_ns: DEFAULT_LEASE_TTL_NS,
            max_tokens_per_call: 500_000,
            max_concurrent_leases: 256,
            allow_emergency_reserve: false,
        }
    }
}

/// Thread-safe Pre-Flight Token & Cost Admission Governor.
#[derive(Debug)]
pub struct TokenAdmissionGovernor {
    config: GovernorConfig,
    calculator: FinOpsCostCalculator,
    budgets: Arc<HierarchicalBudgetManager>,
    next_lease_id: AtomicU64,
    active_leases: Mutex<BTreeMap<u64, BudgetLease>>,
}

impl TokenAdmissionGovernor {
    pub fn new(
        config: GovernorConfig,
        calculator: FinOpsCostCalculator,
        budgets: Arc<HierarchicalBudgetManager>,
    ) -> Self {
        Self {
            config,
            calculator,
            budgets,
            next_lease_id: AtomicU64::new(1),
            active_leases: Mutex::new(BTreeMap::new()),
        }
    }

    /// Estimate upper-bound pre-flight cost for `model` given `estimated_input_tokens` and `max_output_tokens`,
    /// reserve a `BudgetLease` against remaining hierarchical quota minus active in-flight leases, or reject.
    pub fn try_acquire_lease(
        &self,
        model: &str,
        tags: AttributionTags,
        estimated_input_tokens: u64,
        max_output_tokens: u64,
        now_ns: u64,
    ) -> Result<BudgetLease, AdmissionRejection> {
        let total_est_tokens = estimated_input_tokens.saturating_add(max_output_tokens);
        if total_est_tokens > self.config.max_tokens_per_call {
            return Err(AdmissionRejection::SingleCallTokenCapExceeded {
                estimated_tokens: total_est_tokens,
                max_tokens_per_call: self.config.max_tokens_per_call,
            });
        }

        let est_usage =
            BillableUsage::from_tokens(GenAiTokenUsage::new(estimated_input_tokens, max_output_tokens));
        let reserved_nano_usd = self
            .calculator
            .calculate(model, &est_usage)
            .map(|c| c.total_nano_usd)
            .unwrap_or(0);

        let mut leases = self.active_leases.lock().unwrap_or_else(|e| e.into_inner());
        // Reap any expired abandoned leases first
        leases.retain(|_, l| l.expires_at_ns > now_ns);

        if leases.len() >= self.config.max_concurrent_leases {
            return Err(AdmissionRejection::ConcurrencyCapReached {
                max_concurrent_leases: self.config.max_concurrent_leases,
            });
        }

        // Sum overlapping in-flight reservations sharing global/user/workflow/session scopes
        let inflight_overlap: u64 = leases
            .values()
            .filter(|l| scopes_overlap(&l.tags, &tags))
            .map(|l| l.reserved_nano_usd)
            .fold(0u64, u64::saturating_add);

        let verdict = self.budgets.evaluate(
            &tags,
            reserved_nano_usd,
            now_ns,
            self.config.allow_emergency_reserve,
        );
        if verdict.action == QuotaAction::BlockHardLimit {
            return Err(AdmissionRejection::QuotaExceeded {
                rule_id: verdict
                    .most_restrictive_rule
                    .unwrap_or_else(|| "quota".to_owned()),
                remaining_nano_usd: verdict.min_remaining_nano_usd,
                requested_nano_usd: reserved_nano_usd,
            });
        }

        if inflight_overlap.saturating_add(reserved_nano_usd) > verdict.min_remaining_nano_usd {
            return Err(AdmissionRejection::InFlightBudgetExhausted {
                inflight_nano_usd: inflight_overlap,
                remaining_nano_usd: verdict.min_remaining_nano_usd,
                requested_nano_usd: reserved_nano_usd,
            });
        }

        let lease_id = self.next_lease_id.fetch_add(1, Ordering::Relaxed);
        let lease = BudgetLease {
            lease_id,
            model: model.to_owned(),
            tags,
            reserved_nano_usd,
            acquired_at_ns: now_ns,
            expires_at_ns: now_ns.saturating_add(self.config.lease_ttl_ns),
        };
        leases.insert(lease_id, lease.clone());
        Ok(lease)
    }

    /// Reconcile a completed `lease_id` by releasing the pre-flight reservation and committing
    /// actual `actual_spend_nano_usd` to `HierarchicalBudgetManager`.
    pub fn commit_lease(&self, lease_id: u64, actual_spend_nano_usd: u64, now_ns: u64) -> bool {
        let removed = {
            let mut leases = self.active_leases.lock().unwrap_or_else(|e| e.into_inner());
            leases.remove(&lease_id)
        };
        if let Some(lease) = removed {
            self.budgets
                .record_spend(&lease.tags, actual_spend_nano_usd, now_ns);
            true
        } else {
            false
        }
    }

    /// Cancel an aborted/failed LLM call reservation without charging budget spend.
    pub fn cancel_lease(&self, lease_id: u64) -> bool {
        let mut leases = self.active_leases.lock().unwrap_or_else(|e| e.into_inner());
        leases.remove(&lease_id).is_some()
    }

    pub fn active_lease_count(&self, now_ns: u64) -> usize {
        let mut leases = self.active_leases.lock().unwrap_or_else(|e| e.into_inner());
        leases.retain(|_, l| l.expires_at_ns > now_ns);
        leases.len()
    }

    pub fn total_reserved_nano_usd(&self, now_ns: u64) -> u64 {
        let mut leases = self.active_leases.lock().unwrap_or_else(|e| e.into_inner());
        leases.retain(|_, l| l.expires_at_ns > now_ns);
        leases
            .values()
            .map(|l| l.reserved_nano_usd)
            .fold(0u64, u64::saturating_add)
    }
}

fn scopes_overlap(a: &AttributionTags, b: &AttributionTags) -> bool {
    // Global rules always overlap; user/workflow/session overlap when equal or when both share global pool
    if a.user.is_some() && a.user == b.user {
        return true;
    }
    if a.workflow.is_some() && a.workflow == b.workflow {
        return true;
    }
    if a.session.is_some() && a.session == b.session {
        return true;
    }
    a.user.is_none() && b.user.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::budget_quota::{BudgetPeriod, BudgetQuotaRule, BudgetScope};

    #[test]
    fn admission_governor_prevents_concurrent_subagents_from_overshooting_shared_budget() {
        let budgets = Arc::new(HierarchicalBudgetManager::new());
        // $0.10 daily limit for user carol (100_000_000 nano-USD)
        budgets.upsert_rule(BudgetQuotaRule::from_usd(
            "carol-daily",
            BudgetScope::User("carol".to_owned()),
            BudgetPeriod::Daily,
            0.10,
        ));
        let gov = TokenAdmissionGovernor::new(
            GovernorConfig::default(),
            FinOpsCostCalculator::default(),
            Arc::clone(&budgets),
        );
        let tags = AttributionTags {
            user: Some("carol".to_owned()),
            ..Default::default()
        };

        // claude-sonnet-4: 10k in ($0.03) + 2k out ($0.03) = $0.06 reserved per call
        let l1 = gov
            .try_acquire_lease("claude-sonnet-4", tags.clone(), 10_000, 2_000, 1_000)
            .expect("first lease fits in $0.10");
        assert_eq!(l1.reserved_nano_usd, 60_000_000);

        // Concurrent second call requesting another $0.06 ($0.12 > $0.10) must fail while l1 is in-flight!
        let err = gov
            .try_acquire_lease("claude-sonnet-4", tags.clone(), 10_000, 2_000, 1_005)
            .expect_err("concurrent overshoot blocked");
        assert!(matches!(err, AdmissionRejection::InFlightBudgetExhausted { .. }));

        // Commit l1 with actual spend of only $0.02 -> frees remaining $0.08 so second call succeeds!
        assert!(gov.commit_lease(l1.lease_id, 20_000_000, 2_000));
        let l2 = gov
            .try_acquire_lease("claude-sonnet-4", tags, 10_000, 2_000, 2_010)
            .expect("second lease now fits in remaining $0.08");
        assert!(gov.cancel_lease(l2.lease_id));
    }
}
