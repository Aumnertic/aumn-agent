//! FIPA Contract-Net Protocol (`ContractNetCoordinator`) — Call-For-Proposals (CFP) Task
//! Announcement, Multi-Criteria Utility Bidding, First-Price & Vickrey Second-Price Clearing,
//! Real-Time `SlaMonitor`, and Automatic Runner-Up Re-Tendering on Breach.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{
    AgentId, SwarmAgent, SwarmTurnInput, SwarmTurnOutput, TokenUsageDelta,
};

/// FIPA Call-For-Proposals (CFP) broadcast by the manager to candidate contractors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskAnnouncement {
    /// Unique CFP identifier.
    pub cfp_id: String,
    /// Short human-readable contract title.
    pub title: String,
    /// Detailed specification of the deliverable.
    pub specification: String,
    /// Skill tags required to qualify for bidding.
    pub required_skills: Vec<String>,
    /// Ceiling price in micro-USD (`1e-6` USD) above which bids are disqualified.
    pub max_budget_micros: u64,
    /// Hard SLA execution deadline in milliseconds.
    pub sla_deadline_ms: u64,
    /// Minimum acceptable bidder confidence in `[0.0, 1.0]`.
    pub min_confidence: f64,
    /// Optional substrings required in the delivered output to satisfy acceptance SLA.
    pub acceptance_criteria: Vec<String>,
}

impl TaskAnnouncement {
    /// Creates a new CFP [`TaskAnnouncement`] with sensible defaults.
    pub fn new(
        title: impl Into<String>,
        specification: impl Into<String>,
        max_budget_micros: u64,
        sla_deadline_ms: u64,
    ) -> Self {
        Self {
            cfp_id: Uuid::new_v4().to_string(),
            title: title.into(),
            specification: specification.into(),
            required_skills: Vec::new(),
            max_budget_micros: max_budget_micros.max(1),
            sla_deadline_ms: sla_deadline_ms.max(10),
            min_confidence: 0.5,
            acceptance_criteria: Vec::new(),
        }
    }

    /// Declares required skill tags for bidder qualification.
    pub fn with_required_skills<I, S>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_skills = skills.into_iter().map(Into::into).collect();
        self
    }

    /// Declares deliverable acceptance keywords verified by the SLA monitor.
    pub fn with_acceptance_criteria<I, S>(mut self, criteria: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.acceptance_criteria = criteria.into_iter().map(Into::into).collect();
        self
    }
}

/// Sealed bid submitted by a contractor in response to a [`TaskAnnouncement`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractorBid {
    /// Referenced CFP ID.
    pub cfp_id: String,
    /// Bidding contractor's agent ID.
    pub contractor_id: AgentId,
    /// Asked price in micro-USD.
    pub proposed_cost_micros: u64,
    /// Estimated wall-clock completion time in milliseconds.
    pub estimated_duration_ms: u64,
    /// Fraction of required skills covered in `[0.0, 1.0]`.
    pub skill_coverage: f64,
    /// Self-assessed execution confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Short justification or execution plan summary.
    pub proposal_note: String,
}

/// Market clearing & settlement rule used when awarding a contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuctionMechanism {
    /// Winner is paid its own `proposed_cost_micros`.
    FirstPrice,
    /// Vickrey-inspired second-price settlement: winner is paid the highest cost it could have
    /// bid (capped at `cfp.max_budget_micros`) while still tying the runner-up's composite utility.
    VickreySecondPrice,
}

/// Multi-criteria utility weights used to rank competing [`ContractorBid`]s.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BidUtilityWeights {
    /// Weight assigned to normalized cost savings `(1 - cost / max_budget)`.
    pub cost_savings: f64,
    /// Weight assigned to normalized speed `(1 - duration / sla_deadline)`.
    pub speed: f64,
    /// Weight assigned to bidder confidence & skill coverage.
    pub quality: f64,
    /// Weight assigned to historical SLA reliability score from [`SlaTrackRecord`].
    pub sla_reliability: f64,
}

impl Default for BidUtilityWeights {
    fn default() -> Self {
        Self {
            cost_savings: 0.30,
            speed: 0.20,
            quality: 0.30,
            sla_reliability: 0.20,
        }
    }
}

