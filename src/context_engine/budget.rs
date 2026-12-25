//! Dynamic Context Window Budget Controller, Elastic Category Quotas & Watermark Diagnostics.
//!
//! Partitions physical model context windows into output/thinking headroom, safety margin,
//! and per-category input quotas (`StaticInstructions`, `ToolSchemas`, `PinnedProjectContext`,
//! `SessionSummary`, `RetrievedMemory`, `ConversationHistory`, `ActiveTurnInput`) with automatic
//! waterfall slack redistribution when categories under-utilize their reservations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::types::{CompiledSegment, ContextSlotKind, StabilityTier};
use super::{ContextEngineError, Result};

/// Utilization ratio thresholds triggering progressive compaction and eviction actions.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WatermarkThresholds {
    /// Ratio of usable input budget above which background / micro-compaction is advised.
    pub soft_compaction_ratio: f64,
    /// Ratio above which multi-tier episodic compaction or knapsack preview downgrading activates.
    pub hard_eviction_ratio: f64,
    /// Emergency ceiling triggering aggressive stubbing and tool deferral.
    pub critical_emergency_ratio: f64,
}

impl Default for WatermarkThresholds {
    fn default() -> Self {
        Self {
            soft_compaction_ratio: 0.72,
            hard_eviction_ratio: 0.86,
            critical_emergency_ratio: 0.95,
        }
    }
}

impl WatermarkThresholds {
    /// Validates monotonic ordering `0 < soft < hard < critical <= 1.0`.
    pub fn validate(&self) -> Result<()> {
        if !(0.10 <= self.soft_compaction_ratio
            && self.soft_compaction_ratio < self.hard_eviction_ratio
            && self.hard_eviction_ratio < self.critical_emergency_ratio
            && self.critical_emergency_ratio <= 1.0)
        {
            return Err(ContextEngineError::InvalidBudgetPolicy {
                reason: format!(
                    "watermarks must satisfy 0.10 <= soft ({:.2}) < hard ({:.2}) < critical ({:.2}) <= 1.0",
                    self.soft_compaction_ratio,
                    self.hard_eviction_ratio,
                    self.critical_emergency_ratio
                ),
            });
        }
        Ok(())
    }

    /// Classifies an observed utilization ratio `[0.0, +inf)` into a discrete [`WatermarkLevel`].
    pub fn classify(&self, ratio: f64) -> WatermarkLevel {
        if ratio >= self.critical_emergency_ratio {
            WatermarkLevel::CriticalOverflowRisk
        } else if ratio >= self.hard_eviction_ratio {
            WatermarkLevel::HardEvictionActive
        } else if ratio >= self.soft_compaction_ratio {
            WatermarkLevel::SoftCompactionRecommended
        } else {
            WatermarkLevel::Nominal
        }
    }
}

/// Pressure state of the active context window relative to [`WatermarkThresholds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatermarkLevel {
    Nominal,
    SoftCompactionRecommended,
    HardEvictionActive,
    CriticalOverflowRisk,
}

impl WatermarkLevel {
    /// Whether history compaction should be scheduled before or after this turn.
    pub const fn should_trigger_compaction(self) -> bool {
        !matches!(self, Self::Nominal)
    }
}

/// Quota rules for a single [`ContextSlotKind`] expressed as fractions of `usable_input_budget`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetCategoryQuota {
    /// Protected minimum fraction reserved when this category has demand.
    pub guaranteed_floor_ratio: f64,
    /// Target soft ceiling before elastic slack redistribution.
    pub soft_cap_ratio: f64,
    /// Absolute maximum fraction even when other categories are empty.
    pub hard_cap_ratio: f64,
    /// Higher values borrow unused slack from under-utilized categories first.
    pub borrow_priority: u8,
}

/// Policy governing physical context window partitioning and category waterfall ceilings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextBudgetPolicy {
    pub total_window_tokens: usize,
    pub reserved_output_tokens: usize,
    pub reserved_thinking_tokens: usize,
    pub safety_buffer_tokens: usize,
    pub watermarks: WatermarkThresholds,
    pub category_quotas: BTreeMap<ContextSlotKind, BudgetCategoryQuota>,
}

impl Default for ContextBudgetPolicy {
    fn default() -> Self {
        Self::for_window(200_000, 8_192, 0)
    }
}

