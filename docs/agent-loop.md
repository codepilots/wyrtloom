# Agent loop: several tools in one run

**Status: built** (2026-12-12), except tools from plugins (see [What is left](#what-is-left)).

An agent that works on files used to get them, reply once, and end. Now it works in steps: it asks for one or
more tools, the host runs them and sends back all the results, and it goes on until it is done.

## Trial before building

Two tasks in a six-file project, four runs each, with local models on this machine. Task 1 changes one
word that has to be found first. Task 2 changes a tax rate in code, a test and the docs.

| Model | Changes in the last reply: task 1 / 2 | Edits as a tool: task 1 / 2 |
|---|---|---|
| `llama3.2:3b` | 3 / 0 | 0 / 0 (says it is done without doing anything) |
| `granite4:3b` | 4 / 0 | 4 / 1 |
| `qwen3.5:4b` | 2 / 0 | 3 / 4 (one run timed out) |

So edits are a tool: the model sees a failed edit and corrects it. The sample is small, but it shows that the
model matters as much as the loop. `llama3.2:3b`, the shipped default, is not up to it.

**As built**, through the whole program, in a project of 32 files, with a third task that renames a function in
five files:

| Model | One word | Tax rate | Rename |
|---|---|---|---|
| `upstage/solar-mini-4-5:free` (Nous) | 4 of 4 | 4 of 4 | 4 of 4 |
| `granite4:3b` (local) | 2 of 2 | 1 of 2 | 0 of 2 |
| `qwen3.5:4b` (local) | 1 of 1, in 216 s | not run | not run |

## Decisions

| Question | Choice | Why |
|---|---|---|
| How does an agent ask for tools? | A new reply, `use`, next to `done`, `blocked` and `delegate` | Works with every provider, and a JSON Schema holds Ollama and Nous to it. Without one, Solar Mini often fell back to a tool format of its own |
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
| `read` | Returns a file, or the part of a long one that starts at a given line |
| `edit` | Replaces a text that occurs once, and returns the new text around it |
| `write` | Creates or replaces a file |
| `delete` | Removes a file |
| `skills`, `skill` | Find a [skill](skills.md), and open one or one of its files. Only offered if there are any for the project |

- `search` and `read` cover `files` and `reads`; the others that change something cover only `files`.
- Because an agent can look things up, a card may name a folder of any size. The limit of 20 files and 64 KiB
  then applies to what is sent at the start, not to what is named.
- Each change is committed to the card's branch at once, so a question, a limit or a stop loses nothing.
- The steps themselves are kept in memory only. A run that goes on later is shown the files as they are then.
- **Done without a change:** if the card has files to change and none did, the agent is told so once and
  goes on. A second `done` is accepted. If it has no reply left to be told in, a person is asked.

## Limits

`[agent]` in `wyrtloom.toml`:

| Key | Default | Meaning |
|---|---|---|
| `max_steps` | 12 | Model calls in one run. On the last, only `done` and `blocked` are allowed |
| `max_tools` | 8 | Tools in one step |

- One result is cut at 16 KiB and one step's results at 48 KiB, less for a model with little context, and the agent
  is told. One file may be up to 1 MiB, and a search returns at most 100 lines.
- Each step counts towards `max_calls` in `[delegation]`, also when splitting is off. Its default went from 30 to 100.
- An unusable reply is sent back with what is wrong. Three in a row end the run.
- The same step three times in a row ends the run.
- A run that ends at one of these limits asks a person, who can let it go on. Only using up `max_calls` blocks the card
  until it is continued or run anew, which counts from zero.
- **Context:** Ollama uses 4096 tokens unless told otherwise and silently drops the oldest text. `[provider]
  context_tokens` (default 8192) sets it, and the host drops old tool results first, leaving a note. Set it higher for
  a hosted model, or much less is sent at once than it can take.
- **Stop** works on any running card. It takes effect after the current model call, whose reply is not carried out. The
  card can go on later.

## Security review

| Threat | Handling |
|---|---|
| A file tells the agent to do something else | Results are sent as data. Whatever it does, it can reach only the card's files and branch, and a person sees the diff |
| It reads secrets in the project and sends them away | It reads only what the card names, and no tool can send anything. The provider does see what is read, as now |
| A later tool adds network access or runs code | Those are plugins with their own capability, off by default, and need a design of their own first |
| It loops and runs up cost | Steps, calls, repeats and result sizes are limited, and a person can stop it |
| A tool's result passes for a person's words | Results are labelled by the host and sent as JSON, which cannot close the label |
| An agent with its own terminal | Hermes has a loop of its own, so this one is off for providers that can run commands |

## What you see

A card lists its steps while it runs: which tools it used, on what, and whether each worked. The model's full replies are
there too. File contents that were read are not stored again.

## What is left

Tools from plugins in general. One exists: checking a project's tests, which adds the tools `check`, `run` and `explain`. See
[checks.md](checks.md).
