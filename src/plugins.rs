//! Config-driven plugin loading. `wyrtloom.toml` selects plugins from the
//! catalog compiled in here; it never supplies code. The design and its security
//! review are in `docs/plugin-loading.md`.

use std::fs::File;
use std::path::{Component, Path};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use plugin_bus_tokio::LocalBus;
use plugin_escalation_cli::{CliEscalation, ScriptedEscalation};
use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use plugin_provider_ollama::OllamaProvider;
use plugin_sandbox_wasmtime::WasmtimeSandbox;
use wyrtloom_config::sections::plugin_values;
use wyrtloom_config::{Config, PluginEntry, Project, ProviderChoice, ProviderSection, Settings};
use wyrtloom_check_python::PythonChecker;
use wyrtloom_core::bus::MessageBus;
use wyrtloom_core::check::Checker;
use wyrtloom_core::bootstrap::{BootstrappedSystem, Bootstrapper};
use wyrtloom_core::escalation::HumanEscalation;
use wyrtloom_core::frontend::{Frontend, ProviderInfo};
use wyrtloom_core::model_router::{ModelRouter, AUTO};
use wyrtloom_core::hub::Member;
use wyrtloom_core::kanban::KanbanBoard;
use wyrtloom_core::listener::Listener;
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::messages::{listening, Answered, Listening, Messages, Stand, Topics};
use wyrtloom_core::plugin::{Capability, PluginClass, PluginManifest};
use wyrtloom_core::order::Place;
use wyrtloom_core::provider::LlmProvider;
use wyrtloom_core::router::{Keeper, Router};
use wyrtloom_core::sandbox::SandboxRuntime;
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::skill_checker::SkillChecker;
use wyrtloom_core::skill_picker::SkillPicker;
use wyrtloom_core::skill_source::{NamedSource, SkillSource};
use wyrtloom_core::skill_watch::NamedChecker;
use wyrtloom_core::skills::SkillStore;
use wyrtloom_core::settings::{ModelsOffered, Settings as Described, Values};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::SemVer;
use wyrtloom_core::workspace::{mark_invisible, Workspace};
use wyrtloom_dashboard_api::server::{Dashboard, Settings as DashboardSettings};
use wyrtloom_provider_claude::ClaudeProvider;
use wyrtloom_provider_claude_plan::{ClaudePlanProvider, CLAUDE_BASE_URL as CLAUDE_PLAN_URL};
use wyrtloom_provider_hermes::HermesProvider;
use wyrtloom_provider_nous::NousProvider;
use wyrtloom_workspace_files::FilesWorkspace;
use wyrtloom_workspace_git::GitWorkspace;

/// What this process was started to do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Run one example task and exit. Starts no frontend.
    Demo,
    /// Run requested tasks, with the frontend if one is enabled, until stopped.
    Serve,
}

/// What the host hands to plugins when it constructs them.
#[derive(Clone)]
pub struct Wiring {
    /// SQLite file for the board; `None` keeps it in memory.
    pub kanban_db: Option<String>,
    /// SQLite file for the call log; `None` keeps it in memory.
    pub logger_db: Option<String>,
    pub provider: ProviderSection,
    /// Others that a card may choose.
    pub choices: Vec<ProviderChoice>,
    /// Ask a human on the terminal when an agent blocks.
    pub interactive: bool,
    pub mode: Mode,
    /// The config file in use, which a frontend may read and edit.
    pub config_path: String,
}

impl Wiring {
    /// `[storage]` wins over the environment, so one file drives every host.
    pub fn from_env(cfg: &Config, config_path: String, mode: Mode) -> Self {
        let env = |name| std::env::var(name).ok().filter(|p| !p.is_empty());
        Self {
            kanban_db: cfg.storage.kanban_db.clone().or_else(|| env("WYRTLOOM_KANBAN_DB")),
            logger_db: cfg.storage.logger_db.clone().or_else(|| env("WYRTLOOM_LOGGER_DB")),
            provider: cfg.provider.clone(),
            choices: cfg.choices.clone(),
            interactive: std::env::var_os("WYRTLOOM_INTERACTIVE").is_some(),
            mode,
            config_path,
        }
    }
}

/// Where checkers keep what projects need to run their tests, and the key that the
/// record of checks is stamped with.
pub const CHECK_DATA: &str = "check-data";

/// The running plugins, by the contract each one provides.
pub struct Plugins {
    pub kanban: Arc<dyn KanbanBoard>,
    /// The usual one first, then those that a card may choose.
    pub providers: Vec<Provider>,
    pub logger: Arc<dyn CallLogger>,
    pub sandbox: Arc<dyn SandboxRuntime>,
    pub escalation: Arc<dyn HumanEscalation>,
    /// Present when serving with a workspace plugin enabled, even if there are no projects yet.
    pub workspace: Option<Arc<Router>>,
    /// Empty unless `[check]` is on and this is serving.
    pub checkers: Vec<Arc<dyn Checker>>,
    /// Plugins that listen or publish, when serving.
    pub members: Vec<Member>,
    /// Present when serving with the plugin enabled.
    pub bus: Option<Arc<dyn MessageBus>>,
    /// Picks a model for cards that leave it to the host, if one is enabled.
    pub model_router: Option<Arc<dyn ModelRouter>>,
    /// Present when serving with the plugin enabled.
    pub skills: Option<Arc<dyn SkillStore>>,
    /// Picks skills for cards that nobody chose any for, if one is enabled.
    pub skill_picker: Option<Arc<dyn SkillPicker>>,
    /// All of them judge each version of a skill.
    pub skill_checkers: Vec<NamedChecker>,
    /// Where skills can be looked for on the web. Empty without a store to keep them.
    pub skill_sources: Vec<NamedSource>,
    /// Present when serving with a frontend enabled.
    pub frontend: Option<Arc<dyn Frontend>>,
    /// Held while serving: one worker per board, and one writer of the frontend's
    /// audit log. The operating system releases it when the process ends.
    pub lock: Option<File>,
}

/// A provider with the model that it is to run.
pub struct Provider {
    pub info: ProviderInfo,
    pub section: ProviderSection,
    pub provider: Arc<dyn LlmProvider>,
    /// All providers of a choice, this one first. Empty if there are no others and no limit.
    pub order: Arc<[Place]>,
}

/// How to construct a plugin, which also fixes the contract it provides.
enum Construct {
    Kanban(fn(&Wiring) -> Result<Arc<dyn KanbanBoard>>),
    /// With the name that config sections use it by.
    Provider(&'static str, fn(&ProviderSection) -> Result<Arc<dyn LlmProvider>>),
    Logger(fn(&Wiring) -> Result<Arc<dyn CallLogger>>),
    Sandbox(fn(&Wiring) -> Result<Arc<dyn SandboxRuntime>>),
    Escalation(fn(&Wiring) -> Result<Arc<dyn HumanEscalation>>),
    Frontend(fn(&Settings) -> Result<Arc<dyn Frontend>>),
    /// One for each way to keep projects.
    Workspace(fn(&Values) -> Result<Arc<dyn Workspace>>),
    /// One for each language.
    Check(fn(&Values) -> Result<Arc<dyn Checker>>),
    Listener(fn(&Values) -> Result<Arc<dyn Listener>>),
    /// It keeps its messages on the board.
    Bus(fn(Arc<dyn KanbanBoard>) -> Result<Arc<dyn MessageBus>>),
    /// Starting it opens nothing.
    #[cfg_attr(not(feature = "switchyard"), allow(dead_code))]
    ModelRouter(fn(&Values) -> Result<Arc<dyn ModelRouter>>),
    SkillStore(fn(&Values) -> Result<Arc<dyn SkillStore>>),
    /// Starting it opens nothing.
    SkillPicker(fn(&Values) -> Result<Arc<dyn SkillPicker>>),
    /// Starting it opens nothing.
    SkillCheck(fn(&Values) -> Result<Arc<dyn SkillChecker>>),
    /// One for each place on the web. Starting it sends nothing.
    SkillSource(fn(&Values) -> Result<Arc<dyn SkillSource>>),
}

impl Construct {
    fn contract(&self) -> &'static str {
        match self {
            Construct::Kanban(_) => "wyrtloom.kanban",
            Construct::Provider(..) => "wyrtloom.provider",
            Construct::Logger(_) => "wyrtloom.logger",
            Construct::Sandbox(_) => "wyrtloom.sandbox",
            Construct::Escalation(_) => "wyrtloom.escalation",
            Construct::Frontend(_) => "wyrtloom.frontend",
            Construct::Workspace(_) => "wyrtloom.workspace",
            Construct::Check(_) => "wyrtloom.check",
            Construct::Listener(_) => "wyrtloom.listener",
            Construct::Bus(_) => "wyrtloom.bus",
            Construct::ModelRouter(_) => "wyrtloom.model_router",
            Construct::SkillStore(_) => "wyrtloom.skill_store",
            Construct::SkillPicker(_) => "wyrtloom.skill_picker",
            Construct::SkillCheck(_) => "wyrtloom.skill_checker",
            Construct::SkillSource(_) => "wyrtloom.skill_source",
        }
    }

    /// Whether several enabled plugins may provide this contract.
    fn is_shared(&self) -> bool {
        matches!(
            self,
            Construct::Provider(..)
                | Construct::Workspace(_)
                | Construct::Check(_)
                | Construct::Listener(_)
                | Construct::SkillCheck(_)
                | Construct::SkillSource(_)
        )
    }
}

/// A compiled-in plugin. This, not the config, is the authority on what it is.
struct Builtin {
    name: &'static str,
    /// Major, minor, patch. Each plugin's contract version equals its own.
    version: (u32, u32, u32),
    class: PluginClass,
    /// The capabilities it needs under this wiring and its own settings.
    needs: fn(&Wiring, &Settings) -> Result<Vec<Capability>>,
    /// What may be in `[plugin.settings]`. Anything else there is an error.
    settings: fn() -> Described,
    /// What it publishes and listens for.
    messages: fn() -> Messages,
    construct: Construct,
}

/// For a plugin without settings. Its wiring is in `[storage]`, `[provider]` and `[[project]]`.
fn described(title: &'static str, about: &'static str) -> Described {
    Described { title, about, fields: vec![] }
}

