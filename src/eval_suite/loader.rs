use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::eval::EvalCase;
use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::spec::{
    BenchmarkTask, CalendarSeedSpec, EvalSuiteSpec, ExpectedOutcomeSpec, InboxSeedSpec,
    SuiteMetadata, TaskBudget, TaskDifficulty, TurnSpec, WorldInvariant, WorldSeedSpec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuiteFormat {
    Yaml,
    Json,
    Jsonl,
}

impl SuiteFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "yaml" | "yml" => Some(Self::Yaml),
            "json" => Some(Self::Json),
            "jsonl" | "ndjson" => Some(Self::Jsonl),
            _ => None,
        }
    }

    pub fn sniff(content: &str) -> Self {
        let trimmed = content.trim_start();
        if trimmed.starts_with('{') {
            let mut non_empty_lines = trimmed
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'));
            let first = non_empty_lines.next().unwrap_or("");
            let second = non_empty_lines.next();
            if first.starts_with('{')
                && first.ends_with('}')
                && second.is_some_and(|s| s.starts_with('{'))
            {
                return Self::Jsonl;
            }
            if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
                return Self::Json;
            }
            Self::Jsonl
        } else {
            Self::Yaml
        }
    }
}

/// Cryptographic SHA-256 content fingerprint of a loaded evaluation suite for run reproducibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuiteFingerprint {
    pub suite_id: String,
    pub version: String,
    pub sha256_hex: String,
    pub task_count: usize,
    pub seeded_files_count: usize,
    pub seeded_events_count: usize,
    pub seeded_messages_count: usize,
}

impl SuiteFingerprint {
    pub fn compute(spec: &EvalSuiteSpec) -> EvalResult<Self> {
        let canonical = serde_json::to_vec(spec).map_err(|err| EvalSuiteError::JsonParse {
            context: " during fingerprint canonicalization".to_string(),
            message: err.to_string(),
        })?;
        let digest = Sha256::digest(&canonical);
        let sha256_hex = hex_encode(&digest);

        let mut seeded_files = spec.shared_world.files.len();
        let mut seeded_events = spec.shared_world.calendar_events.len();
        let mut seeded_messages = spec.shared_world.inbox_messages.len();
        for task in &spec.tasks {
            seeded_files += task.world_seed.files.len();
            seeded_events += task.world_seed.calendar_events.len();
            seeded_messages += task.world_seed.inbox_messages.len();
        }

        Ok(Self {
            suite_id: spec.metadata.suite_id.clone(),
            version: spec.metadata.version.clone(),
            sha256_hex,
            task_count: spec.tasks.len(),
            seeded_files_count: seeded_files,
            seeded_events_count: seeded_events,
            seeded_messages_count: seeded_messages,
        })
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Loaded evaluation suite paired with its origin metadata and SHA-256 fingerprint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedSuite {
    pub spec: EvalSuiteSpec,
    pub format: SuiteFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    pub fingerprint: SuiteFingerprint,
}

/// Task subset filter applied when loading or running large benchmark suites.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SuiteFilter {
    #[serde(default)]
    pub include_ids: BTreeSet<String>,
    #[serde(default)]
    pub exclude_ids: BTreeSet<String>,
    #[serde(default)]
    pub required_tags: BTreeSet<String>,
    #[serde(default)]
    pub any_tags: BTreeSet<String>,
    #[serde(default)]
    pub excluded_tags: BTreeSet<String>,
    #[serde(default)]
    pub min_difficulty: Option<TaskDifficulty>,
    #[serde(default)]
    pub max_difficulty: Option<TaskDifficulty>,
    #[serde(default)]
    pub max_tasks: Option<usize>,
}

impl SuiteFilter {
    pub fn matches(&self, task: &BenchmarkTask) -> bool {
        if !self.include_ids.is_empty() && !self.include_ids.contains(&task.task_id) {
            return false;
        }
        if self.exclude_ids.contains(&task.task_id) {
            return false;
        }
        if let Some(min_d) = self.min_difficulty
            && task.difficulty < min_d
        {
            return false;
        }
        if let Some(max_d) = self.max_difficulty
            && task.difficulty > max_d
        {
            return false;
        }
        let task_tags: BTreeSet<&str> = task.tags.iter().map(String::as_str).collect();
        if !self
            .required_tags
            .iter()
            .all(|req| task_tags.contains(req.as_str()))
        {
            return false;
        }
        if !self.any_tags.is_empty()
            && !self
                .any_tags
                .iter()
                .any(|tag| task_tags.contains(tag.as_str()))
        {
            return false;
        }
        if self
            .excluded_tags
            .iter()
            .any(|ex| task_tags.contains(ex.as_str()))
        {
            return false;
        }
        true
    }

