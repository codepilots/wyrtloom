mod plugins;
mod settings;

use std::sync::{mpsc, Arc};
use std::time::Duration;

use plugins::{Mode, Plugins, Wiring};
use settings::HostSettings;
use wyrtloom_core::frontend::{CoreHandles, ProviderInfo, ReadOnlyLog};
use wyrtloom_core::model_router::AUTO;
use wyrtloom_core::skill_watch::{SkillChecks, SkillWatch, WithoutYes};
use wyrtloom_config::{Config, DelegationMode, DelegationSection, SkillMode};
use wyrtloom_core::kanban::Limits;
use wyrtloom_core::check::Checks;
use wyrtloom_core::hub::Hub;
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Model, Pipeline, PipelineOutcome};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::report::Recorder;
use wyrtloom_core::sandbox::{ResourceLimits, SafeModule};
use wyrtloom_core::security::{SecurityModule, SecurityPolicy};
use wyrtloom_core::steps::StepLimits;
use wyrtloom_core::worker::{self, Worker};
use wyrtloom_core::workspace::Workspace;

const USAGE: &str = "usage: wyrtloom [serve | prepare PROJECT]
  (no argument)  boot, run one example task and exit
  serve          run requested tasks, and the dashboard if enabled, until stopped
  prepare        install what the tests of PROJECT need, so that they can be checked";

/// Load and validate the config at `path`.
pub(crate) fn load_config(path: &str) -> anyhow::Result<wyrtloom_config::Config> {
    let cfg = wyrtloom_config::load(path)
        .map_err(|e| anyhow::anyhow!("failed to load config '{path}': {e}"))?;
    wyrtloom_config::validate(&cfg)
        .map_err(|e| anyhow::anyhow!("config '{path}' invalid: {e}"))?;
    Ok(cfg)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Mode::Demo,
        ["serve"] => Mode::Serve,
        ["prepare", project] => {
            println!("{}", settings::prepare(&config_path(), project)?);
            return Ok(());
        }
        _ => anyhow::bail!(USAGE),
    };
    println!("🌿 Wyrtloom v0.1 — The Seed");
    println!("================================\n");

    // Load the single source of truth: provider, security policy, plugins.
    let config_path = config_path();
    let cfg = load_config(&config_path)?;
    println!("[boot] config: provider={} model={}", cfg.provider.name, cfg.provider.model);

    // ── Bootstrap: verify the enabled plugins, then construct them ───────────
    let wiring = Wiring::from_env(&cfg, config_path, mode);
    for (what, path) in [("kanban", &wiring.kanban_db), ("logger", &wiring.logger_db)] {
        println!("[boot] {what} DB: {}", path.as_deref().unwrap_or("in memory"));
    }
    let (sys, plugins) = plugins::boot(&cfg, &wiring)?;
    println!("[boot] Security + all plugins verified ✓");
    println!("[boot] {} security decisions recorded", sys.security.audit_log_snapshot().len());
    println!("[boot] All plugins instantiated ✓");

    match mode {
        Mode::Demo => demo(plugins),
        Mode::Serve => serve(plugins, wiring, &cfg),
    }
}

fn config_path() -> String {
    std::env::var("WYRTLOOM_CONFIG").unwrap_or_else(|_| "wyrtloom.toml".to_string())
}

/// Writes results into projects, with a key of its own that is made on first use.
fn recorder(names: bool) -> anyhow::Result<Recorder> {
    std::fs::create_dir_all(plugins::CHECK_DATA)?;
    let key = wyrtloom_dashboard_api::server::load_or_create_key(&format!("{}/stamp.key", plugins::CHECK_DATA))?;
    Ok(Recorder { security: SecurityModule::with_key(key, SecurityPolicy::deny_all()), names })
}

/// How the check of skills did in its test.
const SKILL_TEST: &str = "skill-test.json";

/// The smallest output budget in which an agent can write down a whole plan.
const DELEGATION_OUTPUT_TOKENS: u32 = 2048;

/// Extra output room for plans, if cards may be split.
fn profile_for(provider: &plugins::Provider, splits: bool) -> TaskProfile {
    let mut profile = TaskProfile::default_v01();
    // The model is a single source of truth in wyrtloom.toml, not baked into the
    // profile's default.
    profile.model = provider.section.model.clone();
    profile.provider = provider.section.name.clone();
    if splits {
        profile.max_output_tokens = profile.max_output_tokens.max(DELEGATION_OUTPUT_TOKENS);
    }
    profile
}

