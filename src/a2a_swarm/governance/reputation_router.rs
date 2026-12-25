//! Bayesian Agent Reputation Ledger & Contextual Capability Routing Table (`ReputationRouter`) —
//! Exponentially Time-Decayed Beta(`alpha`, `beta`) Trust Posteriors, Sliding P95 Latency
//! Quantiles, UCB1 & Safe Deterministic Thompson Sampling Multi-Armed Bandit Routing, and
//! Circuit-Breaker Quarantine / Probation Recovery.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::agent_card::{AgentCard, AgentSkill};
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::topology::AgentId;

/// Operational circuit-breaker health status of a peer agent in [`ReputationRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerHealthStatus {
    /// Eligible for full traffic routing.
    Healthy,
    /// Recently recovered from quarantine; eligible for single probe routing, returning to
    /// `Quarantined` immediately on a probe failure.
    Probation,
    /// Excluded from routing until `quarantined_until_ms` elapses.
    Quarantined {
        /// UNIX epoch timestamp (ms) when the peer transitions to `Probation`.
        quarantined_until_ms: i64,
        /// Trigger reason.
        reason: String,
    },
}

/// Bandit exploration-exploitation policy used when selecting among capable agents.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum CapabilityRoutingPolicy {
    /// Pure exploitation: selects the candidate maximizing quality-latency utility.
    GreedyPosterior,
    /// Upper Confidence Bound (`UCB1`): `mean_trust + exploration_c * sqrt(ln(N + 1) / (n_i + 1)) - latency_penalty`.
    Ucb1 {
        /// Exploration bonus multiplier (typical `0.25 .. 1.5`).
        exploration_c: f64,
    },
    /// Thompson Sampling drawing `theta_i ~ Beta(alpha_i, beta_i)` using a pure safe Marsaglia-Tsang
    /// Gamma variate generator seeded deterministically by `(base_seed, total_routing_decisions)`.
    ThompsonSampling {
        /// Deterministic PRNG base seed for reproducible routing replays.
        seed: u64,
    },
}

/// Tracked reputation, latency distribution, and capability profile for a single peer agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReputationEntry {
    /// Peer agent identifier.
    pub agent_id: AgentId,
    /// Optional primary A2A endpoint URL.
    pub endpoint_url: Option<String>,
    /// Advertised skills used for capability routing.
    pub skills: Vec<AgentSkill>,
    /// Decayed Beta distribution `alpha` parameter (`prior + weighted_successes`, `>= 0.5`).
    pub alpha: f64,
    /// Decayed Beta distribution `beta` parameter (`prior + weighted_failures`, `>= 0.5`).
    pub beta: f64,
    /// Total historical task invocations routed to this agent.
    pub total_invocations: u64,
    /// Consecutive failures since last success (triggers quarantine at threshold).
    pub consecutive_failures: u32,
    /// Exponentially weighted moving average of observed latency in milliseconds.
    pub ewma_latency_ms: f64,
    /// Sliding ring of recent latency observations (ms) for P95 estimation.
    latency_window: VecDeque<u64>,
    /// Circuit-breaker health status.
    pub status: PeerHealthStatus,
    /// Last heartbeat or outcome timestamp in epoch milliseconds.
    pub last_seen_ms: i64,
}

impl AgentReputationEntry {
    /// Posterior Beta expectation `E[theta] = alpha / (alpha + beta)` in `(0.0, 1.0)`.
    pub fn mean_trust(&self) -> f64 {
        (self.alpha / (self.alpha + self.beta).max(1e-9)).clamp(0.001, 0.999)
    }

    /// Posterior Beta variance `Var[theta] = alpha * beta / ((alpha + beta)^2 * (alpha + beta + 1))`.
    pub fn trust_variance(&self) -> f64 {
        let s = self.alpha + self.beta;
        (self.alpha * self.beta) / (s * s * (s + 1.0)).max(1e-12)
    }

    /// Empirical 95th-percentile latency (ms) over the sliding observation window.
    pub fn p95_latency_ms(&self) -> u64 {
        if self.latency_window.is_empty() {
            return self.ewma_latency_ms.round() as u64;
        }
        let mut sorted: Vec<u64> = self.latency_window.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        sorted[idx]
    }