impl BidUtilityWeights {
    fn normalized(self) -> Self {
        let sum =
            (self.cost_savings + self.speed + self.quality + self.sla_reliability).max(1e-9);
        Self {
            cost_savings: self.cost_savings / sum,
            speed: self.speed / sum,
            quality: self.quality / sum,
            sla_reliability: self.sla_reliability / sum,
        }
    }
}

/// Historical SLA fulfillment statistics tracked per contractor across auctions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SlaTrackRecord {
    /// Contracts successfully fulfilled within deadline and quality gates.
    pub fulfilled_count: u64,
    /// Contracts breached due to timeout, error, or quality gate failure.
    pub breached_count: u64,
    /// Cumulative breach penalty points.
    pub penalty_points: f64,
    /// Exponentially weighted moving average of observed latency in milliseconds.
    pub avg_latency_ms: f64,
}

impl SlaTrackRecord {
    /// Laplace-smoothed reliability ratio `(fulfilled + 1) / (fulfilled + breached + 2)`
    /// discounted by accumulated `penalty_points`.
    pub fn reliability_score(&self) -> f64 {
        let base = (self.fulfilled_count as f64 + 1.0)
            / (self.fulfilled_count as f64 + self.breached_count as f64 + 2.0);
        (base * (-0.15 * self.penalty_points).exp()).clamp(0.05, 1.0)
    }

    fn record_fulfillment(&mut self, observed_ms: u64) {
        self.fulfilled_count += 1;
        let sample = observed_ms as f64;
        if self.fulfilled_count == 1 {
            self.avg_latency_ms = sample;
        } else {
            self.avg_latency_ms = 0.7 * self.avg_latency_ms + 0.3 * sample;
        }
        self.penalty_points = (self.penalty_points - 0.25).max(0.0);
    }

    fn record_breach(&mut self, severity_penalty: f64) {
        self.breached_count += 1;
        self.penalty_points += severity_penalty.max(0.5);
    }
}

/// Contractor participant capable of evaluating CFPs, submitting bids, and executing awarded contracts.
#[async_trait]
pub trait ContractParticipant: Send + Sync + 'static {
    /// Contractor agent ID.
    fn contractor_id(&self) -> &str;

    /// Evaluates a [`TaskAnnouncement`] and returns `Some(ContractorBid)` to compete, or `None` to decline.
    async fn prepare_bid(&self, cfp: &TaskAnnouncement) -> A2aResult<Option<ContractorBid>>;

    /// Executes an awarded contract and delivers the resulting [`SwarmTurnOutput`].
    async fn execute_contract(
        &self,
        cfp: &TaskAnnouncement,
        context: ContextVariables,
    ) -> A2aResult<SwarmTurnOutput>;
}

/// Wraps any [`SwarmAgent`] with economic pricing and latency estimates so it can compete in
/// Contract-Net auctions automatically.
pub struct SwarmAgentContractor {
    agent: Arc<dyn SwarmAgent>,
    base_cost_micros: u64,
    estimated_duration_ms: u64,
    default_confidence: f64,
}

impl SwarmAgentContractor {
    /// Creates a new [`SwarmAgentContractor`] with declared bid economics.
    pub fn new(
        agent: Arc<dyn SwarmAgent>,
        base_cost_micros: u64,
        estimated_duration_ms: u64,
        default_confidence: f64,
    ) -> Self {
        Self {
            agent,
            base_cost_micros,
            estimated_duration_ms,
            default_confidence: default_confidence.clamp(0.0, 1.0),
        }
    }
}

#[async_trait]
impl ContractParticipant for SwarmAgentContractor {
    fn contractor_id(&self) -> &str {
        self.agent.id()
    }

    async fn prepare_bid(&self, cfp: &TaskAnnouncement) -> A2aResult<Option<ContractorBid>> {
        let coverage = if cfp.required_skills.is_empty() {
            1.0
        } else {
            let hits = cfp
                .required_skills
                .iter()
                .filter(|req| self.agent.skills().iter().any(|sk| sk.matches_tag(req)))
                .count();
            if hits == 0 {
                return Ok(None);
            }
            hits as f64 / cfp.required_skills.len() as f64
        };

        if self.base_cost_micros > cfp.max_budget_micros
            || self.estimated_duration_ms > cfp.sla_deadline_ms
            || self.default_confidence < cfp.min_confidence
        {
            return Ok(None);
        }

        Ok(Some(ContractorBid {
            cfp_id: cfp.cfp_id.clone(),
            contractor_id: self.agent.id().to_owned(),
            proposed_cost_micros: self.base_cost_micros,
            estimated_duration_ms: self.estimated_duration_ms,
            skill_coverage: coverage,
            confidence: self.default_confidence,
            proposal_note: format!(
                "{} ready ({:.0}% skill coverage)",
                self.agent.name(),
                coverage * 100.0
            ),
        }))
    }

