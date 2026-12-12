//! Config-driven plugin loading. `wyrtloom.toml` selects plugins from the
//! catalog compiled in here; it never supplies code. The design and its security
//! review are in `docs/plugin-loading.md`.

use std::path::{Component, Path};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use plugin_escalation_cli::{CliEscalation, ScriptedEscalation};
use plugin_kanban_sqlite::SqliteKanbanBoard;
use plugin_logger_sqlite::SqliteCallLogger;
use plugin_provider_ollama::OllamaProvider;
use plugin_sandbox_wasmtime::WasmtimeSandbox;
use wyrtloom_config::{Config, PluginEntry, ProviderSection};
use wyrtloom_core::bootstrap::{BootstrappedSystem, Bootstrapper};
use wyrtloom_core::escalation::HumanEscalation;
use wyrtloom_core::kanban::KanbanBoard;
use wyrtloom_core::logger::CallLogger;
use wyrtloom_core::plugin::{Capability, PluginClass, PluginManifest};
use wyrtloom_core::provider::LlmProvider;
use wyrtloom_core::sandbox::SandboxRuntime;
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::storage::validate_db_path;
use wyrtloom_core::types::SemVer;
use wyrtloom_provider_nous::NousProvider;

/// What the host hands to plugins when it constructs them.
pub struct Wiring {
    /// SQLite file for the board; `None` keeps it in memory.
    pub kanban_db: Option<String>,
    /// SQLite file for the call log; `None` keeps it in memory.
    pub logger_db: Option<String>,
    pub provider: ProviderSection,
    /// Ask a human on the terminal rather than stopping when an agent blocks.
    pub interactive: bool,
}

impl Wiring {
    /// `[storage]` wins over the environment, so one file drives every host.
    pub fn from_env(cfg: &Config) -> Self {
        let env = |name| std::env::var(name).ok().filter(|p| !p.is_empty());
        Self {
            kanban_db: cfg.storage.kanban_db.clone().or_else(|| env("WYRTLOOM_KANBAN_DB")),
            logger_db: cfg.storage.logger_db.clone().or_else(|| env("WYRTLOOM_LOGGER_DB")),
            provider: cfg.provider.clone(),
            interactive: std::env::var_os("WYRTLOOM_INTERACTIVE").is_some(),
        }
    }
}

/// The running plugins, by the contract each one provides.
pub struct Plugins {
    pub kanban: Arc<dyn KanbanBoard>,
    pub provider: Arc<dyn LlmProvider>,
    pub logger: Arc<dyn CallLogger>,
    pub sandbox: Arc<dyn SandboxRuntime>,
    pub escalation: Arc<dyn HumanEscalation>,
}

/// How to construct a plugin, which also fixes the contract it provides.
enum Construct {
    Kanban(fn(&Wiring) -> Result<Arc<dyn KanbanBoard>>),
    Provider(fn(&Wiring) -> Result<Arc<dyn LlmProvider>>),
    Logger(fn(&Wiring) -> Result<Arc<dyn CallLogger>>),
    Sandbox(fn(&Wiring) -> Result<Arc<dyn SandboxRuntime>>),
    Escalation(fn(&Wiring) -> Result<Arc<dyn HumanEscalation>>),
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
    /// The capabilities it needs under this wiring.
    needs: fn(&Wiring) -> Result<Vec<Capability>>,
    construct: Construct,
}

