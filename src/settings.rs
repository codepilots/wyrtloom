//! Shows and changes `wyrtloom.toml` for frontends: the host's side of
//! `wyrtloom_core::settings`. Design and security review: `docs/settings.md`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, ensure, Result};
use serde_json::Value;
use wyrtloom_config::sections::{self, plugin_values, SECTIONS};
use wyrtloom_config::{Config, PluginEntry, SecuritySection};
use wyrtloom_core::bus::MessageBus;
use wyrtloom_core::messages::{self, in_words as version, listening, Allowed, Listen, ListenInfo, Listening};
use wyrtloom_core::plugin::Capability;
use wyrtloom_core::settings::{Change, Group, Overview, PluginGroup, SettingsError, SettingsStore, Values};
use wyrtloom_core::workspace::{mark_invisible, Workspace};

use crate::plugins::{self, allows, catalog, needs, policy_of, Known, Mode, Wiring};

pub struct HostSettings {
    /// What this process started with.
    running: Config,
    path: String,
    /// For what goes wrong with the plugins that run.
    bus: Option<Arc<dyn MessageBus>>,
    /// Held while a change is made, and while a project is prepared.
    changing: Mutex<()>,
    preparing: Mutex<()>,
}

impl HostSettings {
    pub fn new(running: Config, path: String, bus: Option<Arc<dyn MessageBus>>) -> Self {
        Self { running, path, bus, changing: Mutex::new(()), preparing: Mutex::new(()) }
    }

    fn load(&self) -> Result<(String, Config), SettingsError> {
        // The details could hold what is in the file.
        let failed = || SettingsError::Failed("the config could not be read".into());
        let text = std::fs::read_to_string(&self.path).map_err(|_| failed())?;
        let cfg = wyrtloom_config::from_str(&text).map_err(|_| failed())?;
        Ok((text, cfg))
    }

    fn wiring(&self, cfg: &Config) -> Wiring {
        Wiring::from_env(cfg, self.path.clone(), Mode::Serve)
    }
}

impl SettingsStore for HostSettings {
    fn overview(&self) -> Result<Overview, SettingsError> {
        let (_, cfg) = self.load()?;
        let wiring = self.wiring(&cfg);
        let topics = plugins::topics(&cfg).map_err(refused)?;
        let is_set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let sections = SECTIONS.iter().filter_map(|id| {
            let described = sections::describe(id)?;
            let mut values = described.filled(&sections::values(&cfg, id), is_set);
            if let Some(Value::String(url)) = values.get_mut("base_url") {
                *url = without_credentials(url);
            }
            Some(Group { id: id.to_string(), schema: described.schema(), values })
        });
        let status = self.bus.as_ref().map(|b| b.status()).unwrap_or_default();
        let trouble = |name: &str| {
            let s = status.iter().find(|s| s.name == name)?;
            let skipped = if s.skipped > 0 { format!(" It has missed {} message(s) since the start.", s.skipped) } else { String::new() };
            match &s.failing {
                // A plugin's own words.
                Some(why) => Some(format!("It failed on a message: {}.{skipped}", mark_invisible(why).trim_end_matches('.'))),
                None => (s.skipped > 0).then(|| skipped.trim().to_string()),
            }
        };
        let plugins = catalog().into_iter().map(|known| {
            let entry = entry_of(&cfg, &known);
            let needs = needs(&entry, &wiring);
            PluginGroup {
                locked: locked(&cfg, &known, &entry, &needs),
                group: Group {
                    id: entry.manifest.name.clone(),
                    schema: known.settings.schema(),
                    values: known.settings.filled(&plugin_values(&entry).unwrap_or_default(), is_set),
                },
                contract: known.contract.into(),
                version: known.entry.manifest.version.to_string(),
                enabled: entry.enabled,
                trouble: trouble(&entry.manifest.name),
                permissions: (needs.unwrap_or_default().iter().map(in_words))
                    .chain(known.messages.uses.iter().map(|r| r.in_words().into()))
                    .collect(),
                publishes: known.messages.publishes.iter().map(Into::into).collect(),
                listens: known
                    .messages
                    .listens
                    .iter()
                    .map(|l| ListenInfo {
                        topic: l.topic.into(),
                        version: version(l.version),
                        about: l.about.into(),
                        answers: l.answers,
                        state: listening(l, &entry.listens),
                        problem: topics.problem(l),
                    })
                    .collect(),
            }
        });
        Ok(Overview {
            sections: sections.collect(),
            plugins: plugins.collect(),
            publishes: messages::core().publishes.iter().map(Into::into).collect(),
            // Projects are changed while the host runs.
            restart_needed: Config { projects: vec![], ..cfg.clone() }
                != Config { projects: vec![], ..self.running.clone() },
        })
    }