    async fn execute_contract(
        &self,
        cfp: &TaskAnnouncement,
        context: ContextVariables,
    ) -> A2aResult<SwarmTurnOutput> {
        let prompt = format!(
            "[Contract `{}` — {}]\n{}",
            cfp.cfp_id, cfp.title, cfp.specification
        );
        self.agent
            .execute_turn(SwarmTurnInput {
                turn_index: 0,
                instruction: Message::user_text(prompt),
                visible_history: Vec::new(),
                context,
                upstream_outputs: BTreeMap::new(),
            })
            .await
    }
}

/// Lifecycle state of an awarded contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractStatus {
    /// Delivered within SLA deadline and passed acceptance checks.
    Fulfilled,
    /// Timed out, errored, or failed acceptance checks.
    Breached,
}

/// Evaluated bid annotated with its composite utility score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredBid {
    /// Raw submitted bid.
    pub bid: ContractorBid,
    /// Composite utility score in `[0.0, 1.0]`.
    pub utility_score: f64,
    /// Contractor's historical reliability score at bid evaluation time.
    pub historical_reliability: f64,
}

/// Audit log record for an individual award attempt (including failed/breached primary awards
/// prior to runner-up re-tendering).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractAwardAttempt {
    /// Awarded contractor ID.
    pub contractor_id: AgentId,
    /// Clearing price in micro-USD under the active [`AuctionMechanism`].
    pub clearing_price_micros: u64,
    /// Final status of this award attempt.
    pub status: ContractStatus,
    /// Observed execution wall time in milliseconds.
    pub elapsed_ms: u64,
    /// Breach explanation when `status == ContractStatus::Breached`.
    pub breach_reason: Option<String>,
}

/// Complete auction, settlement, and fulfillment report returned by [`ContractNetCoordinator::announce_and_award`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractResolutionReport {
    /// Original Call-For-Proposals ID.
    pub cfp_id: String,
    /// Ranked list of all valid bids sorted descending by `utility_score`.
    pub ranked_bids: Vec<ScoredBid>,
    /// Winning contractor ID that ultimately fulfilled the contract.
    pub fulfilled_by: AgentId,
    /// Final settled price in micro-USD.
    pub settled_price_micros: u64,
    /// Chronological award attempts (length > 1 indicates SLA breach + automatic re-tendering!).
    pub award_attempts: Vec<ContractAwardAttempt>,
    /// Accepted deliverable message.
    pub deliverable: Message,
    /// Aggregated token/latency metrics across attempts.
    pub total_usage: TokenUsageDelta,
}

/// FIPA Contract-Net Protocol coordinator managing CFP broadcasts, utility auctions, Vickrey
/// pricing, SLA deadline enforcement, and automatic runner-up fallback re-tendering.
pub struct ContractNetCoordinator {
    contractors: BTreeMap<AgentId, Arc<dyn ContractParticipant>>,
    sla_ledger: BTreeMap<AgentId, SlaTrackRecord>,
    mechanism: AuctionMechanism,
    weights: BidUtilityWeights,
    max_reaward_fallbacks: usize,
}

impl ContractNetCoordinator {
    /// Creates a new [`ContractNetCoordinator`].
    pub fn new(
        mechanism: AuctionMechanism,
        weights: BidUtilityWeights,
        max_reaward_fallbacks: usize,
    ) -> Self {
        Self {
            contractors: BTreeMap::new(),
            sla_ledger: BTreeMap::new(),
            mechanism,
            weights: weights.normalized(),
            max_reaward_fallbacks,
        }
    }

