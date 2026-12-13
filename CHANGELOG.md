# Wyrtloom Changelog

---

## Skills from the web, and agents that ask for one (2026-12-13)

- **Admins can look for skills on the web** and take them in. They wait for a yes like any other. New contract `wyrtloom.skill_source`.
- **New plugins `wyrtloom-skills-hermes` and `wyrtloom-skills-clawhub`.** Both are off until you turn them on in Settings, and do nothing without `wyrtloom-skills`.
- **An agent can ask for a skill,** once for each card. Nothing is searched for before an Admin presses *Search*. New setting `[skills] agents_ask`, on, but without effect until one of these plugins is on.
- **An agent that says it is blocked is asked once whether a skill would help,** if it may ask for one. That is one more call.
- A skill with the name of one that came from elsewhere is never taken for its new version without a second yes.
- `SkillStore::take_bundle`, `Version::origin`, `SkillInfo::origin`, `Question::wish`, `Checkpoint::wished`, `Pipeline::may_wish` and `CoreHandles::skill_sources`, which other stores, boards and frontends have to add.
- **Building now needs `../wyrtloom-skills-hermes` and `../wyrtloom-skills-clawhub`** beside this repo.

---

## A model can check skills (2026-12-13)

- **New versions of skills can be checked by a model,** which lists what they make an agent do and judges it. Harmful ones are refused, unless you accept them after a second question. New contract `wyrtloom.skill_checker`.
- **New setting `[skills]`:** whether versions that the check finds fine may be used without your yes. Off, and locked until the check has passed a test of 20 made-up skills. See `docs/skills.md`.
- **New plugin `wyrtloom-skill-check`.** It is off until you turn it on in Settings.
- `SkillStore::reviewed`, `Version::reviews`, `SkillInfo::unseen` and `CoreHandles::skill_checks`, which other stores and frontends have to add.
- **Building now needs `../wyrtloom-skill-check`** beside this repo.

---

## A plugin can pick the skills (2026-12-13)

- **Cards that nobody chose skills for can have them picked,** at most two, by one short question to a model. New contract `wyrtloom.skill_picker`, described in `docs/skills.md`.
- **New plugin `wyrtloom-skill-picker`.** It is off until you turn it on in Settings, and does nothing without `wyrtloom-skills`.
- `Checkpoint::skill_pick`, and `RunRecord::picked`, which tells picked skills from those a person chose.
- **Building now needs `../wyrtloom-skill-picker`** beside this repo.

---

## Agents find skills, and the board keeps a record (2026-12-13)

- **An agent that works on files can find and open skills by itself,** unless you chose some for the card or wanted none. New tools `skills` and `skill`, and a list of up to five that share words with the task.
- **The board notes how each run ended** and with which skills: `KanbanBoard::records` and the module `record`.
- `SkillStore::search`, `SkillInfo::in_use`, and `opened`, `offered` and `tally` in `Checkpoint`.

---

## Skills for cards (2026-12-13)

- **Cards can be given skills,** which are advice for agents in the Agent Skills format. You accept each one first, and the card's history says which version it got. Design and next steps: `docs/skills.md`.
- **New plugin `wyrtloom-skills`,** behind the new contract `wyrtloom.skill_store`. It is off until you turn it on in Settings.
- `KanbanBoard::choose_skills`, `Task::skills`, `Checkpoint::skills`, `CoreHandles::skills` and `ProviderInfo::own_skills`. `LlmProvider::has_own_skills` is for agents such as Hermes, which are given none.
- **Building now needs `../wyrtloom-skills`** beside this repo.

---

## A plugin can pick the model (2026-12-13)

- **Cards can choose `auto`.** A plugin then picks one of the models you set up and says why. New contract `wyrtloom.model_router`, described in `docs/routing.md`.
- **New plugin `wyrtloom-router-switchyard`,** which uses NVIDIA's `switchyard-libsy`. It is only built in with `--features switchyard`, which needs Rust 1.96.1.
- `KanbanBoard::note` adds a line to a card's history, and `Checkpoint::pick` keeps the model for when the card goes on.
- **Building now needs `../wyrtloom-router-switchyard`** beside this repo, also without the feature.

---

## A chat in the terminal (2026-12-13)

- **New program `wyrtloom-chat`,** in a repository of its own: opens the folder you are in as a project, and turns messages into cards.
  `scripts/install.sh` installs it if it is checked out beside this repository.
- It is a client of the dashboard API, whose types are now in the library `wyrtloom-client` for any client to use. For that, `Offer`, `Offered`, `Changes`,
  `TakenOver` and `ProviderInfo` can be read back from JSON.

---

## Pick a model first, with prices, and Claude (2026-12-13)

- **Search a model across all providers,** with prices per million tokens. Design: `docs/choosing-models.md`.
- **A choice can have several providers in order.** Cards go on to the next when the credit is used up or your monthly limit is reached, and for no other reason. New in `wyrtloom.toml`: `limit_usd` and `[[provider_choice.then]]`.
- **Two new plugins for Claude:** `wyrtloom-provider-claude-plan` uses your own plan through Claude Code, and `wyrtloom-provider-claude` an API key.
- `ProviderError::UsedUp`, `Price`, `ModelDescriptor.price` and `in_plan`, and `CallLogger::spent`.
- **Building now needs `../wyrtloom-provider-claude` and `../wyrtloom-provider-claude-plan`** beside this repo.

---

## A workspace for each project, all checkers that fit, and models to pick from (2026-12-13)

- **Each project has its own workspace plugin.** You enter a folder, the plugins say what they can do with it, and you choose. A router passes calls on. New in `wyrtloom.toml`:
  `workspace` and `settings` for a `[[project]]`; old entries still work. Repositories from an address are not built. Design: `docs/workspaces.md`.
