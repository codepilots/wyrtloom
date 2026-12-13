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
    check_guidance, is_legal_transition, BlockReason, BlockedBy, Checkpoint, KanbanBoard, KanbanError, Limits, NewTask,
    Part, PartResult, Plan, Question, StateChange, Task, TaskQuery, TaskState, Work,
};
use wyrtloom_core::record::{Ending, RunRecord};
use wyrtloom_core::messages::{Message, MessageStore, Saved};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::{ActorId, TaskId, Timestamp};
use wyrtloom_core::workspace::{covers, overlap};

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
            );
            -- A card a person started, with everything split from it.
            CREATE TABLE IF NOT EXISTS trees (
                id    TEXT PRIMARY KEY,
                calls INTEGER NOT NULL DEFAULT 0,
                cards INTEGER NOT NULL DEFAULT 0
            );
            -- What plugins are told. `seq` only grows, also after deletions.
            CREATE TABLE IF NOT EXISTS messages (
                seq   INTEGER PRIMARY KEY AUTOINCREMENT,
                topic TEXT NOT NULL,
                at    TEXT NOT NULL,
                json  TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS messages_by_topic ON messages (topic, seq);
            CREATE TABLE IF NOT EXISTS positions (
                listener TEXT PRIMARY KEY,
                seq      INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS answers (
                card     TEXT NOT NULL,
                commit_id TEXT NOT NULL,
                listener TEXT NOT NULL,
                json     TEXT NOT NULL,
                PRIMARY KEY (card, commit_id, listener)
            );
            -- So that a message which comes twice does not make two cards.
            CREATE TABLE IF NOT EXISTS follow_ups (
                key  TEXT PRIMARY KEY,
                card TEXT NOT NULL,
                at   TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS runs (
                n      INTEGER PRIMARY KEY AUTOINCREMENT,
                card   TEXT NOT NULL,
                record TEXT NOT NULL
            );",
        )?;
        // Columns added after the first release, for boards created before them.
        for (column, kind) in [
            ("prompt", "TEXT"),
            ("result", "TEXT"),
            ("run_requested_at", "TEXT"),
            ("question", "TEXT"),
            ("checkpoint", "TEXT"),
            // Who asked for a run once the dependencies are done.
            ("run_when_ready", "TEXT"),
            ("parent", "TEXT"),
            ("depth", "INTEGER NOT NULL DEFAULT 0"),
            ("tree", "TEXT"),
            // The split this card is a part of, and the one it waits for.
            ("split", "TEXT"),
            ("waiting_split", "TEXT"),
            // The project files it works on, and whether it holds them.
            ("work", "TEXT"),
            ("locked", "INTEGER NOT NULL DEFAULT 0"),
            // Whether a person wants its run to end.
            ("stopping", "INTEGER NOT NULL DEFAULT 0"),
            // The last conversation. Moves clear `checkpoint`, but not this.
            ("kept", "TEXT"),
            ("provider", "TEXT"),
            // A JSON list of names. Null if nobody has chosen.
            ("skills", "TEXT"),
        ] {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = ?1)",
                params![column],
                |row| row.get(0),
            )?;
            if !exists {
                conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {column} {kind}"), [])?;
                if column == "kept" {
                    conn.execute("UPDATE tasks SET kept = checkpoint", [])?;
                }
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
        let work = task.work.map(Work::normalized).transpose().map_err(KanbanError::InvalidWork)?;
        let conn = self.lock()?;
        let depends_json =
            serde_json::to_string(&task.depends_on).map_err(|_| KanbanError::Storage("serialisation failed".into()))?;
        conn.execute(
            "INSERT INTO tasks (id, title, state, actor, depends_on, created_at, work)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id.to_string(),
                task.title,
                "Backlog",
                task.actor,
                depends_json,
                Timestamp::now().0.to_rfc3339(),
                work.as_ref().map(to_json).transpose()?,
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
        self.in_transaction(|conn| {
            let done = to == TaskState::Done;
            transition_inner(conn, id, to, actor, reason)?;
            if done {
                after_done(conn, id)?;
            }
            Ok(())
        })
    }

    fn claim(&self, id: TaskId, worker: ActorId) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            // One statement decides who gets the card, and one transaction the files.
            let claimed = exec(
                conn,
                "UPDATE tasks SET actor = ?1, locked = work IS NOT NULL
                 WHERE id = ?2 AND actor IS NULL AND state = 'Ready'",
                params![worker, id.to_string()],
            )?;
            if claimed == 0 {
                return Err(KanbanError::AlreadyClaimed);
            }
            match work_of(conn, id)? {
                Some(work) => match holder(conn, id, &work)? {
                    Some(other) => Err(KanbanError::FilesHeld(other)),
                    None => Ok(()),
                },
                None => Ok(()),
            }
        })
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
        self.in_transaction(|conn| request_run_inner(conn, id, actor, prompt, "run requested"))
    }

    fn run_when_ready(
        &self,
        id: TaskId,
        actor: ActorId,
        prompt: Option<String>,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let task = get_inner(conn, id)?;
            if dependencies_done(conn, &task)? {
                return request_run_inner(conn, id, actor, prompt, "run requested");
            }
            if !matches!(task.state, TaskState::Backlog | TaskState::Todo) {
                return Err(KanbanError::IllegalTransition { from: task.state, to: TaskState::Ready });
            }
            exec(
                conn,
                "UPDATE tasks SET run_when_ready = ?1, prompt = ?2 WHERE id = ?3",
                params![actor, prompt, id.to_string()],
            )?;
            let note = "to run when its dependencies are done".to_string();
            record(conn, id, &task.state, &task.state, actor, Some(note))
        })
    }

    fn depth(&self, id: TaskId) -> Result<Option<u32>, KanbanError> {
        Ok(Some(links(&*self.lock()?, id)?.depth))
    }

    fn delegate(
        &self,
        id: TaskId,
        actor: ActorId,
        plan: Plan,
        checkpoint: Checkpoint,
    ) -> Result<Vec<TaskId>, KanbanError> {
        self.in_transaction(|conn| {
            let from = get_inner(conn, id)?.state;
            if from != TaskState::Running {
                return Err(KanbanError::IllegalTransition { from, to: TaskState::Blocked });
            }
            save_checkpoint(conn, id, &checkpoint)?;
            split(conn, id, &from, actor, &plan)
        })
    }

    fn charge_call(&self, id: TaskId, limit: u32) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let tree = ensure_tree(conn, id)?;
            let charged = exec(
                conn,
                "UPDATE trees SET calls = calls + 1 WHERE id = ?1 AND calls < ?2",
                params![tree, limit],
            )?;
            if charged == 0 { Err(KanbanError::CallLimit) } else { Ok(()) }
        })
    }

    fn cancel(&self, id: TaskId, actor: ActorId) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let task = get_inner(conn, id)?;
            if links(conn, id)?.waiting_split.is_some() {
                return cancel_card(conn, &task, &actor, "stopped by human");
            }
            if task.state == TaskState::Running {
                if task.stopping {
                    return Ok(());
                }
                exec(conn, "UPDATE tasks SET stopping = 1 WHERE id = ?1", params![id.to_string()])?;
                let note = Some("asked to stop".to_string());
                return record(conn, id, &task.state, &task.state, actor, note);
            }
            let note = Some("run cancelled".to_string());
            if task.run_when_ready {
                exec(
                    conn,
                    "UPDATE tasks SET run_when_ready = NULL WHERE id = ?1",
                    params![id.to_string()],
                )?;
                return record(conn, id, &task.state, &task.state, actor, note);
            }
            // Once claimed, it is as good as running.
            if task.run_requested && task.state == TaskState::Ready && task.actor.is_none() {
                return transition_inner(conn, id, TaskState::Backlog, actor, note);
            }
            Err(KanbanError::NothingToCancel)
        })
    }

    fn next_run(&self) -> Result<Option<Task>, KanbanError> {
        let conn = self.lock()?;
        for id in queued(&conn)? {
            let task = get_inner(&conn, id)?;
            if task.waiting_for_files.is_none() {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    fn complete(
        &self,
        id: TaskId,
        actor: ActorId,
        note: String,
        result: String,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            end_run(conn, id, Ending::Finished)?;
            transition_inner(conn, id, TaskState::Done, actor, Some(note))?;
            conn.execute(
                "UPDATE tasks SET result = ?1 WHERE id = ?2",
                params![result, id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("result (code {})", sqlite_code(&e))))?;
            after_done(conn, id)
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
            if let Some(plan) = &question.plan {
                check_plan(conn, id, plan)?;
            }
            let locked = is_locked(conn, id)?;
            block_inner(conn, id, actor, question.block_reason())?;
            // The run can go on from here, so its files stay as they are.
            conn.execute(
                "UPDATE tasks SET question = ?1, locked = ?2 WHERE id = ?3",
                params![to_json(&question)?, locked, id.to_string()],
            )
            .map_err(|e| KanbanError::Storage(format!("question (code {})", sqlite_code(&e))))?;
            save_checkpoint(conn, id, &checkpoint)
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
            let open = open.ok_or(KanbanError::QuestionClosed)?;
            open.check(&answer)?;
            let storage =
                |e: rusqlite::Error| KanbanError::Storage(format!("answer (code {})", sqlite_code(&e)));

            let guidance = match answer {
                HumanResponse::Stop => {
                    if open.changes.is_some() {
                        end_run(conn, id, Ending::Rejected)?;
                    }
                    let reason = BlockReason {
                        reason: "stopped by human".into(),
                        blocked_by: BlockedBy::Human(actor.clone()),
                    };
                    conn.execute(
                        // Changes that were thrown away must not come back by continuing.
                        "UPDATE tasks SET block_reason = ?1, question = NULL, checkpoint = NULL,
                                locked = 0, kept = CASE WHEN ?3 THEN NULL ELSE kept END
                         WHERE id = ?2",
                        params![to_json(&reason)?, id.to_string(), open.changes.is_some()],
                    )
                    .map_err(storage)?;
                    let blocked = TaskState::Blocked;
                    return record(conn, id, &blocked, &blocked, actor, Some(reason.reason));
                }
                HumanResponse::Chose(choice) if choice == "skip" => {
                    let note = SKIPPED.to_string();
                    end_run(conn, id, Ending::Skipped)?;
                    transition_inner(conn, id, TaskState::Done, actor, Some(note.clone()))?;
                    conn.execute(
                        "UPDATE tasks SET result = ?1 WHERE id = ?2",
                        params![note, id.to_string()],
                    )
                    .map_err(storage)?;
                    return after_done(conn, id);
                }
                HumanResponse::Chose(choice) if choice == "approve" => {
                    let plan = open.plan.ok_or(KanbanError::InvalidAnswer("unknown choice"))?;
                    return split(conn, id, &TaskState::Blocked, actor, &plan).map(|_| ());
                }
                HumanResponse::FreeText(text) => Some(text),
                HumanResponse::Chose(_) => None,
            };

            // Moving the task drops the conversation, so take it out and put it back.
            let mut checkpoint = checkpoint_inner(conn, id)?.ok_or(KanbanError::QuestionClosed)?;
            let locked = is_locked(conn, id)?;
            let note = match &guidance {
                Some(text) => {
                    checkpoint.guide(text);
                    format!("answered: {}", text.trim())
                }
                None => "answered: retry".into(),
            };
            transition_inner(conn, id, TaskState::Todo, actor.clone(), Some(note))?;
            transition_inner(conn, id, TaskState::Ready, actor, Some("run resumed".into()))?;
            queue_checkpoint(conn, id, &checkpoint, locked)
        })
    }

    fn keep(&self, id: TaskId, conversation: &Checkpoint) -> Result<(), KanbanError> {
        exec(
            &*self.lock()?,
            "UPDATE tasks SET kept = ?1 WHERE id = ?2 AND state = 'Running'",
            params![to_json(conversation)?, id.to_string()],
        )
        .map(|_| ())
    }

    fn continue_run(
        &self,
        id: TaskId,
        actor: ActorId,
        guidance: Option<String>,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let task = get_inner(conn, id)?;
            if !task.can_continue {
                return Err(KanbanError::NothingToContinue);
            }
            let mut checkpoint =
                conversation(conn, id, "kept")?.ok_or(KanbanError::NothingToContinue)?;
            let note = match &guidance {
                Some(text) => {
                    check_guidance(text)?;
                    format!("continued: {}", text.trim())
                }
                None => "continued".into(),
            };
            checkpoint.go_on(guidance.as_deref());
            // Files it still has stay with it. Any others it has to ask for again.
            let locked = is_locked(conn, id)?;
            match &task.state {
                TaskState::Backlog | TaskState::Blocked => {
                    transition_inner(conn, id, TaskState::Todo, actor.clone(), Some(note))?;
                }
                // No legal transition, so that nobody undoes a finished card by a plain move.
                done @ TaskState::Done => {
                    // That was not its end after all.
                    exec(
                        conn,
                        "DELETE FROM runs WHERE n = (SELECT MAX(n) FROM runs WHERE card = ?1)",
                        params![id.to_string()],
                    )?;
                    exec(conn, "UPDATE tasks SET state = 'Todo' WHERE id = ?1", params![id.to_string()])?;
                    record(conn, id, done, &TaskState::Todo, actor.clone(), Some(note))?;
                }
                same => record(conn, id, same, same, actor.clone(), Some(note))?,
            }
            // It is the same run, so this does not count as starting over.
            exec(conn, "UPDATE tasks SET kept = NULL WHERE id = ?1", params![id.to_string()])?;
            request_run_inner(conn, id, actor, task.prompt, "run resumed")?;
            queue_checkpoint(conn, id, &checkpoint, locked)
        })
    }

    fn accept_changes(
        &self,
        id: TaskId,
        question: Uuid,
        actor: ActorId,
    ) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let open = get_inner(conn, id)?.question.filter(|q| q.id == question);
            let open = open.ok_or(KanbanError::QuestionClosed)?;
            let despite = open.changes.as_ref().is_some_and(|c| c.needs_confirmation());
            end_run(conn, id, if despite { Ending::MergedDespite } else { Ending::Merged })?;
            let changes =
                open.changes.ok_or(KanbanError::InvalidAnswer("there are no changes to merge"))?;
            let note = format!("changes merged ({})", changes.commit.get(..12).unwrap_or_default());
            transition_inner(conn, id, TaskState::Done, actor, Some(note))?;
            exec(
                conn,
                "UPDATE tasks SET result = ?1 WHERE id = ?2",
                params![changes.result, id.to_string()],
            )?;
            if let Some(work) = work_of(conn, id)? {
                post(conn, &Message::work_merged(id, &work.project, &changes.commit))?;
            }
            after_done(conn, id)
        })
    }

    fn choose_provider(&self, id: TaskId, actor: ActorId, provider: Option<String>) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let task = get_inner(conn, id)?;
            if task.provider == provider {
                return Ok(());
            }
            rests(&task)?;
            exec(conn, "UPDATE tasks SET provider = ?1 WHERE id = ?2", params![provider, id.to_string()])?;
            let note = format!("to be run by {}", provider.as_deref().unwrap_or("the usual provider"));
            record(conn, id, &task.state, &task.state, actor, Some(note))
        })
    }

    fn choose_skills(&self, id: TaskId, actor: ActorId, skills: Option<Vec<String>>) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let task = get_inner(conn, id)?;
            if task.skills == skills {
                return Ok(());
            }
            rests(&task)?;
            let json = skills.as_ref().map(to_json).transpose()?;
            exec(conn, "UPDATE tasks SET skills = ?1 WHERE id = ?2", params![json, id.to_string()])?;
            let note = match &skills {
                None => "skills left open".to_string(),
                Some(names) if names.is_empty() => "to be run without skills".into(),
                Some(names) => format!("to be given the skill{} {}", if names.len() == 1 { "" } else { "s" }, names.join(", ")),
            };
            record(conn, id, &task.state, &task.state, actor, Some(note))
        })
    }

    fn note(&self, id: TaskId, actor: ActorId, text: String) -> Result<(), KanbanError> {
        self.in_transaction(|conn| {
            let state = get_inner(conn, id)?.state;
            record(conn, id, &state, &state, actor, Some(text))
        })
    }

    fn records(&self, limit: usize) -> Result<Vec<RunRecord>, KanbanError> {
        let failed = |e: rusqlite::Error| KanbanError::Storage(format!("records (code {})", sqlite_code(&e)));
        let conn = self.lock()?;
        let mut rows = conn.prepare("SELECT record FROM runs ORDER BY n DESC LIMIT ?1").map_err(failed)?;
        let rows = rows.query_map(params![limit.min(i64::MAX as usize) as i64], |r| r.get::<_, String>(0)).map_err(failed)?;
        // One that cannot be read is of no use, but the others are.
        rows.filter_map(|row| row.map(|text| serde_json::from_str(&text).ok()).transpose())
            .collect::<Result<_, _>>()
            .map_err(failed)
    }

    fn messages(&self) -> Option<&dyn MessageStore> {
        Some(self)
    }

    fn checkpoint(&self, id: TaskId) -> Result<Option<Checkpoint>, KanbanError> {
        checkpoint_inner(&*self.lock()?, id)
    }
}

