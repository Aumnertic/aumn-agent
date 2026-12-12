use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{AgentConfig, CronTaskConfig, expand_tilde};
use crate::scheduler::cron::validate_and_next_occurrence_ms;
use crate::store::{
    JobOccurrenceRecord, JobWorkerReportRecord, ScheduleJobPatch, ScheduledJobRecord, Store, now_ms,
};

use super::{AgentToolError, InboundToolCall, WorkspacePolicy, format_ms_in_tz};

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct ScheduleToolArgs {
    /// Operation:
    /// - `"create"` (or `"schedule"`): create a persistent scheduled job (`cron`, `daily`, or `once`)
    /// - `"update"` (or `"edit"`): update an existing scheduled job and bump its version
    /// - `"pause"` / `"resume"`: pause or resume an existing scheduled job
    /// - `"list"`: list active (or all) scheduled jobs
    /// - `"get"`: inspect a scheduled job along with its recent occurrences and worker reports
    /// - `"reports"`: inspect recent scheduled worker reports and MainAgent delivery decisions
    /// - `"cancel"` (or `"delete"`): cancel a scheduled job
    /// - `"set_timezone"`: update `@user.current` symbolic timezone and recompute future slots
    pub op: String,
    /// Explicit job ID (`1..=64` ASCII letters, digits, `-`, `_`). Required for `update`, `pause`,
    /// `resume`, `get`, and `cancel`. Optional for `create` and `reports`.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Short human-readable title of the scheduled job.
    #[serde(default)]
    pub title: Option<String>,
    /// Markdown instruction executed by the independent read-only Scheduled Job Worker.
    #[serde(default)]
    pub body: Option<String>,
    /// Schedule kind: `"cron"` (5-field cron), `"daily"` (`"08:00"`, `"08:00-09:30"`, or `"anytime"`),
    /// or `"once"` (`at` timestamp or `delay_minutes`). Auto-inferred when omitted.
    #[serde(default)]
    pub kind: Option<String>,
    /// Five-field cron expression (`minute hour day-of-month month day-of-week`), e.g. `"0 8 * * *"`.
    #[serde(default)]
    pub cron: Option<String>,
    /// Daily local time (`"08:00"`), daily window (`"08:00-09:30"`), or `"anytime"` when `kind == "daily"`.
    #[serde(default)]
    pub time: Option<String>,
    /// Target timestamp (RFC3339 or `YYYY-MM-DD HH:MM`) when `kind == "once"`.
    #[serde(default)]
    pub at: Option<String>,
    /// Relative delay in minutes from now when `kind == "once"` (e.g. `30` for 30 minutes later).
    #[serde(default)]
    pub delay_minutes: Option<i64>,
    /// IANA timezone (e.g. `"Asia/Shanghai"`) or symbolic `"@user.current"` (follows user travel).
    #[serde(default)]
    pub timezone: Option<String>,
    /// Timing mode:
    /// - `"natural"` (default): worker prepares up to `prep_lead_mins` early on `:00`/`:30` boundaries and
    ///   MainAgent delivers with deterministic human-feeling jitter (`+20s..+200s`)
    /// - `"exact"`: dispatch and deliver at the exact planned minute without jitter
    /// - `"window"`: pick a deterministic slot inside `window_mins` (or `HH:MM-HH:MM`)
    /// - `"anytime"`: pick a deterministic daytime slot
    #[serde(default)]
    pub timing: Option<String>,
    /// Window duration in minutes when `timing == "window"` or `"anytime"`.
    #[serde(default)]
    pub window_mins: Option<i64>,
    /// Max early worker preparation lead time in minutes (`0..=5`, default `5` for `natural`).
    #[serde(default)]
    pub prep_lead_mins: Option<i64>,
    /// Missed-occurrence policy on downtime/backlog: `"catch_up_latest"` (default), `"skip"`, or `"grace"`.
    #[serde(default)]
    pub missed_policy: Option<String>,
    /// Grace window in minutes when `missed_policy == "grace"` or `kind == "once"` (default `60`).
    #[serde(default)]
    pub grace_mins: Option<i64>,
    /// Worker execution timeout in seconds (default `180`).
    #[serde(default)]
    pub timeout_secs: Option<i64>,
    /// Max worker retry attempts per occurrence (default `3`).
    #[serde(default)]
    pub max_retries: Option<i64>,
    /// Optional `tracked_item_id` to bind this scheduled job to; auto-cancelled when item completes.
    #[serde(default)]
    pub tracked_item_id: Option<String>,
    /// Optional reason when `op == "cancel"`.
    #[serde(default)]
    pub reason: Option<String>,
    /// Include paused, completed, or cancelled jobs when `op == "list"`.
    #[serde(default)]
    pub include_cancelled: bool,
    /// Max records to return for `get` / `reports`.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Compatibility field carrying `schedule_expr` from `job_view` / partial `update` payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    pub schedule_expr: Option<String>,
}

