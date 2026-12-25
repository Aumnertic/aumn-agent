use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::parameterizer::{
    SkillParamType, StepArgBinding,
};
use crate::autonomy_loop::crystallizer::pattern_miner::{MinedWorkflowMotif, MotifInstance};
use crate::autonomy_loop::crystallizer::synthesizer::{
    SkillMarkdownSynthesizer, SynthesizedSkillArtifact,
};

/// Severity of a static security or structural issue discovered during sandbox gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Warning,
    BlockingError,
}

/// Security, hygiene, or contract defect detected by `SkillSandboxGate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityFinding {
    pub code: String,
    pub severity: FindingSeverity,
    pub detail: String,
}

/// Outcome of replaying a historical `MotifInstance` against the parameterized `SynthesizedSkillArtifact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCheckResult {
    pub episode_id: String,
    pub passed: bool,
    pub steps_verified: usize,
    pub postconditions_verified: bool,
    pub failure_reason: Option<String>,
}

/// Comprehensive verification gate report determining whether a candidate skill may be promoted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionVerdict {
    pub skill_name: String,
    pub version: String,
    pub promoted_approved: bool,
    pub markdown_roundtrip_ok: bool,
    pub positive_replays: Vec<ReplayCheckResult>,
    pub negative_boundary_cases_passed: usize,
    pub negative_boundary_cases_total: usize,
    pub security_findings: Vec<SecurityFinding>,
}

/// Policy thresholds enforced by the automated `SkillSandboxGate` before registry promotion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxGateConfig {
    pub require_100_pct_replay_pass: bool,
    pub require_negative_boundary_rejection: bool,
    pub banned_secret_prefixes: Vec<String>,
    pub banned_command_substrings: Vec<String>,
}

impl Default for SandboxGateConfig {
    fn default() -> Self {
        Self {
            require_100_pct_replay_pass: true,
            require_negative_boundary_rejection: true,
            banned_secret_prefixes: vec![
                "ghp_".to_string(),
                "github_pat_".to_string(),
                "sk-".to_string(),
                "AKIA".to_string(),
                "/opt/antigravity/tokens".to_string(),
            ],
            banned_command_substrings: vec![
                "rm -rf /".to_string(),
                "chmod 777 /".to_string(),
                "mkfs.".to_string(),
                ":(){:|:&};:".to_string(),
            ],
        }
    }
}

/// Automated Sandbox Verification Gate auditing `SKILL.md` syntax, static security rules,
/// historical positive episode replay fidelity, and negative boundary input rejection.
#[derive(Debug, Clone)]
pub struct SkillSandboxGate {
    pub config: SandboxGateConfig,
    synthesizer: SkillMarkdownSynthesizer,
}

impl Default for SkillSandboxGate {
    fn default() -> Self {
        Self::new(SandboxGateConfig::default())
    }
}

impl SkillSandboxGate {
    pub fn new(config: SandboxGateConfig) -> Self {
        Self {
            config,
            synthesizer: SkillMarkdownSynthesizer::default(),
        }
    }

