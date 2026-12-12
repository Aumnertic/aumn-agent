use std::path::PathBuf;

use anyhow::Result;
use serde_json::Value as JsonValue;

use crate::mcp::policy::{McpApprovalRule, RuleAction};
use crate::subagents::providers::{ProviderKind, classify_provider, valid_model_alias};

use super::manager::{ConfigEntry, ConfigWorkspace, DiffKind, ValueSource, parse_string_list};
use super::secrets_env::{
    CANONICAL_SECRET_KEYS, MASKED_SECRET, canonical_secret_description, validate_env_key_name,
};
use super::term::{
    KeyEvent, LineBuffer, TermBackend, display_width, pad_to_width, sanitize_single_line,
    truncate_to_width,
};
use super::wizard::{WizardOutcome, run_wizard};
use super::{AgentConfig, CronTaskConfig, McpConfig, McpServerConfig, McpTransport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiOutcome {
    Saved,
    Quit,
}

const CATEGORIES: &[(&str, &str)] = &[
    ("⚡ 快速配置向导", "快捷设置主模型和 Telegram，或逐项配置外部服务"),
    ("基础与身份", "时区、数据库/提示词路径、主人称呼、提及与紧急唤醒词"),
    ("主模型、备用与顾问", "models.main、故障备用 main_fallback、顾问 advisor 与模型别名"),
    ("后台与编码子代理", "models.worker、巡检 patrol、主动研究 research 模型与 acp_coder"),
    ("消息通道 (Telegram / OneBot)", "Telegram Bot / 白名单与 OneBot v11 通道设置"),
    ("密钥保险箱 (secrets.env)", "集中管理 0600 secrets.env 环境变量密钥与自定义凭据"),
    ("外部服务与检索浏览器", "aumn-hub、aumn-cal、Tavily 联网检索与 ego-browser"),
    ("巡检、调度与长期跟进", "心跳巡检、主动研究、晨晚简报、定时任务、长期跟进与 Hooks"),
    ("记忆、技能与工作区安全", "Git 记忆库、Skills 目录、前台访问模式 main_mode 与只读审查"),
    ("MCP 外部工具服务", "mcp/config.toml 开关、暴露/审批策略与 stdio / HTTP 服务列表"),
];

#[derive(Debug, Clone)]
enum ItemKind {
    Bool,
    Enum(&'static [(&'static str, &'static str)]),
    MultiSelect(&'static [(&'static str, &'static str)]),
    Text { hint: &'static str },
    Secret { env_key: String, hint: &'static str },
    Info { note: String },
    Action(ActionKind),
}

#[derive(Debug, Clone)]
enum ActionKind {
    AddModelAlias,
    DeleteModelAlias(String),
    AddCustomSecret,
    AddCronTask,
    DeleteCronTask(String),
    AddMcpServer,
    DeleteMcpServer(String),
    AddMcpRule,
    DeleteMcpRule(usize),
}

#[derive(Debug, Clone)]
struct TuiItem {
    category_idx: usize,
    title: String,
    key: String,
    env_name: Option<String>,
    display_val: String,
    edit_initial: String,
    source: ValueSource,
    shadowed: Option<ValueSource>,
    dirty: bool,
    kind: ItemKind,
}

enum ScreenMode {
    Categories,
    CategoryItems {
        cat_idx: usize,
        item_cursor: usize,
        scroll: usize,
    },
    Search {
        query: LineBuffer,
        cursor: usize,
        scroll: usize,
        return_cat: Option<(usize, usize)>,
    },
    DiffPreview {
        scroll: usize,
        return_to_cat: Option<(usize, usize)>,
    },
    ConfirmQuit {
        return_to_cat: Option<(usize, usize)>,
    },
}

pub fn run_tui(ws: &mut ConfigWorkspace, term: &mut dyn TermBackend) -> Result<TuiOutcome> {
    let mut cat_cursor: usize = 0;
    let mut mode = ScreenMode::Categories;
    let mut status_banner: Option<(bool, String)> = ws
        .effective_config()
        .err()
        .map(|err| (true, format!("⚠ 当前配置文件存在待修复项: {}", sanitize_single_line(&err.to_string()))));
    let mut saved_at_least_once = false;

    loop {
        let all_items = build_all_items(ws);
        let frame = render_screen(
            ws,
            term.size(),
            cat_cursor,
            &mode,
            &all_items,
            status_banner.as_ref(),
        );
        term.render_frame(&frame)?;

        let key = term.read_key()?;
        if key == KeyEvent::Eof {
            return Ok(if saved_at_least_once {
                TuiOutcome::Saved
            } else {
                TuiOutcome::Quit
            });
        }

        match &mut mode {
            ScreenMode::Categories => match key {
                KeyEvent::Up | KeyEvent::Char('k') => {
                    cat_cursor = if cat_cursor == 0 {
                        CATEGORIES.len() - 1
                    } else {
                        cat_cursor - 1
                    };
                    status_banner = None;
                }
                KeyEvent::Down | KeyEvent::Char('j') => {
                    cat_cursor = (cat_cursor + 1) % CATEGORIES.len();
                    status_banner = None;
                }
                KeyEvent::Enter | KeyEvent::Right | KeyEvent::Char('l') => {
                    status_banner = None;
                    if cat_cursor == 0 {
                        match run_wizard(ws, term)? {
                            WizardOutcome::Saved => {
                                saved_at_least_once = true;
                                status_banner = Some((false, "✓ 快速配置向导已原子保存至磁盘".into()));
                            }
                            WizardOutcome::Cancelled => {
                                status_banner = Some((false, "已退出快速配置向导（未写入磁盘）".into()));
                            }
                        }
                    } else {
                        mode = ScreenMode::CategoryItems {
                            cat_idx: cat_cursor,
                            item_cursor: 0,
                            scroll: 0,
                        };
                    }
                }
                KeyEvent::Char('w') => {
                    match run_wizard(ws, term)? {
                        WizardOutcome::Saved => {
                            saved_at_least_once = true;
                            status_banner = Some((false, "✓ 快速配置向导已原子保存至磁盘".into()));
                        }
                        WizardOutcome::Cancelled => {
                            status_banner = Some((false, "已退出快速配置向导".into()));
                        }
                    }
                }
                KeyEvent::Char('/') => {
                    status_banner = None;
                    mode = ScreenMode::Search {
                        query: LineBuffer::new("", false),
                        cursor: 0,
                        scroll: 0,
                        return_cat: None,
                    };
                }
                KeyEvent::Char('s') => {
                    status_banner = None;
                    mode = ScreenMode::DiffPreview {
                        scroll: 0,
                        return_to_cat: None,
                    };
                }
                KeyEvent::Char('q') | KeyEvent::Ctrl('c') => {
                    if ws.is_dirty() {
                        mode = ScreenMode::ConfirmQuit {
                            return_to_cat: None,
                        };
                    } else {
                        return Ok(if saved_at_least_once {
                            TuiOutcome::Saved
                        } else {
                            TuiOutcome::Quit
                        });
                    }
                }
                _ => {}
            },

            ScreenMode::CategoryItems {
                cat_idx,
                item_cursor,
                scroll,
            } => {
                let c_idx = *cat_idx;
                let cat_items: Vec<&TuiItem> = all_items
                    .iter()
                    .filter(|item| item.category_idx == c_idx)
                    .collect();
                let count = cat_items.len();
                if count > 0 && *item_cursor >= count {
                    *item_cursor = count - 1;
                }

                match key {
                    KeyEvent::Up | KeyEvent::Char('k') => {
                        if count > 0 {
                            *item_cursor = if *item_cursor == 0 {
                                count - 1
                            } else {
                                *item_cursor - 1
                            };
                        }
                        status_banner = None;
                    }
                    KeyEvent::Down | KeyEvent::Char('j') => {
                        if count > 0 {
                            *item_cursor = (*item_cursor + 1) % count;
                        }
                        status_banner = None;
                    }
                    KeyEvent::Left | KeyEvent::Esc | KeyEvent::Backspace => {
                        let _ = scroll;
                        cat_cursor = c_idx;
                        mode = ScreenMode::Categories;
                        status_banner = None;
                    }
                    KeyEvent::Char(' ') => {
                        if let Some(item) = cat_items.get(*item_cursor).copied()
                            && matches!(item.kind, ItemKind::Bool)
                        {
                            status_banner = Some(toggle_bool_item(ws, item));
                        }
                    }
                    KeyEvent::Enter => {
                        if let Some(item) = cat_items.get(*item_cursor).copied() {
                            status_banner = interact_with_item(ws, term, item)?;
                        }
                    }
                    KeyEvent::Char('u') => {
                        if let Some(item) = cat_items.get(*item_cursor).copied() {
                            status_banner = Some(unset_or_delete_item(ws, item));
                        }
                    }
                    KeyEvent::Char('/') => {
                        let cur = *item_cursor;
                        status_banner = None;
                        mode = ScreenMode::Search {
                            query: LineBuffer::new("", false),
                            cursor: 0,
                            scroll: 0,
                            return_cat: Some((c_idx, cur)),
                        };
                    }
                    KeyEvent::Char('w') => {
                        match run_wizard(ws, term)? {
                            WizardOutcome::Saved => {
                                saved_at_least_once = true;
                                status_banner =
                                    Some((false, "✓ 快速配置向导已原子保存至磁盘".into()));
                            }
                            WizardOutcome::Cancelled => {
                                status_banner = Some((false, "已退出快速配置向导".into()));
                            }
                        }
                    }
                    KeyEvent::Char('s') => {
                        let cur = *item_cursor;
                        status_banner = None;
                        mode = ScreenMode::DiffPreview {
                            scroll: 0,
                            return_to_cat: Some((c_idx, cur)),
                        };
                    }
                    KeyEvent::Char('q') | KeyEvent::Ctrl('c') => {
                        let cur = *item_cursor;
                        if ws.is_dirty() {
                            mode = ScreenMode::ConfirmQuit {
                                return_to_cat: Some((c_idx, cur)),
                            };
                        } else {
                            return Ok(if saved_at_least_once {
                                TuiOutcome::Saved
                            } else {
                                TuiOutcome::Quit
                            });
                        }
                    }
                    _ => {}
                }
            }

            ScreenMode::Search {
                query,
                cursor,
                scroll,
                return_cat,
            } => {
                let matches = filter_items(&all_items, &query.as_string());
                if !matches.is_empty() && *cursor >= matches.len() {
                    *cursor = matches.len() - 1;
                }
                match key {
                    KeyEvent::Esc => {
                        let ret = *return_cat;
                        mode = restore_mode(ret);
                        status_banner = None;
                    }
                    KeyEvent::Up => {
                        if !matches.is_empty() {
                            *cursor = if *cursor == 0 {
                                matches.len() - 1
                            } else {
                                *cursor - 1
                            };
                        }
                    }
                    KeyEvent::Down => {
                        if !matches.is_empty() {
                            *cursor = (*cursor + 1) % matches.len();
                        }
                    }
                    KeyEvent::Enter => {
                        if let Some(item) = matches.get(*cursor).copied().cloned() {
                            status_banner = interact_with_item(ws, term, &item)?;
                        }
                    }
                    KeyEvent::Backspace if query.as_string().is_empty() => {
                        let ret = *return_cat;
                        mode = restore_mode(ret);
                    }
                    KeyEvent::Ctrl('c') => {
                        let ret = *return_cat;
                        if ws.is_dirty() {
                            mode = ScreenMode::ConfirmQuit { return_to_cat: ret };
                        } else {
                            return Ok(if saved_at_least_once {
                                TuiOutcome::Saved
                            } else {
                                TuiOutcome::Quit
                            });
                        }
                    }
                    other => {
                        let _ = scroll;
                        if query.handle_key(&other) {
                            *cursor = 0;
                        }
                    }
                }
            }

            ScreenMode::DiffPreview {
                scroll,
                return_to_cat,
            } => {
                let max_s = estimate_diff_max_scroll(ws, term.size());
                if *scroll > max_s {
                    *scroll = max_s;
                }
                match key {
                    KeyEvent::Up | KeyEvent::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                    }
                    KeyEvent::Down | KeyEvent::Char('j') => {
                        if *scroll < max_s {
                            *scroll += 1;
                        }
                    }
                    KeyEvent::PageUp => {
                        *scroll = scroll.saturating_sub(8);
                    }
                    KeyEvent::PageDown => {
                        *scroll = (*scroll + 8).min(max_s);
                    }
                    KeyEvent::Enter
                    | KeyEvent::Char('s')
                    | KeyEvent::Char('y')
                    | KeyEvent::Char('Y') => match ws.save() {
                        Ok(()) => {
                            saved_at_least_once = true;
                            let ret = *return_to_cat;
                            mode = restore_mode(ret);
                            status_banner = Some((
                                false,
                                "✓ 所有配置已通过完整性校验并以 0600 权限原子保存".into(),
                            ));
                        }
                        Err(err) => {
                            let ret = *return_to_cat;
                            mode = restore_mode(ret);
                            status_banner = Some((
                                true,
                                format!("✗ 保存校验未通过: {}", sanitize_single_line(&err.to_string())),
                            ));
                        }
                    },
                    KeyEvent::Esc
                    | KeyEvent::Backspace
                    | KeyEvent::Left
                    | KeyEvent::Char('n')
                    | KeyEvent::Char('q') => {
                        let ret = *return_to_cat;
                        mode = restore_mode(ret);
                    }
                    KeyEvent::Ctrl('c') => {
                        let ret = *return_to_cat;
                        if ws.is_dirty() {
                            mode = ScreenMode::ConfirmQuit { return_to_cat: ret };
                        } else {
                            return Ok(if saved_at_least_once {
                                TuiOutcome::Saved
                            } else {
                                TuiOutcome::Quit
                            });
                        }
                    }
                    _ => {}
                }
            }

            ScreenMode::ConfirmQuit { return_to_cat } => match key {
                KeyEvent::Char('y')
                | KeyEvent::Char('Y')
                | KeyEvent::Char('q')
                | KeyEvent::Ctrl('c') => {
                    return Ok(if saved_at_least_once {
                        TuiOutcome::Saved
                    } else {
                        TuiOutcome::Quit
                    });
                }
                KeyEvent::Char('s') => {
                    let ret = *return_to_cat;
                    mode = ScreenMode::DiffPreview {
                        scroll: 0,
                        return_to_cat: ret,
                    };
                }
                KeyEvent::Esc | KeyEvent::Char('n') | KeyEvent::Char('N') | KeyEvent::Backspace => {
                    let ret = *return_to_cat;
                    mode = restore_mode(ret);
                }
                _ => {}
            },
        }
    }
}

fn restore_mode(return_to_cat: Option<(usize, usize)>) -> ScreenMode {
    match return_to_cat {
        Some((cat_idx, item_cursor)) => ScreenMode::CategoryItems {
            cat_idx,
            item_cursor,
            scroll: 0,
        },
        None => ScreenMode::Categories,
    }
}

fn toggle_bool_item(ws: &mut ConfigWorkspace, item: &TuiItem) -> (bool, String) {
    let next = if item.edit_initial == "true" {
        "false"
    } else {
        "true"
    };
    match ws.set_key(&item.key, next) {
        Ok(out) => {
            let warn = if out.shadowed_by_process_env {
                "（注意: 当前进程环境变量正在覆盖该项）"
            } else {
                ""
            };
            (false, format!("已暂存 {} = {next}{warn}（按 s 保存）", item.key))
        }
        Err(err) => (true, format!("✗ {err}")),
    }
}

fn unset_or_delete_item(ws: &mut ConfigWorkspace, item: &TuiItem) -> (bool, String) {
    match &item.kind {
        ItemKind::Action(ActionKind::DeleteModelAlias(alias)) => {
            match ws.unset_key(&format!("models.aliases.{alias}")) {
                Ok(_) => (false, format!("已移除模型别名 `{alias}`（按 s 保存）")),
                Err(e) => (true, format!("✗ {e}")),
            }
        }
        ItemKind::Action(ActionKind::DeleteCronTask(id)) => {
            match ws.unset_key(&format!("scheduler.cron_tasks.{id}")) {
                Ok(_) => (false, format!("已移除定时任务 `{id}`（按 s 保存）")),
                Err(e) => (true, format!("✗ {e}")),
            }
        }
        ItemKind::Action(ActionKind::DeleteMcpServer(name)) => {
            match ws.unset_key(&format!("mcp.servers.{name}")) {
                Ok(_) => (false, format!("已移除 MCP 服务 `{name}`（按 s 保存）")),
                Err(e) => (true, format!("✗ {e}")),
            }
        }
        ItemKind::Action(ActionKind::DeleteMcpRule(idx)) => match ws.remove_mcp_rule(*idx) {
            Ok(true) => (false, format!("已移除 MCP 审批规则 #{}（按 s 保存）", idx + 1)),
            Ok(false) => (false, "该审批规则已不存在".into()),
            Err(e) => (true, format!("✗ {e}")),
        },
        ItemKind::Action(_) | ItemKind::Info { .. } => {
            (false, "该操作项无需重置".into())
        }
        ItemKind::Secret { env_key, .. } => match ws.unset_key(&item.key) {
            Ok(out) => (
                false,
                if out.removed {
                    format!(
                        "已从 {} 移除凭据 `{}`（按 s 保存）",
                        out.target_file, out.canonical_key
                    )
                } else {
                    format!("凭据 `{env_key}` 当前未在 {} 中显式设置", out.target_file)
                },
            ),
            Err(e) => (true, format!("✗ {e}")),
        },
        _ => match ws.unset_key(&item.key) {
            Ok(out) => (
                false,
                if out.removed {
                    format!("已将 `{}` 重置为默认值（按 s 保存）", item.key)
                } else {
                    format!("`{}` 已处于默认状态", item.key)
                },
            ),
            Err(e) => (true, format!("✗ {e}")),
        },
    }
}

fn interact_with_item(
    ws: &mut ConfigWorkspace,
    term: &mut dyn TermBackend,
    item: &TuiItem,
) -> Result<Option<(bool, String)>> {
    match &item.kind {
        ItemKind::Bool => Ok(Some(toggle_bool_item(ws, item))),
        ItemKind::Info { note } => Ok(Some((false, note.clone()))),
        ItemKind::Enum(options) | ItemKind::MultiSelect(options) => {
            let multi = matches!(item.kind, ItemKind::MultiSelect(_));
            if let Some(chosen) = run_choice_modal(
                term,
                &item.title,
                &item.key,
                options,
                &item.edit_initial,
                multi,
            )? {
                return Ok(Some(match ws.set_key(&item.key, &chosen) {
                    Ok(_) => (false, format!("已暂存 {} = {chosen}（按 s 保存）", item.key)),
                    Err(e) => (true, format!("✗ {e}")),
                }));
            }
            Ok(None)
        }
        ItemKind::Text { hint } => {
            if let Some(val) = run_line_modal(
                term,
                &item.title,
                &item.key,
                hint,
                &item.edit_initial,
                false,
            )? {
                return Ok(Some(match ws.set_key(&item.key, &val) {
                    Ok(out) => {
                        let warn = if out.shadowed_by_process_env {
                            "（注意: 当前进程环境变量覆盖该文件值）"
                        } else {
                            ""
                        };
                        let summary = if out.secret
                            || item.key.ends_with(".headers")
                            || item.key.ends_with(".env")
                        {
                            format!("已暂存 {}{warn}（按 s 保存）", item.key)
                        } else {
                            format!("已暂存 {} = {val}{warn}（按 s 保存）", item.key)
                        };
                        (false, summary)
                    }
                    Err(e) => (true, format!("✗ {e}")),
                }));
            }
            Ok(None)
        }
        ItemKind::Secret { env_key, hint } => {
            let modal_key = if item.key.starts_with("secrets.") || ws.is_profile_mode() {
                env_key.as_str()
            } else {
                item.key.as_str()
            };
            if let Some(val) = run_line_modal(term, &item.title, modal_key, hint, "", true)? {
                if val.is_empty() {
                    return Ok(Some((
                        false,
                        format!("输入为空，保持 `{modal_key}` 现有值不变（如需清除请按 u）"),
                    )));
                }
                return Ok(Some(match ws.set_key(&item.key, &val) {
                    Ok(out) => {
                        let warn = if out.shadowed_by_process_env {
                            "（警告: 当前进程环境变量正在覆盖文件中的同名凭据）"
                        } else {
                            ""
                        };
                        (
                            false,
                            format!(
                                "已暂存密钥 `{}` = {MASKED_SECRET} -> {}{warn}（按 s 保存）",
                                out.canonical_key, out.target_file
                            ),
                        )
                    }
                    Err(e) => (true, format!("✗ {e}")),
                }));
            }
            Ok(None)
        }
        ItemKind::Action(action) => run_action_modal(ws, term, action),
    }
}

fn run_action_modal(
    ws: &mut ConfigWorkspace,
    term: &mut dyn TermBackend,
    action: &ActionKind,
) -> Result<Option<(bool, String)>> {
    match action {
        ActionKind::DeleteModelAlias(alias) => Ok(Some(match ws.unset_key(&format!("models.aliases.{alias}")) {
            Ok(_) => (false, format!("已删除模型别名 `{alias}`（按 s 保存）")),
            Err(e) => (true, format!("✗ {e}")),
        })),
        ActionKind::DeleteCronTask(id) => Ok(Some(match ws.unset_key(&format!("scheduler.cron_tasks.{id}")) {
            Ok(_) => (false, format!("已删除定时任务 `{id}`（按 s 保存）")),
            Err(e) => (true, format!("✗ {e}")),
        })),
        ActionKind::DeleteMcpServer(name) => Ok(Some(match ws.unset_key(&format!("mcp.servers.{name}")) {
            Ok(_) => (false, format!("已删除 MCP 服务 `{name}`（按 s 保存）")),
            Err(e) => (true, format!("✗ {e}")),
        })),
        ActionKind::DeleteMcpRule(idx) => Ok(Some(match ws.remove_mcp_rule(*idx) {
            Ok(true) => (false, format!("已删除 MCP 审批规则 #{}（按 s 保存）", idx + 1)),
            Ok(false) => (false, "该审批规则已不存在".into()),
            Err(e) => (true, format!("✗ {e}")),
        })),
        ActionKind::AddMcpRule => {
            let Some(server_raw) = run_line_modal(
                term,
                "新增 MCP 审批规则 — 第 1/3 步：目标服务名 (server)",
                "mcp.rules[].server",
                "填写具体服务名或 `*`（匹配所有 MCP 服务）",
                "*",
                false,
            )?
            else {
                return Ok(None);
            };
            let Some(glob_raw) = run_line_modal(
                term,
                "新增 MCP 审批规则 — 第 2/3 步：工具名通配模式 (tool_glob)",
                "mcp.rules[].tool_glob",
                "支持 `*` 和 `?` 通配符（例如 `get_*`、`list_*` 或 `*`）",
                "get_*",
                false,
            )?
            else {
                return Ok(None);
            };
            let Some(action_str) = run_enum_modal(
                term,
                "新增 MCP 审批规则 — 第 3/3 步：放行或拒绝 (action)",
                "mcp.rules[].action",
                MCP_RULE_ACTION_OPTIONS,
                "allow",
            )?
            else {
                return Ok(None);
            };
            let rule = McpApprovalRule {
                server: server_raw.trim().to_string(),
                tool_glob: glob_raw.trim().to_string(),
                action: if action_str == "allow" {
                    RuleAction::Allow
                } else {
                    RuleAction::Deny
                },
            };
            Ok(Some(match ws.add_mcp_rule(&rule) {
                Ok(()) => (
                    false,
                    format!(
                        "✓ 已新增 MCP 规则 `{} / {} -> {action_str}`（按 s 保存）",
                        rule.server, rule.tool_glob
                    ),
                ),
                Err(e) => (true, format!("✗ {e}")),
            }))
        }
        ActionKind::AddModelAlias => {
            let Some(name_raw) = run_line_modal(
                term,
                "新增模型别名 — 第 1/3 步：别名名称",
                "models.aliases.<alias>",
                "仅限 ASCII 字母、数字、- 和 _，且不可为 default（例如 fast、deep、pro）",
                "",
                false,
            )?
            else {
                return Ok(None);
            };
            let alias = name_raw.trim();
            if !valid_model_alias(alias) {
                return Ok(Some((
                    true,
                    format!("✗ 模型别名 `{alias}` 格式无效（仅允许 ASCII 字母、数字、-、_，不可为 default）"),
                )));
            }
            let Some(provider) = run_enum_modal(
                term,
                "新增模型别名 — 第 2/3 步：模型服务商",
                &format!("models.aliases.{alias}.provider"),
                PROVIDER_OPTIONS_WITH_DISABLED,
                "gemini",
            )?
            else {
                return Ok(None);
            };
            let suggested_model = match classify_provider(&provider) {
                ProviderKind::Gemini => "gemini-3.8-pro",
                ProviderKind::CodexOAuth => "gpt-6.2-astra",
                ProviderKind::DeepSeek => "deepseek-reasoner",
                ProviderKind::OpenAi => "gpt-6.2-sol",
                _ => "",
            };
            let Some(model_raw) = run_line_modal(
                term,
                "新增模型别名 — 第 3/3 步：模型名称",
                &format!("models.aliases.{alias}.model"),
                "输入目标模型 ID",
                suggested_model,
                false,
            )?
            else {
                return Ok(None);
            };
            ws.set_key(&format!("models.aliases.{alias}.provider"), &provider)?;
            ws.set_key(&format!("models.aliases.{alias}.model"), model_raw.trim())?;
            Ok(Some((
                false,
                format!("✓ 已新增模型别名 `{alias}` ({provider} / {})（按 s 保存）", model_raw.trim()),
            )))
        }
        ActionKind::AddCustomSecret => {
            let Some(key_raw) = run_line_modal(
                term,
                "新增自定义密钥 — 第 1/2 步：环境变量名",
                "secrets.<ENV_KEY>",
                "格式 ^[A-Za-z_][A-Za-z0-9_]*$（例如 MCP_GITHUB_TOKEN）",
                "",
                false,
            )?
            else {
                return Ok(None);
            };
            let env_key = key_raw.trim();
            if let Err(e) = validate_env_key_name(env_key) {
                return Ok(Some((true, format!("✗ {e}"))));
            }
            let Some(secret_val) = run_line_modal(
                term,
                "新增自定义密钥 — 第 2/2 步：密钥值（掩码输入）",
                env_key,
                "输入过程中全程隐藏为 *，将安全写入 0600 secrets.env",
                "",
                true,
            )?
            else {
                return Ok(None);
            };
            match ws.set_key(&format!("secrets.{env_key}"), &secret_val) {
                Ok(_) => Ok(Some((
                    false,
                    format!("✓ 已新增密钥 `{env_key}` = {MASKED_SECRET}（按 s 保存）"),
                ))),
                Err(e) => Ok(Some((true, format!("✗ {e}")))),
            }
        }
        ActionKind::AddCronTask => {
            let Some(id_raw) = run_line_modal(
                term,
                "新增定时任务 — 第 1/4 步：任务 ID",
                "scheduler.cron_tasks.<id>",
                "1–64 位 ASCII 字母、数字、- 或 _（例如 daily-review）",
                "",
                false,
            )?
            else {
                return Ok(None);
            };
            let id = id_raw.trim().to_string();
            let Some(cron_raw) = run_line_modal(
                term,
                "新增定时任务 — 第 2/4 步：5 段 Cron 表达式",
                &format!("scheduler.cron_tasks.{id}.cron"),
                "分 时 日 月 周（例如 `0 9 * * 1-5` 表示工作日 09:00）",
                "0 9 * * *",
                false,
            )?
            else {
                return Ok(None);
            };
            let default_tz = ws
                .effective_config()
                .map(|c| c.timezone)
                .unwrap_or_else(|_| "Asia/Shanghai".into());
            let Some(tz_raw) = run_line_modal(
                term,
                "新增定时任务 — 第 3/4 步：IANA 时区",
                &format!("scheduler.cron_tasks.{id}.timezone"),
                "例如 Asia/Shanghai 或 UTC",
                &default_tz,
                false,
            )?
            else {
                return Ok(None);
            };
            let Some(prompt_raw) = run_line_modal(
                term,
                "新增定时任务 — 第 4/4 步：任务提示词",
                &format!("scheduler.cron_tasks.{id}.prompt"),
                "触发时交给主 Agent 核查并汇报的指令内容",
                "",
                false,
            )?
            else {
                return Ok(None);
            };
            let task = CronTaskConfig {
                id: id.clone(),
                cron: cron_raw.trim().to_string(),
                timezone: tz_raw.trim().to_string(),
                prompt: prompt_raw,
            };
            Ok(Some(match ws.upsert_cron_task(&task) {
                Ok(()) => (false, format!("✓ 已新增定时任务 `{id}`（按 s 保存）")),
                Err(e) => (true, format!("✗ {e}")),
            }))
        }
        ActionKind::AddMcpServer => {
            let Some(name_raw) = run_line_modal(
                term,
                "新增 MCP 服务 — 第 1/3 步：服务名称",
                "mcp.servers.<name>",
                "用于工具命名空间与状态标识（例如 github、filesystem）",
                "",
                false,
            )?
            else {
                return Ok(None);
            };
            let name = name_raw.trim().to_string();
            if name.is_empty() {
                return Ok(Some((true, "✗ MCP 服务名称不能为空".into())));
            }
            let Some(transport_str) = run_enum_modal(
                term,
                "新增 MCP 服务 — 第 2/3 步：传输协议",
                &format!("mcp.servers.{name}.transport"),
                MCP_TRANSPORT_OPTIONS,
                "stdio",
            )?
            else {
                return Ok(None);
            };
            let mut srv = McpServerConfig {
                name: name.clone(),
                enabled: true,
                ..McpServerConfig::default()
            };
            if transport_str == "streamable_http" {
                srv.transport = McpTransport::StreamableHttp;
                let Some(url_raw) = run_line_modal(
                    term,
                    "新增 MCP 服务 — 第 3/3 步：Streamable HTTP URL",
                    &format!("mcp.servers.{name}.url"),
                    "例如 https://mcp.example.com/mcp",
                    "",
                    false,
                )?
                else {
                    return Ok(None);
                };
                srv.url = url_raw.trim().to_string();
            } else {
                srv.transport = McpTransport::Stdio;
                let Some(cmd_raw) = run_line_modal(
                    term,
                    "新增 MCP 服务 — 第 3/4 步：启动命令 (command)",
                    &format!("mcp.servers.{name}.command"),
                    "例如 npx、uvx 或二进制绝对路径",
                    "",
                    false,
                )?
                else {
                    return Ok(None);
                };
                let Some(args_raw) = run_line_modal(
                    term,
                    "新增 MCP 服务 — 第 4/4 步：命令参数列表 (args)",
                    &format!("mcp.servers.{name}.args"),
                    "逗号分隔参数或 JSON 数组（例如 `-y, @modelcontextprotocol/server-filesystem`）",
                    "",
                    false,
                )?
                else {
                    return Ok(None);
                };
                srv.command = cmd_raw.trim().to_string();
                srv.args = match parse_string_list(&args_raw) {
                    Ok(a) => a,
                    Err(e) => return Ok(Some((true, format!("✗ {e}")))),
                };
            }
            Ok(Some(match ws.upsert_mcp_server(&srv) {
                Ok(()) => (false, format!("✓ 已新增 MCP 服务 `{name}`（可在列表中继续配置参数，按 s 保存）")),
                Err(e) => (true, format!("✗ {e}")),
            }))
        }
    }
}

fn run_enum_modal(
    term: &mut dyn TermBackend,
    title: &str,
    key_label: &str,
    options: &[(&str, &str)],
    current: &str,
) -> Result<Option<String>> {
    run_choice_modal(term, title, key_label, options, current, false)
}

fn run_choice_modal(
    term: &mut dyn TermBackend,
    title: &str,
    key_label: &str,
    options: &[(&str, &str)],
    current: &str,
    multi: bool,
) -> Result<Option<String>> {
    let mut checked: Vec<bool> = options
        .iter()
        .map(|(name, _)| {
            current
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case(name))
        })
        .collect();
    let mut selected = options
        .iter()
        .position(|(v, _)| v.eq_ignore_ascii_case(current))
        .unwrap_or(0);

    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        lines.push(
            format!(
                "\x1b[1;36m{}",
                truncate_to_width(
                    &format!("{} · {title}", if multi { "多选" } else { "选择枚举值" }),
                    cols
                )
            ) + "\x1b[0m",
        );
        lines.push(truncate_to_width(&format!("键路径: {key_label}"), cols));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));
        let mut focus_idx = lines.len();
        for (idx, (val, desc)) in options.iter().enumerate() {
            let text = if desc.is_empty() {
                (*val).to_string()
            } else {
                format!("{val} — {desc}")
            };
            let text = if multi {
                format!("[{}] {text}", if checked[idx] { "x" } else { " " })
            } else {
                text
            };
            if idx == selected {
                focus_idx = lines.len();
                let trunc = truncate_to_width(&format!("  ❯ {text}"), cols);
                lines.push(format!("\x1b[1;32m{trunc}\x1b[0m"));
            } else {
                lines.push(truncate_to_width(&format!("    {text}"), cols));
            }
        }
        lines.push(String::new());
        lines.push(truncate_to_width(
            if multi {
                "[↑/↓] 移动  [空格] 勾选  [Enter] 确认  [Esc] 取消"
            } else {
                "[↑/↓ 或 j/k] 选择  [Enter] 确认  [Esc/←] 取消"
            },
            cols,
        ));
        let visible = fit_modal_lines(lines, rows, focus_idx);
        term.render_frame(&visible.join("\n"))?;

        match term.read_key()? {
            KeyEvent::Up | KeyEvent::Char('k') => {
                selected = if selected == 0 {
                    options.len() - 1
                } else {
                    selected - 1
                };
            }
            KeyEvent::Down | KeyEvent::Char('j') => {
                selected = (selected + 1) % options.len();
            }
            KeyEvent::Char(' ') if multi => checked[selected] = !checked[selected],
            KeyEvent::Enter if multi => {
                let values = options
                    .iter()
                    .zip(&checked)
                    .filter_map(|((key, _), &set)| set.then_some(*key))
                    .collect::<Vec<_>>();
                return Ok(Some(values.join(",")));
            }
            KeyEvent::Enter => return Ok(Some(options[selected].0.to_string())),
            KeyEvent::Esc | KeyEvent::Left | KeyEvent::Backspace | KeyEvent::Ctrl('c') | KeyEvent::Eof => {
                return Ok(None);
            }
            _ => {}
        }
    }
}

