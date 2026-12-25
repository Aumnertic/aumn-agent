//! CLI & TUI Companion Admin Controller for Local Mission Control & Studio.
//!
//! Provides `clap`-derived admin subcommands (`status`, `dashboard`, `token`,
//! `sessions`, `tasks`, `schedules`, `approvals`, `memory`, `finops`, `config`),
//! an executive Unicode box-drawing TUI dashboard frame renderer with sparklines
//! and progress bars, and structured Table/JSON output formatting.

use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::control_plane::approvals::ApprovalRequestRecord;
use crate::control_plane::client::ControlPlaneClient;
use crate::control_plane::error::CpResult;
use crate::control_plane::extract::AccessRole;
use crate::control_plane::schedules::ScheduleRecord;
use crate::control_plane::sessions::ChatSessionRecord;
use crate::control_plane::storage::MissionControlOverview;
use crate::control_plane::tasks::BackgroundTaskRecord;

/// Output rendering mode for CLI admin commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminOutputFormat {
    #[default]
    Table,
    Json,
    Compact,
}

/// Top-level `clap` CLI definition for `aumn-agent studio ...` companion commands.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "aumn-studio",
    about = "Local Mission Control & Web Studio CLI/TUI Companion Client"
)]
pub struct StudioAdminCli {
    /// Control Plane loopback base URL.
    #[arg(long, default_value = "http://127.0.0.1:7788")]
    pub url: String,

    /// Bearer token or static API key for authenticated endpoints.
    #[arg(long, env = "AUMN_CP_TOKEN")]
    pub token: Option<String>,

    /// Output format (`table`, `json`, or `compact`).
    #[arg(long, value_enum, default_value_t = AdminOutputFormat::Table)]
    pub format: AdminOutputFormat,

    #[command(subcommand)]
    pub command: StudioAdminCommand,
}

/// Administrative subcommands executed against `ControlPlaneClient`.
#[derive(Debug, Clone, Subcommand)]
pub enum StudioAdminCommand {
    /// Check Control Plane liveness, uptime, and SSE replay ring statistics.
    Status,

    /// Render a full-screen Unicode TUI Mission Control snapshot frame.
    Dashboard {
        /// Terminal width in columns (68..160).
        #[arg(long, default_value_t = 92)]
        width: usize,
    },

    /// Issue a signed HMAC session/bearer token for an operator or CLI script.
    IssueToken {
        #[arg(long)]
        subject: String,
        #[arg(long, default_value = "operator")]
        role: String,
        #[arg(long)]
        ttl_secs: Option<u64>,
    },

    /// List or create Mission Control chat sessions.
    Sessions {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Create a new chat session with an optional initial prompt.
    SessionCreate {
        #[arg(long)]
        title: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
    },

    /// List queued, running, or failed background tasks.
    Tasks {
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Cancel a queued or running background task by ID.
    TaskCancel {
        #[arg(long)]
        task_id: String,
    },

    /// List recurring cron schedules or run a DST-aware dry-run preview.
    Schedules {
        #[arg(long)]
        enabled_only: bool,
    },

    /// Preview upcoming DST-aware wall-clock firings for a 5-field cron expression.
    ScheduleDryRun {
        #[arg(long)]
        cron: String,
        #[arg(long, default_value = "UTC")]
        timezone: String,
        #[arg(long, default_value_t = 8)]
        count: usize,
    },

    /// List human-in-the-loop approval inbox requests.
    Approvals {
        #[arg(long, default_value = "pending")]
        status: String,
        #[arg(long)]
        risk: Option<String>,
    },

    /// Approve or deny a pending tool execution approval request.
    ApprovalDecide {
        #[arg(long)]
        approval_id: String,
        /// `approve` or `deny`
        #[arg(long)]
        action: String,
        #[arg(long)]
        reason: Option<String>,
    },

    /// Run hybrid BM25 + importance + recency search across the Memory Graph.
    MemorySearch {
        #[arg(long)]
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },

    /// Display FinOps LLM token & cost attribution summary over a lookback window.
    Finops {
        #[arg(long, default_value_t = 168)]
        hours: u64,
    },

    /// Inspect active redacted `AgentConfig` TOML or preview a unified diff.
    ConfigShow,
}

/// Structured result returned by `execute_studio_cli`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminCommandOutput {
    pub rendered: String,
    pub payload: Value,
}

/// Snapshot bundle feeding the TUI Mission Control frame renderer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TuiDashboardSnapshot {
    pub instance_name: String,
    pub uptime_ms: i64,
    pub sse_subscribers: u64,
    pub overview: MissionControlOverview,
    pub sessions: Vec<ChatSessionRecord>,
    pub tasks: Vec<BackgroundTaskRecord>,
    pub approvals: Vec<ApprovalRequestRecord>,
    pub schedules: Vec<ScheduleRecord>,
    pub hourly_cost_micros: Vec<u64>,
}