- **New plugin `wyrtloom-workspace-files`** for folders without Git. Merged work gets into the folder when you take it over.
- **A folder without Git can be made a repository** from the page. Files such as `.env` are left out and named.
- **A project that cannot be used is switched off alone,** with the reason. Before, a missing folder stopped the start.
- **All checkers that fit a project run,** not only the first. A changed language that could not be checked is never a pass. The tool `run` takes a `language`.
- **Models are looked up at an address** and added for cards in Settings, instead of writing `[[provider_choice]]` by hand.
- **The pattern behind these** is in `docs/choosing-plugins.md`, and an idea for picking the model first in `docs/choosing-models.md`.
- **Contract `wyrtloom.workspace` 0.2.0.** `LlmProvider` has `offer`, and `ModelDescriptor` has `context_tokens`.
- **Building now needs `../wyrtloom-workspace-files`** beside this repo.

---

## Plugins work together by messages, and cards choose their provider (2026-12-12)

- **Plugins publish and hear messages.** Announcements are kept with the change they report, and delivered at least once, also after a restart. Before
  work goes to a person, plugins can object to it, raise a concern, or ask for a card that judges it. A person can always override. Design: `docs/plugin-messages.md`.
- **A person agrees to each topic and right** in Settings. They are kept as `listens` and `may` in `wyrtloom.toml`.
- **Ten new plugins:** clock, stall-watch, secret-scan, protected-paths, dependency-guard, review-tests, recheck-merged, fix-tests, notify-webhook, journal.
- **A card can name its provider.** Others are set up as `[[provider_choice]]`. See `docs/runtime.md`.
- **Only the outcome of an agent's steps is merged.** Before, something that an agent wrote and took out again, such as a password, stayed in the
  history of `wyrtloom/main`. New in the contract `wyrtloom.workspace`: `gather`.
- New contract `wyrtloom.listener` 0.1.0. **Breaking:** `wyrtloom.bus` 1.0.0 replaces 0.1.0, which nothing used, and `BootstrapBus` is gone. `wyrtloom.kanban` 0.7.0.

**To update:** in `wyrtloom.toml`, set `plugin-kanban-sqlite` to 0.7.0 and `plugin-bus-tokio` to 1.0.0, each in `version` and `implements`. With checks on, let
`wyrtloom-check-python` hear `work.finished`, or no checks run. An older Wyrtloom does not start with the new config.

---

## Agents can see why a test fails (2026-12-12)

- **New tool `run`**, with checks on: a short program in the project's language, in the same sandbox as the tests. New in the contract
  `wyrtloom.check`: `Checker::try_out`, which by default is refused.
- **Failing tests say more.** Their texts are cut in the middle and not at the start, and each gets a share of the room.
- Agents are told that a test must not confirm a bug, and "any file of the project" instead of ".".
- An edit that changes nothing is an error. A repeated step is warned about before it ends the run.
- Trials: `docs/checks-research.md`.

---

## Settings that describe themselves (2026-12-12)

- **Plugins publish their settings, and the dashboard shows them in forms.** The format is a part of JSON Schema. The core's own sections
  use it too. Design and security review: `docs/settings.md`.
- **Plugins can be turned on from the dashboard.** The permissions they need are shown first and need a yes. A change that Wyrtloom
  could not start with is refused. Changes apply from the next start, and comments in `wyrtloom.toml` stay.
- **Projects can be prepared for checks from the dashboard.**
- `[plugin.settings]` is checked against the plugin's description at startup. New contract `settings::SettingsStore`, lent to frontends.

---

## Checking agents' work (2026-12-12)

- **An agent's work on a Python project is checked before a person merges it**, if `[check]` is on. The tests run in a sandbox without
  network. Small faults are planted in the changed lines to see whether a test notices. What is missing goes back to the agent,
  and the card shows Good, Weak, Failing or Not checked. Design, set-up and security review: `docs/checks.md`.
- **A fresh model call inspects changed code that no test runs**: is it needed, and could it do harm? It can only add warnings.
- **The result is kept in the project**, in `docs/test-report.md` and `.json`, stamped, and written only by the host.
- Work that fails, was not checked or may do harm needs a second click to merge.
- New contract `wyrtloom.check`, new permission `allow_sandboxed_run`, new command `wyrtloom prepare PROJECT`, and new plugin
  `wyrtloom-check-python`. `workspace::approve` takes a recorder and a confirmation.
- The research behind it, with sources: `docs/checks-research.md`.

---

## Continuing a card (2026-12-12)

- **A card can go on from where it left off**, with optional guidance, however its run ended: done, merged, failed,
  stopped, interrupted, or out of tries or calls. Not after its changes were discarded. See
  `docs/blocked-agent-replies.md`.
- Existing databases migrate in place. Cards that ended before this have no conversation to go on with.

---

## Agents that work in steps (2026-12-12)

- **An agent can use several tools and act on the results.** On a card with files it can list, search, read, edit,
  write and delete, see what happened, and go on until it is done. It still reaches only the card's files, and a
  person still merges the result. Design, limits and security review: `docs/agent-loop.md`.
- **A card may name a folder of any size.** Small files are still sent at once, others are looked into.
- **A running card can be stopped**, and go on later. Changes made so far are kept.
- **The card shows each step**: the tools, what they were used on, and what failed.
- **`[agent]` in `wyrtloom.toml`** limits steps and tools. **`[provider] context_tokens`** says how much the model can
  take, 8192 by default, and is passed on to Ollama.
- Not used with a provider that can run commands (Hermes), which has tools of its own.

**Behaviour change:** `max_calls` is now 100 by default (was 30), as each step is a call. `Workspace` plugins need
`list`, `search` and `text`.

---

## Seeing what the model replied (2026-12-12)