    /// Fraction of `required_tags` satisfied by at least one advertised [`AgentSkill`].
    pub fn skill_match_ratio(&self, required_tags: &[String]) -> f64 {
        if required_tags.is_empty() {
            return 1.0;
        }
        let matched = required_tags
            .iter()
            .filter(|tag| self.skills.iter().any(|sk| sk.matches_tag(tag)))
            .count();
        matched as f64 / required_tags.len() as f64
    }
}

/// Configuration parameters for [`ReputationRouter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationRouterConfig {
    /// Uninformative Beta prior `alpha_0 = beta_0` seeded for newly registered agents.
    pub prior_strength: f64,
    /// Per-observation exponential forgetting factor in `(0.80, 1.0]` (`0.98` adapts rapidly to
    /// sudden agent regressions without losing long-term memory).
    pub forgetting_decay: f64,
    /// Consecutive failures that trip automatic `Quarantined` circuit breaking.
    pub quarantine_failure_threshold: u32,
    /// Quarantine cooldown duration in milliseconds before entering `Probation`.
    pub quarantine_cooldown_ms: i64,
    /// Reference latency ceiling (ms) normalizing the latency penalty term.
    pub target_latency_budget_ms: f64,
    /// Weight `[0.0, 0.5]` subtracted for slow P95 latency relative to `target_latency_budget_ms`.
    pub latency_penalty_weight: f64,
    /// Capacity of per-agent sliding latency window.
    pub latency_window_size: usize,
}

impl Default for ReputationRouterConfig {
    fn default() -> Self {
        Self {
            prior_strength: 2.0,
            forgetting_decay: 0.98,
            quarantine_failure_threshold: 3,
            quarantine_cooldown_ms: 30_000,
            target_latency_budget_ms: 2_000.0,
            latency_penalty_weight: 0.15,
            latency_window_size: 64,
        }
    }
}

/// Selected routing decision returned by [`ReputationRouter::select_route`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecision {
    /// Chosen peer agent ID.
    pub agent_id: AgentId,
    /// Optional A2A endpoint URL if registered from an [`AgentCard`].
    pub endpoint_url: Option<String>,
    /// Final routing utility score that won selection.
    pub routing_score: f64,
    /// Agent's posterior `mean_trust()` at selection time.
    pub posterior_trust: f64,
    /// Agent's P95 latency (ms) at selection time.
    pub p95_latency_ms: u64,
    /// Whether the chosen agent was routed as a `Probation` recovery probe.
    pub is_probation_probe: bool,
}

/// Reputation-aware capability router maintaining Beta trust posteriors, latency quantiles, and
/// circuit-breaker states across swarm agents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationRouter {
    config: ReputationRouterConfig,
    entries: BTreeMap<AgentId, AgentReputationEntry>,
    routing_seq: u64,
}

impl ReputationRouter {
    /// Creates a new [`ReputationRouter`].
    pub fn new(config: ReputationRouterConfig) -> Self {
        Self {
            config,
            entries: BTreeMap::new(),
            routing_seq: 0,
        }
    }

    /// Registers an agent directly from its [`AgentCard`].
    pub fn register_agent_card(
        &mut self,
        agent_id: impl Into<String>,
        card: &AgentCard,
        now_ms: i64,
    ) {
        self.register_skills(
            agent_id,
            Some(card.url.clone()),
            card.skills.clone(),
            now_ms,
        );
    }

    /// Registers (or updates skills/endpoint of) a peer agent while preserving accumulated trust.
    pub fn register_skills(
        &mut self,
        agent_id: impl Into<String>,
        endpoint_url: Option<String>,
        skills: Vec<AgentSkill>,
        now_ms: i64,
    ) {
        let id = agent_id.into();
        let prior = self.config.prior_strength.max(0.5);
        self.entries
            .entry(id.clone())
            .and_modify(|e| {
                e.skills = skills.clone();
                if endpoint_url.is_some() {
                    e.endpoint_url = endpoint_url.clone();
                }
                e.last_seen_ms = now_ms;
            })
            .or_insert_with(|| AgentReputationEntry {
                agent_id: id,
                endpoint_url,
                skills,
                alpha: prior,
                beta: prior,
                total_invocations: 0,
                consecutive_failures: 0,
                ewma_latency_ms: 100.0,
                latency_window: VecDeque::new(),
                status: PeerHealthStatus::Healthy,
                last_seen_ms: now_ms,
            });
    }

