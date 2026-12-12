use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use rig_agent::AgentBuilder;
use rig_core::completion::OnUnsupported;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::warn;

use crate::config::AgentConfig;
use crate::patrol::{extract_json_object, parse_hhmm_minutes};
use crate::skills::is_valid_slug;
use crate::store::{ArchiveEvidence, ArchiveProgress, ArchiveRunRecord, Store, now_ms};
use crate::subagents::providers::ModelRegistry;

use super::indexer::parse_daily_date;
use super::markdown::{HeadingScanner, append_block, section_body, section_range};
use super::{MemoryRepo, MemorySystem};

const UNVERIFIED: &str = "[待核实/群聊线索]";
const PENDING_HEADING: &str = "待核实线索（群聊提取）";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchivistPlan {
    pub ops: Vec<MemoryWriteOp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyEntryDraft {
    pub content: String,
    #[serde(default)]
    pub is_owner_verified: bool,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityFolder {
    People,
    Projects,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum CoreDocTarget {
    #[serde(rename = "MEMORY.md")]
    Memory,
    #[serde(rename = "USER_CONTEXT.md")]
    UserContext,
    #[serde(rename = "ALIGNMENT.md")]
    Alignment,
    #[serde(rename = "PROACTIVITY.md")]
    Proactivity,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionWriteMode {
    #[default]
    Merge,
    Append,
    Replace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemoryWriteOp {
    AppendDaily {
        date: String,
        entries: Vec<DailyEntryDraft>,
    },
    UpsertEntitySection {
        folder: EntityFolder,
        slug: String,
        heading: String,
        body_markdown: String,
        #[serde(default)]
        mode: SectionWriteMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_section_markdown: Option<String>,
        #[serde(default)]
        is_owner_verified: bool,
        #[serde(default)]
        evidence_user_msg_ids: Vec<String>,
    },
    UpdateCoreDoc {
        target: CoreDocTarget,
        section_heading: String,
        body_markdown: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<SectionWriteMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_section_markdown: Option<String>,
        #[serde(default)]
        evidence_user_msg_ids: Vec<String>,
    },
}

#[derive(Debug, Default, Serialize)]
pub struct WriteOutcome {
    pub files_touched: Vec<String>,
    pub git_commit_sha: Option<String>,
    pub rejected_ops: usize,
}

#[derive(Serialize, Deserialize)]
struct FileEdit {
    original: Option<String>,
    edited: String,
}

#[derive(Serialize, Deserialize)]
struct PreparedChanges {
    files: BTreeMap<String, FileEdit>,
    rejected_ops: usize,
}

pub struct WriteGate<'a> {
    repo: &'a MemoryRepo,
    seen_docs: Option<&'a BTreeMap<String, String>>,
}

impl<'a> WriteGate<'a> {
    pub fn new(repo: &'a MemoryRepo) -> Self {
        Self {
            repo,
            seen_docs: None,
        }
    }

    pub fn with_seen_docs(repo: &'a MemoryRepo, seen_docs: &'a BTreeMap<String, String>) -> Self {
        Self {
            repo,
            seen_docs: Some(seen_docs),
        }
    }

    pub fn validate_and_apply(
        &self,
        plan: &ArchivistPlan,
        verified_user_ids: &HashSet<String>,
        date: Date,
    ) -> Result<WriteOutcome> {
        let _lock = self.repo.lock_for_write()?;
        self.repo.ensure_initialized_locked()?;
        let changes = self.validate(plan, verified_user_ids)?;
        if !changes.files.is_empty() {
            self.repo.snapshot_manual_edits()?;
        }
        self.apply_prepared(
            &changes,
            date,
            &uuid::Uuid::now_v7().to_string(),
            self.repo.should_commit(),
        )
    }

    fn validate(
        &self,
        plan: &ArchivistPlan,
        verified_user_ids: &HashSet<String>,
    ) -> Result<PreparedChanges> {
        let mut files = BTreeMap::new();
        let mut rejected_ops = 0;
        for op in &plan.ops {
            if !self.apply_op(&mut files, op, verified_user_ids)? {
                rejected_ops += 1;
            }
        }
        files
            .retain(|_, edit: &mut FileEdit| edit.original.as_deref().unwrap_or("") != edit.edited);
        Ok(PreparedChanges {
            files,
            rejected_ops,
        })
    }

    fn apply_prepared(
        &self,
        changes: &PreparedChanges,
        date: Date,
        run_id: &str,
        needs_git: bool,
    ) -> Result<WriteOutcome> {
        let files_touched: Vec<_> = changes.files.keys().cloned().collect();
        let mut outcome = WriteOutcome {
            files_touched,
            rejected_ops: changes.rejected_ops,
            ..WriteOutcome::default()
        };
        if needs_git
            && !changes.files.is_empty()
            && let Some(commit) = self.repo.find_archive_commit(run_id)?
        {
            outcome.git_commit_sha = Some(commit);
            return Ok(outcome);
        }

        let mut prepared = Vec::with_capacity(changes.files.len());
        for (relative, edit) in &changes.files {
            let path = self.repo.markdown_path(Path::new(relative), false)?;
            let current = read_existing(&path)?;
            if current.as_deref() == Some(edit.edited.as_str()) {
                continue;
            }
            let merged = if current == edit.original {
                edit.edited.clone()
            } else {
                merge_journal_edit(edit, current.as_deref()).with_context(|| {
                    format!("manual edit in {relative} conflicts with pending archive {run_id}")
                })?
            };
            if current.as_deref() == Some(&merged) {
                continue;
            }
            let parent = path.parent().context("invalid Markdown parent")?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            if let Ok(metadata) = fs::metadata(&path) {
                tmp.as_file().set_permissions(metadata.permissions())?;
            }
            tmp.write_all(merged.as_bytes())?;
            tmp.as_file().sync_all()?;
            prepared.push((relative, path, current, tmp));
        }
        for (relative, path, expected, tmp) in prepared {
            ensure!(
                read_existing(&path)? == expected,
                "manual edit in {relative} conflicts with pending archive {run_id}"
            );
            tmp.persist(path)?;
        }
        if needs_git {
            outcome.git_commit_sha =
                self.repo
                    .commit_archive(date, &outcome.files_touched, run_id)?;
        }
        Ok(outcome)
    }

    fn apply_op(
        &self,
        files: &mut BTreeMap<String, FileEdit>,
        op: &MemoryWriteOp,
        verified: &HashSet<String>,
    ) -> Result<bool> {
        let has_owner_evidence =
            |ids: &[String]| !ids.is_empty() && ids.iter().all(|id| verified.contains(id));
        match op {
            MemoryWriteOp::UpdateCoreDoc {
                target,
                section_heading,
                body_markdown,
                mode,
                base_section_markdown,
                evidence_user_msg_ids,
            } => {
                if !has_owner_evidence(evidence_user_msg_ids)
                    || !valid_section(section_heading, body_markdown)
                {
                    warn!(
                        ?target,
                        "WriteGate rejected a core update without valid section and authenticated chat evidence"
                    );
                    return Ok(false);
                }
                let path = match target {
                    CoreDocTarget::Memory => "MEMORY.md",
                    CoreDocTarget::UserContext => "USER_CONTEXT.md",
                    CoreDocTarget::Alignment => "ALIGNMENT.md",
                    CoreDocTarget::Proactivity => "PROACTIVITY.md",
                };
                let seen_docs = self.seen_docs;
                let doc = self.edit_file(files, path)?;
                match mode {
                    None | Some(SectionWriteMode::Merge | SectionWriteMode::Append) => {
                        merge_section(doc, section_heading, body_markdown);
                    }
                    Some(SectionWriteMode::Replace) => {
                        if !can_replace_section(
                            path,
                            section_heading,
                            doc,
                            seen_docs,
                            base_section_markdown.as_deref(),
                        ) {
                            warn!(
                                path,
                                heading = section_heading,
                                "WriteGate rejected whole-section core replace without matching read snapshot"
                            );
                            return Ok(false);
                        }
                        upsert_section(doc, section_heading, body_markdown);
                    }
                }
            }
            MemoryWriteOp::UpsertEntitySection {
                folder,
                slug,
                heading,
                body_markdown,
                mode,
                base_section_markdown,
                is_owner_verified,
                evidence_user_msg_ids,
            } => {
                if !is_valid_slug(slug) {
                    warn!(?folder, "WriteGate rejected invalid entity slug");
                    return Ok(false);
                }
                let folder = match folder {
                    EntityFolder::People => "people",
                    EntityFolder::Projects => "projects",
                };
                let rel_path = format!("{folder}/{slug}.md");
                if *is_owner_verified && has_owner_evidence(evidence_user_msg_ids) {
                    if !valid_section(heading, body_markdown) {
                        warn!(folder, "WriteGate rejected invalid entity section");
                        return Ok(false);
                    }
                    let seen_docs = self.seen_docs;
                    let doc = self.edit_file(files, &rel_path)?;
                    match mode {
                        SectionWriteMode::Merge | SectionWriteMode::Append => {
                            merge_section(doc, heading, body_markdown);
                        }
                        SectionWriteMode::Replace => {
                            if !can_replace_section(
                                &rel_path,
                                heading,
                                doc,
                                seen_docs,
                                base_section_markdown.as_deref(),
                            ) {
                                warn!(
                                    path = %rel_path,
                                    heading,
                                    "WriteGate rejected whole-section entity replace because model did not read current section version"
                                );
                                return Ok(false);
                            }
                            upsert_section(doc, heading, body_markdown);
                        }
                    }
                } else {
                    let doc = self.edit_file(files, &rel_path)?;
                    let pending = body_markdown
                        .split(['\n', '\r'])
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| format!("> {UNVERIFIED} {}", line.trim()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !pending.is_empty() {
                        append_pending(doc, &pending);
                    }
                }
            }
            MemoryWriteOp::AppendDaily { date, entries } => {
                if parse_daily_date(date).is_none() {
                    warn!("WriteGate rejected invalid daily note date");
                    return Ok(false);
                }
                let doc = self.edit_file(files, &format!("memory/{date}.md"))?;
                for entry in entries {
                    let verified =
                        entry.is_owner_verified && has_owner_evidence(&entry.evidence_ids);
                    let mut lines = entry
                        .content
                        .split(['\n', '\r'])
                        .map(str::trim)
                        .filter(|line| !line.is_empty());
                    let Some(first) = lines.next() else { continue };
                    let mut block = if verified {
                        format!("- {first}")
                    } else {
                        format!("- {UNVERIFIED} {first}")
                    };
                    for line in lines {
                        block.push_str(if verified {
                            "\n  "
                        } else {
                            "\n  [待核实/群聊线索] "
                        });
                        block.push_str(line);
                    }
                    if !contains_block(doc, &block) {
                        append_block(doc, &block);
                    }
                }
            }
        }
        Ok(true)
    }

    fn edit_file<'b>(
        &self,
        files: &'b mut BTreeMap<String, FileEdit>,
        name: &str,
    ) -> Result<&'b mut String> {
        if !files.contains_key(name) {
            let path = self.repo.markdown_path(Path::new(name), false)?;
            let original = read_existing(&path)?;
            files.insert(
                name.to_string(),
                FileEdit {
                    edited: original.clone().unwrap_or_default(),
                    original,
                },
            );
        }
        Ok(&mut files.get_mut(name).context("lost memory file edit")?.edited)
    }
}

/// Replay journal changes section by section. A manually edited, unrelated section
/// may coexist with either the old or the already-applied version of each change.
fn merge_journal_edit(edit: &FileEdit, current: Option<&str>) -> Result<String> {
    let current = current.context("journalled file was removed")?;
    let original = edit.original.as_deref().unwrap_or_default();
    fn sections(doc: &str) -> Vec<((usize, &str), std::ops::Range<usize>)> {
        let mut scanner = HeadingScanner::default();
        let mut starts = vec![((0, ""), 0)];
        let mut offset = 0;
        for line in doc.split_inclusive('\n') {
            if let Some(heading) = scanner.heading(line) {
                starts.push((heading, offset));
            }
            offset += line.len();
        }
        starts
            .iter()
            .enumerate()
            .map(|(i, &(key, start))| {
                (
                    key,
                    start..starts.get(i + 1).map_or(doc.len(), |entry| entry.1),
                )
            })
            .collect()
    }
    let before = sections(original);
    let mut merged = current.to_owned();
    for (key, range) in sections(&edit.edited) {
        let new = &edit.edited[range];
        let old = before
            .iter()
            .find(|(k, _)| k == &key)
            .map(|(_, r)| &original[r.clone()]);
        if old.unwrap_or_default().trim_end() == new.trim_end() {
            continue;
        }
        let candidates = sections(&merged)
            .into_iter()
            .filter(|(k, _)| k == &key)
            .map(|(_, r)| r)
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [range] if merged[range.clone()].trim_end() == new.trim_end() => {}
            [range] if merged[range.clone()].trim_end() == old.unwrap_or_default().trim_end() => {
                merged.replace_range(range.clone(), new);
            }
            [] if old.is_none() => append_block(&mut merged, new),
            _ => anyhow::bail!("section {:?} changed since it was prepared", key.1),
        }
    }
    Ok(merged)
}

fn read_existing(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn valid_section(heading: &str, body: &str) -> bool {
    let heading = heading.trim();
    if heading.is_empty() || heading.chars().any(char::is_control) || heading.len() > 200 {
        return false;
    }
    let mut scanner = HeadingScanner::default();
    body.lines()
        .all(|line| !line.contains('\r') && scanner.heading(line).is_none())
        && !scanner.in_fence()
}

fn contains_block(doc: &str, block: &str) -> bool {
    doc.trim_end().split("\n\n").any(|part| part == block)
}

fn upsert_section(doc: &mut String, heading: &str, body: &str) {
    let heading = heading.trim();
    let section = format!("## {heading}\n\n{}\n\n", body.trim());
    if let Some(range) = section_range(doc, heading) {
        doc.replace_range(range, &section);
    } else {
        append_block(doc, &section);
    }
}

fn can_replace_section(
    rel_path: &str,
    heading: &str,
    current_doc: &str,
    seen_docs: Option<&BTreeMap<String, String>>,
    base_section_markdown: Option<&str>,
) -> bool {
    let heading = heading.trim();
    let current = section_body(current_doc, heading);
    let matches_base = |base: &str| current.unwrap_or("") == base.trim();
    if let Some(seen) = seen_docs.and_then(|map| map.get(rel_path)) {
        if section_body(seen, heading) != current {
            return false;
        }
        return base_section_markdown.is_none_or(matches_base);
    }
    if let Some(expected) = base_section_markdown {
        return matches_base(expected);
    }
    matches!(current, None | Some("" | "无" | "无。" | "暂无" | "暂无。"))
}

fn normalize_fact_line(line: &str) -> &str {
    let trimmed = line.trim();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map_or(trimmed, str::trim)
}

fn merge_section(doc: &mut String, heading: &str, new_body: &str) {
    let heading = heading.trim();
    let incoming = new_body.trim();
    if incoming.is_empty() {
        return;
    }
    let Some(existing_raw) = section_body(doc, heading).map(str::to_owned) else {
        upsert_section(doc, heading, incoming);
        return;
    };
    if matches!(
        existing_raw.as_str(),
        "" | "无" | "无。" | "暂无" | "暂无。"
    ) {
        upsert_section(doc, heading, incoming);
        return;
    }

    let existing_norms: HashSet<&str> = existing_raw
        .lines()
        .map(normalize_fact_line)
        .filter(|line| !line.is_empty())
        .collect();
    if incoming
        .lines()
        .map(normalize_fact_line)
        .filter(|line| !line.is_empty())
        .all(|line| existing_norms.contains(line))
    {
        return;
    }

    let existing_is_bullets = existing_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .all(|l| {
            let t = l.trim_start();
            t.starts_with("- ") || t.starts_with("* ") || l.starts_with("  ")
        });
    let incoming_is_simple_lines = incoming
        .lines()
        .filter(|l| !l.trim().is_empty())
        .all(|l| !l.trim_start().starts_with("###"));

    let mut merged = existing_raw.clone();
    if existing_is_bullets && incoming_is_simple_lines {
        let mut seen: HashSet<String> = existing_norms.into_iter().map(str::to_owned).collect();
        for raw_line in incoming.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let norm = normalize_fact_line(trimmed);
            if !seen.insert(norm.to_owned()) {
                continue;
            }
            merged.push('\n');
            if trimmed.starts_with("- ") || trimmed.starts_with("* ") || raw_line.starts_with("  ")
            {
                merged.push_str(trimmed);
            } else {
                merged.push_str("- ");
                merged.push_str(trimmed);
            }
        }
    } else {
        for block in incoming
            .split("\n\n")
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            let already_present = merged
                .split("\n\n")
                .map(str::trim)
                .any(|existing_part| existing_part == block);
            if !already_present {
                merged.push_str("\n\n");
                merged.push_str(block);
            }
        }
    }
    if let Some(range) = section_range(doc, heading) {
        let end = range.start + doc[range].trim_end().len();
        doc.insert_str(end, &merged[existing_raw.len()..]);
    }
}

fn append_pending(doc: &mut String, pending: &str) {
    if let Some(range) = section_range(doc, PENDING_HEADING) {
        if !contains_block(&doc[range.clone()], pending) {
            let mut section = doc[range.clone()].to_owned();
            append_block(&mut section, pending);
            section.push('\n');
            doc.replace_range(range, &section);
        }
    } else {
        upsert_section(doc, PENDING_HEADING, pending);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveTrigger {
    Idle,
    Nightly,
    Manual,
}

impl ArchiveTrigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Nightly => "nightly",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ArchiveOutcome {
    pub trigger: ArchiveTrigger,
    pub date: Date,
    pub from_chat_rowid: i64,
    pub to_chat_rowid: i64,
    pub dry_run: bool,
    pub plan: ArchivistPlan,
    pub applied: Option<WriteOutcome>,
}

struct ArchiveBatch {
    trigger: ArchiveTrigger,
    date: Date,
    from: ArchiveProgress,
    to: ArchiveProgress,
    clear_revision: i64,
    evidence: Vec<ArchiveEvidence>,
    existing_daily: String,
    existing_core_docs: BTreeMap<String, String>,
    existing_entity_docs: BTreeMap<String, String>,
    seen_docs: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct PendingArchive {
    run_id: String,
    trigger: ArchiveTrigger,
    date: Date,
    from: ArchiveProgress,
    to: ArchiveProgress,
    plan: ArchivistPlan,
    changes: PreparedChanges,
    needs_git: bool,
}

impl PendingArchive {
    fn outcome(self, applied: WriteOutcome) -> ArchiveOutcome {
        ArchiveOutcome {
            trigger: self.trigger,
            date: self.date,
            from_chat_rowid: self.from.chat_rowid,
            to_chat_rowid: self.to.chat_rowid,
            dry_run: false,
            plan: self.plan,
            applied: Some(applied),
        }
    }
}

#[derive(Clone)]
pub struct MemoryArchivist {
    cfg: AgentConfig,
    memory: Arc<MemorySystem>,
    store: Store,
    models: ModelRegistry,
}

impl MemoryArchivist {
    pub fn new(
        cfg: AgentConfig,
        memory: Arc<MemorySystem>,
        store: Store,
        models: ModelRegistry,
    ) -> Self {
        Self {
            cfg,
            memory,
            store,
            models,
        }
    }

    pub async fn run_if_due(&self) -> Result<Option<ArchiveOutcome>> {
        self.run(false, false).await
    }

    pub async fn run_manual(&self, dry_run: bool) -> Result<Option<ArchiveOutcome>> {
        ensure!(self.cfg.memory.enabled, "memory is disabled");
        self.run(true, dry_run).await
    }

    async fn run(&self, manual: bool, dry_run: bool) -> Result<Option<ArchiveOutcome>> {
        if !self.cfg.memory.enabled {
            return Ok(None);
        }
        let archivist = self.clone();
        let (recovered, batch) = tokio::task::spawn_blocking(move || {
            if !dry_run && let Some(outcome) = archivist.resume_pending()? {
                return Ok::<_, anyhow::Error>((Some(outcome), None));
            }
            archivist.memory.refresh_context();
            Ok((None, archivist.batch_at(manual, now_ms())?))
        })
        .await
        .context("memory archive input task failed")??;
        if recovered.is_some() {
            return Ok(recovered);
        }
        let Some(batch) = batch else {
            return Ok(None);
        };
        if self.store.archive_clear_revision()? != batch.clear_revision {
            return Ok(None);
        }
        let plan = if batch.evidence.is_empty() {
            ArchivistPlan::default()
        } else {
            self.plan(&batch).await?
        };

        let outcome = ArchiveOutcome {
            trigger: batch.trigger,
            date: batch.date,
            from_chat_rowid: batch.from.chat_rowid,
            to_chat_rowid: batch.to.chat_rowid,
            dry_run,
            plan,
            applied: None,
        };
        if dry_run {
            return Ok(Some(outcome));
        }
        let archivist = self.clone();
        tokio::task::spawn_blocking(move || archivist.apply(batch, outcome))
            .await
            .context("memory archive write task failed")?
    }

    fn batch_at(&self, manual: bool, at_ms: i64) -> Result<Option<ArchiveBatch>> {
        let tz = TimeZone::get(&self.cfg.timezone).unwrap_or(TimeZone::UTC);
        let now = Timestamp::from_millisecond(at_ms)?.to_zoned(tz.clone());
        let date = now.date();
        let clear_revision = self.store.archive_clear_revision()?;
        let from = self.store.archive_progress()?;
        let date_string = date.to_string();
        let after_nightly_time = parse_hhmm_minutes(&self.cfg.memory.archivist_cron_time)
            .is_some_and(|nightly| i32::from(now.hour()) * 60 + i32::from(now.minute()) >= nightly);
        let trigger = if manual {
            ArchiveTrigger::Manual
        } else if after_nightly_time && from.nightly_date.as_deref() != Some(date_string.as_str()) {
            ArchiveTrigger::Nightly
        } else if self.chat_is_idle(from.chat_rowid, at_ms)? {
            ArchiveTrigger::Idle
        } else {
            return Ok(None);
        };

        let mut chat = self.store.archive_chat(from.chat_rowid)?;
        let digest = self.store.archive_digest(from.digest_id)?;
        let patrol = self.store.archive_patrol(from.patrol_rowid)?;
        let to = ArchiveProgress {
            chat_rowid: chat.last().map_or(from.chat_rowid, |r| r.rowid),
            digest_id: digest.last().map_or(from.digest_id, |r| r.rowid),
            patrol_rowid: patrol.last().map_or(from.patrol_rowid, |r| r.rowid),
            nightly_date: if trigger == ArchiveTrigger::Nightly {
                Some(date_string)
            } else {
                from.nightly_date.clone()
            },
        };
        if trigger != ArchiveTrigger::Idle {
            let day_start = date
                .at(0, 0, 0, 0)
                .to_zoned(tz)?
                .timestamp()
                .as_millisecond();
            let existing: HashSet<_> = chat.iter().map(|row| row.id.clone()).collect();
            chat.extend(
                self.store
                    .archive_reviewed_today(day_start, at_ms)?
                    .into_iter()
                    .filter(|row| !existing.contains(&row.id)),
            );
        }
        chat.extend(digest);
        chat.extend(patrol);
        let existing_daily = self
            .memory
            .repo
            .read_prefix(&format!("memory/{date}.md"), 4096)
            .unwrap_or_default();
        let (existing_core_docs, existing_entity_docs, seen_docs) =
            collect_archivist_snapshots(&self.memory.repo, &chat);
        Ok(Some(ArchiveBatch {
            trigger,
            date,
            from,
            to,
            clear_revision,
            evidence: chat,
            existing_daily,
            existing_core_docs,
            existing_entity_docs,
            seen_docs,
        }))
    }

    fn idle_ms(&self) -> i64 {
        i64::try_from(self.cfg.memory.archivist_idle_secs.saturating_mul(1000)).unwrap_or(i64::MAX)
    }

    fn chat_is_idle(&self, after_rowid: i64, at_ms: i64) -> Result<bool> {
        if self.memory.has_active_user_turn() {
            return Ok(false);
        }
        self.store
            .unarchived_chat_is_idle(after_rowid, at_ms, self.idle_ms())
    }

    async fn plan(&self, batch: &ArchiveBatch) -> Result<ArchivistPlan> {
        let preamble = self.cfg.role_prompt("memory_archivist.md");
        let agent = AgentBuilder::new(self.models.worker_model()?)
            .name("memory_archivist")
            .preamble(preamble)
            .on_unsupported(OnUnsupported::Ignore)
            .default_max_turns(1)
            .build();
        let input = json!({
            "trigger": batch.trigger,
            "date": batch.date,
            "existing_core_context": self.memory.main_context().as_deref(),
            "existing_core_docs": batch.existing_core_docs,
            "existing_entity_docs": batch.existing_entity_docs,
            "existing_daily_note": batch.existing_daily,
            "evidence": batch.evidence,
        });
        let response = agent
            .prompt(input.to_string())
            .max_turns(1)
            .run()
            .await
            .context("memory archivist completion failed")?;
        let output = response.output();
        let json =
            extract_json_object(&output).context("memory archivist did not return a JSON plan")?;
        serde_json::from_str(json).context("invalid memory archivist plan")
    }

    fn apply(
        &self,
        batch: ArchiveBatch,
        outcome: ArchiveOutcome,
    ) -> Result<Option<ArchiveOutcome>> {
        let repo = &self.memory.repo;
        let lock = repo.lock_for_write()?;
        let repo_key = archive_repo_key(repo)?;
        let pending = if let Some(pending) = self.load_pending(&repo_key)? {
            pending
        } else {
            if self.store.archive_progress()? != batch.from
                || self.store.archive_clear_revision()? != batch.clear_revision
                || (batch.trigger == ArchiveTrigger::Idle
                    && !self.chat_is_idle(batch.from.chat_rowid, now_ms())?)
            {
                return Ok(None);
            }
            repo.ensure_initialized_locked()?;
            let verified = batch
                .evidence
                .into_iter()
                .filter(|r| r.role == "user" && !r.text.trim().is_empty())
                .map(|r| r.id)
                .collect();
            let changes = WriteGate::with_seen_docs(repo, &batch.seen_docs)
                .validate(&outcome.plan, &verified)?;
            if !changes.files.is_empty() {
                repo.snapshot_manual_edits()?;
            }
            let pending = PendingArchive {
                run_id: uuid::Uuid::now_v7().to_string(),
                trigger: batch.trigger,
                date: batch.date,
                from: batch.from,
                to: batch.to,
                plan: outcome.plan,
                needs_git: repo.should_commit(),
                changes,
            };
            if !self.store.journal_archive(
                &repo_key,
                &pending.run_id,
                &serde_json::to_string(&pending)?,
                batch.clear_revision,
            )? {
                return Ok(None);
            }
            pending
        };
        let outcome = self.finish_locked(&repo_key, pending)?;
        drop(lock);
        self.refresh_index();
        Ok(Some(outcome))
    }

    fn load_pending(&self, repo_key: &str) -> Result<Option<PendingArchive>> {
        self.store
            .read_pending_archive(repo_key)?
            .map(|batch| serde_json::from_str(&batch).context("invalid archive journal"))
            .transpose()
    }

    fn resume_pending(&self) -> Result<Option<ArchiveOutcome>> {
        let repo = &self.memory.repo;
        if !repo.path().exists() {
            return Ok(None);
        }
        let repo_key = archive_repo_key(repo)?;
        if self.store.read_pending_archive(&repo_key)?.is_none() {
            return Ok(None);
        }
        let lock = repo.lock_for_write()?;
        let Some(pending) = self.load_pending(&repo_key)? else {
            return Ok(None);
        };
        let outcome = self.finish_locked(&repo_key, pending)?;
        drop(lock);
        self.refresh_index();
        Ok(Some(outcome))
    }

    fn finish_locked(&self, repo_key: &str, pending: PendingArchive) -> Result<ArchiveOutcome> {
        ensure!(
            self.store.archive_progress()? == pending.from,
            "archive progress differs from the pending batch"
        );
        let applied = WriteGate::new(&self.memory.repo).apply_prepared(
            &pending.changes,
            pending.date,
            &pending.run_id,
            pending.needs_git,
        )?;
        self.store.record_archive_run(&ArchiveRunRecord {
            id: &pending.run_id,
            trigger_kind: pending.trigger.as_str(),
            from_chat_rowid: pending.from.chat_rowid,
            progress: &pending.to,
            files_touched: &applied.files_touched,
            git_commit_sha: applied.git_commit_sha.as_deref(),
            rejected_ops: applied.rejected_ops,
            journal_repo: repo_key,
        })?;
        self.memory.refresh_context();
        Ok(pending.outcome(applied))
    }

    fn refresh_index(&self) {
        if let Err(err) = self.memory.indexer.sync_incremental() {
            warn!(%err, "memory Markdown was archived but the derived index needs a retry");
        }
    }
}

fn archive_repo_key(repo: &MemoryRepo) -> Result<String> {
    repo.path()
        .canonicalize()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("memory repo path is not UTF-8"))
}

fn collect_archivist_snapshots(
    repo: &MemoryRepo,
    evidence: &[ArchiveEvidence],
) -> (
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
) {
    const MAX_CORE_FILE_BYTES: usize = 32 * 1024;
    const MAX_ENTITY_TOTAL_BYTES: usize = 64 * 1024;
    const MAX_ENTITY_FILE_BYTES: usize = 16 * 1024;

    let mut core_docs = BTreeMap::new();
    let mut entity_docs = BTreeMap::new();
    let mut seen_docs = BTreeMap::new();

    for (core_name, _) in super::CORE_FILES {
        if let Ok(path) = repo.markdown_path(Path::new(core_name), true)
            && let Ok(raw) = fs::read_to_string(&path)
        {
            if raw.len() <= MAX_CORE_FILE_BYTES {
                if !raw.trim().is_empty() {
                    core_docs.insert(core_name.to_string(), raw.clone());
                }
                seen_docs.insert(core_name.to_string(), raw);
            } else if let Ok(prefix) = repo.read_prefix(core_name, MAX_CORE_FILE_BYTES) {
                core_docs.insert(core_name.to_string(), prefix);
            }
        }
    }

    let evidence_lc = evidence
        .iter()
        .map(|ev| ev.text.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");

    let mut candidates: Vec<(bool, u64, String, String, bool)> = Vec::new();
    for folder in ["people", "projects"] {
        let dir = repo.path().join(folder);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Some(slug) = name_str.strip_suffix(".md") else {
                continue;
            };
            if !is_valid_slug(slug) {
                continue;
            }
            let rel_path = format!("{folder}/{name_str}");
            let Ok(valid_path) = repo.markdown_path(Path::new(&rel_path), true) else {
                continue;
            };
            let mtime = fs::metadata(&valid_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let Ok(raw) = fs::read_to_string(&valid_path) else {
                continue;
            };
            let slug_lc = slug.to_lowercase();
            let slug_spaced = slug_lc.replace('-', " ");
            let first_heading = raw
                .lines()
                .find_map(|l| l.strip_prefix("# ").map(str::trim))
                .unwrap_or("")
                .to_lowercase();
            let mentioned = (!slug_lc.is_empty() && evidence_lc.contains(&slug_lc))
                || (!slug_spaced.is_empty() && evidence_lc.contains(&slug_spaced))
                || (!first_heading.is_empty() && evidence_lc.contains(&first_heading));
            if raw.len() <= MAX_ENTITY_FILE_BYTES {
                candidates.push((mentioned, mtime, rel_path, raw, true));
            } else if let Ok(prefix) = repo.read_prefix(&rel_path, MAX_ENTITY_FILE_BYTES) {
                candidates.push((mentioned, mtime, rel_path, prefix, false));
            }
        }
    }

    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut used_bytes = 0usize;
    for (_mentioned, _mtime, rel_path, content, is_complete) in candidates {
        if used_bytes + content.len() > MAX_ENTITY_TOTAL_BYTES {
            continue;
        }
        used_bytes += content.len();
        if is_complete {
            seen_docs.insert(rel_path.clone(), content.clone());
        }
        if !content.trim().is_empty() {
            entity_docs.insert(rel_path, content);
        }
    }

    (core_docs, entity_docs, seen_docs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::controls::control_reply;
    use crate::store::{ControlChange, SessionEnd};
    use std::process::Command;

    #[test]
    fn clear_excludes_active_and_inherited_evidence_and_rejects_a_stale_archive_plan() -> Result<()>
    {
        let tmp = tempfile::TempDir::new()?;
        let mut cfg = AgentConfig::default();
        cfg.memory.repo_path = tmp.path().join("memory");
        cfg.memory.auto_git_commit = false;
        let store = Store::open_in_memory()?;
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        memory.repo.ensure_initialized()?;
        let long_term = memory.repo.path().join("MEMORY.md");
        fs::write(&long_term, "# Existing long-term memory\n")?;
        let service =
            MemoryArchivist::new(cfg.clone(), memory, store.clone(), ModelRegistry::new(cfg));
        let end = |end| -> Result<()> {
            let reply = control_reply("telegram", "1", None, "session ended".into())?;
            store.complete_control_command(
                "telegram",
                None,
                &reply,
                Some(ControlChange::Session {
                    chat_id: "1".into(),
                    end,
                }),
            )
        };

        store.append_chat_message("telegram:1", "user", "explicitly archived", None, None)?;
        end(SessionEnd::Archive)?;
        store.append_chat_message("telegram:1#s1", "user", "inherited secret", None, None)?;
        let now = now_ms() + 1_000;
        let rotated = store.resolve_or_rotate_session("telegram:1", now, 10)?;
        assert_eq!(rotated.active_session_key, "telegram:1#s2");
        assert!(
            rotated
                .carryover_summary
                .unwrap()
                .contains("inherited secret")
        );
        store.append_chat_message("telegram:1#s2", "user", "active secret", None, None)?;
        store.append_chat_message("telegram:2", "user", "another chat", None, None)?;
        let batch = service.batch_at(true, now_ms() + 100)?.unwrap();
        assert!(batch.evidence.iter().any(|row| row.text == "active secret"));
        let revision = batch.clear_revision;
        let outcome = ArchiveOutcome {
            trigger: batch.trigger,
            date: batch.date,
            from_chat_rowid: batch.from.chat_rowid,
            to_chat_rowid: batch.to.chat_rowid,
            dry_run: false,
            plan: ArchivistPlan::default(),
            applied: None,
        };

        end(SessionEnd::Clear)?;
        assert!(service.apply(batch, outcome)?.is_none());
        assert!(!store.journal_archive("test-repo", "stale", "{}", revision)?);
        // A late append to the closed generation stays excluded by the tombstone.
        store.append_chat_message("telegram:1#s2", "assistant", "late secret", None, None)?;
        for evidence in [
            store.archive_chat(0)?,
            store.archive_reviewed_today(0, now_ms())?,
        ] {
            let texts = evidence
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(texts, ["explicitly archived", "another chat"]);
        }
        let session = store.get_chat_session("telegram:1")?.unwrap();
        assert_eq!(session.active_session_key, "telegram:1#s3");
        assert!(session.carryover_summary.is_none());
        assert_eq!(
            fs::read_to_string(long_term)?,
            "# Existing long-term memory\n"
        );
        Ok(())
    }

    #[test]
    fn idle_waits_for_active_chat_and_nightly_fires_once() -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let mut cfg = AgentConfig::default();
        cfg.memory.repo_path = tmp.path().to_path_buf();
        cfg.memory.auto_git_commit = false;
        let store = Store::open_in_memory()?;
        let base: Timestamp = "2026-12-06T12:00:00Z".parse()?;
        let base = base.as_millisecond();
        store.append_chat_message("telegram:1", "user", "hello", None, None)?;
        store
            .lock()
            .execute("UPDATE chat_messages SET created_at_ms = ?1", [base])?;
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        let service = MemoryArchivist::new(
            cfg.clone(),
            memory.clone(),
            store.clone(),
            ModelRegistry::new(cfg),
        );
        assert!(service.batch_at(false, base + 599_999)?.is_none());
        let guard = memory.begin_user_turn();
        assert!(service.batch_at(false, base + 600_000)?.is_none());
        drop(guard);
        assert_eq!(
            service.batch_at(false, base + 600_000)?.unwrap().trigger,
            ArchiveTrigger::Idle
        );

        let nightly: Timestamp = "2026-12-06T15:15:00Z".parse()?;
        let nightly = nightly.as_millisecond();
        let batch = service.batch_at(false, nightly)?.unwrap();
        assert_eq!(batch.trigger, ArchiveTrigger::Nightly);
        let outcome = ArchiveOutcome {
            trigger: batch.trigger,
            date: batch.date,
            from_chat_rowid: batch.from.chat_rowid,
            to_chat_rowid: batch.to.chat_rowid,
            dry_run: false,
            plan: ArchivistPlan::default(),
            applied: None,
        };
        service.apply(batch, outcome)?;
        assert_eq!(
            store.get_kv("memory.last_nightly_date")?.as_deref(),
            Some("2026-12-06")
        );
        assert!(service.batch_at(false, nightly + 60_000)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn archive_retries_failed_commit_and_audit_without_running_the_model_again() -> Result<()>
    {
        let tmp = tempfile::TempDir::new()?;
        let mut cfg = AgentConfig::default();
        cfg.memory.repo_path = tmp.path().join("memory");
        let store = Store::open_in_memory()?;
        let msg = store.append_chat_message("telegram:1", "user", "我确认下午开会", None, None)?;
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        memory.repo.ensure_initialized()?;
        let service = MemoryArchivist::new(
            cfg.clone(),
            memory.clone(),
            store.clone(),
            ModelRegistry::new(cfg),
        );
        let batch = service.batch_at(true, now_ms())?.unwrap();
        let core_path = memory.repo.path().join("MEMORY.md");
        let day_path = memory.repo.path().join(format!("memory/{}.md", batch.date));
        let plan = ArchivistPlan {
            ops: vec![
                MemoryWriteOp::UpdateCoreDoc {
                    target: CoreDocTarget::Memory,
                    section_heading: "偏好".into(),
                    body_markdown: "下午开会".into(),
                    mode: None,
                    base_section_markdown: None,
                    evidence_user_msg_ids: vec![msg.id.clone()],
                },
                MemoryWriteOp::AppendDaily {
                    date: batch.date.to_string(),
                    entries: vec![DailyEntryDraft {
                        content: "本人确认下午开会".into(),
                        is_owner_verified: true,
                        evidence_ids: vec![msg.id],
                    }],
                },
            ],
        };
        let outcome = ArchiveOutcome {
            trigger: batch.trigger,
            date: batch.date,
            from_chat_rowid: batch.from.chat_rowid,
            to_chat_rowid: batch.to.chat_rowid,
            dry_run: false,
            plan,
            applied: None,
        };
        let git = |args: &[&str]| -> Result<String> {
            let output = Command::new("git")
                .current_dir(memory.repo.path())
                .args(args)
                .output()?;
            ensure!(output.status.success(), "fixture Git query failed");
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };

        let lock_path = memory.repo.path().join(".git/index.lock");
        fs::write(&lock_path, "fixture Git index lock")?;
        assert!(service.apply(batch, outcome).is_err());
        assert!(fs::read_to_string(&core_path)?.contains("下午开会"));
        let daily = fs::read_to_string(&day_path)?;
        assert_eq!(daily.matches("本人确认").count(), 1);
        assert_eq!(git(&["rev-list", "--count", "HEAD"])?, "1");
        let repo_key = archive_repo_key(&memory.repo)?;
        let journal = store.read_pending_archive(&repo_key)?.unwrap();
        assert!(store.get_kv("memory.last_chat_rowid")?.is_none());

        fs::remove_file(lock_path)?;
        let with_manual = fs::read_to_string(&core_path)? + "\n## 独立小节\n我手写的内容。\n";
        fs::write(&core_path, &with_manual)?;
        store.lock().execute_batch(
            "CREATE TRIGGER fail_archive_audit BEFORE INSERT ON memory_archive_runs
             BEGIN SELECT RAISE(FAIL, 'fixture audit error'); END;",
        )?;
        assert!(service.run_if_due().await.is_err());
        assert_eq!(git(&["rev-list", "--count", "HEAD"])?, "2");
        let commit = git(&["rev-parse", "HEAD"])?;
        assert_eq!(fs::read_to_string(&core_path)?, with_manual);
        assert_eq!(
            store.read_pending_archive(&repo_key)?.as_deref(),
            Some(journal.as_str())
        );
        assert!(store.get_kv("memory.last_chat_rowid")?.is_none());

        store
            .lock()
            .execute_batch("DROP TRIGGER fail_archive_audit;")?;
        let manual = fs::read_to_string(&core_path)? + "\n## 手写补充\n保留。\n";
        fs::write(&core_path, &manual)?;
        let recovered = service.run_if_due().await?.unwrap().applied.unwrap();
        assert_eq!(recovered.git_commit_sha.as_deref(), Some(commit.as_str()));
        assert_eq!(git(&["rev-list", "--count", "HEAD"])?, "2");
        assert_eq!(fs::read_to_string(&core_path)?, manual);
        assert_eq!(fs::read_to_string(day_path)?, daily);
        assert!(store.read_pending_archive(&repo_key)?.is_none());
        assert_eq!(
            store.get_kv("memory.last_chat_rowid")?.as_deref(),
            Some("1")
        );
        let audit: (String, i64) = store.lock().query_row(
            "SELECT git_commit_sha, COUNT(*) FROM memory_archive_runs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(audit, (commit, 1));
        Ok(())
    }

    #[tokio::test]
    async fn entity_supplement_merges_existing_facts_and_replace_requires_read_snapshot()
    -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let mut cfg = AgentConfig::default();
        cfg.memory.repo_path = tmp.path().join("memory");
        cfg.memory.auto_git_commit = false;
        let store = Store::open_in_memory()?;
        let msg = store.append_chat_message("telegram:1", "user", "Lin 也接受邮件", None, None)?;
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        memory.repo.ensure_initialized()?;

        let lin_path = memory.repo.path().join("people/lin.md");
        fs::write(&lin_path, "# Lin\n\n## 联系偏好\n\n- 偏好工作日电话\n")?;

        let service = MemoryArchivist::new(
            cfg.clone(),
            memory.clone(),
            store.clone(),
            ModelRegistry::new(cfg),
        );
        let batch = service.batch_at(true, now_ms())?.unwrap();
        // Verify archivist input snapshot includes `people/lin.md`!
        assert!(
            batch
                .existing_entity_docs
                .get("people/lin.md")
                .is_some_and(|doc| doc.contains("偏好工作日电话"))
        );

        // 1. Default `UpsertEntitySection` (`mode: Merge`) preserves "偏好工作日电话" AND adds "也接受邮件".
        let verified: HashSet<String> = [msg.id.clone()].into_iter().collect();
        let supplement_plan: ArchivistPlan = serde_json::from_value(json!({
            "ops": [{
                "op": "upsert_entity_section",
                "folder": "people",
                "slug": "lin",
                "heading": "联系偏好",
                "body_markdown": "- 也接受邮件",
                "is_owner_verified": true,
                "evidence_user_msg_ids": [msg.id]
            }]
        }))?;
        let out = WriteGate::with_seen_docs(&memory.repo, &batch.seen_docs).validate_and_apply(
            &supplement_plan,
            &verified,
            batch.date,
        )?;
        assert_eq!(out.rejected_ops, 0);
        let updated_lin = fs::read_to_string(&lin_path)?;
        assert!(updated_lin.contains("- 偏好工作日电话"));
        assert!(updated_lin.contains("- 也接受邮件"));

        // 2. Blind `mode = "replace"` WITHOUT a matching read snapshot is rejected!
        let blind_replace_plan: ArchivistPlan = serde_json::from_value(json!({
            "ops": [{
                "op": "upsert_entity_section",
                "folder": "people",
                "slug": "lin",
                "heading": "联系偏好",
                "body_markdown": "- 只用飞书",
                "mode": "replace",
                "is_owner_verified": true,
                "evidence_user_msg_ids": [msg.id]
            }]
        }))?;
        let rejected = WriteGate::new(&memory.repo).validate_and_apply(
            &blind_replace_plan,
            &verified,
            batch.date,
        )?;
        assert_eq!(rejected.rejected_ops, 1);
        assert!(fs::read_to_string(&lin_path)?.contains("- 偏好工作日电话"));

        // 3. `mode = "replace"` WITH a fresh read snapshot matching on-disk succeeds cleanly.
        let fresh_batch = service.batch_at(true, now_ms())?.unwrap();
        let grounded_replace = WriteGate::with_seen_docs(&memory.repo, &fresh_batch.seen_docs)
            .validate(&blind_replace_plan, &verified)?;
        assert_eq!(grounded_replace.rejected_ops, 0);
        assert!(
            grounded_replace.files["people/lin.md"]
                .edited
                .contains("- 只用飞书")
        );
        let manual = "# Lin\n\n## 其他\n\n- 用户手写\n";
        fs::write(&lin_path, manual)?;
        let deleted = WriteGate::with_seen_docs(&memory.repo, &fresh_batch.seen_docs)
            .validate_and_apply(&blind_replace_plan, &verified, batch.date)?;
        assert_eq!(deleted.rejected_ops, 1);
        assert_eq!(fs::read_to_string(&lin_path)?, manual);
        assert!(!can_replace_section(
            "people/lin.md",
            "联系偏好",
            manual,
            Some(&fresh_batch.seen_docs),
            Some("- 偏好工作日电话\n- 也接受邮件")
        ));
        assert!(can_replace_section(
            "people/lin.md",
            "新小节",
            manual,
            Some(&fresh_batch.seen_docs),
            Some("")
        ));
        Ok(())
    }
}
