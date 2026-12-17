//! ibis-wizard — the configuration wizard.
//!
//! Library crate: the binary dispatch lives in wave-4 `ibis-server`
//! (`ibis config [fast|full|show|--recommend|ai]`,
//! ); F-011 (service elevation) is ibis-server
//! scope, not this crate's.
//!
//! The fast flow prompts runtime mode/folder, port, AI mode, cloud keys,
//! local model, CPU-only cloud routing and the personal-claims policy, then
//! probes the hardware ([`ibis_settings::probe_blocking`]), prints the probe
//! summary and applies the choices through [`ibis_settings::apply`]. The full
//! flow adds database, embeddings, cloud-advanced, SMTP and ticketing
//! sections.
//!
//! WQ-8 onboarding (S7) extends the fast flow with environment detection
//! (Ollama, local OpenAI-compatible endpoints, agent CLIs), the five first-run
//! presets (local first / free first / subscription first / bring your own
//! keys / custom), an optional agent login with skip, and an embedding-path
//! choice. Every write goes through the `ibis-settings` patch engine; the
//! non-interactive `--preset` entry point accepts optional `embedding=` /
//! `embedding_model=` / `embedding_dimensions=` settings for CI.
//!
//! WQ-10 T1.3 adds the topology presets (spec §3.2/§3.6): `fast` asks one
//! "Personal or Team?" question, `full` offers the six presets (Personal, Team
//! member, Team worker, Team ingest, Team all, Team auto). A preset writes only
//! the existing `db.*`/`runtime.*` keys, the pre-write gate validates the port,
//! the logs root, the namespace/database and (best effort) the shared database,
//! and the summary restates the topology in product language — never lease or
//! epoch vocabulary (H4).
//!
//! Deliberate deltas (D15, rows K-11..K-13):
//! - `run*` returns an explicit [`Outcome`] instead of the `os.Exit(0)`
//!   library side effect;
//! - the ticketing-config write propagates errors instead of swallowing them;
//! - `prompt_bool` drops the Italian `s`/`si` aliases (English-only repo).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use clap::Subcommand;
use ibis_agents::AgentRegistry;
use ibis_core::config::{
    default_config, default_runtime_duties, Config, DbMode, ProjectConfig, RuntimeRole,
    DB_MODE_EMBEDDED, DB_MODE_REMOTE, RUNTIME_ROLE_ALL, RUNTIME_ROLE_AUTO, RUNTIME_ROLE_INGEST,
    RUNTIME_ROLE_MCP, RUNTIME_ROLE_WORKER,
};
use ibis_settings as settings;

/// Wizard mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Fast,
    Full,
}

/// What the binary should do after the wizard ( relied on `os.Exit(0)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// User answered yes to "Start Ibis Assistant now?" — the caller runs the
    /// server ( rewrote argv to `run`).
    StartServer,
    /// Wizard finished without starting ( printed the run hint + exited 0).
    Done,
}

/// Wizard failures.
#[derive(Debug, thiserror::Error)]
pub enum WizardError {
    #[error("wizard interrupted: {0}")]
    Interrupted(#[source] std::io::Error),
    #[error("{0}")]
    Other(String),
}

impl WizardError {
    fn io(err: std::io::Error) -> Self {
        WizardError::Interrupted(err)
    }
}

/// The `ibis config …` subcommands ( dispatch).
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Interactive fast configuration wizard (default). `--preset` runs
    /// non-interactively through the same engine patch.
    #[command(name = "fast")]
    Fast {
        /// Non-interactive preset: local-first, free-first,
        /// subscription-first, byok or custom. Optional `key=value` settings
        /// may follow the name, separated by `;` (for example
        /// `free-first;embedding=ollama`).
        #[arg(long)]
        preset: Option<String>,
        /// Skip every prompt (requires `--preset`).
        #[arg(long)]
        non_interactive: bool,
        /// Embedding path for a non-interactive run: keep, ollama or
        /// `endpoint:<name>`.
        #[arg(long)]
        embedding: Option<String>,
    },
    /// Interactive full configuration wizard.
    #[command(name = "full")]
    Full,
    /// Print a masked non-interactive AI configuration summary.
    #[command(name = "show", alias = "--show")]
    Show,
    /// Print hardware probe + recommendations as JSON.
    #[command(name = "recommend", alias = "--recommend")]
    Recommend,
    /// Alias of the fast wizard.
    #[command(name = "ai", alias = "--ai")]
    Ai {
        /// Non-interactive preset (same values as `fast --preset`).
        #[arg(long)]
        preset: Option<String>,
        /// Skip every prompt (requires `--preset`).
        #[arg(long)]
        non_interactive: bool,
        /// Embedding path for a non-interactive run: keep, ollama or
        /// `endpoint:<name>`.
        #[arg(long)]
        embedding: Option<String>,
    },
}

/// Interactive input source. Injected so the
/// prompt flows are unit-testable.
pub trait PromptSource {
    /// Next line or `None` on EOF.
    fn read_line(&mut self) -> Option<String>;
}

/// Real stdin prompt source (production).
pub struct StdinPrompt;

impl PromptSource for StdinPrompt {
    fn read_line(&mut self) -> Option<String> {
        let mut buf = String::new();
        match std::io::stdin().read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) => Some(buf),
            Err(_) => None,
        }
    }
}

/// Scripted prompt source for tests.
pub struct CursorPrompt {
    lines: VecDeque<String>,
}

impl CursorPrompt {
    pub fn new(lines: &[&str]) -> Self {
        CursorPrompt {
            lines: lines.iter().map(|l| l.to_string()).collect(),
        }
    }
}

impl PromptSource for CursorPrompt {
    fn read_line(&mut self) -> Option<String> {
        self.lines.pop_front()
    }
}

/// Runs the fast wizard.
pub fn run() -> Result<Outcome, WizardError> {
    run_mode(Mode::Fast)
}

/// Runs fast or full configuration wizard.
pub fn run_mode(mode: Mode) -> Result<Outcome, WizardError> {
    let cfg = try_load_existing().unwrap_or_else(default_config);
    let mut prompt = StdinPrompt;
    run_mode_with_config(mode, cfg, &mut prompt)
}

/// [`run_mode`] with an injected prompt source (test seam).
pub fn run_mode_with(mode: Mode, prompt: &mut dyn PromptSource) -> Result<Outcome, WizardError> {
    let cfg = try_load_existing().unwrap_or_else(default_config);
    run_mode_with_config(mode, cfg, prompt)
}

/// The full wizard flow over a supplied starting config ( body of
/// `RunMode` after `tryLoadExisting`).
pub fn run_mode_with_config(
    mode: Mode,
    cfg: Config,
    prompt: &mut dyn PromptSource,
) -> Result<Outcome, WizardError> {
    run_mode_with_config_and_probe(mode, cfg, prompt, &TcpDbProbe)
}

/// [`run_mode_with_config`] with an injected database probe (WQ-10 T1.3 test
/// seam: tests never open a socket).
pub fn run_mode_with_config_and_probe(
    mode: Mode,
    mut cfg: Config,
    prompt: &mut dyn PromptSource,
    probe: &dyn DbProbe,
) -> Result<Outcome, WizardError> {
    println!("\n=== Ibis Assistant — Configuration Wizard ===");
    println!("Leave a field empty to keep the recommended or current value.");

    let result = if mode == Mode::Full {
        run_full(&mut cfg, prompt)
    } else {
        run_fast(&mut cfg, prompt)
    };
    result.map_err(WizardError::Other)?;

    // WQ-10 T1.3: one gate before the write. Errors abort without touching
    // config.json; warnings and notes never block.
    let report = validate_topology(&cfg, probe);
    print_topology_report(&report);
    if !report.is_ok() {
        return Err(WizardError::Other(format!(
            "topology check failed: {}; the configuration was not written",
            report.errors.join("; ")
        )));
    }
    print!("{}", topology_summary_string(&cfg));

    let path = if cfg.config_path.is_empty() {
        "config.json".to_string()
    } else {
        cfg.config_path.clone()
    };
    let data = serde_json::to_string_pretty(&cfg).map_err(|e| WizardError::Other(e.to_string()))?;
    std::fs::write(&path, data).map_err(WizardError::io)?;
    println!("\n[OK] Saved {path}");

    print!("\nStart Ibis Assistant now? (Y/N) [Y]: ");
    let _ = std::io::stdout().flush();
    let start = prompt
        .read_line()
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        .to_string();
    if start.is_empty() || start == "y" || start == "yes" {
        println!("Starting server...");
        return Ok(Outcome::StartServer);
    }
    println!("Done. Run: ibis run");
    Ok(Outcome::Done)
}

/// Prints the WQ-8 environment detection (Ollama, local OpenAI-compatible
/// endpoints, agent CLIs). Detection never installs anything.
fn print_detection(detection: &settings::EnvironmentDetection) {
    println!("\nDetection:");
    println!("  Ollama reachable: {}", detection.ollama_reachable);
    if detection.local_endpoints.is_empty() {
        println!("  Local OpenAI-compatible endpoints: none");
    } else {
        println!(
            "  Local OpenAI-compatible endpoints: {}",
            detection.local_endpoints.join(", ")
        );
    }
    for (key, agent) in &detection.agents {
        if agent.found {
            let drift = if agent.drift { " (version drift)" } else { "" };
            println!("  agent {key}: {} at {}{drift}", agent.version, agent.path);
        } else {
            println!("  agent {key}: not installed");
        }
    }
}

/// Embedding-path choice used by the interactive flow and the
/// non-interactive `--preset` spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingChoice {
    /// Leave `ai.embedding.*` untouched.
    Keep,
    /// Legacy Ollama provider path (clears `ai.embedding.endpoint`).
    Ollama {
        model: Option<String>,
        dimensions: Option<usize>,
    },
    /// A named endpoint from `ai.endpoints` with the embed capability.
    Endpoint {
        name: String,
        model: Option<String>,
        dimensions: Option<usize>,
    },
}

impl EmbeddingChoice {
    /// Parses `keep`, `ollama` or `endpoint:<name>`.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() || value.eq_ignore_ascii_case("keep") {
            return Some(EmbeddingChoice::Keep);
        }
        if value.eq_ignore_ascii_case("ollama") {
            return Some(EmbeddingChoice::Ollama {
                model: None,
                dimensions: None,
            });
        }
        let name = value
            .strip_prefix("endpoint:")
            .or_else(|| value.strip_prefix("endpoint="))?;
        if name.trim().is_empty() {
            return None;
        }
        Some(EmbeddingChoice::Endpoint {
            name: name.trim().to_string(),
            model: None,
            dimensions: None,
        })
    }

    fn with_overrides(mut self, model: Option<String>, dimensions: Option<usize>) -> Self {
        match &mut self {
            EmbeddingChoice::Keep => {}
            EmbeddingChoice::Ollama {
                model: current_model,
                dimensions: current_dimensions,
            }
            | EmbeddingChoice::Endpoint {
                model: current_model,
                dimensions: current_dimensions,
                ..
            } => {
                if model.is_some() {
                    *current_model = model;
                }
                if dimensions.is_some() {
                    *current_dimensions = dimensions;
                }
            }
        }
        self
    }

    /// Builds the engine patch, or `None` for [`EmbeddingChoice::Keep`].
    pub fn patch(&self, cfg: &Config) -> Option<settings::EmbeddingPatch> {
        match self {
            EmbeddingChoice::Keep => None,
            EmbeddingChoice::Ollama { model, dimensions } => {
                let model = model.clone().unwrap_or_else(|| {
                    if cfg.ai.embedding.model.trim().is_empty() {
                        "nomic-embed-text".to_string()
                    } else {
                        cfg.ai.embedding.model.trim().to_string()
                    }
                });
                Some(settings::EmbeddingPatch {
                    endpoint: Some(String::new()),
                    model: Some(model),
                    dimensions: Some(dimensions.unwrap_or(cfg.ai.embedding.dimensions.max(1))),
                    // Pre-existing build unblock (WQ-8 worker): the settings
                    // patch grew legacy fields; `None` keeps them untouched,
                    // which is the pre-existing behavior.
                    ..Default::default()
                })
            }
            EmbeddingChoice::Endpoint {
                name,
                model,
                dimensions,
            } => {
                let endpoint = cfg.ai.endpoints.get(name);
                let model = model
                    .clone()
                    .or_else(|| endpoint.map(|value| value.models.embed.trim().to_string()))
                    .filter(|value| !value.is_empty());
                Some(settings::EmbeddingPatch {
                    endpoint: Some(name.clone()),
                    model,
                    dimensions: dimensions.or_else(|| endpoint.and_then(|value| value.dimensions)),
                    // Pre-existing build unblock (WQ-8 worker): same contract
                    // as the Ollama arm above.
                    ..Default::default()
                })
            }
        }
    }
}

/// Non-interactive `--preset` specification: the preset name plus optional
/// `key=value` settings separated by `;`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetSpec {
    pub preset: settings::Preset,
    pub embedding: EmbeddingChoice,
}

impl PresetSpec {
    /// Parses `local-first`, `free-first;embedding=ollama`,
    /// `byok;embedding=endpoint:local-embed;embedding_dimensions=1024`, etc.
    pub fn parse(value: &str) -> Result<Self, WizardError> {
        let mut parts = value.split(';');
        let name = parts.next().unwrap_or_default().trim();
        let preset = settings::Preset::parse(name).ok_or_else(|| {
            WizardError::Other(format!(
                "unknown preset '{name}' (use local-first, free-first, subscription-first, byok or custom)"
            ))
        })?;
        let mut embedding = EmbeddingChoice::Keep;
        let mut model: Option<String> = None;
        let mut dimensions: Option<usize> = None;
        for part in parts {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (key, value) = part.split_once('=').ok_or_else(|| {
                WizardError::Other(format!(
                    "invalid preset setting '{part}' (expected key=value)"
                ))
            })?;
            match key.trim() {
                "embedding" => {
                    embedding = EmbeddingChoice::parse(value).ok_or_else(|| {
                        WizardError::Other(format!(
                            "invalid embedding choice '{value}' (use keep, ollama or endpoint:<name>)"
                        ))
                    })?;
                }
                "embedding_model" => {
                    let value = value.trim();
                    if !value.is_empty() {
                        model = Some(value.to_string());
                    }
                }
                "embedding_dimensions" => {
                    let parsed = value.trim().parse::<usize>().map_err(|_| {
                        WizardError::Other(format!(
                            "invalid embedding_dimensions '{}' (expected a positive integer)",
                            value.trim()
                        ))
                    })?;
                    if parsed == 0 {
                        return Err(WizardError::Other(
                            "embedding_dimensions must be greater than zero".to_string(),
                        ));
                    }
                    dimensions = Some(parsed);
                }
                other => {
                    return Err(WizardError::Other(format!(
                        "unknown preset setting '{other}' (use embedding, embedding_model or embedding_dimensions)"
                    )));
                }
            }
        }
        Ok(PresetSpec {
            preset,
            embedding: embedding.with_overrides(model, dimensions),
        })
    }
}

