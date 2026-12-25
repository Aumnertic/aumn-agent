use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalDiagnostic, EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::spec::{BenchmarkTask, EvalSuiteSpec, TemplateEngine};

/// Combinatorial sampling strategy across matrix dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatrixSamplingMode {
    /// Full Cartesian product across all axes filtered by constraints.
    #[default]
    Cartesian,
    /// Greedy 2-way (all-pairs) covering array covering every valid pair of axis values.
    Pairwise,
}

/// One axis of variation in a parameterized evaluation matrix (e.g., `model`, `temperature`, `prompt_style`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixAxisSpec {
    pub name: String,
    pub values: Vec<String>,
}

impl MatrixAxisSpec {
    pub fn new(name: impl Into<String>, values: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            name: name.into(),
            values: values.into_iter().map(Into::into).collect(),
        }
    }
}

/// Declarative constraint pruning invalid or redundant combinations during matrix expansion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatrixConstraint {
    /// Drop any combination matching all key-value pairs in `when_all`.
    ExcludeWhen {
        when_all: BTreeMap<String, String>,
    },
    /// When `if_all` matches, require `then_all` to also match.
    RequireImplication {
        if_all: BTreeMap<String, String>,
        then_all: BTreeMap<String, String>,
    },
}

impl MatrixConstraint {
    pub fn is_satisfied(&self, assignment: &BTreeMap<String, String>) -> bool {
        match self {
            Self::ExcludeWhen { when_all } => {
                if when_all.is_empty() {
                    return true;
                }
                !matches_subset(assignment, when_all)
            }
            Self::RequireImplication { if_all, then_all } => {
                if matches_subset(assignment, if_all) {
                    matches_subset(assignment, then_all)
                } else {
                    true
                }
            }
        }
    }
}

fn matches_subset(assignment: &BTreeMap<String, String>, subset: &BTreeMap<String, String>) -> bool {
    subset
        .iter()
        .all(|(k, v)| assignment.get(k).is_some_and(|actual| actual == v))
}

/// Parameterized matrix specification attached to an `EvalSuiteSpec`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixSpec {
    #[serde(default)]
    pub axes: Vec<MatrixAxisSpec>,
    #[serde(default)]
    pub constraints: Vec<MatrixConstraint>,
    #[serde(default)]
    pub mode: MatrixSamplingMode,
    #[serde(default)]
    pub max_combinations: Option<usize>,
    #[serde(default)]
    pub trials_override: Option<usize>,
}

