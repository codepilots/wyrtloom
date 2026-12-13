/// SQLite call-logger plugin.
///
/// Security hardening (see CHANGELOG.md):
///   010 – open() validates the path to prevent traversal.
///   011 – Unknown outcome strings return a Storage error rather than
///         silently mapping to Completed.
use rusqlite::{params, Connection};
use std::sync::{Mutex, MutexGuard};
use wyrtloom_core::logger::{Spent, CallLog, CallLogger, CallOutcome, LogError, ToolUse};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::{TaskId, Timestamp};

pub struct SqliteCallLogger {
    conn: Mutex<Connection>,
}

impl SqliteCallLogger {
    pub fn open(path: &str) -> Result<Self, rusqlite::Error> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            validate_db_path(path).map_err(|e| {
                rusqlite::Error::InvalidPath(std::path::PathBuf::from(e))
            })?;
            Connection::open(path)?
        };
        let logger = Self { conn: Mutex::new(conn) };
        logger.init_schema()?;
        Ok(logger)
    }

    pub fn in_memory() -> Result<Self, rusqlite::Error> {
        Self::open(":memory:")
    }

    /// Acquire the connection lock, mapping a poisoned mutex to a Storage error
    /// (finding 030) so one panicking thread cannot DoS the logger.
    fn lock(&self) -> Result<MutexGuard<'_, Connection>, LogError> {
        self.conn
            .lock()
            .map_err(|_| LogError::Storage("lock poisoned".into()))
    }

    fn init_schema(&self) -> Result<(), rusqlite::Error> {
        // A poisoned lock during construction recovers the guard; no other
        // thread can be mutating the connection at init time.
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS call_logs (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id       TEXT NOT NULL,
                profile       TEXT NOT NULL,
                provider      TEXT NOT NULL,
                model         TEXT NOT NULL,
                input_tokens  INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                cost_microdollars INTEGER,
                cost_currency TEXT,
                outcome       TEXT NOT NULL,
                outcome_detail TEXT,
                at            TEXT NOT NULL,
                output        TEXT,
                tools         TEXT
            );
            CREATE INDEX IF NOT EXISTS call_logs_by_task ON call_logs (task_id);",
        )?;
        // Databases from before these were kept.
        for column in ["output", "tools"] {
            if conn.prepare(&format!("SELECT {column} FROM call_logs")).is_err() {
                conn.execute_batch(&format!("ALTER TABLE call_logs ADD COLUMN {column} TEXT"))?;
            }
        }
        Ok(())
    }

    /// The calls of one task with the model's replies, or all calls without.
    fn select(&self, task: Option<TaskId>) -> Result<Vec<CallLog>, LogError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT task_id, profile, provider, model,
                        input_tokens, output_tokens,
                        cost_microdollars, cost_currency,
                        outcome, outcome_detail, at,
                        CASE WHEN ?1 IS NULL THEN NULL ELSE output END,
                        CASE WHEN ?1 IS NULL THEN NULL ELSE tools END
                 FROM call_logs WHERE ?1 IS NULL OR task_id = ?1 ORDER BY id",
            )
            .map_err(|_| LogError::Storage("prepare failed".into()))?;

        let rows = stmt
            .query_map([task.map(|t| t.to_string())], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, u64>(4)?,
                    row.get::<_, u64>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                ))
            })
            .map_err(|_| LogError::Storage("query failed".into()))?;

        let mut logs = vec![];
        for row in rows {
            let (task_id_str, profile, provider, model,
                 input_tokens, output_tokens,
                 cost_microdollars, cost_currency,
                 outcome_str, outcome_detail, at_str, output, tools) =
                row.map_err(|_| LogError::Storage("row read failed".into()))?;

            let task = task_id_str
                .parse()
                .map_err(|_| LogError::Storage("integrity error: malformed task_id".into()))?;

            let cost = cost_microdollars.zip(cost_currency).map(|(amt, cur)| {
                wyrtloom_core::types::Money { amount_microdollars: amt, currency: cur }
            });

            // 011 — unknown outcome is an integrity violation, not silently Completed.
            let outcome = match outcome_str.as_str() {
                "Completed" => CallOutcome::Completed,
                "Failed"    => CallOutcome::Failed(outcome_detail.unwrap_or_default()),
                "Partial"   => CallOutcome::Partial(outcome_detail.unwrap_or_default()),
                other => return Err(LogError::Storage(
                    format!("integrity error: unknown outcome '{}'", other)
                )),
            };

            // 011 — invalid timestamp is an integrity error.
            let at = chrono::DateTime::parse_from_rfc3339(&at_str)
                .map(|dt| Timestamp(dt.with_timezone(&chrono::Utc)))
                .map_err(|_| LogError::Storage("integrity error: malformed timestamp".to_string()))?;

            logs.push(CallLog {
                task,
                profile,
                provider,
                model,
                usage: wyrtloom_core::provider::Usage { input_tokens, output_tokens, cost },
                outcome,
                at,
                output,
                tools: match tools {
                    Some(json) => serde_json::from_str(&json)
                        .map_err(|_| LogError::Storage("integrity error: malformed tools".into()))?,
                    None => vec![],
                },
            });
        }
        Ok(logs)
    }
}

