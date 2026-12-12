//! Config-driven plugin loading. `wyrtloom.toml` selects plugins from the
//! catalog compiled in here; it never supplies code. The design and its security
//! review are in `docs/plugin-loading.md`.

use std::fs::File;
use std::path::{Component, Path};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use plugin_escalation_cli::{CliEscalation, ScriptedEscalation};
use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use plugin_provider_ollama::OllamaProvider;
use plugin_sandbox_wasmtime::WasmtimeSandbox;
use wyrtloom_config::{Config, PluginEntry, Project, ProviderSection, Settings};
use wyrtloom_check_python::PythonChecker;
use wyrtloom_core::check::Checker;
use wyrtloom_core::bootstrap::{BootstrappedSystem, Bootstrapper};
use wyrtloom_core::escalation::HumanEscalation;
use wyrtloom_core::frontend::Frontend;
use wyrtloom_core::kanban::KanbanBoard;
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::plugin::{Capability, PluginClass, PluginManifest};
use wyrtloom_core::provider::LlmProvider;
use wyrtloom_core::sandbox::SandboxRuntime;
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::SemVer;
use wyrtloom_core::workspace::Workspace;
use wyrtloom_dashboard_api::server::{Dashboard, Settings as DashboardSettings};
use wyrtloom_provider_hermes::HermesProvider;
use wyrtloom_provider_nous::NousProvider;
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
pub struct Wiring {
    /// SQLite file for the board; `None` keeps it in memory.
    pub kanban_db: Option<String>,
    /// SQLite file for the call log; `None` keeps it in memory.
    pub logger_db: Option<String>,
    pub provider: ProviderSection,
    /// Repositories that cards may work on.
    pub projects: Vec<Project>,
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
            projects: cfg.projects.clone(),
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
    pub provider: Arc<dyn LlmProvider>,
    pub logger: Arc<dyn CallLogger>,
    pub sandbox: Arc<dyn SandboxRuntime>,
    pub escalation: Arc<dyn HumanEscalation>,
    /// Present when serving with the plugin enabled, even if there are no projects yet.
    pub workspace: Option<Arc<dyn Workspace>>,
    /// Empty unless `[check]` is on and this is serving.
    pub checkers: Vec<Arc<dyn Checker>>,
    /// Whether the provider is an agent that can run commands itself.
    pub runs_commands: bool,
    /// Present when serving with a frontend enabled.
    pub frontend: Option<Arc<dyn Frontend>>,
    /// Held while serving: one worker per board, and one writer of the frontend's
    /// audit log. The operating system releases it when the process ends.
    pub lock: Option<File>,
}

/// How to construct a plugin, which also fixes the contract it provides.
enum Construct {
    Kanban(fn(&Wiring) -> Result<Arc<dyn KanbanBoard>>),
    Provider(fn(&Wiring) -> Result<Arc<dyn LlmProvider>>),
    Logger(fn(&Wiring) -> Result<Arc<dyn CallLogger>>),
    Sandbox(fn(&Wiring) -> Result<Arc<dyn SandboxRuntime>>),
    Escalation(fn(&Wiring) -> Result<Arc<dyn HumanEscalation>>),
    Frontend(fn(&Settings) -> Result<Arc<dyn Frontend>>),
    Workspace(fn(&Wiring) -> Result<Arc<dyn Workspace>>),
    /// The only contract that several plugins may provide, one for each language.
    Check(fn(&Wiring) -> Result<Arc<dyn Checker>>),
    /// Verified but not constructed: nothing in this host consumes a bus yet.
    Bus,
}

impl Construct {
    fn contract(&self) -> &'static str {
        match self {
            Construct::Kanban(_) => "wyrtloom.kanban",
            Construct::Provider(_) => "wyrtloom.provider",
            Construct::Logger(_) => "wyrtloom.logger",
            Construct::Sandbox(_) => "wyrtloom.sandbox",
            Construct::Escalation(_) => "wyrtloom.escalation",
            Construct::Frontend(_) => "wyrtloom.frontend",
            Construct::Workspace(_) => "wyrtloom.workspace",
            Construct::Check(_) => "wyrtloom.check",
            Construct::Bus => "wyrtloom.bus",
        }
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
    /// Whether it reads `[plugin.settings]`. If not, having any is an error.
    has_settings: bool,
    construct: Construct,
}