#[derive(Deserialize)]
struct RawScheduleToolArgs {
    op: String,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    schedule_kind: Option<String>,
    #[serde(default)]
    schedule_expr: Option<String>,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    time: Option<String>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    delay_minutes: Option<i64>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    timing: Option<String>,
    #[serde(default)]
    timing_mode: Option<String>,
    #[serde(default)]
    window_mins: Option<i64>,
    #[serde(default)]
    prep_lead_mins: Option<i64>,
    #[serde(default)]
    missed_policy: Option<String>,
    #[serde(default)]
    grace_mins: Option<i64>,
    #[serde(default)]
    timeout_secs: Option<i64>,
    #[serde(default)]
    max_retries: Option<i64>,
    #[serde(default)]
    tracked_item_id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    cancel_reason: Option<String>,
    #[serde(default)]
    status_reason: Option<String>,
    #[serde(default)]
    include_cancelled: Option<bool>,
    #[serde(default)]
    include_inactive: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}

fn merge_compat_str(primary: Option<String>, legacy: Option<String>) -> Option<String> {
    match primary {
        Some(s) if !s.trim().is_empty() => Some(s),
        Some(empty) => legacy.filter(|s| !s.trim().is_empty()).or(Some(empty)),
        None => legacy,
    }
}

impl<'de> Deserialize<'de> for ScheduleToolArgs {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawScheduleToolArgs::deserialize(deserializer)?;
        let kind = merge_compat_str(raw.kind, raw.schedule_kind);
        let timing = merge_compat_str(raw.timing, raw.timing_mode);
        let schedule_expr = raw
            .schedule_expr
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let mut cron = raw.cron;
        let mut time = raw.time;
        let mut at = raw.at;
        if let Some(ref expr) = schedule_expr {
            match kind.as_deref().map(str::trim) {
                Some("daily") if time.as_deref().is_none_or(|s| s.trim().is_empty()) => {
                    time = Some(expr.clone());
                }
                Some("once")
                    if at.as_deref().is_none_or(|s| s.trim().is_empty())
                        && raw.delay_minutes.is_none() =>
                {
                    at = Some(expr.clone());
                }
                Some("cron") if cron.as_deref().is_none_or(|s| s.trim().is_empty()) => {
                    cron = Some(expr.clone());
                }
                None => {
                    // When `job_view` of a `daily` job (`"schedule_expr": "08:00-09:30"`,
                    // `"cron": "0 8 * * *"`) is copied without `kind`, ignore the synthesized
                    // `cron_compat` mirror so the `daily` window/anytime expression is preserved!
                    if time.as_deref().is_none_or(|s| s.trim().is_empty())
                        && let Ok((synth_cron, _)) = crate::store::schedule::normalize_daily_expr(
                            expr,
                            timing.as_deref().unwrap_or("natural"),
                        )
                        && cron.as_deref().map(str::trim) == Some(synth_cron.as_str())
                        && expr != &synth_cron
                    {
                        cron = None;
                        time = Some(expr.clone());
                    }
                }
                _ => {}
            }
        }
        let reason = merge_compat_str(
            raw.reason,
            merge_compat_str(raw.cancel_reason, raw.status_reason),
        );
        Ok(Self {
            op: raw.op,
            job_id: merge_compat_str(raw.job_id, raw.task_id),
            title: raw.title,
            body: merge_compat_str(raw.body, raw.prompt),
            kind,
            cron,
            time,
            at,
            delay_minutes: raw.delay_minutes,
            timezone: raw.timezone,
            timing,
            window_mins: raw.window_mins,
            prep_lead_mins: raw.prep_lead_mins,
            missed_policy: raw.missed_policy,
            grace_mins: raw.grace_mins,
            timeout_secs: raw.timeout_secs,
            max_retries: raw.max_retries,
            tracked_item_id: raw.tracked_item_id,
            reason,
            include_cancelled: raw
                .include_cancelled
                .or(raw.include_inactive)
                .unwrap_or(false),
            limit: raw.limit,
            schedule_expr,
        })
    }
}

