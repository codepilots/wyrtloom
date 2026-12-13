# Choosing between plugins

How Wyrtloom decides which plugin does something when several could. **Built** for workspaces, checks and the models of providers (2026-12-13).

**The pattern:** plugins say what they can do, a person or a rule picks, and a router passes the calls on. Nothing else in Wyrtloom needs to know that there are several.

## Three kinds

Each contract is of one kind. Look here first when you add one.

| Kind | Meaning | Contracts |
|---|---|---|
| **Pick one** | Several may be on. For each thing, one is chosen, and the choice is saved with that thing | Workspace (for each project), provider (for each card; a choice can also be an order of several) |
| **Use all that fit** | Every plugin that fits does its part, and the answers are put together | Checks (for each language), [checks of skills](skills.md) (the strictest counts), [places to find skills](skills.md), listeners on the message bus |
| **Only one exists** | Two would contradict each other, so a second one stops the start | Board, call log, message bus, sandbox, [model router](routing.md), [skill store](skills.md), [skill picker](skills.md) |

Not changed yet: notifications could each recognise their own addresses, and questions to people could go to all channels, where the first answer counts. Both would be useful
once a second plugin for them exists.

## Pick one

1. A person enters something: a folder, or an address.
2. The host asks every plugin **that is turned on** for an offer. It asks them directly and not over the message bus, as it needs the answers and only one will be picked.
3. The person sees what each would do, and chooses.
4. The choice is saved by the plugin's name. From then on a router passes the calls on.

| | Workspaces | Models |
|---|---|---|
| Asked with | `Workspace::offer` | `LlmProvider::offer` |
| An offer holds | how well it fits, what it found, what it would do, suggested settings | the models, with context size and price if known |
| Saved in | `[[project]]`, as `workspace` | `[[provider_choice]]`, as `name` |
| Passed on by | `Router` in the core, by project | the runtime, by the card's choice |

**Rules for every contract of this kind:**

- **Looking changes nothing** and has to be quick. What an offer would do at once is listed in it, and a person agrees to exactly that. The plugin is asked again before it is
  done, and if the offer is now different, nothing happens.
- **Nobody takes over quietly.** If the chosen plugin is off or fails, the project or card stops and says why. The other plugin may cost more, see more, or keep no history.
- **One bad entry switches off only itself.** A folder that is gone does not stop the host.
- **An offer gives no permission.** A new place or host is asked about separately, in Settings.
- **Only Admins can ask,** as answers show what is on this computer and its network.
- **An equal fit is not decided for you.** Only a best offer is preselected.

## Use all that fit

Checks are the example. Each checker says whether it finds its language in a project. All that do run, one after the other, each with its own copy of the project, and
share one time limit. The results are put together so that nothing is hidden: the worst one counts. Details: [checks.md](checks.md#one-plugin-per-language).

## Where the code is

| What | Where |
|---|---|
| Router for workspaces | `crates/core/src/router.rs` |
| Choosing and joining checkers | `crates/core/src/check.rs` |
| Asking providers, and saving a choice | `src/plugins.rs`, `src/settings.rs` |

**There is no shared "chooser" in the core, on purpose.** The three cases turned out to share rules, not code: they ask with different things, save in different places, and pass calls on
by project, language or card. If another contract of the first kind comes, compare it with the workspace router before writing a new one.

## Adding a contract of the first kind

- Give the trait an `offer` method with a default that says no, so that existing plugins stay valid.
- Put tests that every implementation must pass into the core, like `workspace_contract.rs`, and run them against at least two plugins. The second plugin shows what the
  contract took for granted.
- Save the name of the plugin. Decide what an old config without a name means, and keep to it.

## Limits

- Plugins are compiled in and trusted. One could make a false offer.
- A plugin that is turned off is not asked and not named, so the page cannot say that it would have fitted.
- Asking about models uses the address you enter. One that answers learns that you asked.

Next idea: start from the model, not the address. See [choosing-models.md](choosing-models.md).