fn run_line_modal(
    term: &mut dyn TermBackend,
    title: &str,
    key_label: &str,
    hint: &str,
    initial: &str,
    secret: bool,
) -> Result<Option<String>> {
    let mut buf = LineBuffer::new(initial, secret);
    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        let header = if secret {
            format!("安全编辑密钥 · {title}")
        } else {
            format!("编辑配置项 · {title}")
        };
        lines.push(format!(
            "\x1b[1;36m{}\x1b[0m",
            truncate_to_width(&header, cols)
        ));
        lines.push(truncate_to_width(&format!("目标键: {key_label}"), cols));
        lines.push(truncate_to_width(hint, cols));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));
        lines.push(String::new());
        let focus_idx = lines.len();
        if cols <= 4 {
            lines.push(buf.render_with_cursor(cols));
        } else {
            let box_w = cols - 4;
            lines.push(format!("  > {}", buf.render_with_cursor(box_w)));
        }
        lines.push(String::new());
        lines.push(truncate_to_width(
            "[Enter] 确认暂存  [Esc] 取消  [←/→/Backspace] 编辑  [Ctrl-U] 清空",
            cols,
        ));
        let visible = fit_modal_lines(lines, rows, focus_idx);
        term.render_frame(&visible.join("\n"))?;

        let key = term.read_key()?;
        match key {
            KeyEvent::Enter => return Ok(Some(buf.as_string())),
            KeyEvent::Esc | KeyEvent::Ctrl('c') | KeyEvent::Eof => return Ok(None),
            other => {
                buf.handle_key(&other);
            }
        }
    }
}

