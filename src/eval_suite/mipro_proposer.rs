use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::eval_suite::dspy_signature::{PromptExample, PromptSignature};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionMutationKind {
    StepByStepDecomposition,
    FormatConstraintTightening,
    GroundedVerificationGuard,
    ConciseTokenPruning,
    EdgeCaseChecklist,
    OproTrajectorySynthesis,
}

impl InstructionMutationKind {
    pub fn all() -> [Self; 6] {
        [
            Self::StepByStepDecomposition,
            Self::FormatConstraintTightening,
            Self::GroundedVerificationGuard,
            Self::ConciseTokenPruning,
            Self::EdgeCaseChecklist,
            Self::OproTrajectorySynthesis,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetProfile {
    pub example_count: usize,
    pub avg_input_chars: f64,
    pub avg_label_chars: f64,
    pub numeric_label_ratio: f64,
    pub json_label_ratio: f64,
    pub domain_keywords: Vec<String>,
}

impl DatasetProfile {
    pub fn analyze(examples: &[PromptExample]) -> Self {
        if examples.is_empty() {
            return Self {
                example_count: 0,
                avg_input_chars: 0.0,
                avg_label_chars: 0.0,
                numeric_label_ratio: 0.0,
                json_label_ratio: 0.0,
                domain_keywords: Vec::new(),
            };
        }

        let mut in_chars = 0usize;
        let mut out_chars = 0usize;
        let mut num_labels = 0usize;
        let mut json_labels = 0usize;
        let mut total_labels = 0usize;
        let mut term_freq: BTreeMap<String, usize> = BTreeMap::new();

        for ex in examples {
            for val in ex.inputs.values() {
                in_chars += val.len();
                accumulate_keywords(val, &mut term_freq);
            }
            for val in ex.labels.values() {
                out_chars += val.len();
                total_labels += 1;
                let trimmed = val.trim();
                if trimmed.chars().any(|c| c.is_ascii_digit()) {
                    num_labels += 1;
                }
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    json_labels += 1;
                }
                accumulate_keywords(val, &mut term_freq);
            }
        }

        let mut sorted_terms: Vec<(String, usize)> = term_freq.into_iter().collect();
        sorted_terms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let domain_keywords = sorted_terms
            .into_iter()
            .take(8)
            .map(|(k, _)| k)
            .collect();

        let n = examples.len() as f64;
        let l_denom = total_labels.max(1) as f64;
        Self {
            example_count: examples.len(),
            avg_input_chars: in_chars as f64 / n,
            avg_label_chars: out_chars as f64 / n,
            numeric_label_ratio: num_labels as f64 / l_denom,
            json_label_ratio: json_labels as f64 / l_denom,
            domain_keywords,
        }
    }
}

fn accumulate_keywords(text: &str, tf: &mut BTreeMap<String, usize>) {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "your", "have", "will",
        "are", "was", "were", "what", "when", "where", "which", "please", "about",
    ];
    for tok in text
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|s| s.len() >= 4 && !STOP.contains(&s.as_str()))
    {
        *tf.entry(tok).or_insert(0) += 1;
    }
}

/// Score-ordered OPRO meta-optimization history entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredInstructionRecord {
    pub instruction: String,
    pub validation_score: f64,
    pub avg_tokens: f64,
    pub dominant_failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionCandidate {
    pub candidate_id: String,
    pub mutation: InstructionMutationKind,
    pub instruction_text: String,
    pub rationale: String,
}

/// MIPROv2 / OPRO-inspired instruction candidate proposer combining dataset profiling, failure diagnostics, and score-ordered trajectory history.
#[derive(Debug, Clone, Default)]
pub struct MiproInstructionProposer {
    history: Vec<ScoredInstructionRecord>,
}