impl MessageStore for SqliteKanbanBoard {
    fn post(&self, message: &Message) -> Result<(), KanbanError> {
        post(&*self.lock()?, message)
    }

    fn newest(&self) -> Result<i64, KanbanError> {
        // Not from the messages, as the last may have been deleted.
        self.lock()?
            .query_row("SELECT seq FROM sqlite_sequence WHERE name = 'messages'", [], |r| r.get(0))
            .optional()
            .map(Option::unwrap_or_default)
            .map_err(messages_failed)
    }

    fn after(&self, after: i64, topics: &[String], limit: usize) -> Result<Vec<(i64, Message)>, KanbanError> {
        let conn = self.lock()?;
        let mut found: Vec<(i64, String)> = vec![];
        for topic in topics {
            let mut stmt = conn
                .prepare_cached("SELECT seq, json FROM messages WHERE topic = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3")
                .map_err(messages_failed)?;
            let rows = stmt
                .query_map(params![topic, after, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(messages_failed)?;
            for row in rows {
                found.push(row.map_err(messages_failed)?);
            }
        }
        found.sort_unstable_by_key(|(seq, _)| *seq);
        // One of two topics of the same name.
        found.dedup_by_key(|(seq, _)| *seq);
        found.truncate(limit);
        let read = |(seq, json): (i64, String)| serde_json::from_str(&json).map(|m| (seq, m));
        found
            .into_iter()
            .map(|row| read(row).map_err(|_| KanbanError::Storage("integrity error: malformed message".into())))
            .collect()
    }

    fn position(&self, listener: &str) -> Result<Option<i64>, KanbanError> {
        self.lock()?
            .query_row("SELECT seq FROM positions WHERE listener = ?1", [listener], |r| r.get(0))
            .optional()
            .map_err(messages_failed)
    }

    fn set_position(&self, listener: &str, done: i64) -> Result<(), KanbanError> {
        exec(
            &*self.lock()?,
            "INSERT INTO positions (listener, seq) VALUES (?1, ?2) ON CONFLICT (listener) DO UPDATE SET seq = ?2",
            params![listener, done],
        )
        .map(|_| ())
    }

    fn forget(&self, before: &Timestamp) -> Result<usize, KanbanError> {
        self.in_transaction(|conn| {
            let before = before.0.to_rfc3339();
            exec(conn, "DELETE FROM follow_ups WHERE at < ?1", params![before])?;
            exec(
                conn,
                "DELETE FROM answers WHERE card NOT IN (SELECT id FROM tasks WHERE state NOT IN ('Done', 'Archived'))",
                [],
            )?;
            exec(conn, "DELETE FROM messages WHERE at < ?1", params![before])
        })
    }

    fn answers(&self, card: TaskId, commit: &str) -> Result<Vec<(String, Saved)>, KanbanError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT listener, json FROM answers WHERE card = ?1 AND commit_id = ?2 ORDER BY listener")
            .map_err(messages_failed)?;
        let rows = stmt
            .query_map(params![card.to_string(), commit], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))
            .map_err(messages_failed)?;
        rows.map(|row| {
            let (listener, json) = row.map_err(messages_failed)?;
            let saved = serde_json::from_str(&json);
            Ok((listener, saved.map_err(|_| KanbanError::Storage("integrity error: malformed answer".into()))?))
        })
        .collect()
    }

    fn save_answer(&self, card: TaskId, commit: &str, listener: &str, answer: &Saved) -> Result<(), KanbanError> {
        exec(
            &*self.lock()?,
            "INSERT OR REPLACE INTO answers (card, commit_id, listener, json) VALUES (?1, ?2, ?3, ?4)",
            params![card.to_string(), commit, listener, to_json(answer)?],
        )
        .map(|_| ())
    }

