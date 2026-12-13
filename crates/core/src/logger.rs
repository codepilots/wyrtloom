use crate::provider::Usage;
use crate::types::{ModelId, ProfileId, TaskId, Timestamp};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CallOutcome {
    Completed,
    Failed(String),
    Partial(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallLog {
    pub task: TaskId,
    pub profile: ProfileId,
    pub provider: String,
    pub model: ModelId,
    pub usage: Usage,
    pub outcome: CallOutcome,
    pub at: Timestamp,
    /// What the model replied, word for word, so that a person can see what went
    /// wrong. `None` if there was no reply, or if it was left out of a listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The tools that were run for this reply. Left out of a listing, like `output`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolUse>,
}

/// One tool that an agent used in a step, and how that went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUse {
    pub tool: String,
    /// The path or text it was used on. The model's words: show it as plain text.
    pub target: String,
    /// Why it did nothing, if so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Most of one reply that is kept, in bytes.
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

#[derive(Error, Debug)]
pub enum LogError {
    #[error("storage failure: {0}")]
    Storage(String),
}

/// What calls have cost, in millionths of a US dollar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    pub microdollars: i64,
    /// There were calls whose cost is not known, so it is more than that.
    pub and_more: bool,
}

/// Every LLM call must produce a log entry — the raw material for the
/// future ML tuner.  Failed or partial calls are logged, never silently dropped.
pub trait CallLogger: Send + Sync {
    fn record(&self, entry: CallLog) -> Result<(), LogError>;

    /// Note the tools that were run for the last reply recorded for `task`.
    fn record_tools(&self, _task: TaskId, _tools: &[ToolUse]) -> Result<(), LogError> {
        Ok(())
    }

    /// Return all recorded call logs, without `output` and `tools`. Implementations that do not retain
    /// readable history (e.g. write-only sinks) return an empty vec by default.
    fn all_logs(&self) -> Result<Vec<CallLog>, LogError> {
        Ok(Vec::new())
    }

    /// What calls to `model` at `provider` have cost since `since`. An implementation
    /// that keeps no history cannot hold anyone to a spending limit.
    fn spent(&self, provider: &str, model: &str, since: &Timestamp) -> Result<Spent, LogError> {
        let mut spent = Spent::default();
        for call in self.all_logs()? {
            if call.provider != provider || call.model != model || call.at.0 < since.0 {
                continue;
            }
            match &call.usage.cost {
                Some(cost) if cost.currency == "USD" => spent.microdollars += cost.amount_microdollars,
                // One that failed at once has no tokens either.
                _ => spent.and_more |= call.usage.input_tokens + call.usage.output_tokens > 0,
            }
        }
        Ok(spent)
    }

    /// The calls made for one task, oldest first, with `output` and `tools`.
    fn calls_for(&self, _task: TaskId) -> Result<Vec<CallLog>, LogError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Usage;
    use uuid::Uuid;

    fn sample_log() -> CallLog {
        CallLog {
            task: Uuid::new_v4(),
            profile: "default".into(),
            provider: "ollama".into(),
            model: "llama3.2".into(),
            usage: Usage { input_tokens: 50, output_tokens: 100, cost: None },
            outcome: CallOutcome::Completed,
            at: Timestamp::now(),
            output: None,
            tools: vec![],
        }
    }

    #[test]
    fn call_log_has_all_required_fields() {
        let log = sample_log();
        assert!(!log.provider.is_empty());
        assert!(!log.model.is_empty());
        assert_eq!(log.usage.input_tokens, 50);
        assert_eq!(log.usage.output_tokens, 100);
    }

    #[test]
    fn failed_call_is_expressible() {
        let mut log = sample_log();
        log.outcome = CallOutcome::Failed("network timeout".into());
        assert!(matches!(log.outcome, CallOutcome::Failed(_)));
    }

    #[test]
    fn partial_call_is_expressible() {
        let mut log = sample_log();
        log.outcome = CallOutcome::Partial("truncated at token limit".into());
        assert!(matches!(log.outcome, CallOutcome::Partial(_)));
    }

    #[test]
    fn cost_is_nullable() {
        let log = sample_log();
        assert!(log.usage.cost.is_none());
    }
}
