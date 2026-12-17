//! `ibis eval retrieval` — in-process retrieval evaluation (A1, ddofds
//! fase 0; plan in `docs/planning/2026-11-02-a1-retrieval-eval-plan.md`).
//!
//! `ibis eval decisions` — bounded-decision calibration (D11, ddofds fase 3):
//! runs the labeled `is_noise` dataset through the `decide()` primitive.
//!
//! Intercepted in `main.rs` BEFORE the MCP CLI passthrough: the evals mount
//! their dependencies directly (no running server, no new MCP tool — the
//! registry stays at 59 tools). The retrieval eval (re)seeds a dedicated
//! scratch database; the decisions eval talks to a chat provider selected on
//! the CLI. Both print a JSON report and exit non-zero under their quality
//! gate.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::types::{Candidate, Content, GenerationConfig};
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::MemoryCaptureConfig;
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_optimization::decide_eval::{
    build_report as build_decision_report, load_dataset as load_decision_dataset,
    DecisionEvalRunner,
};
use ibis_optimization::dynamics_eval::{load_dataset as load_dynamics_dataset, DynamicsEvalRunner};
use ibis_optimization::eval::{
    build_report, load_dataset, seed_golden_estate_with_dimension, OfflineEmbedder,
    RetrievalEvalRunner,
};
use ibis_optimization::memory_capture_eval::{
    build_memory_capture_aggregate_report, load_memory_capture_dataset, run_memory_capture_cases,
    AiSessionExtractModel, ReplaySessionExtractModel, SessionExtractModel, DEFAULT_REPEAT,
    MAX_REPEAT,
};
use ibis_optimization::observations_eval::{
    build_observations_report, load_observations_dataset, ObservationEvalRunner,
};
use ibis_search::memory::capture_policy::CapturePolicy;
use ibis_search::SearchService;

const DEFAULT_SURREAL_URL: &str = "ws://127.0.0.1:38000";
const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DEFAULT_EMBEDDING_MODEL: &str = "nomic-embed-text";
/// Local scoring model for `--rerank local` (tier-M class, the L1/L3 pick
/// for judging; `--rerank-model` overrides).
const DEFAULT_RERANK_MODEL: &str = "qwen2.5-coder:7b";
/// D11 calibration defaults: the tier-S local model and its route.
const DEFAULT_DECIDE_MODEL: &str = "granite4.1:3b";
const DEFAULT_DECIDE_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DEFAULT_OPENAI_COMPAT_URL: &str = "https://api.openai.com/v1";

/// `ibis eval --help` / `ibis eval <target> --help`. The `--repeat`
/// semantics are part of the CLI contract, not only of the docs.
const EVAL_HELP: &str = "\
ibis eval <target> --dataset <path> [flags]

Targets:
  retrieval       Retrieval quality eval over the golden dataset
  decisions       Bounded-decision calibration
  observations    Deterministic C8 cluster gate
  dynamics        WQ-9 dynamics golden gate (offline, no DB)
  memory-capture  WQ-12 memory-extraction gate

dynamics flags:
  --dataset <path>        required; golden dataset YAML
  --out <path>            also write the JSON report to <path>

memory-capture flags:
  --dataset <path>        required; dataset YAML (transcripts relative to it)
  --provider <name>       replay | ollama | openai_compat (default replay)
  --model <id>            required for openai_compat
  --url <endpoint>        provider endpoint
  --api-key <key>         provider key (local servers accept a placeholder)
  --replay-dir <dir>      committed responses (default <dataset-dir>/replay)
  --repeat <1-10>         run the dataset N times and aggregate (default 1)
  --out <path>            also write the JSON report to <path>

--repeat N aggregation:
  precision/recall per kind, noise_rate and the per-case noise_max/
  proposed_max bounds are the MEDIAN across runs; secret leakage, per-case
  extraction/parse errors and the token budget must hold in EVERY run.
  Replay is deterministic: the same dataset gives the same per-run values.
  The live extractor is stochastic (temperature 0.1): use --repeat 3 and
  gate on the aggregate; never lower the thresholds to make a run green.
";

enum EvalTarget {
    Retrieval(EvalParams),
    Decisions(DecisionParams),
    Observations(ObservationParams),
    Dynamics(DynamicsParams),
    MemoryCapture(MemoryCaptureParams),
}

/// `ibis eval dynamics` knobs (WQ-9 T5.1; offline, no DB).
struct DynamicsParams {
    dataset: String,
    out: Option<String>,
}

/// `ibis eval memory-capture` knobs (WQ-12 T2.1).
#[derive(Debug)]
struct MemoryCaptureParams {
    dataset: String,
    /// `ollama` | `openai_compat` | `replay`.
    provider: String,
    model: String,
    url: String,
    api_key: String,
    /// Replay directory (default: `<dataset-dir>/replay`).
    replay_dir: Option<String>,
    /// Number of dataset runs to aggregate (WQ-12 F1).
    repeat: usize,
    out: Option<String>,
}

/// `ibis eval observations` knobs (C8 deterministic cluster gate).
struct ObservationParams {
    dataset: String,
    url: String,
    ns: String,
    db: String,
    user: String,
    pass: String,
    out: Option<String>,
}

/// `ibis eval decisions` knobs (D11 calibration runner).
struct DecisionParams {
    dataset: String,
    min_agreement: f64,
    /// `ollama` | `openai_compat`.
    provider: String,
    model: String,
    url: String,
    api_key: String,
    auto_threshold: f64,
    escalate_threshold: f64,
    out: Option<String>,
}

