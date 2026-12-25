use serde::{Deserialize, Serialize};

/// Hard resource and wall-clock caps governing a multi-hour overnight `/goal` session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OvernightBudgetLimits {
    pub max_wall_clock_ms: u64,
    pub max_llm_tokens: u64,
    pub max_tool_invocations: u64,
    pub max_cost_micro_usd: u64,
    pub max_consecutive_errors: u32,
    /// Utilization ratio `(0.0, 1.0)` triggering `SoftWindDownWarning` (early checkpoint + conservative search).
    pub soft_warning_ratio: f64,
}

impl Default for OvernightBudgetLimits {
    fn default() -> Self {
        Self {
            max_wall_clock_ms: 8 * 3_600 * 1_000, // 8 hours overnight default
            max_llm_tokens: 5_000_000,
            max_tool_invocations: 2_500,
            max_cost_micro_usd: 25_000_000, // $25.00
            max_consecutive_errors: 8,
            soft_warning_ratio: 0.85,
        }
    }
}

/// Cumulative resource usage counters tracked across an overnight `/goal` session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetConsumption {
    pub started_at_ms: u64,
    pub latest_at_ms: u64,
    pub llm_tokens_used: u64,
    pub tool_invocations_used: u64,
    pub cost_micro_usd_used: u64,
    pub consecutive_errors: u32,
    pub total_errors: u64,
}

impl BudgetConsumption {
    pub fn elapsed_wall_ms(&self) -> u64 {
        self.latest_at_ms.saturating_sub(self.started_at_ms)
    }
}

/// Projected burn-rate and remaining runway estimate across tracked resource dimensions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurnRateForecast {
    pub tokens_per_minute: f64,
    pub tool_calls_per_minute: f64,
    pub cost_micro_usd_per_hour: f64,
    pub dominant_utilization_ratio: f64,
    pub dominant_dimension: String,
    pub projected_exhaustion_in_ms: Option<u64>,
}

/// Enforcement decision emitted by `OvernightBudgetGuard` on every supervisor tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "budget_state", rename_all = "snake_case")]
pub enum BudgetVerdict {
    Healthy {
        forecast: BurnRateForecast,
    },
    SoftWindDownWarning {
        limiting_dimension: String,
        utilization_ratio: f64,
        forecast: BurnRateForecast,
    },
    HardHaltExceeded {
        breached_dimension: String,
        used: u64,
        limit: u64,
    },
}

impl BudgetVerdict {
    pub fn allows_execution(&self) -> bool {
        !matches!(self, Self::HardHaltExceeded { .. })
    }
}

/// Multi-dimensional resource & wall-clock governor for overnight `/goal` autonomous sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OvernightBudgetGuard {
    pub limits: OvernightBudgetLimits,
    pub usage: BudgetConsumption,
}

impl OvernightBudgetGuard {
    pub fn new(limits: OvernightBudgetLimits, started_at_ms: u64) -> Self {
        Self {
            limits,
            usage: BudgetConsumption {
                started_at_ms,
                latest_at_ms: started_at_ms,
                ..BudgetConsumption::default()
            },
        }
    }

    /// Extends the wall-clock deadline dynamically (e.g., via operator `/goal` steer command).
    pub fn extend_wall_clock_ms(&mut self, extra_ms: u64) {
        self.limits.max_wall_clock_ms = self.limits.max_wall_clock_ms.saturating_add(extra_ms);
    }

    /// Records resource consumption for a single executed step or reasoning pass.
    pub fn record_step_usage(
        &mut self,
        tokens_delta: u64,
        tool_calls_delta: u64,
        cost_micro_usd_delta: u64,
        step_failed: bool,
        now_ms: u64,
    ) -> BudgetVerdict {
        self.usage.latest_at_ms = now_ms.max(self.usage.latest_at_ms);
        self.usage.llm_tokens_used = self.usage.llm_tokens_used.saturating_add(tokens_delta);
        self.usage.tool_invocations_used = self
            .usage
            .tool_invocations_used
            .saturating_add(tool_calls_delta);
        self.usage.cost_micro_usd_used = self
            .usage
            .cost_micro_usd_used
            .saturating_add(cost_micro_usd_delta);

        if step_failed {
            self.usage.consecutive_errors = self.usage.consecutive_errors.saturating_add(1);
            self.usage.total_errors = self.usage.total_errors.saturating_add(1);
        } else {
            self.usage.consecutive_errors = 0;
        }

        self.evaluate(now_ms)
    }

