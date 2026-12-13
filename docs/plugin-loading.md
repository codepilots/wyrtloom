# Config-driven plugin loading

The host binary loads the plugins that `wyrtloom.toml` enables. This page records the design,
the security review it was built from, and what it does not do.

## Model

- **The config selects; it does not supply code.** Every plugin is compiled in and listed in a
  catalog (`src/plugins.rs`). A `[[plugin]]` entry turns a catalog plugin on. There is no
  `dlopen`, no search path and no download, so editing the config cannot introduce code.
- **The catalog is the authority on what a plugin is.** Its name, version, class and contract
  are constants beside its constructor. Its required capabilities are computed from the wiring it
  will actually get: the directory of its database file, the host in `base_url`, or the address and
  files in the dashboard's settings.
- **The config entry is the operator's approval.** It must restate the plugin's version, class and
  contract exactly, and its capabilities must cover the required ones.
- **`[security]` is the limit.** Every declared capability must also be allowed by the policy.

So `required ⊆ declared ⊆ policy`, and any gap stops the boot.

## Boot order

1. Load and validate the config, once.
2. Match each enabled entry to the catalog. Disabled entries are ignored.
3. Check that exactly one plugin provides each of kanban, logger, sandbox and escalation, and that the
   providers are those named by `[provider]` and `[[provider_choice]]`. The bus and the frontend are
   optional, but listeners need the bus. There can be any number of listeners, checkers and workspaces. A project whose plugin is missing is
   switched off, and does not stop the start. Why: [choosing-plugins.md](choosing-plugins.md).
4. Run `Bootstrapper::run_with` under the `[security]` policy.
5. Only then construct plugins, so nothing opens a file or builds a client before it is verified.

## Wiring

Database paths come from `[storage]` (falling back to `WYRTLOOM_KANBAN_DB` /
`WYRTLOOM_LOGGER_DB`, then to memory) and the provider from `[provider]`, because the dashboard
API reads the same tables. `[plugin.settings]` may hold only what the plugin describes, within its limits
([settings.md](settings.md)). Anything else is refused: an ignored setting would leave an operator believing it had taken effect.

## Security review

| Threat | Handling |
|---|---|
| Entry claims `class = "safe"` or omits a capability to slip past the policy | Class must match the catalog; capabilities must cover the computed requirement |
| Capability says `.` but the database is in `/etc` | Requirement is derived from the real path, not from a constant |
| `base_url` points at a remote `https` host that was never approved | Its host must be declared and in `network_allowlist` |
| `file:%2e%2e/x` hides a parent directory from the `..` check | `file:` URIs refused in `validate_db_path` |
| A config editor points `base_url` at their own server to collect the provider's API key | The key is read from `NOUS_API_KEY`, never the config, and `NousProvider::from_env_at` sends it only to the hosted Nous endpoint or loopback. `HERMES_API_KEY` is treated the same way and goes only to loopback |
| Two plugins claim one contract, so load order decides which wins | Refused as ambiguous |
| A required plugin is missing or disabled | Refused, naming the contract; there is no built-in fallback |
| Unknown plugin name, or an entry left stale by an upgrade | Refused |
| Config changes between check and use | Loaded once and passed along |

### Limits

- Whoever can write `wyrtloom.toml` controls both the entries and `[security]`, so they can approve
  anything the compiled-in plugins can do. That includes dashboard users allowed to call
  `PUT /api/config`. Changes apply at the next start.
- Capabilities of unsafe plugins are checked at boot and not enforced at run time. Paths are
  compared as text, so a symlink inside an allowed directory can lead out of it.

## Choosing a provider

Three providers are compiled in: `plugin-provider-ollama` (local, the default),
`wyrtloom-provider-nous` (hosted) and `wyrtloom-provider-hermes` (a local agent). Exactly one may be enabled, and `[provider] name` must match
it. The steps to switch are in the comments of `wyrtloom.toml`. Nous needs `NOUS_API_KEY` in the
environment, sends task prompts to a third party, and is billed per token. To use a Nous Portal login
instead of a key, point it at a local `hermes proxy`, which holds the login; Wyrtloom never sees it.

Hermes is an agent with a terminal, so its entry must declare `shell` and `[security] allow_shell`
must be true. Whoever may run tasks can then run commands as the Hermes user, and Wyrtloom does not
sandbox them. It needs `HERMES_API_KEY`. Read the plugin's
[SECURITY.md](https://github.com/codepilots/wyrtloom-provider-hermes/blob/main/SECURITY.md) first.

## Adding a plugin

Add one `Builtin` to the catalog in `src/plugins.rs` and the matching `[[plugin]]` entry. Describe its settings:
[settings.md](settings.md).