#[derive(Clone)]
pub struct ScheduleTool {
    pub store: Store,
    pub default_timezone: String,
    pub static_tasks: Vec<CronTaskConfig>,
    pub origin_channel: Option<String>,
    pub origin_chat_id: Option<String>,
    pub workspace_root: Option<PathBuf>,
}

fn validate_job_id(id: &str) -> anyhow::Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "job_id must contain 1–64 ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn validate_timing_mode(mode: &str) -> anyhow::Result<&'static str> {
    match mode.trim() {
        "natural" => Ok("natural"),
        "exact" => Ok("exact"),
        "window" => Ok("window"),
        "anytime" => Ok("anytime"),
        other => bail!(
            "unsupported `timing` mode `{other}`: expected `natural`, `exact`, `window`, or `anytime`"
        ),
    }
}

fn validate_missed_policy(policy: &str) -> anyhow::Result<&'static str> {
    match policy.trim() {
        "catch_up_latest" => Ok("catch_up_latest"),
        "skip" => Ok("skip"),
        "grace" => Ok("grace"),
        other => bail!(
            "unsupported `missed_policy` `{other}`: expected `catch_up_latest`, `skip`, or `grace`"
        ),
    }
}

fn resolve_kind_and_expr(
    args: &ScheduleToolArgs,
    fallback_kind: Option<&str>,
    now: i64,
) -> anyhow::Result<(String, String)> {
    let explicit_kind = args
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cron_opt = args
        .cron
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let time_opt = args
        .time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let at_opt = args.at.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let expr_opt = args
        .schedule_expr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let inferred_kind = match explicit_kind {
        Some(k) => k,
        None if cron_opt.is_some() => "cron",
        None if time_opt.is_some() => "daily",
        None if at_opt.is_some() || args.delay_minutes.is_some() => "once",
        None if expr_opt.is_some() => match fallback_kind {
            Some(existing) => existing,
            None => {
                let expr = expr_opt.unwrap();
                if crate::store::schedule::normalize_daily_expr(
                    expr,
                    args.timing.as_deref().unwrap_or("natural"),
                )
                .is_ok()
                {
                    "daily"
                } else if expr.split_whitespace().count() == 5 {
                    "cron"
                } else {
                    "once"
                }
            }
        },
        None if args.timing.as_deref().map(str::trim) == Some("anytime") => "daily",
        None => bail!(
            "schedule specification required: provide `cron` (5-field), `time` (daily `HH:MM` / `HH:MM-HH:MM`), or `at` / `delay_minutes` (`once`)"
        ),
    };

    match inferred_kind {
        "cron" => {
            let expr = cron_opt
                .or(expr_opt)
                .ok_or_else(|| anyhow!("`cron` expression is required when `kind == \"cron\"`"))?;
            Ok(("cron".into(), expr.to_owned()))
        }
        "daily" => {
            let expr = match time_opt.or(expr_opt) {
                Some(t) => t.to_owned(),
                None if args.timing.as_deref().map(str::trim) == Some("anytime") => {
                    "anytime".into()
                }
                None => bail!(
                    "`time` (`HH:MM`, `HH:MM-HH:MM`, or `anytime`) is required when `kind == \"daily\"`"
                ),
            };
            Ok(("daily".into(), expr))
        }
        "once" => {
            if let Some(at_raw) = at_opt {
                return Ok(("once".into(), at_raw.to_owned()));
            }
            if let Some(mins) = args.delay_minutes {
                ensure!(mins >= 1, "`delay_minutes` must be >= 1");
                let target_ms = now.saturating_add(mins.saturating_mul(60_000));
                return Ok(("once".into(), target_ms.to_string()));
            }
            if let Some(expr_raw) = expr_opt {
                return Ok(("once".into(), expr_raw.to_owned()));
            }
            bail!("`at` or `delay_minutes` is required when `kind == \"once\"`")
        }
        other => {
            bail!("unsupported schedule `kind` `{other}`: expected `cron`, `daily`, or `once`")
        }
    }
}

