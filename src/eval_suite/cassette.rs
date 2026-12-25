use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::reliability::BenchmarkSuiteReport;
use crate::eval_suite::transcript::{
    AgentAction, AgentTurnContext, AgentUnderTest, ToolCallRecord, ToolCallRequest,
    TrajectoryTranscript, TrialExecutionResult, TrialOutcomeStatus,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredRunRecord {
    pub run_id: String,
    pub suite_id: String,
    pub suite_sha256: String,
    pub created_at_ms: i64,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub overall_pass_rate: f64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTrialHeader {
    pub run_id: String,
    pub trial_id: String,
    pub task_id: String,
    pub variant_id: String,
    pub trial_index: usize,
    pub passed: bool,
    pub score: f64,
    pub status: TrialOutcomeStatus,
    pub total_tokens: u64,
    pub total_cost_usd: f64,
    pub wall_latency_ms: f64,
}

/// SQLite-backed evaluation run & trajectory cassette archive for reproducible offline replay and CI history.
pub struct TrajectoryCassetteStore {
    conn: Mutex<Connection>,
}

impl TrajectoryCassetteStore {
    pub fn open_in_memory() -> EvalResult<Self> {
        let conn = Connection::open_in_memory().map_err(sqlite_err)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_path(path: &Path) -> EvalResult<Self> {
        let conn = Connection::open(path).map_err(sqlite_err)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> EvalResult<()> {
        let guard = self.lock_conn()?;
        guard
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS eval_runs (
                    run_id TEXT PRIMARY KEY,
                    suite_id TEXT NOT NULL,
                    suite_sha256 TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    total_trials INTEGER NOT NULL,
                    passed_trials INTEGER NOT NULL,
                    overall_pass_rate REAL NOT NULL,
                    total_cost_usd REAL NOT NULL,
                    report_json TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_eval_runs_suite
                    ON eval_runs(suite_id, created_at_ms DESC);

                CREATE TABLE IF NOT EXISTS eval_trials (
                    run_id TEXT NOT NULL,
                    trial_id TEXT NOT NULL,
                    task_id TEXT NOT NULL,
                    variant_id TEXT NOT NULL,
                    trial_index INTEGER NOT NULL,
                    passed INTEGER NOT NULL,
                    score REAL NOT NULL,
                    status TEXT NOT NULL,
                    total_tokens INTEGER NOT NULL,
                    total_cost_usd REAL NOT NULL,
                    wall_latency_ms REAL NOT NULL,
                    transcript_json TEXT NOT NULL,
                    failures_json TEXT NOT NULL,
                    PRIMARY KEY (run_id, trial_id)
                );
                CREATE INDEX IF NOT EXISTS idx_eval_trials_lookup
                    ON eval_trials(run_id, task_id, variant_id);
                ",
            )
            .map_err(sqlite_err)?;
        Ok(())
    }

    pub fn record_suite_run(
        &self,
        run_id: &str,
        suite_sha256: &str,
        created_at_ms: i64,
        report: &BenchmarkSuiteReport,
        trials: &[TrialExecutionResult],
    ) -> EvalResult<()> {
        let report_json = serde_json::to_string(report).map_err(json_err)?;
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction().map_err(sqlite_err)?;

        tx.execute(
            "INSERT OR REPLACE INTO eval_runs (
                run_id, suite_id, suite_sha256, created_at_ms,
                total_trials, passed_trials, overall_pass_rate, total_cost_usd, report_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                run_id,
                report.suite_id,
                suite_sha256,
                created_at_ms,
                report.total_trials as i64,
                report.passed_trials as i64,
                report.overall_pass_rate,
                report.total_cost_usd,
                report_json,
            ],
        )
        .map_err(sqlite_err)?;

        for item in trials {
            let transcript_json = serde_json::to_string(&item.transcript).map_err(json_err)?;
            let failures_json = serde_json::to_string(&item.summary.failures).map_err(json_err)?;
            let status_json = serde_json::to_string(&item.summary.status).map_err(json_err)?;
            tx.execute(
                "INSERT OR REPLACE INTO eval_trials (
                    run_id, trial_id, task_id, variant_id, trial_index,
                    passed, score, status, total_tokens, total_cost_usd,
                    wall_latency_ms, transcript_json, failures_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    run_id,
                    item.spec.trial_id,
                    item.spec.task_id,
                    item.spec.variant_id,
                    item.spec.trial_index as i64,
                    i64::from(item.summary.passed),
                    item.summary.score,
                    status_json,
                    item.transcript.total_usage.total_tokens() as i64,
                    item.transcript.total_cost_usd,
                    item.transcript.total_wall_latency_ms,
                    transcript_json,
                    failures_json,
                ],
            )
            .map_err(sqlite_err)?;
        }

        tx.commit().map_err(sqlite_err)?;
        Ok(())
    }

    pub fn list_runs_for_suite(&self, suite_id: &str) -> EvalResult<Vec<StoredRunRecord>> {
        let guard = self.lock_conn()?;
        let mut stmt = guard
            .prepare(
                "SELECT run_id, suite_id, suite_sha256, created_at_ms,
                        total_trials, passed_trials, overall_pass_rate, total_cost_usd
                 FROM eval_runs
                 WHERE suite_id = ?1
                 ORDER BY created_at_ms DESC, run_id ASC",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(params![suite_id], |row| {
                Ok(StoredRunRecord {
                    run_id: row.get(0)?,
                    suite_id: row.get(1)?,
                    suite_sha256: row.get(2)?,
                    created_at_ms: row.get(3)?,
                    total_trials: row.get::<_, i64>(4)? as usize,
                    passed_trials: row.get::<_, i64>(5)? as usize,
                    overall_pass_rate: row.get(6)?,
                    total_cost_usd: row.get(7)?,
                })
            })
            .map_err(sqlite_err)?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(sqlite_err)?);
        }
        Ok(out)
    }

    pub fn load_report(&self, run_id: &str) -> EvalResult<BenchmarkSuiteReport> {
        let guard = self.lock_conn()?;
        let json_str: String = guard
            .query_row(
                "SELECT report_json FROM eval_runs WHERE run_id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .map_err(sqlite_err)?;
        serde_json::from_str(&json_str).map_err(json_err)
    }

    pub fn load_transcript(
        &self,
        run_id: &str,
        trial_id: &str,
    ) -> EvalResult<TrajectoryTranscript> {
        let guard = self.lock_conn()?;
        let json_str: String = guard
            .query_row(
                "SELECT transcript_json FROM eval_trials WHERE run_id = ?1 AND trial_id = ?2",
                params![run_id, trial_id],
                |row| row.get(0),
            )
            .map_err(sqlite_err)?;
        serde_json::from_str(&json_str).map_err(json_err)
    }

    pub fn load_all_transcripts(&self, run_id: &str) -> EvalResult<Vec<TrajectoryTranscript>> {
        let guard = self.lock_conn()?;
        let mut stmt = guard
            .prepare(
                "SELECT transcript_json FROM eval_trials WHERE run_id = ?1 ORDER BY trial_id ASC",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(params![run_id], |row| row.get::<_, String>(0))
            .map_err(sqlite_err)?;

        let mut list = Vec::new();
        for item in rows {
            let raw = item.map_err(sqlite_err)?;
            list.push(serde_json::from_str(&raw).map_err(json_err)?);
        }
        Ok(list)
    }

    pub fn list_failed_trials(&self, run_id: &str) -> EvalResult<Vec<StoredTrialHeader>> {
        let guard = self.lock_conn()?;
        let mut stmt = guard
            .prepare(
                "SELECT run_id, trial_id, task_id, variant_id, trial_index,
                        passed, score, status, total_tokens, total_cost_usd, wall_latency_ms
                 FROM eval_trials
                 WHERE run_id = ?1 AND passed = 0
                 ORDER BY trial_id ASC",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(params![run_id], |row| {
                let status_str: String = row.get(7)?;
                let status: TrialOutcomeStatus =
                    serde_json::from_str(&status_str).unwrap_or(TrialOutcomeStatus::FailedExpectations);
                Ok(StoredTrialHeader {
                    run_id: row.get(0)?,
                    trial_id: row.get(1)?,
                    task_id: row.get(2)?,
                    variant_id: row.get(3)?,
                    trial_index: row.get::<_, i64>(4)? as usize,
                    passed: row.get::<_, i64>(5)? != 0,
                    score: row.get(6)?,
                    status,
                    total_tokens: row.get::<_, i64>(8)? as u64,
                    total_cost_usd: row.get(9)?,
                    wall_latency_ms: row.get(10)?,
                })
            })
            .map_err(sqlite_err)?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(sqlite_err)?);
        }
        Ok(out)
    }

    pub fn export_jsonl_cassettes(&self, run_id: &str) -> EvalResult<String> {
        let transcripts = self.load_all_transcripts(run_id)?;
        let mut buf = String::new();
        for t in transcripts {
            let line = serde_json::to_string(&t).map_err(json_err)?;
            buf.push_str(&line);
            buf.push('\n');
        }
        Ok(buf)
    }

    fn lock_conn(&self) -> EvalResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| EvalSuiteError::MockService {
            service: "cassette_sqlite",
            code: EvalErrorCode::IoFailure,
            reason: "cassette SQLite connection mutex poisoned".to_string(),
        })
    }
}