fn render_screen(
    ws: &ConfigWorkspace,
    (cols, rows): (usize, usize),
    cat_cursor: usize,
    mode: &ScreenMode,
    all_items: &[TuiItem],
    status_banner: Option<&(bool, String)>,
) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let mut lines: Vec<String> = Vec::new();

    let dirty_tag = if ws.is_dirty() {
        " [有未保存修改*]"
    } else {
        " [已同步]"
    };
    let mode_tag = if ws.is_profile_mode() {
        "标准档案 (~/.aumn/agent)"
    } else {
        "独立配置 (--config)"
    };
    let services = ws
        .effective_config()
        .ok()
        .map(|cfg| {
            let enabled = [
                cfg.hub.enabled.then_some("Hub"),
                cfg.cal.enabled.then_some("Cal"),
                cfg.models.acp_coder.enabled.then_some("编码"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            if enabled.is_empty() {
                "独立运行".to_string()
            } else {
                enabled.join(" + ")
            }
        })
        .unwrap_or_default();
    let top_plain = format!("⚙ aumn-agent 配置中心 · {services}{dirty_tag} · {mode_tag}");
    lines.push(format!(
        "\x1b[1;36m{}\x1b[0m",
        truncate_to_width(&top_plain, cols)
    ));
    lines.push(truncate_to_width(&"─".repeat(cols), cols));

    let footer_lines_reserved = if status_banner.is_some() { 3 } else { 2 };
    let body_budget = rows.saturating_sub(lines.len() + footer_lines_reserved);

    match mode {
        ScreenMode::Categories => {
            if body_budget >= 3 {
                lines.push(truncate_to_width(
                    "请选择配置分类（按 / 全局搜索，按 w 启动快速向导，按 s 预览并保存，按 q 退出）:",
                    cols,
                ));
            }
            let reserve = if body_budget >= 5 { 3 } else { usize::from(body_budget >= 3) };
            let list_budget = body_budget.saturating_sub(reserve).max(1);
            let start = viewport_start(cat_cursor, CATEGORIES.len(), list_budget);
            for (idx, (name, desc)) in CATEGORIES
                .iter()
                .enumerate()
                .skip(start)
                .take(list_budget)
            {
                let cat_dirty = idx > 0
                    && all_items
                        .iter()
                        .any(|it| it.category_idx == idx && it.dirty);
                let mark = if cat_dirty { "*" } else { " " };
                let prefix = if idx == cat_cursor { "❯ " } else { "  " };
                let row = format!("{prefix}{:>2}.{} {} — {}", idx + 1, mark, name, desc);
                let trunc = truncate_to_width(&row, cols);
                if idx == cat_cursor {
                    lines.push(format!("\x1b[1;32m{trunc}\x1b[0m"));
                } else {
                    lines.push(trunc);
                }
            }
            if body_budget >= 5 {
                lines.push(String::new());
                let files_hint = match ws.mcp_toml_path() {
                    Some(mcp) => format!(
                        "文件: {} | {} | {}",
                        ws.agent_toml_path().display(),
                        ws.secrets_env_path().display(),
                        mcp.display()
                    ),
                    None => format!(
                        "文件: {} | {}",
                        ws.agent_toml_path().display(),
                        ws.secrets_env_path().display()
                    ),
                };
                lines.push(format!(
                    "\x1b[2m{}\x1b[0m",
                    truncate_to_width(&files_hint, cols)
                ));
            }
        }

        ScreenMode::CategoryItems {
            cat_idx,
            item_cursor,
            ..
        } => {
            let (cat_title, _) = CATEGORIES[*cat_idx];
            let header = format!("分类 {}/{}: {}", cat_idx + 1, CATEGORIES.len(), cat_title);
            lines.push(format!(
                "\x1b[1;33m{}\x1b[0m",
                truncate_to_width(&header, cols)
            ));
            let show_mcp_hint = *cat_idx == 9 && ws.is_profile_mode() && body_budget >= 4;
            if show_mcp_hint {
                lines.push(format!(
                    "\x1b[36m{}\x1b[0m",
                    truncate_to_width(
                        "提示: mcp/config.toml 中 stdio 服务的相对 cwd 相对于 ~/.aumn/agent/mcp/ 解析",
                        cols
                    )
                ));
            }
            let cat_items: Vec<&TuiItem> = all_items
                .iter()
                .filter(|it| it.category_idx == *cat_idx)
                .collect();
            let cur = (*item_cursor).min(cat_items.len().saturating_sub(1));
            let extra_header = if show_mcp_hint { 2 } else { 1 };
            let show_detail = body_budget >= extra_header + 2;
            let list_budget = body_budget
                .saturating_sub(extra_header + usize::from(show_detail))
                .max(1);
            let start = viewport_start(cur, cat_items.len(), list_budget);

            for (idx, item) in cat_items.iter().enumerate().skip(start).take(list_budget) {
                lines.push(format_item_row(item, idx == cur, false, cols));
            }

            if show_detail
                && let Some(sel) = cat_items.get(cur)
            {
                let mut detail = format!("键: {}", sel.key);
                if let Some(env) = &sel.env_name {
                    detail.push_str(&format!(" ({env})"));
                }
                if let Some(shadow) = sel.shadowed {
                    detail.push_str(&format!(
                        "  ⚠ 警告: 进程环境变量正覆盖 {} 中的设置",
                        shadow.cli_badge()
                    ));
                }
                lines.push(format!(
                    "\x1b[33m{}\x1b[0m",
                    truncate_to_width(&detail, cols)
                ));
            }
        }

        ScreenMode::Search { query, cursor, .. } => {
            let prefix = "🔍 全局搜索: ";
            let prefix_w = display_width(prefix);
            if cols > prefix_w + 2 {
                let q_render = query.render_with_cursor(cols - prefix_w);
                lines.push(format!("\x1b[1;33m{prefix}\x1b[0m{q_render}"));
            } else {
                lines.push(truncate_to_width(
                    &format!("{prefix}{}", sanitize_single_line(&query.as_string())),
                    cols,
                ));
            }

            let matches = filter_items(all_items, &query.as_string());
            if matches.is_empty() {
                lines.push(truncate_to_width(
                    "  （未找到匹配的配置项；支持按中文名称、键路径或环境变量名检索）",
                    cols,
                ));
            } else {
                let cur = (*cursor).min(matches.len() - 1);
                let show_info = body_budget >= 3;
                let list_budget = body_budget
                    .saturating_sub(1 + usize::from(show_info))
                    .max(1);
                let start = viewport_start(cur, matches.len(), list_budget);
                for (idx, item) in matches.iter().enumerate().skip(start).take(list_budget) {
                    lines.push(format_item_row(item, idx == cur, true, cols));
                }
                if show_info
                    && let Some(sel) = matches.get(cur)
                {
                    let cat_name = CATEGORIES[sel.category_idx].0;
                    let info = format!("所属分类: [{}] · 键: {}", cat_name, sel.key);
                    lines.push(format!(
                        "\x1b[2m{}\x1b[0m",
                        truncate_to_width(&info, cols)
                    ));
                }
            }
        }

        ScreenMode::DiffPreview { scroll, .. } => {
            lines.push(format!(
                "\x1b[1;33m{}\x1b[0m",
                truncate_to_width("脱敏变更预览（按 Enter / s / y 校验并原子保存，按 Esc 返回编辑）", cols)
            ));
            let diff_lines = build_diff_preview_lines(ws, cols);
            let list_budget = body_budget.saturating_sub(1).max(1);
            let max_s = diff_lines.len().saturating_sub(list_budget);
            let s = (*scroll).min(max_s);
            for line in diff_lines.into_iter().skip(s).take(list_budget) {
                lines.push(line);
            }
        }

        ScreenMode::ConfirmQuit { .. } => {
            if body_budget >= 5 {
                lines.push(String::new());
            }
            lines.push(format!(
                "\x1b[1;33m{}\x1b[0m",
                truncate_to_width("⚠ 检测到尚未保存的配置变更！", cols)
            ));
            lines.push(truncate_to_width(
                "  - 按 [s] 预览变更并保存",
                cols,
            ));
            lines.push(truncate_to_width(
                "  - 按 [y] 或 [q] 放弃未保存的修改并直接退出",
                cols,
            ));
            lines.push(truncate_to_width(
                "  - 按 [Esc] 或 [n] 返回继续编辑",
                cols,
            ));
        }
    }

    while lines.len() + footer_lines_reserved < rows {
        lines.push(String::new());
    }

    let mut footer = Vec::new();
    if let Some((is_err, msg)) = status_banner {
        let color = if *is_err { "\x1b[1;31m" } else { "\x1b[1;32m" };
        footer.push(format!(
            "{color}{}\x1b[0m",
            truncate_to_width(&sanitize_single_line(msg), cols)
        ));
    }
    footer.push(truncate_to_width(&"─".repeat(cols), cols));
    let help = match mode {
        ScreenMode::Categories => {
            "[↑/↓ j/k] 移动  [Enter] 打开分类  [/] 搜索  [w] 快速向导  [s] 预览保存  [q] 退出"
        }
        ScreenMode::CategoryItems { .. } => {
            "[↑/↓] 移动  [Enter] 编辑  [Space] 切换开关  [u] 重置默认  [/] 搜索  [s] 保存  [←/Esc] 返回"
        }
        ScreenMode::Search { .. } => {
            "[输入文字] 实时检索  [↑/↓] 选择结果  [Enter] 编辑项  [Esc] 退出搜索"
        }
        ScreenMode::DiffPreview { .. } => {
            "[Enter/s/y] 确认校验并保存  [↑/↓] 滚动  [Esc/n] 返回编辑"
        }
        ScreenMode::ConfirmQuit { .. } => "[s] 预览并保存  [y/q] 放弃修改退出  [Esc/n] 继续编辑",
    };
    footer.push(format!("\x1b[2m{}\x1b[0m", truncate_to_width(help, cols)));

    if lines.len() + footer.len() <= rows {
        lines.extend(footer);
    } else if rows > footer.len() {
        lines.truncate(rows - footer.len());
        lines.extend(footer);
    } else {
        lines.truncate(rows);
    }

    lines.join("\n")
}

fn build_diff_preview_lines(ws: &ConfigWorkspace, cols: usize) -> Vec<String> {
    let mut diff_lines: Vec<String> = Vec::new();
    match ws.masked_diff_groups() {
        Ok(groups) if groups.is_empty() => {
            diff_lines.push(truncate_to_width(
                "  当前没有任何未保存的修改（仍可按 Enter 校验并确认 0600 权限）。",
                cols,
            ));
        }
        Ok(groups) => {
            for g in groups {
                diff_lines.push(format!(
                    "\x1b[1;36m{}\x1b[0m",
                    truncate_to_width(&format!("● {} ({})", g.label, g.path.display()), cols)
                ));
                for ch in g.changes {
                    let sym = match ch.kind {
                        DiffKind::Added => "+",
                        DiffKind::Modified => "~",
                        DiffKind::Removed => "-",
                    };
                    let text = sanitize_single_line(&format!(
                        "  {sym} {}: {} -> {}",
                        ch.key, ch.before, ch.after
                    ));
                    diff_lines.push(truncate_to_width(&text, cols));
                }
            }
        }
        Err(e) => {
            diff_lines.push(format!(
                "\x1b[31m{}\x1b[0m",
                truncate_to_width(
                    &format!("无法生成预览: {}", sanitize_single_line(&e.to_string())),
                    cols
                )
            ));
        }
    }
    if let Err(err) = ws.validate() {
        diff_lines.push(format!(
            "\x1b[1;31m{}\x1b[0m",
            truncate_to_width(
                &format!("✗ 预校验警告: {}", sanitize_single_line(&err.to_string())),
                cols
            )
        ));
    } else {
        diff_lines.push(format!(
            "\x1b[32m{}\x1b[0m",
            truncate_to_width("✓ 完整性预校验通过", cols)
        ));
    }
    diff_lines
}

fn estimate_diff_max_scroll(ws: &ConfigWorkspace, (cols, rows): (usize, usize)) -> usize {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let diff_lines = build_diff_preview_lines(ws, cols);
    let body_budget = rows.saturating_sub(4);
    let list_budget = body_budget.saturating_sub(1).max(1);
    diff_lines.len().saturating_sub(list_budget)
}

fn fit_modal_lines(lines: Vec<String>, max_rows: usize, focus_idx: usize) -> Vec<String> {
    let max_rows = max_rows.max(1);
    if lines.len() <= max_rows {
        return lines;
    }
    let half = max_rows / 2;
    let start = if focus_idx <= half {
        0
    } else {
        (focus_idx - half).min(lines.len() - max_rows)
    };
    lines.into_iter().skip(start).take(max_rows).collect()
}

fn format_item_row(item: &TuiItem, selected: bool, include_cat: bool, cols: usize) -> String {
    let prefix = if selected { "❯ " } else { "  " };
    if matches!(item.kind, ItemKind::Action(_)) {
        let label = if include_cat {
            format!("[{}] {}", CATEGORIES[item.category_idx].0, item.title)
        } else {
            item.title.clone()
        };
        let row = truncate_to_width(&sanitize_single_line(&format!("{prefix}{label}")), cols);
        return if selected {
            format!("\x1b[1;36m{row}\x1b[0m")
        } else {
            format!("\x1b[36m{row}\x1b[0m")
        };
    }

    let badge = item.source.tui_badge(item.dirty);
    let shadow_mark = if item.shadowed.is_some() { "⚠" } else { "" };
    let right = format!("{badge}{shadow_mark}");
    let right_w = display_width(&right);

    let title_part = if include_cat {
        format!("[{}] {}", CATEGORIES[item.category_idx].0, item.title)
    } else {
        item.title.clone()
    };

    let left_combined = sanitize_single_line(&format!("{prefix}{title_part}: {}", item.display_val));
    let full_plain = if cols <= right_w + 6 {
        truncate_to_width(&left_combined, cols)
    } else {
        let avail_left = cols - (right_w + 1);
        let left_padded = pad_to_width(&left_combined, avail_left);
        truncate_to_width(&format!("{left_padded} {right}"), cols)
    };

    if selected {
        format!("\x1b[1;32m{full_plain}\x1b[0m")
    } else if item.dirty {
        format!("\x1b[33m{full_plain}\x1b[0m")
    } else {
        full_plain
    }
}

fn viewport_start(cursor: usize, total: usize, height: usize) -> usize {
    if total <= height || cursor < height / 2 {
        0
    } else {
        (cursor - height / 2).min(total - height)
    }
}

fn filter_items<'a>(all_items: &'a [TuiItem], query: &str) -> Vec<&'a TuiItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all_items.iter().collect();
    }
    all_items
        .iter()
        .filter(|it| {
            it.title.to_lowercase().contains(&q)
                || it.key.to_lowercase().contains(&q)
                || CATEGORIES[it.category_idx].0.to_lowercase().contains(&q)
                || it
                    .env_name
                    .as_ref()
                    .is_some_and(|e| e.to_lowercase().contains(&q))
        })
        .collect()
}

