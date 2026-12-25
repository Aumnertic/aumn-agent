//! Studio Live TOML Config & Skill Manifest Editor with `toml_edit` Comment-Preserving
//! Patching, `AgentConfig` Schema Validation, Secret Redaction, LCS Unified-Diff
//! & HTML Preview Renderer, and SHA-256 Revision Rollback.

use std::collections::BTreeMap;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item, Value as TomlEditValue};
use uuid::Uuid;

use crate::config::AgentConfig;
use crate::control_plane::ControlPlaneState;
use crate::control_plane::dag_svg::xml_escape;
use crate::control_plane::error::{
    ControlPlaneError, CpResult, FieldViolation, HttpStatus, now_epoch_ms,
};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, CreatedEnvelope, RequestContext,
};
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::storage::ControlPlaneStore;

pub const REDACTED_SECRET_SENTINEL: &str = "********REDACTED********";
const ACTIVE_TOML_TARGET_KIND: &str = "agent_toml";
const ACTIVE_TOML_TARGET_KEY: &str = "settings.toml";
const SKILL_TARGET_KIND: &str = "skill_markdown";

/// Immutable configuration or skill revision persisted in `cp_config_revisions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigRevisionRecord {
    pub revision_id: String,
    pub target_kind: String,
    pub target_key: String,
    pub author: String,
    pub comment: String,
    pub content_text: String,
    pub sha256_hex: String,
    pub created_at_ms: i64,
}

