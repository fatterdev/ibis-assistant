//! Settings engine.
//!
//! Probes local hardware (Ollama reachability + system GPU), derives the
//! model tier, builds UI/wizard recommendations, and applies user choices to
//! the config (with a diff summary). All doc comments note the original source.
//!
//! F-003: the original GPU probe read
//! `Win32_VideoController.AdapterRAM` — a uint32 CIM property capped around
//! 4 GiB, so large-VRAM adapters were misdetect­ed into the wrong tier. The
//! Rust probe reads the 64-bit `HardwareInformation.qwMemorySize` registry
//! value directly (no WMI spawn), keeping `nvidia-smi` as fallback; tier
//! detection is unit-tested with stubbed probes.

use async_trait::async_trait;
use ibis_core::config::{Config, ReasoningConfig};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use crate::gpu::{SystemGpuProbeImpl, NVIDIA_SMI_TIMEOUT, OLLAMA_PROBE_HTTP_TIMEOUT};

/// The local model auto-selection band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    S,
    M,
    L,
    XL,
}

impl Tier {
    /// Scenario: string form (`TierS` == "S", …).
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::S => "S",
            Tier::M => "M",
            Tier::L => "L",
            Tier::XL => "XL",
        }
    }
}

impl Default for Tier {
    /// Scenario: zero-value fallback: the probe always ends with a non-empty tier and
    /// `""` was coerced to `TierS`
    fn default() -> Self {
        Tier::S
    }
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The result of a best-effort hardware probe.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HardwareReport {
    #[serde(rename = "vram_mib")]
    pub vram_mib: i64,
    #[serde(rename = "gpu_name", skip_serializing_if = "String::is_empty", default)]
    pub gpu_name: String,
    /// amd, nvidia, apple, unknown
    #[serde(
        rename = "gpu_vendor",
        skip_serializing_if = "String::is_empty",
        default
    )]
    pub gpu_vendor: String,
    /// ROCm, CUDA, Vulkan, cpu, unknown
    #[serde(
        rename = "ollama_library",
        skip_serializing_if = "String::is_empty",
        default
    )]
    pub ollama_library: String,
    #[serde(rename = "ollama_reachable")]
    pub ollama_reachable: bool,
    #[serde(rename = "cpu_only")]
    pub cpu_only: bool,
    pub tier: Tier,
    #[serde(rename = "recommended_model")]
    pub recommended_model: String,
    #[serde(
        rename = "diagnostic",
        skip_serializing_if = "String::is_empty",
        default
    )]
    pub diagnostic: String,
}

/// TTL for the process-wide detection caches (WQ-8 A11). Short enough that a
/// CLI installed mid-session shows up quickly, long enough that the Settings
/// SPA's repeated GETs do not re-probe the machine on every render.
pub const DETECTION_CACHE_TTL: Duration = Duration::from_secs(10);

/// One-entry, keyed TTL cache used by the detection wrappers (WQ-8 A11).
///
/// Deliberately tiny: one slot per kind of detection and no new dependency. A
/// concurrent miss may compute twice (the lock is never held across an
/// `.await`); the result stays correct, only duplicated work is possible.
pub struct DetectionCache<T> {
    ttl: Duration,
    entry: Mutex<Option<(Instant, String, T)>>,
}

impl<T: Clone> DetectionCache<T> {
    /// New cache with the given time-to-live.
    pub const fn new(ttl: Duration) -> Self {
        DetectionCache {
            ttl,
            entry: Mutex::new(None),
        }
    }

    /// Cached value for `key` when it is younger than the TTL.
    pub fn get(&self, key: &str) -> Option<T> {
        let entry = self.entry.lock().expect("detection cache");
        match entry.as_ref() {
            Some((stored_at, stored_key, value))
                if stored_key == key && stored_at.elapsed() < self.ttl =>
            {
                Some(value.clone())
            }
            _ => None,
        }
    }

    /// Stores `value` under `key`, replacing any previous entry.
    pub fn put(&self, key: String, value: T) {
        *self.entry.lock().expect("detection cache") = Some((Instant::now(), key, value));
    }

    /// Cached value, or `compute()` stored and returned — the synchronous seam
    /// the cache tests drive with a counter.
    pub fn get_or_insert_with<F: FnOnce() -> T>(&self, key: &str, compute: F) -> T {
        if let Some(value) = self.get(key) {
            return value;
        }
        let value = compute();
        self.put(key.to_string(), value.clone());
        value
    }

    /// Drops the cached entry.
    pub fn invalidate(&self) {
        *self.entry.lock().expect("detection cache") = None;
    }
}

/// Hardware/Ollama probe results, keyed by the effective Ollama base URL.
static PROBE_CACHE: DetectionCache<HardwareReport> = DetectionCache::new(DETECTION_CACHE_TTL);
/// Loopback OpenAI-compatible endpoint scan results.
static LOCAL_ENDPOINTS_CACHE: DetectionCache<Vec<String>> =
    DetectionCache::new(DETECTION_CACHE_TTL);

/// One recommended config field with a human reason.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldRec {
    pub path: String,
    pub value: serde_json::Value,
    pub reason: String,
}

/// True when a secret field carries no writable value: empty, the `****`
/// short-secret mask, or the `…tail` mask returned by [`mask_secret`].
pub fn is_masked_secret(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value == "****" || value.starts_with('…')
}

/// The settings-engine output for the UI/wizard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Recommendations {
    pub probe: HardwareReport,
    pub fields: Vec<FieldRec>,
    pub summary: String,
    /// WQ-8: masked endpoint registry (same shape as the API `endpoints`).
    #[serde(default)]
    pub endpoints: Vec<EndpointView>,
    /// WQ-8: onboarding probe. `recommend` fills endpoints/embedding; the API
    /// fills the agent cards asynchronously.
    #[serde(default)]
    pub onboarding: OnboardingProbe,
    /// WQ-8: actionable configuration diagnostics.
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

/// Optional overrides from wizard/GUI. `Option<bool>`
/// fields distinguish "not specified" from explicit `false`.
#[derive(Debug, Clone, Default)]
pub struct UserChoices {
    /// hybrid|ollama|gemini|openai_compat|claude|none
    pub ai_mode: String,
    pub always_smallest_local: bool,
    pub use_cloud_when_no_gpu: Option<bool>,
    pub gemini_key: String,
    pub openai_key: String,
    pub openai_base_url: String,
    pub openai_model: String,
    pub claude_key: String,
    pub claude_model: String,
    /// auto|granite4.1:3b|explicit tag
    pub local_model: String,
    pub discovery_root: String,
    pub logs_root: String,
    pub runtime_mode: String,
    pub working_folder: String,
    pub port: i64,
    pub use_ide_provided_models: Option<bool>,
    pub memory_projection_enabled: Option<bool>,
    /// db_only|stub|in_repo
    pub memory_git_store_personal_claims: String,
}

/// One changed path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub from: String,
    pub to: String,
}

/// Ollama reachability probe result (`probeOllama return tuple).
#[derive(Debug, Clone, Default)]
pub struct OllamaProbeResult {
    pub library: String,
    pub vram_mib: i64,
    pub name: String,
    pub reachable: bool,
}

/// Seam for the Ollama reachability probe — faked in tests (the HTTP call is
/// not injectable; the Rust probe keeps the seam narrow so tier detection is
/// testable end to end).
#[async_trait]
pub trait OllamaProbe: Send + Sync {
    async fn probe(&self, base_url: &str) -> OllamaProbeResult;
}

/// One system-GPU probe result (`probeSystemGPU return tuple).
#[derive(Debug, Clone, Default)]
pub struct GpuInfo {
    pub vram_mib: i64,
    pub name: String,
    /// amd, nvidia, intel, unknown
    pub vendor: String,
}

/// Seam for the system-GPU probe — the F-003 test seam: production reads the
/// Windows registry (64-bit `qwMemorySize`) then `nvidia-smi`; tests stub it
/// with fixed values to pin tier detection.
#[async_trait]
pub trait SystemGpuProbe: Send + Sync {
    async fn probe(&self) -> Option<GpuInfo>;
}

/// Production Ollama probe: `GET {base}/api/version` with a 2s timeout
/// (`probeOllama). Ollama exposes no stable public GPU
/// JSON, so the library is left "unknown" and the system probe fills VRAM.
pub struct HttpOllamaProbe;

#[async_trait]
impl OllamaProbe for HttpOllamaProbe {
    async fn probe(&self, base_url: &str) -> OllamaProbeResult {
        let base = if base_url.trim().is_empty() {
            "http://127.0.0.1:11434"
        } else {
            base_url.trim_end_matches('/')
        };
        let client = match reqwest::Client::builder()
            .timeout(OLLAMA_PROBE_HTTP_TIMEOUT)
            .build()
        {
            Ok(c) => c,
            Err(_) => return OllamaProbeResult::default(),
        };
        match client.get(format!("{base}/api/version")).send().await {
            Ok(resp) if resp.status().as_u16() == 200 => OllamaProbeResult {
                library: "unknown".to_string(),
                reachable: true,
                ..Default::default()
            },
            _ => OllamaProbeResult::default(),
        }
    }
}

/// Default hooks used by [`probe`].
pub struct ProductionProbes;

#[async_trait]
impl OllamaProbe for ProductionProbes {
    async fn probe(&self, base_url: &str) -> OllamaProbeResult {
        HttpOllamaProbe.probe(base_url).await
    }
}

#[async_trait]
impl SystemGpuProbe for ProductionProbes {
    async fn probe(&self) -> Option<GpuInfo> {
        crate::gpu::system_gpu_probe().await
    }
}

/// Gathers hardware + Ollama status (`Probe).
///
/// `ollama_url` may be empty (falls back to `http://127.0.0.1:11434`). The
/// result is cached for [`DETECTION_CACHE_TTL`] per effective URL (WQ-8 A11);
/// the settings POST path calls [`invalidate_detection_cache`] after a
/// successful apply. Use [`probe_with`] for the uncached test seam.
pub async fn probe(ollama_url: &str) -> HardwareReport {
    let key = probe_cache_key(ollama_url);
    if let Some(cached) = PROBE_CACHE.get(&key) {
        return cached;
    }
    let report = probe_with(ollama_url, &ProductionProbes, Some(&ProductionProbes)).await;
    PROBE_CACHE.put(key, report.clone());
    report
}

/// Cache key for [`probe`]: the HTTP probe treats an empty URL as the default
/// loopback endpoint and ignores a trailing slash, so the cache must too.
fn probe_cache_key(ollama_url: &str) -> String {
    let trimmed = ollama_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "http://127.0.0.1:11434".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Drops every cached detection result (WQ-8 A11): the Ollama/hardware probe
/// and the loopback endpoint scan. Called after a settings apply so the next
/// GET reflects the new configuration immediately.
pub fn invalidate_detection_cache() {
    PROBE_CACHE.invalidate();
    LOCAL_ENDPOINTS_CACHE.invalidate();
}

/// Synchronous variant for CLI contexts outside a tokio runtime (the
/// configuration wizard). Must not be called from inside a runtime.
pub fn probe_blocking(ollama_url: &str) -> HardwareReport {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for hardware probe")
        .block_on(probe(ollama_url))
}

/// [`probe`] with injectable hooks — the F-003 test seam.
pub async fn probe_with(
    ollama_url: &str,
    ollama_probe: &dyn OllamaProbe,
    gpu_probe: Option<&dyn SystemGpuProbe>,
) -> HardwareReport {
    let mut rep = HardwareReport::default();

    let ollama = ollama_probe.probe(ollama_url).await;
    if ollama.reachable {
        rep.ollama_reachable = true;
        rep.ollama_library = ollama.library.clone();
        if !ollama.name.is_empty() {
            rep.gpu_name = ollama.name.clone();
        }
        if ollama.vram_mib > 0 {
            rep.vram_mib = ollama.vram_mib;
        }
        let lib = ollama.library.to_lowercase();
        if lib == "cpu" || ollama.library.is_empty() {
            rep.cpu_only = true;
        } else {
            rep.cpu_only = false;
            if lib.contains("rocm") {
                rep.gpu_vendor = "amd".to_string();
            } else if lib.contains("cuda") {
                rep.gpu_vendor = "nvidia".to_string();
            }
        }
    }

    if rep.vram_mib == 0 {
        match gpu_probe {
            Some(gpu_probe) => match gpu_probe.probe().await {
                Some(gpu) if gpu.vram_mib > 0 => {
                    rep.vram_mib = gpu.vram_mib;
                    if rep.gpu_name.is_empty() {
                        rep.gpu_name = gpu.name.clone();
                    }
                    if rep.gpu_vendor.is_empty() {
                        rep.gpu_vendor = gpu.vendor.clone();
                    }
                    // Discrete GPU present but Ollama on CPU
                    if rep.ollama_reachable
                        && (rep.ollama_library.eq_ignore_ascii_case("cpu")
                            || rep.ollama_library.is_empty())
                    {
                        rep.cpu_only = true;
                        rep.diagnostic = "gpu_present_but_ollama_cpu".to_string();
                    } else if !rep.ollama_reachable {
                        // Assume GPU usable until Ollama says otherwise.
                        rep.cpu_only = false;
                    }
                }
                _ => {
                    if !rep.ollama_reachable {
                        rep.cpu_only = true;
                    }
                }
            },
            None => {
                if !rep.ollama_reachable {
                    rep.cpu_only = true;
                }
            }
        }
    }

    rep.tier = tier_for(rep.vram_mib, rep.cpu_only);
    rep.recommended_model = default_model_for_tier(rep.tier);
    rep
}

/// Tier selection ( — the two nested ifs collapse to the
/// same table: CPU-only is always S; otherwise thresholds by VRAM).
pub fn tier_for(vram_mib: i64, cpu_only: bool) -> Tier {
    if cpu_only {
        return Tier::S;
    }
    if vram_mib >= 22 * 1024 {
        Tier::XL
    } else if vram_mib >= 10 * 1024 {
        Tier::L
    } else if vram_mib >= 6 * 1024 {
        Tier::M
    } else {
        Tier::S
    }
}

/// The product default Ollama tag for a tier.
pub fn default_model_for_tier(tier: Tier) -> String {
    match tier {
        Tier::M => "qwen2.5-coder:7b".to_string(),
        Tier::L => "gemma4:12b".to_string(),
        Tier::XL => "muse-glimmer".to_string(),
        Tier::S => "granite4.1:3b".to_string(),
    }
}

/// Picks the Ollama chat model from config + probe.
pub fn resolve_local_model(r: &ReasoningConfig, probe: &HardwareReport) -> String {
    if r.always_smallest_local {
        if let Some(m) = r.model_overrides.get("S").filter(|m| !m.is_empty()) {
            return m.clone();
        }
        return "granite4.1:3b".to_string();
    }
    let model = r.model.trim();
    if !model.is_empty() && !model.eq_ignore_ascii_case("auto") {
        return model.to_string();
    }
    if let Some(m) = r
        .model_overrides
        .get(probe.tier.as_str())
        .filter(|m| !m.is_empty())
    {
        return m.clone();
    }
    default_model_for_tier(probe.tier)
}

/// D10: per-tier local models for task routing. Empty when the local lane is
/// pinned to one model (`model` explicit or `always_smallest_local`), so every
/// tier hint keeps falling back to the default local provider. The default
/// model itself is omitted: the router already falls back to it.
pub fn resolve_tier_models(r: &ReasoningConfig, default_model: &str) -> Vec<(Tier, String)> {
    if r.always_smallest_local {
        return Vec::new();
    }
    let model = r.model.trim();
    if !model.is_empty() && !model.eq_ignore_ascii_case("auto") {
        return Vec::new();
    }
    let mut tiers = Vec::new();
    for tier in [Tier::S, Tier::M, Tier::L, Tier::XL] {
        let model = r
            .model_overrides
            .get(tier.as_str())
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_model_for_tier(tier));
        if model != default_model {
            tiers.push((tier, model));
        }
    }
    tiers
}