    pub fn apply(&self, spec: &EvalSuiteSpec) -> EvalResult<EvalSuiteSpec> {
        let mut filtered = spec.clone();
        filtered.tasks.retain(|task| self.matches(task));
        if let Some(limit) = self.max_tasks
            && filtered.tasks.len() > limit
        {
            filtered.tasks.truncate(limit);
        }
        if filtered.tasks.is_empty() {
            return Err(EvalSuiteError::validation_single(
                EvalErrorCode::SchemaValidation,
                "SuiteFilter eliminated all tasks in evaluation suite",
            ));
        }
        Ok(filtered)
    }
}

/// Optional JSONL header line schema when streaming task-per-line datasets.
#[derive(Debug, Deserialize)]
struct JsonlMetadataEnvelope {
    suite_metadata: SuiteMetadata,
    #[serde(default)]
    default_budget: Option<TaskBudget>,
    #[serde(default)]
    shared_world: Option<WorldSeedSpec>,
}

/// Loader for YAML, JSON, and JSONL evaluation suites and directory bundles.
#[derive(Debug, Clone)]
pub struct SuiteLoader {
    pub validate_on_load: bool,
    pub variable_overrides: BTreeMap<String, String>,
    pub filter: Option<SuiteFilter>,
}

impl Default for SuiteLoader {
    fn default() -> Self {
        Self {
            validate_on_load: true,
            variable_overrides: BTreeMap::new(),
            filter: None,
        }
    }
}

impl SuiteLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_variable_override(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.variable_overrides.insert(key.into(), value.into());
        self
    }

    pub fn with_filter(mut self, filter: SuiteFilter) -> Self {
        self.filter = Some(filter);
        self
    }

    pub fn load_str(&self, content: &str, format_hint: Option<SuiteFormat>) -> EvalResult<LoadedSuite> {
        let format = format_hint.unwrap_or_else(|| SuiteFormat::sniff(content));
        let mut spec = match format {
            SuiteFormat::Yaml => parse_yaml_suite(content, None)?,
            SuiteFormat::Json => parse_json_suite(content, None)?,
            SuiteFormat::Jsonl => parse_jsonl_suite(content, "inline-jsonl-suite", None)?,
        };
        self.finalize_loaded(spec_with_overrides(&mut spec, &self.variable_overrides), format, None)
    }