/// Metadata-only revision summary omitting `content_text` for history lists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigRevisionSummary {
    pub revision_id: String,
    pub target_kind: String,
    pub target_key: String,
    pub author: String,
    pub comment: String,
    pub sha256_hex: String,
    pub byte_len: usize,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ValidateTomlRequest {
    pub toml_text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreviewTomlDiffRequest {
    pub proposed_toml: String,
    #[serde(default)]
    pub context_lines: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveTomlConfigRequest {
    pub toml_text: String,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub expected_base_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PatchTomlKeysRequest {
    pub patches: BTreeMap<String, Value>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Parsed & validated `SKILL.md` frontmatter and Markdown instruction document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedSkillDocument {
    pub skill_key: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub triggers: Vec<String>,
    pub body_markdown: String,
    pub line_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveSkillRequest {
    pub markdown_text: String,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Single edit operation produced by the LCS line differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line_no: Option<usize>,
    pub new_line_no: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedDiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

/// Structured unified-diff output with summary statistics and hunk breakdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedDiffResult {
    pub old_label: String,
    pub new_label: String,
    pub identical: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub unchanged_lines: usize,
    pub unified_patch: String,
    pub hunks: Vec<UnifiedDiffHunk>,
}

pub fn sha256_hex_str(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_sensitive_key_name(key: &str) -> bool {
    let low = key.to_ascii_lowercase();
    low.contains("secret")
        || low.contains("token")
        || low.contains("api_key")
        || low.contains("apikey")
        || low.contains("password")
        || low.contains("private_key")
}

/// Redacts sensitive string values inside a `toml_edit::DocumentMut` while preserving comments.
pub fn redact_toml_secrets(raw_toml: &str) -> CpResult<String> {
    let mut doc = raw_toml.parse::<DocumentMut>().map_err(|e| {
        ControlPlaneError::single_violation("toml_text", "toml_syntax_error", e.to_string())
    })?;
    redact_table_items(doc.as_table_mut());
    Ok(doc.to_string())
}

fn redact_table_items(table: &mut toml_edit::Table) {
    let keys: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    for key in keys {
        let Some(item) = table.get_mut(&key) else {
            continue;
        };
        match item {
            Item::Table(sub) => redact_table_items(sub),
            Item::ArrayOfTables(arr) => {
                for t in arr.iter_mut() {
                    redact_table_items(t);
                }
            }
            Item::Value(val) => {
                if is_sensitive_key_name(&key)
                    && let Some(s) = val.as_str()
                    && !s.is_empty()
                {
                    let decor = val.decor().clone();
                    let mut masked = TomlEditValue::from(REDACTED_SECRET_SENTINEL);
                    *masked.decor_mut() = decor;
                    *val = masked;
                }
            }
            Item::None => {}
        }
    }
}

/// Restores untouched `REDACTED_SECRET_SENTINEL` fields from `base_unredacted` before saving.
pub fn restore_redacted_toml_secrets(base_unredacted: &str, submitted: &str) -> CpResult<String> {
    let Ok(base_doc) = base_unredacted.parse::<DocumentMut>() else {
        return Ok(submitted.to_string());
    };
    let mut sub_doc = submitted.parse::<DocumentMut>().map_err(|e| {
        ControlPlaneError::single_violation("toml_text", "toml_syntax_error", e.to_string())
    })?;
    restore_table_secrets(base_doc.as_table(), sub_doc.as_table_mut());
    Ok(sub_doc.to_string())
}

fn restore_table_secrets(base: &toml_edit::Table, sub: &mut toml_edit::Table) {
    let keys: Vec<String> = sub.iter().map(|(k, _)| k.to_string()).collect();
    for key in keys {
        let (Some(base_item), Some(sub_item)) = (base.get(&key), sub.get_mut(&key)) else {
            continue;
        };
        match (base_item, sub_item) {
            (Item::Table(bt), Item::Table(st)) => restore_table_secrets(bt, st),
            (Item::Value(bv), Item::Value(sv)) => {
                if sv.as_str() == Some(REDACTED_SECRET_SENTINEL)
                    && let Some(orig) = bv.as_str()
                {
                    let decor = sv.decor().clone();
                    let mut restored = TomlEditValue::from(orig);
                    *restored.decor_mut() = decor;
                    *sv = restored;
                }
            }
            _ => {}
        }
    }
}

/// Validates a TOML configuration string against `AgentConfig` schema and domain invariants.
pub fn validate_agent_toml_schema(raw_toml: &str) -> Vec<FieldViolation> {
    let mut violations = Vec::new();
    if let Err(err) = raw_toml.parse::<DocumentMut>() {
        violations.push(FieldViolation::new(
            "toml_syntax",
            "syntax_error",
            err.to_string(),
        ));
        return violations;
    }

    let parsed: AgentConfig = match toml::from_str(raw_toml) {
        Ok(cfg) => cfg,
        Err(err) => {
            violations.push(FieldViolation::new(
                "schema",
                "deserialization_failed",
                err.to_string(),
            ));
            return violations;
        }
    };

    if TimeZone::get(parsed.timezone.trim()).is_err() {
        violations.push(FieldViolation::new(
            "timezone",
            "invalid_iana_timezone",
            format!("`{}` is not a recognized IANA timezone", parsed.timezone),
        ));
    }
    if parsed.tracking.context_max_items > 100 {
        violations.push(FieldViolation::new(
            "tracking.context_max_items",
            "out_of_range",
            "tracking.context_max_items must not exceed 100",
        ));
    }
    if parsed.tracking.debounce_ms < 0 || parsed.tracking.max_coalesce_ms < 0 {
        violations.push(FieldViolation::new(
            "tracking.debounce_ms",
            "negative_duration",
            "tracking debounce and coalesce intervals must be non-negative",
        ));
    }
    if parsed.research.enabled && parsed.research.interval_secs == 0 {
        violations.push(FieldViolation::new(
            "research.interval_secs",
            "zero_interval",
            "research.interval_secs must be >= 1 when proactive research is enabled",
        ));
    }
    violations
}

/// Applies dotted-key JSON patches (`"tracking.enabled" = false`) while preserving TOML formatting.
pub fn apply_toml_dotted_patches(
    base_toml: &str,
    patches: &BTreeMap<String, Value>,
) -> CpResult<String> {
    let mut doc = base_toml.parse::<DocumentMut>().map_err(|e| {
        ControlPlaneError::single_violation("toml_text", "toml_syntax_error", e.to_string())
    })?;

    for (dotted_key, json_val) in patches {
        let segments: Vec<&str> = dotted_key
            .split('.')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return Err(ControlPlaneError::single_violation(
                "patches",
                "empty_key",
                "patch key path cannot be empty",
            ));
        }

        let mut table = doc.as_table_mut();
        for &seg in &segments[..segments.len() - 1] {
            if !table.contains_key(seg) {
                table.insert(seg, Item::Table(toml_edit::Table::new()));
            }
            table = table[seg].as_table_mut().ok_or_else(|| {
                ControlPlaneError::single_violation(
                    dotted_key,
                    "not_a_table",
                    format!("intermediate segment `{seg}` is not a TOML table"),
                )
            })?;
        }
        let leaf = segments[segments.len() - 1];
        let toml_val = json_to_toml_edit_value(dotted_key, json_val)?;
        table[leaf] = Item::Value(toml_val);
    }
    Ok(doc.to_string())
}

fn json_to_toml_edit_value(field: &str, val: &Value) -> CpResult<TomlEditValue> {
    match val {
        Value::Bool(b) => Ok(TomlEditValue::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TomlEditValue::from(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TomlEditValue::from(f))
            } else {
                Err(ControlPlaneError::single_violation(
                    field,
                    "unsupported_number",
                    "TOML integer or float out of range",
                ))
            }
        }
        Value::String(s) => Ok(TomlEditValue::from(s.as_str())),
        Value::Array(items) => {
            let mut arr = toml_edit::Array::new();
            for item in items {
                arr.push_formatted(json_to_toml_edit_value(field, item)?);
            }
            Ok(TomlEditValue::Array(arr))
        }
        _ => Err(ControlPlaneError::single_violation(
            field,
            "unsupported_patch_value",
            "dotted TOML patch value must be a scalar or homogeneous array",
        )),
    }
}

/// Computes a standard line-based Unified Diff using Longest Common Subsequence (LCS).
pub fn compute_unified_diff(
    old_label: &str,
    new_label: &str,
    before: &str,
    after: &str,
    context_lines: usize,
) -> UnifiedDiffResult {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let ctx_win = context_lines.min(20);

    let m = old_lines.len();
    let n = new_lines.len();
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            if old_lines[i] == new_lines[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }

    let mut all_ops: Vec<DiffLine> = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0usize, 0usize);
    let (mut added, mut removed, mut unchanged) = (0usize, 0usize, 0usize);

    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            unchanged += 1;
            all_ops.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line_no: Some(i + 1),
                new_line_no: Some(j + 1),
                text: old_lines[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            removed += 1;
            all_ops.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line_no: Some(i + 1),
                new_line_no: None,
                text: old_lines[i].to_string(),
            });
            i += 1;
        } else {
            added += 1;
            all_ops.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line_no: None,
                new_line_no: Some(j + 1),
                text: new_lines[j].to_string(),
            });
            j += 1;
        }
    }
    while i < m {
        removed += 1;
        all_ops.push(DiffLine {
            kind: DiffLineKind::Removed,
            old_line_no: Some(i + 1),
            new_line_no: None,
            text: old_lines[i].to_string(),
        });
        i += 1;
    }
    while j < n {
        added += 1;
        all_ops.push(DiffLine {
            kind: DiffLineKind::Added,
            old_line_no: None,
            new_line_no: Some(j + 1),
            text: new_lines[j].to_string(),
        });
        j += 1;
    }

    if added == 0 && removed == 0 {
        return UnifiedDiffResult {
            old_label: old_label.to_string(),
            new_label: new_label.to_string(),
            identical: true,
            added_lines: 0,
            removed_lines: 0,
            unchanged_lines: unchanged,
            unified_patch: String::new(),
            hunks: Vec::new(),
        };
    }

    // Group changed ops with `ctx_win` surrounding context lines into unified diff hunks.
    let change_positions: Vec<usize> = all_ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (op.kind != DiffLineKind::Context).then_some(idx))
        .collect();

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for pos in change_positions {
        let start = pos.saturating_sub(ctx_win);
        let end = (pos + ctx_win + 1).min(all_ops.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }

    let mut patch = format!("--- a/{old_label}\n+++ b/{new_label}\n");
    let mut hunks = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        let slice = &all_ops[s..e];
        let old_start = slice.iter().find_map(|l| l.old_line_no).unwrap_or(1);
        let new_start = slice.iter().find_map(|l| l.new_line_no).unwrap_or(1);
        let old_cnt = slice
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
            .count();
        let new_cnt = slice
            .iter()
            .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
            .count();
        let header = format!("@@ -{old_start},{old_cnt} +{new_start},{new_cnt} @@");
        patch.push_str(&header);
        patch.push('\n');
        for line in slice {
            let prefix = match line.kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
            };
            patch.push(prefix);
            patch.push_str(&line.text);
            patch.push('\n');
        }
        hunks.push(UnifiedDiffHunk {
            header,
            lines: slice.to_vec(),
        });
    }

    UnifiedDiffResult {
        old_label: old_label.to_string(),
        new_label: new_label.to_string(),
        identical: false,
        added_lines: added,
        removed_lines: removed,
        unchanged_lines: unchanged,
        unified_patch: patch,
        hunks,
    }
}

