mod plugins;

use std::sync::{mpsc, Arc};
use std::time::Duration;

use plugins::{Mode, Plugins, Wiring};
use wyrtloom_core::frontend::{CoreHandles, ReadOnlyLog};
use wyrtloom_config::{Config, DelegationMode, DelegationSection};
use wyrtloom_core::kanban::Limits;
use wyrtloom_core::check::Checks;
use wyrtloom_core::pipeline::{Delegation, EscalationMode, Pipeline, PipelineOutcome};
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
fn load_config(path: &str) -> anyhow::Result<wyrtloom_config::Config> {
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
        ["prepare", project] => return prepare(project),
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

    let mut profile = TaskProfile::default_v01();
    // The model is a single source of truth in wyrtloom.toml [provider], not
    // baked into the profile's default.
    profile.model = cfg.provider.model.clone();
    profile.provider = cfg.provider.name.clone();

    match mode {
        Mode::Demo => demo(plugins, profile),
        Mode::Serve => serve(plugins, profile, wiring, &cfg),
    }
}

fn config_path() -> String {
    std::env::var("WYRTLOOM_CONFIG").unwrap_or_else(|_| "wyrtloom.toml".to_string())
}

/// Fetch what a project's tests need. It may be done while the server runs.
fn prepare(project: &str) -> anyhow::Result<()> {
    let path = config_path();
    let cfg = load_config(&path)?;
    let checkers = plugins::checkers(&cfg, &Wiring::from_env(&cfg, path, Mode::Serve))?;
    anyhow::ensure!(!checkers.is_empty(), "no [[plugin]] that provides wyrtloom.check is enabled");
    let workspace =
        wyrtloom_workspace_git::GitWorkspace::open(&cfg.projects).map_err(|e| anyhow::anyhow!(e))?;
    let copy = std::env::temp_dir().join(format!("wyrtloom-prepare-{}", uuid::Uuid::new_v4()));
    let prepared = workspace.export_merged(project, &copy).map_err(anyhow::Error::from).and_then(|()| {
        for checker in &checkers {
            println!("{}: {}", checker.language(), checker.prepare(project, &copy)?);
        }
        Ok(())
    });
    let _ = std::fs::remove_dir_all(&copy);
    prepared
}

/// Writes results into projects, with a key of its own that is made on first use.
fn recorder(names: bool) -> anyhow::Result<Recorder> {
    std::fs::create_dir_all(plugins::CHECK_DATA)?;
    let key = wyrtloom_dashboard_api::server::load_or_create_key(&format!("{}/stamp.key", plugins::CHECK_DATA))?;
    Ok(Recorder { security: SecurityModule::with_key(key, SecurityPolicy::deny_all()), names })
}

/// The smallest output budget in which an agent can write down a whole plan.
const DELEGATION_OUTPUT_TOKENS: u32 = 2048;

fn delegation(cfg: &DelegationSection) -> Option<Delegation> {
    let auto = match cfg.mode {
        DelegationMode::Off => return None,
        DelegationMode::Approve => false,
        DelegationMode::Auto => true,
    };
    Some(Delegation {
        auto,
        limits: Limits {
            max_depth: cfg.max_depth,
            max_parts: cfg.max_parts,
            max_cards: cfg.max_cards,
        },
        max_calls: cfg.max_calls,
    })
}

/// Run requested tasks, and the frontend if there is one, until either stops.
/// Neither should, so returning at all is an error.
fn serve(
    plugins: Plugins,
    mut profile: TaskProfile,
    wiring: Wiring,
    cfg: &Config,
) -> anyhow::Result<()> {
    let delegation = delegation(&cfg.delegation);
    let parallel = cfg.worker.parallel;
    // An agent with a terminal has tools and steps of its own.
    let steps = (!plugins.runs_commands).then_some(StepLimits {
        max_steps: cfg.agent.max_steps,
        max_tools: cfg.agent.max_tools,
        max_calls: cfg.delegation.max_calls,
        context_tokens: cfg.provider.context_tokens,
    });
    match delegation {
        None => println!("[boot] agents may not split their cards"),
        Some(d) => {
            let how = if d.auto { "without asking" } else { "once an Operator approves" };
            println!("[boot] agents may split their cards {how}");
            profile.max_output_tokens = profile.max_output_tokens.max(DELEGATION_OUTPUT_TOKENS);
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
            busy: Default::default(),
        })
    });
    let recorder = checks.as_ref().map(|_| recorder(cfg.check.report_names).map(Arc::new)).transpose()?;
    let core = CoreHandles {
        recorder,
        board: plugins.kanban.clone(),
        calls: Arc::new(ReadOnlyLog::new(plugins.logger.clone())),
        workspace: plugins.workspace.clone(),
        config_path: wiring.config_path,
    };
    if let Some(workspace) = &plugins.workspace {
        let projects = workspace.projects();
        println!("[boot] projects: {}", if projects.is_empty() { "none yet".into() } else { projects.join(", ") });
    }
    let worker = |n| Worker {
        pipeline: Pipeline {
            kanban: plugins.kanban.clone(),
            provider: plugins.provider.clone(),
            logger: plugins.logger.clone(),
            escalation: if wiring.interactive {
                EscalationMode::Ask(plugins.escalation.clone())
            } else {
                // Waiting here would hold up every other task.
                EscalationMode::Save
            },
            profile: profile.clone(),
            // Distinct from the demo's id, so recovery never touches its tasks.
            agent_id: worker::agent_id("agent:wyrtloom-worker", n),
            delegation,
            workspace: plugins.workspace.clone(),
            steps,
            checks: checks.clone(),
        },
        poll: Duration::from_millis(500),
    };
    let interrupted = worker(1).recover().map_err(|e| anyhow::anyhow!("recovering tasks: {e}"))?;
    if interrupted > 0 {
        println!("[worker] {interrupted} interrupted task(s) marked blocked");
    }

    let (tx, rx) = mpsc::channel();
    for n in 1..=parallel {
        let worker = worker(n);
        supervise("worker", tx.clone(), move || worker.run().to_string());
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
fn demo(plugins: Plugins, profile: TaskProfile) -> anyhow::Result<()> {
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
        provider:   plugins.provider,
        logger:     plugins.logger,
        escalation: EscalationMode::Ask(plugins.escalation),
        profile,
        agent_id:   "agent:wyrtloom-v01".into(),
        delegation: None,
        workspace: None,
        steps: None,
        checks: None,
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