impl MiproInstructionProposer {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
        }
    }

    pub fn record_evaluated(&mut self, record: ScoredInstructionRecord) {
        self.history.push(record);
        // OPRO canonical ascending order: lowest-scoring instructions first, highest-scoring last.
        self.history.sort_by(|a, b| {
            a.validation_score
                .total_cmp(&b.validation_score)
                .then_with(|| b.avg_tokens.total_cmp(&a.avg_tokens))
        });
    }

    pub fn opro_history(&self) -> &[ScoredInstructionRecord] {
        &self.history
    }

    /// Renders an OPRO meta-prompt summarizing ascending `(instruction, score)` pairs and failure modes for external or rule-based refinement.
    pub fn render_opro_meta_prompt(
        &self,
        signature: &PromptSignature,
        profile: &DatasetProfile,
    ) -> String {
        let mut meta = String::new();
        meta.push_str(&format!(
            "Optimize task instructions for signature `{}` (inputs: {:?} -> outputs: {:?}).\n",
            signature.name,
            signature.inputs.iter().map(|f| &f.name).collect::<Vec<_>>(),
            signature.outputs.iter().map(|f| &f.name).collect::<Vec<_>>(),
        ));
        meta.push_str(&format!(
            "Dataset profile: {} examples, domain terms {:?}, numeric_ratio={:.2}, json_ratio={:.2}.\n\n",
            profile.example_count,
            profile.domain_keywords,
            profile.numeric_label_ratio,
            profile.json_label_ratio,
        ));
        meta.push_str("Previous instructions sorted from lowest to highest validation score:\n");
        for rec in self.history.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
            meta.push_str(&format!(
                "- [score={:.3}, tokens={:.0}] {:?} (failure_hint={:?})\n",
                rec.validation_score,
                rec.avg_tokens,
                rec.instruction,
                rec.dominant_failure_reason
            ));
        }
        meta.push_str("\nPropose a higher-scoring, unambiguous instruction addressing observed failure hints.");
        meta
    }

    /// Generates `max_candidates` diverse instruction proposals tailored to `signature`, `profile`, and observed failure reasons.
    pub fn propose_candidates(
        &self,
        signature: &PromptSignature,
        profile: &DatasetProfile,
        failure_reasons: &[String],
        max_candidates: usize,
    ) -> Vec<InstructionCandidate> {
        let base = self
            .history
            .last()
            .map(|r| r.instruction.as_str())
            .unwrap_or(&signature.instructions)
            .trim();

        let out_fields: Vec<&str> = signature.outputs.iter().map(|f| f.name.as_str()).collect();
        let domain_clause = if profile.domain_keywords.is_empty() {
            String::new()
        } else {
            format!(
                " Pay close attention to domain concepts ({}).",
                profile.domain_keywords.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
            )
        };

        let failure_focus = diagnose_failure_remedy(failure_reasons, profile);
        let mut candidates = Vec::new();
        let mut seen_texts = BTreeSet::new();

        for (idx, kind) in InstructionMutationKind::all().into_iter().enumerate() {
            if candidates.len() >= max_candidates.max(1) {
                break;
            }
            let (text, rationale) = match kind {
                InstructionMutationKind::StepByStepDecomposition => (
                    format!(
                        "{base}{domain_clause} Decompose the problem into atomic verification steps before populating {}.",
                        out_fields.join(", ")
                    ),
                    "Encourages explicit multi-hop decomposition prior to committing output fields".to_string(),
                ),
                InstructionMutationKind::FormatConstraintTightening => (
                    format!(
                        "{base} Emit every required field ({}) cleanly without conversational filler or markdown wrappers. {failure_focus}",
                        out_fields.join(", ")
                    ),
                    "Tightens output schema fidelity and suppresses extraneous prose".to_string(),
                ),
                InstructionMutationKind::GroundedVerificationGuard => (
                    format!(
                        "{base} Ground every factual statement, identifier, and number strictly in the supplied input fields; never extrapolate unsupported facts.{domain_clause}"
                    ),
                    "Reduces hallucinated numbers and ungrounded claims".to_string(),
                ),
                InstructionMutationKind::ConciseTokenPruning => {
                    let core = base.lines().next().unwrap_or(base).trim();
                    (
                        format!(
                            "{core} Answer directly and concisely in `{}` using minimal tokens while preserving exact factual precision.",
                            out_fields.last().copied().unwrap_or("answer")
                        ),
                        "Minimizes latency and completion token cost for Pareto efficiency".to_string(),
                    )
                }
                InstructionMutationKind::EdgeCaseChecklist => (
                    format!(
                        "{base} Before finalizing, double-check: (1) units and numeric precision, (2) negation or boundary conditions, and (3) exact field completeness. {failure_focus}"
                    ),
                    "Adds self-verification checklist targeting edge-case regressions".to_string(),
                ),
                InstructionMutationKind::OproTrajectorySynthesis => {
                    let top_two: Vec<&str> = self
                        .history
                        .iter()
                        .rev()
                        .take(2)
                        .map(|r| r.instruction.as_str())
                        .collect();
                    let synthesized = if top_two.len() == 2 {
                        format!(
                            "{} Furthermore: {}",
                            top_two[0].trim(),
                            failure_focus
                        )
                    } else {
                        format!("{base} {failure_focus}{domain_clause}")
                    };
                    (
                        synthesized,
                        "Recombines top-performing OPRO trajectory anchor with targeted failure remedy".to_string(),
                    )
                }
            };

            let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if seen_texts.insert(normalized.clone()) {
                candidates.push(InstructionCandidate {
                    candidate_id: format!("inst-cand-{idx:02}"),
                    mutation: kind,
                    instruction_text: normalized,
                    rationale,
                });
            }
        }

        candidates
    }
}

fn diagnose_failure_remedy(failures: &[String], profile: &DatasetProfile) -> String {
    let joined = failures.join(" ").to_lowercase();
    if joined.contains("json") || joined.contains("schema") || profile.json_label_ratio > 0.5 {
        "Ensure output conforms strictly to valid JSON syntax and required keys.".to_string()
    } else if joined.contains("numeric") || joined.contains("number") || profile.numeric_label_ratio > 0.5 {
        "Verify arithmetic calculations and report exact unrounded numeric values.".to_string()
    } else if joined.contains("ungrounded") || joined.contains("unsupported") {
        "Cite only literals and numbers explicitly present in the context.".to_string()
    } else {
        "Match the exact granularity and terminology requested by the question.".to_string()
    }
}