pub struct EvalParams {
    dataset: String,
    min_recall_5: f64,
    url: String,
    ns: String,
    db: String,
    user: String,
    pass: String,
    embedder: String,
    ollama_url: String,
    /// Channel fusion under test (additive|rrf — A2 validation).
    fusion: String,
    /// Query expansion under test (off|symbol_variant — A4).
    query_expansion: String,
    /// Reranker under test (off|local — A3).
    rerank: String,
    /// Local chat model serving the reranker when `--rerank local`.
    rerank_model: String,
    /// RRF smoothing constant k (A2 default 60; the eval sweeps it).
    rrf_k: f64,
    /// Embedding dimension used to build the golden estate on a greenfield
    /// eval DB (WQ-8 R3; default 768 — the legacy dimension).
    dimensions: usize,
    /// Whether `--dimensions` was passed explicitly (a conflicting explicit
    /// value is rejected when the store already records a dimension).
    dimensions_explicit: bool,
    seed: bool,
    out: Option<String>,
}

/// Parses `retrieval --dataset <path> [flags]` (the `eval` token is already
/// consumed by the dispatch). Usage errors exit 2 via [`run_eval_cli`].
fn parse_retrieval_args(args: &[String]) -> Result<EvalParams, String> {
    if args.first().map(String::as_str) != Some("retrieval") {
        return Err(
            "unknown eval target (expected: ibis eval retrieval --dataset <path>)".to_string(),
        );
    }
    let mut params = EvalParams {
        dataset: String::new(),
        min_recall_5: 0.0,
        url: std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_SURREAL_URL.into()),
        ns: "ibis_eval".to_string(),
        db: "retrieval_golden".to_string(),
        user: "root".to_string(),
        pass: "root".to_string(),
        embedder: "auto".to_string(),
        ollama_url: DEFAULT_OLLAMA_URL.to_string(),
        fusion: "additive".to_string(),
        query_expansion: "symbol_variant".to_string(),
        rerank: "off".to_string(),
        rerank_model: DEFAULT_RERANK_MODEL.to_string(),
        rrf_k: 60.0,
        dimensions: ibis_core::config::DEFAULT_EMBEDDING_DIMENSIONS,
        dimensions_explicit: false,
        seed: true,
        out: None,
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--dataset" => params.dataset = value(&mut i, "--dataset")?,
            "--min-recall-5" => {
                params.min_recall_5 = value(&mut i, "--min-recall-5")?
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| "--min-recall-5 must be a number".to_string())?
            }
            "--url" => params.url = value(&mut i, "--url")?,
            "--ns" => params.ns = value(&mut i, "--ns")?,
            "--db" => params.db = value(&mut i, "--db")?,
            "--user" => params.user = value(&mut i, "--user")?,
            "--pass" => params.pass = value(&mut i, "--pass")?,
            "--embedder" => {
                let v = value(&mut i, "--embedder")?;
                if !matches!(v.as_str(), "auto" | "offline" | "ollama") {
                    return Err("--embedder must be auto|offline|ollama".to_string());
                }
                params.embedder = v;
            }
            "--ollama-url" => params.ollama_url = value(&mut i, "--ollama-url")?,
            "--fusion" => {
                let v = value(&mut i, "--fusion")?;
                if !matches!(v.as_str(), "additive" | "rrf") {
                    return Err("--fusion must be additive|rrf".to_string());
                }
                params.fusion = v;
            }
            "--query-expansion" => {
                let v = value(&mut i, "--query-expansion")?;
                if !matches!(v.as_str(), "off" | "symbol_variant") {
                    return Err("--query-expansion must be off|symbol_variant".to_string());
                }
                params.query_expansion = v;
            }
            "--rerank" => {
                let v = value(&mut i, "--rerank")?;
                if !matches!(v.as_str(), "off" | "local") {
                    return Err("--rerank must be off|local".to_string());
                }
                params.rerank = v;
            }
            "--rerank-model" => params.rerank_model = value(&mut i, "--rerank-model")?,
            "--rrf-k" => {
                params.rrf_k = value(&mut i, "--rrf-k")?
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| "--rrf-k must be a positive number".to_string())?;
                if params.rrf_k <= 0.0 {
                    return Err("--rrf-k must be a positive number".to_string());
                }
            }
            "--no-seed" => params.seed = false,
            "--dimensions" => {
                let raw = value(&mut i, "--dimensions")?;
                let parsed = raw
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "--dimensions must be a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--dimensions must be a positive integer".to_string());
                }
                params.dimensions = parsed;
                params.dimensions_explicit = true;
            }
            "--out" => params.out = Some(value(&mut i, "--out")?),
            other => return Err(format!("unknown eval flag: {other}")),
        }
        i += 1;
    }
    if params.dataset.is_empty() {
        return Err("--dataset <path> is required".to_string());
    }
    Ok(params)
}

