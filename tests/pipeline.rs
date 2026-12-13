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
    BlockReason, KanbanBoard, KanbanError, Checkpoint, Limits, NewTask, Question, Task, TaskState, MAX_ANSWER_BYTES,
};
use wyrtloom_core::logger::{CallLogger, CallOutcome};
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Pipeline, PipelineOutcome, MAX_ATTEMPTS};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, Message, MessageRole,
    ModelDescriptor, ProviderError, Usage,
};
use wyrtloom_core::order::Place;
use wyrtloom_core::skills::{Bundle, Contents, FoundSkill, Loaded, Review, Standing, SkillChange, SkillDetail, SkillError, SkillHit, SkillInfo, SkillStore, UsedSkill};
use wyrtloom_core::types::{ActorId, Money, TaskId, Timestamp};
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
        if text == "EMPTY" {
            return Err(ProviderError::UsedUp);
        }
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
            delegation: None,
            workspace: None,
            steps: None,
            checks: None,
            hub: None,
            others: vec![],
            router: None,
            skill_picker: None,
            skills: None,
            may_wish: false,
            order: std::sync::Arc::new([]),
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
        .create(NewTask { title: "t".into(), actor: "human:a".into(), depends_on: vec![], work: None })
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
        .create(NewTask { title: title.into(), actor: "human:a".into(), depends_on: vec![], work: None })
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
        plan: None,
        changes: None,
        wish: None,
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

// ── Delegation ────────────────────────────────────────────────────────────────

const SPLIT: &str = r#"{"status":"delegate","tasks":[{"title":"A","prompt":"do a"},{"title":"B","prompt":"do b"}]}"#;