    fn change(&self, change: &Change) -> Result<Vec<String>, SettingsError> {
        let _changing = self.changing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (text, cfg) = self.load()?;
        let planned = plan(&text, &cfg, change, |cfg| self.wiring(cfg)).map_err(refused)?;
        if planned.questions.iter().any(|q| !change.agreed.contains(q)) {
            return Err(SettingsError::NeedsAgreement(planned.questions.into_iter().collect()));
        }
        if !planned.done.is_empty() {
            wyrtloom_config::write(&self.path, &planned.text)
                .map_err(|_| SettingsError::Failed("the config could not be saved".into()))?;
        }
        Ok(planned.done)
    }

    fn can_prepare(&self) -> bool {
        self.load().is_ok_and(|(_, cfg)| provides(&cfg, sections::CHECK))
    }

    fn prepare(&self, project: &str) -> Result<String, SettingsError> {
        let Ok(_preparing) = self.preparing.try_lock() else {
            return Err(SettingsError::Refused("a project is being prepared already; try again later".into()));
        };
        prepare(&self.path, project).map_err(refused)
    }
}

fn refused(e: anyhow::Error) -> SettingsError {
    SettingsError::Refused(format!("{e:#}"))
}

/// Fetch what a project's tests need. It may be done while the server runs.
pub fn prepare(path: &str, project: &str) -> Result<String> {
    let cfg = crate::load_config(path)?;
    let checkers = plugins::checkers(&cfg, &Wiring::from_env(&cfg, path.into(), Mode::Serve))?;
    ensure!(!checkers.is_empty(), "no [[plugin]] that provides wyrtloom.check is enabled");
    let workspace = wyrtloom_workspace_git::GitWorkspace::open(&cfg.projects).map_err(|e| anyhow!(e))?;
    let copy = std::env::temp_dir().join(format!("wyrtloom-prepare-{}", uuid::Uuid::new_v4()));
    let prepared = workspace.export_merged(project, &copy).map_err(anyhow::Error::from).and_then(|()| {
        let each = checkers.iter().map(|c| Ok(format!("{}: {}", c.language(), c.prepare(project, &copy)?)));
        Ok(each.collect::<Result<Vec<_>>>()?.join("\n"))
    });
    let _ = std::fs::remove_dir_all(&copy);
    prepared
}

#[derive(Debug)]
struct Planned {
    text: String,
    /// What changes, for the audit log.
    done: Vec<String>,
    /// What a person must say yes to.
    questions: BTreeSet<String>,
}