/// Renders an 8-level Unicode block sparkline (`▁▂▃▄▅▆▇█`) from non-negative series values.
pub fn render_sparkline(values: &[u64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.is_empty() {
        return String::new();
    }
    let max_v = values.iter().copied().max().unwrap_or(0);
    if max_v == 0 {
        return std::iter::repeat_n('▁', values.len()).collect();
    }
    values
        .iter()
        .map(|&v| {
            let scaled = ((v as f64 / max_v as f64) * 7.0).round() as usize;
            BARS[scaled.min(7)]
        })
        .collect()
}

/// Renders a fixed-width Unicode progress bar (`[██████░░░░]  60%`).
pub fn render_progress_bar(pct: u8, bar_cells: usize) -> String {
    let clamped = pct.min(100);
    let cells = bar_cells.clamp(4, 30);
    let filled = ((usize::from(clamped) * cells) + 50) / 100;
    let mut s = String::with_capacity(cells + 10);
    s.push('[');
    for idx in 0..cells {
        s.push(if idx < filled { '█' } else { '░' });
    }
    s.push_str(&format!("] {clamped:>3}%"));
    s
}

fn pad_or_trim(input: &str, width: usize) -> String {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() > width {
        if width <= 1 {
            return "…".to_string();
        }
        let mut s: String = chars.into_iter().take(width - 1).collect();
        s.push('…');
        s
    } else {
        let mut s: String = chars.iter().collect();
        for _ in chars.len()..width {
            s.push(' ');
        }
        s
    }
}

/// Renders a complete Unicode box-drawing TUI Mission Control dashboard frame.
pub fn render_tui_dashboard_frame(snap: &TuiDashboardSnapshot, term_width: usize) -> String {
    let w = term_width.clamp(68, 160);
    let inner = w - 4;
    let h_border: String = std::iter::repeat_n('─', w - 2).collect();
    let mut out = String::with_capacity(4096);

    let push_box_line = |buf: &mut String, text: &str| {
        buf.push_str("│ ");
        buf.push_str(&pad_or_trim(text, inner));
        buf.push_str(" │\n");
    };

    out.push_str(&format!("┌{h_border}┐\n"));
    let uptime_s = snap.uptime_ms / 1000;
    let header = format!(
        "AUMN MISSION CONTROL TUI • {} • up {}s • SSE clients: {}",
        snap.instance_name, uptime_s, snap.sse_subscribers
    );
    push_box_line(&mut out, &header);
    out.push_str(&format!("├{h_border}┤\n"));

    let cost_usd = (snap.overview.total_cost_micros as f64) / 1_000_000.0;
    let kpi_row = format!(
        "Sessions: {:<4} │ Active Tasks: {:<4} │ Approvals: {:<3} │ Schedules: {:<3} │ Spend: ${:.4}",
        snap.overview.active_sessions,
        snap.overview.queued_tasks + snap.overview.running_tasks,
        snap.overview.pending_approvals,
        snap.overview.enabled_schedules,
        cost_usd
    );
    push_box_line(&mut out, &kpi_row);

    if !snap.hourly_cost_micros.is_empty() {
        let spark = render_sparkline(&snap.hourly_cost_micros);
        push_box_line(
            &mut out,
            &format!("24h FinOps Burn Trend: {spark}  (tokens: {})", snap.overview.total_tokens_consumed),
        );
    }

    out.push_str(&format!("├{h_border}┤\n"));
    push_box_line(&mut out, "PENDING HUMAN-IN-THE-LOOP APPROVALS");
    if snap.approvals.is_empty() {
        push_box_line(&mut out, "  (clean) No pending tool execution gate requests.");
    } else {
        for appr in snap.approvals.iter().take(4) {
            let line = format!(
                "  [{:<8}] {:<16} {} ({})",
                appr.risk_level.to_ascii_uppercase(),
                appr.tool_name,
                appr.summary,
                appr.approval_id
            );
            push_box_line(&mut out, &line);
        }
    }

    out.push_str(&format!("├{h_border}┤\n"));
    push_box_line(&mut out, "BACKGROUND WORKER TASKS");
    if snap.tasks.is_empty() {
        push_box_line(&mut out, "  (idle) Background task queue is empty.");
    } else {
        for task in snap.tasks.iter().take(5) {
            let bar = render_progress_bar(task.progress_pct, 10);
            let line = format!(
                "  {bar} {:<10} prio={:<3} {}",
                task.status, task.priority, task.title
            );
            push_box_line(&mut out, &line);
        }
    }

    out.push_str(&format!("├{h_border}┤\n"));
    push_box_line(&mut out, "ACTIVE CHAT SESSIONS & RECURRING SCHEDULES");
    for sess in snap.sessions.iter().take(3) {
        let line = format!(
            "  • [SESSION] {:<26} model={:<16} msgs={} tok={}",
            pad_or_trim(&sess.title, 26),
            pad_or_trim(&sess.model_id, 16),
            sess.message_count,
            sess.total_tokens
        );
        push_box_line(&mut out, &line);
    }
    for sched in snap.schedules.iter().take(3) {
        let st = if sched.enabled { "ON " } else { "OFF" };
        let line = format!(
            "  • [CRON:{st}] {:<25} `{}` ({})",
            pad_or_trim(&sched.name, 25),
            sched.cron_expr,
            sched.timezone
        );
        push_box_line(&mut out, &line);
    }

    out.push_str(&format!("└{h_border}┘"));
    out
}

/// Renders an aligned ASCII/Unicode column table for CLI list commands.
pub fn format_aligned_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count()).min(44);
            }
        }
    }

    let mut out = String::new();
    let header_line: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| pad_or_trim(h, widths[i]))
        .collect();
    out.push_str(&header_line.join("  "));
    out.push('\n');

    let sep_line: Vec<String> = widths
        .iter()
        .map(|&w| std::iter::repeat_n('─', w).collect())
        .collect();
    out.push_str(&sep_line.join("  "));
    out.push('\n');

    for row in rows {
        let formatted: Vec<String> = widths
            .iter()
            .enumerate()
            .map(|(i, &w)| {
                let val = row.get(i).map(String::as_str).unwrap_or("");
                pad_or_trim(val, w)
            })
            .collect();
        out.push_str(&formatted.join("  "));
        out.push('\n');
    }
    out
}