/// Builds recommendations from existing config + probe (`Recommend,
/// ). The original version normalized the caller's config in
/// place; the Rust version normalizes a local clone (same output, no hidden
/// mutation).
pub fn recommend(existing: &Config, probe: &HardwareReport) -> Recommendations {
    let mut cfg = existing.clone();
    ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);

    let mut rec = Recommendations {
        probe: probe.clone(),
        fields: Vec::new(),
        summary: String::new(),
        ..Recommendations::default()
    };
    let r = cfg.ai.reasoning.clone();

    let mut provider = r.provider.clone();
    if provider.is_empty() || provider == "gemini" {
        // Suggest hybrid for new UX without forcing apply
        provider = "hybrid".to_string();
        rec.fields.push(FieldRec {
            path: "ai.reasoning.provider".to_string(),
            value: json!("hybrid"),
            reason: "Hybrid is the product default: local for bulk, cloud for hard questions"
                .to_string(),
        });
    }

    let local_model = resolve_local_model(&r, probe);
    rec.fields.push(FieldRec {
        path: "ai.reasoning.resolved_local_model".to_string(),
        value: json!(local_model),
        reason: format!(
            "Tier {} from probe (VRAM≈{} MiB, cpu_only={})",
            probe.tier, probe.vram_mib, probe.cpu_only
        ),
    });

    let primary = r.resolve_cloud_primary();
    if primary.is_empty() {
        rec.fields.push(FieldRec {
            path: "ai.reasoning.routing.cloud_provider".to_string(),
            value: json!("auto"),
            reason:
                "No cloud keys configured yet; hybrid will use local only until you add keys in the wizard or Settings UI"
                    .to_string(),
        });
    } else {
        rec.fields.push(FieldRec {
            path: "ai.reasoning.routing.cloud_provider".to_string(),
            value: json!("auto"),
            reason: format!("Resolved cloud primary: {primary} (from configured keys)"),
        });
    }

    let mut use_cloud = r.routing.use_cloud_when_no_gpu;
    if provider == "hybrid" && r.routing.mode.is_empty() {
        use_cloud = true;
    }
    rec.fields.push(FieldRec {
        path: "ai.reasoning.routing.use_cloud_when_no_gpu".to_string(),
        value: json!(use_cloud),
        reason: "On CPU-only PCs, use the cloud for hard questions".to_string(),
    });

    rec.summary = format!(
        "Tier {} → {}; cloud primary={}; provider={}",
        probe.tier,
        local_model,
        or_empty(&primary, "(none)"),
        provider
    );
    // WQ-8: keep the legacy fields/summary byte-identical and add the
    // registry views. The agent cards stay empty here (detection is async).
    rec.endpoints = endpoint_views(&cfg);
    rec.onboarding = OnboardingProbe {
        ollama: probe.ollama_reachable,
        endpoints: rec.endpoints.clone(),
        agents: Vec::new(),
        embedding: embedding_probe(&cfg, None),
        local_endpoints: Vec::new(),
    };
    rec.diagnostics = diagnostics(&cfg);
    rec
}

fn or_empty<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.is_empty() {
        fallback
    } else {
        s
    }
}

/// Merges user choices into a copy of the existing config (`Apply,
/// ). deep-copied through a JSON round-trip which also
/// dropped the non-serialized `config_loaded`/`config_path` bookkeeping — the
/// Rust port mirrors that by clearing them on the copy. Infallible in Rust
/// (the `error return covered only JSON-marshalling, which cannot fail);
/// the vestigial `probe` parameter was dropped (finding K-07).
pub fn apply(existing: &Config, choices: &UserChoices) -> (Config, Vec<DiffEntry>) {
    let before = existing.ai.reasoning.clone();
    let mut cfg = apply_runtime_choices(existing, choices);

    // WQ-8: the legacy choices are translated into the registry patch first
    // (contracts §2.7), so the wizard/settings write the new format too. A
    // validation failure never blocks the legacy path: the legacy fields below
    // remain the compatibility surface.
    let patch = patch_from_choices(&cfg, choices);
    if !patch.is_empty() {
        if let Ok((patched, _)) = apply_patch(&cfg, &patch) {
            cfg = patched;
        }
    }

    if !choices.ai_mode.is_empty() {
        cfg.ai.reasoning.provider = choices.ai_mode.clone();
    } else if cfg.ai.reasoning.provider.is_empty() {
        cfg.ai.reasoning.provider = "hybrid".to_string();
    }
    cfg.ai.reasoning.model = "auto".to_string();
    let local = choices.local_model.trim().to_string();
    if !local.is_empty() && !local.eq_ignore_ascii_case("auto") {
        if local == "granite4.1:3b" || choices.always_smallest_local {
            cfg.ai.reasoning.always_smallest_local = true;
            cfg.ai.reasoning.model = "auto".to_string();
        } else {
            cfg.ai.reasoning.model = local.clone();
            cfg.ai.reasoning.always_smallest_local = false;
        }
    }
    if choices.always_smallest_local {
        cfg.ai.reasoning.always_smallest_local = true;
    }
    if let Some(use_cloud) = choices.use_cloud_when_no_gpu {
        cfg.ai.reasoning.routing.use_cloud_when_no_gpu = use_cloud;
    } else if cfg.ai.reasoning.provider == "hybrid" {
        cfg.ai.reasoning.routing.use_cloud_when_no_gpu = true;
    }
    cfg.ai.reasoning.context_only_fallback = true;
    cfg.ai.reasoning.routing.cloud_provider = "auto".to_string();

    let gemini_key = choices.gemini_key.trim();
    if !gemini_key.is_empty() {
        let keys = vec![ibis_core::config::GeminiKeyConfig {
            key: gemini_key.to_string(),
            rpm: cfg.gemini_default_rpm,
            owner: "default".to_string(),
            ..Default::default()
        }];
        cfg.ai.reasoning.clouds.gemini.keys = keys.clone();
        cfg.ai.reasoning.keys = keys.clone();
        cfg.gemini_keys = keys;
    }
    let openai_key = choices.openai_key.trim();
    if !openai_key.is_empty() {
        cfg.ai.reasoning.clouds.openai_compat.api_key = openai_key.to_string();
    }
    let openai_base = choices.openai_base_url.trim();
    if !openai_base.is_empty() {
        cfg.ai.reasoning.clouds.openai_compat.base_url = openai_base.to_string();
    }
    let openai_model = choices.openai_model.trim();
    if !openai_model.is_empty() {
        cfg.ai.reasoning.clouds.openai_compat.model = openai_model.to_string();
    }
    let claude_key = choices.claude_key.trim();
    if !claude_key.is_empty() {
        cfg.ai.reasoning.clouds.claude.api_key = claude_key.to_string();
    }
    let claude_model = choices.claude_model.trim();
    if !claude_model.is_empty() {
        cfg.ai.reasoning.clouds.claude.model = claude_model.to_string();
    }
    if let Some(v) = choices.use_ide_provided_models {
        cfg.ai.reasoning.use_ide_provided_models = v;
    }

    ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, cfg.gemini_default_rpm);
    let diff = if before != cfg.ai.reasoning {
        vec![DiffEntry {
            path: "ai.reasoning".to_string(),
            from: "(previous)".to_string(),
            to: "(updated)".to_string(),
        }]
    } else {
        Vec::new()
    };
    (cfg, diff)
}

/// `baseName : basename with normalized separators.
pub(crate) fn base_name(p: &str) -> String {
    let p = p.replace('\\', "/");
    match p.rfind('/') {
        Some(i) if i + 1 < p.len() => p[i + 1..].to_string(),
        _ => p,
    }
}

/// Shows only the last 4 characters (`MaskSecret).
/// Scenario: sliced bytes; the Rust version slices chars so multi-byte secrets stay
/// valid UTF-8 (ASCII behavior identical, incl. the `…` prefix).
pub fn mask_secret(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("…{tail}")
}

// ---------------------------------------------------------------------------
// WQ-8 settings engine (contracts §5.1)
//
// The registry surface: frozen view DTOs (no secrets), a validated patch
// engine with per-field diffs, the onboarding/migration/diagnostics probes and
// the wizard presets. Everything here is pure except the agent detection and
// endpoint-probe helpers, which are explicit `async` calls.
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet};

use ibis_agents::{AgentRegistry, LoginStatus};
use ibis_core::config::{
    is_builtin_agent_backend, validate_agent_backend, validate_embedding_selection,
    validate_endpoint, validate_endpoint_name, validate_fallback_order,
    validate_reasoning_provider, AgentBackendConfig, AgentDelegation, AgentLimits,
    AgentPermissions, EndpointAuth, EndpointConfig, EndpointKind, EndpointModels,
    EndpointValidationContext, GeminiKeyConfig, Redacted, ValidationCode, AGENT_BACKEND_KEYS,
    REASONING_BUILTIN_PROVIDERS,
};

/// One endpoint as the settings API exposes it: secrets masked, the env-var
/// name verbatim (it is a name, not a secret) and an actionable diagnostic.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointView {
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub auth: String,
    pub auth_name: String,
    pub api_key_masked: String,
    pub api_key_set: bool,
    pub api_key_env: String,
    pub api_key_env_set: bool,
    /// Static header values, masked (`***` / `…tail`).
    pub headers: BTreeMap<String, String>,
    pub models: EndpointModels,
    pub dimensions: Option<usize>,
    pub cost: String,
    pub origin: String,
    pub usd_per_mtok_in: Option<f64>,
    pub usd_per_mtok_out: Option<f64>,
    pub backend: String,
    pub available: bool,
    pub diagnostic: String,
}

/// Detection mirror (contracts §4.2) — plain serde DTO.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectionView {
    pub found: bool,
    pub path: String,
    pub version: String,
    pub expected_version: String,
    pub drift: bool,
    pub detail: String,
}

/// Auth-status mirror. `exposed=false` means the SDK does not report auth
/// state; the UI shows the detail instead of "logged out".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthView {
    pub exposed: bool,
    pub authenticated: bool,
    pub identity: String,
    pub plan: String,
    pub detail: String,
}

/// One vendor model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfoView {
    pub id: String,
    pub label: String,
}

/// Vendor-reported usage/quota (never estimated).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageView {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub quota: String,
    pub detail: String,
    /// WQ-8 A6: `device_code|browser|api_key|none`; empty when the vendor does
    /// not report it.
    pub login_mode: String,
}

/// Health-probe mirror.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthView {
    pub healthy: bool,
    pub detail: String,
}

/// Login-flow mirror (status is the frozen snake_case string).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoginFlowView {
    pub id: String,
    pub url: String,
    pub code: String,
    pub code_required: bool,
    pub status: String,
    pub message: String,
    /// WQ-8 A6: `device_code|browser|api_key|none`; empty when the vendor does
    /// not report it.
    pub login_mode: String,
}

impl From<ibis_agents::Detection> for DetectionView {
    fn from(value: ibis_agents::Detection) -> Self {
        DetectionView {
            found: value.found,
            path: value.path,
            version: value.version,
            expected_version: value.expected_version,
            drift: value.drift,
            detail: value.detail,
        }
    }
}

impl From<ibis_agents::AuthStatus> for AuthView {
    fn from(value: ibis_agents::AuthStatus) -> Self {
        AuthView {
            exposed: value.exposed,
            authenticated: value.authenticated,
            identity: value.identity,
            plan: value.plan,
            detail: value.detail,
        }
    }
}

impl From<ibis_agents::ModelInfo> for ModelInfoView {
    fn from(value: ibis_agents::ModelInfo) -> Self {
        ModelInfoView {
            id: value.id,
            label: value.label,
        }
    }
}

impl From<ibis_agents::UsageInfo> for UsageView {
    fn from(value: ibis_agents::UsageInfo) -> Self {
        UsageView {
            requests: value.requests,
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            quota: value.quota,
            detail: value.detail,
            login_mode: value.login_mode,
        }
    }
}

impl From<ibis_agents::HealthReport> for HealthView {
    fn from(value: ibis_agents::HealthReport) -> Self {
        HealthView {
            healthy: value.healthy,
            detail: value.detail,
        }
    }
}

fn login_status_str(status: LoginStatus) -> &'static str {
    match status {
        LoginStatus::Pending => "pending",
        LoginStatus::AwaitingCode => "awaiting_code",
        LoginStatus::Complete => "complete",
        LoginStatus::Failed => "failed",
        LoginStatus::Cancelled => "cancelled",
    }
}

impl From<ibis_agents::LoginFlow> for LoginFlowView {
    fn from(value: ibis_agents::LoginFlow) -> Self {
        LoginFlowView {
            id: value.id,
            url: value.url,
            code: value.code,
            code_required: value.code_required,
            status: login_status_str(value.status).to_string(),
            message: value.message,
            login_mode: value.login_mode,
        }
    }
}

/// One effective agent backend (all six built-ins are always present).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentBackendView {
    pub key: String,
    pub enabled: bool,
    pub binary: String,
    pub url: String,
    pub auto_start: bool,
    pub permissions: AgentPermissions,
    pub limits: AgentLimits,
    pub delegation: AgentDelegation,
    pub detection: Option<DetectionView>,
    pub auth: Option<AuthView>,
    pub models: Vec<ModelInfoView>,
    pub usage: Option<UsageView>,
    pub health: Option<HealthView>,
}

/// Effective embedding selection plus the store's lifetime dimension.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingProbe {
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub dimensions: usize,
    /// Dimension recorded by the store, when the caller can read it.
    pub store_dimension: Option<usize>,
    pub warning: String,
}

/// First-run/onboarding probe (contracts §5.1). In S2 the agent entries carry
/// detection/auth only; models/usage/health are filled by the action routes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnboardingProbe {
    pub ollama: bool,
    pub endpoints: Vec<EndpointView>,
    pub agents: Vec<AgentBackendView>,
    pub embedding: EmbeddingProbe,
    /// WQ-8 A2: local OpenAI-compatible endpoints detected on the well-known
    /// loopback ports (`detect_local_endpoints`). Empty when detection was not
    /// run (legacy payloads and the pure `recommend` path).
    pub local_endpoints: Vec<String>,
}

/// What the in-memory legacy migration would add. Endpoint secrets are
/// masked; the UI applies the migration with the dedicated action.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MigrationPreview {
    pub legacy_found: bool,
    pub endpoints: BTreeMap<String, EndpointConfig>,
    pub warnings: Vec<String>,
}

/// One endpoint upsert/remove operation. `upsert` replaces the entry but
/// preserves write-only secrets (`api_key`, `headers`, Gemini `keys`) when the
/// incoming object leaves them empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointsPatch {
    pub upsert: BTreeMap<String, EndpointConfig>,
    pub remove: Vec<String>,
}

/// One agent-backend upsert/remove operation. Built-in keys cannot be removed;
/// they can be disabled. Partial objects keep the per-key defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentBackendsPatch {
    #[serde(deserialize_with = "deserialize_agent_backend_upserts")]
    pub upsert: BTreeMap<String, AgentBackendConfig>,
    pub remove: Vec<String>,
}

/// Reasoning defaults (`ai.reasoning.provider` / fallback order).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsPatch {
    pub reasoning_provider: Option<String>,
    pub cloud_fallback_order: Option<Vec<String>>,
}

/// Effective embedding selection (`ai.embedding.*`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingPatch {
    /// Empty string clears the endpoint and returns to the legacy path.
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub dimensions: Option<usize>,
    /// Legacy `ai.embedding.provider` (`ollama`, `gemini`, ...). Empty clears
    /// it; the endpoint selection still takes precedence when set.
    pub provider: Option<String>,
    /// Legacy `ai.embedding.url` (Ollama base URL).
    pub url: Option<String>,
    /// Legacy `ai.embedding.auto_start`.
    pub auto_start: Option<bool>,
    /// Legacy `ai.embedding.auto_update`.
    pub auto_update: Option<bool>,
}

/// Gemini multi-key pool (`gemini_keys` and its legacy mirrors
/// `ai.reasoning.keys` / `ai.reasoning.clouds.gemini.keys`).
///
/// The list replaces the pool. A secret that is empty or masked (the API only
/// returns masks) is preserved by matching `owner` first and the row position
/// second against the current pool, so the SPA can round-trip a masked view
/// without ever receiving the real keys.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeminiKeysPatch {
    pub keys: Vec<GeminiKeyConfig>,
}

/// The validated settings patch (contracts §5.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApplyPatch {
    pub endpoints: Option<EndpointsPatch>,
    pub agent_backends: Option<AgentBackendsPatch>,
    pub defaults: Option<DefaultsPatch>,
    pub embedding: Option<EmbeddingPatch>,
    /// Additive WQ-8 A3: the Gemini multi-key pool editor.
    pub gemini_keys: Option<GeminiKeysPatch>,
    /// The indexed project list (repo name/key/path). The Settings UI edits the
    /// whole list; the engine validates it before writing.
    pub projects: Option<ProjectsPatch>,
}