    /// Registers a participating contractor.
    pub fn register_contractor(&mut self, participant: Arc<dyn ContractParticipant>) -> A2aResult<()> {
        let id = participant.contractor_id().trim().to_owned();
        if id.is_empty() {
            return Err(A2aError::Orchestration(
                "contractor ID must not be empty".to_owned(),
            ));
        }
        self.contractors.insert(id.clone(), participant);
        self.sla_ledger.entry(id).or_default();
        Ok(())
    }

    /// Immutable view of a contractor's current [`SlaTrackRecord`].
    pub fn sla_record(&self, contractor_id: &str) -> Option<&SlaTrackRecord> {
        self.sla_ledger.get(contractor_id)
    }

    /// Broadcasts `cfp`, collects and scores bids, computes clearing price, enforces SLA deadline
    /// and acceptance checks, and automatically re-tenders to runner-up bidders on breach.
    pub async fn announce_and_award(
        &mut self,
        cfp: &TaskAnnouncement,
        context: ContextVariables,
    ) -> A2aResult<ContractResolutionReport> {
        if self.contractors.is_empty() {
            return Err(A2aError::Orchestration(
                "no contractors registered in ContractNetCoordinator".to_owned(),
            ));
        }

        let mut ranked_bids = Vec::new();
        for (id, contractor) in &self.contractors {
            if let Some(bid) = contractor.prepare_bid(cfp).await? {
                if !self.is_bid_eligible(cfp, &bid) {
                    continue;
                }
                let reliability = self
                    .sla_ledger
                    .get(id)
                    .map_or(0.5, SlaTrackRecord::reliability_score);
                let utility_score = self.score_bid(cfp, &bid, reliability);
                ranked_bids.push(ScoredBid {
                    bid,
                    utility_score,
                    historical_reliability: reliability,
                });
            }
        }

        if ranked_bids.is_empty() {
            return Err(A2aError::Orchestration(format!(
                "zero eligible bids received for CFP `{}` (`{}`)",
                cfp.cfp_id, cfp.title
            )));
        }

        ranked_bids.sort_by(|a, b| {
            b.utility_score
                .partial_cmp(&a.utility_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.bid.proposed_cost_micros.cmp(&b.bid.proposed_cost_micros))
        });

        let max_candidates = (self.max_reaward_fallbacks + 1).min(ranked_bids.len());
        let mut award_attempts = Vec::new();
        let mut total_usage = TokenUsageDelta::default();

        for idx in 0..max_candidates {
            let winner = &ranked_bids[idx];
            let runner_up = ranked_bids.get(idx + 1);
            let clearing_price = self.compute_clearing_price(cfp, winner, runner_up);
            let contractor = self
                .contractors
                .get(&winner.bid.contractor_id)
                .expect("bidder comes from contractors map")
                .clone();

            let start_ms = epoch_ms_now();
            let deadline = Duration::from_millis(cfp.sla_deadline_ms);
            let exec_res =
                tokio::time::timeout(deadline, contractor.execute_contract(cfp, context.clone()))
                    .await;
            let elapsed_ms = u64::try_from((epoch_ms_now() - start_ms).max(0)).unwrap_or(0);

            match exec_res {
                Err(_timeout) => {
                    if let Some(rec) = self.sla_ledger.get_mut(&winner.bid.contractor_id) {
                        rec.record_breach(1.5);
                    }
                    award_attempts.push(ContractAwardAttempt {
                        contractor_id: winner.bid.contractor_id.clone(),
                        clearing_price_micros: clearing_price,
                        status: ContractStatus::Breached,
                        elapsed_ms,
                        breach_reason: Some(format!(
                            "SLA deadline {}ms exceeded",
                            cfp.sla_deadline_ms
                        )),
                    });
                }
                Ok(Err(err)) => {
                    if let Some(rec) = self.sla_ledger.get_mut(&winner.bid.contractor_id) {
                        rec.record_breach(1.0);
                    }
                    award_attempts.push(ContractAwardAttempt {
                        contractor_id: winner.bid.contractor_id.clone(),
                        clearing_price_micros: clearing_price,
                        status: ContractStatus::Breached,
                        elapsed_ms,
                        breach_reason: Some(format!("execution failure: {err}")),
                    });
                }
                Ok(Ok(output)) => {
                    total_usage.accumulate(output.usage);
                    let text = output.message.combined_text();
                    if let Err(reason) = verify_contract_deliverable(cfp, &text) {
                        if let Some(rec) = self.sla_ledger.get_mut(&winner.bid.contractor_id) {
                            rec.record_breach(1.0);
                        }
                        award_attempts.push(ContractAwardAttempt {
                            contractor_id: winner.bid.contractor_id.clone(),
                            clearing_price_micros: clearing_price,
                            status: ContractStatus::Breached,
                            elapsed_ms,
                            breach_reason: Some(reason),
                        });
                        continue;
                    }

                    if let Some(rec) = self.sla_ledger.get_mut(&winner.bid.contractor_id) {
                        rec.record_fulfillment(elapsed_ms);
                    }
                    award_attempts.push(ContractAwardAttempt {
                        contractor_id: winner.bid.contractor_id.clone(),
                        clearing_price_micros: clearing_price,
                        status: ContractStatus::Fulfilled,
                        elapsed_ms,
                        breach_reason: None,
                    });

                    return Ok(ContractResolutionReport {
                        cfp_id: cfp.cfp_id.clone(),
                        fulfilled_by: winner.bid.contractor_id.clone(),
                        settled_price_micros: clearing_price,
                        ranked_bids,
                        award_attempts,
                        deliverable: output.message,
                        total_usage,
                    });
                }
            }
        }

        Err(A2aError::Orchestration(format!(
            "all {} awarded contractors breached SLA for CFP `{}`",
            award_attempts.len(),
            cfp.cfp_id
        )))
    }