/// Formats validation errors for a terminal report.
fn format_validation_errors(errors: &[settings::ValidationError]) -> String {
    errors
        .iter()
        .map(|error| format!("{} ({}): {}", error.code, error.field, error.message))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Non-interactive preset entry point (`ibis config fast --preset …`).
pub fn run_preset(name: &str) -> Result<Outcome, WizardError> {
    let spec = PresetSpec::parse(name)?;
    let cfg = try_load_existing().unwrap_or_else(default_config);
    run_preset_with_spec(&spec, cfg)
}

/// [`run_preset`] over a supplied starting config (test seam). Writes the same
/// `ai.endpoints`/`ai.agent_backends`/defaults the interactive presets write,
/// with no prompts.
pub fn run_preset_with_config(
    preset: settings::Preset,
    cfg: Config,
) -> Result<Outcome, WizardError> {
    run_preset_with_spec(
        &PresetSpec {
            preset,
            embedding: EmbeddingChoice::Keep,
        },
        cfg,
    )
}

/// [`run_preset`] with the full non-interactive specification.
pub fn run_preset_with_spec(spec: &PresetSpec, mut cfg: Config) -> Result<Outcome, WizardError> {
    let probe = settings::probe_blocking(&cfg.ai.embedding.url);
    let (mut out, mut diff) =
        settings::apply_preset(&cfg, spec.preset, &probe).map_err(|errors| {
            WizardError::Other(format!(
                "preset {} rejected: {}",
                spec.preset,
                format_validation_errors(&errors)
            ))
        })?;
    if let Some(embedding) = spec.embedding.patch(&out) {
        let patch = settings::ApplyPatch {
            embedding: Some(embedding),
            ..settings::ApplyPatch::default()
        };
        let (applied, embedding_diff) = settings::apply_patch(&out, &patch).map_err(|errors| {
            WizardError::Other(format!(
                "embedding choice rejected: {}",
                format_validation_errors(&errors)
            ))
        })?;
        out = applied;
        diff.extend(embedding_diff);
        if matches!(spec.embedding, EmbeddingChoice::Ollama { .. }) {
            force_ollama_embedding(&mut out);
        }
    }
    cfg = out;
    let path = if cfg.config_path.is_empty() {
        "config.json".to_string()
    } else {
        cfg.config_path.clone()
    };
    let data = serde_json::to_string_pretty(&cfg).map_err(|e| WizardError::Other(e.to_string()))?;
    std::fs::write(&path, data).map_err(WizardError::io)?;
    println!(
        "Applied preset {} to {path} ({} change(s)).",
        spec.preset,
        diff.len()
    );
    for entry in diff {
        println!("  {}: {} -> {}", entry.path, entry.from, entry.to);
    }
    Ok(Outcome::Done)
}

/// Loads config.json from the CWD when present (`tryLoadExisting,
/// ). Invalid JSON is ignored (defaults win, parity).
fn try_load_existing() -> Option<Config> {
    let contents = std::fs::read_to_string("config.json").ok()?;
    let mut cfg: Config = match serde_json::from_str(&contents) {
        Ok(parsed) => parsed,
        Err(_) => return None,
    };
    cfg.config_loaded = true;
    cfg.config_path = std::fs::canonicalize("config.json")
        .map(|c| c.display().to_string())
        .unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|d| d.join("config.json").display().to_string())
                .unwrap_or_else(|_| "config.json".to_string())
        });
    ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);
    Some(cfg)
}