/// Parses `decisions --dataset <path> [flags]` (D11 calibration runner).
fn parse_decisions_args(args: &[String]) -> Result<DecisionParams, String> {
    if args.first().map(String::as_str) != Some("decisions") {
        return Err(
            "unknown eval target (expected: ibis eval decisions --dataset <path>)".to_string(),
        );
    }
    let mut dataset = String::new();
    let mut min_agreement = 0.0;
    let mut provider = "ollama".to_string();
    let mut model: Option<String> = None;
    let mut url: Option<String> = None;
    let mut api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    let mut auto_threshold = ibis_ai::decide::DEFAULT_AUTO_THRESHOLD;
    let mut escalate_threshold = ibis_ai::decide::DEFAULT_ESCALATE_THRESHOLD;
    let mut out = None;
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--dataset" => dataset = value(&mut i, "--dataset")?,
            "--min-agreement" => {
                min_agreement =
                    parse_unit_interval(&value(&mut i, "--min-agreement")?, "--min-agreement")?
            }
            "--provider" => {
                let v = value(&mut i, "--provider")?;
                if !matches!(v.as_str(), "ollama" | "openai_compat") {
                    return Err("--provider must be ollama|openai_compat".to_string());
                }
                provider = v;
            }
            "--model" => model = Some(value(&mut i, "--model")?),
            "--url" => url = Some(value(&mut i, "--url")?),
            "--api-key" => api_key = value(&mut i, "--api-key")?,
            "--auto-threshold" => {
                auto_threshold =
                    parse_unit_interval(&value(&mut i, "--auto-threshold")?, "--auto-threshold")?
            }
            "--escalate-threshold" => {
                escalate_threshold = parse_unit_interval(
                    &value(&mut i, "--escalate-threshold")?,
                    "--escalate-threshold",
                )?
            }
            "--out" => out = Some(value(&mut i, "--out")?),
            other => return Err(format!("unknown eval flag: {other}")),
        }
        i += 1;
    }
    if dataset.is_empty() {
        return Err("--dataset <path> is required".to_string());
    }
    if escalate_threshold > auto_threshold {
        return Err("--escalate-threshold must not exceed --auto-threshold".to_string());
    }
    let model = match model {
        Some(model) if !model.trim().is_empty() => model,
        _ if provider == "ollama" => DEFAULT_DECIDE_MODEL.to_string(),
        _ => {
            return Err(
                "--model is required for --provider openai_compat (e.g. --model qwen3.8-27b)"
                    .to_string(),
            )
        }
    };
    let url = url.unwrap_or_else(|| {
        if provider == "openai_compat" {
            DEFAULT_OPENAI_COMPAT_URL.to_string()
        } else {
            DEFAULT_DECIDE_OLLAMA_URL.to_string()
        }
    });
    Ok(DecisionParams {
        dataset,
        min_agreement,
        provider,
        model,
        url,
        api_key,
        auto_threshold,
        escalate_threshold,
        out,
    })
}

fn parse_unit_interval(value: &str, name: &str) -> Result<f64, String> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("{name} must be a number"))?;
    if !(0.0..=1.0).contains(&parsed) {
        return Err(format!("{name} must be in [0, 1]"));
    }
    Ok(parsed)
}

/// Parses `observations --dataset <path> [flags]` (C8 deterministic gate).
fn parse_observations_args(args: &[String]) -> Result<ObservationParams, String> {
    if args.first().map(String::as_str) != Some("observations") {
        return Err(
            "unknown eval target (expected: ibis eval observations --dataset <path>)".to_string(),
        );
    }
    let mut params = ObservationParams {
        dataset: String::new(),
        url: std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_SURREAL_URL.into()),
        ns: "ibis_eval".to_string(),
        db: "observations_golden".to_string(),
        user: "root".to_string(),
        pass: "root".to_string(),
        out: None,
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--dataset" => params.dataset = value(&mut i, "--dataset")?,
            "--url" => params.url = value(&mut i, "--url")?,
            "--ns" => params.ns = value(&mut i, "--ns")?,
            "--db" => params.db = value(&mut i, "--db")?,
            "--user" => params.user = value(&mut i, "--user")?,
            "--pass" => params.pass = value(&mut i, "--pass")?,
            "--out" => params.out = Some(value(&mut i, "--out")?),
            other => return Err(format!("unknown eval flag: {other}")),
        }
        i += 1;
    }
    if params.dataset.is_empty() {
        return Err("--dataset <path> is required".to_string());
    }
    Ok(params)
}

/// Parses `dynamics --dataset <path> [--out <path>]` (WQ-9 T5.1, offline).
fn parse_dynamics_args(args: &[String]) -> Result<DynamicsParams, String> {
    if args.first().map(String::as_str) != Some("dynamics") {
        return Err(
            "unknown eval target (expected: ibis eval dynamics --dataset <path>)".to_string(),
        );
    }
    let mut params = DynamicsParams {
        dataset: String::new(),
        out: None,
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--dataset" => params.dataset = value(&mut i, "--dataset")?,
            "--out" => params.out = Some(value(&mut i, "--out")?),
            other => return Err(format!("unknown eval flag: {other}")),
        }
        i += 1;
    }
    if params.dataset.is_empty() {
        return Err("--dataset <path> is required".to_string());
    }
    Ok(params)
}

fn parse_eval_args(args: &[String]) -> Result<EvalTarget, String> {
    match args.first().map(String::as_str) {
        Some("retrieval") => Ok(EvalTarget::Retrieval(parse_retrieval_args(args)?)),
        Some("decisions") => Ok(EvalTarget::Decisions(parse_decisions_args(args)?)),
        Some("observations") => Ok(EvalTarget::Observations(parse_observations_args(args)?)),
        Some("dynamics") => Ok(EvalTarget::Dynamics(parse_dynamics_args(args)?)),
        Some("memory-capture") => Ok(EvalTarget::MemoryCapture(parse_memory_capture_args(args)?)),
        _ => Err(
            "unknown eval target (expected: ibis eval retrieval|decisions|observations|dynamics|memory-capture --dataset <path>)"
                .to_string(),
        ),
    }
}

