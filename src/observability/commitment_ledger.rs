//! Enterprise Prepaid Credit Pool & Committed-Use Discount (CUD) Burn-Down Ledger
//! (`CommitmentDiscountLedger`).
//!
//! Tracks prepaid provider credit pools (OpenAI Tier Credits, Anthropic Enterprise
//! Commitments, GCP Vertex / AWS Bedrock Provisioned & Spend Commitments), FIFO
//! expiration lot burn-down, overage spill-over to on-demand rates, and Effective
//! Savings Rate (ESR) FinOps KPIs.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::observability::attribution::AttributedCostEvent;
use crate::observability::cost_calculator::NANO_USD_PER_DOLLAR;

/// Prepaid or committed-use discount credit lot for a specific provider (or `"*"` multi-provider).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepaidCreditLot {
    pub lot_id: String,
    pub provider: String,
    /// Face value of credits usable against list-price usage in nano-USD.
    pub face_value_nano_usd: u64,
    /// Actual negotiated invoice price paid for this lot in nano-USD (e.g. 18% enterprise discount).
    pub negotiated_paid_nano_usd: u64,
    pub remaining_nano_usd: u64,
    pub starts_at_unix_nano: u64,
    pub expires_at_unix_nano: u64,
}

impl PrepaidCreditLot {
    pub fn from_usd(
        lot_id: impl Into<String>,
        provider: impl Into<String>,
        face_value_usd: f64,
        negotiated_paid_usd: f64,
        starts_at_unix_nano: u64,
        expires_at_unix_nano: u64,
    ) -> Self {
        let face_nano = (face_value_usd.max(0.0) * (NANO_USD_PER_DOLLAR as f64)).round() as u64;
        let paid_nano =
            (negotiated_paid_usd.max(0.0) * (NANO_USD_PER_DOLLAR as f64)).round() as u64;
        Self {
            lot_id: lot_id.into(),
            provider: provider.into().to_ascii_lowercase(),
            face_value_nano_usd: face_nano,
            negotiated_paid_nano_usd: paid_nano,
            remaining_nano_usd: face_nano,
            starts_at_unix_nano,
            expires_at_unix_nano,
        }
    }

    /// Multiplier (`0.0..=1.0+`) translating list-price face value consumed from this lot into amortized net spend.
    pub fn effective_cost_factor(&self) -> f64 {
        if self.face_value_nano_usd == 0 {
            1.0
        } else {
            (self.negotiated_paid_nano_usd as f64) / (self.face_value_nano_usd as f64)
        }
    }

    pub const fn is_active_at(&self, now_ns: u64) -> bool {
        now_ns >= self.starts_at_unix_nano
            && now_ns < self.expires_at_unix_nano
            && self.remaining_nano_usd > 0
    }

    pub fn utilization_ratio(&self) -> f64 {
        if self.face_value_nano_usd == 0 {
            0.0
        } else {
            let used = self.face_value_nano_usd.saturating_sub(self.remaining_nano_usd);
            (used as f64) / (self.face_value_nano_usd as f64)
        }
    }
}

/// Result of applying a list-price `AttributedCostEvent` against active prepaid credit lots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmortizedSpendAllocation {
    pub list_price_nano_usd: u64,
    pub covered_by_credits_nano_usd: u64,
    pub on_demand_overage_nano_usd: u64,
    /// Net amortized cost after applying negotiated commitment discount factors + on-demand overage.
    pub amortized_net_nano_usd: u64,
    /// Consumed `(lot_id, face_nano_usd_deducted)` pairs in earliest-expiration FIFO order.
    pub lot_deductions: Vec<(String, u64)>,
}

/// FinOps Effective Savings Rate (ESR) and commitment coverage summary KPIs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitmentKpiSummary {
    pub total_list_spend_nano_usd: u64,
    pub total_amortized_net_nano_usd: u64,
    pub total_credit_covered_nano_usd: u64,
    pub total_on_demand_overage_nano_usd: u64,
    pub expired_unutilized_credits_nano_usd: u64,
    /// `covered / total_list_spend` (`0.0..=1.0`).
    pub commitment_coverage_ratio: f64,
    /// `(list_spend - amortized_net - expired_waste) / list_spend`.
    pub effective_savings_rate: f64,
    pub active_remaining_credits_nano_usd: u64,
}

/// Multi-Currency FX Converter for localized FinOps chargeback reporting (`USD`, `EUR`, `GBP`, `JPY`, `CNY`, `SGD`, `CAD`, `AUD`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiCurrencyFxBook {
    /// Units of target currency per `1.00 USD`.
    rates_per_usd: BTreeMap<String, f64>,
}

