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
use crate::kanban::{
    BlockReason, BlockedBy, Checkpoint, KanbanBoard, KanbanError, Limits, NewTask, Part, Plan,
    Question, TaskState, MAX_ANSWER_BYTES,
};
use crate::logger::{CallLog, CallLogger, CallOutcome};
use crate::profile::TaskProfile;
use crate::provider::{GenerationRequest, LlmProvider, Message};
use crate::types::{ActorId, TaskId, Timestamp};

/// Most LLM attempts one run may make, however often the human asks for a retry.
pub const MAX_ATTEMPTS: u32 = 3;

pub struct Pipeline {
    pub kanban:     Arc<dyn KanbanBoard>,
    pub provider:   Arc<dyn LlmProvider>,
    pub logger:     Arc<dyn CallLogger>,
    pub escalation: EscalationMode,
    pub profile:    TaskProfile,
    pub agent_id:   ActorId,
    /// Whether and how far agents may split their cards. `None`: never.
    pub delegation: Option<Delegation>,
}

/// See `docs/delegation.md`.
#[derive(Debug, Clone, Copy)]
pub struct Delegation {
    /// Create the cards at once, without asking a person.
    pub auto: bool,
    pub limits: Limits,
    /// LLM calls by a starting card and everything below it.
    pub max_calls: u32,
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
    tasks: Option<Vec<Part>>,
}

/// What the agent answered.
#[derive(Debug, PartialEq)]
enum Reply {
    Done(String),
    Blocked(String),
    Delegate(Vec<Part>),
}

/// Parse the LLM's structured JSON output, or say what is wrong with it.
///
/// Scans forward through all '{' positions so that prose containing braces
/// (e.g. "involves {retry logic}") before the actual JSON object does not
/// cause a false parse failure.
fn parse_llm_output(text: &str) -> Result<Reply, String> {
    let mut search = text;
    while let Some(offset) = search.find('{') {
        let candidate = &search[offset..];
        if let Ok(resp) = serde_json::from_str::<LlmResponse>(candidate) {
            return match resp.status.to_lowercase().as_str() {
                "done"    => Ok(Reply::Done(resp.result.unwrap_or_default())),
                "blocked" => Ok(Reply::Blocked(resp.reason.unwrap_or_default())),
                "delegate" => Ok(Reply::Delegate(resp.tasks.unwrap_or_default())),
                other     => Err(format!("unknown status field: '{}'", other)),
            };
        }
        search = &search[offset + 1..];
    }
    Err("no valid JSON object found in response".into())
}

/// A failed attempt: why, and what the model said (`None` if the call failed).
struct Blocked {
    reason: String,
    reply: Option<String>,
}

/// What the human decided about a blocked attempt.
enum Decision {
    Finished(PipelineOutcome),
    Retry { guidance: Option<String> },
    /// Carry out the plan that was shown.
    Approve,
}

/// What a finished attempt asks for, other than an answer from a person.
enum Attempt {
    Done(String),
    Split { parts: Vec<Part>, raw: String },
}

/// What to do when the agent is blocked.
pub enum EscalationMode {
    /// Ask now and wait for the answer.
    Ask(Arc<dyn HumanEscalation>),
    /// Leave the question and the conversation on the board and end the run. An
    /// answer queues the task again, and the run goes on from there.
    Save,
}

