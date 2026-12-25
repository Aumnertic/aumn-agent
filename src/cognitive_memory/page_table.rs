//! OS-inspired Virtual Context Page Table (`VirtualPage`, `PageResidency`, Clock-Pro / LIRS-style
//! salience-weighted page eviction, page-in / page-out mechanics, and working-set thrash detection).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::recall_log::RecallEntry;
use super::types::{
    CognitiveMemoryError, PageId, RecallEntryId, SessionId, SummaryNodeId, TimeWindow,
    current_epoch_ms,
};

/// Lifecycle state of a Virtual Page managed by `VirtualPageTable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageResidency {
    /// Actively accepting newly ingested episodic entries; resident in working context.
    OpenActive,
    /// Sealed full page currently resident in working context with no uncompacted mutations.
    ResidentClean,
    /// Sealed resident page modified or faulted in recently.
    ResidentDirty,
    /// Explicitly pinned in working context; excluded from victim selection.
    ResidentPinned,
    /// Paged out of active working context and represented by a compressed `SummaryNodeId` stub.
    SwappedOut,
}

impl PageResidency {
    pub fn is_resident(self) -> bool {
        !matches!(self, Self::SwappedOut)
    }

    pub fn is_evictable(self) -> bool {
        matches!(
            self,
            Self::OpenActive | Self::ResidentClean | Self::ResidentDirty
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenActive => "open_active",
            Self::ResidentClean => "resident_clean",
            Self::ResidentDirty => "resident_dirty",
            Self::ResidentPinned => "resident_pinned",
            Self::SwappedOut => "swapped_out",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "open_active" => Self::OpenActive,
            "resident_dirty" => Self::ResidentDirty,
            "resident_pinned" => Self::ResidentPinned,
            "swapped_out" => Self::SwappedOut,
            _ => Self::ResidentClean,
        }
    }
}

/// Victim selection policy when reclaiming working-recall tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageEvictionPolicy {
    /// Pure Least Recently Used ordering by `last_access_tick`.
    StrictLru,
    /// Clock Second-Chance sweep clearing `reference_bit` before eviction.
    ClockSecondChance,
    /// Combines recency, access frequency, and entry importance/salience (`LIRS` + salience hybrid).
    WeightedSalienceClock,
    /// Prioritizes large low-salience pages to minimize the number of summarized clusters.
    TokenDensityGreedy,
}

/// Coalesced virtual memory page grouping contiguous episodic `RecallEntry` items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualPage {
    pub id: PageId,
    pub session_id: SessionId,
    pub page_number: u32,
    pub entry_ids: Vec<RecallEntryId>,
    pub min_sequence: u64,
    pub max_sequence: u64,
    pub min_timestamp_ms: i64,
    pub max_timestamp_ms: i64,
    pub token_count: usize,
    pub max_importance: f64,
    pub mean_importance: f64,
    pub residency: PageResidency,
    pub created_tick: u64,
    pub last_access_tick: u64,
    pub last_evicted_tick: Option<u64>,
    pub access_count: u32,
    pub fault_in_count: u32,
    pub reference_bit: bool,
    pub summary_node_id: Option<SummaryNodeId>,
    pub updated_at_ms: i64,
}

impl VirtualPage {
    pub fn time_window(&self) -> TimeWindow {
        TimeWindow {
            start_ms: Some(self.min_timestamp_ms),
            end_ms: Some(self.max_timestamp_ms),
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entry_ids.len()
    }
}

/// Telemetry counters describing virtual memory paging health and thrashing behavior.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PageTableTelemetry {
    pub total_pages: usize,
    pub resident_pages: usize,
    pub pinned_pages: usize,
    pub swapped_out_pages: usize,
    pub resident_tokens: usize,
    pub swapped_out_tokens: usize,
    pub page_out_events: u64,
    pub page_in_faults: u64,
    pub thrash_events: u64,
    pub logical_clock_tick: u64,
}

/// Result of a `page_in` fault bringing a previously evicted `VirtualPage` back into working context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageInResult {
    pub page_id: PageId,
    pub restored_entry_ids: Vec<RecallEntryId>,
    pub restored_tokens: usize,
    pub was_thrash_fault: bool,
}

/// Result of a `page_out` eviction moving a `VirtualPage` out of working context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageOutResult {
    pub page_id: PageId,
    pub evicted_entry_ids: Vec<RecallEntryId>,
    pub reclaimed_tokens: usize,
    pub summary_node_id: Option<SummaryNodeId>,
}