impl ContextBudgetPolicy {
    /// Builds a balanced production policy for `total_window_tokens` with output and thinking headroom.
    pub fn for_window(
        total_window_tokens: usize,
        reserved_output_tokens: usize,
        reserved_thinking_tokens: usize,
    ) -> Self {
        let safety_buffer_tokens = ((total_window_tokens as f64) * 0.015).round() as usize;
        let mut quotas = BTreeMap::new();

        quotas.insert(
            ContextSlotKind::StaticInstructions,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.08,
                soft_cap_ratio: 0.14,
                hard_cap_ratio: 0.25,
                borrow_priority: 95,
            },
        );
        quotas.insert(
            ContextSlotKind::ActiveTurnInput,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.10,
                soft_cap_ratio: 0.22,
                hard_cap_ratio: 0.45,
                borrow_priority: 100,
            },
        );
        quotas.insert(
            ContextSlotKind::ToolSchemas,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.08,
                soft_cap_ratio: 0.15,
                hard_cap_ratio: 0.28,
                borrow_priority: 80,
            },
        );
        quotas.insert(
            ContextSlotKind::SessionSummary,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.06,
                soft_cap_ratio: 0.12,
                hard_cap_ratio: 0.22,
                borrow_priority: 85,
            },
        );
        quotas.insert(
            ContextSlotKind::PinnedProjectContext,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.15,
                soft_cap_ratio: 0.26,
                hard_cap_ratio: 0.48,
                borrow_priority: 75,
            },
        );
        quotas.insert(
            ContextSlotKind::ConversationHistory,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.35,
                soft_cap_ratio: 0.55,
                hard_cap_ratio: 0.85,
                borrow_priority: 70,
            },
        );
        quotas.insert(
            ContextSlotKind::RetrievedMemory,
            BudgetCategoryQuota {
                guaranteed_floor_ratio: 0.08,
                soft_cap_ratio: 0.16,
                hard_cap_ratio: 0.32,
                borrow_priority: 60,
            },
        );

        Self {
            total_window_tokens,
            reserved_output_tokens,
            reserved_thinking_tokens,
            safety_buffer_tokens: safety_buffer_tokens.max(128),
            watermarks: WatermarkThresholds::default(),
            category_quotas: quotas,
        }
    }

    /// Validates that output reservations and quota ratios leave positive usable input headroom.
    pub fn validate(&self) -> Result<()> {
        self.watermarks.validate()?;
        let reserved = self
            .reserved_output_tokens
            .saturating_add(self.reserved_thinking_tokens)
            .saturating_add(self.safety_buffer_tokens);

        if reserved >= self.total_window_tokens {
            return Err(ContextEngineError::InvalidBudgetPolicy {
                reason: format!(
                    "reserved output+thinking+safety ({reserved}) leaves 0 usable input tokens in window ({})",
                    self.total_window_tokens
                ),
            });
        }

        for (slot, quota) in &self.category_quotas {
            if !(0.0 <= quota.guaranteed_floor_ratio
                && quota.guaranteed_floor_ratio <= quota.soft_cap_ratio
                && quota.soft_cap_ratio <= quota.hard_cap_ratio
                && quota.hard_cap_ratio <= 1.0)
            {
                return Err(ContextEngineError::InvalidBudgetPolicy {
                    reason: format!("invalid quota ordering on category `{}`", slot.as_str()),
                });
            }
        }
        Ok(())
    }

    /// Net prompt tokens available for input segments after subtracting output, thinking, and safety buffers.
    pub const fn usable_input_budget(&self) -> usize {
        self.total_window_tokens
            .saturating_sub(self.reserved_output_tokens)
            .saturating_sub(self.reserved_thinking_tokens)
            .saturating_sub(self.safety_buffer_tokens)
    }

    /// Computes elastic per-category token ceilings given observed `raw_demand` per slot kind.
    pub fn compute_category_ceilings(
        &self,
        raw_demand: &BTreeMap<ContextSlotKind, usize>,
    ) -> Result<BudgetAllocationSummary> {
        self.validate()?;
        let usable = self.usable_input_budget();
        let total_raw_demand: usize = raw_demand.values().copied().sum();
        let demand_ratio = if usable == 0 {
            1.0
        } else {
            (total_raw_demand as f64) / (usable as f64)
        };
        let pre_watermark = self.watermarks.classify(demand_ratio);

        let mut ceilings: BTreeMap<ContextSlotKind, usize> = BTreeMap::new();
        let mut hard_caps: BTreeMap<ContextSlotKind, usize> = BTreeMap::new();
        let mut claimed = 0_usize;

        // Pass 1: grant `min(demand, guaranteed_floor)` to every active category.
        let mut prioritized_slots: Vec<(ContextSlotKind, BudgetCategoryQuota)> = self
            .category_quotas
            .iter()
            .map(|(&k, &q)| (k, q))
            .collect();
        prioritized_slots.sort_by(|a, b| {
            b.1.borrow_priority
                .cmp(&a.1.borrow_priority)
                .then_with(|| a.0.cmp(&b.0))
        });

        for &(slot, quota) in &prioritized_slots {
            let demand = raw_demand.get(&slot).copied().unwrap_or(0);
            let floor_tokens = ((usable as f64) * quota.guaranteed_floor_ratio).floor() as usize;
            let hard_tokens = ((usable as f64) * quota.hard_cap_ratio).ceil() as usize;
            hard_caps.insert(slot, hard_tokens.min(usable));

            let grant = demand.min(floor_tokens).min(usable.saturating_sub(claimed));
            ceilings.insert(slot, grant);
            claimed += grant;
        }

        // Also cover any unlisted slot kind present in raw_demand with default hard cap.
        for (&slot, _) in raw_demand {
            ceilings.entry(slot).or_insert(0);
            hard_caps.entry(slot).or_insert(usable / 2);
        }

        // Pass 2: waterfall leftover slack up to each category's `soft_cap_ratio` in priority order.
        for &(slot, quota) in &prioritized_slots {
            let slack = usable.saturating_sub(claimed);
            if slack == 0 {
                break;
            }
            let demand = raw_demand.get(&slot).copied().unwrap_or(0);
            let cur = ceilings.get(&slot).copied().unwrap_or(0);
            let soft_tokens = ((usable as f64) * quota.soft_cap_ratio).ceil() as usize;
            let target = demand.min(soft_tokens);
            if target > cur {
                let add = (target - cur).min(slack);
                ceilings.insert(slot, cur + add);
                claimed += add;
            }
        }

        // Pass 3: waterfall any remaining global slack up to `hard_cap_ratio` in priority order.
        for &(slot, _) in &prioritized_slots {
            let slack = usable.saturating_sub(claimed);
            if slack == 0 {
                break;
            }
            let demand = raw_demand.get(&slot).copied().unwrap_or(0);
            let cur = ceilings.get(&slot).copied().unwrap_or(0);
            let hcap = hard_caps.get(&slot).copied().unwrap_or(usable);
            let target = demand.min(hcap);
            if target > cur {
                let add = (target - cur).min(slack);
                ceilings.insert(slot, cur + add);
                claimed += add;
            }
        }

        // Compute target tokens to compact if demand exceeds soft compaction watermark!
        let soft_target_tokens =
            ((usable as f64) * (self.watermarks.soft_compaction_ratio * 0.85)).floor() as usize;
        let recommended_compaction_free_tokens = if pre_watermark.should_trigger_compaction() {
            total_raw_demand.saturating_sub(soft_target_tokens)
        } else {
            0
        };

        Ok(BudgetAllocationSummary {
            usable_input_budget: usable,
            total_raw_demand_tokens: total_raw_demand,
            total_granted_ceiling_tokens: claimed,
            unclaimed_headroom_tokens: usable.saturating_sub(claimed),
            demand_utilization_ratio: demand_ratio,
            pre_allocation_watermark: pre_watermark,
            recommended_compaction_free_tokens,
            category_ceilings: ceilings,
        })
    }

    /// Produces a comprehensive post-compilation [`BudgetDiagnostics`] report over compiled segments.
    pub fn diagnose_compiled_segments(&self, segments: &[CompiledSegment]) -> BudgetDiagnostics {
        let usable = self.usable_input_budget();
        let mut by_slot: BTreeMap<ContextSlotKind, usize> = BTreeMap::new();
        let mut by_tier: BTreeMap<StabilityTier, usize> = BTreeMap::new();
        let mut total_compiled_tokens = 0_usize;

        for seg in segments {
            total_compiled_tokens += seg.token_count;
            *by_slot.entry(seg.slot_kind).or_insert(0) += seg.token_count;
            *by_tier.entry(seg.stability).or_insert(0) += seg.token_count;
        }

        let ratio = if usable == 0 {
            1.0
        } else {
            (total_compiled_tokens as f64) / (usable as f64)
        };
        let post_watermark = self.watermarks.classify(ratio);

        let stable_prefix_tokens = by_tier.get(&StabilityTier::Immutable).copied().unwrap_or(0)
            + by_tier
                .get(&StabilityTier::SessionPinned)
                .copied()
                .unwrap_or(0)
            + by_tier.get(&StabilityTier::SemiStable).copied().unwrap_or(0);

        let static_prefix_fraction = if total_compiled_tokens == 0 {
            0.0
        } else {
            (stable_prefix_tokens as f64) / (total_compiled_tokens as f64)
        };

        BudgetDiagnostics {
            total_window_tokens: self.total_window_tokens,
            usable_input_budget: usable,
            reserved_output_tokens: self.reserved_output_tokens,
            reserved_thinking_tokens: self.reserved_thinking_tokens,
            safety_buffer_tokens: self.safety_buffer_tokens,
            compiled_input_tokens: total_compiled_tokens,
            remaining_input_headroom: usable.saturating_sub(total_compiled_tokens),
            utilization_ratio: ratio,
            watermark_level: post_watermark,
            static_prefix_fraction,
            tokens_by_slot: by_slot,
            tokens_by_stability: by_tier,
        }
    }
}

