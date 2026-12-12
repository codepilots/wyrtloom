//! The pipeline's reported outcome must match the shared board, and a human's
//! answer to an escalation must be acted on. Driven against the real SQLite
//! board and logger with a scripted provider (no LLM).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use plugin_escalation_cli::ScriptedEscalation;
use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use wyrtloom_core::escalation::{Escalation, EscalationError, HumanEscalation, HumanResponse};
use wyrtloom_core::kanban::{
    BlockReason, KanbanBoard, KanbanError, NewTask, Task, TaskState,
};
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::pipeline::{Pipeline, PipelineOutcome, MAX_ATTEMPTS};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, Message, MessageRole,
    ModelDescriptor, ProviderError, Usage,
};
use wyrtloom_core::types::{ActorId, TaskId};

const DONE: &str = r#"{"status":"done","result":"4"}"#;
const BLOCKED: &str = r#"{"status":"blocked","reason":"cannot comply"}"#;

/// Replies from a script, repeating the last entry once it runs out.
/// The reply "ERR" is a provider failure. Records the messages it was sent.
struct ScriptedProvider {
    replies: Mutex<VecDeque<&'static str>>,
    seen: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(replies: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.iter().copied().collect()),
            seen: Mutex::new(vec![]),
        })
    }
}

impl LlmProvider for ScriptedProvider {
    fn generate(&self, req: GenerationRequest) -> Result<GenerationResponse, ProviderError> {
        self.seen.lock().unwrap().push(req.messages);
        let mut replies = self.replies.lock().unwrap();
        let text = if replies.len() > 1 { replies.pop_front().unwrap() } else { replies[0] };
        if text == "ERR" {
            return Err(ProviderError::Transport("provider down".into()));
        }
        Ok(GenerationResponse {
            content: vec![ContentBlock::Text(text.into())],
            usage: Usage { input_tokens: 1, output_tokens: 1, cost: None },
        })
    }
    fn models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }
}

/// Always answers `response`, recording the option ids it was offered.
struct RecordingEscalation {
    response: HumanResponse,
    offered: Mutex<Vec<Vec<String>>>,
}

impl HumanEscalation for RecordingEscalation {
    fn escalate(&self, e: Escalation) -> Result<HumanResponse, EscalationError> {
        self.offered.lock().unwrap().push(e.options.into_iter().map(|o| o.id).collect());
        Ok(self.response.clone())
    }
}

/// A real board whose transition to Done always fails.
struct DoneFails(SqliteKanbanBoard);

impl KanbanBoard for DoneFails {
    fn create(&self, t: NewTask) -> Result<TaskId, KanbanError> {
        self.0.create(t)
    }
    fn transition(
        &self,
        id: TaskId,
        to: TaskState,
        actor: ActorId,
        reason: Option<String>,
    ) -> Result<(), KanbanError> {
        if to == TaskState::Done {
            return Err(KanbanError::Storage("disk full".into()));
        }
        self.0.transition(id, to, actor, reason)
    }
    fn claim(&self, id: TaskId, worker: ActorId) -> Result<(), KanbanError> {
        self.0.claim(id, worker)
    }
    fn get(&self, id: TaskId) -> Result<Task, KanbanError> {
        self.0.get(id)
    }
    fn block(&self, id: TaskId, actor: ActorId, r: BlockReason) -> Result<(), KanbanError> {
        self.0.block(id, actor, r)
    }
}

struct Rig {
    board: Arc<dyn KanbanBoard>,
    logger: Arc<SqliteCallLogger>,
    provider: Arc<ScriptedProvider>,
    pipeline: Pipeline,
}

fn rig(
    board: Arc<dyn KanbanBoard>,
    replies: &[&'static str],
    escalation: Arc<dyn HumanEscalation>,
) -> Rig {
    let logger = Arc::new(SqliteCallLogger::in_memory().unwrap());
    let provider = ScriptedProvider::new(replies);
    Rig {
        board: board.clone(),
        logger: logger.clone(),
        provider: provider.clone(),
        pipeline: Pipeline {
            kanban: board,
            provider,
            logger,
            escalation,
            profile: TaskProfile::default_v01(),
            agent_id: "agent:test".into(),
        },
    }
}

fn sqlite() -> Arc<SqliteKanbanBoard> {
    Arc::new(SqliteKanbanBoard::in_memory().unwrap())
}

#[test]
fn retry_runs_the_agent_again() {
    let r = rig(sqlite(), &[BLOCKED, DONE], Arc::new(ScriptedEscalation::chose("retry")));
    match r.pipeline.run("t", "p") {
        PipelineOutcome::Done { task_id, result } => {
            assert_eq!(result, "4");
            assert_eq!(r.board.get(task_id).unwrap().state, TaskState::Done);
        }
        other => panic!("expected Done after retry, got {other:?}"),
    }
    // Each attempt costs tokens, so each must be logged.
    assert_eq!(r.logger.all_logs().unwrap().len(), 2);
}

#[test]
fn retries_are_bounded_and_not_offered_on_the_last_attempt() {
    let esc = Arc::new(RecordingEscalation {
        response: HumanResponse::Chose("retry".into()),
        offered: Mutex::new(vec![]),
    });
    let r = rig(sqlite(), &[BLOCKED], esc.clone());
    match r.pipeline.run("t", "p") {
        PipelineOutcome::Blocked { task_id, reason } => {
            assert!(reason.contains("cannot comply"), "{reason}");
            assert_eq!(r.board.get(task_id).unwrap().state, TaskState::Blocked);
        }
        other => panic!("expected Blocked, got {other:?}"),
    }
    assert_eq!(r.logger.all_logs().unwrap().len(), MAX_ATTEMPTS as usize);
    let offered = esc.offered.lock().unwrap();
    let (last, earlier) = offered.split_last().unwrap();
    assert!(earlier.iter().all(|ids| ids.contains(&"retry".to_string())));
    assert!(!last.contains(&"retry".to_string()), "no retry left to offer: {last:?}");
}

#[test]
fn unrecognised_choice_still_blocks_without_retrying() {
    // The dashboard's headless escalation relies on this.
    let r = rig(sqlite(), &[BLOCKED, DONE], Arc::new(ScriptedEscalation::chose("headless-block")));
    assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Blocked { .. }));
    assert_eq!(r.logger.all_logs().unwrap().len(), 1);
}

