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
use wyrtloom_core::check::{CheckError, Checked, Checker, Checks, Failure, Fault, Job, Measured, Place, Verdict};
use wyrtloom_core::escalation::HumanResponse;
use wyrtloom_core::inspect::Danger;
use wyrtloom_core::report::{Recorder, REPORT};
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::kanban::{KanbanBoard, Limits, NewTask, Task, TaskState, Work};
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Pipeline};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, ModelDescriptor,
    ProviderError, Usage,
};
use wyrtloom_core::logger::CallLogger;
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
    dir: TempDir,
    board: Arc<SqliteKanbanBoard>,
    workspace: Arc<GitWorkspace>,
    provider: Arc<Scripted>,
    logger: Arc<SqliteCallLogger>,
    steps: Option<StepLimits>,
    checks: Option<Arc<Checks>>,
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
    let project = Project { name: "p".into(), path: dir.path().to_str().unwrap().into(), base: "main".into() };
    Rig {
        board: Arc::new(SqliteKanbanBoard::in_memory().unwrap()),
        workspace: Arc::new(GitWorkspace::open(&[project]).unwrap()),
        provider: Arc::new(Scripted { reply: Box::new(reply), seen: Mutex::new(vec![]) }),
        logger: Arc::new(SqliteCallLogger::in_memory().unwrap()),
        steps: None,
        checks: None,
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
    let checks = Checks { checkers: vec![Arc::new(Depths(depths.clone()))], max_minutes: 1, max_faults: 1, min_lines: 90, send_back: 0, busy: Default::default() };
    let r = Rig { checks: Some(Arc::new(checks)), ..r };
    let id = r.card("split me", &["a"], &[]);
    r.run_all();
    use wyrtloom_core::check::Depth;
    assert_eq!(*depths.lock().unwrap(), [Depth::Tests, Depth::Full]);
    assert_eq!(check_of(&r, id).verdict, Verdict::Good);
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
    let checks = Checks { checkers: vec![Arc::new(Echo)], max_minutes: 1, max_faults: 1, min_lines: 90, send_back: 0, busy: Default::default() };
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