/// `filepath.Base — unlike `settings::base_name`, trailing
/// separators are dropped.
fn filepath_base(p: &str) -> String {
    let norm = p.replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    if trimmed.is_empty() {
        if norm.is_empty() {
            return ".".to_string();
        }
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// The fast setup flow (`runFast). Mutates `cfg` in
/// place; error strings mirror the `fmt.Errorf` returns.
fn run_fast(cfg: &mut Config, prompt: &mut dyn PromptSource) -> Result<(), String> {
    run_fast_with(cfg, prompt, true)
}

/// [`run_fast`] with the topology question optional: `full` asks the six
/// presets later, so it passes `ask_topology=false` and never asks twice.
fn run_fast_with(
    cfg: &mut Config,
    prompt: &mut dyn PromptSource,
    ask_topology: bool,
) -> Result<(), String> {
    println!("\n--- Fast setup ---");
    if ask_topology {
        prompt_topology_quick(cfg, prompt)?;
    }
    prompt_runtime_and_folder(cfg, prompt);
    cfg.port = prompt_port(cfg.port, prompt)?;

    let ollama_url = if cfg.ai.embedding.url.trim().is_empty() {
        "http://127.0.0.1:11434".to_string()
    } else {
        cfg.ai.embedding.url.clone()
    };
    let probe = settings::probe_blocking(&ollama_url);
    let rec = settings::recommend(cfg, &probe);
    println!(
        "\nHardware probe:\n  GPU: {} ({}) VRAM≈{} MiB\n  Ollama reachable: {} library={}\n  Tier: {} → {}\n  {}\n",
        probe.gpu_name,
        probe.gpu_vendor,
        probe.vram_mib,
        probe.ollama_reachable,
        probe.ollama_library,
        probe.tier,
        settings::resolve_local_model(&cfg.ai.reasoning, &probe),
        rec.summary
    );
    if !probe.diagnostic.is_empty() {
        println!(
            "  Note: {} (install/fix ROCm if you expect AMD GPU acceleration)",
            probe.diagnostic
        );
    }

    let detection = settings::detect_environment_blocking(cfg, &probe);
    print_detection(&detection);

    print!(
        "\nSetup preset:\n  1) Local first (Ollama on this PC)\n  2) Free first (opencode free tier)\n  3) Subscription first (Claude Code / Codex)\n  4) Bring your own keys (HTTP providers)\n  5) Custom (answer the prompts)\nChoice (1-5) [5]: "
    );
    let _ = std::io::stdout().flush();
    let preset_choice = prompt.read_line().unwrap_or_default().trim().to_string();
    let preset = match preset_choice.as_str() {
        "1" => settings::Preset::LocalFirst,
        "2" => settings::Preset::FreeFirst,
        "3" => settings::Preset::SubscriptionFirst,
        "4" => settings::Preset::Byok,
        _ => settings::Preset::Custom,
    };
    let mut choices = settings::UserChoices::default();
    if preset != settings::Preset::Custom {
        match settings::apply_preset(cfg, preset, &probe) {
            Ok((out, diff)) => {
                *cfg = out;
                println!(
                    "\n[OK] Preset {} applied ({} change(s)).",
                    preset,
                    diff.len()
                );
            }
            Err(errors) => {
                let text = errors
                    .iter()
                    .map(|error| format!("{} ({}): {}", error.code, error.field, error.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(format!("preset {preset} rejected: {text}"));
            }
        }
    }

    if preset == settings::Preset::Byok {
        // The Byok preset is the one interactive preset: collect the keys the
        // user already has, then let the engine write both the legacy fields
        // and the equivalent endpoints.
        println!("\nBring your own keys (skip any you do not use):");
        choices.gemini_key = prompt_string("Gemini API key", "", prompt);
        choices.openai_key = prompt_string("OpenAI-compatible API key", "", prompt);
        if !choices.openai_key.is_empty() {
            choices.openai_base_url = prompt_string(
                "OpenAI-compatible base URL",
                "https://api.openai.com/v1",
                prompt,
            );
        }
        choices.claude_key = prompt_string("Claude (Anthropic) API key", "", prompt);
        choices.ai_mode = if !choices.gemini_key.is_empty() {
            "gemini".to_string()
        } else if !choices.openai_key.is_empty() {
            "openai_compat".to_string()
        } else if !choices.claude_key.is_empty() {
            "claude".to_string()
        } else {
            "hybrid".to_string()
        };
    }

    if preset == settings::Preset::Custom {
        print!("\nAI mode:\n  1) Hybrid (recommended)\n  2) Local only (Ollama)\n  3) Cloud only (pick keys next)\n  4) Context only (retrieve; IDE agent answers)\nChoice (1-4) [1]: ");
        let _ = std::io::stdout().flush();
        let ai_choice = prompt.read_line().unwrap_or_default().trim().to_string();
        let ai_choice = if ai_choice.is_empty() {
            "1".to_string()
        } else {
            ai_choice
        };
        match ai_choice.as_str() {
            "2" => choices.ai_mode = "ollama".to_string(),
            "3" => choices.ai_mode = "gemini".to_string(),
            "4" => choices.ai_mode = "none".to_string(),
            _ => choices.ai_mode = "hybrid".to_string(),
        }

        if choices.ai_mode != "none" && choices.ai_mode != "ollama" {
            println!("\nCloud API keys (paste into config — skip any you do not use):");
            choices.gemini_key = prompt_string("Gemini API key", "", prompt);
            choices.openai_key = prompt_string("OpenAI-compatible API key", "", prompt);
            if !choices.openai_key.is_empty() {
                choices.openai_base_url = prompt_string(
                    "OpenAI-compatible base URL",
                    "https://api.openai.com/v1",
                    prompt,
                );
            }
            choices.claude_key = prompt_string("Claude (Anthropic) API key", "", prompt);
        }

        if choices.ai_mode == "gemini" {
            choices.ai_mode = if !choices.gemini_key.is_empty() {
                "gemini".to_string()
            } else if !choices.openai_key.is_empty() {
                "openai_compat".to_string()
            } else if !choices.claude_key.is_empty() {
                "claude".to_string()
            } else {
                "hybrid".to_string()
            };
        }

        print!("\nLocal model:\n  1) Automatic for this PC (recommended)\n  2) Always smallest (granite4.1:3b)\n  3) Pick tag\nChoice (1-3) [1]: ");
        let _ = std::io::stdout().flush();
        let lm = prompt.read_line().unwrap_or_default().trim().to_string();
        let lm = if lm.is_empty() { "1".to_string() } else { lm };
        match lm.as_str() {
            "2" => choices.always_smallest_local = true,
            "3" => {
                choices.local_model = prompt_string("Ollama model tag", "", prompt);
            }
            _ => choices.local_model = "auto".to_string(),
        }
    }

    prompt_advanced_endpoint(cfg, prompt);
    prompt_advanced_agent(cfg, prompt);
    prompt_embedding_choice(cfg, prompt);
    prompt_agent_login(cfg, &detection, prompt);

    let use_cloud = prompt_bool(
        "On CPU-only PCs, use the cloud for hard questions",
        true,
        prompt,
    );
    choices.use_cloud_when_no_gpu = Some(use_cloud);
    print!("\nPersonal claims in the git claim store (.ibis/claims/):\n  1) Auto (recommended: db_only on server, stub in personal mode)\n  2) db_only — personal claims never touch the repo\n  3) stub — commit title/kind only, body stays in the DB\n  4) in_repo — full personal claims in the repo (repo access becomes the visibility boundary; leak risk with remotes)\nChoice (1-4) [1]: ");
    let _ = std::io::stdout().flush();
    match prompt.read_line().unwrap_or_default().trim() {
        "2" => choices.memory_git_store_personal_claims = "db_only".to_string(),
        "3" => choices.memory_git_store_personal_claims = "stub".to_string(),
        "4" => choices.memory_git_store_personal_claims = "in_repo".to_string(),
        _ => {}
    }

    cfg.discovery_root = prompt_string("Git discovery root", &cfg.discovery_root, prompt);
    cfg.logs_root = prompt_required("Logs root", &cfg.logs_root, prompt, 3)?;
    choices.discovery_root = cfg.discovery_root.clone();
    choices.logs_root = cfg.logs_root.clone();
    choices.port = cfg.port;
    choices.runtime_mode = cfg.runtime_mode.clone();
    if let Some(project) = cfg.projects.first() {
        choices.working_folder = project.working_repo_path.clone();
    }

    let (out, _) = settings::apply(cfg, &choices);
    *cfg = out;
    let _ = std::fs::create_dir_all(&cfg.discovery_root);
    let _ = std::fs::create_dir_all(&cfg.logs_root);
    Ok(())
}

/// Optional advanced HTTP endpoint editor (covers the leaf fields the presets
/// do not ask about: auth, headers, dimensions, cost/origin, USD rates).
fn prompt_advanced_endpoint(cfg: &mut Config, prompt: &mut dyn PromptSource) {
    if !prompt_bool("Advanced: add or update an HTTP endpoint", false, prompt) {
        return;
    }
    let name = prompt_string("Endpoint name", "", prompt);
    if name.is_empty() {
        println!("  Skipping the advanced endpoint editor.");
        return;
    }
    let kind = prompt_string(
        "Kind (openai_chat/openai_embed/anthropic_messages/gemini/ollama)",
        "openai_chat",
        prompt,
    );
    let base_url = prompt_string("Base URL", "https://api.openai.com/v1", prompt);
    let auth = prompt_string(
        "Auth (none/bearer/header/query; empty = kind default)",
        "",
        prompt,
    );
    let auth_name = if auth == "header" || auth == "query" {
        prompt_string(
            "Auth header/query name",
            if auth == "header" { "x-api-key" } else { "key" },
            prompt,
        )
    } else {
        String::new()
    };
    let api_key = prompt_string(
        "API key (write-only; empty keeps the current key)",
        "",
        prompt,
    );
    let api_key_env = prompt_string("API key environment variable (preferred)", "", prompt);
    let chat_model = prompt_string("Chat model (empty for embed-only)", "", prompt);
    let embed_model = prompt_string("Embedding model (empty for chat-only)", "", prompt);
    let dimensions = if embed_model.is_empty() {
        None
    } else {
        Some(prompt_int("Embedding dimensions", 768, prompt).max(1) as usize)
    };
    let cost = prompt_string("Cost (free/subscription/paid)", "paid", prompt);
    let origin = prompt_string("Origin (local/cloud; empty = from URL)", "", prompt);
    let usd_in = prompt_optional_f64("USD per Mtok in (empty = none)", prompt);
    let usd_out = prompt_optional_f64("USD per Mtok out (empty = none)", prompt);
    let backend = prompt_string("Agent backend (agent kinds only)", "", prompt);
    let headers = prompt_string(
        "Extra headers (Name: value; separate with ';', empty = none)",
        "",
        prompt,
    );
    let mut endpoint = ibis_core::config::EndpointConfig {
        kind,
        base_url,
        auth,
        auth_name,
        api_key_env,
        models: ibis_core::config::EndpointModels {
            chat: chat_model,
            embed: embed_model,
        },
        dimensions,
        cost,
        origin,
        usd_per_mtok_in: usd_in,
        usd_per_mtok_out: usd_out,
        backend,
        ..ibis_core::config::EndpointConfig::default()
    };
    if !api_key.trim().is_empty() {
        endpoint.api_key = ibis_core::config::Redacted::new(api_key.trim().to_string());
    }
    for header in headers.split(';') {
        let header = header.trim();
        if header.is_empty() {
            continue;
        }
        if let Some((name, value)) = header.split_once(':') {
            endpoint.headers.insert(
                name.trim().to_string(),
                ibis_core::config::Redacted::new(value.trim().to_string()),
            );
        }
    }
    let mut upsert = BTreeMap::new();
    upsert.insert(name, endpoint);
    let patch = settings::ApplyPatch {
        endpoints: Some(settings::EndpointsPatch {
            upsert,
            remove: Vec::new(),
        }),
        ..settings::ApplyPatch::default()
    };
    match settings::apply_patch(cfg, &patch) {
        Ok((out, diff)) => {
            *cfg = out;
            println!("[OK] Endpoint saved ({} change(s)).", diff.len());
        }
        Err(errors) => println!(
            "[warn] Endpoint rejected: {}",
            format_validation_errors(&errors)
        ),
    }
}

/// Optional advanced agent-backend editor (permissions, limits, delegation).
fn prompt_advanced_agent(cfg: &mut Config, prompt: &mut dyn PromptSource) {
    if !prompt_bool("Advanced: configure an agent backend", false, prompt) {
        return;
    }
    let key = prompt_string(
        "Agent key (claude/codex/opencode/muse/antigravity/pi)",
        "opencode",
        prompt,
    );
    if key.trim().is_empty() {
        println!("  Skipping the advanced agent editor.");
        return;
    }
    let mut backend = ibis_core::config::AgentBackendConfig::for_key(key.trim());
    backend.enabled = prompt_bool("Enabled", backend.enabled, prompt);
    backend.binary = prompt_string("Binary", &backend.binary, prompt);
    backend.url = prompt_string("Server/harness URL", &backend.url, prompt);
    backend.auto_start = prompt_bool("Auto-start", backend.auto_start, prompt);
    backend.permissions.reasoning = prompt_string(
        "Reasoning permission (deny_all/read_only/ask/allow)",
        &backend.permissions.reasoning,
        prompt,
    );
    backend.permissions.delegation = prompt_string(
        "Delegation permission (deny_all/read_only/ask/allow)",
        &backend.permissions.delegation,
        prompt,
    );
    backend.limits.max_concurrent_sessions =
        prompt_int("Max concurrent sessions", 2, prompt).max(1) as usize;
    backend.limits.timeout_secs = prompt_int("Session timeout (s)", 180, prompt).max(1) as u64;
    backend.delegation.enabled = prompt_bool("Delegation enabled", false, prompt);
    backend.delegation.max_turns = prompt_int("Delegation max turns", 40, prompt).max(1) as u32;
    backend.delegation.timeout_secs =
        prompt_int("Delegation timeout (s)", 3600, prompt).max(1) as u64;
    backend.models.chat = prompt_string("Default chat model", &backend.models.chat, prompt);
    let mut upsert = BTreeMap::new();
    upsert.insert(key.trim().to_string(), backend);
    let patch = settings::ApplyPatch {
        agent_backends: Some(settings::AgentBackendsPatch {
            upsert,
            remove: Vec::new(),
        }),
        ..settings::ApplyPatch::default()
    };
    match settings::apply_patch(cfg, &patch) {
        Ok((out, diff)) => {
            *cfg = out;
            println!("[OK] Agent backend saved ({} change(s)).", diff.len());
        }
        Err(errors) => println!(
            "[warn] Agent backend rejected: {}",
            format_validation_errors(&errors)
        ),
    }
}

/// Optional `f64` prompt: empty or invalid keeps `None`.
fn prompt_optional_f64(prompt: &str, source: &mut dyn PromptSource) -> Option<f64> {
    print!("{prompt} []: ");
    let _ = std::io::stdout().flush();
    let value = source.read_line().unwrap_or_default().trim().to_string();
    if value.is_empty() {
        return None;
    }
    value.parse::<f64>().ok()
}

/// Prints a prompt and returns the trimmed answer (no default bracket).
fn prompt_line(prompt: &str, source: &mut dyn PromptSource) -> String {
    print!("{prompt}: ");
    let _ = std::io::stdout().flush();
    source.read_line().unwrap_or_default().trim().to_string()
}

/// WQ-8 embedding-path choice: legacy Ollama, a registered endpoint, or keep.
fn prompt_embedding_choice(cfg: &mut Config, prompt: &mut dyn PromptSource) {
    let current = if cfg.ai.embedding.endpoint.trim().is_empty() {
        format!(
            "legacy provider {} · model {} · {} dims",
            cfg.ai.embedding.provider, cfg.ai.embedding.model, cfg.ai.embedding.dimensions
        )
    } else {
        format!(
            "endpoint {} · model {} · {} dims",
            cfg.ai.embedding.endpoint, cfg.ai.embedding.model, cfg.ai.embedding.dimensions
        )
    };
    print!(
        "\nEmbeddings (vectors for semantic search):\n  current: {current}\n  1) Ollama on this PC (legacy provider, recommended)\n  2) A registered embedding endpoint\n  3) Keep current\nChoice (1-3) [3]: "
    );
    let _ = std::io::stdout().flush();
    match prompt.read_line().unwrap_or_default().trim() {
        "1" => {
            let model = prompt_string(
                "Embedding model",
                if cfg.ai.embedding.model.trim().is_empty() {
                    "nomic-embed-text"
                } else {
                    &cfg.ai.embedding.model
                },
                prompt,
            );
            let dimensions = prompt_int(
                "Embedding dimensions",
                cfg.ai.embedding.dimensions.max(1) as i64,
                prompt,
            )
            .max(1) as usize;
            apply_embedding_choice(
                cfg,
                EmbeddingChoice::Ollama {
                    model: Some(model),
                    dimensions: Some(dimensions),
                },
            );
        }
        "2" => {
            let candidates: Vec<(String, String)> = cfg
                .ai
                .endpoints
                .iter()
                .filter(|(_, endpoint)| endpoint.kind().is_some_and(|kind| kind.supports_embed()))
                .map(|(name, endpoint)| {
                    (
                        name.clone(),
                        format!(
                            "{} · model {} · {} dims",
                            endpoint.kind,
                            if endpoint.models.embed.is_empty() {
                                "(none)"
                            } else {
                                &endpoint.models.embed
                            },
                            endpoint.dimensions.unwrap_or(cfg.ai.embedding.dimensions)
                        ),
                    )
                })
                .collect();
            if candidates.is_empty() {
                println!(
                    "  No embedding endpoint is configured yet. Add one in Settings → Providers, then re-run this wizard."
                );
                return;
            }
            println!("\nRegistered embedding endpoints:");
            for (index, (name, detail)) in candidates.iter().enumerate() {
                println!("  {}) {name} ({detail})", index + 1);
            }
            let choice = prompt_string("Endpoint number or name", "", prompt);
            if choice.is_empty() {
                println!("  Keeping current embeddings.");
                return;
            }
            let name = if let Ok(index) = choice.parse::<usize>() {
                match candidates.get(index.saturating_sub(1)) {
                    Some((name, _)) => name.clone(),
                    None => {
                        println!("  Unknown endpoint number; keeping current embeddings.");
                        return;
                    }
                }
            } else if cfg.ai.endpoints.contains_key(&choice) {
                choice
            } else {
                println!("  Unknown endpoint '{choice}'; keeping current embeddings.");
                return;
            };
            let endpoint = &cfg.ai.endpoints[&name];
            let default_model = if endpoint.models.embed.trim().is_empty() {
                cfg.ai.embedding.model.clone()
            } else {
                endpoint.models.embed.clone()
            };
            let model = prompt_string("Embedding model", &default_model, prompt);
            let default_dimensions = endpoint
                .dimensions
                .unwrap_or(cfg.ai.embedding.dimensions.max(1));
            let dimensions = prompt_int(
                "Embedding dimensions",
                default_dimensions.max(1) as i64,
                prompt,
            )
            .max(1) as usize;
            apply_embedding_choice(
                cfg,
                EmbeddingChoice::Endpoint {
                    name,
                    model: Some(model),
                    dimensions: Some(dimensions),
                },
            );
        }
        _ => println!("  Keeping current embeddings."),
    }
}

/// Switches the legacy embedding path to Ollama, keeping a custom Ollama URL
/// only when the provider was already Ollama.
fn force_ollama_embedding(cfg: &mut Config) {
    let was_ollama = cfg.ai.embedding.provider.eq_ignore_ascii_case("ollama");
    cfg.ai.embedding.provider = "ollama".to_string();
    if !was_ollama || cfg.ai.embedding.url.trim().is_empty() {
        cfg.ai.embedding.url = "http://127.0.0.1:11434".to_string();
    }
}

/// Applies one embedding choice through the engine patch.
fn apply_embedding_choice(cfg: &mut Config, choice: EmbeddingChoice) {
    let ollama = matches!(choice, EmbeddingChoice::Ollama { .. });
    let Some(embedding) = choice.patch(cfg) else {
        return;
    };
    let patch = settings::ApplyPatch {
        embedding: Some(embedding),
        ..settings::ApplyPatch::default()
    };
    match settings::apply_patch(cfg, &patch) {
        Ok((mut out, diff)) => {
            if ollama {
                force_ollama_embedding(&mut out);
            }
            *cfg = out;
            println!("[OK] Embeddings updated ({} change(s)).", diff.len());
            for entry in diff {
                println!("  {}: {} -> {}", entry.path, entry.from, entry.to);
            }
        }
        Err(errors) => println!(
            "[warn] Embedding choice rejected: {}",
            format_validation_errors(&errors)
        ),
    }
}

/// Optional agent login with skip (WQ-8 onboarding). Never fails the wizard:
/// an unavailable login prints an actionable warning and continues.
fn prompt_agent_login(
    cfg: &Config,
    detection: &settings::EnvironmentDetection,
    prompt: &mut dyn PromptSource,
) {
    let candidates: Vec<(String, String)> = detection
        .agents
        .iter()
        .filter(|(_, agent)| agent.found)
        .map(|(key, agent)| (key.clone(), agent.version.clone()))
        .collect();
    if candidates.is_empty() {
        println!(
            "\nAgent login: no agent CLI detected; skipping (install one later and use Settings → Agents)."
        );
        return;
    }
    println!("\nAgent login (optional — subscriptions and free tiers):");
    println!("  0) Skip");
    for (index, (key, version)) in candidates.iter().enumerate() {
        println!("  {}) {key} {version}", index + 1);
    }
    let choice = prompt_string("Sign in to an agent now? (number)", "0", prompt);
    let index = match choice.parse::<usize>() {
        Ok(index) if index >= 1 && index <= candidates.len() => index,
        _ => {
            println!("  Skipping agent login.");
            return;
        }
    };
    let key = &candidates[index - 1].0;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            println!("  [warn] Login runtime unavailable: {err}");
            return;
        }
    };
    let registry = AgentRegistry::from_settings(&settings::agent_settings_map(&cfg.ai));
    let Some(backend) = registry.backend(key) else {
        println!("  [warn] Unknown agent backend '{key}'.");
        return;
    };
    let flow = match runtime.block_on(backend.login_start()) {
        Ok(flow) => flow,
        Err(err) => {
            println!("  [warn] Login is not available for {key}: {err}");
            runtime.block_on(registry.shutdown());
            return;
        }
    };
    if !flow.url.is_empty() {
        println!("  Open: {}", flow.url);
    }
    if !flow.code.is_empty() {
        println!("  Code: {}", flow.code);
    }
    if !flow.message.is_empty() {
        println!("  {}", flow.message);
    }
    if flow.code_required {
        let code = prompt_string("Paste the code (empty cancels)", "", prompt);
        if code.is_empty() {
            let _ = runtime.block_on(backend.login_cancel(&flow.id));
            println!("  Login cancelled.");
            runtime.block_on(registry.shutdown());
            return;
        }
        match runtime.block_on(backend.login_complete(&flow.id, &code)) {
            Ok(completed) if completed.status.is_terminal() => {
                println!(
                    "  [OK] Login status: {}",
                    login_status_label(completed.status)
                );
            }
            Ok(completed) => println!(
                "  Login status: {} — finish it in Settings → Agents.",
                login_status_label(completed.status)
            ),
            Err(err) => println!("  [warn] Login failed: {err}"),
        }
        runtime.block_on(registry.shutdown());
        return;
    }
    let answer = prompt_line(
        "Press Enter once the browser confirms (or type 'skip')",
        prompt,
    );
    if answer.eq_ignore_ascii_case("skip") {
        let _ = runtime.block_on(backend.login_cancel(&flow.id));
        println!("  Login cancelled.");
        runtime.block_on(registry.shutdown());
        return;
    }
    // Bounded poll: device/browser flows usually complete in a few seconds.
    let mut status = flow.status;
    for _ in 0..15 {
        if status.is_terminal() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        match runtime.block_on(backend.login_status(&flow.id)) {
            Ok(current) => status = current.status,
            Err(err) => {
                println!("  [warn] Login status unavailable: {err}");
                break;
            }
        }
    }
    if status.is_terminal() {
        println!("  [OK] Login status: {}", login_status_label(status));
    } else {
        println!(
            "  Login still pending ({}); finish or cancel it in Settings → Agents.",
            login_status_label(status)
        );
    }
    runtime.block_on(registry.shutdown());
}

/// Stable terminal label for a login state.
fn login_status_label(status: ibis_agents::LoginStatus) -> &'static str {
    match status {
        ibis_agents::LoginStatus::Pending => "pending",
        ibis_agents::LoginStatus::AwaitingCode => "awaiting_code",
        ibis_agents::LoginStatus::Complete => "complete",
        ibis_agents::LoginStatus::Failed => "failed",
        ibis_agents::LoginStatus::Cancelled => "cancelled",
    }
}

/// The full setup additions (`runFull).
fn run_full(cfg: &mut Config, prompt: &mut dyn PromptSource) -> Result<(), String> {
    // WQ-10 T1.3: `full` asks the six topology presets, so the fast section
    // skips the two-way question.
    run_fast_with(cfg, prompt, false)?;
    println!("\n--- Full setup (additional) ---");
    prompt_topology(cfg, prompt)?;

    println!("\n[Embeddings]");
    cfg.ai.embedding.provider = prompt_string(
        "Embedding provider (ollama/gemini)",
        &cfg.ai.embedding.provider,
        prompt,
    );
    if cfg.ai.embedding.provider == "ollama" {
        cfg.ai.embedding.url = prompt_string("Ollama URL", &cfg.ai.embedding.url, prompt);
        cfg.ai.embedding.model = prompt_string("Embedding model", &cfg.ai.embedding.model, prompt);
        cfg.ai.embedding.auto_start =
            prompt_bool("Auto-start Ollama", cfg.ai.embedding.auto_start, prompt);
        cfg.ai.embedding.auto_update =
            prompt_bool("Auto-pull models", cfg.ai.embedding.auto_update, prompt);
    }

    println!("\n[Cloud advanced]");
    if !cfg.ai.reasoning.clouds.openai_compat.api_key.is_empty()
        || prompt_bool(
            "Configure OpenAI-compatible model/URL further",
            false,
            prompt,
        )
    {
        cfg.ai.reasoning.clouds.openai_compat.base_url = prompt_string(
            "OpenAI-compat base URL",
            &cfg.ai.reasoning.clouds.openai_compat.base_url,
            prompt,
        );
        cfg.ai.reasoning.clouds.openai_compat.model = prompt_string(
            "OpenAI-compat model",
            &cfg.ai.reasoning.clouds.openai_compat.model,
            prompt,
        );
    }
    if !cfg.ai.reasoning.clouds.claude.api_key.is_empty() {
        cfg.ai.reasoning.clouds.claude.model = prompt_string(
            "Claude model",
            &cfg.ai.reasoning.clouds.claude.model,
            prompt,
        );
    }
    cfg.ai.reasoning.routing.local_timeout_ms = prompt_int(
        "Local LLM timeout (ms)",
        cfg.ai.reasoning.routing.local_timeout_ms,
        prompt,
    );

    println!("\n[SMTP]");
    cfg.smtp.enabled = prompt_bool("Enable SMTP alerts", cfg.smtp.enabled, prompt);
    if cfg.smtp.enabled {
        cfg.smtp.host = prompt_string("SMTP host", &cfg.smtp.host, prompt);
        cfg.smtp.port = prompt_int("SMTP port", cfg.smtp.port, prompt);
        cfg.smtp.user = prompt_string("SMTP user", &cfg.smtp.user, prompt);
        cfg.smtp.password = prompt_string("SMTP password", &cfg.smtp.password, prompt);
        cfg.smtp.from = prompt_string("From", &cfg.smtp.from, prompt);
        cfg.smtp.to = prompt_string("To", &cfg.smtp.to, prompt);
    }

    println!("\n[Ticketing]");
    if prompt_bool("Configure Redmine", false, prompt) {
        let redmine_url = prompt_string("Redmine URL", "http://redmine.local", prompt);
        let redmine_key = prompt_string("Redmine API key", "", prompt);
        cfg.redmine_url = redmine_url.clone();
        cfg.redmine_key = redmine_key.clone();
        // Same shape the original wizard wrote ; the porting
        // pack carries ticketing_config.example.json with this layout.
        let ticketing_config = serde_json::json!({
            "default_provider": "redmine",
            "project_provider_map": { "*": "redmine" },
            "providers": {
                "redmine": { "base_url": redmine_url, "api_key": redmine_key }
            },
            "pr": { "default_target_branch": "master" }
        });
        std::fs::create_dir_all("config").map_err(|e| e.to_string())?;
        let data = serde_json::to_string_pretty(&ticketing_config).map_err(|e| e.to_string())?;
        std::fs::write(Path::new("config").join("ticketing_config.json"), data)
            .map_err(|e| e.to_string())?;
    }

    ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);
    Ok(())
}

/// Prints a masked non-interactive AI config summary (`ShowAISummary,
/// ).
pub fn show_ai_summary(cfg: &Config) {
    print!("{}", ai_summary_string(cfg));
}

