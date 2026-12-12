# Git branches and file locks

**Status: approved, being built** (2026-12-12). Follows Appendix C of the `Specification`: artifact-level
locks, and a Git branch per agent. Running cards in parallel depends on it.

A card can be given a project and the files it may change. Its work goes on a Git branch of its own,
no other card can change those files in the meantime, and a person merges the result.

## Where we start from

- **Agents do not edit files today.** They return text. The one exception is Hermes, through its own
  terminal, which Wyrtloom does not control.
- The Hermes API has no field for the folder a run works in (checked in `2e0157dd93`). Wyrtloom
  therefore cannot tie a Hermes run to a branch.

So this is also the feature that lets agents change files at all.

## Main decisions

| Question | Decision | Why |
|---|---|---|
| Who writes the files? | The host. An agent gets file contents and replies with changes | Works with every provider, needs no shell, and the host can check every path |
| Where are they written? | Straight into Git as commits, with no working folder | Your checkout is never touched, and path tricks and symlinks have no folder to escape from |
| What is locked? | Files or folders, named on the card before it runs | A lock found out about halfway could deadlock. All are taken at once, or none |
| How long is a lock held? | From the start of the run until the branch is merged or discarded | Released any earlier, the next card would start without the change and conflict with it |
| Who merges? | An Operator, after seeing the diff | Model output should not reach shared code unread |
| Merged into what? | A branch of its own, `wyrtloom/main`, never yours | You choose when the work reaches `main`, with your usual tools |

## Flow

1. A person creates a card with a project, the files it may change (`files`) and, if needed, files
   it may only read (`reads`).
2. The card is queued. The worker takes the oldest card whose files are free. The others show
   "waiting for files held by card X".
3. The host starts the branch `wyrtloom/card-<id>` from `wyrtloom/main` and sends the agent the
   contents of its files as JSON data.
4. The agent replies `done` with its changes:

   ```json
   {"status":"done","result":"…","files":[
     {"path":"src/a.rs","edits":[{"find":"…","replace":"…"}]},
     {"path":"src/new.rs","content":"…"},
     {"path":"src/old.rs","delete":true}]}
   ```

   `find` must occur exactly once. A change that does not apply, or is outside `files`, is a failed
   attempt, like any unusable reply.
5. The host commits to the card's branch. The card is `Done`, "waiting to be merged", and shows the diff.
6. An Operator chooses:

   | Choice | Effect |
   |---|---|
   | Merge | Merged into `wyrtloom/main`, locks released |
   | Discard | Locks released. The branch is kept until the card is archived |
   | Run again, with guidance | The agent changes its own branch further. Locks stay |

A card without a project works as it does now, and takes no locks.

### Dependencies

A card that depends on one with a project waits until that one is **merged**, not just done. It would
otherwise start without the work it depends on. Discarding leaves it waiting, and the card says so.

### Splitting a card

- A part names its own `files`, which must lie within its parent's. The approval shows them.
- Parts start from the parent's branch and are merged into it as they finish, without asking again.
  The parent stays locked against everyone else, and a person merges the whole once.
- Parts with separate files may run together. Parts that share a file run one after the other.

### Keeping up with your branch

Before a card starts, new commits on the project's `base` are merged into `wyrtloom/main`. If they
conflict, cards of that project stop with a message until a person resolves it in Git.

## Lock rules

- Two locks conflict if the paths are equal or one contains the other. Paths are compared without
  regard to case, since some file systems ignore it.
- A card does not conflict with the cards above it in its tree.
- A waiting card also holds back later cards that want the same files. One that needs a whole folder
  would otherwise never get its turn.
- Locks are taken in the transaction that claims the card, so two workers cannot both get them.
- A blocked card keeps its locks, because its work is unfinished. Stopping it discards the work.
- Reading takes no lock. All contents come from one commit, so a card never sees half a change.

## Configuration

```toml
[[project]]
name = "wyrtloom"
path = "/home/me/wyrtloom"   # an existing Git repository
base = "main"                # followed, never written to
```

Off until a project is listed. It also needs `allow_git = true`. At most 20 files and 64 KiB are sent
to a card, and 64 KiB taken back.

## Contract changes

- **`wyrtloom.kanban` 0.6.0:** `Task` gains `project`, `files`, `reads`, `commit`, `merged` and
  `waiting_for_files`. `next_run` skips cards whose files are held, and `claim` takes the locks.
  `merged` and `discard` release them.
- **`wyrtloom.workspace` 0.1.0, new:** `open` a branch, `read` files, `commit` changes, `diff`,
  `merge`. The first implementation is `wyrtloom-workspace-git`, in a repository of its own like the
  other plugins. It runs the `git` program.
- **HTTP:** `POST /api/tasks` takes the new fields; `GET /api/tasks/:id/diff`, `POST …/merge` and
  `POST …/discard` are new. Merging and discarding need Operator.

### Crashes

Git and the board cannot change in one transaction, so Git goes first, and each step can be repeated:
a commit the board does not know of is replaced by the next run, and merging a branch that is already
merged only records it. Branches move only if they are still where the host last saw them.

## Security review

| Threat | Handling |
|---|---|
| An agent writes outside its files (`../`, `.git/config`) | Paths are checked against `files`; Git refuses these as well |
| Reading secrets such as `.env` | Only files committed to Git can be read. **A committed secret can be**, and goes to the provider |
| Git runs a repository's hooks | Turned off for every command |
| A symlink or submodule leads elsewhere | Neither is followed, read or written |
| A file name is taken for a Git option | Names are passed after `--` or on standard input, never through a shell |
| File contents give the agent orders | Sent as labelled data. **This lowers the risk and does not remove it** |
| Harmful code is merged | A person sees the full diff, with invisible characters marked. Nothing is run |
| The branch changes between reading and merging | The merge names the commit that was shown |
| Someone adds a project to read other code | Only through `wyrtloom.toml`, which dashboard admins can edit; applies at the next start |

## Limits of this design

- **Nothing is compiled or tested.** Agents cannot run commands, so broken code looks like any other
  diff. Run your tests on `wyrtloom/main` before taking it over.
- **Locks do not see meaning.** Two cards can change different files and still break each other.
- **Locks do not bind a Hermes terminal.** Hermes can take part by replying with changes, but what it
  does with its own tools goes around branches and locks.
- **Large files do not fit.** Small local models with a 4096-token context cope only with short ones.
- Unmerged cards hold up others that need the same files. That is the price of not having conflicts.

## Build order

1. Board and core: fields, locks, waiting, dependencies.
2. The Git plugin, and the pipeline that sends files and commits replies.
3. Dashboard: choose project and files, see the diff, merge, discard.
4. Several workers at once: `[worker] parallel = 1` by default. Recovery after a crash must then tell
   workers apart. With Hermes tools enabled it stays at 1.

Tests that matter most: overlapping cards never run together; a waiting folder gets its turn; a crash
at every step leaves board and branches consistent; no reply can change a file outside its list, or
the user's checkout.