/// Deterministic offline replay agent reproducing recorded `TrajectoryTranscript` tool calls and final replies.
#[derive(Debug, Clone, Default)]
pub struct CassetteReplayAgent {
    cassettes_by_trial: BTreeMap<String, TrajectoryTranscript>,
}

impl CassetteReplayAgent {
    pub fn from_transcripts(transcripts: impl IntoIterator<Item = TrajectoryTranscript>) -> Self {
        let mut map = BTreeMap::new();
        for t in transcripts {
            map.insert(t.trial_id.clone(), t);
        }
        Self {
            cassettes_by_trial: map,
        }
    }

    pub fn from_jsonl(jsonl: &str) -> EvalResult<Self> {
        let mut list = Vec::new();
        for (idx, line) in jsonl.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let t: TrajectoryTranscript =
                serde_json::from_str(trimmed).map_err(|err| EvalSuiteError::JsonParse {
                    context: format!(" in cassette line {}", idx + 1),
                    message: err.to_string(),
                })?;
            list.push(t);
        }
        Ok(Self::from_transcripts(list))
    }
}

#[async_trait]
impl AgentUnderTest for CassetteReplayAgent {
    async fn step(
        &self,
        ctx: &AgentTurnContext,
        _turn_tool_results: &[ToolCallRecord],
    ) -> EvalResult<AgentAction> {
        let Some(transcript) = self.cassettes_by_trial.get(&ctx.trial_id) else {
            return Err(EvalSuiteError::AgentFailure {
                turn: ctx.turn_index,
                reason: format!("no recorded cassette found for trial `{}`", ctx.trial_id),
            });
        };
        let Some(turn_rec) = transcript.turns.get(ctx.turn_index) else {
            return Err(EvalSuiteError::AgentFailure {
                turn: ctx.turn_index,
                reason: format!(
                    "cassette for `{}` has {} turns, requested turn {}",
                    ctx.trial_id,
                    transcript.turns.len(),
                    ctx.turn_index
                ),
            });
        };

        let step_calls: Vec<ToolCallRequest> = turn_rec
            .tool_calls
            .iter()
            .filter(|c| c.step_index == ctx.inner_step)
            .map(|c| ToolCallRequest {
                call_id: c.call_id.clone(),
                tool_name: c.tool_name.clone(),
                arguments: c.arguments.clone(),
            })
            .collect();

        if !step_calls.is_empty() {
            Ok(AgentAction::CallTools {
                reasoning: None,
                calls: step_calls,
                usage: Default::default(),
            })
        } else {
            Ok(AgentAction::FinalReply {
                reasoning: turn_rec.assistant_reasoning.clone(),
                content: turn_rec.assistant_output.clone(),
                retrieved_chunks: turn_rec.retrieved_chunks.clone(),
                usage: turn_rec.token_usage,
            })
        }
    }
}

fn sqlite_err(err: rusqlite::Error) -> EvalSuiteError {
    EvalSuiteError::MockService {
        service: "cassette_sqlite",
        code: EvalErrorCode::IoFailure,
        reason: err.to_string(),
    }
}

fn json_err(err: serde_json::Error) -> EvalSuiteError {
    EvalSuiteError::JsonParse {
        context: " in cassette serialization".to_string(),
        message: err.to_string(),
    }
}