/// Renders a `UnifiedDiffResult` into a self-contained HTML table component for Studio previews.
pub fn render_diff_html_fragment(diff: &UnifiedDiffResult) -> String {
    if diff.identical {
        return "<div class=\"cp-diff-empty\">No configuration differences detected.</div>"
            .to_string();
    }
    let mut html = String::with_capacity(1024 + diff.unified_patch.len() * 2);
    html.push_str(&format!(
        "<div class=\"cp-diff-box\" data-added=\"{}\" data-removed=\"{}\">\n",
        diff.added_lines, diff.removed_lines
    ));
    html.push_str("<table class=\"cp-diff-table\"><tbody>\n");
    for hunk in &diff.hunks {
        html.push_str(&format!(
            "<tr class=\"cp-diff-hunk\"><td colspan=\"3\">{}</td></tr>\n",
            xml_escape(&hunk.header)
        ));
        for line in &hunk.lines {
            let (cls, sign) = match line.kind {
                DiffLineKind::Context => ("ctx", " "),
                DiffLineKind::Added => ("add", "+"),
                DiffLineKind::Removed => ("del", "-"),
            };
            let old_s = line.old_line_no.map(|n| n.to_string()).unwrap_or_default();
            let new_s = line.new_line_no.map(|n| n.to_string()).unwrap_or_default();
            html.push_str(&format!(
                "<tr class=\"cp-diff-{cls}\"><td class=\"ln\">{old_s}</td><td class=\"ln\">{new_s}</td><td class=\"code\">{sign}{}</td></tr>\n",
                xml_escape(&line.text)
            ));
        }
    }
    html.push_str("</tbody></table></div>\n");
    html
}