fn delegating(auto: bool, max_calls: u32, replies: &[&'static str])
    -> (Worker, Arc<dyn KanbanBoard>, Arc<ScriptedProvider>) {
    let (mut w, board, provider) = saving_worker(replies);
    let limits = Limits { max_depth: 1, max_parts: 5, max_cards: 20 };
    w.pipeline.delegation = Some(Delegation { auto, limits, max_calls });
    (w, board, provider)
}

fn run_all(w: &Worker) {
    while w.run_next().unwrap().is_some() {}
}

#[test]
fn an_approved_split_runs_its_parts_and_goes_on_with_their_results() {
    let (w, board, provider) = delegating(false, 30, &[SPLIT, DONE, DONE, r#"{"status":"done","result":"8"}"#]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    let plan = board.get(id).unwrap().question.unwrap().plan.expect("a plan to approve");
    assert_eq!(plan.parts[1].prompt, "do b");
    assert_eq!(provider.seen.lock().unwrap().len(), 1, "nothing runs before the approval");

    answer(&board, id, HumanResponse::Chose("approve".into())).unwrap();
    run_all(&w);
    let t = board.get(id).unwrap();
    assert_eq!((t.state, t.result.as_deref()), (TaskState::Done, Some("8")));
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    // A part is sent its own prompt and nothing else, and is not told it may delegate.
    assert_eq!(transcript(&seen[1]), vec![(MessageRole::User, "do a".into())]);
    assert!(seen[0][0].content.contains("delegate") && !seen[1][0].content.contains("delegate"));
    let last = transcript(&seen[3]);
    assert_eq!(last[1], (MessageRole::Assistant, SPLIT.into()));
    assert!(last[2].1.contains(r#"{"title":"B","status":"done","result":"4"}"#));
}

#[test]
fn guidance_on_a_plan_asks_the_agent_again() {
    let (w, board, provider) = delegating(false, 30, &[SPLIT, DONE]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    answer(&board, id, HumanResponse::FreeText("do it yourself".into())).unwrap();
    run_all(&w);
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
}

#[test]
fn auto_mode_asks_nobody_but_stops_at_the_call_limit() {
    let (w, board, _) = delegating(true, 30, &[SPLIT, DONE]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);

    let (w, board, provider) = delegating(true, 2, &[SPLIT, DONE]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    let waiting = board.get(id).unwrap().waiting_for;
    assert_eq!(waiting.len(), 1);
    let reason = board.get(waiting[0]).unwrap().block_reason.unwrap().reason;
    assert!(reason.contains("used up"), "{reason}");
}

#[test]
fn a_plan_that_may_not_be_carried_out_is_a_failed_attempt() {
    const EMPTY: &str = r#"{"status":"delegate","tasks":[]}"#;
    const REPEAT: &str = r#"{"status":"delegate","tasks":[{"title":"A","prompt":"Whole"}]}"#;
    for (auto, reply) in [(false, EMPTY), (true, EMPTY), (false, REPEAT), (true, REPEAT)] {
        let (w, board, _) = delegating(auto, 30, &[reply]);
        let id = new_task(&board, "whole");
        board.request_run(id, "human:a".into(), None).unwrap();
        run_all(&w);
        let question = board.get(id).unwrap().question.unwrap();
        assert!(question.plan.is_none() && question.can_retry);
        assert!(question.reason.contains("refused"), "{}", question.reason);
    }
    // With delegation off.
    let (w, board, provider) = saving_worker(&[SPLIT]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    let question = board.get(id).unwrap().question.unwrap();
    assert!(question.plan.is_none() && question.reason.contains("not allowed"));
    assert!(!provider.seen.lock().unwrap()[0][0].content.contains("delegate"));
}

#[test]
fn what_is_approved_is_what_is_sent() {
    let tricky = r#"{"status":"delegate","tasks":[{"title":"A\nB","prompt":"\u001b[2Jdo\u202e it"}]}"#;
    let (w, board, _) = delegating(false, 30, &[tricky]);
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    let part = board.get(id).unwrap().question.unwrap().plan.unwrap().parts.remove(0);
    assert_eq!((part.title.as_str(), part.prompt.as_str()), ("A B", "[2Jdo it"));
    answer(&board, id, HumanResponse::Chose("approve".into())).unwrap();
    let child = board.next_run().unwrap().unwrap();
    assert_eq!((child.title, child.prompt), (part.title, Some(part.prompt)));
}

#[test]
fn a_split_can_be_approved_at_the_terminal() {
    let yes = Arc::new(RecordingEscalation {
        response: HumanResponse::Chose("approve".into()),
        offered: Mutex::new(vec![]),
    });
    let (mut w, board, _) = delegating(false, 30, &[SPLIT, DONE]);
    w.pipeline.escalation = EscalationMode::Ask(yes.clone());
    let id = new_task(&board, "whole");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
    assert_eq!(*yes.offered.lock().unwrap(), vec![vec!["approve", "retry", "skip"]]);
}

#[test]
fn what_the_model_replied_is_kept_however_unusable() {
    let bad = r#"{"status":"done","result":"a \* b"}"#;
    for (reply, why) in [
        (bad, "invalid escape"),
        (r#"{"status":"done","result":"and th"#, "closing bracket is missing"),
        ("I added it.", "no JSON object"),
    ] {
        let mut rig = rig(sqlite(), &[reply], Arc::new(ScriptedEscalation::stop()));
        rig.pipeline.escalation = EscalationMode::Save;
        let PipelineOutcome::Blocked { task_id, reason } = rig.pipeline.run("t", "p") else {
            panic!("{reply} was accepted");
        };
        let calls = rig.logger.calls_for(task_id).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].output.as_deref(), Some(reply));
        let task = rig.board.get(task_id).unwrap();
        assert!(reason.contains(why), "{reason}");
        assert_eq!(task.question.unwrap().reason, reason);
    }
}

// ── Several providers of one model ────────────────────────────────────────────

/// Costs a dollar for each call, if it is known.
struct Dollar(Arc<ScriptedProvider>, bool);

impl LlmProvider for Dollar {
    fn generate(&self, req: GenerationRequest) -> Result<GenerationResponse, ProviderError> {
        let mut reply = self.0.generate(req)?;
        reply.usage.cost = self.1.then(|| Money::usd(1.0));
        Ok(reply)
    }
    fn models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }
}

fn place(name: &str, provider: &Arc<ScriptedProvider>, limit: Option<u32>) -> Place {
    Place::new(name.into(), format!("{name}/m"), Arc::new(Dollar(provider.clone(), true)), limit)
}

fn asked(p: &Arc<ScriptedProvider>) -> usize {
    p.seen.lock().unwrap().len()
}

#[test]
fn a_card_goes_on_at_the_next_provider_when_the_credit_is_used_up() {
    let (a, b) = (ScriptedProvider::new(&[BLOCKED, "EMPTY"]), ScriptedProvider::new(&[DONE]));
    let mut r = rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::chose("retry")));
    r.pipeline.order = Arc::new([place("a", &a, None), place("b", &b, Some(5))]);
    let PipelineOutcome::Done { task_id, .. } = r.pipeline.run("t", "p") else { panic!() };
    // The log says who did what, and the conversation went along.
    let calls: Vec<_> = r.logger.calls_for(task_id).unwrap().into_iter().map(|c| (c.provider, c.model, matches!(c.outcome, CallOutcome::Completed))).collect();
    assert_eq!(calls, [("a".into(), "a/m".into(), true), ("a".into(), "a/m".into(), false), ("b".into(), "b/m".to_string(), true)]);
    assert_eq!(a.seen.lock().unwrap()[1].len(), b.seen.lock().unwrap()[0].len());
    assert_eq!(asked(&r.provider), 0);
    // The empty one is left alone for a while, and the next card's log says so.
    let PipelineOutcome::Done { task_id, .. } = r.pipeline.run("t2", "p") else { panic!() };
    assert_eq!((asked(&a), asked(&b)), (2, 2));
    let first = &r.logger.calls_for(task_id).unwrap()[0];
    assert!(first.provider == "a" && matches!(&first.outcome, CallOutcome::Failed(w) if w.contains("used up")), "{first:?}");
}

#[test]
fn only_missing_credit_makes_a_card_go_on_elsewhere() {
    let (a, b) = (ScriptedProvider::new(&["ERR"]), ScriptedProvider::new(&[DONE]));
    let mut r = rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::chose("nothing")));
    r.pipeline.order = Arc::new([place("a", &a, None), place("b", &b, None)]);
    let PipelineOutcome::Blocked { reason, .. } = r.pipeline.run("t", "p") else { panic!() };
    assert!(reason.contains("provider down"), "{reason}");
    assert_eq!(asked(&b), 0);
}

#[test]
fn no_provider_is_used_past_its_limit() {
    let (a, b) = (ScriptedProvider::new(&[DONE]), ScriptedProvider::new(&[DONE]));
    let mut r = rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::chose("nothing")));
    r.pipeline.order = Arc::new([place("a", &a, Some(2)), place("b", &b, Some(1))]);
    for _ in 0..3 {
        assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Done { .. }));
    }
    let PipelineOutcome::Blocked { reason, .. } = r.pipeline.run("t", "p") else { panic!() };
    assert_eq!((asked(&a), asked(&b)), (2, 1));
    assert!(reason.contains("a: your limit of $2 for this month is reached; b: your limit of $1"), "{reason}");
}