    /// Immutable access to an agent's [`AgentReputationEntry`].
    pub fn get_entry(&self, agent_id: &str) -> Option<&AgentReputationEntry> {
        self.entries.get(agent_id)
    }

    /// Records a task execution outcome (`succeeded`, `quality_weight` in `[0.0, 1.0]`, `latency_ms`)
    /// for `agent_id`, updating decayed Beta posteriors, P95 latency window, and circuit-breaker state.
    pub fn record_outcome(
        &mut self,
        agent_id: &str,
        succeeded: bool,
        quality_weight: f64,
        latency_ms: u64,
        now_ms: i64,
    ) -> A2aResult<()> {
        let entry = self.entries.get_mut(agent_id).ok_or_else(|| {
            A2aError::Governance(format!(
                "cannot record reputation outcome for unknown agent `{agent_id}`"
            ))
        })?;

        let decay = self.config.forgetting_decay.clamp(0.80, 1.0);
        entry.alpha = (entry.alpha * decay).max(0.5);
        entry.beta = (entry.beta * decay).max(0.5);
        entry.total_invocations = entry.total_invocations.saturating_add(1);
        entry.last_seen_ms = now_ms;

        while entry.latency_window.len() >= self.config.latency_window_size.max(8) {
            entry.latency_window.pop_front();
        }
        entry.latency_window.push_back(latency_ms);
        if entry.total_invocations == 1 {
            entry.ewma_latency_ms = latency_ms as f64;
        } else {
            entry.ewma_latency_ms = 0.75 * entry.ewma_latency_ms + 0.25 * latency_ms as f64;
        }

        let q = quality_weight.clamp(0.0, 1.0);
        if succeeded {
            entry.alpha += 0.4 + 0.6 * q;
            entry.beta += 0.6 * (1.0 - q);
            entry.consecutive_failures = 0;
            if matches!(entry.status, PeerHealthStatus::Probation | PeerHealthStatus::Quarantined { .. }) {
                entry.status = PeerHealthStatus::Healthy;
            }
        } else {
            entry.beta += 1.0;
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            let was_probation = entry.status == PeerHealthStatus::Probation;
            if was_probation || entry.consecutive_failures >= self.config.quarantine_failure_threshold.max(1) {
                let mult = if was_probation { 2_i64 } else { 1_i64 };
                entry.status = PeerHealthStatus::Quarantined {
                    quarantined_until_ms: now_ms
                        .saturating_add(self.config.quarantine_cooldown_ms.saturating_mul(mult)),
                    reason: format!(
                        "{} consecutive task failures",
                        entry.consecutive_failures
                    ),
                };
            }
        }
        Ok(())
    }

