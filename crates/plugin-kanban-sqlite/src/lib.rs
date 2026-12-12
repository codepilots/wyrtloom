/// SQLite Kanban storage plugin.
///
/// Security hardening (see CHANGELOG.md):
///   005 – transition() and block() use BEGIN IMMEDIATE transactions to
///         eliminate the TOCTOU race between the state read and write.
///   010 – open() validates and canonicalizes the path to prevent traversal.
///   011 – Unknown state strings and bad timestamps return Storage errors
///         instead of silently substituting defaults.
///   022 – Raw rusqlite error strings are mapped to opaque categories before
///         being wrapped in KanbanError::Storage.
use rusqlite::{params, Connection, OptionalExtension};
use std::sync::{Mutex, MutexGuard};
use uuid::Uuid;
use wyrtloom_core::escalation::HumanResponse;
use wyrtloom_core::kanban::{
    is_legal_transition, BlockReason, BlockedBy, Checkpoint, KanbanBoard, KanbanError, NewTask,
    Question, StateChange, Task, TaskQuery, TaskState,
};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::{ActorId, TaskId, Timestamp};

pub struct SqliteKanbanBoard {
    conn: Mutex<Connection>,
}

impl SqliteKanbanBoard {
    /// Open or create a SQLite database at `path`.
    /// `path` must not contain ".." components and must be absolute or
    /// relative to the current directory — no traversal is permitted.
    pub fn open(path: &str) -> Result<Self, rusqlite::Error> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            validate_db_path(path).map_err(|e| {
                rusqlite::Error::InvalidPath(std::path::PathBuf::from(e))
            })?;
            Connection::open(path)?
        };
        let board = Self { conn: Mutex::new(conn) };
        board.init_schema()?;
        Ok(board)
    }

    pub fn in_memory() -> Result<Self, rusqlite::Error> {
        Self::open(":memory:")
    }

    fn init_schema(&self) -> Result<(), rusqlite::Error> {
        // A poisoned lock during init surfaces as a corruption-style failure;
        // `unwrap_or_else` recovers the guard so init can still proceed (no other
        // thread is mutating the connection during construction).
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id           TEXT PRIMARY KEY,
                title        TEXT NOT NULL,
                state        TEXT NOT NULL,
                actor        TEXT,
                depends_on   TEXT NOT NULL DEFAULT '[]',
                block_reason TEXT,
                created_at   TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS history (
                id        INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id   TEXT NOT NULL,
                from_state TEXT NOT NULL,
                to_state   TEXT NOT NULL,
                actor      TEXT NOT NULL,
                at         TEXT NOT NULL,
                reason     TEXT
            );",
        )?;
        // Columns added after the first release, for boards created before them.
        for column in ["prompt", "result", "run_requested_at", "question", "checkpoint"] {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = ?1)",
                params![column],
                |row| row.get(0),
            )?;
            if !exists {
                conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {column} TEXT"), [])?;
            }
        }
        Ok(())
    }

    /// Run `f` in one BEGIN IMMEDIATE transaction, so that no other writer can
    /// interleave between its reads and writes (finding 005).
    fn in_transaction<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, KanbanError>,
    ) -> Result<T, KanbanError> {
        let conn = self.lock()?;
        conn.execute("BEGIN IMMEDIATE", [])
            .map_err(|e| KanbanError::Storage(format!("begin tx (code {})", sqlite_code(&e))))?;
        let result = f(&conn).and_then(|value| {
            conn.execute("COMMIT", [])
                .map_err(|e| KanbanError::Storage(format!("commit (code {})", sqlite_code(&e))))?;
            Ok(value)
        });
        if result.is_err() {
            let _ = conn.execute("ROLLBACK", []);
        }
        result
    }

    /// Acquire the connection lock, mapping a poisoned mutex to a Storage error
    /// (finding 030) so one panicking thread cannot DoS the whole board.
    fn lock(&self) -> Result<MutexGuard<'_, Connection>, KanbanError> {
        self.conn
            .lock()
            .map_err(|_| KanbanError::Storage("lock poisoned".into()))
    }

    fn state_from_str(s: &str) -> Option<TaskState> {
        match s {
            "Backlog"  => Some(TaskState::Backlog),
            "Todo"     => Some(TaskState::Todo),
            "Ready"    => Some(TaskState::Ready),
            "Running"  => Some(TaskState::Running),
            "Blocked"  => Some(TaskState::Blocked),
            "Done"     => Some(TaskState::Done),
            "Archived" => Some(TaskState::Archived),
            _          => None,
        }
    }
}



