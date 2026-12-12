//! The pre-digestion pipeline: parse → plan → execute → verify.
//!
//! Lifted out of the demo binary (`src/pipeline.rs`) into `wyrtloom-core` so the
//! dashboard API and any other host can drive the same task-execution logic. It
//! depends only on core traits (`KanbanBoard`, `LlmProvider`, `CallLogger`,
//! `HumanEscalation`) plus `TaskProfile` — never on a concrete plugin.
//!
//! Security hardening (see CHANGELOG.md):
//!   008 – LLM output is parsed as structured JSON rather than as a freeform
//!         text prefix, preventing prompt-injection from forging DONE/BLOCKED
//!         control signals.  The system prompt instructs the model to respond
//!         with {"status":"done","result":"…"} or {"status":"blocked","reason":"…"}.
//!   018 – All kanban operations return Result; panics from .expect() are
//!         replaced by proper error handling that records a failed log entry
//!         and returns PipelineOutcome::Blocked instead of crashing.
use std::sync::Arc;

use crate::escalation::{ActionOption, Escalation, HumanEscalation, HumanResponse};
use crate::kanban::{BlockReason, BlockedBy, KanbanBoard, NewTask, TaskState};
use crate::logger::{CallLog, CallLogger, CallOutcome};
use crate::profile::TaskProfile;
use crate::provider::{GenerationRequest, LlmProvider, Message};
use crate::types::{ActorId, TaskId, Timestamp};

/// Most LLM attempts one run may make, however often the human answers "retry".
pub const MAX_ATTEMPTS: u32 = 3;

pub struct Pipeline {
    pub kanban:     Arc<dyn KanbanBoard>,
    pub provider:   Arc<dyn LlmProvider>,
    pub logger:     Arc<dyn CallLogger>,
    pub escalation: Arc<dyn HumanEscalation>,
    pub profile:    TaskProfile,
    pub agent_id:   ActorId,
}

#[derive(Debug)]
pub enum PipelineOutcome {
    /// The task is recorded as Done on the board, not merely finished.
    Done    { task_id: TaskId, result: String },
    Stopped { task_id: TaskId },
    Blocked { task_id: TaskId, reason: String },
}

/// Whether verbose debug logging (full model output, parse errors, blocked
/// content) is enabled. Gated behind `WYRTLOOM_DEBUG` so model output is not
/// dumped to stderr in normal operation.
fn debug_enabled() -> bool {
    std::env::var_os("WYRTLOOM_DEBUG").is_some()
}

/// Structured response the LLM must emit (finding 008).
#[derive(serde::Deserialize)]
struct LlmResponse {
    status: String,
    result: Option<String>,
    reason: Option<String>,
}

/// Parse the LLM's structured JSON output.
/// Returns Ok((is_blocked, content)) or Err(parse_error_description).
///
/// Scans forward through all '{' positions so that prose containing braces
/// (e.g. "involves {retry logic}") before the actual JSON object does not
/// cause a false parse failure.
fn parse_llm_output(text: &str) -> Result<(bool, String), String> {
    let mut search = text;
    while let Some(offset) = search.find('{') {
        let candidate = &search[offset..];
        if let Ok(resp) = serde_json::from_str::<LlmResponse>(candidate) {
            return match resp.status.to_lowercase().as_str() {
                "done"    => Ok((false, resp.result.unwrap_or_default())),
                "blocked" => Ok((true,  resp.reason.unwrap_or_default())),
                other     => Err(format!("unknown status field: '{}'", other)),
            };
        }
        search = &search[offset + 1..];
    }
    Err("no valid JSON object found in response".into())
}