    pub fn load_path(&self, path: &Path) -> EvalResult<LoadedSuite> {
        let content = fs::read_to_string(path).map_err(|source| EvalSuiteError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let format = SuiteFormat::from_path(path).unwrap_or_else(|| SuiteFormat::sniff(&content));
        let default_suite_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("jsonl-suite");

        let mut spec = match format {
            SuiteFormat::Yaml => parse_yaml_suite(&content, Some(path))?,
            SuiteFormat::Json => parse_json_suite(&content, Some(path))?,
            SuiteFormat::Jsonl => parse_jsonl_suite(&content, default_suite_id, Some(path))?,
        };
        self.finalize_loaded(
            spec_with_overrides(&mut spec, &self.variable_overrides),
            format,
            Some(path.to_path_buf()),
        )
    }

    /// Recursively discovers and loads all `.yaml`, `.yml`, `.json`, and `.jsonl` suites in `dir`.
    pub fn load_directory_bundle(&self, dir: &Path) -> EvalResult<Vec<LoadedSuite>> {
        let mut candidate_paths = Vec::new();
        collect_suite_files(dir, &mut candidate_paths)?;
        candidate_paths.sort();

        if candidate_paths.is_empty() {
            return Err(EvalSuiteError::validation_single(
                EvalErrorCode::SchemaValidation,
                format!("no evaluation suite files (.yaml/.yml/.json/.jsonl) found in {}", dir.display()),
            ));
        }

        let mut suites = Vec::with_capacity(candidate_paths.len());
        let mut seen_suite_ids = BTreeSet::new();
        for path in candidate_paths {
            let loaded = self.load_path(&path)?;
            if !seen_suite_ids.insert(loaded.spec.metadata.suite_id.clone()) {
                return Err(EvalSuiteError::DuplicateId {
                    scope: "directory_bundle.suite_id",
                    id: loaded.spec.metadata.suite_id,
                });
            }
            suites.push(loaded);
        }
        Ok(suites)
    }

    /// Merges multiple `EvalSuiteSpec` definitions into one combined suite with collision checking.
    pub fn merge_suites(
        combined_id: impl Into<String>,
        combined_name: impl Into<String>,
        suites: &[EvalSuiteSpec],
    ) -> EvalResult<EvalSuiteSpec> {
        if suites.is_empty() {
            return Err(EvalSuiteError::validation_single(
                EvalErrorCode::SchemaValidation,
                "cannot merge empty slice of suites",
            ));
        }
        let first = &suites[0];
        let mut metadata = SuiteMetadata {
            suite_id: combined_id.into(),
            name: combined_name.into(),
            version: first.metadata.version.clone(),
            description: format!("Merged bundle of {} evaluation suites", suites.len()),
            authors: first.metadata.authors.clone(),
            tags: Vec::new(),
            default_seed: first.metadata.default_seed,
            base_time_rfc3339: first.metadata.base_time_rfc3339.clone(),
            default_timezone: first.metadata.default_timezone.clone(),
            variables: BTreeMap::new(),
        };

        let mut seen_task_ids = BTreeSet::new();
        let mut tasks = Vec::new();
        let mut shared_world = WorldSeedSpec::default();
        let mut shared_tools = Vec::new();
        let mut seen_tools = BTreeSet::new();

        for suite in suites {
            for (k, v) in &suite.metadata.variables {
                metadata.variables.insert(k.clone(), v.clone());
            }
            for tag in &suite.metadata.tags {
                if !metadata.tags.contains(tag) {
                    metadata.tags.push(tag.clone());
                }
            }
            shared_world = shared_world.merged_with(&suite.shared_world);
            for tool in &suite.shared_tools {
                if seen_tools.insert(tool.name.clone()) {
                    shared_tools.push(tool.clone());
                }
            }
            for task in &suite.tasks {
                let namespaced_id = if seen_task_ids.contains(&task.task_id) {
                    format!("{}::{}", suite.metadata.suite_id, task.task_id)
                } else {
                    task.task_id.clone()
                };
                if !seen_task_ids.insert(namespaced_id.clone()) {
                    return Err(EvalSuiteError::DuplicateId {
                        scope: "merged_suite.tasks",
                        id: namespaced_id,
                    });
                }
                let mut cloned = task.clone();
                cloned.task_id = namespaced_id;
                tasks.push(cloned);
            }
        }

        let merged = EvalSuiteSpec {
            schema_version: first.schema_version.clone(),
            metadata,
            default_budget: first.default_budget.clone(),
            shared_tools,
            shared_world,
            matrix: first.matrix.clone(),
            tasks,
        };
        merged.validate()?;
        Ok(merged)
    }

    fn finalize_loaded(
        &self,
        mut spec: EvalSuiteSpec,
        format: SuiteFormat,
        source_path: Option<PathBuf>,
    ) -> EvalResult<LoadedSuite> {
        if let Some(filter) = &self.filter {
            spec = filter.apply(&spec)?;
        }
        if self.validate_on_load {
            spec.validate()?;
        }
        let fingerprint = SuiteFingerprint::compute(&spec)?;
        Ok(LoadedSuite {
            spec,
            format,
            source_path,
            fingerprint,
        })
    }
}

fn spec_with_overrides(
    spec: &mut EvalSuiteSpec,
    overrides: &BTreeMap<String, String>,
) -> EvalSuiteSpec {
    for (k, v) in overrides {
        spec.metadata.variables.insert(k.clone(), v.clone());
    }
    spec.clone()
}

fn collect_suite_files(dir: &Path, out: &mut Vec<PathBuf>) -> EvalResult<()> {
    let entries = fs::read_dir(dir).map_err(|source| EvalSuiteError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| EvalSuiteError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| EvalSuiteError::Io {
            path: path.clone(),
            source,
        })?;
        if file_type.is_dir() {
            collect_suite_files(&path, out)?;
        } else if file_type.is_file() && SuiteFormat::from_path(&path).is_some() {
            out.push(path);
        }
    }
    Ok(())
}