/// Virtual Context Page Table managing page packing, victim ranking, page-in/out faults,
/// and working-set thrash detection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualPageTable {
    target_page_tokens: usize,
    policy: PageEvictionPolicy,
    logical_tick: u64,
    thrash_window_ticks: u64,
    pages: BTreeMap<PageId, VirtualPage>,
    entry_to_page: BTreeMap<RecallEntryId, PageId>,
    open_page_by_session: BTreeMap<SessionId, PageId>,
    next_page_num_by_session: BTreeMap<SessionId, u32>,
    clock_hand: usize,
    page_out_events: u64,
    page_in_faults: u64,
    thrash_events: u64,
    recent_fault_history: VecDeque<(PageId, u64)>,
}

impl VirtualPageTable {
    pub fn new(target_page_tokens: usize, policy: PageEvictionPolicy) -> Self {
        Self {
            target_page_tokens: target_page_tokens.max(32),
            policy,
            logical_tick: 1,
            thrash_window_ticks: 12,
            pages: BTreeMap::new(),
            entry_to_page: BTreeMap::new(),
            open_page_by_session: BTreeMap::new(),
            next_page_num_by_session: BTreeMap::new(),
            clock_hand: 0,
            page_out_events: 0,
            page_in_faults: 0,
            thrash_events: 0,
            recent_fault_history: VecDeque::with_capacity(64),
        }
    }