- **Every reply is kept in the call log**, word for word, and shown on the card to Operators. Existing
  databases migrate in place; earlier replies were not kept.
- **Ollama is held to the shape of a usable reply** while it generates. In a trial with `llama3.2:3b`, usable
  replies for a new file went from 0 to 9 out of 10. Other providers are asked as before.
- **Ollama gets longer for longer replies**: 30 seconds as before, plus a second for every 20 tokens allowed.
- **An edit that finds nothing in a missing or empty file** is taken as the file's content.
- **An unusable reply now says what is wrong with it**: no JSON, cut off, or where the JSON is invalid.
- **`*` in a card's files is refused** with a hint, instead of being taken as a file name.

---

## Installing apart from the repository (2026-12-12)

- **`scripts/install.sh`** puts the programs, the config and all data in a folder of their own, `~/.wyrtloom`
  by default, and updates them later without touching config or data. `wyrtloom.toml` in the
  repository is now only the default for new installs.

---

## Git branches, file locks and parallel cards (2026-12-12)

- **Agents can change files.** A card can name a project and the files it may change. The host sends
  the contents, checks the agent's changes and commits them to a Git branch of the card's own. A person
  looks over the diff and merges it into `wyrtloom/main`; your branches and checkouts are never changed.
  Design and security review: `docs/git-and-locks.md`.
- **File locks:** cards that want the same file or folder take turns, others need not wait.
- **`[worker] parallel`** runs up to 8 cards at once. The default is 1, and it must stay 1 with a
  provider that can run commands.
- **Projects are managed on the dashboard** by an Admin, or as `[[project]]` in `wyrtloom.toml`. Off until
  `allow_git` is true and the new plugin `wyrtloom-workspace-git` is enabled.
- **Board contract 0.6.0, frontend contract 0.2.0**, and a new contract, `wyrtloom.workspace` 0.1.0.
  Existing databases migrate in place.
- **Building now needs `../wyrtloom-workspace-git`** checked out beside this repo.

**Behaviour change:** a custom config must say version `0.6.0` for `plugin-kanban-sqlite` and `0.2.0`
for `wyrtloom-dashboard-api`.

---

## Cards that create cards (2026-12-12)

- **An agent can propose to split its card.** An Operator approves the split, the parts run as cards
  of their own, and the parent goes on with their results. Design and security review:
  `docs/delegation.md`.
- **`[delegation]` in `wyrtloom.toml`** sets the mode (`off`, `approve`, `auto`) and limits on depth,
  parts, cards and LLM calls. Without the section, `approve` and the default limits apply.
- **Run when ready**: a card can wait for its dependencies and then run by itself.
- **Cancel** a run that has not started, or a waiting card with everything below it.
- **Board contract 0.5.0**. Existing databases migrate in place.
- Under `serve`, answers may be up to 2048 tokens (was 512), so that a plan fits.
- **Fix:** archiving a finished card no longer blocks the cards that depend on it.

**Behaviour change:** a custom config must say version `0.5.0` for `plugin-kanban-sqlite`.

---

## Hermes Agent as a provider (2026-12-12)

- **`wyrtloom-provider-hermes` is in the plugin catalog**, so tasks can be done by a local Hermes
  Agent. Ollama is still the default. The steps are in the comments of `wyrtloom.toml`.
- **It is an agent with a terminal, not just a model**, so it is refused unless its entry declares
  `shell` and `allow_shell` is true. Whoever may run tasks can then run commands as the Hermes user.
- The key comes from `HERMES_API_KEY` only and is sent only to loopback.
- **Building now needs `../wyrtloom-provider-hermes`** checked out beside this repo.

---

## Answering a blocked agent (2026-12-12)

- **A blocked agent's question is saved on the board with its conversation**, and an answer from
  the dashboard continues it. Nothing waits: other tasks run meanwhile, and the question survives a
  restart. Design and security review: `docs/blocked-agent-replies.md`.
- **Board contract 0.4.0**: `ask`, `answer` and `checkpoint`. Existing databases migrate in place.
- The limit of 3 LLM calls per run counts across answers.
- `Pipeline::escalation` is now an `EscalationMode`: ask now, or save the question.
- **Fix:** a task claimed just before a crash was stuck in `Ready` for good. It now goes back to
  `Backlog` at the next start.

**Behaviour change:** a custom config must say version `0.4.0` for `plugin-kanban-sqlite`.

---

## `wyrtloom serve` and the dashboard as a plugin (2026-12-12)

- **`wyrtloom serve` is a long-running runtime** that runs the tasks people request. Design and
  security review: `docs/runtime.md`. With no argument, `wyrtloom` still runs the demo.
- **The dashboard is a plugin** behind a new contract, `wyrtloom.frontend` 0.1.0. The host lends it
  the board and a read-only call log; it no longer opens them or calls the LLM itself.
- **Board contract 0.3.0**: run requests, and the prompt and result stored on the task.
  `plugin-kanban-sqlite` migrates existing databases in place.
- **Crash recovery**: a task interrupted by a crash becomes `Blocked` at the next start and is not
  re-run by itself. A lock file allows one runtime per board.

**Behaviour change:** a custom config must say version `0.3.0` for `plugin-kanban-sqlite`.
**Building now needs `../wyrtloom-dashboard-api`** and the repos it depends on beside this one.

---

## Nous as a selectable provider (2026-12-12)

- **`wyrtloom-provider-nous` is in the plugin catalog**, so `wyrtloom.toml` can choose between
  local Ollama (still the default) and hosted Nous. The steps are in the file's comments.
- The API key comes from `NOUS_API_KEY` only, and is sent only to the hosted endpoint or
  loopback, even if the config approves another host.