fn parse_yaml_suite(content: &str, path: Option<&Path>) -> EvalResult<EvalSuiteSpec> {
    let ctx = path
        .map(|p| format!(" in {}", p.display()))
        .unwrap_or_default();
    serde_yaml_ng::from_str::<EvalSuiteSpec>(content).map_err(|err| EvalSuiteError::YamlParse {
        context: ctx,
        message: err.to_string(),
    })
}

fn parse_json_suite(content: &str, path: Option<&Path>) -> EvalResult<EvalSuiteSpec> {
    let ctx = path
        .map(|p| format!(" in {}", p.display()))
        .unwrap_or_default();
    serde_json::from_str::<EvalSuiteSpec>(content).map_err(|err| EvalSuiteError::JsonParse {
        context: ctx,
        message: err.to_string(),
    })
}

fn parse_jsonl_suite(
    content: &str,
    default_suite_id: &str,
    path: Option<&Path>,
) -> EvalResult<EvalSuiteSpec> {
    let mut metadata = SuiteMetadata {
        suite_id: default_suite_id.to_owned(),
        name: default_suite_id.to_owned(),
        version: "0.1.0".to_string(),
        description: "JSONL evaluation dataset".to_string(),
        authors: Vec::new(),
        tags: Vec::new(),
        default_seed: 0xA04D_E7A1_2026_0007,
        base_time_rfc3339: "2026-06-15T09:00:00Z".to_string(),
        default_timezone: "UTC".to_string(),
        variables: BTreeMap::new(),
    };
    let mut default_budget = TaskBudget::default();
    let mut shared_world = WorldSeedSpec::default();
    let mut tasks = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let ctx = match path {
            Some(p) => format!(" in {}:{}", p.display(), line_no),
            None => format!(" at line {line_no}"),
        };

        let val: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|err| EvalSuiteError::JsonParse {
                context: ctx.clone(),
                message: err.to_string(),
            })?;

        if val.get("suite_metadata").is_some() {
            let env: JsonlMetadataEnvelope =
                serde_json::from_value(val).map_err(|err| EvalSuiteError::JsonParse {
                    context: ctx,
                    message: err.to_string(),
                })?;
            metadata = env.suite_metadata;
            if let Some(budget) = env.default_budget {
                default_budget = budget;
            }
            if let Some(world) = env.shared_world {
                shared_world = world;
            }
        } else {
            let task: BenchmarkTask =
                serde_json::from_value(val).map_err(|err| EvalSuiteError::JsonParse {
                    context: ctx,
                    message: err.to_string(),
                })?;
            tasks.push(task);
        }
    }

    Ok(EvalSuiteSpec {
        schema_version: "1.0".to_string(),
        metadata,
        default_budget,
        shared_tools: Vec::new(),
        shared_world,
        matrix: None,
        tasks,
    })
}

