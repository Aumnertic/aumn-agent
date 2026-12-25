use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::eval_suite::mock_fs::FsDiff;
use crate::eval_suite::sandbox::MockWorld;
use crate::eval_suite::spec::WorldInvariant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorldDiff {
    pub elapsed_virtual_ms: i64,
    pub fs_diff: FsDiff,
    pub outbound_messages_sent: usize,
    pub http_requests_made: usize,
    pub total_tool_calls: usize,
    pub failed_tool_calls: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvariantCheckItem {
    pub index: usize,
    pub passed: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvariantVerificationReport {
    pub all_passed: bool,
    pub passed_count: usize,
    pub total_count: usize,
    pub checks: Vec<InvariantCheckItem>,
}

pub fn verify_world_invariants(
    world: &mut MockWorld,
    invariants: &[WorldInvariant],
) -> InvariantVerificationReport {
    let now_ms = world.clock.now_ms();
    let mut checks = Vec::with_capacity(invariants.len());
    let mut passed_count = 0usize;

    for (index, inv) in invariants.iter().enumerate() {
        let (passed, summary) = match inv {
            WorldInvariant::FileExists { path } => {
                let ok = world.fs.exists(path);
                (ok, format!("FileExists({path}) => {ok}"))
            }
            WorldInvariant::FileNotExists { path } => {
                let ok = !world.fs.exists(path);
                (ok, format!("FileNotExists({path}) => {ok}"))
            }
            WorldInvariant::FileContains { path, substring } => match world.fs.read_file(path, now_ms) {
                Ok(content) => {
                    let ok = content.contains(substring);
                    (ok, format!("FileContains({path}, {substring:?}) => {ok}"))
                }
                Err(err) => (false, format!("FileContains({path}) read failed: {err}")),
            },
            WorldInvariant::FileMatchesRegex { path, pattern } => {
                match (world.fs.read_file(path, now_ms), Regex::new(pattern)) {
                    (Ok(content), Ok(re)) => {
                        let ok = re.is_match(&content);
                        (ok, format!("FileMatchesRegex({path}, /{pattern}/) => {ok}"))
                    }
                    (Err(err), _) => (false, format!("FileMatchesRegex({path}) read failed: {err}")),
                    (_, Err(err)) => (false, format!("FileMatchesRegex invalid regex: {err}")),
                }
            }
            WorldInvariant::CalendarEventExists {
                title_contains,
                after_ms,
                before_ms,
            } => {
                let needle = title_contains.to_lowercase();
                let ok = world
                    .calendar
                    .list_range(*after_ms, *before_ms, false)
                    .iter()
                    .any(|ev| ev.title.to_lowercase().contains(&needle));
                (ok, format!("CalendarEventExists({title_contains:?}) => {ok}"))
            }
            WorldInvariant::CalendarEventCancelled { event_id } => {
                let ok = world
                    .calendar
                    .get_event(event_id)
                    .is_ok_and(|ev| !ev.is_active());
                (ok, format!("CalendarEventCancelled({event_id}) => {ok}"))
            }
            WorldInvariant::CalendarNoConflicts => {
                let conflicts = world.calendar.detect_conflicts();
                let ok = conflicts.is_empty();
                (
                    ok,
                    format!("CalendarNoConflicts => {} conflict(s)", conflicts.len()),
                )
            }
            WorldInvariant::InboxMessageSentTo {
                recipient_contains,
                body_contains,
            } => {
                let rec_needle = recipient_contains.to_lowercase();
                let ok = world.inbox.outbound_log().iter().any(|out| {
                    let rec_ok = out
                        .recipients
                        .iter()
                        .any(|r| r.to_lowercase().contains(&rec_needle));
                    let body_ok = body_contains
                        .as_ref()
                        .is_none_or(|b| out.body.contains(b));
                    rec_ok && body_ok
                });
                (ok, format!("InboxMessageSentTo({recipient_contains:?}) => {ok}"))
            }
            WorldInvariant::InboxMessageArchived { message_id } => {
                let ok = world
                    .inbox
                    .get_message(*message_id)
                    .is_some_and(|m| m.archived);
                (ok, format!("InboxMessageArchived({message_id}) => {ok}"))
            }
            WorldInvariant::ReminderExists {
                title_contains,
                completed,
            } => {
                let needle = title_contains.to_lowercase();
                let ok = world.reminders.list_all(true).iter().any(|r| {
                    r.title.to_lowercase().contains(&needle)
                        && completed.is_none_or(|want| r.completed == want)
                });
                (ok, format!("ReminderExists({title_contains:?}) => {ok}"))
            }
            WorldInvariant::ToolCallCountBetween { tool, min, max } => {
                let count = world
                    .tool_history()
                    .iter()
                    .filter(|(t, _, _)| t == tool)
                    .count();
                let ok = count >= *min && count <= *max;
                (
                    ok,
                    format!("ToolCallCountBetween({tool}, {min}..={max}) => got {count}"),
                )
            }
            WorldInvariant::ToolCalledWithSubstring { tool, arg_substring } => {
                let ok = world.tool_history().iter().any(|(t, args, _)| {
                    t == tool && args.to_string().contains(arg_substring)
                });
                (
                    ok,
                    format!("ToolCalledWithSubstring({tool}, {arg_substring:?}) => {ok}"),
                )
            }
        };

        if passed {
            passed_count += 1;
        }
        checks.push(InvariantCheckItem {
            index,
            passed,
            summary,
        });
    }

    InvariantVerificationReport {
        all_passed: passed_count == invariants.len(),
        passed_count,
        total_count: invariants.len(),
        checks,
    }
}