impl Default for MultiCurrencyFxBook {
    fn default() -> Self {
        let mut rates = BTreeMap::new();
        rates.insert("USD".to_owned(), 1.0);
        rates.insert("EUR".to_owned(), 0.92);
        rates.insert("GBP".to_owned(), 0.79);
        rates.insert("JPY".to_owned(), 153.50);
        rates.insert("CNY".to_owned(), 7.24);
        rates.insert("SGD".to_owned(), 1.34);
        rates.insert("CAD".to_owned(), 1.39);
        rates.insert("AUD".to_owned(), 1.54);
        Self {
            rates_per_usd: rates,
        }
    }
}

impl MultiCurrencyFxBook {
    pub fn set_rate(&mut self, currency_code: impl Into<String>, units_per_usd: f64) {
        if units_per_usd > 0.0 && units_per_usd.is_finite() {
            self.rates_per_usd
                .insert(currency_code.into().to_ascii_uppercase(), units_per_usd);
        }
    }

    pub fn convert_nano_usd(&self, nano_usd: u64, currency_code: &str) -> Option<f64> {
        let code = currency_code.trim().to_ascii_uppercase();
        let rate = self.rates_per_usd.get(&code)?;
        let usd = (nano_usd as f64) / (NANO_USD_PER_DOLLAR as f64);
        Some(usd * rate)
    }

    pub fn format_amount(&self, nano_usd: u64, currency_code: &str) -> Option<String> {
        let code = currency_code.trim().to_ascii_uppercase();
        let val = self.convert_nano_usd(nano_usd, &code)?;
        let symbol = match code.as_str() {
            "USD" => "$",
            "EUR" => "EUR ",
            "GBP" => "GBP ",
            "JPY" => "JPY ",
            "CNY" => "CNY ",
            _ => "",
        };
        if code == "JPY" {
            Some(format!("{symbol}{val:.2}"))
        } else if symbol.is_empty() {
            Some(format!("{code} {val:.4}"))
        } else {
            Some(format!("{symbol}{val:.4}"))
        }
    }
}

#[derive(Debug, Default)]
struct LedgerInner {
    lots: Vec<PrepaidCreditLot>,
    total_list_spend_nano_usd: u64,
    total_amortized_net_nano_usd: u64,
    total_credit_covered_nano_usd: u64,
    total_on_demand_overage_nano_usd: u64,
}

/// Thread-safe Enterprise Prepaid Credit & Committed-Use Discount Burn-Down Ledger.
#[derive(Debug, Default)]
pub struct CommitmentDiscountLedger {
    inner: Mutex<LedgerInner>,
    pub fx_book: MultiCurrencyFxBook,
}