/// The config that `change` leads to, which is one that a host can start with.
fn plan(text: &str, old: &Config, change: &Change, wiring: impl Fn(&Config) -> Wiring) -> Result<Planned> {
    let catalog = catalog();
    let mut p = Planned { text: text.into(), done: vec![], questions: BTreeSet::new() };
    let mut plugins = change.plugins.clone();

    for (id, values) in &change.sections {
        let described = sections::describe(id).ok_or_else(|| anyhow!("there is no section '{id}'"))?;
        described.check_change(values).map_err(|e| anyhow!("[{id}] {e}"))?;
        let now = sections::values(old, id);
        let changes: Values = values.clone().into_iter().filter(|(k, v)| now.get(k) != Some(v)).collect();
        for (key, value) in &changes {
            let Some(field) = described.field(key) else { continue };
            if let Some(why) = field.risk_of(value) {
                p.questions.insert(why.into());
            }
            for contract in field.needed_by(value) {
                turn_on_one(contract, old, &catalog, &mut plugins)?;
            }
            p.done.push(format!("set [{id}] {key} to {value}"));
        }
        if !changes.is_empty() {
            p.text = sections::with_values(&p.text, id, &changes)?;
        }
    }

    // What the plugins need depends on the sections.
    let with_sections = wyrtloom_config::from_str(&p.text)?;
    let wiring_now = wiring(&with_sections);
    let mut security = old.security.clone();
    let mut freed = vec![];
    for (name, change) in &plugins {
        let known = catalog.iter().find(|k| k.entry.manifest.name == *name);
        let known = known.ok_or_else(|| anyhow!("there is no plugin '{name}'"))?;
        known.settings.check_change(&change.settings).map_err(|e| anyhow!("{name}: {e}"))?;
        let was = entry_of(old, known);
        let mut entry = was.clone();
        for (key, value) in &change.settings {
            let value = toml::Value::try_from(value)?;
            if entry.settings.get(key) != Some(&value) {
                // As long as nothing is written, the default holds.
                if entry.settings.contains_key(key) || known.settings.field(key).is_some_and(|f| toml::Value::try_from(&f.default).ok() != Some(value.clone())) {
                    p.done.push(format!("set {key} of {name} to {value}"));
                    entry.settings.insert(key.clone(), value);
                }
            }
        }
        entry.enabled = change.enabled.unwrap_or(was.enabled);
        if entry.enabled != was.enabled {
            let needs = needs(&was, &wiring_now);
            if let Some(why) = locked(old, known, &was, &needs) {
                return Err(anyhow!("{name}: {why}"));
            }
            p.done.push(format!("turned {name} {}", if entry.enabled { "on" } else { "off" }));
        }
        change_listeners(known, &was, &mut entry, &change.listens, &mut p)?;
        if entry.enabled && !was.enabled {
            for right in &known.messages.uses {
                p.questions.insert(format!("Let {name} {}.", right.in_words()));
            }
            // All that was asked, and nothing from an earlier version.
            entry.may = known.messages.uses.clone();
            for need in needs(&entry, &wiring_now)? {
                p.questions.insert(format!("Let {name} {}.", in_words(&need)));
                if !allows(policy_of(&entry.manifest.capabilities), &need) {
                    entry.manifest.capabilities.push(need.clone());
                }
            }
            // Boot asks this of all that is declared, not only of what is needed.
            for declared in &entry.manifest.capabilities {
                if !allows(security.to_policy(), declared) {
                    p.questions.insert(format!("Let {name} {}.", in_words(declared)));
                    p.done.push(format!("allowed plugins to {}", in_words(declared)));
                    grant(&mut security, declared);
                }
            }
        } else if was.enabled && !entry.enabled {
            freed.extend(entry.manifest.capabilities.clone());
        }
        if entry != was {
            p.text = sections::with_plugin(&p.text, &entry)?;
        }
    }

    let new = wyrtloom_config::from_str(&p.text)?;
    let in_use = |c: &Capability| new.plugins.iter().any(|e| e.enabled && e.manifest.capabilities.contains(c));
    for capability in freed.iter().filter(|c| !in_use(c)) {
        match capability {
            Capability::Git => security.allow_git = false,
            Capability::SandboxedRun => security.allow_sandboxed_run = false,
            // Paths and hosts may be listed for other reasons.
            _ => continue,
        }
        p.done.push(format!("no longer allowed plugins to {}", in_words(capability)));
    }
    if security != old.security {
        p.text = sections::with_security(&p.text, &security)?;
    }

    let new = wyrtloom_config::from_str(&p.text)?;
    wyrtloom_config::validate(&new)?;
    if !p.done.is_empty() {
        plugins::could_boot(&new, &wiring(&new))?;
    }
    Ok(p)
}

