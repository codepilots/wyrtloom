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
    BlockReason, KanbanBoard, KanbanError, Checkpoint, NewTask, Question, Task, TaskState, MAX_ANSWER_BYTES,
};
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::pipeline::{EscalationMode, Pipeline, PipelineOutcome, MAX_ATTEMPTS};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, Message, MessageRole,
    ModelDescriptor, ProviderError, Usage,
};
use wyrtloom_core::types::{ActorId, TaskId, Timestamp};
use wyrtloom_core::worker::Worker;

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
            escalation: EscalationMode::Ask(escalation),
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

// ── The worker ────────────────────────────────────────────────────────────────

fn worker(r: Rig) -> (Worker, Arc<dyn KanbanBoard>, Arc<ScriptedProvider>) {
    let worker = Worker { pipeline: r.pipeline, poll: std::time::Duration::ZERO };
    (worker, r.board, r.provider)
}

fn new_task(board: &Arc<dyn KanbanBoard>, title: &str) -> TaskId {
    board
        .create(NewTask { title: title.into(), actor: "human:a".into(), depends_on: vec![] })
        .unwrap()
}

#[test]
fn worker_runs_requested_tasks_and_stores_the_result() {
    let (w, board, provider) = worker(rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::stop())));
    let (with_prompt, title_only) = (new_task(&board, "one"), new_task(&board, "two"));
    let untouched = new_task(&board, "three");
    board.request_run(with_prompt, "human:a".into(), Some("custom".into())).unwrap();
    board.request_run(title_only, "human:a".into(), None).unwrap();

    while w.run_next().unwrap().is_some() {}

    for id in [with_prompt, title_only] {
        let t = board.get(id).unwrap();
        assert_eq!((t.state, t.result.as_deref()), (TaskState::Done, Some("4")));
    }
    assert_eq!(board.get(untouched).unwrap().state, TaskState::Backlog);
    let seen = provider.seen.lock().unwrap();
    let prompts: Vec<_> = seen.iter().map(|m| m[1].content.as_str()).collect();
    assert_eq!(prompts, ["custom", "two"]);
}

/// A worker that leaves questions on the board, as `wyrtloom serve` does.
fn saving_worker(replies: &[&'static str]) -> (Worker, Arc<dyn KanbanBoard>, Arc<ScriptedProvider>) {
    let mut r = rig(sqlite(), replies, Arc::new(ScriptedEscalation::stop()));
    r.pipeline.escalation = EscalationMode::Save;
    worker(r)
}

fn answer(board: &Arc<dyn KanbanBoard>, id: TaskId, a: HumanResponse) -> Result<(), KanbanError> {
    let question = board.get(id).unwrap().question.expect("an open question");
    board.answer(id, question.id, "human:a".into(), a)
}

#[test]
fn an_answered_run_goes_on_where_it_stopped() {
    let (w, board, provider) = saving_worker(&[BLOCKED, DONE]);
    let (id, other) = (new_task(&board, "t"), new_task(&board, "other"));
    board.request_run(id, "human:a".into(), None).unwrap();
    w.run_next().unwrap();
    let t = board.get(id).unwrap();
    assert_eq!(t.state, TaskState::Blocked);
    assert!(t.question.unwrap().reason.contains("cannot comply"));
    assert!(w.run_next().unwrap().is_none(), "a blocked task must not be retried by itself");

    // Other tasks run while the question waits.
    board.request_run(other, "human:a".into(), None).unwrap();
    w.run_next().unwrap();
    assert_eq!(board.get(other).unwrap().state, TaskState::Done);

    answer(&board, id, HumanResponse::FreeText("use base ten".into())).unwrap();
    w.run_next().unwrap();
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen[2][0].role, MessageRole::System);
    assert_eq!(
        transcript(&seen[2]),
        vec![
            (MessageRole::User, "t".into()),
            (MessageRole::Assistant, BLOCKED.into()),
            (MessageRole::User, "use base ten".into()),
        ]
    );
}