/// [`show_ai_summary`] as a string (test seam; the original function only printed).
pub fn ai_summary_string(cfg: &Config) -> String {
    let mut out = String::new();
    let mut cfg = cfg.clone();
    ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);
    let probe = settings::probe_blocking(&cfg.ai.embedding.url);
    let resolved = settings::resolve_local_model(&cfg.ai.reasoning, &probe);
    let _ = writeln!(out, "runtime_mode={} port={}", cfg.runtime_mode, cfg.port);
    let _ = writeln!(
        out,
        "reasoning.provider={} model={} resolved_local={}",
        cfg.ai.reasoning.provider, cfg.ai.reasoning.model, resolved
    );
    let _ = writeln!(
        out,
        "probe tier={} vram_mib={} cpu_only={}",
        probe.tier, probe.vram_mib, probe.cpu_only
    );
    let _ = writeln!(
        out,
        "cloud_primary={} use_cloud_when_no_gpu={}",
        cfg.ai.reasoning.resolve_cloud_primary(),
        cfg.ai.reasoning.routing.use_cloud_when_no_gpu
    );
    let _ = writeln!(
        out,
        "gemini_keys={} openai={} claude={}",
        cfg.ai.reasoning.gemini_keys_effective().len(),
        settings::mask_secret(&cfg.ai.reasoning.clouds.openai_compat.api_key),
        settings::mask_secret(&cfg.ai.reasoning.clouds.claude.api_key)
    );
    if cfg.port > 0 {
        let _ = writeln!(out, "settings_ui={}/settings", cfg.public_base_url());
    }
    out
}

/// Prints the recommend output as JSON to stdout (
/// `PrintRecommendationsJSON`).
pub fn print_recommendations_json(cfg: &Config) -> Result<(), WizardError> {
    let cfg = cfg.clone();
    let probe = settings::probe_blocking(&cfg.ai.embedding.url);
    let rec = settings::recommend(&cfg, &probe);
    let data = serde_json::to_string_pretty(&rec).map_err(|e| WizardError::Other(e.to_string()))?;
    println!("{data}");
    Ok(())
}

/// Dispatches the `config` subcommand ( ; unknown
/// subcommands fell through to fast — handled by the wave-4 binary).
pub fn run_command(command: ConfigCommand) -> Result<Outcome, WizardError> {
    match command {
        ConfigCommand::Full => run_mode(Mode::Full),
        ConfigCommand::Show => {
            show_ai_summary(&ibis_core::config::new_default_config());
            Ok(Outcome::Done)
        }
        ConfigCommand::Recommend => {
            print_recommendations_json(&ibis_core::config::new_default_config())?;
            Ok(Outcome::Done)
        }
        ConfigCommand::Fast {
            preset,
            non_interactive,
            embedding,
        }
        | ConfigCommand::Ai {
            preset,
            non_interactive,
            embedding,
        } => {
            if non_interactive && preset.is_none() {
                return Err(WizardError::Other(
                    "--non-interactive requires --preset <name>".to_string(),
                ));
            }
            match preset {
                Some(name) => {
                    let mut spec = PresetSpec::parse(&name)?;
                    if let Some(embedding) = embedding {
                        spec.embedding =
                            EmbeddingChoice::parse(&embedding).ok_or_else(|| {
                                WizardError::Other(format!(
                                    "invalid embedding choice '{embedding}' (use keep, ollama or endpoint:<name>)"
                                ))
                            })?;
                    }
                    let cfg = try_load_existing().unwrap_or_else(default_config);
                    run_preset_with_spec(&spec, cfg)
                }
                None => {
                    if embedding.is_some() {
                        return Err(WizardError::Other(
                            "--embedding requires --preset <name>".to_string(),
                        ));
                    }
                    run_mode(Mode::Fast)
                }
            }
        }
    }
}

/// Runtime mode + working folder prompts (`promptRuntimeAndFolder,
/// ).
fn prompt_runtime_and_folder(cfg: &mut Config, prompt: &mut dyn PromptSource) {
    let mode = if cfg.runtime_mode.is_empty() {
        "personal".to_string()
    } else {
        cfg.runtime_mode.clone()
    };
    cfg.runtime_mode = prompt_string("Runtime mode (personal/server/plugin)", &mode, prompt);
    if !ibis_core::config::is_live_runtime(&cfg.runtime_mode) {
        return;
    }
    let cwd = std::env::current_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    let folder = prompt_string("Local working folder", &cwd, prompt);
    if folder.trim().is_empty() {
        return;
    }
    cfg.projects = vec![ProjectConfig {
        name: filepath_base(&folder),
        working_repo_path: folder,
        ..Default::default()
    }];
}

/// `promptString
fn prompt_string(prompt: &str, default_value: &str, source: &mut dyn PromptSource) -> String {
    print!("{prompt} [{default_value}]: ");
    let _ = std::io::stdout().flush();
    let val = source.read_line().unwrap_or_default().trim().to_string();
    if val.is_empty() {
        return default_value.to_string();
    }
    val
}

/// `promptInt
fn prompt_int(prompt: &str, default_value: i64, source: &mut dyn PromptSource) -> i64 {
    print!("{prompt} [{default_value}]: ");
    let _ = std::io::stdout().flush();
    let val = source.read_line().unwrap_or_default().trim().to_string();
    if val.is_empty() {
        return default_value;
    }
    match val.parse::<i64>() {
        Ok(n) => n,
        Err(_) => {
            println!("Invalid number, using default {default_value}");
            default_value
        }
    }
}

/// `promptInt` that refuses a port outside `1..=65535` (three attempts, then
/// the caller aborts before the write).
fn prompt_port(current: i64, source: &mut dyn PromptSource) -> Result<i64, String> {
    for _ in 0..3 {
        let value = prompt_int("Server port", current, source);
        if (1..=65535).contains(&value) {
            return Ok(value);
        }
        println!("  [warn] Server port must be between 1 and 65535.");
    }
    Err("server port must be between 1 and 65535".to_string())
}

/// `promptString` that refuses an empty answer (up to `attempts`); the current
/// value is the default. `Err` when both stay empty (the caller aborts).
fn prompt_required(
    prompt: &str,
    current: &str,
    source: &mut dyn PromptSource,
    attempts: usize,
) -> Result<String, String> {
    for _ in 0..attempts {
        let value = prompt_string(prompt, current, source);
        if !value.trim().is_empty() {
            return Ok(value);
        }
        println!("  [warn] {prompt} cannot be empty.");
    }
    Err(format!("{prompt} is required"))
}

/// `promptBool minus the Italian `s`/`si` aliases
/// (K-12); any non-affirmative answer is false.
fn prompt_bool(prompt: &str, default_value: bool, source: &mut dyn PromptSource) -> bool {
    let def_str = if default_value { "Y" } else { "N" };
    print!("{prompt} (Y/N) [{def_str}]: ");
    let _ = std::io::stdout().flush();
    let val = source
        .read_line()
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        .to_string();
    if val.is_empty() {
        return default_value;
    }
    val == "y" || val == "yes"
}

// ---------------------------------------------------------------------------
// WQ-10 T1.3 - topology presets (spec §3.2, §3.6)
// ---------------------------------------------------------------------------

/// The six wizard topologies (spec §3.6), named in product language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyPreset {
    /// One PC, private database, every surface and duty.
    Personal,
    /// Team client: connects to the shared database, answers queries.
    TeamMember,
    /// Team background machine: duties only.
    TeamWorker,
    /// Team log collector (WQ-11 hand-off).
    TeamIngest,
    /// Team node that hosts the database and does everything.
    TeamAll,
    /// Team peer that takes work according to its capabilities.
    TeamAuto,
}

impl TopologyPreset {
    /// Every preset, in menu order.
    pub const ALL: [TopologyPreset; 6] = [
        TopologyPreset::Personal,
        TopologyPreset::TeamMember,
        TopologyPreset::TeamWorker,
        TopologyPreset::TeamIngest,
        TopologyPreset::TeamAll,
        TopologyPreset::TeamAuto,
    ];

    /// Product label (menu + summary).
    pub fn label(self) -> &'static str {
        match self {
            TopologyPreset::Personal => "Personal",
            TopologyPreset::TeamMember => "Team member",
            TopologyPreset::TeamWorker => "Team worker",
            TopologyPreset::TeamIngest => "Team ingest",
            TopologyPreset::TeamAll => "Team all",
            TopologyPreset::TeamAuto => "Team auto",
        }
    }

    /// One line, no internal vocabulary (H4).
    pub fn description(self) -> &'static str {
        match self {
            TopologyPreset::Personal => "this PC only, private database, every feature on",
            TopologyPreset::TeamMember => "connects to the team database and answers queries",
            TopologyPreset::TeamWorker => "runs background jobs for the team, no query surface",
            TopologyPreset::TeamIngest => "receives and stores logs for the team",
            TopologyPreset::TeamAll => "hosts the team database and does everything",
            TopologyPreset::TeamAuto => "takes team work according to this machine's capabilities",
        }
    }

    /// Stable snake-case key (`personal`, `team-member`, ...).
    pub fn key(self) -> &'static str {
        match self {
            TopologyPreset::Personal => "personal",
            TopologyPreset::TeamMember => "team-member",
            TopologyPreset::TeamWorker => "team-worker",
            TopologyPreset::TeamIngest => "team-ingest",
            TopologyPreset::TeamAll => "team-all",
            TopologyPreset::TeamAuto => "team-auto",
        }
    }

    /// 1-based menu position.
    pub fn menu_index(self) -> usize {
        Self::ALL
            .iter()
            .position(|preset| *preset == self)
            .unwrap_or(0)
            + 1
    }

    /// Parses a menu index (`1`..`6`) or a preset name. Names accept `-`, `_`
    /// and spaces, plus the short aliases (`member`, `worker`, `ingest`,
    /// `auto`, `team`).
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if let Ok(index) = value.parse::<usize>() {
            return index.checked_sub(1).and_then(|i| Self::ALL.get(i).copied());
        }
        let key = value.to_ascii_lowercase().replace(['_', ' '], "-");
        let key = match key.as_str() {
            "team" | "team-all" => "team-all",
            "member" => "team-member",
            "worker" => "team-worker",
            "ingest" => "team-ingest",
            "auto" => "team-auto",
            other => other,
        };
        Self::ALL.into_iter().find(|preset| preset.key() == key)
    }

    /// Recognizes a config written by [`TopologyPlan::apply`]; `None` when the
    /// keys do not match a preset (a hand-edited mix).
    pub fn detect(cfg: &Config) -> Option<Self> {
        let (mode, _) = cfg.db.resolve_mode();
        let (role, _) = cfg.runtime.resolve_role();
        let (duties, _) = cfg.runtime.worker.resolve_duties();
        let (capabilities, _) = cfg.runtime.auto.resolve_capabilities();
        let all_duties = duties == default_runtime_duties();
        let no_duties = duties.is_empty();
        let leases = cfg.runtime.leases.enabled;
        let plain_auto = capabilities.is_empty()
            && !cfg.runtime.auto.allow_heavy
            && cfg.runtime.auto.affinity.repos.is_empty();
        match (mode, role) {
            (DbMode::Embedded, RuntimeRole::All) if !leases && all_duties && plain_auto => {
                Some(TopologyPreset::Personal)
            }
            (DbMode::Remote, RuntimeRole::Mcp) if leases && no_duties => {
                Some(TopologyPreset::TeamMember)
            }
            (DbMode::Remote, RuntimeRole::Worker) if leases && all_duties => {
                Some(TopologyPreset::TeamWorker)
            }
            (DbMode::Remote, RuntimeRole::Ingest) if leases && no_duties => {
                Some(TopologyPreset::TeamIngest)
            }
            (DbMode::Remote, RuntimeRole::All) if leases && all_duties => {
                Some(TopologyPreset::TeamAll)
            }
            (DbMode::Remote, RuntimeRole::Auto) if leases => Some(TopologyPreset::TeamAuto),
            _ => None,
        }
    }
}

/// The config keys one topology writes (spec §3.6 mapping). The wizard builds
/// a plan from the preset, lets the answers override the per-machine fields
/// (`allow_heavy`, `affinity_repos`, `capabilities`) and applies it in one go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyPlan {
    pub preset: TopologyPreset,
    pub db_mode: &'static str,
    pub db_required: bool,
    pub role: &'static str,
    pub duties: Vec<String>,
    pub capabilities: Vec<String>,
    pub allow_heavy: bool,
    pub affinity_repos: Vec<String>,
    pub leases_enabled: bool,
    pub schema_owner: bool,
}

impl TopologyPlan {
    /// The stock plan for a preset, before the per-machine answers.
    ///
    /// Every team preset turns the coordination on and lets any team node
    /// prepare the schema at boot (spec §3.4: `schema` has no fixed owner);
    /// `schema_owner=false` stays available as the rollback knob.
    pub fn for_preset(preset: TopologyPreset) -> Self {
        let all_duties = default_runtime_duties();
        match preset {
            TopologyPreset::Personal => TopologyPlan {
                preset,
                db_mode: DB_MODE_EMBEDDED,
                db_required: false,
                role: RUNTIME_ROLE_ALL,
                duties: all_duties,
                capabilities: Vec::new(),
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: false,
                schema_owner: false,
            },
            TopologyPreset::TeamMember => TopologyPlan {
                preset,
                db_mode: DB_MODE_REMOTE,
                db_required: true,
                role: RUNTIME_ROLE_MCP,
                duties: Vec::new(),
                capabilities: Vec::new(),
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: true,
                schema_owner: true,
            },
            TopologyPreset::TeamWorker => TopologyPlan {
                preset,
                db_mode: DB_MODE_REMOTE,
                db_required: true,
                role: RUNTIME_ROLE_WORKER,
                duties: all_duties,
                capabilities: Vec::new(),
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: true,
                schema_owner: true,
            },
            TopologyPreset::TeamIngest => TopologyPlan {
                preset,
                db_mode: DB_MODE_REMOTE,
                db_required: true,
                role: RUNTIME_ROLE_INGEST,
                duties: Vec::new(),
                capabilities: Vec::new(),
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: true,
                schema_owner: true,
            },
            TopologyPreset::TeamAll => TopologyPlan {
                preset,
                db_mode: DB_MODE_REMOTE,
                db_required: true,
                role: RUNTIME_ROLE_ALL,
                duties: all_duties,
                capabilities: Vec::new(),
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: true,
                schema_owner: true,
            },
            TopologyPreset::TeamAuto => TopologyPlan {
                preset,
                db_mode: DB_MODE_REMOTE,
                db_required: true,
                role: RUNTIME_ROLE_AUTO,
                duties: all_duties,
                capabilities: vec!["mcp".to_string(), "worker".to_string()],
                allow_heavy: false,
                affinity_repos: Vec::new(),
                leases_enabled: true,
                schema_owner: true,
            },
        }
    }

    /// Writes the plan into the config. Only the topology keys change;
    /// credentials, ports, AI and the rest of the file stay untouched.
    pub fn apply(&self, cfg: &mut Config) {
        cfg.db.mode = self.db_mode.to_string();
        cfg.db.required = self.db_required;
        cfg.runtime.role = self.role.to_string();
        cfg.runtime.worker.duties = self.duties.clone();
        cfg.runtime.auto.capabilities = self.capabilities.clone();
        cfg.runtime.auto.allow_heavy = self.allow_heavy;
        cfg.runtime.auto.affinity.repos = self.affinity_repos.clone();
        cfg.runtime.leases.enabled = self.leases_enabled;
        cfg.runtime.leases.schema_owner = self.schema_owner;
    }
}

/// Splits a comma-separated answer, dropping empty entries.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// Fast flow: the single "Personal or Team?" question (spec §3.6).
fn prompt_topology_quick(cfg: &mut Config, prompt: &mut dyn PromptSource) -> Result<(), String> {
    print!(
        "\nHow will Ibis run?\n  1) Personal — this PC only, private database\n  2) Team — shared database, several machines\nChoice (1/2) [1]: "
    );
    let _ = std::io::stdout().flush();
    let choice = prompt.read_line().unwrap_or_default().trim().to_string();
    if choice == "2" {
        prompt_remote_database(cfg, prompt)?;
        let hosts = prompt_bool("Does this machine host the shared database", false, prompt);
        let mut plan = TopologyPlan::for_preset(TopologyPreset::TeamAll);
        if !hosts {
            plan.preset = TopologyPreset::TeamMember;
            plan.role = RUNTIME_ROLE_MCP;
            plan.duties = Vec::new();
        }
        plan.apply(cfg);
        println!("  [ok] Topology: {}.", plan.preset.label());
    } else {
        TopologyPlan::for_preset(TopologyPreset::Personal).apply(cfg);
    }
    Ok(())
}