/// Let the plugin listen as `changes` say, and otherwise to all it wants when it is turned
/// on. What gives it more, or takes away protection, is asked about.
fn change_listeners(
    known: &Known,
    was: &PluginEntry,
    entry: &mut PluginEntry,
    changes: &std::collections::BTreeMap<String, Listening>,
    p: &mut Planned,
) -> Result<()> {
    let name = &entry.manifest.name;
    let wanted = &known.messages.listens;
    if let Some(topic) = changes.keys().find(|t| !wanted.iter().any(|l| l.topic == *t)) {
        return Err(anyhow!("{name} does not listen for '{topic}'"));
    }
    let (turned_on, turned_off) = (entry.enabled && !was.enabled, was.enabled && !entry.enabled);
    for listen in wanted {
        let Listen { topic, about, answers, .. } = listen;
        let before = listening(listen, &was.listens);
        let after = match changes.get(*topic) {
            Some(to) => *to,
            // Protection that a person did not choose to do without is kept.
            None if turned_on && before == Listening::Off => {
                if *answers { Listening::Required } else { Listening::On }
            }
            None => before,
        };
        if after == Listening::Required && !answers {
            return Err(anyhow!("{name} gives no answer to {topic}, so it cannot be required"));
        }
        if after != before {
            entry.listens.retain(|a| a.topic != *topic);
            if after != Listening::Off {
                entry.listens.push(Allowed::new(listen, after == Listening::Required));
            }
            p.done.push(match after {
                Listening::Off => format!("{name} no longer listens for {topic}"),
                Listening::On => format!("let {name} listen for {topic}"),
                Listening::Required => format!("let {name} listen for {topic}, and made its answer required"),
            });
        }
        if after != Listening::Off && (before == Listening::Off || turned_on) {
            let may = if *answers { " and hold work back" } else { "" };
            p.questions.insert(format!("Let {name} listen for {topic}{may}. {about}"));
        } else if before == Listening::Required && was.enabled {
            if after == Listening::Off || turned_off {
                p.questions.insert(format!("Do without the answer of {name} to {topic}. {about}"));
            } else if after == Listening::On {
                p.questions.insert(format!("Let work go on if {name} does not answer {topic}, where the checkpoint allows it."));
            }
        }
    }
    Ok(())
}

/// See to it that a plugin provides `contract`, if there is no choice about which.
fn turn_on_one(
    contract: &str,
    cfg: &Config,
    catalog: &[Known],
    changes: &mut std::collections::BTreeMap<String, wyrtloom_core::settings::PluginChange>,
) -> Result<()> {
    let candidates: Vec<_> =
        catalog.iter().filter(|k| k.contract == contract).map(|k| &k.entry.manifest.name).collect();
    if provides(cfg, contract) || candidates.iter().any(|n| changes.get(*n).is_some_and(|c| c.enabled.is_some())) {
        return Ok(());
    }
    match candidates[..] {
        [only] => changes.entry(only.clone()).or_default().enabled = Some(true),
        _ => return Err(anyhow!("first turn on a plugin that provides {contract}")),
    }
    Ok(())
}

fn provides(cfg: &Config, contract: &str) -> bool {
    cfg.plugins.iter().any(|p| p.enabled && p.manifest.implements.iter().any(|(id, _)| id == contract))
}

/// The plugin's entry in the config, or one to add.
fn entry_of(cfg: &Config, known: &Known) -> PluginEntry {
    let name = &known.entry.manifest.name;
    cfg.plugins.iter().find(|p| p.manifest.name == *name).unwrap_or(&known.entry).clone()
}

/// Why a page may not turn the plugin on, or off if it is on.
fn locked(cfg: &Config, known: &Known, entry: &PluginEntry, needs: &Result<Vec<Capability>>) -> Option<String> {
    if entry.enabled {
        return if known.contract == "wyrtloom.frontend" {
            Some("This is the page you are looking at.".into())
        } else {
            known.is_required().then(|| "Wyrtloom cannot run without it.".into())
        };
    }
    if known.is_exclusive() && provides(cfg, known.contract) {
        return Some("Another plugin does this. To change over, edit the config file.".into());
    }
    match needs {
        Err(e) => Some(format!("{e:#}")),
        Ok(n) if n.contains(&Capability::Shell) => {
            Some("It can run any command on this computer, so it can only be turned on in the config file.".into())
        }
        Ok(_) => None,
    }
}