fn to_json(tools: &[ToolUse]) -> Result<String, LogError> {
    serde_json::to_string(tools).map_err(|_| LogError::Storage("serialisation failed".into()))
}

impl CallLogger for SqliteCallLogger {
    fn all_logs(&self) -> Result<Vec<CallLog>, LogError> {
        self.select(None)
    }

    fn calls_for(&self, task: TaskId) -> Result<Vec<CallLog>, LogError> {
        self.select(Some(task))
    }

    fn spent(&self, provider: &str, model: &str, since: &Timestamp) -> Result<Spent, LogError> {
        // Times are kept in UTC, so the same text order holds up to the second.
        let since = since.0.format("%Y-%m-%dT%H:%M:%S").to_string();
        let sum = "SELECT COALESCE(SUM(CASE WHEN cost_currency = 'USD' THEN cost_microdollars END), 0),
                          COALESCE(MAX(COALESCE(cost_currency, '') <> 'USD' AND input_tokens + output_tokens > 0), 0)
                   FROM call_logs WHERE provider = ?1 AND model = ?2 AND at >= ?3";
        self.lock()?
            .query_row(sum, params![provider, model, since], |row| Ok(Spent { microdollars: row.get(0)?, and_more: row.get(1)? }))
            .map_err(|_| LogError::Storage("query failed".into()))
    }

    fn record_tools(&self, task: TaskId, tools: &[ToolUse]) -> Result<(), LogError> {
        let json = to_json(tools)?;
        self.lock()?
            .execute(
                "UPDATE call_logs SET tools = ?1
                 WHERE id = (SELECT MAX(id) FROM call_logs WHERE task_id = ?2)",
                params![json, task.to_string()],
            )
            .map_err(|_| LogError::Storage("update failed".into()))?;
        Ok(())
    }