- The provider is constructed before the databases, so a missing key leaves no files behind.
- **Building now needs `../wyrtloom-provider-nous`** checked out beside this repo.

Tests: 379 across the workspace, all green (3 new). Checked end to end against a local mock
of the Nous API, not the live service.

---

## Config-driven plugin loading (2026-12-12)

- **The host loads the plugins `wyrtloom.toml` enables**, from a catalog compiled into it
  (`src/plugins.rs`). The config selects plugins; it cannot supply code. Design and security
  review: `docs/plugin-loading.md`.
- **Declared capabilities are checked against real use.** They are derived from the actual
  database directory and provider host. Previously the manifests were constants, so a database
  outside `.` or a remote `https` provider passed the security gate unnoticed.
- Boot is refused for an unknown, misdescribed, duplicate or missing plugin, for a `[provider]
  name` that is not the loaded provider, and for `[plugin.settings]`, which would be ignored.
- Nothing is constructed until every plugin is verified.
- The config is loaded once, and a bad one is no longer silently ignored when opening databases.
- Call logs now record the provider name from `[provider]`.

**Behaviour change:** a custom `WYRTLOOM_CONFIG` file needs `[[plugin]]` entries (copy them from
the shipped `wyrtloom.toml`), and a database elsewhere must be declared and allowed.

Tests: 376 across the workspace, all green (16 new).

---

## SQLite `file:` URIs refused (2026-12-12)

- **Fix — path traversal through URI names.** `storage::validate_db_path` accepted
  `file:%2e%2e/x.db`; SQLite decodes that and opens a file in the parent directory. `file:`
  names are now refused. This covers every SQLite plugin and the config loader, which share
  the check. Plain paths and `:memory:` are unaffected.

---

## Guided retries (2026-12-12)

- **Free text on an escalation now guides a retry.** It used to be discarded and the task
  blocked. The agent is run again with its own blocked reply and the human's text added to the
  conversation, within the same `MAX_ATTEMPTS` (3) limit as "Retry". Guidance carries over to
  later attempts in the run. Blank text still blocks the task.
- The model's reply is sent back in the assistant role, never as human instruction.
- The escalation prompt says what free text does, or that no retries are left.

The dashboard API is unaffected: its headless escalation never returns free text.

Tests: 359 across the workspace, all green (4 new).

---

## Pipeline outcomes match the board (2026-12-12)

- **"Retry" now retries.** Choosing it on an escalation used to mark the task blocked. The
  agent is now run again, up to `pipeline::MAX_ATTEMPTS` (3) LLM calls per run; each call is
  logged, and the option is not offered once no attempts are left.
- **`Done` means the board says Done.** If the board refuses the transition (completion or
  "skip"), the outcome is `Blocked` with the reason instead of a false `Done`.
- **A lost claim no longer disturbs the run in progress.** Executing a task another worker
  was already running marked that worker's task `Blocked`; it now returns `Blocked` to the
  caller and leaves the board untouched.

Not changed: a free-text answer to an escalation still leaves the task blocked, and the text
is not passed to the agent.

Tests: 355 across the workspace, all green (6 new, in `tests/pipeline.rs`).

---

## Deny-all default security policy (2026-12-12)

Closes the "`SecurityPolicy::default()` is still permissive" item on the `SECURITY.md`
roadmap.

- **`SecurityPolicy::default()` is now `deny_all()`**, and so are `SecurityModule::new()`
  and `SecurityModule::default()`. **Behaviour change:** code that relied on them for
  `/tmp`/`.` file access, localhost network or git now gets `CapabilityDenied`; pass an
  explicit policy to `with_policy` / `with_key` instead.
- `SecurityPolicy::permissive()` is unchanged, but nothing selects it implicitly.
- Docs: corrected stale notes that the dashboard API does not wire in an audit anchor and
  that sandbox compilation is not size- or rate-limited.

No in-tree or satellite caller relied on the old default. Tests: 349 across the
workspace, all green (2 new).

---

## Per-module compile limits (2026-11-14)

Closes roadmap item 3 ("per-module size and compile-rate limits in the sandbox").

- **`plugin-sandbox-wasmtime` gates compilation up-front (finding 031).** The
  compiled-module cache was bounded (above), but a single very large module still
  compiled on demand, and a rapid stream of distinct modules forced repeated
  Cranelift compiles — both CPU-DoS paths.
- **`CompileLimits { max_module_bytes, max_compiles_per_window, window_secs }`**
  (default 16 MiB / 32 per 10 s). `WasmtimeSandbox::with_limits(cache, compile)` is
  the new constructor; `new()` and `with_cache_limits()` keep their signatures and
  use default compile limits.
- **`execute` refuses** a module over the byte cap with `SandboxError::ModuleTooLarge`
  **before** Cranelift runs, and a `CompileRateLimiter` admits at most
  `max_compiles_per_window` fresh compiles per `window_secs`, returning
  `SandboxError::CompileRateExceeded` on burst. Cache hits are never counted.
- `SafeModule` now derives `Clone` (needed to re-run a cached module by value).

Tests: 347 across the workspace, all green; no new clippy warnings (6 new tests).

## Bounded sandbox module cache (2026-11-14)

Closes the "bounded / evicting module cache" item on the `SECURITY.md` roadmap.

- **`plugin-sandbox-wasmtime` compiled-module cache is now bounded.** It caps both the
  number of cached modules and their total source WASM bytes, evicting the least
  recently used; previously every distinct module stayed cached for the life of the
  sandbox. An evicted module is recompiled if executed again. A module larger than the
  whole byte budget is run but not cached, and does not flush the cache.
- **`ModuleCacheLimits { max_modules, max_wasm_bytes }`** (default 64 modules / 64 MiB)
  and **`WasmtimeSandbox::with_cache_limits`**. `WasmtimeSandbox::new()` keeps its
  signature and uses the defaults; `max_modules: 0` disables caching.