impl Tool for ScheduleTool {
    const NAME: &'static str = "schedule";
    type Args = ScheduleToolArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Create, update, pause/resume, list, inspect, view reports, or cancel persistent scheduled jobs \
             (`cron`, `daily`, or `once`) with natural human delivery timing and `@user.current` symbolic timezone \
             support (default `{}`). Due jobs run in an independent read-only worker before MainAgent selects delivery.",
            self.default_timezone
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        self.execute(context, args)
            .await
            .map_err(AgentToolError::from)
    }
}

/// Resolves the validated workspace directory used for read-only `schedules/<job_id>.md`
/// projections, checking `WorkspacePolicy::default_cwd()` first (which validates non-private roots
/// and handles `workspace.allowed_roots = []`) and falling back via `resolve_write_path` if the
/// configured workspace root has not yet been created on disk.
pub fn resolve_schedule_projection_root(
    cfg: &AgentConfig,
    policy: Option<&WorkspacePolicy>,
) -> Option<PathBuf> {
    let owned_policy;
    let ws = match policy {
        Some(p) => p,
        None => {
            owned_policy = WorkspacePolicy::foreground(cfg, cfg.workspace.main_mode);
            &owned_policy
        }
    };
    if let Ok(cwd) = ws.default_cwd() {
        return Some(cwd);
    }
    let candidate = cfg
        .workspace
        .allowed_roots
        .first()
        .or_else(|| cfg.inspect.allowed_roots.first())
        .unwrap_or(&cfg.models.acp_coder.default_workspace);
    let abs_schedules = expand_tilde(candidate).join("schedules");
    if abs_schedules.is_absolute()
        && let Ok(resolved) = ws.resolve_write_path(&abs_schedules.to_string_lossy())
    {
        return resolved.parent().map(Path::to_path_buf);
    }
    None
}

pub fn write_job_markdown_projection(root: &Path, job: &ScheduledJobRecord, resolved_tz: &str) {
    let dir = root.join("schedules");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{}.md", job.job_id));
    let next_planned = job
        .next_planned_at_ms
        .map(|ms| format_ms_in_tz(ms, resolved_tz))
        .unwrap_or_else(|| "none".into());
    let next_deliver = job
        .next_deliver_at_ms
        .map(|ms| format_ms_in_tz(ms, resolved_tz))
        .unwrap_or_else(|| "none".into());
    let content = format!(
        "<!-- READ-ONLY PROJECTION from SQLite `scheduled_jobs` (`{}`).\n     Editing this file directly has NO effect; use the `schedule` tool instead. -->\n\
         ---\n\
         job_id: {}\n\
         version: {}\n\
         title: {:?}\n\
         status: {}\n\
         enabled: {}\n\
         kind: {}\n\
         expr: {:?}\n\
         timezone: {} (resolved: {})\n\
         timing: {}\n\
         missed_policy: {}\n\
         next_planned_local: {:?}\n\
         next_deliver_local: {:?}\n\
         ---\n\n\
         # {}\n\n\
         {}\n",
        job.job_id,
        job.job_id,
        job.version,
        job.title,
        job.status,
        job.enabled,
        job.schedule_kind,
        job.schedule_expr,
        job.timezone_ref,
        resolved_tz,
        job.timing_mode,
        job.missed_policy,
        next_planned,
        next_deliver,
        job.title,
        job.body
    );
    let _ = std::fs::write(path, content);
}

/// Refreshes any existing `schedules/<job_id>.md` projection files on disk after background
/// occurrence slot advances, `once` job completions, or tracked-item cancellations.
pub fn refresh_existing_schedule_projections(store: &Store, cfg: &AgentConfig) {
    let Some(root) = resolve_schedule_projection_root(cfg, None) else {
        return;
    };
    let dir = root.join("schedules");
    if !dir.is_dir() {
        return;
    }
    let Ok(jobs) = store.list_scheduled_jobs(true, None) else {
        return;
    };
    for job in jobs {
        if dir.join(format!("{}.md", job.job_id)).is_file() {
            let eff_tz = job
                .next_resolved_tz
                .clone()
                .or_else(|| {
                    store
                        .resolve_schedule_timezone(&job.timezone_ref, &cfg.timezone)
                        .ok()
                })
                .unwrap_or_else(|| cfg.timezone.clone());
            write_job_markdown_projection(&root, &job, &eff_tz);
        }
    }
}