impl KanbanBoard for SqliteKanbanBoard {
    fn create(&self, task: NewTask) -> Result<TaskId, KanbanError> {
        let id = Uuid::new_v4();
        let conn = self.lock()?;
        let depends_json =
            serde_json::to_string(&task.depends_on).map_err(|_| KanbanError::Storage("serialisation failed".into()))?;
        conn.execute(
            "INSERT INTO tasks (id, title, state, actor, depends_on, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id.to_string(),
                task.title,
                "Backlog",
                task.actor,
                depends_json,
                Timestamp::now().0.to_rfc3339(),
            ],
        )
        .map_err(|e| KanbanError::Storage(format!("insert failed (code {})", sqlite_code(&e))))?;
        Ok(id)
    }

    fn transition(
        &self,
        id: TaskId,
        to: TaskState,
        actor: ActorId,
        reason: Option<String>,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| transition_inner(conn, id, to, actor, reason))
    }

    fn claim(&self, id: TaskId, worker: ActorId) -> Result<(), KanbanError> {
        let conn = self.lock()?;
        // Atomic conditional update — already correct in v0.1.
        let rows = conn
            .execute(
                "UPDATE tasks SET actor = ?1 WHERE id = ?2 AND actor IS NULL AND state = 'Ready'",
                params![worker, id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("claim failed (code {})", sqlite_code(&e))))?;
        if rows == 0 {
            return Err(KanbanError::AlreadyClaimed);
        }
        Ok(())
    }

    fn get(&self, id: TaskId) -> Result<Task, KanbanError> {
        let conn = self.lock()?;
        get_inner(&conn, id)
    }

    fn list(&self, query: &TaskQuery) -> Result<Vec<Task>, KanbanError> {
        let conn = self.lock()?;
        // Gather candidate ids in a stable order, then decode each through the
        // integrity-checked `get_inner` (so malformed rows surface as errors and
        // the decoding logic never drifts from `get`).
        let ids: Vec<TaskId> = {
            let mut stmt = conn
                .prepare("SELECT id FROM tasks ORDER BY created_at, id")
                .map_err(|e| KanbanError::Storage(format!("list prepare (code {})", sqlite_code(&e))))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| KanbanError::Storage(format!("list query (code {})", sqlite_code(&e))))?;
            let mut ids = Vec::new();
            for r in rows {
                let s = r.map_err(|e| KanbanError::Storage(format!("row read (code {})", sqlite_code(&e))))?;
                let id = Uuid::parse_str(&s)
                    .map_err(|_| KanbanError::Storage("integrity error: malformed task id".into()))?;
                ids.push(id);
            }
            ids
        };

        let mut out = Vec::new();
        for id in ids {
            let task = get_inner(&conn, id)?;
            if let Some(states) = &query.states {
                if !states.contains(&task.state) {
                    continue;
                }
            }
            if let Some(actor) = &query.actor {
                if task.actor.as_deref() != Some(actor.as_str()) {
                    continue;
                }
            }
            out.push(task);
            if let Some(limit) = query.limit {
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    fn block(
        &self,
        id: TaskId,
        actor: ActorId,
        reason: BlockReason,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| block_inner(conn, id, actor, reason))
    }

    fn request_run(
        &self,
        id: TaskId,
        actor: ActorId,
        prompt: Option<String>,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let path: &[TaskState] = match get_inner(conn, id)?.state {
                TaskState::Backlog | TaskState::Blocked => &[TaskState::Todo, TaskState::Ready],
                TaskState::Todo => &[TaskState::Ready],
                TaskState::Ready => &[],
                from => return Err(KanbanError::IllegalTransition { from, to: TaskState::Ready }),
            };
            for state in path {
                let reason = Some("run requested".to_string());
                transition_inner(conn, id, state.clone(), actor.clone(), reason)?;
            }
            // A repeated request keeps its place in the queue.
            conn.execute(
                "UPDATE tasks SET prompt = ?1, result = NULL, question = NULL, checkpoint = NULL,
                        run_requested_at = COALESCE(run_requested_at, ?2)
                 WHERE id = ?3",
                params![prompt, Timestamp::now().0.to_rfc3339(), id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("run request (code {})", sqlite_code(&e))))?;
            Ok(())
        })
    }

    fn next_run(&self) -> Result<Option<Task>, KanbanError> {
        let conn = self.lock()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks
                 WHERE run_requested_at IS NOT NULL AND state = 'Ready' AND actor IS NULL
                 ORDER BY run_requested_at, rowid LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| KanbanError::Storage(format!("next run (code {})", sqlite_code(&e))))?;
        id.map(|s| {
            let id = Uuid::parse_str(&s)
                .map_err(|_| KanbanError::Storage("integrity error: malformed task id".into()))?;
            get_inner(&conn, id)
        })
        .transpose()
    }

    fn complete(
        &self,
        id: TaskId,
        actor: ActorId,
        note: String,
        result: String,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            transition_inner(conn, id, TaskState::Done, actor, Some(note))?;
            conn.execute(
                "UPDATE tasks SET result = ?1 WHERE id = ?2",
                params![result, id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("result (code {})", sqlite_code(&e))))?;
            Ok(())
        })
    }

    fn ask(
        &self,
        id: TaskId,
        actor: ActorId,
        question: Question,
        checkpoint: Checkpoint,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            block_inner(conn, id, actor, question.block_reason())?;
            conn.execute(
                "UPDATE tasks SET question = ?1, checkpoint = ?2 WHERE id = ?3",
                params![to_json(&question)?, to_json(&checkpoint)?, id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("question (code {})", sqlite_code(&e))))?;
            Ok(())
        })
    }

    fn answer(
        &self,
        id: TaskId,
        question: Uuid,
        actor: ActorId,
        answer: HumanResponse,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let open = get_inner(conn, id)?.question.filter(|q| q.id == question);
            open.ok_or(KanbanError::QuestionClosed)?.check(&answer)?;
            let storage =
                |e: rusqlite::Error| KanbanError::Storage(format!("answer (code {})", sqlite_code(&e)));

            let guidance = match answer {
                HumanResponse::Stop => {
                    let reason = BlockReason {
                        reason: "stopped by human".into(),
                        blocked_by: BlockedBy::Human(actor.clone()),
                    };
                    conn.execute(
                        "UPDATE tasks SET block_reason = ?1, question = NULL, checkpoint = NULL
                         WHERE id = ?2",
                        params![to_json(&reason)?, id.to_string()],
                    )
                    .map_err(storage)?;
                    let blocked = TaskState::Blocked;
                    return record(conn, id, &blocked, &blocked, actor, Some(reason.reason));
                }
                HumanResponse::Chose(choice) if choice == "skip" => {
                    let note = "skipped by human".to_string();
                    transition_inner(conn, id, TaskState::Done, actor, Some(note.clone()))?;
                    conn.execute(
                        "UPDATE tasks SET result = ?1 WHERE id = ?2",
                        params![note, id.to_string()],
                    )
                    .map_err(storage)?;
                    return Ok(());
                }
                HumanResponse::FreeText(text) => Some(text),
                HumanResponse::Chose(_) => None,
            };

            // Moving the task drops the conversation, so take it out and put it back.
            let mut checkpoint = checkpoint_inner(conn, id)?.ok_or(KanbanError::QuestionClosed)?;
            let note = match &guidance {
                Some(text) => {
                    checkpoint.add_guidance(text);
                    format!("answered: {}", text.trim())
                }
                None => "answered: retry".into(),
            };
            transition_inner(conn, id, TaskState::Todo, actor.clone(), Some(note))?;
            transition_inner(conn, id, TaskState::Ready, actor, Some("run resumed".into()))?;
            conn.execute(
                "UPDATE tasks SET checkpoint = ?1, run_requested_at = ?2 WHERE id = ?3",
                params![to_json(&checkpoint)?, Timestamp::now().0.to_rfc3339(), id.to_string()],
            )
            .map_err(storage)?;
            Ok(())
        })
    }

    fn checkpoint(&self, id: TaskId) -> Result<Option<Checkpoint>, KanbanError> {
        checkpoint_inner(&*self.lock()?, id)
    }
}