    /// Evaluates current utilization ratios, checks hard caps, and forecasts time-to-exhaustion.
    pub fn evaluate(&mut self, now_ms: u64) -> BudgetVerdict {
        self.usage.latest_at_ms = now_ms.max(self.usage.latest_at_ms);
        let elapsed_ms = self.usage.elapsed_wall_ms();

        // 1. Check hard caps in priority order.
        if elapsed_ms > self.limits.max_wall_clock_ms {
            return BudgetVerdict::HardHaltExceeded {
                breached_dimension: "wall_clock_ms".to_string(),
                used: elapsed_ms,
                limit: self.limits.max_wall_clock_ms,
            };
        }
        if self.usage.llm_tokens_used > self.limits.max_llm_tokens {
            return BudgetVerdict::HardHaltExceeded {
                breached_dimension: "llm_tokens".to_string(),
                used: self.usage.llm_tokens_used,
                limit: self.limits.max_llm_tokens,
            };
        }
        if self.usage.tool_invocations_used > self.limits.max_tool_invocations {
            return BudgetVerdict::HardHaltExceeded {
                breached_dimension: "tool_invocations".to_string(),
                used: self.usage.tool_invocations_used,
                limit: self.limits.max_tool_invocations,
            };
        }
        if self.usage.cost_micro_usd_used > self.limits.max_cost_micro_usd {
            return BudgetVerdict::HardHaltExceeded {
                breached_dimension: "cost_micro_usd".to_string(),
                used: self.usage.cost_micro_usd_used,
                limit: self.limits.max_cost_micro_usd,
            };
        }
        if self.usage.consecutive_errors >= self.limits.max_consecutive_errors {
            return BudgetVerdict::HardHaltExceeded {
                breached_dimension: "consecutive_errors".to_string(),
                used: u64::from(self.usage.consecutive_errors),
                limit: u64::from(self.limits.max_consecutive_errors),
            };
        }

        // 2. Compute per-dimension utilization ratios and burn-rate forecast.
        let ratios = [
            (
                "wall_clock_ms",
                ratio(elapsed_ms, self.limits.max_wall_clock_ms),
                self.limits.max_wall_clock_ms.saturating_sub(elapsed_ms),
            ),
            (
                "llm_tokens",
                ratio(self.usage.llm_tokens_used, self.limits.max_llm_tokens),
                project_remaining_ms(
                    self.usage.llm_tokens_used,
                    self.limits.max_llm_tokens,
                    elapsed_ms,
                ),
            ),
            (
                "tool_invocations",
                ratio(
                    self.usage.tool_invocations_used,
                    self.limits.max_tool_invocations,
                ),
                project_remaining_ms(
                    self.usage.tool_invocations_used,
                    self.limits.max_tool_invocations,
                    elapsed_ms,
                ),
            ),
            (
                "cost_micro_usd",
                ratio(
                    self.usage.cost_micro_usd_used,
                    self.limits.max_cost_micro_usd,
                ),
                project_remaining_ms(
                    self.usage.cost_micro_usd_used,
                    self.limits.max_cost_micro_usd,
                    elapsed_ms,
                ),
            ),
            (
                "consecutive_errors",
                ratio(
                    u64::from(self.usage.consecutive_errors),
                    u64::from(self.limits.max_consecutive_errors),
                ),
                u64::MAX,
            ),
        ];

        let (dom_name, dom_ratio, _) = ratios
            .iter()
            .copied()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(("wall_clock_ms", 0.0, u64::MAX));

        let min_eta = ratios
            .iter()
            .map(|(_, _, eta)| *eta)
            .filter(|&eta| eta < u64::MAX)
            .min();

        let elapsed_min = (elapsed_ms as f64 / 60_000.0).max(1.0 / 60.0);
        let elapsed_hr = (elapsed_ms as f64 / 3_600_000.0).max(1.0 / 3_600.0);

        let forecast = BurnRateForecast {
            tokens_per_minute: (self.usage.llm_tokens_used as f64) / elapsed_min,
            tool_calls_per_minute: (self.usage.tool_invocations_used as f64) / elapsed_min,
            cost_micro_usd_per_hour: (self.usage.cost_micro_usd_used as f64) / elapsed_hr,
            dominant_utilization_ratio: dom_ratio,
            dominant_dimension: dom_name.to_string(),
            projected_exhaustion_in_ms: min_eta,
        };

        if dom_ratio >= self.limits.soft_warning_ratio {
            BudgetVerdict::SoftWindDownWarning {
                limiting_dimension: dom_name.to_string(),
                utilization_ratio: dom_ratio,
                forecast,
            }
        } else {
            BudgetVerdict::Healthy { forecast }
        }
    }
}

fn ratio(used: u64, cap: u64) -> f64 {
    if cap == 0 {
        1.0
    } else {
        (used as f64) / (cap as f64)
    }
}

fn project_remaining_ms(used: u64, cap: u64, elapsed_ms: u64) -> u64 {
    if used == 0 || elapsed_ms == 0 {
        return u64::MAX;
    }
    if used >= cap {
        return 0;
    }
    let remaining_units = (cap - used) as f64;
    let units_per_ms = (used as f64) / (elapsed_ms as f64);
    if units_per_ms <= 1e-15 {
        u64::MAX
    } else {
        (remaining_units / units_per_ms).round() as u64
    }
}
