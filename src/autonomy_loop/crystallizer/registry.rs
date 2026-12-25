use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::sandbox_gate::PromotionVerdict;
use crate::autonomy_loop::crystallizer::synthesizer::SynthesizedSkillArtifact;
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Operational lifecycle status of a skill version inside `CurriculumRegistry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillLifecycleState {
    Active,
    Quarantined,
    Deprecated,
    Superseded,
}

impl fmt::Display for SkillLifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Active => "active",
            Self::Quarantined => "quarantined",
            Self::Deprecated => "deprecated",
            Self::Superseded => "superseded",
        };
        f.write_str(label)
    }
}

/// Versioned skill entry promoted into the Voyager `CurriculumRegistry`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisteredSkillVersion {
    pub skill_name: String,
    pub version: String,
    pub state: SkillLifecycleState,
    pub curriculum_tier: usize,
    pub artifact: SynthesizedSkillArtifact,
    pub promotion_verdict: PromotionVerdict,
    pub promoted_at_ms: u64,
    pub deprecation_reason: Option<String>,
}

/// Ranked retrieval match returned when querying `CurriculumRegistry` for applicable skills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillRetrievalHit {
    pub skill_name: String,
    pub version: String,
    pub curriculum_tier: usize,
    pub relevance_score: f64,
    pub preconditions_satisfied: bool,
}

/// Versioned Voyager Skill Library & Compositional Curriculum DAG managing atomic promotion,
/// rollback, hierarchical skill composition, and TF-IDF semantic skill retrieval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CurriculumRegistry {
    /// `versions_by_skill[skill_name]` stores chronologically promoted versions.
    versions_by_skill: BTreeMap<String, Vec<RegisteredSkillVersion>>,
    /// `active_version[skill_name]` points to the currently active version string, if any.
    active_version: BTreeMap<String, String>,
    /// `dependents[prereq]` lists higher-order skills that compose `prereq`.
    dependents: BTreeMap<String, BTreeSet<String>>,
    /// `prerequisites[skill]` lists lower-order skills composed by `skill`.
    prerequisites: BTreeMap<String, BTreeSet<String>>,
    /// Token -> set of skill names containing that term for TF-IDF lookup.
    inverted_index: BTreeMap<String, BTreeSet<String>>,
}

impl CurriculumRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_skill_count(&self) -> usize {
        self.active_version.len()
    }

    pub fn total_skill_families(&self) -> usize {
        self.versions_by_skill.len()
    }

    pub fn get_active(&self, skill_name: &str) -> Option<&RegisteredSkillVersion> {
        let ver = self.active_version.get(skill_name)?;
        self.get_version(skill_name, ver)
    }

    pub fn get_version(&self, skill_name: &str, version: &str) -> Option<&RegisteredSkillVersion> {
        self.versions_by_skill
            .get(skill_name)?
            .iter()
            .find(|v| v.version == version)
    }

    pub fn all_versions(&self, skill_name: &str) -> &[RegisteredSkillVersion] {
        self.versions_by_skill
            .get(skill_name)
            .map_or(&[], Vec::as_slice)
    }

    /// Atomically promotes a sandbox-approved `SynthesizedSkillArtifact` into the registry,
    /// validating prerequisite skill existence, compositional DAG acyclicity, and superseding any prior active version.
    pub fn promote_verified_skill(
        &mut self,
        artifact: SynthesizedSkillArtifact,
        verdict: PromotionVerdict,
        now_ms: u64,
    ) -> AutonomyResult<RegisteredSkillVersion> {
        let skill_name = artifact.frontmatter.name.clone();
        let version = artifact.frontmatter.version.clone();

        if !verdict.promoted_approved {
            return Err(AutonomyError::ContractFailed {
                target: skill_name,
                details: "cannot promote skill without an approved SandboxGate PromotionVerdict"
                    .to_string(),
            });
        }

        if self.get_version(&skill_name, &version).is_some() {
            return Err(AutonomyError::InvalidDomain(format!(
                "skill `{skill_name}` version `{version}` is already registered"
            )));
        }

        // Validate compositional curriculum DAG dependencies & compute curriculum tier!
        let mut max_prereq_tier = 0usize;
        let mut prereq_set = BTreeSet::new();
        for prereq in &artifact.frontmatter.prerequisite_skills {
            if prereq == &skill_name || self.can_reach_dependent(&skill_name, prereq) {
                return Err(AutonomyError::DagCycleDetected {
                    node: skill_name.clone(),
                });
            }
            let active_prereq = self.get_active(prereq).ok_or_else(|| {
                AutonomyError::InvalidDomain(format!(
                    "skill `{skill_name}` requires active prerequisite skill `{prereq}`"
                ))
            })?;
            max_prereq_tier = max_prereq_tier.max(active_prereq.curriculum_tier + 1);
            prereq_set.insert(prereq.clone());
        }

        // Mark any previously active version as Superseded.
        if let Some(versions) = self.versions_by_skill.get_mut(&skill_name) {
            for existing in versions.iter_mut() {
                if existing.state == SkillLifecycleState::Active {
                    existing.state = SkillLifecycleState::Superseded;
                }
            }
        }

        // Update curriculum dependency edges.
        if let Some(old_prereqs) = self.prerequisites.get(&skill_name).cloned() {
            for old_p in old_prereqs {
                if let Some(deps) = self.dependents.get_mut(&old_p) {
                    deps.remove(&skill_name);
                }
            }
        }
        for p in &prereq_set {
            self.dependents
                .entry(p.clone())
                .or_default()
                .insert(skill_name.clone());
        }
        self.prerequisites.insert(skill_name.clone(), prereq_set);

        let entry = RegisteredSkillVersion {
            skill_name: skill_name.clone(),
            version: version.clone(),
            state: SkillLifecycleState::Active,
            curriculum_tier: max_prereq_tier,
            artifact,
            promotion_verdict: verdict,
            promoted_at_ms: now_ms,
            deprecation_reason: None,
        };

        self.index_skill_terms(&entry);
        self.versions_by_skill
            .entry(skill_name.clone())
            .or_default()
            .push(entry.clone());
        self.active_version.insert(skill_name, version);

        Ok(entry)
    }

    /// Quarantines or deprecates the currently active version of `skill_name` upon severe drift.
    pub fn quarantine_or_deprecate(
        &mut self,
        skill_name: &str,
        target_state: SkillLifecycleState,
        reason: impl Into<String>,
    ) -> AutonomyResult<()> {
        let Some(active_ver) = self.active_version.remove(skill_name) else {
            return Err(AutonomyError::NodeNotFound(skill_name.to_string()));
        };
        if let Some(versions) = self.versions_by_skill.get_mut(skill_name)
            && let Some(entry) = versions.iter_mut().find(|v| v.version == active_ver)
        {
            entry.state = target_state;
            entry.deprecation_reason = Some(reason.into());
        }
        Ok(())
    }

    /// Rolls back `skill_name` to the most recent prior `Superseded` version, if one exists.
    pub fn rollback_to_previous(&mut self, skill_name: &str) -> AutonomyResult<Option<String>> {
        let Some(versions) = self.versions_by_skill.get_mut(skill_name) else {
            return Err(AutonomyError::NodeNotFound(skill_name.to_string()));
        };

        if let Some(cur_ver) = self.active_version.remove(skill_name)
            && let Some(cur_entry) = versions.iter_mut().find(|v| v.version == cur_ver)
        {
            cur_entry.state = SkillLifecycleState::Quarantined;
            cur_entry.deprecation_reason = Some("rolled back to previous version".to_string());
        }

        if let Some(prev_entry) = versions
            .iter_mut()
            .rev()
            .find(|v| v.state == SkillLifecycleState::Superseded)
        {
            prev_entry.state = SkillLifecycleState::Active;
            let ver = prev_entry.version.clone();
            self.active_version.insert(skill_name.to_string(), ver.clone());
            Ok(Some(ver))
        } else {
            Ok(None)
        }
    }

    /// Retrieves up to `top_k` active skills matching `goal_query` and `current_state_tags`
    /// using TF-IDF lexical relevance + precondition satisfaction + higher-tier compositional bonus.
    pub fn retrieve_skills(
        &self,
        goal_query: &str,
        current_state_tags: &BTreeSet<String>,
        top_k: usize,
    ) -> Vec<SkillRetrievalHit> {
        if top_k == 0 || self.active_version.is_empty() {
            return Vec::new();
        }
        let query_tokens = tokenize_terms(goal_query);
        let total_docs = (self.versions_by_skill.len().max(1)) as f64;
        let mut hits = Vec::new();

        for skill_name in self.active_version.keys() {
            let Some(active) = self.get_active(skill_name) else {
                continue;
            };
            let doc_tokens = Self::extract_skill_tokens(active);
            let mut tfidf_sum = 0.0;

            for qt in &query_tokens {
                if doc_tokens.contains(qt) {
                    let df = self
                        .inverted_index
                        .get(qt)
                        .map_or(1, BTreeSet::len) as f64;
                    let idf = ((total_docs + 1.0) / (df + 0.5)).ln() + 1.0;
                    tfidf_sum += idf;
                }
            }

            let preconditions_satisfied = active
                .artifact
                .workflow
                .required_pre_tags
                .iter()
                .all(|t| current_state_tags.contains(t));

            if tfidf_sum <= 1e-9 && !preconditions_satisfied {
                continue;
            }

            let pre_bonus = if preconditions_satisfied { 0.75 } else { 0.0 };
            let tier_bonus = (active.curriculum_tier as f64) * 0.20;
            let step_comp_bonus = (active.artifact.workflow.steps.len() as f64) * 0.10;
            let score = tfidf_sum + pre_bonus + tier_bonus + step_comp_bonus;

            hits.push(SkillRetrievalHit {
                skill_name: active.skill_name.clone(),
                version: active.version.clone(),
                curriculum_tier: active.curriculum_tier,
                relevance_score: score,
                preconditions_satisfied,
            });
        }

        hits.sort_by(|a, b| {
            b.preconditions_satisfied
                .cmp(&a.preconditions_satisfied)
                .then_with(|| {
                    b.relevance_score
                        .partial_cmp(&a.relevance_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.skill_name.cmp(&b.skill_name))
        });
        hits.truncate(top_k);
        hits
    }

    fn can_reach_dependent(&self, from_prereq: &str, target: &str) -> bool {
        if from_prereq == target {
            return true;
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(from_prereq);
        visited.insert(from_prereq);

        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = self.dependents.get(cur) {
                for nxt in deps {
                    if nxt == target {
                        return true;
                    }
                    if visited.insert(nxt.as_str()) {
                        queue.push_back(nxt.as_str());
                    }
                }
            }
        }
        false
    }

    fn index_skill_terms(&mut self, entry: &RegisteredSkillVersion) {
        for tok in Self::extract_skill_tokens(entry) {
            self.inverted_index
                .entry(tok)
                .or_default()
                .insert(entry.skill_name.clone());
        }
    }

    fn extract_skill_tokens(entry: &RegisteredSkillVersion) -> BTreeSet<String> {
        let mut tokens = tokenize_terms(&entry.skill_name);
        tokens.extend(tokenize_terms(&entry.artifact.frontmatter.category));
        tokens.extend(tokenize_terms(&entry.artifact.frontmatter.description));
        for step in &entry.artifact.workflow.steps {
            tokens.extend(tokenize_terms(&step.tool_name));
            tokens.extend(tokenize_terms(&step.action_verb));
        }
        tokens
    }
}

fn tokenize_terms(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| w.len() >= 2)
        .collect()
}