static CATALOG: &[Builtin] = &[
    Builtin {
        name: "plugin-kanban-sqlite",
        version: (0, 2, 0),
        class: PluginClass::Unsafe,
        needs: |w| db_needs(&w.kanban_db),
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
        needs: |w| provider_needs(w, "ollama"),
        construct: Construct::Provider(|w| {
            Ok(Arc::new(OllamaProvider::new(w.provider.base_url.clone()).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "wyrtloom-provider-nous",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        needs: |w| provider_needs(w, "nous"),
        // The key comes from NOUS_API_KEY, never from the config, and the crate
        // refuses to send it anywhere but the hosted endpoint or loopback.
        construct: Construct::Provider(|w| {
            Ok(Arc::new(NousProvider::from_env_at(&w.provider.base_url).map_err(|e| anyhow!(e))?))
        }),
    },
    Builtin {
        name: "plugin-logger-sqlite",
        version: (0, 1, 0),
        class: PluginClass::Unsafe,
        needs: |w| db_needs(&w.logger_db),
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
        needs: |_| Ok(vec![]),
        construct: Construct::Sandbox(|_| Ok(Arc::new(WasmtimeSandbox::new()?))),
    },
    Builtin {
        name: "plugin-escalation-cli",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        needs: |_| Ok(vec![]),
        construct: Construct::Escalation(|w| {
            Ok(if w.interactive {
                Arc::new(CliEscalation::new())
            } else {
                Arc::new(ScriptedEscalation::stop())
            })
        }),
    },
    Builtin {
        name: "plugin-bus-tokio",
        version: (0, 1, 0),
        class: PluginClass::Safe,
        needs: |_| Ok(vec![]),
        construct: Construct::Bus,
    },
];

/// A SQLite plugin writes its database and, beside it, SQLite's journal files.
fn db_needs(path: &Option<String>) -> Result<Vec<Capability>> {
    let Some(path) = path.as_deref().filter(|p| *p != ":memory:") else {
        return Ok(vec![]);
    };
    validate_db_path(path).map_err(|e| anyhow!(e))?;
    let dir = Path::new(path).parent().unwrap_or(Path::new(""));
    // Spell relative directories from ".", as policies and manifests do.
    let relative: Vec<_> = dir
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    Ok(vec![Capability::FileWrite(if dir.is_absolute() {
        dir.to_string_lossy().into_owned()
    } else if relative.is_empty() {
        ".".into()
    } else {
        format!("./{}", relative.join("/"))
    })])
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
    let mut bootstrapper = Bootstrapper::new();
    for entry in cfg.plugins.iter().filter(|p| p.enabled) {
        let name = &entry.manifest.name;
        let builtin =
            approve(entry, wiring).with_context(|| format!("plugin '{name}' refused"))?;
        let contract = builtin.construct.contract();
        if let Some(other) = selected.iter().find(|b| b.construct.contract() == contract) {
            bail!("plugins '{}' and '{name}' both provide {contract}; enable only one", other.name);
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

    let sys = bootstrapper
        .run_with(SecurityModule::with_policy(cfg.security_policy()))
        .map_err(|e| anyhow!("{e}"))?;

    fn start<T>((name, f): (&str, &fn(&Wiring) -> Result<T>), wiring: &Wiring) -> Result<T> {
        f(wiring).with_context(|| format!("plugin '{name}' failed to start"))
    }
    let plugins = Plugins {
        // First, so that a missing API key is reported before databases are created.
        provider: start(provider, wiring)?,
        kanban: start(kanban, wiring)?,
        logger: start(logger, wiring)?,
        sandbox: start(sandbox, wiring)?,
        escalation: start(escalation, wiring)?,
    };
    Ok((sys, plugins))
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
    ensure!(entry.settings.is_empty(), "takes no settings; use [storage] and [provider]");

    let needed = (builtin.needs)(wiring)?;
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
            interactive: false,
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
            &SHIPPED[SHIPPED.rfind("[[plugin]]").unwrap()..]
        ));
        assert_refused(&cfg, &in_memory(&cfg), "both provide wyrtloom.bus");
    }

    #[test]
    fn misdescribing_a_plugin_is_refused() {
        let version = edited("version      = \"0.2.0\"", "version = \"0.3.0\"");
        assert_refused(&version, &in_memory(&version), "version must be 0.2.0");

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
        let cfg = edited("network_allowlist   = [\"localhost\"]", "network_allowlist = []");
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
                "network_allowlist   = [\"localhost\"]",
                "network_allowlist = [\"inference-api.nousresearch.com\"]",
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
    fn the_nous_key_cannot_be_redirected_even_by_an_approved_host() {
        // Config, entry and policy all agree on the attacker's host. The check
        // comes before the key is read, so this holds with or without one set.
        let cfg = config(
            &switched_to_nous().replace("inference-api.nousresearch.com", "evil.example"),
        );
        assert_refused(&cfg, &in_memory(&cfg), "refusing this base_url");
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
        let cfg = config(&format!("{SHIPPED}\n[plugin.settings]\ncapacity = 5\n"));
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
}