/// Output of [`ContextBudgetPolicy::compute_category_ceilings`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetAllocationSummary {
    pub usable_input_budget: usize,
    pub total_raw_demand_tokens: usize,
    pub total_granted_ceiling_tokens: usize,
    pub unclaimed_headroom_tokens: usize,
    pub demand_utilization_ratio: f64,
    pub pre_allocation_watermark: WatermarkLevel,
    pub recommended_compaction_free_tokens: usize,
    pub category_ceilings: BTreeMap<ContextSlotKind, usize>,
}

/// Post-compilation context utilization breakdown across slot categories and stability tiers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetDiagnostics {
    pub total_window_tokens: usize,
    pub usable_input_budget: usize,
    pub reserved_output_tokens: usize,
    pub reserved_thinking_tokens: usize,
    pub safety_buffer_tokens: usize,
    pub compiled_input_tokens: usize,
    pub remaining_input_headroom: usize,
    pub utilization_ratio: f64,
    pub watermark_level: WatermarkLevel,
    pub static_prefix_fraction: f64,
    pub tokens_by_slot: BTreeMap<ContextSlotKind, usize>,
    pub tokens_by_stability: BTreeMap<StabilityTier, usize>,
}

impl BudgetDiagnostics {
    /// Renders a human-readable ASCII summary table suitable for CLI `/context` inspection.
    pub fn render_ascii_summary(&self) -> String {
        let bar_width = 24_usize;
        let filled = ((self.utilization_ratio.clamp(0.0, 1.0) * (bar_width as f64)).round()
            as usize)
            .min(bar_width);
        let bar = format!(
            "[{}{}] {:.1}%",
            "#".repeat(filled),
            "-".repeat(bar_width - filled),
            self.utilization_ratio * 100.0
        );

        let mut out = format!(
            "Context Window: {} / {} input tokens {} ({:?})\n",
            self.compiled_input_tokens, self.usable_input_budget, bar, self.watermark_level
        );
        out.push_str(&format!(
            "Reservations: output={} thinking={} safety={} | cache-friendly prefix={:.1}%\n",
            self.reserved_output_tokens,
            self.reserved_thinking_tokens,
            self.safety_buffer_tokens,
            self.static_prefix_fraction * 100.0
        ));
        for (slot, &tokens) in &self.tokens_by_slot {
            let pct = if self.usable_input_budget == 0 {
                0.0
            } else {
                (tokens as f64 / self.usable_input_budget as f64) * 100.0
            };
            out.push_str(&format!("  - {:<24} {:>7} tok ({:>5.1}%)\n", slot.as_str(), tokens, pct));
        }
        out
    }
}