    /// Advances expired `Quarantined` peers into `Probation` at `now_ms`, then selects the optimal
    /// capable peer matching `required_tags` under `policy`.
    pub fn select_route(
        &mut self,
        required_tags: &[String],
        require_full_tag_match: bool,
        policy: CapabilityRoutingPolicy,
        now_ms: i64,
    ) -> A2aResult<RouteDecision> {
        self.routing_seq = self.routing_seq.wrapping_add(1);
        for entry in self.entries.values_mut() {
            if let PeerHealthStatus::Quarantined {
                quarantined_until_ms,
                ..
            } = entry.status
                && now_ms >= quarantined_until_ms
            {
                entry.status = PeerHealthStatus::Probation;
            }
        }

        let total_pulls: u64 = self
            .entries
            .values()
            .map(|e| e.total_invocations)
            .sum::<u64>()
            .max(1);

        let mut rng = SplitMix64::new(match policy {
            CapabilityRoutingPolicy::ThompsonSampling { seed } => {
                seed ^ self.routing_seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            }
            _ => self.routing_seq,
        });

        let mut best: Option<RouteDecision> = None;

        for entry in self.entries.values() {
            if matches!(entry.status, PeerHealthStatus::Quarantined { .. }) {
                continue;
            }
            let coverage = entry.skill_match_ratio(required_tags);
            if !required_tags.is_empty() {
                if require_full_tag_match && coverage < 1.0 - 1e-9 {
                    continue;
                }
                if coverage <= 0.0 {
                    continue;
                }
            }

            let p95 = entry.p95_latency_ms();
            let lat_norm =
                (p95 as f64 / self.config.target_latency_budget_ms.max(1.0)).clamp(0.0, 2.0);
            let lat_penalty = self.config.latency_penalty_weight * lat_norm;

            let trust_term = match policy {
                CapabilityRoutingPolicy::GreedyPosterior => entry.mean_trust(),
                CapabilityRoutingPolicy::Ucb1 { exploration_c } => {
                    let bonus = exploration_c
                        * (((total_pulls + 1) as f64).ln()
                            / (entry.total_invocations as f64 + 1.0))
                            .sqrt();
                    entry.mean_trust() + bonus
                }
                CapabilityRoutingPolicy::ThompsonSampling { .. } => {
                    rng.sample_beta(entry.alpha, entry.beta)
                }
            };

            let score = trust_term * (0.3 + 0.7 * coverage) - lat_penalty;
            let decision = RouteDecision {
                agent_id: entry.agent_id.clone(),
                endpoint_url: entry.endpoint_url.clone(),
                routing_score: score,
                posterior_trust: entry.mean_trust(),
                p95_latency_ms: p95,
                is_probation_probe: entry.status == PeerHealthStatus::Probation,
            };

            if best
                .as_ref()
                .is_none_or(|b| decision.routing_score > b.routing_score)
            {
                best = Some(decision);
            }
        }

        best.ok_or_else(|| {
            A2aError::Governance(format!(
                "no healthy/probation peer agent satisfies required capability tags {:?}",
                required_tags
            ))
        })
    }

    /// Exports all registered agents ordered descending by `mean_trust()`.
    pub fn leaderboard(&self) -> Vec<&AgentReputationEntry> {
        let mut list: Vec<&AgentReputationEntry> = self.entries.values().collect();
        list.sort_by(|a, b| {
            b.mean_trust()
                .partial_cmp(&a.mean_trust())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.agent_id.cmp(&b.agent_id))
        });
        list
    }
}

/// Pure safe 64-bit `SplitMix64` + Marsaglia-Tsang Gamma/Beta sampler for deterministic Thompson Sampling.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Open interval `(0.0, 1.0)` uniform `f64`.
    fn next_f64_open(&mut self) -> f64 {
        let u = (self.next_u64() >> 11) as f64 * (1.0 / ((1_u64 << 53) as f64));
        u.clamp(1e-12, 1.0 - 1e-12)
    }

    /// Box-Muller standard normal `N(0, 1)` variate.
    fn next_standard_normal(&mut self) -> f64 {
        let u1 = self.next_f64_open();
        let u2 = self.next_f64_open();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }

    /// Marsaglia & Tsang (2000) `Gamma(shape, 1.0)` sampler handling all `shape > 0`.
    fn sample_gamma(&mut self, shape: f64) -> f64 {
        let k = shape.max(0.05);
        if k < 1.0 {
            let u = self.next_f64_open();
            return self.sample_gamma(k + 1.0) * u.powf(1.0 / k);
        }
        let d = k - (1.0 / 3.0);
        let c = 1.0 / (9.0 * d).sqrt();
        for _ in 0..64 {
            let x = self.next_standard_normal();
            let v_root = 1.0 + c * x;
            if v_root <= 0.0 {
                continue;
            }
            let v = v_root * v_root * v_root;
            let u = self.next_f64_open();
            if u < 1.0 - 0.0331 * (x * x) * (x * x) {
                return (d * v).max(1e-12);
            }
            if u.ln() < 0.5 * x * x + d * (1.0 - v + v.ln()) {
                return (d * v).max(1e-12);
            }
        }
        k
    }

    /// Draws `Beta(alpha, beta)` via `X / (X + Y)` where `X ~ Gamma(alpha, 1)` and `Y ~ Gamma(beta, 1)`.
    fn sample_beta(&mut self, alpha: f64, beta: f64) -> f64 {
        let x = self.sample_gamma(alpha);
        let y = self.sample_gamma(beta);
        (x / (x + y).max(1e-12)).clamp(0.001, 0.999)
    }
}
