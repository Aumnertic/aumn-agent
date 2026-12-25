//! Eviction & Summarization Trigger Controller orchestrating coordinated page-out sweeps,
//! inline episodic summary-stub synthesis, protected recent-turn FIFO shields, and page-in
//! context restoration for the Virtual Context Memory OS.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::page_table::{PageInResult, PageOutResult, VirtualPageTable};
use super::pressure_monitor::{ContextPressureMonitor, PressureAssessment, ZoneTokenUsage};
use super::recall_log::{RecallEntry, RecallMemoryLog, ResidencyStatus};
use super::types::{
    CognitiveMemoryConfig, CognitiveMemoryError, PageId, RecallEntryId, SessionId, SummaryNodeId,
    TimeWindow, TokenEstimator, current_epoch_ms, format_epoch_ms_iso,
};

/// Compact inline summary stub generated when one or more virtual pages are evicted from active memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvictionSummaryStub {
    pub id: SummaryNodeId,
    pub session_id: Option<SessionId>,
    pub source_page_ids: Vec<PageId>,
    pub source_entry_ids: Vec<RecallEntryId>,
    pub time_window: TimeWindow,
    pub digest_line: String,
    pub token_count: usize,
    pub active: bool,
    pub created_at_ms: i64,
}

/// Report detailing a completed automatic or manual eviction & summarization cycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvictionCycleReport {
    pub triggered: bool,
    pub evicted_pages: Vec<PageOutResult>,
    pub reclaimed_tokens: usize,
    pub generated_stub: Option<EvictionSummaryStub>,
    pub pre_eviction_assessment: PressureAssessment,
    pub post_eviction_assessment: PressureAssessment,
}

/// Coordinates `ContextPressureMonitor`, `VirtualPageTable`, and `RecallMemoryLog` during
/// automatic pressure-driven eviction sweeps and on-demand page-in faults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionTriggerController {
    protected_recent_turns: usize,
    stub_max_tokens: usize,
    summary_budget_tokens: usize,
    stubs: BTreeMap<SummaryNodeId, EvictionSummaryStub>,
    active_stub_order: Vec<SummaryNodeId>,
    eviction_cycles_executed: u64,
}

impl EvictionTriggerController {
    pub fn new(config: &CognitiveMemoryConfig) -> Self {
        Self {
            protected_recent_turns: config.protected_recent_turns,
            stub_max_tokens: config.summary_node_max_tokens.max(48),
            summary_budget_tokens: config.summary_buffer_budget_tokens.max(96),
            stubs: BTreeMap::new(),
            active_stub_order: Vec::new(),
            eviction_cycles_executed: 0,
        }
    }

    pub fn eviction_cycles_executed(&self) -> u64 {
        self.eviction_cycles_executed
    }

    pub fn active_summary_tokens(&self) -> usize {
        self.active_stub_order
            .iter()
            .filter_map(|id| self.stubs.get(id))
            .map(|s| s.token_count)
            .sum()
    }

    pub fn active_stubs(&self) -> Vec<&EvictionSummaryStub> {
        self.active_stub_order
            .iter()
            .filter_map(|id| self.stubs.get(id))
            .collect()
    }

    pub fn get_stub(&self, id: &SummaryNodeId) -> Option<&EvictionSummaryStub> {
        self.stubs.get(id)
    }

    /// Computes the set of `RecallEntryId`s protected by the recent-turn FIFO shield.
    pub fn protected_tail_entry_ids(&self, recall_log: &RecallMemoryLog) -> BTreeSet<RecallEntryId> {
        let active = recall_log.active_window_entries();
        let skip = active.len().saturating_sub(self.protected_recent_turns);
        active
            .into_iter()
            .skip(skip)
            .map(|e| e.id.clone())
            .collect()
    }