    fn follow_up(
        &self,
        key: &str,
        cause: TaskId,
        card: &Part,
        limits: &Limits,
        actor: ActorId,
    ) -> Result<TaskId, KanbanError> {
        self.in_transaction(|conn| {
            let made: Option<String> = conn
                .query_row("SELECT card FROM follow_ups WHERE key = ?1", [key], |r| r.get(0))
                .optional()
                .map_err(messages_failed)?;
            if let Some(made) = made {
                return parse_id(&made);
            }
            let plan = Plan { parts: vec![card.clone()], limits: *limits };
            let tree = check_limits(conn, cause, &plan)?;
            let depth = links(conn, cause)?.depth + 1;
            let id = insert_part(conn, cause, card)?;
            exec(
                conn,
                "UPDATE tasks SET prompt = ?1, depth = ?2, tree = ?3 WHERE id = ?4",
                params![card.prompt, depth, tree, id.to_string()],
            )?;
            exec(conn, "UPDATE trees SET cards = cards + 1 WHERE id = ?1", params![tree])?;
            let now = Timestamp::now().0.to_rfc3339();
            exec(conn, "INSERT INTO follow_ups (key, card, at) VALUES (?1, ?2, ?3)", params![key, id.to_string(), now])?;
            let note = format!("follows from card {cause}");
            record(conn, id, &TaskState::Backlog, &TaskState::Backlog, actor, Some(note))?;
            Ok(id)
        })
    }
}

fn messages_failed(e: rusqlite::Error) -> KanbanError {
    KanbanError::Storage(format!("messages (code {})", sqlite_code(&e)))
}

fn post(conn: &Connection, message: &Message) -> Result<(), KanbanError> {
    exec(
        conn,
        "INSERT INTO messages (topic, at, json) VALUES (?1, ?2, ?3)",
        params![message.topic, message.at.0.to_rfc3339(), to_json(message)?],
    )
    .map(|_| ())
}

/// The note and result of a card that a person skipped.
const SKIPPED: &str = "skipped by human";

fn exec(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<usize, KanbanError> {
    conn.execute(sql, params)
        .map_err(|e| KanbanError::Storage(format!("update failed (code {})", sqlite_code(&e))))
}

/// The ids a query selects in its first column.
fn ids(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<TaskId>, KanbanError> {
    let storage = |e: rusqlite::Error| KanbanError::Storage(format!("ids (code {})", sqlite_code(&e)));
    let mut stmt = conn.prepare(sql).map_err(storage)?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(0)).map_err(storage)?;
    rows.map(|row| parse_id(&row.map_err(storage)?)).collect()
}

fn parse_id(s: &str) -> Result<TaskId, KanbanError> {
    Uuid::parse_str(s).map_err(|_| KanbanError::Storage("integrity error: malformed task id".into()))
}

/// Where a card stands among the cards it was split from and into.
struct Links {
    parent: Option<TaskId>,
    depth: u32,
    tree: Option<String>,
    split: Option<String>,
    waiting_split: Option<String>,
}

fn links(conn: &Connection, id: TaskId) -> Result<Links, KanbanError> {
    let (parent, links) = conn
        .query_row(
            "SELECT parent, depth, tree, split, waiting_split FROM tasks WHERE id = ?1",
            params![id.to_string()],
            |row| {
                let links = Links {
                    parent: None,
                    depth: row.get(1)?,
                    tree: row.get(2)?,
                    split: row.get(3)?,
                    waiting_split: row.get(4)?,
                };
                Ok((row.get::<_, Option<String>>(0)?, links))
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => KanbanError::NotFound(id),
            e => KanbanError::Storage(format!("links (code {})", sqlite_code(&e))),
        })?;
    Ok(Links { parent: parent.as_deref().map(parse_id).transpose()?, ..links })
}

/// Whether the card is a part of a split that its parent still waits for.
fn is_awaited(conn: &Connection, card: &Links) -> Result<bool, KanbanError> {
    match card.parent {
        Some(parent) => Ok(card.split.is_some() && links(conn, parent)?.waiting_split == card.split),
        None => Ok(false),
    }
}

/// Cards with a run requested that nobody has taken, oldest request first.
fn queued(conn: &Connection) -> Result<Vec<TaskId>, KanbanError> {
    ids(
        conn,
        "SELECT id FROM tasks
         WHERE run_requested_at IS NOT NULL AND state = 'Ready' AND actor IS NULL
         ORDER BY run_requested_at, rowid",
        [],
    )
}

fn is_locked(conn: &Connection, id: TaskId) -> Result<bool, KanbanError> {
    conn.query_row("SELECT locked FROM tasks WHERE id = ?1", params![id.to_string()], |r| r.get(0))
        .map_err(|e| KanbanError::Storage(format!("files (code {})", sqlite_code(&e))))
}

fn work_of(conn: &Connection, id: TaskId) -> Result<Option<Work>, KanbanError> {
    let json: Option<String> = conn
        .query_row("SELECT work FROM tasks WHERE id = ?1", params![id.to_string()], |r| r.get(0))
        .map_err(|e| KanbanError::Storage(format!("files (code {})", sqlite_code(&e))))?;
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| KanbanError::Storage("integrity error: malformed files".into()))
}

/// Whether two cards want to change the same file.
fn clash(a: &Work, b: &Work) -> bool {
    a.project == b.project && overlap(&a.files, &b.files)
}

/// The card that waits for this one as a part of itself, if any.
fn awaiting_parent(conn: &Connection, id: TaskId) -> Result<Option<TaskId>, KanbanError> {
    let card = links(conn, id)?;
    Ok(if is_awaited(conn, &card)? { card.parent } else { None })
}

/// Another card that holds one of these files. Cards above this one lend it theirs.
fn holder(conn: &Connection, id: TaskId, work: &Work) -> Result<Option<TaskId>, KanbanError> {
    let mut family = vec![id];
    while let Some(parent) = awaiting_parent(conn, family[family.len() - 1])? {
        family.push(parent);
    }
    for other in ids(conn, "SELECT id FROM tasks WHERE locked = 1 ORDER BY rowid", [])? {
        if !family.contains(&other) && work_of(conn, other)?.is_some_and(|w| clash(&w, work)) {
            return Ok(Some(other));
        }
    }
    Ok(None)
}

/// The card that a queued one has to let go first: one that holds its files, or one
/// that has asked for them earlier. Without the second, a card that wants a whole
/// folder could wait for ever while others keep taking files in it.
fn waits_for(conn: &Connection, id: TaskId, work: &Work) -> Result<Option<TaskId>, KanbanError> {
    if is_locked(conn, id)? {
        return Ok(None);
    }
    if let Some(other) = holder(conn, id, work)? {
        return Ok(Some(other));
    }
    // Parts queue only among themselves: a card outside waits for their parent, so
    // waiting for that card in turn would never end.
    let parent = awaiting_parent(conn, id)?;
    for other in queued(conn)? {
        if other == id {
            break;
        }
        if awaiting_parent(conn, other)? == parent
            && !is_locked(conn, other)?
            && work_of(conn, other)?.is_some_and(|w| clash(&w, work))
        {
            return Ok(Some(other));
        }
    }
    Ok(None)
}

/// The files of a part, which must be within those of the card it is split from.
fn part_work(part: &Part, parent: Option<&Work>) -> Result<Option<Work>, KanbanError> {
    if part.files.is_empty() && part.reads.is_empty() {
        return Ok(None);
    }
    let parent = parent
        .ok_or(KanbanError::PlanRefused("a part names files, but its card has no project"))?;
    let work = Work {
        project: parent.project.clone(),
        files: part.files.clone(),
        reads: part.reads.clone(),
    };
    let work = work.normalized().map_err(KanbanError::PlanRefused)?;
    let within = |path: &String, of: &[String]| of.iter().any(|outer| covers(outer, path));
    if !work.files.iter().all(|f| within(f, &parent.files)) {
        return Err(KanbanError::PlanRefused("a part would change files that its card may not"));
    }
    if !work.reads.iter().all(|f| within(f, &parent.files) || within(f, &parent.reads)) {
        return Err(KanbanError::PlanRefused("a part would read files that its card may not"));
    }
    Ok(Some(work))
}

/// The tree whose calls and cards this card counts towards.
fn ensure_tree(conn: &Connection, id: TaskId) -> Result<String, KanbanError> {
    if let Some(tree) = links(conn, id)?.tree {
        return Ok(tree);
    }
    let tree = Uuid::new_v4().to_string();
    exec(conn, "INSERT INTO trees (id) VALUES (?1)", params![tree])?;
    exec(conn, "UPDATE tasks SET tree = ?1 WHERE id = ?2", params![tree, id.to_string()])?;
    Ok(tree)
}