fn to_json(value: &impl serde::Serialize) -> Result<String, KanbanError> {
    serde_json::to_string(value).map_err(|_| KanbanError::Storage("serialisation failed".into()))
}

fn checkpoint_inner(conn: &Connection, id: TaskId) -> Result<Option<Checkpoint>, KanbanError> {
    let json: Option<String> = conn
        .query_row("SELECT checkpoint FROM tasks WHERE id = ?1", params![id.to_string()], |r| r.get(0))
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => KanbanError::NotFound(id),
            e => KanbanError::Storage(format!("checkpoint (code {})", sqlite_code(&e))),
        })?;
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| KanbanError::Storage("integrity error: malformed checkpoint".into()))
}

/// Append to the task's history.
fn record(
    conn: &Connection,
    id: TaskId,
    from: &TaskState,
    to: &TaskState,
    actor: ActorId,
    reason: Option<String>,
) -> Result<(), KanbanError> {
    conn.execute(
        "INSERT INTO history (task_id, from_state, to_state, actor, at, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id.to_string(),
            format!("{from:?}"),
            format!("{to:?}"),
            actor,
            Timestamp::now().0.to_rfc3339(),
            reason,
        ],
    )
    .map_err(|e| KanbanError::Storage(format!("history insert (code {})", sqlite_code(&e))))?;
    Ok(())
}