impl CommitmentDiscountLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_credit_lot(&self, lot: PrepaidCreditLot) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.lots.push(lot);
        // Keep sorted by earliest expiration timestamp first (FIFO expiry burn-down)
        guard.lots.sort_by_key(|l| (l.expires_at_unix_nano, l.lot_id.clone()));
    }

    pub fn list_lots(&self) -> Vec<PrepaidCreditLot> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lots
            .clone()
    }

    /// Deduct `list_price_nano_usd` for `provider` at `timestamp_ns` from matching active credit lots
    /// in earliest-expiry FIFO order, spilling any uncovered balance to on-demand overage.
    pub fn allocate_spend(
        &self,
        provider: &str,
        list_price_nano_usd: u64,
        timestamp_ns: u64,
    ) -> AmortizedSpendAllocation {
        let prov = provider.trim().to_ascii_lowercase();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let mut remaining_to_cover = list_price_nano_usd;
        let mut covered_nano = 0u64;
        let mut amortized_credit_cost = 0.0f64;
        let mut deductions = Vec::new();

        // Pass 1: provider-specific lots in earliest-expiration order; Pass 2: wildcard `"*"` lots
        for wildcard_pass in [false, true] {
            if remaining_to_cover == 0 {
                break;
            }
            for lot in &mut guard.lots {
                if remaining_to_cover == 0 {
                    break;
                }
                if !lot.is_active_at(timestamp_ns) {
                    continue;
                }
                let matches = if wildcard_pass {
                    lot.provider == "*"
                } else {
                    lot.provider == prov
                };
                if !matches {
                    continue;
                }

                let take = remaining_to_cover.min(lot.remaining_nano_usd);
                let factor = lot.effective_cost_factor();
                lot.remaining_nano_usd -= take;
                remaining_to_cover -= take;
                covered_nano = covered_nano.saturating_add(take);
                amortized_credit_cost += (take as f64) * factor;
                deductions.push((lot.lot_id.clone(), take));
            }
        }

        let overage_nano = remaining_to_cover;
        let amortized_net = (amortized_credit_cost.round() as u64).saturating_add(overage_nano);

        guard.total_list_spend_nano_usd = guard
            .total_list_spend_nano_usd
            .saturating_add(list_price_nano_usd);
        guard.total_credit_covered_nano_usd = guard
            .total_credit_covered_nano_usd
            .saturating_add(covered_nano);
        guard.total_on_demand_overage_nano_usd = guard
            .total_on_demand_overage_nano_usd
            .saturating_add(overage_nano);
        guard.total_amortized_net_nano_usd = guard
            .total_amortized_net_nano_usd
            .saturating_add(amortized_net);

        AmortizedSpendAllocation {
            list_price_nano_usd,
            covered_by_credits_nano_usd: covered_nano,
            on_demand_overage_nano_usd: overage_nano,
            amortized_net_nano_usd: amortized_net,
            lot_deductions: deductions,
        }
    }

    pub fn observe_cost_event(&self, event: &AttributedCostEvent) -> AmortizedSpendAllocation {
        self.allocate_spend(
            &event.cost.provider,
            event.cost.total_nano_usd,
            event.timestamp_unix_nano,
        )
    }

    pub fn kpi_summary(&self, now_ns: u64) -> CommitmentKpiSummary {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut expired_waste = 0u64;
        let mut active_remaining = 0u64;
        for lot in &guard.lots {
            if now_ns >= lot.expires_at_unix_nano {
                // Expired unused portion wasted at actual paid factor
                let wasted_paid =
                    ((lot.remaining_nano_usd as f64) * lot.effective_cost_factor()).round() as u64;
                expired_waste = expired_waste.saturating_add(wasted_paid);
            } else if now_ns >= lot.starts_at_unix_nano {
                active_remaining = active_remaining.saturating_add(lot.remaining_nano_usd);
            }
        }

        let coverage = if guard.total_list_spend_nano_usd == 0 {
            0.0
        } else {
            (guard.total_credit_covered_nano_usd as f64) / (guard.total_list_spend_nano_usd as f64)
        };

        let esr = if guard.total_list_spend_nano_usd == 0 {
            0.0
        } else {
            let effective_outlay =
                (guard.total_amortized_net_nano_usd as f64) + (expired_waste as f64);
            ((guard.total_list_spend_nano_usd as f64) - effective_outlay)
                / (guard.total_list_spend_nano_usd as f64)
        };

        CommitmentKpiSummary {
            total_list_spend_nano_usd: guard.total_list_spend_nano_usd,
            total_amortized_net_nano_usd: guard.total_amortized_net_nano_usd,
            total_credit_covered_nano_usd: guard.total_credit_covered_nano_usd,
            total_on_demand_overage_nano_usd: guard.total_on_demand_overage_nano_usd,
            expired_unutilized_credits_nano_usd: expired_waste,
            commitment_coverage_ratio: coverage,
            effective_savings_rate: esr,
            active_remaining_credits_nano_usd: active_remaining,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commitment_ledger_burns_earliest_expiring_lots_and_computes_esr() {
        let ledger = CommitmentDiscountLedger::new();
        // Lot A expires at t=500 ($1.00 face value bought for $0.80 -> 20% discount)
        ledger.add_credit_lot(PrepaidCreditLot::from_usd("lot-q1", "anthropic", 1.00, 0.80, 100, 500));
        // Lot B expires at t=900 ($1.00 face value bought for $0.90 -> 10% discount)
        ledger.add_credit_lot(PrepaidCreditLot::from_usd("lot-q2", "anthropic", 1.00, 0.90, 100, 900));

        // Spend $1.50 list price at t=200 -> consumes $1.00 from lot-q1 ($0.80 amortized) + $0.50 from lot-q2 ($0.45 amortized) = $1.25 net!
        let alloc = ledger.allocate_spend("anthropic", 1_500_000_000, 200);
        assert_eq!(alloc.covered_by_credits_nano_usd, 1_500_000_000);
        assert_eq!(alloc.on_demand_overage_nano_usd, 0);
        assert_eq!(alloc.amortized_net_nano_usd, 1_250_000_000);
        assert_eq!(alloc.lot_deductions[0].0, "lot-q1");

        let kpi = ledger.kpi_summary(300);
        assert!((kpi.commitment_coverage_ratio - 1.0).abs() < 1e-6);
        assert!((kpi.effective_savings_rate - (0.25 / 1.50)).abs() < 1e-5);
        assert!(ledger.fx_book.convert_nano_usd(1_000_000_000, "EUR").unwrap() > 0.8);
    }
}
