//! Multi-Dimensional FinOps Cost & Token Attribution Ledger.
//!
//! Tracks real-time GenAI token consumption and nano-USD cost across six orthogonal
//! organizational dimensions (`user`, `channel`, `session`, `skill`, `workflow`,
//! `subagent`) plus `provider` and `model`, supporting pivot rollups, top-K spenders,
//! and automatic `SpanProcessor` ingestion.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::observability::collector::SpanProcessor;
use crate::observability::cost_calculator::{BillableUsage, CostBreakdown, FinOpsCostCalculator};
use crate::observability::ids::{SpanId, TraceId};
use crate::observability::semconv::{
    AttributeValue, GEN_AI_AGENT_NAME, GEN_AI_CHANNEL_ID, GEN_AI_CONVERSATION_ID,
    GEN_AI_SKILL_NAME, GEN_AI_USER_ID, GEN_AI_WORKFLOW_ID, GenAiTokenUsage,
};
use crate::observability::span::SpanData;

/// Canonical attribution dimensions supported by the FinOps engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttributionDimension {
    User,
    Channel,
    Session,
    Skill,
    Workflow,
    Subagent,
    Provider,
    Model,
}

impl AttributionDimension {
    pub const ALL: [Self; 8] = [
        Self::User,
        Self::Channel,
        Self::Session,
        Self::Skill,
        Self::Workflow,
        Self::Subagent,
        Self::Provider,
        Self::Model,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Channel => "channel",
            Self::Session => "session",
            Self::Skill => "skill",
            Self::Workflow => "workflow",
            Self::Subagent => "subagent",
            Self::Provider => "provider",
            Self::Model => "model",
        }
    }
}

/// Six-axis organizational attribution context attached to an LLM or embeddings event.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct AttributionTags {
    pub user: Option<String>,
    pub channel: Option<String>,
    pub session: Option<String>,
    pub skill: Option<String>,
    pub workflow: Option<String>,
    pub subagent: Option<String>,
}

impl AttributionTags {
    pub fn from_span(span: &SpanData) -> Self {
        let get_str = |key: &str| {
            span.attributes
                .get(key)
                .and_then(AttributeValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Self {
            user: get_str(GEN_AI_USER_ID),
            channel: get_str(GEN_AI_CHANNEL_ID),
            session: get_str(GEN_AI_CONVERSATION_ID),
            skill: get_str(GEN_AI_SKILL_NAME),
            workflow: get_str(GEN_AI_WORKFLOW_ID),
            subagent: get_str(GEN_AI_AGENT_NAME),
        }
    }

    pub fn value_for(&self, dim: AttributionDimension, provider: &str, model: &str) -> String {
        let opt = match dim {
            AttributionDimension::User => self.user.as_deref(),
            AttributionDimension::Channel => self.channel.as_deref(),
            AttributionDimension::Session => self.session.as_deref(),
            AttributionDimension::Skill => self.skill.as_deref(),
            AttributionDimension::Workflow => self.workflow.as_deref(),
            AttributionDimension::Subagent => self.subagent.as_deref(),
            AttributionDimension::Provider => Some(provider).filter(|s| !s.is_empty()),
            AttributionDimension::Model => Some(model).filter(|s| !s.is_empty()),
        };
        opt.unwrap_or("unattributed").to_owned()
    }
}

/// Single attributed FinOps cost event produced from an LLM completion or embedding span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributedCostEvent {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub timestamp_unix_nano: u64,
    pub tags: AttributionTags,
    pub usage: BillableUsage,
    pub cost: CostBreakdown,
}

/// Aggregated spend and token summary bucket for any slice or pivot key.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpendAggregate {
    pub call_count: u64,
    pub tokens: GenAiTokenUsage,
    pub audio_input_tokens: u64,
    pub audio_output_tokens: u64,
    pub image_count: u64,
    pub total_nano_usd: u64,
    pub net_cache_savings_nano_usd: i64,
}

impl SpendAggregate {
    pub fn record(&mut self, usage: &BillableUsage, cost: &CostBreakdown) {
        self.call_count = self.call_count.saturating_add(1);
        self.tokens.accumulate(&usage.tokens);
        self.audio_input_tokens = self
            .audio_input_tokens
            .saturating_add(usage.audio_input_tokens);
        self.audio_output_tokens = self
            .audio_output_tokens
            .saturating_add(usage.audio_output_tokens);
        self.image_count = self.image_count.saturating_add(usage.image_count);
        self.total_nano_usd = self.total_nano_usd.saturating_add(cost.total_nano_usd);
        self.net_cache_savings_nano_usd = self
            .net_cache_savings_nano_usd
            .saturating_add(cost.net_cache_savings_nano_usd);
    }

    pub fn total_usd(&self) -> f64 {
        (self.total_nano_usd as f64) / 1_000_000_000.0
    }
}

#[derive(Debug, Default)]
struct LedgerState {
    global: SpendAggregate,
    by_dimension: BTreeMap<(AttributionDimension, String), SpendAggregate>,
    cube: BTreeMap<(AttributionTags, String, String), SpendAggregate>,
    recent_events: Vec<AttributedCostEvent>,
}

/// Thread-safe multi-dimensional in-memory FinOps Attribution Ledger.
#[derive(Debug)]
pub struct AttributionLedger {
    calculator: FinOpsCostCalculator,
    max_recent_events: usize,
    state: RwLock<LedgerState>,
}

impl Default for AttributionLedger {
    fn default() -> Self {
        Self::new(FinOpsCostCalculator::default(), 4096)
    }
}