impl Pipeline {
    /// Create a task, run it to completion, and return the outcome.
    pub fn run(&self, title: &str, user_prompt: &str) -> PipelineOutcome {
        let task_id = match self.kanban.create(NewTask {
            title: title.to_string(),
            actor: self.agent_id.clone(),
            depends_on: vec![],
        }) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("[wyrtloom] failed to create task: {}", e);
                return PipelineOutcome::Blocked {
                    task_id: uuid::Uuid::nil(),
                    reason: format!("task creation failed: {}", e),
                };
            }
        };
        eprintln!("[wyrtloom] task {} created: {}", task_id, title);

        // backlog → todo → ready (the run owns a freshly-created task)
        for (next_state, label) in [(TaskState::Todo, "todo"), (TaskState::Ready, "ready")] {
            if let Err(e) = self.kanban.transition(task_id, next_state, self.agent_id.clone(), None)
            {
                eprintln!("[wyrtloom] transition to {} failed: {}", label, e);
                return self.record_blocked(task_id, format!("transition to {} failed", label));
            }
        }
        self.execute(task_id, title, user_prompt)
    }

    /// Execute an EXISTING task on the board (created by a host, e.g. the
    /// dashboard API) through claim → running → generate → verify.
    ///
    /// It does NOT create the task and does NOT walk it todo→ready — the caller
    /// holds the query handle and is responsible for the task being in a state
    /// that may be claimed. This is the entry point a host uses when the task
    /// already exists on the shared board.
    pub fn execute(&self, task_id: TaskId, title: &str, user_prompt: &str) -> PipelineOutcome {
        // A host-created task starts in Backlog; claim requires Ready. Walk it
        // forward (Backlog → Todo → Ready) exactly as `run` does, but tolerate
        // a task a host already advanced (e.g. already Ready) rather than
        // failing on a now-illegal Backlog→Todo move. We never walk a task that
        // is already Running/Blocked/Done — those are not re-claimable.
        let state = match self.kanban.get(task_id) {
            Ok(t) => t.state,
            Err(_) => {
                return PipelineOutcome::Blocked {
                    task_id,
                    reason: "task not found".into(),
                };
            }
        };
        if matches!(state, TaskState::Backlog | TaskState::Todo) {
            if state == TaskState::Backlog {
                let _ = self.kanban.transition(task_id, TaskState::Todo, self.agent_id.clone(), None);
            }
            // Now Todo: promote to Ready (ignoring the error if it was already there).
            let _ = self.kanban.transition(task_id, TaskState::Ready, self.agent_id.clone(), None);
        } else if !matches!(state, TaskState::Ready | TaskState::Running) {
            // Not in a claimable state (Blocked/Done/Archived) — nothing to execute.
            return PipelineOutcome::Blocked {
                task_id,
                reason: format!("task is in state {state} and cannot be executed"),
            };
        }

        if let Err(e) = self.kanban.claim(task_id, self.agent_id.clone()) {
            // The task is not ours, so leave the board alone: blocking it here
            // would knock over the run of whichever worker does hold it.
            eprintln!("[wyrtloom] claim failed: {}", e);
            return PipelineOutcome::Blocked { task_id, reason: format!("claim failed: {}", e) };
        }
        if let Err(e) = self.kanban.transition(task_id, TaskState::Running, self.agent_id.clone(), None)
        {
            eprintln!("[wyrtloom] running transition failed: {}", e);
            return self.record_blocked(task_id, "running transition failed".into());
        }
        eprintln!("[wyrtloom] task {} running", task_id);

        // ── execute + verify, again if the human asks for a retry ─────────────
        let mut attempt = 1;
        loop {
            let reason = match self.attempt(task_id, user_prompt) {
                Ok(result) => return self.finish(task_id, "completed", result),
                Err(reason) => reason,
            };
            if debug_enabled() {
                eprintln!("[wyrtloom] agent blocked: {}", reason);
            }
            match self.handle_blocked(task_id, title, reason, attempt < MAX_ATTEMPTS) {
                Some(outcome) => return outcome,
                None => attempt += 1,
            }
            eprintln!("[wyrtloom] task {} retry ({}/{})", task_id, attempt, MAX_ATTEMPTS);
        }
    }

    /// One LLM call: plan, execute, verify. Every call is logged, so retries are
    /// accounted for. `Err` carries the reason the agent is blocked.
    fn attempt(&self, task_id: TaskId, user_prompt: &str) -> Result<String, String> {
        // ── plan: build a profile-scoped prompt ──────────────────────────────
        let req = GenerationRequest {
            messages: vec![
                Message::system(&self.profile.system_prompt),
                Message::user(user_prompt),
            ],
            max_output_tokens: self.profile.max_output_tokens,
            model: self.profile.model.clone(),
        };

        // ── execute: call the LLM ─────────────────────────────────────────────
        let resp = match self.provider.generate(req) {
            Ok(resp) => resp,
            Err(e) => {
                let reason = e.to_string();
                eprintln!("[wyrtloom] LLM error: {}", reason);
                self.logger
                    .record(self.make_call_log(
                        task_id,
                        crate::provider::Usage { input_tokens: 0, output_tokens: 0, cost: None },
                        CallOutcome::Failed(reason.clone()),
                    ))
                    .ok();
                return Err(reason);
            }
        };
        let raw = resp.full_text();
        if debug_enabled() {
            eprintln!("[wyrtloom] LLM raw response: {}", raw);
        }
        self.logger
            .record(self.make_call_log(task_id, resp.usage, CallOutcome::Completed))
            .ok();

        // ── verify: parse structured JSON output (finding 008) ────────────────
        match parse_llm_output(&raw) {
            Ok((false, result)) => Ok(result),
            Ok((true, reason)) => Err(reason),
            Err(parse_err) => {
                if debug_enabled() {
                    eprintln!("[wyrtloom] could not parse LLM output: {}", parse_err);
                }
                Err(format!("unparseable LLM output: {}", parse_err))
            }
        }
    }

    /// Record the task as Done. The board is the source of truth, so if it
    /// refuses the transition the outcome is Blocked, never Done.
    fn finish(&self, task_id: TaskId, note: &str, result: String) -> PipelineOutcome {
        if let Err(e) =
            self.kanban.transition(task_id, TaskState::Done, self.agent_id.clone(), Some(note.into()))
        {
            eprintln!("[wyrtloom] done transition failed: {}", e);
            return self
                .record_blocked(task_id, format!("{} but could not be recorded as done: {}", note, e));
        }
        eprintln!("[wyrtloom] task {} done", task_id);
        PipelineOutcome::Done { task_id, result }
    }

    /// Ask the human how to proceed. `None` means "retry", which is offered and
    /// honoured only while `can_retry`.
    fn handle_blocked(
        &self,
        task_id: TaskId,
        title: &str,
        reason: String,
        can_retry: bool,
    ) -> Option<PipelineOutcome> {
        // Sanitize reason before displaying to human (finding 007 carried through).
        let safe_reason: String = reason
            .chars()
            .filter(|&c| !c.is_control() || c == '\n' || c == '\r' || c == '\t')
            .collect();

        let mut options = vec![];
        if can_retry {
            options.push(ActionOption {
                id: "retry".into(),
                label: "Retry".into(),
                description: Some("Try the task again".into()),
            });
        }
        options.push(ActionOption {
            id: "skip".into(),
            label: "Skip".into(),
            description: Some("Mark done and move on".into()),
        });

        let escalation = Escalation {
            task: task_id,
            prompt: format!(
                "Agent is blocked on task '{}'.\nReason: {}\n\nHow should we proceed?",
                title, safe_reason
            ),
            options,
        };

        Some(match self.escalation.escalate(escalation) {
            Ok(HumanResponse::Chose(ref id)) if id == "retry" && can_retry => return None,
            Ok(HumanResponse::Stop) => {
                self.kanban
                    .block(
                        task_id,
                        self.agent_id.clone(),
                        BlockReason {
                            reason: "stopped by human".into(),
                            blocked_by: BlockedBy::Human("human:cli".into()),
                        },
                    )
                    .ok();
                PipelineOutcome::Stopped { task_id }
            }
            Ok(HumanResponse::Chose(ref id)) if id == "skip" => {
                self.finish(task_id, "skipped", "skipped by human".into())
            }
            Ok(_) => self.record_blocked(task_id, reason),
            Err(_) => self.record_blocked(task_id, "escalation failed".into()),
        })
    }

    fn make_call_log(
        &self,
        task_id: TaskId,
        usage: crate::provider::Usage,
        outcome: CallOutcome,
    ) -> CallLog {
        CallLog {
            task: task_id,
            profile: self.profile.id.clone(),
            provider: self.profile.provider.clone(),
            model: self.profile.model.clone(),
            usage,
            outcome,
            at: Timestamp::now(),
        }
    }

    fn record_blocked(&self, task_id: TaskId, reason: String) -> PipelineOutcome {
        self.kanban
            .block(
                task_id,
                self.agent_id.clone(),
                BlockReason {
                    reason: reason.clone(),
                    blocked_by: BlockedBy::Human("human:cli".into()),
                },
            )
            .ok();
        PipelineOutcome::Blocked { task_id, reason }
    }
}