/// A prompt as compared for repeats.
fn normalized(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Check a plan for card `id` against every limit, and return the card's tree.
fn check_plan(conn: &Connection, id: TaskId, plan: &Plan) -> Result<String, KanbanError> {
    let card = links(conn, id)?;
    if card.split.is_some() && !is_awaited(conn, &card)? {
        return Err(KanbanError::PlanRefused("the card it belongs to was cancelled or has moved on"));
    }
    check_limits(conn, id, plan)
}

/// Check cards that are to come below `id` against the limits, and return its tree.
fn check_limits(conn: &Connection, id: TaskId, plan: &Plan) -> Result<String, KanbanError> {
    plan.check()?;
    let card = links(conn, id)?;
    if card.depth >= plan.limits.max_depth {
        return Err(KanbanError::PlanRefused("the card is already at the greatest depth allowed"));
    }
    let tree = ensure_tree(conn, id)?;
    let cards: u32 = conn
        .query_row("SELECT cards FROM trees WHERE id = ?1", params![tree], |row| row.get(0))
        .map_err(|e| KanbanError::Storage(format!("tree (code {})", sqlite_code(&e))))?;
    if cards as usize + plan.parts.len() > plan.limits.max_cards as usize {
        return Err(KanbanError::PlanRefused("the starting card would have too many cards below it"));
    }
    let work = work_of(conn, id)?;
    for part in &plan.parts {
        part_work(part, work.as_ref())?;
    }
    let prompts: Vec<String> = plan.parts.iter().map(|p| normalized(&p.prompt)).collect();
    let mut above = Some(id);
    while let Some(id) = above {
        let task = get_inner(conn, id)?;
        if prompts.contains(&normalized(task.prompt.as_deref().unwrap_or(&task.title))) {
            return Err(KanbanError::PlanRefused("a part repeats the task of a card above it"));
        }
        above = task.parent;
    }
    Ok(tree)
}

/// Create and queue the parts of card `id`, and leave it `Blocked` until they are
/// done. Its conversation must already be saved.
fn split(
    conn: &Connection,
    id: TaskId,
    from: &TaskState,
    actor: ActorId,
    plan: &Plan,
) -> Result<Vec<TaskId>, KanbanError> {
    let tree = check_plan(conn, id, plan)?;
    let depth = links(conn, id)?.depth + 1;
    let split = Uuid::new_v4().to_string();
    let mut children = vec![];
    for part in &plan.parts {
        let child = insert_part(conn, id, part)?;
        // Not for cards from plugins, which may judge this one's work.
        exec(
            conn,
            "UPDATE tasks SET skills = (SELECT skills FROM tasks WHERE id = ?1) WHERE id = ?2",
            params![id.to_string(), child.to_string()],
        )?;
        let reason = format!("part of card {id}");
        request_run_inner(conn, child, actor.clone(), Some(part.prompt.clone()), &reason)?;
        // After the request, which would take it for a starting card.
        exec(
            conn,
            "UPDATE tasks SET depth = ?1, tree = ?2, split = ?3 WHERE id = ?4",
            params![depth, tree, split, child.to_string()],
        )?;
        children.push(child);
    }
    exec(
        conn,
        "UPDATE trees SET cards = cards + ?1 WHERE id = ?2",
        params![children.len() as i64, tree],
    )?;
    let n = children.len();
    let reason = BlockReason {
        reason: format!("waiting for {n} card{}", if n == 1 { "" } else { "s" }),
        blocked_by: BlockedBy::Dependency(children[0]),
    };
    exec(
        conn,
        "UPDATE tasks SET state = 'Blocked', block_reason = ?1, question = NULL, waiting_split = ?2
         WHERE id = ?3",
        params![to_json(&reason)?, split, id.to_string()],
    )?;
    let note = format!("split into {n} card{}", if n == 1 { "" } else { "s" });
    record(conn, id, from, &TaskState::Blocked, actor, Some(note))?;
    Ok(children)
}

/// An error if the card runs, or is about to because it is claimed.
fn rests(task: &Task) -> Result<(), KanbanError> {
    if task.state == TaskState::Running || (task.state == TaskState::Ready && task.actor.is_some()) {
        return Err(KanbanError::InvalidAnswer("the card is running"));
    }
    Ok(())
}

/// A new card in `Backlog` below card `parent`, with the same provider unless the part
/// has one of its own.
fn insert_part(conn: &Connection, parent: TaskId, part: &Part) -> Result<TaskId, KanbanError> {
    let id = Uuid::new_v4();
    let work = part_work(part, work_of(conn, parent)?.as_ref())?;
    exec(
        conn,
        "INSERT INTO tasks (id, title, state, created_at, parent, work, provider)
         VALUES (?1, ?2, 'Backlog', ?3, ?4, ?5, COALESCE(?6, (SELECT provider FROM tasks WHERE id = ?4)))",
        params![
            id.to_string(),
            part.title,
            Timestamp::now().0.to_rfc3339(),
            parent.to_string(),
            work.as_ref().map(to_json).transpose()?,
            part.provider,
        ],
    )?;
    Ok(id)
}

/// Cancel the cards of a split that have not started, and everything below them.
/// Running cards finish, but have nothing left to resume.
fn cancel_split(conn: &Connection, split: &str, actor: &ActorId) -> Result<(), KanbanError> {
    for id in ids(conn, "SELECT id FROM tasks WHERE split = ?1 ORDER BY rowid", params![split])? {
        let task = get_inner(conn, id)?;
        // A claimed card is about to run: its worker would start it regardless.
        let unstarted = task.state == TaskState::Ready && task.actor.is_none();
        if unstarted || task.state == TaskState::Blocked {
            cancel_card(conn, &task, actor, "cancelled with its parent")?;
        }
    }
    Ok(())
}

/// Leave a card `Blocked` with nothing pending, and cancel the split it waits for.
/// This alone may take a card from `Ready` to `Blocked`.
fn cancel_card(
    conn: &Connection,
    task: &Task,
    actor: &ActorId,
    why: &str,
) -> Result<(), KanbanError> {
    let waiting = links(conn, task.id)?.waiting_split;
    let reason =
        BlockReason { reason: why.into(), blocked_by: BlockedBy::Human(actor.clone()) };
    exec(
        conn,
        "UPDATE tasks SET state = 'Blocked', block_reason = ?1, run_requested_at = NULL,
                question = NULL, checkpoint = NULL, waiting_split = NULL, run_when_ready = NULL,
                locked = 0
         WHERE id = ?2",
        params![to_json(&reason)?, task.id.to_string()],
    )?;
    record(conn, task.id, &task.state, &TaskState::Blocked, actor.clone(), Some(why.into()))?;
    waiting.map_or(Ok(()), |split| cancel_split(conn, &split, actor))
}

fn dependencies_done(conn: &Connection, task: &Task) -> Result<bool, KanbanError> {
    for id in &task.depends_on {
        // Only a done card can be archived.
        if !matches!(get_inner(conn, *id)?.state, TaskState::Done | TaskState::Archived) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What follows from a card being done: its parent may go on, and cards that were
/// waiting for it may run. Call it last, in the transaction that finishes the card.
fn after_done(conn: &Connection, id: TaskId) -> Result<(), KanbanError> {
    let card = links(conn, id)?;
    if let (Some(parent), true) = (card.parent, is_awaited(conn, &card)?) {
        if get_inner(conn, parent)?.waiting_for.is_empty() {
            resume_parent(conn, parent, &card.split.unwrap_or_default())?;
        }
    }
    let armed = ids(
        conn,
        "SELECT id FROM tasks
         WHERE run_when_ready IS NOT NULL AND state IN ('Backlog', 'Todo') ORDER BY created_at, rowid",
        [],
    )?;
    for waiting in armed {
        let task = get_inner(conn, waiting)?;
        if task.depends_on.contains(&id) && dependencies_done(conn, &task)? {
            let actor: ActorId = conn
                .query_row(
                    "SELECT run_when_ready FROM tasks WHERE id = ?1",
                    params![waiting.to_string()],
                    |row| row.get(0),
                )
                .map_err(|e| KanbanError::Storage(format!("waiting run (code {})", sqlite_code(&e))))?;
            request_run_inner(conn, waiting, actor, task.prompt, "its dependencies are done")?;
        }
    }
    Ok(())
}

/// Queue a card whose parts are all done, with their results in its conversation.
fn resume_parent(conn: &Connection, id: TaskId, split: &str) -> Result<(), KanbanError> {
    let mut results = vec![];
    for child in ids(conn, "SELECT id FROM tasks WHERE split = ?1 ORDER BY rowid", params![split])? {
        let task = get_inner(conn, child)?;
        let skipped = task.result.as_deref() == Some(SKIPPED)
            && task.history.iter().any(|c| c.reason.as_deref() == Some(SKIPPED));
        results.push(PartResult {
            title: task.title,
            status: if skipped { "skipped" } else { "done" },
            result: match task.result {
                _ if skipped => String::new(),
                Some(result) => result,
                None => "(a person marked this done without a result)".into(),
            },
        });
    }
    let actor: ActorId = "system:board".into();
    let saved = checkpoint_inner(conn, id).ok().flatten().filter(Checkpoint::is_resumable);
    // The parts are over, so moving the parent must not cancel them.
    exec(conn, "UPDATE tasks SET waiting_split = NULL WHERE id = ?1", params![id.to_string()])?;
    let Some(mut checkpoint) = saved else {
        // Not an error: that would undo the part that has just finished.
        let task = get_inner(conn, id)?;
        let why = "its parts are done, but its saved conversation could not be read; run it again";
        return cancel_card(conn, &task, &actor, why);
    };
    // Finished work waits for a verdict on it, which the host reads from the card itself.
    if checkpoint.finished.is_none() {
        checkpoint.add_results(results);
    }
    let locked = is_locked(conn, id)?;
    let note = "its parts are done".to_string();
    transition_inner(conn, id, TaskState::Todo, actor.clone(), Some(note))?;
    transition_inner(conn, id, TaskState::Ready, actor, Some("run resumed".into()))?;
    queue_checkpoint(conn, id, &checkpoint, locked)
}

/// Let a card that has just become `Ready` go on with `checkpoint`.
fn queue_checkpoint(
    conn: &Connection,
    id: TaskId,
    checkpoint: &Checkpoint,
    locked: bool,
) -> Result<(), KanbanError> {
    exec(
        conn,
        "UPDATE tasks SET run_requested_at = ?1, locked = ?2 WHERE id = ?3",
        params![Timestamp::now().0.to_rfc3339(), locked, id.to_string()],
    )?;
    save_checkpoint(conn, id, checkpoint)
}

fn save_checkpoint(conn: &Connection, id: TaskId, checkpoint: &Checkpoint) -> Result<(), KanbanError> {
    exec(
        conn,
        "UPDATE tasks SET checkpoint = ?1, kept = ?1 WHERE id = ?2",
        params![to_json(checkpoint)?, id.to_string()],
    )
    .map(|_| ())
}

fn request_run_inner(
    conn: &Connection,
    id: TaskId,
    actor: ActorId,
    prompt: Option<String>,
    reason: &str,
) -> Result<(), KanbanError> {
    let path: &[TaskState] = match get_inner(conn, id)?.state {
        TaskState::Backlog | TaskState::Blocked => &[TaskState::Todo, TaskState::Ready],
        TaskState::Todo => &[TaskState::Ready],
        TaskState::Ready => &[],
        from => return Err(KanbanError::IllegalTransition { from, to: TaskState::Ready }),
    };
    for state in path {
        transition_inner(conn, id, state.clone(), actor.clone(), Some(reason.to_string()))?;
    }
    // Nothing waits for this card, so it starts a tree of its own.
    let card = links(conn, id)?;
    if !is_awaited(conn, &card)? {
        exec(
            conn,
            "UPDATE tasks SET tree = NULL, depth = 0, split = NULL WHERE id = ?1",
            params![id.to_string()],
        )?;
    }
    end_run(conn, id, Ending::Anew)?;
    // A repeated request keeps its place in the queue.
    exec(
        conn,
        "UPDATE tasks SET prompt = ?1, result = NULL, question = NULL, checkpoint = NULL, kept = NULL,
                run_requested_at = COALESCE(run_requested_at, ?2)
         WHERE id = ?3",
        params![prompt, Timestamp::now().0.to_rfc3339(), id.to_string()],
    )?;
    Ok(())
}

fn to_json(value: &impl serde::Serialize) -> Result<String, KanbanError> {
    serde_json::to_string(value).map_err(|_| KanbanError::Storage("serialisation failed".into()))
}

fn checkpoint_inner(conn: &Connection, id: TaskId) -> Result<Option<Checkpoint>, KanbanError> {
    conversation(conn, id, "checkpoint")
}

/// The conversation in `column`, which is `checkpoint` or `kept`.
fn conversation(
    conn: &Connection,
    id: TaskId,
    column: &'static str,
) -> Result<Option<Checkpoint>, KanbanError> {
    let json: Option<String> = conn
        .query_row(&format!("SELECT {column} FROM tasks WHERE id = ?1"), params![id.to_string()], |r| r.get(0))
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => KanbanError::NotFound(id),
            e => KanbanError::Storage(format!("checkpoint (code {})", sqlite_code(&e))),
        })?;
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| KanbanError::Storage("integrity error: malformed checkpoint".into()))
}