#[test]
fn a_limit_stops_calls_whose_cost_is_not_known() {
    let a = ScriptedProvider::new(&[DONE]);
    let mut r = rig(sqlite(), &[DONE], Arc::new(ScriptedEscalation::chose("nothing")));
    r.pipeline.order = Arc::new([Place::new("a".into(), "m".into(), Arc::new(Dollar(a.clone(), false)), Some(9))]);
    assert!(matches!(r.pipeline.run("t", "p"), PipelineOutcome::Done { .. }));
    let PipelineOutcome::Blocked { reason, .. } = r.pipeline.run("t", "p") else { panic!() };
    assert!(reason.contains("cannot be kept"), "{reason}");
    assert_eq!(asked(&a), 1);
}

/// One skill, whose version in use can be changed.
#[derive(Default)]
struct OneSkill {
    current: Mutex<String>,
    gone: Mutex<Vec<String>>,
    text: String,
}

impl SkillStore for OneSkill {
    fn load(&self, name: &str, version: Option<&str>, _: Option<&str>) -> Result<Loaded, SkillError> {
        if name != "tidy" {
            return Err(SkillError::NotFound);
        }
        let checksum = version.map_or_else(|| self.current.lock().unwrap().clone(), Into::into);
        if self.gone.lock().unwrap().contains(&checksum) {
            return Err(SkillError::Refused("it was refused".into()));
        }
        let instructions = format!("{}Advice {checksum}.", self.text);
        Ok(Loaded { used: UsedSkill { name: name.into(), checksum }, instructions, files: vec![] })
    }
    fn list(&self) -> Result<Vec<SkillInfo>, SkillError> { unimplemented!() }
    fn search(&self, _: &str, _: Option<&str>, _: usize) -> Result<Vec<SkillHit>, SkillError> { unimplemented!() }
    fn get(&self, _: &str) -> Result<SkillDetail, SkillError> { unimplemented!() }
    fn contents(&self, _: &str, _: &str) -> Result<Contents, SkillError> { unimplemented!() }
    fn look(&self) -> Result<Vec<FoundSkill>, SkillError> { unimplemented!() }
    fn take_in(&self, _: &str, _: ActorId) -> Result<UsedSkill, SkillError> { unimplemented!() }
    fn take_bundle(&self, _: Bundle, _: ActorId) -> Result<UsedSkill, SkillError> { unimplemented!() }
    fn write(&self, _: &str, _: ActorId) -> Result<UsedSkill, SkillError> { unimplemented!() }
    fn accept(&self, _: &str, _: &str, _: ActorId, _: bool) -> Result<(), SkillError> { unimplemented!() }
    fn refuse(&self, _: &str, _: &str, _: ActorId) -> Result<(), SkillError> { unimplemented!() }
    fn reviewed(&self, _: &str, _: &str, _: Vec<Review>, _: Option<Standing>, _: ActorId) -> Result<(), SkillError> { unimplemented!() }
    fn change(&self, _: &str, _: &SkillChange, _: ActorId) -> Result<(), SkillError> { unimplemented!() }
}

