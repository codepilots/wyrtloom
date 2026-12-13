# Wyrtloom documentation

Wyrtloom is a token-efficient, security-first multi-agent framework: a minimal Rust
**core kernel** plus swappable **plugins behind versioned contracts**, each plugin in
its own repository. These hub docs cover the cross-cutting, ecosystem-level material;
each component documents itself in its own repo (linked below).

## Start here

- **[getting-started.md](getting-started.md)** — what Wyrtloom is, the repo map, building the
  workspace, and running the v0.1 demo.

## Architecture & contracts (developers)

- **[architecture.md](architecture.md)** — the core/plugin model, the three design lenses
  (Bootstrap · Ecosystem · Comprehension), the bootstrap sequence, the repo/dependency map,
  and contract versioning.
- **[contracts.md](contracts.md)** — reference for every core contract (`KanbanBoard`,
  `LlmProvider`, `PersistenceProvider`, `UserDirectory`, `ClientAuthScheme`, `CallLogger`,
  `SandboxRuntime`, `MessageBus`, `HumanEscalation`) with signatures, invariants, and which
  plugin implements each.
- **[writing-a-plugin.md](writing-a-plugin.md)** — how to author a plugin in its own repo
  (conventions, the SQLite pattern, the manifest/capability model, security requirements,
  a worked skeleton).
- **[plugin-loading.md](plugin-loading.md)** — how `wyrtloom.toml` selects plugins, what is checked
  before they start, and the security review behind it.
- **[runtime.md](runtime.md)** — `wyrtloom serve`: how requested tasks are run, how frontends such
  as the dashboard plug in, crash recovery, and the security review.
- **[blocked-agent-replies.md](blocked-agent-replies.md)** — answering a blocked agent
  from the dashboard: design and security review.
- **[delegation.md](delegation.md)** — cards that create cards
- **[git-and-locks.md](git-and-locks.md)** — a Git branch per card, and file locks: how agents change files
- **[choosing-plugins.md](choosing-plugins.md)** — the pattern for several plugins of one kind: offers, a choice, and a router
- **[workspaces.md](workspaces.md)** — choosing a plugin for each project's files: Git or plain folders. Repositories from an address are not built yet
- **[choosing-models.md](choosing-models.md)** — picking a model first, and which provider pays for it in which order
- **[routing.md](routing.md)** — letting a plugin pick the model for a card
- **[skills.md](skills.md)** — skills for agents: keeping, checking and giving cards the ones that fit is built; collecting and improving them is a plan
- **[agent-loop.md](agent-loop.md)** — several tools in one run: how agents look around, change files and correct themselves
- **[checks.md](checks.md)** — running and judging a project's tests, and recording the result, for Python so far, with the
  [research behind it](checks-research.md)
- **[settings.md](settings.md)** — how plugins publish their settings, and how the dashboard shows and saves them
- **[plugin-messages.md](plugin-messages.md)** — plugins declare what they publish and listen for, with announcements and
  checkpoints that wait for an answer, and the ten plugins that use them
- **[development.md](development.md)** — toolchain, repo layout, per-repo build/test, and the
  test-first / code-review / security-audit conventions.

## Security

- **[security-overview.md](security-overview.md)** — ecosystem security model that ties
  together each repo's own `SECURITY.md` (threat model, two-layer auth, the SecurityModule
  root of trust, capability model, known limitations).
- Core security model: [`../SECURITY.md`](../SECURITY.md).

## Component documentation (each lives in its own repo)

Per the one-repo-per-implementation rule, each plugin and the dashboard document themselves:

| Component | Repo | Docs |
|-----------|------|------|
| Dashboard API (deploy, HTTP API, client authoring) | `wyrtloom-dashboard-api` | [deployment](https://github.com/codepilots/wyrtloom-dashboard-api/blob/main/docs/deployment.md) · [api-reference](https://github.com/codepilots/wyrtloom-dashboard-api/blob/main/docs/api-reference.md) · [client-authoring](https://github.com/codepilots/wyrtloom-dashboard-api/blob/main/docs/client-authoring.md) |
| Dashboard web SPA (user guide) | `wyrtloom-dashboard-web` | [dashboard-user-guide](https://github.com/codepilots/wyrtloom-dashboard-web/blob/main/docs/dashboard-user-guide.md) |
| Chat in the terminal | `wyrtloom-chat` | README and SECURITY in its folder; not on GitHub yet |
| Config loader (`wyrtloom.toml`) | `wyrtloom-config` | [configuration](https://github.com/codepilots/wyrtloom-config/blob/main/docs/configuration.md) · [README](https://github.com/codepilots/wyrtloom-config) |
| Persistence (document store) | `wyrtloom-store-sqlite` | [README](https://github.com/codepilots/wyrtloom-store-sqlite) · [SECURITY](https://github.com/codepilots/wyrtloom-store-sqlite/blob/main/SECURITY.md) |
| User directory (argon2 + RBAC) | `wyrtloom-users` | [README](https://github.com/codepilots/wyrtloom-users) · [SECURITY](https://github.com/codepilots/wyrtloom-users/blob/main/SECURITY.md) |
| Client auth (TOFU ed25519/P-256) | `wyrtloom-clientauth-tofu` | [README](https://github.com/codepilots/wyrtloom-clientauth-tofu) · [SECURITY](https://github.com/codepilots/wyrtloom-clientauth-tofu/blob/main/SECURITY.md) |
| LLM provider (Nous Portal) | `wyrtloom-provider-nous` | [README](https://github.com/codepilots/wyrtloom-provider-nous) · [SECURITY](https://github.com/codepilots/wyrtloom-provider-nous/blob/main/SECURITY.md) |
| LLM provider (local Hermes Agent) | `wyrtloom-provider-hermes` | [README](https://github.com/codepilots/wyrtloom-provider-hermes) · [SECURITY](https://github.com/codepilots/wyrtloom-provider-hermes/blob/main/SECURITY.md) |
| Checks of Python projects | `wyrtloom-check-python` | [README](https://github.com/codepilots/wyrtloom-check-python) · [SECURITY](https://github.com/codepilots/wyrtloom-check-python/blob/main/SECURITY.md) |
| Project files (plain folders) | `wyrtloom-workspace-files` | README and SECURITY in its folder; not on GitHub yet |
| Project files (Git branches) | `wyrtloom-workspace-git` | [README](https://github.com/codepilots/wyrtloom-workspace-git) · [SECURITY](https://github.com/codepilots/wyrtloom-workspace-git/blob/main/SECURITY.md) |
| Clock | `wyrtloom-clock` | in the folder beside this one, not published yet |
| Stalled cards | `wyrtloom-stall-watch` | in the folder beside this one, not published yet |
| Passwords and keys in work | `wyrtloom-secret-scan` | in the folder beside this one, not published yet |
| Protected files | `wyrtloom-protected-paths` | in the folder beside this one, not published yet |
| New dependencies | `wyrtloom-dependency-guard` | in the folder beside this one, not published yet |
| Second look at tests | `wyrtloom-review-tests` | in the folder beside this one, not published yet |
| Tests after merging | `wyrtloom-recheck-merged` | in the folder beside this one, not published yet |
| Cards for failing tests | `wyrtloom-fix-tests` | in the folder beside this one, not published yet |
| Notifications | `wyrtloom-notify-webhook` | in the folder beside this one, not published yet |
| Model picker | `wyrtloom-router-switchyard` | [routing.md](routing.md) and its README; not published yet |
| Skills | `wyrtloom-skills` | [skills.md](skills.md) and its README; not published yet |
| Skill picker | `wyrtloom-skill-picker` | [skills.md](skills.md) and its README; not published yet |
| Skill check | `wyrtloom-skill-check` | [skills.md](skills.md) and its README; not published yet |
| Skills from the web | `wyrtloom-skills-hermes`, `wyrtloom-skills-clawhub` | [skills.md](skills.md) and their READMEs; not published yet |
| Journal | `wyrtloom-journal` | in the folder beside this one, not published yet |

In-tree v0.1 plugins (Ollama provider, SQLite kanban/logger, wasmtime sandbox, tokio bus, CLI
escalation) and the W1–W13 "Conversation" plugins live under `crates/` here, each with its own
`README`/`DESIGN.md`.

## Specifications

- [`../Specification`](../Specification) — the full v0.1 spec (contracts, roadmap, security model).
- [`../SoftDevSpec.md`](../SoftDevSpec.md) — the comprehension-first development addendum (W1–W13).