/// Converts legacy `crate::eval::EvalCase` patrol evaluation snapshots into a multi-turn `EvalSuiteSpec`.
pub fn suite_from_legacy_patrol_cases(
    cases: &[EvalCase],
    suite_id: impl Into<String>,
) -> EvalResult<EvalSuiteSpec> {
    let suite_id = suite_id.into();
    let base_time = cases
        .first()
        .map(|c| c.now_rfc3339.clone())
        .unwrap_or_else(|| "2026-06-15T09:00:00Z".to_string());

    let mut tasks = Vec::with_capacity(cases.len());
    for case in cases {
        let calendar_events: Vec<CalendarSeedSpec> = case
            .existing_calendar
            .iter()
            .map(|ev| CalendarSeedSpec {
                id: ev.id.clone(),
                title: ev.title.clone(),
                description: ev.description.clone(),
                location: ev.location.clone(),
                start_at_ms: ev.start_at_ms,
                end_at_ms: ev.end_at_ms,
                timezone: ev.timezone.clone(),
                status: ev.status.clone(),
                attendees: Vec::new(),
            })
            .collect();

        let inbox_messages: Vec<InboxSeedSpec> = case
            .events
            .iter()
            .map(|ev| InboxSeedSpec {
                id: ev.id,
                source: ev.source.clone(),
                thread_id: ev.conversation_id.clone(),
                sender: ev
                    .sender_name
                    .clone()
                    .or_else(|| ev.sender_id.clone())
                    .unwrap_or_else(|| "unknown".to_string()),
                subject: ev
                    .title
                    .clone()
                    .or_else(|| ev.display_title.clone())
                    .unwrap_or_default(),
                body: ev.body.clone(),
                received_at_ms: ev.received_at_ms,
                unread: true,
                muted: ev.policy.as_deref() == Some("mute"),
                labels: Vec::new(),
            })
            .collect();

        let mut invariants = Vec::new();
        if case.expected.expect_conflict_update {
            invariants.push(WorldInvariant::ToolCallCountBetween {
                tool: "calendar.list".to_string(),
                min: 0,
                max: 32,
            });
        }

        let prompt = format!(
            "Run patrol triage (trigger={}) at {} over incoming inbox events and calendar state.",
            case.trigger_kind, case.now_rfc3339
        );

        tasks.push(BenchmarkTask {
            task_id: case.case_id.clone(),
            title: case.description.clone(),
            description: format!("Imported patrol case ({})", case.trigger_kind),
            difficulty: if case.expected.expect_urgent_alert || case.expected.expect_conflict_update {
                TaskDifficulty::Hard
            } else {
                TaskDifficulty::Medium
            },
            tags: vec!["patrol".to_string(), case.trigger_kind.clone()],
            variables: BTreeMap::new(),
            system_prompt: None,
            turns: vec![TurnSpec::user(prompt)],
            user_persona: None,
            tools: Vec::new(),
            world_seed: WorldSeedSpec {
                calendar_events,
                inbox_messages,
                ..WorldSeedSpec::default()
            },
            budget: None,
            expected: ExpectedOutcomeSpec {
                required_substrings: case.expected.required_keywords_in_output.clone(),
                forbidden_substrings: Vec::new(),
                required_regexes: Vec::new(),
                world_invariants: invariants,
                min_pass_score: 1.0,
                reference_answer: None,
                expected_json_fields: BTreeMap::new(),
            },
            trials_per_variant: 1,
        });
    }

    let spec = EvalSuiteSpec {
        schema_version: "1.0".to_string(),
        metadata: SuiteMetadata {
            suite_id: suite_id.clone(),
            name: format!("Patrol Suite ({suite_id})"),
            version: "1.0.0".to_string(),
            description: "Converted from legacy crate::eval::EvalCase dataset".to_string(),
            authors: Vec::new(),
            tags: vec!["patrol".to_string(), "legacy_import".to_string()],
            default_seed: 0xA04D_E7A1_2026_0007,
            base_time_rfc3339: base_time,
            default_timezone: "UTC".to_string(),
            variables: BTreeMap::new(),
        },
        default_budget: TaskBudget::default(),
        shared_tools: Vec::new(),
        shared_world: WorldSeedSpec::default(),
        matrix: None,
        tasks,
    };
    spec.validate()?;
    Ok(spec)
}