    /// Runs the full verification suite against `artifact` and its originating `motif`.
    pub fn verify_candidate(
        &self,
        artifact: &SynthesizedSkillArtifact,
        motif: &MinedWorkflowMotif,
    ) -> PromotionVerdict {
        let mut security_findings = self.audit_static_security(artifact);

        // 1. Round-trip SKILL.md parse check.
        let markdown_roundtrip_ok =
            match SkillMarkdownSynthesizer::parse_skill_markdown(&artifact.skill_markdown) {
                Ok(parsed) => {
                    let eq = parsed.frontmatter == artifact.frontmatter
                        && parsed.workflow.steps == artifact.workflow.steps;
                    if !eq {
                        security_findings.push(SecurityFinding {
                            code: "ROUNDTRIP_DRIFT".to_string(),
                            severity: FindingSeverity::BlockingError,
                            detail: "parsed SKILL.md diverged from synthesized workflow".to_string(),
                        });
                    }
                    eq
                }
                Err(err) => {
                    security_findings.push(SecurityFinding {
                        code: "MARKDOWN_PARSE_ERROR".to_string(),
                        severity: FindingSeverity::BlockingError,
                        detail: err.to_string(),
                    });
                    false
                }
            };

        // 2. Positive replay checks across all concrete instances of `motif`.
        let mut positive_replays = Vec::with_capacity(motif.instances.len());
        for inst in &motif.instances {
            positive_replays.push(self.replay_instance(artifact, inst));
        }
        let all_replays_ok = !positive_replays.is_empty()
            && positive_replays.iter().all(|r| r.passed && r.postconditions_verified);

        // 3. Negative boundary fuzzing checks (missing required args, malformed types, injection vectors).
        let (neg_passed, neg_total) = self.run_negative_boundary_suite(artifact);
        let neg_ok = !self.config.require_negative_boundary_rejection || (neg_passed == neg_total);

        let has_blocking_security = security_findings
            .iter()
            .any(|f| f.severity == FindingSeverity::BlockingError);

        let replay_gate_ok = if self.config.require_100_pct_replay_pass {
            all_replays_ok
        } else {
            positive_replays.iter().any(|r| r.passed)
        };

        let promoted_approved =
            markdown_roundtrip_ok && !has_blocking_security && replay_gate_ok && neg_ok;

        PromotionVerdict {
            skill_name: artifact.frontmatter.name.clone(),
            version: artifact.frontmatter.version.clone(),
            promoted_approved,
            markdown_roundtrip_ok,
            positive_replays,
            negative_boundary_cases_passed: neg_passed,
            negative_boundary_cases_total: neg_total,
            security_findings,
        }
    }

    fn audit_static_security(&self, artifact: &SynthesizedSkillArtifact) -> Vec<SecurityFinding> {
        let mut findings = Vec::new();
        if artifact.workflow.steps.is_empty() {
            findings.push(SecurityFinding {
                code: "EMPTY_WORKFLOW".to_string(),
                severity: FindingSeverity::BlockingError,
                detail: "skill workflow contains zero executable steps".to_string(),
            });
        }

        for step in &artifact.workflow.steps {
            for (arg_k, binding) in &step.arg_bindings {
                if let StepArgBinding::Constant { value } = binding {
                    for secret_prefix in &self.config.banned_secret_prefixes {
                        if value.contains(secret_prefix) {
                            findings.push(SecurityFinding {
                                code: "HARDCODED_SECRET_OR_TOKEN_PATH".to_string(),
                                severity: FindingSeverity::BlockingError,
                                detail: format!(
                                    "step {} arg `{arg_k}` embeds sensitive token/path matching `{secret_prefix}`",
                                    step.step_index
                                ),
                            });
                        }
                    }
                    for banned_cmd in &self.config.banned_command_substrings {
                        if value.contains(banned_cmd) {
                            findings.push(SecurityFinding {
                                code: "DESTRUCTIVE_CONSTANT_PAYLOAD".to_string(),
                                severity: FindingSeverity::BlockingError,
                                detail: format!(
                                    "step {} arg `{arg_k}` embeds banned destructive sequence `{banned_cmd}`",
                                    step.step_index
                                ),
                            });
                        }
                    }
                    if value.contains("../") || value.starts_with("/etc/") {
                        findings.push(SecurityFinding {
                            code: "UNSAFE_CONSTANT_PATH".to_string(),
                            severity: FindingSeverity::BlockingError,
                            detail: format!(
                                "step {} arg `{arg_k}` references unsafe path `{value}`",
                                step.step_index
                            ),
                        });
                    }
                }
            }
        }

        if artifact.workflow.guaranteed_post_tags.is_empty() {
            findings.push(SecurityFinding {
                code: "ADVISORY_NO_POSTCONDITION_TAGS".to_string(),
                severity: FindingSeverity::Warning,
                detail: "skill has no shared postcondition state tags across episodes".to_string(),
            });
        }

        findings
    }