/// Shared-database questions (URL, namespace, database, user, password).
/// Namespace and database are required; the password is never echoed back in
/// the summary.
fn prompt_remote_database(cfg: &mut Config, prompt: &mut dyn PromptSource) -> Result<(), String> {
    println!("\nShared database (SurrealDB):");
    let url = prompt_string("Database URL", &cfg.db_url, prompt);
    if url.trim().is_empty() {
        return Err("database URL is required for a team setup".to_string());
    }
    cfg.db_url = url;
    cfg.db_namespace = prompt_required("Namespace", &cfg.db_namespace, prompt, 3)?;
    cfg.db_database = prompt_required("Database name", &cfg.db_database, prompt, 3)?;
    cfg.db_user = prompt_string("User", &cfg.db_user, prompt);
    cfg.db_password = prompt_string("Password", &cfg.db_password, prompt);
    Ok(())
}

/// Full flow: the six presets (spec §3.6), with the per-machine answers.
fn prompt_topology(cfg: &mut Config, prompt: &mut dyn PromptSource) -> Result<(), String> {
    println!("\n[Topology]");
    println!("How will this machine take part?");
    for (index, preset) in TopologyPreset::ALL.iter().enumerate() {
        println!(
            "  {}) {} — {}",
            index + 1,
            preset.label(),
            preset.description()
        );
    }
    let current = TopologyPreset::detect(cfg);
    let default = current.map(TopologyPreset::menu_index).unwrap_or(1) as i64;
    let choice = prompt_int("Choice", default, prompt);
    let preset = usize::try_from(choice)
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| TopologyPreset::ALL.get(index).copied())
        .unwrap_or(TopologyPreset::Personal);
    let mut plan = TopologyPlan::for_preset(preset);

    if plan.db_mode == DB_MODE_REMOTE {
        prompt_remote_database(cfg, prompt)?;
    } else {
        cfg.db_data_path = prompt_string("DB data path", &cfg.db_data_path, prompt);
        cfg.db_auto_update = prompt_bool("Auto-update SurrealDB", cfg.db_auto_update, prompt);
    }

    if matches!(
        preset,
        TopologyPreset::TeamWorker | TopologyPreset::TeamAll | TopologyPreset::TeamAuto
    ) {
        let current = cfg.runtime.auto.affinity.repos.join(",");
        let answer = prompt_string(
            "Repos this machine prefers (comma-separated, empty = any)",
            &current,
            prompt,
        );
        plan.affinity_repos = split_list(&answer);
    }
    if preset == TopologyPreset::TeamAuto {
        let answer = prompt_string(
            "Capabilities (mcp,worker,ingest)",
            &plan.capabilities.join(","),
            prompt,
        );
        plan.capabilities = split_list(&answer);
        plan.allow_heavy = prompt_bool(
            "Allow heavy background work (embeddings, indexing)",
            plan.allow_heavy,
            prompt,
        );
    }

    plan.apply(cfg);
    println!("  [ok] Topology: {}.", preset.label());
    Ok(())
}

/// A remote database endpoint (host/port only; never credentials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbEndpoint {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

/// Parses `ws://host:port/rpc`, `wss://…`, `http(s)://…` or `host:port`.
/// A missing port means 8000 (SurrealDB default); `None` when the host is
/// empty or the port is not a number.
pub fn parse_db_endpoint(url: &str) -> Option<DbEndpoint> {
    let trimmed = url.trim();
    let (tls, rest) = if let Some(rest) = trimmed
        .strip_prefix("wss://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        (true, rest)
    } else if let Some(rest) = trimmed
        .strip_prefix("ws://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        (false, rest)
    } else {
        (false, trimmed)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // Drop `user:password@` if a URL carries credentials.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, tail) = inner.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None => 8000,
        };
        (host.to_string(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host.to_string(), port.parse().ok()?)
    } else {
        (authority.to_string(), 8000)
    };
    if host.is_empty() {
        return None;
    }
    Some(DbEndpoint { host, port, tls })
}

/// Result of the best-effort shared-database check (spec §3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbProbeOutcome {
    /// Connected; `schema_version` is `None` on a store without a schema yet.
    Reachable { schema_version: Option<i64> },
    /// Connected, but the schema record could not be read.
    ReachableUnverified { reason: String },
    /// Nothing answered at the endpoint.
    Unreachable { reason: String },
}

/// Best-effort database probe. Injected so tests never open a socket.
pub trait DbProbe {
    fn probe(
        &self,
        endpoint: &DbEndpoint,
        namespace: &str,
        database: &str,
        user: &str,
        password: &str,
    ) -> DbProbeOutcome;
}

/// Production probe: TCP reachability, then one `migration:current` read over
/// the SurrealDB HTTP `/sql` endpoint. Bounded timeouts; every failure is a
/// warning for the caller, never an abort by itself.
pub struct TcpDbProbe;

const DB_PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(700);
const DB_PROBE_IO_TIMEOUT: Duration = Duration::from_millis(1500);
const DB_PROBE_MAX_RESPONSE: usize = 64 * 1024;

impl DbProbe for TcpDbProbe {
    fn probe(
        &self,
        endpoint: &DbEndpoint,
        namespace: &str,
        database: &str,
        user: &str,
        password: &str,
    ) -> DbProbeOutcome {
        if let Err(reason) = open_tcp(endpoint) {
            return DbProbeOutcome::Unreachable { reason };
        }
        if endpoint.tls {
            return DbProbeOutcome::ReachableUnverified {
                reason: "TLS endpoint, only the connection was checked".to_string(),
            };
        }
        match read_schema_version(endpoint, namespace, database, user, password) {
            Ok(schema_version) => DbProbeOutcome::Reachable { schema_version },
            Err(reason) => DbProbeOutcome::ReachableUnverified { reason },
        }
    }
}

/// Opens a bounded TCP connection to the endpoint.
fn open_tcp(endpoint: &DbEndpoint) -> Result<TcpStream, String> {
    let addrs = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|err| err.to_string())?;
    let mut last = format!("no address for {}:{}", endpoint.host, endpoint.port);
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, DB_PROBE_CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(DB_PROBE_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(DB_PROBE_IO_TIMEOUT));
                return Ok(stream);
            }
            Err(err) => last = err.to_string(),
        }
    }
    Err(last)
}

/// Reads `migration:current` over the SurrealDB HTTP `/sql` endpoint.
fn read_schema_version(
    endpoint: &DbEndpoint,
    namespace: &str,
    database: &str,
    user: &str,
    password: &str,
) -> Result<Option<i64>, String> {
    let mut stream = open_tcp(endpoint)?;
    let sql = "SELECT version FROM migration:current;";
    let mut request = format!(
        "POST /sql HTTP/1.1\r\nHost: {}:{}\r\nAccept: application/json\r\n\
         Content-Type: text/plain\r\nsurreal-ns: {}\r\nsurreal-db: {}\r\n\
         NS: {}\r\nDB: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        endpoint.host,
        endpoint.port,
        namespace,
        database,
        namespace,
        database,
        sql.len()
    );
    if !user.trim().is_empty() {
        let _ = write!(
            request,
            "Authorization: Basic {}\r\n",
            base64_encode(format!("{user}:{password}").as_bytes())
        );
    }
    request.push_str("\r\n");
    request.push_str(sql);
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buf[..read]);
                if raw.len() >= DB_PROBE_MAX_RESPONSE {
                    break;
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    parse_schema_response(&String::from_utf8_lossy(&raw))
}

/// Parses the `/sql` HTTP response into the `migration:current` version.
fn parse_schema_response(response: &str) -> Result<Option<i64>, String> {
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| "no HTTP response".to_string())?;
    let status = head.lines().next().unwrap_or_default().trim().to_string();
    if !status.contains(" 200") {
        return Err(format!("database answered '{status}'"));
    }
    if body.contains("\"status\":\"ERR\"") {
        return Err("database rejected the schema query".to_string());
    }
    Ok(parse_schema_version(body))
}

