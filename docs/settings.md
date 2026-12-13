# Settings that describe themselves

**Status: built** (2026-12-12). A plugin says which settings it has. The core checks values against that, the dashboard API passes it on, and
the page makes a form from it. A new plugin needs no change in the API or the page.

## Parts

| Who | Does what |
|---|---|
| A plugin, or `wyrtloom-config` for `[check]`, `[agent]`, `[delegation]`, `[worker]` and `[provider]` | Publishes a `Settings` |
| Core, `settings.rs` | Defines the format, checks values, writes the description as JSON Schema |
| Host, `src/settings.rs` | Joins plugins, permissions and `wyrtloom.toml`. Lends this to frontends as a `SettingsStore` |
| Dashboard API | `GET` and `PATCH /api/settings`, `POST /api/projects/:name/prepare` |
| Page | Shows any plugin's settings without knowing the plugin |

## For plugin authors

```rust
pub fn settings() -> Settings {
    Settings {
        title: "Python checks",
        about: "What one run of a project's tests may take.",
        fields: vec![
            Field::new("memory_mb", "Memory", "In MB.", Kind::Number(256, 65536), 2048),
        ],
    }
}
```

Name this function in the plugin's catalog entry (`src/plugins.rs`). Values arrive from `[plugin.settings]` and are already checked.

- **Kinds:** `Flag`, `Number(least, most)`, `Text(most)`, `Choice(words)`, `List`.
- `.fixed()`: shown, but changed only in the file.
- `.risky(value, why)`: setting it to `value` needs a second yes from someone who was shown `why`.
- `.needs(contract)`: turning it on also turns on the plugin for that contract, if there is only one.
- `Field::secret(key, title, about, variable)`: read from an environment variable and refused in the file. Pages learn only whether it is set.

## The format

[JSON Schema](https://json-schema.org/) 2020-12, limited to `type`, `title`, `description`, `default`, `enum`, `minimum`, `maximum`, `maxLength`,
`items` and `readOnly`. Added are `x-order` (the order to show), `x-secret` (the environment variable) and `x-risk` (the value and why).
A page should only show a kind that it does not know.

## Saving

1. Only what changed is sent. It is checked against the descriptions.
2. The host works out the whole new config: values, plugins to turn on, and the permissions these need.
3. It checks that it could start with that. If not, nothing changes and the reason is shown.
4. If it gives permissions or is risky, the answer is a list of questions. Nothing changes until the same request comes back with exactly
   these questions as `agreed`.
5. The file is replaced in one step. Comments stay. Each change goes into the audit log.
6. It applies from the next start. Until then the page says so.

Turning a plugin off takes back `allow_git` or `allow_sandboxed_run` if nothing else uses it. Folders and hosts in `[security]` stay,
as they may be there for other reasons.

## Other models for cards

*Find a model* searches all providers in use, with prices, and a Claude plan if someone is signed in to one on that computer. Several providers of one model can be picked in order, with monthly limits ([choosing-models.md](choosing-models.md)). For a new provider, an Admin enters its address. Every provider plugin that is compiled in is asked what it finds there, except Hermes unless it is on, and the page lists the models with their
context size. One that is added is saved as `[[provider_choice]]` ([runtime.md](runtime.md#which-provider-runs-a-card)), and the plugin and its host are asked about like any other permission.
Only what is needed for that address is asked for. With Ollama the context is limited to 8192 tokens at first, as more takes more memory.

If the settings of a plugin that is already on name new places, such as another folder for `wyrtloom-workspace-files`, those are asked about too, and places no longer named lose their permission.

## What a plugin listens for

An overview also has what each plugin publishes and `listens` for, and a change may set `listens` by topic to `off`, `on` or `required`.
Turning a plugin on also asks about what it may do (`may`), and about each topic. More access and less protection are asked about. A plugin that
keeps failing is shown at the top, with the reason. See [plugin-messages.md](plugin-messages.md).

## Security review

| Threat | Handling |
|---|---|
| Someone who is no Admin changes settings | The API asks for the Admin role, and checks it on each request |
| An Admin gives a plugin rights without noticing | Every permission is put in words and needs a yes. The answer must repeat the questions, so one that changed meanwhile is asked again |
| A plugin gets a terminal from a web page | Plugins that need `shell` can only be turned on in the file |
| A change stops Wyrtloom from starting, or locks people out | The startup check runs before saving. What Wyrtloom needs cannot be turned off, and the dashboard's own settings are fixed |
| Keys are read or sent elsewhere through the page | Keys are never in the file or an answer. The provider's address is fixed, and shown without any password in it |
| A description or value carries markup | Pages show it as text |

### Limits

- **Viewers can see all settings**, which includes file names and the provider's address, but no keys.
- The startup check does not open anything. A wrong model name or a port in use shows only at the start.
- An Admin can still do anything through the whole-file editor, `PUT /api/config`, without these questions.
- If two people change the same setting at once, the last one wins.
- Changing the *usual* provider, and the `[security]` and `[storage]` sections, are only in the file.