/// Parses `memory-capture --dataset <path> [flags]` (WQ-12 T2.1).
fn parse_memory_capture_args(args: &[String]) -> Result<MemoryCaptureParams, String> {
    if args.first().map(String::as_str) != Some("memory-capture") {
        return Err(
            "unknown eval target (expected: ibis eval memory-capture --dataset <path>)".to_string(),
        );
    }
    let mut params = MemoryCaptureParams {
        dataset: String::new(),
        provider: "replay".to_string(),
        model: String::new(),
        url: String::new(),
        api_key: std::env::var("OPENAI_API_KEY").unwrap_or_default(),
        replay_dir: None,
        repeat: DEFAULT_REPEAT,
        out: None,
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--dataset" => params.dataset = value(&mut i, "--dataset")?,
            "--provider" => {
                let provider = value(&mut i, "--provider")?;
                if !matches!(provider.as_str(), "ollama" | "openai_compat" | "replay") {
                    return Err("--provider must be ollama|openai_compat|replay".to_string());
                }
                params.provider = provider;
            }
            "--model" => params.model = value(&mut i, "--model")?,
            "--url" => params.url = value(&mut i, "--url")?,
            "--api-key" => params.api_key = value(&mut i, "--api-key")?,
            "--replay-dir" => params.replay_dir = Some(value(&mut i, "--replay-dir")?),
            "--repeat" => {
                let raw = value(&mut i, "--repeat")?;
                params.repeat = raw
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|repeat| (1..=MAX_REPEAT).contains(repeat))
                    .ok_or_else(|| format!("--repeat must be an integer in [1, {MAX_REPEAT}]"))?;
            }
            "--out" => params.out = Some(value(&mut i, "--out")?),
            other => return Err(format!("unknown eval flag: {other}")),
        }
        i += 1;
    }
    if params.dataset.is_empty() {
        return Err("--dataset <path> is required".to_string());
    }
    if params.provider == "openai_compat" && params.model.trim().is_empty() {
        return Err(
            "--model is required for --provider openai_compat (e.g. --model qwen3.8-27b)"
                .to_string(),
        );
    }
    if params.provider == "openai_compat" && params.url.trim().is_empty() {
        params.url = DEFAULT_OPENAI_COMPAT_URL.to_string();
    }
    if params.provider == "ollama" {
        if params.model.trim().is_empty() {
            params.model = DEFAULT_DECIDE_MODEL.to_string();
        }
        if params.url.trim().is_empty() {
            params.url = DEFAULT_DECIDE_OLLAMA_URL.to_string();
        }
    }
    Ok(params)
}

/// CLI entry: prints errors on stderr and returns the process exit code
/// (0 = pass, 1 = quality gate or all-error run, 2 = usage/setup failure).
pub fn run_eval_cli(args: &[String]) -> i32 {
    match run_eval(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("eval: {e}");
            2
        }
    }
}

fn run_eval(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{EVAL_HELP}");
        return Ok(0);
    }
    let target = parse_eval_args(args)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("tokio runtime: {e}"))?;
    match target {
        EvalTarget::Retrieval(params) => runtime.block_on(run_retrieval_async(params)),
        EvalTarget::Decisions(params) => runtime.block_on(run_decisions_async(params)),
        EvalTarget::Observations(params) => runtime.block_on(run_observations_async(params)),
        EvalTarget::Dynamics(params) => run_dynamics(params),
        EvalTarget::MemoryCapture(params) => runtime.block_on(run_memory_capture_async(params)),
    }
}

/// A3 eval seam: the plain `OllamaProvider` only embeds, the reranker needs
/// a generation half too — the eval composes the embedding provider with the
/// local chat model serving the scoring pass. Embeddings keep the queue/cache
/// semantics of the embedder; generation is a straight delegation.
struct EmbedOllamaGenerateChat {
    embedder: ibis_ai::OllamaProvider,
    generator: ibis_ai::OllamaChatProvider,
}

#[async_trait]
impl AIProvider for EmbedOllamaGenerateChat {
    fn name(&self) -> &str {
        "ollama_embed+ollama_chat"
    }

    async fn is_functional(&self) -> bool {
        self.embedder.is_functional().await && self.generator.is_functional().await
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, AiError> {
        self.embedder.embed_text(text).await
    }

    async fn generate_content(
        &self,
        contents: &[Content],
        config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        self.generator.generate_content(contents, config).await
    }
}

/// Resolves the dimension the retrieval seed must use (WQ-8 R3).
///
/// The store's recorded dimension is authoritative: when present it wins, and
/// an explicit `--dimensions` that disagrees is a usage error (never a silent
/// mismatch — the schema API would reject it later anyway, but the CLI error
/// can name the flag). A greenfield eval DB uses the requested dimension
/// (768 unless `--dimensions` overrides it).
fn resolve_seed_dimension(
    stored: Option<usize>,
    requested: usize,
    requested_explicit: bool,
) -> Result<usize, String> {
    match stored {
        Some(store) if requested_explicit && requested != store => Err(format!(
            "--dimensions {requested} conflicts with the store dimension {store} recorded in \
             system:embedding; re-run without --dimensions (the store dimension wins) or point \
             --db at a fresh database"
        )),
        Some(store) => Ok(store),
        None => Ok(requested),
    }
}

async fn run_retrieval_async(p: EvalParams) -> Result<i32, String> {
    let mut ollama_live = false;
    let embedder: Arc<dyn AIProvider> = match p.embedder.as_str() {
        "offline" => Arc::new(OfflineEmbedder),
        "ollama" => {
            ollama_live = true;
            Arc::new(ibis_ai::OllamaProvider::new(
                DEFAULT_EMBEDDING_MODEL,
                &p.ollama_url,
            ))
        }
        _ => {
            let probe = ibis_ai::OllamaProvider::new(DEFAULT_EMBEDDING_MODEL, &p.ollama_url);
            match probe.embed_text("ibis eval probe").await {
                Ok(_) => {
                    ollama_live = true;
                    Arc::new(probe)
                }
                Err(e) => {
                    eprintln!(
                        "eval: ollama probe failed ({e}); falling back to the offline embedder"
                    );
                    Arc::new(OfflineEmbedder)
                }
            }
        }
    };

    // A3: with `--rerank local` the reranker scores via a local chat model —
    // compose it under the SAME provider the service sees. A non-generating
    // embedder (offline fallback) fail-opens per ask with a warn; flag it so
    // the run is not mistaken for a measured rerank.
    let ai: Arc<dyn AIProvider> = if p.rerank == "local" && ollama_live {
        Arc::new(EmbedOllamaGenerateChat {
            embedder: ibis_ai::OllamaProvider::new(DEFAULT_EMBEDDING_MODEL, &p.ollama_url),
            generator: ibis_ai::OllamaChatProvider::new(&p.rerank_model, &p.ollama_url),
        })
    } else if p.rerank == "local" {
        eprintln!(
            "eval: --rerank local needs the ollama embedder for the scoring pass; \
             the offline embedder fail-opens (order stays fused)"
        );
        embedder
    } else {
        embedder
    };

    let db: Arc<dyn Executor> = Arc::new(
        SurrealDbExecutor::connect(&p.url, &p.ns, &p.db, &p.user, &p.pass)
            .await
            .map_err(|e| format!("connect {} (ns {}, db {}): {e}", p.url, p.ns, p.db))?,
    );

    let seeded = if p.seed {
        // WQ-8 R3: the store's recorded dimension wins; an explicit
        // `--dimensions` that disagrees is rejected before any DDL.
        let stored = ibis_db::schema::read_store_dimension(db.as_ref())
            .await
            .map_err(|e| format!("read store dimension: {e}"))?;
        let dimension = resolve_seed_dimension(stored, p.dimensions, p.dimensions_explicit)?;
        let rows = seed_golden_estate_with_dimension(&db, &ai, dimension).await?;
        tracing::info!("eval: golden estate seeded ({rows} rows, {dimension} dims)");
        true
    } else {
        false
    };

    let dataset = load_dataset(&p.dataset)?;
    let mut service = SearchService::new(Some(db), Some(ai.clone()));
    service.fusion_mode = ibis_search::retrieval_boost::FusionMode::resolve(&p.fusion);
    service.rrf_k = p.rrf_k;
    service.query_expansion =
        ibis_search::retrieval_boost::QueryExpansionMode::resolve(&p.query_expansion);
    service.rerank_mode = ibis_search::rerank::RerankMode::resolve(&p.rerank);
    let service = Arc::new(service);
    let runner = RetrievalEvalRunner::new(service);
    let cases = runner.run(&dataset).await;
    let mut report = build_report(
        &p.dataset,
        &dataset.version,
        ai.name(),
        &p.fusion,
        &p.query_expansion,
        &p.rerank,
        seeded,
        cases,
    );
    // Sweep provenance: the k under test belongs in the report.
    if report.fusion == "rrf" {
        report.rrf_k = Some(p.rrf_k);
    }

    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("report: {e}"))?;
    println!("{json}");
    if let Some(out) = &p.out {
        if let Some(parent) = std::path::Path::new(out).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(out, format!("{json}\n"))
            .map_err(|e| format!("write report {}: {e}", out))?;
    }