/// Finds `"version": <n>` in a `/sql` result body.
fn parse_schema_version(body: &str) -> Option<i64> {
    let marker = "\"version\":";
    let start = body.find(marker)? + marker.len();
    let digits: String = body[start..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Minimal RFC 4648 base64 (HTTP basic auth only; no dependency needed).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let bits = (first << 16) | (second << 8) | third;
        out.push(TABLE[(bits >> 18) as usize & 63] as char);
        out.push(TABLE[(bits >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(bits >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[bits as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Findings from the pre-write topology checks (spec §3.6).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TopologyReport {
    /// Blocking problems: the wizard writes nothing.
    pub errors: Vec<String>,
    /// Best-effort findings: printed, never blocking.
    pub warnings: Vec<String>,
    /// Positive confirmations (`[ok]` lines).
    pub notes: Vec<String>,
}

impl TopologyReport {
    /// True when nothing blocks the write.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Runs the spec §3.6 validations against the final config: port range, logs
/// root, namespace/database, the best-effort database check, and the
/// `allow_heavy`/affinity warnings. Config-resolver warnings (unknown role,
/// duty, capability, lease clamp) surface here too.
pub fn validate_topology(cfg: &Config, probe: &dyn DbProbe) -> TopologyReport {
    let mut report = TopologyReport::default();

    if !(1..=65535).contains(&cfg.port) {
        report
            .errors
            .push(format!("server port {} is outside 1-65535", cfg.port));
    }
    if cfg.logs_root.trim().is_empty() {
        report.errors.push("logs root is required".to_string());
    }

    let (mode, mut warnings) = cfg.db.resolve_mode();
    report.warnings.append(&mut warnings);
    let (role, mut warnings) = cfg.runtime.resolve_role();
    report.warnings.append(&mut warnings);
    let (duties, mut warnings) = cfg.runtime.worker.resolve_duties();
    report.warnings.append(&mut warnings);
    let (_, mut warnings) = cfg.runtime.auto.resolve_capabilities();
    report.warnings.append(&mut warnings);
    let (_, _, mut warnings) = cfg.runtime.leases.resolve();
    report.warnings.append(&mut warnings);

    if mode == DbMode::Remote {
        let mut names_ok = true;
        if cfg.db_namespace.trim().is_empty() {
            report
                .errors
                .push("namespace is required for a shared database".to_string());
            names_ok = false;
        }
        if cfg.db_database.trim().is_empty() {
            report
                .errors
                .push("database name is required for a shared database".to_string());
            names_ok = false;
        }
        if cfg.db_url.trim().is_empty() {
            report
                .errors
                .push("database URL is required for a shared database".to_string());
        } else if names_ok {
            match parse_db_endpoint(&cfg.db_url) {
                Some(endpoint) => match probe.probe(
                    &endpoint,
                    &cfg.db_namespace,
                    &cfg.db_database,
                    &cfg.db_user,
                    &cfg.db_password,
                ) {
                    DbProbeOutcome::Reachable {
                        schema_version: Some(version),
                    } => report.notes.push(format!(
                        "shared database reachable, schema version {version}"
                    )),
                    DbProbeOutcome::Reachable {
                        schema_version: None,
                    } => report.warnings.push(
                        "shared database reachable but empty: the first start creates the schema"
                            .to_string(),
                    ),
                    DbProbeOutcome::ReachableUnverified { reason } => report.warnings.push(
                        format!("shared database reachable, schema check skipped ({reason})"),
                    ),
                    DbProbeOutcome::Unreachable { reason } => report.warnings.push(format!(
                        "shared database not reachable at {} ({reason}); connection check skipped",
                        display_db_url(&cfg.db_url)
                    )),
                },
                None => report.errors.push(format!(
                    "database URL {:?} is not a host:port endpoint",
                    cfg.db_url.trim()
                )),
            }
        }
    }

    if cfg.runtime.auto.allow_heavy {
        report.warnings.push(
            "this machine accepts heavy background work: laptops may slow down while it runs"
                .to_string(),
        );
    }
    if mode == DbMode::Remote
        && matches!(
            role,
            RuntimeRole::Worker | RuntimeRole::All | RuntimeRole::Auto
        )
        && !duties.is_empty()
        && cfg.runtime.auto.affinity.repos.is_empty()
    {
        report.warnings.push(
            "no repo affinity: background indexing may run on every team machine \
             (set runtime.auto.affinity.repos to scope it)"
                .to_string(),
        );
    }

    report
}

/// Prints the pre-write report (`[ok]` / `[warn]` / `[error]`).
fn print_topology_report(report: &TopologyReport) {
    for note in &report.notes {
        println!("  [ok] {note}");
    }
    for warning in &report.warnings {
        println!("  [warn] {warning}");
    }
    for error in &report.errors {
        println!("  [error] {error}");
    }
}

/// One-line role explanation, product language.
fn role_label(role: RuntimeRole) -> &'static str {
    match role {
        RuntimeRole::Mcp => "answers queries, no background work",
        RuntimeRole::Ingest => "receives logs, no query surface",
        RuntimeRole::Worker => "runs background jobs, no query surface",
        RuntimeRole::All => "queries and background jobs",
        RuntimeRole::Auto => "takes work according to its capabilities",
    }
}

/// Product labels for `runtime.worker.duties`.
fn duty_labels(duties: &[String]) -> String {
    if duties.is_empty() {
        return "none (this machine runs no background jobs)".to_string();
    }
    let labels: Vec<&str> = duties
        .iter()
        .map(|duty| match duty.as_str() {
            "consolidation" => "memory consolidation",
            "notifications" => "notifications",
            "polling" => "remote source polling",
            "batch" => "batch embeddings",
            "indexing" => "background indexing",
            other => other,
        })
        .collect();
    labels.join(", ")
}

/// The command that starts this topology.
fn start_command(preset: Option<TopologyPreset>) -> &'static str {
    match preset {
        Some(TopologyPreset::TeamAll) => "ibis serve --team",
        _ => "ibis run",
    }
}

/// Where the operator finds the service/compose recipe.
fn deploy_hint(mode: DbMode) -> &'static str {
    match mode {
        DbMode::Embedded => "Windows service: ibis install (docs/runtime_modes.md)",
        DbMode::Remote => {
            "compose: deploy/docker-compose.yml · systemd/NSSM: docs/team_server.md §3"
        }
    }
}

/// The URL without embedded credentials (spec §3.8: secrets never printed).
fn display_db_url(url: &str) -> String {
    let trimmed = url.trim();
    match trimmed.split_once("://") {
        Some((scheme, rest)) => match rest.rsplit_once('@') {
            Some((_, host)) => format!("{scheme}://{host}"),
            None => trimmed.to_string(),
        },
        None => match trimmed.rsplit_once('@') {
            Some((_, host)) => host.to_string(),
            None => trimmed.to_string(),
        },
    }
}

/// The summary printed before the config is written. H4: product language
/// only, no lease/epoch/schema-owner vocabulary.
pub fn topology_summary_string(cfg: &Config) -> String {
    let mut out = String::new();
    let (mode, _) = cfg.db.resolve_mode();
    let (role, _) = cfg.runtime.resolve_role();
    let (duties, _) = cfg.runtime.worker.resolve_duties();
    let preset = TopologyPreset::detect(cfg);
    let _ = writeln!(
        out,
        "\nTopology: {}",
        preset.map(TopologyPreset::label).unwrap_or("Custom")
    );
    if let Some(preset) = preset {
        let _ = writeln!(out, "  {}", preset.description());
    }
    match mode {
        DbMode::Embedded => {
            let _ = writeln!(out, "  Database: private, on this PC");
        }
        DbMode::Remote => {
            let _ = writeln!(
                out,
                "  Database: shared at {} (namespace {}, database {})",
                display_db_url(&cfg.db_url),
                cfg.db_namespace.trim(),
                cfg.db_database.trim()
            );
            let _ = writeln!(out, "  This machine never starts or stops that database.");
        }
    }
    let _ = writeln!(out, "  Role: {} — {}", role.as_str(), role_label(role));
    let _ = writeln!(out, "  Background work: {}", duty_labels(&duties));
    let _ = writeln!(
        out,
        "  Coordination: {}",
        if cfg.runtime.leases.enabled {
            "the team database keeps one machine on each job, so nothing runs twice"
        } else {
            "single machine, nothing to coordinate"
        }
    );
    let _ = writeln!(out, "  Start: {}", start_command(preset));
    let _ = writeln!(out, "  Deploy: {}", deploy_hint(mode));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic probe for the flow tests: the wizard must not depend on
    /// whatever is listening on the developer/CI machine (a reachable database
    /// adds a prompt and shifts the scripted answers). The topology tests pass
    /// their own probe explicitly.
    fn run_mode_with_config(
        mode: Mode,
        cfg: Config,
        prompt: &mut CursorPrompt,
    ) -> Result<Outcome, WizardError> {
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Unreachable {
            reason: "flow test: no database".to_string(),
        });
        super::run_mode_with_config_and_probe(mode, cfg, prompt, &probe)
    }

    /// Wizard flows create CWD-relative artifacts (`logs/` mkdir, the
    /// ticketing config write) — every flow test runs inside a temp CWD,
    /// serialized by this lock (lane-A convention for env/cwd globals).
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct CwdGuard {
        saved: std::path::PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl CwdGuard {
        fn new(dir: &Path) -> Self {
            let lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            CwdGuard { saved, _lock: lock }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.saved);
        }
    }

    fn base_cfg(path: &str) -> Config {
        let mut cfg = default_config();
        cfg.config_path = path.to_string();
        cfg
    }

    /// The fast flow: ollama local-only, smallest model, no cloud on CPU,
    /// stub personal claims — then declines to start the server.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn fast_flow_applies_choices() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[
            "",         // topology (default: Personal)
            "personal", // runtime mode
            "",         // working folder (keep cwd)
            "",         // port (default)
            "",         // preset (default: Custom)
            "2",        // AI mode: local only
            "2",        // local model: always smallest
            "n",        // advanced endpoint: skip
            "n",        // advanced agent: skip
            "",         // embeddings: keep current
            "",         // agent login: skip
            "n",        // use cloud when no GPU
            "3",        // personal claims: stub
            "",         // discovery root (default)
            "",         // logs root (default)
            "n",        // start now?
        ]);
        let outcome = run_mode_with_config(Mode::Fast, cfg, &mut prompt).unwrap();
        assert_eq!(outcome, Outcome::Done);

        let written = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed["ai"]["reasoning"]["provider"], "ollama");
        assert_eq!(parsed["ai"]["reasoning"]["always_smallest_local"], true);
        assert_eq!(
            parsed["ai"]["reasoning"]["routing"]["use_cloud_when_no_gpu"],
            false
        );
        assert_eq!(parsed["memory"]["git_store"]["personal_claims"], "stub");
        assert_eq!(parsed["port"], 3030);
        assert!(parsed["ai"]["reasoning"]["context_only_fallback"]
            .as_bool()
            .unwrap());
    }

    /// Cloud-only with a Gemini key resolves through the fallback chain; the
    /// Claude-only variant maps to claude
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn fast_flow_cloud_key_fallbacks() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[
            "",               // topology (default: Personal)
            "server",         // runtime mode (not live → no folder prompt)
            "",               // port
            "",               // preset (Custom)
            "3",              // AI mode: cloud
            "",               // gemini key (skip)
            "",               // openai key (skip)
            "claude-key-xyz", // claude key
            "1",              // local model: auto
            "n",              // advanced endpoint: skip
            "n",              // advanced agent: skip
            "",               // embeddings: keep current
            "",               // agent login: skip
            "y",              // use cloud
            "1",              // claims: auto (unset)
            "",               // discovery
            "",               // logs
            "n",              // start now?
        ]);
        let outcome = run_mode_with_config(Mode::Fast, cfg, &mut prompt).unwrap();
        assert_eq!(outcome, Outcome::Done);
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ai.reasoning.provider, "claude");
        assert_eq!(parsed.ai.reasoning.clouds.claude.api_key, "claude-key-xyz");
    }

    /// A Gemini key wins the cloud fallback chain
    #[test]
    fn fast_flow_gemini_key_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[
            "",        // topology (default: Personal)
            "plugin",  // live runtime → folder prompt follows
            "",        // working folder (keep cwd)
            "",        // port
            "",        // preset (Custom)
            "3",       // cloud
            "gem-key", // gemini key
            "oa-key",  // openai key
            "",        // openai base URL
            "",        // claude key
            "1",       // local model auto
            "n",       // advanced endpoint: skip
            "n",       // advanced agent: skip
            "",        // embeddings: keep current
            "",        // agent login: skip
            "y",       // use cloud
            "1",       // claims
            "",        // discovery
            "",        // logs
            "y",       // start now
        ]);
        let outcome = run_mode_with_config(Mode::Fast, cfg, &mut prompt).unwrap();
        assert_eq!(outcome, Outcome::StartServer);
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ai.reasoning.provider, "gemini");
        assert!(parsed.ai.reasoning.cloud_has_credentials("gemini"));
    }

    /// Working folder prompt seeds projects ( promptRuntimeAndFolder).
    #[test]
    fn fast_flow_working_folder_sets_project() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[
            "",                 // topology (default: Personal)
            "personal",         // runtime
            "C:\\work\\myrepo", // working folder
            "",                 // port
            "",                 // preset (Custom)
            "2",                // local only
            "1",                // local model auto
            "n",                // advanced endpoint: skip
            "n",                // advanced agent: skip
            "",                 // embeddings: keep current
            "",                 // agent login: skip
            "y",                // use cloud
            "1",                // claims
            "",                 // discovery
            "",                 // logs
            "n",
        ]);
        run_mode_with_config(Mode::Fast, cfg, &mut prompt).unwrap();
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.projects.len(), 1);
        assert_eq!(parsed.projects[0].name, "myrepo");
        assert_eq!(parsed.projects[0].working_repo_path, "C:\\work\\myrepo");
    }

    /// The full flow writes the ticketing config and keeps DB/embedding/
    /// SMTP answers ( runFull).
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn full_flow_database_smtp_ticketing() {
        let dir = tempfile::TempDir::new().unwrap();
        // The ticketing section writes into CWD/config — the guard points
        // the whole flow at the temp dir.
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[
            // fast section
            "personal",
            "",
            "",
            "", // preset (Custom)
            "2",
            "1",
            "n", // advanced endpoint: skip
            "n", // advanced agent: skip
            "",  // embeddings: keep current
            "",  // agent login: skip
            "y",
            "1",
            "",
            "",
            // full section
            "1",               // embedded DB
            "",                // DB data path
            "n",               // auto-update
            "ollama",          // embedding provider
            "",                // ollama URL
            "",                // embedding model
            "n",               // auto-start
            "n",               // auto-pull
            "n",               // configure openai further
            "60000",           // local timeout
            "n",               // SMTP
            "y",               // configure redmine
            "http://rm.local", // redmine URL
            "rm-key",          // redmine key
            "n",               // start now
        ]);
        let outcome = run_mode_with_config(Mode::Full, cfg, &mut prompt).unwrap();
        assert_eq!(outcome, Outcome::Done);

        let written =
            std::fs::read_to_string(dir.path().join("config").join("ticketing_config.json"))
                .unwrap();
        let ticketing: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(ticketing["default_provider"], "redmine");
        assert_eq!(ticketing["project_provider_map"]["*"], "redmine");
        assert_eq!(
            ticketing["providers"]["redmine"]["base_url"],
            "http://rm.local"
        );
        assert_eq!(ticketing["providers"]["redmine"]["api_key"], "rm-key");
        assert_eq!(ticketing["pr"]["default_target_branch"], "master");

        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ai.reasoning.routing.local_timeout_ms, 60000);
        assert!(!parsed.db_auto_update);
        assert!(!parsed.ai.embedding.auto_start);
        assert!(!parsed.smtp.enabled);
    }

    /// Invalid numbers fall back to the default ( promptInt).
    #[test]
    fn prompt_int_invalid_uses_default() {
        let mut prompt = CursorPrompt::new(&["abc", "", "42"]);
        assert_eq!(prompt_int("Port", 3030, &mut prompt), 3030);
        assert_eq!(prompt_int("Port", 3030, &mut prompt), 3030);
        assert_eq!(prompt_int("Port", 3030, &mut prompt), 42);
    }

    /// promptBool: y/yes true, anything else false, empty → default
    /// (`s`/`si` Italian aliases dropped — K-12).
    #[test]
    fn prompt_bool_matrix() {
        let mut prompt = CursorPrompt::new(&["y", "yes", "n", "maybe", "", "s"]);
        assert!(prompt_bool("q", false, &mut prompt));
        assert!(prompt_bool("q", false, &mut prompt));
        assert!(!prompt_bool("q", true, &mut prompt));
        assert!(!prompt_bool("q", true, &mut prompt));
        assert!(prompt_bool("q", true, &mut prompt), "empty keeps default");
        assert!(!prompt_bool("q", true, &mut prompt), "s is not yes anymore");
    }

    /// promptString returns the default on empty input.
    #[test]
    fn prompt_string_default() {
        let mut prompt = CursorPrompt::new(&["", "typed"]);
        assert_eq!(prompt_string("P", "def", &mut prompt), "def");
        assert_eq!(prompt_string("P", "def", &mut prompt), "typed");
    }

    /// The AI summary reports provider, resolved local model, probe tier and
    /// masked keys ( ShowAISummary).
    #[test]
    fn ai_summary_contains_masked_fields() {
        let mut cfg = default_config();
        cfg.runtime_mode = "personal".into();
        cfg.port = 3030;
        cfg.ai.reasoning.clouds.gemini.keys = vec![ibis_core::config::GeminiKeyConfig {
            key: "gemini-secret-key".into(),
            ..Default::default()
        }];
        cfg.ai.reasoning.clouds.claude.api_key = "sk-ant-987654".into();
        let summary = ai_summary_string(&cfg);
        assert!(
            summary.contains("runtime_mode=personal port=3030"),
            "{summary}"
        );
        assert!(
            summary.contains("reasoning.provider=hybrid model=auto"),
            "{summary}"
        );
        assert!(summary.contains("probe tier="), "{summary}");
        assert!(summary.contains("gemini_keys=1 openai="), "{summary}");
        assert!(summary.contains("claude=…7654"), "{summary}");
        assert!(!summary.contains("gemini-secret-key"), "key must be masked");
        assert!(
            summary.contains("settings_ui=http://127.0.0.1:3030/settings"),
            "{summary}"
        );
    }

    /// Recommendations JSON round-trips into the settings type.
    #[test]
    fn recommendations_json_parses() {
        let mut cfg = default_config();
        cfg.ai.reasoning.clouds.gemini.keys = vec![ibis_core::config::GeminiKeyConfig {
            key: "abc".into(),
            ..Default::default()
        }];
        ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        let probe = settings::HardwareReport {
            tier: settings::Tier::M,
            vram_mib: 8 * 1024,
            ..Default::default()
        };
        let rec = settings::recommend(&cfg, &probe);
        let json = serde_json::to_string_pretty(&rec).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["probe"]["tier"], "M");
        assert!(parsed["fields"].as_array().unwrap().len() >= 3);
        assert!(parsed["summary"].as_str().unwrap().contains("Tier M"));
    }

    /// filepath.Base semantics vs settings::base_name.
    #[test]
    fn filepath_base_drops_trailing_separators() {
        assert_eq!(filepath_base("C:\\work\\repo\\"), "repo");
        assert_eq!(filepath_base("/home/user/repo"), "repo");
        assert_eq!(filepath_base(""), ".");
        assert_eq!(filepath_base("/"), "/");
    }

    /// Empty script (EOF everywhere) keeps the defaults and still writes the
    /// config ( scanner at EOF yields empty strings).
    #[test]
    fn eof_prompt_keeps_defaults() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&[]);
        let outcome = run_mode_with_config(Mode::Fast, cfg, &mut prompt).unwrap();
        assert_eq!(
            outcome,
            Outcome::StartServer,
            "EOF start-answer behaves as default Y"
        );
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ai.reasoning.provider, "hybrid");
    }

    // ------------------------------------------------------------------
    // WQ-8 presets (non-interactive)
    // ------------------------------------------------------------------

    fn preset_probe() -> settings::HardwareReport {
        settings::HardwareReport {
            tier: settings::Tier::M,
            vram_mib: 8 * 1024,
            ollama_reachable: true,
            ..settings::HardwareReport::default()
        }
    }

    #[test]
    fn preset_parse_accepts_aliases() {
        assert_eq!(
            settings::Preset::parse("local-first"),
            Some(settings::Preset::LocalFirst)
        );
        assert_eq!(
            settings::Preset::parse("FREE"),
            Some(settings::Preset::FreeFirst)
        );
        assert_eq!(
            settings::Preset::parse("subscription_first"),
            Some(settings::Preset::SubscriptionFirst)
        );
        assert_eq!(
            settings::Preset::parse("bring-your-own-keys"),
            Some(settings::Preset::Byok)
        );
        assert_eq!(
            settings::Preset::parse("custom"),
            Some(settings::Preset::Custom)
        );
        assert_eq!(settings::Preset::parse("bogus"), None);
    }

    #[test]
    fn preset_free_first_writes_endpoints_and_agents() {
        let cfg = default_config();
        let (out, diff) =
            settings::apply_preset(&cfg, settings::Preset::FreeFirst, &preset_probe())
                .expect("free-first preset");
        let endpoint = out
            .ai
            .endpoints
            .get("opencode-free")
            .expect("opencode-free endpoint");
        assert_eq!(endpoint.kind, "opencode");
        assert_eq!(endpoint.backend, "opencode");
        assert_eq!(endpoint.cost, "free");
        assert!(out.ai.agent_backends["opencode"].enabled);
        assert_eq!(out.ai.reasoning.provider, "opencode-free");
        assert_eq!(
            out.ai.reasoning.routing.cloud_fallback_order.first(),
            Some(&"opencode-free".to_string())
        );
        assert!(diff
            .iter()
            .any(|entry| entry.path == "ai.endpoints.opencode-free"));
        assert!(diff
            .iter()
            .any(|entry| entry.path == "ai.agent_backends.opencode"));
    }

    #[test]
    fn preset_local_first_writes_local_endpoint() {
        let cfg = default_config();
        let (out, _) = settings::apply_preset(&cfg, settings::Preset::LocalFirst, &preset_probe())
            .expect("local-first preset");
        let endpoint = out
            .ai
            .endpoints
            .get("ollama-local")
            .expect("ollama-local endpoint");
        assert_eq!(endpoint.kind, "ollama");
        assert_eq!(endpoint.cost, "free");
        assert_eq!(endpoint.origin, "local");
        assert!(!endpoint.models.chat.is_empty());
        assert_eq!(out.ai.reasoning.provider, "ollama-local");
        assert_eq!(
            out.ai.reasoning.routing.cloud_fallback_order,
            vec!["ollama-local".to_string()]
        );
    }

    #[test]
    fn preset_subscription_first_enables_claude_and_codex() {
        let cfg = default_config();
        let (out, _) =
            settings::apply_preset(&cfg, settings::Preset::SubscriptionFirst, &preset_probe())
                .expect("subscription-first preset");
        assert_eq!(out.ai.endpoints["claude-code"].kind, "claude_code");
        assert_eq!(out.ai.endpoints["claude-code"].backend, "claude");
        assert_eq!(out.ai.endpoints["codex"].kind, "codex");
        assert!(out.ai.agent_backends["claude"].enabled);
        assert!(out.ai.agent_backends["codex"].enabled);
        assert_eq!(out.ai.reasoning.provider, "claude-code");
    }

    /// The non-interactive entry point writes the config with no prompts.
    #[test]
    fn run_preset_writes_config_without_prompts() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let outcome = run_preset_with_config(settings::Preset::LocalFirst, cfg).unwrap();
        assert_eq!(outcome, Outcome::Done);
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(parsed.ai.endpoints.contains_key("ollama-local"));
        assert_eq!(parsed.ai.reasoning.provider, "ollama-local");
    }

    // ------------------------------------------------------------------
    // WQ-8 S7 — non-interactive onboarding
    // ------------------------------------------------------------------

    #[test]
    fn preset_spec_parses_embedding_settings() {
        let spec = PresetSpec::parse(
            "free-first;embedding=ollama;embedding_model=nomic;embedding_dimensions=1024",
        )
        .expect("spec");
        assert_eq!(spec.preset, settings::Preset::FreeFirst);
        assert_eq!(
            spec.embedding,
            EmbeddingChoice::Ollama {
                model: Some("nomic".to_string()),
                dimensions: Some(1024),
            }
        );

        let spec = PresetSpec::parse("local-first;embedding=endpoint:local-embed").expect("spec");
        assert_eq!(
            spec.embedding,
            EmbeddingChoice::Endpoint {
                name: "local-embed".to_string(),
                model: None,
                dimensions: None,
            }
        );

        assert_eq!(
            PresetSpec::parse("byok").expect("spec").embedding,
            EmbeddingChoice::Keep
        );
        assert!(PresetSpec::parse("bogus").is_err());
        assert!(PresetSpec::parse("local-first;unknown=1").is_err());
        assert!(PresetSpec::parse("local-first;embedding=nope").is_err());
        assert!(PresetSpec::parse("local-first;embedding_dimensions=0").is_err());
        assert!(EmbeddingChoice::parse("endpoint:").is_none());
    }

    /// A fresh config plus a non-interactive preset writes the expected
    /// registry/defaults without any prompt source.
    #[test]
    fn preset_non_interactive_matrix_writes_expected_registry() {
        for (preset, expected_endpoint, expected_backend, expected_provider) in [
            (
                settings::Preset::LocalFirst,
                Some("ollama-local"),
                None,
                "ollama-local",
            ),
            (
                settings::Preset::FreeFirst,
                Some("opencode-free"),
                Some("opencode"),
                "opencode-free",
            ),
            (
                settings::Preset::SubscriptionFirst,
                Some("claude-code"),
                Some("claude"),
                "claude-code",
            ),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let _cwd = CwdGuard::new(dir.path());
            let path = dir.path().join("config.json").display().to_string();
            let cfg = base_cfg(&path);
            let outcome = run_preset_with_config(preset, cfg).unwrap();
            assert_eq!(outcome, Outcome::Done, "preset {preset}");
            let parsed: Config =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let endpoint = expected_endpoint.expect("endpoint");
            assert!(
                parsed.ai.endpoints.contains_key(endpoint),
                "preset {preset} missing endpoint {endpoint}"
            );
            assert_eq!(parsed.ai.reasoning.provider, expected_provider);
            assert_eq!(
                parsed.ai.reasoning.routing.cloud_fallback_order.first(),
                Some(&expected_provider.to_string())
            );
            if let Some(backend) = expected_backend {
                assert!(
                    parsed.ai.agent_backends[backend].enabled,
                    "preset {preset} must enable {backend}"
                );
            }
        }

        // Byok on a fresh config keeps the hybrid default and adds no
        // endpoints; Custom is a no-op.
        for preset in [settings::Preset::Byok, settings::Preset::Custom] {
            let dir = tempfile::TempDir::new().unwrap();
            let _cwd = CwdGuard::new(dir.path());
            let path = dir.path().join("config.json").display().to_string();
            let cfg = base_cfg(&path);
            run_preset_with_config(preset, cfg).unwrap();
            let parsed: Config =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert!(parsed.ai.endpoints.is_empty(), "preset {preset}");
            assert_eq!(parsed.ai.reasoning.provider, "hybrid");
        }
    }

    /// The non-interactive embedding path writes through the engine patch.
    #[test]
    fn preset_non_interactive_embedding_ollama() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let spec = PresetSpec {
            preset: settings::Preset::LocalFirst,
            embedding: EmbeddingChoice::Ollama {
                model: Some("nomic-embed-text".to_string()),
                dimensions: Some(768),
            },
        };
        run_preset_with_spec(&spec, cfg).unwrap();
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(parsed.ai.embedding.endpoint.is_empty());
        assert_eq!(parsed.ai.embedding.provider, "ollama");
        assert_eq!(parsed.ai.embedding.model, "nomic-embed-text");
        assert_eq!(parsed.ai.embedding.dimensions, 768);
    }

    /// A registered embedding endpoint is selected with its declared
    /// dimension; the endpoint model fills an empty model field.
    #[test]
    fn preset_non_interactive_embedding_endpoint() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let mut cfg = base_cfg(&path);
        cfg.ai.endpoints.insert(
            "local-embed".to_string(),
            ibis_core::config::EndpointConfig {
                kind: "openai_embed".to_string(),
                base_url: "http://127.0.0.1:8081/v1".to_string(),
                models: ibis_core::config::EndpointModels {
                    chat: String::new(),
                    embed: "embed-model".to_string(),
                },
                dimensions: Some(1024),
                ..ibis_core::config::EndpointConfig::default()
            },
        );
        let spec = PresetSpec {
            preset: settings::Preset::LocalFirst,
            embedding: EmbeddingChoice::Endpoint {
                name: "local-embed".to_string(),
                model: None,
                dimensions: None,
            },
        };
        run_preset_with_spec(&spec, cfg).unwrap();
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ai.embedding.endpoint, "local-embed");
        assert_eq!(parsed.ai.embedding.model, "embed-model");
        assert_eq!(parsed.ai.embedding.dimensions, 1024);
    }

    /// The interactive embedding step applies the same engine patch.
    #[test]
    fn interactive_embedding_choice_applies_patch() {
        let mut cfg = default_config();
        cfg.ai.endpoints.insert(
            "local-embed".to_string(),
            ibis_core::config::EndpointConfig {
                kind: "openai_embed".to_string(),
                base_url: "http://127.0.0.1:8081/v1".to_string(),
                models: ibis_core::config::EndpointModels {
                    chat: String::new(),
                    embed: "embed-model".to_string(),
                },
                dimensions: Some(1024),
                ..ibis_core::config::EndpointConfig::default()
            },
        );
        apply_embedding_choice(
            &mut cfg,
            EmbeddingChoice::Endpoint {
                name: "local-embed".to_string(),
                model: Some("embed-model".to_string()),
                dimensions: Some(1024),
            },
        );
        assert_eq!(cfg.ai.embedding.endpoint, "local-embed");
        assert_eq!(cfg.ai.embedding.dimensions, 1024);
    }

    /// Switching to Ollama resets a foreign (cloud) embedding URL.
    #[test]
    fn ollama_embedding_resets_foreign_url() {
        let mut cfg = default_config();
        cfg.ai.embedding.provider = "gemini".to_string();
        cfg.ai.embedding.url = "https://generativelanguage.googleapis.com".to_string();
        force_ollama_embedding(&mut cfg);
        assert_eq!(cfg.ai.embedding.provider, "ollama");
        assert_eq!(cfg.ai.embedding.url, "http://127.0.0.1:11434");
    }

    /// The optional login step skips cleanly when no agent CLI is detected.
    #[test]
    fn agent_login_skips_without_detected_clis() {
        let cfg = default_config();
        let detection = settings::EnvironmentDetection::default();
        let mut prompt = CursorPrompt::new(&[]);
        prompt_agent_login(&cfg, &detection, &mut prompt);
    }

    /// The advanced editor covers the endpoint leaf fields the presets skip.
    #[test]
    fn advanced_endpoint_editor_writes_leaf_fields() {
        let mut cfg = default_config();
        let mut prompt = CursorPrompt::new(&[
            "y",               // add/update endpoint
            "custom-http",     // name
            "",                // kind default: openai_chat
            "",                // base URL default
            "header",          // auth
            "",                // auth name default: x-api-key
            "secret-key-1234", // inline key
            "CUSTOM_KEY",      // env name
            "model-x",         // chat model
            "",                // no embed model
            "paid",            // cost
            "",                // origin default
            "1.5",             // usd in
            "2.5",             // usd out
            "",                // no agent backend
            "X-Title: ibis; X-Env: test",
        ]);
        prompt_advanced_endpoint(&mut cfg, &mut prompt);
        let endpoint = cfg.ai.endpoints.get("custom-http").expect("endpoint");
        assert_eq!(endpoint.kind, "openai_chat");
        assert_eq!(endpoint.base_url, "https://api.openai.com/v1");
        assert_eq!(endpoint.auth, "header");
        assert_eq!(endpoint.auth_name, "x-api-key");
        assert_eq!(endpoint.api_key.get(), "secret-key-1234");
        assert_eq!(endpoint.api_key_env, "CUSTOM_KEY");
        assert_eq!(endpoint.models.chat, "model-x");
        assert_eq!(endpoint.cost, "paid");
        assert_eq!(endpoint.usd_per_mtok_in, Some(1.5));
        assert_eq!(endpoint.usd_per_mtok_out, Some(2.5));
        assert_eq!(endpoint.headers["X-Title"].get(), "ibis");
        let debug = format!("{cfg:?}");
        assert!(debug.contains("***"), "secrets must be redacted in Debug");
        assert!(!debug.contains("secret-key-1234"));
    }

    /// The advanced agent editor covers permissions, limits and delegation.
    #[test]
    fn advanced_agent_editor_writes_policy_fields() {
        let mut cfg = default_config();
        let mut prompt = CursorPrompt::new(&[
            "y",                       // configure an agent
            "",                        // key default: opencode
            "y",                       // enabled
            "",                        // binary default
            "",                        // url
            "n",                       // auto-start
            "read_only",               // reasoning permission
            "ask",                     // delegation permission
            "3",                       // max concurrent
            "240",                     // session timeout
            "y",                       // delegation enabled
            "25",                      // max turns
            "1800",                    // delegation timeout
            "opencode/kimi-k2.5-free", // default model
        ]);
        prompt_advanced_agent(&mut cfg, &mut prompt);
        let backend = cfg.ai.agent_backends.get("opencode").expect("backend");
        assert!(backend.enabled);
        assert_eq!(backend.binary, "opencode");
        assert!(!backend.auto_start);
        assert_eq!(backend.permissions.reasoning, "read_only");
        assert_eq!(backend.permissions.delegation, "ask");
        assert_eq!(backend.limits.max_concurrent_sessions, 3);
        assert_eq!(backend.limits.timeout_secs, 240);
        assert!(backend.delegation.enabled);
        assert_eq!(backend.delegation.max_turns, 25);
        assert_eq!(backend.delegation.timeout_secs, 1800);
        assert_eq!(backend.models.chat, "opencode/kimi-k2.5-free");
    }

    // ------------------------------------------------------------------
    // WQ-10 T1.3 — topology presets
    // ------------------------------------------------------------------

    /// Probe stub: one canned outcome plus the calls it received (tests never
    /// open a socket).
    struct ScriptedDbProbe {
        outcome: DbProbeOutcome,
        calls: std::cell::RefCell<Vec<ProbeCall>>,
    }

    /// One recorded probe call: endpoint, namespace, database, user, password.
    type ProbeCall = (DbEndpoint, String, String, String, String);

    impl ScriptedDbProbe {
        fn new(outcome: DbProbeOutcome) -> Self {
            ScriptedDbProbe {
                outcome,
                calls: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    impl DbProbe for ScriptedDbProbe {
        fn probe(
            &self,
            endpoint: &DbEndpoint,
            namespace: &str,
            database: &str,
            user: &str,
            password: &str,
        ) -> DbProbeOutcome {
            self.calls.borrow_mut().push((
                endpoint.clone(),
                namespace.to_string(),
                database.to_string(),
                user.to_string(),
                password.to_string(),
            ));
            self.outcome.clone()
        }
    }

    fn apply_preset(preset: TopologyPreset) -> Config {
        let mut cfg = default_config();
        TopologyPlan::for_preset(preset).apply(&mut cfg);
        cfg
    }

    /// Every preset writes exactly the spec §3.6 keys; the file round-trips
    /// through serde and `detect` recognizes it.
    #[test]
    fn topology_plan_matrix_and_serde_round_trip() {
        for (preset, mode, required, role, duties, leases, schema_owner) in [
            (
                TopologyPreset::Personal,
                DB_MODE_EMBEDDED,
                false,
                RUNTIME_ROLE_ALL,
                6usize,
                false,
                false,
            ),
            (
                TopologyPreset::TeamMember,
                DB_MODE_REMOTE,
                true,
                RUNTIME_ROLE_MCP,
                0,
                true,
                true,
            ),
            (
                TopologyPreset::TeamWorker,
                DB_MODE_REMOTE,
                true,
                RUNTIME_ROLE_WORKER,
                6,
                true,
                true,
            ),
            (
                TopologyPreset::TeamIngest,
                DB_MODE_REMOTE,
                true,
                RUNTIME_ROLE_INGEST,
                0,
                true,
                true,
            ),
            (
                TopologyPreset::TeamAll,
                DB_MODE_REMOTE,
                true,
                RUNTIME_ROLE_ALL,
                6,
                true,
                true,
            ),
            (
                TopologyPreset::TeamAuto,
                DB_MODE_REMOTE,
                true,
                RUNTIME_ROLE_AUTO,
                6,
                true,
                true,
            ),
        ] {
            let label = preset.label();
            let cfg = apply_preset(preset);
            assert_eq!(cfg.db.mode, mode, "{label}: db.mode");
            assert_eq!(cfg.db.required, required, "{label}: db.required");
            assert_eq!(cfg.runtime.role, role, "{label}: runtime.role");
            assert_eq!(
                cfg.runtime.worker.duties.len(),
                duties,
                "{label}: runtime.worker.duties"
            );
            assert_eq!(
                cfg.runtime.leases.enabled, leases,
                "{label}: runtime.leases.enabled"
            );
            assert_eq!(
                cfg.runtime.leases.schema_owner, schema_owner,
                "{label}: runtime.leases.schema_owner"
            );
            assert_eq!(TopologyPreset::detect(&cfg), Some(preset), "{label}");

            let json = serde_json::to_string_pretty(&cfg).unwrap();
            let parsed: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, cfg, "{label}: serde round-trip");
            assert_eq!(parsed.db.mode, mode, "{label}: serde db.mode");
            assert_eq!(parsed.runtime.role, role, "{label}: serde runtime.role");
            assert_eq!(
                parsed.runtime.leases.enabled, leases,
                "{label}: serde leases"
            );
            assert_eq!(
                parsed.runtime.worker.duties.len(),
                duties,
                "{label}: serde duties"
            );
        }

        // `auto` advertises the mcp+worker capabilities and keeps heavy work
        // off by default.
        let auto = apply_preset(TopologyPreset::TeamAuto);
        assert_eq!(auto.runtime.auto.capabilities, vec!["mcp", "worker"]);
        assert!(!auto.runtime.auto.allow_heavy);
        assert!(auto.runtime.auto.affinity.repos.is_empty());
        // A hand-edited mix is not a preset.
        let mut custom = apply_preset(TopologyPreset::TeamMember);
        custom.runtime.role = RUNTIME_ROLE_WORKER.to_string();
        assert_eq!(TopologyPreset::detect(&custom), None);
    }

    /// Menu index, keys, labels and aliases parse; unknown values do not.
    #[test]
    fn topology_preset_parse_and_labels() {
        for preset in TopologyPreset::ALL {
            assert_eq!(TopologyPreset::parse(preset.key()), Some(preset));
            assert_eq!(
                TopologyPreset::parse(&preset.menu_index().to_string()),
                Some(preset)
            );
            assert_eq!(
                TopologyPreset::parse(&preset.label().to_lowercase()),
                Some(preset)
            );
            assert!(!preset.description().is_empty());
        }
        assert_eq!(
            TopologyPreset::parse("TEAM_MEMBER"),
            Some(TopologyPreset::TeamMember)
        );
        assert_eq!(
            TopologyPreset::parse("member"),
            Some(TopologyPreset::TeamMember)
        );
        assert_eq!(TopologyPreset::parse("team"), Some(TopologyPreset::TeamAll));
        assert_eq!(TopologyPreset::parse("7"), None);
        assert_eq!(TopologyPreset::parse("0"), None);
        assert_eq!(TopologyPreset::parse("bogus"), None);
    }

    /// Fast flow, Personal answer: embedded database, `all`, coordination off
    /// — even when the starting config carried a stale team topology.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn fast_topology_personal_script() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let mut cfg = base_cfg(&path);
        cfg.db.mode = DB_MODE_REMOTE.to_string();
        cfg.runtime.role = RUNTIME_ROLE_WORKER.to_string();
        cfg.runtime.leases.enabled = true;
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Unreachable {
            reason: "unused".to_string(),
        });
        let mut prompt = CursorPrompt::new(&[
            "",         // topology: Personal (default)
            "personal", // runtime mode
            "",         // working folder (keep cwd)
            "",         // port
            "",         // preset (default: Custom)
            "2",        // AI mode: local only
            "1",        // local model: automatic
            "n",        // advanced endpoint: skip
            "n",        // advanced agent: skip
            "",         // embeddings: keep current
            "",         // agent login: skip
            "y",        // use cloud when no GPU
            "1",        // personal claims: auto
            "",         // discovery root (default)
            "",         // logs root (default)
            "n",        // start now?
        ]);
        let outcome = run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap();
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(probe.call_count(), 0, "embedded never probes");
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.db.mode, DB_MODE_EMBEDDED);
        assert!(!parsed.db.required);
        assert_eq!(parsed.runtime.role, RUNTIME_ROLE_ALL);
        assert!(!parsed.runtime.leases.enabled);
        assert!(!parsed.runtime.leases.schema_owner);
        assert_eq!(parsed.runtime.worker.duties, default_runtime_duties());
        assert_eq!(
            TopologyPreset::detect(&parsed),
            Some(TopologyPreset::Personal)
        );
    }

    /// Fast flow, Team answer on a client: remote database, `mcp`, no duties,
    /// coordination on; the probe sees the entered endpoint.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn fast_topology_team_member_script() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Reachable {
            schema_version: Some(4),
        });
        let mut prompt = CursorPrompt::new(&[
            "2",                     // topology: Team
            "ws://team-db:8000/rpc", // database URL
            "team",                  // namespace
            "ibis",                  // database name
            "ibis",                  // user
            "pw",                    // password
            "n",                     // this machine does not host the database
            "personal",              // runtime mode
            "",                      // working folder (keep cwd)
            "",                      // port
            "",                      // preset (default: Custom)
            "2",                     // AI mode: local only
            "1",                     // local model: automatic
            "n",                     // advanced endpoint: skip
            "n",                     // advanced agent: skip
            "",                      // embeddings: keep current
            "",                      // agent login: skip
            "y",                     // use cloud when no GPU
            "1",                     // personal claims: auto
            "",                      // discovery root (default)
            "",                      // logs root (default)
            "n",                     // start now?
        ]);
        let outcome = run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap();
        assert_eq!(outcome, Outcome::Done);
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.db.mode, DB_MODE_REMOTE);
        assert!(parsed.db.required);
        assert_eq!(parsed.runtime.role, RUNTIME_ROLE_MCP);
        assert!(parsed.runtime.worker.duties.is_empty());
        assert!(parsed.runtime.leases.enabled);
        assert!(parsed.runtime.leases.schema_owner);
        assert_eq!(parsed.db_namespace, "team");
        assert_eq!(parsed.db_database, "ibis");
        assert_eq!(parsed.db_password, "pw");
        assert_eq!(
            TopologyPreset::detect(&parsed),
            Some(TopologyPreset::TeamMember)
        );

        let calls = probe.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            DbEndpoint {
                host: "team-db".to_string(),
                port: 8000,
                tls: false
            }
        );
        assert_eq!(calls[0].1, "team");
        assert_eq!(calls[0].2, "ibis");
        assert_eq!(calls[0].3, "ibis");
    }

    /// Fast flow, Team answer on the host: `all` plus every duty.
    #[test]
    fn fast_topology_team_host_script() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let path = dir.path().join("config.json").display().to_string();
        let cfg = base_cfg(&path);
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Reachable {
            schema_version: None,
        });
        let mut prompt = CursorPrompt::new(&[
            "2",                // topology: Team
            "wss://db.example", // database URL (TLS, default port)
            "team",             // namespace
            "ibis",             // database name
            "root",             // user
            "",                 // password (keep current)
            "y",                // this machine hosts the database
            "personal",         // runtime mode
            "",                 // working folder (keep cwd)
            "",                 // port
            "",                 // preset (default: Custom)
            "2",                // AI mode: local only
            "1",                // local model: automatic
            "n",                // advanced endpoint: skip
            "n",                // advanced agent: skip
            "",                 // embeddings: keep current
            "",                 // agent login: skip
            "y",                // use cloud when no GPU
            "1",                // personal claims: auto
            "",                 // discovery root (default)
            "",                 // logs root (default)
            "n",                // start now?
        ]);
        run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap();
        let parsed: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.db.mode, DB_MODE_REMOTE);
        assert_eq!(parsed.runtime.role, RUNTIME_ROLE_ALL);
        assert_eq!(parsed.runtime.worker.duties, default_runtime_duties());
        assert!(parsed.runtime.leases.enabled);
        assert_eq!(
            TopologyPreset::detect(&parsed),
            Some(TopologyPreset::TeamAll)
        );
    }

    /// Full flow, one scripted run per preset: the written config carries the
    /// mapped keys.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "wizard flow tests depend on the host hardware probe; run on Windows"
    )]
    fn full_topology_presets_scripted() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Reachable {
            schema_version: Some(4),
        });
        // The fast section runs first (no topology question in `full`), then
        // the topology section, then the remaining full-flow sections.
        let fast = [
            "personal", // runtime mode
            "",         // working folder
            "",         // port
            "",         // setup preset (Custom)
            "2",        // AI mode: local only
            "1",        // local model: automatic
            "n",        // advanced endpoint
            "n",        // advanced agent
            "",         // embeddings: keep
            "",         // agent login: skip
            "",         // use cloud when no GPU
            "1",        // personal claims
            "",         // discovery root
            "",         // logs root
        ];
        let tail = [
            // full section after the topology
            "ollama", "", "", "n", "n", // embeddings
            "n", "60000", // cloud advanced
            "n",     // SMTP
            "n",     // ticketing
            "n",     // start now
        ];
        let url = "ws://team-db:8000/rpc";
        for preset in TopologyPreset::ALL {
            // `settings::apply` clears `config_path`, so the wizard writes
            // `config.json` in the CWD (the temp dir); read it per iteration.
            let path = dir.path().join("config.json").display().to_string();
            let mut lines: Vec<&str> = fast.to_vec();
            let topology: Vec<&str> = match preset {
                TopologyPreset::Personal => vec!["1", "", "n"],
                TopologyPreset::TeamMember => vec!["2", url, "team", "ibis", "ibis", "pw"],
                TopologyPreset::TeamWorker => vec!["3", url, "team", "ibis", "ibis", "pw", ""],
                TopologyPreset::TeamIngest => vec!["4", url, "team", "ibis", "ibis", "pw"],
                TopologyPreset::TeamAll => vec!["5", url, "team", "ibis", "ibis", "pw", ""],
                TopologyPreset::TeamAuto => {
                    vec![
                        "6",
                        url,
                        "team",
                        "ibis",
                        "ibis",
                        "pw",
                        "",
                        "mcp,worker",
                        "n",
                    ]
                }
            };
            lines.extend(topology);
            lines.extend(tail.iter().copied());
            let mut prompt = CursorPrompt::new(&lines);
            let cfg = base_cfg(&path);
            let outcome =
                run_mode_with_config_and_probe(Mode::Full, cfg, &mut prompt, &probe).unwrap();
            assert_eq!(outcome, Outcome::Done, "{}", preset.label());
            let parsed: Config =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                TopologyPreset::detect(&parsed),
                Some(preset),
                "{}: {}",
                preset.label(),
                serde_json::to_string(&parsed.runtime).unwrap()
            );
            assert_eq!(
                parsed.db.mode,
                TopologyPlan::for_preset(preset).db_mode,
                "{}",
                preset.label()
            );
            assert_eq!(
                parsed.runtime.leases.schema_owner,
                TopologyPlan::for_preset(preset).schema_owner,
                "{}",
                preset.label()
            );
        }
        assert_eq!(probe.call_count(), 5, "one probe per team preset");
    }

    /// Validation failures abort before the write.
    #[test]
    fn topology_validation_aborts_without_writing() {
        let dir = tempfile::TempDir::new().unwrap();
        let _cwd = CwdGuard::new(dir.path());
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Unreachable {
            reason: "unused".to_string(),
        });

        // Port outside 1-65535 (three attempts, then abort).
        let path = dir.path().join("port.json").display().to_string();
        let cfg = base_cfg(&path);
        let mut prompt = CursorPrompt::new(&["", "personal", "", "70000", "70000", "70000"]);
        let err = run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap_err();
        assert!(err.to_string().contains("1 and 65535"), "{err}");
        assert!(!Path::new(&path).exists(), "port abort must not write");

        // Empty logs root (three attempts, then abort).
        let path = dir.path().join("logs.json").display().to_string();
        let mut cfg = base_cfg(&path);
        cfg.logs_root.clear();
        let mut prompt = CursorPrompt::new(&[
            "", "personal", "", "", "", "2", "1", "n", "n", "", "", "y", "1", "", "", "", "",
        ]);
        let err = run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap_err();
        assert!(err.to_string().contains("Logs root is required"), "{err}");
        assert!(!Path::new(&path).exists(), "logs abort must not write");

        // Empty namespace on a team setup (three attempts, then abort).
        let path = dir.path().join("ns.json").display().to_string();
        let mut cfg = base_cfg(&path);
        cfg.db_namespace.clear();
        let mut prompt = CursorPrompt::new(&[
            "2",
            "ws://team-db:8000/rpc",
            "", // namespace
            "",
            "",
            "ibis",
            "pw",
            "n",
        ]);
        let err = run_mode_with_config_and_probe(Mode::Fast, cfg, &mut prompt, &probe).unwrap_err();
        assert!(err.to_string().contains("Namespace is required"), "{err}");
        assert!(!Path::new(&path).exists(), "namespace abort must not write");
    }

    /// The pre-write gate: hard errors, best-effort warnings and notes.
    #[test]
    fn topology_validation_report() {
        // Embedded: no probe, port and logs root still validated.
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Unreachable {
            reason: "refused".to_string(),
        });
        let mut cfg = default_config();
        cfg.port = 0;
        cfg.logs_root.clear();
        let report = validate_topology(&cfg, &probe);
        assert!(!report.is_ok());
        assert_eq!(report.errors.len(), 2, "{report:?}");
        assert_eq!(probe.call_count(), 0, "embedded skips the probe");

        // Remote with empty namespace/database: errors; unreachable stays a
        // warning, never an abort.
        let mut cfg = apply_preset(TopologyPreset::TeamMember);
        cfg.db_namespace.clear();
        cfg.db_database.clear();
        let report = validate_topology(&cfg, &probe);
        assert!(!report.is_ok());
        assert!(report.errors.iter().any(|e| e.contains("namespace")));
        assert!(report.errors.iter().any(|e| e.contains("database name")));

        let cfg = apply_preset(TopologyPreset::TeamMember);
        let report = validate_topology(&cfg, &probe);
        assert!(report.is_ok(), "{report:?}");
        assert!(report.warnings.iter().any(|w| w.contains("not reachable")));

        // Reachable + version → note; worker without affinity → warning.
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Reachable {
            schema_version: Some(4),
        });
        let mut cfg = apply_preset(TopologyPreset::TeamWorker);
        let report = validate_topology(&cfg, &probe);
        assert!(report.is_ok(), "{report:?}");
        assert!(report.notes.iter().any(|n| n.contains("schema version 4")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("no repo affinity")));

        // Fresh store → warning; heavy work → warning.
        let probe = ScriptedDbProbe::new(DbProbeOutcome::Reachable {
            schema_version: None,
        });
        cfg.runtime.auto.allow_heavy = true;
        let report = validate_topology(&cfg, &probe);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("empty: the first start creates the schema")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("heavy background work")));

        // Unknown values surface the config resolver warnings.
        let mut cfg = apply_preset(TopologyPreset::TeamAll);
        cfg.runtime.role = "nope".to_string();
        cfg.runtime.worker.duties = vec!["nope".to_string()];
        let report = validate_topology(&cfg, &probe);
        assert!(report.warnings.iter().any(|w| w.contains("runtime.role")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("runtime.worker.duties")));
    }

    /// H4: the summary names the topology and never leaks lease/epoch/schema
    /// owner vocabulary or the password.
    #[test]
    fn topology_summary_uses_product_language() {
        for preset in TopologyPreset::ALL {
            let mut cfg = apply_preset(preset);
            cfg.db_password = "top-secret-pw".to_string();
            cfg.db_url = "ws://root:url-secret@team-db:8000/rpc".to_string();
            let summary = topology_summary_string(&cfg);
            assert!(
                summary.contains(&format!("Topology: {}", preset.label())),
                "{}: {summary}",
                preset.label()
            );
            assert!(summary.contains("Start: "), "{summary}");
            assert!(summary.contains("Deploy: "), "{summary}");
            assert!(
                summary.contains(&format!("Role: {} ", cfg.runtime.role)),
                "{summary}"
            );
            assert!(!summary.contains("top-secret-pw"), "password leaked");
            assert!(!summary.contains("url-secret"), "URL password leaked");
            let lower = summary.to_lowercase();
            for jargon in ["epoch", "lease", "schema owner"] {
                assert!(
                    !lower.contains(jargon),
                    "{jargon} leaked into the {} summary: {summary}",
                    preset.label()
                );
            }
        }

        // A hand-edited mix still renders as Custom with its duties.
        let mut cfg = default_config();
        cfg.runtime.role = RUNTIME_ROLE_WORKER.to_string();
        let summary = topology_summary_string(&cfg);
        assert!(summary.contains("Topology: Custom"), "{summary}");
        assert!(
            summary.contains("Background work: memory consolidation"),
            "{summary}"
        );
        // Embedded topologies point at the service path, team ones at compose.
        assert!(
            topology_summary_string(&apply_preset(TopologyPreset::Personal))
                .contains("Windows service")
        );
        assert!(
            topology_summary_string(&apply_preset(TopologyPreset::TeamAll))
                .contains("deploy/docker-compose.yml")
        );
    }

    /// URL parsing feeds the probe: scheme, credentials, IPv6, default port.
    #[test]
    fn db_endpoint_parsing() {
        let cases = [
            ("ws://team-db:8000/rpc", "team-db", 8000u16, false),
            ("wss://team.example/rpc", "team.example", 8000, true),
            ("http://10.0.0.5:9000/sql", "10.0.0.5", 9000, false),
            ("localhost", "localhost", 8000, false),
            ("ws://user:pass@db:8001/rpc", "db", 8001, false),
            ("ws://[::1]:8000/rpc", "::1", 8000, false),
            ("ws://[::1]/rpc", "::1", 8000, false),
        ];
        for (url, host, port, tls) in cases {
            assert_eq!(
                parse_db_endpoint(url),
                Some(DbEndpoint {
                    host: host.to_string(),
                    port,
                    tls
                }),
                "{url}"
            );
        }
        assert_eq!(parse_db_endpoint("ws://host:notaport/rpc"), None);
        assert_eq!(parse_db_endpoint("ws://"), None);
        assert_eq!(parse_db_endpoint(""), None);
    }

    /// Basic auth encoding for the `/sql` probe.
    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input}");
        }
    }

    /// The `/sql` response parser: version, fresh store, refusal.
    #[test]
    fn schema_response_parsing() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
                  [{\"result\":[{\"version\":4}],\"status\":\"OK\",\"time\":\"1ms\"}]";
        assert_eq!(parse_schema_response(ok), Ok(Some(4)));
        let fresh = "HTTP/1.1 200 OK\r\n\r\n\
                     [{\"result\":[],\"status\":\"OK\",\"time\":\"1ms\"}]";
        assert_eq!(parse_schema_response(fresh), Ok(None));
        let denied = "HTTP/1.1 401 Unauthorized\r\n\r\n{}";
        assert!(parse_schema_response(denied).is_err());
        let rejected = "HTTP/1.1 200 OK\r\n\r\n\
                        [{\"status\":\"ERR\",\"detail\":\"nope\"}]";
        assert!(parse_schema_response(rejected).is_err());
        assert!(parse_schema_response("garbage").is_err());
    }
}