impl ApplyPatch {
    /// True when at least one section is present.
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_none()
            && self.agent_backends.is_none()
            && self.defaults.is_none()
            && self.embedding.is_none()
            && self.gemini_keys.is_none()
            && self.projects.is_none()
    }
}

/// Full-list replacement for `config.projects`. Names must be unique and every
/// row needs a working repo path (the daemon reads that tree).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectsPatch {
    pub replace: Vec<ibis_core::config::ProjectConfig>,
}

/// One validation failure with the frozen code and a corrective action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationError {
    pub code: String,
    pub field: String,
    pub message: String,
    pub action: String,
}

impl From<ibis_core::config::ConfigValidationError> for ValidationError {
    fn from(value: ibis_core::config::ConfigValidationError) -> Self {
        ValidationError {
            code: value.code.as_str().to_string(),
            field: value.field,
            message: value.message,
            action: value.action,
        }
    }
}

fn validation_error(
    code: ValidationCode,
    field: impl Into<String>,
    message: impl Into<String>,
    action: impl Into<String>,
) -> ValidationError {
    ValidationError {
        code: code.as_str().to_string(),
        field: field.into(),
        message: message.into(),
        action: action.into(),
    }
}

/// `deserialize_with` for `agent_backends.upsert`: overlays each object on the
/// per-key defaults so a partial patch keeps the vendor's binary/auto-start
/// and permission defaults.
fn deserialize_agent_backend_upserts<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, AgentBackendConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let raw = BTreeMap::<String, serde_json::Value>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    for (key, overlay) in raw {
        let mut merged =
            serde_json::to_value(AgentBackendConfig::for_key(&key)).map_err(D::Error::custom)?;
        merge_json_value(&mut merged, overlay);
        let backend = serde_json::from_value(merged).map_err(D::Error::custom)?;
        out.insert(key, backend);
    }
    Ok(out)
}

/// Recursively overlays `overlay` on `base` (objects merge, other values
/// replace) — the same rule `ai.agent_backends` deserialization uses.
fn merge_json_value(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(&key) {
                    Some(slot) => merge_json_value(slot, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

/// Process-environment lookup used for credential resolution.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Validation lookup that treats a configured `api_key_env` as present: a
/// settings apply must be able to save an endpoint before the variable is
/// exported in the current process. Availability views use [`process_env`].
fn assume_env(_name: &str) -> Option<String> {
    Some("configured".to_string())
}

/// The explicit `ai.agent_backends` map with the six built-ins materialized
/// (per-key defaults overlaid with user entries).
fn effective_backends(
    explicit: &BTreeMap<String, AgentBackendConfig>,
) -> BTreeMap<String, AgentBackendConfig> {
    let mut out: BTreeMap<String, AgentBackendConfig> = AGENT_BACKEND_KEYS
        .iter()
        .map(|key| ((*key).to_string(), AgentBackendConfig::for_key(key)))
        .collect();
    out.extend(explicit.clone());
    out
}

/// Returns a copy with every endpoint secret masked (used by the GET view and
/// the migration preview; never write this copy back to disk).
pub fn masked_endpoint(endpoint: &EndpointConfig) -> EndpointConfig {
    let mut out = endpoint.clone();
    out.api_key = Redacted::new(mask_secret(endpoint.api_key.get()));
    out.headers = endpoint
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), Redacted::new(mask_secret(value.get()))))
        .collect();
    out.keys = endpoint
        .keys
        .iter()
        .map(|key| GeminiKeyConfig {
            key: mask_secret(&key.key),
            ..key.clone()
        })
        .collect();
    out
}

fn http_dialect(kind: EndpointKind) -> Option<ibis_ai::HttpDialectKind> {
    use ibis_ai::HttpDialectKind;
    Some(match kind {
        EndpointKind::OpenAiChat => HttpDialectKind::OpenAiChat,
        EndpointKind::OpenAiEmbed => HttpDialectKind::OpenAiEmbed,
        EndpointKind::AnthropicMessages => HttpDialectKind::AnthropicMessages,
        EndpointKind::Gemini => HttpDialectKind::Gemini,
        EndpointKind::Ollama => HttpDialectKind::Ollama,
        _ => return None,
    })
}

fn http_auth(endpoint: &EndpointConfig) -> ibis_ai::HttpEndpointAuth {
    use ibis_ai::AuthMode;
    let mut mode = match endpoint.effective_auth() {
        EndpointAuth::None => AuthMode::None,
        EndpointAuth::Bearer => AuthMode::Bearer,
        EndpointAuth::Header => AuthMode::Header,
        EndpointAuth::Query => AuthMode::Query,
    };
    if endpoint.kind() == Some(EndpointKind::AnthropicMessages) && mode != AuthMode::None {
        mode = AuthMode::Header;
    }
    let mut token = if mode == AuthMode::None {
        String::new()
    } else {
        endpoint.resolve_api_key(&process_env).unwrap_or_default()
    };
    if token.is_empty() && endpoint.kind() == Some(EndpointKind::Gemini) {
        token = endpoint
            .keys
            .iter()
            .map(|key| key.key.trim())
            .find(|key| !key.is_empty())
            .unwrap_or_default()
            .to_string();
    }
    let name = match mode {
        AuthMode::Header | AuthMode::Query => endpoint
            .effective_auth_name()
            .unwrap_or_default()
            .to_string(),
        AuthMode::None | AuthMode::Bearer => String::new(),
    };
    ibis_ai::HttpEndpointAuth { mode, token, name }
}

/// Builds the S1 HTTP provider for one endpoint (settings diagnostics/actions).
/// Agent kinds return `None`; use the [`AgentRegistry`] for those.
pub fn http_endpoint_provider(
    name: &str,
    endpoint: &EndpointConfig,
    model: &str,
    dimensions: Option<usize>,
) -> Option<ibis_ai::HttpEndpointProvider> {
    let kind = http_dialect(endpoint.kind()?)?;
    let base_url = endpoint.base_url.trim();
    if base_url.is_empty() {
        return None;
    }
    let config = ibis_ai::HttpEndpointConfig {
        name: name.to_string(),
        kind,
        base_url: base_url.to_string(),
        auth: http_auth(endpoint),
        headers: endpoint
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.get().clone()))
            .collect(),
        model: model.to_string(),
        timeout: std::time::Duration::from_secs(120),
        extra_body: serde_json::Map::new(),
    };
    let provider = ibis_ai::HttpEndpointProvider::new(config);
    Some(match dimensions {
        Some(dimensions) if dimensions > 0 => provider.with_dimensions(Some(dimensions)),
        _ => provider,
    })
}

/// Builds the masked view of one endpoint.
pub fn endpoint_view(cfg: &Config, name: &str, endpoint: &EndpointConfig) -> EndpointView {
    let ctx = EndpointValidationContext::from_ai(&cfg.ai);
    let mut diagnostic = String::new();
    let mut available = true;
    if let Err(err) = validate_endpoint(name, endpoint, &ctx, &assume_env) {
        available = false;
        diagnostic = format!("{} {}", err.message, err.action);
    }
    if endpoint.effective_auth() != EndpointAuth::None
        && endpoint.api_key.get().trim().is_empty()
        && !endpoint.api_key_env.trim().is_empty()
        && process_env(&endpoint.api_key_env).is_none()
    {
        available = false;
        if !diagnostic.is_empty() {
            diagnostic.push(' ');
        }
        diagnostic.push_str(&format!(
            "The environment variable {} is not set in this process.",
            endpoint.api_key_env
        ));
    }
    if endpoint.kind().is_some_and(|kind| kind.is_agent()) {
        let backend = endpoint.effective_backend();
        let enabled = cfg
            .ai
            .effective_agent_backends()
            .get(backend)
            .map(|backend| backend.enabled)
            .unwrap_or(false);
        if !enabled {
            available = false;
            if !diagnostic.is_empty() {
                diagnostic.push(' ');
            }
            diagnostic.push_str(&format!(
                "Agent backend '{backend}' is disabled; enable it in Agents before using this endpoint."
            ));
        }
    }
    EndpointView {
        name: name.to_string(),
        kind: endpoint
            .kind()
            .map(|kind| kind.as_str())
            .unwrap_or("")
            .to_string(),
        base_url: endpoint.base_url.clone(),
        auth: endpoint.effective_auth().as_str().to_string(),
        auth_name: endpoint.effective_auth_name().unwrap_or("").to_string(),
        api_key_masked: mask_secret(endpoint.api_key.get()),
        api_key_set: !endpoint.api_key.get().trim().is_empty(),
        api_key_env: endpoint.api_key_env.clone(),
        api_key_env_set: !endpoint.api_key_env.trim().is_empty()
            && process_env(&endpoint.api_key_env).is_some(),
        headers: endpoint
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), mask_secret(value.get())))
            .collect(),
        models: endpoint.models.clone(),
        dimensions: endpoint.dimensions,
        cost: endpoint.effective_cost().as_str().to_string(),
        origin: endpoint.effective_origin().as_str().to_string(),
        usd_per_mtok_in: endpoint.usd_per_mtok_in,
        usd_per_mtok_out: endpoint.usd_per_mtok_out,
        backend: if endpoint.kind().is_some_and(|kind| kind.is_agent()) {
            endpoint.effective_backend().to_string()
        } else {
            endpoint.backend.clone()
        },
        available,
        diagnostic,
    }
}

/// All endpoints in stable name order.
pub fn endpoint_views(cfg: &Config) -> Vec<EndpointView> {
    cfg.ai
        .endpoints
        .iter()
        .map(|(name, endpoint)| endpoint_view(cfg, name, endpoint))
        .collect()
}

/// The effective embedding probe; `store_dimension` comes from the caller
/// (the settings crate has no DB access).
pub fn embedding_probe(cfg: &Config, store_dimension: Option<usize>) -> EmbeddingProbe {
    let endpoint_name = cfg.ai.embedding.endpoint.trim();
    let endpoint = cfg.ai.endpoints.get(endpoint_name);
    let model = if !cfg.ai.embedding.model.trim().is_empty() {
        cfg.ai.embedding.model.trim().to_string()
    } else {
        endpoint
            .map(|endpoint| endpoint.models.embed.trim().to_string())
            .unwrap_or_default()
    };
    let mut warning = String::new();
    if let Some(store) = store_dimension {
        if store != cfg.ai.embedding.dimensions {
            warning = format!(
                "The store uses {store}-dimensional vectors but ai.embedding.dimensions is {}. This is a lifetime choice: re-embed or restore the previous dimension.",
                cfg.ai.embedding.dimensions
            );
        }
    } else {
        warning = "The store dimension is unknown (no database bound); verify it before changing ai.embedding.dimensions — this is a lifetime choice.".to_string();
    }
    EmbeddingProbe {
        provider: cfg.ai.embedding.provider.clone(),
        endpoint: endpoint_name.to_string(),
        model,
        dimensions: cfg.ai.embedding.dimensions,
        store_dimension,
        warning,
    }
}

/// Conversion from the on-disk agent backend to the runtime settings type.
pub fn backend_settings_from_config(backend: &AgentBackendConfig) -> ibis_agents::BackendSettings {
    fn permission(value: &str, fallback: ibis_agents::Permission) -> ibis_agents::Permission {
        match value.trim() {
            "deny_all" => ibis_agents::Permission::DenyAll,
            "read_only" => ibis_agents::Permission::ReadOnly,
            "ask" => ibis_agents::Permission::Ask,
            "allow" => ibis_agents::Permission::Allow,
            _ => fallback,
        }
    }
    ibis_agents::BackendSettings {
        enabled: backend.enabled,
        binary: backend.binary.clone(),
        url: backend.url.clone(),
        auto_start: backend.auto_start,
        permissions: ibis_agents::Permissions {
            reasoning: permission(
                &backend.permissions.reasoning,
                ibis_agents::Permission::DenyAll,
            ),
            delegation: permission(
                &backend.permissions.delegation,
                ibis_agents::Permission::Ask,
            ),
        },
        limits: ibis_agents::Limits {
            max_concurrent_sessions: backend.limits.max_concurrent_sessions,
            timeout_secs: backend.limits.timeout_secs,
        },
        delegation: ibis_agents::DelegationLimits {
            enabled: backend.delegation.enabled,
            max_turns: backend.delegation.max_turns,
            timeout_secs: backend.delegation.timeout_secs,
        },
    }
}

/// The six-key runtime settings map the [`AgentRegistry`] consumes.
pub fn agent_settings_map(
    ai: &ibis_core::config::AIConfig,
) -> BTreeMap<String, ibis_agents::BackendSettings> {
    ai.effective_agent_backends()
        .iter()
        .map(|(key, backend)| (key.clone(), backend_settings_from_config(backend)))
        .collect()
}

/// One agent card: config + detection/auth (models/usage/health are filled by
/// the action routes).
pub async fn agent_backend_view(
    key: &str,
    backend: &AgentBackendConfig,
    registry: &AgentRegistry,
) -> AgentBackendView {
    let mut view = AgentBackendView {
        key: key.to_string(),
        enabled: backend.enabled,
        binary: backend.binary.clone(),
        url: backend.url.clone(),
        auto_start: backend.auto_start,
        permissions: backend.permissions.clone(),
        limits: backend.limits.clone(),
        delegation: backend.delegation.clone(),
        ..AgentBackendView::default()
    };
    if let Some(adapter) = registry.backend(key) {
        let detection = adapter.detect().await;
        if detection.found {
            view.auth = Some(adapter.auth_status().await.into());
        }
        view.detection = Some(detection.into());
    }
    view
}

/// All six agent cards in contract order.
pub async fn agent_backend_views(cfg: &Config) -> Vec<AgentBackendView> {
    agent_backend_views_with_registry(cfg, None).await
}

/// [`agent_backend_views`] with an injected registry (the API uses this so the
/// same registry seam serves both the cards and the action routes).
pub async fn agent_backend_views_with_registry(
    cfg: &Config,
    registry: Option<&AgentRegistry>,
) -> Vec<AgentBackendView> {
    let owned;
    let registry = match registry {
        Some(registry) => registry,
        None => {
            owned = AgentRegistry::from_settings(&agent_settings_map(&cfg.ai));
            &owned
        }
    };
    let effective = cfg.ai.effective_agent_backends();
    let mut out = Vec::with_capacity(AGENT_BACKEND_KEYS.len());
    for key in AGENT_BACKEND_KEYS {
        if let Some(backend) = effective.get(key) {
            out.push(agent_backend_view(key, backend, registry).await);
        }
    }
    out
}

/// First-run probe: endpoints, the six agent cards and the embedding
/// selection. The caller supplies the store dimension when it can read it.
pub async fn onboarding(
    cfg: &Config,
    ollama_reachable: bool,
    store_dimension: Option<usize>,
) -> OnboardingProbe {
    onboarding_with_registry(cfg, ollama_reachable, store_dimension, None).await
}

/// [`onboarding`] with an injected registry. Local endpoint detection probes
/// the well-known loopback ports; use [`onboarding_with_local_endpoints`] for
/// a deterministic probe (tests, batch jobs).
pub async fn onboarding_with_registry(
    cfg: &Config,
    ollama_reachable: bool,
    store_dimension: Option<usize>,
    registry: Option<&AgentRegistry>,
) -> OnboardingProbe {
    let local_endpoints = detect_local_endpoints().await;
    onboarding_with_local_endpoints(
        cfg,
        ollama_reachable,
        store_dimension,
        registry,
        local_endpoints,
    )
    .await
}

/// [`onboarding_with_registry`] with the detected local endpoints supplied by
/// the caller — the pure seam that keeps unit tests off the network.
pub async fn onboarding_with_local_endpoints(
    cfg: &Config,
    ollama_reachable: bool,
    store_dimension: Option<usize>,
    registry: Option<&AgentRegistry>,
    local_endpoints: Vec<String>,
) -> OnboardingProbe {
    OnboardingProbe {
        ollama: ollama_reachable,
        endpoints: endpoint_views(cfg),
        agents: agent_backend_views_with_registry(cfg, registry).await,
        embedding: embedding_probe(cfg, store_dimension),
        local_endpoints,
    }
}

