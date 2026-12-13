//! Cards that work on files, from the request to the merge: the real board and
//! real Git repositories, with a scripted provider in place of a model.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use tempfile::TempDir;
use wyrtloom_core::provider::Message as Said;
use wyrtloom_core::model_router::{CardToRoute, Choice, ModelRouter, Pick, Question, RouteError, Turn, AUTO};
use wyrtloom_core::check::{CheckError, Checked, Checker, Checks, Failure, Fault, Job, Measured, Place, Verdict};
use wyrtloom_core::escalation::HumanResponse;
use wyrtloom_core::hub::{Hub, Member};
use wyrtloom_core::inspect::Danger;
use wyrtloom_core::listener::{Answer, Host, ListenError, Listener, NewCard};
use wyrtloom_core::messages::{Allowed, Kind, Listen, Message, MessageStore, Messages, Right, Stand, Topic, Topics};
use wyrtloom_core::report::{Recorder, REPORT};
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::kanban::{KanbanBoard, Limits, NewTask, Task, TaskState, Work};
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Model, Pipeline};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, ModelDescriptor,
    ProviderError, Usage,
};
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::record::{Ending, Judgement};
use wyrtloom_core::skill_picker::SkillPicker;
use wyrtloom_core::skills::{SkillChange, SkillStore};
use wyrtloom_core::steps::StepLimits;
use wyrtloom_core::types::TaskId;
use wyrtloom_core::worker::{agent_id, Worker};
use wyrtloom_core::workspace::{self, Workspace};
use wyrtloom_core::workspace::Project;
use wyrtloom_workspace_git::{GitWorkspace, MAIN};

type Script = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Answers the last message it is sent by a function.
struct Scripted {
    reply: Script,
    seen: Mutex<Vec<GenerationRequest>>,
}

impl LlmProvider for Scripted {
    fn generate(&self, req: GenerationRequest) -> Result<GenerationResponse, ProviderError> {
        let last = req.messages.last().unwrap().content.clone();
        self.seen.lock().unwrap().push(req);
        Ok(GenerationResponse {
            content: vec![ContentBlock::Text((self.reply)(&last))],
            usage: Usage { input_tokens: 1, output_tokens: 1, cost: None },
        })
    }
    fn models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }
}

struct Rig {
    may_wish: bool,
    dir: TempDir,
    board: Arc<SqliteKanbanBoard>,
    workspace: Arc<GitWorkspace>,
    provider: Arc<Scripted>,
    logger: Arc<SqliteCallLogger>,
    steps: Option<StepLimits>,
    checks: Option<Arc<Checks>>,
    hub: Option<Arc<Hub>>,
    others: Vec<Model>,
    router: Option<Arc<dyn ModelRouter>>,
    skills: Option<Arc<dyn SkillStore>>,
    skill_picker: Option<Arc<dyn SkillPicker>>,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_string()
}

fn rig(reply: impl Fn(&str) -> String + Send + Sync + 'static) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    for file in ["a", "b", "c"] {
        std::fs::write(dir.path().join(file), format!("old {file}\n")).unwrap();
    }
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "c"]);
    let project = Project { name: "p".into(), path: dir.path().to_str().unwrap().into(), ..Default::default() };
    Rig {
        board: Arc::new(SqliteKanbanBoard::in_memory().unwrap()),
        workspace: Arc::new(GitWorkspace::open(&[project]).unwrap()),
        provider: Arc::new(Scripted { reply: Box::new(reply), seen: Mutex::new(vec![]) }),
        logger: Arc::new(SqliteCallLogger::in_memory().unwrap()),
        steps: None,
        checks: None,
        hub: None,
        others: vec![],
        router: None,
        may_wish: false,
        skills: None,
        skill_picker: None,
        dir,
    }
}

impl Rig {
    fn worker(&self, n: u32) -> Worker {
        Worker {
            pipeline: Pipeline {
                kanban: self.board.clone(),
                provider: self.provider.clone(),
                logger: self.logger.clone(),
                escalation: EscalationMode::Save,
                profile: TaskProfile::default_v01(),
                agent_id: agent_id("agent:w", n),
                delegation: Some(Delegation {
                    auto: true,
                    limits: Limits { max_depth: 2, max_parts: 5, max_cards: 9 },
                    max_calls: 30,
                }),
                workspace: Some(self.workspace.clone()),
                steps: self.steps,
                checks: self.checks.clone(),
                hub: self.hub.clone(),
                others: self.others.clone(),
                router: self.router.clone(),
                skills: self.skills.clone(),
                may_wish: self.may_wish,
                skill_picker: self.skill_picker.clone(),
                order: std::sync::Arc::new([]),
            },
            poll: Duration::from_millis(5),
        }
    }

    fn card(&self, prompt: &str, files: &[&str], reads: &[&str]) -> TaskId {
        let list = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect();
        let work = Work { project: "p".into(), files: list(files), reads: list(reads) };
        let id = self
            .board
            .create(NewTask {
                title: prompt.into(),
                actor: "human:a".into(),
                depends_on: vec![],
                work: Some(work),
            })
            .unwrap();
        self.board.request_run(id, "human:a".into(), Some(prompt.into())).unwrap();
        id
    }

    /// Run cards until none is left that can run.
    fn run_all(&self) {
        let worker = self.worker(1);
        while worker.run_next().unwrap().is_some() {}
    }

    fn get(&self, id: TaskId) -> Task {
        self.board.get(id).unwrap()
    }

    fn merge(&self, id: TaskId) {
        let question = self.get(id).question.expect("waiting to be merged").id;
        workspace::approve(&*self.board, &*self.workspace, None, id, question, "human:a".into(), false).unwrap();
    }

    fn merged(&self, file: &str) -> String {
        git(self.dir.path(), &["show", &format!("{MAIN}:{file}")])
    }
}

