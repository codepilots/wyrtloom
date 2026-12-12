# Answering a blocked agent

Extends [runtime.md](runtime.md). When an agent under `wyrtloom serve` is blocked, an Operator can
answer it from the dashboard and the same conversation goes on.

## Main decision: save the run, do not wait

| | Wait for the answer | Save and resume (chosen) |
|---|---|---|
| Other tasks | Stuck: the worker runs one task at a time | Keep running |
| A restart | Loses the question and the conversation | Loses nothing |
| No one answers | Needs a timeout, and a rule for what it means | The task just stays `Blocked` |

So the worker saves the conversation with the question and moves on. An answer queues the task
again, and the worker picks the conversation up where it stopped.

## Flow

1. The agent blocks, or its call fails. The worker calls `ask`: in one transaction the task goes
   `Running` → `Blocked` and the board stores a question and a checkpoint.
2. The dashboard marks the task "needs an answer" and shows the question.
3. An Operator answers:

   | Answer | Effect |
   |---|---|
   | Guidance (text) | Queued; the agent gets the text as the next user message |
   | Retry | Queued; the same messages are sent again |
   | Skip | `Done`, result "skipped by human" |
   | Stop | Stays `Blocked`, "stopped by human"; the question is closed |

4. The worker takes the task from the normal queue, finds the checkpoint and resumes.

A run still makes at most 3 LLM calls (`MAX_ATTEMPTS`), counted across answers. After the last one
only Skip, Stop and Continue are offered. "Run task" always starts a fresh run and drops the old conversation.

## Continuing a card

The board keeps a card's last conversation after its run has ended, so an Operator can let it go on at any time,
with or without guidance: when it is done (also after a merge), failed, stopped, interrupted, or out of tries or
calls. This is `POST /api/tasks/:id/continue` with `{ "text": "…" }`, where the text is optional.

- The agent gets the earlier conversation, then the guidance. Without any it is told to go on, or, if it had not
  replied yet, sent the same messages again.
- A card with files goes on with the changes on its branch. If all were merged, it starts from the files as they
  are now. It may have to wait for its files, as other cards could take them meanwhile.
- A continued card is no longer `Done`. Cards that depend on it and have not been queued wait for it again. Its
  earlier result is replaced.
- The tries, and unless a parent waits for it the calls, are counted anew, since a person decided to go on.
- **Not possible:** after "Discard changes", which would bring them back; after a new "Run task"; on archived
  cards; and on cards whose last run was before this was added.
- What an agent with tools read or searched is not kept, only its last reply and its changes. It looks again.

## Contract changes

`wyrtloom.kanban` 0.4.0, with defaults so that other boards still compile:

```rust
/// On `Task`, while an answer is awaited.
pub struct Question { pub id: Uuid, pub reason: String, pub can_retry: bool, pub asked_at: Timestamp }

/// What a resumed run needs. Never part of `Task`, so it is not served by the API.
pub struct Checkpoint { pub turns: Vec<Message>, pub reply: Option<String>, pub attempts: u32 }

fn ask(&self, id: TaskId, actor: ActorId, question: Question, checkpoint: Checkpoint) -> Result<(), KanbanError>;
fn answer(&self, id: TaskId, question: Uuid, actor: ActorId, answer: HumanResponse) -> Result<(), KanbanError>;
fn checkpoint(&self, id: TaskId) -> Result<Option<Checkpoint>, KanbanError>;
```

- `ask` is atomic; on a board without support it only blocks the task.
- `answer` must name the open question. A stale or second answer is refused and changes nothing.
- A fresh run request, or any manual move of the task, closes the question and drops the checkpoint. The
  conversation itself is kept apart since 0.6.0, for `continue_run`; only a fresh run drops that.
- The pipeline gets an explicit choice: ask now through `HumanEscalation` (demo, terminal), or save
  the question (`serve`).
- The `HumanEscalation` contract does not change.

`POST /api/tasks/:id/answer`, Operator:
`{ "question_id": "…", "action": "guide" | "retry" | "skip" | "stop", "text": "…" }`.
`400` for missing or over-long text, `404` for no such task, `409` if the question is no longer open
or no tries are left.

## Security review

| Threat | Handling |
|---|---|
| Two people answer at once, or a page is out of date | The answer names its question; only the first is accepted |
| An agent keeps asking and spends money | Every further call needs an answer, and the 3-call limit spans answers |
| The agent's question misleads the person (prompt injection) | Shown as plain text, labelled as the agent's words. Buttons and their labels come from the host, never the model |
| Model output passes as human instruction on resume | It keeps the assistant role; only the Operator's text is a user message |
| An edited database changes the agent's rules | The system prompt is not saved; it is taken from the current profile. A checkpoint with any role but user or assistant, or one that does not parse, blocks the task |
| Someone steers an agent and denies it | The history records who answered and what they wrote |
| A Viewer answers | The route needs Operator, like running a task |
| Huge input | Guidance is limited to 8 KiB, and the stored question is cut to the same size |

### Limits

- **Answers are not secret.** They are stored unencrypted, any Viewer can read them, and they go to
  the LLM provider, which may be a third party. An agent could ask for a password; the answer box
  must say not to give one.
- Skip marks the task `Done`, so tasks that depend on it can start. Operators can already do that.
- If the runtime dies during a run, the task is blocked as "interrupted". It can be continued.
- Conversations of finished cards stay in the board's database until the card is run anew. They are not served by
  the API.
- Nobody is notified. The question waits on the board until someone looks.