/// What the legacy→registry migration would add, with masked secrets.
pub fn migration_preview(cfg: &Config) -> MigrationPreview {
    let mut migrated = cfg.clone();
    ibis_core::reasoning::normalize_ai_config(&mut migrated);
    let mut endpoints = BTreeMap::new();
    let mut warnings = Vec::new();
    for (name, endpoint) in &migrated.ai.endpoints {
        if !cfg.ai.endpoints.contains_key(name) {
            warnings.push(format!(
                "Legacy configuration migrates to endpoint '{name}' (kind {}).",
                endpoint.kind
            ));
            endpoints.insert(name.clone(), masked_endpoint(endpoint));
        }
    }
    if migrated.ai.embedding.endpoint != cfg.ai.embedding.endpoint {
        warnings.push(format!(
            "Legacy embedding provider migrates to ai.embedding.endpoint='{}'.",
            migrated.ai.embedding.endpoint
        ));
    }
    MigrationPreview {
        legacy_found: !endpoints.is_empty()
            || migrated.ai.embedding.endpoint != cfg.ai.embedding.endpoint,
        endpoints,
        warnings,
    }
}

/// Pure, actionable diagnostics for the settings Diagnostics screen and the
/// assembly log. Mirrors the assembly checks without duplicating provider
/// construction.
pub fn diagnostics(cfg: &Config) -> Vec<String> {
    let ctx = EndpointValidationContext::from_ai(&cfg.ai);
    let mut out = Vec::new();
    let effective = cfg.ai.effective_agent_backends();
    for (name, endpoint) in &cfg.ai.endpoints {
        if let Err(err) = validate_endpoint(name, endpoint, &ctx, &assume_env) {
            out.push(format!(
                "Endpoint '{name}' ({}): {} {}",
                err.field, err.message, err.action
            ));
        }
        if endpoint.effective_auth() != EndpointAuth::None
            && endpoint.api_key.get().trim().is_empty()
            && !endpoint.api_key_env.trim().is_empty()
            && process_env(&endpoint.api_key_env).is_none()
        {
            out.push(format!(
                "Endpoint '{name}' reads its credential from {} but the variable is not set in this process.",
                endpoint.api_key_env
            ));
        }
        if endpoint.kind().is_some_and(|kind| kind.is_agent()) {
            let backend = endpoint.effective_backend();
            if !effective
                .get(backend)
                .map(|backend| backend.enabled)
                .unwrap_or(false)
            {
                out.push(format!(
                    "Agent endpoint '{name}' uses backend '{backend}', which is disabled."
                ));
            }
        }
    }

    let provider = cfg.ai.reasoning.provider.trim();
    if let Err(err) = validate_reasoning_provider(&cfg.ai) {
        out.push(format!(
            "ai.reasoning.provider: {} {}",
            err.message, err.action
        ));
    } else if !provider.is_empty() && cfg.ai.endpoints.contains_key(provider) {
        if let Some(endpoint) = cfg.ai.endpoints.get(provider) {
            match endpoint.kind() {
                None => out.push(format!(
                    "Reasoning endpoint '{provider}' has unknown kind '{}'; reasoning is disabled.",
                    endpoint.kind
                )),
                Some(kind) if kind.is_agent() => {
                    let backend_key = endpoint.effective_backend();
                    let effective = cfg.ai.effective_agent_backends();
                    match effective.get(backend_key) {
                        None => out.push(format!(
                            "Reasoning endpoint '{provider}' references unknown agent backend '{backend_key}'; reasoning is disabled."
                        )),
                        Some(backend) if !backend.enabled => out.push(format!(
                            "Reasoning endpoint '{provider}' uses agent backend '{backend_key}', which is disabled in ai.agent_backends; reasoning is off."
                        )),
                        Some(_) => {
                            let vendor = ibis_agents::AgentVendor::all()
                                .into_iter()
                                .find(|vendor| vendor.key() == backend_key);
                            match vendor {
                                Some(vendor) => {
                                    if let Err(error) = ibis_agents::reasoning_support(vendor) {
                                        out.push(format!(
                                            "Reasoning endpoint '{provider}' is excluded from reasoning: {error}"
                                        ));
                                    }
                                }
                                None => out.push(format!(
                                    "Reasoning endpoint '{provider}' references unknown agent backend '{backend_key}'; reasoning is disabled."
                                )),
                            }
                        }
                    }
                }
                Some(kind) if !kind.supports_chat() => out.push(format!(
                    "Reasoning endpoint '{provider}' kind '{}' cannot generate chat completions; reasoning is disabled.",
                    kind.as_str()
                )),
                _ => {}
            }
        }
    }

    if let Err(err) = validate_fallback_order(&cfg.ai.reasoning.routing.cloud_fallback_order) {
        out.push(format!(
            "ai.reasoning.routing.cloud_fallback_order: {} {}",
            err.message, err.action
        ));
    }
    for name in &cfg.ai.reasoning.routing.cloud_fallback_order {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(endpoint) = cfg.ai.endpoints.get(name) {
            if endpoint.kind().is_some_and(|kind| !kind.supports_chat()) {
                out.push(format!(
                    "Fallback entry '{name}' cannot generate chat completions; it is skipped."
                ));
            }
            continue;
        }
        if ibis_core::config::legacy_endpoint_kind(name).is_some() || name == "cursor" {
            continue;
        }
        out.push(format!(
            "Fallback entry '{name}' is neither an endpoint nor a legacy cloud; it is skipped."
        ));
    }

    if let Err(err) = validate_embedding_selection(&cfg.ai) {
        out.push(format!("ai.embedding: {} {}", err.message, err.action));
    }
    out
}

// ---------------------------------------------------------------------------
// Patch engine
// ---------------------------------------------------------------------------

/// Merges an endpoint upsert onto the existing entry, preserving write-only
/// secrets the client cannot round-trip (masked in every response).
fn merge_endpoint(existing: Option<&EndpointConfig>, incoming: &EndpointConfig) -> EndpointConfig {
    let mut out = incoming.clone();
    if let Some(existing) = existing {
        if out.api_key.get().trim().is_empty() {
            out.api_key = existing.api_key.clone();
        }
        if out.headers.is_empty() {
            out.headers = existing.headers.clone();
        }
        if out.keys.is_empty() {
            out.keys = existing.keys.clone();
        }
    }
    out
}

fn normalize_backend(key: &str, backend: &mut AgentBackendConfig) {
    let defaults = AgentBackendConfig::for_key(key);
    if backend.binary.trim().is_empty() {
        backend.binary = defaults.binary;
    }
    if backend.permissions.reasoning.trim().is_empty() {
        backend.permissions.reasoning = defaults.permissions.reasoning;
    }
    if backend.permissions.delegation.trim().is_empty() {
        backend.permissions.delegation = defaults.permissions.delegation;
    }
}

/// Applies one validated patch to a copy of `existing` and returns the new
/// config plus a per-field diff. Validation collects every error (frozen codes
/// from contracts §5.1); a failed apply never mutates the input.
pub fn apply_patch(
    existing: &Config,
    patch: &ApplyPatch,
) -> Result<(Config, Vec<DiffEntry>), Vec<ValidationError>> {
    let mut cfg = existing.clone();
    let mut errors: Vec<ValidationError> = Vec::new();

    let endpoints_patch = patch.endpoints.clone().unwrap_or_default();
    let agent_patch = patch.agent_backends.clone().unwrap_or_default();
    let defaults_patch = patch.defaults.clone().unwrap_or_default();
    let embedding_patch = patch.embedding.clone().unwrap_or_default();
    let gemini_keys_patch = patch.gemini_keys.clone();

    // --- names and duplicate intent -------------------------------------
    for name in &endpoints_patch.remove {
        if let Err(err) = validate_endpoint_name(name) {
            errors.push(err.into());
        }
    }
    for name in endpoints_patch.upsert.keys() {
        if let Err(err) = validate_endpoint_name(name) {
            errors.push(err.into());
        }
    }
    for name in &endpoints_patch.remove {
        if endpoints_patch.upsert.contains_key(name) {
            errors.push(validation_error(
                ValidationCode::DuplicateName,
                format!("ai.endpoints.{name}"),
                format!("endpoint '{name}' is both removed and upserted in the same patch"),
                "Remove the name from one of the two lists.",
            ));
        }
        if !cfg.ai.endpoints.contains_key(name) {
            errors.push(validation_error(
                ValidationCode::UnknownEndpoint,
                format!("ai.endpoints.{name}"),
                format!("endpoint '{name}' does not exist"),
                "Remove only endpoint names that are currently configured.",
            ));
        }
    }

    // --- agent backends --------------------------------------------------
    let mut agent_backends = cfg.ai.agent_backends.clone();
    for key in &agent_patch.remove {
        if !is_builtin_agent_backend(key) {
            errors.push(validation_error(
                ValidationCode::UnknownAgentBackend,
                format!("ai.agent_backends.{key}"),
                format!("unknown agent backend '{key}'"),
                "Use one of: claude, codex, opencode, muse, antigravity, pi.",
            ));
        } else {
            errors.push(validation_error(
                ValidationCode::UnknownAgentBackend,
                format!("ai.agent_backends.{key}"),
                format!("built-in agent backend '{key}' cannot be removed"),
                "Disable it instead (enabled=false); the built-in keys are always present.",
            ));
        }
    }
    for (key, backend) in &agent_patch.upsert {
        if !is_builtin_agent_backend(key) {
            errors.push(validation_error(
                ValidationCode::UnknownAgentBackend,
                format!("ai.agent_backends.{key}"),
                format!("unknown agent backend '{key}'"),
                "Use one of: claude, codex, opencode, muse, antigravity, pi.",
            ));
            continue;
        }
        let mut backend = backend.clone();
        normalize_backend(key, &mut backend);
        if let Err(err) = validate_agent_backend(key, &backend) {
            errors.push(err.into());
        }
        agent_backends.insert(key.clone(), backend);
    }

    // --- endpoints -------------------------------------------------------
    let mut endpoints = cfg.ai.endpoints.clone();
    for name in &endpoints_patch.remove {
        endpoints.remove(name);
    }
    for (name, incoming) in &endpoints_patch.upsert {
        let merged = merge_endpoint(endpoints.get(name), incoming);
        endpoints.insert(name.clone(), merged);
    }

    let ctx = EndpointValidationContext {
        agent_backends: &agent_backends,
        legacy: &cfg.ai.reasoning,
    };
    let effective = effective_backends(&agent_backends);
    for name in endpoints_patch.upsert.keys() {
        let Some(merged) = endpoints.get(name) else {
            continue;
        };
        if let Err(err) = validate_endpoint(name, merged, &ctx, &assume_env) {
            errors.push(err.into());
        }
        if merged.kind().is_some_and(|kind| kind.is_agent()) {
            let backend_key = merged.effective_backend();
            if !effective
                .get(backend_key)
                .map(|backend| backend.enabled)
                .unwrap_or(false)
            {
                errors.push(validation_error(
                    ValidationCode::AgentDisabled,
                    format!("ai.endpoints.{name}.backend"),
                    format!(
                        "agent endpoint '{name}' uses backend '{backend_key}', which is disabled"
                    ),
                    "Enable the backend in ai.agent_backends (Agents screen) before selecting this endpoint.",
                ));
            }
        }
    }

    // --- references held by the removed endpoints ------------------------
    let removed: BTreeSet<&str> = endpoints_patch.remove.iter().map(String::as_str).collect();
    let provider_after = defaults_patch
        .reasoning_provider
        .as_deref()
        .map(str::trim)
        .unwrap_or_else(|| cfg.ai.reasoning.provider.trim());
    if !provider_after.is_empty() && removed.contains(provider_after) {
        errors.push(validation_error(
            ValidationCode::UnknownEndpoint,
            "ai.reasoning.provider",
            format!("endpoint '{provider_after}' is removed but still selected as the reasoning provider"),
            "Update ai.reasoning.provider in the same patch or keep the endpoint.",
        ));
    }
    let order_after = defaults_patch
        .cloud_fallback_order
        .clone()
        .unwrap_or_else(|| cfg.ai.reasoning.routing.cloud_fallback_order.clone());
    for name in &order_after {
        if removed.contains(name.trim()) {
            errors.push(validation_error(
                ValidationCode::UnknownEndpoint,
                "ai.reasoning.routing.cloud_fallback_order",
                format!("endpoint '{name}' is removed but still present in the fallback order"),
                "Remove it from the fallback order in the same patch or keep the endpoint.",
            ));
        }
    }
    let embedding_endpoint_after = embedding_patch
        .endpoint
        .as_deref()
        .map(str::trim)
        .unwrap_or_else(|| cfg.ai.embedding.endpoint.trim());
    if !embedding_endpoint_after.is_empty() && removed.contains(embedding_endpoint_after) {
        errors.push(validation_error(
            ValidationCode::UnknownEndpoint,
            "ai.embedding.endpoint",
            format!("endpoint '{embedding_endpoint_after}' is removed but still selected for embeddings"),
            "Select another embedding endpoint (or clear it) in the same patch or keep the endpoint.",
        ));
    }

    // --- defaults --------------------------------------------------------
    let mut reasoning = cfg.ai.reasoning.clone();
    if let Some(provider) = &defaults_patch.reasoning_provider {
        reasoning.provider = provider.trim().to_string();
    }
    if let Some(order) = &defaults_patch.cloud_fallback_order {
        reasoning.routing.cloud_fallback_order = order.clone();
    }
    if let Err(err) = validate_fallback_order(&reasoning.routing.cloud_fallback_order) {
        errors.push(err.into());
    }
    let provider = reasoning.provider.trim().to_string();
    if !provider.is_empty() && !REASONING_BUILTIN_PROVIDERS.contains(&provider.as_str()) {
        match endpoints.get(&provider) {
            None => errors.push(validation_error(
                ValidationCode::UnknownEndpoint,
                "ai.reasoning.provider",
                format!("reasoning provider '{provider}' is neither a built-in nor an endpoint"),
                "Use a built-in provider or add the endpoint to ai.endpoints first.",
            )),
            Some(endpoint) => match endpoint.kind() {
                None => errors.push(validation_error(
                    ValidationCode::InvalidKind,
                    format!("ai.endpoints.{provider}.kind"),
                    format!("reasoning endpoint '{provider}' has unknown kind '{}'", endpoint.kind),
                    "Set a valid kind on the endpoint.",
                )),
                Some(kind) if !kind.supports_chat() => errors.push(validation_error(
                    ValidationCode::InvalidKind,
                    format!("ai.endpoints.{provider}.kind"),
                    format!(
                        "reasoning endpoint '{provider}' kind '{}' cannot generate chat completions",
                        kind.as_str()
                    ),
                    "Use openai_chat, anthropic_messages, gemini, ollama or an agent kind.",
                )),
                Some(kind) if kind.is_agent() => {
                    let backend_key = endpoint.effective_backend();
                    if !effective
                        .get(backend_key)
                        .map(|backend| backend.enabled)
                        .unwrap_or(false)
                    {
                        errors.push(validation_error(
                            ValidationCode::AgentDisabled,
                            format!("ai.endpoints.{provider}.backend"),
                            format!(
                                "reasoning endpoint '{provider}' uses backend '{backend_key}', which is disabled"
                            ),
                            "Enable the backend in ai.agent_backends (Agents screen) first.",
                        ));
                    }
                }
                _ => {}
            },
        }
    }

    // --- embedding -------------------------------------------------------
    let mut embedding = cfg.ai.embedding.clone();
    if let Some(endpoint) = &embedding_patch.endpoint {
        embedding.endpoint = endpoint.trim().to_string();
    }
    if let Some(model) = &embedding_patch.model {
        embedding.model = model.trim().to_string();
    }
    if let Some(dimensions) = embedding_patch.dimensions {
        embedding.dimensions = dimensions;
    }
    if let Some(provider) = &embedding_patch.provider {
        embedding.provider = provider.trim().to_string();
    }
    if let Some(url) = &embedding_patch.url {
        embedding.url = url.trim().to_string();
    }
    if let Some(auto_start) = embedding_patch.auto_start {
        embedding.auto_start = auto_start;
    }
    if let Some(auto_update) = embedding_patch.auto_update {
        embedding.auto_update = auto_update;
    }
    if embedding.dimensions == 0 {
        errors.push(validation_error(
            ValidationCode::InvalidDimension,
            "ai.embedding.dimensions",
            "embedding dimension must be greater than zero",
            "Use a positive dimension (default 768).",
        ));
    }
    // A selected endpoint that declares its own dimension is authoritative:
    // align the lifetime setting when the patch did not state one explicitly.
    if embedding_patch.dimensions.is_none() {
        if let Some(endpoint) = endpoints.get(embedding.endpoint.trim()) {
            if let Some(dimensions) = endpoint.dimensions.filter(|dim| *dim > 0) {
                embedding.dimensions = dimensions;
            }
        }
    }
    let mut embedding_view = cfg.ai.clone();
    embedding_view.embedding = embedding.clone();
    embedding_view.endpoints = endpoints.clone();
    if let Err(err) = validate_embedding_selection(&embedding_view) {
        errors.push(err.into());
    }

    // --- Gemini multi-key pool (A3) -------------------------------------
    let mut gemini_keys: Option<Vec<GeminiKeyConfig>> = None;
    if let Some(pool) = gemini_keys_patch {
        let existing_keys = if !cfg.gemini_keys.is_empty() {
            cfg.gemini_keys.clone()
        } else {
            cfg.ai.reasoning.clouds.gemini.keys.clone()
        };
        let mut used = vec![false; existing_keys.len()];
        let mut keys = Vec::with_capacity(pool.keys.len());
        for (index, incoming) in pool.keys.iter().enumerate() {
            let mut key = incoming.clone();
            key.key = key.key.trim().to_string();
            key.owner = key.owner.trim().to_string();
            if is_masked_secret(&key.key) {
                // Preserve write-only secrets: match the owner first, then the
                // row position (the SPA round-trips a masked view in order).
                let mut chosen = existing_keys
                    .iter()
                    .enumerate()
                    .find(|(slot, existing)| {
                        !used[*slot] && !key.owner.is_empty() && existing.owner.trim() == key.owner
                    })
                    .map(|(slot, _)| slot);
                if chosen.is_none() && index < existing_keys.len() && !used[index] {
                    // Position fallback only for anonymous rows (or the same
                    // owner): never hand one owner's secret to another.
                    let existing_owner = existing_keys[index].owner.trim();
                    if existing_owner.is_empty() || existing_owner == key.owner {
                        chosen = Some(index);
                    }
                }
                if let Some(slot) = chosen {
                    key.key = existing_keys[slot].key.clone();
                    used[slot] = true;
                }
            }
            if is_masked_secret(&key.key) {
                errors.push(validation_error(
                    ValidationCode::MissingCredential,
                    format!("gemini_keys.keys[{index}].key"),
                    "gemini key row has no secret",
                    "Paste the API key for every row; existing rows keep their stored key when the field is left blank.",
                ));
            }
            keys.push(key);
        }
        gemini_keys = Some(keys);
    }

    // --- projects --------------------------------------------------------
    if let Some(projects_patch) = &patch.projects {
        let mut next: Vec<ibis_core::config::ProjectConfig> = Vec::new();
        for (index, project) in projects_patch.replace.iter().enumerate() {
            let mut project = project.clone();
            project.name = project.name.trim().to_string();
            project.key = project.key.trim().to_string();
            project.working_repo_path = project.working_repo_path.trim().to_string();
            project.url = project.url.trim().to_string();
            project.branch = project.branch.trim().to_string();
            if project.working_repo_path.is_empty() {
                errors.push(validation_error(
                    ValidationCode::InvalidName,
                    format!("projects[{index}].working_repo_path"),
                    format!(
                        "project '{}' has no working repo path",
                        if project.name.is_empty() {
                            format!("#{index}")
                        } else {
                            project.name.clone()
                        }
                    ),
                    "Set the absolute path of the live repository tree.",
                ));
                continue;
            }
            if project.name.is_empty() {
                project.name = base_name(&project.working_repo_path);
            }
            if next
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&project.name))
            {
                errors.push(validation_error(
                    ValidationCode::DuplicateName,
                    format!("projects[{index}].name"),
                    format!("duplicate project name '{}'", project.name),
                    "Use one row per project name; remove the duplicate.",
                ));
                continue;
            }
            next.push(project);
        }
        cfg.projects = next;
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    cfg.ai.endpoints = endpoints;
    cfg.ai.agent_backends = agent_backends;
    cfg.ai.reasoning = reasoning;
    cfg.ai.embedding = embedding;
    if let Some(keys) = gemini_keys {
        // Keep the legacy mirrors in sync (config load normalizes them too).
        cfg.gemini_keys = keys.clone();
        cfg.ai.reasoning.keys = keys.clone();
        cfg.ai.reasoning.clouds.gemini.keys = keys;
    }
    let diff = config_diff(existing, &cfg);
    Ok((cfg, diff))
}