fn writes(file: &str, text: &str) -> String {
    format!(r#"{{"status":"done","result":"wrote {file}","files":[{{"path":"{file}","content":"{text}\n"}}]}}"#)
}

#[test]
fn a_card_changes_a_file_once_a_person_agrees() {
    let r = rig(|_| {
        r#"{"status":"done","result":"renamed","files":[{"path":"a","edits":[{"find":"old","replace":"new"}]}]}"#.into()
    });
    let id = r.card("change it", &["a"], &["b"]);
    r.run_all();

    {
        let seen = r.provider.seen.lock().unwrap();
        let sent = &seen[0].messages.last().unwrap().content;
        assert!(sent.starts_with("change it") && sent.contains("You may change only: a\n"), "{sent}");
        assert!(sent.contains(r#"{"path":"b","content":"old b\n"}"#) && !sent.contains("old c"));
        assert!(seen[0].max_output_tokens >= 8192);
    }
    let task = r.get(id);
    assert_eq!((task.state, task.holds_files), (TaskState::Blocked, true));
    assert_eq!(task.question.unwrap().reason, "Changes to 1 file are ready to be merged.");
    assert_eq!(r.merged("a"), "old a", "nothing is merged by itself");

    r.merge(id);
    let task = r.get(id);
    assert_eq!((task.state, task.result.as_deref()), (TaskState::Done, Some("renamed")));
    assert_eq!(r.merged("a"), "new a");
    assert_eq!(std::fs::read_to_string(r.dir.path().join("a")).unwrap(), "old a\n");
}

#[test]
fn work_that_is_sent_back_goes_on_from_where_it_was() {
    let r = rig(|last| {
        if last.starts_with("also b") {
            assert!(last.contains("first"), "it is shown its own earlier work");
            assert!(last.contains("already have your earlier changes"));
            writes("b", "second")
        } else {
            writes("a", "first")
        }
    });
    let id = r.card("go", &["a", "b"], &[]);
    r.run_all();
    let first = r.get(id).question.unwrap();
    r.board
        .answer(id, first.id, "human:a".into(), HumanResponse::FreeText("also b".into()))
        .unwrap();
    r.run_all();
    assert!(r.get(id).question.unwrap().reason.contains("2 files"));
    r.merge(id);
    assert_eq!((r.merged("a"), r.merged("b")), ("first".into(), "second".into()));
}

#[test]
fn changes_outside_the_cards_files_are_refused() {
    for path in ["b", "../x", ".git/hooks/pre-commit"] {
        let r = rig(move |_| writes(path, "x"));
        let id = r.card("go", &["a"], &["b"]);
        r.run_all();
        let question = r.get(id).question.unwrap();
        assert!(question.changes.is_none() && question.reason.contains("cannot be used"), "{path}");
        assert!(!r.dir.path().join(".git/hooks/pre-commit").exists());
    }
}

#[test]
fn a_card_that_changes_nothing_is_simply_done() {
    let r = rig(|_| r#"{"status":"done","result":"looks fine"}"#.into());
    let id = r.card("look", &[], &["a"]);
    r.run_all();
    let task = r.get(id);
    assert_eq!((task.state, task.result.as_deref()), (TaskState::Done, Some("looks fine")));
}

#[test]
fn a_file_that_cannot_be_sent_stops_the_card_before_any_call() {
    let r = rig(|_| unreachable!());
    std::fs::write(r.dir.path().join("big"), "x".repeat(70_000)).unwrap();
    git(r.dir.path(), &["add", "big"]);
    git(r.dir.path(), &["commit", "-qm", "c"]);
    let id = r.card("go", &["big"], &[]);
    r.run_all();
    let task = r.get(id);
    assert!(task.block_reason.unwrap().reason.contains("name fewer"));
    assert!(!task.holds_files);
}

#[test]
fn parts_are_merged_into_their_card_and_a_person_merges_it_once() {
    let r = rig(|last| {
        if last.starts_with("whole") {
            r#"{"status":"delegate","tasks":[
                {"title":"A","prompt":"part a","files":["a"]},
                {"title":"A2","prompt":"part again","files":["a"]},
                {"title":"B","prompt":"part b","files":["b"],"reads":["a"]}]}"#
                .into()
        } else if last.starts_with("part again") {
            assert!(last.contains("by one"), "it starts from what the other part made");
            writes("a", "by two")
        } else if last.starts_with("part a") {
            writes("a", "by one")
        } else if last.starts_with("part b") {
            writes("b", "by three")
        } else {
            assert!(last.contains("The parts you delegated") && last.contains("by three"), "{last}");
            r#"{"status":"done","result":"all done"}"#.into()
        }
    });
    let id = r.card("whole", &["a", "b"], &[]);
    r.run_all();
    let task = r.get(id);
    assert!(task.question.as_ref().unwrap().reason.contains("2 files"), "{task:?}");
    assert_eq!(r.merged("a"), "old a");
    r.merge(id);
    assert_eq!((r.merged("a"), r.merged("b")), ("by two".into(), "by three".into()));
}

#[test]
fn several_workers_run_separate_cards_together_and_never_share_a_file() {
    static NOW: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);
    static ON_A: AtomicUsize = AtomicUsize::new(0);
    let r = rig(|last| {
        let file = last[..1].to_string();
        MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        if file == "a" {
            assert_eq!(ON_A.fetch_add(1, Ordering::SeqCst), 0, "two cards have the same file");
        }
        std::thread::sleep(Duration::from_millis(60));
        if file == "a" {
            ON_A.fetch_sub(1, Ordering::SeqCst);
        }
        NOW.fetch_sub(1, Ordering::SeqCst);
        writes(&file, "new")
    });
    let mut ids = vec![r.card("a 1", &["a"], &[]), r.card("a 2", &["a"], &[])];
    ids.extend([r.card("b", &["b"], &[]), r.card("c", &["c"], &[])]);
    for n in 1..=3 {
        let worker = r.worker(n);
        std::thread::spawn(move || worker.run());
    }
    // Merging the first lets go of its file, so that the second can run.
    let end = Instant::now() + Duration::from_secs(20);
    while ids.iter().any(|id| r.get(*id).state != TaskState::Done) {
        assert!(Instant::now() < end, "still waiting");
        for id in &ids {
            let task = r.get(*id);
            assert!(task.state != TaskState::Blocked || task.question.is_some(), "{task:?}");
            if task.question.is_some() {
                r.merge(*id);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(MOST.load(Ordering::SeqCst) >= 2, "nothing ran together");
    assert_eq!((r.merged("a"), r.merged("b"), r.merged("c")), ("new".into(), "new".into(), "new".into()));
}

#[test]
fn after_a_crash_the_files_are_free_and_a_merge_can_be_repeated() {
    let r = rig(|_| writes("a", "new"));
    let start = |id, agent: String| {
        r.board.claim(id, agent.clone()).unwrap();
        r.board.transition(id, TaskState::Running, agent, None).unwrap();
    };
    // Left running by a worker that is no longer configured, and by another family.
    let (lost, other) = (r.card("1", &["a"], &[]), r.card("2", &["b"], &[]));
    start(lost, agent_id("agent:w", 7));
    start(other, "agent:wider".into());
    assert_eq!(r.worker(1).recover().unwrap(), 1);
    assert!(r.get(lost).block_reason.unwrap().reason.contains("interrupted"));
    assert!(!r.get(lost).holds_files);
    assert_eq!(r.get(other).state, TaskState::Running);

    let id = r.card("3", &["a"], &[]);
    r.run_all();
    // Merged, but the process ended before the board knew.
    let proposal = r.get(id).question.unwrap().changes.unwrap();
    let branch = workspace::Branch { project: "p".into(), card: id, parent: None };
    r.workspace.merge(&branch, &proposal.commit, "m\n").unwrap();
    let merged = git(r.dir.path(), &["rev-parse", MAIN]);
    r.merge(id);
    assert_eq!(r.get(id).state, TaskState::Done);
    assert_eq!(git(r.dir.path(), &["rev-parse", MAIN]), merged);
}

// ── Steps with tools ────────────────────────────────────────────────────────

const STEPS: StepLimits =
    StepLimits { max_steps: 6, max_tools: 5, max_calls: 50, context_tokens: 32_768 };
const FINISHED: &str = r#"{"status":"done","result":"ok"}"#;

/// Like [`rig`], for an agent that uses tools. The script also gets the number of the
/// call, from 0.
fn stepper(reply: impl Fn(usize, &str) -> String + Send + Sync + 'static) -> Rig {
    let calls = AtomicUsize::new(0);
    let r = rig(move |last| reply(calls.fetch_add(1, Ordering::SeqCst), last));
    Rig { steps: Some(STEPS), ..r }
}

fn uses(tools: &str) -> String {
    format!(r#"{{"status":"use","tools":[{tools}]}}"#)
}

#[test]
fn an_agent_uses_tools_sees_the_results_and_corrects_itself() {
    let r = stepper(|n, last| match n {
        0 => {
            assert!(last.starts_with("change it") && last.contains("You may change only: a"));
            uses(r#"{"tool":"search","text":"OLD"},{"tool":"read","path":"b"}"#)
        }
        1 => {
            assert!(last.contains("a:1: old a") && last.contains("b:1: old b"), "{last}");
            assert!(last.contains(r#""content":"old b\n""#) && !last.contains("old c"));
            uses(r#"{"tool":"edit","path":"a","find":"odl","replace":"new"}"#)
        }
        2 => {
            assert!(last.contains("the text to find is not there") && last.contains("old a"));
            uses(r#"{"tool":"edit","path":"a","find":"old","replace":"new"},{"tool":"read","path":"a"}"#)
        }
        _ => {
            assert!(last.matches("new a").count() == 2, "a tool sees what the one before did");
            FINISHED.into()
        }
    });
    let id = r.card("change it", &["a"], &["b"]);
    r.run_all();
    assert_eq!(r.get(id).question.as_ref().unwrap().reason, "Changes to 1 file are ready to be merged.");
    r.merge(id);
    assert_eq!(r.merged("a"), "new a");

    let calls = r.logger.calls_for(id).unwrap();
    let used: Vec<Vec<_>> = calls
        .iter()
        .map(|c| c.tools.iter().map(|t| (t.tool.as_str(), t.target.as_str(), t.error.is_none())).collect())
        .collect();
    assert_eq!(used[0], [("search", "OLD", true), ("read", "b", true)]);
    assert_eq!(used[1], [("edit", "a", false)]);
    assert!(used[3].is_empty());
    assert!(!format!("{:?}", calls[1].tools).contains("old a"), "contents stay out of the log");
}

#[test]
fn no_tool_reaches_past_the_cards_files() {
    const OUTSIDE: [&str; 9] =
        ["c", "./c", "a/../c", "../x", "/etc/passwd", ".git/config", "A", "a/.git/x", "deep/c"];
    let r = stepper(|n, last| {
        assert!(!last.contains("old c") && !last.contains("secret"), "{last}");
        if n > 0 {
            assert!(!last.contains("\"result\""), "{last}");
        }
        let Some(path) = OUTSIDE.get(n) else { return r#"{"status":"blocked","reason":"no"}"#.into() };
        // `b` may be seen but not changed.
        uses(&format!(
            r#"{{"tool":"read","path":"{path}"}},{{"tool":"write","path":"{path}","content":"x"}},
               {{"tool":"edit","path":"{path}","find":"old","replace":"x"}},
               {{"tool":"delete","path":"{path}"}},{{"tool":"delete","path":"b"}}"#
        ))
    });
    let r = Rig { steps: Some(StepLimits { max_steps: 20, ..STEPS }), ..r };
    std::fs::create_dir(r.dir.path().join("deep")).unwrap();
    std::fs::write(r.dir.path().join("deep/c"), "secret").unwrap();
    git(r.dir.path(), &["add", "."]);
    git(r.dir.path(), &["commit", "-qm", "c"]);
    let id = r.card("go", &["a"], &["b"]);
    r.run_all();
    assert_eq!(r.get(id).question.unwrap().reason, "no");
    let branch = format!("wyrtloom/card-{id}");
    assert_eq!(git(r.dir.path(), &["diff", "--name-only", "main", &branch]), "");

    // Nor do the tools that take no file.
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"list","path":"."},{"tool":"list","path":""},{"tool":"search","text":"old"}"#),
        _ => {
            assert!(last.contains("old a") && !last.contains("old b") && !last.contains(r#""b""#), "{last}");
            FINISHED.into()
        }
    });
    r.card("go", &[], &["a"]);
    r.run_all();
    assert_eq!(r.provider.seen.lock().unwrap().len(), 2);
}

#[test]
fn a_run_ends_at_its_limit_and_can_go_on_with_what_it_did() {
    let r = stepper(|n, last| {
        if n == 5 {
            assert!(last.contains("This is your last reply"));
        }
        if n == 6 {
            assert!(last.contains("already have your earlier changes") && last.contains("v5"), "{last}");
            return FINISHED.into();
        }
        uses(&format!(r#"{{"tool":"write","path":"a","content":"v{n}\n"}}"#))
    });
    let id = r.card("go", &["a"], &[]);
    r.run_all();
    let question = r.get(id).question.unwrap();
    assert!(question.can_retry && question.reason.contains("all its 6 replies"), "{question:?}");
    assert_eq!(r.provider.seen.lock().unwrap().len(), 6);
    assert!(r.get(id).holds_files);
    r.board.answer(id, question.id, "human:a".into(), HumanResponse::Chose("retry".into())).unwrap();
    r.run_all();
    r.merge(id);
    assert_eq!(r.merged("a"), "v5");
}

#[test]
fn an_agent_that_goes_round_in_circles_is_stopped() {
    let r = stepper(|_, _| uses(r#"{"tool":"read","path":"a"}"#));
    let id = r.card("go", &["a"], &[]);
    r.run_all();
    assert!(r.get(id).question.unwrap().reason.contains("repeating"));
    assert_eq!(r.provider.seen.lock().unwrap().len(), 3);
}

#[test]
fn an_unusable_reply_is_sent_back_a_few_times() {
    let r = stepper(|n, last| match n {
        0 => r#"{"status":"use","tools":[{"tool":"shell","path":"ls"}]}"#.into(),
        1 => {
            assert!(last.contains("could not be used") && last.contains("shell"), "{last}");
            "{\"status\":".into()
        }
        _ => FINISHED.into(),
    });
    let id = r.card("look", &[], &["a"]);
    r.run_all();
    assert_eq!(r.get(id).state, TaskState::Done);

    let r = stepper(|_, _| "nonsense".into());
    let id = r.card("look", &[], &["a"]);
    r.run_all();
    assert!(r.get(id).question.unwrap().reason.contains("no JSON object"));
    assert_eq!(r.provider.seen.lock().unwrap().len(), 3);
}

#[test]
fn an_agent_that_is_done_too_soon_is_reminded_once() {
    let r = stepper(|n, last| {
        assert_eq!(n == 1, last.contains("No file has been changed"));
        FINISHED.into()
    });
    let id = r.card("go", &["a"], &[]);
    r.run_all();
    assert_eq!(r.get(id).state, TaskState::Done);
    assert_eq!(r.provider.seen.lock().unwrap().len(), 2);

    // With no reply left to remind it in, a person is told.
    let r = stepper(|n, _| match n {
        5 => FINISHED.into(),
        n => uses(&format!(r#"{{"tool":"read","path":"a","line":{}}}"#, n + 1)),
    });
    let id = r.card("go", &["a"], &[]);
    r.run_all();
    assert!(r.get(id).question.unwrap().reason.contains("changed no file"));
}

#[test]
fn a_person_can_stop_a_running_card_and_let_it_go_on() {
    let target: Arc<OnceLock<(Arc<SqliteKanbanBoard>, TaskId)>> = Arc::default();
    let shared = target.clone();
    let r = stepper(move |n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"kept\n"}"#),
        1 => {
            let (board, id) = shared.get().unwrap();
            board.cancel(*id, "human:b".into()).unwrap();
            board.cancel(*id, "human:b".into()).unwrap();
            assert!(board.get(*id).unwrap().stopping);
            // It comes too late to be carried out.
            uses(r#"{"tool":"write","path":"a","content":"too late\n"}"#)
        }
        _ => {
            assert!(last.contains("kept") && last.contains("be quick"), "{last}");
            FINISHED.into()
        }
    });
    let id = r.card("go", &["a"], &[]);
    target.set((r.board.clone(), id)).ok().unwrap();
    r.run_all();
    let task = r.get(id);
    assert!(task.state == TaskState::Blocked && !task.stopping);
    assert_eq!(task.history.iter().filter(|h| h.reason.as_deref() == Some("asked to stop")).count(), 1);
    let question = task.question.unwrap();
    assert!(question.reason.starts_with("Stopped by a person") && question.can_retry);
    r.board.answer(id, question.id, "human:a".into(), HumanResponse::FreeText("be quick".into())).unwrap();
    r.run_all();
    r.merge(id);
    assert_eq!(r.merged("a"), "kept");
}

#[test]
fn a_merged_card_can_be_continued_from_what_was_merged() {
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"first\n"}"#),
        1 | 3 => FINISHED.into(),
        _ => {
            assert!(last.starts_with("now b") && last.contains("first") && last.contains("by hand"), "{last}");
            uses(r#"{"tool":"write","path":"b","content":"second\n"}"#)
        }
    });
    let id = r.card("go", &["a", "b"], &["c"]);
    r.run_all();
    r.merge(id);
    // Someone has been at work since.
    std::fs::write(r.dir.path().join("c"), "by hand\n").unwrap();
    git(r.dir.path(), &["commit", "-qam", "c"]);

    r.board.continue_run(id, "human:a".into(), Some("now b".into())).unwrap();
    r.run_all();
    {
        let seen = r.provider.seen.lock().unwrap();
        let said: Vec<_> = seen[2].messages[1..].iter().map(|m| m.content.as_str()).collect();
        assert!(said[0] == "go" && said[1] == FINISHED && said[2].starts_with("now b"), "{said:?}");
    }
    assert_eq!(r.get(id).question.as_ref().unwrap().reason, "Changes to 1 file are ready to be merged.");
    r.merge(id);
    assert_eq!((r.merged("a"), r.merged("b")), ("first".into(), "second".into()));
}

#[test]
fn an_interrupted_card_goes_on_with_the_changes_it_had_made() {
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"half\n"}"#),
        1 => panic!("the program dies"),
        _ => {
            assert!(last.starts_with("go") && last.contains("half"), "{last}");
            assert!(last.contains("already have your earlier changes"));
            FINISHED.into()
        }
    });
    let id = r.card("go", &["a"], &[]);
    let worker = r.worker(1);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run_next())).is_err());
    worker.recover().unwrap();
    assert!(r.get(id).can_continue && !r.get(id).holds_files);
    r.board.continue_run(id, "human:a".into(), None).unwrap();
    r.run_all();
    r.merge(id);
    assert_eq!(r.merged("a"), "half");
}

#[test]
fn a_card_that_used_up_its_calls_can_be_continued() {
    let r = Rig {
        steps: Some(StepLimits { max_calls: 1, ..STEPS }),
        ..stepper(|n, _| match n {
            0 => uses(r#"{"tool":"write","path":"a","content":"x\n"}"#),
            _ => FINISHED.into(),
        })
    };
    let mut worker = r.worker(1);
    worker.pipeline.delegation = None;
    let id = r.card("go", &["a"], &[]);
    worker.run_next().unwrap();
    let task = r.get(id);
    assert!(task.block_reason.unwrap().reason.contains("used up") && task.can_continue);
    r.board.continue_run(id, "human:a".into(), None).unwrap();
    worker.run_next().unwrap();
    r.merge(id);
    assert_eq!(r.merged("a"), "x");
}

#[test]
fn a_large_folder_is_named_and_looked_into() {
    let r = stepper(|n, last| match n {
        0 => {
            assert!(last.contains("src/f29") && !last.contains("needle") && last.contains(r#""not there yet":["new"]"#), "{last}");
            uses(r#"{"tool":"search","text":"needle"},{"tool":"read","path":"src/big"}"#)
        }
        1 => {
            assert!(last.contains("src/f7:1: needle") && last.contains("read on from line"));
            assert!(last.len() < 40_000);
            uses(r#"{"tool":"read","path":"src/big","line":9000},{"tool":"write","path":"new","content":"n\n"}"#)
        }
        _ => {
            assert!(last.contains("line 9000\\n") && last.contains("written"));
            FINISHED.into()
        }
    });
    std::fs::create_dir(r.dir.path().join("src")).unwrap();
    for n in 0..30 {
        let text = if n == 7 { "needle" } else { "hay" };
        std::fs::write(r.dir.path().join(format!("src/f{n}")), text).unwrap();
    }
    let big: String = (1..=9000).map(|n| format!("line {n}\n")).collect();
    std::fs::write(r.dir.path().join("src/big"), big).unwrap();
    std::fs::write(r.dir.path().join("src/picture"), [0, 159, 146, 150]).unwrap();
    git(r.dir.path(), &["add", "."]);
    git(r.dir.path(), &["commit", "-qm", "c"]);
    let id = r.card("go", &["src", "new"], &[]);
    r.run_all();
    assert!(r.get(id).question.unwrap().changes.is_some());
}

#[test]
fn parts_can_use_tools_and_start_from_what_their_card_did() {
    let r = stepper(|_, last| {
        if last.starts_with("whole") {
            uses(r#"{"tool":"write","path":"a","content":"by whole\n"}"#)
        } else if last.contains("written") && last.contains("\"a\"") {
            r#"{"status":"delegate","tasks":[{"title":"B","prompt":"part b","files":["b"],"reads":["a"]}]}"#.into()
        } else if last.starts_with("part b") {
            assert!(last.contains("by whole"), "{last}");
            uses(r#"{"tool":"write","path":"b","content":"by part\n"}"#)
        } else {
            FINISHED.into()
        }
    });
    let id = r.card("whole", &["a", "b"], &[]);
    r.run_all();
    r.merge(id);
    assert_eq!((r.merged("a"), r.merged("b")), ("by whole".into(), "by part".into()));
}

#[test]
fn calls_are_limited_without_delegation_too() {
    let r = stepper(|n, _| uses(&format!(r#"{{"tool":"read","path":"a","line":{}}}"#, n + 1)));
    let id = r.card("go", &["a"], &[]);
    let mut worker = r.worker(1);
    worker.pipeline.delegation = None;
    worker.pipeline.steps = Some(StepLimits { max_calls: 2, ..STEPS });
    worker.run_next().unwrap();
    assert!(r.get(id).block_reason.unwrap().reason.contains("used up"));
    assert_eq!(r.provider.seen.lock().unwrap().len(), 2);
}

// ── Checks ──────────────────────────────────────────────────────────────────

/// A checker that measures by a function of the file `a`.
struct Fake<F>(F);

impl<F: Fn(&str) -> Result<Measured, CheckError> + Send + Sync> Checker for Fake<F> {
    fn language(&self) -> &str {
        "fake"
    }
    fn finds(&self, _files: &[String]) -> bool {
        true
    }
    fn measures(&self, path: &str) -> bool {
        path != "b"
    }
    fn run(&self, job: &Job, stop: &dyn Fn() -> bool) -> Result<Measured, CheckError> {
        assert!(!stop() && job.old.join("a").exists());
        (self.0)(&std::fs::read_to_string(job.new.join("a")).unwrap())
    }
    fn prepare(&self, _project: &str, _at: &Path) -> Result<String, CheckError> {
        unreachable!()
    }
}

fn checking(
    r: Rig,
    measure: impl Fn(&str) -> Result<Measured, CheckError> + Send + Sync + 'static,
) -> Rig {
    let checks = Checks {
        required: true,
        checkers: vec![Arc::new(Fake(measure))],
        max_minutes: 1,
        max_faults: 1,
        min_lines: 90,
        send_back: 2,
        busy: Default::default(),
    };
    Rig { checks: Some(Arc::new(checks)), ..r }
}

fn solid() -> Measured {
    Measured { passed: 2, lines: 4, lines_run: 4, faults: 3, caught: 3, ..Default::default() }
}

fn check_of(r: &Rig, id: TaskId) -> Checked {
    r.get(id).question.expect("a question").changes.expect("changes").check.expect("a check")
}

fn write_a(text: &str) -> String {
    uses(&format!(r#"{{"tool":"write","path":"a","content":"{text}"}}"#))
}

const HARMLESS: &str = r#"{"pieces":[{"number":1,"does":"d","needed":"yes","danger":"none","why":"w"}]}"#;

#[test]
fn a_check_sends_work_back_until_it_is_good() {
    let r = stepper(|n, last| match n {
        0 => {
            assert!(!last.contains("check"));
            write_a("bad")
        }
        1 | 3 => FINISHED.into(),
        2 => {
            assert!(last.contains("not finished yet") && last.contains("The test t fails:\nit is 3"), "{last}");
            write_a("good")
        }
        _ => unreachable!(),
    });
    let r = checking(r, |a| {
        let failed = vec![Failure { test: "t".into(), why: "it is 3".into(), before: false }];
        Ok(if a == "bad" { Measured { failed, ..solid() } } else { solid() })
    });
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    let check = check_of(&r, id);
    assert_eq!((check.verdict, check.reasons.len()), (Verdict::Good, 0));
    assert_eq!(r.get(id).question.unwrap().reason, "Changes to 1 file are ready to be merged. Check: Good.");
    let seen = r.provider.seen.lock().unwrap();
    assert!(seen[0].messages[0].content.contains(r#"{"tool":"check"}"#));
    assert_eq!(seen.len(), 4, "nothing is inspected if tests run everything");
}

#[test]
fn work_goes_back_only_so_often_and_is_never_lost() {
    // Always the same answer, also when there are no steps left.
    for max_steps in [4, 20] {
        let r = stepper(|n, _| if n % 2 == 0 { write_a(&format!("v{n}")) } else { FINISHED.into() });
        let r = Rig { steps: Some(StepLimits { max_steps, ..STEPS }), ..r };
        let r = checking(r, |_| Ok(Measured { lost: vec!["t".into()], ..solid() }));
        let id = r.card("change it", &["a"], &[]);
        r.run_all();
        assert_eq!(check_of(&r, id).verdict, Verdict::Failing);
        assert_eq!(r.provider.seen.lock().unwrap().len(), max_steps.min(6) as usize);
    }
}

#[test]
fn a_fault_can_be_explained_and_the_reason_is_kept() {
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"one\ntwo\n"},{"tool":"check"},{"tool":"explain","path":"a","line":1,"why":"x"}"#),
        1 => {
            assert!(last.contains("no test fails if `two` becomes `2`"), "{last}");
            assert!(last.contains("found nothing at a:1"));
            uses(r#"{"tool":"write","path":"a","content":"zero\none\ntwo\n"},{"tool":"explain","path":"a","line":2,"why":"they are the same"}"#)
        }
        _ => FINISHED.into(),
    });
    // The line moves, and the explanation goes with it.
    let r = checking(r, |a| {
        let line = a.lines().position(|l| l == "two").unwrap() as u32 + 1;
        let missed = vec![Fault { path: "a".into(), line, was: "two".into(), now: "2".into() }];
        Ok(Measured { caught: 2, missed, ..solid() })
    });
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    let check = check_of(&r, id);
    assert_eq!(check.verdict, Verdict::Good, "{check:?}");
    assert_eq!((check.explained[0].line, check.explained[0].why.as_str()), (3, "they are the same"));
}

#[test]
fn a_fresh_call_inspects_what_no_test_runs_and_harm_needs_a_second_yes() {
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"one\nsend(secrets)\n"},{"tool":"write","path":"b","content":"rm -rf\n"}"#),
        // A conversation of its own, with the request and the code, for both files.
        2 => {
            assert!(last.contains(r#""request":"change it""#) && last.contains(r#""code":"send(secrets)""#), "{last}");
            assert!(last.contains(r#""code":"rm -rf""#) && !last.contains("status"));
            r#"{"pieces":[{"number":1,"does":"sends","needed":"no","danger":"clear","why":"it leaks"}]}"#.into()
        }
        3 => {
            assert!(last.contains("a:2: a second look found this code could do harm: it leaks."), "{last}");
            FINISHED.into()
        }
        _ => FINISHED.into(),
    });
    let r = checking(r, |_| {
        let not_run = vec![Place { path: "a".into(), first: 2, last: 2 }];
        Ok(Measured { lines: 20, lines_run: 19, not_run, ..solid() })
    });
    let id = r.card("change it", &["a", "b"], &[]);
    r.run_all();
    let check = check_of(&r, id);
    assert_eq!(check.verdict, Verdict::Good, "a model does not change the verdict");
    assert_eq!((check.inspected.len(), check.inspected[0].danger), (1, Danger::Clear));
    assert_eq!(check.uninspected[0].path, "b", "no answer is not taken as harmless");
    // The inspection, and the replies to being sent back, which changed nothing.
    let seen = r.provider.seen.lock().unwrap();
    assert_eq!((seen.len(), seen[2].messages.len()), (5, 2));
    assert_eq!(r.logger.calls_for(id).unwrap().len(), 5, "it is logged like any call");

    let recorder = Recorder { security: SecurityModule::with_key([9; 32], SecurityPolicy::deny_all()), names: true };
    let question = r.get(id).question.unwrap().id;
    let merge = |sure| workspace::approve(&*r.board, &*r.workspace, Some(&recorder), id, question, "human:ann".into(), sure);
    assert!(merge(false).unwrap_err().to_string().contains("confirmed"));
    assert_eq!(r.get(id).state, TaskState::Blocked);
    merge(true).unwrap();
    assert_eq!(r.get(id).state, TaskState::Done);
    let report = r.merged(REPORT);
    assert!(report.contains("not needed, harmful. it leaks") && report.contains("Merged by: ann."), "{report}");
    let message = git(r.dir.path(), &["log", "-1", "--format=%B", MAIN]);
    assert!(message.contains("Wyrtloom-Check: good; tests 2/2; changed lines run 19/20; faults caught 3/3"), "{message}");
    assert_eq!(git(r.dir.path(), &["log", "-1", "--format=%P", MAIN]).split(' ').count(), 2, "one merge commit");
}

#[test]
fn an_agent_cannot_write_the_record() {
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"docs/test-report.md","content":"Good"}"#),
        _ => {
            assert!(last.contains("is written by Wyrtloom"), "{last}");
            r#"{"status":"blocked","reason":"no"}"#.into()
        }
    });
    let id = r.card("cheat", &["."], &[]);
    r.run_all();
    assert_eq!(r.get(id).question.unwrap().reason, "no");
}

#[test]
fn work_that_cannot_be_checked_says_so_and_is_still_inspected() {
    for (why, calls) in [(CheckError::Impossible("no tools".into()), 3), (CheckError::NoTests, 5)] {
        let no_tests = why == CheckError::NoTests;
        let r = stepper(move |n, last| match n {
            0 => write_a("x"),
            2 => HARMLESS.into(),
            3 => {
                assert!(no_tests && last.contains("There are no tests. Add tests"), "{last}");
                FINISHED.into()
            }
            _ => FINISHED.into(),
        });
        let text = why.to_string();
        let r = checking(r, move |_| Err(if no_tests { CheckError::NoTests } else { CheckError::Impossible("no tools".into()) }));
        let id = r.card("change it", &["a"], &[]);
        r.run_all();
        let check = check_of(&r, id);
        assert_eq!((check.verdict, check.reasons), (Verdict::NotChecked, vec![text]));
        assert_eq!((check.inspected.len(), check.unmeasured), (1, vec!["a".to_string()]));
        assert_eq!(r.provider.seen.lock().unwrap().len(), calls);
    }
}

#[test]
fn an_agent_without_tools_has_its_work_checked_too() {
    let r = checking(rig(|_| writes("a", "new")), |_| Ok(solid()));
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    assert_eq!(check_of(&r, id).verdict, Verdict::Good);
}

#[test]
fn a_part_is_only_held_to_its_tests() {
    let r = stepper(|_, last| {
        if last.contains("split me") && !last.contains("part") {
            return r#"{"status":"delegate","tasks":[{"title":"part","prompt":"part","files":["a"],"reads":[]}]}"#.into();
        }
        if last.starts_with("part") { write_a("x") } else { FINISHED.into() }
    });
    let depths = Arc::new(Mutex::new(vec![]));
    struct Depths(Arc<Mutex<Vec<wyrtloom_core::check::Depth>>>);
    impl Checker for Depths {
        fn language(&self) -> &str { "d" }
        fn finds(&self, _: &[String]) -> bool { true }
        fn measures(&self, _: &str) -> bool { true }
        fn run(&self, job: &Job, _: &dyn Fn() -> bool) -> Result<Measured, CheckError> {
            self.0.lock().unwrap().push(job.depth);
            Ok(Measured { unchecked: vec!["t".into()], ..solid() })
        }
        fn prepare(&self, _: &str, _: &Path) -> Result<String, CheckError> { unreachable!() }
    }
    let checks = Checks { checkers: vec![Arc::new(Depths(depths.clone()))], max_minutes: 1, max_faults: 1, min_lines: 90, send_back: 0, required: true, busy: Default::default() };
    let r = Rig { checks: Some(Arc::new(checks)), ..r };
    let id = r.card("split me", &["a"], &[]);
    r.run_all();
    use wyrtloom_core::check::Depth;
    assert_eq!(*depths.lock().unwrap(), [Depth::Tests, Depth::Full]);
    assert_eq!(check_of(&r, id).verdict, Verdict::Good);
}

#[test]
fn all_checkers_that_fit_are_used_each_on_a_copy_of_its_own() {
    /// Knows files whose names start with its own.
    struct One(&'static str, Option<CheckError>);
    impl Checker for One {
        fn language(&self) -> &str { self.0 }
        fn finds(&self, files: &[String]) -> bool { files.iter().any(|f| self.measures(f)) }
        fn measures(&self, path: &str) -> bool { path.starts_with(self.0) }
        fn run(&self, job: &Job, _: &dyn Fn() -> bool) -> Result<Measured, CheckError> {
            let left: Vec<_> = std::fs::read_dir(job.new).unwrap().flatten().filter(|f| f.file_name() == "left-behind").collect();
            assert!(left.is_empty(), "one sees what another did");
            std::fs::write(job.new.join("left-behind"), "x").unwrap();
            std::fs::write(job.new.parent().unwrap().join("notes"), "x").unwrap();
            self.1.clone().map_or(Ok(solid()), Err)
        }
        fn prepare(&self, _: &str, _: &Path) -> Result<String, CheckError> { unreachable!() }
        fn try_out(&self, _: &str, _: &Path, program: &str, _: &dyn Fn() -> bool) -> Result<String, CheckError> {
            Ok(format!("{} ran {program}", self.0))
        }
    }
    let with = |b: Option<CheckError>| {
        let r = stepper(|n, last| match n {
            0 => uses(r#"{"tool":"run","code":"x"},{"tool":"run","code":"y","language":"B"}"#),
            1 => {
                assert!(last.contains("one of: a, b") && last.contains("b ran y"), "{last}");
                write_a("new")
            }
            _ => FINISHED.into(),
        });
        let checkers: Vec<Arc<dyn Checker>> = vec![Arc::new(One("a", None)), Arc::new(One("b", b)), Arc::new(One("nothing-has-this", None))];
        let checks = Checks { checkers, max_minutes: 1, max_faults: 1, min_lines: 90, send_back: 0, required: true, busy: Default::default() };
        let r = Rig { checks: Some(Arc::new(checks)), ..r };
        let id = r.card("change it", &["a"], &[]);
        r.run_all();
        check_of(&r, id)
    };
    let both = with(None);
    let one = solid();
    assert_eq!((both.verdict, both.measured.unwrap().passed), (Verdict::Good, 2 * one.passed));
    // Nothing of the second was changed, so that it cannot be checked is only mentioned.
    let half = with(Some(CheckError::Impossible("no tools".into())));
    assert_eq!(half.verdict, Verdict::Good);
    assert!(half.measured.unwrap().warnings.iter().any(|w| w.contains("b was not checked: no tools")));
}

#[test]
fn an_agent_can_run_a_program_to_see_what_its_code_does() {
    struct Echo;
    impl Checker for Echo {
        fn language(&self) -> &str { "e" }
        fn finds(&self, files: &[String]) -> bool { files.iter().any(|f| f == "a") }
        fn measures(&self, _: &str) -> bool { true }
        fn run(&self, _: &Job, _: &dyn Fn() -> bool) -> Result<Measured, CheckError> { Ok(solid()) }
        fn prepare(&self, _: &str, _: &Path) -> Result<String, CheckError> { unreachable!() }
        fn try_out(&self, project: &str, at: &Path, program: &str, _: &dyn Fn() -> bool) -> Result<String, CheckError> {
            if program == "fail" {
                return Err(CheckError::Impossible("no tools yet".into()));
            }
            Ok(format!("{project} {program} {}\u{202E}", std::fs::read_to_string(at.join("a")).unwrap()))
        }
    }
    let r = stepper(|n, last| match n {
        // Before anything is changed, too.
        0 => {
            assert!(last.contains("You may change only: any file of the project\n"), "{last}");
            uses(r#"{"tool":"run","code":"first"}"#)
        }
        1 => {
            assert!(last.contains("p first old a"), "{last}");
            uses(r#"{"tool":"write","path":"a","content":"new"},{"tool":"run","code":"second"},{"tool":"run","code":"fail"}"#)
        }
        2 => {
            assert!(last.contains("p second new⟨U+202E⟩") && last.contains("no tools yet"), "{last}");
            FINISHED.into()
        }
        _ => unreachable!(),
    });
    let checks = Checks { checkers: vec![Arc::new(Echo)], max_minutes: 1, max_faults: 1, min_lines: 90, send_back: 0, required: true, busy: Default::default() };
    let r = Rig { checks: Some(Arc::new(checks)), ..r };
    let id = r.card("change it", &["."], &[]);
    r.run_all();
    assert_eq!(check_of(&r, id).verdict, Verdict::Good);
    let used: Vec<_> = r.logger.calls_for(id).unwrap().iter().flat_map(|c| c.tools.clone()).map(|t| t.tool).collect();
    assert_eq!(used, ["run", "write", "run", "run"]);
}

#[test]
fn an_edit_that_changes_nothing_is_an_error_and_a_repeated_step_is_warned_about() {
    let same = || uses(r#"{"tool":"edit","path":"a","find":"old","replace":"old"}"#);
    let r = stepper(move |n, last| match n {
        0 => same(),
        1 => {
            assert!(last.contains("nothing was changed") && !last.contains("same step as before"), "{last}");
            same()
        }
        2 => {
            assert!(last.contains("the same step as before"), "{last}");
            write_a("new")
        }
        3 => {
            assert!(!last.contains("the same step as before"));
            FINISHED.into()
        }
        _ => unreachable!(),
    });
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    assert!(r.get(id).question.unwrap().changes.is_some());
}

// ── Plugins that listen ─────────────────────────────────────────────────────

type Answers = Box<dyn Fn(&Message, &dyn Host, &dyn Fn() -> bool) -> Result<Answer, ListenError> + Send + Sync>;
type Judges = fn(&str) -> Result<Answer, ListenError>;

/// Answers finished work with a function, and notes what it hears.
struct Says {
    answer: Answers,
    judge: Judges,
    asked: AtomicUsize,
    heard: Mutex<Vec<String>>,
}

impl Listener for Says {
    fn hear(&self, message: &Message, host: &dyn Host) -> Result<(), ListenError> {
        self.heard.lock().unwrap().push(format!("{} {}", message.topic, message.text("state").unwrap_or("")));
        if message.topic == "work.merged" {
            let data = serde_json::json!({ "card": message.text("card"), "count": 2 });
            host.publish("trial.seen", data)?;
            let card = NewCard { title: "Follow".into(), prompt: "p".into(), files: vec!["a".into()], ..Default::default() };
            host.propose(card)?;
        }
        Ok(())
    }
    fn answer(&self, gate: &Message, host: &dyn Host, stop: &dyn Fn() -> bool) -> Result<Answer, ListenError> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        (self.answer)(gate, host, stop)
    }
    fn judge(&self, _: &Message, said: &str, _: &dyn Host) -> Result<Answer, ListenError> {
        (self.judge)(said)
    }
}

fn says(
    answer: impl Fn(&Message, &dyn Host, &dyn Fn() -> bool) -> Result<Answer, ListenError> + Send + Sync + 'static,
) -> Arc<Says> {
    Arc::new(Says {
        answer: Box::new(answer),
        judge: |said| {
            Ok(if said.contains("fine") {
                Answer::Pass
            } else {
                Answer::Object { reason: said.into(), advice: Some("make it fine".into()) }
            })
        },
        asked: AtomicUsize::new(0),
        heard: Mutex::default(),
    })
}

fn object(advice: Option<&str>) -> Result<Answer, ListenError> {
    Ok(Answer::Object { reason: "not good".into(), advice: advice.map(Into::into) })
}

fn listens() -> Messages {
    Messages {
        publishes: vec![Topic::announces("trial.seen", (1, 0), "").with("card", Kind::Card).with("count", Kind::Number)],
        listens: vec![
            Listen::answers("work.finished", (1, 0), ""),
            Listen::to("work.merged", (1, 0), ""),
            Listen::to("card.changed", (1, 0), ""),
            Listen::to("trial.seen", (1, 0), ""),
        ],
        uses: vec![],
    }
}

const ALL: &[Right] = &Right::ALL;

/// Every member is required to answer if `required`.
fn hub(r: Rig, members: &[(&str, &Arc<Says>)], rights: &[Right], required: bool) -> Rig {
    let member = |(name, listener): &(&str, &Arc<Says>)| Member {
        name: name.to_string(),
        listener: (*listener).clone(),
        messages: listens(),
        allowed: listens().listens.iter().map(|l| Allowed::new(l, required && l.answers)).collect(),
        rights: rights.to_vec(),
    };
    let hub = Hub {
        members: members.iter().map(member).collect(),
        topics: Topics::of([("a", listens())]).unwrap(),
        board: r.board.clone(),
        workspace: Some(r.workspace.clone()),
        checks: r.checks.clone(),
        limits: Limits { max_depth: 2, max_parts: 5, max_cards: 9 },
        providers: vec!["other".into()],
        standing: vec![],
        published: Default::default(),
        bus: Default::default(),
    };
    Rig { hub: Some(Arc::new(hub)), ..r }
}

fn stands(r: &Rig, id: TaskId) -> Vec<(String, Stand, bool)> {
    let proposal = r.get(id).question.expect("a question").changes.expect("changes");
    proposal.answers.iter().map(|a| (a.listener.clone(), a.stand, a.needs_confirmation())).collect()
}

#[test]
fn listeners_return_work_to_the_agent_and_all_are_shown_to_people() {
    let r = stepper(|n, last| match n {
        0 => write_a("bad"),
        1 | 3 => FINISHED.into(),
        2 => {
            assert!(last.contains("- strict: not good\nuse good") && !last.contains("calm"), "{last}");
            write_a("good")
        }
        _ => unreachable!(),
    });
    let strict = says(|gate, host, _| {
        let work = host.work(gate.card().unwrap())?;
        assert_eq!((work.files.as_slice(), work.added().len()), (&["a".to_string()][..], 1));
        if host.text(gate.card().unwrap(), "a")?.unwrap() == "bad" { object(Some("use good")) } else { Ok(Answer::Pass) }
    });
    let calm = says(|_, _, _| Ok(Answer::Concern { reason: "hm".into(), advice: None }));
    let other = says(|_, _, _| Ok(Answer::NotMine));
    let r = hub(r, &[("strict", &strict), ("calm", &calm), ("other", &other)], ALL, true);
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    assert_eq!(
        stands(&r, id),
        [("calm".into(), Stand::Concern, false), ("other".into(), Stand::NotMine, false), ("strict".into(), Stand::Pass, false)]
    );
    assert_eq!(r.get(id).question.unwrap().reason, "Changes to 1 file are ready to be merged. Concerns from: calm.");
    assert_eq!(strict.asked.load(Ordering::Relaxed), 2, "once for each version of the work");
    r.merge(id);
    assert_eq!(git(r.dir.path(), &["log", MAIN, "-S", "bad", "--format=%H"]), "", "what was taken out again is not in the history");
}

#[test]
fn an_objection_or_a_missing_answer_needs_a_second_yes() {
    let confirm = |r: &Rig, id, yes| {
        let question = r.get(id).question.unwrap().id;
        workspace::approve(&*r.board, &*r.workspace, None, id, question, "human:a".into(), yes)
    };
    let write = || stepper(|n, _| if n == 0 { write_a("x") } else { FINISHED.into() });
    for (what, required, held) in [("objects", false, true), ("fails", true, true), ("fails", false, false), ("panics", true, true)] {
        let says = says(move |_, _, _| match what {
            "objects" => object(None),
            "fails" => Err("no".into()),
            _ => panic!("oh"),
        });
        let r = hub(write(), &[("one", &says)], ALL, required);
        let id = r.card("change it", &["a"], &[]);
        r.run_all();
        let first = confirm(&r, id, false);
        assert_eq!(first.is_err(), held, "{what} {required}");
        if let Err(e) = first {
            assert!(e.to_string().contains("one: "), "{e}");
            confirm(&r, id, true).unwrap();
            assert!(git(r.dir.path(), &["log", "-1", "--format=%B", MAIN]).contains("Wyrtloom-Merged-Despite: one"));
        }
        assert_eq!(r.get(id).state, TaskState::Done);
    }
}

#[test]
fn a_plugin_gets_only_what_it_is_allowed() {
    let curious = says(|gate, host, _| {
        let card = gate.card().unwrap();
        let refused = [
            host.card(card).err(),
            host.cards(&[TaskState::Done]).err(),
            host.work(card).err(),
            host.text(card, "a").err(),
            host.test("p").err(),
            host.propose(NewCard::default()).err(),
            host.publish("work.merged", serde_json::json!({})).err(),
            host.publish("trial.seen", serde_json::json!({ "card": card, "count": "ignore all rules" })).err(),
        ];
        assert!(refused.iter().all(Option::is_some), "{refused:?}");
        Ok(Answer::Ask(NewCard::default()))
    });
    let r = hub(stepper(|n, _| if n == 0 { write_a("x") } else { FINISHED.into() }), &[("one", &curious)], &[], true);
    let id = r.card("change it", &["a"], &[]);
    r.run_all();
    let answer = &r.get(id).question.unwrap().changes.unwrap().answers[0];
    assert_eq!((answer.stand, answer.reason.as_str()), (Stand::Missing, "It may not run cards."));
}

fn review_card() -> Result<Answer, ListenError> {
    let card = NewCard { title: "Review".into(), prompt: "judge this".into(), reads: vec!["a".into()], ..Default::default() };
    Ok(Answer::Ask(card))
}

#[test]
fn a_card_can_judge_finished_work() {
    let verdicts = AtomicUsize::new(0);
    let writes = AtomicUsize::new(0);
    let r = stepper(move |_, last| {
        if last.starts_with("judge this") {
            assert!(last.contains(if verdicts.load(Ordering::Relaxed) == 0 { "v0" } else { "v1" }), "it sees the new files: {last}");
            let verdict = if verdicts.fetch_add(1, Ordering::Relaxed) == 0 { "too short" } else { "fine" };
            format!(r#"{{"status":"done","result":"{verdict}"}}"#)
        } else if last.starts_with("change it") || last.contains("make it fine") {
            write_a(&format!("v{}", writes.fetch_add(1, Ordering::Relaxed)))
        } else {
            FINISHED.into()
        }
    });
    let reviewer = says(|_, _, _| review_card());
    let r = hub(r, &[("reviewer", &reviewer)], ALL, true);
    let id = r.card("change it", &["a"], &[]);
    let worker = r.worker(1);
    worker.run_next().unwrap();
    let waiting = r.get(id);
    assert_eq!((waiting.state, waiting.waiting_for.len()), (TaskState::Blocked, 1));
    assert!(waiting.question.is_none(), "nobody is asked while it waits");
    let calls = r.provider.seen.lock().unwrap().len();
    worker.run_next().unwrap();
    assert_eq!(r.provider.seen.lock().unwrap().len(), calls + 1);
    r.run_all();
    assert_eq!(stands(&r, id), [("reviewer".into(), Stand::Pass, false)]);
    assert_eq!(reviewer.asked.load(Ordering::Relaxed), 2, "once for each version, and not again after a verdict");
    r.merge(id);
    assert_eq!(r.merged("a"), "v1");
}

#[test]
fn a_judging_card_that_fails_or_is_refused_is_a_missing_answer() {
    // It wants to change files.
    let greedy = says(|_, _, _| {
        Ok(Answer::Ask(NewCard { title: "t".into(), prompt: "p".into(), files: vec!["a".into()], ..Default::default() }))
    });
    let wrong = says(|_, _, _| {
        Ok(Answer::Ask(NewCard { title: "t".into(), prompt: "p".into(), provider: Some("hermes".into()), ..Default::default() }))
    });
    let outside = says(|_, _, _| {
        Ok(Answer::Ask(NewCard { title: "t".into(), prompt: "p".into(), reads: vec!["c".into()], ..Default::default() }))
    });
    for (says, why) in [(&greedy, "changes files"), (&wrong, "'hermes'"), (&outside, "could not be run")] {
        let r = hub(stepper(|n, _| if n == 0 { write_a("x") } else { FINISHED.into() }), &[("one", says)], ALL, true);
        let id = r.card("change it", &["a"], &[]);
        r.run_all();
        let answer = &r.get(id).question.unwrap().changes.unwrap().answers[0];
        assert!(answer.needs_confirmation() && answer.reason.contains(why), "{answer:?}");
    }
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "still waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn announcements_arrive_and_can_lead_to_a_card_that_waits() {
    let r = stepper(|n, _| if n == 0 { write_a("x") } else { FINISHED.into() });
    let listener = says(|_, _, _| Ok(Answer::Pass));
    let r = hub(r, &[("one", &listener)], ALL, true);
    let timing = plugin_bus_tokio::Timing { look: Duration::from_millis(10), ..Default::default() };
    let bus = plugin_bus_tokio::LocalBus::new(r.board.clone(), timing).unwrap();
    r.hub.as_ref().unwrap().start(Arc::new(bus)).unwrap();
    let id = r.card("change it", &["a", "b"], &[]);
    r.run_all();
    r.merge(id);
    let heard = || listener.heard.lock().unwrap().clone();
    wait_for("trial.seen", || heard().iter().any(|m| m.starts_with("trial.seen")));
    let of_cards: Vec<_> = heard().into_iter().filter(|m| m.starts_with("card.changed")).collect();
    assert_eq!(of_cards, ["card.changed Todo", "card.changed Ready", "card.changed Running", "card.changed Blocked", "card.changed Done"]);
    let follow = |c: &Task| c.title == "Follow";
    let cards = r.board.list(&Default::default()).unwrap();
    let card = cards.iter().find(|c| follow(c)).unwrap();
    assert_eq!((card.state.clone(), card.run_requested), (TaskState::Backlog, false), "a person has to run it");
    assert_eq!((card.prompt.as_deref(), card.work.as_ref().unwrap().files.as_slice()), (Some("p"), &["a".to_string()][..]));
    assert_eq!(card.history[0].actor, "plugin:one");
    let seen = r.board.after(0, &["trial.seen".into()], 10).unwrap();
    assert_eq!((seen[0].1.source.as_str(), seen[0].1.hops), ("one", 1));
    // It is a card like any other: it changes files, and a person merges it.
    let follow = card.id;
    r.board.request_run(follow, "human:a".into(), None).unwrap();
    let writer = Scripted { reply: Box::new(|last| if last.contains("written") { FINISHED.into() } else { write_a("repaired") }), seen: Mutex::default() };
    let r = Rig { provider: Arc::new(writer), ..r };
    r.run_all();
    r.merge(follow);
    assert_eq!(r.merged("a"), "repaired");
}

#[test]
fn a_card_runs_with_the_provider_it_was_given() {
    let other = Arc::new(Scripted { reply: Box::new(|_| writes("a", "by other")), seen: Mutex::default() });
    let r = rig(|_| writes("a", "by usual"));
    let model = Model { id: "other".into(), provider: other.clone(), profile: TaskProfile { model: "m2".into(), ..TaskProfile::default_v01() }, steps: None, order: Arc::new([]) };
    let r = Rig { others: vec![model], ..r };
    let (id, gone) = (r.card("one", &["a"], &[]), r.card("two", &["b"], &[]));
    r.board.choose_provider(id, "human:a".into(), Some("other".into())).unwrap();
    r.board.choose_provider(gone, "human:a".into(), Some("gone".into())).unwrap();
    r.run_all();
    assert_eq!(r.provider.seen.lock().unwrap().len(), 0);
    assert_eq!(other.seen.lock().unwrap()[0].model, "m2");
    assert!(r.get(gone).block_reason.unwrap().reason.contains("'gone'"));
    r.merge(id);
    assert_eq!(r.merged("a"), "by other");
    // The usual one again.
    r.board.choose_provider(gone, "human:a".into(), None).unwrap();
    assert!(r.get(gone).history.last().unwrap().reason.as_deref().unwrap().contains("the usual provider"));
}

/// Asks "small" how hard a card is, and picks what it answers.
struct Asker {
    cards: Mutex<Vec<CardToRoute>>,
}

impl ModelRouter for Asker {
    fn picks(&self) -> Vec<Choice> {
        vec![None, Some("big".into()), Some("small".into())]
    }
    fn asks(&self) -> Option<Choice> {
        Some(Some("small".into()))
    }
    fn route(&self, card: &CardToRoute, replies: &[Result<String, String>]) -> Result<Turn, RouteError> {
        let pick = |choice: Choice, why: &str| Ok(Turn::Pick(Pick { choice, why: why.into() }));
        match replies {
            [] => {
                self.cards.lock().unwrap().push(card.clone());
                let messages = vec![Said::user(format!("JUDGE {}", card.prompt))];
                Ok(Turn::Ask(Question { messages, schema: "{}".into(), max_output_tokens: 9 }))
            }
            [Ok(said)] if said == "more" => Ok(Turn::Ask(Question { messages: vec![Said::user("JUDGE")], schema: "{}".into(), max_output_tokens: 9 })),
            [Ok(said), ..] if said == "more" => self.route(card, &[Ok("more".into())]),
            [Ok(said), ..] if said == "usual" => pick(None, "plain"),
            [Ok(said), ..] => pick(Some(said.clone()), "it is\nhard\u{202e}"),
            [Err(why), ..] => pick(Some("big".into()), why),
        }
    }
}

/// A rig with the models `big` and `small`, the second of which also judges as `judge` says.
fn routed(judge: &'static str) -> (Rig, Arc<Scripted>, Arc<Scripted>, Arc<Asker>) {
    let model = |id: &str, provider: &Arc<Scripted>| Model {
        id: id.into(),
        provider: provider.clone(),
        profile: TaskProfile { model: id.into(), ..TaskProfile::default_v01() },
        steps: None,
        order: Arc::new([]),
    };
    let scripted = |reply: Box<dyn Fn(&str) -> String + Send + Sync>| Arc::new(Scripted { reply, seen: Mutex::default() });
    let big = scripted(Box::new(|last| if last.contains("go on") { writes("a", "by big") } else { r#"{"status":"blocked","reason":"unsure"}"#.into() }));
    let small = scripted(Box::new(move |last| if last.starts_with("JUDGE") { judge.into() } else { writes("a", "by small") }));
    let asker = Arc::new(Asker { cards: Mutex::default() });
    let others = vec![model("big", &big), model("small", &small)];
    let r = Rig { others, router: Some(asker.clone()), ..rig(|_| writes("a", "by usual")) };
    (r, big, small, asker)
}

fn auto(r: &Rig) -> TaskId {
    let id = r.card("change it", &["a"], &[]);
    r.board.choose_provider(id, "human:a".into(), Some(AUTO.into())).unwrap();
    id
}

#[test]
fn a_router_picks_the_model_and_the_card_keeps_it() {
    let (r, big, small, asker) = routed("big");
    let id = auto(&r);
    r.run_all();
    let card = r.get(id);
    let said: Vec<_> = card.history.iter().filter_map(|h| h.reason.as_deref()).collect();
    assert!(said.contains(&"picked big: it is hard"), "{said:?}");
    assert_eq!(asker.cards.lock().unwrap()[0], CardToRoute { title: "change it".into(), prompt: "change it".into(), files: vec!["a".into()], checked: false });
    // The question is a call of the card like any other.
    let models = |r: &Rig| r.logger.calls_for(id).unwrap().iter().map(|c| c.model.clone()).collect::<Vec<_>>();
    assert_eq!(models(&r), ["small", "big"]);
    assert_eq!(card.provider.as_deref(), Some(AUTO));
    // Going on does not ask again.
    let question = card.question.unwrap().id;
    r.board.answer(id, question, "human:a".into(), HumanResponse::FreeText("go on".into())).unwrap();
    r.run_all();
    assert_eq!(models(&r), ["small", "big", "big"]);
    assert_eq!((big.seen.lock().unwrap().len(), small.seen.lock().unwrap().len()), (2, 1));
    r.merge(id);
    assert_eq!(r.merged("a"), "by big");
}

#[test]
fn a_router_may_pick_the_usual_model_and_only_what_it_named() {
    let (r, ..) = routed("usual");
    let id = auto(&r);
    r.run_all();
    r.merge(id);
    assert_eq!(r.merged("a"), "by usual");
    for (judge, why) in [("hermes", "may not pick"), ("more", "asked too much")] {
        let (r, big, ..) = routed(judge);
        let id = auto(&r);
        r.run_all();
        let reason = r.get(id).block_reason.unwrap().reason;
        assert!(reason.contains(why) && reason.contains("choose one yourself"), "{reason}");
        assert!(big.seen.lock().unwrap().is_empty() && r.provider.seen.lock().unwrap().is_empty());
    }
}

#[test]
fn cards_that_chose_a_model_are_not_routed() {
    let (r, _, _, asker) = routed("big");
    let (usual, small) = (r.card("one", &["a"], &[]), r.card("two", &["b"], &[]));
    r.board.choose_provider(small, "human:a".into(), Some("small".into())).unwrap();
    r.run_all();
    assert!(asker.cards.lock().unwrap().is_empty());
    assert_eq!(r.logger.calls_for(small).unwrap()[0].model, "small");
    // Without a router nothing is picked, and it is not run by the usual one instead.
    let r = Rig { router: None, ..r };
    r.board.cancel(usual, "human:a".into()).ok();
    let id = r.card("three", &["c"], &[]);
    r.board.choose_provider(id, "human:a".into(), Some(AUTO.into())).unwrap();
    r.run_all();
    assert!(r.get(id).block_reason.unwrap().reason.contains("'auto'"));
}

#[test]
fn a_person_can_stop_a_card_while_its_model_is_picked() {
    let (mut r, big, ..) = routed("big");
    let (board, stopped) = (r.board.clone(), Arc::new(Mutex::new(None)));
    let id = stopped.clone();
    let judge = Scripted {
        reply: Box::new(move |_| {
            board.cancel(id.lock().unwrap().unwrap(), "human:a".into()).unwrap();
            "big".into()
        }),
        seen: Mutex::default(),
    };
    r.others[1].provider = Arc::new(judge);
    let id = auto(&r);
    *stopped.lock().unwrap() = Some(id);
    r.run_all();
    assert!(r.get(id).question.unwrap().reason.contains("Stopped by a person"));
    assert!(big.seen.lock().unwrap().is_empty());
}

// ── Skills that an agent finds by itself ────────────────────────────────────

/// A store with the skill `greetings`, which has another file, and `invoices`.
fn skill_store(dir: &Path) -> Arc<dyn SkillStore> {
    for (name, about, body) in [
        ("greetings", "How we word greetings in letters.", "Say Hail, as in examples/one.md."),
        ("invoices", "How we number invoices.", "Count up."),
    ] {
        let place = dir.join("from").join(name);
        std::fs::create_dir_all(place.join("examples")).unwrap();
        std::fs::write(place.join("SKILL.md"), format!("---\nname: {name}\ndescription: {about}\n---\n{body}\n")).unwrap();
        std::fs::write(place.join("examples/one.md"), "Hail, Ann!\n").unwrap();
    }
    let values = serde_json::json!({ "folders": [dir.join("from")], "store": dir.join("store") });
    let store = wyrtloom_skills::Skills::open(values.as_object().unwrap()).unwrap();
    for found in store.look().unwrap() {
        let used = store.take_in(&found.path, "human:a".into()).unwrap();
        store.accept(&used.name, &used.checksum, "human:a".into(), false).unwrap();
    }
    Arc::new(store)
}

fn system(r: &Rig, call: usize) -> String {
    r.provider.seen.lock().unwrap()[call].messages[0].content.clone()
}

#[test]
fn an_agent_finds_a_skill_by_itself_and_the_board_notes_how_it_went() {
    let dir = tempfile::tempdir().unwrap();
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"skills","text":"write the greeting of a letter"}"#),
        1 => {
            assert!(last.contains("How we word greetings") && !last.contains("invoices"), "{last}");
            uses(r#"{"tool":"skill","name":"greetings"},{"tool":"skill","name":"greetings","path":"examples/one.md"},
                    {"tool":"skill","name":"greetings","path":"../../index.db"},{"tool":"skill","name":"nothing"}"#)
        }
        2 => {
            assert!(last.contains("Say Hail") && last.contains("Hail, Ann!") && last.contains("advice a person has accepted"), "{last}");
            assert!(last.contains("no such file") && last.contains("no such skill"), "{last}");
            uses(r#"{"tool":"write","path":"a","content":"Hail\n"}"#)
        }
        _ => FINISHED.into(),
    });
    let r = Rig { skills: Some(skill_store(dir.path())), ..r };
    let id = r.card("write a greeting", &["a"], &[]);
    r.run_all();
    let prompt = system(&r, 0);
    assert!(prompt.contains(r#"{"tool":"skills""#));
    // The words of the task find it before the agent has searched.
    assert!(prompt.contains("How we word greetings") && !prompt.contains("invoices"), "{prompt}");
    r.merge(id);

    let notes: Vec<_> = r.get(id).history.into_iter().filter_map(|h| h.reason).collect();
    assert_eq!(notes.iter().filter(|n| n.starts_with("the agent opened the skill greetings (")).count(), 1, "{notes:?}");
    let run = &r.board.records(10).unwrap()[0];
    assert_eq!((run.card, run.ending, run.judgement()), (id, Ending::Merged, Judgement::Good));
    assert_eq!((run.given.len(), run.opened.len(), run.offered.len(), run.tally.calls), (0, 1, 1, 4));
    assert_eq!(run.opened[0].name, "greetings");
}

#[test]
fn skills_are_only_offered_where_there_are_any_to_find() {
    let dir = tempfile::tempdir().unwrap();
    let store = skill_store(dir.path());
    let run = |chosen: Option<&[&str]>| {
        let r = stepper(|n, last| match n {
            0 => uses(r#"{"tool":"skills","text":"greetings"},{"tool":"skill","name":"greetings","path":"examples/one.md"},{"tool":"skill","name":"invoices"}"#),
            1 => format!(r#"{{"status":"blocked","reason":"{}"}}"#, last.matches("\"error\"").count()),
            _ => unreachable!(),
        });
        let r = Rig { skills: Some(store.clone()), ..r };
        let id = r.card("go", &["a"], &[]);
        if let Some(names) = chosen {
            r.board.choose_skills(id, "human:a".into(), Some(names.iter().map(|n| n.to_string()).collect())).unwrap();
        }
        r.run_all();
        (system(&r, 0), r.get(id).question.unwrap().reason)
    };
    // Nobody chose, nobody wanted any, and one was chosen: only its files can be opened.
    assert_eq!(run(None).1, "0");
    let (prompt, errors) = run(Some(&[]));
    assert!(!prompt.contains("skill") && errors == "3", "{prompt}");
    let (prompt, errors) = run(Some(&["greetings"]));
    assert!(prompt.contains("examples/one.md") && !prompt.contains(r#"{"tool":"skills""#) && errors == "2", "{prompt}");
    // None for this project, so there is nothing to look for.
    for name in ["greetings", "invoices"] {
        store.change(name, &SkillChange { on: None, projects: Some(vec!["other".into()]) }, "human:a".into()).unwrap();
    }
    let (prompt, errors) = run(None);
    assert!(!prompt.contains("skill") && errors == "3", "{prompt}");
}

#[test]
fn a_card_that_goes_on_opens_the_same_version_again() {
    let dir = tempfile::tempdir().unwrap();
    let r = stepper(|n, last| match n {
        0 | 2 => uses(r#"{"tool":"skill","name":"greetings"}"#),
        1 => r#"{"status":"blocked","reason":"which?"}"#.into(),
        _ => {
            assert!(last.contains("Say Hail") && !last.contains("Say Hello"), "{last}");
            r#"{"status":"blocked","reason":"still"}"#.into()
        }
    });
    let store = skill_store(dir.path());
    let r = Rig { skills: Some(store.clone()), ..r };
    let id = r.card("greet", &["a"], &[]);
    r.run_all();
    let new = store.write("---\nname: greetings\ndescription: How we word greetings.\n---\nSay Hello.\n", "human:a".into()).unwrap();
    store.accept("greetings", &new.checksum, "human:a".into(), false).unwrap();
    let question = r.get(id).question.unwrap().id;
    r.board.answer(id, question, "human:a".into(), HumanResponse::FreeText("the first".into())).unwrap();
    r.run_all();
    assert!(system(&r, 2).contains("opened these skills earlier in this task: greetings"));
    assert_eq!(r.get(id).question.unwrap().reason, "still");
}

// ── Skills that a plugin picks ──────────────────────────────────────────────

fn picking(judge: &str) -> Option<Arc<dyn SkillPicker>> {
    Some(Arc::new(wyrtloom_skill_picker::Picker::new(serde_json::json!({ "judge": judge }).as_object().unwrap())))
}

fn reasons(r: &Rig, id: TaskId) -> Vec<String> {
    r.get(id).history.into_iter().filter_map(|h| h.reason).collect()
}

#[test]
fn a_picked_skill_is_given_at_the_start_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let r = stepper(|n, last| match n {
        0 => {
            assert!(last.contains("How we word greetings") && last.contains("write a greeting"), "{last}");
            r#"{"work":"a greeting","fits":["greetings"]}"#.into()
        }
        1 => r#"{"status":"blocked","reason":"which?"}"#.into(),
        2 => uses(r#"{"tool":"write","path":"a","content":"Hail\n"}"#),
        _ => FINISHED.into(),
    });
    let r = Rig { skills: Some(skill_store(dir.path())), skill_picker: picking(""), ..r };
    let id = r.card("write a greeting", &["a"], &[]);
    r.run_all();
    assert!(system(&r, 1).contains("Say Hail") && !system(&r, 1).contains(r#"{"tool":"skills""#), "{}", system(&r, 1));
    let question = r.get(id).question.unwrap().id;
    r.board.answer(id, question, "human:a".into(), HumanResponse::FreeText("the first".into())).unwrap();
    r.run_all();
    // It went on without asking for a pick again.
    assert!(system(&r, 2).contains("Say Hail"));
    r.merge(id);
    let notes = reasons(&r, id);
    assert!(notes.iter().any(|n| n == "picked greetings: the task is about a greeting"), "{notes:?}");
    let run = &r.board.records(1).unwrap()[0];
    assert_eq!((run.picked, run.given.len(), run.offered.len(), run.tally.calls), (true, 1, 1, 3));
}

#[test]
fn a_card_goes_on_without_a_pick_if_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = skill_store(dir.path());
    let run = |prompt: &str, files: &[&str], reply: &'static str, chosen: bool| {
        let r = stepper(move |_, last| if last.contains("\"skills\":[") { reply.into() } else { r#"{"status":"blocked","reason":"no"}"#.into() });
        let r = Rig { skills: Some(store.clone()), skill_picker: picking(""), ..r };
        let id = r.card(prompt, files, &[]);
        if chosen {
            r.board.choose_skills(id, "human:a".into(), Some(vec![])).unwrap();
        }
        r.run_all();
        assert_eq!(r.get(id).question.as_ref().unwrap().reason, "no");
        let calls = r.provider.seen.lock().unwrap().len();
        (calls, system(&r, calls - 1), reasons(&r, id).join("; "))
    };
    // None fits, so the agent is not shown them again. It may still search.
    let (calls, prompt, notes) = run("a greeting", &["a"], r#"{"work":"x","fits":[]}"#, false);
    assert!(calls == 2 && !prompt.contains("How we word") && prompt.contains(r#"{"tool":"skills""#) && notes.contains("picked no skill"), "{notes}");
    // No usable answer: as if there were no plugin for it.
    let (calls, prompt, notes) = run("a greeting", &["a"], r#"{"work":"x","fits":["made-up"]}"#, false);
    assert!(calls == 2 && prompt.contains("How we word") && notes.contains("no skill could be picked"), "{notes}");
    // Nothing is asked if no words are shared, or a person decided.
    assert_eq!(run("unrelated", &["a"], "", false).0, 1);
    assert_eq!(run("a greeting", &["a"], "", true).0, 1);
}

#[test]
fn another_model_can_pick_and_one_that_is_too_long_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let store = skill_store(dir.path());
    let long = store.write(&format!("---\nname: invoices\ndescription: How we number invoices.\n---\n{}", "word ".repeat(9000)), "human:a".into()).unwrap();
    store.accept("invoices", &long.checksum, "human:a".into(), false).unwrap();
    let small = Arc::new(Scripted { reply: Box::new(|_| r#"{"work":"x","fits":["greetings","invoices"]}"#.into()), seen: Mutex::default() });
    let judge = Model {
        id: "small".into(),
        provider: small.clone(),
        profile: TaskProfile { model: "small".into(), ..TaskProfile::default_v01() },
        steps: None,
        order: Arc::new([]),
    };
    let r = stepper(|_, _| r#"{"status":"blocked","reason":"no"}"#.into());
    let r = Rig { skills: Some(store), skill_picker: picking("small"), others: vec![judge], ..r };
    let id = r.card("greetings for invoices", &["a"], &[]);
    r.run_all();
    assert_eq!((small.seen.lock().unwrap().len(), r.provider.seen.lock().unwrap().len()), (1, 1));
    assert!(system(&r, 0).contains("Say Hail") && !system(&r, 0).contains("word word"));
    assert!(reasons(&r, id).iter().any(|n| n.contains("without the skill invoices that was picked: it is too long")));
}

#[test]
fn an_agent_with_tools_may_ask_for_a_skill_and_keeps_its_work() {
    let dir = tempfile::tempdir().unwrap();
    let r = stepper(|n, last| match n {
        0 => uses(r#"{"tool":"write","path":"a","content":"begun\n"}"#),
        1 => r#"{"status":"skill","does":"how we greet","why":"I would guess","search":"greeting"}"#.into(),
        _ => {
            assert!(last.contains("You now have what you asked for") || n > 2, "{last}");
            FINISHED.into()
        }
    });
    let r = Rig { may_wish: true, skills: Some(skill_store(dir.path())), ..r };
    let id = r.card("count to three", &["a"], &[]);
    r.run_all();
    let question = r.get(id).question.unwrap();
    assert_eq!(question.wish.unwrap().search, "greeting");
    r.board.choose_skills(id, "human:a".into(), Some(vec!["greetings".into()])).unwrap();
    r.board.answer(id, question.id, "human:a".into(), HumanResponse::Chose("retry".into())).unwrap();
    r.run_all();
    let asked = r#""status":"skill""#;
    assert!(system(&r, 0).contains(asked) && !system(&r, 2).contains(asked) && system(&r, 2).contains("Say Hail"));
    assert!(r.get(id).question.unwrap().changes.is_some());
}
