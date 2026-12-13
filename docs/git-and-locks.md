# Git branches and file locks

**Status: built** (2026-12-12). Follows Appendix C of the `Specification`: artifact-level
locks, and a Git branch per agent. Running cards in parallel depends on it.

A card can be given a project and the files it may change. Its work goes on a Git branch of its own,
no other card can change those files in the meantime, and a person merges the result.

## Where we start from

- **Agents did not edit files before this.** They returned text. The one exception is Hermes, through its own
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
5. The host commits to the card's branch, and makes the agent's steps into one commit, so that only what is
   shown gets merged. The card is `Blocked` with a question that names the
   commit, and shows the diff. So `Done` always means merged.
6. An Operator chooses:

   | Choice | Effect |
   |---|---|
   | Merge | Merged into `wyrtloom/main`, the card is `Done`, locks released, the card's branch removed |
   | Discard | The card is stopped and its locks released. The branch stays until you delete it or run the card again |
   | Send back, with guidance | The agent goes on from its own changes. Locks stay |

A card without a project works as it does now, and takes no locks.

### Dependencies

A card that depends on one with a project waits until that one is **merged**, since only then is it
`Done`. It would otherwise start without that work. Discarding leaves it waiting. Skipping the card
marks it done without its changes.

### Splitting a card

- A part names its own `files`, which must lie within its parent's. The approval shows them.
- Parts start from the parent's branch and are merged into it as they finish, without asking again.
  The parent stays locked against everyone else, and a person merges the whole once.
- A part without files changes none and answers in text. The approval says so.
- Parts with separate files may run together. Parts that share a file run one after the other.

### Keeping up with your branch

Before a card starts, new commits on the project's `base` are merged into `wyrtloom/main`. If they
conflict, cards of that project stop with a message until a person resolves it in Git.

A branch that is checked out somewhere is never moved, as every file there would then look changed. To
try out `wyrtloom/main`, use `git switch --detach wyrtloom/main`.

## Lock rules

- Two locks conflict if the paths are equal or one contains the other. Paths are compared without
  regard to case, since some file systems ignore it.
- A card does not conflict with the cards above it in its tree.
- A waiting card also holds back later cards that want the same files. One that needs a whole folder
  would otherwise never get its turn.
- Locks are taken in the transaction that claims the card, so two workers cannot both get them.
- A card with an open question, or waiting for its parts, keeps its locks, as it can go on. One that was
  stopped, failed or interrupted gives them up. Running it again starts over from `wyrtloom/main`; continuing it takes them again and
  goes on with its branch. If another card changed the same lines meanwhile, the merge is refused as a conflict.
- Parts queue only among themselves. A card outside waits for their parent, so waiting for that card
  in turn would never end.
- Reading takes no lock. All contents come from one commit, so a card never sees half a change.

## Configuration

```toml
[[project]]
name = "wyrtloom"
path = "/home/me/wyrtloom"   # an existing Git repository
workspace = "wyrtloom-workspace-git"   # this one, if left out
settings = { base = "main" }           # followed, never written to
```

With tools ([agent-loop.md](agent-loop.md)) an agent can look into more than it is sent.

Off until a project is listed. It also needs `allow_git = true`. A project that cannot be used, for example because its folder is gone, is switched off alone. Folders without Git have
a plugin of their own: [workspaces.md](workspaces.md). At most 20 files and 64 KiB are sent
to a card, and 64 KiB taken back.

## Contract changes

- **`wyrtloom.kanban` 0.6.0:** `Task` and `NewTask` gain `work` (project, files, reads), and `Task`
  also `holds_files` and `waiting_for_files`. `Question` gains `changes` (commit, result), and a part of
  a plan `files` and `reads`. `next_run` passes over cards whose files are held, `claim` takes the
  locks, and the new `accept_changes` marks a merged card done.
- **`wyrtloom.frontend` 0.2.0:** the handles include the workspace.
- **`wyrtloom.workspace` 0.1.0, new:** `open` a branch, `read` files, `commit` changes, `diff`,
  `merge`. The first implementation is `wyrtloom-workspace-git`, in a repository of its own like the
  other plugins. It runs the `git` program.
- **HTTP:** `POST /api/tasks` takes `work`; `GET /api/projects`, `GET /api/tasks/:id/changes` and
  `POST /api/tasks/:id/merge` are new. Sending back and discarding are answers like any other.
  Merging and answering need Operator.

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
| Harmful code is merged | A person sees the full diff, with invisible characters marked, and is told if it was cut (over 512 KiB). Nothing is run |
| A `.gitattributes` file hides changes from the diff | Attributes of the project are not applied, and every file is shown as text |
| The branch changes between reading and merging | The merge names the commit that was shown |
| Someone adds a project to read other code | Only through `wyrtloom.toml`, which dashboard admins can edit; applies at the next start |

## Limits of this design

- **Nothing is compiled or tested** unless [checks](checks.md) are on, for Python projects. Broken code otherwise looks like any
  other diff. Run your tests on `wyrtloom/main` before taking it over.
- **Locks do not see meaning.** Two cards can change different files and still break each other. The plugin
  `wyrtloom-recheck-merged` tests the merged work again.
- **Locks do not bind a Hermes terminal.** Hermes can take part by replying with changes, but what it
  does with its own tools goes around branches and locks.
- **Large files do not fit.** Small local models with a 4096-token context cope only with short ones.
- **Small models split badly.** In our trial `llama3.2:3b` edited files well, but left the files out of
  its parts and then gave an unusable answer. A split with files has only worked in automated tests.
- Merge drivers set up in your own Git configuration do apply.
- Unmerged cards hold up others that need the same files. That is the price of not having conflicts.

## Managing projects

An Admin adds, edits and removes projects on the dashboard's Projects page. Changes are checked against
the repository, apply at once, and are saved to `wyrtloom.toml` with its comments kept.

- **Turning projects on needs a restart**, because capabilities are granted at boot.
- A project cannot be edited or removed while a card has work under way on it.
- A card names files and folders. `.` is the whole project, and `*` is refused, as it would be taken literally.
- Names are fixed, as cards refer to them. Removing a project leaves its repository and branches alone.
- One repository cannot be two projects: locks go by project and would not hold between them.
- If a project's folder is moved or deleted, the host does not start and says which one. Correct it in
  `wyrtloom.toml`.

## Running cards together

`[worker] parallel` sets how many cards run at once, 1 by default and 8 at most. Each worker has an
agent id of its own, and recovery after a crash covers all of them, also those no longer configured.
With a provider that can run commands, such as Hermes, the host refuses to start unless it is 1.

## Tests

Tests that matter most: overlapping cards never run together; a waiting folder gets its turn; a crash
at every step leaves board and branches consistent; no reply can change a file outside its list, or
the user's checkout.