/// A worker whose host keeps `store`, and a card that chose `names`.
fn with_skill(store: Arc<OneSkill>, names: &[&str], replies: &[&'static str]) -> (Worker, Arc<dyn KanbanBoard>, Arc<ScriptedProvider>, TaskId) {
    let (mut w, board, provider) = saving_worker(replies);
    w.pipeline.skills = Some(store);
    let id = new_task(&board, "t");
    board.choose_skills(id, "human:a".into(), Some(names.iter().map(|n| n.to_string()).collect())).unwrap();
    board.request_run(id, "human:a".into(), None).unwrap();
    (w, board, provider, id)
}

fn notes(board: &Arc<dyn KanbanBoard>, id: TaskId) -> String {
    board.get(id).unwrap().history.iter().filter_map(|h| h.reason.clone()).collect::<Vec<_>>().join("; ")
}

#[test]
fn a_card_gets_its_skill_and_keeps_the_version_when_it_goes_on() {
    let store = Arc::new(OneSkill { current: Mutex::new("aaaaaaaaaa".into()), ..Default::default() });
    let (w, board, provider, id) = with_skill(store.clone(), &["tidy"], &[BLOCKED, BLOCKED, DONE]);
    run_all(&w);
    *store.current.lock().unwrap() = "bbbbbbbbbb".into();
    answer(&board, id, HumanResponse::FreeText("go on".into())).unwrap();
    run_all(&w);
    // Taken back while the card waits: it goes on without, and not with another version.
    store.gone.lock().unwrap().push("aaaaaaaaaa".into());
    answer(&board, id, HumanResponse::FreeText("go on".into())).unwrap();
    run_all(&w);
    let seen = provider.seen.lock().unwrap();
    let system: Vec<_> = seen.iter().map(|m| m[0].content.contains("Advice aaaaaaaaaa.")).collect();
    assert_eq!(system, [true, true, false]);
    assert!(!seen[2][0].content.contains("Advice"));
    let notes = notes(&board, id);
    assert_eq!(notes.matches("with the skill tidy (aaaaaaaa)").count(), 1, "{notes}");
    assert!(notes.contains("goes on without the skill tidy: it was refused"), "{notes}");
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
}

#[test]
fn a_card_whose_skill_cannot_be_used_asks_no_model() {
    let long = Arc::new(OneSkill { text: "word ".repeat(6000), ..Default::default() });
    for (store, name, why) in [(Arc::default(), "other", "no such skill"), (long, "tidy", "too long for this model")] {
        let (w, board, provider, id) = with_skill(store, &[name], &[DONE]);
        run_all(&w);
        assert_eq!(provider.seen.lock().unwrap().len(), 0);
        let card = board.get(id).unwrap();
        assert_eq!(card.state, TaskState::Blocked);
        assert!(card.block_reason.unwrap().reason.contains(why));
    }
}

/// An agent that brings its own skills.
struct Own(Arc<ScriptedProvider>);

impl LlmProvider for Own {
    fn generate(&self, req: GenerationRequest) -> Result<GenerationResponse, ProviderError> {
        self.0.generate(req)
    }
    fn models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }
    fn has_own_skills(&self) -> bool {
        true
    }
}