fn delegation(cfg: &DelegationSection) -> Option<Delegation> {
    let auto = match cfg.mode {
        DelegationMode::Off => return None,
        DelegationMode::Approve => false,
        DelegationMode::Auto => true,
    };
    Some(Delegation {
        auto,
        limits: limits(cfg),
        max_calls: cfg.max_calls,
    })
}

fn limits(cfg: &DelegationSection) -> Limits {
    Limits { max_depth: cfg.max_depth, max_parts: cfg.max_parts, max_cards: cfg.max_cards }
}

/// Run requested tasks, and the frontend if there is one, until either stops.
/// Neither should, so returning at all is an error.
fn serve(
    plugins: Plugins,
    wiring: Wiring,
    cfg: &Config,
) -> anyhow::Result<()> {
    let delegation = delegation(&cfg.delegation);
    let parallel = cfg.worker.parallel;
    let models: Vec<_> = plugins
        .providers
        .iter()
        .map(|p| Model {
            id: p.info.id.clone().unwrap_or_default(),
            provider: p.provider.clone(),
            profile: profile_for(p, delegation.is_some()),
            order: p.order.clone(),
            // An agent with a terminal has tools and steps of its own.
            steps: (!p.info.runs_commands).then_some(StepLimits {
                max_steps: cfg.agent.max_steps,
                max_tools: cfg.agent.max_tools,
                max_calls: cfg.delegation.max_calls,
                context_tokens: p.section.context_tokens,
            }),
        })
        .collect();
    let Some((usual, others)) = models.split_first() else { anyhow::bail!("there is no provider") };
    for p in &plugins.providers[1..] {
        println!("[boot] cards may choose {}: {} {}", p.info.id.as_deref().unwrap_or_default(), p.info.name, p.info.model);
        for place in p.order.iter() {
            let limit = place.limit_usd.map(|l| format!(", at most ${l} a month")).unwrap_or_default();
            println!("[boot]   in order: {} {}{limit}", place.name, place.model);
        }
    }
    let picked = plugins.model_router.as_ref().map(|r| {
        let named = |c: &Option<String>| c.clone().unwrap_or_else(|| "the usual".into());
        let names: Vec<_> = r.picks().iter().map(named).collect();
        let asked = r.asks().map(|c| format!(", and {} reads the card to decide", named(&c))).unwrap_or_default();
        ProviderInfo {
            id: Some(AUTO.into()),
            name: AUTO.into(),
            model: format!("picks {} for each card{asked}", names.join(" or ")),
            runs_commands: false,
            own_skills: false,
        }
    });
    if let Some(picked) = &picked {
        println!("[boot] cards may choose {AUTO}: it {}", picked.model);
    }
    if let Some(picker) = &plugins.skill_picker {
        match &plugins.skills {
            Some(_) => {
                let asked = picker.asks().map_or("the model that runs it".into(), |m| m);
                println!("[boot] skills are picked for cards that nobody chose any for, by asking {asked}");
            }
            None => println!("[boot] no skills are picked, as skills are turned off"),
        }
    }
    match delegation {
        None => println!("[boot] agents may not split their cards"),
        Some(d) => {
            let how = if d.auto { "without asking" } else { "once an Operator approves" };
            println!("[boot] agents may split their cards {how}");
        }
    }
    // Keep the single-worker lock until the process ends.
    let _lock = plugins.lock;
    let checks = (!plugins.checkers.is_empty()).then(|| {
        let languages: Vec<_> = plugins.checkers.iter().map(|c| c.language()).collect();
        println!("[boot] work is checked before it can be merged: {}", languages.join(", "));
        Arc::new(Checks {
            checkers: plugins.checkers.clone(),
            max_minutes: cfg.check.max_minutes,
            max_faults: cfg.check.max_faults,
            min_lines: cfg.check.min_lines,
            send_back: cfg.check.send_back,
            required: plugins::checks_required(cfg),
            busy: Default::default(),
        })
    });
    let recorder = checks.as_ref().map(|_| recorder(cfg.check.report_names).map(Arc::new)).transpose()?;
    let workspace = plugins.workspace.clone().map(|w| w as Arc<dyn Workspace>);
    let standing = plugins::standing(cfg);
    let has_say = !plugins.members.is_empty() || !standing.is_empty();
    let hub = has_say.then(|| plugins::topics(cfg)).transpose()?.map(|topics| {
        Arc::new(Hub {
            members: plugins.members,
            topics,
            board: plugins.kanban.clone(),
            workspace: workspace.clone(),
            checks: checks.clone(),
            limits: limits(&cfg.delegation),
            // One that can run commands is for a person to choose.
            providers: (plugins.providers.iter().filter(|p| !p.info.runs_commands).filter_map(|p| p.info.id.clone()))
                .chain(plugins.model_router.as_ref().map(|_| AUTO.into()))
                .collect(),
            standing,
            published: Default::default(),
            bus: Default::default(),
        })
    });
    let worker = |n| Worker {
        pipeline: Pipeline {
            kanban: plugins.kanban.clone(),
            provider: usual.provider.clone(),
            others: others.to_vec(),
            router: plugins.model_router.clone(),
            skill_picker: plugins.skill_picker.clone(),
            skills: plugins.skills.clone(),
            may_wish: cfg.skills.agents_ask && !plugins.skill_sources.is_empty(),
            order: usual.order.clone(),
            hub: hub.clone(),
            logger: plugins.logger.clone(),
            escalation: if wiring.interactive {
                EscalationMode::Ask(plugins.escalation.clone())
            } else {
                // Waiting here would hold up every other task.
                EscalationMode::Save
            },
            profile: usual.profile.clone(),
            // Distinct from the demo's id, so recovery never touches its tasks.
            agent_id: worker::agent_id("agent:wyrtloom-worker", n),
            delegation,
            workspace: workspace.clone(),
            steps: usual.steps,
            checks: checks.clone(),
        },
        poll: Duration::from_millis(500),
    };
    let watch = plugins.skills.clone().filter(|_| !plugins.skill_checkers.is_empty()).map(|store| {
        let without_yes = WithoutYes { new: cfg.skills.new == SkillMode::Check, updates: cfg.skills.updates == SkillMode::Check };
        let asker = Arc::new(worker(0).pipeline);
        Arc::new(SkillWatch::new(store, plugins.skill_checkers, asker, without_yes, Some(SKILL_TEST.into())))
    });
    let skill_checks = watch.clone().map(|w| w as Arc<dyn SkillChecks>);
    match &skill_checks {
        Some(checks) => {
            let status = checks.status();
            let models: Vec<_> = status.checkers.iter().map(|c| format!("{} with {}", c.name, c.model.as_deref().unwrap_or("no model"))).collect();
            println!("[boot] new versions of skills are checked: {}", models.join(", "));
            if status.without_yes != WithoutYes::default() {
                println!("[boot] {}", if status.passed { "those found fine may go without a person's yes, as [skills] says" } else { "a person still says yes to each, as the check has not passed its test" });
            }
        }
        None if cfg.skills.new == SkillMode::Check || cfg.skills.updates == SkillMode::Check => println!("[boot] a person says yes to each skill, as nothing checks them"),
        None => {}
    }
    let skill_sources = plugins.skill_sources.clone();
    if !skill_sources.is_empty() {
        let titles: Vec<_> = skill_sources.iter().map(|s| s.title.as_str()).collect();
        println!("[boot] Admins may look for skills on the web: {}", titles.join(", "));
    }
    let core = CoreHandles {
        providers: plugins.providers.iter().map(|p| p.info.clone()).chain(picked.clone()).collect(),
        recorder,
        settings: Some(Arc::new(HostSettings::new(cfg.clone(), wiring.config_path.clone(), plugins.bus.clone()).with_checks(skill_checks.clone()))),
        board: plugins.kanban.clone(),
        calls: Arc::new(ReadOnlyLog::new(plugins.logger.clone())),
        workspace: plugins.workspace.clone(),
        skills: plugins.skills.clone(),
        skill_checks,
        skill_sources,
        config_path: wiring.config_path,
    };
    for note in plugins::notes(cfg)? {
        println!("[boot] {note}");
    }
    if let Some(workspace) = &plugins.workspace {
        let projects = workspace.projects();
        println!("[boot] projects: {}", if projects.is_empty() { "none yet".into() } else { projects.join(", ") });
        for (project, why) in workspace.all_off() {
            println!("[boot] the project '{project}' is switched off: {why}");
        }
    } else if !cfg.projects.is_empty() {
        println!("[boot] projects are switched off, as no [[plugin]] that provides wyrtloom.workspace is enabled");
    }
    let interrupted = worker(1).recover().map_err(|e| anyhow::anyhow!("recovering tasks: {e}"))?;
    if interrupted > 0 {
        println!("[worker] {interrupted} interrupted task(s) marked blocked");
    }

    if let Some(hub) = &hub {
        if let Some(bus) = &plugins.bus {
            hub.start(bus.clone()).map_err(|e| anyhow::anyhow!("starting the plugins that listen: {e}"))?;
        }
        let names: Vec<_> = hub.members.iter().map(|m| m.name.as_str()).collect();
        if !names.is_empty() {
            println!("[boot] listening: {}", names.join(", "));
        }
    }

    let (tx, rx) = mpsc::channel();
    for n in 1..=parallel {
        let worker = worker(n);
        supervise("worker", tx.clone(), move || worker.run().to_string());
    }
    if let Some(watch) = watch {
        supervise("the check of skills", tx.clone(), move || watch.run());
    }
    println!("[worker] waiting for requested tasks, {parallel} at a time");
    match plugins.frontend {
        Some(frontend) => supervise("frontend", tx, move || match frontend.serve(core) {
            Ok(()) => "it returned".into(),
            Err(e) => e.to_string(),
        }),
        None => println!("[boot] no frontend enabled"),
    }
    anyhow::bail!(rx.recv()?)
}