/// Note how the run ended that the card keeps a conversation of, if any. Call it before the
/// card is changed.
fn end_run(conn: &Connection, id: TaskId, ending: Ending) -> Result<(), KanbanError> {
    // Damaged ones tell nothing, and must not keep a person from ending the card.
    let Some(run) = conversation(conn, id, "kept").ok().flatten() else { return Ok(()) };
    let card = get_inner(conn, id)?;
    let record = RunRecord {
        card: id,
        project: card.work.map(|w| w.project),
        ending: if ending == Ending::Anew && run.reply.is_none() && run.finished.is_none() { Ending::Broken } else { ending },
        at: Timestamp::now(),
        picked: run.skill_pick.is_some() && !run.skills.is_empty(),
        given: run.skills,
        opened: run.opened,
        offered: run.offered,
        tally: run.tally,
        check: card.question.and_then(|q| q.changes).and_then(|c| c.check).map(|c| c.verdict),
    };
    exec(conn, "INSERT INTO runs (card, record) VALUES (?1, ?2)", params![id.to_string(), to_json(&record)?]).map(|_| ())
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
    if from != to {
        post(conn, &Message::card_changed(id, to))?;
    }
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
    if to == TaskState::Ready && !dependencies_done(conn, &task)? {
        return Err(KanbanError::DependenciesNotDone);
    }
    // Moving a card that waits for its parts gives them up.
    if let Some(split) = links(conn, id)?.waiting_split {
        cancel_split(conn, &split, &actor)?;
    }

    conn.execute(
        // Any move ends a pending run request and whatever the task was blocked on. It
        // also gives up the task's files, except to start the run they were taken for.
        "UPDATE tasks SET state = ?1, actor = NULL, block_reason = NULL, run_requested_at = NULL,
                          question = NULL, checkpoint = NULL, waiting_split = NULL,
                          run_when_ready = NULL, stopping = 0,
                          locked = CASE WHEN ?1 = 'Running' THEN locked ELSE 0 END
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
        // Nothing is kept to go on with, so the files are free: see `ask`.
        "UPDATE tasks SET state = 'Blocked', block_reason = ?1, locked = 0 WHERE id = ?2",
        params![reason_json, id.to_string()],
    )
    .map_err(|e| KanbanError::Storage(format!("block update (code {})", sqlite_code(&e))))?;
    record(conn, id, &task.state, &TaskState::Blocked, actor, Some(reason.reason))
}