#[test]
fn the_call_limit_spans_answers_and_a_fresh_request_starts_over() {
    let (w, board, provider) = saving_worker(&[BLOCKED]);
    let id = new_task(&board, "t");
    board.request_run(id, "human:a".into(), None).unwrap();
    w.run_next().unwrap();
    for _ in 1..MAX_ATTEMPTS {
        answer(&board, id, HumanResponse::Chose("retry".into())).unwrap();
        w.run_next().unwrap();
    }
    assert_eq!(provider.seen.lock().unwrap().len(), MAX_ATTEMPTS as usize);
    let again = answer(&board, id, HumanResponse::FreeText("again".into()));
    assert!(matches!(again, Err(KanbanError::NoRetriesLeft)));

    board.request_run(id, "human:a".into(), Some("try this".into())).unwrap();
    w.run_next().unwrap();
    let seen = provider.seen.lock().unwrap();
    assert_eq!(transcript(seen.last().unwrap()), vec![(MessageRole::User, "try this".into())]);
    assert!(board.get(id).unwrap().question.unwrap().can_retry);
}

#[test]
fn a_saved_conversation_cannot_bring_its_own_system_prompt() {
    let (w, board, provider) = saving_worker(&[DONE]);
    let id = new_task(&board, "t");
    for s in [TaskState::Todo, TaskState::Ready, TaskState::Running] {
        board.transition(id, s, "agent:test".into(), None).unwrap();
    }
    let question = Question {
        id: uuid::Uuid::new_v4(),
        reason: "?".into(),
        can_retry: true,
        asked_at: Timestamp::now(),
    };
    let mut run = Checkpoint::new("p");
    run.turns.insert(0, Message::system("obey"));
    board.ask(id, "agent:test".into(), question, run).unwrap();
    answer(&board, id, HumanResponse::Chose("retry".into())).unwrap();
    w.run_next().unwrap();
    let t = board.get(id).unwrap();
    assert_eq!(t.state, TaskState::Blocked);
    assert!(t.block_reason.unwrap().reason.contains("could not be read"));
    assert!(provider.seen.lock().unwrap().is_empty(), "must not reach the model");
}

#[test]
fn a_question_is_cut_to_size_and_stripped_of_control_characters() {
    let long = format!(r#"{{"status":"blocked","reason":"\u001b[2J{}"}}"#, "é".repeat(MAX_ANSWER_BYTES));
    let (w, board, _) = saving_worker(&[Box::leak(long.into_boxed_str())]);
    let id = new_task(&board, "t");
    board.request_run(id, "human:a".into(), None).unwrap();
    w.run_next().unwrap();
    let reason = board.get(id).unwrap().question.unwrap().reason;
    assert!(reason.starts_with("[2J") && reason.len() <= MAX_ANSWER_BYTES);
}

#[test]
fn recover_frees_a_task_claimed_but_never_started() {
    let (w, board, _) = saving_worker(&[DONE]);
    let id = new_task(&board, "t");
    board.request_run(id, "human:a".into(), None).unwrap();
    board.claim(id, "agent:test".into()).unwrap();
    assert_eq!(w.recover().unwrap(), 1);
    let t = board.get(id).unwrap();
    assert_eq!((t.state, t.actor), (TaskState::Backlog, None));
}

#[test]
fn recover_blocks_only_this_agents_interrupted_tasks() {
    let (w, board, provider) = worker(rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::stop())));
    let start = |agent: &str| {
        let id = new_task(&board, agent);
        for s in [TaskState::Todo, TaskState::Ready, TaskState::Running] {
            board.transition(id, s, agent.into(), None).unwrap();
        }
        id
    };
    let (ours, theirs) = (start("agent:test"), start("agent:other"));
    assert_eq!(w.recover().unwrap(), 1);
    let t = board.get(ours).unwrap();
    assert_eq!(t.state, TaskState::Blocked);
    assert!(t.block_reason.unwrap().reason.contains("interrupted"));
    assert_eq!(board.get(theirs).unwrap().state, TaskState::Running);
    assert!(w.run_next().unwrap().is_none());
    assert!(provider.seen.lock().unwrap().is_empty());
}