/// Per-field diff between two configs (coarse for entities so no secret can
/// ever appear in a diff entry).
pub fn config_diff(before: &Config, after: &Config) -> Vec<DiffEntry> {
    let mut diff = Vec::new();
    for (name, old) in &before.ai.endpoints {
        match after.ai.endpoints.get(name) {
            None => diff.push(DiffEntry {
                path: format!("ai.endpoints.{name}"),
                from: "configured".to_string(),
                to: "(removed)".to_string(),
            }),
            Some(new) if new != old => diff.push(DiffEntry {
                path: format!("ai.endpoints.{name}"),
                from: "(previous)".to_string(),
                to: "(updated)".to_string(),
            }),
            _ => {}
        }
    }
    for name in after.ai.endpoints.keys() {
        if !before.ai.endpoints.contains_key(name) {
            diff.push(DiffEntry {
                path: format!("ai.endpoints.{name}"),
                from: "(none)".to_string(),
                to: "added".to_string(),
            });
        }
    }
    for (key, old) in &before.ai.agent_backends {
        match after.ai.agent_backends.get(key) {
            None => diff.push(DiffEntry {
                path: format!("ai.agent_backends.{key}"),
                from: "configured".to_string(),
                to: "(removed)".to_string(),
            }),
            Some(new) if new != old => diff.push(DiffEntry {
                path: format!("ai.agent_backends.{key}"),
                from: "(previous)".to_string(),
                to: "(updated)".to_string(),
            }),
            _ => {}
        }
    }
    for key in after.ai.agent_backends.keys() {
        if !before.ai.agent_backends.contains_key(key) {
            diff.push(DiffEntry {
                path: format!("ai.agent_backends.{key}"),
                from: "(none)".to_string(),
                to: "added".to_string(),
            });
        }
    }
    if before.ai.reasoning.provider != after.ai.reasoning.provider {
        diff.push(DiffEntry {
            path: "ai.reasoning.provider".to_string(),
            from: before.ai.reasoning.provider.clone(),
            to: after.ai.reasoning.provider.clone(),
        });
    }
    if before.ai.reasoning.routing.cloud_fallback_order
        != after.ai.reasoning.routing.cloud_fallback_order
    {
        diff.push(DiffEntry {
            path: "ai.reasoning.routing.cloud_fallback_order".to_string(),
            from: before.ai.reasoning.routing.cloud_fallback_order.join(","),
            to: after.ai.reasoning.routing.cloud_fallback_order.join(","),
        });
    }
    if before.ai.embedding.endpoint != after.ai.embedding.endpoint {
        diff.push(DiffEntry {
            path: "ai.embedding.endpoint".to_string(),
            from: before.ai.embedding.endpoint.clone(),
            to: after.ai.embedding.endpoint.clone(),
        });
    }
    if before.ai.embedding.model != after.ai.embedding.model {
        diff.push(DiffEntry {
            path: "ai.embedding.model".to_string(),
            from: before.ai.embedding.model.clone(),
            to: after.ai.embedding.model.clone(),
        });
    }
    if before.ai.embedding.dimensions != after.ai.embedding.dimensions {
        diff.push(DiffEntry {
            path: "ai.embedding.dimensions".to_string(),
            from: before.ai.embedding.dimensions.to_string(),
            to: after.ai.embedding.dimensions.to_string(),
        });
    }
    if before.ai.embedding.provider != after.ai.embedding.provider {
        diff.push(DiffEntry {
            path: "ai.embedding.provider".to_string(),
            from: before.ai.embedding.provider.clone(),
            to: after.ai.embedding.provider.clone(),
        });
    }
    if before.ai.embedding.url != after.ai.embedding.url {
        // The URL can carry inline credentials: keep the diff coarse.
        diff.push(DiffEntry {
            path: "ai.embedding.url".to_string(),
            from: "(previous)".to_string(),
            to: "(updated)".to_string(),
        });
    }
    if before.ai.embedding.auto_start != after.ai.embedding.auto_start {
        diff.push(DiffEntry {
            path: "ai.embedding.auto_start".to_string(),
            from: before.ai.embedding.auto_start.to_string(),
            to: after.ai.embedding.auto_start.to_string(),
        });
    }
    if before.ai.embedding.auto_update != after.ai.embedding.auto_update {
        diff.push(DiffEntry {
            path: "ai.embedding.auto_update".to_string(),
            from: before.ai.embedding.auto_update.to_string(),
            to: after.ai.embedding.auto_update.to_string(),
        });
    }
    if before.gemini_keys != after.gemini_keys {
        // Counts only: never echo key material in a diff.
        diff.push(DiffEntry {
            path: "gemini_keys".to_string(),
            from: format!("{} key(s)", before.gemini_keys.len()),
            to: format!("{} key(s)", after.gemini_keys.len()),
        });
    }
    if before.projects != after.projects {
        diff.push(DiffEntry {
            path: "projects".to_string(),
            from: format!("{} configured", before.projects.len()),
            to: format!("{} configured", after.projects.len()),
        });
    }
    diff
}

/// True when the change needs a process restart (contracts §5.3). Everything
/// else hot-reloads through `rebuild_ai`.
pub fn restart_required(before: &Config, after: &Config) -> bool {
    before.runtime_mode != after.runtime_mode
        || before.port != after.port
        || before.mode != after.mode
        || before.db_url != after.db_url
        || before.db_namespace != after.db_namespace
        || before.db_database != after.db_database
        || before.db_data_path != after.db_data_path
        || before.projects != after.projects
}

/// Applies the non-AI legacy choices (paths, runtime, project, memory) — the
/// shared base of [`apply`] and the HTTP patch path.
pub fn apply_runtime_choices(existing: &Config, choices: &UserChoices) -> Config {
    let mut cfg = existing.clone();
    cfg.config_loaded = false;
    cfg.config_path = String::new();
    if !choices.discovery_root.is_empty() {
        cfg.discovery_root = choices.discovery_root.clone();
    }
    if !choices.logs_root.is_empty() {
        cfg.logs_root = choices.logs_root.clone();
    }
    if !choices.runtime_mode.is_empty() {
        cfg.runtime_mode = choices.runtime_mode.clone();
    }
    if choices.port > 0 {
        cfg.port = choices.port;
    }
    if !choices.working_folder.is_empty() && ibis_core::config::is_live_runtime(&cfg.runtime_mode) {
        // WQ-8 follow-up: the working folder upserts the project it belongs to
        // instead of replacing the whole list. Replacing silently dropped every
        // other indexed repo (and their identity keys) when the operator used
        // onboarding to correct one path.
        let folder = choices.working_folder.clone();
        let folder_key = folder.trim_end_matches(['\\', '/']).to_lowercase();
        if let Some(existing) = cfg.projects.iter_mut().find(|project| {
            project
                .working_repo_path
                .trim()
                .trim_end_matches(['\\', '/'])
                .to_lowercase()
                == folder_key
        }) {
            existing.working_repo_path = folder;
            if existing.name.trim().is_empty() {
                existing.name = base_name(&existing.working_repo_path);
            }
        } else {
            let name = base_name(&folder);
            cfg.projects.push(ibis_core::config::ProjectConfig {
                name,
                working_repo_path: folder,
                ..Default::default()
            });
        }
    }
    if let Some(v) = choices.memory_projection_enabled {
        cfg.memory.projection_enabled = v;
    }
    if !choices.memory_git_store_personal_claims.is_empty() {
        cfg.memory.git_store.personal_claims = choices.memory_git_store_personal_claims.clone();
    }
    cfg
}

/// Translates the legacy [`UserChoices`] into an [`ApplyPatch`] (contracts
/// §2.7): provided cloud keys become the equivalent endpoints, and `ai_mode`
/// becomes the reasoning default. Used by the legacy POST/wizard path.
pub fn patch_from_choices(existing: &Config, choices: &UserChoices) -> ApplyPatch {
    let mut upsert: BTreeMap<String, EndpointConfig> = BTreeMap::new();
    let gemini_key = choices.gemini_key.trim();
    if !gemini_key.is_empty() {
        let chat = existing.ai.reasoning.model.trim();
        let chat = if chat.is_empty() {
            ibis_ai::GENERATION_MODEL.to_string()
        } else {
            chat.to_string()
        };
        let embed = if existing.ai.embedding.provider == "gemini" {
            if existing.ai.embedding.model.trim().is_empty() {
                ibis_ai::EMBEDDING_MODEL.to_string()
            } else {
                existing.ai.embedding.model.clone()
            }
        } else {
            String::new()
        };
        upsert.insert(
            "gemini".to_string(),
            EndpointConfig {
                kind: EndpointKind::Gemini.as_str().to_string(),
                base_url: ibis_core::reasoning::LEGACY_GEMINI_BASE_URL.to_string(),
                auth: EndpointAuth::Query.as_str().to_string(),
                models: EndpointModels { chat, embed },
                cost: ibis_core::config::EndpointCost::Paid.as_str().to_string(),
                origin: ibis_core::config::EndpointOrigin::Cloud
                    .as_str()
                    .to_string(),
                keys: vec![GeminiKeyConfig {
                    key: gemini_key.to_string(),
                    rpm: existing.gemini_default_rpm,
                    owner: "default".to_string(),
                    ..Default::default()
                }],
                ..EndpointConfig::default()
            },
        );
    }
    let openai_key = choices.openai_key.trim();
    if !openai_key.is_empty() {
        let base_url = {
            let chosen = choices.openai_base_url.trim();
            if !chosen.is_empty() {
                chosen.to_string()
            } else if !existing
                .ai
                .reasoning
                .clouds
                .openai_compat
                .base_url
                .trim()
                .is_empty()
            {
                existing.ai.reasoning.clouds.openai_compat.base_url.clone()
            } else {
                "https://api.openai.com/v1".to_string()
            }
        };
        let model = {
            let chosen = choices.openai_model.trim();
            if !chosen.is_empty() {
                chosen.to_string()
            } else if !existing
                .ai
                .reasoning
                .clouds
                .openai_compat
                .model
                .trim()
                .is_empty()
            {
                existing.ai.reasoning.clouds.openai_compat.model.clone()
            } else {
                "gpt-4.1".to_string()
            }
        };
        upsert.insert(
            "openai_compat".to_string(),
            EndpointConfig {
                kind: EndpointKind::OpenAiChat.as_str().to_string(),
                base_url,
                api_key: Redacted::new(openai_key.to_string()),
                models: EndpointModels {
                    chat: model,
                    embed: String::new(),
                },
                cost: ibis_core::config::EndpointCost::Paid.as_str().to_string(),
                origin: ibis_core::config::EndpointOrigin::Cloud
                    .as_str()
                    .to_string(),
                ..EndpointConfig::default()
            },
        );
    }
    let claude_key = choices.claude_key.trim();
    if !claude_key.is_empty() {
        let model = {
            let chosen = choices.claude_model.trim();
            if !chosen.is_empty() {
                chosen.to_string()
            } else if !existing.ai.reasoning.clouds.claude.model.trim().is_empty() {
                existing.ai.reasoning.clouds.claude.model.clone()
            } else {
                "claude-sonnet-4".to_string()
            }
        };
        upsert.insert(
            "claude".to_string(),
            EndpointConfig {
                kind: EndpointKind::AnthropicMessages.as_str().to_string(),
                base_url: ibis_core::reasoning::LEGACY_ANTHROPIC_BASE_URL.to_string(),
                api_key: Redacted::new(claude_key.to_string()),
                models: EndpointModels {
                    chat: model,
                    embed: String::new(),
                },
                cost: ibis_core::config::EndpointCost::Paid.as_str().to_string(),
                origin: ibis_core::config::EndpointOrigin::Cloud
                    .as_str()
                    .to_string(),
                ..EndpointConfig::default()
            },
        );
    }
    let defaults = if choices.ai_mode.trim().is_empty() {
        None
    } else {
        Some(DefaultsPatch {
            reasoning_provider: Some(choices.ai_mode.trim().to_string()),
            cloud_fallback_order: None,
        })
    };
    ApplyPatch {
        endpoints: if upsert.is_empty() {
            None
        } else {
            Some(EndpointsPatch {
                upsert,
                remove: Vec::new(),
            })
        },
        agent_backends: None,
        defaults,
        embedding: None,
        gemini_keys: None,
        projects: None,
    }
}