    if report.aggregate.cases_ok == 0 {
        eprintln!(
            "eval: all {} cases errored (degraded DB/AI?)",
            report.aggregate.cases
        );
        return Ok(1);
    }
    if report.below_threshold(p.min_recall_5) {
        eprintln!(
            "eval: mean recall@5 {:.3} below threshold {:.3}",
            report.aggregate.recall_at_5, p.min_recall_5
        );
        return Ok(1);
    }
    Ok(0)
}

/// D11 calibration run: one `decide()` call per labeled case against the
/// selected chat provider (Ollama or any OpenAI-compatible endpoint).
async fn run_decisions_async(p: DecisionParams) -> Result<i32, String> {
    let ai: Arc<dyn AIProvider> = match p.provider.as_str() {
        "ollama" => Arc::new(ibis_ai::OllamaChatProvider::new(&p.model, &p.url)),
        "openai_compat" => Arc::new(ibis_ai::OpenAICompatProvider::new(
            &p.url, &p.api_key, &p.model,
        )),
        other => return Err(format!("unsupported provider {other:?}")),
    };
    if !ai.is_functional().await {
        return Err(format!(
            "provider {} is not functional (check --url/--model/--api-key; local servers accept any non-empty placeholder key)",
            p.provider
        ));
    }
    let dataset = load_decision_dataset(&p.dataset)?;
    let runner = DecisionEvalRunner::new(ai.clone());
    let cases = runner.run(&dataset).await;
    let report = build_decision_report(
        &p.dataset,
        &dataset.version,
        &dataset.rubric,
        ai.name(),
        ai.model(),
        p.auto_threshold,
        p.escalate_threshold,
        cases,
    );
    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("report: {e}"))?;
    println!("{json}");
    if let Some(out) = &p.out {
        if let Some(parent) = std::path::Path::new(out).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(out, format!("{json}\n"))
            .map_err(|e| format!("write report {}: {e}", out))?;
    }

    if report.aggregate.cases_ok == 0 {
        eprintln!(
            "eval: all {} decision cases errored (degraded provider?)",
            report.aggregate.cases
        );
        return Ok(1);
    }
    if report.below_threshold(p.min_agreement) {
        eprintln!(
            "eval: agreement {:.3} below threshold {:.3}",
            report.aggregate.agreement, p.min_agreement
        );
        return Ok(1);
    }
    Ok(0)
}

/// C8 deterministic gate: one seeded estate per dataset case over a live
/// engine, reconciled in `Full` mode for every scope. No LLM is involved; the
/// synthesis pass is covered by unit tests.
/// `ibis eval memory-capture`: the WQ-12 extraction gate. The `replay`
/// provider is deterministic and CI-safe; the live providers run the real
/// model and apply the precision/noise/secret/token gates.
async fn run_memory_capture_async(p: MemoryCaptureParams) -> Result<i32, String> {
    let dataset = load_memory_capture_dataset(&p.dataset)?;
    let base = std::path::Path::new(&p.dataset)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let model: Box<dyn SessionExtractModel> = match p.provider.as_str() {
        "ollama" => {
            let ai: Arc<dyn AIProvider> =
                Arc::new(ibis_ai::OllamaChatProvider::new(&p.model, &p.url));
            if !ai.is_functional().await {
                return Err(
                    "provider ollama is not functional (check --url/--model; local servers accept any non-empty placeholder key)"
                        .to_string(),
                );
            }
            Box::new(AiSessionExtractModel::new(ai))
        }
        "openai_compat" => {
            let ai: Arc<dyn AIProvider> = Arc::new(ibis_ai::OpenAICompatProvider::new(
                &p.url, &p.api_key, &p.model,
            ));
            if !ai.is_functional().await {
                return Err(
                    "provider openai_compat is not functional (check --url/--model/--api-key)"
                        .to_string(),
                );
            }
            Box::new(AiSessionExtractModel::new(ai))
        }
        "replay" => {
            let dir = p
                .replay_dir
                .as_ref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| base.join("replay"));
            Box::new(ReplaySessionExtractModel::from_dir(dir)?)
        }
        other => return Err(format!("unsupported provider {other:?}")),
    };
    let policy = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "hybrid".to_string(),
        ..Default::default()
    });
    let mut runs = Vec::with_capacity(p.repeat);
    for run in 1..=p.repeat {
        let cases = run_memory_capture_cases(&dataset, base, model.as_ref(), &policy).await;
        if p.repeat > 1 {
            eprintln!(
                "eval: memory-capture run {run}/{} complete ({} case(s))",
                p.repeat,
                cases.len()
            );
        }
        runs.push(cases);
    }
    let report = build_memory_capture_aggregate_report(
        &p.dataset,
        &dataset.rubric,
        &p.provider,
        &model.name(),
        runs,
    );
    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("report: {e}"))?;
    println!("{json}");
    if let Some(out) = &p.out {
        if let Some(parent) = std::path::Path::new(out).parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create report directory {}: {e}", parent.display()))?;
        }
        std::fs::write(out, &json).map_err(|e| format!("write report {out}: {e}"))?;
    }
    Ok(if report.pass { 0 } else { 1 })
}

