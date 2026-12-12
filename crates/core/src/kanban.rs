use crate::types::{ActorId, TaskId, Timestamp};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Backlog,
    Todo,
    Ready,
    Running,
    Blocked,
    Done,
    Archived,
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockReason {
    pub reason: String,
    pub blocked_by: BlockedBy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BlockedBy {
    Human(ActorId),
    Dependency(TaskId),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateChange {
    pub from: TaskState,
    pub to: TaskState,
    pub actor: ActorId,
    pub at: Timestamp,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub state: TaskState,
    pub actor: Option<ActorId>,
    pub depends_on: Vec<TaskId>,
    pub block_reason: Option<BlockReason>,
    pub history: Vec<StateChange>,
    pub created_at: Timestamp,
    /// What the agent was last asked, if a run was requested with a prompt.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The agent's answer, once a run has completed.
    #[serde(default)]
    pub result: Option<String>,
    /// Whether a requested run is waiting for the worker.
    #[serde(default)]
    pub run_requested: bool,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub title: String,
    pub actor: ActorId,
    pub depends_on: Vec<TaskId>,
}

/// Read-side filter for enumerating tasks without coupling callers to a
/// particular storage backend.  `Default` selects every task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskQuery {
    /// If `Some`, only tasks whose state is in this set are returned.
    pub states: Option<Vec<TaskState>>,
    /// If `Some`, only tasks currently assigned to this actor are returned.
    pub actor: Option<ActorId>,
    /// If `Some`, at most this many tasks are returned.
    pub limit: Option<usize>,
}

#[derive(Error, Debug)]
pub enum KanbanError {
    #[error("illegal transition from {from:?} to {to:?}")]
    IllegalTransition { from: TaskState, to: TaskState },
    #[error("task dependencies are not all done")]
    DependenciesNotDone,
    #[error("task is already claimed by another worker")]
    AlreadyClaimed,
    #[error("a block reason is required for this transition")]
    BlockReasonRequired,
    #[error("task not found: {0}")]
    NotFound(TaskId),
    #[error("storage error: {0}")]
    Storage(String),
}

/// Legal transitions (from, to).
pub fn is_legal_transition(from: &TaskState, to: &TaskState) -> bool {
    matches!(
        (from, to),
        (TaskState::Backlog,  TaskState::Todo)
        | (TaskState::Todo,   TaskState::Ready)
        | (TaskState::Todo,   TaskState::Backlog)
        | (TaskState::Ready,  TaskState::Running)
        | (TaskState::Ready,  TaskState::Backlog)
        | (TaskState::Running, TaskState::Done)
        | (TaskState::Running, TaskState::Blocked)
        | (TaskState::Running, TaskState::Todo)
        | (TaskState::Blocked, TaskState::Running)
        | (TaskState::Blocked, TaskState::Todo)
        | (TaskState::Blocked, TaskState::Done)
        | (TaskState::Done,   TaskState::Archived)
    )
}

/// Interface contract — storage implementations must satisfy this.
pub trait KanbanBoard: Send + Sync {
    fn create(&self, task: NewTask) -> Result<TaskId, KanbanError>;
    fn transition(
        &self,
        id: TaskId,
        to: TaskState,
        actor: ActorId,
        reason: Option<String>,
    ) -> Result<(), KanbanError>;
    fn claim(&self, id: TaskId, worker: ActorId) -> Result<(), KanbanError>;
    fn get(&self, id: TaskId) -> Result<Task, KanbanError>;
    fn block(
        &self,
        id: TaskId,
        actor: ActorId,
        reason: BlockReason,
    ) -> Result<(), KanbanError>;

    /// Enumerate tasks matching `query` (added in contract v0.2.0).
    ///
    /// Defaulted so existing implementations remain source-compatible; a board
    /// that cannot enumerate returns `Storage(...)` rather than silently empty.
    /// Storage backends that can list (e.g. the SQLite plugin) override this.
    fn list(&self, query: &TaskQuery) -> Result<Vec<Task>, KanbanError> {
        let _ = query;
        Err(KanbanError::Storage(
            "enumeration not supported by this board".into(),
        ))
    }

    /// Ask for a task to be run (added in contract v0.3.0).
    ///
    /// Atomically moves a `Backlog`, `Todo`, `Ready` or `Blocked` task to `Ready`
    /// by legal transitions, replaces its prompt, drops any earlier result and
    /// marks it for [`next_run`](Self::next_run). Any other state, or unfinished
    /// dependencies, refuse the request and change nothing. The request lapses
    /// when the task leaves `Ready`.
    fn request_run(
        &self,
        id: TaskId,
        actor: ActorId,
        prompt: Option<String>,
    ) -> Result<(), KanbanError> {
        let _ = (id, actor, prompt);
        Err(KanbanError::Storage("run requests not supported by this board".into()))
    }

    /// The oldest requested task that is `Ready` and unclaimed (v0.3.0). This does
    /// not consume the request; claiming and starting the task does.
    fn next_run(&self) -> Result<Option<Task>, KanbanError> {
        Err(KanbanError::Storage("run requests not supported by this board".into()))
    }

    /// Move a task to `Done` and keep the agent's answer, atomically (v0.3.0).
    ///
    /// The default only makes the transition, so boards that cannot store a result
    /// still work.
    fn complete(
        &self,
        id: TaskId,
        actor: ActorId,
        note: String,
        result: String,
    ) -> Result<(), KanbanError> {
        let _ = result;
        self.transition(id, TaskState::Done, actor, Some(note))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_legal(from: TaskState, to: TaskState, expect: bool) {
        assert_eq!(
            is_legal_transition(&from, &to),
            expect,
            "transition {:?} → {:?} expected legal={}",
            from, to, expect
        );
    }

    #[test]
    fn legal_transitions_pass() {
        check_legal(TaskState::Backlog,  TaskState::Todo,     true);
        check_legal(TaskState::Todo,     TaskState::Ready,    true);
        check_legal(TaskState::Ready,    TaskState::Running,  true);
        check_legal(TaskState::Running,  TaskState::Done,     true);
        check_legal(TaskState::Running,  TaskState::Blocked,  true);
        check_legal(TaskState::Blocked,  TaskState::Running,  true);
        check_legal(TaskState::Done,     TaskState::Archived, true);
    }

    #[test]
    fn illegal_transitions_fail() {
        check_legal(TaskState::Backlog, TaskState::Running,  false);
        check_legal(TaskState::Done,    TaskState::Running,  false);
        check_legal(TaskState::Done,    TaskState::Todo,     false);
        check_legal(TaskState::Archived, TaskState::Todo,   false);
    }

    #[test]
    fn task_state_display() {
        assert_eq!(TaskState::Running.to_string(), "Running");
    }

    #[test]
    fn default_list_reports_unsupported() {
        struct Dummy;
        impl KanbanBoard for Dummy {
            fn create(&self, _: NewTask) -> Result<TaskId, KanbanError> { unimplemented!() }
            fn transition(&self, _: TaskId, _: TaskState, _: ActorId, _: Option<String>)
                -> Result<(), KanbanError> { unimplemented!() }
            fn claim(&self, _: TaskId, _: ActorId) -> Result<(), KanbanError> { unimplemented!() }
            fn get(&self, _: TaskId) -> Result<Task, KanbanError> { unimplemented!() }
            fn block(&self, _: TaskId, _: ActorId, _: BlockReason)
                -> Result<(), KanbanError> { unimplemented!() }
        }
        // The default implementation reports unsupported rather than empty.
        assert!(matches!(Dummy.list(&TaskQuery::default()), Err(KanbanError::Storage(_))));
        assert!(TaskQuery::default().states.is_none());
    }
}