/// Merges `extra` into `base`; explicit `base` values win and endpoint
/// upserts are unioned.
pub fn merge_patches(base: &mut ApplyPatch, extra: ApplyPatch) {
    if let Some(extra_endpoints) = extra.endpoints {
        let endpoints = base.endpoints.get_or_insert_with(EndpointsPatch::default);
        for (name, endpoint) in extra_endpoints.upsert {
            endpoints.upsert.entry(name).or_insert(endpoint);
        }
        for name in extra_endpoints.remove {
            if !endpoints.remove.contains(&name) {
                endpoints.remove.push(name);
            }
        }
    }
    if let Some(extra_backends) = extra.agent_backends {
        let backends = base
            .agent_backends
            .get_or_insert_with(AgentBackendsPatch::default);
        for (key, backend) in extra_backends.upsert {
            backends.upsert.entry(key).or_insert(backend);
        }
        for key in extra_backends.remove {
            if !backends.remove.contains(&key) {
                backends.remove.push(key);
            }
        }
    }
    if let Some(extra_defaults) = extra.defaults {
        let defaults = base.defaults.get_or_insert_with(DefaultsPatch::default);
        if defaults.reasoning_provider.is_none() {
            defaults.reasoning_provider = extra_defaults.reasoning_provider;
        }
        if defaults.cloud_fallback_order.is_none() {
            defaults.cloud_fallback_order = extra_defaults.cloud_fallback_order;
        }
    }
    if let Some(extra_embedding) = extra.embedding {
        let embedding = base.embedding.get_or_insert_with(EmbeddingPatch::default);
        if embedding.endpoint.is_none() {
            embedding.endpoint = extra_embedding.endpoint;
        }
        if embedding.model.is_none() {
            embedding.model = extra_embedding.model;
        }
        if embedding.dimensions.is_none() {
            embedding.dimensions = extra_embedding.dimensions;
        }
        if embedding.provider.is_none() {
            embedding.provider = extra_embedding.provider;
        }
        if embedding.url.is_none() {
            embedding.url = extra_embedding.url;
        }
        if embedding.auto_start.is_none() {
            embedding.auto_start = extra_embedding.auto_start;
        }
        if embedding.auto_update.is_none() {
            embedding.auto_update = extra_embedding.auto_update;
        }
    }
    if base.gemini_keys.is_none() {
        base.gemini_keys = extra.gemini_keys;
    }
    if base.projects.is_none() {
        base.projects = extra.projects;
    }
}

// ---------------------------------------------------------------------------
// Wizard presets and environment detection
// ---------------------------------------------------------------------------

/// First-run presets (`ibis config fast --preset …`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    LocalFirst,
    FreeFirst,
    SubscriptionFirst,
    Byok,
    Custom,
}

impl Preset {
    /// Parses the CLI/API spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "local-first" | "local_first" | "local" => Some(Preset::LocalFirst),
            "free-first" | "free_first" | "free" => Some(Preset::FreeFirst),
            "subscription-first" | "subscription_first" | "subscription" => {
                Some(Preset::SubscriptionFirst)
            }
            "byok" | "bring-your-own-keys" | "bring_your_own_keys" | "keys" => Some(Preset::Byok),
            "custom" | "" => Some(Preset::Custom),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Preset::LocalFirst => "local-first",
            Preset::FreeFirst => "free-first",
            Preset::SubscriptionFirst => "subscription-first",
            Preset::Byok => "byok",
            Preset::Custom => "custom",
        }
    }
}

impl std::fmt::Display for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Local OpenAI-compatible candidates probed by the wizard.
pub const LOCAL_ENDPOINT_CANDIDATES: [&str; 4] = [
    "http://127.0.0.1:11434/v1",
    "http://127.0.0.1:8080/v1",
    "http://127.0.0.1:1234/v1",
    "http://127.0.0.1:8000/v1",
];

/// `GET {base}/models` with a short timeout; true on any 2xx.
pub async fn probe_openai_compatible(base_url: &str) -> bool {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return false;
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    match client.get(format!("{base}/models")).send().await {
        Ok(response) => response.status().is_success(),
        Err(_) => false,
    }
}

/// Probes every local candidate concurrently (best effort). Cached for
/// [`DETECTION_CACHE_TTL`] (WQ-8 A11): the settings GET runs this on every
/// render and the loopback port scan is the slowest part.
pub async fn detect_local_endpoints() -> Vec<String> {
    const KEY: &str = "loopback";
    if let Some(cached) = LOCAL_ENDPOINTS_CACHE.get(KEY) {
        return cached;
    }
    let found = scan_local_endpoints().await;
    LOCAL_ENDPOINTS_CACHE.put(KEY.to_string(), found.clone());
    found
}

/// Uncached loopback scan behind [`detect_local_endpoints`].
async fn scan_local_endpoints() -> Vec<String> {
    let mut set = tokio::task::JoinSet::new();
    for candidate in LOCAL_ENDPOINT_CANDIDATES {
        set.spawn(async move { (candidate, probe_openai_compatible(candidate).await) });
    }
    let mut found = Vec::new();
    while let Some(Ok((candidate, reachable))) = set.join_next().await {
        if reachable {
            found.push(candidate.to_string());
        }
    }
    found.sort();
    found
}

/// Blocking variant for the wizard (must not be called inside a runtime).
pub fn detect_local_endpoints_blocking() -> Vec<String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for local endpoint detection")
        .block_on(detect_local_endpoints())
}

/// Detection report printed by the wizard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentDetection {
    pub ollama_reachable: bool,
    pub local_endpoints: Vec<String>,
    /// `(vendor key, detection)` in contract order.
    pub agents: Vec<(String, DetectionView)>,
}

/// Agent-binary detection for the wizard (blocking wrapper).
pub fn detect_agents_blocking(cfg: &Config) -> Vec<(String, DetectionView)> {
    let settings = agent_settings_map(&cfg.ai);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for agent detection")
        .block_on(async move {
            let registry = AgentRegistry::from_settings(&settings);
            let mut out = Vec::new();
            for key in AGENT_BACKEND_KEYS {
                if let Some(backend) = registry.backend(key) {
                    out.push((key.to_string(), backend.detect().await.into()));
                }
            }
            out
        })
}

/// Full environment detection for the wizard.
pub fn detect_environment_blocking(cfg: &Config, probe: &HardwareReport) -> EnvironmentDetection {
    EnvironmentDetection {
        ollama_reachable: probe.ollama_reachable,
        local_endpoints: detect_local_endpoints_blocking(),
        agents: detect_agents_blocking(cfg),
    }
}

fn order_for_preset(cfg: &Config, preset: Preset) -> Vec<String> {
    let mut local = Vec::new();
    let mut free = Vec::new();
    let mut subscription = Vec::new();
    let mut paid = Vec::new();
    for (name, endpoint) in &cfg.ai.endpoints {
        // Embed-only endpoints cannot be fallback members.
        if endpoint.kind() == Some(EndpointKind::OpenAiEmbed) {
            continue;
        }
        let origin = endpoint.effective_origin();
        if origin == ibis_core::config::EndpointOrigin::Local {
            local.push(name.clone());
            continue;
        }
        match endpoint.effective_cost() {
            ibis_core::config::EndpointCost::Free => free.push(name.clone()),
            ibis_core::config::EndpointCost::Subscription => subscription.push(name.clone()),
            ibis_core::config::EndpointCost::Paid => paid.push(name.clone()),
        }
    }
    let mut order = match preset {
        Preset::LocalFirst => {
            let mut order = local.clone();
            order.extend(free);
            order.extend(subscription);
            order.extend(paid);
            order
        }
        Preset::FreeFirst => {
            let mut order = free;
            order.extend(local);
            order.extend(subscription);
            order.extend(paid);
            order
        }
        Preset::SubscriptionFirst => {
            let mut order = subscription;
            order.extend(free);
            order.extend(local);
            order.extend(paid);
            order
        }
        Preset::Byok => {
            let mut order = paid;
            order.extend(local);
            order.extend(free);
            order.extend(subscription);
            order
        }
        Preset::Custom => Vec::new(),
    };
    order.dedup();
    order
}

/// Builds the patch for a first-run preset. `probe` supplies the local model
/// for the current tier. `Custom` is a no-op.
pub fn preset_patch(cfg: &Config, preset: Preset, probe: &HardwareReport) -> ApplyPatch {
    if preset == Preset::Custom {
        return ApplyPatch::default();
    }
    let mut upsert: BTreeMap<String, EndpointConfig> = BTreeMap::new();
    let mut backends: BTreeMap<String, AgentBackendConfig> = BTreeMap::new();
    let mut provider: Option<String> = None;
    match preset {
        Preset::LocalFirst => {
            let url = if cfg.ai.embedding.url.trim().is_empty() {
                "http://127.0.0.1:11434".to_string()
            } else {
                cfg.ai.embedding.url.trim().to_string()
            };
            let model = resolve_local_model(&cfg.ai.reasoning, probe);
            upsert.insert(
                "ollama-local".to_string(),
                EndpointConfig {
                    kind: EndpointKind::Ollama.as_str().to_string(),
                    base_url: url,
                    models: EndpointModels {
                        chat: model,
                        embed: String::new(),
                    },
                    cost: ibis_core::config::EndpointCost::Free.as_str().to_string(),
                    origin: ibis_core::config::EndpointOrigin::Local
                        .as_str()
                        .to_string(),
                    ..EndpointConfig::default()
                },
            );
            provider = Some("ollama-local".to_string());
        }
        Preset::FreeFirst => {
            upsert.insert(
                "opencode-free".to_string(),
                EndpointConfig {
                    kind: EndpointKind::Opencode.as_str().to_string(),
                    backend: "opencode".to_string(),
                    models: EndpointModels {
                        chat: "opencode/kimi-k2.5-free".to_string(),
                        embed: String::new(),
                    },
                    cost: ibis_core::config::EndpointCost::Free.as_str().to_string(),
                    origin: ibis_core::config::EndpointOrigin::Cloud
                        .as_str()
                        .to_string(),
                    ..EndpointConfig::default()
                },
            );
            let mut backend = AgentBackendConfig::for_key("opencode");
            backend.enabled = true;
            backends.insert("opencode".to_string(), backend);
            provider = Some("opencode-free".to_string());
        }
        Preset::SubscriptionFirst => {
            upsert.insert(
                "claude-code".to_string(),
                EndpointConfig {
                    kind: EndpointKind::ClaudeCode.as_str().to_string(),
                    backend: "claude".to_string(),
                    models: EndpointModels {
                        chat: "sonnet".to_string(),
                        embed: String::new(),
                    },
                    cost: ibis_core::config::EndpointCost::Subscription
                        .as_str()
                        .to_string(),
                    origin: ibis_core::config::EndpointOrigin::Cloud
                        .as_str()
                        .to_string(),
                    ..EndpointConfig::default()
                },
            );
            upsert.insert(
                "codex".to_string(),
                EndpointConfig {
                    kind: EndpointKind::Codex.as_str().to_string(),
                    backend: "codex".to_string(),
                    models: EndpointModels {
                        chat: "gpt-5-codex".to_string(),
                        embed: String::new(),
                    },
                    cost: ibis_core::config::EndpointCost::Subscription
                        .as_str()
                        .to_string(),
                    origin: ibis_core::config::EndpointOrigin::Cloud
                        .as_str()
                        .to_string(),
                    ..EndpointConfig::default()
                },
            );
            for key in ["claude", "codex"] {
                let mut backend = AgentBackendConfig::for_key(key);
                backend.enabled = true;
                backends.insert(key.to_string(), backend);
            }
            provider = Some("claude-code".to_string());
        }
        Preset::Byok => {
            provider = if cfg.ai.reasoning.provider.trim().is_empty() {
                Some("hybrid".to_string())
            } else {
                None
            };
        }
        Preset::Custom => {}
    }

    // The preset's order is computed over the endpoints that will exist after
    // the upserts.
    let mut preview = cfg.clone();
    preview.ai.endpoints.extend(upsert.clone());
    let mut order = order_for_preset(&preview, preset);
    if let Some(primary) = &provider {
        order.retain(|name| name != primary);
        order.insert(0, primary.clone());
    }
    if order.is_empty() {
        order = preview.ai.reasoning.routing.cloud_fallback_order.clone();
    }

    ApplyPatch {
        endpoints: if upsert.is_empty() {
            None
        } else {
            Some(EndpointsPatch {
                upsert,
                remove: Vec::new(),
            })
        },
        agent_backends: if backends.is_empty() {
            None
        } else {
            Some(AgentBackendsPatch {
                upsert: backends,
                remove: Vec::new(),
            })
        },
        defaults: Some(DefaultsPatch {
            reasoning_provider: provider,
            cloud_fallback_order: if order.is_empty() { None } else { Some(order) },
        }),
        embedding: None,
        gemini_keys: None,
        projects: None,
    }
}