#[derive(Debug, Deserialize)]
struct SkillFrontmatterYaml {
    name: String,
    description: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    triggers: Vec<String>,
}

/// Parses and validates a `SKILL.md` document containing `---` YAML frontmatter + Markdown body.
pub fn parse_and_validate_skill_markdown(
    skill_key: &str,
    raw_md: &str,
) -> CpResult<ParsedSkillDocument> {
    let trimmed = raw_md.trim_start();
    let Some(rest) = trimmed.strip_prefix("---") else {
        return Err(ControlPlaneError::single_violation(
            "markdown_text",
            "missing_frontmatter",
            "SKILL.md must begin with `---` YAML frontmatter block",
        ));
    };
    let Some((yaml_part, md_body)) = rest.split_once("\n---") else {
        return Err(ControlPlaneError::single_violation(
            "markdown_text",
            "unclosed_frontmatter",
            "SKILL.md YAML frontmatter block lacks closing `---` delimiter",
        ));
    };

    let fm: SkillFrontmatterYaml = serde_yaml_ng::from_str(yaml_part).map_err(|e| {
        ControlPlaneError::single_violation(
            "frontmatter",
            "invalid_yaml_frontmatter",
            format!("YAML frontmatter parse error: {e}"),
        )
    })?;

    if fm.name.trim().is_empty() || fm.description.trim().is_empty() {
        return Err(ControlPlaneError::single_violation(
            "frontmatter",
            "empty_name_or_description",
            "skill frontmatter `name` and `description` must be non-empty",
        ));
    }
    let clean_body = md_body.trim_start_matches(['\r', '\n']).trim();
    if clean_body.is_empty() {
        return Err(ControlPlaneError::single_violation(
            "markdown_text",
            "empty_skill_body",
            "skill Markdown instruction body cannot be empty",
        ));
    }

    Ok(ParsedSkillDocument {
        skill_key: skill_key.to_string(),
        name: fm.name.trim().to_string(),
        description: fm.description.trim().to_string(),
        version: fm.version,
        allowed_tools: fm.allowed_tools,
        triggers: fm.triggers,
        body_markdown: clean_body.to_string(),
        line_count: raw_md.lines().count(),
    })
}

fn default_agent_toml_seed() -> String {
    toml::to_string_pretty(&AgentConfig::default()).unwrap_or_else(|_| {
        "timezone = \"Asia/Shanghai\"\n\n[tracking]\nenabled = true\n".to_string()
    })
}