fn transition_inner(
    conn: &Connection,
    id: TaskId,
    to: TaskState,
    actor: ActorId,
    reason: Option<String>,
) -> Result<(), KanbanError> {
    let task = get_inner(conn, id)?;

    if !is_legal_transition(&task.state, &to) {
        return Err(KanbanError::IllegalTransition { from: task.state, to });
    }

    // todo→ready: all dependencies must be done.
    if to == TaskState::Ready && !task.depends_on.is_empty() {
        for dep_id in &task.depends_on {
            let dep = get_inner(conn, *dep_id)?;
            if dep.state != TaskState::Done {
                return Err(KanbanError::DependenciesNotDone);
            }
        }
    }

    conn.execute(
        // Any move ends a pending run request and whatever the task was blocked on.
        "UPDATE tasks SET state = ?1, actor = NULL, block_reason = NULL, run_requested_at = NULL,
                          question = NULL, checkpoint = NULL
         WHERE id = ?2",
        params![format!("{:?}", to), id.to_string()],
    )
    .map_err(|e| KanbanError::Storage(format!("update failed (code {})", sqlite_code(&e))))?;

    record(conn, id, &task.state, &to, actor, reason)
}

fn block_inner(
    conn: &Connection,
    id: TaskId,
    actor: ActorId,
    reason: BlockReason,
) -> Result<(), KanbanError> {
    let task = get_inner(conn, id)?;
    if !is_legal_transition(&task.state, &TaskState::Blocked) {
        return Err(KanbanError::IllegalTransition {
            from: task.state,
            to: TaskState::Blocked,
        });
    }
    let reason_json = serde_json::to_string(&reason)
        .map_err(|_| KanbanError::Storage("serialisation failed".into()))?;
    conn.execute(
        "UPDATE tasks SET state = 'Blocked', block_reason = ?1 WHERE id = ?2",
        params![reason_json, id.to_string()],
    )
    .map_err(|e| KanbanError::Storage(format!("block update (code {})", sqlite_code(&e))))?;
    record(conn, id, &task.state, &TaskState::Blocked, actor, Some(reason.reason))
}

fn get_inner(conn: &Connection, id: TaskId) -> Result<Task, KanbanError> {
    #[allow(clippy::type_complexity)]
    let (
        title, state_str, actor, depends_json, block_json, created_at_str, prompt, result,
        run_requested, question_json,
    ): (
        String, String, Option<String>, String, Option<String>, String, Option<String>,
        Option<String>, bool, Option<String>,
    ) = conn
        .query_row(
            "SELECT title, state, actor, depends_on, block_reason, created_at, prompt, result,
                    run_requested_at IS NOT NULL, question
             FROM tasks WHERE id = ?1",
            params![id.to_string()],
            |row| {
                Ok((
                    row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?,
                    row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?,
                ))
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => KanbanError::NotFound(id),
            other => KanbanError::Storage(format!("query failed (code {})", sqlite_code(&other))),
        })?;

    // 011 — unknown state is an integrity error, not silently mapped to Backlog.
    let state = SqliteKanbanBoard::state_from_str(&state_str)
        .ok_or_else(|| KanbanError::Storage(format!("integrity error: unknown state '{}'", state_str)))?;

    let depends_on: Vec<TaskId> = serde_json::from_str(&depends_json)
        .map_err(|_| KanbanError::Storage("integrity error: malformed depends_on".into()))?;

    let block_reason: Option<BlockReason> = block_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| KanbanError::Storage("integrity error: malformed block_reason".into()))?;

    let question: Option<Question> = question_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| KanbanError::Storage("integrity error: malformed question".into()))?;

    let mut stmt = conn
        .prepare(
            "SELECT from_state, to_state, actor, at, reason
             FROM history WHERE task_id = ?1 ORDER BY id",
        )
        .map_err(|e| KanbanError::Storage(format!("prepare failed (code {})", sqlite_code(&e))))?;

    let rows = stmt
        .query_map(params![id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|e| KanbanError::Storage(format!("history query (code {})", sqlite_code(&e))))?;

    let mut history = vec![];
    for row in rows {
        let (from_s, to_s, actor, at_s, reason) =
            row.map_err(|e| KanbanError::Storage(format!("row read (code {})", sqlite_code(&e))))?;

        // 011 — unknown state is an integrity error.
        let from = SqliteKanbanBoard::state_from_str(&from_s)
            .ok_or_else(|| KanbanError::Storage(format!("integrity error: unknown from_state '{}'", from_s)))?;
        let to = SqliteKanbanBoard::state_from_str(&to_s)
            .ok_or_else(|| KanbanError::Storage(format!("integrity error: unknown to_state '{}'", to_s)))?;

        // 011 — invalid timestamp is an integrity error, not silently now().
        let at = chrono::DateTime::parse_from_rfc3339(&at_s)
            .map(|dt| Timestamp(dt.with_timezone(&chrono::Utc)))
            .map_err(|_| KanbanError::Storage(format!("integrity error: malformed timestamp '{}'", at_s)))?;

        history.push(StateChange { from, to, actor, at, reason });
    }

    // 011 — invalid created_at is an integrity error.
    let created_at = chrono::DateTime::parse_from_rfc3339(&created_at_str)
        .map(|dt| Timestamp(dt.with_timezone(&chrono::Utc)))
        .map_err(|_| KanbanError::Storage(format!("integrity error: malformed created_at '{}'", created_at_str)))?;

    Ok(Task {
        id, title, state, actor, depends_on, block_reason, history, created_at, prompt, result,
        run_requested, question,
    })
}