fn grant(security: &mut SecuritySection, capability: &Capability) {
    match capability.clone() {
        Capability::FileRead(p) => security.file_read_prefixes.push(p),
        Capability::FileWrite(p) => security.file_write_prefixes.push(p),
        Capability::Network(h) => security.network_allowlist.push(h),
        Capability::Git => security.allow_git = true,
        Capability::SandboxedRun => security.allow_sandboxed_run = true,
        // Never from here: the final check then refuses the change.
        Capability::Shell => {}
    }
}

fn in_words(capability: &Capability) -> String {
    match capability {
        Capability::FileRead(p) => format!("read files in {}", folder(p)),
        Capability::FileWrite(p) => format!("write files in {}", folder(p)),
        Capability::Network(h) => format!("connect to {h}, or listen there"),
        Capability::Shell => "run any command on this computer".into(),
        Capability::Git => "run Git in your projects".into(),
        Capability::SandboxedRun => {
            "run code that agents wrote, in a sandbox without network or access to your files".into()
        }
    }
}

fn folder(path: &str) -> &str {
    if path == "." { "Wyrtloom's own folder" } else { path }
}

/// Viewers see the address, and a config may hold a password in it against the rules.
fn without_credentials(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Ok(_) => url.into(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHIPPED: &str = include_str!("../wyrtloom.toml");

    fn change(v: Value) -> Change {
        serde_json::from_value(v).unwrap()
    }

    /// A config file with settings over it, which goes away in the end.
    struct Trial {
        store: HostSettings,
        _dir: Dir,
    }

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Trial {
        fn new(text: &str) -> Self {
            let dir = Dir(std::env::temp_dir().join(format!("wyrtloom-settings-{}", uuid::Uuid::new_v4())));
            std::fs::create_dir(&dir.0).unwrap();
            let path = dir.0.join("wyrtloom.toml");
            // The dashboard writes the config, so it must be allowed to.
            let here = format!("{{ kind = \"file_write\", target = {:?} }},\n    {{ kind = \"network\", target = \"127.0.0.1\" }}", dir.0);
            let text = text
                .replace("{ kind = \"network\", target = \"127.0.0.1\" }", &here)
                .replace("file_write_prefixes = [\".\"]", &format!("file_write_prefixes = [\".\", {:?}]", dir.0));
            std::fs::write(&path, &text).unwrap();
            let cfg = wyrtloom_config::from_str(&text).unwrap();
            Self { store: HostSettings::new(cfg, path.to_str().unwrap().into(), None), _dir: dir }
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.store.path).unwrap()
        }

        fn refused(&self, v: Value, why: &str) {
            let before = self.text();
            match self.store.change(&change(v.clone())) {
                Err(SettingsError::Refused(e)) => assert!(e.contains(why), "{v}: {e}"),
                other => panic!("{v}: {other:?}"),
            }
            assert_eq!(self.text(), before);
        }

        /// Make a change, agreeing to whatever is asked. Returns the questions.
        fn agree(&self, v: Value) -> Vec<String> {
            let mut change = change(v);
            let before = self.text();
            let Err(SettingsError::NeedsAgreement(asked)) = self.store.change(&change) else { panic!("not asked") };
            assert_eq!(self.text(), before, "nothing may change before a yes");
            change.agreed = asked.clone();
            self.store.change(&change).unwrap();
            asked
        }
    }

    #[test]
    fn checks_are_turned_on_in_one_go() {
        // An older install does not have the plugin's entry or the section.
        let start = SHIPPED.find("# Checks Python projects").unwrap();
        let end = SHIPPED.find("# The dashboard: a frontend").unwrap();
        let mut old = format!("{}{}", &SHIPPED[..start], &SHIPPED[end..]).replace("allow_sandboxed_run = false\n", "");
        let section = old.find("[check]\n").unwrap();
        old.replace_range(section..old.find("[worker]\n").unwrap(), "");
        let t = Trial::new(&old);
        assert!(!t.store.can_prepare());

        let asked = t.agree(json!({ "sections": { "check": { "enabled": true, "min_lines": 80 }, "agent": { "max_steps": 20 } } }));
        assert_eq!(asked, [
            "Let wyrtloom-check-python listen for work.finished and hold work back. Runs the project's tests on the work.",
            "Let wyrtloom-check-python run code that agents wrote, in a sandbox without network or access to your files.",
            "Let wyrtloom-check-python write files in ./check-data.",
            "Let wyrtloom-workspace-git run Git in your projects.",
            "Run a project's tests by itself each time an agent changes it.",
        ]);
        let cfg = wyrtloom_config::from_str(&t.text()).unwrap();
        assert!(cfg.check.enabled && cfg.security.allow_sandboxed_run && cfg.security.allow_git);
        assert_eq!((cfg.check.min_lines, cfg.agent.max_steps), (80, 20));
        assert!(t.store.can_prepare());
        plugins::could_boot(&cfg, &t.store.wiring(&cfg)).unwrap();
        assert!(t.text().contains("# Wyrtloom configuration"), "comments are kept");
        assert!(t.store.overview().unwrap().restart_needed);

        // Off again, with what it needed.
        t.refused(json!({ "plugins": { "wyrtloom-check-python": { "enabled": false } } }), "[check] needs");
        let off = json!({ "sections": { "check": { "enabled": false } }, "plugins": { "wyrtloom-check-python": { "enabled": false } } });
        assert_eq!(t.agree(off), ["Do without the answer of wyrtloom-check-python to work.finished. Runs the project's tests on the work."]);
        let cfg = wyrtloom_config::from_str(&t.text()).unwrap();
        assert!(!cfg.security.allow_sandboxed_run && cfg.security.allow_git);
    }

    #[test]
    fn only_what_was_shown_is_agreed_to() {
        let t = Trial::new(SHIPPED);
        let auto = json!({ "sections": { "delegation": { "mode": "auto" } }, "agreed": ["something else"] });
        let before = t.text();
        assert!(matches!(t.store.change(&change(auto)), Err(SettingsError::NeedsAgreement(_))));
        assert_eq!(t.text(), before);
        // Harmless changes are not asked about, and an equal value is no change.
        let done = t.store.change(&change(json!({ "sections": { "delegation": { "mode": "off", "max_parts": 5 } } }))).unwrap();
        assert_eq!(done, ["set [delegation] mode to \"off\""]);
    }

    #[test]
    fn a_plugins_settings_are_saved_and_checked() {
        let t = Trial::new(SHIPPED);
        let set = |mb: Value| json!({ "plugins": { "wyrtloom-check-python": { "settings": { "memory_mb": mb } } } });
        assert_eq!(t.store.change(&change(set(json!(2048)))).unwrap(), Vec::<String>::new(), "the default");
        t.store.change(&change(set(json!(512)))).unwrap();
        t.refused(set(json!(1)), "memory_mb must be from 256");
        t.refused(set(json!("512")), "memory_mb must be from 256");
        let shown = t.store.overview().unwrap().plugins;
        let python = shown.iter().find(|p| p.group.id == "wyrtloom-check-python").unwrap();
        assert_eq!(python.group.values["memory_mb"], 512);
        assert!(!python.enabled && python.locked.is_none() && python.permissions.len() == 2);
    }

    #[test]
    fn a_page_cannot_do_everything() {
        let t = Trial::new(SHIPPED);
        let on = |name: &str, on: bool| json!({ "plugins": { name: { "enabled": on } } });
        t.refused(on("wyrtloom-dashboard-api", false), "the page you are looking at");
        t.refused(on("plugin-kanban-sqlite", false), "cannot run without it");
        t.refused(on("wyrtloom-provider-nous", true), "no [[provider_choice]] names it");
        t.refused(on("plugin-provider-ollama", false), "cannot run without it");
        t.refused(on("evil", true), "no plugin 'evil'");
        t.refused(json!({ "sections": { "security": { "allow_shell": true } } }), "no section 'security'");
        t.refused(json!({ "sections": { "provider": { "base_url": "https://elsewhere.example" } } }), "only be changed in the config file");
        t.refused(json!({ "plugins": { "wyrtloom-dashboard-api": { "settings": { "bind": "0.0.0.0:1" } } } }), "only be changed in the config file");
        t.refused(json!({ "plugins": { "wyrtloom-provider-nous": { "settings": { "api_key": "x" } } } }), "in the environment");
        assert!(!t.store.overview().unwrap().restart_needed);
    }

    #[test]
    fn listeners_are_shown_and_agreed_to() {
        const PYTHON: &str = "wyrtloom-check-python";
        let t = Trial::new(SHIPPED);
        let set = |to: &str| json!({ "plugins": { PYTHON: { "listens": { "work.finished": to } } } });
        let state = || {
            let shown = t.store.overview().unwrap().plugins;
            let python = shown.into_iter().find(|p| p.group.id == PYTHON).unwrap();
            assert_eq!((python.listens.len(), &python.listens[0].problem), (1, &None));
            python.listens[0].state
        };
        t.agree(json!({ "plugins": { PYTHON: { "enabled": true } } }));
        assert_eq!(state(), Listening::Required);
        let cfg = || wyrtloom_config::from_str(&t.text()).unwrap();
        assert!(plugins::notes(&cfg()).unwrap().is_empty());

        assert_eq!(t.agree(set("on")).len(), 1);
        assert_eq!(state(), Listening::On);
        // More protection is not asked about.
        t.store.change(&change(set("required"))).unwrap();
        assert!(t.agree(set("off"))[0].starts_with("Do without the answer"));
        assert_eq!(state(), Listening::Off);
        assert!(plugins::notes(&cfg()).unwrap()[0].contains("would like to listen for work.finished"));
        assert!(t.agree(set("required"))[0].contains("hold work back"));
        assert_eq!(t.store.change(&change(set("required"))).unwrap(), Vec::<String>::new());

        t.refused(json!({ "plugins": { PYTHON: { "listens": { "work.merged": "on" } } } }), "does not listen for 'work.merged'");
        let core: Vec<_> = t.store.overview().unwrap().publishes.into_iter().map(|p| p.topic).collect();
        assert_eq!(core, ["card.changed", "work.finished", "work.merged"]);
    }

    #[test]
    fn passwords_in_addresses_are_not_shown() {
        assert_eq!(without_credentials("https://me:secret@a.example/v1"), "https://a.example/v1");
        assert_eq!(without_credentials("http://localhost:11434"), "http://localhost:11434");
    }

    #[test]
    fn a_plugin_is_told_what_it_may_do_when_it_is_turned_on() {
        const REVIEW: &str = "wyrtloom-review-tests";
        let t = Trial::new(SHIPPED);
        let asked = t.agree(json!({ "plugins": { REVIEW: { "enabled": true } } }));
        assert!(asked.iter().any(|q| q.contains("costs model calls")) && asked.iter().any(|q| q.contains("hold work back")), "{asked:?}");
        let cfg = wyrtloom_config::from_str(&t.text()).unwrap();
        let entry = cfg.plugins.iter().find(|p| p.manifest.name == REVIEW).unwrap();
        assert_eq!(entry.may, (messages::Right::ALL.iter().copied()).filter(|r| ["cards", "work", "ask"].contains(&json!(r).as_str().unwrap())).collect::<Vec<_>>());
        assert!(plugins::notes(&cfg).unwrap().is_empty());
        // The config file can allow less, and then says so.
        let less = t.text().replace("\"ask\"", "").replace("\"work\", ]", "\"work\"]");
        assert!(plugins::notes(&wyrtloom_config::from_str(&less).unwrap()).unwrap()[0].contains("costs model calls"));
        let shown = t.store.overview().unwrap().plugins.into_iter().find(|p| p.group.id == REVIEW).unwrap();
        assert!(shown.permissions.iter().any(|p| p.contains("read cards")));
    }
}