fn load_latest_revision_or_seed(
    store: &ControlPlaneStore,
    target_kind: &str,
    target_key: &str,
) -> CpResult<ConfigRevisionRecord> {
    let existing = {
        let conn = store.lock_conn();
        conn.query_row(
            "SELECT revision_id, target_kind, target_key, author, comment,
                    content_text, sha256_hex, created_at_ms
             FROM cp_config_revisions
             WHERE target_kind = ?1 AND target_key = ?2
             ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
            params![target_kind, target_key],
            map_revision_row,
        )
        .optional()?
    };
    if let Some(rev) = existing {
        return Ok(rev);
    }

    if target_kind == ACTIVE_TOML_TARGET_KIND {
        let seed = default_agent_toml_seed();
        return persist_revision(
            store,
            target_kind,
            target_key,
            "system",
            "Initial default AgentConfig snapshot",
            &seed,
        );
    }
    Err(ControlPlaneError::not_found(format!(
        "{target_kind} `{target_key}`"
    )))
}

fn persist_revision(
    store: &ControlPlaneStore,
    target_kind: &str,
    target_key: &str,
    author: &str,
    comment: &str,
    content_text: &str,
) -> CpResult<ConfigRevisionRecord> {
    let revision_id = format!("rev_{}", Uuid::new_v4().simple());
    let sha = sha256_hex_str(content_text);
    let now = now_epoch_ms();
    {
        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO cp_config_revisions (
                revision_id, target_kind, target_key, author, comment,
                content_text, sha256_hex, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                revision_id,
                target_kind,
                target_key,
                author,
                comment,
                content_text,
                sha,
                now,
            ],
        )?;
    }
    Ok(ConfigRevisionRecord {
        revision_id,
        target_kind: target_kind.to_string(),
        target_key: target_key.to_string(),
        author: author.to_string(),
        comment: comment.to_string(),
        content_text: content_text.to_string(),
        sha256_hex: sha,
        created_at_ms: now,
    })
}

fn map_revision_row(row: &Row<'_>) -> rusqlite::Result<ConfigRevisionRecord> {
    Ok(ConfigRevisionRecord {
        revision_id: row.get(0)?,
        target_kind: row.get(1)?,
        target_key: row.get(2)?,
        author: row.get(3)?,
        comment: row.get(4)?,
        content_text: row.get(5)?,
        sha256_hex: row.get(6)?,
        created_at_ms: row.get(7)?,
    })
}

pub fn register_config_editor_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "studio_config",
        "Live TOML config & SKILL.md editor with schema validation, secret redaction, unified diff, and rollback",
    );
    registry.register_schema(
        "UnifiedDiffResult",
        json!({
            "type": "object",
            "required": ["identical", "added_lines", "removed_lines", "unified_patch"],
            "properties": {
                "identical": { "type": "boolean" },
                "added_lines": { "type": "integer" },
                "removed_lines": { "type": "integer" },
                "unchanged_lines": { "type": "integer" },
                "unified_patch": { "type": "string" }
            }
        }),
    );
}

pub fn register_config_editor_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/studio/config/toml", handle_get_active_toml)
        .operation_id("get_active_toml_config")
        .summary("Fetch the active AgentConfig TOML document with secrets redacted")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/studio/config/validate", handle_validate_toml)
        .operation_id("validate_toml_config")
        .summary("Validate candidate TOML syntax and AgentConfig schema invariants")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/studio/config/diff", handle_preview_toml_diff)
        .operation_id("preview_toml_unified_diff")
        .summary("Compute LCS unified diff and HTML diff table against active TOML config")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .response_schema("UnifiedDiffResult", HttpStatus::OK, "Unified diff preview");

    router
        .put("/api/v1/studio/config/toml", handle_save_toml_config)
        .operation_id("save_toml_config")
        .summary("Validate and commit a new TOML configuration revision with optimistic SHA-256 guard")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin));

    router
        .patch("/api/v1/studio/config/toml", handle_patch_toml_keys)
        .operation_id("patch_toml_dotted_keys")
        .summary("Apply format-preserving dotted-key patches using toml_edit")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin));

    router
        .get("/api/v1/studio/config/revisions", handle_list_revisions)
        .operation_id("list_config_revisions")
        .summary("List immutable TOML config and SKILL.md revision history")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("target_kind", ParamScalarType::String, false, "agent_toml or skill_markdown")
        .query_param("target_key", ParamScalarType::String, false, "Target key filter");

    router
        .post(
            "/api/v1/studio/config/revisions/:revision_id/rollback",
            handle_rollback_revision,
        )
        .operation_id("rollback_config_revision")
        .summary("Roll back active TOML or skill manifest to a historical revision")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin));

    router
        .get("/api/v1/studio/skills", handle_list_skills)
        .operation_id("list_studio_skills")
        .summary("List latest SKILL.md manifests managed through Studio")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/studio/skills/:skill_key", handle_get_skill)
        .operation_id("get_studio_skill")
        .summary("Fetch and parse a SKILL.md manifest by key")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .put("/api/v1/studio/skills/:skill_key", handle_save_skill)
        .operation_id("save_studio_skill")
        .summary("Validate YAML frontmatter and save a versioned SKILL.md manifest")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/studio/config/diff.html", handle_render_diff_html)
        .operation_id("render_config_diff_html")
        .summary("Render a server-side HTML diff table comparing proposed vs active TOML")
        .tag("studio_config")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .custom_response("string", "text/html", HttpStatus::OK, "HTML diff fragment");
}