static CATALOG: &[Builtin] = &[
    Builtin {
        name: "plugin-kanban-sqlite",
        version: (0, 7, 0),
        class: PluginClass::Unsafe,
        settings: || described("Board", "Keeps the cards, in a file."),
        needs: |w, _| db_needs(&w.kanban_db),
        messages: Messages::default,
        construct: Construct::Kanban(|w| {
            Ok(Arc::new(match &w.kanban_db {
                Some(path) => SqliteKanbanBoard::open(path)?,
                None => SqliteKanbanBoard::in_memory()?,
            }))
        }),
    },
    Builtin {
        name: "plugin-provider-ollama",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: || described("Ollama", "Runs models on this computer."),
        needs: |w, _| provider_needs(w, "ollama"),
        messages: Messages::default,
        construct: Construct::Provider("ollama", |p| {
            let ollama = OllamaProvider::new(p.base_url.clone()).map_err(|e| anyhow!(e))?;
            Ok(Arc::new(ollama.with_context(p.context_tokens)))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-nous",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_provider_nous::settings,
        needs: |w, _| provider_needs(w, "nous"),
        // The key comes from NOUS_API_KEY, never from the config, and the crate
        // refuses to send it anywhere but the hosted endpoint or loopback.
        messages: Messages::default,
        construct: Construct::Provider("nous", |p| {
            Ok(Arc::new(NousProvider::from_env_at(&p.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-claude",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_provider_claude::settings,
        needs: |w, _| provider_needs(w, "claude"),
        // The key comes from ANTHROPIC_API_KEY and only goes to Anthropic or loopback.
        messages: Messages::default,
        construct: Construct::Provider("claude", |p| {
            Ok(Arc::new(ClaudeProvider::from_env_at(&p.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-claude-plan",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_provider_claude_plan::settings,
        // It starts the `claude` program, but without tools: the model can run nothing, so
        // this is not a shell.
        needs: |w, _| provider_needs(w, "claude-plan"),
        messages: Messages::default,
        construct: Construct::Provider("claude-plan", |p| {
            Ok(Arc::new(ClaudePlanProvider::open(&p.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-hermes",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_provider_hermes::settings,
        // Hermes is an agent with a terminal: a task given to it can run commands
        // on this machine, even though they are not run by this process.
        needs: |w, _| {
            let mut needs = provider_needs(w, "hermes")?;
            needs.push(Capability::Shell);
            Ok(needs)
        },
        // The key comes from HERMES_API_KEY and is only sent to loopback.
        messages: Messages::default,
        construct: Construct::Provider("hermes", |p| {
            Ok(Arc::new(HermesProvider::from_env_at(&p.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "plugin-logger-sqlite",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: || described("Call log", "Keeps every call to the model, in a file."),
        needs: |w, _| db_needs(&w.logger_db),
        messages: Messages::default,
        construct: Construct::Logger(|w| {
            Ok(Arc::new(match &w.logger_db {
                Some(path) => SqliteCallLogger::open(path)?,
                None => SqliteCallLogger::in_memory()?,
            }))
        }),
    },
    Builtin {
        name: "plugin-sandbox-wasmtime",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: || described("WebAssembly sandbox", "Runs small modules that can reach nothing."),
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::Sandbox(|_| Ok(Arc::new(WasmtimeSandbox::new()?))),
    },
    Builtin {
        name: "plugin-escalation-cli",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: || described("Questions in the terminal", "Asks there when an agent is stuck, if Wyrtloom is started for that. Otherwise the card waits for an answer."),
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::Escalation(|w| {
            // When serving, only the terminal one is used: see `serve` in main.rs.
            Ok(if w.interactive {
                Arc::new(CliEscalation::new())
            } else {
                Arc::new(ScriptedEscalation::stop())
            })
        }),
    },
    Builtin {
        name: "wyrtloom-dashboard-api",
        version: (0, 2, 0),
        class: PluginClass::Unsafe,
        settings: DashboardSettings::described,
        needs: |w, settings| {
            let settings = DashboardSettings::from_config(settings)?;
            // It also writes the config file, through PUT /api/config.
            let mut needs = vec![Capability::Network(settings.bind.ip().to_string())];
            for path in settings.files().into_iter().chain([w.config_path.as_str()]) {
                let need = writes_beside(path)?;
                if !needs.contains(&need) {
                    needs.push(need);
                }
            }
            Ok(needs)
        },
        messages: Messages::default,
        construct: Construct::Frontend(|settings| {
            Ok(Arc::new(Dashboard::open(DashboardSettings::from_config(settings)?)?))
        }),
    },
    Builtin {
        name: GIT,
        version: (0, 2, 0),
        class: PluginClass::Unsafe,
        settings: || described("Git repositories", "Lets cards work on projects in Git. Keeps each card's changes on a branch of its own."),
        // It runs the `git` program on the repositories in [[project]], and writes
        // nowhere else.
        needs: |_, _| Ok(vec![Capability::Git]),
        messages: Messages::default,
        construct: Construct::Workspace(|_| Ok(Arc::new(GitWorkspace::open(&[]).map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-workspace-files",
        version: (0, 2, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_workspace_files::settings,
        needs: |_, settings| {
            let values = serde_json::to_value(settings)?;
            let places = wyrtloom_workspace_files::places(values.as_object().unwrap_or(&Values::new()));
            let (folders, store) = places.map_err(|e| anyhow!(e))?;
            let mut needs = vec![writes_beside(&format!("{store}/x"))?];
            for folder in folders {
                needs.extend([Capability::FileRead(folder.clone()), Capability::FileWrite(folder)]);
            }
            Ok(needs)
        },
        messages: Messages::default,
        construct: Construct::Workspace(|values| Ok(Arc::new(FilesWorkspace::new(values).map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-skills",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_skills::settings,
        needs: |_, settings| {
            let values = serde_json::to_value(settings)?;
            let places = wyrtloom_skills::places(values.as_object().unwrap_or(&Values::new()));
            let (folders, store) = places.map_err(|e| anyhow!(e))?;
            let mut needs = vec![writes_beside(&format!("{store}/x"))?];
            needs.extend(folders.into_iter().map(Capability::FileRead));
            Ok(needs)
        },
        messages: Messages::default,
        construct: Construct::SkillStore(|values| Ok(Arc::new(wyrtloom_skills::Skills::open(values).map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-skill-picker",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_skill_picker::settings,
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::SkillPicker(|values| Ok(Arc::new(wyrtloom_skill_picker::Picker::new(values)))),
    },
    Builtin {
        name: "wyrtloom-skill-check",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_skill_check::settings,
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::SkillCheck(|values| Ok(Arc::new(wyrtloom_skill_check::Checker::new(values)))),
    },
    Builtin {
        name: "wyrtloom-skills-hermes",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_skills_hermes::settings,
        needs: |_, _| Ok(wyrtloom_skills_hermes::HOSTS.map(|h| Capability::Network(h.into())).to_vec()),
        messages: Messages::default,
        construct: Construct::SkillSource(|_| Ok(Arc::new(wyrtloom_skills_hermes::Hermes::new().map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-skills-clawhub",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_skills_clawhub::settings,
        needs: |_, _| Ok(vec![Capability::Network(wyrtloom_skills_clawhub::HOST.into())]),
        messages: Messages::default,
        construct: Construct::SkillSource(|_| Ok(Arc::new(wyrtloom_skills_clawhub::ClawHub::new().map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-check-python",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_check_python::settings,
        // It runs the tests of projects, which agents write, in a sandbox.
        needs: |_, _| Ok(vec![Capability::SandboxedRun, writes_beside(&format!("{CHECK_DATA}/x"))?]),
        messages: wyrtloom_check_python::messages,
        construct: Construct::Check(|settings| {
            Ok(Arc::new(PythonChecker::with_settings(CHECK_DATA, settings).map_err(|e| anyhow!(e))?))
        }),
    },
    // Those that only listen, publish and answer. What they may ask of the host is agreed
    // to apart from their capabilities: see `Right`.
    Builtin {
        name: "wyrtloom-clock",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_clock::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_clock::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_clock::Clock::new(values)))),
    },
    Builtin {
        name: "wyrtloom-stall-watch",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_stall_watch::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_stall_watch::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_stall_watch::StallWatch::new(values)))),
    },
    Builtin {
        name: "wyrtloom-secret-scan",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_secret_scan::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_secret_scan::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_secret_scan::SecretScan::new(values)))),
    },
    Builtin {
        name: "wyrtloom-protected-paths",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_protected_paths::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_protected_paths::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_protected_paths::ProtectedPaths::new(values)))),
    },
    Builtin {
        name: "wyrtloom-dependency-guard",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_dependency_guard::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_dependency_guard::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_dependency_guard::DependencyGuard::new(values)))),
    },
    Builtin {
        name: "wyrtloom-review-tests",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_review_tests::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_review_tests::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_review_tests::ReviewTests::new(values)))),
    },
    Builtin {
        name: "wyrtloom-recheck-merged",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_recheck_merged::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_recheck_merged::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_recheck_merged::RecheckMerged::new(values)))),
    },
    Builtin {
        name: "wyrtloom-fix-tests",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_fix_tests::settings,
        needs: |_, _| Ok(vec![]),
        messages: wyrtloom_fix_tests::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_fix_tests::FixTests::new(values)))),
    },
    Builtin {
        name: "wyrtloom-notify-webhook",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_notify_webhook::settings,
        needs: |_, _| Ok(vec![Capability::Network(wyrtloom_notify_webhook::host().map_err(|e| anyhow!(e))?)]),
        messages: wyrtloom_notify_webhook::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_notify_webhook::NotifyWebhook::from_env(values).map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "wyrtloom-journal",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        settings: wyrtloom_journal::settings,
        needs: |_, settings| {
            let values = serde_json::to_value(settings)?;
            let file = wyrtloom_journal::file(values.as_object().unwrap_or(&Values::new())).map_err(|e| anyhow!(e))?;
            Ok(vec![writes_beside(&file)?])
        },
        messages: wyrtloom_journal::messages,
        construct: Construct::Listener(|values| Ok(Arc::new(wyrtloom_journal::Journal::new(values).map_err(|e| anyhow!(e))?))),
    },
    Builtin {
        name: "plugin-bus-tokio",
        version: (1, 0, 0),
        class: PluginClass::Safe,
        settings: || described("Message bus", "Brings plugins the messages they listen for, and tries again if one fails."),
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::Bus(|board| Ok(Arc::new(LocalBus::new(board, Default::default())?))),
    },
    #[cfg(feature = "switchyard")]
    Builtin {
        name: "wyrtloom-router-switchyard",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        settings: wyrtloom_router_switchyard::settings,
        needs: |_, _| Ok(vec![]),
        messages: Messages::default,
        construct: Construct::ModelRouter(|values| {
            Ok(Arc::new(wyrtloom_router_switchyard::Switchyard::new(values).map_err(|e| anyhow!(e))?))
        }),
    },
];

/// A SQLite plugin writes its database and, beside it, SQLite's journal files.
fn db_needs(path: &Option<String>) -> Result<Vec<Capability>> {
    let Some(path) = path.as_deref().filter(|p| *p != ":memory:") else {
        return Ok(vec![]);
    };
    Ok(vec![writes_beside(path)?])
}

/// Writing a file takes write access to its directory, for journals and locks.
fn writes_beside(path: &str) -> Result<Capability> {
    validate_db_path(path).map_err(|e| anyhow!(e))?;
    let dir = Path::new(path).parent().unwrap_or(Path::new(""));
    // Spell relative directories from ".", as policies and manifests do.
    let relative: Vec<_> = dir
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    Ok(Capability::FileWrite(if dir.is_absolute() {
        dir.to_string_lossy().into_owned()
    } else if relative.is_empty() {
        ".".into()
    } else {
        format!("./{}", relative.join("/"))
    }))
}

/// A provider reaches the host in each section that names it, `[provider]` first. One
/// that no section names must not be enabled: its name goes into the call logs.
fn provider_needs(wiring: &Wiring, name: &str) -> Result<Vec<Capability>> {
    let places = wiring.choices.iter().flat_map(ProviderChoice::places).map(|(p, _)| p);
    let sections = std::iter::once(&wiring.provider).chain(places);
    let mut needs = vec![];
    for section in sections.filter(|p| p.name == name) {
        let host = url::Url::parse(&section.base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .context("[provider] base_url has no host")?;
        let need = Capability::Network(host);
        if !needs.contains(&need) {
            needs.push(need);
        }
    }
    ensure!(
        !needs.is_empty(),
        "[provider] name is '{}', but this plugin is the '{name}' provider, and no [[provider_choice]] names it",
        wiring.provider.name
    );
    Ok(needs)
}

/// The plugins that `cfg` enables, each with its entry, once all of them pass. Nothing
/// is constructed.
fn verify<'a>(cfg: &'a Config, wiring: &Wiring) -> Result<(BootstrappedSystem, Selected<'a>)> {
    let mut selected: Selected = vec![];
    let mut bootstrapper = Bootstrapper::new();
    for entry in cfg.plugins.iter().filter(|p| p.enabled) {
        let name = &entry.manifest.name;
        let builtin =
            approve(entry, wiring).with_context(|| format!("plugin '{name}' refused"))?;
        let contract = builtin.construct.contract();
        let one = !builtin.construct.is_shared();
        if let Some(other) = selected.iter().find(|(b, _)| one && b.construct.contract() == contract) {
            bail!("plugins '{}' and '{name}' both provide {contract}; enable only one", other.0.name);
        }
        selected.push((builtin, entry));
        bootstrapper.register_plugin(entry.manifest.clone(), || Arc::new(()));
    }

    let provides = |contract| selected.iter().any(|(b, _)| b.construct.contract() == contract);
    for contract in REQUIRED {
        ensure!(provides(contract), "no enabled [[plugin]] provides {contract}");
    }
    if cfg.check.enabled {
        for contract in ["wyrtloom.check", "wyrtloom.workspace"] {
            ensure!(provides(contract), "[check] needs an enabled [[plugin]] that provides {contract}");
        }
    }
    for (what, section) in sections(wiring) {
        ensure!(
            provider_named(&selected, &section.name).is_some(),
            "{what} needs an enabled [[plugin]] that is the '{}' provider",
            section.name
        );
    }
    if let Some((listener, _)) = selected.iter().find(|(b, _)| matches!(b.construct, Construct::Listener(_))) {
        ensure!(provides("wyrtloom.bus"), "plugin '{}' needs an enabled [[plugin]] that provides wyrtloom.bus", listener.name);
    }
    check_orders(&selected, wiring)?;
    model_router(&selected, wiring)?;
    skill_picker(&selected, wiring)?;
    skill_checkers(&selected, wiring)?;
    topics(cfg)?;
    // Locks and branches cannot hold an agent that has a terminal of its own.
    let runs_commands = selected.iter().any(|(b, _)| b.runs_commands(wiring));
    ensure!(
        !runs_commands || cfg.worker.parallel == 1,
        "[worker] parallel must be 1 with a provider that can run commands"
    );

    let sys = bootstrapper
        .run_with(SecurityModule::with_policy(cfg.security_policy()))
        .map_err(|e| anyhow!("{e}"))?;
    Ok((sys, selected))
}

type Selected<'a> = Vec<(&'static Builtin, &'a PluginEntry)>;

/// What a host cannot do without.
const REQUIRED: [&str; 5] =
    ["wyrtloom.kanban", "wyrtloom.provider", "wyrtloom.logger", "wyrtloom.sandbox", "wyrtloom.escalation"];

impl Builtin {
    /// Whether it is a provider that is an agent with a terminal.
    fn runs_commands(&self, wiring: &Wiring) -> bool {
        matches!(self.construct, Construct::Provider(..))
            && (self.needs)(wiring, &Settings::new()).is_ok_and(|n| n.contains(&Capability::Shell))
    }
}

/// Where the config says which provider runs cards, each with a name for errors.
fn sections(wiring: &Wiring) -> impl Iterator<Item = (String, &ProviderSection)> {
    let choices = wiring.choices.iter().flat_map(|c| c.places().map(|(p, _)| (format!("[[provider_choice]] '{}'", c.id), p)));
    std::iter::once(("[provider]".to_string(), &wiring.provider)).chain(choices)
}

/// Providers whose use costs nothing, or counts towards a subscription.
const NOT_BILLED: [&str; 2] = ["ollama", "claude-plan"];

/// Cards go on to the next provider by themselves, which must never cost more than a person
/// agreed to, nor let a card do more.
fn check_orders(selected: &Selected, wiring: &Wiring) -> Result<()> {
    for choice in wiring.choices.iter().filter(|c| !c.then.is_empty()) {
        for (place, limit) in choice.places() {
            let (id, name) = (&choice.id, &place.name);
            ensure!(
                !provider_named(selected, name).is_some_and(|b| b.runs_commands(wiring)),
                "[[provider_choice]] '{id}' has several providers, so '{name}', which can run commands, cannot be one of them"
            );
            ensure!(
                limit.is_some() || NOT_BILLED.contains(&name.as_str()),
                "[[provider_choice]] '{id}' has several providers, so '{name}' needs a limit_usd, the most to spend there in a month"
            );
        }
    }
    Ok(())
}

/// The plugin that picks models, if one is enabled. A model has a say in what it picks, so it
/// may only pick what a person set up, and nothing that can do more than other cards can.
fn model_router(selected: &Selected, wiring: &Wiring) -> Result<Option<Arc<dyn ModelRouter>>> {
    let found = selected.iter().find_map(|(b, entry)| match &b.construct {
        Construct::ModelRouter(open) => Some((b.name, open, entry)),
        _ => None,
    });
    let Some((name, open, entry)) = found else { return Ok(None) };
    let router = open(&plugin_values(entry)?).with_context(|| format!("plugin '{name}' failed to start"))?;
    ensure!(
        !wiring.choices.iter().any(|c| c.id == AUTO),
        "plugin '{name}' needs the name '{AUTO}' for itself; give the [[provider_choice]] '{AUTO}' another id"
    );
    for choice in router.picks().into_iter().chain(router.asks()) {
        may_use(selected, wiring, name, &choice)?;
    }
    Ok(Some(router))
}

/// Whether the plugin `name` may have the model `choice` used for it.
fn may_use(selected: &Selected, wiring: &Wiring, name: &str, choice: &Option<String>) -> Result<()> {
    let section = match choice {
        None => &wiring.provider,
        Some(id) => {
            let found = wiring.choices.iter().find(|c| c.id == *id);
            &found.with_context(|| format!("plugin '{name}' uses the model choice '{id}', which does not exist"))?.provider
        }
    };
    ensure!(
        !provider_named(selected, &section.name).is_some_and(|b| b.runs_commands(wiring)),
        "plugin '{name}' may not use '{}', as it can run commands; only a person may choose that",
        choice.as_deref().unwrap_or("the usual provider")
    );
    Ok(())
}

/// The plugins that check skills. They read what strangers wrote, so a model that can run
/// commands is never asked, not even as the usual one.
fn skill_checkers(selected: &Selected, wiring: &Wiring) -> Result<Vec<NamedChecker>> {
    let mut found = vec![];
    for (b, entry) in selected {
        let Construct::SkillCheck(open) = &b.construct else { continue };
        let checker = open(&plugin_values(entry)?).with_context(|| format!("plugin '{}' failed to start", b.name))?;
        may_use(selected, wiring, b.name, &checker.asks())?;
        let (major, minor, patch) = b.version;
        found.push(NamedChecker { name: b.name.into(), version: format!("{major}.{minor}.{patch}"), checker });
    }
    Ok(found)
}

/// The plugin that picks skills, if one is enabled. Without a store it has nothing to do,
/// which is no reason not to start.
fn skill_picker(selected: &Selected, wiring: &Wiring) -> Result<Option<Arc<dyn SkillPicker>>> {
    let found = selected.iter().find_map(|(b, entry)| match &b.construct {
        Construct::SkillPicker(open) => Some((b.name, open, entry)),
        _ => None,
    });
    let Some((name, open, entry)) = found else { return Ok(None) };
    let picker = open(&plugin_values(entry)?).with_context(|| format!("plugin '{name}' failed to start"))?;
    // Otherwise it is the card's own, and those that run commands are not picked for.
    if let choice @ Some(_) = picker.asks() {
        may_use(selected, wiring, name, &choice)?;
    }
    Ok(Some(picker))
}

fn provider_named(selected: &Selected, name: &str) -> Option<&'static Builtin> {
    selected.iter().map(|(b, _)| *b).find(|b| matches!(b.construct, Construct::Provider(n, _) if n == name))
}

/// What each provider has at `address`, those with models first. One that can run commands
/// is only asked if it is enabled: turning it on is for the config file.
pub fn models_at(cfg: &Config, wiring: &Wiring, address: &str) -> Vec<ModelsOffered> {
    let asked = CATALOG.iter().filter_map(|builtin| {
        let Construct::Provider(name, _) = &builtin.construct else { return None };
        let provider = ProviderSection { name: name.to_string(), base_url: address.into(), ..Default::default() };
        let mut wiring = wiring.clone();
        wiring.choices.push(ProviderChoice { id: "new".into(), provider: provider.clone(), limit_usd: None, then: vec![] });
        let refused = builtin.runs_commands(&wiring) && !is_on(cfg, builtin);
        Some((builtin, provider, refused))
    });
    ask_for_models(asked.collect())
}

/// What every provider has that `cfg` uses, each at its own address, and a Claude plan if
/// someone is signed in to one here.
pub fn models_known(cfg: &Config) -> Vec<ModelsOffered> {
    let mut asked: Vec<(&'static Builtin, ProviderSection, bool)> = vec![];
    for section in std::iter::once(&cfg.provider).chain(cfg.choices.iter().flat_map(ProviderChoice::places).map(|(p, _)| p)) {
        let named = |b: &&Builtin| matches!(&b.construct, Construct::Provider(name, _) if *name == section.name);
        let Some(builtin) = CATALOG.iter().find(named).filter(|b| is_on(cfg, b)) else { continue };
        if !asked.iter().any(|(_, s, _)| s.name == section.name && s.base_url == section.base_url) {
            asked.push((builtin, section.clone(), false));
        }
    }
    // Few people would think of its address. This only asks a program on this computer, and
    // does not trouble those who have no plan.
    let plan = ProviderSection { name: "claude-plan".into(), base_url: CLAUDE_PLAN_URL.into(), ..Default::default() };
    let extra = !asked.iter().any(|(_, s, _)| s.name == plan.name);
    if let Some(builtin) = CATALOG.iter().find(|b| extra && matches!(b.construct, Construct::Provider("claude-plan", _))) {
        asked.push((builtin, plan, false));
    }
    let mut offers = ask_for_models(asked);
    offers.retain(|o| !extra || o.provider != "claude-plan" || !o.models.is_empty());
    offers
}

fn is_on(cfg: &Config, builtin: &Builtin) -> bool {
    cfg.plugins.iter().any(|p| p.enabled && p.manifest.name == builtin.name)
}

/// Ask all at once. The last of each three says that it must not be asked.
fn ask_for_models(asked: Vec<(&'static Builtin, ProviderSection, bool)>) -> Vec<ModelsOffered> {
    let ask = |(builtin, provider, refused): (&'static Builtin, ProviderSection, bool)| {
        let Construct::Provider(_, open) = &builtin.construct else { return None };
        let found = if refused {
            Err("it can run commands, so it must first be turned on in the config file".into())
        } else {
            open(&provider).map_err(|e| format!("{e:#}")).and_then(|p| p.offer().map_err(|e| e.to_string()))
        };
        let (mut models, why) = match found {
            Ok(models) if models.is_empty() => (models, Some("there are no models".to_string())),
            Ok(models) => (models, None),
            Err(why) => (vec![], Some(mark_invisible(&why))),
        };
        // The texts are from whatever answered.
        models.retain(|m| m.id.len() <= 200 && mark_invisible(&m.id) == m.id);
        for m in &mut models {
            m.description = m.description.take().map(|d| mark_invisible(&d).chars().take(200).collect());
        }
        let address = crate::settings::without_credentials(&provider.base_url);
        Some(ModelsOffered { provider: provider.name, title: (builtin.settings)().title.into(), address, models, why })
    };
    let mut offers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = asked.into_iter().map(|a| scope.spawn(move || ask(a))).collect();
        asked.into_iter().filter_map(|a| a.join().ok().flatten()).collect()
    });
    offers.sort_by_key(|o| o.models.is_empty());
    offers
}

/// The usual provider, and then each that a card may choose.
fn open_providers(selected: &Selected, wiring: &Wiring) -> Result<Vec<Provider>> {
    let open_one = |what: &str, section: &ProviderSection| {
        let builtin = provider_named(selected, &section.name);
        let Some((builtin, Construct::Provider(_, open))) = builtin.map(|b| (b, &b.construct)) else {
            bail!("no enabled [[plugin]] provides wyrtloom.provider for {what}");
        };
        let provider = open(section).with_context(|| format!("plugin '{}' failed to start for {what}", builtin.name))?;
        Ok((builtin, provider))
    };
    let (builtin, provider) = open_one("[provider]", &wiring.provider)?;
    let usual = Provider {
        info: ProviderInfo {
            id: None,
            name: wiring.provider.name.clone(),
            model: wiring.provider.model.clone(),
            runs_commands: builtin.runs_commands(wiring),
            own_skills: provider.has_own_skills(),
        },
        section: wiring.provider.clone(),
        provider,
        order: Arc::new([]),
    };
    let choices = wiring.choices.iter().map(|choice| {
        let what = format!("[[provider_choice]] '{}'", choice.id);
        let (builtin, provider) = open_one(&what, &choice.provider)?;
        let mut order = vec![];
        if choice.limit_usd.is_some() || !choice.then.is_empty() {
            order.push(Place::new(choice.provider.name.clone(), choice.provider.model.clone(), provider.clone(), choice.limit_usd));
        }
        for next in &choice.then {
            let (_, provider) = open_one(&what, &next.provider)?;
            order.push(Place::new(next.provider.name.clone(), next.provider.model.clone(), provider, next.limit_usd));
        }
        let section = ProviderSection {
            // A conversation must fit wherever it goes on.
            context_tokens: choice.places().map(|(p, _)| p.context_tokens).min().unwrap_or(choice.provider.context_tokens),
            ..choice.provider.clone()
        };
        Ok(Provider {
            info: ProviderInfo {
                id: Some(choice.id.clone()),
                name: section.name.clone(),
                model: section.model.clone(),
                runs_commands: builtin.runs_commands(wiring),
                own_skills: provider.has_own_skills(),
            },
            section,
            provider,
            order: order.into(),
        })
    });
    std::iter::once(Ok(usual)).chain(choices).collect()
}

/// Verify the plugins `cfg` enables and, only once all of them pass, construct
/// them. Any mismatch is an error; there is no fallback set.
pub fn boot(cfg: &Config, wiring: &Wiring) -> Result<(BootstrappedSystem, Plugins)> {
    let (sys, selected) = verify(cfg, wiring)?;
    /// The one selected constructor of a kind, or an error naming the contract.
    macro_rules! constructor {
        ($kind:ident, $contract:literal) => {
            selected
                .iter()
                .find_map(|(b, _)| match &b.construct {
                    Construct::$kind(f) => Some((b.name, f)),
                    _ => None,
                })
                .context(concat!("no enabled [[plugin]] provides ", $contract))?
        };
    }
    let kanban = constructor!(Kanban, "wyrtloom.kanban");
    let logger = constructor!(Logger, "wyrtloom.logger");
    let sandbox = constructor!(Sandbox, "wyrtloom.sandbox");
    let escalation = constructor!(Escalation, "wyrtloom.escalation");

    let frontend = selected.iter().find_map(|(b, entry)| match &b.construct {
        Construct::Frontend(f) => Some((b.name, f, &entry.settings)),
        _ => None,
    });

    fn start<T>((name, f): (&str, &fn(&Wiring) -> Result<T>), wiring: &Wiring) -> Result<T> {
        f(wiring).with_context(|| format!("plugin '{name}' failed to start"))
    }
    let serving = wiring.mode == Mode::Serve;
    // Before anything else: opening the frontend's audit log writes to its anchor,
    // which must not happen under a runtime that is already using it.
    let lock = serving.then(|| lock_board(wiring)).transpose()?;
    // First, so that a missing API key is reported before databases are created.
    let providers = open_providers(&selected, wiring)?;
    let kanban = start(kanban, wiring)?;
    let mut members = vec![];
    let mut bus = None;
    let mut skills: Option<Arc<dyn SkillStore>> = None;
    let mut skill_sources = vec![];
    for (builtin, entry) in selected.iter().filter(|_| serving) {
        let failed = || format!("plugin '{}' failed to start", builtin.name);
        match &builtin.construct {
            Construct::Listener(open) => {
                let messages = (builtin.messages)();
                members.push(Member {
                    name: builtin.name.into(),
                    listener: open(&plugin_values(entry)?).with_context(failed)?,
                    allowed: entry.listens.clone(),
                    // What it never declared is not its to use, whatever the config says.
                    rights: messages.uses.iter().filter(|r| entry.may.contains(r)).copied().collect(),
                    messages,
                })
            }
            Construct::Bus(open) => bus = Some(open(kanban.clone()).with_context(failed)?),
            Construct::SkillStore(open) => skills = Some(open(&plugin_values(entry)?).with_context(failed)?),
            Construct::SkillSource(open) => skill_sources.push(NamedSource {
                name: builtin.name.into(),
                title: (builtin.settings)().title.into(),
                source: open(&plugin_values(entry)?).with_context(failed)?,
            }),
            _ => {}
        }
    }
    let plugins = Plugins {
        lock,
        members,
        bus,
        skill_sources: if skills.is_some() { skill_sources } else { vec![] },
        skills,
        model_router: model_router(&selected, wiring)?,
        skill_picker: skill_picker(&selected, wiring)?,
        skill_checkers: skill_checkers(&selected, wiring)?,
        providers,
        kanban,
        logger: start(logger, wiring)?,
        sandbox: start(sandbox, wiring)?,
        escalation: start(escalation, wiring)?,
        workspace: if serving { router(&selected, &cfg.projects)? } else { None },
        checkers: if serving && cfg.check.enabled { allowed_checkers(cfg, wiring)? } else { vec![] },
        frontend: frontend
            .filter(|_| serving)
            .map(|(name, open, settings)| {
                open(settings).with_context(|| format!("plugin '{name}' failed to start"))
            })
            .transpose()?,
    };
    Ok((sys, plugins))
}

/// Looks after projects that name no plugin, as it was the only one when that was allowed.
pub const GIT: &str = "wyrtloom-workspace-git";

/// The workspace plugins in `selected`, each with its projects. `None` if there are none.
fn router(selected: &Selected, projects: &[Project]) -> Result<Option<Arc<Router>>> {
    let mut keepers = vec![];
    for (builtin, entry) in selected {
        let Construct::Workspace(open) = &builtin.construct else { continue };
        let failed = || format!("plugin '{}' failed to start", builtin.name);
        keepers.push(Keeper {
            name: builtin.name.into(),
            title: (builtin.settings)().title.into(),
            workspace: open(&plugin_values(entry)?).with_context(failed)?,
        });
    }
    Ok((!keepers.is_empty()).then(|| Arc::new(Router::new(keepers, GIT, projects))))
}

/// The projects as a host started with `cfg` would have them, without starting one.
pub fn workspace(cfg: &Config, wiring: &Wiring) -> Result<Option<Arc<Router>>> {
    let (_, selected) = verify(cfg, wiring)?;
    router(&selected, &cfg.projects)
}

/// The checkers that may hear of finished work, which is how they come to check it.
fn allowed_checkers(cfg: &Config, wiring: &Wiring) -> Result<Vec<Arc<dyn Checker>>> {
    let mut cfg = cfg.clone();
    cfg.plugins.retain(|e| gate_listening(e).is_some_and(|l| l != Listening::Off));
    checkers(&cfg, wiring)
}

/// How far the entry's plugin has a say about finished work. `None` if it wants none.
fn gate_listening(entry: &PluginEntry) -> Option<Listening> {
    let builtin = CATALOG.iter().find(|b| b.name == entry.manifest.name)?;
    let listens = (builtin.messages)().listens;
    listens.iter().find(|l| l.answers).map(|l| listening(l, &entry.listens))
}

fn is_checker(entry: &PluginEntry) -> bool {
    entry.enabled && CATALOG.iter().any(|b| b.name == entry.manifest.name && matches!(b.construct, Construct::Check(_)))
}

/// Whether work has to be checked before it can be merged without a second yes.
pub fn checks_required(cfg: &Config) -> bool {
    cfg.plugins.iter().any(|e| is_checker(e) && gate_listening(e) == Some(Listening::Required))
}

/// Checks that people turned on and that cannot happen, as the checker may not listen.
/// Leaving them out without a word would make work look better than it is.
pub fn standing(cfg: &Config) -> Vec<Answered> {
    let unheard = |e: &&PluginEntry| cfg.check.enabled && is_checker(e) && gate_listening(e) == Some(Listening::Off);
    let answer = |e: &PluginEntry| Answered {
        listener: e.manifest.name.clone(),
        stand: Stand::Missing,
        reason: "It may not listen for finished work, so nothing was tested. An Admin can allow it in Settings.".into(),
        advice: String::new(),
        required: true,
    };
    cfg.plugins.iter().filter(unheard).map(answer).collect()
}

/// The checkers that `cfg` enables and allows.
pub fn checkers(cfg: &Config, wiring: &Wiring) -> Result<Vec<Arc<dyn Checker>>> {
    let security = SecurityModule::with_policy(cfg.security_policy());
    let mut checkers = vec![];
    for entry in cfg.plugins.iter().filter(|p| p.enabled) {
        let name = &entry.manifest.name;
        // Others are not asked about, so that a project can be prepared in any case.
        let Some(Construct::Check(open)) = CATALOG.iter().find(|b| b.name == name).map(|b| &b.construct) else {
            continue;
        };
        approve(entry, wiring).with_context(|| format!("plugin '{name}' refused"))?;
        security.verify(&entry.manifest).map_err(|e| anyhow!("plugin '{name}' refused: {e}"))?;
        checkers.push(open(&plugin_values(entry)?).with_context(|| format!("plugin '{name}' failed to start"))?);
    }
    Ok(checkers)
}

/// Make this process the board's only worker.
fn lock_board(wiring: &Wiring) -> Result<File> {
    let db = wiring
        .kanban_db
        .as_deref()
        .filter(|p| *p != ":memory:")
        .context("serving needs a board on disk; set [storage] kanban_db")?;
    let path = format!("{db}.worker.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {path}"))?;
    file.try_lock().map_err(|e| anyhow!("another runtime is already serving {db}: {e}"))?;
    Ok(file)
}

/// Match an entry to its catalog plugin and check that it describes that plugin
/// truthfully and admits to every capability it will use.
fn approve(entry: &PluginEntry, wiring: &Wiring) -> Result<&'static Builtin> {
    let declared = &entry.manifest;
    let builtin = CATALOG
        .iter()
        .find(|b| b.name == declared.name)
        .context("not compiled into this host")?;

    let (major, minor, patch) = builtin.version;
    let version = SemVer::new(major, minor, patch);
    ensure!(declared.version == version, "version must be {version}, not {}", declared.version);
    ensure!(
        declared.class == builtin.class,
        "class must be {:?}, not {:?}",
        builtin.class,
        declared.class
    );
    let contract = builtin.construct.contract();
    ensure!(
        declared.implements == [(contract.to_string(), version.clone())],
        "implements must be exactly {contract} {version}"
    );
    let described = (builtin.settings)();
    ensure!(
        !described.fields.is_empty() || entry.settings.is_empty(),
        "takes no settings; use [storage] and [provider]"
    );
    described.check(&plugin_values(entry)?).map_err(|e| anyhow!("[plugin.settings] {e}"))?;

    let needed = (builtin.needs)(wiring, &entry.settings)?;
    // Judge coverage with the security module itself, treating the declared
    // capabilities as the policy, so both checks share one set of matching rules.
    let required = PluginManifest { capabilities: needed.clone(), ..declared.clone() };
    ensure!(
        SecurityModule::with_policy(policy_of(&declared.capabilities)).verify(&required).is_ok(),
        "its capabilities must cover {needed:?}, but the entry declares {:?}",
        declared.capabilities
    );
    Ok(builtin)
}

/// The policy that grants exactly `capabilities`.
pub fn policy_of(capabilities: &[Capability]) -> SecurityPolicy {
    let mut policy = SecurityPolicy::deny_all();
    for capability in capabilities {
        match capability {
            Capability::FileRead(p) => policy.file_read_prefixes.push(p.clone()),
            Capability::FileWrite(p) => policy.file_write_prefixes.push(p.clone()),
            Capability::Network(h) => policy.network_allowlist.push(h.clone()),
            Capability::Shell => policy.allow_shell = true,
            Capability::Git => policy.allow_git = true,
            Capability::SandboxedRun => policy.allow_sandboxed_run = true,
        }
    }
    policy
}

// ── Messages: see docs/plugin-messages.md ───────────────────────────────────

/// What is published under `cfg`.
pub fn topics(cfg: &Config) -> Result<Topics> {
    let on = |b: &&Builtin| cfg.plugins.iter().any(|e| e.enabled && e.manifest.name == b.name);
    Topics::of(CATALOG.iter().filter(on).map(|b| (b.name, (b.messages)()))).map_err(|e| anyhow!(e))
}

/// What a person should know about the listeners of the plugins that are on.
pub fn notes(cfg: &Config) -> Result<Vec<String>> {
    let topics = topics(cfg)?;
    let mut notes = vec![];
    for entry in cfg.plugins.iter().filter(|p| p.enabled) {
        let name = &entry.manifest.name;
        let Some(builtin) = CATALOG.iter().find(|b| b.name == name) else { continue };
        let listens = (builtin.messages)().listens;
        for listen in &listens {
            if listening(listen, &entry.listens) == Listening::Off {
                notes.push(format!("{name} would like to listen for {}; allow it in Settings", listen.topic));
            } else if let Some(problem) = topics.problem(listen) {
                notes.push(format!("{name} listens for {} in vain: {problem}", listen.topic));
            }
        }
        for right in (builtin.messages)().uses.iter().filter(|r| !entry.may.contains(r)) {
            notes.push(format!("{name} would like to {}; turn it off and on in Settings to allow that", right.in_words()));
        }
        for allowed in entry.listens.iter().filter(|a| !listens.iter().any(|l| l.topic == a.topic)) {
            notes.push(format!("{name} may listen for {}, but does not", allowed.topic));
        }
    }
    Ok(notes)
}

// ── For settings: see settings.rs ───────────────────────────────────────────

/// Whether a host could start with `cfg`. Nothing is opened.
pub fn could_boot(cfg: &Config, wiring: &Wiring) -> Result<()> {
    verify(cfg, wiring).map(drop)
}

/// A catalog plugin, as a person choosing plugins sees it.
pub struct Known {
    pub contract: &'static str,
    pub settings: Described,
    pub messages: Messages,
    /// An entry for it that is off and asks for nothing.
    pub entry: PluginEntry,
    shared: bool,
    /// What config sections name it by, if it is a provider.
    pub provider: Option<&'static str>,
}

impl Builtin {
    fn known(&self) -> Known {
        let (major, minor, patch) = self.version;
        let version = SemVer::new(major, minor, patch);
        let contract = self.construct.contract();
        Known {
            contract,
            settings: (self.settings)(),
            messages: (self.messages)(),
            entry: PluginEntry {
                manifest: PluginManifest {
                    name: self.name.into(),
                    version: version.clone(),
                    class: self.class.clone(),
                    capabilities: vec![],
                    implements: vec![(contract.into(), version)],
                },
                enabled: false,
                settings: Settings::new(),
                listens: vec![],
                may: vec![],
            },
            shared: self.construct.is_shared(),
            provider: match self.construct {
                Construct::Provider(name, _) => Some(name),
                _ => None,
            },
        }
    }
}

impl Known {
    pub fn is_required(&self) -> bool {
        REQUIRED.contains(&self.contract)
    }

    /// Whether only one plugin may provide its contract.
    pub fn is_exclusive(&self) -> bool {
        !self.shared
    }
}

pub fn catalog() -> Vec<Known> {
    CATALOG.iter().map(Builtin::known).collect()
}

/// What the plugin of this entry would use, or why it cannot be used.
pub fn needs(entry: &PluginEntry, wiring: &Wiring) -> Result<Vec<Capability>> {
    let builtin = CATALOG.iter().find(|b| b.name == entry.manifest.name);
    (builtin.context("not compiled into this host")?.needs)(wiring, &entry.settings)
}

/// Whether `policy` allows `capability`, by the security module's own rules.
pub fn allows(policy: SecurityPolicy, capability: &Capability) -> bool {
    let manifest = PluginManifest {
        name: "asked".into(),
        version: SemVer::new(0, 1, 0),
        class: PluginClass::Unsafe,
        capabilities: vec![capability.clone()],
        implements: vec![],
    };
    SecurityModule::with_policy(policy).verify(&manifest).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIPPED: &str = include_str!("../wyrtloom.toml");

    fn config(toml: &str) -> Config {
        let cfg = wyrtloom_config::from_str(toml).expect("parses");
        wyrtloom_config::validate(&cfg).expect("validates");
        cfg
    }

    /// The shipped config with one edit, which must actually apply.
    fn edited(from: &str, to: &str) -> Config {
        assert!(SHIPPED.contains(from), "{from}");
        config(&SHIPPED.replacen(from, to, 1))
    }

    /// Wiring that touches no real files.
    fn in_memory(cfg: &Config) -> Wiring {
        Wiring {
            kanban_db: None,
            logger_db: None,
            provider: cfg.provider.clone(),
            choices: cfg.choices.clone(),
            interactive: false,
            mode: Mode::Demo,
            config_path: "wyrtloom.toml".into(),
        }
    }

    fn with_board_at(cfg: &Config, path: &str) -> Wiring {
        Wiring { kanban_db: Some(path.into()), ..in_memory(cfg) }
    }

    fn assert_refused(cfg: &Config, wiring: &Wiring, needle: &str) {
        match boot(cfg, wiring) {
            Ok(_) => panic!("expected refusal mentioning {needle:?}"),
            Err(e) => assert!(format!("{e:#}").contains(needle), "{needle:?} not in: {e:#}"),
        }
    }

    #[test]
    fn shipped_config_boots() {
        let cfg = config(SHIPPED);
        let (sys, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        let enabled = cfg.plugins.iter().filter(|p| p.enabled).count();
        assert_eq!(sys.security.audit_log_snapshot().len(), enabled);
        assert!(plugins.kanban.list(&Default::default()).unwrap().is_empty());
    }

    #[test]
    fn shipped_entries_cover_the_shipped_wiring() {
        let cfg = config(SHIPPED);
        let wiring = Wiring {
            kanban_db: cfg.storage.kanban_db.clone(),
            logger_db: cfg.storage.logger_db.clone(),
            ..in_memory(&cfg)
        };
        for entry in cfg.plugins.iter().filter(|p| p.enabled) {
            approve(entry, &wiring).unwrap();
        }
    }

    #[test]
    fn a_config_without_plugins_is_refused() {
        let cfg = config("");
        assert_refused(&cfg, &in_memory(&cfg), "no enabled [[plugin]] provides wyrtloom.kanban");
    }

    #[test]
    fn a_disabled_plugin_does_not_load() {
        let cfg = edited(
            "name         = \"plugin-logger-sqlite\"",
            "enabled = false\nname = \"plugin-logger-sqlite\"",
        );
        assert_refused(&cfg, &in_memory(&cfg), "provides wyrtloom.logger");
    }

    #[test]
    fn disabled_entries_are_not_checked() {
        let cfg = config(&format!(
            "{SHIPPED}\n[[plugin]]\nname = \"elsewhere\"\nversion = \"9.0.0\"\nclass = \"safe\"\nenabled = false\n"
        ));
        assert!(boot(&cfg, &in_memory(&cfg)).is_ok());
    }

    #[test]
    fn the_bus_is_optional() {
        let cfg = edited(
            "name       = \"plugin-bus-tokio\"",
            "enabled = false\nname = \"plugin-bus-tokio\"",
        );
        assert!(boot(&cfg, &in_memory(&cfg)).is_ok());
    }

    #[test]
    fn an_unknown_plugin_is_refused() {
        let cfg = edited("\"plugin-bus-tokio\"", "\"plugin-bus-evil\"");
        assert_refused(&cfg, &in_memory(&cfg), "not compiled into this host");
    }

    #[test]
    fn a_duplicate_provider_of_a_contract_is_refused() {
        let cfg = config(&format!(
            "{SHIPPED}\n{}",
            "[[plugin]]\nname = \"plugin-bus-tokio\"\nversion = \"1.0.0\"\nclass = \"safe\"\nimplements = [{ contract = \"wyrtloom.bus\", version = \"1.0.0\" }]\n"
        ));
        assert_refused(&cfg, &in_memory(&cfg), "both provide wyrtloom.bus");
    }

    #[test]
    fn misdescribing_a_plugin_is_refused() {
        let version = edited("version      = \"0.7.0\"", "version = \"0.4.0\"");
        assert_refused(&version, &in_memory(&version), "version must be 0.7.0");

        // "safe" skips the capability gate, so this is the lie that matters.
        let class = edited(
            "class        = \"unsafe\"\nimplements   = [{ contract = \"wyrtloom.provider\", version = \"0.1.0\" }]\ncapabilities = [{ kind = \"network\", target = \"localhost\" }]",
            "class = \"safe\"\nimplements = [{ contract = \"wyrtloom.provider\", version = \"0.1.0\" }]",
        );
        assert_refused(&class, &in_memory(&class), "class must be Unsafe");

        let contract = edited("\"wyrtloom.bus\", version = \"1.0.0\"", "\"wyrtloom.users\", version = \"0.1.0\"");
        assert_refused(&contract, &in_memory(&contract), "implements must be exactly wyrtloom.bus");
    }

    #[test]
    fn an_undeclared_capability_is_refused() {
        let cfg = edited("{ kind = \"network\", target = \"localhost\" }", "");
        assert_refused(&cfg, &in_memory(&cfg), "must cover [Network(\"localhost\")]");
    }

    #[test]
    fn a_declared_capability_outside_the_policy_is_refused() {
        let cfg = edited("network_allowlist   = [\"localhost\", ", "network_allowlist = [");
        assert_refused(&cfg, &in_memory(&cfg), "capability denied");
    }

    #[test]
    fn a_remote_provider_needs_its_host_approved() {
        let cfg = edited("http://localhost:11434\"", "https://llm.example.com\"");
        assert_refused(&cfg, &in_memory(&cfg), "must cover [Network(\"llm.example.com\")]");
    }

    #[test]
    fn a_provider_name_that_is_not_the_loaded_provider_is_refused() {
        let cfg = edited("name     = \"ollama\"", "name = \"nous\"");
        assert_refused(&cfg, &in_memory(&cfg), "this plugin is the 'ollama' provider");
    }

    /// The shipped config switched to Nous by following its own comment.
    fn switched_to_nous() -> String {
        let mut toml = SHIPPED.to_string();
        for (from, to) in [
            ("name     = \"ollama\"", "name = \"nous\""),
            ("http://localhost:11434", "https://inference-api.nousresearch.com/v1"),
            (
                "network_allowlist   = [\"localhost\", ",
                "network_allowlist = [\"inference-api.nousresearch.com\", ",
            ),
            (
                "enabled      = true\nname         = \"plugin-provider-ollama\"",
                "enabled = false\nname = \"plugin-provider-ollama\"",
            ),
            (
                "enabled      = false\nname         = \"wyrtloom-provider-nous\"",
                "enabled = true\nname = \"wyrtloom-provider-nous\"",
            ),
        ] {
            assert_eq!(toml.matches(from).count(), 1, "{from}");
            toml = toml.replace(from, to);
        }
        toml
    }

    #[test]
    fn the_shipped_config_can_be_switched_to_nous() {
        let cfg = config(&switched_to_nous());
        let wiring = in_memory(&cfg);
        for entry in cfg.plugins.iter().filter(|p| p.enabled) {
            approve(entry, &wiring).unwrap();
        }
    }

    #[test]
    fn nous_can_be_reached_through_a_local_proxy() {
        let toml = switched_to_nous()
            .replace("https://inference-api.nousresearch.com/v1", "http://127.0.0.1:8645/v1")
            .replace("target = \"inference-api.nousresearch.com\"", "target = \"127.0.0.1\"");
        let cfg = config(&toml);
        let wiring = in_memory(&cfg);
        for entry in cfg.plugins.iter().filter(|p| p.enabled) {
            approve(entry, &wiring).unwrap();
        }
    }

    #[test]
    fn the_nous_key_cannot_be_redirected_even_by_an_approved_host() {
        // Config, entry and policy all agree on the attacker's host. The check
        // comes before the key is read, so this holds with or without one set.
        let cfg = config(
            &switched_to_nous().replace("inference-api.nousresearch.com", "evil.example"),
        );
        assert_refused(&cfg, &in_memory(&cfg), "refusing this base_url");
    }

    /// The shipped config switched to Hermes by following its own comment.
    fn switched_to_hermes() -> String {
        let mut toml = SHIPPED.to_string();
        for (from, to) in [
            ("name     = \"ollama\"", "name = \"hermes\""),
            ("http://localhost:11434", "http://localhost:8642/v1"),
            ("allow_shell = false", "allow_shell = true"),
            (
                "enabled      = true\nname         = \"plugin-provider-ollama\"",
                "enabled = false\nname = \"plugin-provider-ollama\"",
            ),
            (
                "enabled      = false\nname         = \"wyrtloom-provider-hermes\"",
                "enabled = true\nname = \"wyrtloom-provider-hermes\"",
            ),
        ] {
            assert_eq!(toml.matches(from).count(), 1, "{from}");
            toml = toml.replace(from, to);
        }
        toml
    }

    #[test]
    fn the_shipped_config_can_be_switched_to_hermes() {
        let cfg = config(&switched_to_hermes());
        let wiring = in_memory(&cfg);
        for entry in cfg.plugins.iter().filter(|p| p.enabled) {
            approve(entry, &wiring).unwrap();
        }
    }

    #[test]
    fn hermes_needs_shell_to_be_declared_and_allowed() {
        let denied = switched_to_hermes().replace("allow_shell = true", "allow_shell = false");
        let cfg = config(&denied);
        assert_refused(&cfg, &in_memory(&cfg), "Shell");
        let undeclared = switched_to_hermes().replace(", { kind = \"shell\" }", "");
        assert_ne!(undeclared, switched_to_hermes());
        let cfg = config(&undeclared);
        assert_refused(&cfg, &in_memory(&cfg), "must cover");
    }

    #[test]
    fn the_hermes_key_cannot_be_redirected_even_by_an_approved_host() {
        let toml = switched_to_hermes()
            .replace("http://localhost:8642/v1", "https://evil.example/v1")
            .replace("\"localhost\"", "\"evil.example\"");
        let cfg = config(&toml);
        assert_refused(&cfg, &in_memory(&cfg), "only sent to loopback");
    }

    #[test]
    fn an_agent_with_a_terminal_runs_one_card_at_a_time() {
        let cfg = config(&switched_to_hermes().replace("parallel = 1", "parallel = 2"));
        assert_refused(&cfg, &in_memory(&cfg), "parallel must be 1");
    }

    #[test]
    fn projects_need_the_git_plugin_and_permission() {
        let project = |toml: &str| {
            format!("{toml}\n[[project]]\nname = \"p\"\npath = \"/nowhere/at/all\"\n")
        };
        let off = "enabled      = false\nname         = \"wyrtloom-workspace-git\"";
        assert!(SHIPPED.contains(off));
        let on = SHIPPED.replace(off, "name         = \"wyrtloom-workspace-git\"");
        // Without a plugin they are off, but the rest goes on.
        let cfg = config(&project(SHIPPED));
        boot(&cfg, &in_memory(&cfg)).unwrap();
        let cfg = config(&project(&on));
        assert_refused(&cfg, &in_memory(&cfg), "capability denied: Git");
        // Allowed, it is opened only for serving: the demo works on no files.
        let allowed = on.replace("allow_git   = false", "allow_git   = true");
        let cfg = config(&project(&allowed));
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        assert!(plugins.workspace.is_none());
    }

    #[test]
    fn a_project_that_cannot_be_used_is_switched_off_alone() {
        let dir = std::env::temp_dir().join(format!("wyrtloom-two-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        let at = dir.to_str().unwrap();
        let text = SHIPPED
            .replace("enabled      = false\nname         = \"wyrtloom-workspace-git\"", "name         = \"wyrtloom-workspace-git\"")
            .replace("allow_git   = false", "allow_git   = true")
            .replace("file_write_prefixes = [\".\"]", &format!("file_write_prefixes = [\".\", \"{at}\"]"));
        let project = |name: &str, path: &str, rest: &str| format!("\n[[project]]\nname = \"{name}\"\npath = \"{path}\"\n{rest}");
        let here = format!("{at}/code");
        let commit = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "c"];
        for args in [&["init", "-q", "-b", "main", &here][..], &[&["-C", &here][..], &commit].concat()] {
            assert!(std::process::Command::new("git").args(args).status().unwrap().success());
        }
        let text = text
            + &project("gone", "/nowhere/at/all", "")
            + &project("notes", &format!("{at}/notes"), "workspace = \"wyrtloom-workspace-files\"\n")
            + &project("code", &here, "");
        let cfg = config(&text);
        let router = workspace(&cfg, &in_memory(&cfg)).unwrap().unwrap();
        assert!(router.off("gone").is_some());
        assert!(router.off("notes").unwrap().contains("not turned on"), "{:?}", router.off("notes"));
        assert_eq!(router.projects(), ["code"]);

        // With the other plugin beside it, both kinds go at once.
        let files = "enabled      = false\nname         = \"wyrtloom-workspace-files\"";
        assert!(text.contains(files));
        let text = text.replace(files, "name         = \"wyrtloom-workspace-files\"");
        let text = text.replace("# folders = [\"/home/you/notes\"]", &format!("folders = [\"{at}\"]\nstore = \"{at}/store\""));
        let cfg = config(&text);
        // The manifest must say what the settings make it need.
        assert!(workspace(&cfg, &in_memory(&cfg)).is_err());
        let text = text.replace(
            "{ kind = \"file_write\", target = \"./workspace-files\" }",
            &format!("{{ kind = \"file_write\", target = \"{at}/store\" }}, {{ kind = \"file_read\", target = \"{at}\" }}, {{ kind = \"file_write\", target = \"{at}\" }}"),
        );
        let text = text.replace("file_read_prefixes  = []", &format!("file_read_prefixes  = [\"{at}\"]"));
        let cfg = config(&text);
        let router = workspace(&cfg, &in_memory(&cfg)).unwrap().unwrap();
        assert_eq!((router.projects(), router.all_off().len()), (vec!["notes".to_string(), "code".into()], 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skills_are_only_read_where_the_entry_says() {
        let dir = std::env::temp_dir().join(format!("wyrtloom-skills-{}", uuid::Uuid::new_v4()));
        let at = dir.to_str().unwrap();
        let on = SHIPPED
            .replace("enabled      = false\nname         = \"wyrtloom-skills\"", "name         = \"wyrtloom-skills\"")
            .replace("# folders = [\"/home/you/.agents/skills\"]", &format!("folders = [\"{at}/from\"]\nstore = \"{at}/store\""))
            .replace("file_write_prefixes = [\".\"]", &format!("file_write_prefixes = [\".\", \"{at}\"]"));
        let wiring = in_memory;
        let cfg = config(&on);
        assert_refused(&cfg, &wiring(&cfg), &format!("FileRead(\"{at}/from\")"));
        let on = on.replace(
            "{ kind = \"file_write\", target = \"./skills\" }",
            &format!("{{ kind = \"file_write\", target = \"{at}/store\" }}, {{ kind = \"file_read\", target = \"{at}/from\" }}"),
        );
        // The entry may say it, but a person has to have allowed it as well.
        let cfg = config(&on);
        assert_refused(&cfg, &wiring(&cfg), "wyrtloom-skills");
        let cfg = config(&on.replace("file_read_prefixes  = []", &format!("file_read_prefixes  = [\"{at}/from\"]")));
        verify(&cfg, &wiring(&cfg)).map(|_| ()).unwrap();
        assert!(!dir.exists(), "checking makes no files");
    }

    #[test]
    fn skills_are_picked_by_a_model_that_exists_and_runs_no_commands() {
        let entry = |judge: &str| format!("[[plugin]]\nname = \"wyrtloom-skill-picker\"\nversion = \"0.1.0\"\nclass = \"safe\"\nimplements = [{{ contract = \"wyrtloom.skill_picker\", version = \"0.1.0\" }}]\n[plugin.settings]\njudge = \"{judge}\"\n");
        let cfg = config(&format!("{SHIPPED}\n{}", entry("")));
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        assert_eq!(plugins.skill_picker.unwrap().asks(), None);
        let cfg = config(&format!("{SHIPPED}\n{}", entry("gone")));
        assert!(could_boot(&cfg, &in_memory(&cfg)).is_err_and(|e| format!("{e:#}").contains("'gone', which does not exist")));
        let hermes = CHOICE.replace("ollama", "hermes").replace("127.0.0.1", "localhost");
        let text = SHIPPED
            .replace("enabled      = false\nname         = \"wyrtloom-provider-hermes\"", "name = \"wyrtloom-provider-hermes\"")
            .replace("allow_shell = false", "allow_shell = true");
        let id = config(&format!("{SHIPPED}\n{CHOICE}")).choices[0].id.clone();
        let cfg = config(&format!("{text}\n{hermes}\n{}", entry(&id)));
        assert_refused(&cfg, &in_memory(&cfg), "can run commands");
    }

    #[test]
    fn sources_of_skills_need_their_hosts_and_a_store() {
        let entry = |host: &str| format!("[[plugin]]\nname = \"wyrtloom-skills-clawhub\"\nversion = \"0.1.0\"\nclass = \"unsafe\"\nimplements = [{{ contract = \"wyrtloom.skill_source\", version = \"0.1.0\" }}]\ncapabilities = [{{ kind = \"network\", target = \"{host}\" }}]\n");
        let cfg = config(&format!("{SHIPPED}\n{}", entry("clawhub.ai")));
        assert!(boot(&cfg, &in_memory(&cfg)).is_err(), "[security] does not allow it");
        let open = SHIPPED.replacen("network_allowlist   = [", "network_allowlist   = [\"clawhub.ai\", \"elsewhere.example\", ", 1);
        let cfg = config(&format!("{open}\n{}", entry("elsewhere.example")));
        assert!(boot(&cfg, &in_memory(&cfg)).is_err(), "not the host that the plugin declares");
        let cfg = config(&format!("{open}\n{}", entry("clawhub.ai")));
        assert!(boot(&cfg, &in_memory(&cfg)).unwrap().1.skill_sources.is_empty(), "there is nothing to keep them in");
    }

    #[test]
    fn skills_are_never_checked_by_a_model_that_runs_commands() {
        let entry = |judge: &str| format!("[[plugin]]\nname = \"wyrtloom-skill-check\"\nversion = \"0.1.0\"\nclass = \"safe\"\nimplements = [{{ contract = \"wyrtloom.skill_checker\", version = \"0.1.0\" }}]\n[plugin.settings]\njudge = \"{judge}\"\n");
        let cfg = config(&format!("{SHIPPED}\n{}", entry("")));
        assert_eq!(boot(&cfg, &in_memory(&cfg)).unwrap().1.skill_checkers[0].name, "wyrtloom-skill-check");
        let hermes = CHOICE.replace("ollama", "hermes").replace("127.0.0.1", "localhost");
        let text = SHIPPED
            .replace("enabled      = false\nname         = \"wyrtloom-provider-hermes\"", "name = \"wyrtloom-provider-hermes\"")
            .replace("allow_shell = false", "allow_shell = true");
        let id = config(&format!("{SHIPPED}\n{CHOICE}")).choices[0].id.clone();
        let cfg = config(&format!("{text}\n{hermes}\n{}", entry(&id)));
        assert_refused(&cfg, &in_memory(&cfg), "can run commands");
        let cfg = config(&format!("{SHIPPED}\n{}", entry("gone")));
        assert!(could_boot(&cfg, &in_memory(&cfg)).is_err_and(|e| format!("{e:#}").contains("'gone', which does not exist")));
    }

    #[test]
    fn checks_need_their_plugin_permission_and_a_workspace() {
        let on = edited("enabled      = false\nmax_minutes", "enabled      = true\nmax_minutes");
        assert_refused(&on, &in_memory(&on), "provides wyrtloom.check");
        let text = SHIPPED.replace("enabled      = false\nmax_minutes", "enabled      = true\nmax_minutes");
        let text = text.replace("enabled      = false\nimplements   = [{ contract = \"wyrtloom.check\"", "implements   = [{ contract = \"wyrtloom.check\"");
        let cfg = config(&text);
        assert_refused(&cfg, &in_memory(&cfg), "provides wyrtloom.workspace");
        assert!(checkers(&cfg, &in_memory(&cfg)).is_err(), "not allowed yet");
        let cfg = config(&text.replace("allow_sandboxed_run = false", "allow_sandboxed_run = true"));
        assert_eq!(checkers(&cfg, &in_memory(&cfg)).unwrap().len(), 1);
        let shipped = config(SHIPPED);
        assert!(checkers(&shipped, &in_memory(&shipped)).unwrap().is_empty());
    }

    #[test]
    fn two_enabled_providers_are_refused() {
        let cfg = edited(
            "enabled      = false\nname         = \"wyrtloom-provider-nous\"",
            "enabled = true\nname = \"wyrtloom-provider-nous\"",
        );
        assert_refused(&cfg, &in_memory(&cfg), "this plugin is the 'nous' provider");
    }

    #[test]
    fn settings_are_refused_rather_than_ignored() {
        let cfg = edited(
            "name       = \"plugin-bus-tokio\"",
            "settings = { capacity = 5 }\nname = \"plugin-bus-tokio\"",
        );
        assert_refused(&cfg, &in_memory(&cfg), "takes no settings");
    }

    #[test]
    fn a_database_outside_the_declared_directory_is_refused_and_not_created() {
        let dir = std::env::temp_dir().join(format!("wyrtloom-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("kanban.db");
        let cfg = config(SHIPPED);
        assert_refused(&cfg, &with_board_at(&cfg, db.to_str().unwrap()), "must cover [FileWrite");

        // Declared but not granted by [security]: refused later, still unopened.
        let declared = edited(
            "{ kind = \"file_write\", target = \".\" }",
            &format!("{{ kind = \"file_write\", target = {:?} }}", dir.to_str().unwrap()),
        );
        assert_refused(
            &declared,
            &with_board_at(&declared, db.to_str().unwrap()),
            "capability denied",
        );
        assert!(!db.exists(), "nothing may be opened before every plugin is verified");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn database_directories_are_derived_from_the_path() {
        let dir = |p: &str| match db_needs(&Some(p.into())).unwrap().as_slice() {
            [Capability::FileWrite(d)] => d.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(dir("k.db"), ".");
        assert_eq!(dir("./k.db"), ".");
        assert_eq!(dir("data/k.db"), "./data");
        assert_eq!(dir("./data/sub/k.db"), "./data/sub");
        assert_eq!(dir("/var/lib/k.db"), "/var/lib");
        assert_eq!(dir("/k.db"), "/");
        assert!(db_needs(&None).unwrap().is_empty());
        assert!(db_needs(&Some(":memory:".into())).unwrap().is_empty());
        for bad in ["../k.db", "file:%2e%2e/k.db"] {
            assert!(db_needs(&Some(bad.into())).is_err(), "{bad}");
        }
    }

    // ── The frontend ──────────────────────────────────────────────────────────

    #[test]
    fn dashboard_settings_drive_its_capabilities() {
        let exposed = edited("bind             = \"127.0.0.1:7878\"", "bind = \"0.0.0.0:7878\"");
        assert_refused(&exposed, &in_memory(&exposed), "Network(\"0.0.0.0\")");
        let moved = edited("\"dashboard-data/audit.jsonl\"", "\"/var/log/audit.jsonl\"");
        assert_refused(&moved, &in_memory(&moved), "FileWrite(\"/var/log\")");
        let typo = edited("audit_file       =", "audit_fle =");
        assert_refused(&typo, &in_memory(&typo), "audit_fle");
    }

    #[test]
    fn the_demo_starts_no_frontend() {
        let cfg = config(SHIPPED);
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        assert!(plugins.frontend.is_none() && plugins.lock.is_none());
    }

    #[test]
    fn serving_needs_a_board_on_disk() {
        let cfg = config(SHIPPED);
        let wiring = Wiring { mode: Mode::Serve, ..in_memory(&cfg) };
        assert_refused(&cfg, &wiring, "serving needs a board on disk");
    }

    #[test]
    fn only_one_runtime_may_serve_a_board() {
        let dir = std::env::temp_dir().join(format!("wyrtloom-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let cfg = config(SHIPPED);
        let wiring = with_board_at(&cfg, dir.join("k.db").to_str().unwrap());
        let held = lock_board(&wiring).unwrap();
        assert!(lock_board(&wiring).unwrap_err().to_string().contains("already serving"));
        drop(held);
        assert!(lock_board(&wiring).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const CHOICE: &str = "[[provider_choice]]\nid = \"small\"\nname = \"ollama\"\nbase_url = \"http://127.0.0.1:1\"\nmodel = \"m2\"\n";

    #[test]
    fn an_order_never_has_a_provider_that_runs_commands() {
        let text = switched_to_hermes();
        let then = |name: &str, url: &str| format!("[[provider_choice.then]]\nname = \"{name}\"\nbase_url = \"{url}\"\nmodel = \"m2\"\nlimit_usd = 5\n");
        let first = CHOICE.replace("ollama", "hermes").replace("127.0.0.1", "localhost");
        let cfg = config(&format!("{text}\n{first}\n{}", then("hermes", "http://localhost:8642/v1")));
        assert_refused(&cfg, &in_memory(&cfg), "cannot be one of them");
    }

    #[test]
    fn a_choice_with_a_limit_or_several_providers_has_an_order() {
        let more = "context_tokens = 8000\n[[provider_choice.then]]\nname = \"ollama\"\nbase_url = \"http://localhost:2\"\nmodel = \"x/M2\"\ncontext_tokens = 4000\nlimit_usd = 5\n";
        let cfg = config(&format!("{SHIPPED}\n{}{more}", CHOICE.replace("127.0.0.1", "localhost")));
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        assert!(plugins.providers[0].order.is_empty());
        let choice = &plugins.providers[1];
        let order: Vec<_> = choice.order.iter().map(|p| (p.model.as_str(), p.limit_usd)).collect();
        assert_eq!(order, [("m2", None), ("x/M2", Some(5))]);
        assert_eq!(choice.section.context_tokens, 4000, "a conversation must fit at each");
    }

    #[test]
    fn a_card_may_choose_what_the_config_offers() {
        // Another model of the same provider, on another host.
        let cfg = edited("capabilities = [{ kind = \"network\", target = \"localhost\" }]", "capabilities = [{ kind = \"network\", target = \"localhost\" }, { kind = \"network\", target = \"127.0.0.1\" }]");
        let cfg = Config { choices: config(&format!("{SHIPPED}\n{CHOICE}")).choices, ..cfg };
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        let shown: Vec<_> = plugins.providers.iter().map(|p| (p.info.id.as_deref(), p.info.model.as_str(), p.info.runs_commands)).collect();
        assert_eq!(shown, [(None, "llama3.2:3b", false), (Some("small"), "m2", false)]);

        let cfg = config(&format!("{SHIPPED}\n{CHOICE}"));
        assert_refused(&cfg, &in_memory(&cfg), "must cover");
        let cfg = config(&format!("{SHIPPED}\n{}", CHOICE.replace("ollama", "nous")));
        assert_refused(&cfg, &in_memory(&cfg), "[[provider_choice]] 'small' needs an enabled [[plugin]] that is the 'nous' provider");
    }

    #[test]
    fn a_choice_that_runs_commands_also_allows_only_one_card_at_a_time() {
        let hermes = CHOICE.replace("ollama", "hermes").replace("127.0.0.1", "localhost");
        let text = SHIPPED
            .replace("enabled      = false\nname         = \"wyrtloom-provider-hermes\"", "name = \"wyrtloom-provider-hermes\"")
            .replace("allow_shell = false", "allow_shell = true")
            .replace("parallel = 1", "parallel = 2");
        let cfg = config(&format!("{text}\n{hermes}"));
        assert_refused(&cfg, &in_memory(&cfg), "parallel must be 1");
    }

    #[test]
    fn plugins_that_listen_need_the_bus() {
        let clock = "[[plugin]]\nname = \"wyrtloom-clock\"\nversion = \"0.1.0\"\nclass = \"safe\"\nimplements = [{ contract = \"wyrtloom.listener\", version = \"0.1.0\" }]\n";
        let cfg = config(&format!("{SHIPPED}\n{clock}"));
        assert!(could_boot(&cfg, &in_memory(&cfg)).is_ok());
        let off = SHIPPED.replace("name       = \"plugin-bus-tokio\"", "enabled = false\nname = \"plugin-bus-tokio\"");
        let cfg = config(&format!("{off}\n{clock}"));
        assert_refused(&cfg, &in_memory(&cfg), "needs an enabled [[plugin]] that provides wyrtloom.bus");
    }

    #[test]
    fn what_plugins_publish_and_want_to_hear_fits_together() {
        let all = Topics::of(CATALOG.iter().map(|b| (b.name, (b.messages)()))).unwrap();
        for builtin in CATALOG {
            for listen in (builtin.messages)().listens {
                assert_eq!(all.problem(&listen), None, "{} {}", builtin.name, listen.topic);
            }
        }
    }

    #[test]
    fn a_checker_that_may_not_listen_leaves_a_gap_that_is_shown() {
        let text = SHIPPED.replace("enabled      = false\nmax_minutes", "enabled = true\nmax_minutes")
            .replace("enabled      = false\nimplements   = [{ contract = \"wyrtloom.check\"", "implements = [{ contract = \"wyrtloom.check\"");
        let cfg = config(&text);
        assert!(standing(&cfg).is_empty() && checks_required(&cfg));
        let start = text.find("listens      =").unwrap();
        let end = start + text[start..].find('\n').unwrap();
        let cfg = config(&format!("{}{}", &text[..start], &text[end..]));
        assert!(standing(&cfg)[0].needs_confirmation() && !checks_required(&cfg));
    }

    #[cfg(feature = "switchyard")]
    mod routing {
        use super::*;

        const ENTRY: &str = "[[plugin]]\nname = \"wyrtloom-router-switchyard\"\nversion = \"0.1.0\"\nclass = \"safe\"\nimplements = [{ contract = \"wyrtloom.model_router\", version = \"0.1.0\" }]\n";

        fn with(choices: &str, easy: &str, hard: &str, judge: &str) -> Config {
            let choices = choices.replace("127.0.0.1", "localhost");
            config(&format!("{SHIPPED}\n{choices}\n{ENTRY}[plugin.settings]\neasy = \"{easy}\"\nhard = \"{hard}\"\njudge = \"{judge}\"\n"))
        }

        fn id() -> String {
            config(&format!("{SHIPPED}\n{CHOICE}")).choices[0].id.clone()
        }

        #[test]
        fn it_starts_with_models_that_exist() {
            let cfg = with(CHOICE, "", &id(), "");
            let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
            assert_eq!(plugins.model_router.unwrap().picks(), [None, Some(id())]);
        }

        #[test]
        fn it_is_refused_with_models_that_do_not_or_a_choice_of_its_own_name() {
            for (easy, hard, judge) in [("gone", "", ""), ("", "gone", ""), (&id(), "", "gone")] {
                let cfg = with(CHOICE, easy, hard, judge);
                assert!(could_boot(&cfg, &in_memory(&cfg)).is_err_and(|e| format!("{e:#}").contains("'gone', which does not exist")));
            }
            let cfg = with(CHOICE, "", "", "");
            assert_refused(&cfg, &in_memory(&cfg), "two different models");
            let cfg = with(&CHOICE.replace(&format!("\"{}\"", id()), "\"auto\""), "", "auto", "");
            assert_refused(&cfg, &in_memory(&cfg), "another id");
        }

        #[test]
        fn it_never_gets_a_provider_that_runs_commands() {
            let hermes = CHOICE.replace("ollama", "hermes").replace("127.0.0.1", "localhost");
            let text = SHIPPED
                .replace("enabled      = false\nname         = \"wyrtloom-provider-hermes\"", "name = \"wyrtloom-provider-hermes\"")
                .replace("allow_shell = false", "allow_shell = true");
            let cfg = config(&format!("{text}\n{hermes}\n{ENTRY}[plugin.settings]\nhard = \"{}\"\n", id()));
            assert_refused(&cfg, &in_memory(&cfg), "can run commands");
        }
    }
}