const PROVIDER_OPTIONS: &[(&str, &str)] = &[
    ("gemini", "Google AI Studio Gemini"),
    ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
    ("deepseek", "DeepSeek 官方接口"),
    ("openai", "OpenAI 或兼容接口"),
];

const PROVIDER_OPTIONS_WITH_DISABLED: &[(&str, &str)] = &[
    ("gemini", "Google AI Studio Gemini"),
    ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
    ("deepseek", "DeepSeek 官方接口"),
    ("openai", "OpenAI 或兼容接口"),
    ("disabled", "禁用此路由"),
];

const WORKER_PROVIDER_OPTIONS: &[(&str, &str)] = &[
    ("main", "复用主模型及其密钥、接口地址，无需另配模型"),
    ("gemini", "Google AI Studio Gemini"),
    ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
    ("deepseek", "DeepSeek 官方接口"),
    ("openai", "OpenAI 或兼容接口"),
];

const PATROL_PROVIDER_OPTIONS: &[(&str, &str)] = &[
    ("main", "复用主模型及其密钥、接口地址，无需另配模型"),
    ("gemini", "Google AI Studio Gemini"),
    ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
    ("deepseek", "DeepSeek 官方接口"),
    ("openai", "OpenAI 或兼容接口"),
    ("disabled", "禁用此路由"),
];