async fn run_observations_async(p: ObservationParams) -> Result<i32, String> {
    let db: Arc<dyn Executor> = Arc::new(
        SurrealDbExecutor::connect(&p.url, &p.ns, &p.db, &p.user, &p.pass)
            .await
            .map_err(|e| format!("connect {} (ns {}, db {}): {e}", p.url, p.ns, p.db))?,
    );
    // WQ-8 D6: honor the store's recorded dimension; a greenfield eval DB
    // starts at the legacy 768 default.
    let dimension = ibis_db::schema::read_store_dimension(db.as_ref())
        .await
        .map_err(|e| format!("read store dimension: {e}"))?
        .unwrap_or(ibis_core::config::DEFAULT_EMBEDDING_DIMENSIONS);
    ibis_db::schema::init_schema_with_dimension(db.as_ref(), dimension)
        .await
        .map_err(|e| format!("init schema: {e}"))?;
    let dataset = load_observations_dataset(&p.dataset)?;
    let settings = ibis_search::memory::observations::ObservationSettings::from_config(
        &ibis_core::config::ObservationsConfig::default(),
    );
    let runner = ObservationEvalRunner::new(db.clone(), settings);
    let cases = runner.run(&dataset).await;
    let report = build_observations_report(&p.dataset, &dataset, cases);
    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("report: {e}"))?;
    println!("{json}");
    if let Some(out) = &p.out {
        if let Some(parent) = std::path::Path::new(out).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(out, format!("{json}\n"))
            .map_err(|e| format!("write report {}: {e}", out))?;
    }

    if report.aggregate.failures > 0 {
        eprintln!(
            "eval: {} of {} observation cases failed",
            report.aggregate.failures, report.aggregate.cases
        );
        return Ok(1);
    }
    Ok(0)
}