fn sqlite_code(e: &rusqlite::Error) -> i32 {
    match e {
        rusqlite::Error::SqliteFailure(err, _) => err.extended_code,
        _ => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wyrtloom_core::kanban::{BlockedBy, KanbanError};

    fn board() -> SqliteKanbanBoard {
        SqliteKanbanBoard::in_memory().unwrap()
    }

    fn new_task(title: &str) -> NewTask {
        NewTask { title: title.into(), actor: "human:test".into(), depends_on: vec![] }
    }

    #[test]
    fn create_and_retrieve_task() {
        let b = board();
        let id = b.create(new_task("hello")).unwrap();
        let task = b.get(id).unwrap();
        assert_eq!(task.title, "hello");
        assert_eq!(task.state, TaskState::Backlog);
    }

    #[test]
    fn legal_transition_succeeds() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.transition(id, TaskState::Todo, "agent:x".into(), None).unwrap();
        assert_eq!(b.get(id).unwrap().state, TaskState::Todo);
    }

    #[test]
    fn illegal_transition_is_rejected() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        let err = b.transition(id, TaskState::Running, "agent:x".into(), None).unwrap_err();
        assert!(matches!(err, KanbanError::IllegalTransition { .. }));
    }

    #[test]
    fn claim_is_atomic() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.transition(id, TaskState::Todo, "agent:x".into(), None).unwrap();
        b.transition(id, TaskState::Ready, "agent:x".into(), None).unwrap();
        b.claim(id, "agent:x".into()).unwrap();
        let err = b.claim(id, "agent:y".into()).unwrap_err();
        assert!(matches!(err, KanbanError::AlreadyClaimed));
    }

    #[test]
    fn history_is_append_only_audit() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.transition(id, TaskState::Todo, "human:alice".into(), Some("init".into())).unwrap();
        let task = b.get(id).unwrap();
        assert_eq!(task.history.len(), 1);
        assert_eq!(task.history[0].actor, "human:alice");
    }

    #[test]
    fn block_records_reason() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.transition(id, TaskState::Todo, "a".into(), None).unwrap();
        b.transition(id, TaskState::Ready, "a".into(), None).unwrap();
        b.claim(id, "agent:w".into()).unwrap();
        b.transition(id, TaskState::Running, "agent:w".into(), None).unwrap();
        b.block(
            id,
            "agent:w".into(),
            BlockReason {
                reason: "need human input".into(),
                blocked_by: BlockedBy::Human("human:alice".into()),
            },
        )
        .unwrap();
        let task = b.get(id).unwrap();
        assert_eq!(task.state, TaskState::Blocked);
        assert!(task.block_reason.is_some());
    }

    #[test]
    fn not_found_returns_typed_error() {
        let b = board();
        let err = b.get(Uuid::new_v4()).unwrap_err();
        assert!(matches!(err, KanbanError::NotFound(_)));
    }

    #[test]
    fn todo_to_ready_blocked_by_unfinished_dependency() {
        let b = board();
        let dep_id = b.create(new_task("dep")).unwrap();
        let task_id = b
            .create(NewTask {
                title: "main".into(),
                actor: "h".into(),
                depends_on: vec![dep_id],
            })
            .unwrap();
        b.transition(task_id, TaskState::Todo, "a".into(), None).unwrap();
        let err = b
            .transition(task_id, TaskState::Ready, "a".into(), None)
            .unwrap_err();
        assert!(matches!(err, KanbanError::DependenciesNotDone));
    }

    // read-through-trait: list() enumerates with filters (contract v0.2.0)
    #[test]
    fn list_returns_all_tasks_with_history() {
        let b = board();
        let a = b.create(new_task("a")).unwrap();
        let _c = b.create(new_task("c")).unwrap();
        b.transition(a, TaskState::Todo, "human:alice".into(), None).unwrap();

        let all = b.list(&TaskQuery::default()).unwrap();
        assert_eq!(all.len(), 2);
        // The task we moved carries its decoded history.
        let moved = all.iter().find(|t| t.id == a).unwrap();
        assert_eq!(moved.state, TaskState::Todo);
        assert_eq!(moved.history.len(), 1);
    }

    #[test]
    fn list_filters_by_state_actor_and_limit() {
        let b = board();
        let a = b.create(new_task("a")).unwrap();
        let b2 = b.create(new_task("b")).unwrap();
        let _c = b.create(new_task("c")).unwrap();
        b.transition(a, TaskState::Todo, "x".into(), None).unwrap();
        b.transition(b2, TaskState::Todo, "x".into(), None).unwrap();

        // state filter
        let todos = b
            .list(&TaskQuery { states: Some(vec![TaskState::Todo]), ..Default::default() })
            .unwrap();
        assert_eq!(todos.len(), 2);
        let backlog = b
            .list(&TaskQuery { states: Some(vec![TaskState::Backlog]), ..Default::default() })
            .unwrap();
        assert_eq!(backlog.len(), 1);

        // actor filter (transition clears actor, so claim one to assign)
        b.transition(a, TaskState::Ready, "x".into(), None).unwrap();
        b.claim(a, "agent:w".into()).unwrap();
        let mine = b
            .list(&TaskQuery { actor: Some("agent:w".into()), ..Default::default() })
            .unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, a);

        // limit
        let limited = b.list(&TaskQuery { limit: Some(2), ..Default::default() }).unwrap();
        assert_eq!(limited.len(), 2);
    }

    // 010 — path traversal is rejected
    #[test]
    fn path_with_parent_traversal_is_rejected() {
        let result = SqliteKanbanBoard::open("../etc/sensitive.db");
        assert!(result.is_err());
    }

    // 005 — TOCTOU: transactions protect state consistency
    #[test]
    fn transition_inside_transaction_keeps_state_consistent() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.transition(id, TaskState::Todo, "a".into(), None).unwrap();
        b.transition(id, TaskState::Ready, "a".into(), None).unwrap();
        // State is Ready; only Running is legal from here.
        let err = b.transition(id, TaskState::Done, "a".into(), None).unwrap_err();
        assert!(matches!(err, KanbanError::IllegalTransition { .. }));
        // After the illegal transition is rolled back, state is still Ready.
        assert_eq!(b.get(id).unwrap().state, TaskState::Ready);
    }

    // ── Run requests and results (contract 0.3.0) ─────────────────────────────

    fn run_to(b: &SqliteKanbanBoard, id: TaskId, states: &[TaskState]) {
        for s in states {
            b.transition(id, s.clone(), "a".into(), None).unwrap();
        }
    }

    #[test]
    fn request_run_queues_from_every_startable_state() {
        use TaskState::*;
        for path in [vec![], vec![Todo], vec![Todo, Ready], vec![Todo, Ready, Running, Blocked]] {
            let b = board();
            let id = b.create(new_task("t")).unwrap();
            run_to(&b, id, &path);
            b.request_run(id, "human:x".into(), Some("do it".into())).unwrap();
            let t = b.next_run().unwrap().expect("queued");
            assert_eq!((t.id, t.state, t.run_requested), (id, Ready, true), "{path:?}");
            assert_eq!(t.prompt.as_deref(), Some("do it"));
        }
    }

    #[test]
    fn request_run_is_refused_for_running_and_finished_tasks() {
        use TaskState::*;
        for path in [vec![Todo, Ready, Running], vec![Todo, Ready, Running, Done]] {
            let b = board();
            let id = b.create(new_task("t")).unwrap();
            run_to(&b, id, &path);
            assert!(matches!(
                b.request_run(id, "x".into(), None),
                Err(KanbanError::IllegalTransition { .. })
            ));
            assert!(b.next_run().unwrap().is_none());
        }
    }

    #[test]
    fn request_run_with_unfinished_dependencies_changes_nothing() {
        let b = board();
        let dep = b.create(new_task("dep")).unwrap();
        let id = b
            .create(NewTask { title: "t".into(), actor: "a".into(), depends_on: vec![dep] })
            .unwrap();
        assert!(matches!(
            b.request_run(id, "x".into(), Some("p".into())),
            Err(KanbanError::DependenciesNotDone)
        ));
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.prompt, t.history.len()), (TaskState::Backlog, None, 0));
    }

    #[test]
    fn only_requested_unclaimed_tasks_are_next_and_oldest_first() {
        let b = board();
        let merely_ready = b.create(new_task("ready")).unwrap();
        run_to(&b, merely_ready, &[TaskState::Todo, TaskState::Ready]);
        assert!(b.next_run().unwrap().is_none(), "Ready alone is not a request");

        let first = b.create(new_task("first")).unwrap();
        let second = b.create(new_task("second")).unwrap();
        b.request_run(first, "x".into(), None).unwrap();
        b.request_run(second, "x".into(), None).unwrap();
        b.request_run(first, "x".into(), Some("again".into())).unwrap();
        assert_eq!(b.next_run().unwrap().unwrap().id, first, "asking again keeps the place");
        b.claim(first, "someone".into()).unwrap();
        assert_eq!(b.next_run().unwrap().unwrap().id, second);
    }

    #[test]
    fn leaving_ready_ends_the_request() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.request_run(id, "x".into(), None).unwrap();
        run_to(&b, id, &[TaskState::Backlog, TaskState::Todo, TaskState::Ready]);
        assert!(b.next_run().unwrap().is_none());
    }

    #[test]
    fn complete_stores_the_result_and_a_new_request_clears_the_old_outcome() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        assert!(b.complete(id, "a".into(), "completed".into(), "4".into()).is_err());
        assert!(b.get(id).unwrap().result.is_none(), "a refused completion keeps no result");

        run_to(&b, id, &[TaskState::Todo, TaskState::Ready, TaskState::Running]);
        let reason = BlockReason { reason: "stuck".into(), blocked_by: BlockedBy::Human("h".into()) };
        b.block(id, "a".into(), reason).unwrap();
        b.request_run(id, "x".into(), None).unwrap();
        assert!(b.get(id).unwrap().block_reason.is_none());
        run_to(&b, id, &[TaskState::Running]);
        b.complete(id, "a".into(), "completed".into(), "4".into()).unwrap();
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.result.as_deref()), (TaskState::Done, Some("4")));
    }

    #[test]
    fn a_board_from_an_older_release_is_upgraded_in_place() {
        let path = std::env::temp_dir().join(format!("wyrtloom-old-{}.db", Uuid::new_v4()));
        let id = Uuid::new_v4();
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE tasks (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, state TEXT NOT NULL, actor TEXT,
                    depends_on TEXT NOT NULL DEFAULT '[]', block_reason TEXT,
                    created_at TEXT NOT NULL);
                 INSERT INTO tasks (id, title, state, created_at)
                 VALUES ('{id}', 'old', 'Todo', '2026-11-15T17:17:00+00:00');"
            ))
            .unwrap();
        for _ in 0..2 {
            let b = SqliteKanbanBoard::open(path.to_str().unwrap()).unwrap();
            let t = b.get(id).unwrap();
            assert_eq!((t.title.as_str(), t.prompt, t.run_requested), ("old", None, false));
        }
        let b = SqliteKanbanBoard::open(path.to_str().unwrap()).unwrap();
        b.request_run(id, "x".into(), None).unwrap();
        assert_eq!(b.next_run().unwrap().unwrap().id, id);
        std::fs::remove_file(&path).unwrap();
    }

    // ── Questions and answers (contract 0.4.0) ────────────────────────────────

    /// A task blocked on a question, after one call.
    fn asked(b: &SqliteKanbanBoard, can_retry: bool) -> (TaskId, Uuid) {
        let id = b.create(new_task("t")).unwrap();
        run_to(b, id, &[TaskState::Todo, TaskState::Ready, TaskState::Running]);
        let question = Question {
            id: Uuid::new_v4(),
            reason: "which base?".into(),
            can_retry,
            asked_at: Timestamp::now(),
        };
        let qid = question.id;
        let run = Checkpoint { reply: Some("REPLY".into()), attempts: 1, ..Checkpoint::new("p") };
        b.ask(id, "agent".into(), question, run).unwrap();
        (id, qid)
    }

    #[test]
    fn guidance_queues_the_task_with_its_conversation() {
        let b = board();
        let (id, q) = asked(&b, true);
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.question.unwrap().id), (TaskState::Blocked, q));
        assert!(b.next_run().unwrap().is_none(), "a question must not run by itself");

        b.answer(id, q, "human:x".into(), HumanResponse::FreeText(" ten ".into())).unwrap();
        let t = b.next_run().unwrap().expect("queued");
        assert!(t.question.is_none() && t.block_reason.is_none());
        let note = t.history.iter().find(|h| h.to == TaskState::Todo && h.from == TaskState::Blocked);
        let note = note.unwrap();
        assert_eq!((note.actor.as_str(), note.reason.as_deref()), ("human:x", Some("answered: ten")));
        let run = b.checkpoint(id).unwrap().unwrap();
        let turns: Vec<_> = run.turns.iter().map(|m| m.content.as_str()).collect();
        assert_eq!((turns, run.attempts), (vec!["p", "REPLY", "ten"], 1));
    }

    #[test]
    fn retry_resends_the_same_turns() {
        let b = board();
        let (id, q) = asked(&b, true);
        b.answer(id, q, "x".into(), HumanResponse::Chose("retry".into())).unwrap();
        assert_eq!(b.checkpoint(id).unwrap().unwrap().turns.len(), 1);
        assert!(b.get(id).unwrap().run_requested);
    }

    #[test]
    fn skip_finishes_and_stop_stays_blocked() {
        let b = board();
        let (id, q) = asked(&b, false);
        b.answer(id, q, "x".into(), HumanResponse::Chose("skip".into())).unwrap();
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.result.as_deref()), (TaskState::Done, Some("skipped by human")));

        let (id, q) = asked(&b, false);
        b.answer(id, q, "human:x".into(), HumanResponse::Stop).unwrap();
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.run_requested), (TaskState::Blocked, false));
        assert!(t.question.is_none() && b.checkpoint(id).unwrap().is_none());
        assert_eq!(t.block_reason.unwrap().reason, "stopped by human");
        assert_eq!(t.history.last().unwrap().actor, "human:x");
    }

    #[test]
    fn refused_answers_change_nothing() {
        let b = board();
        let (id, q) = asked(&b, false);
        let answer = |q, a| b.answer(id, q, "x".into(), a);
        let text = |s: &str| HumanResponse::FreeText(s.into());
        let long = "x".repeat(wyrtloom_core::kanban::MAX_ANSWER_BYTES + 1);
        assert!(matches!(answer(Uuid::new_v4(), HumanResponse::Stop), Err(KanbanError::QuestionClosed)));
        assert!(matches!(answer(q, text("more")), Err(KanbanError::NoRetriesLeft)));
        assert!(matches!(
            answer(q, HumanResponse::Chose("retry".into())),
            Err(KanbanError::NoRetriesLeft)
        ));
        for bad in [text("  "), text(&long), HumanResponse::Chose("rm".into())] {
            assert!(matches!(answer(q, bad), Err(KanbanError::InvalidAnswer(_))));
        }
        let t = b.get(id).unwrap();
        assert_eq!((t.question.unwrap().id, t.history.len()), (q, 4));

        answer(q, HumanResponse::Stop).unwrap();
        assert!(matches!(answer(q, HumanResponse::Stop), Err(KanbanError::QuestionClosed)));
    }

    #[test]
    fn a_fresh_request_or_a_move_drops_the_conversation() {
        let b = board();
        let (id, q) = asked(&b, true);
        b.request_run(id, "x".into(), None).unwrap();
        assert!(b.get(id).unwrap().question.is_none() && b.checkpoint(id).unwrap().is_none());

        let (id, _) = asked(&b, true);
        b.transition(id, TaskState::Todo, "x".into(), None).unwrap();
        assert!(b.get(id).unwrap().question.is_none() && b.checkpoint(id).unwrap().is_none());
        assert!(b.answer(id, q, "x".into(), HumanResponse::Stop).is_err());

        // Also when the task was answered and is already waiting in Ready.
        let (id, q) = asked(&b, true);
        b.answer(id, q, "x".into(), HumanResponse::Chose("retry".into())).unwrap();
        b.request_run(id, "x".into(), Some("new".into())).unwrap();
        assert!(b.checkpoint(id).unwrap().is_none());
    }

    #[test]
    fn a_damaged_checkpoint_is_an_error_not_a_fresh_run() {
        let b = board();
        let (id, _) = asked(&b, true);
        b.conn.lock().unwrap().execute("UPDATE tasks SET checkpoint = '{'", []).unwrap();
        assert!(matches!(b.checkpoint(id), Err(KanbanError::Storage(_))));
    }
}