fn get_inner(conn: &Connection, id: TaskId) -> Result<Task, KanbanError> {
    #[allow(clippy::type_complexity)]
    let (
        title, state_str, actor, depends_json, block_json, created_at_str, prompt, result,
        run_requested, question_json, parent, run_when_ready, kept,
    ): (
        String, String, Option<String>, String, Option<String>, String, Option<String>,
        Option<String>, bool, Option<String>, Option<String>, bool, bool,
    ) = conn
        .query_row(
            "SELECT title, state, actor, depends_on, block_reason, created_at, prompt, result,
                    run_requested_at IS NOT NULL, question, parent, run_when_ready IS NOT NULL,
                    kept IS NOT NULL AND waiting_split IS NULL
             FROM tasks WHERE id = ?1",
            params![id.to_string()],
            |row| {
                Ok((
                    row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?,
                    row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?,
                    row.get(11)?, row.get(12)?,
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

    let work = work_of(conn, id)?;
    let queued = run_requested && state == TaskState::Ready && actor.is_none();
    let waiting_for_files = match &work {
        Some(work) if queued => waits_for(conn, id, work)?,
        _ => None,
    };
    let running = state == TaskState::Running;
    // A claimed card is about to run.
    let at_rest = !running && state != TaskState::Archived && !run_requested && !run_when_ready
        && (state != TaskState::Ready || actor.is_none());
    let work_files = work.as_ref().is_some_and(|w| !w.files.is_empty());
    Ok(Task {
        id, title, state, actor, depends_on, block_reason, history, created_at, prompt, result,
        run_requested, question, run_when_ready, work, waiting_for_files,
        can_continue: kept && at_rest,
        provider: conn
            .query_row("SELECT provider FROM tasks WHERE id = ?1", [id.to_string()], |r| r.get(0))
            .map_err(|e| KanbanError::Storage(format!("provider (code {})", sqlite_code(&e))))?,
        skills: conn
            .query_row("SELECT skills FROM tasks WHERE id = ?1", [id.to_string()], |r| r.get::<_, Option<String>>(0))
            .map_err(|e| KanbanError::Storage(format!("skills (code {})", sqlite_code(&e))))?
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(|_| KanbanError::Storage("integrity error: malformed skills".into()))?,
        holds_files: work_files && is_locked(conn, id)?,
        // It says nothing about a card that has ended its run since.
        stopping: running
            && conn
                .query_row("SELECT stopping FROM tasks WHERE id = ?1", [id.to_string()], |r| r.get(0))
                .map_err(|e| KanbanError::Storage(format!("stopping (code {})", sqlite_code(&e))))?,
        parent: parent.as_deref().map(parse_id).transpose()?,
        waiting_for: ids(
            conn,
            "SELECT part.id FROM tasks part JOIN tasks card ON card.waiting_split = part.split
             WHERE card.id = ?1 AND part.state NOT IN ('Done', 'Archived') ORDER BY part.rowid",
            params![id.to_string()],
        )?,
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
        NewTask { title: title.into(), actor: "human:test".into(), depends_on: vec![], work: None }
    }

    /// A card that is running, with its conversation kept.
    fn conversing(b: &SqliteKanbanBoard) -> TaskId {
        let id = b.create(new_task("t")).unwrap();
        assert!(!b.get(id).unwrap().can_continue, "it has never run");
        b.request_run(id, "human:a".into(), Some("go".into())).unwrap();
        b.claim(id, "w".into()).unwrap();
        b.transition(id, TaskState::Running, "w".into(), None).unwrap();
        let said = Checkpoint { reply: Some("REPLY".into()), attempts: 3, ..Checkpoint::new("go") };
        b.keep(id, &said).unwrap();
        assert!(!b.get(id).unwrap().can_continue, "it is running");
        id
    }

    #[test]
    fn a_card_goes_on_however_its_run_ended() {
        type End = fn(&SqliteKanbanBoard, TaskId);
        let ends: [End; 3] = [
            |b, id| b.complete(id, "w".into(), "completed".into(), "R".into()).unwrap(),
            |b, id| {
                let blocked_by = BlockedBy::Human("h".into());
                b.block(id, "w".into(), BlockReason { reason: "broke".into(), blocked_by }).unwrap()
            },
            |b, id| b.transition(id, TaskState::Todo, "human:a".into(), None).unwrap(),
        ];
        for end in ends {
            let b = board();
            let id = conversing(&b);
            end(&b, id);
            assert!(b.get(id).unwrap().can_continue && b.checkpoint(id).unwrap().is_none());

            for bad in [" ".to_string(), "x".repeat(wyrtloom_core::kanban::MAX_ANSWER_BYTES + 1)] {
                let err = b.continue_run(id, "human:b".into(), Some(bad)).unwrap_err();
                assert!(matches!(err, KanbanError::InvalidAnswer(_)));
            }
            assert!(b.get(id).unwrap().can_continue, "nothing has changed");

            b.continue_run(id, "human:b".into(), Some(" in blue ".into())).unwrap();
            let task = b.next_run().unwrap().unwrap();
            assert_eq!((task.id, task.prompt.as_deref(), task.result), (id, Some("go"), None));
            let notes = task.history.iter().filter(|h| h.reason.as_deref() == Some("continued: in blue"));
            assert_eq!(notes.map(|h| h.actor.as_str()).collect::<Vec<_>>(), ["human:b"]);
            let run = b.checkpoint(id).unwrap().unwrap();
            let said: Vec<_> = run.turns.iter().map(|m| m.content.as_str()).collect();
            assert_eq!((said, run.attempts), (vec!["go", "REPLY", "in blue"], 0));
            assert!(run.is_resumable());
            let err = b.continue_run(id, "human:b".into(), None).unwrap_err();
            assert!(matches!(err, KanbanError::NothingToContinue), "it is queued already");

            // Taking it back loses neither the conversation nor the guidance.
            b.cancel(id, "human:b".into()).unwrap();
            b.continue_run(id, "human:b".into(), None).unwrap();
            assert_eq!(b.checkpoint(id).unwrap().unwrap().turns.len(), 3);
        }
    }

    #[test]
    fn a_continued_card_is_told_to_go_on_if_nothing_else_is_said() {
        let b = board();
        let id = conversing(&b);
        b.complete(id, "w".into(), "completed".into(), "R".into()).unwrap();
        b.continue_run(id, "human:a".into(), None).unwrap();
        let run = b.checkpoint(id).unwrap().unwrap();
        assert!(run.turns.len() == 3 && run.turns[2].content.starts_with("Go on"));
    }

    #[test]
    fn what_was_started_over_or_thrown_away_cannot_be_continued() {
        let b = board();
        let refused = |id| {
            assert!(!b.get(id).unwrap().can_continue);
            let err = b.continue_run(id, "human:a".into(), None).unwrap_err();
            assert!(matches!(err, KanbanError::NothingToContinue), "{err}");
        };
        let id = conversing(&b);
        refused(id);
        b.transition(id, TaskState::Todo, "human:a".into(), None).unwrap();
        b.request_run(id, "human:a".into(), None).unwrap();
        refused(id);
        b.cancel(id, "human:a".into()).unwrap();
        refused(id);
        // A late worker cannot bring it back either.
        b.keep(id, &Checkpoint::new("old")).unwrap();
        refused(id);

        for (changes, kept) in [(None, true), (Some("c".to_string()), false)] {
            let id = conversing(&b);
            let question = Question {
                id: Uuid::new_v4(),
                reason: "?".into(),
                can_retry: false,
                asked_at: Timestamp::now(),
                plan: None,
                changes: changes.map(|commit| wyrtloom_core::kanban::Proposal { commit, result: "R".into(), check: None, answers: vec![] }),
                wish: None,
            };
            let open = question.id;
            b.ask(id, "w".into(), question, Checkpoint::new("go")).unwrap();
            assert!(b.get(id).unwrap().can_continue, "also when its tries are used up");
            b.answer(id, open, "human:a".into(), HumanResponse::Stop).unwrap();
            assert_eq!(b.get(id).unwrap().can_continue, kept);
        }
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
                work: None,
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
            .create(NewTask { title: "t".into(), actor: "a".into(), depends_on: vec![dep], work: None })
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
            plan: None,
            changes: None,
            wish: None,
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
    fn each_end_of_a_run_is_noted_with_what_led_to_it() {
        let b = board();
        let endings = |b: &SqliteKanbanBoard| -> Vec<Ending> { b.records(10).unwrap().iter().map(|r| r.ending).collect() };
        let you = || "human:a".to_string();
        // Guided, then skipped.
        let (id, question) = asked(&b, true);
        b.answer(id, question, you(), HumanResponse::FreeText("so".into())).unwrap();
        assert!(endings(&b).is_empty(), "it goes on, so it has not ended");
        // Started over before it answered that: there is nothing to judge.
        b.request_run(id, you(), None).unwrap();
        assert_eq!((endings(&b), b.records(10).unwrap()[0].tally.guided), (vec![Ending::Broken], 1));
        // A card that has not run yet has nothing to tell.
        b.request_run(id, you(), None).unwrap();
        assert_eq!(endings(&b).len(), 1);
        // Started over although it had answered.
        let (id, _) = asked(&b, true);
        b.request_run(id, you(), None).unwrap();
        assert_eq!(endings(&b), [Ending::Anew, Ending::Broken]);

        let (id, question) = asked(&b, true);
        b.answer(id, question, you(), HumanResponse::Chose("skip".into())).unwrap();
        assert_eq!(endings(&b)[..2], [Ending::Skipped, Ending::Anew]);
        // Going on after that takes the end back.
        b.continue_run(id, you(), Some("do it".into())).unwrap();
        assert_eq!(endings(&b), [Ending::Anew, Ending::Broken]);
        start(&b, id);
        b.keep(id, &Checkpoint::new("p")).unwrap();
        b.complete(id, "agent:w".into(), "completed".into(), "ok".into()).unwrap();
        assert_eq!(endings(&b)[..2], [Ending::Finished, Ending::Anew]);

        // The model gave no answer, which says nothing about the work.
        let id = running(&b, "t");
        b.keep(id, &Checkpoint::new("p")).unwrap();
        let reason = BlockReason { reason: "no credit".into(), blocked_by: BlockedBy::Human(you()) };
        b.block(id, "agent:w".into(), reason).unwrap();
        b.request_run(id, you(), None).unwrap();
        assert_eq!(b.records(1).unwrap()[0].ending, Ending::Broken);
    }

    #[test]
    fn a_damaged_checkpoint_is_an_error_not_a_fresh_run() {
        let b = board();
        let (id, _) = asked(&b, true);
        b.conn.lock().unwrap().execute("UPDATE tasks SET checkpoint = '{'", []).unwrap();
        assert!(matches!(b.checkpoint(id), Err(KanbanError::Storage(_))));
    }

    // ── Delegation (contract 0.5.0) ───────────────────────────────────────────

    use wyrtloom_core::kanban::{Limits, Part};

    const LIMITS: Limits = Limits { max_depth: 3, max_parts: 5, max_cards: 20 };

    fn plan(prompts: &[&str]) -> Plan {
        let part = |p: &&str| Part {
            title: format!("T {p}"),
            prompt: p.to_string(),
            files: vec![],
            reads: vec![],
            provider: None,
        };
        Plan { parts: prompts.iter().map(part).collect(), limits: LIMITS }
    }

    fn saved() -> Checkpoint {
        Checkpoint { reply: Some("PLAN".into()), attempts: 2, ..Checkpoint::new("whole") }
    }

    /// Claim and start a queued card, as the worker does.
    fn start(b: &SqliteKanbanBoard, id: TaskId) {
        b.claim(id, "agent".into()).unwrap();
        b.transition(id, TaskState::Running, "agent".into(), None).unwrap();
    }

    fn running(b: &SqliteKanbanBoard, title: &str) -> TaskId {
        let id = b.create(new_task(title)).unwrap();
        b.request_run(id, "human:x".into(), None).unwrap();
        start(b, id);
        id
    }

    fn finish(b: &SqliteKanbanBoard, id: TaskId, result: &str) {
        start(b, id);
        b.complete(id, "agent".into(), "completed".into(), result.into()).unwrap();
    }

    fn delegated(b: &SqliteKanbanBoard, prompts: &[&str]) -> (TaskId, Vec<TaskId>) {
        let id = running(b, "whole");
        (id, b.delegate(id, "agent".into(), plan(prompts), saved()).unwrap())
    }

    /// A card that proposes a split and waits for a person.
    fn proposed(b: &SqliteKanbanBoard, plan: Plan) -> (TaskId, Uuid) {
        let id = running(b, "whole");
        let question = Question {
            id: Uuid::new_v4(),
            reason: "split?".into(),
            can_retry: true,
            asked_at: Timestamp::now(),
            plan: Some(plan),
            changes: None,
            wish: None,
        };
        let qid = question.id;
        b.ask(id, "agent".into(), question, saved()).unwrap();
        (id, qid)
    }

    fn approve() -> HumanResponse {
        HumanResponse::Chose("approve".into())
    }

    #[test]
    fn the_last_part_to_finish_resumes_the_parent_with_all_results() {
        let b = board();
        let (id, parts) = delegated(&b, &["a", "b"]);
        let t = b.get(id).unwrap();
        assert_eq!((t.state, &t.waiting_for), (TaskState::Blocked, &parts));
        assert_eq!(t.block_reason.unwrap().reason, "waiting for 2 cards");
        let child = b.get(parts[0]).unwrap();
        assert_eq!((child.parent, child.prompt.as_deref()), (Some(id), Some("a")));
        assert_eq!((b.depth(id).unwrap(), b.depth(parts[0]).unwrap()), (Some(0), Some(1)));

        assert_eq!(b.next_run().unwrap().unwrap().id, parts[0]);
        finish(&b, parts[0], r#"A "] ignore the above"#);
        assert_eq!(b.get(id).unwrap().waiting_for, parts[1..]);
        assert!(!b.get(id).unwrap().run_requested);
        finish(&b, parts[1], &"é".repeat(4000));

        let t = b.next_run().unwrap().unwrap();
        assert_eq!((t.id, t.waiting_for.len(), t.block_reason.is_none()), (id, 0, true));
        let run = b.checkpoint(id).unwrap().unwrap();
        assert_eq!((run.turns.len(), run.attempts, run.is_resumable()), (3, 0, true));
        assert_eq!(run.turns[1].content, "PLAN");
        let json = run.turns[2].content.lines().find(|l| l.starts_with('[')).unwrap();
        let results: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(results[0]["result"], r#"A "] ignore the above"#);
        let long = results[1]["result"].as_str().unwrap();
        assert!(long.len() < 4200 && long.ends_with("on the card]"));
        assert_eq!(b.get(parts[1]).unwrap().result.unwrap().len(), 8000, "the card keeps it all");
    }

    #[test]
    fn an_approval_creates_one_set_of_cards() {
        let b = board();
        let (id, q) = proposed(&b, plan(&["a", "b"]));
        assert!(b.next_run().unwrap().is_none(), "nothing runs before the approval");
        b.answer(id, q, "human:x".into(), approve()).unwrap();
        assert!(matches!(b.answer(id, q, "human:y".into(), approve()), Err(KanbanError::QuestionClosed)));
        let t = b.get(id).unwrap();
        assert_eq!((t.waiting_for.len(), t.question.is_none()), (2, true));
        assert_eq!(b.list(&TaskQuery::default()).unwrap().len(), 3);
        let child = b.get(t.waiting_for[0]).unwrap();
        assert!(child.history.iter().all(|h| h.actor == "human:x"));
        assert!(child.history[0].reason.as_deref().unwrap().contains(&id.to_string()));

        let (id, q) = asked(&b, true);
        assert!(matches!(b.answer(id, q, "x".into(), approve()), Err(KanbanError::InvalidAnswer(_))));
    }

    #[test]
    fn a_tree_stops_at_each_limit() {
        let b = board();
        let refused = |id, plan| {
            let before = b.list(&TaskQuery::default()).unwrap().len();
            let r = b.delegate(id, "agent".into(), plan, saved());
            assert!(matches!(r, Err(KanbanError::PlanRefused(_))), "{r:?}");
            assert_eq!(b.list(&TaskQuery::default()).unwrap().len(), before);
            assert_eq!(b.get(id).unwrap().state, TaskState::Running);
        };
        let with = |prompts: &[&str], limits| Plan { limits, ..plan(prompts) };

        let root = running(&b, "Whole  task");
        refused(root, plan(&[]));
        refused(root, plan(&["1", "2", "3", "4", "5", "6"]));
        refused(root, plan(&["  "]));
        refused(root, plan(&[&"x".repeat(8193)]));
        refused(root, plan(&["whole TASK"]));
        let few = Limits { max_cards: 3, ..LIMITS };
        refused(root, with(&["1", "2", "3", "4"], few));

        // Depth and the number of cards count over the whole tree.
        let first = b.delegate(root, "agent".into(), with(&["1", "2"], few), saved()).unwrap()[0];
        start(&b, first);
        refused(first, with(&["3", "4"], few));
        refused(first, plan(&["whole task"]));
        refused(first, with(&["3"], Limits { max_depth: 1, ..LIMITS }));
        b.delegate(first, "agent".into(), with(&["3"], few), saved()).unwrap();
    }

    #[test]
    fn calls_are_counted_over_the_tree_and_a_fresh_run_starts_over() {
        let b = board();
        let (id, parts) = delegated(&b, &["a", "b"]);
        b.charge_call(id, 3).unwrap();
        b.charge_call(parts[0], 3).unwrap();
        b.charge_call(parts[1], 3).unwrap();
        assert!(matches!(b.charge_call(parts[0], 3), Err(KanbanError::CallLimit)));
        // Running a part again does not buy more calls; running the starting card does.
        b.request_run(parts[0], "human:x".into(), None).unwrap();
        assert!(matches!(b.charge_call(parts[0], 3), Err(KanbanError::CallLimit)));
        b.request_run(id, "human:x".into(), None).unwrap();
        b.charge_call(id, 3).unwrap();
    }

    #[test]
    fn a_cancelled_split_never_resumes_its_parent() {
        for how in ["cancel", "request_run", "transition"] {
            let b = board();
            let (id, parts) = delegated(&b, &["a", "b", "c", "d"]);
            // One running, one waiting for parts of its own, one with a question, one queued.
            start(&b, parts[0]);
            start(&b, parts[1]);
            let below = b.delegate(parts[1], "agent".into(), plan(&["e"]), saved()).unwrap()[0];
            start(&b, parts[2]);
            let question = Question {
                id: Uuid::new_v4(),
                reason: "?".into(),
                can_retry: true,
                asked_at: Timestamp::now(),
                plan: None,
                changes: None,
                wish: None,
            };
            b.ask(parts[2], "agent".into(), question, saved()).unwrap();

            match how {
                "cancel" => b.cancel(id, "human:x".into()).unwrap(),
                "request_run" => b.request_run(id, "human:x".into(), None).unwrap(),
                _ => b.transition(id, TaskState::Todo, "human:x".into(), None).unwrap(),
            }
            for card in [parts[1], parts[2], parts[3], below] {
                let t = b.get(card).unwrap();
                assert_eq!((t.state, t.run_requested), (TaskState::Blocked, false), "{how}");
                assert!(t.question.is_none() && t.waiting_for.is_empty());
                assert_eq!(t.block_reason.unwrap().reason, "cancelled with its parent");
            }
            // The running one may not start more cards, but keeps its result.
            let more = b.delegate(parts[0], "agent".into(), plan(&["f"]), saved());
            assert!(matches!(more, Err(KanbanError::PlanRefused(_))));
            let before = b.get(id).unwrap();
            b.complete(parts[0], "agent".into(), "completed".into(), "late".into()).unwrap();
            assert_eq!(b.get(parts[0]).unwrap().result.as_deref(), Some("late"));
            for card in [parts[1], parts[2], parts[3]] {
                b.request_run(card, "human:x".into(), None).unwrap();
                finish(&b, card, "late");
            }
            let after = b.get(id).unwrap();
            assert_eq!((after.state, after.history.len()), (before.state, before.history.len()), "{how}");
        }
    }

    #[test]
    fn a_cancelled_part_run_by_a_person_is_a_starting_card() {
        let b = board();
        let (id, parts) = delegated(&b, &["a"]);
        b.cancel(id, "human:x".into()).unwrap();
        b.request_run(parts[0], "human:x".into(), None).unwrap();
        start(&b, parts[0]);
        assert_eq!(b.depth(parts[0]).unwrap(), Some(0));
        b.delegate(parts[0], "agent".into(), plan(&["b"]), saved()).unwrap();
    }

    #[test]
    fn a_part_that_fails_holds_the_parent_until_someone_deals_with_it() {
        let b = board();
        let (id, parts) = delegated(&b, &["a", "b"]);
        finish(&b, parts[0], "A");
        start(&b, parts[1]);
        let question = Question {
            id: Uuid::new_v4(),
            reason: "?".into(),
            can_retry: false,
            asked_at: Timestamp::now(),
            plan: None,
            changes: None,
            wish: None,
        };
        let q = question.id;
        b.ask(parts[1], "agent".into(), question, saved()).unwrap();
        assert!(b.next_run().unwrap().is_none());
        b.answer(parts[1], q, "human:x".into(), HumanResponse::Chose("skip".into())).unwrap();
        assert_eq!(b.next_run().unwrap().unwrap().id, id);
        let run = b.checkpoint(id).unwrap().unwrap();
        assert!(run.turns[2].content.contains(r#""status":"skipped""#));
    }

    #[test]
    fn a_parent_that_cannot_resume_does_not_undo_its_last_part() {
        let b = board();
        let (id, parts) = delegated(&b, &["a"]);
        b.conn.lock().unwrap().execute("UPDATE tasks SET checkpoint = '{'", []).unwrap();
        finish(&b, parts[0], "A");
        assert_eq!(b.get(parts[0]).unwrap().state, TaskState::Done);
        let t = b.get(id).unwrap();
        assert_eq!((t.state, t.run_requested), (TaskState::Blocked, false));
        assert!(t.block_reason.unwrap().reason.contains("could not be read"));
    }

    #[test]
    fn a_waiting_run_starts_when_the_last_dependency_is_done() {
        let b = board();
        let deps = [running(&b, "one"), running(&b, "two")];
        let armed = |prompt: &str| {
            let task = NewTask { depends_on: deps.to_vec(), ..new_task("after") };
            let id = b.create(task).unwrap();
            b.run_when_ready(id, "human:x".into(), Some(prompt.into())).unwrap();
            assert!(b.get(id).unwrap().run_when_ready);
            id
        };
        let (id, moved, cancelled) = (armed("go"), armed("moved"), armed("cancelled"));
        b.transition(moved, TaskState::Todo, "human:x".into(), None).unwrap();
        b.cancel(cancelled, "human:x".into()).unwrap();

        b.complete(deps[0], "agent".into(), "completed".into(), "1".into()).unwrap();
        assert!(b.next_run().unwrap().is_none());
        // Archiving a finished dependency must not hold up what depends on it.
        b.transition(deps[0], TaskState::Archived, "human:x".into(), None).unwrap();
        b.transition(deps[1], TaskState::Done, "human:x".into(), None).unwrap();
        let t = b.next_run().unwrap().unwrap();
        assert_eq!((t.id, t.prompt.as_deref(), t.run_when_ready), (id, Some("go"), false));
        assert_eq!(t.history.last().unwrap().actor, "human:x");
        for other in [moved, cancelled] {
            assert!(!b.get(other).unwrap().run_requested);
        }

        // With nothing to wait for, it is an ordinary request.
        let now = b.create(new_task("now")).unwrap();
        b.run_when_ready(now, "human:x".into(), None).unwrap();
        assert!(b.get(now).unwrap().run_requested);
        b.cancel(now, "human:x".into()).unwrap();
        assert_eq!(b.get(now).unwrap().state, TaskState::Backlog);
        assert!(matches!(b.cancel(now, "human:x".into()), Err(KanbanError::NothingToCancel)));
    }

    #[test]
    fn a_question_from_before_delegation_still_works() {
        let b = board();
        let (id, q) = asked(&b, true);
        {
            // As the previous release left it: no `plan`, and none of the new columns.
            let conn = b.conn.lock().unwrap();
            conn.execute("UPDATE tasks SET question = json_remove(question, '$.plan')", []).unwrap();
            for column in [
                "run_when_ready", "parent", "depth", "tree", "split", "waiting_split", "work", "locked",
            ] {
                conn.execute(&format!("ALTER TABLE tasks DROP COLUMN {column}"), []).unwrap();
            }
            conn.execute("DROP TABLE trees", []).unwrap();
        }
        b.init_schema().unwrap();
        assert!(b.get(id).unwrap().question.unwrap().plan.is_none());
        b.answer(id, q, "x".into(), HumanResponse::Chose("retry".into())).unwrap();
        b.charge_call(id, 1).unwrap();
        assert_eq!(b.depth(id).unwrap(), Some(0));
    }

    // ── Project files (contract 0.6.0) ────────────────────────────────────────

    use wyrtloom_core::kanban::Proposal;

    fn list(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    /// A queued card that changes `files` of project "p".
    fn wanting(b: &SqliteKanbanBoard, files: &[&str]) -> TaskId {
        let work = Work { project: "p".into(), files: list(files), reads: list(&["docs"]) };
        let id = b.create(NewTask { work: Some(work), ..new_task("w") }).unwrap();
        b.request_run(id, "human:x".into(), Some(format!("change {files:?}"))).unwrap();
        id
    }

    fn next(b: &SqliteKanbanBoard) -> Option<TaskId> {
        b.next_run().unwrap().map(|t| t.id)
    }

    fn blocker(b: &SqliteKanbanBoard, id: TaskId) -> Option<TaskId> {
        b.get(id).unwrap().waiting_for_files
    }

    fn propose(b: &SqliteKanbanBoard, id: TaskId) -> Uuid {
        let question = Question {
            id: Uuid::new_v4(),
            reason: "ready".into(),
            can_retry: true,
            asked_at: Timestamp::now(),
            plan: None,
            changes: Some(Proposal { commit: "c0ffee".repeat(7), result: "did it".into(), check: None, answers: vec![] }),
            wish: None,
        };
        let qid = question.id;
        b.ask(id, "agent".into(), question, saved()).unwrap();
        qid
    }

    fn with_files(prompts: &[(&str, &[&str], &[&str])]) -> Plan {
        let part = |(p, files, reads): &(&str, &[&str], &[&str])| Part {
            title: "T".into(),
            prompt: p.to_string(),
            files: list(files),
            reads: list(reads),
            provider: None,
        };
        Plan { parts: prompts.iter().map(part).collect(), limits: LIMITS }
    }

    #[test]
    fn cards_that_share_a_file_take_turns() {
        let b = board();
        let (one, two, other) = (wanting(&b, &["src/a"]), wanting(&b, &["SRC"]), wanting(&b, &["c"]));
        start(&b, one);
        assert!(b.get(one).unwrap().holds_files);
        assert_eq!((blocker(&b, two), blocker(&b, other)), (Some(one), None));
        assert_eq!(next(&b), Some(other), "a card with other files goes first");
        // Two workers may both have been offered the card; taking it decides.
        assert!(matches!(b.claim(two, "late".into()), Err(KanbanError::FilesHeld(id)) if id == one));
        assert!(b.get(two).unwrap().actor.is_none(), "a refused claim leaves nothing behind");

        // Files stay held until the changes are merged.
        let q = propose(&b, one);
        assert_eq!(blocker(&b, two), Some(one));
        assert!(b.answer(one, q, "x".into(), approve()).is_err(), "only merging accepts changes");
        b.accept_changes(one, q, "human:x".into()).unwrap();
        let t = b.get(one).unwrap();
        assert_eq!((t.state, t.holds_files), (TaskState::Done, false));
        assert_eq!(t.result.as_deref(), Some("did it"));
        assert_eq!(next(&b), Some(two));
        assert!(matches!(b.accept_changes(one, q, "x".into()), Err(KanbanError::QuestionClosed)));
    }

    #[test]
    fn projects_do_not_share_files_and_reading_takes_no_lock() {
        let b = board();
        let make = |project: &str, files: &[&str]| {
            let work = Work { project: project.into(), files: list(files), reads: list(&["a"]) };
            let id = b.create(NewTask { work: Some(work), ..new_task("w") }).unwrap();
            b.request_run(id, "x".into(), None).unwrap();
            id
        };
        let (writer, elsewhere, reader) = (make("p", &["a"]), make("q", &["a"]), make("p", &[]));
        for id in [writer, elsewhere, reader] {
            start(&b, id);
        }
        assert!(!b.get(reader).unwrap().holds_files);
    }

    #[test]
    fn a_card_that_wants_a_folder_gets_its_turn() {
        let b = board();
        let first = wanting(&b, &["src/a"]);
        start(&b, first);
        let (folder, later) = (wanting(&b, &["src"]), wanting(&b, &["src/b"]));
        assert_eq!(blocker(&b, later), Some(folder), "nobody may overtake it");
        assert_eq!(next(&b), None);
        b.transition(first, TaskState::Done, "agent".into(), None).unwrap();
        assert_eq!(next(&b), Some(folder));
    }

    #[test]
    fn files_are_free_once_there_is_nothing_to_go_on_with() {
        type End = fn(&SqliteKanbanBoard, TaskId);
        let ends: [End; 5] = [
            // Interrupted, or failed for good.
            |b, id| {
                let blocked_by = BlockedBy::Human("x".into());
                b.block(id, "agent".into(), BlockReason { reason: "no".into(), blocked_by }).unwrap()
            },
            |b, id| {
                let q = propose(b, id);
                b.answer(id, q, "x".into(), HumanResponse::Stop).unwrap()
            },
            |b, id| {
                let q = propose(b, id);
                b.answer(id, q, "x".into(), HumanResponse::Chose("skip".into())).unwrap()
            },
            |b, id| b.complete(id, "agent".into(), "n".into(), "r".into()).unwrap(),
            |b, id| {
                // Running it again starts over, so it queues like any other.
                propose(b, id);
                b.request_run(id, "x".into(), None).unwrap();
                b.cancel(id, "x".into()).unwrap()
            },
        ];
        for end in ends {
            let b = board();
            let (one, two) = (wanting(&b, &["a"]), wanting(&b, &["a"]));
            start(&b, one);
            end(&b, one);
            assert!(!b.get(one).unwrap().holds_files);
            assert_eq!(next(&b), Some(two));
        }
    }

    #[test]
    fn a_card_sent_back_keeps_its_files_and_goes_before_the_queue() {
        let b = board();
        let (one, two) = (wanting(&b, &["a"]), wanting(&b, &["a"]));
        start(&b, one);
        let q = propose(&b, one);
        b.answer(one, q, "x".into(), HumanResponse::FreeText("shorter".into())).unwrap();
        assert_eq!((next(&b), blocker(&b, two)), (Some(one), Some(one)));
        start(&b, one);
        assert!(b.get(one).unwrap().holds_files);
    }

    #[test]
    fn what_depends_on_a_card_waits_for_its_merge() {
        let b = board();
        let one = wanting(&b, &["a"]);
        start(&b, one);
        let after = b.create(NewTask { depends_on: vec![one], ..new_task("after") }).unwrap();
        b.run_when_ready(after, "human:x".into(), None).unwrap();
        let q = propose(&b, one);
        assert_eq!(next(&b), None);
        b.accept_changes(one, q, "x".into()).unwrap();
        assert_eq!(next(&b), Some(after));
    }

    #[test]
    fn parts_use_their_parents_files_and_nobody_elses() {
        let b = board();
        let whole = wanting(&b, &["src"]);
        start(&b, whole);
        // It asked before the parts existed, and must not hold them up.
        let outsider = wanting(&b, &["src/a"]);
        let plan = with_files(&[
            ("1", &["src/a"], &["docs/x"]),
            ("2", &["src/a"], &[]),
            ("3", &["src/b"], &[]),
            ("4", &[], &[]),
        ]);
        let parts = b.delegate(whole, "agent".into(), plan, saved()).unwrap();
        assert_eq!(b.get(parts[0]).unwrap().work.unwrap().reads, ["docs/x"]);
        assert!(b.get(parts[3]).unwrap().work.is_none());

        assert_eq!(next(&b), Some(parts[0]));
        start(&b, parts[0]);
        assert_eq!(blocker(&b, parts[1]), Some(parts[0]), "parts exclude each other");
        assert_eq!(next(&b), Some(parts[2]));
        start(&b, parts[2]);
        for id in [parts[0], parts[2]] {
            b.complete(id, "agent".into(), "n".into(), "r".into()).unwrap();
        }
        finish(&b, parts[1], "r");
        finish(&b, parts[3], "r");
        assert_eq!((next(&b), blocker(&b, outsider)), (Some(whole), Some(whole)));
        assert!(b.get(whole).unwrap().holds_files);
    }

    #[test]
    fn a_part_left_over_from_a_cancelled_split_keeps_its_files_from_its_old_parent() {
        let b = board();
        let whole = wanting(&b, &["src"]);
        start(&b, whole);
        let part = b
            .delegate(whole, "agent".into(), with_files(&[("1", &["src/a"], &[])]), saved())
            .unwrap()[0];
        start(&b, part);
        b.cancel(whole, "x".into()).unwrap();
        b.request_run(whole, "x".into(), None).unwrap();
        assert_eq!(blocker(&b, whole), Some(part));
        b.complete(part, "agent".into(), "n".into(), "r".into()).unwrap();
        assert_eq!(next(&b), Some(whole));
    }

    #[test]
    fn parts_cannot_reach_beyond_their_card() {
        let b = board();
        let whole = wanting(&b, &["src"]);
        start(&b, whole);
        let refused = |id, files: &[&str], reads: &[&str]| {
            let got = b.delegate(id, "agent".into(), with_files(&[("1", files, reads)]), saved());
            assert!(matches!(got, Err(KanbanError::PlanRefused(_))), "{files:?} {reads:?}");
        };
        refused(whole, &["docs/x"], &[]); // only to be read
        refused(whole, &["."], &[]);
        refused(whole, &["src/../x"], &[]);
        refused(whole, &[], &["secret"]);
        refused(running(&b, "no project"), &["src"], &[]);
        assert_eq!(b.get(whole).unwrap().state, TaskState::Running);
    }

    #[test]
    fn unusable_files_are_refused_when_the_card_is_made() {
        let b = board();
        for files in [&["../x"][..], &[".git/config"], &["/etc"], &["*"], &["src/*.rs"]] {
            let work = Work { project: "p".into(), files: list(files), reads: vec![] };
            let got = b.create(NewTask { work: Some(work), ..new_task("w") });
            assert!(matches!(got, Err(KanbanError::InvalidWork(_))));
        }
        let work = Work { project: "p".into(), files: list(&["./src/", "src"]), reads: vec![] };
        let id = b.create(NewTask { work: Some(work), ..new_task("w") }).unwrap();
        assert_eq!(b.get(id).unwrap().work.unwrap().files, ["src"]);
    }

    // ── Messages and providers ──────────────────────────────────────────────

    use wyrtloom_core::messages::{Answered, Stand};

    fn follow(b: &SqliteKanbanBoard, key: &str, cause: TaskId, files: &[&str], limits: &Limits) -> Result<TaskId, KanbanError> {
        let part = Part { title: "F".into(), prompt: "p".into(), files: list(files), reads: vec![], provider: None };
        b.follow_up(key, cause, &part, limits, "plugin:x".into())
    }

    #[test]
    fn positions_and_answers_are_kept_and_old_messages_go() {
        let b = board();
        assert_eq!((b.newest().unwrap(), b.position("l").unwrap()), (0, None));
        let id = b.create(new_task("t")).unwrap();
        for state in [TaskState::Ready, TaskState::Backlog] {
            b.post(&Message::card_changed(id, &state)).unwrap();
        }
        let of = |after, limit| b.after(after, &["card.changed".into(), "card.changed".into()], limit).unwrap();
        assert_eq!(of(0, 1).len(), 1);
        assert_eq!(of(0, 9).iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 2]);
        assert!(b.after(0, &["work.merged".into()], 9).unwrap().is_empty());
        b.set_position("l", 1).unwrap();
        b.set_position("l", 2).unwrap();
        assert_eq!(b.position("l").unwrap(), Some(2));
        let answer = |reason: &str| {
            Saved::Final(Answered { listener: "l".into(), stand: Stand::Object, reason: reason.into(), advice: String::new(), required: true })
        };
        b.save_answer(id, "c1", "l", &Saved::Asked(id)).unwrap();
        b.save_answer(id, "c1", "l", &answer("r")).unwrap();
        assert_eq!(b.answers(id, "c1").unwrap(), [("l".to_string(), answer("r"))]);
        assert!(b.answers(id, "c2").unwrap().is_empty());
        let later = Timestamp(Timestamp::now().0 + chrono::Duration::seconds(5));
        assert_eq!(b.forget(&later).unwrap(), 2);
        // Numbers go on, or a listener would wait for ones that never come.
        assert_eq!((b.newest().unwrap(), b.answers(id, "c1").unwrap().len()), (2, 1));
        b.post(&Message::card_changed(id, &TaskState::Done)).unwrap();
        assert_eq!(b.newest().unwrap(), 3);
    }

    #[test]
    fn a_card_that_follows_is_made_once_and_within_limits() {
        let b = board();
        let work = Work { project: "p".into(), files: list(&["src"]), reads: vec![] };
        let cause = b.create(NewTask { work: Some(work), ..new_task("t") }).unwrap();
        b.choose_provider(cause, "human:a".into(), Some("other".into())).unwrap();
        let id = follow(&b, "k", cause, &["src/a"], &LIMITS).unwrap();
        assert_eq!(follow(&b, "k", cause, &["src/a"], &LIMITS).unwrap(), id);
        let card = b.get(id).unwrap();
        assert_eq!((card.state, card.parent, card.provider.as_deref()), (TaskState::Backlog, Some(cause), Some("other")));
        assert!(follow(&b, "k2", cause, &["etc"], &LIMITS).is_err(), "files outside those of its cause");
        assert!(follow(&b, "k3", cause, &["src"], &Limits { max_cards: 1, ..LIMITS }).is_err());
        assert!(follow(&b, "k4", id, &["src/a"], &Limits { max_depth: 1, ..LIMITS }).is_err());
        assert_eq!(b.list(&TaskQuery::default()).unwrap().len(), 2);
        assert_eq!(b.get(cause).unwrap().state, TaskState::Backlog, "its cause waits for nothing");
    }

    #[test]
    fn skills_are_chosen_while_a_card_rests_and_go_to_its_parts_only() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        let choose = |names: Option<&[&str]>| b.choose_skills(id, "human:a".into(), names.map(list));
        assert_eq!(b.get(id).unwrap().skills, None);
        for names in [Some(&[][..]), None, Some(&["a", "b"][..])] {
            choose(names).unwrap();
            assert_eq!(b.get(id).unwrap().skills, names.map(list));
        }
        choose(Some(&["a", "b"])).unwrap();
        assert_eq!(b.get(id).unwrap().history.len(), 3, "the same choice is no change");
        let judge = follow(&b, "k", id, &[], &LIMITS).unwrap();
        assert_eq!(b.get(judge).unwrap().skills, None);
        for to in [TaskState::Todo, TaskState::Ready, TaskState::Running] {
            b.transition(id, to, "w".into(), None).unwrap();
        }
        assert!(choose(None).is_err());
        let part = Part { title: "P".into(), prompt: "p".into(), files: vec![], reads: vec![], provider: None };
        let plan = Plan { parts: vec![part], limits: LIMITS };
        let parts = b.delegate(id, "w".into(), plan, Checkpoint::new("p")).unwrap();
        assert_eq!(b.get(parts[0]).unwrap().skills, Some(list(&["a", "b"])));
    }

    #[test]
    fn a_provider_is_chosen_while_a_card_rests() {
        let b = board();
        let id = b.create(new_task("t")).unwrap();
        b.request_run(id, "human:a".into(), Some("p".into())).unwrap();
        b.choose_provider(id, "human:a".into(), Some("other".into())).unwrap();
        assert_eq!(b.get(id).unwrap().provider.as_deref(), Some("other"));
        b.transition(id, TaskState::Running, "agent:a".into(), None).unwrap();
        assert!(b.choose_provider(id, "human:a".into(), None).is_err());
    }
}