#[test]
fn an_agent_with_skills_of_its_own_gets_none() {
    let (mut w, board, provider, id) = with_skill(Arc::default(), &["tidy"], &[DONE]);
    w.pipeline.provider = Arc::new(Own(provider.clone()));
    run_all(&w);
    assert!(!provider.seen.lock().unwrap()[0][0].content.contains("Advice"));
    assert!(notes(&board, id).contains("without the chosen skills"));
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
}

#[test]
fn an_unusable_skill_does_not_cost_a_card_its_conversation() {
    let store = Arc::new(OneSkill { current: Mutex::new("aaaaaaaaaa".into()), ..Default::default() });
    let (w, board, provider, id) = with_skill(store, &[], &[BLOCKED, DONE]);
    run_all(&w);
    let choose = |name: &str| board.choose_skills(id, "human:a".into(), Some(vec![name.into()])).unwrap();
    choose("other");
    answer(&board, id, HumanResponse::FreeText("use blue".into())).unwrap();
    run_all(&w);
    assert_eq!((provider.seen.lock().unwrap().len(), board.get(id).unwrap().state), (1, TaskState::Blocked));
    choose("tidy");
    assert!(board.get(id).unwrap().can_continue);
    board.continue_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    let seen = provider.seen.lock().unwrap();
    assert!(seen[1][0].content.contains("Advice aaaaaaaaaa."));
    assert!(seen[1].iter().any(|m| m.content.contains("use blue")), "{:?}", transcript(&seen[1]));
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
}

const WISH: &str = r#"{"status":"skill","does":"teach the XQ9 format","why":"I would\nguess","search":"xq9 format"}"#;