    pub fn policy(&self) -> PageEvictionPolicy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: PageEvictionPolicy) {
        self.policy = policy;
    }

    pub fn target_page_tokens(&self) -> usize {
        self.target_page_tokens
    }

    fn advance_tick(&mut self) -> u64 {
        let t = self.logical_tick;
        self.logical_tick = self.logical_tick.saturating_add(1);
        t
    }

    pub fn get_page(&self, page_id: &PageId) -> Option<&VirtualPage> {
        self.pages.get(page_id)
    }

    pub fn page_for_entry(&self, entry_id: &RecallEntryId) -> Option<&VirtualPage> {
        let pid = self.entry_to_page.get(entry_id)?;
        self.pages.get(pid)
    }

    pub fn list_pages(&self) -> Vec<&VirtualPage> {
        let mut all: Vec<&VirtualPage> = self.pages.values().collect();
        all.sort_by_key(|p| (p.min_sequence, p.page_number));
        all
    }

    pub fn resident_pages(&self) -> Vec<&VirtualPage> {
        let mut res: Vec<&VirtualPage> = self
            .pages
            .values()
            .filter(|p| p.residency.is_resident())
            .collect();
        res.sort_by_key(|p| (p.min_sequence, p.page_number));
        res
    }

    pub fn resident_tokens(&self) -> usize {
        self.pages
            .values()
            .filter(|p| p.residency.is_resident())
            .map(|p| p.token_count)
            .sum()
    }

    /// Restores a `VirtualPage` loaded from SQLite storage and rebuilds entry->page mappings.
    pub fn restore_page(&mut self, page: VirtualPage) {
        if page.last_access_tick >= self.logical_tick {
            self.logical_tick = page.last_access_tick.saturating_add(1);
        }
        let next_num = self
            .next_page_num_by_session
            .entry(page.session_id.clone())
            .or_insert(0);
        if page.page_number >= *next_num {
            *next_num = page.page_number.saturating_add(1);
        }
        for eid in &page.entry_ids {
            self.entry_to_page.insert(eid.clone(), page.id.clone());
        }
        if page.residency == PageResidency::OpenActive {
            self.open_page_by_session
                .insert(page.session_id.clone(), page.id.clone());
        }
        self.pages.insert(page.id.clone(), page);
    }

    /// Packs a newly appended `RecallEntry` into the session's active open page, sealing and
    /// allocating a fresh virtual page whenever adding the entry would exceed `target_page_tokens`.
    pub fn ingest_entry(&mut self, entry: &RecallEntry, pin_page: bool) -> PageId {
        let tick = self.advance_tick();
        let now = current_epoch_ms();

        if let Some(open_id) = self.open_page_by_session.get(&entry.session_id).cloned()
            && let Some(open_page) = self.pages.get_mut(&open_id)
        {
            let fits = open_page.entry_ids.is_empty()
                || open_page.token_count.saturating_add(entry.token_count)
                    <= self.target_page_tokens;
            if fits && open_page.residency.is_resident() {
                let prev_n = open_page.entry_ids.len() as f64;
                open_page.entry_ids.push(entry.id.clone());
                open_page.max_sequence = open_page.max_sequence.max(entry.sequence);
                open_page.min_sequence = open_page.min_sequence.min(entry.sequence);
                open_page.max_timestamp_ms = open_page.max_timestamp_ms.max(entry.timestamp_ms);
                open_page.min_timestamp_ms = open_page.min_timestamp_ms.min(entry.timestamp_ms);
                open_page.token_count = open_page.token_count.saturating_add(entry.token_count);
                open_page.max_importance = open_page.max_importance.max(entry.importance);
                open_page.mean_importance =
                    (open_page.mean_importance * prev_n + entry.importance) / (prev_n + 1.0);
                open_page.last_access_tick = tick;
                open_page.access_count = open_page.access_count.saturating_add(1);
                open_page.reference_bit = true;
                open_page.updated_at_ms = now;
                if pin_page {
                    open_page.residency = PageResidency::ResidentPinned;
                }
                self.entry_to_page.insert(entry.id.clone(), open_id.clone());

                if open_page.token_count >= self.target_page_tokens
                    && open_page.residency == PageResidency::OpenActive
                {
                    open_page.residency = PageResidency::ResidentClean;
                    self.open_page_by_session.remove(&entry.session_id);
                }
                return open_id;
            }

            // Seal the existing open page before allocating a new one
            if open_page.residency == PageResidency::OpenActive {
                open_page.residency = PageResidency::ResidentClean;
            }
            self.open_page_by_session.remove(&entry.session_id);
        }

        let page_num = {
            let counter = self
                .next_page_num_by_session
                .entry(entry.session_id.clone())
                .or_insert(0);
            let assigned = *counter;
            *counter = counter.saturating_add(1);
            assigned
        };
        let key = format!("{}:{}:{}", entry.session_id, page_num, entry.sequence);
        let page_id = PageId::from_deterministic_key(&key);
        let initial_residency = if pin_page {
            PageResidency::ResidentPinned
        } else if entry.token_count >= self.target_page_tokens {
            PageResidency::ResidentClean
        } else {
            PageResidency::OpenActive
        };

        let page = VirtualPage {
            id: page_id.clone(),
            session_id: entry.session_id.clone(),
            page_number: page_num,
            entry_ids: vec![entry.id.clone()],
            min_sequence: entry.sequence,
            max_sequence: entry.sequence,
            min_timestamp_ms: entry.timestamp_ms,
            max_timestamp_ms: entry.timestamp_ms,
            token_count: entry.token_count,
            max_importance: entry.importance,
            mean_importance: entry.importance,
            residency: initial_residency,
            created_tick: tick,
            last_access_tick: tick,
            last_evicted_tick: None,
            access_count: 1,
            fault_in_count: 0,
            reference_bit: true,
            summary_node_id: None,
            updated_at_ms: now,
        };

        self.entry_to_page.insert(entry.id.clone(), page_id.clone());
        if initial_residency == PageResidency::OpenActive {
            self.open_page_by_session
                .insert(entry.session_id.clone(), page_id.clone());
        }
        self.pages.insert(page_id.clone(), page);
        page_id
    }

    /// Marks `page_id` as recently accessed, refreshing its Clock reference bit and logical tick.
    pub fn touch_page(&mut self, page_id: &PageId) -> Result<(), CognitiveMemoryError> {
        let tick = self.advance_tick();
        let page = self
            .pages
            .get_mut(page_id)
            .ok_or_else(|| CognitiveMemoryError::PageNotFound(page_id.0.clone()))?;
        page.last_access_tick = tick;
        page.access_count = page.access_count.saturating_add(1);
        page.reference_bit = true;
        Ok(())
    }

    /// Pins `page_id` in working memory so automatic eviction will never select it.
    pub fn pin_page(&mut self, page_id: &PageId) -> Result<(), CognitiveMemoryError> {
        let tick = self.advance_tick();
        let page = self
            .pages
            .get_mut(page_id)
            .ok_or_else(|| CognitiveMemoryError::PageNotFound(page_id.0.clone()))?;
        page.residency = PageResidency::ResidentPinned;
        page.last_access_tick = tick;
        page.reference_bit = true;
        self.open_page_by_session.remove(&page.session_id);
        Ok(())
    }

    /// Unpins `page_id`, returning it to `ResidentClean` eligibility.
    pub fn unpin_page(&mut self, page_id: &PageId) -> Result<(), CognitiveMemoryError> {
        let page = self
            .pages
            .get_mut(page_id)
            .ok_or_else(|| CognitiveMemoryError::PageNotFound(page_id.0.clone()))?;
        if page.residency == PageResidency::ResidentPinned {
            page.residency = PageResidency::ResidentClean;
        }
        Ok(())
    }

    /// Selects an ordered list of victim `PageId`s whose eviction will reclaim at least
    /// `target_tokens_to_free`, skipping pinned pages and pages containing any entry in `protected_entries`.
    pub fn select_eviction_victims(
        &mut self,
        target_tokens_to_free: usize,
        protected_entries: &BTreeSet<RecallEntryId>,
    ) -> Vec<PageId> {
        if target_tokens_to_free == 0 {
            return Vec::new();
        }

        let eligible_ids: Vec<PageId> = self
            .pages
            .values()
            .filter(|p| {
                p.residency.is_evictable()
                    && !p.entry_ids.iter().any(|eid| protected_entries.contains(eid))
            })
            .map(|p| p.id.clone())
            .collect();

        if eligible_ids.is_empty() {
            return Vec::new();
        }

        match self.policy {
            PageEvictionPolicy::ClockSecondChance => {
                self.select_clock_second_chance(&eligible_ids, target_tokens_to_free)
            }
            policy => {
                let current_tick = self.logical_tick.max(1);
                let mut scored: Vec<(PageId, f64, usize)> = eligible_ids
                    .into_iter()
                    .filter_map(|pid| {
                        let p = self.pages.get(&pid)?;
                        let utility = compute_retention_utility(p, current_tick, policy);
                        Some((pid, utility, p.token_count))
                    })
                    .collect();

                // Lower retention utility is evicted first
                scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

                let mut victims = Vec::new();
                let mut freed = 0usize;
                for (pid, _, tokens) in scored {
                    victims.push(pid);
                    freed = freed.saturating_add(tokens);
                    if freed >= target_tokens_to_free {
                        break;
                    }
                }
                victims
            }
        }
    }

    fn select_clock_second_chance(
        &mut self,
        eligible_ids: &[PageId],
        target_tokens_to_free: usize,
    ) -> Vec<PageId> {
        let n = eligible_ids.len();
        let mut victims = Vec::new();
        let mut selected_set = BTreeSet::new();
        let mut freed = 0usize;
        let max_sweeps = n * 2 + 1;
        let mut steps = 0usize;

        while freed < target_tokens_to_free && selected_set.len() < n && steps < max_sweeps {
            let idx = self.clock_hand % n;
            self.clock_hand = (self.clock_hand + 1) % n;
            steps += 1;

            let pid = &eligible_ids[idx];
            if selected_set.contains(pid) {
                continue;
            }
            if let Some(page) = self.pages.get_mut(pid) {
                if page.reference_bit {
                    page.reference_bit = false;
                } else {
                    freed = freed.saturating_add(page.token_count);
                    selected_set.insert(pid.clone());
                    victims.push(pid.clone());
                }
            }
        }
        victims
    }

    /// Evicts `page_id` from working context, recording its optional replacement `SummaryNodeId`.
    pub fn page_out(
        &mut self,
        page_id: &PageId,
        summary_node_id: Option<SummaryNodeId>,
    ) -> Result<PageOutResult, CognitiveMemoryError> {
        let tick = self.advance_tick();
        let page = self
            .pages
            .get_mut(page_id)
            .ok_or_else(|| CognitiveMemoryError::PageNotFound(page_id.0.clone()))?;

        if page.residency == PageResidency::ResidentPinned {
            return Err(CognitiveMemoryError::PagePinned(page_id.0.clone()));
        }

        let reclaimed = if page.residency.is_resident() {
            page.token_count
        } else {
            0
        };
        if self
            .open_page_by_session
            .get(&page.session_id)
            .is_some_and(|open_id| open_id == page_id)
        {
            self.open_page_by_session.remove(&page.session_id);
        }

        page.residency = PageResidency::SwappedOut;
        page.last_evicted_tick = Some(tick);
        page.reference_bit = false;
        if summary_node_id.is_some() {
            page.summary_node_id = summary_node_id.clone();
        }
        page.updated_at_ms = current_epoch_ms();
        self.page_out_events = self.page_out_events.saturating_add(1);

        Ok(PageOutResult {
            page_id: page.id.clone(),
            evicted_entry_ids: page.entry_ids.clone(),
            reclaimed_tokens: reclaimed,
            summary_node_id: page.summary_node_id.clone(),
        })
    }

    /// Faults `page_id` back into active working context (`ResidentDirty`) and detects thrashing
    /// if the page was evicted fewer than `thrash_window_ticks` ago.
    pub fn page_in(&mut self, page_id: &PageId) -> Result<PageInResult, CognitiveMemoryError> {
        let tick = self.advance_tick();
        let page = self
            .pages
            .get_mut(page_id)
            .ok_or_else(|| CognitiveMemoryError::PageNotFound(page_id.0.clone()))?;

        let was_swapped = page.residency == PageResidency::SwappedOut;
        let was_thrash = page
            .last_evicted_tick
            .is_some_and(|ev_tick| tick.saturating_sub(ev_tick) <= self.thrash_window_ticks);

        page.residency = PageResidency::ResidentDirty;
        page.last_access_tick = tick;
        page.access_count = page.access_count.saturating_add(1);
        page.reference_bit = true;
        page.updated_at_ms = current_epoch_ms();

        if was_swapped {
            page.fault_in_count = page.fault_in_count.saturating_add(1);
            self.page_in_faults = self.page_in_faults.saturating_add(1);
            if was_thrash {
                self.thrash_events = self.thrash_events.saturating_add(1);
            }
            if self.recent_fault_history.len() >= 64 {
                self.recent_fault_history.pop_front();
            }
            self.recent_fault_history.push_back((page.id.clone(), tick));
        }

        Ok(PageInResult {
            page_id: page.id.clone(),
            restored_entry_ids: page.entry_ids.clone(),
            restored_tokens: page.token_count,
            was_thrash_fault: was_swapped && was_thrash,
        })
    }

    /// Snapshot of paging statistics across resident, pinned, and swapped-out pages.
    pub fn telemetry(&self) -> PageTableTelemetry {
        let mut t = PageTableTelemetry {
            total_pages: self.pages.len(),
            page_out_events: self.page_out_events,
            page_in_faults: self.page_in_faults,
            thrash_events: self.thrash_events,
            logical_clock_tick: self.logical_tick,
            ..PageTableTelemetry::default()
        };
        for p in self.pages.values() {
            match p.residency {
                PageResidency::ResidentPinned => {
                    t.resident_pages += 1;
                    t.pinned_pages += 1;
                    t.resident_tokens += p.token_count;
                }
                PageResidency::OpenActive
                | PageResidency::ResidentClean
                | PageResidency::ResidentDirty => {
                    t.resident_pages += 1;
                    t.resident_tokens += p.token_count;
                }
                PageResidency::SwappedOut => {
                    t.swapped_out_pages += 1;
                    t.swapped_out_tokens += p.token_count;
                }
            }
        }
        t
    }
}