    fn is_bid_eligible(&self, cfp: &TaskAnnouncement, bid: &ContractorBid) -> bool {
        bid.cfp_id == cfp.cfp_id
            && bid.proposed_cost_micros <= cfp.max_budget_micros
            && bid.estimated_duration_ms <= cfp.sla_deadline_ms
            && bid.confidence >= cfp.min_confidence
            && (cfp.required_skills.is_empty() || bid.skill_coverage > 0.0)
    }

    fn score_bid(&self, cfp: &TaskAnnouncement, bid: &ContractorBid, reliability: f64) -> f64 {
        let cost_ratio =
            (bid.proposed_cost_micros as f64 / cfp.max_budget_micros as f64).clamp(0.0, 1.0);
        let speed_ratio =
            (bid.estimated_duration_ms as f64 / cfp.sla_deadline_ms as f64).clamp(0.0, 1.0);
        let quality =
            (0.5 * bid.confidence.clamp(0.0, 1.0) + 0.5 * bid.skill_coverage.clamp(0.0, 1.0))
                .clamp(0.0, 1.0);

        self.weights.cost_savings * (1.0 - cost_ratio)
            + self.weights.speed * (1.0 - speed_ratio)
            + self.weights.quality * quality
            + self.weights.sla_reliability * reliability.clamp(0.0, 1.0)
    }

    fn compute_clearing_price(
        &self,
        cfp: &TaskAnnouncement,
        winner: &ScoredBid,
        runner_up: Option<&ScoredBid>,
    ) -> u64 {
        match self.mechanism {
            AuctionMechanism::FirstPrice => winner.bid.proposed_cost_micros,
            AuctionMechanism::VickreySecondPrice => {
                let Some(second) = runner_up else {
                    return cfp.max_budget_micros;
                };
                if self.weights.cost_savings <= 1e-6 {
                    return second
                        .bid
                        .proposed_cost_micros
                        .max(winner.bid.proposed_cost_micros);
                }
                let utility_surplus = (winner.utility_score - second.utility_score).max(0.0);
                let extra_cost_ratio = utility_surplus / self.weights.cost_savings;
                let extra_micros = (extra_cost_ratio * cfp.max_budget_micros as f64).round() as u64;
                winner
                    .bid
                    .proposed_cost_micros
                    .saturating_add(extra_micros)
                    .min(cfp.max_budget_micros)
            }
        }
    }
}

fn verify_contract_deliverable(cfp: &TaskAnnouncement, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("contractor delivered empty output".to_owned());
    }
    let lower = text.to_ascii_lowercase();
    for kw in &cfp.acceptance_criteria {
        if !lower.contains(&kw.to_ascii_lowercase()) {
            return Err(format!(
                "deliverable failed SLA acceptance criterion `{kw}`"
            ));
        }
    }
    Ok(())
}