impl MatrixSpec {
    pub fn validate_into(&self, diagnostics: &mut Vec<EvalDiagnostic>) {
        let mut seen_axes = BTreeSet::new();
        for (idx, axis) in self.axes.iter().enumerate() {
            let loc = format!("matrix.axes[{idx}]");
            if axis.name.trim().is_empty() {
                diagnostics.push(
                    EvalDiagnostic::new(EvalErrorCode::SchemaValidation, "matrix axis name cannot be empty")
                        .with_location(&loc),
                );
            } else if !seen_axes.insert(axis.name.clone()) {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::DuplicateIdentifier,
                        format!("duplicate matrix axis `{}`", axis.name),
                    )
                    .with_location(&loc),
                );
            }
            if axis.values.is_empty() {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::SchemaValidation,
                        format!("matrix axis `{}` must have at least one value", axis.name),
                    )
                    .with_location(format!("{loc}.values")),
                );
            }
        }

        for (c_idx, constraint) in self.constraints.iter().enumerate() {
            let referenced_keys: Vec<&String> = match constraint {
                MatrixConstraint::ExcludeWhen { when_all } => when_all.keys().collect(),
                MatrixConstraint::RequireImplication { if_all, then_all } => {
                    if_all.keys().chain(then_all.keys()).collect()
                }
            };
            for key in referenced_keys {
                if !seen_axes.contains(key) {
                    diagnostics.push(
                        EvalDiagnostic::new(
                            EvalErrorCode::SchemaValidation,
                            format!("matrix constraint references undefined axis `{key}`"),
                        )
                        .with_location(format!("matrix.constraints[{c_idx}]")),
                    );
                }
            }
        }
    }

    /// Expands matrix axes into concrete variable bindings (`MatrixVariant`) honoring constraints and sampling mode.
    pub fn expand_variants(&self, base_seed: u64) -> EvalResult<Vec<MatrixVariant>> {
        if self.axes.is_empty() {
            return Ok(vec![MatrixVariant {
                variant_id: "default".to_string(),
                bindings: BTreeMap::new(),
            }]);
        }

        for axis in &self.axes {
            if axis.values.is_empty() {
                return Err(EvalSuiteError::MatrixExpansion {
                    reason: format!("axis `{}` contains zero values", axis.name),
                });
            }
        }

        let valid_assignments = match self.mode {
            MatrixSamplingMode::Cartesian => self.generate_cartesian()?,
            MatrixSamplingMode::Pairwise => self.generate_pairwise(base_seed)?,
        };

        if valid_assignments.is_empty() {
            return Err(EvalSuiteError::MatrixExpansion {
                reason: "all matrix combinations were eliminated by constraints".to_string(),
            });
        }

        let mut variants = Vec::with_capacity(valid_assignments.len());
        for (idx, bindings) in valid_assignments.into_iter().enumerate() {
            if let Some(limit) = self.max_combinations
                && idx >= limit
            {
                break;
            }
            let variant_id = build_variant_id(&self.axes, &bindings);
            variants.push(MatrixVariant {
                variant_id,
                bindings,
            });
        }
        Ok(variants)
    }

    fn generate_cartesian(&self) -> EvalResult<Vec<BTreeMap<String, String>>> {
        const HARD_CARTESIAN_CAP: usize = 50_000;
        let mut results: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
        for axis in &self.axes {
            let next_len = results.len().saturating_mul(axis.values.len());
            if next_len > HARD_CARTESIAN_CAP {
                return Err(EvalSuiteError::MatrixExpansion {
                    reason: format!(
                        "Cartesian product exceeds hard safety cap ({next_len} > {HARD_CARTESIAN_CAP}); use `pairwise` mode or `max_combinations`"
                    ),
                });
            }
            let mut expanded = Vec::with_capacity(next_len);
            for partial in &results {
                for val in &axis.values {
                    let mut next = partial.clone();
                    next.insert(axis.name.clone(), val.clone());
                    expanded.push(next);
                }
            }
            results = expanded;
        }
        results.retain(|assignment| {
            self.constraints
                .iter()
                .all(|constraint| constraint.is_satisfied(assignment))
        });
        Ok(results)
    }

    /// Deterministic greedy all-pairs covering array builder covering every feasible 2-way interaction.
    fn generate_pairwise(&self, base_seed: u64) -> EvalResult<Vec<BTreeMap<String, String>>> {
        if self.axes.len() <= 2 {
            return self.generate_cartesian();
        }
        let candidates = self.generate_cartesian()?;
        if candidates.len() <= 1 {
            return Ok(candidates);
        }

        // Collect all feasible 2-way value pairs present across valid candidates.
        // Pair key: (axis_i, val_i_idx, axis_j, val_j_idx).
        let axis_value_index: Vec<BTreeMap<&str, usize>> = self
            .axes
            .iter()
            .map(|a| {
                a.values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (v.as_str(), i))
                    .collect()
            })
            .collect();

        let candidate_vectors: Vec<Vec<usize>> = candidates
            .iter()
            .map(|cand| {
                self.axes
                    .iter()
                    .enumerate()
                    .map(|(a_idx, axis)| {
                        let v = cand.get(&axis.name).map(String::as_str).unwrap_or("");
                        *axis_value_index[a_idx].get(v).unwrap_or(&0)
                    })
                    .collect()
            })
            .collect();

        let mut uncovered_pairs: BTreeSet<(usize, usize, usize, usize)> = BTreeSet::new();
        let num_axes = self.axes.len();
        for vec in &candidate_vectors {
            for i in 0..num_axes {
                for j in (i + 1)..num_axes {
                    uncovered_pairs.insert((i, vec[i], j, vec[j]));
                }
            }
        }

        let mut selected_indices = Vec::new();
        let mut used = vec![false; candidates.len()];

        while !uncovered_pairs.is_empty() {
            let mut best_cand_idx = None;
            let mut best_gain = 0usize;
            let mut best_tie_break = u64::MAX;

            for (c_idx, vec) in candidate_vectors.iter().enumerate() {
                if used[c_idx] {
                    continue;
                }
                let mut gain = 0usize;
                for i in 0..num_axes {
                    for j in (i + 1)..num_axes {
                        if uncovered_pairs.contains(&(i, vec[i], j, vec[j])) {
                            gain += 1;
                        }
                    }
                }
                if gain == 0 {
                    continue;
                }
                let tie_hash = splitmix64(base_seed ^ (c_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                if gain > best_gain || (gain == best_gain && tie_hash < best_tie_break) {
                    best_gain = gain;
                    best_tie_break = tie_hash;
                    best_cand_idx = Some(c_idx);
                }
            }

            let Some(chosen) = best_cand_idx else {
                break;
            };
            used[chosen] = true;
            selected_indices.push(chosen);
            let vec = &candidate_vectors[chosen];
            for i in 0..num_axes {
                for j in (i + 1)..num_axes {
                    uncovered_pairs.remove(&(i, vec[i], j, vec[j]));
                }
            }
        }

        Ok(selected_indices
            .into_iter()
            .map(|idx| candidates[idx].clone())
            .collect())
    }
}

/// Concrete combination of matrix axis values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixVariant {
    pub variant_id: String,
    pub bindings: BTreeMap<String, String>,
}