/// Run `job` on its own thread and report why it ended, even if it panicked.
fn supervise(
    name: &'static str,
    ended: mpsc::Sender<String>,
    job: impl FnOnce() -> String + Send + 'static,
) {
    std::thread::spawn(move || {
        let why = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
            .unwrap_or_else(|_| "panicked".into());
        // The receiver is gone only if the process is already exiting.
        let _ = ended.send(format!("{name} stopped: {why}"));
    });
}

/// Boot checks plus one example task.
fn demo(plugins: Plugins) -> anyhow::Result<()> {
    let Some(usual) = plugins.providers.first() else { anyhow::bail!("there is no provider") };
    // ── Demo: sandbox isolation test ──────────────────────────────────────────
    println!("\n--- Sandbox isolation demo ---");
    let wat_ok = r#"
(module
  (memory (export "memory") 1)
  (func (export "run") (param i32 i32) (result i64) i64.const 0)
)
"#;
    let wasm_bytes = wat::parse_str(wat_ok)?;
    let result = plugins.sandbox.execute(SafeModule::new(wasm_bytes), vec![], ResourceLimits::default());
    println!("[sandbox] SAFE module executed, result ok = {}", result.is_ok());

    let bad_wat = r#"
(module
  (import "env" "read_file" (func (param i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "run") (param i32 i32) (result i64) i64.const 0)
)
"#;
    let bad_wasm = wat::parse_str(bad_wat)?;
    let isolation_result = plugins.sandbox.execute(
        SafeModule::new(bad_wasm), vec![], ResourceLimits::default(),
    );
    println!(
        "[sandbox] Module with host import isolated = {}",
        isolation_result.is_err()
    );

    // ── Demo: task pipeline ────────────────────────────────────────────────────
    println!("\n--- Task pipeline demo ---");

    let pipeline = Pipeline {
        kanban:     plugins.kanban,
        provider:   usual.provider.clone(),
        logger:     plugins.logger,
        escalation: EscalationMode::Ask(plugins.escalation),
        profile:    profile_for(usual, false),
        agent_id:   "agent:wyrtloom-v01".into(),
        delegation: None,
        workspace: None,
        steps: None,
        checks: None,
        hub: None,
        router: None,
        skill_picker: None,
        skills: None,
        may_wish: false,
        others: vec![],
        order: Arc::new([]),
    };

    let prompt = r#"What is 2 + 2? Answer with {"status":"done","result":"4"}"#;
    println!("[pipeline] Running task: {}", prompt);

    match pipeline.run("arithmetic-demo", prompt) {
        PipelineOutcome::Done { task_id, result } => {
            println!("[pipeline] Task {} DONE: {}", task_id, result);
        }
        PipelineOutcome::Stopped { task_id } => {
            println!("[pipeline] Task {} STOPPED by human", task_id);
        }
        PipelineOutcome::Blocked { task_id, reason } => {
            println!("[pipeline] Task {} BLOCKED: {}", task_id, reason);
        }
    }

    println!("\n[logger] SQLite call logger recording every LLM call with tokens + cost.");
    println!("\n🌿 Wyrtloom v0.1 boot complete.");
    Ok(())
}