/// Executes a parsed `StudioAdminCli` invocation against the target Control Plane endpoint.
pub async fn execute_studio_cli(cli: &StudioAdminCli) -> CpResult<AdminCommandOutput> {
    let mut client = ControlPlaneClient::from_base_url(&cli.url)?;
    if let Some(ref tok) = cli.token {
        client = client.with_bearer_token(tok.clone());
    }
    execute_admin_command(&client, &cli.command, cli.format).await
}

/// Executes a `StudioAdminCommand` using an existing `ControlPlaneClient`.
pub async fn execute_admin_command(
    client: &ControlPlaneClient,
    cmd: &StudioAdminCommand,
    format: AdminOutputFormat,
) -> CpResult<AdminCommandOutput> {
    match cmd {
        StudioAdminCommand::Status => {
            let health = client.health().await?;
            let rendered = render_output(format, &health, || {
                format!(
                    "Instance: {}\nStatus:   {}\nVersion:  {}\nUptime:   {} ms\nRequests: {}",
                    health["instance"].as_str().unwrap_or("unknown"),
                    health["status"].as_str().unwrap_or("unknown"),
                    health["version"].as_str().unwrap_or("0.0.0"),
                    health["uptime_ms"].as_i64().unwrap_or(0),
                    health["requests_total"].as_u64().unwrap_or(0),
                )
            });
            Ok(AdminCommandOutput {
                rendered,
                payload: health,
            })
        }
        StudioAdminCommand::Dashboard { width } => {
            let health = client.health().await?;
            let overview = client.overview().await?;
            let sessions = client.list_sessions(Some("active"), None, 5).await?.items;
            let tasks = client.list_tasks(None, 5).await?.items;
            let approvals = client.list_approvals(Some("pending"), None).await?.items;
            let schedules = client.list_schedules(None).await?.items;

            let snap = TuiDashboardSnapshot {
                instance_name: health["instance"]
                    .as_str()
                    .unwrap_or("aumn-mission-control")
                    .to_string(),
                uptime_ms: health["uptime_ms"].as_i64().unwrap_or(0),
                sse_subscribers: health["sse"]["active_subscribers"].as_u64().unwrap_or(0),
                overview,
                sessions,
                tasks,
                approvals,
                schedules,
                hourly_cost_micros: Vec::new(),
            };
            let payload = serde_json::to_value(&snap)?;
            let rendered = render_output(format, &payload, || {
                render_tui_dashboard_frame(&snap, *width)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::IssueToken {
            subject,
            role,
            ttl_secs,
        } => {
            let parsed_role = AccessRole::parse(role).unwrap_or(AccessRole::Operator);
            let res = client
                .issue_session(subject, parsed_role, vec!["*".to_string()], *ttl_secs)
                .await?;
            let rendered = render_output(format, &res, || {
                format!(
                    "Subject: {}\nRole:    {}\nToken:   {}\nCSRF:    {}",
                    res["subject"].as_str().unwrap_or(""),
                    res["role"].as_str().unwrap_or(""),
                    res["token"].as_str().unwrap_or(""),
                    res["csrf_token"].as_str().unwrap_or(""),
                )
            });
            Ok(AdminCommandOutput {
                rendered,
                payload: res,
            })
        }
        StudioAdminCommand::Sessions {
            status,
            search,
            limit,
        } => {
            let page = client
                .list_sessions(status.as_deref(), search.as_deref(), *limit)
                .await?;
            let payload = serde_json::to_value(&page)?;
            let rendered = render_output(format, &payload, || {
                let rows: Vec<Vec<String>> = page
                    .items
                    .iter()
                    .map(|s| {
                        vec![
                            s.session_id.clone(),
                            s.title.clone(),
                            s.model_id.clone(),
                            s.status.clone(),
                            s.message_count.to_string(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["SESSION_ID", "TITLE", "MODEL", "STATUS", "MSGS"], &rows)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::SessionCreate {
            title,
            model,
            prompt,
        } => {
            let created = client
                .create_session(title, model.as_deref(), prompt.as_deref())
                .await?;
            let payload = serde_json::to_value(&created)?;
            let rendered = render_output(format, &payload, || {
                format!("Created session {} ({})", created.session_id, created.title)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::Tasks { status, limit } => {
            let page = client.list_tasks(status.as_deref(), *limit).await?;
            let payload = serde_json::to_value(&page)?;
            let rendered = render_output(format, &payload, || {
                let rows: Vec<Vec<String>> = page
                    .items
                    .iter()
                    .map(|t| {
                        vec![
                            t.task_id.clone(),
                            t.status.clone(),
                            format!("{}%", t.progress_pct),
                            t.priority.to_string(),
                            t.title.clone(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["TASK_ID", "STATUS", "PCT", "PRIO", "TITLE"], &rows)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::TaskCancel { task_id } => {
            let rec = client.cancel_task(task_id).await?;
            let payload = serde_json::to_value(&rec)?;
            let rendered = render_output(format, &payload, || {
                format!("Task {} -> {}", rec.task_id, rec.status)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::Schedules { enabled_only } => {
            let filter = if *enabled_only { Some(true) } else { None };
            let page = client.list_schedules(filter).await?;
            let payload = serde_json::to_value(&page)?;
            let rendered = render_output(format, &payload, || {
                let rows: Vec<Vec<String>> = page
                    .items
                    .iter()
                    .map(|s| {
                        vec![
                            s.schedule_id.clone(),
                            s.name.clone(),
                            s.cron_expr.clone(),
                            s.timezone.clone(),
                            s.enabled.to_string(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["SCHEDULE_ID", "NAME", "CRON", "TZ", "ENABLED"], &rows)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::ScheduleDryRun {
            cron,
            timezone,
            count,
        } => {
            let res = client.dry_run_schedule(cron, timezone, *count).await?;
            let payload = serde_json::to_value(&res)?;
            let rendered = render_output(format, &payload, || {
                let rows: Vec<Vec<String>> = res
                    .occurrences
                    .iter()
                    .map(|o| {
                        vec![
                            o.index.to_string(),
                            o.local_iso.clone(),
                            o.utc_iso.clone(),
                            o.dst_offset_changed.to_string(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["#", "LOCAL_TIME", "UTC_TIME", "DST_SHIFT"], &rows)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::Approvals { status, risk } => {
            let page = client
                .list_approvals(Some(status.as_str()), risk.as_deref())
                .await?;
            let payload = serde_json::to_value(&page)?;
            let rendered = render_output(format, &payload, || {
                let rows: Vec<Vec<String>> = page
                    .items
                    .iter()
                    .map(|a| {
                        vec![
                            a.approval_id.clone(),
                            a.risk_level.clone(),
                            a.status.clone(),
                            a.tool_name.clone(),
                            a.summary.clone(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["APPROVAL_ID", "RISK", "STATUS", "TOOL", "SUMMARY"], &rows)
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::ApprovalDecide {
            approval_id,
            action,
            reason,
        } => {
            let decided = client
                .decide_approval(approval_id, action, reason.as_deref(), None)
                .await?;
            let payload = serde_json::to_value(&decided)?;
            let rendered = render_output(format, &payload, || {
                format!(
                    "Approval {} decided: {}",
                    decided.approval_id, decided.status
                )
            });
            Ok(AdminCommandOutput { rendered, payload })
        }
        StudioAdminCommand::MemorySearch { query, limit } => {
            let res = client.search_memory(query, *limit).await?;
            let rendered = render_output(format, &res, || {
                let empty = Vec::new();
                let hits = res["hits"].as_array().unwrap_or(&empty);
                let rows: Vec<Vec<String>> = hits
                    .iter()
                    .map(|h| {
                        vec![
                            h["node"]["node_id"].as_str().unwrap_or("").to_string(),
                            h["node"]["kind"].as_str().unwrap_or("").to_string(),
                            format!("{:.2}", h["score"].as_f64().unwrap_or(0.0)),
                            h["node"]["label"].as_str().unwrap_or("").to_string(),
                        ]
                    })
                    .collect();
                format_aligned_table(&["NODE_ID", "KIND", "SCORE", "LABEL"], &rows)
            });
            Ok(AdminCommandOutput {
                rendered,
                payload: res,
            })
        }
        StudioAdminCommand::Finops { hours } => {
            let res = client.finops_summary(*hours).await?;
            let rendered = render_output(format, &res, || {
                format!(
                    "Window: {}h\nSpans:  {}\nInput:  {} tok\nOutput: {} tok\nCached: {} tok ({:.1}%)\nSpend:  ${:.4}",
                    res["window_hours"].as_i64().unwrap_or(0),
                    res["span_count"].as_i64().unwrap_or(0),
                    res["total_input_tokens"].as_i64().unwrap_or(0),
                    res["total_output_tokens"].as_i64().unwrap_or(0),
                    res["total_cached_tokens"].as_i64().unwrap_or(0),
                    res["cache_hit_ratio"].as_f64().unwrap_or(0.0) * 100.0,
                    res["total_cost_usd"].as_f64().unwrap_or(0.0),
                )
            });
            Ok(AdminCommandOutput {
                rendered,
                payload: res,
            })
        }
        StudioAdminCommand::ConfigShow => {
            let res = client.get_active_toml().await?;
            let rendered = render_output(format, &res, || {
                format!(
                    "# revision={} sha256={}\n{}",
                    res["revision_id"].as_str().unwrap_or(""),
                    res["sha256_hex"].as_str().unwrap_or(""),
                    res["toml_text"].as_str().unwrap_or(""),
                )
            });
            Ok(AdminCommandOutput {
                rendered,
                payload: res,
            })
        }
    }
}

fn render_output<F: FnOnce() -> String>(
    format: AdminOutputFormat,
    payload: &Value,
    table_fn: F,
) -> String {
    match format {
        AdminOutputFormat::Json => {
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| json!({}).to_string())
        }
        AdminOutputFormat::Compact => {
            serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string())
        }
        AdminOutputFormat::Table => table_fn(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_dashboard_sparkline_and_clap_cli_parsing_work() {
        let spark = render_sparkline(&[0, 10, 25, 50, 100]);
        assert_eq!(spark.chars().count(), 5);
        assert!(spark.ends_with('█'));

        let bar = render_progress_bar(50, 10);
        assert_eq!(bar, "[█████░░░░░]  50%");

        let snap = TuiDashboardSnapshot {
            instance_name: "aumn-local".into(),
            uptime_ms: 45_000,
            sse_subscribers: 2,
            hourly_cost_micros: vec![100, 300, 900, 450],
            ..TuiDashboardSnapshot::default()
        };
        let frame = render_tui_dashboard_frame(&snap, 88);
        assert!(frame.contains("AUMN MISSION CONTROL TUI"));
        assert!(frame.contains("PENDING HUMAN-IN-THE-LOOP APPROVALS"));

        let parsed = StudioAdminCli::try_parse_from([
            "aumn-studio",
            "--url",
            "http://127.0.0.1:7788",
            "--format",
            "json",
            "schedule-dry-run",
            "--cron",
            "0 9 * * 1-5",
            "--timezone",
            "America/New_York",
        ])
        .unwrap();
        assert_eq!(parsed.format, AdminOutputFormat::Json);
    }
}