/// Fully expanded, template-rendered, deterministically seeded single trial ready for execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedTrialSpec {
    pub trial_id: String,
    pub suite_id: String,
    pub task_id: String,
    pub variant_id: String,
    pub trial_index: usize,
    pub seed: u64,
    pub base_time_ms: i64,
    pub timezone: String,
    pub matrix_bindings: BTreeMap<String, String>,
    pub merged_variables: BTreeMap<String, String>,
    pub task: BenchmarkTask,
}

/// Expands an entire `EvalSuiteSpec` across all tasks, matrix variants, and `k` repeated trials.
pub fn expand_suite_trials(
    suite: &EvalSuiteSpec,
    strict_templates: bool,
) -> EvalResult<Vec<ExpandedTrialSpec>> {
    suite.validate()?;
    let base_time_ms = suite.base_timestamp_ms()?;
    let variants = match &suite.matrix {
        Some(matrix) => matrix.expand_variants(suite.metadata.default_seed)?,
        None => vec![MatrixVariant {
            variant_id: "default".to_string(),
            bindings: BTreeMap::new(),
        }],
    };
    let trials_override = suite.matrix.as_ref().and_then(|m| m.trials_override);
    let engine = TemplateEngine::new(strict_templates);

    let mut out = Vec::new();
    for task in &suite.tasks {
        let k_trials = trials_override.unwrap_or(task.trials_per_variant).max(1);
        for variant in &variants {
            let mut merged_vars = suite.metadata.variables.clone();
            for (k, v) in &task.variables {
                merged_vars.insert(k.clone(), v.clone());
            }
            for (k, v) in &variant.bindings {
                merged_vars.insert(k.clone(), v.clone());
            }
            merged_vars.insert("suite_id".to_string(), suite.metadata.suite_id.clone());
            merged_vars.insert("task_id".to_string(), task.task_id.clone());
            merged_vars.insert("variant_id".to_string(), variant.variant_id.clone());

            for trial_index in 0..k_trials {
                let mut trial_vars = merged_vars.clone();
                trial_vars.insert("trial_index".to_string(), trial_index.to_string());

                let seed = derive_trial_seed(
                    suite.metadata.default_seed,
                    &task.task_id,
                    &variant.variant_id,
                    trial_index,
                );
                trial_vars.insert("trial_seed".to_string(), seed.to_string());

                let mut rendered_task = engine.materialize_task(task, &trial_vars)?;
                rendered_task.world_seed = suite.shared_world.merged_with(&rendered_task.world_seed);
                merge_shared_tools(&suite.shared_tools, &mut rendered_task.tools);
                if rendered_task.budget.is_none() {
                    rendered_task.budget = Some(suite.default_budget.clone());
                }

                let trial_id = format!("{}::{}::r{}", task.task_id, variant.variant_id, trial_index);
                out.push(ExpandedTrialSpec {
                    trial_id,
                    suite_id: suite.metadata.suite_id.clone(),
                    task_id: task.task_id.clone(),
                    variant_id: variant.variant_id.clone(),
                    trial_index,
                    seed,
                    base_time_ms,
                    timezone: suite.metadata.default_timezone.clone(),
                    matrix_bindings: variant.bindings.clone(),
                    merged_variables: trial_vars,
                    task: rendered_task,
                });
            }
        }
    }

    Ok(out)
}

fn merge_shared_tools(
    shared: &[crate::eval_suite::spec::ToolContractSpec],
    task_tools: &mut Vec<crate::eval_suite::spec::ToolContractSpec>,
) {
    let existing: BTreeSet<String> = task_tools.iter().map(|t| t.name.clone()).collect();
    let mut combined = Vec::with_capacity(shared.len() + task_tools.len());
    for tool in shared {
        if !existing.contains(&tool.name) {
            combined.push(tool.clone());
        }
    }
    combined.append(task_tools);
    *task_tools = combined;
}

fn build_variant_id(axes: &[MatrixAxisSpec], bindings: &BTreeMap<String, String>) -> String {
    let mut parts = Vec::with_capacity(axes.len());
    for axis in axes {
        if let Some(val) = bindings.get(&axis.name) {
            let clean_val: String = val
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            parts.push(format!("{}={}", axis.name, clean_val));
        }
    }
    if parts.is_empty() {
        "default".to_string()
    } else {
        parts.join(",")
    }
}

/// Deterministically derives an independent 64-bit trial seed from `(base_seed, task_id, variant_id, trial_index)`.
pub fn derive_trial_seed(base_seed: u64, task_id: &str, variant_id: &str, trial_index: usize) -> u64 {
    let mut h = base_seed ^ 0xD6E8_FEB8_6659_FD93;
    for byte in task_id.bytes() {
        h ^= u64::from(byte);
        h = splitmix64(h);
    }
    h ^= 0xFF;
    for byte in variant_id.bytes() {
        h ^= u64::from(byte);
        h = splitmix64(h);
    }
    splitmix64(h ^ (trial_index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

pub(crate) fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