/// WQ-9 T5.1: deterministic dynamics eval (offline; no DB, no LLM).
fn run_dynamics(p: DynamicsParams) -> Result<i32, String> {
    let dataset = load_dynamics_dataset(&p.dataset)?;
    let mut report = DynamicsEvalRunner::default().run(&dataset);
    report.dataset = p.dataset.clone();
    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("report: {e}"))?;
    println!("{json}");
    if let Some(out) = &p.out {
        if let Some(parent) = std::path::Path::new(out).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(out, format!("{json}\n")).map_err(|e| format!("write report {out}: {e}"))?;
    }
    let failures = report.gate_failures();
    if !failures.is_empty() {
        eprintln!("eval: dynamics gates failed: {}", failures.join("; "));
        return Ok(1);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn retrieval(list: &[&str]) -> Result<EvalParams, String> {
        match parse_eval_args(&args(list))? {
            EvalTarget::Retrieval(params) => Ok(params),
            EvalTarget::Decisions(_)
            | EvalTarget::Observations(_)
            | EvalTarget::Dynamics(_)
            | EvalTarget::MemoryCapture(_) => {
                panic!("expected the retrieval target")
            }
        }
    }

    fn decisions(list: &[&str]) -> Result<DecisionParams, String> {
        match parse_eval_args(&args(list))? {
            EvalTarget::Decisions(params) => Ok(params),
            EvalTarget::Retrieval(_)
            | EvalTarget::Observations(_)
            | EvalTarget::Dynamics(_)
            | EvalTarget::MemoryCapture(_) => {
                panic!("expected the decisions target")
            }
        }
    }

    fn observations(list: &[&str]) -> Result<ObservationParams, String> {
        match parse_eval_args(&args(list))? {
            EvalTarget::Observations(params) => Ok(params),
            EvalTarget::Retrieval(_)
            | EvalTarget::Decisions(_)
            | EvalTarget::Dynamics(_)
            | EvalTarget::MemoryCapture(_) => {
                panic!("expected the observations target")
            }
        }
    }

    fn dynamics(list: &[&str]) -> Result<DynamicsParams, String> {
        match parse_eval_args(&args(list))? {
            EvalTarget::Dynamics(params) => Ok(params),
            EvalTarget::Retrieval(_)
            | EvalTarget::Decisions(_)
            | EvalTarget::Observations(_)
            | EvalTarget::MemoryCapture(_) => {
                panic!("expected the dynamics target")
            }
        }
    }

    fn memory_capture(list: &[&str]) -> Result<MemoryCaptureParams, String> {
        match parse_eval_args(&args(list))? {
            EvalTarget::MemoryCapture(params) => Ok(params),
            EvalTarget::Retrieval(_)
            | EvalTarget::Decisions(_)
            | EvalTarget::Observations(_)
            | EvalTarget::Dynamics(_) => {
                panic!("expected the memory-capture target")
            }
        }
    }

    #[test]
    fn parse_requires_target_and_dataset() {
        assert_eq!(
            parse_eval_args(&args(&[])).err(),
            Some(
                "unknown eval target (expected: ibis eval retrieval|decisions|observations|dynamics|memory-capture --dataset <path>)"
                    .to_string()
            )
        );
        assert!(retrieval(&["retrieval"]).is_err());
        assert!(retrieval(&["retrieval", "--dataset", "d.yaml"]).is_ok());
        assert!(decisions(&["decisions"]).is_err());
        assert!(decisions(&["decisions", "--dataset", "d.yaml"]).is_ok());
        assert!(observations(&["observations"]).is_err());
        assert!(observations(&["observations", "--dataset", "d.yaml"]).is_ok());
        assert!(dynamics(&["dynamics"]).is_err());
        assert!(dynamics(&["dynamics", "--dataset", "d.yaml"]).is_ok());
    }

    #[test]
    fn parse_dynamics_flags_and_defaults() {
        let p = dynamics(&["dynamics", "--dataset", "d.yaml"]).expect("parse");
        assert_eq!(p.dataset, "d.yaml");
        assert!(p.out.is_none());
        let p = dynamics(&["dynamics", "--dataset", "d.yaml", "--out", "r.json"]).expect("parse");
        assert_eq!(p.out.as_deref(), Some("r.json"));
        assert!(dynamics(&["dynamics"]).is_err());
        assert!(dynamics(&["dynamics", "--dataset"]).is_err());
        assert!(dynamics(&["dynamics", "--dataset", "d.yaml", "--wat"]).is_err());
    }

    #[test]
    fn parse_memory_capture_flags_and_defaults() {
        assert!(memory_capture(&["memory-capture"]).is_err());
        let p = memory_capture(&["memory-capture", "--dataset", "d.yaml"]).expect("parse");
        assert_eq!(p.provider, "replay");
        assert!(p.model.is_empty());
        assert!(p.replay_dir.is_none());
        assert_eq!(p.repeat, DEFAULT_REPEAT);
        assert_eq!(p.repeat, 1);

        let p = memory_capture(&[
            "memory-capture",
            "--dataset",
            "d.yaml",
            "--provider",
            "openai_compat",
            "--model",
            "deepseek-ai/DeepSeek-V4.1-Flash-1017",
            "--url",
            "https://api.deepinfra.com/v1/openai",
            "--api-key",
            "local",
            "--out",
            "r.json",
        ])
        .expect("parse");
        assert_eq!(p.provider, "openai_compat");
        assert_eq!(p.url, "https://api.deepinfra.com/v1/openai");
        assert_eq!(p.out.as_deref(), Some("r.json"));

        assert!(memory_capture(&[
            "memory-capture",
            "--dataset",
            "d.yaml",
            "--provider",
            "openai_compat",
        ])
        .is_err());
        assert!(memory_capture(&[
            "memory-capture",
            "--dataset",
            "d.yaml",
            "--provider",
            "bogus",
        ])
        .is_err());
    }

    #[test]
    fn parse_memory_capture_repeat_bounds() {
        let p = memory_capture(&["memory-capture", "--dataset", "d.yaml", "--repeat", "3"])
            .expect("parse");
        assert_eq!(p.repeat, 3);

        let p = memory_capture(&[
            "memory-capture",
            "--dataset",
            "d.yaml",
            "--repeat",
            &MAX_REPEAT.to_string(),
        ])
        .expect("parse");
        assert_eq!(p.repeat, MAX_REPEAT);

        for bad in ["0", "-1", "11", "abc", "1.5", ""] {
            let err = memory_capture(&["memory-capture", "--dataset", "d.yaml", "--repeat", bad])
                .expect_err("must reject the repeat value");
            assert!(err.contains("--repeat"), "{err}");
        }
        assert!(memory_capture(&["memory-capture", "--dataset", "d.yaml", "--repeat",]).is_err());
    }

    #[test]
    fn help_documents_the_repeat_semantics() {
        assert!(EVAL_HELP.contains(&format!("--repeat <1-{MAX_REPEAT}>")));
        assert!(EVAL_HELP.contains("MEDIAN"));
        assert!(EVAL_HELP.contains("EVERY run"));
        assert_eq!(
            run_eval(&args(&["memory-capture", "--help"])),
            Ok(0),
            "help is not a usage error"
        );
    }

    #[test]
    fn parse_observation_flags_and_defaults() {
        let p = observations(&["observations", "--dataset", "d.yaml"]).expect("parse");
        assert_eq!(p.ns, "ibis_eval");
        assert_eq!(p.db, "observations_golden");
        assert_eq!(p.user, "root");
        assert_eq!(p.pass, "root");

        let p = observations(&[
            "observations",
            "--dataset",
            "d.yaml",
            "--url",
            "ws://127.0.0.1:39000",
            "--db",
            "custom",
            "--out",
            "o.json",
        ])
        .expect("parse");
        assert_eq!(p.url, "ws://127.0.0.1:39000");
        assert_eq!(p.db, "custom");
        assert_eq!(p.out.as_deref(), Some("o.json"));

        assert!(observations(&["observations", "--dataset", "d.yaml", "--wat"]).is_err());
        assert!(observations(&["observations", "--dataset"]).is_err());
    }

    #[test]
    fn parse_flags_and_errors() {
        let p = retrieval(&[
            "retrieval",
            "--dataset",
            "d.yaml",
            "--min-recall-5",
            "0.4",
            "--embedder",
            "offline",
            "--no-seed",
            "--out",
            "r.json",
            "--db",
            "custom",
            "--fusion",
            "rrf",
        ])
        .expect("parse");
        assert_eq!(p.min_recall_5, 0.4);
        assert_eq!(p.embedder, "offline");
        assert!(!p.seed);
        assert_eq!(p.out.as_deref(), Some("r.json"));
        assert_eq!(p.db, "custom");
        assert_eq!(p.ns, "ibis_eval");
        assert_eq!(p.fusion, "rrf");

        let rerank_p = retrieval(&[
            "retrieval",
            "--dataset",
            "d.yaml",
            "--rerank",
            "local",
            "--rerank-model",
            "gemma4:12b",
        ])
        .expect("parse");
        assert_eq!(rerank_p.rerank, "local");
        assert_eq!(rerank_p.rerank_model, "gemma4:12b");
        assert_eq!(
            retrieval(&["retrieval", "--dataset", "d.yaml"])
                .unwrap()
                .rerank,
            "off"
        );

        assert!(retrieval(&["retrieval", "--embedder", "bogus"]).is_err());
        assert!(retrieval(&["retrieval", "--min-recall-5", "abc"]).is_err());
        assert!(retrieval(&["retrieval", "--url"]).is_err());
        assert!(retrieval(&["retrieval", "--fusion", "bogus"]).is_err());
        assert!(retrieval(&["retrieval", "--rerank", "bogus"]).is_err());
        assert!(retrieval(&["retrieval", "--wat"]).is_err());
    }

    #[test]
    fn parse_dimensions_flag_and_defaults() {
        let p = retrieval(&["retrieval", "--dataset", "d.yaml"]).expect("parse");
        assert_eq!(
            p.dimensions,
            ibis_core::config::DEFAULT_EMBEDDING_DIMENSIONS
        );
        assert_eq!(p.dimensions, 768, "legacy default stays 768");
        assert!(!p.dimensions_explicit);

        let p = retrieval(&["retrieval", "--dataset", "d.yaml", "--dimensions", "1024"])
            .expect("parse");
        assert_eq!(p.dimensions, 1024);
        assert!(p.dimensions_explicit);

        assert_eq!(
            retrieval(&["retrieval", "--dataset", "d.yaml", "--dimensions", "0"]).err(),
            Some("--dimensions must be a positive integer".to_string())
        );
        assert!(retrieval(&["retrieval", "--dataset", "d.yaml", "--dimensions", "abc"]).is_err());
        assert!(retrieval(&["retrieval", "--dataset", "d.yaml", "--dimensions", "-1"]).is_err());
        assert!(retrieval(&["retrieval", "--dataset", "d.yaml", "--dimensions"]).is_err());
    }

    #[test]
    fn seed_dimension_resolution_prefers_the_store() {
        // Greenfield: the requested dimension (768 by default) is used.
        assert_eq!(resolve_seed_dimension(None, 768, false), Ok(768));
        assert_eq!(resolve_seed_dimension(None, 1024, true), Ok(1024));
        // Recorded store dimension wins over the implicit default…
        assert_eq!(resolve_seed_dimension(Some(1024), 768, false), Ok(1024));
        // …and over an explicit value equal to it.
        assert_eq!(resolve_seed_dimension(Some(1024), 1024, true), Ok(1024));
        // An explicit conflicting value is rejected with an actionable error.
        let err = resolve_seed_dimension(Some(1024), 768, true).expect_err("conflict");
        assert!(err.contains("--dimensions 768"), "{err}");
        assert!(err.contains("store dimension 1024"), "{err}");
        assert!(err.contains("fresh database"), "{err}");
    }

    #[test]
    fn parse_decision_flags_and_defaults() {
        let p = decisions(&["decisions", "--dataset", "cases.yaml"]).expect("parse");
        assert_eq!(p.provider, "ollama");
        assert_eq!(p.model, DEFAULT_DECIDE_MODEL);
        assert_eq!(p.url, DEFAULT_DECIDE_OLLAMA_URL);
        assert_eq!(p.min_agreement, 0.0);
        assert_eq!(p.auto_threshold, ibis_ai::decide::DEFAULT_AUTO_THRESHOLD);
        assert_eq!(
            p.escalate_threshold,
            ibis_ai::decide::DEFAULT_ESCALATE_THRESHOLD
        );

        let p = decisions(&[
            "decisions",
            "--dataset",
            "cases.yaml",
            "--provider",
            "openai_compat",
            "--url",
            "http://127.0.0.1:8080/v1",
            "--model",
            "qwen3.8-27b",
            "--api-key",
            "local",
            "--min-agreement",
            "0.8",
            "--auto-threshold",
            "0.8",
            "--escalate-threshold",
            "0.3",
            "--out",
            "r.json",
        ])
        .expect("parse");
        assert_eq!(p.provider, "openai_compat");
        assert_eq!(p.model, "qwen3.8-27b");
        assert_eq!(p.url, "http://127.0.0.1:8080/v1");
        assert_eq!(p.api_key, "local");
        assert_eq!(p.min_agreement, 0.8);
        assert_eq!(p.auto_threshold, 0.8);
        assert_eq!(p.escalate_threshold, 0.3);
        assert_eq!(p.out.as_deref(), Some("r.json"));
    }

    #[test]
    fn parse_decision_errors() {
        assert!(decisions(&["decisions", "--provider", "bogus", "--dataset", "d.yaml"]).is_err());
        assert!(decisions(&[
            "decisions",
            "--dataset",
            "d.yaml",
            "--provider",
            "openai_compat"
        ])
        .is_err());
        assert!(
            decisions(&["decisions", "--dataset", "d.yaml", "--min-agreement", "1.5"]).is_err()
        );
        assert!(decisions(&[
            "decisions",
            "--dataset",
            "d.yaml",
            "--auto-threshold",
            "abc"
        ])
        .is_err());
        assert!(decisions(&[
            "decisions",
            "--dataset",
            "d.yaml",
            "--auto-threshold",
            "0.4",
            "--escalate-threshold",
            "0.7"
        ])
        .is_err());
        assert!(decisions(&["decisions", "--dataset", "d.yaml", "--wat"]).is_err());
    }
}