const RESEARCH_PROVIDER_OPTIONS: &[(&str, &str)] = &[
    ("inherit", "平滑继承已有模型（worker -> main -> main_fallback）"),
    ("gemini", "Google AI Studio Gemini"),
    ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
    ("deepseek", "DeepSeek 官方接口"),
    ("openai", "OpenAI 或兼容接口"),
    ("disabled", "禁用主动研究模型路由"),
];

const REASONING_EFFORT_OPTIONS: &[(&str, &str)] = &[
    ("off", "关闭推理思考"),
    ("minimal", "极简推理"),
    ("low", "低推理开销（响应最快）"),
    ("medium", "均衡推理"),
    ("high", "深度推理（适合复杂分析）"),
    ("xhigh", "超深度推理"),
    ("max", "最大推理预算"),
];

const ROUTE_TRANSPORT_OPTIONS: &[(&str, &str)] = &[
    ("rest", "标准 HTTP REST / SSE"),
    ("gemini_live_ws", "Gemini Live WebSocket 持久连接"),
];

const ACP_BACKEND_OPTIONS: &[(&str, &str)] = &[
    ("codex", "Codex CLI 编码后端"),
    ("agy", "Antigravity ACP 编码后端"),
];

const ACP_SANDBOX_OPTIONS: &[(&str, &str)] = &[
    ("danger-full-access", "完全访问（由上层审批保护）"),
    ("workspace-write", "仅限工作区目录写入"),
    ("read-only", "只读沙箱（仅 Codex 支持）"),
];

const TRACKING_STRATEGY_OPTIONS: &[(&str, &str)] = &[
    ("debounced_batch_and_due", "事件防抖批处理 + 到期复查（推荐默认）"),
    ("per_event", "每条相关事件立即触发核查"),
    ("periodic_batch", "按周期批量汇总核查"),
    ("item_due_check", "仅按跟踪项计划时间到期核查"),
];

const WORKSPACE_MODE_OPTIONS: &[(&str, &str)] = &[
    ("full-access", "完全访问模式（敏感写操作受审查器保护）"),
    ("workspace-write", "严格工作区沙箱写入模式"),
];

const MCP_EXPOSURE_OPTIONS: &[(&str, &str)] = &[
    ("direct", "直接挂载工具名"),
    ("namespace", "按 server__tool 命名空间挂载"),
    ("search", "按需检索挂载（适合大量工具 + resident_tools）"),
];

const MCP_APPROVAL_OPTIONS: &[(&str, &str)] = &[
    ("allow_all", "全部放行（巡检强制只读，主动研究禁破坏性）"),
    ("read_only_only", "仅允许显式只读工具 (readOnlyHint=true)"),
    ("rule_based", "基于 [[rules]] 规则匹配放行"),
    ("llm_judge", "非破坏性直接放行，破坏性调用由审查模型按上下文自动审批"),
    ("destructive_auto", "非破坏性直接放行，破坏性调用由审查模型按上下文自动审批"),
];

const MCP_TRANSPORT_OPTIONS: &[(&str, &str)] = &[
    ("stdio", "本地子进程标准输入输出 (stdio)"),
    ("streamable_http", "远程 Streamable HTTP 服务"),
];

const MCP_RULE_ACTION_OPTIONS: &[(&str, &str)] = &[
    ("allow", "放行匹配的工具调用 (allow)"),
    ("deny", "拒绝匹配的工具调用 (deny)"),
];

