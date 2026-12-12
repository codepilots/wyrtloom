# Delegation: cards that create cards

**Status: built** (2026-12-12). Extends [blocked-agent-replies.md](blocked-agent-replies.md) and
follows Appendix C of the `Specification`: agents coordinate through the board, depth is limited,
and as much as possible is done by code and not by a model.

An agent that finds its task too big can propose to split it. A person approves the split, the parts
run as cards of their own, and the parent then goes on with their results.

## Main decisions

| Question | Decision | Why |
|---|---|---|
| How does an agent delegate? | A third reply, `delegate`, next to `done` and `blocked` | It works with every provider, and the host stays in control. A tool call would need providers that support tools |
| Who creates the cards? | The board, in one transaction | A crash cannot leave half a plan |
| Does the parent wait? | No. It is saved and leaves the worker, as with a question | The worker runs one card at a time, so a waiting parent would block its own children for ever |
| Who approves? | An Operator, for every split, unless the config says `auto` | Splitting multiplies cost, and with Hermes it multiplies agents that can run commands |
| Can parts depend on each other? | No. The parent delegates again once it has the first results | One mechanism fewer, and the next step can use what was learnt |
| Can a plan name existing cards? | No, only new ones | Cycles are then impossible, and an agent cannot start or alter other people's work |

## Flow

1. The agent replies:

   ```json
   {"status":"delegate","tasks":[{"title":"…","prompt":"…"}]}
   ```
2. The host checks the plan against the limits. One that breaks them counts as a failed attempt,
   like any unusable reply.
3. The card becomes `Blocked` with a question that carries the plan. An Operator answers:

   | Answer | Effect |
   |---|---|
   | Approve | The child cards are created and queued. The parent stays `Blocked`, "waiting for 3 cards" |
   | Guidance (text) | The agent gets the text and may propose another plan |
   | Skip, Stop | As for any question |

4. Children run like any card. They can ask questions, and delegate until the depth limit.
5. The transaction that moves the last child to `Done` also queues the parent. Its conversation goes
   on with the children's results, and it answers, asks or delegates again.

In `auto` mode step 3 is skipped and the children are created at once.

A child is sent its own prompt and nothing else, so what was approved is exactly what is sent.

### When a child does not finish

The parent waits until every child is `Done`. Nothing new is needed to get it moving: answer the
child, run it again, or skip it. A skipped child is reported to the parent as skipped.

### Stopping

Stopping a waiting parent, moving it by hand or running it again cancels everything below it: cards
that have not started lose their place in the queue and become `Blocked`, "cancelled with its parent".
A child that is already running is not interrupted. It finishes and keeps its result, but resumes nothing.

## Limits

```toml
[delegation]
mode      = "approve"   # "off", "approve" or "auto"
max_depth = 3           # levels below the card a person started
max_parts = 5           # cards in one plan
max_cards = 20          # cards created below one starting card
max_calls = 30          # LLM calls by that card and everything below it
```

- All but `max_parts` count over the whole tree, so splitting further never buys more.
- A call is counted before it is made, so a crash gives nothing back. When the calls are used up,
  the card is blocked and says so. Running the starting card again begins a new tree.
- Each card keeps its limit of 3 attempts. Getting results starts a new count, since delegating is
  not failing; `max_calls` still bounds the total.
- An agent that may not delegate, because of the mode or the depth, is not told that it can.
- A part whose prompt repeats that of a card above it is refused. This catches the simplest
  loop, not a reworded one; the other limits are for those.
- Titles are limited to 200 bytes and prompts to 8 KiB. Results are cut to 4 KiB each for the
  parent, with a note saying so. The card keeps the whole result.

## Running a card when others are done

A separate, smaller feature that uses the same step: when a card is done, the board looks for what
may go on. A run requested with `run_when_ready` waits until every card in `depends_on` is done and
is then queued, once, in the name of the person who asked. Moving the card by hand or cancelling
ends the wait. It is never on by default.

## Contract changes

`wyrtloom.kanban` 0.5.0, with defaults so that other boards still compile:

```rust
/// On `Question`: the split to approve. `None` for an ordinary question.
pub plan: Option<Plan>

pub struct Plan { pub parts: Vec<Part>, pub limits: Limits }
pub struct Part { pub title: String, pub prompt: String }

/// On `Task`.
pub parent: Option<TaskId>,
pub waiting_for: Vec<TaskId>,   // children of the current split that are not done

/// Create the children of a running card and leave it waiting (`auto` mode).
fn delegate(&self, id: TaskId, actor: ActorId, plan: Plan, checkpoint: Checkpoint) -> Result<Vec<TaskId>, KanbanError>;
/// Count one LLM call against the tree. Refused once the limit is reached.
fn charge_call(&self, id: TaskId, limit: u32) -> Result<(), KanbanError>;
/// Cancel a waiting card and everything below it.
fn cancel(&self, id: TaskId, actor: ActorId) -> Result<(), KanbanError>;
/// Levels below the card a person started; `None` if the board cannot delegate.
fn depth(&self, id: TaskId) -> Result<Option<u32>, KanbanError>;
/// Request a run once the dependencies are done.
fn run_when_ready(&self, id: TaskId, actor: ActorId, prompt: Option<String>) -> Result<(), KanbanError>;
```

- `answer` accepts `Chose("approve")` only for a question with a plan, and creates the children in
  the same transaction. It checks the limits again, because the tree may have grown since.
- `limits` is set by the host from its config and saved with the plan, never taken from the model.
- Each split has an id, kept on the parent and its children. A child of an earlier, cancelled
  split can therefore not resume the parent.
- `ask` refuses a plan that breaks the limits, so a person is never shown one that cannot be approved.
- `cancel` also takes back a run that is queued or waits for dependencies.
- A part whose split was cancelled can be run again by a person. It is then a starting card.
- A board without support refuses to delegate, and the agent is not offered it.

HTTP: `POST /api/tasks/:id/answer` takes the action `approve`, and `POST /api/tasks/:id/cancel` is
new. Both need Operator. The dashboard shows the plan in full before it can be approved, links
parents and children, and shows progress on the parent.

## Security review

| Threat | Handling |
|---|---|
| A card multiplies without end | Depth, cards and calls are limited per tree, by the board, in the transaction that creates the cards |
| Running cost while nobody looks | Every split needs approval by default, and calls are capped in any mode |
| The plan changes between reading and approving | The approval names the question, which holds the plan. A new plan is a new question |
| A title looks harmless but its prompt is not | The approval screen shows every prompt in full, as plain text labelled as the agent's words |
| An approval is sent twice, or by two people | Only the first finds the question open |
| A child has more rights than its parent | Same provider, profile and policy. A plan has no field for any of them |
| A child's result gives the parent orders (prompt injection) | Results are sent as JSON data that the host labels as output from other agents. **This lowers the risk and does not remove it** |
| Model output passes as the Operator's words | Until now only an Operator's text became a user message. Results must also use that role, as providers offer no other, so the label is written by the host and the result is escaped inside it |
| A late child wakes a parent that has moved on | The id of the split must match |
| A crash between finishing a child and resuming the parent | Both are one transaction |
| Nobody can tell who started a card | Its history names the parent and the Operator who approved, or the agent in `auto` mode |
| Someone switches to `auto` | Only by editing `wyrtloom.toml`, which dashboard admins can do; it applies at the next start |

### Limits of this design

- **With Hermes, `auto` lets agents start other agents that run commands, with nobody watching.**
  One call may last 15 minutes, so 30 calls can be hours of work. Keep `approve` there.
- **An approver can be worn down.** Many plans in a row invite approving without reading. The
  limits hold regardless.
- `max_calls` counts calls, not tokens or money.
- A running child cannot be interrupted, here or for any card.
- What Hermes delegates to its own sub-agents is invisible to the board and to these limits.
- **The model must cope.** Small local models plan badly. Ollama also ran with a 4096-token context in
  our tests, which five results of 4 KiB overflow, so local use needs a larger context or fewer parts.

## Not included

Cards still run one at a time: this splits work up and does not speed it up. Running them together
needs the locks and Git branches of Appendix C first, or two agents could edit the same file. The
orchestrator that revives stalled cards, and a choice of model or profile per card, are also left out.

## Tests

Tests that matter most: a tree stops at each limit; a crash at every step leaves a consistent board;
a cancelled split never resumes its parent; two approvals create one set of cards; a question card
from before the upgrade still works.