    /// Evaluates memory pressure and, when `requires_eviction()` holds (or `force` is true),
    /// evicts victim pages, transitions Recall entries to `Evicted`, synthesizes an
    /// `EvictionSummaryStub`, and re-evaluates post-eviction pressure.
    pub fn maybe_evict_and_summarize(
        &mut self,
        force: bool,
        core_tokens: usize,
        monitor: &mut ContextPressureMonitor,
        page_table: &mut VirtualPageTable,
        recall_log: &mut RecallMemoryLog,
    ) -> Result<EvictionCycleReport, CognitiveMemoryError> {
        let pre_usage = ZoneTokenUsage {
            system_instruction_tokens: 0,
            core_blocks_tokens: core_tokens,
            summary_buffer_tokens: self.active_summary_tokens(),
            resident_pages_tokens: page_table.resident_tokens(),
            unpaged_tail_tokens: 0,
            generation_headroom_tokens: 0,
        };
        let pre = monitor.evaluate(pre_usage);

        if !force && !pre.level.requires_eviction() {
            return Ok(EvictionCycleReport {
                triggered: false,
                evicted_pages: Vec::new(),
                reclaimed_tokens: 0,
                generated_stub: None,
                pre_eviction_assessment: pre.clone(),
                post_eviction_assessment: pre,
            });
        }

        let target_tokens = if pre.tokens_to_evict_for_target > 0 {
            pre.tokens_to_evict_for_target
        } else {
            page_table.target_page_tokens()
        };
        let protected = self.protected_tail_entry_ids(recall_log);
        let victim_ids = page_table.select_eviction_victims(target_tokens, &protected);

        if victim_ids.is_empty() {
            return Ok(EvictionCycleReport {
                triggered: false,
                evicted_pages: Vec::new(),
                reclaimed_tokens: 0,
                generated_stub: None,
                pre_eviction_assessment: pre.clone(),
                post_eviction_assessment: pre,
            });
        }

        let mut source_entries: Vec<RecallEntry> = Vec::new();
        for pid in &victim_ids {
            if let Some(page) = page_table.get_page(pid) {
                for eid in &page.entry_ids {
                    if let Some(entry) = recall_log.get_by_id(eid) {
                        source_entries.push(entry.clone());
                    }
                }
            }
        }
        source_entries.sort_by_key(|e| e.sequence);

        let stub = self.synthesize_stub(&victim_ids, &source_entries);
        let stub_id = stub.id.clone();

        let mut evicted_pages = Vec::with_capacity(victim_ids.len());
        let mut reclaimed_tokens = 0usize;
        for pid in &victim_ids {
            let out = page_table.page_out(pid, Some(stub_id.clone()))?;
            for eid in &out.evicted_entry_ids {
                recall_log.update_residency(eid, ResidencyStatus::Evicted, Some(stub_id.clone()))?;
            }
            reclaimed_tokens = reclaimed_tokens.saturating_add(out.reclaimed_tokens);
            evicted_pages.push(out);
        }

        self.stubs.insert(stub_id.clone(), stub.clone());
        self.active_stub_order.push(stub_id);
        self.trim_stubs_to_budget();
        self.eviction_cycles_executed = self.eviction_cycles_executed.saturating_add(1);

        let post_usage = ZoneTokenUsage {
            system_instruction_tokens: 0,
            core_blocks_tokens: core_tokens,
            summary_buffer_tokens: self.active_summary_tokens(),
            resident_pages_tokens: page_table.resident_tokens(),
            unpaged_tail_tokens: 0,
            generation_headroom_tokens: 0,
        };
        let post = monitor.evaluate(post_usage);

        Ok(EvictionCycleReport {
            triggered: true,
            evicted_pages,
            reclaimed_tokens,
            generated_stub: Some(stub),
            pre_eviction_assessment: pre,
            post_eviction_assessment: post,
        })
    }