static CATALOG: &[Builtin] = &[
    Builtin {
        name: "plugin-kanban-sqlite",
        version: (0, 6, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        needs: |w, _| db_needs(&w.kanban_db),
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
        has_settings: false,
        needs: |w, _| provider_needs(w, "ollama"),
        construct: Construct::Provider(|w| {
            let ollama = OllamaProvider::new(w.provider.base_url.clone()).map_err(|e| anyhow!(e))?;
            Ok(Arc::new(ollama.with_context(w.provider.context_tokens)))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-nous",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        needs: |w, _| provider_needs(w, "nous"),
        // The key comes from NOUS_API_KEY, never from the config, and the crate
        // refuses to send it anywhere but the hosted endpoint or loopback.
        construct: Construct::Provider(|w| {
            Ok(Arc::new(NousProvider::from_env_at(&w.provider.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-hermes",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        // Hermes is an agent with a terminal: a task given to it can run commands
        // on this machine, even though they are not run by this process.
        needs: |w, _| {
            let mut needs = provider_needs(w, "hermes")?;
            needs.push(Capability::Shell);
            Ok(needs)
        },
        // The key comes from HERMES_API_KEY and is only sent to loopback.
        construct: Construct::Provider(|w| {
            Ok(Arc::new(HermesProvider::from_env_at(&w.provider.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "plugin-logger-sqlite",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        needs: |w, _| db_needs(&w.logger_db),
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
        has_settings: false,
        needs: |_, _| Ok(vec![]),
        construct: Construct::Sandbox(|_| Ok(Arc::new(WasmtimeSandbox::new()?))),
    },
    Builtin {
        name: "plugin-escalation-cli",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        has_settings: false,
        needs: |_, _| Ok(vec![]),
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
        has_settings: true,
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
        construct: Construct::Frontend(|settings| {
            Ok(Arc::new(Dashboard::open(DashboardSettings::from_config(settings)?)?))
        }),
    },
    Builtin {
        name: "wyrtloom-workspace-git",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        // It runs the `git` program on the repositories in [[project]], and writes
        // nowhere else.
        needs: |_, _| Ok(vec![Capability::Git]),
        construct: Construct::Workspace(|w| {
            Ok(Arc::new(GitWorkspace::open(&w.projects).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-check-python",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        has_settings: false,
        // It runs the tests of projects, which agents write, in a sandbox.
        needs: |_, _| Ok(vec![Capability::SandboxedRun, writes_beside(&format!("{CHECK_DATA}/x"))?]),
        construct: Construct::Check(|_| Ok(Arc::new(PythonChecker::new(CHECK_DATA)))),
    },
    Builtin {
        name: "plugin-bus-tokio",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        has_settings: false,
        needs: |_, _| Ok(vec![]),
        construct: Construct::Bus,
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

/// A provider reaches the host in `[provider] base_url`, and must be the one that
/// `[provider] name` says, since that name goes into the call logs.
fn provider_needs(wiring: &Wiring, name: &str) -> Result<Vec<Capability>> {
    ensure!(
        wiring.provider.name == name,
        "[provider] name is '{}', but this plugin is the '{name}' provider",
        wiring.provider.name
    );
    let host = url::Url::parse(&wiring.provider.base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .context("[provider] base_url has no host")?;
    Ok(vec![Capability::Network(host)])
}

/// Verify the plugins `cfg` enables and, only once all of them pass, construct
/// them. Any mismatch is an error; there is no fallback set.
pub fn boot(cfg: &Config, wiring: &Wiring) -> Result<(BootstrappedSystem, Plugins)> {
    let mut selected: Vec<&'static Builtin> = vec![];
    let mut frontend = None;
    let mut bootstrapper = Bootstrapper::new();
    for entry in cfg.plugins.iter().filter(|p| p.enabled) {
        let name = &entry.manifest.name;
        let builtin =
            approve(entry, wiring).with_context(|| format!("plugin '{name}' refused"))?;
        let contract = builtin.construct.contract();
        let many = matches!(builtin.construct, Construct::Check(_));
        if let Some(other) = selected.iter().find(|b| !many && b.construct.contract() == contract) {
            bail!("plugins '{}' and '{name}' both provide {contract}; enable only one", other.name);
        }
        if let Construct::Frontend(f) = &builtin.construct {
            frontend = Some((builtin.name, f, &entry.settings));
        }
        selected.push(builtin);
        bootstrapper.register_plugin(entry.manifest.clone(), || Arc::new(()));
    }

    /// The one selected constructor of a kind, or an error naming the contract.
    macro_rules! constructor {
        ($kind:ident, $contract:literal) => {
            selected
                .iter()
                .find_map(|b| match &b.construct {
                    Construct::$kind(f) => Some((b.name, f)),
                    _ => None,
                })
                .context(concat!("no enabled [[plugin]] provides ", $contract))?
        };
    }
    let kanban = constructor!(Kanban, "wyrtloom.kanban");
    let provider = constructor!(Provider, "wyrtloom.provider");
    let logger = constructor!(Logger, "wyrtloom.logger");
    let sandbox = constructor!(Sandbox, "wyrtloom.sandbox");
    let escalation = constructor!(Escalation, "wyrtloom.escalation");

    let workspace = selected.iter().find_map(|b| match &b.construct {
        Construct::Workspace(f) => Some((b.name, f)),
        _ => None,
    });
    ensure!(
        workspace.is_some() || cfg.projects.is_empty(),
        "[[project]] entries need an enabled [[plugin]] that provides wyrtloom.workspace"
    );
    if cfg.check.enabled {
        ensure!(
            selected.iter().any(|b| matches!(b.construct, Construct::Check(_))),
            "[check] needs an enabled [[plugin]] that provides wyrtloom.check"
        );
        ensure!(workspace.is_some(), "[check] needs an enabled [[plugin]] that provides wyrtloom.workspace");
    }
    // Locks and branches cannot hold an agent that has a terminal of its own.
    let runs_commands = selected.iter().any(|b| {
        matches!(b.construct, Construct::Provider(_))
            && (b.needs)(wiring, &Settings::new()).is_ok_and(|n| n.contains(&Capability::Shell))
    });
    ensure!(
        !runs_commands || cfg.worker.parallel == 1,
        "[worker] parallel must be 1 with a provider that can run commands"
    );

    let sys = bootstrapper
        .run_with(SecurityModule::with_policy(cfg.security_policy()))
        .map_err(|e| anyhow!("{e}"))?;

    fn start<T>((name, f): (&str, &fn(&Wiring) -> Result<T>), wiring: &Wiring) -> Result<T> {
        f(wiring).with_context(|| format!("plugin '{name}' failed to start"))
    }
    let serving = wiring.mode == Mode::Serve;
    // Before anything else: opening the frontend's audit log writes to its anchor,
    // which must not happen under a runtime that is already using it.
    let lock = serving.then(|| lock_board(wiring)).transpose()?;
    let plugins = Plugins {
        lock,
        runs_commands,
        // First, so that a missing API key is reported before databases are created.
        provider: start(provider, wiring)?,
        kanban: start(kanban, wiring)?,
        logger: start(logger, wiring)?,
        sandbox: start(sandbox, wiring)?,
        escalation: start(escalation, wiring)?,
        workspace: workspace
            .filter(|_| serving)
            .map(|w| start(w, wiring))
            .transpose()?,
        checkers: if serving && cfg.check.enabled { checkers(cfg, wiring)? } else { vec![] },
        frontend: frontend
            .filter(|_| serving)
            .map(|(name, open, settings)| {
                open(settings).with_context(|| format!("plugin '{name}' failed to start"))
            })
            .transpose()?,
    };
    Ok((sys, plugins))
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
        checkers.push(open(wiring).with_context(|| format!("plugin '{name}' failed to start"))?);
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
    ensure!(
        builtin.has_settings || entry.settings.is_empty(),
        "takes no settings; use [storage] and [provider]"
    );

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
fn policy_of(capabilities: &[Capability]) -> SecurityPolicy {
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
            projects: cfg.projects.clone(),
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
            "[[plugin]]\nname = \"plugin-bus-tokio\"\nversion = \"0.1.0\"\nclass = \"safe\"\nimplements = [{ contract = \"wyrtloom.bus\", version = \"0.1.0\" }]\n"
        ));
        assert_refused(&cfg, &in_memory(&cfg), "both provide wyrtloom.bus");
    }

    #[test]
    fn misdescribing_a_plugin_is_refused() {
        let version = edited("version      = \"0.6.0\"", "version = \"0.4.0\"");
        assert_refused(&version, &in_memory(&version), "version must be 0.6.0");

        // "safe" skips the capability gate, so this is the lie that matters.
        let class = edited(
            "class        = \"unsafe\"\nimplements   = [{ contract = \"wyrtloom.provider\", version = \"0.1.0\" }]\ncapabilities = [{ kind = \"network\", target = \"localhost\" }]",
            "class = \"safe\"\nimplements = [{ contract = \"wyrtloom.provider\", version = \"0.1.0\" }]",
        );
        assert_refused(&class, &in_memory(&class), "class must be Unsafe");

        let contract = edited("\"wyrtloom.bus\"", "\"wyrtloom.users\"");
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
        let cfg = config(&project(SHIPPED));
        assert_refused(&cfg, &in_memory(&cfg), "wyrtloom.workspace");
        let cfg = config(&project(&on));
        assert_refused(&cfg, &in_memory(&cfg), "capability denied: Git");
        // Allowed, it is opened only for serving: the demo works on no files.
        let allowed = on.replace("allow_git   = false", "allow_git   = true");
        let cfg = config(&project(&allowed));
        let (_, plugins) = boot(&cfg, &in_memory(&cfg)).unwrap();
        assert!(plugins.workspace.is_none());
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
}