Known limits: the byte cap counts source WASM, not compiled code. Compilation is
now gated by per-module size and rate limits (the next changelog section above).

Tests: 341 across the workspace, all green; no new clippy warnings.

---

## Hardened bootstrap path (2026-11-14)

Closes the "hardened default bootstrap path" item on the `SECURITY.md` roadmap.

- **`Bootstrapper::run()` now boots deny-all.** It previously constructed
  `SecurityModule::new()`, i.e. the permissive demo policy (files under `/tmp` and `.`,
  localhost network, git). **Behaviour change:** a host calling `run()` with plugins
  that declare capabilities now gets `BootstrapError::PluginLoad(SecurityRejected)`.
- **`Bootstrapper::run_with(SecurityModule)`** boots under a caller-built module, so the
  policy, a durable key (`with_key`) and audit persistence (`with_audit_file`,
  `with_audit_anchor`) are the host's explicit choice. The module must still pass
  `self_check` first.
- **Demo binary** passes an explicit policy listing only what its plugins declare
  (writes under `.`, network to `localhost`); it no longer has git or `/tmp` access.

Unchanged: `SecurityPolicy::default()` and `SecurityModule::new()` are still permissive
for code that constructs a module directly.

Tests: 331 across the workspace, all green; no new clippy warnings.

---

## Audit-chain external anchoring (2026-11-14)

Closes the first item on the `SECURITY.md` roadmap: suffix truncation of the persisted
audit log is now detectable. Additive and opt-in; existing callers are unaffected.

- **`SecurityModule::with_audit_anchor(store, enrollment)`** keeps a signed high-water mark
  (entry count + chain head, HMAC'd under a new domain-separated `wyrtloom-audit-anchor-v1`
  sub-key) in a store outside the log, and advances it after every audit entry. On open it
  fails closed if the log is shorter than the anchor, the anchor's MAC is invalid, the log
  does not pass through the anchored head, or the store errors. A log *ahead* of its anchor
  (crash between the log write and the anchor update) is accepted and re-anchored.
- **`AnchorEnrollment`**: `Strict` rejects a missing anchor for a non-empty log;
  `EnrollExisting` is the explicit one-time adoption path for an existing log.
- **`verify_anchor()`** / **`audit_anchor_configured()`** for health checks: reports a
  missing, forged, or out-of-step (stale) anchor.
- **New `audit_anchor` module**: `AuditAnchorRecord`, the `AuditAnchorStore` trait, and
  `PersistenceAuditAnchor`, an adapter over `dyn PersistenceProvider` so the anchor can live
  in any persistence plugin (no new dependency in core).
- **Fix — audit entries could reach the file out of chain order.** `audit()` released the
  chain-head lock before writing, so two concurrent calls could append their lines in the
  opposite order to their links, producing a file that failed verification on the next
  open. The lock is now held across the file write, the in-memory push and the anchor
  update.

Known limits (documented in `SECURITY.md`): the anchor is only as strong as its store's
separation from the log (an attacker who can write both can replay an older anchor); the
dashboard API does not wire an anchor in yet.

Tests: 325 across the workspace, all green; no new clippy warnings (15 pre-existing, none in the changed code).

---

## Core extensions for the dashboard ecosystem (2026-06-14)

Additive, backward-compatible core changes that enable a separate-repo dashboard ecosystem
(read-through-trait board access, swappable persistence/users/client-auth, hardened audit).

- **Kanban read-through-trait:** `KanbanBoard::list(&TaskQuery)` (defaulted, so existing impls keep
  compiling) + `TaskQuery { states, actor, limit }`; implemented in `plugin-kanban-sqlite` via the
  integrity-checked decoder. The kanban contract floor stays `0.1.0` (additive); list-capable plugins
  declare `0.2.0`.
- **Three new interface contracts** (implementations ship as separate plugin repos):
  `wyrtloom.persistence` (document/collection store, with `is_valid_identifier` to keep dynamic SQL
  safe), `wyrtloom.users` (argon2/RBAC directory), `wyrtloom.client_auth` (TOFU asymmetric client auth).
- **Security module hardening (audit-driven):** `record_decision()` (audit access decisions),
  `with_key()` (persisted signing key — stable stamps/anchor across restart), keyed-MAC audit-chain
  links + `verify_chain()` (tamper detection a plain hash-chain misses), and `sanitize_detail()`
  (log-injection guard).
- **Observability:** `main.rs` honours `WYRTLOOM_KANBAN_DB` / `WYRTLOOM_LOGGER_DB` for on-disk DBs.
- **Design guide:** the Ecosystem-Lens corollary "one repo per swappable implementation; persistence is
  a contract" added to `Specification`.

Tests: 267 → 280, all green; clippy clean.

---

## Code-review fixes (2026-06-07)

Ten findings from an internal code review addressed.
Test count grew from 100 to 103; all pass.

---

### Security fixes

#### CR-01 — Network allowlist suffix matching now requires a dot separator
**File:** `crates/core/src/security.rs`
**Was:** `host.ends_with(allowed)` — a hostname like `"evillocalhost"` matched the
allowlist entry `"localhost"` because the suffix check had no separator guard.
The default permissive policy's `["localhost", "127.0.0.1"]` entries were both
bypassable this way.
**Fix:** Changed to `host.ends_with(&format!(".{}", allowed))` (subdomain match)
combined with the existing exact-match check (`host == allowed`).
Only `"localhost"` itself or `"sub.localhost"` now match `"localhost"`.