#[test]
fn completion_the_board_rejects_is_not_reported_as_done() {
    let board = Arc::new(DoneFails(SqliteKanbanBoard::in_memory().unwrap()));
    let r = rig(board, &[DONE], Arc::new(ScriptedEscalation::stop()));
    match r.pipeline.run("t", "p") {
        PipelineOutcome::Blocked { task_id, reason } => {
            assert!(reason.contains("disk full"), "{reason}");
            assert_eq!(r.board.get(task_id).unwrap().state, TaskState::Blocked);
        }
        other => panic!("expected Blocked, got {other:?}"),
    }
}

#[test]
fn skip_the_board_rejects_is_not_reported_as_done() {
    let board = Arc::new(DoneFails(SqliteKanbanBoard::in_memory().unwrap()));
    let r = rig(board, &[BLOCKED], Arc::new(ScriptedEscalation::chose("skip")));
    assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Blocked { .. }));
}

#[test]
fn executing_a_running_task_does_not_disturb_the_run_in_progress() {
    let r = rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::stop()));
    let id = r
        .board
        .create(NewTask { title: "t".into(), actor: "human:a".into(), depends_on: vec![] })
        .unwrap();
    // Another worker has the task running.
    let other = || "agent:other".to_string();
    r.board.transition(id, TaskState::Todo, other(), None).unwrap();
    r.board.transition(id, TaskState::Ready, other(), None).unwrap();
    r.board.claim(id, other()).unwrap();
    r.board.transition(id, TaskState::Running, other(), None).unwrap();

    assert!(matches!(r.pipeline.execute(id, "t", "p"), PipelineOutcome::Blocked { .. }));

    let task = r.board.get(id).unwrap();
    assert_eq!(task.state, TaskState::Running, "the other worker's run must survive");
    assert!(task.block_reason.is_none());
    assert!(r.logger.all_logs().unwrap().is_empty(), "no LLM call for a lost claim");
}

fn transcript(messages: &[Message]) -> Vec<(MessageRole, String)> {
    messages.iter().skip(1).map(|m| (m.role.clone(), m.content.clone())).collect()
}

#[test]
fn free_text_retries_with_the_text_as_guidance() {
    let r = rig(sqlite(), &[BLOCKED, DONE], Arc::new(ScriptedEscalation::free_text(" use base ten ")));
    match r.pipeline.run("t", "p") {
        PipelineOutcome::Done { task_id, .. } => {
            assert_eq!(r.board.get(task_id).unwrap().state, TaskState::Done)
        }
        other => panic!("expected Done after guidance, got {other:?}"),
    }
    let seen = r.provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(transcript(&seen[0]), vec![(MessageRole::User, "p".into())]);
    // The model's own words go back as the assistant, never in the human's voice.
    assert_eq!(
        transcript(&seen[1]),
        vec![
            (MessageRole::User, "p".into()),
            (MessageRole::Assistant, BLOCKED.into()),
            (MessageRole::User, "use base ten".into()),
        ]
    );
}

#[test]
fn guidance_after_a_provider_failure_joins_the_prompt() {
    // There is no assistant turn to reply to, and some providers reject two
    // user messages in a row.
    let r = rig(sqlite(), &["ERR", DONE], Arc::new(ScriptedEscalation::free_text("try now")));
    assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Done { .. }));
    let seen = r.provider.seen.lock().unwrap();
    assert_eq!(transcript(&seen[1]), vec![(MessageRole::User, "p\n\ntry now".into())]);
}

#[test]
fn blank_free_text_blocks_without_spending_a_call() {
    let r = rig(sqlite(), &[BLOCKED, DONE], Arc::new(ScriptedEscalation::free_text("  ")));
    assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Blocked { .. }));
    assert_eq!(r.logger.all_logs().unwrap().len(), 1);
}

#[test]
fn guided_retries_are_bounded() {
    let r = rig(sqlite(), &[BLOCKED], Arc::new(ScriptedEscalation::free_text("again")));
    match r.pipeline.run("t", "p") {
        PipelineOutcome::Blocked { task_id, reason } => {
            assert!(reason.contains("cannot comply"), "{reason}");
            assert_eq!(r.board.get(task_id).unwrap().state, TaskState::Blocked);
        }
        other => panic!("expected Blocked, got {other:?}"),
    }
    assert_eq!(r.logger.all_logs().unwrap().len(), MAX_ATTEMPTS as usize);
}