/// Computes a retention utility score for `page`: lower score => evicted earlier.
fn compute_retention_utility(
    page: &VirtualPage,
    current_tick: u64,
    policy: PageEvictionPolicy,
) -> f64 {
    let age_ticks = current_tick.saturating_sub(page.last_access_tick) as f64;
    let recency = 1.0 / (1.0 + 0.15 * age_ticks);
    let freq = ((page.access_count as f64) + 1.0).ln();
    let salience = 0.65 * page.mean_importance + 0.35 * page.max_importance;
    let ref_bonus = if page.reference_bit { 0.20 } else { 0.0 };
    let fault_shield = (page.fault_in_count as f64 * 0.25).min(0.75);

    match policy {
        PageEvictionPolicy::StrictLru => page.last_access_tick as f64,
        PageEvictionPolicy::ClockSecondChance => recency + ref_bonus,
        PageEvictionPolicy::WeightedSalienceClock => {
            0.40 * recency + 0.20 * freq + 0.40 * salience + ref_bonus + fault_shield
        }
        PageEvictionPolicy::TokenDensityGreedy => {
            let size_penalty = (page.token_count.max(1) as f64).sqrt();
            (0.45 * salience + 0.35 * recency + 0.20 * freq + fault_shield) / size_penalty
        }
    }
}
