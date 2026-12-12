# Agent loop: several tools in one run

**Status: design, awaiting approval** (2026-12-12). Nothing here is built.

Today an agent gets its files, replies once, and the run ends. Here it works in steps: it asks for one or
more tools, the host runs them and sends back all the results, and it goes on until it is done.

## Trial

Two tasks in a six-file project, four runs each, with local models on this machine. Task 1 changes one
word that has to be found first. Task 2 changes a tax rate in code, a test and the docs.

| Model | Changes in the last reply: task 1 / 2 | Edits as a tool: task 1 / 2 |
|---|---|---|
| `llama3.2:3b` | 3 / 0 | 0 / 0 (says it is done without doing anything) |
| `granite4:3b` | 4 / 0 | 4 / 1 |
| `qwen3.5:4b` | 2 / 0 | 3 / 4 (one run timed out) |

So edits are a tool: the model sees a failed edit and corrects it. The sample is small, but it shows that the
model matters as much as the loop. `llama3.2:3b`, the current default, is not up to it.

## Decisions

| Question | Choice | Why |
|---|---|---|
| How does an agent ask for tools? | A new reply, `use`, next to `done`, `blocked` and `delegate` | Works with every provider, and the JSON Schema already holds Ollama to it |
| Where do the file tools live? | In the core, on top of the workspace plugin | The core decides what a card may touch, so no tool can skip the check |
| Where do other tools live? | Each in a plugin, behind a new contract `wyrtloom.tools` | Each then has its own permission and can be turned off |
| What may it see and change? | What the card names, as now | The loop gives an agent no new access |
| Who approves? | A person merges the whole diff, as now | Steps need no approval, as they only reach the card's own branch |

## Flow

1. The agent is sent the task, the paths of its files, and their contents if they are small.
2. It replies with one or more tools:

   ```json
   {"status":"use","tools":[
     {"tool":"search","text":"TAX"},
     {"tool":"read","path":"src/price.py"}]}
   ```
3. The host runs them in order and sends all the results as JSON data. A failed tool returns its error, and
   the others still run.
4. This repeats until `done`, `blocked`, `delegate` or a limit.

| Tool | Does |
|---|---|
| `list` | Names the files in a folder |
| `search` | Finds lines that contain a text. Plain text, so no pattern can be made to run forever |
| `read` | Returns a file |
| `edit` | Replaces a text that occurs once, and returns the new text around it |
| `write` | Creates or replaces a file |
| `delete` | Removes a file |

- `search` and `read` cover `files` and `reads`; the others that change something cover only `files`.
- Because an agent can look things up, a card may name a folder of any size. The limit of 20 files and 64 KiB
  then applies to what is sent at the start, not to what is named.
- Each step that changes files is committed to the card's branch, so a question or a pause loses nothing.
- **Done without a change:** if the card has files to change and none did, the agent is told so once and
  goes on. A second `done` is accepted.

## Limits

`[agent]` in `wyrtloom.toml`:

| Key | Default | Meaning |
|---|---|---|
| `max_steps` | 12 | Model calls in one run. On the last, only `done` and `blocked` are allowed |
| `max_tools` | 8 | Tools in one step |

- One result is cut at 16 KiB and one step's results at 48 KiB, and the agent is told.
- Each step counts towards `max_calls` in `[delegation]`, also when splitting is off.
- Three unusable replies end the run, as now. A step that works resets the count.
- The same step three times in a row ends the run.
- **Context:** Ollama uses 4096 tokens unless told otherwise and silently drops the oldest text. `[provider]
  context_tokens` (default 8192) sets it, and the host drops old tool results first, leaving a note.
- **Stop** works on a running card, between steps. Today a running card cannot be stopped.

## Security review

| Threat | Handling |
|---|---|
| A file tells the agent to do something else | Results are sent as data. Whatever it does, it can reach only the card's files and branch, and a person sees the diff |
| It reads secrets in the project and sends them away | It reads only what the card names, and no tool can send anything. The provider does see what is read, as now |
| A later tool adds network access or runs code | Those are plugins with their own capability, off by default, and need a design of their own first |
| It loops and runs up cost | Steps, calls, repeats and result sizes are limited, and a person can stop it |
| A tool's result passes for a person's words | Results are labelled by the host and sent as JSON, which cannot close the label |
| An agent with its own terminal | Hermes has a loop of its own, so this one is off for providers that can run commands |

## What you would see

A card lists its steps: which tools it used, on what, and whether each worked. The model's full replies are
there as now. File contents that were read are not stored again.

## Build order

1. The loop and the file tools, with `list` and `search` added to the workspace contract.
2. Limits, context size, and stopping a running card.
3. The steps on the card in the dashboard.
4. The `wyrtloom.tools` contract, together with the first plugin that needs it. I suggest running the
   project's tests, in a sandbox without network. That gets its own design.

Tests that matter most: a tool cannot reach a path outside the card through any spelling, a failed edit changes
nothing, every limit ends the run cleanly, and a paused run goes on with its earlier changes.