    fn replay_instance(
        &self,
        artifact: &SynthesizedSkillArtifact,
        inst: &MotifInstance,
    ) -> ReplayCheckResult {
        // Extract caller_inputs from the concrete argument values at each parameter's first bound location.
        let mut caller_inputs = BTreeMap::new();
        for param in &artifact.workflow.parameters {
            if let Some(&(step_idx, ref arg_key)) = param.bound_locations.first()
                && let Some(val) = inst
                    .steps
                    .get(step_idx)
                    .and_then(|s| s.arguments.get(arg_key))
            {
                caller_inputs.insert(param.name.clone(), val.clone());
            }
        }

        // Collect simulated outputs emitted by each step in this historical episode.
        let mut step_outputs = BTreeMap::new();
        let mut final_tags: BTreeSet<String> = BTreeSet::new();
        for (idx, s) in inst.steps.iter().enumerate() {
            for (ok, ov) in &s.output_bindings {
                step_outputs.insert((idx, ok.clone()), ov.clone());
            }
            if idx + 1 == inst.steps.len() {
                final_tags = s.post_state_tags.clone();
            }
        }

        let calls = match self.synthesizer.bind_and_instantiate(
            &artifact.workflow,
            &caller_inputs,
            &step_outputs,
        ) {
            Ok(c) => c,
            Err(err) => {
                return ReplayCheckResult {
                    episode_id: inst.episode_id.clone(),
                    passed: false,
                    steps_verified: 0,
                    postconditions_verified: false,
                    failure_reason: Some(format!("instantiation error: {err}")),
                };
            }
        };

        if calls.len() != inst.steps.len() {
            return ReplayCheckResult {
                episode_id: inst.episode_id.clone(),
                passed: false,
                steps_verified: 0,
                postconditions_verified: false,
                failure_reason: Some("step count mismatch during replay".to_string()),
            };
        }

        for (call, orig) in calls.iter().zip(&inst.steps) {
            if call.tool_name != orig.tool_name
                || call.action_verb != orig.action_verb
                || call.resolved_args != orig.arguments
            {
                return ReplayCheckResult {
                    episode_id: inst.episode_id.clone(),
                    passed: false,
                    steps_verified: call.step_index,
                    postconditions_verified: false,
                    failure_reason: Some(format!(
                        "replay argument mismatch at step {}",
                        call.step_index
                    )),
                };
            }
        }

        let postconditions_verified = artifact
            .workflow
            .guaranteed_post_tags
            .iter()
            .all(|tag| final_tags.contains(tag));

        ReplayCheckResult {
            episode_id: inst.episode_id.clone(),
            passed: postconditions_verified,
            steps_verified: calls.len(),
            postconditions_verified,
            failure_reason: if postconditions_verified {
                None
            } else {
                Some("guaranteed postcondition tags missing in replay".to_string())
            },
        }
    }

    fn run_negative_boundary_suite(&self, artifact: &SynthesizedSkillArtifact) -> (usize, usize) {
        if artifact.workflow.parameters.is_empty() {
            return (1, 1);
        }

        let mut baseline_valid = BTreeMap::new();
        for p in &artifact.workflow.parameters {
            let sample = p
                .example_values
                .first()
                .cloned()
                .unwrap_or_else(|| "sample".to_string());
            baseline_valid.insert(p.name.clone(), sample);
        }
        let dummy_outputs = BTreeMap::new();

        let mut passed = 0usize;
        let mut total = 0usize;

        // Case 1: Missing each required parameter MUST fail binding.
        for p in &artifact.workflow.parameters {
            if p.required {
                total += 1;
                let mut missing = baseline_valid.clone();
                missing.remove(&p.name);
                if self
                    .synthesizer
                    .bind_and_instantiate(&artifact.workflow, &missing, &dummy_outputs)
                    .is_err()
                {
                    passed += 1;
                }
            }

            // Case 2: Type / injection violation per parameter type MUST be rejected!
            let adversarial_input = match &p.param_type {
                SkillParamType::Boolean => "not_a_bool",
                SkillParamType::Integer => "12abc",
                SkillParamType::FilePath => "../../etc/passwd",
                SkillParamType::Url => "javascript:alert(1)",
                SkillParamType::Identifier => "bad; rm -rf /",
                SkillParamType::EnumStrings(_) => "__invalid_enum_variant__",
                SkillParamType::FreeText => "bad $(whoami)",
            };
            total += 1;
            if self
                .synthesizer
                .validate_parameter_value(&artifact.frontmatter.name, p, adversarial_input)
                .is_err()
            {
                passed += 1;
            }
        }

        (passed, total)
    }
}