/// Applies a preset through the patch engine (no manual JSON).
pub fn apply_preset(
    cfg: &Config,
    preset: Preset,
    probe: &HardwareReport,
) -> Result<(Config, Vec<DiffEntry>), Vec<ValidationError>> {
    apply_patch(cfg, &preset_patch(cfg, preset, probe))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::config::default_config;
    use std::sync::Mutex;

    /// Fixed Ollama probe stub.
    struct FixedOllama {
        library: String,
        reachable: bool,
    }

    #[async_trait]
    impl OllamaProbe for FixedOllama {
        async fn probe(&self, _base: &str) -> OllamaProbeResult {
            OllamaProbeResult {
                library: self.library.clone(),
                reachable: self.reachable,
                ..Default::default()
            }
        }
    }

    /// Fixed system-GPU probe stub recording call counts (F-003 tier tests).
    struct FixedGpu {
        info: Option<GpuInfo>,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl SystemGpuProbe for FixedGpu {
        async fn probe(&self) -> Option<GpuInfo> {
            *self.calls.lock().unwrap() += 1;
            self.info.clone()
        }
    }

    fn no_ollama() -> FixedOllama {
        FixedOllama {
            library: String::new(),
            reachable: false,
        }
    }

    /// F-003: 8 GiB VRAM (64-bit value the original uint32 WMI path could not
    /// report) must select tier M, not S.
    #[tokio::test]
    async fn tier_detection_uses_full_64bit_vram() {
        let gpu = FixedGpu {
            info: Some(GpuInfo {
                vram_mib: 8 * 1024,
                name: "AMD Radeon RX 7900".into(),
                vendor: "amd".into(),
            }),
            calls: Mutex::new(0),
        };
        let rep = probe_with("", &no_ollama(), Some(&gpu)).await;
        assert_eq!(rep.vram_mib, 8 * 1024);
        assert_eq!(rep.tier, Tier::M);
        assert_eq!(rep.recommended_model, "qwen2.5-coder:7b");
        assert_eq!(rep.gpu_vendor, "amd");
        assert!(!rep.cpu_only);
        assert_eq!(*gpu.calls.lock().unwrap(), 1);
    }

    /// F-003 tier matrix with stubbed probes.
    #[tokio::test]
    async fn tier_matrix() {
        let cases = [
            (0i64, true, Tier::S),
            (4 * 1024, false, Tier::S),
            (6 * 1024, false, Tier::M),
            (10 * 1024, false, Tier::L),
            (16 * 1024, false, Tier::L),
            (22 * 1024, false, Tier::XL),
            (48 * 1024, false, Tier::XL),
        ];
        for (vram, cpu, want) in cases {
            assert_eq!(tier_for(vram, cpu), want, "vram={vram} cpu={cpu}");
        }
    }

    /// Ollama reachable with an "unknown" library + discrete GPU: the GPU is
    /// assumed usable — no cpu_only flag.
    #[tokio::test]
    async fn ollama_unknown_library_with_discrete_gpu() {
        let ollama = FixedOllama {
            library: "unknown".into(),
            reachable: true,
        };
        let gpu = FixedGpu {
            info: Some(GpuInfo {
                vram_mib: 24 * 1024,
                name: "NVIDIA GeForce RTX".into(),
                vendor: "nvidia".into(),
            }),
            calls: Mutex::new(0),
        };
        let rep = probe_with("", &ollama, Some(&gpu)).await;
        assert!(!rep.cpu_only);
        assert_eq!(rep.tier, Tier::XL);
        assert!(rep.diagnostic.is_empty());
    }

    /// GPU present but Ollama reports the CPU library → cpu_only + diagnostic
    ///
    #[tokio::test]
    async fn gpu_present_but_ollama_cpu() {
        let ollama = FixedOllama {
            library: "cpu".into(),
            reachable: true,
        };
        let gpu = FixedGpu {
            info: Some(GpuInfo {
                vram_mib: 12 * 1024,
                name: "AMD".into(),
                vendor: "amd".into(),
            }),
            calls: Mutex::new(0),
        };
        let rep = probe_with("", &ollama, Some(&gpu)).await;
        assert!(rep.cpu_only);
        assert_eq!(rep.diagnostic, "gpu_present_but_ollama_cpu");
        assert_eq!(rep.tier, Tier::S);
    }

    /// No probes reachable at all → CPU-only S
    #[tokio::test]
    async fn unreachable_probes_cpu_only() {
        let gpu = FixedGpu {
            info: None,
            calls: Mutex::new(0),
        };
        let rep = probe_with("", &no_ollama(), Some(&gpu)).await;
        assert!(rep.cpu_only);
        assert_eq!(rep.tier, Tier::S);
        assert_eq!(rep.recommended_model, "granite4.1:3b");
    }

    /// Scenario: TestDefaultModelForTier.
    #[test]
    fn default_model_per_tier() {
        assert_eq!(default_model_for_tier(Tier::S), "granite4.1:3b");
        assert_eq!(default_model_for_tier(Tier::XL), "muse-glimmer");
    }

    /// Scenario: TestResolveLocalModelAlwaysSmallest.
    #[test]
    fn resolve_local_model_always_smallest() {
        let r = ReasoningConfig {
            model: "auto".into(),
            always_smallest_local: true,
            model_overrides: std::collections::HashMap::from([
                ("S".to_string(), "granite4.1:3b".to_string()),
                ("L".to_string(), "gemma4:12b".to_string()),
            ]),
            ..Default::default()
        };
        let probe = HardwareReport {
            tier: Tier::L,
            vram_mib: 16 * 1024,
            ..Default::default()
        };
        assert_eq!(resolve_local_model(&r, &probe), "granite4.1:3b");
    }

    /// D10: the tier map carries every tier except the default local model.
    #[test]
    fn resolve_tier_models_covers_all_tiers_except_default() {
        let mut r = ReasoningConfig {
            model: "auto".into(),
            ..Default::default()
        };
        ibis_core::reasoning::normalize_reasoning_config(&mut r, 100);
        let tiers = resolve_tier_models(&r, "qwen2.5-coder:7b");
        assert_eq!(
            tiers,
            vec![
                (Tier::S, "granite4.1:3b".to_string()),
                (Tier::L, "gemma4:12b".to_string()),
                (Tier::XL, "muse-glimmer".to_string()),
            ]
        );
    }

    /// D10: an explicit model or `always_smallest_local` pins the local lane.
    #[test]
    fn resolve_tier_models_empty_when_local_lane_is_pinned() {
        let mut r = ReasoningConfig {
            model: "llama3.1:8b".into(),
            ..Default::default()
        };
        ibis_core::reasoning::normalize_reasoning_config(&mut r, 100);
        assert!(resolve_tier_models(&r, "llama3.1:8b").is_empty());

        let mut r = ReasoningConfig {
            model: "auto".into(),
            always_smallest_local: true,
            ..Default::default()
        };
        ibis_core::reasoning::normalize_reasoning_config(&mut r, 100);
        assert!(resolve_tier_models(&r, "granite4.1:3b").is_empty());
    }

    /// Scenario: TestRecommendCloudPrimary.
    #[test]
    fn recommend_cloud_primary() {
        let mut cfg = ibis_core::config::default_config();
        cfg.ai.reasoning.clouds.gemini.keys = vec![ibis_core::config::GeminiKeyConfig {
            key: "abc".into(),
            ..Default::default()
        }];
        ibis_core::reasoning::normalize_reasoning_config(&mut cfg.ai.reasoning, 100);
        assert_eq!(cfg.ai.reasoning.resolve_cloud_primary(), "gemini");
        let probe = HardwareReport {
            tier: Tier::M,
            vram_mib: 8 * 1024,
            ..Default::default()
        };
        let rec = recommend(&cfg, &probe);
        assert!(!rec.summary.is_empty());
        assert_eq!(rec.probe.tier, Tier::M);
    }

    /// Scenario: TestApplyMemoryProjectionEnabled.
    #[test]
    fn apply_memory_projection_enabled() {
        let cfg = ibis_core::config::default_config();
        assert!(
            !cfg.memory.projection_enabled,
            "projection disabled by default"
        );
        let (out, _) = apply(
            &cfg,
            &UserChoices {
                memory_projection_enabled: Some(true),
                ..Default::default()
            },
        );
        assert!(out.memory.projection_enabled);
    }

    /// Scenario: TestApplyMemoryGitStorePersonalClaims.
    #[test]
    fn apply_memory_git_store_personal_claims() {
        let cfg = ibis_core::config::default_config();
        assert!(
            cfg.memory.git_store.personal_claims.is_empty(),
            "personal_claims empty by default"
        );
        let (out, _) = apply(
            &cfg,
            &UserChoices {
                memory_git_store_personal_claims: "in_repo".into(),
                ..Default::default()
            },
        );
        assert_eq!(out.memory.git_store.personal_claims, "in_repo");
        // Empty choice preserves the existing value
        let (empty, _) = apply(&out, &UserChoices::default());
        assert_eq!(empty.memory.git_store.personal_claims, "in_repo");
    }

    /// Scenario: TestApplyGeminiKey (+ MaskSecret assertions).
    #[test]
    fn apply_gemini_key() {
        let cfg = ibis_core::config::default_config();
        let (out, _) = apply(
            &cfg,
            &UserChoices {
                ai_mode: "hybrid".into(),
                gemini_key: "secret-key-xyz".into(),
                ..Default::default()
            },
        );
        assert!(out.ai.reasoning.cloud_has_credentials("gemini"));
        assert!(mask_secret("abcdefgh").contains("efgh"));
        assert_eq!(mask_secret("abcdefgh"), "…efgh");
        assert_eq!(mask_secret("abc"), "****");
        assert_eq!(mask_secret(""), "");
    }

    /// A3: the legacy embedding fields are patchable and diffed.
    #[test]
    fn embedding_patch_applies_legacy_fields() {
        let cfg = default_config();
        let patch = ApplyPatch {
            embedding: Some(EmbeddingPatch {
                provider: Some("gemini".to_string()),
                url: Some("http://127.0.0.1:9999".to_string()),
                auto_start: Some(false),
                auto_update: Some(false),
                model: Some("gemini-embedding-001".to_string()),
                dimensions: Some(768),
                ..EmbeddingPatch::default()
            }),
            ..ApplyPatch::default()
        };
        let (out, diff) = apply_patch(&cfg, &patch).expect("embedding patch");
        assert_eq!(out.ai.embedding.provider, "gemini");
        assert_eq!(out.ai.embedding.url, "http://127.0.0.1:9999");
        assert!(!out.ai.embedding.auto_start);
        assert!(!out.ai.embedding.auto_update);
        assert_eq!(out.ai.embedding.model, "gemini-embedding-001");
        let paths: Vec<&str> = diff.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"ai.embedding.provider"), "{paths:?}");
        assert!(paths.contains(&"ai.embedding.url"), "{paths:?}");
        assert!(paths.contains(&"ai.embedding.auto_start"), "{paths:?}");
        assert!(paths.contains(&"ai.embedding.auto_update"), "{paths:?}");
    }

    /// A3: masked secrets round-trip by owner (then position); new rows need a
    /// real key and a missing secret is a frozen validation error.
    #[test]
    fn gemini_keys_patch_preserves_masked_secrets() {
        let mut cfg = default_config();
        cfg.gemini_keys = vec![ibis_core::config::GeminiKeyConfig {
            key: "AIza-real-secret-1234".to_string(),
            owner: "alice".to_string(),
            rpm: 15,
            ..Default::default()
        }];
        let patch = ApplyPatch {
            gemini_keys: Some(GeminiKeysPatch {
                keys: vec![
                    ibis_core::config::GeminiKeyConfig {
                        key: mask_secret("AIza-real-secret-1234"),
                        owner: "alice".to_string(),
                        rpm: 30,
                        ..Default::default()
                    },
                    ibis_core::config::GeminiKeyConfig {
                        key: "AIza-new-secret-5678".to_string(),
                        owner: "bob".to_string(),
                        ..Default::default()
                    },
                ],
            }),
            ..ApplyPatch::default()
        };
        let (out, diff) = apply_patch(&cfg, &patch).expect("gemini keys patch");
        assert_eq!(out.gemini_keys.len(), 2);
        assert_eq!(out.gemini_keys[0].key, "AIza-real-secret-1234");
        assert_eq!(out.gemini_keys[0].rpm, 30);
        assert_eq!(out.gemini_keys[1].key, "AIza-new-secret-5678");
        assert_eq!(out.ai.reasoning.keys, out.gemini_keys);
        assert_eq!(out.ai.reasoning.clouds.gemini.keys, out.gemini_keys);
        let entry = diff
            .iter()
            .find(|entry| entry.path == "gemini_keys")
            .expect("gemini_keys diff");
        assert!(!entry.from.contains("AIza"), "diff leaked a secret");
        assert!(!entry.to.contains("AIza"), "diff leaked a secret");

        let missing = ApplyPatch {
            gemini_keys: Some(GeminiKeysPatch {
                keys: vec![ibis_core::config::GeminiKeyConfig {
                    key: String::new(),
                    owner: "carol".to_string(),
                    ..Default::default()
                }],
            }),
            ..ApplyPatch::default()
        };
        let errors = apply_patch(&cfg, &missing).expect_err("missing secret");
        assert_eq!(errors[0].code, "missing_credential");
        assert_eq!(errors[0].field, "gemini_keys.keys[0].key");
    }

    /// Apply produces the single ai.reasoning diff entry only when the
    /// reasoning section actually changed
    #[test]
    fn apply_diff_entry() {
        let cfg = ibis_core::config::default_config();
        let (unchanged, diff) = apply(&cfg.clone(), &UserChoices::default());
        assert!(diff.is_empty(), "no-op apply must not diff");
        assert_eq!(unchanged.config_path, "", "round-trip dropped ConfigPath");
        let (_, diff) = apply(
            &cfg,
            &UserChoices {
                claude_key: "sk".into(),
                ..Default::default()
            },
        );
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].path, "ai.reasoning");
        assert_eq!(diff[0].from, "(previous)");
        assert_eq!(diff[0].to, "(updated)");
    }

    /// Scenario: TestNormalizeLegacyKeys.
    #[test]
    fn normalize_legacy_keys() {
        let mut r = ReasoningConfig {
            provider: "gemini".into(),
            keys: vec![ibis_core::config::GeminiKeyConfig {
                key: "k1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        ibis_core::reasoning::normalize_reasoning_config(&mut r, 50);
        assert_eq!(r.clouds.gemini.keys.len(), 1);
        assert_eq!(r.clouds.gemini.keys[0].key, "k1");
    }

    /// baseName port — note the `i+1 < len` guard keeps a
    /// trailing-slash path unchanged.
    #[test]
    fn base_name_paths() {
        assert_eq!(base_name("C:\\work\\repo"), "repo");
        assert_eq!(base_name("/home/user/repo/"), "/home/user/repo/");
        assert_eq!(base_name("plain"), "plain");
    }

    // ------------------------------------------------------------------
    // WQ-8 patch engine
    // ------------------------------------------------------------------

    fn valid_endpoint(kind: &str, base_url: &str, chat: &str) -> EndpointConfig {
        EndpointConfig {
            kind: kind.to_string(),
            base_url: base_url.to_string(),
            api_key: Redacted::new("test-key-1234".to_string()),
            models: EndpointModels {
                chat: chat.to_string(),
                embed: String::new(),
            },
            ..EndpointConfig::default()
        }
    }

    fn upsert_patch(name: &str, endpoint: EndpointConfig) -> ApplyPatch {
        ApplyPatch {
            endpoints: Some(EndpointsPatch {
                upsert: BTreeMap::from([(name.to_string(), endpoint)]),
                remove: Vec::new(),
            }),
            ..ApplyPatch::default()
        }
    }

    fn codes_for(base: &Config, patch: &ApplyPatch) -> BTreeSet<String> {
        apply_patch(base, patch)
            .expect_err("patch must be rejected")
            .into_iter()
            .map(|error| error.code)
            .collect()
    }

    /// Every frozen code (contracts §5.1) is reachable from a real patch.
    #[test]
    fn wq8_validation_matrix_covers_every_frozen_code() {
        let mut base = default_config();
        base.ai.endpoints.insert(
            "dup".to_string(),
            valid_endpoint("openai_chat", "https://api.example/v1", "m"),
        );

        let mut all = BTreeSet::new();
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "x",
                EndpointConfig {
                    kind: "grpc".to_string(),
                    ..EndpointConfig::default()
                },
            ),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "x",
                EndpointConfig {
                    kind: "openai_chat".to_string(),
                    auth: "oauth".to_string(),
                    base_url: "https://api.example/v1".to_string(),
                    models: EndpointModels {
                        chat: "m".to_string(),
                        ..EndpointModels::default()
                    },
                    api_key: Redacted::new("k".to_string()),
                    ..EndpointConfig::default()
                },
            ),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch("x", valid_endpoint("openai_chat", "nope", "m")),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "x",
                EndpointConfig {
                    kind: "openai_chat".to_string(),
                    base_url: "https://api.example/v1".to_string(),
                    api_key: Redacted::new("k".to_string()),
                    ..EndpointConfig::default()
                },
            ),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "x",
                EndpointConfig {
                    kind: "openai_chat".to_string(),
                    base_url: "https://api.example/v1".to_string(),
                    models: EndpointModels {
                        chat: "m".to_string(),
                        ..EndpointModels::default()
                    },
                    ..EndpointConfig::default()
                },
            ),
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                endpoints: Some(EndpointsPatch {
                    upsert: BTreeMap::new(),
                    remove: vec!["ghost".to_string()],
                }),
                ..ApplyPatch::default()
            },
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                endpoints: Some(EndpointsPatch {
                    upsert: BTreeMap::from([(
                        "dup".to_string(),
                        valid_endpoint("openai_chat", "https://api.example/v1", "m"),
                    )]),
                    remove: vec!["dup".to_string()],
                }),
                ..ApplyPatch::default()
            },
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                defaults: Some(DefaultsPatch {
                    reasoning_provider: None,
                    cloud_fallback_order: Some(vec!["a".to_string(), "a".to_string()]),
                }),
                ..ApplyPatch::default()
            },
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                endpoints: Some(EndpointsPatch {
                    upsert: BTreeMap::from([(
                        "embed".to_string(),
                        EndpointConfig {
                            kind: "openai_embed".to_string(),
                            base_url: "https://api.example/v1".to_string(),
                            auth: "none".to_string(),
                            models: EndpointModels {
                                embed: "e".to_string(),
                                ..EndpointModels::default()
                            },
                            dimensions: Some(1024),
                            ..EndpointConfig::default()
                        },
                    )]),
                    remove: Vec::new(),
                }),
                embedding: Some(EmbeddingPatch {
                    endpoint: Some("embed".to_string()),
                    model: None,
                    dimensions: Some(768),
                    ..EmbeddingPatch::default()
                }),
                ..ApplyPatch::default()
            },
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                agent_backends: Some(AgentBackendsPatch {
                    upsert: BTreeMap::from([(
                        "nope".to_string(),
                        AgentBackendConfig::for_key("nope"),
                    )]),
                    remove: Vec::new(),
                }),
                ..ApplyPatch::default()
            },
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "agent",
                EndpointConfig {
                    kind: "opencode".to_string(),
                    models: EndpointModels {
                        chat: "free".to_string(),
                        ..EndpointModels::default()
                    },
                    ..EndpointConfig::default()
                },
            ),
        ));
        all.extend(codes_for(
            &base,
            &ApplyPatch {
                agent_backends: Some(AgentBackendsPatch {
                    upsert: BTreeMap::from([(
                        "claude".to_string(),
                        AgentBackendConfig {
                            permissions: AgentPermissions {
                                reasoning: "sometimes".to_string(),
                                delegation: "ask".to_string(),
                            },
                            ..AgentBackendConfig::for_key("claude")
                        },
                    )]),
                    remove: Vec::new(),
                }),
                ..ApplyPatch::default()
            },
        ));
        let mut reserved = base.clone();
        reserved.ai.reasoning.clouds.claude.api_key = "sk-ant-secret".to_string();
        all.extend(codes_for(
            &reserved,
            &upsert_patch(
                "claude",
                valid_endpoint("openai_chat", "https://api.example/v1", "m"),
            ),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "bad name",
                valid_endpoint("openai_chat", "https://api.example/v1", "m"),
            ),
        ));
        all.extend(codes_for(
            &base,
            &upsert_patch(
                "zero",
                EndpointConfig {
                    kind: "openai_embed".to_string(),
                    base_url: "https://api.example/v1".to_string(),
                    auth: "none".to_string(),
                    models: EndpointModels {
                        embed: "e".to_string(),
                        ..EndpointModels::default()
                    },
                    dimensions: Some(0),
                    ..EndpointConfig::default()
                },
            ),
        ));

        for code in [
            "invalid_kind",
            "invalid_auth",
            "invalid_url",
            "missing_model",
            "missing_credential",
            "unknown_endpoint",
            "duplicate_name",
            "invalid_fallback_order",
            "dimension_mismatch",
            "unknown_agent_backend",
            "agent_disabled",
            "invalid_permission",
            "reserved_name",
            "invalid_name",
            "invalid_dimension",
        ] {
            assert!(all.contains(code), "missing frozen code {code}: {all:?}");
        }
    }

    /// Add/update/remove produce a deterministic diff and a real config change.
    #[test]
    fn apply_patch_add_update_remove_and_diff() {
        let mut base = default_config();
        base.ai.endpoints.insert(
            "old".to_string(),
            valid_endpoint("openai_chat", "https://old.example/v1", "old-model"),
        );
        base.ai.endpoints.insert(
            "keep".to_string(),
            valid_endpoint("openai_chat", "https://keep.example/v1", "keep-model"),
        );
        let patch = ApplyPatch {
            endpoints: Some(EndpointsPatch {
                upsert: BTreeMap::from([
                    (
                        "new".to_string(),
                        valid_endpoint("openai_chat", "https://new.example/v1", "new-model"),
                    ),
                    (
                        "keep".to_string(),
                        valid_endpoint("openai_chat", "https://keep.example/v1", "next-model"),
                    ),
                ]),
                remove: vec!["old".to_string()],
            }),
            ..ApplyPatch::default()
        };
        let (out, diff) = apply_patch(&base, &patch).expect("patch");
        assert!(!out.ai.endpoints.contains_key("old"));
        assert_eq!(out.ai.endpoints["keep"].models.chat, "next-model");
        assert!(out.ai.endpoints.contains_key("new"));
        let paths: Vec<&str> = diff.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"ai.endpoints.old"));
        assert!(paths.contains(&"ai.endpoints.keep"));
        assert!(paths.contains(&"ai.endpoints.new"));
        let removed = diff
            .iter()
            .find(|entry| entry.path == "ai.endpoints.old")
            .unwrap();
        assert_eq!(removed.to, "(removed)");
    }

    /// Write-only secrets survive an update that leaves them blank (the UI
    /// only ever sees the mask).
    #[test]
    fn apply_patch_preserves_secrets_on_update() {
        let mut base = default_config();
        let mut endpoint = valid_endpoint("openai_chat", "https://api.example/v1", "m");
        endpoint.api_key = Redacted::new("secret-key-1234".to_string());
        endpoint.headers = BTreeMap::from([(
            "X-Token".to_string(),
            Redacted::new("header-secret-9876".to_string()),
        )]);
        base.ai.endpoints.insert("x".to_string(), endpoint);

        let patch = upsert_patch(
            "x",
            EndpointConfig {
                kind: "openai_chat".to_string(),
                base_url: "https://api.example/v1".to_string(),
                models: EndpointModels {
                    chat: "next".to_string(),
                    ..EndpointModels::default()
                },
                ..EndpointConfig::default()
            },
        );
        let (out, _) = apply_patch(&base, &patch).expect("patch");
        let endpoint = &out.ai.endpoints["x"];
        assert_eq!(endpoint.api_key.get(), "secret-key-1234");
        assert_eq!(
            endpoint.headers["X-Token"].get(),
            "header-secret-9876",
            "headers are write-only too"
        );
        assert_eq!(endpoint.models.chat, "next");
    }

    /// Removing an endpoint referenced by the provider/fallback/embedding is a
    /// validation error unless the same patch updates the reference.
    #[test]
    fn apply_patch_rejects_removing_referenced_endpoint() {
        let mut base = default_config();
        base.ai.endpoints.insert(
            "main".to_string(),
            valid_endpoint("openai_chat", "https://api.example/v1", "m"),
        );
        base.ai.reasoning.provider = "main".to_string();
        base.ai.reasoning.routing.cloud_fallback_order = vec!["main".to_string()];

        let remove = ApplyPatch {
            endpoints: Some(EndpointsPatch {
                upsert: BTreeMap::new(),
                remove: vec!["main".to_string()],
            }),
            ..ApplyPatch::default()
        };
        let errors = apply_patch(&base, &remove).expect_err("referenced removal");
        assert!(errors.iter().any(
            |error| error.code == "unknown_endpoint" && error.field == "ai.reasoning.provider"
        ));
        assert!(errors.iter().any(|error| error.code == "unknown_endpoint"
            && error.field == "ai.reasoning.routing.cloud_fallback_order"));

        let mut embedding_base = base.clone();
        embedding_base.ai.embedding.endpoint = "main".to_string();
        let errors = apply_patch(&embedding_base, &remove).expect_err("embedding removal");
        assert!(errors.iter().any(
            |error| error.code == "unknown_endpoint" && error.field == "ai.embedding.endpoint"
        ));

        let with_update = ApplyPatch {
            endpoints: remove.endpoints.clone(),
            defaults: Some(DefaultsPatch {
                reasoning_provider: Some("other".to_string()),
                cloud_fallback_order: Some(vec!["other".to_string()]),
            }),
            embedding: Some(EmbeddingPatch {
                endpoint: Some(String::new()),
                model: None,
                dimensions: None,
                ..EmbeddingPatch::default()
            }),
            ..ApplyPatch::default()
        };
        let mut base_with_other = base.clone();
        base_with_other.ai.endpoints.insert(
            "other".to_string(),
            valid_endpoint("openai_chat", "https://other.example/v1", "m"),
        );
        let (out, _) = apply_patch(&base_with_other, &with_update).expect("reference update");
        assert!(!out.ai.endpoints.contains_key("main"));
        assert_eq!(out.ai.reasoning.provider, "other");
        assert_eq!(out.ai.embedding.endpoint, "");
    }

    /// Built-in agent keys cannot be removed; they can be disabled.
    #[test]
    fn apply_patch_rejects_builtin_agent_backend_removal() {
        let base = default_config();
        let patch = ApplyPatch {
            agent_backends: Some(AgentBackendsPatch {
                upsert: BTreeMap::new(),
                remove: vec!["claude".to_string()],
            }),
            ..ApplyPatch::default()
        };
        let errors = apply_patch(&base, &patch).expect_err("built-in removal");
        assert_eq!(errors[0].code, "unknown_agent_backend");
        assert!(errors[0].message.contains("cannot be removed"));
    }

    /// The Projects screen replaces the full list; an empty name derives from
    /// the path and the diff reports the change.
    #[test]
    fn projects_patch_replaces_the_list_and_derives_names() {
        let mut base = default_config();
        base.projects = vec![ibis_core::config::ProjectConfig {
            name: "old".into(),
            working_repo_path: r"C:\dev\old".into(),
            ..Default::default()
        }];
        let patch = ApplyPatch {
            projects: Some(ProjectsPatch {
                replace: vec![
                    ibis_core::config::ProjectConfig {
                        name: "acme".into(),
                        key: "github.com/acme/repo".into(),
                        working_repo_path: r"C:\dev\acme".into(),
                        ..Default::default()
                    },
                    ibis_core::config::ProjectConfig {
                        name: String::new(),
                        working_repo_path: r"C:\dev\renamed".into(),
                        ..Default::default()
                    },
                ],
            }),
            ..ApplyPatch::default()
        };
        let (out, diff) = apply_patch(&base, &patch).expect("projects patch");
        assert_eq!(out.projects.len(), 2);
        assert_eq!(out.projects[1].name, "renamed");
        assert!(diff.iter().any(|entry| entry.path == "projects"));
    }

    /// A row without a path and a duplicate name are rejected with the frozen
    /// codes the UI shows.
    #[test]
    fn projects_patch_rejects_missing_paths_and_duplicates() {
        let base = default_config();
        let patch = ApplyPatch {
            projects: Some(ProjectsPatch {
                replace: vec![
                    ibis_core::config::ProjectConfig {
                        name: "acme".into(),
                        working_repo_path: r"C:\dev\acme".into(),
                        ..Default::default()
                    },
                    ibis_core::config::ProjectConfig {
                        name: "ACME".into(),
                        working_repo_path: r"C:\dev\acme2".into(),
                        ..Default::default()
                    },
                    ibis_core::config::ProjectConfig {
                        name: "nopath".into(),
                        working_repo_path: String::new(),
                        ..Default::default()
                    },
                ],
            }),
            ..ApplyPatch::default()
        };
        let errors = apply_patch(&base, &patch).expect_err("invalid projects");
        assert!(errors.iter().any(|error| error.code == "duplicate_name"));
        assert!(errors.iter().any(|error| error.code == "invalid_name"));
    }

    /// Enabling an agent backend and selecting its endpoint works; selecting
    /// it while disabled is `agent_disabled`.
    #[test]
    fn apply_patch_agent_backend_enablement_gates_endpoints() {
        let base = default_config();
        let endpoint = EndpointConfig {
            kind: "opencode".to_string(),
            models: EndpointModels {
                chat: "free".to_string(),
                ..EndpointModels::default()
            },
            cost: "free".to_string(),
            ..EndpointConfig::default()
        };
        let errors = apply_patch(&base, &upsert_patch("free", endpoint.clone()))
            .expect_err("disabled backend");
        assert!(errors.iter().any(|error| error.code == "agent_disabled"));

        let patch = ApplyPatch {
            endpoints: Some(EndpointsPatch {
                upsert: BTreeMap::from([("free".to_string(), endpoint)]),
                remove: Vec::new(),
            }),
            agent_backends: Some(AgentBackendsPatch {
                upsert: BTreeMap::from([(
                    "opencode".to_string(),
                    AgentBackendConfig {
                        enabled: true,
                        ..AgentBackendConfig::for_key("opencode")
                    },
                )]),
                remove: Vec::new(),
            }),
            defaults: Some(DefaultsPatch {
                reasoning_provider: Some("free".to_string()),
                cloud_fallback_order: Some(vec!["free".to_string()]),
            }),
            ..ApplyPatch::default()
        };
        let (out, diff) = apply_patch(&base, &patch).expect("enabled backend");
        assert!(out.ai.agent_backends["opencode"].enabled);
        assert_eq!(out.ai.reasoning.provider, "free");
        assert!(diff
            .iter()
            .any(|entry| entry.path == "ai.agent_backends.opencode"));
    }

    /// The view never leaks endpoint secrets and reports env availability.
    #[test]
    fn endpoint_view_masks_secrets_and_reports_env() {
        let mut cfg = default_config();
        let mut endpoint = valid_endpoint("openai_chat", "https://api.example/v1", "m");
        endpoint.api_key = Redacted::new("abcdefgh".to_string());
        endpoint.headers = BTreeMap::from([(
            "Authorization".to_string(),
            Redacted::new("Bearer abcdefgh".to_string()),
        )]);
        cfg.ai
            .endpoints
            .insert("masked".to_string(), endpoint.clone());
        let view = endpoint_view(&cfg, "masked", &endpoint);
        assert_eq!(view.api_key_masked, "…efgh");
        assert!(view.api_key_set);
        assert_eq!(view.headers["Authorization"], "…efgh");
        assert!(view.available);
        assert!(view.diagnostic.is_empty());

        let mut env_endpoint = valid_endpoint("openai_chat", "https://api.example/v1", "m");
        env_endpoint.api_key = Redacted::new(String::new());
        env_endpoint.api_key_env = "IBIS_TEST_UNSET_ENV_XYZ".to_string();
        cfg.ai
            .endpoints
            .insert("env".to_string(), env_endpoint.clone());
        let view = endpoint_view(&cfg, "env", &env_endpoint);
        assert!(!view.api_key_set);
        assert!(!view.api_key_env_set);
        assert!(!view.available);
        assert!(view.diagnostic.contains("IBIS_TEST_UNSET_ENV_XYZ"));
    }

    /// The migration preview masks every secret it shows.
    #[test]
    fn migration_preview_masks_legacy_secrets() {
        let mut cfg = default_config();
        cfg.ai.reasoning.clouds.gemini.keys = vec![ibis_core::config::GeminiKeyConfig {
            key: "gemini-secret-key".to_string(),
            ..Default::default()
        }];
        cfg.ai.reasoning.clouds.claude.api_key = "sk-ant-secret".to_string();
        cfg.ai.reasoning.clouds.claude.model = "claude-sonnet-4".to_string();
        cfg.ai.reasoning.clouds.openai_compat.api_key = "sk-openai-secret".to_string();
        cfg.ai.reasoning.clouds.openai_compat.base_url = "https://api.example/v1".to_string();
        cfg.ai.reasoning.clouds.openai_compat.model = "gpt-4.1".to_string();

        let preview = migration_preview(&cfg);
        assert!(preview.legacy_found);
        assert!(preview.endpoints.contains_key("gemini"));
        assert!(preview.endpoints.contains_key("claude"));
        assert!(preview.endpoints.contains_key("openai_compat"));
        assert_eq!(preview.endpoints["claude"].api_key.get(), "…cret");
        assert_eq!(preview.endpoints["openai_compat"].api_key.get(), "…cret");
        assert_eq!(preview.endpoints["gemini"].keys[0].key, "…-key");
        assert!(!serde_json::to_string(&preview)
            .unwrap()
            .contains("gemini-secret-key"));
        assert!(preview.warnings.len() >= 3);
    }

    /// Legacy `UserChoices` translate into endpoint upserts + the provider
    /// default, and the resulting patch validates.
    #[test]
    fn patch_from_choices_translates_legacy_clouds() {
        let cfg = default_config();
        let choices = UserChoices {
            ai_mode: "hybrid".to_string(),
            gemini_key: "gem-key".to_string(),
            openai_key: "oa-key".to_string(),
            openai_base_url: "https://api.example/v1".to_string(),
            claude_key: "cl-key".to_string(),
            ..UserChoices::default()
        };
        let patch = patch_from_choices(&cfg, &choices);
        let endpoints = patch.endpoints.as_ref().expect("endpoints");
        assert_eq!(endpoints.upsert.len(), 3);
        assert_eq!(endpoints.upsert["gemini"].kind, "gemini");
        assert_eq!(endpoints.upsert["openai_compat"].kind, "openai_chat");
        assert_eq!(endpoints.upsert["claude"].kind, "anthropic_messages");
        assert_eq!(
            patch
                .defaults
                .as_ref()
                .unwrap()
                .reasoning_provider
                .as_deref(),
            Some("hybrid")
        );
        let (out, diff) = apply_patch(&cfg, &patch).expect("legacy translation applies");
        assert_eq!(out.ai.endpoints.len(), 3);
        assert!(diff.iter().any(|entry| entry.path == "ai.endpoints.claude"));
    }

    /// Restart is reported only for the structural fields frozen in §5.3.
    #[test]
    fn restart_required_only_for_structural_fields() {
        let base = default_config();
        let mut ai_change = base.clone();
        ai_change.ai.reasoning.provider = "none".to_string();
        assert!(!restart_required(&base, &ai_change));

        let mutators: [fn(&mut Config); 7] = [
            |cfg: &mut Config| cfg.port += 1,
            |cfg: &mut Config| cfg.runtime_mode = "server".to_string(),
            |cfg: &mut Config| cfg.mode = "stdio".to_string(),
            |cfg: &mut Config| cfg.db_url = "ws://other:8000/rpc".to_string(),
            |cfg: &mut Config| cfg.db_namespace = "other".to_string(),
            |cfg: &mut Config| cfg.db_database = "other".to_string(),
            |cfg: &mut Config| cfg.db_data_path = "other".to_string(),
        ];
        for mutate in mutators {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert!(restart_required(&base, &changed));
        }
    }
}