#### CR-04 — `audit()` hash chain is now race-free under concurrent callers
**File:** `crates/core/src/security.rs`
**Was:** `last_hash` was acquired once to read `prev_hash`, released, and acquired
again to write `new_hash` — a window in which a second thread could read the
same `prev_hash`, silently forking the chain.
**Fix:** Both the read of `prev_hash` and the write of `new_hash` now happen
inside a single lock scope.  The file write and log push happen after the lock
is released to avoid blocking other auditors during I/O.

---

### Correctness fixes

#### CR-02 — Epoch timer spawned only after all fallible setup completes
**File:** `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** The background epoch-timer thread was spawned before any of the fallible
setup steps (fuel config, linker instantiation, memory export check, etc.).
On any early-return error the thread ran to completion and called
`engine.increment_epoch()`, which corrupted the *next* call's relative epoch
deadline, potentially causing it to trap immediately.
**Fix:** The `std::thread::spawn` is now placed immediately before `run.call()`,
after all fallible operations have succeeded.  The `cancel` flag is still set
to `true` after the call returns so the timer is suppressed on completion.

#### CR-03 — `parse_llm_output` scans all `{` positions, not just the first
**File:** `src/pipeline.rs`
**Was:** `text.find('{')` located the first `{` in the response.  If the model
included prose with braces before the JSON object (e.g. `"involves {retry}. {…}"`)
`serde_json::from_str` would fail on the prose brace and the task was
incorrectly marked as blocked.
**Fix:** The parser now iterates forward through every `{` position, attempting
`serde_json::from_str` at each.  The first position that deserialises
successfully as a valid `LlmResponse` is used; only if none succeeds is
the response treated as unparseable.

---

### Efficiency fixes

#### CR-05 — `SafeModule` carries a precomputed SHA-256; sandbox no longer re-hashes on cache hits
**Files:** `crates/core/src/sandbox.rs`, `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** `execute()` recomputed SHA-256 of the WASM bytes on every call to key
the module cache, including all cache-hit calls.
**Fix:** `SafeModule::new(wasm_bytes)` computes and stores `content_hash: [u8; 32]`
once at construction.  `execute()` uses `module.content_hash` directly for the
cache lookup.

#### CR-06 — Epoch timer spawned after setup (also eliminates spurious early threads)
*(Covered by CR-02 above.)*

#### CR-07 — `is_valid()` checks the revocation set before computing HMAC
**File:** `crates/core/src/security.rs`
**Was:** `compute_mac(content)` (expensive HMAC-SHA256) ran before the O(1)
`HashSet::contains` check.  Replayed invalidated stamps consumed full MAC work.
**Fix:** The revocation-set check now runs first; HMAC is only computed for
stamps not already revoked.

---

### Maintenance / simplification fixes

#### CR-08 — `validate_db_path` moved to `wyrtloom-core::storage`
**Files:** `crates/core/src/storage.rs` (new),
           `crates/plugin-kanban-sqlite/src/lib.rs`,
           `crates/plugin-logger-sqlite/src/lib.rs`
**Was:** Identical nine-line path-traversal validation functions were duplicated
in both SQLite plugins.  A future fix to this security-critical check would have
had to be applied in two places.
**Fix:** `wyrtloom_core::storage::validate_db_path` is the single implementation;
both plugins import it.

#### CR-09 — `is_allowed()` extracts a shared `check_file_path` helper
**File:** `crates/core/src/security.rs`
**Was:** The path validation block (`!path.contains("..")` + prefix check) was
copy-pasted for `FileRead` and `FileWrite` capabilities — divergence risk if
either branch was hardened independently.
**Fix:** Both match arms delegate to `check_file_path(path, prefixes)`.

#### CR-10 — `Pipeline::make_call_log` eliminates duplicate `CallLog` construction
**Files:** `src/pipeline.rs`, `crates/core/src/profile.rs`
**Was:** `CallLog` was constructed with duplicated field-by-field code in both
the `Ok` and `Err` branches of the LLM call, with `"ollama"` hardcoded in both.
**Fix:** `Pipeline::make_call_log(task_id, usage, outcome)` is a single helper.
`TaskProfile` gains a `provider: String` field (defaults to `"ollama"` in
`default_v01()`) so the provider name is sourced from the profile rather than
hardcoded.

---

## Security hardening — post-audit fixes (2026-06-07)

All 22 findings from the internal security audit have been addressed.
The test count grew from 70 to 100; all pass.

---

### Critical fixes

#### 001 — `self_check()` now validates internal invariants
**File:** `crates/core/src/security.rs`
**Was:** `self_check()` unconditionally returned `Ok(())` — a complete no-op.
**Fix:** Now verifies that (a) the HMAC key is not all-zero (detects RNG failure
at init), and (b) both internal mutexes are accessible. A poisoned or zeroed
state returns `SecurityError::IntegrityFailure` and halts bootstrap.
Binary-level attestation (code signing, TPM PCR sealing) is reserved for Phase 3;
the seam is present and the method is no longer silent.

#### 002 — `is_allowed()` enforces a real capability policy
**File:** `crates/core/src/security.rs`
**Was:** `is_allowed()` returned `true` for every possible capability.
**Fix:** Added `SecurityPolicy` struct with explicit allow-lists:
- `file_read_prefixes` / `file_write_prefixes`: path-prefix allowlists;
  paths containing `..` are unconditionally denied regardless of prefix.
- `network_allowlist`: exact or suffix hostname matching.
- `allow_shell: bool` — `false` by default; opt-in per installation.
- `allow_git: bool` — `true` in the default permissive policy.

`SecurityModule::with_policy(SecurityPolicy::deny_all())` locks down
everything; `SecurityPolicy::permissive()` (the default) allows localhost
network and local filesystem paths only.

---

### High fixes

#### 003 — Plugin manifest signing gap documented
**File:** `crates/core/src/plugin.rs`
**Was:** No note on the gap between manifest declarations and the factory
closure's actual behaviour.
**Fix:** Inline documentation added explaining that v0.1 relies on the
manifest being self-reported; cryptographic code signing (binding the
manifest to the compiled binary via HMAC/public-key signature) is a
Phase 3 requirement. The manifest validation surface has been hardened
via finding 020 (name restrictions) as a partial mitigation.

#### 004 — Stamps are now HMAC-SHA256 and are enforced
**File:** `crates/core/src/security.rs`
**Was:** `Stamp(u64)` — a monotonic counter. Trivially forgeable.
`is_valid()` was defined but never called.
**Fix:**
- `Stamp` is now `Stamp([u8; 32])` — a 32-byte HMAC-SHA256 output.
- `stamp(content: &[u8]) -> Stamp` computes `HMAC-SHA256(key, content)` where
  `key` is a 32-byte random secret generated at `SecurityModule::new()`.
- `is_valid(&self, stamp: &Stamp, content: &[u8]) -> bool` re-derives the
  expected MAC and verifies equality, then checks the revocation set.
- A forged stamp (any `Stamp([1,0,...])` etc.) fails `is_valid()` because it
  does not match the HMAC for any content the attacker can supply.
- An invalidated stamp also fails even if the MAC is correct, covering the
  "transform and replay" attack.

#### 005 — TOCTOU race in `transition()` and `block()` fixed
**File:** `crates/plugin-kanban-sqlite/src/lib.rs`
**Was:** `get()` (read) and `UPDATE` (write) were two separate lock acquisitions
separated by a race window.
**Fix:** Both `transition()` and `block()` now wrap read-validate-write in a
`BEGIN IMMEDIATE` transaction. If the transition fails validation, the
transaction is rolled back. The `claim()` method already used the correct
atomic `UPDATE … WHERE actor IS NULL` pattern and was not changed.

#### 006 — HTTP client hardened against SSRF and hangs
**File:** `crates/plugin-provider-ollama/src/lib.rs`
**Was:** `reqwest::blocking::Client::new()` with all defaults — no timeout,
follow-redirects enabled, no URL validation.
**Fix:**
- `validate_base_url()` enforces `http://localhost…`, `http://127.0.0.1…`,
  or `https://…` — everything else is rejected at construction.
  Cloud IMDS (`169.254.169.254`) and arbitrary internal hosts are blocked.
- `OllamaProvider::new()` now returns `Result<Self, String>`.
- `redirect::Policy::none()` — automatic redirect following disabled;
  a server cannot redirect the client to an internal host.
- `timeout(30s)` — prevents indefinite thread blocking on a slow server.

#### 007 — ANSI / control sequences stripped from LLM output
**File:** `crates/plugin-provider-ollama/src/lib.rs`
**Was:** Raw LLM output (including any server-injected escape sequences) was
returned unmodified and printed to the terminal / shown in escalation prompts.
**Fix:** `strip_control()` removes ANSI escape sequences (ESC + …letter) and
all non-printable control characters (preserving `\n`, `\r`, `\t`) from the
model's response before it is returned. This prevents terminal-injection
attacks from a compromised provider.

#### 008 — LLM output parsed as structured JSON (prompt injection hardening)
**Files:** `src/pipeline.rs`, `crates/core/src/profile.rs`
**Was:** The pipeline used `text.starts_with("BLOCKED:")` and
`text.trim_start_matches("DONE:")` as state-machine signals — trivially
manipulated by adversarial content in the user prompt.
**Fix:**
- The system prompt now instructs the model to always respond with exactly
  `{"status":"done","result":"…"}` or `{"status":"blocked","reason":"…"}`.
- `parse_llm_output()` in `pipeline.rs` extracts the first `{…}` block and
  deserialises it as `LlmResponse`. Only the `status`, `result`, and `reason`
  fields are read; everything else is ignored.
- A response that does not parse as valid JSON, or has an unrecognised
  `status` value, is treated as `blocked` — the agent escalates rather than
  silently proceeding.

#### 009 — Audit log hardened: hash chain + optional persistence
**File:** `crates/core/src/security.rs`
**Was:** `Vec<SecurityDecision>` in RAM only; wiped on any crash; no tamper detection.
**Fix:**
- Every `SecurityDecision` now carries a `prev_hash: String` field — the
  SHA-256 (hex) of the preceding entry's JSON serialisation. This forms a
  hash chain: any deletion or mutation of an earlier entry breaks the chain
  for all subsequent entries.
- `SecurityModule::with_audit_file(path)` opens a JSONL append-only file;
  every `audit()` call writes to the file *before* updating the in-memory log,
  so entries survive process crashes.
- Read access to the log via `audit_log_snapshot()` is unchanged for v0.1;
  access-controlled read (Phase 3) is noted in the code.

---

### Medium fixes

#### 010 — SQLite path traversal prevented
**Files:** `crates/plugin-kanban-sqlite/src/lib.rs`,
           `crates/plugin-logger-sqlite/src/lib.rs`
**Was:** `Connection::open(path)` accepted any string, including `../etc/`.
**Fix:** `validate_db_path()` iterates the path's components and rejects any
`ParentDir` (`..`) component, returning `rusqlite::Error::InvalidPath`.

#### 011 — Silent data substitution replaced by integrity errors
**Files:** `crates/plugin-kanban-sqlite/src/lib.rs`,
           `crates/plugin-logger-sqlite/src/lib.rs`
**Was:** Unknown state strings mapped to `Backlog`; bad timestamps mapped to
`Timestamp::now()`; unknown outcome strings mapped to `Completed`.
**Fix:** All three cases now return a typed `Storage("integrity error: …")` error
containing the offending value. Callers receive an explicit error rather than
silently wrong data that could mislead the ML tuner or conceal DB tampering.

#### 012 — WASM input size bounds-checked before i32 cast
**File:** `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** `input.len() as i32` silently wrapped on inputs > 2 GiB.
**Fix:** An explicit `if input.len() > i32::MAX as usize` check returns
`SandboxError::Trap` before the cast. An additional memory-bounds check before
the `memory.write()` call rejects inputs larger than the module's linear memory.

#### 013 — Real wall-clock timeout via epoch interruption
**File:** `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** Only fuel-based limiting, which does not map linearly to wall-clock time.
**Fix:** `Config::epoch_interruption(true)` + `store.set_epoch_deadline(1)` +
`store.epoch_deadline_trap()`. A background thread sleeps for `max_wallclock_ms`
and then calls `engine.increment_epoch()`, triggering a `SandboxError::Timeout`.
The thread is cancelled via an `AtomicBool` if the call completes first.
Fuel limiting is retained as a secondary compute-instruction budget.

#### 014 — WASM module compilation cache added
**File:** `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** `Module::new()` (full Cranelift compilation) called on every `execute()`.
**Fix:** `module_cache: Mutex<HashMap<[u8; 32], Module>>` keyed by SHA-256 of the
WASM bytes. Identical modules are compiled once; subsequent calls clone the
cached `Module`. A maximum WASM binary size check (via memory bounds) limits
single-compilation cost.

#### 015 — Message bus uses per-topic channels
**File:** `crates/plugin-bus-tokio/src/lib.rs`
**Was:** All events flowed through a single broadcast channel; `subscribe(topic)`
ignored the topic parameter — any subscriber received all events.
**Fix:** `TokioMessageBus` now holds a `Mutex<HashMap<Topic, broadcast::Sender>>`.
A new channel is created lazily per topic on first publish or subscribe.
A subscriber to `"metrics"` cannot receive events published to `"security"`.

#### 016 — Hop counter now enforced at `validate()` time
**File:** `crates/core/src/agent.rs`
**Was:** `hops: u8` was present and serialised but `validate()` never checked it.
**Fix:** `validate()` returns `MessageError::Malformed` when `hops >= MAX_HOPS`
(16). A body size limit (`MAX_BODY_BYTES = 1 MiB`) is also checked for all
message variants carrying a body. Both constants are pub for operator visibility.

#### 017 — `Money::usd()` uses rounding, not truncation
**File:** `crates/core/src/types.rs`
**Was:** `(dollars * 1_000_000.0) as i64` — float truncation caused systematic
under-reporting (e.g. `0.001 * 1_000_000.0 → 999.999… → 999`).
**Fix:** `.round() as i64` rounds to the nearest microdollar before casting.

#### 018 — `.expect()` panics replaced in pipeline
**File:** `src/pipeline.rs`
**Was:** Six `.expect()` calls in `Pipeline::run()` would panic on any Kanban
error, crashing the process and wiping the in-memory audit log.
**Fix:** All Kanban operations return `Result` and are handled with `match`/`if let`.
Failures return `PipelineOutcome::Blocked` with a descriptive reason and call
`record_blocked()` to persist the blocked state on the board.

---

### Low fixes

#### 019 — `WasmtimeSandbox::default()` panicking impl removed
**File:** `crates/plugin-sandbox-wasmtime/src/lib.rs`
**Was:** `impl Default` called `.expect("failed to create wasmtime engine")`.
**Fix:** `Default` implementation removed. All call sites use
`WasmtimeSandbox::new()?` which propagates the error cleanly.

#### 020 — Plugin names validated against `[a-z0-9_-]{1,64}`
**File:** `crates/core/src/plugin.rs`
**Was:** Only checked `name.is_empty()`.
**Fix:** `PluginManifest::validate_name()` enforces lowercase alphanumerics,
hyphens, and underscores only, maximum 64 characters. Called from
`Bootstrapper::run()` before security verification. Path separators,
uppercase letters, and control/escape characters are all rejected.

#### 021 — Raw transport error strings no longer leak internal detail
**File:** `crates/plugin-provider-ollama/src/lib.rs`
**Was:** `ProviderError::Transport(e.to_string())` passed raw reqwest error
strings (socket addresses, TLS codes) into escalation prompts and logs.
**Fix:** `reqwest::Error` is categorised by kind: `is_timeout()` →
`"connection timed out"`, `is_connect()` → `"connection refused"`, else
`"network error"`. HTTP status errors report only the numeric code. Raw
internal strings are never propagated to user-facing surfaces.

#### 022 — Raw `rusqlite::Error` strings replaced with opaque categories
**Files:** `crates/plugin-kanban-sqlite/src/lib.rs`,
           `crates/plugin-logger-sqlite/src/lib.rs`
**Was:** `.map_err(|e| KanbanError::Storage(e.to_string()))` forwarded raw
SQLite error messages (schema names, SQL text, file paths) to callers.
**Fix:** `sqlite_code(&e)` extracts only the numeric extended error code;
all `KanbanError::Storage` strings now read `"operation failed (code N)"`.
`LogError::Storage` strings use `"operation failed"` with no internal detail.
Full SQLite errors are not logged in v0.1 (structured logging arrives in Phase 2).

---

## v0.1.0 — Initial implementation (2026-06-07)

Full implementation of the Wyrtloom v0.1 specification:

- Core kernel: SecurityModule, PluginLoader, KanbanStateMachine,
  LlmProvider, CallLogger, HumanEscalation, SandboxRuntime,
  MessageBus, AgentMessage contracts, TaskProfile, Bootstrap sequence.
- Plugins: kanban-sqlite, provider-ollama, sandbox-wasmtime,
  logger-sqlite, escalation-cli, bus-tokio.
- 70 contract tests, all green.
- Apache 2.0 licence.