    /// Faults a previously swapped-out page back into active working context and marks its
    /// episodic Recall entries `Resident` again.
    pub fn fault_in_page(
        &mut self,
        page_id: &PageId,
        page_table: &mut VirtualPageTable,
        recall_log: &mut RecallMemoryLog,
    ) -> Result<PageInResult, CognitiveMemoryError> {
        let res = page_table.page_in(page_id)?;
        for eid in &res.restored_entry_ids {
            recall_log.update_residency(eid, ResidencyStatus::Resident, None)?;
        }
        Ok(res)
    }

    /// Renders active eviction summary stubs for inclusion in the compiled system prompt.
    pub fn compile_stubs_prompt(&self) -> String {
        if self.active_stub_order.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        use std::fmt::Write as _;
        let _ = writeln!(
            &mut out,
            "<evicted_recall_summaries count=\"{}\" tokens=\"{}/{}\">",
            self.active_stub_order.len(),
            self.active_summary_tokens(),
            self.summary_budget_tokens
        );
        for id in &self.active_stub_order {
            if let Some(stub) = self.stubs.get(id) {
                let start = stub
                    .time_window
                    .start_ms
                    .map(format_epoch_ms_iso)
                    .unwrap_or_else(|| "n/a".to_owned());
                let end = stub
                    .time_window
                    .end_ms
                    .map(format_epoch_ms_iso)
                    .unwrap_or_else(|| "n/a".to_owned());
                let _ = writeln!(
                    &mut out,
                    "  <stub id=\"{}\" pages=\"{}\" entries=\"{}\" window=\"{}..{}\">{}</stub>",
                    stub.id,
                    stub.source_page_ids.len(),
                    stub.source_entry_ids.len(),
                    start,
                    end,
                    stub.digest_line
                );
            }
        }
        let _ = write!(&mut out, "</evicted_recall_summaries>");
        out
    }

    fn synthesize_stub(
        &self,
        page_ids: &[PageId],
        entries: &[RecallEntry],
    ) -> EvictionSummaryStub {
        let min_ts = entries.iter().map(|e| e.timestamp_ms).min();
        let max_ts = entries.iter().map(|e| e.timestamp_ms).max();
        let common_session = entries.first().map(|first| first.session_id.clone()).filter(|s| {
            entries.iter().all(|e| &e.session_id == s)
        });

        let mut ranked: Vec<&RecallEntry> = entries.iter().collect();
        ranked.sort_by(|a, b| {
            b.importance
                .total_cmp(&a.importance)
                .then_with(|| a.sequence.cmp(&b.sequence))
        });
        let top_n = ranked.into_iter().take(4).collect::<Vec<_>>();
        let mut ordered_top = top_n;
        ordered_top.sort_by_key(|e| e.sequence);

        let highlights: Vec<String> = ordered_top
            .into_iter()
            .map(|e| {
                let preview = TokenEstimator::truncate_chars_safe(
                    &e.content.replace('\n', " "),
                    96,
                    "...",
                );
                format!("[{}] {}", e.role.as_str(), preview)
            })
            .collect();

        let raw_line = if highlights.is_empty() {
            format!("Evicted {} page(s) to Recall archive.", page_ids.len())
        } else {
            highlights.join(" | ")
        };
        let digest_line = TokenEstimator::truncate_to_token_budget(&raw_line, self.stub_max_tokens);
        let token_count = TokenEstimator::estimate_tokens(&digest_line);

        EvictionSummaryStub {
            id: SummaryNodeId::generate(),
            session_id: common_session,
            source_page_ids: page_ids.to_vec(),
            source_entry_ids: entries.iter().map(|e| e.id.clone()).collect(),
            time_window: TimeWindow {
                start_ms: min_ts,
                end_ms: max_ts,
            },
            digest_line,
            token_count,
            active: true,
            created_at_ms: current_epoch_ms(),
        }
    }

    fn trim_stubs_to_budget(&mut self) {
        while self.active_summary_tokens() > self.summary_budget_tokens
            && self.active_stub_order.len() > 1
        {
            let removed_id = self.active_stub_order.remove(0);
            if let Some(stub) = self.stubs.get_mut(&removed_id) {
                stub.active = false;
            }
        }
    }
}