impl ScheduleTool {
    fn sync_markdown_projection(&self, job: &ScheduledJobRecord, resolved_tz: &str) {
        let Some(root) = &self.workspace_root else {
            return;
        };
        write_job_markdown_projection(root, job, resolved_tz);
    }

    fn job_view(&self, job: &ScheduledJobRecord) -> Value {
        let resolved_tz = job
            .next_resolved_tz
            .clone()
            .or_else(|| {
                self.store
                    .resolve_schedule_timezone(&job.timezone_ref, &self.default_timezone)
                    .ok()
            })
            .unwrap_or_else(|| self.default_timezone.clone());
        let next_sched = job.next_deliver_at_ms.or(job.next_planned_at_ms);
        let cron_compat = match job.schedule_kind.as_str() {
            "cron" => Some(job.schedule_expr.clone()),
            "daily" => crate::store::schedule::normalize_daily_expr(
                &job.schedule_expr,
                &job.timing_mode,
            )
            .ok()
            .map(|(c, _)| c),
            _ => None,
        };
        json!({
            "job_id": job.job_id,
            "task_id": job.job_id,
            "version": job.version,
            "title": job.title,
            "body": job.body,
            "prompt": job.body,
            "owner": job.owner,
            "source": job.owner,
            "kind": job.schedule_kind,
            "schedule_kind": job.schedule_kind,
            "schedule_expr": job.schedule_expr,
            "cron": cron_compat,
            "timezone": job.timezone_ref,
            "resolved_timezone": resolved_tz,
            "timing": job.timing_mode,
            "window_mins": job.window_mins,
            "prep_lead_mins": job.prep_lead_mins,
            "missed_policy": job.missed_policy,
            "grace_mins": job.grace_mins,
            "enabled": job.enabled,
            "status": job.status,
            "status_reason": job.status_reason,
            "cancel_reason": job.status_reason,
            "tracked_item_id": job.tracked_item_id,
            "target_channel": job.target_channel,
            "target_chat_id": job.target_chat_id,
            "timeout_secs": job.timeout_secs,
            "max_retries": job.max_retries,
            "next_planned_at_ms": job.next_planned_at_ms,
            "next_planned_at_local": job.next_planned_at_ms.map(|ms| format_ms_in_tz(ms, &resolved_tz)),
            "next_worker_at_ms": job.next_worker_at_ms,
            "next_worker_at_local": job.next_worker_at_ms.map(|ms| format_ms_in_tz(ms, &resolved_tz)),
            "next_deliver_at_ms": job.next_deliver_at_ms,
            "next_deliver_at_local": job.next_deliver_at_ms.map(|ms| format_ms_in_tz(ms, &resolved_tz)),
            "next_scheduled_at_ms": next_sched,
            "next_scheduled_at_local": next_sched.map(|ms| format_ms_in_tz(ms, &resolved_tz)),
        })
    }

    async fn execute(
        &self,
        context: &mut ToolContext,
        args: ScheduleToolArgs,
    ) -> anyhow::Result<Value> {
        let now = now_ms();
        match args.op.trim() {
            "create" | "schedule" => {
                let (schedule_kind, schedule_expr) = resolve_kind_and_expr(&args, None, now)?;
                let body = args
                    .body
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`body` (or `prompt`) is required for `create`"))?;
                let tz_ref = args
                    .timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&self.default_timezone);
                let resolved_tz = self
                    .store
                    .resolve_schedule_timezone(tz_ref, &self.default_timezone)?;
                let timing_mode = match args
                    .timing
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(m) => validate_timing_mode(m)?,
                    None => "natural",
                };
                let missed_policy = match args
                    .missed_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(p) => validate_missed_policy(p)?,
                    None => "catch_up_latest",
                };