/// Whether the last thing the model was sent offers it to ask for a skill, by its words.
fn may_ask(provider: &ScriptedProvider, call: usize) -> bool {
    provider.seen.lock().unwrap()[call][0].content.contains(r#""status":"skill""#)
}

#[test]
fn an_agent_asks_once_for_a_skill_and_goes_on_with_it() {
    let store = Arc::new(OneSkill { current: Mutex::new("aaaaaaaaaa".into()), ..Default::default() });
    let (mut w, board, provider) = saving_worker(&[WISH, DONE]);
    w.pipeline.skills = Some(store);
    w.pipeline.may_wish = true;
    let id = new_task(&board, "t");
    board.request_run(id, "human:a".into(), None).unwrap();
    run_all(&w);
    let question = board.get(id).unwrap().question.unwrap();
    let wish = question.wish.clone().unwrap();
    assert_eq!((wish.does.as_str(), wish.why.as_str(), wish.search.as_str()), ("teach the XQ9 format", "I would guess", "xq9 format"));
    assert!(question.can_retry && question.reason.contains("XQ9"));

    board.choose_skills(id, "human:a".into(), Some(vec!["tidy".into()])).unwrap();
    answer(&board, id, HumanResponse::Chose("retry".into())).unwrap();
    run_all(&w);
    assert_eq!(board.get(id).unwrap().state, TaskState::Done);
    assert!(may_ask(&provider, 0) && !may_ask(&provider, 1));
    let sent = provider.seen.lock().unwrap()[1].clone();
    assert!(sent[0].content.contains("Advice aaaaaaaaaa."));
    assert!(sent.last().unwrap().content.contains("You now have what you asked for, in your instructions: tidy."));
}

#[test]
fn without_a_skill_the_agent_goes_on_and_does_not_ask_again() {
    for said in [HumanResponse::Chose("retry".into()), HumanResponse::FreeText("Use your head.".into())] {
        let store = Arc::new(OneSkill::default());
        let (mut w, board, provider) = saving_worker(&[WISH, WISH, DONE]);
        w.pipeline.skills = Some(store);
    w.pipeline.may_wish = true;
        let id = new_task(&board, "t");
        board.request_run(id, "human:a".into(), None).unwrap();
        run_all(&w);
        let words = if matches!(said, HumanResponse::FreeText(_)) { "Use your head." } else { "Go on with the task without one." };
        answer(&board, id, said).unwrap();
        run_all(&w);
        assert!(provider.seen.lock().unwrap()[1].last().unwrap().content.contains(words));
        assert!(!may_ask(&provider, 1));
        // It asks all the same, which is then an ordinary failure.
        let question = board.get(id).unwrap().question.unwrap();
        assert!(question.wish.is_none() && question.reason.contains("may not do here"));
    }
}

#[test]
fn an_agent_may_only_ask_if_nobody_chose_and_the_host_allows_it() {
    for (allowed, kept, chosen) in [(false, true, None), (true, false, None), (true, true, Some(vec![]))] {
        let (mut w, board, provider) = saving_worker(&[DONE]);
        w.pipeline.may_wish = allowed;
        w.pipeline.skills = kept.then(|| Arc::new(OneSkill::default()) as Arc<dyn SkillStore>);
        let id = new_task(&board, "t");
        if chosen.is_some() {
            board.choose_skills(id, "human:a".into(), chosen).unwrap();
        }
        board.request_run(id, "human:a".into(), None).unwrap();
        run_all(&w);
        assert!(!may_ask(&provider, 0));
    }
}

#[test]
fn an_agent_that_is_blocked_is_asked_once_whether_a_skill_would_help() {
    for (replies, wishes) in [(&[BLOCKED, WISH][..], true), (&[BLOCKED, BLOCKED][..], false)] {
        let (mut w, board, provider) = saving_worker(replies);
        w.pipeline.skills = Some(Arc::new(OneSkill::default()));
        w.pipeline.may_wish = true;
        let id = new_task(&board, "t");
        board.request_run(id, "human:a".into(), None).unwrap();
        run_all(&w);
        let question = board.get(id).unwrap().question.unwrap();
        assert_eq!((question.wish.is_some(), question.can_retry), (wishes, true));
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].last().unwrap().content.contains("Why are you blocked?"));
    }
}