impl AttributionLedger {
    pub fn new(calculator: FinOpsCostCalculator, max_recent_events: usize) -> Self {
        Self {
            calculator,
            max_recent_events: max_recent_events.max(32),
            state: RwLock::new(LedgerState::default()),
        }
    }

    pub fn calculator(&self) -> &FinOpsCostCalculator {
        &self.calculator
    }

    /// Attribute and record a `SpanData` if it represents a billable model invocation.
    pub fn record_span(&self, span: &SpanData) -> Option<AttributedCostEvent> {
        let cost = self.calculator.calculate_for_span(span)?;
        let usage = BillableUsage::from_span(span);
        let tags = AttributionTags::from_span(span);
        let event = AttributedCostEvent {
            trace_id: span.trace_id,
            span_id: span.span_id,
            timestamp_unix_nano: span.end_time_unix_nano,
            tags,
            usage,
            cost,
        };
        self.record_event(event.clone());
        Some(event)
    }

    pub fn record_event(&self, event: AttributedCostEvent) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.global.record(&event.usage, &event.cost);

        for dim in AttributionDimension::ALL {
            let val = event.tags.value_for(
                dim,
                &event.cost.provider,
                &event.cost.resolved_model,
            );
            guard
                .by_dimension
                .entry((dim, val))
                .or_default()
                .record(&event.usage, &event.cost);
        }

        guard
            .cube
            .entry((
                event.tags.clone(),
                event.cost.provider.clone(),
                event.cost.resolved_model.clone(),
            ))
            .or_default()
            .record(&event.usage, &event.cost);

        if guard.recent_events.len() >= self.max_recent_events {
            guard.recent_events.remove(0);
        }
        guard.recent_events.push(event);
    }

    pub fn global_spend(&self) -> SpendAggregate {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .global
            .clone()
    }

    /// Return top `limit` spenders along a single `AttributionDimension`, sorted descending by `total_nano_usd`.
    pub fn top_spenders(
        &self,
        dimension: AttributionDimension,
        limit: usize,
    ) -> Vec<(String, SpendAggregate)> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<(String, SpendAggregate)> = guard
            .by_dimension
            .iter()
            .filter(|((d, _), _)| *d == dimension)
            .map(|((_, k), agg)| (k.clone(), agg.clone()))
            .collect();
        items.sort_by(|a, b| b.1.total_nano_usd.cmp(&a.1.total_nano_usd));
        items.truncate(limit.max(1));
        items
    }

    /// Compute a 2D pivot table `(row_dimension_value, col_dimension_value) -> SpendAggregate`.
    pub fn pivot_2d(
        &self,
        row_dim: AttributionDimension,
        col_dim: AttributionDimension,
    ) -> BTreeMap<(String, String), SpendAggregate> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut out: BTreeMap<(String, String), SpendAggregate> = BTreeMap::new();
        for ((tags, provider, model), agg) in &guard.cube {
            let r = tags.value_for(row_dim, provider, model);
            let c = tags.value_for(col_dim, provider, model);
            let entry = out.entry((r, c)).or_default();
            entry.call_count = entry.call_count.saturating_add(agg.call_count);
            entry.tokens.accumulate(&agg.tokens);
            entry.audio_input_tokens = entry
                .audio_input_tokens
                .saturating_add(agg.audio_input_tokens);
            entry.audio_output_tokens = entry
                .audio_output_tokens
                .saturating_add(agg.audio_output_tokens);
            entry.image_count = entry.image_count.saturating_add(agg.image_count);
            entry.total_nano_usd = entry.total_nano_usd.saturating_add(agg.total_nano_usd);
            entry.net_cache_savings_nano_usd = entry
                .net_cache_savings_nano_usd
                .saturating_add(agg.net_cache_savings_nano_usd);
        }
        out
    }

    pub fn recent_events(&self) -> Vec<AttributedCostEvent> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recent_events
            .clone()
    }
}

/// `SpanProcessor` automatically attributing completed spans into an `AttributionLedger`.
#[derive(Debug, Clone)]
pub struct AttributionSpanProcessor {
    ledger: Arc<AttributionLedger>,
}

impl AttributionSpanProcessor {
    pub fn new(ledger: Arc<AttributionLedger>) -> Self {
        Self { ledger }
    }
}

impl SpanProcessor for AttributionSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let _ = self.ledger.record_span(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{ChatSpanAttributes, GenAiSystem};

    #[test]
    fn attribution_ledger_aggregates_all_six_dimensions_and_2d_pivots() {
        let ledger = Arc::new(AttributionLedger::default());
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(AttributionSpanProcessor::new(Arc::clone(&ledger))));

        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-opus-4-1");
        chat.usage = Some(GenAiTokenUsage::new(4_000, 1_000));
        chat.conversation_id = Some("sess-alpha".to_owned());
        chat.agent_name = Some("researcher".to_owned());
        let span = collector.start_chat_span(None, &chat);
        span.set_attribute(GEN_AI_USER_ID, "alice");
        span.set_attribute(GEN_AI_CHANNEL_ID, "slack");
        span.set_attribute(GEN_AI_SKILL_NAME, "deep_audit");
        span.set_attribute(GEN_AI_WORKFLOW_ID, "wf-7");
        span.end();

        let top_users = ledger.top_spenders(AttributionDimension::User, 5);
        assert_eq!(top_users.len(), 1);
        assert_eq!(top_users[0].0, "alice");
        assert!(top_users[0].1.total_nano_usd > 0);

        let pivot = ledger.pivot_2d(AttributionDimension::User, AttributionDimension::Skill);
        assert!(pivot.contains_key(&("alice".to_owned(), "deep_audit".to_owned())));
    }
}