                let job_id = match args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(explicit) => {
                        validate_job_id(explicit)?;
                        if self.static_tasks.iter().any(|t| t.id == explicit) {
                            bail!(
                                "job_id `{explicit}` conflicts with a static `agent.toml` cron task"
                            );
                        }
                        explicit.to_owned()
                    }
                    None => match InboundToolCall::from_context(context).map_err(|e| anyhow!(e.0))?
                    {
                        Some(key) => format!(
                            "sched_{:.16}",
                            format!("{:x}", Sha256::digest(key.as_bytes()))
                        ),
                        None => format!("sched_{}", uuid::Uuid::now_v7().simple()),
                    },
                };

                if let Some(item_id) = args
                    .tracked_item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ensure!(
                        self.store.is_tracked_item_active(item_id)?,
                        "tracked_item_id `{item_id}` does not exist or is already completed"
                    );
                }

                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let end = body.floor_char_boundary(40);
                        &body[..end]
                    })
                    .to_owned();

                let default_prep = if timing_mode == "exact" { 0 } else { 5 };
                let record = ScheduledJobRecord {
                    job_id,
                    version: 1,
                    title,
                    body: body.to_owned(),
                    owner: "user".into(),
                    schedule_kind,
                    schedule_expr,
                    timezone_ref: tz_ref.to_owned(),
                    timing_mode: timing_mode.to_owned(),
                    window_mins: args.window_mins.unwrap_or(0).max(0),
                    prep_lead_mins: args.prep_lead_mins.unwrap_or(default_prep).clamp(0, 5),
                    missed_policy: missed_policy.to_owned(),
                    grace_mins: args.grace_mins.unwrap_or(60).max(1),
                    target_channel: self.origin_channel.clone(),
                    target_chat_id: self.origin_chat_id.clone(),
                    tracked_item_id: args
                        .tracked_item_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    enabled: true,
                    status: "active".into(),
                    status_reason: None,
                    timeout_secs: args.timeout_secs.unwrap_or(180).max(10),
                    max_retries: args.max_retries.unwrap_or(3).max(1),
                    next_planned_at_ms: None,
                    next_worker_at_ms: None,
                    next_deliver_at_ms: None,
                    next_resolved_tz: Some(resolved_tz.clone()),
                    created_at_ms: now,
                    updated_at_ms: now,
                };
                let saved = self
                    .store
                    .create_scheduled_job(&record, &self.default_timezone)?;
                let eff_tz = saved
                    .next_resolved_tz
                    .as_deref()
                    .unwrap_or(resolved_tz.as_str());
                self.sync_markdown_projection(&saved, eff_tz);
                let view = self.job_view(&saved);
                let next_sched = saved.next_deliver_at_ms.or(saved.next_planned_at_ms);
                Ok(json!({
                    "job": view.clone(),
                    "task": view,
                    "next_planned_at_ms": saved.next_planned_at_ms,
                    "next_worker_at_ms": saved.next_worker_at_ms,
                    "next_deliver_at_ms": saved.next_deliver_at_ms,
                    "next_scheduled_at_ms": next_sched,
                    "next_scheduled_at_local": next_sched.map(|ms| format_ms_in_tz(ms, eff_tz)),
                }))
            }
            "update" | "edit" => {
                let id = args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`job_id` is required for `update`"))?;
                if self.static_tasks.iter().any(|t| t.id == id) {
                    bail!(
                        "job `{id}` is defined in local `agent.toml` (`scheduler.cron_tasks`) and cannot be edited dynamically"
                    );
                }
                let existing_kind = self
                    .store
                    .get_scheduled_job(id)?
                    .map(|j| j.schedule_kind);
                let (schedule_kind, schedule_expr) = if args.kind.is_some()
                    || args.cron.is_some()
                    || args.time.is_some()
                    || args.at.is_some()
                    || args.delay_minutes.is_some()
                    || args.schedule_expr.is_some()
                {
                    let (k, e) =
                        resolve_kind_and_expr(&args, existing_kind.as_deref(), now)?;
                    (Some(k), Some(e))
                } else {
                    (None, None)
                };
                let timing_mode = match args
                    .timing
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(m) => Some(validate_timing_mode(m)?.to_owned()),
                    None => None,
                };
                let missed_policy = match args
                    .missed_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(p) => Some(validate_missed_policy(p)?.to_owned()),
                    None => None,
                };
                let patch = ScheduleJobPatch {
                    title: args
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    body: args
                        .body
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    schedule_kind,
                    schedule_expr,
                    timezone_ref: args
                        .timezone
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    timing_mode,
                    window_mins: args.window_mins,
                    prep_lead_mins: args.prep_lead_mins,
                    missed_policy,
                    grace_mins: args.grace_mins,
                    timeout_secs: args.timeout_secs,
                    max_retries: args.max_retries,
                    enabled: None,
                };
                let updated =
                    self.store
                        .update_scheduled_job(id, &patch, &self.default_timezone, now)?;
                let eff_tz = updated
                    .next_resolved_tz
                    .as_deref()
                    .unwrap_or(&self.default_timezone);
                self.sync_markdown_projection(&updated, eff_tz);
                let view = self.job_view(&updated);
                Ok(json!({
                    "updated": true,
                    "job": view.clone(),
                    "task": view,
                }))
            }
            "pause" | "resume" => {
                let id = args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`job_id` is required for `{}`", args.op.trim()))?;
                if self.static_tasks.iter().any(|t| t.id == id) {
                    bail!(
                        "job `{id}` is defined in local `agent.toml` and cannot be paused/resumed dynamically"
                    );
                }
                let enable = args.op.trim() == "resume";
                let patch = ScheduleJobPatch {
                    enabled: Some(enable),
                    ..Default::default()
                };
                let updated =
                    self.store
                        .update_scheduled_job(id, &patch, &self.default_timezone, now)?;
                let eff_tz = updated
                    .next_resolved_tz
                    .as_deref()
                    .unwrap_or(&self.default_timezone);
                self.sync_markdown_projection(&updated, eff_tz);
                let view = self.job_view(&updated);
                Ok(json!({
                    "enabled": updated.enabled,
                    "status": updated.status,
                    "job": view.clone(),
                    "task": view,
                }))
            }
            "list" => {
                let mut items = Vec::new();
                if args.tracked_item_id.is_none() {
                    for cfg_task in &self.static_tasks {
                        let next_ms =
                            validate_and_next_occurrence_ms(&cfg_task.cron, &cfg_task.timezone, now)
                                .ok()
                                .flatten();
                        items.push(json!({
                            "job_id": cfg_task.id,
                            "task_id": cfg_task.id,
                            "version": 1,
                            "title": cfg_task.id,
                            "body": cfg_task.prompt,
                            "prompt": cfg_task.prompt,
                            "owner": "config",
                            "source": "config",
                            "kind": "cron",
                            "schedule_kind": "cron",
                            "schedule_expr": cfg_task.cron,
                            "cron": cfg_task.cron,
                            "timezone": cfg_task.timezone,
                            "resolved_timezone": cfg_task.timezone,
                            "timing": "exact",
                            "enabled": true,
                            "status": "active",
                            "next_planned_at_ms": next_ms,
                            "next_worker_at_ms": next_ms,
                            "next_deliver_at_ms": next_ms,
                            "next_scheduled_at_ms": next_ms,
                            "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &cfg_task.timezone)),
                        }));
                    }
                }
                let db_jobs = self.store.list_scheduled_jobs(
                    args.include_cancelled,
                    args.tracked_item_id.as_deref(),
                )?;
                for job in db_jobs {
                    if self.static_tasks.iter().any(|t| t.id == job.job_id) {
                        continue;
                    }
                    items.push(self.job_view(&job));
                }
                Ok(json!({
                    "count": items.len(),
                    "jobs": items.clone(),
                    "tasks": items,
                }))
            }
            "get" => {
                let id = args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`job_id` is required for `get`"))?;
                if let Some(cfg_task) = self.static_tasks.iter().find(|t| t.id == id) {
                    let next_ms =
                        validate_and_next_occurrence_ms(&cfg_task.cron, &cfg_task.timezone, now)
                            .ok()
                            .flatten();
                    let static_view = json!({
                        "job_id": cfg_task.id,
                        "task_id": cfg_task.id,
                        "title": cfg_task.id,
                        "body": cfg_task.prompt,
                        "prompt": cfg_task.prompt,
                        "owner": "config",
                        "source": "config",
                        "kind": "cron",
                        "schedule_expr": cfg_task.cron,
                        "cron": cfg_task.cron,
                        "timezone": cfg_task.timezone,
                        "timing": "exact",
                        "enabled": true,
                        "status": "active",
                        "next_scheduled_at_ms": next_ms,
                        "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &cfg_task.timezone)),
                    });
                    return Ok(json!({
                        "job": static_view.clone(),
                        "task": static_view,
                        "occurrences": [],
                        "reports": [],
                    }));
                }
                let job = self
                    .store
                    .get_scheduled_job(id)?
                    .ok_or_else(|| anyhow!("scheduled job `{id}` not found"))?;
                let limit = args.limit.unwrap_or(5).clamp(1, 50);
                let resolved_tz = job
                    .next_resolved_tz
                    .as_deref()
                    .unwrap_or(&self.default_timezone);
                let occs: Vec<Value> = self
                    .store
                    .list_job_occurrences(id, limit)?
                    .iter()
                    .map(occurrence_view)
                    .collect();
                let reports: Vec<Value> = self
                    .store
                    .list_job_worker_reports(Some(id), limit)?
                    .iter()
                    .map(|r| report_view(r, resolved_tz))
                    .collect();
                let view = self.job_view(&job);
                Ok(json!({
                    "job": view.clone(),
                    "task": view,
                    "occurrences": occs,
                    "reports": reports,
                }))
            }
            "reports" => {
                let job_filter = args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let limit = args.limit.unwrap_or(10).clamp(1, 50);
                let reports: Vec<Value> = self
                    .store
                    .list_job_worker_reports(job_filter, limit)?
                    .iter()
                    .map(|r| report_view(r, &self.default_timezone))
                    .collect();
                Ok(json!({
                    "count": reports.len(),
                    "reports": reports,
                }))
            }
            "cancel" | "delete" => {
                let id = args
                    .job_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`job_id` is required for `cancel`"))?;
                if self.static_tasks.iter().any(|t| t.id == id) {
                    bail!(
                        "scheduled job `{id}` is defined in local `agent.toml` (`scheduler.cron_tasks`) and cannot be cancelled dynamically"
                    );
                }
                let updated = self
                    .store
                    .cancel_scheduled_job(id, args.reason.as_deref(), now)?
                    .ok_or_else(|| anyhow!("scheduled job `{id}` not found"))?;
                let eff_tz = updated
                    .next_resolved_tz
                    .as_deref()
                    .unwrap_or(&self.default_timezone);
                self.sync_markdown_projection(&updated, eff_tz);
                let view = self.job_view(&updated);
                Ok(json!({
                    "cancelled": true,
                    "job": view.clone(),
                    "task": view,
                }))
            }
            "set_timezone" => {
                let new_tz = args
                    .timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow!("`timezone` (valid IANA timezone) is required for `set_timezone`")
                    })?;
                let recomputed = self.store.update_user_current_timezone(new_tz, now)?;
                if self.workspace_root.is_some()
                    && let Ok(jobs) = self.store.list_scheduled_jobs(true, None)
                {
                    for job in jobs.into_iter().filter(|j| j.timezone_ref == "@user.current") {
                        self.sync_markdown_projection(&job, new_tz);
                    }
                }
                Ok(json!({
                    "timezone": new_tz,
                    "symbolic_ref": "@user.current",
                    "recomputed_jobs": recomputed,
                }))
            }
            other => bail!(
                "unsupported schedule op `{other}`: expected `create`, `update`, `pause`, `resume`, `list`, `get`, `reports`, `cancel`, or `set_timezone`"
            ),
        }
    }
}

