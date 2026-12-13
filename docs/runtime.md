# The runtime and its frontends

`wyrtloom serve` is the one process that runs tasks. It owns the board, the call log and the LLM
provider. A frontend, such as the dashboard, is a plugin the host loads: it shows the core's state
and records what people ask for. It never runs an agent and never opens the core's storage.

```
 browser ── HTTP ──▶ dashboard plugin ──┐ request_run / get / list
                                        ▼
                                  KanbanBoard  (owned by the host)
                                        ▲
              worker ── next_run ───────┘──▶ Pipeline ──▶ LLM provider
```

`wyrtloom` with no arguments still runs the one-shot demo and starts no frontend.

## Running a task

1. A frontend calls `KanbanBoard::request_run(task, actor, prompt)`. In one transaction the board
   moves the task to `Ready` (from `Backlog`, `Todo`, `Ready` or `Blocked`), stores the prompt and
   marks the request. Unfinished dependencies or any other state refuse it.
2. The worker polls `next_run()`, which returns the oldest requested task that is `Ready` and
   unclaimed. It does not consume the request.
3. `Pipeline::execute` claims the task and runs it. Leaving `Ready` is what clears the request, so
   a crash before the claim loses nothing, and a person moving the task away cancels it.
4. `KanbanBoard::complete` stores the result and moves the task to `Done` together.

Only tasks with a request are run. A task that merely sits in `Ready` is left alone, so starting the
runtime on an existing board never spends money by itself.

A blocked task stays `Blocked` with the agent's question. An answer continues the conversation
([blocked-agent-replies.md](blocked-agent-replies.md)); requesting a run starts over, and any run that has ended can be continued.

## Which provider runs a card

`[provider]` is the usual one. Others are named in the config:

```toml
[[provider_choice]]
id       = "large"
name     = "nous"
base_url = "https://inference-api.nousresearch.com/v1"
model    = "Hermes-4-405B"
context_tokens = 131072
```

The plugin of each must be enabled, and its host allowed for that plugin and in `[security]`. Then a card can be given to one, when it is created or in its
details while it does not run. Each choice has its own context size. `GET /api/providers` lists them, and `PUT /api/tasks/:id/provider` changes a card's (Operator).

- **A card that names a provider which is gone is blocked,** and not run by another: you may have chosen it for what it costs or who sees your code.
- **A choice can have several providers of one model,** used in order as each is used up or reaches your limit: see [choosing-models.md](choosing-models.md).
- Parts of a card use the provider of that card. A plugin's card can name one.
- The board records who changed it.
- With Hermes as a choice, whoever may run cards can run commands on this computer, as Hermes has a terminal.

## What the model replied

Every reply is kept word for word in the call log (`[storage] logger_db`), up to 256 KiB each, also when it
could not be used. Operators see a card's replies on the card. A reply can repeat anything the agent was
shown, project files included, and stays until the database is removed. What was sent is not kept.

## After a crash

A task the worker left `Running` is moved to `Blocked` at the next start, with the reason
"interrupted". It is not re-run automatically: a task that brings the worker down would do so again
each time, and a half-finished call may already have been billed. The worker only touches tasks it
started itself, told by its agent id in the history. A task it had claimed but not yet started goes
back to `Backlog`.

`[worker] parallel` starts several workers, each with an agent id of its own (`agent:wyrtloom-worker`,
`…-2`, and so on). They share a board safely because claiming is atomic. Recovery runs once, before any
of them starts, and covers the whole family.

That is safe only with one process per board, so `serve` holds an exclusive lock on
`<kanban_db>.worker.lock` and refuses to start if another process has it. The operating system
releases it when the process ends, however it ends.

## The frontend contract

`wyrtloom.frontend` 0.2.0 (`core/src/frontend.rs`): `Frontend::serve(CoreHandles)` runs until it
fails. The handles are the board, a read-only view of the call log, the
workspace if projects are set up ([git-and-locks.md](git-and-locks.md)), and the config path. Frontends are
optional, and the runtime works without one. If the frontend or the worker stops, the process
exits with an error rather than carrying on half alive.

## Security review

| Threat | Handling |
|---|---|
| The web layer can spend money or leak prompts by calling the LLM | It is handed no provider; it can only request a run, as an Operator |
| A frontend forges call-log entries | It gets `CallHistory`, which can only read |
| Starting the runtime runs old `Ready` tasks | Only explicit requests run |
| A crashing task loops and burns money | Interrupted tasks are blocked, not retried |
| Two workers run one task, or one "recovers" the other's | The claim is atomic; a file lock allows one process per board, and its workers have separate ids |
| The dashboard is exposed by a config edit | Its bind address is a `network` capability, so `[security]` must allow it as well, and the plain-HTTP guard still applies |
| A one-time audit enrolment flag is left on in the config | It is not a setting; it is an action of the provisioning command |

### Limits

- The dashboard shares a process with the runtime, so a memory-safety bug in it could reach the
  provider's key. Nothing in its code is given the key.
- Anyone with the Viewer role can read prompts and results, as they can already read titles.
- Dashboard admins can still edit `wyrtloom.toml` through `PUT /api/config`.
- The dashboard keeps its own users, sessions and audit chain. The host's boot decisions are
  not in that chain.
- One task runs at a time.