/// Model text made fit to show a person: no control characters (finding 007),
/// and at most [`MAX_ANSWER_BYTES`] long.
fn displayable(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')) {
        if out.len() + c.len_utf8() > MAX_ANSWER_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

/// Model text without control characters, or the marks that reorder text on
/// screen. What a person approves must be what is sent, so this runs before both.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .filter(|c| !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

/// What an agent that may split its card is told, after the system prompt.
fn delegation_prompt(max_parts: u32) -> String {
    format!(
        "\nOne more form is allowed, only for a task that is too big for one answer:\n  \
         {{\"status\":\"delegate\",\"tasks\":[{{\"title\":\"<short title>\",\"prompt\":\"<full instructions>\"}}]}}\n\
         It splits the task into at most {max_parts} parts. Another agent does each part and sees only \
         that part's prompt, so every prompt must be complete in itself. Parts cannot use each \
         other's results. You are sent all the results and then go on with the task. \
         Never delegate what you can answer yourself."
    )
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
        // Starting the task drops any saved conversation, so read it first.
        let saved = self.kanban.checkpoint(task_id);
        if let Err(e) = self.kanban.transition(task_id, TaskState::Running, self.agent_id.clone(), None)
        {
            eprintln!("[wyrtloom] running transition failed: {}", e);
            return self.record_blocked(task_id, "running transition failed".into());
        }
        eprintln!("[wyrtloom] task {} running", task_id);

        // ── execute + verify, again if the human asks for a retry ─────────────
        // ── plan: build a profile-scoped prompt ──────────────────────────────
        let mut run = match saved {
            Ok(None) => Checkpoint::new(user_prompt),
            Ok(Some(saved)) if saved.is_resumable() && saved.attempts < MAX_ATTEMPTS => saved,
            // Starting over would not be what the person who answered asked for.
            _ => {
                let reason = "the saved conversation could not be read; run the task again";
                return self.record_blocked(task_id, reason.into());
            }
        };
        // A board that cannot delegate has no depth, and its agents are not told of it.
        let may_split = self.delegation.filter(|d| {
            matches!(self.kanban.depth(task_id), Ok(Some(depth)) if depth < d.limits.max_depth)
        });
        let mut system_prompt = self.profile.system_prompt.clone();
        if let Some(d) = may_split {
            system_prompt.push_str(&delegation_prompt(d.limits.max_parts));
        }
        loop {
            if let Some(d) = self.delegation {
                // Counted before it is made, so that a crash gives nothing back.
                if let Err(e) = self.kanban.charge_call(task_id, d.max_calls) {
                    return self.record_blocked(task_id, e.to_string());
                }
            }
            let mut messages = vec![Message::system(&system_prompt)];
            messages.extend(run.turns.iter().cloned());
            run.attempts += 1;
            let mut proposed = None;
            let mut reason = match self.attempt(task_id, &messages) {
                Ok(Attempt::Done(result)) => return self.finish(task_id, "completed", result),
                Ok(Attempt::Split { parts, raw }) => {
                    run.reply = Some(raw);
                    match may_split {
                        Some(d) => {
                            let parts: Vec<Part> = parts
                                .iter()
                                .map(|p| Part {
                                    title: plain(&p.title).replace(['\n', '\t'], " "),
                                    prompt: plain(&p.prompt),
                                })
                                .collect();
                            let n = parts.len();
                            proposed = Some((d.auto, Plan { parts, limits: d.limits }));
                            format!("The agent proposes to split this card into {n} parts.")
                        }
                        None => "the agent tried to split this card, which is not allowed here".into(),
                    }
                }
                Err(Blocked { reason, reply }) => {
                    run.reply = reply;
                    reason
                }
            };
            if debug_enabled() {
                eprintln!("[wyrtloom] agent blocked: {}", reason);
            }
            let can_retry = run.attempts < MAX_ATTEMPTS;
            let mut plan = None;
            if let Some((auto, p)) = proposed {
                // A plan that breaks the limits is a failed attempt, like any unusable reply.
                let refused = if auto {
                    match self.split(task_id, p, &run) {
                        Ok(outcome) => return outcome,
                        Err(why) => Some(why),
                    }
                } else if let (EscalationMode::Save, Ok(())) = (&self.escalation, p.check()) {
                    let question = self.question(&reason, can_retry, Some(p));
                    match self.kanban.ask(task_id, self.agent_id.clone(), question, run.clone()) {
                        Ok(()) => {
                            eprintln!("[wyrtloom] task {} proposes a split", task_id);
                            return PipelineOutcome::Blocked { task_id, reason };
                        }
                        Err(e) => Some(e.to_string()),
                    }
                } else {
                    let refused = p.check().err().map(|e| e.to_string());
                    plan = Some(p).filter(|_| refused.is_none());
                    refused
                };
                reason = refused.unwrap_or(reason);
            }
            let escalation = match &self.escalation {
                EscalationMode::Ask(escalation) => escalation,
                EscalationMode::Save => return self.save_question(task_id, reason, can_retry, run),
            };
            match self.handle_blocked(escalation.as_ref(), task_id, title, reason, can_retry, plan.as_ref()) {
                Decision::Finished(outcome) => return outcome,
                Decision::Approve => {
                    let refused = match plan.map(|p| self.split(task_id, p, &run)) {
                        Some(Ok(outcome)) => return outcome,
                        Some(Err(why)) => why,
                        None => "there is no split to approve".into(),
                    };
                    return self.record_blocked(task_id, refused);
                }
                Decision::Retry { guidance: Some(text) } => run.add_guidance(&text),
                Decision::Retry { guidance: None } => {}
            }
            eprintln!("[wyrtloom] task {} retry ({}/{})", task_id, run.attempts + 1, MAX_ATTEMPTS);
        }
    }

    /// Create the parts and leave the card waiting for them, or say why not.
    fn split(&self, task_id: TaskId, plan: Plan, run: &Checkpoint) -> Result<PipelineOutcome, String> {
        match self.kanban.delegate(task_id, self.agent_id.clone(), plan, run.clone()) {
            Ok(parts) => {
                eprintln!("[wyrtloom] task {} split into {} cards", task_id, parts.len());
                let reason = format!("waiting for {} cards", parts.len());
                Ok(PipelineOutcome::Blocked { task_id, reason })
            }
            Err(e @ KanbanError::PlanRefused(_)) => Err(e.to_string()),
            Err(e) => Ok(self.record_blocked(task_id, format!("could not split the card: {e}"))),
        }
    }

    fn question(&self, reason: &str, can_retry: bool, plan: Option<Plan>) -> Question {
        Question {
            id: uuid::Uuid::new_v4(),
            reason: reason.to_string(),
            can_retry,
            asked_at: Timestamp::now(),
            plan,
        }
    }

    /// One LLM call: execute and verify. Every call is logged, so retries are
    /// accounted for.
    fn attempt(&self, task_id: TaskId, messages: &[Message]) -> Result<Attempt, Blocked> {
        let req = GenerationRequest {
            messages: messages.to_vec(),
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
                return Err(Blocked { reason, reply: None });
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
            Ok(Reply::Done(result)) => Ok(Attempt::Done(result)),
            Ok(Reply::Delegate(parts)) => Ok(Attempt::Split { parts, raw }),
            Ok(Reply::Blocked(reason)) => Err(Blocked { reason, reply: Some(raw) }),
            Err(parse_err) => {
                if debug_enabled() {
                    eprintln!("[wyrtloom] could not parse LLM output: {}", parse_err);
                }
                Err(Blocked {
                    reason: format!("unparseable LLM output: {}", parse_err),
                    reply: Some(raw),
                })
            }
        }
    }

    /// Record the task as Done. The board is the source of truth, so if it
    /// refuses the transition the outcome is Blocked, never Done.
    fn finish(&self, task_id: TaskId, note: &str, result: String) -> PipelineOutcome {
        if let Err(e) =
            self.kanban.complete(task_id, self.agent_id.clone(), note.into(), result.clone())
        {
            eprintln!("[wyrtloom] done transition failed: {}", e);
            return self
                .record_blocked(task_id, format!("{} but could not be recorded as done: {}", note, e));
        }
        eprintln!("[wyrtloom] task {} done", task_id);
        PipelineOutcome::Done { task_id, result }
    }

    /// Leave the question on the board for someone to answer later.
    fn save_question(
        &self,
        task_id: TaskId,
        reason: String,
        can_retry: bool,
        run: Checkpoint,
    ) -> PipelineOutcome {
        let reason = displayable(&reason);
        let question = self.question(&reason, can_retry, None);
        if let Err(e) = self.kanban.ask(task_id, self.agent_id.clone(), question, run) {
            eprintln!("[wyrtloom] could not save the question: {}", e);
            return self.record_blocked(task_id, reason);
        }
        eprintln!("[wyrtloom] task {} blocked, waiting for an answer", task_id);
        PipelineOutcome::Blocked { task_id, reason }
    }

    /// Ask the human how to proceed. Choosing "retry" runs the agent again as is;
    /// free text runs it again with the text as guidance. Both are honoured only
    /// while `can_retry`; after that, and for blank text, the task is blocked.
    fn handle_blocked(
        &self,
        escalation: &dyn HumanEscalation,
        task_id: TaskId,
        title: &str,
        reason: String,
        can_retry: bool,
        plan: Option<&Plan>,
    ) -> Decision {
        // Sanitize reason before displaying to human (finding 007 carried through).
        let mut safe_reason = displayable(&reason);

        let mut options = vec![];
        if let Some(plan) = plan {
            for (i, part) in plan.parts.iter().enumerate() {
                safe_reason.push_str(&format!("\n\n{}. {}\n{}", i + 1, part.title, part.prompt));
            }
            options.push(ActionOption {
                id: "approve".into(),
                label: "Approve".into(),
                description: Some("Create these cards and run them".into()),
            });
        }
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

        let question = Escalation {
            task: task_id,
            prompt: format!(
                "Agent is blocked on task '{}'.\nReason: {}\n\nHow should we proceed? {}",
                title,
                safe_reason,
                if can_retry {
                    "Free text is passed to the agent as guidance for another try."
                } else {
                    "No retries are left."
                }
            ),
            options,
        };

        Decision::Finished(match escalation.escalate(question) {
            Ok(HumanResponse::Chose(ref id)) if id == "retry" && can_retry => {
                return Decision::Retry { guidance: None }
            }
            Ok(HumanResponse::Chose(ref id)) if id == "approve" && plan.is_some() => {
                return Decision::Approve
            }
            Ok(HumanResponse::FreeText(ref text)) if can_retry && !text.trim().is_empty() => {
                return Decision::Retry { guidance: Some(text.trim().to_string()) }
            }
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