async fn handle_get_active_toml(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let rev = load_latest_revision_or_seed(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
    )?;
    let redacted = redact_toml_secrets(&rev.content_text)?;
    Ok(ApiEnvelope::new(
        json!({
            "revision_id": rev.revision_id,
            "sha256_hex": rev.sha256_hex,
            "author": rev.author,
            "comment": rev.comment,
            "updated_at_ms": rev.created_at_ms,
            "toml_text": redacted,
        }),
        ctx.request_id(),
    ))
}

async fn handle_validate_toml(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let req: ValidateTomlRequest = ctx.json()?;
    let violations = validate_agent_toml_schema(&req.toml_text);
    Ok(ApiEnvelope::new(
        json!({
            "valid": violations.is_empty(),
            "violation_count": violations.len(),
            "violations": violations,
        }),
        ctx.request_id(),
    ))
}

async fn handle_preview_toml_diff(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<UnifiedDiffResult>> {
    let req: PreviewTomlDiffRequest = ctx.json()?;
    let current = load_latest_revision_or_seed(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
    )?;
    let cur_redacted = redact_toml_secrets(&current.content_text)?;
    let prop_restored = restore_redacted_toml_secrets(&current.content_text, &req.proposed_toml)?;
    let prop_redacted = redact_toml_secrets(&prop_restored)?;
    let diff = compute_unified_diff(
        ACTIVE_TOML_TARGET_KEY,
        ACTIVE_TOML_TARGET_KEY,
        &cur_redacted,
        &prop_redacted,
        req.context_lines.unwrap_or(3),
    );
    Ok(ApiEnvelope::new(diff, ctx.request_id()))
}

async fn handle_render_diff_html(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let req: PreviewTomlDiffRequest = ctx.json()?;
    let current = load_latest_revision_or_seed(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
    )?;
    let cur_redacted = redact_toml_secrets(&current.content_text)?;
    let prop_restored = restore_redacted_toml_secrets(&current.content_text, &req.proposed_toml)?;
    let prop_redacted = redact_toml_secrets(&prop_restored)?;
    let diff = compute_unified_diff(
        ACTIVE_TOML_TARGET_KEY,
        ACTIVE_TOML_TARGET_KEY,
        &cur_redacted,
        &prop_redacted,
        req.context_lines.unwrap_or(3),
    );
    Ok(HttpResponse::html(
        HttpStatus::OK,
        render_diff_html_fragment(&diff),
    ))
}

async fn handle_save_toml_config(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let principal = ctx.require_role(AccessRole::Admin)?.clone();
    let req: SaveTomlConfigRequest = ctx.json()?;
    let current = load_latest_revision_or_seed(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
    )?;
    if let Some(ref expected) = req.expected_base_sha256
        && expected != &current.sha256_hex
    {
        return Err(ControlPlaneError::conflict(format!(
            "optimistic lock mismatch: active sha256 is `{}`, expected `{expected}`",
            current.sha256_hex
        )));
    }

    let restored = restore_redacted_toml_secrets(&current.content_text, &req.toml_text)?;
    let violations = validate_agent_toml_schema(&restored);
    if !violations.is_empty() {
        return Err(ControlPlaneError::validation(
            "AgentConfig TOML validation failed",
            violations,
        ));
    }

    let comment = req
        .comment
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Updated via Studio Config Editor");
    let saved = persist_revision(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
        &principal.subject,
        comment,
        &restored,
    )?;
    ctx.state.sse_hub.publish_json(
        "config.updated",
        "config.updated",
        &json!({
            "revision_id": saved.revision_id,
            "sha256_hex": saved.sha256_hex,
            "author": saved.author,
        }),
    );

    Ok(ApiEnvelope::new(
        json!({
            "revision_id": saved.revision_id,
            "sha256_hex": saved.sha256_hex,
            "toml_text": redact_toml_secrets(&saved.content_text)?,
        }),
        ctx.request_id(),
    ))
}

async fn handle_patch_toml_keys(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let principal = ctx.require_role(AccessRole::Admin)?.clone();
    let req: PatchTomlKeysRequest = ctx.json()?;
    if req.patches.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "`patches` map must contain at least one dotted key",
        ));
    }
    let current = load_latest_revision_or_seed(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
    )?;
    let patched = apply_toml_dotted_patches(&current.content_text, &req.patches)?;
    let violations = validate_agent_toml_schema(&patched);
    if !violations.is_empty() {
        return Err(ControlPlaneError::validation(
            "patched TOML failed AgentConfig validation",
            violations,
        ));
    }

    let comment = req
        .comment
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Dotted-key patch via Control Plane");
    let saved = persist_revision(
        &ctx.state.store,
        ACTIVE_TOML_TARGET_KIND,
        ACTIVE_TOML_TARGET_KEY,
        &principal.subject,
        comment,
        &patched,
    )?;
    Ok(ApiEnvelope::new(
        json!({
            "revision_id": saved.revision_id,
            "sha256_hex": saved.sha256_hex,
            "toml_text": redact_toml_secrets(&saved.content_text)?,
        }),
        ctx.request_id(),
    ))
}