    fn record(&self, entry: CallLog) -> Result<(), LogError> {
        let (outcome_str, outcome_detail) = match &entry.outcome {
            CallOutcome::Completed  => ("Completed", None),
            CallOutcome::Failed(s)  => ("Failed", Some(s.clone())),
            CallOutcome::Partial(s) => ("Partial", Some(s.clone())),
        };

        let (cost_microdollars, cost_currency) = match &entry.usage.cost {
            Some(m) => (Some(m.amount_microdollars), Some(m.currency.clone())),
            None    => (None, None),
        };

        let tools = match &entry.tools[..] {
            [] => None,
            tools => Some(to_json(tools)?),
        };

        self.lock()?
            .execute(
                "INSERT INTO call_logs
                 (task_id, profile, provider, model,
                  input_tokens, output_tokens,
                  cost_microdollars, cost_currency,
                  outcome, outcome_detail, at, output, tools)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    entry.task.to_string(),
                    entry.profile,
                    entry.provider,
                    entry.model,
                    entry.usage.input_tokens,
                    entry.usage.output_tokens,
                    cost_microdollars,
                    cost_currency,
                    outcome_str,
                    outcome_detail,
                    entry.at.0.to_rfc3339(),
                    entry.output,
                    tools,
                ],
            )
            .map_err(|_| LogError::Storage("insert failed".into()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wyrtloom_core::logger::{CallLog, CallOutcome};
    use wyrtloom_core::provider::Usage;
    use wyrtloom_core::types::Timestamp;
    use uuid::Uuid;

    fn logger() -> SqliteCallLogger {
        SqliteCallLogger::in_memory().unwrap()
    }

    #[test]
    fn what_was_spent_is_summed_for_one_model_at_one_provider() {
        use wyrtloom_core::types::Money;
        let l = logger();
        let at = |t: &str| Timestamp(t.parse().unwrap());
        let log = |provider: &str, model: &str, time: &str, cost: Option<f64>, tokens: u64| {
            let usage = Usage { input_tokens: tokens, output_tokens: 0, cost: cost.map(Money::usd) };
            let call = CallLog { provider: provider.into(), model: model.into(), at: at(time), usage, ..sample(CallOutcome::Completed) };
            l.record(call).unwrap();
        };
        log("nous", "m", "2026-11-30T23:59:59.999Z", Some(8.0), 1);
        log("nous", "m", "2026-12-01T00:00:00Z", Some(1.5), 1);
        log("nous", "m", "2026-12-13T10:00:00.5Z", Some(0.25), 1);
        log("nous", "m", "2026-12-13T10:00:00Z", None, 0);
        log("nous", "other", "2026-12-13T10:00:00Z", None, 1);
        log("claude", "m", "2026-12-13T10:00:00Z", Some(4.0), 1);
        let spent = |model: &str| l.spent("nous", model, &at("2026-12-01T00:00:00Z")).unwrap();
        assert_eq!(spent("m"), Spent { microdollars: 1_750_000, and_more: false });
        assert_eq!(spent("other"), Spent { microdollars: 0, and_more: true });
        assert_eq!(spent("none"), Spent::default());
    }

    fn sample(outcome: CallOutcome) -> CallLog {
        CallLog {
            task: Uuid::new_v4(),
            profile: "default".into(),
            provider: "ollama".into(),
            model: "llama3.2".into(),
            usage: Usage { input_tokens: 10, output_tokens: 20, cost: None },
            outcome,
            at: Timestamp::now(),
            output: None,
            tools: vec![],
        }
    }

    #[test]
    fn completed_call_is_recorded() {
        let l = logger();
        l.record(sample(CallOutcome::Completed)).unwrap();
        let logs = l.all_logs().unwrap();
        assert_eq!(logs.len(), 1);
        assert!(matches!(logs[0].outcome, CallOutcome::Completed));
    }

    #[test]
    fn failed_call_is_not_dropped() {
        let l = logger();
        l.record(sample(CallOutcome::Failed("timeout".into()))).unwrap();
        let logs = l.all_logs().unwrap();
        assert!(matches!(&logs[0].outcome, CallOutcome::Failed(s) if s == "timeout"));
    }

    #[test]
    fn partial_call_is_recorded() {
        let l = logger();
        l.record(sample(CallOutcome::Partial("truncated".into()))).unwrap();
        let logs = l.all_logs().unwrap();
        assert!(matches!(&logs[0].outcome, CallOutcome::Partial(_)));
    }

    #[test]
    fn cost_nullable_stored_correctly() {
        let l = logger();
        let mut entry = sample(CallOutcome::Completed);
        entry.usage.cost = None;
        l.record(entry).unwrap();
        let logs = l.all_logs().unwrap();
        assert!(logs[0].usage.cost.is_none());
    }

    #[test]
    fn all_required_fields_are_stored() {
        let l = logger();
        let entry = sample(CallOutcome::Completed);
        let task_id = entry.task;
        l.record(entry).unwrap();
        let logs = l.all_logs().unwrap();
        assert_eq!(logs[0].task, task_id);
        assert_eq!(logs[0].provider, "ollama");
        assert_eq!(logs[0].model, "llama3.2");
    }

    #[test]
    fn replies_are_kept_and_listed_by_task_only() {
        let l = logger();
        let reply = |text: &str| CallLog { output: Some(text.into()), ..sample(CallOutcome::Completed) };
        let mine = reply("one");
        let task = mine.task;
        l.record(mine).unwrap();
        l.record(reply("someone else's")).unwrap();
        l.record(CallLog { task, ..reply("two") }).unwrap();
        let kept: Vec<_> = l.calls_for(task).unwrap().into_iter().map(|c| c.output).collect();
        assert_eq!(kept, [Some("one".to_string()), Some("two".to_string())]);
        let all = l.all_logs().unwrap();
        assert!(all.len() == 3 && all.iter().all(|c| c.output.is_none()));
    }

    #[test]
    fn tools_are_kept_with_the_last_reply_of_their_task() {
        let l = logger();
        let (mine, other) = (sample(CallOutcome::Completed), sample(CallOutcome::Completed));
        let (task, other_task) = (mine.task, other.task);
        l.record(mine.clone()).unwrap();
        l.record(mine).unwrap();
        l.record(other).unwrap();
        let used = [ToolUse { tool: "read".into(), target: "a".into(), error: Some("gone".into()) }];
        l.record_tools(task, &used).unwrap();
        let calls = l.calls_for(task).unwrap();
        assert!(calls[0].tools.is_empty() && calls[1].tools == used);
        assert!(l.calls_for(other_task).unwrap()[0].tools.is_empty());
        assert!(l.all_logs().unwrap().iter().all(|c| c.tools.is_empty()));
    }

    #[test]
    fn a_log_from_before_replies_were_kept_still_opens() {
        let path = std::env::temp_dir().join(format!("wyrtloom-log-{}.db", Uuid::new_v4()));
        let entry = sample(CallOutcome::Completed);
        let task = entry.task;
        {
            let l = SqliteCallLogger::open(path.to_str().unwrap()).unwrap();
            l.record(entry).unwrap();
            l.lock().unwrap().execute_batch("ALTER TABLE call_logs DROP COLUMN output; ALTER TABLE call_logs DROP COLUMN tools").unwrap();
        }
        for _ in 0..2 {
            let l = SqliteCallLogger::open(path.to_str().unwrap()).unwrap();
            assert!(l.calls_for(task).unwrap()[0].output.is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    // 010 — path traversal is rejected
    #[test]
    fn path_with_parent_traversal_is_rejected() {
        let result = SqliteCallLogger::open("../etc/sensitive.db");
        assert!(result.is_err());
    }
}
