//! Cards that work on files, from the request to the merge: the real board and
//! real Git repositories, with a scripted provider in place of a model.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use tempfile::TempDir;
use wyrtloom_core::escalation::HumanResponse;
use wyrtloom_core::kanban::{KanbanBoard, Limits, NewTask, Task, TaskState, Work};
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Pipeline};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::provider::{
    ContentBlock, GenerationRequest, GenerationResponse, LlmProvider, ModelDescriptor,
    ProviderError, Usage,
};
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
        dir,
    }
}

impl Rig {
    fn worker(&self, n: u32) -> Worker {
        Worker {
            pipeline: Pipeline {
                kanban: self.board.clone(),
                provider: self.provider.clone(),
                logger: Arc::new(SqliteCallLogger::in_memory().unwrap()),
                escalation: EscalationMode::Save,
                profile: TaskProfile::default_v01(),
                agent_id: agent_id("agent:w", n),
                delegation: Some(Delegation {
                    auto: true,
                    limits: Limits { max_depth: 2, max_parts: 5, max_cards: 9 },
                    max_calls: 30,
                }),
                workspace: Some(self.workspace.clone()),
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
        workspace::approve(&*self.board, &*self.workspace, id, question, "human:a".into()).unwrap();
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