fn occurrence_view(occ: &JobOccurrenceRecord) -> Value {
    json!({
        "occurrence_id": occ.occurrence_id,
        "job_id": occ.job_id,
        "job_version": occ.job_version,
        "resolved_timezone": occ.resolved_timezone,
        "planned_at_ms": occ.planned_at_ms,
        "planned_at_local": format_ms_in_tz(occ.planned_at_ms, &occ.resolved_timezone),
        "worker_dispatch_at_ms": occ.worker_dispatch_at_ms,
        "worker_dispatch_at_local": format_ms_in_tz(occ.worker_dispatch_at_ms, &occ.resolved_timezone),
        "deliver_not_before_ms": occ.deliver_not_before_ms,
        "deliver_not_before_local": format_ms_in_tz(occ.deliver_not_before_ms, &occ.resolved_timezone),
        "status": occ.status,
        "superseded_by": occ.superseded_by,
        "attempts": occ.attempts,
        "last_error": occ.last_error,
    })
}

fn report_view(report: &JobWorkerReportRecord, tz: &str) -> Value {
    json!({
        "occurrence_id": report.occurrence_id,
        "job_id": report.job_id,
        "job_version": report.job_version,
        "delivery_status": report.delivery_status,
        "decision": report.decision,
        "decision_reason": report.decision_reason,
        "defer_until_ms": report.defer_until_ms,
        "defer_until_local": report.defer_until_ms.map(|ms| format_ms_in_tz(ms, tz)),
        "defer_condition": report.defer_condition,
        "delivery_id": report.delivery_id,
        "report_markdown": report.report_markdown,
        "created_at_ms": report.created_at_ms,
        "decided_at_ms": report.decided_at_ms,
    })
}