async fn handle_list_revisions(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let kind = ctx
        .request
        .query
        .get("target_kind")
        .unwrap_or(ACTIVE_TOML_TARGET_KIND);
    let key_filter = ctx.request.query.get("target_key");
    let conn = ctx.state.store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT revision_id, target_kind, target_key, author, comment,
                LENGTH(content_text), sha256_hex, created_at_ms
         FROM cp_config_revisions
         WHERE target_kind = ?1 AND (?2 IS NULL OR target_key = ?2)
         ORDER BY created_at_ms DESC, rowid DESC LIMIT 100",
    )?;
    let items = stmt
        .query_map(params![kind, key_filter], |r| {
            let len: i64 = r.get(5)?;
            Ok(ConfigRevisionSummary {
                revision_id: r.get(0)?,
                target_kind: r.get(1)?,
                target_key: r.get(2)?,
                author: r.get(3)?,
                comment: r.get(4)?,
                byte_len: usize::try_from(len.max(0)).unwrap_or(0),
                sha256_hex: r.get(6)?,
                created_at_ms: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(ApiEnvelope::new(
        json!({ "count": items.len(), "revisions": items }),
        ctx.request_id(),
    ))
}

async fn handle_rollback_revision(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ConfigRevisionSummary>> {
    let principal = ctx.require_role(AccessRole::Admin)?.clone();
    let rev_id = ctx.path_param("revision_id")?;
    let target_rev = {
        let conn = ctx.state.store.lock_conn();
        conn.query_row(
            "SELECT revision_id, target_kind, target_key, author, comment,
                    content_text, sha256_hex, created_at_ms
             FROM cp_config_revisions WHERE revision_id = ?1",
            [rev_id],
            map_revision_row,
        )
        .optional()?
        .ok_or_else(|| ControlPlaneError::not_found(format!("config revision `{rev_id}`")))?
    };

    let comment = format!("Rollback to revision {}", target_rev.revision_id);
    let saved = persist_revision(
        &ctx.state.store,
        &target_rev.target_kind,
        &target_rev.target_key,
        &principal.subject,
        &comment,
        &target_rev.content_text,
    )?;

    Ok(CreatedEnvelope::new(
        ConfigRevisionSummary {
            revision_id: saved.revision_id,
            target_kind: saved.target_kind,
            target_key: saved.target_key,
            author: saved.author,
            comment: saved.comment,
            sha256_hex: saved.sha256_hex,
            byte_len: saved.content_text.len(),
            created_at_ms: saved.created_at_ms,
        },
        ctx.request_id(),
        None,
    ))
}

async fn handle_list_skills(ctx: RequestContext<ControlPlaneState>) -> CpResult<ApiEnvelope<Value>> {
    let conn = ctx.state.store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT r.target_key, r.revision_id, r.content_text, r.sha256_hex, r.created_at_ms
         FROM cp_config_revisions r
         WHERE r.target_kind = ?1
           AND r.rowid = (
               SELECT MAX(r2.rowid) FROM cp_config_revisions r2
               WHERE r2.target_kind = ?1 AND r2.target_key = r.target_key
           )
         ORDER BY r.target_key ASC",
    )?;
    let rows = stmt
        .query_map([SKILL_TARGET_KIND], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut skills = Vec::with_capacity(rows.len());
    for (key, rev_id, md, sha, ts) in rows {
        if let Ok(parsed) = parse_and_validate_skill_markdown(&key, &md) {
            skills.push(json!({
                "skill_key": key,
                "revision_id": rev_id,
                "sha256_hex": sha,
                "updated_at_ms": ts,
                "skill": parsed,
            }));
        }
    }
    Ok(ApiEnvelope::new(
        json!({ "count": skills.len(), "skills": skills }),
        ctx.request_id(),
    ))
}

async fn handle_get_skill(ctx: RequestContext<ControlPlaneState>) -> CpResult<ApiEnvelope<Value>> {
    let skill_key = ctx.path_param("skill_key")?;
    let rev = load_latest_revision_or_seed(&ctx.state.store, SKILL_TARGET_KIND, skill_key)?;
    let parsed = parse_and_validate_skill_markdown(skill_key, &rev.content_text)?;
    Ok(ApiEnvelope::new(
        json!({
            "revision_id": rev.revision_id,
            "sha256_hex": rev.sha256_hex,
            "markdown_text": rev.content_text,
            "parsed": parsed,
        }),
        ctx.request_id(),
    ))
}

async fn handle_save_skill(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<Value>> {
    let principal = ctx.require_role(AccessRole::Operator)?.clone();
    let skill_key = ctx.path_param("skill_key")?.to_string();
    if !skill_key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err(ControlPlaneError::single_violation(
            "skill_key",
            "invalid_skill_key",
            "skill_key may only contain ASCII letters, digits, hyphens, or underscores",
        ));
    }
    let req: SaveSkillRequest = ctx.json()?;
    let parsed = parse_and_validate_skill_markdown(&skill_key, &req.markdown_text)?;
    let comment = req
        .comment
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Saved SKILL.md via Studio");
    let saved = persist_revision(
        &ctx.state.store,
        SKILL_TARGET_KIND,
        &skill_key,
        &principal.subject,
        comment,
        &req.markdown_text,
    )?;

    Ok(CreatedEnvelope::new(
        json!({
            "revision_id": saved.revision_id,
            "sha256_hex": saved.sha256_hex,
            "skill": parsed,
        }),
        ctx.request_id(),
        Some(format!("/api/v1/studio/skills/{skill_key}")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_secret_redaction_dotted_patch_unified_diff_and_skill_parser() {
        let raw = r#"
# Top comment preserved
timezone = "UTC"
api_key = "sk-live-super-secret"

[tracking]
enabled = true
context_max_items = 5
"#;
        let redacted = redact_toml_secrets(raw).unwrap();
        assert!(redacted.contains(REDACTED_SECRET_SENTINEL));
        assert!(!redacted.contains("sk-live-super-secret"));
        assert!(redacted.contains("# Top comment preserved"));

        let mut patches = BTreeMap::new();
        patches.insert("tracking.context_max_items".to_string(), json!(12));
        let patched = apply_toml_dotted_patches(&redacted, &patches).unwrap();
        let restored = restore_redacted_toml_secrets(raw, &patched).unwrap();
        assert!(restored.contains("sk-live-super-secret"));
        assert!(restored.contains("context_max_items = 12"));
        assert!(validate_agent_toml_schema(&restored).is_empty());

        let diff = compute_unified_diff("settings.toml", "settings.toml", raw, &restored, 2);
        assert!(!diff.identical);
        assert_eq!(diff.added_lines, 1);
        assert_eq!(diff.removed_lines, 1);
        assert!(diff.unified_patch.contains("+context_max_items = 12"));

        let skill_md = "---\nname: deploy-audit\ndescription: Verify release gates\ntriggers:\n  - /audit\n---\n# Instructions\nRun cargo check first.\n";
        let skill = parse_and_validate_skill_markdown("deploy-audit", skill_md).unwrap();
        assert_eq!(skill.name, "deploy-audit");
        assert_eq!(skill.triggers, vec!["/audit"]);
    }
}
