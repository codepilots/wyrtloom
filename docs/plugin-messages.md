# Messages between plugins

**Status: built** (2026-12-12), with [ten plugins](#the-ten-plugins) that use it. Not built: live updates of the dashboard, and telling a listener that it
missed messages. Nothing is agreed to by itself: each plugin starts to hear something only after a person's yes.

A plugin says which messages it publishes and which it listens for. The host connects them. Neither the core nor the publisher has to know
who listens. There are two kinds:

| | Announcement | Checkpoint |
|---|---|---|
| Says | "This happened" | "May this go ahead?" |
| Publisher waits | No | Yes, up to a limit it declares |
| If a listener fails | The publisher does not notice. The listener gets the message again | What the publisher declared: hold, or go on |
| Good for | Notifications, live pages, follow-up work | Tests, reviews, secret scans, approvals |

In code a checkpoint is a `Gate`, as `Checkpoint` already means a card's saved conversation. For now only the core can publish one.

## Main decisions

| Question | Decision | Why |
|---|---|---|
| Who defines the messages? | Whoever publishes them, in code. The core defines only the format and its own messages | New plugins need no change in the core |
| What may a message carry? | Ids, numbers, flags and words from a fixed list. **There is no kind for free text** | Every listener can read it. Contents stay behind the board and workspace, which have their own rules |
| How are messages kept? | In the board's database, written together with the change they report | A change without its message, or the reverse, cannot happen |
| How often does one arrive? | At least once, in order for each listener | "Exactly once" cannot be promised across a crash. Listeners get a stable id to recognise repeats |
| Who wins if answers differ? | The strictest. Only a person overrides an objection | One plugin must not cancel another's |
| What does silence mean? | The publisher must say. For a required listener it always holds the work | A crashed scanner must not look like a pass |
| Are the Python checks required? | Yes, wherever checks are on (decided by the user) | Work that could not be checked already needs a second yes today |
| May a plugin hold work for good? | No. A person can always override, and it is recorded (decided by the user) | A faulty plugin must not lock work away |
| May a plugin call a model? | No, except a provider. It proposes a card (decided by the user) | Every call is then on the board, in the log and within the limits |
| May a plugin create cards? | It may propose them. The board creates them, by the same route as an agent's split | The limits and the approval stay in one place |
| May a plugin listen to everything? | No. It names each message | Otherwise nobody could tell what they agree to |
| Does everything become a message? | No. If one particular plugin must do something, it stays a direct call | Reading a file or running the agent's program has one right receiver |

## What a plugin declares

Next to `settings()`, in the plugin's catalog entry:

```rust
pub fn messages() -> Messages {
    Messages {
        publishes: vec![
            Topic::announces("tests.failed", (1, 0), "Tests fail on the merged work.")
                .with("card", Kind::Card)
                .with("project", Kind::Project)
                .with("failed", Kind::Number),
        ],
        listens: vec![
            Listen::answers("work.finished", (1, 0), "Runs the project's tests."),
            Listen::to("work.merged", (1, 0), "Runs all tests on the merged work."),
        ],
        uses: vec![Right::Cards, Right::Work],
    }
}
```

Kinds: `Card`, `Project`, `Commit`, `Number`, `Flag`, `Choice(words)`.

- A checkpoint also declares how long it waits and what silence means: `.waits(minutes, Silence::Hold)` or `Silence::GoOn`. There is no default.
- **Versions** follow the rule for contracts: same major number, and the publisher's minor number at least the listener's. Adding a field
  raises the minor number. Removing one or changing what it means raises the major number.
- Two plugins may publish the same topic, such as two kinds of workspace, only if they define it alike. Otherwise the host does not start.
- Names starting with `card.` and `work.` belong to the core.
- **`uses`** is what else the plugin needs from the host. A person agrees to each:

| Right | In the config | Lets a plugin |
|---|---|---|
| `Cards` | `cards` | Read cards, with what was asked and answered |
| `Work` | `work` | Read what agents changed |
| `Tests` | `tests` | Run a project's tests |
| `Propose` | `propose` | Put cards on the board. They wait until a person runs them |
| `Ask` | `ask` | Run cards of its own to judge finished work, which costs model calls |

### The core's own messages

| Topic | Kind | Carries | When |
|---|---|---|---|
| `card.changed` | Announcement | card, state | A card moves, including to Blocked |
| `work.finished` | Checkpoint: waits 15 minutes, then goes on without those that are not required | card, project, commit | The agent says it is done, before anyone is asked to merge. Not for parts: their work is judged with the whole |
| `work.merged` | Announcement | card, project, commit | A person merged a card's work |

The tests belong to `work.finished` and not to the moment of merging. Then the agent still has its conversation, and nobody waits for tests after
pressing Merge. Merging only looks at the answers already given **for that exact commit**.

## Connecting them

At startup the host compares all declarations:

| It finds | It does |
|---|---|
| A listener for a topic nobody publishes, or of another major version | Starts, and says so in the log and in Settings |
| The same, for a listener you marked as required | Starts, but the work that needs it is held, with the reason |
| A listener nobody has agreed to | Starts with that listener off, and says so |
| A topic nobody listens to | Nothing. That is normal |

What you agreed to is in the config, so a new version of a plugin cannot quietly listen to more. A higher version or a wish to answer needs a new yes:

```toml
[[plugin]]
name    = "wyrtloom-check-python"
listens = [
  { topic = "work.finished", version = "1.0", answers = true, required = true },
]
may = ["cards", "work"]
```

The Settings page shows this for each plugin. A listener that answers is required unless you choose otherwise. Turning on a listener asks first, like the permissions it already
asks about. So does removing "required", or turning off a required plugin.

## The format

```json
{
  "id": "0193…", "topic": "work.merged", "version": "1.0",
  "source": "wyrtloom", "at": "2026-12-12T10:00:00Z",
  "cause": "0193…", "hops": 1,
  "data": { "card": "…", "project": "example", "commit": "badf006…" }
}
```

- The **host** sets everything except `topic` and `data`. A plugin cannot claim to be another, or reset `hops`.
- The names follow [CloudEvents](https://github.com/cloudevents/spec/blob/main/cloudevents/spec.md) where they mean the same (`id`, `source`), so a later
  bridge to another system is easy. We do not claim to conform.
- Data that does not fit the declaration is refused when it is published, and the publisher gets the error.

## Announcements

1. The change and its message are written in one transaction, into a table `messages` beside the cards.
2. Each listener has a thread and a saved position. The position moves on after the listener returns without an error.
3. After an error the host tries again with growing pauses, five times. Then it skips the message, logs it, and shows the listener as failing in Settings.
4. After a restart each listener goes on from its position. A new one starts with what happens from then on, not with the past.
5. Messages are deleted after 30 days. A listener that was off for longer misses those, and is not told.

A listener must not rely on the message for what is true now: by the time it arrives the card may have moved. It looks at the board.

**Loops.** A message published while handling another gets its `cause` and one more hop. After three hops, the limit in the Specification, it is
not published, and the publisher gets the error. A plugin can publish 60 messages a minute. Loops that go through a card are held by the limits on cards, below.

## Checkpoints

Each listener gives one answer:

| Answer | Effect |
|---|---|
| **Pass** | Nothing is in the way |
| **Concern** (reason, advice) | Goes back to the agent while it may still try. After that it is shown, and one click merges |
| **Object** (reason, advice) | The same, but merging it needs a second yes |
| *No answer*, from a required listener | Merging needs a second yes |
| **Ask a card** (a proposed card) | The answer needs a model. See [Cards from plugins](#cards-from-plugins) |
| **Not mine** | For example a project without Python. Nothing is in the way, and the card shows that this listener did not look |

This covers today's results: Good, Weak, and Failing or Not checked.

- **All listeners are asked**, also after one objects, so the agent gets all advice at once. It shares the room that a message to the agent has.
  The limit `send_back` counts for all of them together, so ten listeners do not mean twenty rounds.
- **Answers are saved with the card and the commit.** After a crash, only listeners that have not answered for that commit are asked again.
  An answer for an older commit counts for nothing.
- A person sees who said what, and can override an objection. The board records who did, and the merge commit names the plugins that objected
  (`Wyrtloom-Merged-Despite`).
- **Only the outcome is merged.** Before anyone is asked, the agent's steps are made into one commit. Otherwise a password that an agent wrote and
  took out again would be merged in the steps between, where nobody looks.
- Reason and advice are free text, as people and agents must read them. They go through the same cleaning as check results, are shown as
  text, and reach the agent marked as data.
- A person can stop the card while it waits. The listener is told through `stop`, as checks are today.

## Cards from plugins

**The plugin decides what to ask. The board creates the card, and an agent does the work.** A proposal has a title, a prompt and the files it may read or
change, like a part of a [split](delegation.md). It belongs to the tree of the card that caused it, so `max_depth`, `max_cards` and `max_calls` hold for it, and a chain
of failing tests and new cards ends.

| Kind | Example | The card that caused it |
|---|---|---|
| For an answer | Review these new tests | Waits for the result |
| Follow-up | The merged work fails a test: fix it | Stays Done |

**For an answer.** The worker runs one card at a time, so a checkpoint must not sit and wait for a card: that card could never start.

1. The listener answers "ask a card". The board saves the finished card as waiting, and the worker is free. Other listeners' answers are kept.
2. The new card runs like any other. It sees only its own prompt and files, so a reviewer does not know what the author was thinking.
3. When it is done, the listener is asked again for the same commit, now with that card's result, and gives a final answer. It can ask for one card for each commit.
4. If the card is skipped, is stopped or gives an unusable result, that counts as silence.

A review card may only read. It changes no files, so it never reaches `work.finished`, and reviews are not reviewed.

**A follow-up** is put in Backlog and waits until a person runs it. A plugin can put up three for each message, and a message that comes twice does not bring a
second card. It counts in the tree of the card that caused it, so a chain of repairs ends.

**Permission.** The two kinds are rights of their own, `ask` and `propose`. A person agrees once for each plugin.

The core's own inspection of untested code calls the model directly today. It could become such a card later.

## In code

| Part | Where | Does |
|---|---|---|
| `messages` | core | The format, declarations, and the trait `MessageStore` that a board implements |
| `listener` | core, contract `wyrtloom.listener` 0.1.0 | What a plugin implements, and the `Host` that it is lent |
| `bus` | core, contract `wyrtloom.bus` 1.0.0 | `MessageBus`: carries announcements |
| `hub` | core | Decides who may hear, publish and answer. Asks the listeners and adds up their answers |
| `plugin-bus-tokio` | plugin | Delivers inside one process. The board keeps the messages |

```rust
pub trait Listener: Send + Sync {
    fn start(&self, host: &dyn Host) {}
    fn hear(&self, message: &Message, host: &dyn Host) -> Result<(), ListenError>;
    fn answer(&self, gate: &Message, host: &dyn Host, stop: &dyn Fn() -> bool) -> Result<Answer, ListenError>;
    fn judge(&self, gate: &Message, said: &str, host: &dyn Host) -> Result<Answer, ListenError>;
}
```

All have defaults, so a plugin writes only what it needs. `Host` offers `publish`, `card`, `cards`, `work`, `text`, `test`, `propose` and `wait`. Each call is checked
against what the plugin declared and a person agreed to. For tests there is `listener::FakeHost`, with the feature `testing`.

The old contract 0.1.0, which nothing used, is gone, and `BootstrapBus` with it.

### The checks

`Checker` stays as it is, and the pipeline still calls it directly, as the report goes on the card and into the project. But it follows the same rules: without your
yes to `work.finished`, the Python plugin runs no checks, and then finished work says so and needs a second yes. If it is not required, Failing or Not checked
no longer asks for that second yes.

## The ten plugins

Each is a repository of its own beside this one, named `wyrtloom-…`, and off until you turn it on in Settings.

| Plugin | Hears | Does |
|---|---|---|
| `clock` | – | Announces `clock.tick` |
| `stall-watch` | `clock.tick` | Announces `watch.stalled` for cards that stand still |
| `secret-scan` | `work.finished` (answers) | Objects to passwords and keys. Announces `secrets.found` |
| `protected-paths` | `work.finished` (answers) | Objects if certain files changed, such as CI settings |
| `dependency-guard` | `work.finished` (answers) | Names new packages |
| `review-tests` | `work.finished` (answers) | Has a second agent judge new tests, by a card |
| `recheck-merged` | `work.merged` | Runs the tests again. Announces `tests.failed` or `tests.passed` |
| `fix-tests` | `tests.failed` | Puts a repair card on the board |
| `notify-webhook` | `card.changed`, `watch.stalled`, `secrets.found`, `tests.failed` | Sends a line to a chat |
| `journal` | `work.merged` | Writes a line in a file |

None knows another. They can be combined as you like: without `recheck-merged`, `fix-tests` starts, hears nothing, and Settings says so.

**Trial, 2026-12-12.** All ten were turned on through the Settings page of a throwaway install, with a scripted stand-in for the model and a local address
for notifications. Each did its part, including three in a row: a merge broke two tests, `recheck-merged` found that, `fix-tests` put up a card, and a
notification went out. How well a real model judges tests was tried apart: [checks-research.md](checks-research.md#can-a-second-agent-find-tests-that-confirm-a-bug).

To write one, see [writing-a-plugin.md](writing-a-plugin.md#10-a-plugin-that-listens).

## Security review

| Threat | Handling |
|---|---|
| A plugin learns things by listening | Each topic needs your yes. Messages hold ids, and no text |
| A plugin update listens to more | What you agreed to is in the config. The rest stays off |
| A plugin pretends to be another, or the core | The host sets `source`, and a publisher takes only declared topics |
| A listener waves bad work through | The strictest answer counts. A pass removes nobody's objection |
| A safety listener is turned off, crashes or hangs | If required, the work is held. Turning it off asks first |
| A listener blocks everything, by fault or on purpose | Time limits, and a person can override. The card names who held it |
| Work changes after it passed | Answers belong to a commit, and only that commit is merged |
| Advice carries orders for the agent, for example from a test's output | Marked as data, as today. This lowers the risk and does not remove it. The sandbox and the question before merging remain |
| Endless or very many messages | Three hops, a limit on messages for each plugin and minute, deletion after 30 days |
| A plugin runs up model costs | It gets no provider, only proposals, within the limits of the card's tree and after your yes |
| A key or password is merged in a step that nobody sees | Only the outcome is merged |
| A plugin gives a card wider access than its cause had | Its files must lie within those of the card that caused it, as for a split |
| A listener's panic stops the host | Caught, and counted as an error |
| The live page shows more than a person may see | The page gets ids only and loads the card with the person's own rights. The login is checked again while it is connected |

### Limits

- **Plugins are compiled in and trusted.** These rules catch mistakes and make plugins' intentions visible. They do not hold a harmful
  plugin, which can bypass them, for example by opening the database itself.
- **A listener that ignores `stop` keeps its thread** until Wyrtloom restarts. Rust cannot end it from outside. The card is not held up by that.
- Card ids and times alone show when someone works.
- One process only. Several machines would need another bus plugin and a shared database.

## What others do

- **Kubernetes** asks outside services before it accepts a change. Each one has a time limit and a [failure policy, "Fail" or
  "Ignore"](https://oneuptime.com/blog/post/2026-02-09-webhook-failurepolicy-ha/view), which is our "what silence means". Its documentation warns that
  [badly designed ones often disrupt the cluster](https://kubernetes.io/docs/concepts/cluster-administration/admission-webhooks-good-practices). Hence the limits and the override.
- **GitHub** lets a project [require checks before merging](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-required-status-checks).
  They count only for the latest commit, and can be tied to the app that must report them. A required check that never reports blocks the merge, which confuses people: we say who is
  missing and why.
- **VS Code** extensions [declare](https://code.visualstudio.com/api/references/activation-events) in a manifest what wakes them.
- **The [transactional outbox](https://microservices.io/patterns/data/transactional-outbox)** stores a message with the change it reports. It can deliver twice, so
  receivers must cope with repeats.

The Kubernetes failure policy is taken from a third-party guide, not from its reference.

## Not built

- **Live updates of the dashboard.** The page still asks the server every few seconds.
- **Checkpoints of plugins' own.** The declaration exists, but only the core asks.
- **Inspecting untested code by a card.** The core still calls the model for that itself.
- A verdict in a fixed form. A judging card answers in text, which the plugin has to read. One that it cannot read counts as no answer.
