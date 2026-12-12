//! The loop that runs requested tasks. See `docs/runtime.md`.

use crate::kanban::{BlockReason, BlockedBy, KanbanError, TaskQuery, TaskState};
use crate::pipeline::{Pipeline, PipelineOutcome};
use std::time::Duration;

/// Board failures in a row before [`Worker::run`] gives up. A single one may
/// only be another process holding the database briefly.
const MAX_CONSECUTIVE_FAILURES: u32 = 10;

/// Runs requested tasks one at a time. Use one worker per board: see
/// [`recover`](Self::recover).
pub struct Worker {
    pub pipeline: Pipeline,
    /// How long to wait before looking again when there is nothing to do.
    pub poll: Duration,
}

impl Worker {
    /// Block the tasks an earlier worker with this agent id left `Running`, and
    /// return how many there were. They are not run again: whatever interrupted
    /// them might happen again, and their LLM call may already have been billed.
    /// Tasks it had claimed but not started go back to `Backlog`.
    ///
    /// The caller must make sure that no such worker is still alive, or its
    /// current task will be taken for an abandoned one.
    pub fn recover(&self) -> Result<usize, KanbanError> {
        let board = &self.pipeline.kanban;
        let agent = &self.pipeline.agent_id;
        let running =
            board.list(&TaskQuery { states: Some(vec![TaskState::Running]), ..Default::default() })?;
        let mut recovered = 0;
        for task in running {
            if task.history.last().is_some_and(|change| change.actor == *agent) {
                board.block(
                    task.id,
                    agent.clone(),
                    BlockReason {
                        reason: "interrupted: the runtime stopped while this task was running".into(),
                        blocked_by: BlockedBy::Human("human:operator".into()),
                    },
                )?;
                recovered += 1;
            }
        }
        // Claimed but never started: the claim would hide it from `next_run` for ever.
        let ready = TaskQuery {
            states: Some(vec![TaskState::Ready]),
            actor: Some(agent.clone()),
            ..Default::default()
        };
        for task in board.list(&ready)? {
            let reason = "interrupted: the runtime stopped before this task started".to_string();
            board.transition(task.id, TaskState::Backlog, agent.clone(), Some(reason))?;
            recovered += 1;
        }
        Ok(recovered)
    }

    /// Run the next requested task, if there is one.
    pub fn run_next(&self) -> Result<Option<PipelineOutcome>, KanbanError> {
        Ok(self.pipeline.kanban.next_run()?.map(|task| {
            let prompt = task.prompt.as_deref().unwrap_or(&task.title);
            self.pipeline.execute(task.id, &task.title, prompt)
        }))
    }

    /// Run requested tasks until the board keeps failing.
    pub fn run(&self) -> KanbanError {
        let mut failures = 0;
        loop {
            match self.run_next() {
                // Look for more work at once, but only after real progress: a task
                // that could not be started would otherwise be retried in a tight loop.
                Ok(Some(PipelineOutcome::Done { .. })) => {
                    failures = 0;
                    continue;
                }
                Ok(_) => failures = 0,
                Err(e) => {
                    eprintln!("[worker] board error: {e}");
                    failures += 1;
                    if failures >= MAX_CONSECUTIVE_FAILURES {
                        return e;
                    }
                }
            }
            std::thread::sleep(self.poll);
        }
    }
}