fn build_all_items(ws: &ConfigWorkspace) -> Vec<TuiItem> {
    let entries = ws.show_entries(None, false).unwrap_or_default();
    let eff = ws
        .effective_config()
        .unwrap_or_else(|_| AgentConfig::default());
    let (_, raw_mcp) = ws
        .raw_configs()
        .unwrap_or_else(|_| (AgentConfig::default(), McpConfig::default()));

    let lookup = |key: &str| -> Option<&ConfigEntry> { entries.iter().find(|e| e.key == key) };

    let mut items = Vec::new();

    let mk_entry = |cat: usize, title: &str, key: &str, kind: ItemKind| -> TuiItem {
        if let ItemKind::Secret { ref env_key, .. } = kind {
            let lookup_key = if key.starts_with("secrets.") {
                format!("secrets.{env_key}")
            } else {
                key.to_string()
            };
            let found = lookup(&lookup_key);
            let configured = found.is_some_and(|e| {
                matches!(&e.value, JsonValue::String(s) if !s.is_empty())
            });
            return TuiItem {
                category_idx: cat,
                title: title.to_string(),
                key: key.to_string(),
                env_name: Some(env_key.clone()),
                display_val: if configured {
                    MASKED_SECRET.into()
                } else {
                    "(未设置)".into()
                },
                edit_initial: String::new(),
                source: found.map_or(ValueSource::Default, |e| e.source),
                shadowed: found.and_then(|e| e.shadowed_file_source),
                dirty: ws.is_key_modified(env_key) || ws.is_key_modified(key),
                kind,
            };
        }

        let found = lookup(key);
        let (display_val, edit_initial) = match found.map(|e| &e.value) {
            Some(JsonValue::Null) | None => ("(未设置)".into(), String::new()),
            Some(JsonValue::Bool(b)) => {
                let s = if *b { "true" } else { "false" };
                (
                    if *b { "开启 (true)" } else { "关闭 (false)" }.into(),
                    s.into(),
                )
            }
            Some(JsonValue::Number(n)) => (n.to_string(), n.to_string()),
            Some(JsonValue::String(s)) => (
                if s.is_empty() {
                    "\"\"".into()
                } else {
                    sanitize_single_line(s)
                },
                s.clone(),
            ),
            Some(JsonValue::Array(arr)) => {
                let all_strings = arr.iter().all(JsonValue::is_string);
                let joined: Vec<String> = arr
                    .iter()
                    .map(|v| match v {
                        JsonValue::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();
                let needs_json = all_strings
                    && joined
                        .iter()
                        .any(|s| s.contains(',') || s.trim() != s || s.starts_with('['));
                let edit = if needs_json {
                    serde_json::to_string(&joined).unwrap_or_else(|_| joined.join(", "))
                } else {
                    joined.join(", ")
                };
                let disp = if joined.is_empty() {
                    "[]".into()
                } else {
                    sanitize_single_line(&format!("[{}]", joined.join(", ")))
                };
                (disp, edit)
            }
            Some(JsonValue::Object(obj)) => {
                let s = serde_json::to_string(obj).unwrap_or_else(|_| "{}".into());
                (sanitize_single_line(&s), s)
            }
        };

        TuiItem {
            category_idx: cat,
            title: title.to_string(),
            key: key.to_string(),
            env_name: None,
            display_val,
            edit_initial,
            source: found.map_or(ValueSource::Default, |e| e.source),
            shadowed: found.and_then(|e| e.shadowed_file_source),
            dirty: ws.is_key_modified(key),
            kind,
        }
    };

    // Category 2 (idx 1): 基础与身份
    items.push(mk_entry(
        1,
        "时区 (timezone)",
        "timezone",
        ItemKind::Text {
            hint: "IANA 时区名称（例如 Asia/Shanghai、UTC）",
        },
    ));
    items.push(mk_entry(
        1,
        "数据库路径 (db_path)",
        "db_path",
        ItemKind::Text {
            hint: "SQLite 数据库文件路径",
        },
    ));
    items.push(mk_entry(
        1,
        "提示词目录 (prompts_dir)",
        "prompts_dir",
        ItemKind::Text {
            hint: "系统提示词 Markdown 目录路径",
        },
    ));
    items.push(mk_entry(
        1,
        "风格指南路径 (style_guide_path)",
        "style_guide_path",
        ItemKind::Text {
            hint: "可选风格指南文件路径（留空清除）",
        },
    ));
    items.push(mk_entry(
        1,
        "主人称呼 (owner_name)",
        "identity.owner_name",
        ItemKind::Text {
            hint: "助手识别主人的名称",
        },
    ));
    items.push(mk_entry(
        1,
        "提及唤醒词 (mention_keywords)",
        "identity.mention_keywords",
        ItemKind::Text {
            hint: "英文逗号分隔或 JSON 数组（支持中文，如 @aumn, @所有人）",
        },
    ));
    items.push(mk_entry(
        1,
        "VIP 发送者列表 (vip_senders)",
        "identity.vip_senders",
        ItemKind::Text {
            hint: "英文逗号分隔或 JSON 数组",
        },
    ));
    items.push(mk_entry(
        1,
        "紧急唤醒词 (urgent_keywords)",
        "identity.urgent_keywords",
        ItemKind::Text {
            hint: "英文逗号分隔或 JSON 数组",
        },
    ));
    items.push(mk_entry(
        1,
        "紧急唤醒防抖毫秒 (break_glass_debounce_ms)",
        "identity.break_glass_debounce_ms",
        ItemKind::Text {
            hint: "非负整数（毫秒）",
        },
    ));

    // Category 3 (idx 2): 主模型、备用与顾问
    items.push(mk_entry(
        2,
        "主模型服务商 (models.main.provider)",
        "models.main.provider",
        ItemKind::Enum(PROVIDER_OPTIONS),
    ));
    items.push(mk_entry(
        2,
        "主模型名称 (models.main.model)",
        "models.main.model",
        ItemKind::Text {
            hint: "例如 gemini-3.8-flash、gpt-6.2-sol、deepseek-chat",
        },
    ));
    items.push(mk_entry(
        2,
        "主模型接口地址 (models.main.api_base_url)",
        "models.main.api_base_url",
        ItemKind::Text {
            hint: "API Base URL（留空使用服务商默认端点）",
        },
    ));
    match classify_provider(&eff.models.main.provider) {
        ProviderKind::CodexOAuth => {
            let (ok, path) = ws.is_codex_oauth_configured();
            items.push(TuiItem {
                category_idx: 2,
                title: "主模型 Codex OAuth 凭据".into(),
                key: "models.main.oauth_status".into(),
                env_name: Some("CHATGPT_ACCESS_TOKEN".into()),
                display_val: if ok {
                    "已授权".into()
                } else {
                    "未登录 (需运行 auth login)".into()
                },
                edit_initial: String::new(),
                source: ValueSource::Default,
                shadowed: None,
                dirty: false,
                kind: ItemKind::Info {
                    note: format!("Codex OAuth 凭据文件: {}（通过 `aumn-agent auth login` 登录）", path.display()),
                },
            });
        }
        kind => {
            let env_key = match kind {
                ProviderKind::DeepSeek => "DEEPSEEK_API_KEY",
                ProviderKind::OpenAi => "OPENAI_API_KEY",
                _ => "GEMINI_API_KEY",
            };
            items.push(mk_entry(
                2,
                &format!("主模型 API Key ({env_key})"),
                "models.main.api_key",
                ItemKind::Secret {
                    env_key: env_key.into(),
                    hint: "掩码输入，安全保存至 secrets.env",
                },
            ));
        }
    }
    items.push(mk_entry(
        2,
        "主模型温度 (models.main.temperature)",
        "models.main.temperature",
        ItemKind::Text {
            hint: "0.0 ~ 2.0 之间的浮点数（默认 0.4）",
        },
    ));
    items.push(mk_entry(
        2,
        "主模型推理强度 (models.main.reasoning_effort)",
        "models.main.reasoning_effort",
        ItemKind::Enum(REASONING_EFFORT_OPTIONS),
    ));
    items.push(mk_entry(
        2,
        "主模型传输方式 (models.main.transport)",
        "models.main.transport",
        ItemKind::Enum(ROUTE_TRANSPORT_OPTIONS),
    ));
    items.push(mk_entry(
        2,
        "主模型历史消息上限 (max_history_messages)",
        "models.main.max_history_messages",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        2,
        "主模型单轮工具步数上限 (max_tool_turns)",
        "models.main.max_tool_turns",
        ItemKind::Text { hint: "正整数" },
    ));

    // Fallback toggle & fields
    let fb_on = eff
        .models
        .main_fallback
        .as_ref()
        .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled);
    items.push(TuiItem {
        category_idx: 2,
        title: "启用备用模型路由 (models.main_fallback)".into(),
        key: "models.main_fallback.enabled".into(),
        env_name: None,
        display_val: if fb_on { "开启 (true)" } else { "关闭 (false)" }.into(),
        edit_initial: if fb_on { "true" } else { "false" }.into(),
        source: ws
            .get_entry("models.main_fallback.enabled", false)
            .map_or(ValueSource::Default, |e| e.source),
        shadowed: None,
        dirty: ws.is_key_modified("models.main_fallback.enabled")
            || ws.is_key_modified("models.main_fallback"),
        kind: ItemKind::Bool,
    });
    if fb_on {
        items.push(mk_entry(
            2,
            "  备用模型服务商 (main_fallback.provider)",
            "models.main_fallback.provider",
            ItemKind::Enum(PROVIDER_OPTIONS_WITH_DISABLED),
        ));
        items.push(mk_entry(
            2,
            "  备用模型名称 (main_fallback.model)",
            "models.main_fallback.model",
            ItemKind::Text {
                hint: "例如 deepseek-chat",
            },
        ));
        items.push(mk_entry(
            2,
            "  备用模型接口地址 (main_fallback.api_base_url)",
            "models.main_fallback.api_base_url",
            ItemKind::Text {
                hint: "API Base URL",
            },
        ));
        items.push(mk_entry(
            2,
            "  备用模型专用密钥 (AUMN_MAIN_FALLBACK_API_KEY)",
            "models.main_fallback.api_key",
            ItemKind::Secret {
                env_key: "AUMN_MAIN_FALLBACK_API_KEY".into(),
                hint: "掩码输入，标准档案模式下安全保存至 secrets.env",
            },
        ));
        items.push(mk_entry(
            2,
            "  备用模型温度 (main_fallback.temperature)",
            "models.main_fallback.temperature",
            ItemKind::Text {
                hint: "0.0 ~ 2.0 之间的浮点数",
            },
        ));
        items.push(mk_entry(
            2,
            "  备用模型推理强度 (main_fallback.reasoning_effort)",
            "models.main_fallback.reasoning_effort",
            ItemKind::Enum(REASONING_EFFORT_OPTIONS),
        ));
    }

    // Advisor toggle & fields
    let adv_on = eff
        .models
        .advisor
        .as_ref()
        .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled);
    items.push(TuiItem {
        category_idx: 2,
        title: "启用顾问模型 (models.advisor / ask_advisor)".into(),
        key: "models.advisor.enabled".into(),
        env_name: None,
        display_val: if adv_on { "开启 (true)" } else { "关闭 (false)" }.into(),
        edit_initial: if adv_on { "true" } else { "false" }.into(),
        source: ws
            .get_entry("models.advisor.enabled", false)
            .map_or(ValueSource::Default, |e| e.source),
        shadowed: None,
        dirty: ws.is_key_modified("models.advisor.enabled") || ws.is_key_modified("models.advisor"),
        kind: ItemKind::Bool,
    });
    if adv_on {
        items.push(mk_entry(
            2,
            "  顾问模型服务商 (advisor.provider)",
            "models.advisor.provider",
            ItemKind::Enum(PROVIDER_OPTIONS_WITH_DISABLED),
        ));
        items.push(mk_entry(
            2,
            "  顾问模型名称 (advisor.model)",
            "models.advisor.model",
            ItemKind::Text {
                hint: "例如 gpt-6.2-astra、gemini-3.8-pro",
            },
        ));
        items.push(mk_entry(
            2,
            "  顾问模型接口地址 (advisor.api_base_url)",
            "models.advisor.api_base_url",
            ItemKind::Text {
                hint: "可选自定义 Base URL",
            },
        ));
        items.push(mk_entry(
            2,
            "  顾问模型温度 (advisor.temperature)",
            "models.advisor.temperature",
            ItemKind::Text {
                hint: "0.0 ~ 2.0 之间的浮点数",
            },
        ));
        items.push(mk_entry(
            2,
            "  顾问模型推理强度 (advisor.reasoning_effort)",
            "models.advisor.reasoning_effort",
            ItemKind::Enum(REASONING_EFFORT_OPTIONS),
        ));
        if eff
            .models
            .advisor
            .as_ref()
            .is_some_and(|r| classify_provider(&r.provider) == ProviderKind::CodexOAuth)
        {
            let (ok, path) = ws.is_codex_oauth_configured();
            items.push(TuiItem {
                category_idx: 2,
                title: "  顾问模型 Codex OAuth 凭据".into(),
                key: "models.advisor.oauth_status".into(),
                env_name: Some("CHATGPT_ACCESS_TOKEN".into()),
                display_val: if ok {
                    "已授权".into()
                } else {
                    "未登录 (需运行 auth login)".into()
                },
                edit_initial: String::new(),
                source: ValueSource::Default,
                shadowed: None,
                dirty: false,
                kind: ItemKind::Info {
                    note: format!(
                        "Codex OAuth 凭据文件: {}（通过 `aumn-agent auth login` 登录）",
                        path.display()
                    ),
                },
            });
        } else {
            items.push(mk_entry(
                2,
                "  顾问模型专用密钥 (AUMN_ADVISOR_API_KEY)",
                "models.advisor.api_key",
                ItemKind::Secret {
                    env_key: "AUMN_ADVISOR_API_KEY".into(),
                    hint: "掩码输入，标准档案模式下安全保存至 secrets.env",
                },
            ));
        }
    }

    items.push(mk_entry(
        2,
        "主模型会话空闲轮转秒数 (session_idle_rotation_secs)",
        "models.main.session_idle_rotation_secs",
        ItemKind::Text {
            hint: "非负整数（秒，默认 14400 即 4 小时）",
        },
    ));
    items.push(mk_entry(
        2,
        "Gemini Live WS 地址 (models.main.gemini_live_ws_url)",
        "models.main.gemini_live_ws_url",
        ItemKind::Text {
            hint: "可选 Gemini Live WebSocket 地址（留空使用默认）",
        },
    ));

    // Dynamic aliases
    for alias in eff.models.aliases.keys() {
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] 服务商"),
            &format!("models.aliases.{alias}.provider"),
            ItemKind::Enum(PROVIDER_OPTIONS_WITH_DISABLED),
        ));
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] 模型名称"),
            &format!("models.aliases.{alias}.model"),
            ItemKind::Text {
                hint: "模型名称 ID",
            },
        ));
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] 接口地址"),
            &format!("models.aliases.{alias}.api_base_url"),
            ItemKind::Text {
                hint: "可选自定义 Base URL",
            },
        ));
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] API Key"),
            &format!("models.aliases.{alias}.api_key"),
            ItemKind::Secret {
                env_key: format!("ALIAS_{}_API_KEY", alias.to_ascii_uppercase().replace('-', "_")),
                hint: "掩码输入，保存至该模型别名路由（留空则继承服务商环境变量密钥）",
            },
        ));
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] 温度"),
            &format!("models.aliases.{alias}.temperature"),
            ItemKind::Text {
                hint: "0.0 ~ 2.0 之间的浮点数",
            },
        ));
        items.push(mk_entry(
            2,
            &format!("别名 [{alias}] 推理强度"),
            &format!("models.aliases.{alias}.reasoning_effort"),
            ItemKind::Enum(REASONING_EFFORT_OPTIONS),
        ));
        items.push(TuiItem {
            category_idx: 2,
            title: format!("  [删除模型别名: {alias}]"),
            key: format!("models.aliases.{alias}"),
            env_name: None,
            display_val: String::new(),
            edit_initial: String::new(),
            source: ValueSource::AgentToml,
            shadowed: None,
            dirty: false,
            kind: ItemKind::Action(ActionKind::DeleteModelAlias(alias.clone())),
        });
    }
    items.push(TuiItem {
        category_idx: 2,
        title: "+ 新增模型别名 (models.aliases.<name>)".into(),
        key: "models.aliases.+add".into(),
        env_name: None,
        display_val: String::new(),
        edit_initial: String::new(),
        source: ValueSource::Default,
        shadowed: None,
        dirty: false,
        kind: ItemKind::Action(ActionKind::AddModelAlias),
    });

    // Category 4 (idx 3): 后台与编码子代理
    items.push(mk_entry(
        3,
        "后台 Worker 服务商 (models.worker.provider)",
        "models.worker.provider",
        ItemKind::Enum(WORKER_PROVIDER_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "后台 Worker 模型 (models.worker.model)",
        "models.worker.model",
        ItemKind::Text {
            hint: "服务商选 main 时跟随主模型，此处的独立模型名不生效",
        },
    ));
    items.push(mk_entry(
        3,
        "专用 Codex OAuth 凭据路径 (codex_auth_path)",
        "models.worker.codex_auth_path",
        ItemKind::Text {
            hint: "独立于 ~/.codex/auth.json 的凭据存储路径",
        },
    ));
    items.push(mk_entry(
        3,
        "Codex 响应接口地址 (worker.codex_endpoint)",
        "models.worker.codex_endpoint",
        ItemKind::Text {
            hint: "Codex Responses HTTP 端点地址",
        },
    ));
    items.push(mk_entry(
        3,
        "OAuth Token 刷新地址 (worker.oauth_token_url)",
        "models.worker.oauth_token_url",
        ItemKind::Text {
            hint: "OpenAI OAuth Token 端点地址",
        },
    ));
    items.push(mk_entry(
        3,
        "OAuth Client ID (worker.oauth_client_id)",
        "models.worker.oauth_client_id",
        ItemKind::Text {
            hint: "OAuth 客户端标识",
        },
    ));
    items.push(mk_entry(
        3,
        "允许自动刷新 OAuth Token (allow_token_refresh)",
        "models.worker.allow_token_refresh",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        3,
        "Worker 工具步数上限 (worker.max_tool_turns)",
        "models.worker.max_tool_turns",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        3,
        "巡检 Patrol 服务商 (models.patrol.provider)",
        "models.patrol.provider",
        ItemKind::Enum(PATROL_PROVIDER_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "巡检 Patrol 模型 (models.patrol.model)",
        "models.patrol.model",
        ItemKind::Text {
            hint: "服务商选 main 时跟随主模型，此处的独立模型名不生效",
        },
    ));
    items.push(mk_entry(
        3,
        "巡检工具步数上限 (patrol.max_tool_turns)",
        "models.patrol.max_tool_turns",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        3,
        "主动研究服务商 (models.research.provider)",
        "models.research.provider",
        ItemKind::Enum(RESEARCH_PROVIDER_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "主动研究模型名称 (models.research.model)",
        "models.research.model",
        ItemKind::Text {
            hint: "留空且 provider=inherit 时自动沿用继承模型；独立配置时填模型名",
        },
    ));
    items.push(mk_entry(
        3,
        "主动研究接口地址 (models.research.api_base_url)",
        "models.research.api_base_url",
        ItemKind::Text {
            hint: "可选独立 API Base URL（留空使用服务商默认端点）",
        },
    ));
    items.push(mk_entry(
        3,
        "主动研究 API Key (AUMN_RESEARCH_API_KEY)",
        "models.research.api_key",
        ItemKind::Secret {
            env_key: "AUMN_RESEARCH_API_KEY".into(),
            hint: "可选独立 API Key（未设时自动回退对应服务商密钥）",
        },
    ));
    items.push(mk_entry(
        3,
        "主动研究模型温度 (models.research.temperature)",
        "models.research.temperature",
        ItemKind::Text {
            hint: "0.0 ~ 2.0 浮点数（默认 0.2）",
        },
    ));
    items.push(mk_entry(
        3,
        "主动研究推理强度 (models.research.reasoning_effort)",
        "models.research.reasoning_effort",
        ItemKind::Enum(REASONING_EFFORT_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "主动研究工具步数上限 (research.max_tool_turns)",
        "models.research.max_tool_turns",
        ItemKind::Text { hint: "正整数（默认 12）" },
    ));
    items.push(mk_entry(
        3,
        "启用编码子代理（Codex / Agy） (models.acp_coder.enabled)",
        "models.acp_coder.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        3,
        "编码子代理默认后端 (acp_coder.backend)",
        "models.acp_coder.backend",
        ItemKind::Enum(ACP_BACKEND_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "启用编码后端（含默认后端） (acp_coder.enabled_backends)",
        "models.acp_coder.enabled_backends",
        ItemKind::MultiSelect(ACP_BACKEND_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "编码沙箱策略 (acp_coder.sandbox_mode)",
        "models.acp_coder.sandbox_mode",
        ItemKind::Enum(ACP_SANDBOX_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "编码子代理模型 (acp_coder.model)",
        "models.acp_coder.model",
        ItemKind::Text {
            hint: "Codex 模型名称（如 gpt-6.2-sol）",
        },
    ));
    items.push(mk_entry(
        3,
        "编码服务档位 (acp_coder.service_tier)",
        "models.acp_coder.service_tier",
        ItemKind::Text {
            hint: "可选服务档位（如 ultrafast、fast、standard；留空按模型自动选择）",
        },
    ));
    items.push(mk_entry(
        3,
        "编码推理强度 (acp_coder.reasoning_effort)",
        "models.acp_coder.reasoning_effort",
        ItemKind::Enum(REASONING_EFFORT_OPTIONS),
    ));
    items.push(mk_entry(
        3,
        "Codex 命令路径 (acp_coder.codex_bin)",
        "models.acp_coder.codex_bin",
        ItemKind::Text {
            hint: "codex 可执行文件路径",
        },
    ));
    items.push(mk_entry(
        3,
        "Codex ACP 适配器 (acp_coder.codex_acp_bin)",
        "models.acp_coder.codex_acp_bin",
        ItemKind::Text {
            hint: "默认查找 codex-acp，未安装或留空时使用 codex exec",
        },
    ));
    items.push(mk_entry(
        3,
        "Antigravity 命令路径 (acp_coder.agy_bin)",
        "models.acp_coder.agy_bin",
        ItemKind::Text {
            hint: "agy 可执行文件路径",
        },
    ));
    items.push(mk_entry(
        3,
        "默认编码工作目录 (acp_coder.default_workspace)",
        "models.acp_coder.default_workspace",
        ItemKind::Text {
            hint: "默认编码任务目录",
        },
    ));
    items.push(mk_entry(
        3,
        "允许编码目录白名单 (acp_coder.allowed_roots)",
        "models.acp_coder.allowed_roots",
        ItemKind::Text {
            hint: "逗号分隔的允许根目录路径",
        },
    ));
    items.push(mk_entry(
        3,
        "允许工作区外访问 (allow_outside_workspace)",
        "models.acp_coder.allow_outside_workspace",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        3,
        "启用隔离 Git Worktree (acp_coder.use_worktree)",
        "models.acp_coder.use_worktree",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        3,
        "编码任务超时秒数 (acp_coder.timeout_secs)",
        "models.acp_coder.timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));

    // Category 5 (idx 4): 消息通道
    items.push(mk_entry(
        4,
        "启用 Telegram 通道 (telegram.enabled)",
        "channels.telegram.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        4,
        "Telegram Bot Token (TELEGRAM_BOT_TOKEN)",
        "channels.telegram.bot_token",
        ItemKind::Secret {
            env_key: "TELEGRAM_BOT_TOKEN".into(),
            hint: "掩码输入，安全保存至 secrets.env",
        },
    ));
    items.push(mk_entry(
        4,
        "默认推送 Chat ID (telegram.default_chat_id)",
        "channels.telegram.default_chat_id",
        ItemKind::Text {
            hint: "Telegram 会话 ID",
        },
    ));
    items.push(mk_entry(
        4,
        "允许的 Telegram 用户 ID (telegram.allowed_user_ids)",
        "channels.telegram.allowed_user_ids",
        ItemKind::Text {
            hint: "英文逗号分隔的整数 User ID",
        },
    ));
    items.push(mk_entry(
        4,
        "Telegram API 地址 (telegram.api_base_url)",
        "channels.telegram.api_base_url",
        ItemKind::Text {
            hint: "默认 https://api.telegram.org",
        },
    ));
    items.push(mk_entry(
        4,
        "长轮询超时秒数 (telegram.poll_timeout_secs)",
        "channels.telegram.poll_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        4,
        "启用 OneBot v11 通道 (onebot.enabled)",
        "channels.onebot.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        4,
        "OneBot WebSocket 地址 (onebot.ws_url)",
        "channels.onebot.ws_url",
        ItemKind::Text {
            hint: "例如 ws://127.0.0.1:3001",
        },
    ));
    items.push(mk_entry(
        4,
        "OneBot Access Token (ONEBOT_ACCESS_TOKEN)",
        "channels.onebot.access_token",
        ItemKind::Secret {
            env_key: "ONEBOT_ACCESS_TOKEN".into(),
            hint: "掩码输入，安全保存至 secrets.env",
        },
    ));
    items.push(mk_entry(
        4,
        "OneBot 允许的用户列表 (onebot.allowed_user_ids)",
        "channels.onebot.allowed_user_ids",
        ItemKind::Text {
            hint: "逗号分隔的用户 ID 列表",
        },
    ));

    // Category 6 (idx 5): 密钥保险箱 (secrets.env)
    let mut vault_keys: Vec<String> = CANONICAL_SECRET_KEYS
        .iter()
        .map(|(k, _)| (*k).to_string())
        .collect();
    for (k, _) in ws.secrets_doc().entries() {
        if !vault_keys.iter().any(|existing| existing == k) {
            vault_keys.push(k.to_string());
        }
    }
    for env_key in vault_keys {
        let desc = canonical_secret_description(&env_key).unwrap_or("自定义环境变量密钥");
        items.push(mk_entry(
            5,
            &format!("{env_key} ({desc})"),
            &format!("secrets.{env_key}"),
            ItemKind::Secret {
                env_key,
                hint: "掩码输入，安全保存至 0600 secrets.env（按 u 可移除此密钥）",
            },
        ));
    }
    items.push(TuiItem {
        category_idx: 5,
        title: "+ 新增自定义密钥 (写入 secrets.env)".into(),
        key: "secrets.+add".into(),
        env_name: None,
        display_val: String::new(),
        edit_initial: String::new(),
        source: ValueSource::Default,
        shadowed: None,
        dirty: false,
        kind: ItemKind::Action(ActionKind::AddCustomSecret),
    });

    // Category 7 (idx 6): 外部服务与检索浏览器
    items.push(mk_entry(
        6,
        "启用 aumn-hub 收件箱和巡检 (hub.enabled)",
        "hub.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        6,
        "aumn-hub UDS 套接字 (hub.uds_path)",
        "hub.uds_path",
        ItemKind::Text {
            hint: "本地 Unix Domain Socket 路径（留空仅使用 HTTP）",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-hub HTTP 地址 (hub.http_base_url)",
        "hub.http_base_url",
        ItemKind::Text {
            hint: "例如 http://127.0.0.1:18080",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-hub 消费者 ID (hub.consumer_id)",
        "hub.consumer_id",
        ItemKind::Text {
            hint: "收件箱事件流游标消费者标识",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-hub 单批拉取条数 (hub.stream_batch_size)",
        "hub.stream_batch_size",
        ItemKind::Text {
            hint: "正整数（默认 50）",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-hub 访问 Token (AUMN_HUB_TOKEN)",
        "hub.token",
        ItemKind::Secret {
            env_key: "AUMN_HUB_TOKEN".into(),
            hint: "掩码输入，安全保存至 secrets.env",
        },
    ));
    items.push(mk_entry(
        6,
        "启用 aumn-cal 日历和待办 (cal.enabled)",
        "cal.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        6,
        "aumn-cal UDS 套接字 (cal.uds_path)",
        "cal.uds_path",
        ItemKind::Text {
            hint: "本地 Unix Domain Socket 路径（留空仅使用 HTTP）",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-cal HTTP 地址 (cal.http_base_url)",
        "cal.http_base_url",
        ItemKind::Text {
            hint: "例如 http://127.0.0.1:18082",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-cal 提醒触发脚本 (cal.reminder_hook)",
        "cal.reminder_hook",
        ItemKind::Text {
            hint: "可选自定义提醒回调脚本路径（留空清除）",
        },
    ));
    items.push(mk_entry(
        6,
        "aumn-cal Agent Token (AUMN_CAL_AGENT_TOKEN)",
        "cal.token",
        ItemKind::Secret {
            env_key: "AUMN_CAL_AGENT_TOKEN".into(),
            hint: "掩码输入，安全保存至 secrets.env",
        },
    ));
    items.push(mk_entry(
        6,
        "启用 Tavily 联网检索 (tavily.enabled)",
        "tavily.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        6,
        "Tavily API Key (TAVILY_API_KEY)",
        "tavily.api_key",
        ItemKind::Secret {
            env_key: "TAVILY_API_KEY".into(),
            hint: "掩码输入，安全保存至 secrets.env",
        },
    ));
    items.push(mk_entry(
        6,
        "Tavily 接口地址 (tavily.api_base_url)",
        "tavily.api_base_url",
        ItemKind::Text {
            hint: "默认 https://api.tavily.com",
        },
    ));
    items.push(mk_entry(
        6,
        "Tavily 最大结果数 (tavily.max_results)",
        "tavily.max_results",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        6,
        "Tavily 请求超时秒数 (tavily.timeout_secs)",
        "tavily.timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        6,
        "启用 ego-browser 浏览器工具 (browser.enabled)",
        "browser.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        6,
        "ego-browser 命令路径 (browser.ego_browser_bin)",
        "browser.ego_browser_bin",
        ItemKind::Text {
            hint: "可执行文件名或绝对路径",
        },
    ));
    items.push(mk_entry(
        6,
        "ego-browser 服务实例名 (browser.server_name)",
        "browser.server_name",
        ItemKind::Text {
            hint: "可选 ego-browser server_name（留空使用默认会话）",
        },
    ));
    items.push(mk_entry(
        6,
        "浏览器超时秒数 (browser.timeout_secs)",
        "browser.timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));

    // Category 8 (idx 7): 巡检、调度与长期跟进
    items.push(mk_entry(
        7,
        "启用心跳收件箱巡检 (patrol.enabled)",
        "patrol.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "巡检间隔秒数 (patrol.interval_secs)",
        "patrol.interval_secs",
        ItemKind::Text {
            hint: "默认 1500（25 分钟）",
        },
    ));
    items.push(mk_entry(
        7,
        "静默时段开始 (patrol.quiet_hours_start)",
        "patrol.quiet_hours_start",
        ItemKind::Text {
            hint: "24 小时制 HH:MM（例如 01:00）",
        },
    ));
    items.push(mk_entry(
        7,
        "静默时段结束 (patrol.quiet_hours_end)",
        "patrol.quiet_hours_end",
        ItemKind::Text {
            hint: "24 小时制 HH:MM（例如 08:00）",
        },
    ));
    items.push(mk_entry(
        7,
        "日程前瞻天数 (patrol.lookahead_days)",
        "patrol.lookahead_days",
        ItemKind::Text { hint: "正整数（天）" },
    ));
    items.push(mk_entry(
        7,
        "巡检单批最大事件数 (patrol.max_batch_events)",
        "patrol.max_batch_events",
        ItemKind::Text { hint: "正整数（默认 120）" },
    ));
    items.push(mk_entry(
        7,
        "启用调度器 (scheduler.enabled)",
        "scheduler.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "挂载前台定时任务工具 (scheduler.cron_tool)",
        "scheduler.cron_tool",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "调度器轮询步长秒数 (scheduler.tick_secs)",
        "scheduler.tick_secs",
        ItemKind::Text { hint: "正整数（秒，默认 30）" },
    ));
    items.push(mk_entry(
        7,
        "晨报推送时间 (scheduler.morning_briefing_time)",
        "scheduler.morning_briefing_time",
        ItemKind::Text {
            hint: "HH:MM（留空禁用晨报）",
        },
    ));
    items.push(mk_entry(
        7,
        "晚报推送时间 (scheduler.evening_briefing_time)",
        "scheduler.evening_briefing_time",
        ItemKind::Text {
            hint: "HH:MM（留空禁用晚报）",
        },
    ));
    items.push(mk_entry(
        7,
        "默认日程提前提醒分钟 (default_reminder_lead_mins)",
        "scheduler.default_reminder_lead_mins",
        ItemKind::Text {
            hint: "逗号分隔的分钟整数（如 15, 60）",
        },
    ));
    for task in &eff.scheduler.cron_tasks {
        let id = &task.id;
        items.push(mk_entry(
            7,
            &format!("定时任务 [{id}] Cron"),
            &format!("scheduler.cron_tasks.{id}.cron"),
            ItemKind::Text {
                hint: "5 段 Cron 表达式（分 时 日 月 周）",
            },
        ));
        items.push(mk_entry(
            7,
            &format!("定时任务 [{id}] 时区"),
            &format!("scheduler.cron_tasks.{id}.timezone"),
            ItemKind::Text {
                hint: "IANA 时区名称",
            },
        ));
        items.push(mk_entry(
            7,
            &format!("定时任务 [{id}] 提示词"),
            &format!("scheduler.cron_tasks.{id}.prompt"),
            ItemKind::Text {
                hint: "定时核查指令内容",
            },
        ));
        items.push(TuiItem {
            category_idx: 7,
            title: format!("  [删除定时任务: {id}]"),
            key: format!("scheduler.cron_tasks.{id}"),
            env_name: None,
            display_val: String::new(),
            edit_initial: String::new(),
            source: ValueSource::AgentToml,
            shadowed: None,
            dirty: false,
            kind: ItemKind::Action(ActionKind::DeleteCronTask(id.clone())),
        });
    }
    items.push(TuiItem {
        category_idx: 7,
        title: "+ 新增定时任务 (scheduler.cron_tasks)".into(),
        key: "scheduler.cron_tasks.+add".into(),
        env_name: None,
        display_val: String::new(),
        edit_initial: String::new(),
        source: ValueSource::Default,
        shadowed: None,
        dirty: false,
        kind: ItemKind::Action(ActionKind::AddCronTask),
    });

    items.push(mk_entry(
        7,
        "启用长期事项跟进 (tracking.enabled)",
        "tracking.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "默认跟进检查策略 (tracking.default_strategy)",
        "tracking.default_strategy",
        ItemKind::Enum(TRACKING_STRATEGY_OPTIONS),
    ));
    items.push(mk_entry(
        7,
        "上下文注入最大跟进项数 (tracking.context_max_items)",
        "tracking.context_max_items",
        ItemKind::Text { hint: "非负整数" },
    ));
    items.push(mk_entry(
        7,
        "跟进事件防抖毫秒 (tracking.debounce_ms)",
        "tracking.debounce_ms",
        ItemKind::Text { hint: "整数（毫秒，默认 3000）" },
    ));
    items.push(mk_entry(
        7,
        "跟进最大合并窗口毫秒 (tracking.max_coalesce_ms)",
        "tracking.max_coalesce_ms",
        ItemKind::Text { hint: "整数（毫秒，默认 15000）" },
    ));
    items.push(mk_entry(
        7,
        "启用后台主动研究心跳 (research.enabled)",
        "research.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "主动研究心跳间隔秒数 (research.interval_secs)",
        "research.interval_secs",
        ItemKind::Text { hint: "正整数（秒，默认 1800）" },
    ));
    items.push(mk_entry(
        7,
        "主动研究遵守静默时段 (research.respect_quiet_hours)",
        "research.respect_quiet_hours",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "主动研究基础冷却秒数 (research.base_cooldown_secs)",
        "research.base_cooldown_secs",
        ItemKind::Text { hint: "正整数（秒，默认 3600）" },
    ));
    items.push(mk_entry(
        7,
        "主动研究最大退避冷却秒数 (research.max_cooldown_secs)",
        "research.max_cooldown_secs",
        ItemKind::Text { hint: "正整数（秒，默认 21600）" },
    ));
    items.push(mk_entry(
        7,
        "主动研究每日全局预算次数 (research.max_daily_runs)",
        "research.max_daily_runs",
        ItemKind::Text { hint: "正整数（默认 16）" },
    ));
    items.push(mk_entry(
        7,
        "主动研究单事项每日上限 (max_daily_runs_per_item)",
        "research.max_daily_runs_per_item",
        ItemKind::Text { hint: "正整数（默认 4）" },
    ));
    items.push(mk_entry(
        7,
        "主动研究巡视日历 Goal/Todo (include_cal_goals)",
        "research.include_cal_goals",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "主动研究自动预约后续定点复查 (auto_schedule_followup)",
        "research.auto_schedule_followup",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "新建跟进默认接入后台调度 (default_bind_tracking)",
        "research.default_bind_tracking",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "主动研究提示词文件 (research.prompt_file)",
        "research.prompt_file",
        ItemKind::Text {
            hint: "相对 prompts_dir 的提示词文件名（默认 proactive_research.md）",
        },
    ));
    items.push(mk_entry(
        7,
        "启用外部探针 Hooks (hooks.enabled)",
        "hooks.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "自动安装内置探针 (hooks.seed_builtins)",
        "hooks.seed_builtins",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        7,
        "Hook 状态目录 (hooks.state_dir)",
        "hooks.state_dir",
        ItemKind::Text { hint: "目录路径" },
    ));
    items.push(mk_entry(
        7,
        "Hook 脚本超时秒数 (hooks.script_timeout_secs)",
        "hooks.script_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        7,
        "Hook 熔断最大连续失败数 (hooks.max_consecutive_failures)",
        "hooks.max_consecutive_failures",
        ItemKind::Text { hint: "正整数" },
    ));

    // Category 9 (idx 8): 记忆、技能与工作区安全
    items.push(mk_entry(
        8,
        "启用本地 Markdown 记忆库 (memory.enabled)",
        "memory.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        8,
        "记忆仓库路径 (memory.repo_path)",
        "memory.repo_path",
        ItemKind::Text {
            hint: "Git 记忆仓库目录路径",
        },
    ));
    items.push(mk_entry(
        8,
        "记忆变更自动 Git Commit (memory.auto_git_commit)",
        "memory.auto_git_commit",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        8,
        "夜间归档时间 (memory.archivist_cron_time)",
        "memory.archivist_cron_time",
        ItemKind::Text {
            hint: "HH:MM（留空禁用定时归档）",
        },
    ));
    items.push(mk_entry(
        8,
        "归档空闲触发秒数 (memory.archivist_idle_secs)",
        "memory.archivist_idle_secs",
        ItemKind::Text { hint: "非负整数（秒）" },
    ));
    items.push(mk_entry(
        8,
        "系统前缀记忆注入上限字节 (memory.preamble_max_bytes)",
        "memory.preamble_max_bytes",
        ItemKind::Text { hint: "非负整数（字节）" },
    ));
    items.push(mk_entry(
        8,
        "记忆检索返回条数 (memory.search_top_k)",
        "memory.search_top_k",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        8,
        "启用 Skills 技能加载 (skills.enabled)",
        "skills.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        8,
        "Skills 目录路径 (skills.dir)",
        "skills.dir",
        ItemKind::Text {
            hint: "技能目录路径",
        },
    ));
    items.push(mk_entry(
        8,
        "单个 Skill 最大读取字节 (skills.max_read_bytes)",
        "skills.max_read_bytes",
        ItemKind::Text { hint: "正整数（字节）" },
    ));
    items.push(mk_entry(
        8,
        "主 Agent 前台访问模式 (workspace.main_mode)",
        "workspace.main_mode",
        ItemKind::Enum(WORKSPACE_MODE_OPTIONS),
    ));
    items.push(mk_entry(
        8,
        "允许工作区根目录 (workspace.allowed_roots)",
        "workspace.allowed_roots",
        ItemKind::Text {
            hint: "逗号分隔的目录列表",
        },
    ));
    items.push(mk_entry(
        8,
        "默认 Shell 超时秒数 (workspace.shell_timeout_secs)",
        "workspace.shell_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        8,
        "最大 Shell 超时秒数 (workspace.max_shell_timeout_secs)",
        "workspace.max_shell_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        8,
        "Shell 输出截断字节上限 (workspace.max_output_bytes)",
        "workspace.max_output_bytes",
        ItemKind::Text { hint: "正整数（字节）" },
    ));
    items.push(mk_entry(
        8,
        "启用交互式终端 PTY (workspace.pty_enabled)",
        "workspace.pty_enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        8,
        "单会话最大并行 PTY 数 (workspace.max_pty_sessions)",
        "workspace.max_pty_sessions",
        ItemKind::Text { hint: "正整数" },
    ));
    items.push(mk_entry(
        8,
        "PTY 空闲回收秒数 (workspace.pty_idle_timeout_secs)",
        "workspace.pty_idle_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        8,
        "只读审查允许目录 (inspect.allowed_roots)",
        "inspect.allowed_roots",
        ItemKind::Text {
            hint: "逗号分隔的只读代码/文档目录列表",
        },
    ));
    items.push(mk_entry(
        8,
        "只读审查输出字节上限 (inspect.max_output_bytes)",
        "inspect.max_output_bytes",
        ItemKind::Text { hint: "正整数（字节）" },
    ));
    items.push(mk_entry(
        8,
        "只读 Git 命令超时毫秒 (inspect.git_timeout_ms)",
        "inspect.git_timeout_ms",
        ItemKind::Text { hint: "正整数（毫秒）" },
    ));

    // Category 10 (idx 9): MCP 外部工具服务
    items.push(mk_entry(
        9,
        "启用 MCP 外部工具集成 (mcp.enabled)",
        "mcp.enabled",
        ItemKind::Bool,
    ));
    items.push(mk_entry(
        9,
        "工具暴露模式 (mcp.exposure_mode)",
        "mcp.exposure_mode",
        ItemKind::Enum(MCP_EXPOSURE_OPTIONS),
    ));
    items.push(mk_entry(
        9,
        "工具审批模式 (mcp.approval_mode)",
        "mcp.approval_mode",
        ItemKind::Enum(MCP_APPROVAL_OPTIONS),
    ));
    items.push(mk_entry(
        9,
        "连接超时秒数 (mcp.connect_timeout_secs)",
        "mcp.connect_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));
    items.push(mk_entry(
        9,
        "调用超时秒数 (mcp.call_timeout_secs)",
        "mcp.call_timeout_secs",
        ItemKind::Text { hint: "正整数（秒）" },
    ));

    for srv in &raw_mcp.servers {
        let name = &srv.name;
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 启用"),
            &format!("mcp.servers.{name}.enabled"),
            ItemKind::Bool,
        ));
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 传输协议"),
            &format!("mcp.servers.{name}.transport"),
            ItemKind::Enum(MCP_TRANSPORT_OPTIONS),
        ));
        match srv.transport {
            McpTransport::Stdio => {
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] 启动命令 (command)"),
                    &format!("mcp.servers.{name}.command"),
                    ItemKind::Text {
                        hint: "可执行命令或路径",
                    },
                ));
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] 参数列表 (args)"),
                    &format!("mcp.servers.{name}.args"),
                    ItemKind::Text {
                        hint: "逗号分隔或 JSON 字符串数组",
                    },
                ));
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] 工作目录 (cwd)"),
                    &format!("mcp.servers.{name}.cwd"),
                    ItemKind::Text {
                        hint: "标准档案模式下相对路径相对于 ~/.aumn/agent/mcp/ 解析（留空默认 mcp/）",
                    },
                ));
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] 环境变量映射 (env)"),
                    &format!("mcp.servers.{name}.env"),
                    ItemKind::Text {
                        hint: "格式 `KEY=${SECRET_KEY}` 或 JSON `{\"KEY\":\"${SECRET_KEY}\"}`",
                    },
                ));
            }
            McpTransport::StreamableHttp => {
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] HTTP URL"),
                    &format!("mcp.servers.{name}.url"),
                    ItemKind::Text {
                        hint: "Streamable HTTP 端点地址",
                    },
                ));
                items.push(mk_entry(
                    9,
                    &format!("MCP [{name}] 请求头 (headers)"),
                    &format!("mcp.servers.{name}.headers"),
                    ItemKind::Text {
                        hint: "格式 `Authorization=Bearer ${TOKEN}` 或 JSON 对象",
                    },
                ));
            }
        }
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 允许角色 (allowed_roles)"),
            &format!("mcp.servers.{name}.allowed_roles"),
            ItemKind::Text {
                hint: "逗号分隔（如 main, assistant_worker, patrol）",
            },
        ));
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 常驻工具 (resident_tools)"),
            &format!("mcp.servers.{name}.resident_tools"),
            ItemKind::Text {
                hint: "search 暴露模式下常驻挂载的工具名列表",
            },
        ));
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 包含工具白名单 (include_tools)"),
            &format!("mcp.servers.{name}.include_tools"),
            ItemKind::Text {
                hint: "逗号分隔工具名（留空允许全部）",
            },
        ));
        items.push(mk_entry(
            9,
            &format!("MCP [{name}] 排除工具黑名单 (exclude_tools)"),
            &format!("mcp.servers.{name}.exclude_tools"),
            ItemKind::Text {
                hint: "逗号分隔工具名",
            },
        ));
        items.push(TuiItem {
            category_idx: 9,
            title: format!("  [删除 MCP 服务: {name}]"),
            key: format!("mcp.servers.{name}"),
            env_name: None,
            display_val: String::new(),
            edit_initial: String::new(),
            source: if ws.is_profile_mode() {
                ValueSource::McpToml
            } else {
                ValueSource::AgentToml
            },
            shadowed: None,
            dirty: false,
            kind: ItemKind::Action(ActionKind::DeleteMcpServer(name.clone())),
        });
    }
    items.push(TuiItem {
        category_idx: 9,
        title: "+ 新增 MCP 服务 (stdio / streamable_http)".into(),
        key: "mcp.servers.+add".into(),
        env_name: None,
        display_val: String::new(),
        edit_initial: String::new(),
        source: ValueSource::Default,
        shadowed: None,
        dirty: false,
        kind: ItemKind::Action(ActionKind::AddMcpServer),
    });

    for (idx, rule) in raw_mcp.rules.iter().enumerate() {
        let act = match rule.action {
            RuleAction::Allow => "allow",
            RuleAction::Deny => "deny",
        };
        items.push(TuiItem {
            category_idx: 9,
            title: format!(
                "审批规则 #{} [{} / {} -> {act}] (按 Enter 或 u 删除)",
                idx + 1,
                sanitize_single_line(&rule.server),
                sanitize_single_line(&rule.tool_glob)
            ),
            key: format!("mcp.rules.{idx}"),
            env_name: None,
            display_val: String::new(),
            edit_initial: String::new(),
            source: if ws.is_profile_mode() {
                ValueSource::McpToml
            } else {
                ValueSource::AgentToml
            },
            shadowed: None,
            dirty: ws.is_key_modified("mcp.rules"),
            kind: ItemKind::Action(ActionKind::DeleteMcpRule(idx)),
        });
    }
    items.push(TuiItem {
        category_idx: 9,
        title: "+ 新增 MCP 审批规则 (mcp.rules)".into(),
        key: "mcp.rules.+add".into(),
        env_name: None,
        display_val: String::new(),
        edit_initial: String::new(),
        source: ValueSource::Default,
        shadowed: None,
        dirty: false,
        kind: ItemKind::Action(ActionKind::AddMcpRule),
    });

    let _ = PathBuf::new();
    items
}
