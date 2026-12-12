mod plugins;

use wyrtloom_core::pipeline::{Pipeline, PipelineOutcome};
use wyrtloom_core::profile::TaskProfile;
use wyrtloom_core::sandbox::{ResourceLimits, SafeModule};

/// Load and validate `wyrtloom.toml` (or the file `WYRTLOOM_CONFIG` names).
fn load_config() -> anyhow::Result<wyrtloom_config::Config> {
    let path = std::env::var("WYRTLOOM_CONFIG")
        .unwrap_or_else(|_| "wyrtloom.toml".to_string());
    let cfg = wyrtloom_config::load(&path)
        .map_err(|e| anyhow::anyhow!("failed to load config '{path}': {e}"))?;
    wyrtloom_config::validate(&cfg)
        .map_err(|e| anyhow::anyhow!("config '{path}' invalid: {e}"))?;
    Ok(cfg)
}

fn main() -> anyhow::Result<()> {
    println!("🌿 Wyrtloom v0.1 — The Seed");
    println!("================================\n");

    // Load the single source of truth: provider, security policy, plugins.
    let cfg = load_config()?;
    println!("[boot] config: provider={} model={}", cfg.provider.name, cfg.provider.model);

    // ── Bootstrap: verify the enabled plugins, then construct them ───────────
    let wiring = plugins::Wiring::from_env(&cfg);
    for (what, path) in [("kanban", &wiring.kanban_db), ("logger", &wiring.logger_db)] {
        println!("[boot] {what} DB: {}", path.as_deref().unwrap_or("in memory"));
    }
    let (sys, plugins) = plugins::boot(&cfg, &wiring)?;
    println!("[boot] Security + all plugins verified ✓");
    println!("[boot] {} security decisions recorded", sys.security.audit_log_snapshot().len());
    println!("[boot] All plugins instantiated ✓");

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

    let mut profile = TaskProfile::default_v01();
    // The model is a single source of truth in wyrtloom.toml [provider], not
    // baked into the profile's default.
    profile.model = cfg.provider.model.clone();
    profile.provider = cfg.provider.name.clone();

    let pipeline = Pipeline {
        kanban:     plugins.kanban,
        provider:   plugins.provider,
        logger:     plugins.logger,
        escalation: plugins.escalation,
        profile,
        agent_id:   "agent:wyrtloom-v01".into(),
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
